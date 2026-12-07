use hpc_image_store::{
    Acquisition, CopyOptions, CopyReport, Error, ImageSelector, ImageService, ProvisionError,
    PullContext, PullOptions, Sha256Digest, Store, StoreConfig,
};
use raster::config::Config;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{fs::MetadataExt, process::CommandExt},
    },
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use tempfile::{TempDir, tempdir};

const SOURCE: &str = "registry.example/image:release";
#[path = "support/image_service_tools.rs"]
mod image_service_tools;

struct Fixture {
    directory: TempDir,
    config: Config,
}

fn fixture_config(directory: &Path) -> Config {
    let bin = directory.join("bin");
    let config = Config {
        hpc_image_store: directory.join("store").display().to_string(),
        parallax_imagestore: directory.join("parallax-store").display().to_string(),
        podman_path: bin.join("podman").display().to_string(),
        parallax_path: bin.join("parallax").display().to_string(),
        skopeo_path: bin.join("skopeo").display().to_string(),
        mksquashfs_path: directory.join("mksquashfs").display().to_string(),
        ..Config::default()
    };
    let mut config = config;
    config.hooks.parallax_imagestore_create = bin.join("hook").display().to_string();
    config
}

impl Fixture {
    fn new() -> Self {
        let directory = tempdir().unwrap();
        let bin = directory.path().join("bin");
        fs::create_dir(&bin).unwrap();
        for name in ["skopeo", "podman", "parallax", "hook"] {
            image_service_tools::install(directory.path(), &bin.join(name), name);
        }
        let config = fixture_config(directory.path());
        let fixture = Self { directory, config };
        fixture.select_image("first");
        fixture
    }

    fn root(&self) -> &Path {
        self.directory.path()
    }

    fn service(&self) -> ImageService<'_> {
        ImageService::new(&self.config).unwrap()
    }

    fn store(&self) -> Store {
        Store::new(StoreConfig::new(&self.config.hpc_image_store).unwrap())
    }

    fn workspace(&self) -> PathBuf {
        self.root().join("job")
    }

    fn select_image(&self, revision: &str) {
        let output = std::process::Command::new(&self.config.skopeo_path)
            .args(["--prepare", revision])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn select_podman_source(&self, source: &str) {
        fs::write(self.root().join("podman-source"), source).unwrap();
    }

    fn resolved(&self) -> String {
        format!(
            "registry.example/image@{}",
            fs::read_to_string(self.root().join("root")).unwrap()
        )
    }

    fn expect_resolved_repository(&self, repository: &str) -> String {
        let resolved = format!(
            "{repository}@{}",
            fs::read_to_string(self.root().join("root")).unwrap()
        );
        fs::write(self.root().join("expected-reference"), &resolved).unwrap();
        resolved
    }

    fn calls(&self) -> Vec<Value> {
        fs::read_to_string(self.root().join("calls"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn reset_calls(&self) {
        fs::write(self.root().join("calls"), "").unwrap();
    }

    fn fail_at(&self, stage: &str) {
        fs::write(self.root().join("fail-stage"), stage).unwrap();
    }
}

fn args(entry: &Value) -> Vec<&str> {
    entry["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect()
}

#[test]
fn listing_initializes_only_the_authoritative_store() {
    let fixture = Fixture::new();

    let report = fixture.service().list_images().unwrap();

    assert!(report.entries.is_empty());
    assert!(
        Path::new(&fixture.config.hpc_image_store)
            .join("store.json")
            .is_file()
    );
    assert!(!Path::new(&fixture.config.parallax_imagestore).exists());
    assert!(fixture.calls().is_empty());
}

#[test]
fn pull_refreshes_the_authoritative_store_before_migrating_the_resolved_digest() {
    let fixture = Fixture::new();

    let selected = fixture
        .service()
        .pull_image(SOURCE, &fixture.workspace())
        .unwrap();
    let resolved = fixture.resolved();

    assert_eq!(selected.as_str(), resolved);
    assert_eq!(
        fixture
            .store()
            .resolve(&ImageSelector::new(SOURCE).unwrap())
            .unwrap(),
        Some(resolved.clone())
    );
    assert_eq!(
        fs::read_to_string(fixture.root().join("migrated")).unwrap(),
        resolved
    );
    let calls = fixture.calls();
    let migration = calls
        .iter()
        .find(|entry| entry["tool"] == "parallax" && args(entry).contains(&"--migrate"))
        .unwrap();
    assert_eq!(args(migration).last(), Some(&selected.as_str()));
}

#[test]
fn provisioning_normalizes_a_short_name_before_store_lookup_and_pull() {
    let fixture = Fixture::new();
    let canonical = "docker.io/library/alpine:latest";
    let resolved = fixture.expect_resolved_repository("docker.io/library/alpine");

    let selected = fixture
        .service()
        .ensure_image("alpine", &fixture.workspace())
        .unwrap();

    assert_eq!(selected.as_str(), resolved);
    assert_eq!(
        fixture
            .store()
            .resolve(&ImageSelector::new(canonical).unwrap())
            .unwrap(),
        Some(resolved.clone())
    );
    assert_eq!(
        fixture
            .store()
            .resolve(&ImageSelector::new("alpine:latest").unwrap())
            .unwrap(),
        None
    );
    let calls = fixture.calls();
    assert!(calls.iter().any(|entry| {
        entry["tool"] == "skopeo"
            && args(entry)
                .iter()
                .any(|argument| *argument == format!("docker://{canonical}"))
    }));

    fixture.reset_calls();
    let cached = fixture
        .service()
        .ensure_image("alpine", &fixture.workspace())
        .unwrap();
    assert_eq!(cached.as_str(), resolved);
    assert!(
        !fixture
            .calls()
            .iter()
            .any(|entry| entry["tool"] == "skopeo")
    );
}

#[test]
fn cached_image_bypasses_the_provision_lock_and_mutations() {
    let fixture = Fixture::new();
    let selected = fixture
        .service()
        .ensure_image(SOURCE, &fixture.workspace())
        .unwrap();
    fixture.reset_calls();

    // Make any attempt to open the service lock fail immediately, without a
    // blocking lock test. The authoritative store's own lock stays intact.
    let lock = fixture.root().join("store.provision.lock");
    fs::rename(&lock, fixture.root().join("saved-provision.lock")).unwrap();
    fs::create_dir(&lock).unwrap();

    let cached = fixture
        .service()
        .ensure_image(SOURCE, &fixture.workspace())
        .unwrap();
    assert_eq!(cached.as_str(), selected.as_str());
    let calls = fixture.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0]["tool"], "parallax");
    assert!(args(&calls[0]).contains(&"--exist"));
}

#[test]
fn import_refreshes_a_podman_image_before_provisioning_it() {
    let fixture = Fixture::new();

    for revision in ["first", "second"] {
        fixture.select_image(revision);
        fixture.reset_calls();

        let selected = fixture
            .service()
            .import_image(SOURCE, &fixture.workspace())
            .unwrap();
        let resolved = fixture.resolved();

        assert_eq!(selected.as_str(), resolved);
        assert_eq!(
            fixture
                .store()
                .resolve(&ImageSelector::new(SOURCE).unwrap())
                .unwrap(),
            Some(resolved.clone())
        );
        assert_eq!(
            fs::read_to_string(fixture.root().join("migrated")).unwrap(),
            resolved
        );

        let calls = fixture.calls();
        assert!(!calls.iter().any(|entry| {
            args(entry)
                .iter()
                .any(|argument| argument.starts_with("docker://"))
        }));
        let inspect = calls
            .iter()
            .find(|entry| entry["tool"] == "podman" && args(entry).contains(&"inspect"))
            .unwrap();
        assert!(!args(inspect).contains(&"--root"));
        let import = calls
            .iter()
            .find(|entry| {
                entry["tool"] == "skopeo"
                    && args(entry)
                        .contains(&format!("containers-storage:{}", "b".repeat(64)).as_str())
            })
            .unwrap();
        assert!(
            !args(import)
                .iter()
                .any(|argument| argument.contains("[overlay@"))
        );
        let export = calls
            .iter()
            .find(|entry| {
                entry["tool"] == "skopeo"
                    && args(entry)
                        .iter()
                        .any(|argument| argument.starts_with("containers-storage:[overlay@"))
            })
            .unwrap();
        assert_ne!(args(import), args(export));
    }
}

#[test]
fn podman_digest_import_uses_the_committed_representation() {
    let fixture = Fixture::new();
    let source = format!("registry.example/image@sha256:{}", "c".repeat(64));
    fixture.select_podman_source(&source);

    let selected = fixture
        .service()
        .import_image(&source, &fixture.workspace())
        .unwrap();

    assert_eq!(selected.as_str(), fixture.resolved());
    let committed =
        ImageSelector::new(format!("registry.example/image:{}", "c".repeat(12))).unwrap();
    assert_eq!(
        fixture.store().resolve(&committed).unwrap(),
        Some(fixture.resolved())
    );
    assert_eq!(
        fs::read_to_string(fixture.root().join("migrated")).unwrap(),
        fixture.resolved()
    );
}

#[test]
fn podman_import_failure_stops_before_export_and_migration() {
    let fixture = Fixture::new();
    fixture.fail_at("import");

    let error = fixture
        .service()
        .import_image(SOURCE, &fixture.workspace())
        .unwrap_err();

    assert!(error.to_string().contains("import diagnostic"));
    assert!(!fixture.root().join("export-storage").exists());
    assert!(
        !fixture
            .calls()
            .iter()
            .any(|entry| entry["tool"] == "parallax")
    );
}

#[test]
fn imported_job_staging_is_cleaned_after_success_and_failure() {
    for failure in [None, Some("migrate")] {
        let fixture = Fixture::new();
        if let Some(stage) = failure {
            fixture.fail_at(stage);
        }

        let result = fixture.service().import_image(SOURCE, &fixture.workspace());

        assert_eq!(result.is_err(), failure.is_some());
        assert!(
            fixture
                .calls()
                .iter()
                .any(|entry| { entry["tool"] == "podman" && args(entry).contains(&"rmi") })
        );
        assert_eq!(
            fixture
                .store()
                .resolve(&ImageSelector::new(SOURCE).unwrap())
                .unwrap(),
            Some(fixture.resolved())
        );
    }
}

#[test]
fn an_existing_runtime_digest_skips_export_and_migration() {
    let fixture = Fixture::new();
    fixture
        .service()
        .pull_image(SOURCE, &fixture.workspace())
        .unwrap();
    fs::remove_file(fixture.root().join("exported")).unwrap();
    fixture.reset_calls();

    let selected = fixture
        .service()
        .pull_image(SOURCE, &fixture.workspace())
        .unwrap();

    assert_eq!(selected.as_str(), fixture.resolved());
    assert!(!fixture.root().join("exported").exists());
    let calls = fixture.calls();
    assert!(!calls.iter().any(|entry| args(entry).contains(&"--migrate")));
    assert!(calls.iter().any(|entry| args(entry).contains(&"--exist")));
}

#[test]
fn failures_after_acquisition_preserve_the_authoritative_image() {
    for stage in ["export", "migrate", "exist"] {
        let fixture = Fixture::new();
        fixture.fail_at(stage);

        let error = fixture
            .service()
            .pull_image(SOURCE, &fixture.workspace())
            .unwrap_err();

        let message = error.to_string();
        let expected = if stage == "exist" {
            "is unavailable in Parallax"
        } else {
            "diagnostic"
        };
        assert!(message.contains(expected), "{stage}: {error}");
        assert_eq!(
            fixture
                .store()
                .resolve(&ImageSelector::new(SOURCE).unwrap())
                .unwrap(),
            Some(fixture.resolved()),
            "{stage}"
        );
    }
}

#[test]
fn invalid_input_and_store_setup_fail_before_acquisition() {
    let fixture = Fixture::new();
    let error = fixture
        .service()
        .pull_image("https://registry.example/image", &fixture.workspace())
        .unwrap_err();
    assert!(matches!(error, ProvisionError::InvalidReference { .. }));
    assert!(fixture.calls().is_empty());
    assert!(!Path::new(&fixture.config.hpc_image_store).exists());
    assert!(!Path::new(&fixture.config.parallax_imagestore).exists());

    fixture.fail_at("hook");
    let error = fixture
        .service()
        .pull_image(SOURCE, &fixture.workspace())
        .unwrap_err();
    assert!(error.to_string().contains("hook diagnostic"));
    assert_eq!(
        fixture
            .store()
            .resolve(&ImageSelector::new(SOURCE).unwrap())
            .unwrap(),
        None
    );
    assert!(
        !fixture
            .calls()
            .iter()
            .any(|entry| entry["tool"] == "skopeo")
    );
}

fn assert_no_copy_side_effects(fixture: &Fixture) {
    for path in [
        PathBuf::from(&fixture.config.hpc_image_store),
        fixture.root().join("store.provision.lock"),
        fixture.root().join("external"),
        PathBuf::from(&fixture.config.parallax_imagestore),
        fixture.workspace(),
    ] {
        assert!(!path.try_exists().unwrap(), "unexpected path {path:?}");
    }
    assert!(fixture.calls().is_empty());
}

#[test]
fn copy_requires_an_explicit_store_endpoint() {
    let fixture = Fixture::new();

    let error = fixture
        .service()
        .copy_image(
            SOURCE,
            Some("base:stable"),
            None,
            None,
            &CopyOptions::default(),
        )
        .unwrap_err();

    assert!(matches!(error, ProvisionError::MissingCopyEndpoint));
    assert_no_copy_side_effects(&fixture);
}

#[test]
fn copy_rejects_a_malformed_source_before_setup() {
    let fixture = Fixture::new();
    let destination_store = fixture.root().join("external/store");
    let malformed = "alpine:";

    let error = fixture
        .service()
        .copy_image(
            malformed,
            None,
            None,
            Some(&destination_store),
            &CopyOptions::default(),
        )
        .unwrap_err();

    assert!(
        matches!(error, ProvisionError::InvalidReference { reference, .. } if reference == malformed)
    );
    assert_no_copy_side_effects(&fixture);
}

#[test]
fn copy_rejects_a_malformed_destination_before_setup() {
    let fixture = Fixture::new();
    let source_store = fixture.root().join("external/store");
    let malformed = "base:";

    let error = fixture
        .service()
        .copy_image(
            SOURCE,
            Some(malformed),
            Some(&source_store),
            None,
            &CopyOptions::default(),
        )
        .unwrap_err();

    assert!(
        matches!(error, ProvisionError::InvalidReference { reference, .. } if reference == malformed)
    );
    assert_no_copy_side_effects(&fixture);
}

fn store_at(path: &Path) -> Store {
    Store::new(StoreConfig::new(path).unwrap())
}

impl Fixture {
    fn seed_copy_source(
        &self,
        store: &Store,
        reference: &str,
        notes: Option<&str>,
    ) -> Sha256Digest {
        let report = store
            .pull(
                &ImageSelector::new(SOURCE).unwrap(),
                Some(&ImageSelector::new(reference).unwrap()),
                &PullContext {
                    skopeo: self.config.skopeo_path.clone().into(),
                    ..PullContext::default()
                },
                &PullOptions {
                    notes: notes.map(str::to_owned),
                    ..PullOptions::default()
                },
            )
            .unwrap();
        self.reset_calls();
        report.stored_root
    }

    fn assert_copy_calls(&self, transferred: bool) {
        let calls = self.calls();
        if transferred {
            assert_eq!(calls.len(), 2, "{calls:?}");
            assert!(calls.iter().all(|call| call["tool"] == "skopeo"));
            assert_eq!(args(&calls[0]), ["copy", "--help"]);
            let transfer = args(&calls[1]);
            assert_eq!(transfer.len(), 8, "{transfer:?}");
            assert_eq!(
                transfer[..3],
                ["copy", "--preserve-digests", "--src-shared-blob-dir"]
            );
            assert!(
                transfer[6..]
                    .iter()
                    .all(|argument| argument.starts_with("oci:"))
            );
        } else {
            assert!(calls.is_empty(), "{calls:?}");
        }

        for path in [
            PathBuf::from(&self.config.parallax_imagestore),
            self.workspace(),
            self.root().join("export-storage"),
            self.root().join("exported"),
            self.root().join("migrated-references"),
        ] {
            assert!(!path.try_exists().unwrap(), "unexpected path {path:?}");
        }
    }
}

fn assert_committed_copy(
    report: &CopyReport,
    source: &Path,
    destination: &Store,
    reference: &str,
    requested: &str,
    digest: &Sha256Digest,
    notes: Option<&str>,
) {
    assert_eq!(report.local_ref.as_str(), reference);
    assert_eq!(&report.stored_root, digest);
    let listed = destination.list().unwrap();
    assert!(!listed.has_errors(), "{listed:?}");
    let entry = listed
        .entries
        .iter()
        .find(|entry| entry.local_ref.as_ref() == Some(&report.local_ref))
        .unwrap();
    assert_eq!(entry.stored_root.as_ref(), Some(digest));
    let metadata = entry.metadata.as_ref().unwrap();
    assert_eq!(metadata.content, report.content);
    assert_eq!(metadata.notes.as_deref(), notes);
    assert_eq!(
        metadata.acquisition,
        Acquisition::Copy {
            source_store: fs::canonicalize(source).unwrap(),
            requested_reference: requested.to_owned(),
            resolved_digest: digest.clone(),
        }
    );
}

#[test]
fn copy_from_configured_store_creates_the_immediate_destination_parent() {
    let fixture = Fixture::new();
    let source = fixture.store();
    let requested = "docker.io/library/alpine:latest";
    let digest = fixture.seed_copy_source(&source, requested, Some("source notes"));
    let parent = fixture.root().join("new-parent");
    let destination = store_at(&parent.join("images"));

    let report = fixture
        .service()
        .copy_image(
            "alpine",
            Some("base"),
            None,
            Some(destination.config().root()),
            &CopyOptions::default(),
        )
        .unwrap();

    assert!(parent.join("images.provision.lock").is_file());
    assert!(!fixture.root().join("store.provision.lock").exists());
    assert_eq!(report.ignored_destination_digest, None);
    assert_committed_copy(
        &report,
        source.config().root(),
        &destination,
        "docker.io/library/base:latest",
        requested,
        &digest,
        Some("source notes"),
    );
    fixture.assert_copy_calls(true);
}

#[test]
fn copy_to_configured_store_uses_the_supplied_config_override() {
    let mut fixture = Fixture::new();
    let original = fixture.store();
    fixture.config.hpc_image_store = fixture.root().join("alternate").display().to_string();
    let source = store_at(&fixture.root().join("explicit-source"));
    let requested = "registry.example:5000/team/tool:Release";
    let digest = fixture.seed_copy_source(&source, requested, None);
    let ignored = Sha256Digest::new(format!("sha256:{}", "0".repeat(64))).unwrap();
    let report = fixture
        .service()
        .copy_image(
            requested,
            Some(&format!("team/base:stable@{ignored}")),
            Some(source.config().root()),
            None,
            &CopyOptions::default(),
        )
        .unwrap();

    assert_ne!(digest, ignored);
    assert_eq!(report.ignored_destination_digest, Some(ignored));
    assert_committed_copy(
        &report,
        source.config().root(),
        &fixture.store(),
        "docker.io/team/base:stable",
        requested,
        &digest,
        None,
    );
    assert!(fixture.root().join("alternate.provision.lock").is_file());
    assert!(!original.config().root().exists());
    assert!(!fixture.root().join("store.provision.lock").exists());
    fixture.assert_copy_calls(true);
}

#[test]
fn copy_between_explicit_stores_uses_digest_selection_and_source_naming() {
    let fixture = Fixture::new();
    let source = store_at(&fixture.root().join("source"));
    let digest = fixture.seed_copy_source(&source, "docker.io/library/alpine:keeper", None);
    fixture.select_image("second");
    let tagged = fixture.seed_copy_source(&source, "docker.io/library/alpine:stable", None);
    assert_ne!(digest, tagged);
    let alias = fixture.root().join("alias");
    std::os::unix::fs::symlink(fixture.root(), &alias).unwrap();
    let source_alias = alias.join("source");
    let destination = store_at(&fixture.root().join("destination"));
    for (raw, normalized, reference) in [
        (
            format!("alpine@{digest}"),
            format!("docker.io/library/alpine@{digest}"),
            format!("docker.io/library/alpine:{}", &digest.hex()[..12]),
        ),
        (
            format!("alpine:stable@{digest}"),
            format!("docker.io/library/alpine:stable@{digest}"),
            "docker.io/library/alpine:stable".to_owned(),
        ),
    ] {
        let report = fixture
            .service()
            .copy_image(
                &raw,
                None,
                Some(&source_alias),
                Some(destination.config().root()),
                &CopyOptions::default(),
            )
            .unwrap();
        assert_committed_copy(
            &report,
            &source_alias,
            &destination,
            &reference,
            &normalized,
            &digest,
            None,
        );
        fixture.assert_copy_calls(true);
        fixture.reset_calls();
    }
    assert!(!fixture.store().config().root().exists());
    assert!(!fixture.root().join("store.provision.lock").exists());
    assert!(!fixture.root().join("source.provision.lock").exists());
}

#[test]
fn copy_rejects_an_explicit_digest_only_destination() {
    let fixture = Fixture::new();
    let source = fixture.store();
    let digest = fixture.seed_copy_source(&source, "docker.io/library/alpine:latest", None);
    let destination_store = fixture.root().join("destination");
    let error = fixture
        .service()
        .copy_image(
            &format!("alpine@{digest}"),
            Some(&format!("base@{digest}")),
            None,
            Some(&destination_store),
            &CopyOptions::default(),
        )
        .unwrap_err();

    assert!(matches!(
        error,
        ProvisionError::Store(Error::InvalidCopyDestination { source_selector, destination })
            if source_selector == format!("docker.io/library/alpine@{digest}")
                && destination == format!("docker.io/library/base@{digest}")
    ));
    assert!(!destination_store.exists());
    fixture.assert_copy_calls(false);
}

#[test]
fn copy_does_not_fall_back_to_a_literal_short_name() {
    let fixture = Fixture::new();
    fixture.seed_copy_source(&fixture.store(), "alpine:latest", None);
    assert!(
        fixture
            .store()
            .exists(&ImageSelector::new("alpine:latest").unwrap())
            .unwrap()
    );
    let error = fixture
        .service()
        .copy_image(
            "alpine",
            None,
            None,
            Some(&fixture.root().join("destination")),
            &CopyOptions::default(),
        )
        .unwrap_err();

    assert!(
        matches!(error, ProvisionError::Store(Error::RefMissing(reference))
        if reference.as_str() == "docker.io/library/alpine:latest")
    );
    fixture.assert_copy_calls(false);
}

#[test]
fn copy_preserves_missing_source_and_same_store_errors() {
    let fixture = Fixture::new();
    let source = fixture.store();
    let destination = fixture.root().join("destination");
    let error = fixture
        .service()
        .copy_image(
            SOURCE,
            None,
            None,
            Some(&destination),
            &CopyOptions::default(),
        )
        .unwrap_err();
    assert!(
        matches!(error, ProvisionError::Store(Error::MissingStore(path))
        if path == source.config().root())
    );
    assert!(!source.config().root().exists());
    assert!(!destination.exists());
    fixture.assert_copy_calls(false);

    fixture.seed_copy_source(&source, SOURCE, None);
    let alias = fixture.root().join("alias");
    std::os::unix::fs::symlink(fixture.root(), &alias).unwrap();
    let aliased_source = alias.join("store");
    let error = fixture
        .service()
        .copy_image(
            SOURCE,
            None,
            Some(&aliased_source),
            None,
            &CopyOptions::default(),
        )
        .unwrap_err();
    assert!(
        matches!(error, ProvisionError::Store(Error::SameCopyStore { source_store, destination_store })
        if source_store == aliased_source && destination_store == source.config().root())
    );
    fixture.assert_copy_calls(false);
}

#[test]
fn copy_requires_explicit_replacement_and_persists_an_empty_notes_override() {
    let fixture = Fixture::new();
    let source = fixture.store();
    let destination = store_at(&fixture.root().join("destination"));
    let old = fixture.seed_copy_source(&destination, SOURCE, Some("destination notes"));
    assert_eq!(
        fixture.seed_copy_source(&source, SOURCE, Some("source notes")),
        old
    );
    let copy = |options: &CopyOptions| {
        fixture.service().copy_image(
            SOURCE,
            None,
            None,
            Some(destination.config().root()),
            options,
        )
    };
    let error = copy(&CopyOptions::default()).unwrap_err();
    assert!(
        matches!(error, ProvisionError::Store(Error::RefExists(reference)) if reference.as_str() == SOURCE)
    );
    fixture.assert_copy_calls(false);

    fixture.select_image("second");
    let latest = fixture.seed_copy_source(
        &source,
        "registry.example/image:update",
        Some("source notes"),
    );
    assert_ne!(old, latest);
    let report = fixture
        .service()
        .copy_image(
            "registry.example/image:update",
            Some(SOURCE),
            None,
            Some(destination.config().root()),
            &CopyOptions {
                replace: true,
                notes: Some(String::new()),
            },
        )
        .unwrap();
    assert_committed_copy(
        &report,
        source.config().root(),
        &destination,
        SOURCE,
        "registry.example/image:update",
        &latest,
        Some(""),
    );
    fixture.assert_copy_calls(true);
}

#[test]
fn copy_rejects_missing_destination_ancestors() {
    let fixture = Fixture::new();
    fixture.seed_copy_source(&fixture.store(), SOURCE, None);
    let missing = fixture.root().join("missing");
    let parent = missing.join("parent");
    let error = fixture
        .service()
        .copy_image(
            SOURCE,
            None,
            None,
            Some(&parent.join("destination")),
            &CopyOptions::default(),
        )
        .unwrap_err();

    assert!(matches!(error, ProvisionError::Io {
        operation: "create provisioner lock parent", path, source,
    } if path == parent && source.kind() == std::io::ErrorKind::NotFound));
    assert!(!missing.exists());
    fixture.assert_copy_calls(false);
}

const WORKER_DEADLINE: Duration = Duration::from_secs(15);
const WORKER_POLL: Duration = Duration::from_millis(5);

fn provision_lock(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    try_exclusive_lock(&file)?;
    Ok(file)
}

fn try_exclusive_lock(file: &File) -> io::Result<()> {
    // SAFETY: file owns this descriptor and remains live during the call.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn open_contended_lock(path: &Path) -> File {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let error = try_exclusive_lock(&file).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
    file
}

#[test]
#[ignore = "subprocess helper"]
fn copy_lock_worker() {
    let root = PathBuf::from(std::env::var_os("HPC_TEST_COPY_ROOT").unwrap());
    let action = std::env::var("HPC_TEST_COPY_ACTION").unwrap();
    let mut config = fixture_config(&root);
    let destination = root.join("destination");
    if action == "prepare" {
        config.hpc_image_store = destination.display().to_string();
        config.parallax_imagestore = root.join("cooperating-runtime").display().to_string();
        let service = ImageService::new(&config).unwrap();
        service.prepare_runtime_store().unwrap();
        return;
    }

    let result = ImageService::new(&config).unwrap().copy_image(
        SOURCE,
        None,
        Some(&root.join("source")),
        Some(&destination),
        &CopyOptions::default(),
    );
    match action.as_str() {
        "success" => assert_eq!(result.unwrap().local_ref.as_str(), SOURCE),
        "failure" => {
            let error = result.unwrap_err();
            assert!(
                matches!(
                    &error,
                    ProvisionError::Store(Error::Recovery { reference: Some(reference), change: None, source, .. })
                        if reference.as_str() == SOURCE && matches!(source.as_ref(), Error::ToolFailed {
                            operation: "copy image", status, stderr, ..
                        } if status.code() == Some(19) && stderr.contains("copy diagnostic"))
                ),
                "{error:?}"
            );
        }
        _ => panic!("unexpected worker action {action}"),
    }
    fs::write(root.join("copy-returned"), "").unwrap();
    // The parent acknowledges only after acquiring the lock. It kills the
    // worker on timeout, and a closed pipe also prevents a successful exit.
    let mut acknowledgment = [0];
    io::stdin().lock().read_exact(&mut acknowledgment).unwrap();
    assert_eq!(acknowledgment, *b"\n");
}

struct CopyWorker {
    child: Child,
    finished: bool,
}

impl CopyWorker {
    fn start(root: &Path, action: &str) -> Self {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "copy_lock_worker", "--nocapture"])
            .env("HPC_TEST_COPY_ROOT", root)
            .env("HPC_TEST_COPY_ACTION", action)
            .stdin(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        Self {
            child,
            finished: false,
        }
    }

    fn wait_for(&mut self, path: &Path) {
        self.wait_until(&format!("marker {path:?}"), || path.try_exists().unwrap());
    }

    fn wait_until(&mut self, event: &str, mut observed: impl FnMut() -> bool) {
        let deadline = Instant::now() + WORKER_DEADLINE;
        loop {
            self.assert_running(event);
            if observed() {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {event}");
            thread::sleep(WORKER_POLL);
        }
    }

    fn assert_running(&mut self, event: &str) {
        if let Some(status) = self.child.try_wait().unwrap() {
            panic!(
                "worker {} exited with {status} before {event}",
                self.child.id()
            );
        }
    }

    fn finish_after_lock_probe(mut self, path: &Path, original: &File) {
        self.assert_running("the destination lock release probe");
        let probe = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        let original = original.metadata().unwrap();
        let reopened = probe.metadata().unwrap();
        assert_eq!(
            (reopened.dev(), reopened.ino()),
            (original.dev(), original.ino())
        );
        try_exclusive_lock(&probe).expect("copy returned with the destination lock still held");
        self.child.stdin.take().unwrap().write_all(b"\n").unwrap();
        self.finish();
        drop(probe);
    }

    fn finish(mut self) {
        let deadline = Instant::now() + WORKER_DEADLINE;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "worker exited with {status}");
                self.finished = true;
                return;
            }
            assert!(Instant::now() < deadline, "worker did not finish");
            thread::sleep(WORKER_POLL);
        }
    }
}

fn wait_for_preparation_contention(prepare: &mut CopyWorker, copy: &mut CopyWorker, lock: &File) {
    let waiter = prepare.child.id().to_string();
    let metadata = lock.metadata().unwrap();
    let identity = format!(
        "{:02x}:{:02x}:{}",
        libc::major(metadata.dev()),
        libc::minor(metadata.dev()),
        metadata.ino(),
    );
    // Linux prefixes blocked requests with an arrow. Match the waiting
    // process and the lock inode so a held lock or another waiter cannot pass.
    let request = ["->", "FLOCK", "ADVISORY", "WRITE", &waiter, &identity];
    prepare.wait_until(
        "runtime preparation to wait on the destination flock",
        || {
            copy.assert_running("runtime preparation to wait on the destination flock");
            fs::read_to_string("/proc/locks")
                .expect("read Linux lock waiters from /proc/locks")
                .lines()
                .any(|line| {
                    line.split_whitespace()
                        .skip(1)
                        .take(request.len())
                        .eq(request)
                })
        },
    );
}

impl Drop for CopyWorker {
    fn drop(&mut self) {
        if !self.finished {
            // SAFETY: this worker starts a private process group. Its tool child
            // may still be in that group when the worker exits.
            unsafe { libc::kill(-(self.child.id() as libc::pid_t), libc::SIGKILL) };
            let _ = self.child.wait();
        }
    }
}

#[test]
fn copy_holds_only_the_destination_provision_lock_during_transfer() {
    let fixture = Fixture::new();
    let root = fixture.root();
    fixture.seed_copy_source(&store_at(&root.join("source")), SOURCE, None);
    let _source_lock = provision_lock(&root.join("source.provision.lock")).unwrap();
    let _default_lock = provision_lock(&root.join("store.provision.lock")).unwrap();
    fs::write(root.join("pause-copy"), "").unwrap();

    let mut copy = CopyWorker::start(root, "success");
    copy.wait_for(&root.join("copy-ready"));
    let lock_path = root.join("destination.provision.lock");
    let lock = open_contended_lock(&lock_path);
    fixture.assert_copy_calls(true);

    let mut prepare = CopyWorker::start(root, "prepare");
    wait_for_preparation_contention(&mut prepare, &mut copy, &lock);
    assert!(!root.join("cooperating-runtime").exists());
    fixture.assert_copy_calls(true);

    fs::write(root.join("release-copy"), "").unwrap();
    copy.wait_for(&root.join("copy-returned"));
    prepare.finish();
    copy.finish_after_lock_probe(&lock_path, &lock);

    assert!(!fixture.store().config().root().exists());
    assert!(root.join("cooperating-runtime").is_dir());
    let calls = fixture.calls();
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert_eq!(calls[2]["tool"], "hook");
}

#[test]
fn copy_releases_the_destination_provision_lock_after_a_transfer_failure() {
    let fixture = Fixture::new();
    let root = fixture.root();
    fixture.seed_copy_source(&store_at(&root.join("source")), SOURCE, None);
    fixture.fail_at("copy");
    fs::write(root.join("pause-copy"), "").unwrap();

    let mut copy = CopyWorker::start(root, "failure");
    copy.wait_for(&root.join("copy-ready"));
    let lock_path = root.join("destination.provision.lock");
    let lock = open_contended_lock(&lock_path);
    fs::write(root.join("release-copy"), "").unwrap();
    copy.wait_for(&root.join("copy-returned"));
    copy.finish_after_lock_probe(&lock_path, &lock);

    let destination = store_at(&root.join("destination"));
    assert_eq!(
        destination
            .resolve(&ImageSelector::new(SOURCE).unwrap())
            .unwrap(),
        None
    );
    fixture.assert_copy_calls(true);
}
