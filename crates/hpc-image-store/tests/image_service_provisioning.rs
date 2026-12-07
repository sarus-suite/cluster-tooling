use hpc_image_store::{
    CopyOptions, ImageSelector, ImageService, ProvisionError, Store, StoreConfig,
};
use raster::config::Config;
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tempfile::{TempDir, tempdir};

const SOURCE: &str = "registry.example/image:release";
const TOOL: &str = include_str!("fixtures/image-service-tools.py");

struct Fixture {
    directory: TempDir,
    config: Config,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempdir().unwrap();
        let bin = directory.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let root = serde_json::to_string(directory.path().to_str().unwrap()).unwrap();
        for name in ["skopeo", "podman", "parallax", "hook"] {
            let script = TOOL
                .replace(
                    "directory = pathlib.Path(os.environ[\"PULL_FIXTURE\"])",
                    &format!("directory = pathlib.Path({root})"),
                )
                .replace(
                    "tool = pathlib.Path(sys.argv[0]).name",
                    &format!("tool = {name:?}"),
                )
                .replace(
                    "failure = os.getenv(\"FAIL_STAGE\")",
                    "failure_file = directory / \"fail-stage\"\nfailure = failure_file.read_text() if failure_file.exists() else None",
                )
                .replace(
                    "else:\n        assert \"image\" in arguments and \"exists\" in arguments",
                    "elif \"rmi\" in arguments:\n        sys.exit(0)\n    else:\n        assert \"image\" in arguments and \"exists\" in arguments",
                );
            let path = bin.join(name);
            fs::write(&path, script).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let config = Config {
            hpc_image_store: directory.path().join("store").display().to_string(),
            parallax_imagestore: directory
                .path()
                .join("parallax-store")
                .display()
                .to_string(),
            podman_path: bin.join("podman").display().to_string(),
            parallax_path: bin.join("parallax").display().to_string(),
            skopeo_path: bin.join("skopeo").display().to_string(),
            mksquashfs_path: directory.path().join("mksquashfs").display().to_string(),
            ..Config::default()
        };
        let mut config = config;
        config.hooks.parallax_imagestore_create = bin.join("hook").display().to_string();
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
