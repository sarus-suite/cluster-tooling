use crate::{
    Acquisition, Error, LocalRef, RefMetadata, Sha256Digest, Store, StoreConfig, StoreMetadata,
    layout::{DIRECTORIES, INIT_PENDING, INIT_TEMP},
    locks::{Mode, Operation},
};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant},
};

fn store(path: &Path) -> Store {
    Store::new(StoreConfig::new(path).unwrap())
}
fn digest() -> Sha256Digest {
    Sha256Digest::new(format!("sha256:{}", "a".repeat(64))).unwrap()
}
fn initialize(path: &Path) {
    drop(store(path).prepare(Operation::Import).unwrap());
}

#[test]
fn local_name_grammar_and_boundaries() {
    for value in [
        "analysis/tool:release",
        "a.b/c__d/e---f:Release_1.2",
        "sha256:latest",
        "a:_",
        "host:5000/a:t",
        "Registry.EXAMPLE:05000/team/tool:Release_1",
    ] {
        let reference = LocalRef::new(value).unwrap();
        assert_eq!(reference.to_string(), value);
        assert_eq!(format!("{}:{}", reference.name(), reference.tag()), value);
    }
    for value in [
        "",
        "a",
        "a:",
        ":tag",
        "/a:tag",
        "a//b:tag",
        "../a:tag",
        "a/../b:tag",
        "a/./b:tag",
        "a\\b:tag",
        "a:..",
        "a:.",
        "A:tag",
        "a___b:tag",
        "a..b:tag",
        "a-:tag",
        "a: white",
        "a:é",
        "a:t@sha256:abc",
        "docker://a:t",
        "a:t\n",
    ] {
        assert!(LocalRef::new(value).is_err(), "accepted {value:?}");
    }
    assert!(LocalRef::new(format!("{}:{}", "a".repeat(255), "T".repeat(128))).is_ok());
    assert!(LocalRef::new(format!("{}:t", "a".repeat(256))).is_err());
    assert!(LocalRef::new(format!("a:{}", "T".repeat(129))).is_err());
    for hex in ["a".repeat(64), "A".repeat(64)] {
        assert!(LocalRef::new(format!("sha256:{hex}")).is_err());
    }
}

#[test]
fn encoding_is_canonical_reversible_and_bounded() {
    for value in [
        "a:t".to_string(),
        "a:tag".to_string(),
        "a/tag:t".to_string(),
        format!("{}:{}", "a".repeat(255), "Z".repeat(128)),
    ] {
        let reference = LocalRef::new(value).unwrap();
        let encoded = reference.encoded_path();
        assert!(
            encoded
                .components()
                .all(|part| part.as_os_str().len() <= 120)
        );
        assert_eq!(LocalRef::from_encoded_path(&encoded).unwrap(), reference);
    }
    for value in [
        "",
        "/613a74",
        "../613a74",
        "./613a74",
        "613a74/",
        "613A74",
        "613a7",
        "61/3a74",
        "ff",
        "613a74//",
    ] {
        assert!(
            LocalRef::from_encoded_path(Path::new(value)).is_err(),
            "accepted {value:?}"
        );
    }
    let short = LocalRef::new(format!("{}:t", "a".repeat(58))).unwrap();
    let long = LocalRef::new(format!("{}:tag", "a".repeat(58))).unwrap();
    assert!(long.encoded_path().starts_with(short.encoded_path()));
    let temporary = tempfile::tempdir().unwrap();
    let handle = store(temporary.path());
    let _guard = handle.prepare(Operation::Import).unwrap();
    assert_ne!(
        handle.layout.ref_entry(&short),
        handle.layout.ref_entry(&long)
    );
}

#[test]
fn digests_and_deserialization_validate_inputs() {
    let valid = digest();
    assert_eq!(valid.hex(), "a".repeat(64));
    assert_eq!(
        serde_json::from_str::<Sha256Digest>(&serde_json::to_string(&valid).unwrap()).unwrap(),
        valid
    );
    for value in [
        "sha256:a".to_string(),
        format!("sha512:{}", "a".repeat(64)),
        format!("sha256:{}", "A".repeat(64)),
        format!("sha256:{}", "g".repeat(64)),
    ] {
        assert!(Sha256Digest::new(&value).is_err());
        assert!(
            serde_json::from_str::<Sha256Digest>(&serde_json::to_string(&value).unwrap()).is_err()
        );
    }
    assert!(serde_json::from_str::<LocalRef>("\"../a:tag\"").is_err());
}

#[test]
fn metadata_round_trips_and_checks_versions() {
    let reference = RefMetadata::new(LocalRef::new("a:t").unwrap(), digest());
    assert_eq!(
        RefMetadata::from_json(&serde_json::to_vec(&reference).unwrap()).unwrap(),
        reference
    );
    assert_eq!(
        StoreMetadata::from_json(b"{\"version\":2}")
            .unwrap()
            .version(),
        2
    );
    for bytes in [b"{}".as_slice(), b"null", b"{", b"{\"version\":\"1\"}"] {
        assert!(StoreMetadata::from_json(bytes).is_err());
    }
    assert!(matches!(
        StoreMetadata::from_json(b"{\"version\":1}"),
        Err(Error::UnsupportedVersion { .. })
    ));
    assert!(matches!(
        RefMetadata::from_json(b"{\"version\":1}"),
        Err(Error::UnsupportedVersion { .. })
    ));
    assert!(matches!(
        RefMetadata::from_json(b"{\"version\":2}"),
        Err(Error::UnsupportedVersion { version: 2, .. })
    ));
    let mut value = serde_json::to_value(&reference).unwrap();
    value["content"]
        .as_object_mut()
        .unwrap()
        .remove("config_digest");
    assert!(RefMetadata::from_json(&serde_json::to_vec(&value).unwrap()).is_err());
    assert!(
        RefMetadata::from_json(
            b"{\"version\":1,\"local_ref\":\"../a:t\",\"stored_root\":\"sha256:no\"}"
        )
        .is_err()
    );
}

#[test]
fn image_selectors_preserve_components_and_validate_named_references() {
    use crate::ImageSelector;
    let root = digest();
    let hex_repository = "b".repeat(64);
    for (reference, name, tag) in [
        ("tool:Release_1", "tool", Some("Release_1")),
        ("tool", "tool", None),
        (hex_repository.as_str(), hex_repository.as_str(), None),
        (
            "registry.example:5000/team/tool:old",
            "registry.example:5000/team/tool",
            Some("old"),
        ),
        (
            "Registry.EXAMPLE:05000/team/tool",
            "Registry.EXAMPLE:05000/team/tool",
            None,
        ),
        ("a_b/c__d/e---f:tag", "a_b/c__d/e---f", Some("tag")),
    ] {
        let value = format!("{reference}@{root}");
        let selected = ImageSelector::new(&value).unwrap();
        assert_eq!(selected.as_str(), value);
        assert_eq!(selected.to_string(), value);
        assert_eq!(selected.reference(), reference);
        assert_eq!(selected.name(), name);
        assert_eq!(selected.tag(), tag);
        assert_eq!(selected.digest(), Some(&root));
        assert_eq!(selected, value.parse().unwrap());
        if tag.is_some() {
            let local = LocalRef::new(reference).unwrap();
            let tagged = ImageSelector::from(local.clone());
            assert_eq!(tagged, ImageSelector::new(reference).unwrap());
            assert_eq!(tagged.name(), local.name());
            assert_eq!(tagged.tag(), Some(local.tag()));
            assert_eq!(tagged.digest(), None);
            assert_eq!(
                LocalRef::from_encoded_path(&local.encoded_path()).unwrap(),
                local
            );
        }
        assert!(LocalRef::new(value).is_err());
    }
    for invalid in [
        "".to_owned(),
        "tool".into(),
        "a".repeat(64),
        root.to_string(),
        format!("sha256:{}", "A".repeat(64)),
        format!("@{root}"),
        format!("tool:@{root}"),
        format!("tool@@{root}"),
        format!("tool@{root}@{root}"),
        "tool@sha256:abc".into(),
        format!("tool@sha512:{}", "a".repeat(128)),
        format!("tool@sha256:{}", "A".repeat(64)),
        format!("tool:tag@{root}suffix"),
        "docker://tool:tag".into(),
        "[vfs@/tmp]tool:tag".into(),
        "host:port/tool:tag".into(),
        "host:/tool:tag".into(),
        "host..example/tool:tag".into(),
        "Upper/Upper:tag".into(),
        "host:5000/../tool:tag".into(),
        "host:5000/tool".into(),
        "host:5000//tool:tag".into(),
        "a:tag\n".into(),
    ] {
        assert!(
            ImageSelector::new(&invalid).is_err(),
            "accepted {invalid:?}"
        );
    }
    assert!(ImageSelector::new(format!("{}@{root}", "a".repeat(255))).is_ok());
    assert!(ImageSelector::new(format!("{}@{root}", "a".repeat(256))).is_err());
    assert!(ImageSelector::new(format!("a:{}@{root}", "t".repeat(128))).is_ok());
    assert!(ImageSelector::new(format!("a:{}@{root}", "t".repeat(129))).is_err());
}

#[test]
fn selector_digest_reservation_preserves_valid_sha256_repository_tags() {
    use crate::ImageSelector;
    for tag in [
        "latest".to_owned(),
        "g".repeat(64),
        "a".repeat(63),
        "a".repeat(65),
    ] {
        let value = format!("sha256:{tag}");
        let reference = LocalRef::new(&value).unwrap();
        assert_eq!(
            ImageSelector::new(value).unwrap(),
            ImageSelector::from(reference)
        );
    }
    for tag in ["a".repeat(64), "A".repeat(64), "aB".repeat(32)] {
        let value = format!("sha256:{tag}");
        assert!(LocalRef::new(&value).is_err());
        assert!(ImageSelector::new(&value).is_err());
    }
}

#[test]
fn handle_and_noninitializing_operations_do_not_initialize() {
    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("missing");
    let handle = store(&path);
    assert_eq!(handle.config().root(), path);
    for operation in [
        Operation::Export,
        Operation::Remove,
        Operation::Check,
        Operation::Exists,
    ] {
        assert!(matches!(
            handle.prepare(operation),
            Err(Error::MissingStore(_))
        ));
        assert!(!path.exists());
    }
    fs::create_dir(&path).unwrap();
    assert!(handle.prepare(Operation::Check).is_err());
    assert_eq!(fs::read_dir(&path).unwrap().count(), 0);
    assert!(StoreConfig::new("").is_err());
}

#[test]
fn initialization_is_repeatable_and_preserves_permissions_and_lock_identity() {
    let temporary = tempfile::tempdir().unwrap();
    fs::create_dir(temporary.path().join("parents")).unwrap();
    let path = temporary.path().join("parents/store");
    initialize(&path);
    for directory in DIRECTORIES {
        assert_eq!(
            fs::metadata(path.join(directory))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
    for file in ["store.json", "locks/store.lock"] {
        assert_eq!(
            fs::metadata(path.join(file)).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let lock = path.join("locks/store.lock");
    let inode = fs::metadata(&lock).unwrap().ino();
    fs::set_permissions(&lock, fs::Permissions::from_mode(0o640)).unwrap();
    initialize(&path);
    assert_eq!(fs::metadata(&lock).unwrap().ino(), inode);
    assert_eq!(
        fs::metadata(&lock).unwrap().permissions().mode() & 0o777,
        0o640
    );
}

#[test]
fn interrupted_scaffolding_can_resume() {
    for count in 0..=DIRECTORIES.len() {
        let temporary = tempfile::tempdir().unwrap();
        for directory in &DIRECTORIES[..count] {
            fs::create_dir_all(temporary.path().join(directory)).unwrap();
        }
        fs::write(temporary.path().join(INIT_TEMP), b"partial JSON").unwrap();
        initialize(temporary.path());
        assert!(!temporary.path().join(INIT_TEMP).exists());
    }
}

#[test]
fn foreign_unsupported_and_incompatible_stores_are_rejected() {
    for operation in [Operation::Import, Operation::Pull, Operation::List] {
        let temporary = tempfile::tempdir().unwrap();
        fs::write(temporary.path().join("foreign"), b"keep").unwrap();
        assert!(store(temporary.path()).prepare(operation).is_err());
        assert!(!temporary.path().join("locks").exists());
        assert_eq!(fs::read(temporary.path().join("foreign")).unwrap(), b"keep");
        for entry in [
            "refs/image",
            "blobs/sha256/object",
            "raw_images/data",
            "tmp/acquisition",
            "locks/refs/ref.lock",
        ] {
            let temporary = tempfile::tempdir().unwrap();
            let path = temporary.path().join(entry);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"keep").unwrap();
            assert!(
                store(temporary.path()).prepare(operation).is_err(),
                "adopted {entry}"
            );
            assert_eq!(fs::read(&path).unwrap(), b"keep");
        }
        let temporary = tempfile::tempdir().unwrap();
        fs::write(temporary.path().join("store.json"), b"{\"version\":99}").unwrap();
        assert!(matches!(
            store(temporary.path()).prepare(operation),
            Err(Error::UnsupportedVersion { .. })
        ));
        assert!(!temporary.path().join("locks").exists());
        for entry in ["blobs", "locks", INIT_TEMP] {
            let temporary = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            symlink(outside.path(), temporary.path().join(entry)).unwrap();
            assert!(store(temporary.path()).prepare(operation).is_err());
            assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
        }
    }
}

#[test]
fn reads_reject_missing_markers_and_symlinked_locks() {
    let temporary = tempfile::tempdir().unwrap();
    initialize(temporary.path());
    fs::remove_file(temporary.path().join("store.json")).unwrap();
    assert!(matches!(
        store(temporary.path()).prepare(Operation::Check),
        Err(Error::MissingStore(_))
    ));
    let temporary = tempfile::tempdir().unwrap();
    initialize(temporary.path());
    let path = temporary.path().join("locks/store.lock");
    fs::remove_file(&path).unwrap();
    symlink(temporary.path().join("store.json"), &path).unwrap();
    assert!(store(temporary.path()).prepare(Operation::List).is_err());
}

#[test]
fn initialized_stores_are_not_repaired() {
    let temporary = tempfile::tempdir().unwrap();
    initialize(temporary.path());
    fs::remove_dir(temporary.path().join("raw_images")).unwrap();
    assert!(store(temporary.path()).prepare(Operation::Import).is_err());
    assert!(!temporary.path().join("raw_images").exists());
}

#[test]
fn operation_matrix_is_explicit() {
    for operation in [Operation::Import, Operation::Pull] {
        assert_eq!(operation.store_mode(), Mode::Exclusive);
        assert!(operation.initializes());
    }
    for operation in [
        Operation::Export,
        Operation::Check,
        Operation::Exists,
        Operation::Resolve,
        Operation::CopySource,
    ] {
        assert_eq!(operation.store_mode(), Mode::Shared);
        assert!(!operation.initializes());
    }
    assert_eq!(Operation::List.store_mode(), Mode::Shared);
    assert!(Operation::List.initializes());
    assert_eq!(Operation::Remove.store_mode(), Mode::Exclusive);
    assert!(!Operation::Remove.initializes());
    assert_eq!(Operation::CopyDestination.store_mode(), Mode::Exclusive);
    assert!(!Operation::CopyDestination.initializes());
}

#[test]
fn explicit_store_initialization_is_idempotent_and_separate_from_validation() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("store");
    let handle = store(&root);

    assert!(matches!(
        handle.require_initialized(),
        Err(Error::MissingStore(path)) if path == root
    ));
    handle.initialize().unwrap();
    handle.require_initialized().unwrap();
    handle.initialize().unwrap();
    handle.require_initialized().unwrap();
}

// Exercise the actual internal API in a fresh process, without exposing a
// testing command in the development executable.
#[test]
#[ignore = "subprocess helper"]
fn lock_worker() {
    let handle = store(Path::new(&std::env::var("HPC_STORE_TEST_ROOT").unwrap()));
    let action = std::env::var("HPC_STORE_TEST_OPERATION").unwrap();
    println!("WORKER_ATTEMPT");
    std::io::stdout().flush().unwrap();
    wait_for_instruction();
    if matches!(
        action.as_str(),
        "initialize" | "initialize-pull" | "initialize-list"
    ) {
        if action == "initialize-list" {
            assert_empty_list(&handle);
        } else {
            let operation = if action == "initialize-pull" {
                Operation::Pull
            } else {
                Operation::Import
            };
            drop(handle.prepare(operation).unwrap());
        }
        worker_ready();
        wait_for_instruction();
        return;
    }
    if matches!(
        action.as_str(),
        "list-revalidate-released" | "list-revalidate-retry"
    ) {
        crate::fsutil::pause_once(if action == "list-revalidate-released" {
            "initialization.operation-released"
        } else {
            "initialization.operation-retry"
        });
        assert!(matches!(
            handle.list(),
            Err(Error::UnsupportedVersion {
                kind: "store",
                version: 99
            })
        ));
        worker_ready();
        wait_for_instruction();
        return;
    }
    if action == "check-incomplete" {
        assert!(matches!(
            handle.prepare(Operation::Check),
            Err(Error::InitializationIncomplete { .. })
        ));
        worker_ready();
        wait_for_instruction();
        return;
    }
    if action == "permissions" {
        permission_cases();
        worker_ready();
        wait_for_instruction();
        return;
    }
    let pause = match action.as_str() {
        "bootstrap" => Some("initialization.scaffolding"),
        "pause-root" => Some("initialization.root-created"),
        "pause-lock" => Some("initialization.lock-created"),
        "pause-parent" => Some("initialization.parent-synced"),
        "pause-marker" => Some("initialization.marker-renamed"),
        "pause-pending-file" => Some("initialization.pending-file-sync"),
        "pause-pending" => Some("initialization.pending-durable"),
        "pause-marker-durable" => Some("initialization.marker-durable"),
        "pause-pending-removed" => Some("initialization.pending-removed"),
        "pause-setup-released" => Some("initialization.operation-released"),
        "pause-setup-retry" => Some("initialization.operation-retry"),
        _ => None,
    };
    if let Some(point) = pause {
        crate::fsutil::pause_once(point);
        assert_empty_list(&handle);
        return;
    }
    let operation = match action.as_str() {
        "import" => Operation::Import,
        "pull" => Operation::Pull,
        "remove" => Operation::Remove,
        "export" => Operation::Export,
        "list" => Operation::List,
        "check" => Operation::Check,
        "exists" => Operation::Exists,
        _ => panic!("unknown worker operation"),
    };
    let guard = handle.prepare(operation).unwrap();
    worker_ready();
    wait_for_instruction();
    drop(guard);
}

fn worker_ready() {
    println!("WORKER_READY");
    std::io::stdout().flush().unwrap();
}

fn wait_for_instruction() {
    let mut instruction = String::new();
    assert!(std::io::stdin().read_line(&mut instruction).unwrap() > 0);
}

struct Worker {
    child: Child,
    events: Receiver<String>,
}
impl Worker {
    fn start(root: &Path, operation: &str, reference: Option<&str>) -> Self {
        let mut worker = Self::start_paused(root, operation, reference);
        worker.begin();
        worker
    }

    fn start_paused(root: &Path, operation: &str, reference: Option<&str>) -> Self {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--ignored", "--exact", "tests::lock_worker", "--nocapture"])
            .env("HPC_STORE_TEST_ROOT", root)
            .env("HPC_STORE_TEST_OPERATION", operation)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        if let Some(reference) = reference {
            command.env("HPC_STORE_TEST_REF", reference);
        }
        if operation == "permissions" && unsafe { libc::geteuid() } == 0 {
            use std::os::unix::process::CommandExt;
            command.gid(65534).uid(65534);
        }
        let mut child = command.spawn().unwrap();
        let output = child.stdout.take().unwrap();
        let (sender, events) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                if sender.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        let worker = Self { child, events };
        worker.wait_for("WORKER_ATTEMPT");
        worker
    }
    fn begin(&mut self) {
        writeln!(self.child.stdin.as_mut().unwrap()).unwrap();
    }
    fn wait_for(&self, event: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let line = self
                .events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("worker did not reach expected state");
            if line.contains(event) {
                break;
            }
        }
    }
    fn assert_blocked(&self) {
        assert!(
            matches!(
                self.events.recv_timeout(Duration::from_millis(150)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "worker unexpectedly progressed"
        );
    }
    fn release(&mut self) {
        writeln!(self.child.stdin.as_mut().unwrap()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success());
                break;
            }
            assert!(Instant::now() < deadline, "worker did not exit");
            std::thread::sleep(Duration::from_millis(10));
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
fn separate_processes_obey_the_lock_matrix() {
    let cases = [
        ("export", "check", Some("a:t"), false),
        ("list", "export", Some("a:t"), false),
        ("exists", "list", None, false),
        ("pull", "check", None, true),
        ("remove", "import", Some("b:t"), true),
        ("import", "export", Some("a:t"), true),
        ("pull", "remove", Some("a:t"), true),
        ("check", "import", Some("a:t"), true),
        ("import", "pull", Some("b:t"), true),
        ("remove", "remove", None, true),
        ("export", "remove", None, true),
        ("remove", "check", Some("a:t"), true),
    ];
    for (first, second, second_ref, blocked) in cases {
        let temporary = tempfile::tempdir().unwrap();
        initialize(temporary.path());
        let mut holder = Worker::start(temporary.path(), first, Some("a:t"));
        holder.wait_for("WORKER_READY");
        let mut contender = Worker::start(temporary.path(), second, second_ref);
        if blocked {
            contender.assert_blocked();
        } else {
            contender.wait_for("WORKER_READY");
        }
        holder.release();
        if blocked {
            contender.wait_for("WORKER_READY");
        }
        contender.release();
    }
}

#[test]
fn concurrent_initialization_and_termination_release_locks() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("store");
    let mut workers: Vec<_> = (0..6)
        .map(|index| {
            Worker::start_paused(
                &root,
                match index % 3 {
                    0 => "initialize",
                    1 => "initialize-pull",
                    _ => "initialize-list",
                },
                None,
            )
        })
        .collect();
    for worker in &mut workers {
        worker.begin();
    }
    for worker in &mut workers {
        worker.wait_for("WORKER_READY");
        worker.release();
    }
    let mut holder = Worker::start(&root, "import", Some("a:t"));
    holder.wait_for("WORKER_READY");
    let mut contender = Worker::start(&root, "remove", Some("a:t"));
    contender.assert_blocked();
    holder.child.kill().unwrap();
    holder.child.wait().unwrap();
    contender.wait_for("WORKER_READY");
    contender.release();
    let handle = store(&root);
    let lock = handle.layout.store_lock();
    let inode = fs::metadata(&lock).unwrap().ino();
    let guard = handle.prepare(Operation::Remove).unwrap();
    drop(guard);
    assert_eq!(fs::metadata(lock).unwrap().ino(), inode);
}

#[test]
fn killed_bootstrap_can_be_resumed_without_replacing_its_lock() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("store");
    let mut bootstrap = Worker::start(&root, "bootstrap", None);
    bootstrap.wait_for("PUBLICATION_PAUSED");
    let lock = root.join("locks/store.lock");
    let inode = fs::metadata(&lock).unwrap().ino();
    let mut initializer = Worker::start(&root, "initialize", None);
    initializer.assert_blocked();
    bootstrap.child.kill().unwrap();
    bootstrap.child.wait().unwrap();
    initializer.wait_for("WORKER_READY");
    initializer.release();
    assert_eq!(fs::metadata(lock).unwrap().ino(), inode);
    assert!(root.join("store.json").is_file());
    assert!(!root.join(INIT_TEMP).exists());
}

#[test]
fn missing_parent_is_rejected_without_creating_ancestors() {
    let temporary = tempfile::tempdir().unwrap();
    let parent = temporary.path().join("missing/deeper");
    for operation in [Operation::Import, Operation::Pull, Operation::List] {
        assert!(store(&parent.join("store")).prepare(operation).is_err());
    }
    assert_eq!(fs::read_dir(temporary.path()).unwrap().count(), 0);
}

#[test]
fn obsolete_setup_artifacts_are_rejected_without_changes() {
    for operation in [Operation::Import, Operation::Pull, Operation::List] {
        for name in [
            ".store-bootstrap.json",
            ".store-bootstrap-abcdefghijkl",
            ".store-chain-abcdefghijkl",
        ] {
            let temporary = tempfile::tempdir().unwrap();
            let path = temporary.path().join(name);
            fs::write(&path, b"obsolete data").unwrap();
            assert!(matches!(
                store(temporary.path()).prepare(operation),
                Err(Error::InvalidStore { .. })
            ));
            assert_eq!(fs::read(path).unwrap(), b"obsolete data");
            assert_eq!(fs::read_dir(temporary.path()).unwrap().count(), 1);
        }
    }
}

#[test]
fn initialization_syncs_only_the_root_and_its_immediate_parent_in_order() {
    use crate::initialization::take_events;
    for existing in [false, true] {
        let temporary = tempfile::tempdir().unwrap();
        let parent = temporary.path().join("prepared");
        fs::create_dir(&parent).unwrap();
        let root = parent.join("store");
        if existing {
            fs::create_dir(&root).unwrap();
        }
        take_events();
        initialize(&root);
        let events = take_events();
        let mut expected = vec![
            ("temporary-marker-sync", root.join(INIT_TEMP)),
            ("lock-sync", root.join("locks/store.lock")),
            ("pending-file-sync", root.join(INIT_PENDING)),
        ];
        expected.extend(
            DIRECTORIES
                .iter()
                .rev()
                .map(|name| ("directory-sync", root.join(name))),
        );
        expected.extend([
            ("directory-sync", root.clone()),
            ("directory-sync", parent),
            ("marker-renamed", root.join("store.json")),
            ("directory-sync", root.clone()),
            ("pending-removed", root.join(INIT_PENDING)),
            ("directory-sync", root.clone()),
        ]);
        assert_eq!(events, expected);
        for name in ["blobs/sha256", "refs", "raw_images", "tmp"] {
            assert_eq!(fs::read_dir(root.join(name)).unwrap().count(), 0);
        }
        assert!(!root.join(INIT_PENDING).exists());
        initialize(&root);
        assert!(take_events().is_empty());
        drop(store(&root).prepare(Operation::List).unwrap());
        assert!(take_events().is_empty());
    }
}

#[test]
fn final_sync_failure_remains_a_failure_until_the_fault_clears() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("store");
    crate::fsutil::fail_persistently("initialization.final-root-sync", libc::EIO);
    for operation in [Operation::List, Operation::Import, Operation::Pull] {
        assert!(matches!(store(&root).prepare(operation),
            Err(Error::InitializationDurability { path, source })
                if path == root && source.raw_os_error() == Some(libc::EIO)));
        assert!(root.join("store.json").is_file());
        assert!(root.join(INIT_PENDING).is_file());
    }
    let inode = fs::metadata(root.join("locks/store.lock")).unwrap().ino();
    crate::fsutil::fail_persistently("initialization.marker-sync", libc::EIO);
    for operation in [Operation::List, Operation::Import, Operation::Pull] {
        assert!(matches!(store(&root).prepare(operation),
            Err(Error::InitializationDurability { path, .. }) if path == root.join("store.json")));
    }
    crate::fsutil::clear_failure();
    assert_empty_list(&store(&root));
    assert!(!root.join(INIT_PENDING).exists());
    assert_eq!(
        fs::metadata(root.join("locks/store.lock")).unwrap().ino(),
        inode
    );
}

#[test]
fn parent_sync_failure_preserves_retryable_setup_and_never_publishes_a_marker() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("store");
    crate::fsutil::fail_persistently("initialization.parent-sync", libc::EIO);
    for _ in 0..2 {
        assert!(
            matches!(store(&root).prepare(Operation::Import), Err(Error::Io { path, .. }) if path == temporary.path())
        );
        assert!(!root.join("store.json").exists());
        assert!(root.join(INIT_TEMP).is_file());
    }
    let root_inode = fs::metadata(&root).unwrap().ino();
    let lock_inode = fs::metadata(root.join("locks/store.lock")).unwrap().ino();
    crate::fsutil::clear_failure();
    crate::initialization::take_events();
    initialize(&root);
    let events = crate::initialization::take_events();
    let parent_sync = events
        .iter()
        .position(|(event, path)| *event == "directory-sync" && path == temporary.path())
        .unwrap();
    let publication = events
        .iter()
        .position(|(event, _)| *event == "marker-renamed")
        .unwrap();
    assert!(parent_sync < publication);
    assert_eq!(fs::metadata(&root).unwrap().ino(), root_inode);
    assert_eq!(
        fs::metadata(root.join("locks/store.lock")).unwrap().ino(),
        lock_inode
    );
}

#[test]
fn interrupted_initialization_preserves_root_and_lock_identities() {
    for action in [
        "pause-root",
        "pause-lock",
        "bootstrap",
        "pause-parent",
        "pause-marker",
        "pause-pending-file",
        "pause-pending",
        "pause-marker-durable",
        "pause-pending-removed",
    ] {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("store");
        let mut interrupted = Worker::start(&root, action, None);
        interrupted.wait_for("PUBLICATION_PAUSED");
        let root_inode = fs::metadata(&root).unwrap().ino();
        let lock = root.join("locks/store.lock");
        let lock_inode = fs::metadata(&lock).ok().map(|metadata| metadata.ino());
        interrupted.child.kill().unwrap();
        interrupted.child.wait().unwrap();
        crate::initialization::take_events();
        initialize(&root);
        let events = crate::initialization::take_events();
        if matches!(action, "pause-marker" | "pause-marker-durable") {
            assert_eq!(
                events,
                vec![
                    ("marker-sync", root.join("store.json")),
                    ("directory-sync", root.clone()),
                    ("pending-removed", root.join(INIT_PENDING)),
                    ("directory-sync", root.clone()),
                ]
            );
        } else if action == "pause-pending-removed" {
            assert!(events.is_empty());
        } else {
            assert!(
                events
                    .iter()
                    .any(|(event, path)| *event == "directory-sync" && path == temporary.path())
            );
        }
        assert!(!root.join(INIT_PENDING).exists());
        assert_eq!(fs::metadata(&root).unwrap().ino(), root_inode);
        if let Some(inode) = lock_inode {
            assert_eq!(fs::metadata(&lock).unwrap().ino(), inode);
        }
        assert!(root.join("store.json").is_file());
    }
}

#[test]
fn initialization_permission_contract_is_verified_without_root_privileges() {
    let temporary = tempfile::tempdir().unwrap();
    let mut worker = Worker::start(temporary.path(), "permissions", None);
    worker.wait_for("WORKER_READY");
    worker.release();
}

fn permission_cases() {
    assert_ne!(
        unsafe { libc::geteuid() },
        0,
        "permission checks require an unprivileged process"
    );
    let temporary = tempfile::tempdir().unwrap();
    let parent = temporary.path().join("parent");
    fs::create_dir(&parent).unwrap();
    let marked = parent.join("marked");
    initialize(&marked);
    let unmarked = parent.join("unmarked");
    fs::create_dir(&unmarked).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o100)).unwrap();
    initialize(&marked);
    initialize(&marked);
    assert_empty_list(&store(&marked));
    assert!(matches!(store(&unmarked).prepare(Operation::Import),
        Err(Error::Io { path, source, .. }) if path == parent && source.kind() == std::io::ErrorKind::PermissionDenied));
    assert!(!unmarked.join("store.json").exists());
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
    initialize(&unmarked);
    let prepared = parent.join("prepared");
    fs::create_dir(&prepared).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o100)).unwrap();
    initialize(&prepared.join("store"));
    initialize(&prepared.join("store"));
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn format_two_uses_schema_four_and_rejects_old_stores_without_changes() {
    use crate::test_snapshot::snapshot;
    let fixture = crate::test_support::MutationFixture::new();
    let handle = &fixture.store;
    let marker = handle.layout.marker();
    assert_eq!(
        StoreMetadata::from_json(&fs::read(&marker).unwrap())
            .unwrap()
            .version(),
        2
    );
    assert_eq!(
        RefMetadata::from_json(&fs::read(fixture.original_raw.join("metadata.json")).unwrap())
            .unwrap()
            .version(),
        4
    );
    assert_eq!(
        fs::read_dir(handle.layout.root().join("locks"))
            .unwrap()
            .count(),
        1
    );
    for version in [1, 99] {
        fs::write(&marker, format!("{{\"version\":{version}}}")).unwrap();
        let before = snapshot(handle.layout.root());
        for operation in [
            Operation::Import,
            Operation::Pull,
            Operation::Remove,
            Operation::Export,
            Operation::List,
            Operation::Check,
            Operation::Exists,
        ] {
            assert!(
                matches!(handle.prepare(operation), Err(Error::UnsupportedVersion { kind: "store", version: found }) if found == version)
            );
            assert_eq!(snapshot(handle.layout.root()), before, "{operation:?}");
        }
    }
}

#[test]
fn copy_metadata_round_trips_and_rejects_a_different_provenance_digest() {
    let directory = tempfile::tempdir().unwrap();
    let source_store = fs::canonicalize(directory.path()).unwrap().join("missing");
    let requested_reference = "Registry.EXAMPLE:05000/team/tool:Release_1";
    let mut metadata = RefMetadata::new(LocalRef::new("local:tag").unwrap(), digest());
    metadata.acquisition = Acquisition::Copy {
        source_store: source_store.clone(),
        requested_reference: requested_reference.into(),
        resolved_digest: metadata.stored_root.clone(),
    };
    let mut json = serde_json::to_value(&metadata).unwrap();
    assert_eq!(json["version"], 4);
    assert_eq!(
        json["acquisition"],
        serde_json::json!({
            "kind": "copy",
            "source_store": source_store,
            "requested_reference": requested_reference,
            "resolved_digest": metadata.stored_root,
        })
    );
    assert_eq!(
        RefMetadata::from_json(&serde_json::to_vec(&json).unwrap()).unwrap(),
        metadata
    );

    json["acquisition"]["resolved_digest"] =
        serde_json::json!(format!("sha256:{}", "f".repeat(64)));
    assert!(matches!(
        RefMetadata::from_json(&serde_json::to_vec(&json).unwrap()),
        Err(Error::InvalidTransfer(reason))
            if reason == "copy provenance disagrees with the stored root"
    ));
}

#[test]
fn reading_a_schema_three_ref_rejects_and_preserves_it() {
    let fixture = crate::test_support::MutationFixture::new();
    let path = fixture.original_raw.join("metadata.json");
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    metadata["version"] = serde_json::json!(3);
    fs::write(&path, serde_json::to_vec(&metadata).unwrap()).unwrap();

    let before = crate::test_snapshot::snapshot(fixture.store.layout.root());
    let guard = fixture.store.prepare(Operation::Export).unwrap();
    assert!(matches!(
        crate::refs::read(&guard, &fixture.target),
        Err(Error::UnsupportedVersion {
            kind: "ref",
            version: 3
        })
    ));
    assert_eq!(
        crate::test_snapshot::snapshot(fixture.store.layout.root()),
        before
    );
}

#[test]
fn obsolete_empty_ref_lock_scaffolding_is_preserved_and_rejected() {
    use crate::test_snapshot::snapshot;
    let temporary = tempfile::tempdir().unwrap();
    fs::create_dir_all(temporary.path().join("locks/refs")).unwrap();
    let before = snapshot(temporary.path());
    assert!(store(temporary.path()).prepare(Operation::Import).is_err());
    assert_eq!(snapshot(temporary.path()), before);
}

fn assert_empty_list(handle: &Store) {
    let report = handle.list().unwrap();
    assert!(report.complete);
    assert!(report.entries.is_empty());
    assert!(report.diagnostics.is_empty());
    assert!(!report.has_errors());
}

#[test]
fn list_initializes_missing_empty_and_every_recognized_scaffold() {
    for count in 0..=DIRECTORIES.len() + 1 {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("store");
        if count > 0 {
            fs::create_dir(&root).unwrap();
            fs::set_permissions(&root, fs::Permissions::from_mode(0o750)).unwrap();
            for directory in &DIRECTORIES[..count - 1] {
                fs::create_dir_all(root.join(directory)).unwrap();
            }
            fs::write(root.join(INIT_TEMP), b"unfinished JSON").unwrap();
        }
        assert_empty_list(&store(&root));
        assert_eq!(
            StoreMetadata::from_json(&fs::read(root.join("store.json")).unwrap())
                .unwrap()
                .version(),
            2
        );
        assert!(!root.join(INIT_PENDING).exists());
        assert!(!root.join(INIT_TEMP).exists());
        if count > 0 {
            assert_eq!(
                fs::metadata(&root).unwrap().permissions().mode() & 0o777,
                0o750
            );
        }
        let before = crate::test_snapshot::snapshot(&root);
        crate::initialization::take_events();
        assert_empty_list(&store(&root));
        assert!(crate::initialization::take_events().is_empty());
        assert_eq!(crate::test_snapshot::snapshot(&root), before);
    }
}

#[test]
fn noninitializing_operations_preserve_bootstrap_and_published_pending_setup() {
    for published in [false, true] {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("store");
        let point = if published {
            "initialization.final-root-sync"
        } else {
            "initialization.parent-sync"
        };
        crate::fsutil::fail_once(point, libc::EIO);
        assert!(store(&root).list().is_err());
        assert_eq!(root.join("store.json").exists(), published);
        let before = crate::test_snapshot::snapshot(&root);
        for operation in [
            Operation::Remove,
            Operation::Exists,
            Operation::Resolve,
            Operation::Export,
            Operation::Check,
        ] {
            assert!(
                matches!(store(&root).prepare(operation), Err(Error::InitializationIncomplete { path }) if path == root)
            );
            assert_eq!(
                crate::test_snapshot::snapshot(&root),
                before,
                "{operation:?}"
            );
        }
        assert_empty_list(&store(&root));
    }
}

#[test]
fn invalid_pending_setup_is_preserved_before_and_after_marker_publication() {
    for published in [false, true] {
        for kind in ["nonempty", "symlink", "directory"] {
            let temporary = tempfile::tempdir().unwrap();
            let root = temporary.path().join("store");
            if published {
                initialize(&root);
            } else {
                fs::create_dir(&root).unwrap();
            }
            let pending = root.join(INIT_PENDING);
            match kind {
                "nonempty" => fs::write(&pending, b"preserve unexpected contents").unwrap(),
                "symlink" => symlink("outside", &pending).unwrap(),
                "directory" => fs::create_dir(&pending).unwrap(),
                _ => unreachable!(),
            }
            let before = crate::test_snapshot::snapshot(&root);
            for operation in [
                Operation::List,
                Operation::Import,
                Operation::Pull,
                Operation::Check,
                Operation::Remove,
                Operation::Exists,
                Operation::Export,
            ] {
                assert!(
                    store(&root).prepare(operation).is_err(),
                    "{kind}: {operation:?}"
                );
                assert_eq!(crate::test_snapshot::snapshot(&root), before);
            }
        }
    }
}

#[test]
fn list_setup_faults_return_without_internal_retry_and_later_recover() {
    for point in [
        "initialization.pending-file-sync",
        "initialization.pending-durable",
        "initialization.parent-sync",
        "initialization.marker-renamed",
        "initialization.final-root-sync",
        "initialization.pending-remove",
        "initialization.pending-removed",
        "initialization.pending-remove-sync",
    ] {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("store");
        crate::fsutil::fail_once(point, libc::EIO);
        let error = store(&root).list().unwrap_err();
        assert!(
            error.to_string().contains(root.to_str().unwrap())
                || error
                    .to_string()
                    .contains(temporary.path().to_str().unwrap()),
            "{point}: {error}"
        );
        let lock = root.join("locks/store.lock");
        let inode = fs::metadata(&lock).unwrap().ino();
        if root.join(INIT_PENDING).exists() {
            assert_eq!(
                fs::metadata(root.join(INIT_PENDING))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        assert_empty_list(&store(&root));
        assert_empty_list(&store(&root));
        assert_eq!(fs::metadata(lock).unwrap().ino(), inode);
        assert!(!root.join(INIT_PENDING).exists());
    }
}

#[test]
fn concurrent_lists_initialize_without_serializing_completed_readers() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("store");
    let mut initializers: Vec<_> = (0..4)
        .map(|_| Worker::start_paused(&root, "initialize-list", None))
        .collect();
    for worker in &mut initializers {
        worker.begin();
    }
    for worker in &mut initializers {
        worker.wait_for("WORKER_READY");
        worker.release();
    }
    let mut readers: Vec<_> = (0..4)
        .map(|_| Worker::start_paused(&root, "list", None))
        .collect();
    for reader in &mut readers {
        reader.begin();
    }
    // All completed-store readers retain their guards before any is released.
    for reader in &readers {
        reader.wait_for("WORKER_READY");
    }
    let mut writer = Worker::start(&root, "import", None);
    writer.assert_blocked();
    for reader in &mut readers {
        reader.release();
    }
    writer.wait_for("WORKER_READY");
    writer.release();
    assert_empty_list(&store(&root));
}

#[test]
fn completed_list_does_not_repeat_initialization_syncs() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("store");
    assert_empty_list(&store(&root));
    crate::fsutil::fail_persistently("initialization.final-root-sync", libc::EIO);
    assert_empty_list(&store(&root));
    crate::fsutil::clear_failure();
}

#[test]
fn list_revalidates_after_both_setup_lock_handoffs() {
    for action in ["list-revalidate-released", "list-revalidate-retry"] {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("store");
        crate::fsutil::fail_once("initialization.final-root-sync", libc::EIO);
        assert!(store(&root).list().is_err());
        let mut worker = Worker::start(&root, action, None);
        worker.wait_for("PUBLICATION_PAUSED");
        // Acquiring this guard also proves the paused reader holds no lock.
        let handle = store(&root);
        let guard = handle.prepare(Operation::Import).unwrap();
        fs::write(root.join("store.json"), br#"{"version":99}"#).unwrap();
        drop(guard);
        worker.begin();
        worker.wait_for("WORKER_READY");
        worker.release();
        assert_eq!(
            fs::read(root.join("store.json")).unwrap(),
            br#"{"version":99}"#
        );
    }
}

#[test]
fn recorded_initialization_recovery_can_itself_be_terminated() {
    for action in ["pause-marker-durable", "pause-pending-removed"] {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("store");
        crate::fsutil::fail_once("initialization.final-root-sync", libc::EIO);
        assert!(store(&root).list().is_err());
        let lock = root.join("locks/store.lock");
        let inode = fs::metadata(&lock).unwrap().ino();
        let mut worker = Worker::start(&root, action, None);
        worker.wait_for("PUBLICATION_PAUSED");
        let mut reader = Worker::start(
            &root,
            if action == "pause-marker-durable" {
                "check-incomplete"
            } else {
                "check"
            },
            None,
        );
        reader.assert_blocked();
        worker.child.kill().unwrap();
        worker.child.wait().unwrap();
        reader.wait_for("WORKER_READY");
        reader.release();
        assert_empty_list(&store(&root));
        assert_empty_list(&store(&root));
        assert_eq!(fs::metadata(lock).unwrap().ino(), inode);
        assert!(!root.join(INIT_PENDING).exists());
    }
}
