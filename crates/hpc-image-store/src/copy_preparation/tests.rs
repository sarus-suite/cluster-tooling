use super::*;
use crate::{
    LocalRef, StoreConfig, fsutil,
    locks::short_test_waits,
    mutation::{Kind, Mutation},
    recovery,
};
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::fs::symlink,
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

fn store(root: &Path) -> Store {
    Store::new(StoreConfig::new(root).unwrap())
}

fn initialized(root: &Path) -> Store {
    let handle = store(root);
    handle.initialize().unwrap();
    handle
}

#[test]
fn destination_setup_uses_the_existing_initialization_protocol() {
    let temp = tempfile::tempdir().unwrap();
    let source = initialized(&temp.path().join("source"));
    let destination = |name: &str| store(&temp.path().join(name));
    let fresh = destination("fresh");
    let empty = destination("empty");
    fs::create_dir(empty.config().root()).unwrap();
    let interrupted = destination("interrupted");
    fsutil::fail_once("initialization.marker-durable", libc::EIO);
    assert!(interrupted.initialize().is_err());
    assert!(matches!(
        interrupted.require_initialized(),
        Err(Error::InitializationIncomplete { .. })
    ));
    let existing = initialized(&temp.path().join("existing"));
    let existing_lock = LockIdentity::inspect(&existing.layout.store_lock()).unwrap();
    for destination in [&fresh, &empty, &interrupted, &existing] {
        let prepared = prepare(&source, destination).unwrap();
        assert_eq!(
            prepared.source_guard.layout().root(),
            source.config().root()
        );
        assert_eq!(
            prepared.destination_guard.layout().root(),
            destination.config().root()
        );
        assert_eq!(
            prepared.canonical_source,
            fs::canonicalize(source.config().root()).unwrap()
        );
        assert!(prepared.source_guard.require_exclusive().is_err());
        prepared.destination_guard.require_exclusive().unwrap();
        drop(prepared);
        destination.require_initialized().unwrap();
        assert!(!recovery::pending(&destination.layout).unwrap());
    }
    assert_eq!(
        LockIdentity::inspect(&existing.layout.store_lock()).unwrap(),
        existing_lock
    );
}

#[test]
fn invalid_setup_is_preserved() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let source = initialized(&root.join("source"));
    let absent = store(&root.join("absent"));
    let untouched = store(&root.join("untouched"));
    assert!(
        matches!(prepare(&absent, &untouched), Err(Error::MissingStore(path)) if path == absent.config().root())
    );
    assert!(!absent.config().root().exists());
    fsutil::fail_once("initialization.marker-durable", libc::EIO);
    assert!(absent.initialize().is_err());
    assert!(
        matches!(prepare(&absent, &untouched), Err(Error::InitializationIncomplete { path }) if path == absent.config().root())
    );
    assert!(absent.layout.initialization_pending().exists());
    assert!(!untouched.config().root().exists());

    let no_parent = store(&root.join("missing/child"));
    assert!(
        matches!(prepare(&source, &no_parent), Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound)
    );
    assert!(!root.join("missing").exists());

    let unexpected = store(&root.join("unexpected"));
    fs::create_dir(unexpected.config().root()).unwrap();
    let entry = unexpected.config().root().join("unknown");
    fs::write(&entry, "preserve").unwrap();
    assert!(
        matches!(prepare(&source, &unexpected), Err(Error::InvalidStore { path, .. }) if path == entry)
    );
    assert_eq!(fs::read_to_string(entry).unwrap(), "preserve");
    assert!(!unexpected.layout.store_lock().exists());

    let unsupported = initialized(&root.join("unsupported"));
    let marker = br#"{"version":99}"#;
    fs::write(unsupported.layout.marker(), marker).unwrap();
    assert!(matches!(
        prepare(&source, &unsupported),
        Err(Error::UnsupportedVersion { version: 99, .. })
    ));
    assert_eq!(fs::read(unsupported.layout.marker()).unwrap(), marker);

    let linked_root = store(&root.join("linked-root"));
    symlink(source.config().root(), linked_root.config().root()).unwrap();
    assert!(
        matches!(prepare(&source, &linked_root), Err(Error::InvalidStore { path, .. }) if path == linked_root.config().root())
    );
    let linked_lock = initialized(&root.join("linked-lock"));
    fs::remove_file(linked_lock.layout.store_lock()).unwrap();
    symlink(source.layout.store_lock(), linked_lock.layout.store_lock()).unwrap();
    assert!(
        matches!(prepare(&linked_lock, &source), Err(Error::Io { path, source, .. })
        if path == linked_lock.layout.store_lock() && source.raw_os_error() == Some(libc::ELOOP))
    );
}

#[test]
fn rejects_canonical_root_and_hard_link_aliases() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let source = initialized(&root.join("source"));
    let other = initialized(&root.join("other"));
    let alias = store(&root.join("other/../source"));
    fs::remove_file(other.layout.store_lock()).unwrap();
    fs::hard_link(source.layout.store_lock(), other.layout.store_lock()).unwrap();

    for destination in [&alias, &other] {
        assert!(matches!(
            prepare(&source, destination),
            Err(Error::SameCopyStore { source_store, destination_store })
                if source_store.as_os_str() == source.config().root().as_os_str()
                    && destination_store.as_os_str() == destination.config().root().as_os_str()
        ));
    }
}

fn abandon_acquisition(store: &Store) -> PathBuf {
    let guard = store.prepare(Operation::Import).unwrap();
    let reference = LocalRef::new("test/copy:abandoned").unwrap();
    let mutation = Mutation::begin(&guard, &reference, Kind::Import).unwrap();
    mutation.stage().unwrap().layout_path()
}

#[test]
fn recovers_source_and_destination_in_both_orders() {
    let temp = tempfile::tempdir().unwrap();
    let a = initialized(&temp.path().join("a"));
    let b = initialized(&temp.path().join("b"));
    for (source, destination) in [(&a, &b), (&b, &a)] {
        let source_stage = abandon_acquisition(source);
        let destination_stage = abandon_acquisition(destination);
        let prepared = prepare(source, destination).unwrap();
        assert_eq!(
            prepared.source_guard.layout().root(),
            source.config().root()
        );
        assert_eq!(
            prepared.destination_guard.layout().root(),
            destination.config().root()
        );
        assert!(!recovery::pending(&source.layout).unwrap());
        assert!(!recovery::pending(&destination.layout).unwrap());
        assert!(!source_stage.exists());
        assert!(!destination_stage.exists());
    }
}

#[test]
#[ignore = "subprocess helper"]
fn worker() {
    let source = store(Path::new(
        &std::env::var_os("HPC_COPY_TEST_SOURCE").unwrap(),
    ));
    let destination = store(Path::new(
        &std::env::var_os("HPC_COPY_TEST_DESTINATION").unwrap(),
    ));
    let scenario = std::env::var("HPC_COPY_TEST_SCENARIO").unwrap();
    let _wait_policy = short_test_waits();
    fsutil::pause_once(match scenario.as_str() {
        "bootstrap" => "initialization.scaffolding",
        "recovery-exclusive" => "recovery.reader-released",
        "recovery-shared" => "recovery.reader-retry",
        _ => "copy-preparation.first-prepared",
    });
    let result = prepare(&source, &destination);
    match scenario.as_str() {
        "bootstrap" => assert!(result.is_ok()),
        "timeout" => {
            let second = if fs::canonicalize(source.config().root()).unwrap()
                < fs::canonicalize(destination.config().root()).unwrap()
            {
                &destination
            } else {
                &source
            };
            assert!(
                matches!(result, Err(Error::LockTimeout { path, .. }) if path == second.layout.store_lock())
            );
        }
        "identity" => assert!(
            matches!(result, Err(Error::LockIdentityChanged { path }) if path == destination.layout.store_lock())
        ),
        "recovery-exclusive" | "recovery-shared" => {
            assert!(
                matches!(result, Err(Error::LockIdentityChanged { path }) if path == source.layout.store_lock())
            );
        }
        _ => panic!("unknown copy preparation scenario"),
    }
    // Stay alive after preparation so the parent can check that RAII released locks.
    println!("COPY_PREPARATION_CHECKED");
    std::io::stdout().flush().unwrap();
    let mut line = String::new();
    assert!(std::io::stdin().read_line(&mut line).unwrap() > 0);
}

struct Worker {
    child: Child,
    events: Receiver<String>,
}

impl Worker {
    fn start(source: &Store, destination: &Store, scenario: &str) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "copy_preparation::tests::worker",
                "--nocapture",
            ])
            .env("HPC_COPY_TEST_SOURCE", source.config().root())
            .env("HPC_COPY_TEST_DESTINATION", destination.config().root())
            .env("HPC_COPY_TEST_SCENARIO", scenario)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = child.stdout.take().unwrap();
        let (send, events) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                if send.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        let worker = Self { child, events };
        worker.wait_for("PUBLICATION_PAUSED");
        worker
    }

    fn wait_for(&self, event: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let line = self
                .events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("copy preparation worker did not reach checkpoint");
            if line.contains(event) {
                return;
            }
        }
    }

    fn proceed(&mut self) {
        writeln!(self.child.stdin.as_mut().unwrap()).unwrap();
    }

    fn finish(mut self) {
        self.proceed();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success());
                return;
            }
            assert!(
                Instant::now() < deadline,
                "copy preparation worker did not exit"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn source_is_unlocked_during_destination_bootstrap() {
    let temp = tempfile::tempdir().unwrap();
    let source = initialized(&temp.path().join("source"));
    let destination = store(&temp.path().join("destination"));
    let mut worker = Worker::start(&source, &destination, "bootstrap");
    let _wait_policy = short_test_waits();
    drop(StoreGuard::acquire(&source.layout, Operation::Remove).unwrap());
    worker.proceed();
    worker.wait_for("COPY_PREPARATION_CHECKED");
    worker.finish();
}

#[test]
fn acquires_first_by_canonical_order_and_releases_it_on_second_lock_timeout() {
    let temp = tempfile::tempdir().unwrap();
    let a = initialized(&temp.path().join("a"));
    let b = initialized(&temp.path().join("b"));
    // The configured source sorts after b, but its canonical path sorts before b.
    let alias_a = store(&temp.path().join("b/../a"));
    let _wait_policy = short_test_waits();
    for (source, destination, first_mode) in [
        (&alias_a, &b, Operation::CopySource),
        (&b, &alias_a, Operation::CopyDestination),
    ] {
        let mut worker = Worker::start(source, destination, "timeout");
        let first = StoreGuard::acquire(&a.layout, Operation::Check);
        if matches!(first_mode, Operation::CopySource) {
            drop(first.unwrap());
        } else {
            assert!(
                matches!(first, Err(Error::LockTimeout { path, .. }) if path == a.layout.store_lock())
            );
        }
        assert!(matches!(StoreGuard::acquire(&a.layout, Operation::Remove),
            Err(Error::LockTimeout { path, .. }) if path == a.layout.store_lock()));
        let second = StoreGuard::acquire(&b.layout, Operation::Remove).unwrap();
        worker.proceed();
        worker.wait_for("COPY_PREPARATION_CHECKED");
        drop(StoreGuard::acquire(&a.layout, Operation::Remove).unwrap());
        for store in [&a, &b] {
            assert!(!recovery::pending(&store.layout).unwrap());
        }
        drop(second);
        worker.finish();
    }
}

#[test]
fn rejects_reopened_lock_identity_before_waiting() {
    for scenario in ["identity", "recovery-exclusive", "recovery-shared"] {
        let temp = tempfile::tempdir().unwrap();
        let source = initialized(&temp.path().join("a"));
        let destination = initialized(&temp.path().join("b"));
        let changed = if scenario == "identity" {
            &destination
        } else {
            abandon_acquisition(&source);
            &source
        };
        let mut worker = Worker::start(&source, &destination, scenario);
        let lock = changed.layout.store_lock();
        // Keep the original inode so it cannot be reused for the replacement.
        fs::rename(&lock, lock.with_extension("old")).unwrap();
        fs::File::create(lock).unwrap();
        let _wait_policy = short_test_waits();
        let wrong_lock = StoreGuard::acquire(&changed.layout, Operation::Remove).unwrap();
        worker.proceed();
        worker.wait_for("COPY_PREPARATION_CHECKED");
        drop(wrong_lock);
        worker.finish();
    }
}
