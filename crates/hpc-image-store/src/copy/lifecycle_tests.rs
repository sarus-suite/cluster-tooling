use super::{CopyContext, CopyOptions};
use crate::{
    Acquisition, CheckScope, Error, ImageSelector, LocalRef, NamespaceChange, Sha256Digest, Store,
    StoreConfig, fsutil, graph,
    locks::{self, Operation, StoreGuard},
    mutation::{Kind, Mutation, Phase, Record},
    oci, recovery, refs,
    test_snapshot::snapshot,
    test_support::{SyntheticImage, complete_image, object},
};
use serde_json::json;
use std::{
    collections::BTreeMap,
    ffi::CString,
    fs,
    io::{self, BufRead, BufReader, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
        process::{CommandExt, ExitStatusExt},
    },
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

const SOURCE: &str = "copy/source:original";
const DESTINATION: &str = "copy/received:result";
const DEADLINE: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(5);
const FOREIGN_ARCH: &str = if cfg!(target_arch = "aarch64") {
    "amd64"
} else {
    "arm64"
};

fn real_skopeo() -> CopyContext {
    CopyContext {
        skopeo: std::env::var_os("HPC_TEST_SKOPEO")
            .unwrap_or_else(|| "skopeo".into())
            .into(),
    }
}

fn store(path: &Path) -> Store {
    Store::new(StoreConfig::new(path).unwrap())
}

fn copy(
    source: &Store,
    destination: &Store,
    source_name: &str,
    destination_name: &str,
    context: &CopyContext,
) -> crate::Result<super::CopyReport> {
    destination.copy_from(
        source,
        &ImageSelector::new(source_name).unwrap(),
        Some(&ImageSelector::new(destination_name).unwrap()),
        context,
        &CopyOptions::default(),
    )
}

fn seed(store: &Store, name: &str) -> (SyntheticImage, Sha256Digest) {
    // Deterministic gzip of a USTAR archive containing fixture.txt.
    const GZIP_HEX: &str = concat!(
        "1f8b08000000000002ffedd2310ac2401404d0ad3dc59e206c3424e71149c02ab2d940bcbdab",
        "1682bd22f85e339f69a6f9d3792b6b1e9bb295f029a9eabbee91d57ba6b43fbcee7bdfa6b6",
        "1f424ce10bd6a51c739d0fff6929731ee369be5ce3f47c855d000000000000000000e0f7dd00171e185300280000"
    );
    const DIFF_ID: &str = "sha256:3b745b1e3e5ae697cdb03a32a855c612788e2368557bc6ed77e219aa4bd6fbab";
    let layer_bytes = (0..GZIP_HEX.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&GZIP_HEX[i..i + 2], 16).unwrap())
        .collect();
    let mut objects = BTreeMap::new();
    let layer = object(
        &mut objects,
        "application/vnd.oci.image.layer.v1.tar+gzip",
        layer_bytes,
    );
    let config = object(
        &mut objects,
        graph::CONFIG,
        serde_json::to_vec(&json!({
            "os": "linux", "architecture": FOREIGN_ARCH,
            "rootfs": {"type": "layers", "diff_ids": [DIFF_ID]},
            "config": {"Env": [format!("FIXTURE={name}")]}
        }))
        .unwrap(),
    );
    let root = object(
        &mut objects,
        graph::MANIFEST,
        serde_json::to_vec(&json!({
            "schemaVersion": 2, "mediaType": graph::MANIFEST, "config": config, "layers": [layer]
        }))
        .unwrap(),
    );
    let image = SyntheticImage { root, objects };
    let reference = LocalRef::new(name).unwrap();
    let guard = store.prepare(Operation::Import).unwrap();
    let mut mutation = Mutation::begin(&guard, &reference, Kind::Import).unwrap();
    let completed = complete_image(mutation.stage().unwrap(), &reference, &image);
    mutation.publish(completed).unwrap();
    mutation.finish().unwrap();
    (image, config.digest)
}

fn assert_idle(store: &Store) {
    assert!(!recovery::pending(&store.layout).unwrap());
    assert_eq!(fs::read_dir(store.layout.staging()).unwrap().count(), 0);
}

fn assert_content(store: &Store, image: &SyntheticImage) {
    for (digest, bytes) in &image.objects {
        assert_eq!(
            &fs::read(store.layout.blob(digest)).unwrap(),
            bytes,
            "{digest}"
        );
    }
}

#[test]
fn real_copy_preserves_foreign_content_and_copies_onward_without_source() {
    let dir = tempfile::tempdir().unwrap();
    let source = store(&dir.path().join("source"));
    let destination = store(&dir.path().join("destination"));
    let onward = store(&dir.path().join("onward"));
    let (image, config) = seed(&source, SOURCE);
    let before = snapshot(source.layout.root());
    let context = real_skopeo();
    let report = copy(&source, &destination, SOURCE, DESTINATION, &context).unwrap();
    assert_eq!(report.stored_root, image.root.digest);
    assert_eq!(report.content.config_digest, config);
    assert_eq!(report.content.platform.architecture, FOREIGN_ARCH);
    assert_content(&destination, &image);
    for digest in image.objects.keys() {
        let original = fs::metadata(source.layout.blob(digest)).unwrap();
        let copied = fs::metadata(destination.layout.blob(digest)).unwrap();
        assert_eq!(original.dev(), copied.dev());
        assert_ne!(original.ino(), copied.ino(), "{digest}");
    }
    assert_eq!(snapshot(source.layout.root()), before);
    assert_idle(&destination);

    fs::remove_dir_all(source.layout.root()).unwrap();
    let onward_name = "copy/onward:result";
    let report = copy(&destination, &onward, DESTINATION, onward_name, &context).unwrap();
    assert_eq!(report.stored_root, image.root.digest);
    assert_eq!(report.content.config_digest, config);
    assert_content(&onward, &image);
    let guard = onward.prepare(Operation::Check).unwrap();
    let selected = refs::read(&guard, &report.local_ref).unwrap();
    assert_eq!(selected.root.digest, image.root.digest);
    assert_eq!(
        selected.metadata.acquisition,
        Acquisition::Copy {
            source_store: destination.layout.root().canonicalize().unwrap(),
            requested_reference: DESTINATION.into(),
            resolved_digest: image.root.digest,
        }
    );
    assert_idle(&onward);
}

#[test]
#[ignore = "subprocess helper"]
fn copy_worker() {
    let source = store(Path::new(
        &std::env::var_os("HPC_LIFECYCLE_SOURCE").unwrap(),
    ));
    let destination = store(Path::new(
        &std::env::var_os("HPC_LIFECYCLE_DESTINATION").unwrap(),
    ));
    let source_name = std::env::var("HPC_LIFECYCLE_SOURCE_NAME").unwrap();
    let mut context = real_skopeo();
    if let Some(executable) = std::env::var_os("HPC_LIFECYCLE_TOOL") {
        context.skopeo = executable.into();
    } else {
        fsutil::pause_once("copy-preparation.before-operational-locks");
    }
    copy(&source, &destination, &source_name, DESTINATION, &context).unwrap();
}

struct Worker {
    child: Child,
    events: Receiver<String>,
    cleanup_group: bool,
}

impl Worker {
    fn start(source: &Store, destination: &Store, source_name: &str, tool: Option<&Path>) -> Self {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--ignored",
                "--exact",
                "copy::lifecycle_tests::copy_worker",
                "--nocapture",
            ])
            .env("HPC_LIFECYCLE_SOURCE", source.layout.root())
            .env("HPC_LIFECYCLE_DESTINATION", destination.layout.root())
            .env("HPC_LIFECYCLE_SOURCE_NAME", source_name)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .process_group(0);
        if let Some(executable) = tool {
            command.env("HPC_LIFECYCLE_TOOL", executable);
        }
        let mut child = command.spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, events) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if sender.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            events,
            cleanup_group: true,
        }
    }

    fn wait_for_preflight(&self) {
        let deadline = Instant::now() + DEADLINE;
        loop {
            let line = self
                .events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("copy worker did not reach the preflight checkpoint");
            if line == "PUBLICATION_PAUSED" {
                return;
            }
        }
    }

    fn release_preflight(&mut self) {
        writeln!(self.child.stdin.take().unwrap()).unwrap();
    }

    fn finish(mut self) {
        let deadline = Instant::now() + DEADLINE;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                if !status.success() {
                    let output: Vec<_> = self.events.try_iter().collect();
                    panic!("copy worker exited with {status}: {output:?}");
                }
                self.cleanup_group = false;
                return;
            }
            assert!(Instant::now() < deadline, "copy worker did not finish");
            thread::sleep(POLL);
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if self.cleanup_group {
            // SAFETY: the worker starts a private process group. Its transfer
            // child may still be in that group after the worker has been reaped.
            unsafe { libc::kill(-(self.child.id() as libc::pid_t), libc::SIGKILL) };
            let _ = self.child.wait();
        }
    }
}

#[test]
fn opposite_direction_copies_complete_after_preflight_rendezvous() {
    let dir = tempfile::tempdir().unwrap();
    let a = store(&dir.path().join("a"));
    let b = store(&dir.path().join("b"));
    let (a_image, _) = seed(&a, "copy/a:original");
    let (b_image, _) = seed(&b, "copy/b:original");
    let mut forward = Worker::start(&a, &b, "copy/a:original", None);
    let mut reverse = Worker::start(&b, &a, "copy/b:original", None);
    forward.wait_for_preflight();
    reverse.wait_for_preflight();
    forward.release_preflight();
    reverse.release_preflight();
    forward.finish();
    reverse.finish();

    let received = LocalRef::new(DESTINATION).unwrap();
    for (store, expected) in [(&a, b_image.root.digest), (&b, a_image.root.digest)] {
        let guard = StoreGuard::acquire(&store.layout, Operation::Check).unwrap();
        assert_eq!(refs::read(&guard, &received).unwrap().root.digest, expected);
        assert_idle(store);
    }
}

#[test]
fn surviving_child_retains_both_locks_until_abandoned_copy_can_recover() {
    const TOOL: &str = r#"#!/usr/bin/python3
import os, pathlib, select, sys
if sys.argv[1:] == ["copy", "--help"]:
    print("--preserve-digests --src-shared-blob-dir --dest-shared-blob-dir")
    sys.exit(0)
layout = pathlib.Path(sys.argv[-1].removeprefix("oci:"))
(layout / "oci-put-blob123").write_bytes(b"partial layer")
directory = pathlib.Path(__file__).parent
fd = os.open(directory / "release", os.O_RDONLY | os.O_NONBLOCK)
with os.fdopen(fd, "rb", buffering=0) as control:
    (directory / "ready").touch()
    if not select.select([control], [], [], 30)[0]:
        sys.exit("timed out waiting for release")
    if control.read(1) != b"X":
        sys.exit("invalid release byte")
"#;
    let dir = tempfile::tempdir().unwrap();
    let source = store(&dir.path().join("source"));
    let destination = store(&dir.path().join("destination"));
    seed(&source, SOURCE);
    let executable = dir.path().join("paused-skopeo");
    fs::write(&executable, TOOL).unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let release = dir.path().join("release");
    let ready = dir.path().join("ready");
    let fifo = CString::new(release.as_os_str().as_bytes()).unwrap();
    // SAFETY: the path is NUL-terminated and the permission mask is valid.
    assert_eq!(
        unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) },
        0,
        "create release FIFO: {}",
        io::Error::last_os_error()
    );
    let mut worker = Worker::start(&source, &destination, SOURCE, Some(&executable));
    let deadline = Instant::now() + DEADLINE;
    while !ready.try_exists().unwrap() {
        assert!(
            worker.child.try_wait().unwrap().is_none(),
            "copy worker exited before transfer readiness"
        );
        assert!(Instant::now() < deadline, "transfer did not become ready");
        thread::sleep(POLL);
    }

    let record: Record =
        serde_json::from_slice(&fs::read(destination.layout.pending_mutation()).unwrap()).unwrap();
    assert_eq!(record.kind, Kind::Copy);
    assert_eq!(record.phase, Phase::Acquiring);
    let stage = destination.layout.staging().join(record.staging.unwrap());
    assert_eq!(
        fs::read(stage.join("layout/oci-put-blob123")).unwrap(),
        b"partial layer"
    );
    worker.child.kill().unwrap();
    assert_eq!(worker.child.wait().unwrap().signal(), Some(libc::SIGKILL));

    let before = snapshot(destination.layout.root());
    let _short = locks::short_test_waits();
    let listed = source.list().unwrap();
    assert!(!listed.has_errors());
    assert_eq!(listed.entries.len(), 1);
    assert!(matches!(
        source.remove(&LocalRef::new(SOURCE).unwrap()),
        Err(Error::LockTimeout { path, .. }) if path == source.layout.store_lock()
    ));
    assert!(matches!(
        destination.list(),
        Err(Error::LockTimeout { path, .. }) if path == destination.layout.store_lock()
    ));
    assert_eq!(snapshot(destination.layout.root()), before);

    // Readiness means the child has already opened the read end.
    fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&release)
        .expect("open release FIFO")
        .write_all(b"X")
        .expect("release paused transfer");
    let deadline = Instant::now() + DEADLINE;
    for store in [&source, &destination] {
        loop {
            match StoreGuard::acquire(&store.layout, Operation::Remove) {
                Ok(guard) => {
                    drop(guard);
                    break;
                }
                Err(Error::LockTimeout { .. }) if Instant::now() < deadline => (),
                Err(error) => panic!("orphan transfer did not release its lock: {error}"),
            }
        }
    }
    worker.cleanup_group = false;
    let target = LocalRef::new(DESTINATION).unwrap();
    assert!(
        refs::pointer_identity(&destination.layout, &target)
            .unwrap()
            .is_none()
    );
    fs::remove_dir_all(source.layout.root()).unwrap();
    let listed = destination.list().unwrap();
    assert!(!listed.has_errors());
    assert!(listed.entries.is_empty());
    assert_eq!(fs::read_dir(destination.layout.blobs()).unwrap().count(), 0);
    assert!(!stage.exists());
    assert_idle(&destination);
}

#[test]
fn published_copy_recovers_without_source_after_sync_or_cleanup_failure() {
    for point in ["ref.destination-sync", "recovery.record-remove"] {
        let dir = tempfile::tempdir().unwrap();
        let source = store(&dir.path().join("source"));
        let destination = store(&dir.path().join("destination"));
        let (image, _) = seed(&source, SOURCE);
        let target = LocalRef::new(DESTINATION).unwrap();
        fsutil::fail_once(point, libc::EIO);

        let error = copy(&source, &destination, SOURCE, DESTINATION, &real_skopeo()).unwrap_err();
        let Error::Recovery {
            record_path,
            reference,
            phase,
            change: Some(NamespaceChange::RefPublished),
            source: cause,
            ..
        } = error
        else {
            panic!("expected visible publication at {point}: {error}");
        };
        assert_eq!(reference.as_ref(), Some(&target));
        assert_eq!(record_path, destination.layout.pending_mutation());
        match (point, *cause) {
            (
                "ref.destination-sync",
                Error::Durability {
                    change: NamespaceChange::RefPublished,
                    path,
                    source,
                    ..
                },
            ) => {
                assert_eq!(phase, "intent");
                assert_eq!(path, destination.layout.ref_entry(&target));
                assert_eq!(source.raw_os_error(), Some(libc::EIO));
            }
            (
                "recovery.record-remove",
                Error::Io {
                    operation,
                    path,
                    source,
                },
            ) => {
                assert_eq!(phase, "complete");
                assert_eq!(operation, point);
                assert_eq!(path, record_path);
                assert_eq!(source.raw_os_error(), Some(libc::EIO));
            }
            (_, cause) => panic!("unexpected cause at {point}: {cause}"),
        }

        let raw = refs::pointer_identity(&destination.layout, &target)
            .unwrap()
            .unwrap();
        assert_eq!(
            oci::single_root(&destination.layout.raw_image(&raw))
                .unwrap()
                .digest,
            image.root.digest
        );
        assert!(recovery::pending(&destination.layout).unwrap());
        fs::remove_dir_all(source.layout.root()).unwrap();
        let listed = destination.list().unwrap();
        assert!(!listed.has_errors());
        assert_eq!(listed.entries.len(), 1);
        let guard = StoreGuard::acquire(&destination.layout, Operation::Check).unwrap();
        let selected = refs::read(&guard, &target).unwrap();
        assert_eq!(selected.raw_image, destination.layout.raw_image(&raw));
        assert_eq!(selected.root.digest, image.root.digest);
        drop(guard);
        let checked = destination.check(&CheckScope::All).unwrap();
        assert!(checked.complete && !checked.has_errors(), "{checked:?}");
        assert_idle(&destination);
    }
}
