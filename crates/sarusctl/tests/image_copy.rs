use assert_cmd::Command;
use hpc_image_store::{ImageSelector, PullContext, PullOptions, Sha256Digest, Store, StoreConfig};
use predicates::prelude::*;
use serde::Deserialize;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use tempfile::{TempDir, tempdir};

#[path = "../../hpc-image-store/tests/support/image_service_tools.rs"]
mod image_service_tools;

const ALPINE: &str = "docker.io/library/alpine:latest";
const ALPINE_UPDATE: &str = "docker.io/library/alpine:update";
const BASE: &str = "docker.io/library/base:stable";
const SEED_SOURCE: &str = "registry.example/image:release";

#[derive(Debug, Deserialize)]
struct ToolCall {
    tool: String,
    args: Vec<String>,
}

struct Fixture {
    directory: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            directory: tempdir().unwrap(),
        };
        let bin = fixture.path("bin");
        fs::create_dir(&bin).unwrap();
        fs::create_dir(fixture.path("runtime")).unwrap();
        for tool in ["skopeo", "podman", "parallax", "hook"] {
            image_service_tools::install(fixture.directory.path(), &bin.join(tool), tool);
        }

        let config = fixture.path("config/sarus-suite");
        fs::create_dir_all(&config).unwrap();
        fs::write(
            config.join("image-copy.conf"),
            format!(
                "hpc_image_store = {:?}\n\
                 parallax_imagestore = {:?}\n\
                 podman_path = {:?}\n\
                 parallax_path = {:?}\n\
                 skopeo_path = {:?}\n\
                 mksquashfs_path = {:?}\n\
                 [hooks]\n\
                 parallax_imagestore_create = {:?}\n",
                fixture.path("default"),
                fixture.path("parallax-store"),
                bin.join("podman"),
                bin.join("parallax"),
                bin.join("skopeo"),
                bin.join("mksquashfs"),
                bin.join("hook"),
            ),
        )
        .unwrap();
        fixture.prepare_image("first");
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.path().join(name)
    }

    fn prepare_image(&self, revision: &str) {
        let output = std::process::Command::new(self.path("bin/skopeo"))
            .args(["--prepare", revision])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn store(&self, name: &str) -> Store {
        Store::new(StoreConfig::new(self.path(name)).unwrap())
    }

    fn seed(&self, store: &Store, reference: &str) -> Sha256Digest {
        store
            .pull(
                &ImageSelector::new(SEED_SOURCE).unwrap(),
                Some(&ImageSelector::new(reference).unwrap()),
                &PullContext {
                    skopeo: self.path("bin/skopeo"),
                    ..PullContext::default()
                },
                &PullOptions::default(),
            )
            .unwrap()
            .stored_root
    }

    fn command(&self) -> Command {
        fs::write(self.path("calls"), "").unwrap();
        let mut command = assert_cmd::cargo::cargo_bin_cmd!("sarusctl");
        command
            .current_dir(self.directory.path())
            .env("PATH", self.path("bin"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_CONFIG_DIRS", self.path("system-config"))
            .env("XDG_RUNTIME_DIR", self.path("runtime"));
        command
    }

    fn calls(&self) -> Vec<ToolCall> {
        fs::read_to_string(self.path("calls"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn assert_local_transfer(&self) {
        let calls = self.calls();
        let [probe, transfer] = calls.as_slice() else {
            panic!("expected one capability probe and one transfer, got {calls:?}");
        };
        assert_eq!(probe.tool, "skopeo");
        assert_eq!(probe.args, ["copy", "--help"]);
        assert_eq!(transfer.tool, "skopeo");
        assert_eq!(transfer.args.len(), 8, "{transfer:?}");
        assert_eq!(transfer.args[..2], ["copy", "--preserve-digests"]);
        assert!(transfer.args[6..].iter().all(|arg| arg.starts_with("oci:")));
    }

    fn assert_runtime_untouched(&self) {
        let runtime = self.path("runtime");
        assert!(
            fs::read_dir(&runtime).unwrap().next().is_none(),
            "{runtime:?} is not empty"
        );
        self.assert_absent("parallax-store");
    }

    fn assert_absent(&self, name: &str) {
        let path = self.path(name);
        assert!(!path.try_exists().unwrap(), "unexpected path {path:?}");
    }
}

fn assert_committed(store: &Store, reference: &str, digest: &Sha256Digest) {
    let selector = ImageSelector::new(reference).unwrap();
    let expected = format!("{}@{digest}", selector.name());
    assert_eq!(
        store.resolve(&selector).unwrap(),
        Some(expected),
        "{reference}"
    );
}

#[test]
#[serial_test::serial]
fn omitted_source_uses_the_overridden_default() {
    let fixture = Fixture::new();
    let source = fixture.store("override");
    let destination = fixture.store("destination");
    let digest = fixture.seed(&source, ALPINE);
    let from = source.config().root();
    let to = destination.config().root();

    fixture
        .command()
        .arg("--hpc-image-store")
        .arg(from)
        .args(["image", "copy", "alpine", "--to-store"])
        .arg(to)
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "From: {}",
            from.display()
        )))
        .stdout(predicate::str::contains(format!("To:   {}", to.display())))
        .stdout(predicate::str::contains(format!("As:   {ALPINE}")))
        .stdout(predicate::str::contains(format!("Digest: {digest}")));

    fixture.assert_local_transfer();
    fixture.assert_runtime_untouched();
    fixture.assert_absent("default");
    fixture.assert_absent("default.provision.lock");
    assert_committed(&destination, ALPINE, &digest);
}

#[test]
#[serial_test::serial]
fn copy_warns_that_the_destination_digest_is_ignored() {
    let fixture = Fixture::new();
    let source = fixture.store("source");
    let destination = fixture.store("destination");
    let digest = fixture.seed(&source, ALPINE);
    let ignored = format!("sha256:{}", "0".repeat(64));
    assert_ne!(digest.as_str(), ignored);

    fixture
        .command()
        .args(["image", "copy", "alpine"])
        .arg(format!("base:stable@{ignored}"))
        .arg("--from-store")
        .arg(source.config().root())
        .arg("--to-store")
        .arg(destination.config().root())
        .assert()
        .success()
        .stderr(predicate::str::contains(format!(
            "supplied destination digest {ignored} was ignored"
        )));

    fixture.assert_local_transfer();
    fixture.assert_runtime_untouched();
    fixture.assert_absent("default");
    fixture.assert_absent("default.provision.lock");
    assert_committed(&destination, BASE, &digest);
}

#[test]
#[serial_test::serial]
fn identical_content_collides_and_replace_commits_the_new_root() {
    let fixture = Fixture::new();
    let source = fixture.store("source");
    let destination = fixture.store("destination");
    let original = fixture.seed(&source, ALPINE);
    assert_eq!(fixture.seed(&destination, ALPINE), original);
    fixture.prepare_image("second");
    let updated = fixture.seed(&source, ALPINE_UPDATE);
    assert_ne!(updated, original);

    let copy = |references: &[&str]| {
        let mut command = fixture.command();
        command
            .args(["image", "copy"])
            .args(references)
            .arg("--from-store")
            .arg(source.config().root())
            .arg("--to-store")
            .arg(destination.config().root());
        command
    };
    copy(&["alpine"])
        .assert()
        .code(1)
        .stdout(predicate::str::contains("Copied image").not())
        .stderr(predicate::str::contains(format!(
            "reference already exists: {ALPINE}"
        )));
    let calls = fixture.calls();
    assert!(calls.is_empty(), "unexpected tool calls: {calls:?}");
    fixture.assert_runtime_untouched();
    assert_committed(&destination, ALPINE, &original);

    copy(&["alpine:update", "alpine"])
        .arg("--replace")
        .assert()
        .success();
    fixture.assert_local_transfer();
    fixture.assert_runtime_untouched();
    assert_committed(&destination, ALPINE, &updated);
}

#[test]
#[serial_test::serial]
fn same_store_alias_is_rejected_with_rename_and_replace() {
    let fixture = Fixture::new();
    let store = fixture.store("source");
    let digest = fixture.seed(&store, ALPINE);
    symlink(fixture.directory.path(), fixture.path("alias")).unwrap();

    fixture
        .command()
        .args(["image", "copy", "alpine", "base:stable", "--from-store"])
        .arg(fixture.path("alias/source"))
        .arg("--to-store")
        .arg(store.config().root())
        .arg("--replace")
        .assert()
        .code(1)
        .stdout(predicate::str::contains("Copied image").not())
        .stderr(predicate::str::contains("refer to the same store"));

    let calls = fixture.calls();
    assert!(calls.is_empty(), "unexpected tool calls: {calls:?}");
    fixture.assert_runtime_untouched();
    assert_committed(&store, ALPINE, &digest);
    assert_eq!(
        store.resolve(&ImageSelector::new(BASE).unwrap()).unwrap(),
        None
    );
}
