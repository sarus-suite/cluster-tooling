use assert_cmd::Command;
use hpc_image_store::{ImageSelector, Store, StoreConfig};
use predicates::prelude::*;
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tempfile::{TempDir, tempdir};

const SOURCE: &str = "registry.example/image:release";

struct Fixture {
    directory: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            directory: tempdir().unwrap(),
        };
        fs::create_dir(fixture.root().join("bin")).unwrap();
        fs::create_dir(fixture.root().join("runtime")).unwrap();
        for tool in ["skopeo", "podman", "parallax", "hook"] {
            let path = fixture.root().join("bin").join(tool);
            fs::write(
                &path,
                include_str!("../../hpc-image-store/tests/fixtures/image-service-tools.py"),
            )
            .unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let config = fixture.root().join("config/sarus-suite");
        fs::create_dir_all(&config).unwrap();
        fs::write(config.join("pull.conf"), format!(
            "hpc_image_store = {:?}\nparallax_imagestore = {:?}\npodman_path = {:?}\nparallax_path = {:?}\nskopeo_path = {:?}\nmksquashfs_path = {:?}\n[hooks]\nparallax_imagestore_create = {:?}\n",
            fixture.root().join("hpc-image-store"),
            fixture.root().join("parallax-store"),
            fixture.root().join("bin/podman"),
            fixture.root().join("bin/parallax"),
            fixture.root().join("bin/skopeo"),
            fixture.root().join("mksquashfs"),
            fixture.root().join("bin/hook"),
        )).unwrap();
        fixture.select_image("first");
        fixture
    }

    fn root(&self) -> &Path {
        self.directory.path()
    }

    fn select_image(&self, revision: &str) {
        let output = std::process::Command::new("/usr/bin/python3")
            .arg(self.root().join("bin/skopeo"))
            .env("PULL_FIXTURE", self.root())
            .args(["--prepare", revision])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn resolved(&self) -> String {
        format!(
            "registry.example/image@{}",
            fs::read_to_string(self.root().join("root")).unwrap()
        )
    }

    fn command(&self) -> Command {
        let mut paths = vec![self.root().join("bin")];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let mut command = Command::cargo_bin("sarusctl").unwrap();
        command
            .current_dir(self.root())
            .env("PATH", std::env::join_paths(paths).unwrap())
            .env("PULL_FIXTURE", self.root())
            .env("XDG_RUNTIME_DIR", self.root().join("runtime"))
            .env("XDG_CONFIG_HOME", self.root().join("config"))
            .env("XDG_CONFIG_DIRS", self.root().join("system-config"))
            .env("REGISTRY_AUTH_FILE", self.root().join("auth.json"))
            .env("CONTAINERS_STORAGE_CONF", self.root().join("storage.conf"))
            .env_remove("FAIL_STAGE")
            .env_remove("FAIL_CLEANUP");
        command
    }

    fn calls(&self) -> Vec<Value> {
        let contents = fs::read_to_string(self.root().join("calls")).unwrap_or_default();
        contents
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn store(&self, path: impl AsRef<Path>) -> Store {
        Store::new(StoreConfig::new(self.root().join(path)).unwrap())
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
fn pull_overrides_and_digest_inputs_use_the_selected_store() {
    for tagged in [false, true] {
        let fixture = Fixture::new();
        let resolved = fixture.resolved();
        let source = if tagged {
            resolved.replace('@', ":release@")
        } else {
            resolved.clone()
        };
        fixture
            .command()
            .arg("--hpc-image-store")
            .arg(fixture.root().join("selected-hpc"))
            .args([
                "--parallax-imagestore",
                "selected-parallax",
                "--verbose",
                "pull",
                &source,
            ])
            .assert()
            .success();
        assert_eq!(
            fixture
                .store("selected-hpc")
                .resolve(&ImageSelector::new(&source).unwrap())
                .unwrap(),
            Some(resolved)
        );
        assert!(!fixture.root().join("hpc-image-store").exists());
        assert!(fixture.root().join("selected-parallax").is_dir());
    }
}

#[test]
fn pull_normalizes_short_names_for_registry_and_podman() {
    let canonical = "docker.io/library/alpine:latest";
    let selector = ImageSelector::new(canonical).unwrap();
    for source in ["alpine", "podman:alpine"] {
        let fixture = Fixture::new();
        let resolved = format!(
            "{}@{}",
            selector.name(),
            fs::read_to_string(fixture.root().join("root")).unwrap()
        );
        fixture
            .command()
            .env("EXPECTED_REFERENCE", &resolved)
            .env("PODMAN_SOURCE", canonical)
            .args(["pull", source])
            .assert()
            .success();
        assert_eq!(
            fixture.store("hpc-image-store").resolve(&selector).unwrap(),
            Some(resolved)
        );
    }
}

#[test]
fn pull_rejects_invalid_references_before_store_setup_or_transfers() {
    let fixture = Fixture::new();
    for image in [
        "alpine:",
        "docker://alpine:3.22",
        "alpine@sha256:abc",
        "podman:",
        "podman://alpine:3.22",
    ] {
        fixture
            .command()
            .args(["pull", image])
            .assert()
            .code(1)
            .stderr(predicate::str::contains("invalid image reference"));
        assert!(fixture.calls().is_empty());
        assert!(!fixture.root().join("hpc-image-store").exists());
        assert!(!fixture.root().join("parallax-store").exists());
        assert!(!fixture.root().join("runtime/sarus-suite").exists());
    }
}

#[test]
fn pull_rejects_invalid_store_paths() {
    let fixture = Fixture::new();

    fs::write(fixture.root().join("blocked-parent"), "file").unwrap();
    fixture
        .command()
        .arg("--hpc-image-store")
        .arg(fixture.root().join("blocked-parent/store"))
        .args(["pull", SOURCE])
        .assert()
        .code(1)
        .stderr(
            predicate::str::contains("invalid HPC image-store parent store location").and(
                predicate::str::contains("location exists but is not a directory"),
            ),
        );
    assert!(fixture.root().join("blocked-parent").is_file());
    assert!(!fixture.root().join("blocked-parent/store").exists());
    assert!(fixture.calls().is_empty());
    assert!(!fixture.root().join("parallax-store").exists());
    fs::write(fixture.root().join("calls"), "").unwrap();

    let occupied: PathBuf = fixture.root().join("occupied");
    fs::create_dir(&occupied).unwrap();
    fs::write(occupied.join("keep"), "preserved").unwrap();
    fixture
        .command()
        .arg("--hpc-image-store")
        .arg(&occupied)
        .args(["pull", SOURCE])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("invalid store entry"));
    assert_eq!(
        fs::read_to_string(occupied.join("keep")).unwrap(),
        "preserved"
    );
    assert!(!occupied.join("store.json").exists());
    assert!(fixture.calls().is_empty());
    assert!(!fixture.root().join("parallax-store").exists());
}

fn run_input(fixture: &Fixture, yaml: bool) -> PathBuf {
    let path = fixture
        .root()
        .join(if yaml { "pod.yaml" } else { "job.toml" });
    let contents = if yaml {
        format!(
            "apiVersion: v1\nkind: Pod\nmetadata:\n  name: training-pod\nspec:\n  containers:\n    - name: app\n      image: {SOURCE}\n"
        )
    } else {
        format!("image = {SOURCE:?}\n")
    };
    fs::write(&path, contents).unwrap();
    path
}

#[test]
fn run_acquires_images_from_missing_empty_and_pending_stores() {
    for state in ["missing", "empty", "pending"] {
        for yaml in [false, true] {
            let fixture = Fixture::new();
            match state {
                "empty" => fs::create_dir(fixture.root().join("hpc-image-store")).unwrap(),
                "pending" => {
                    fixture.store("hpc-image-store").list().unwrap();
                    fs::write(
                        fixture.root().join("hpc-image-store/.store-init-pending"),
                        "",
                    )
                    .unwrap();
                }
                _ => {}
            }
            let input = run_input(&fixture, yaml);
            let original = fs::read(&input).unwrap();
            fixture
                .command()
                .args(["run", input.to_str().unwrap(), "true"])
                .assert()
                .success();
            assert_eq!(fs::read(&input).unwrap(), original);
            assert_eq!(
                fixture
                    .store("hpc-image-store")
                    .resolve(&ImageSelector::new(SOURCE).unwrap())
                    .unwrap(),
                Some(fixture.resolved())
            );
            let calls = fixture.calls();
            let registry_calls: Vec<_> = calls
                .iter()
                .filter(|entry| {
                    entry["tool"] == "skopeo"
                        && args(entry).iter().any(|arg| arg.starts_with("docker://"))
                })
                .collect();
            assert_eq!(registry_calls.len(), 2, "{state}, yaml={yaml}");
            if yaml {
                assert_eq!(
                    fs::read(fixture.root().join("manifest-play")).unwrap(),
                    fs::read(fixture.root().join("manifest-down")).unwrap()
                );
                let prepared =
                    fs::read_to_string(fixture.root().join("manifest-path-play")).unwrap();
                assert_eq!(
                    prepared,
                    fs::read_to_string(fixture.root().join("manifest-path-down")).unwrap()
                );
                assert!(!Path::new(&prepared).exists());
            } else {
                assert_eq!(
                    fs::read_to_string(fixture.root().join("executed")).unwrap(),
                    fixture.resolved()
                );
            }
            assert_eq!(
                fs::read_dir(fixture.root().join("runtime/sarus-suite"))
                    .unwrap()
                    .count(),
                0
            );
        }
    }
}

#[test]
fn run_exports_cached_images_without_refreshing_the_registry() {
    for yaml in [false, true] {
        let fixture = Fixture::new();
        let input = run_input(&fixture, yaml);
        let resolved = fixture.resolved();
        // Stop after acquisition to leave the image cached only in the HPC store.
        fixture
            .command()
            .env("FAIL_STAGE", "export")
            .args(["pull", SOURCE])
            .assert()
            .code(1);
        for prepared in [false, true] {
            fs::write(fixture.root().join("calls"), "").unwrap();
            fixture
                .command()
                .env("WORKLOAD_EXIT_CODE", "7")
                .args(["run", input.to_str().unwrap(), "true"])
                .assert()
                .code(7);
            let calls = fixture.calls();
            assert!(
                !calls
                    .iter()
                    .any(|entry| args(entry).iter().any(|arg| arg.starts_with("docker://")))
            );
            assert_eq!(
                calls
                    .iter()
                    .filter(|entry| entry["tool"] == "skopeo"
                        && args(entry).contains(&"copy")
                        && !args(entry).contains(&"--help"))
                    .count(),
                usize::from(!prepared)
            );
            assert_eq!(
                calls
                    .iter()
                    .filter(|entry| args(entry).contains(&"--migrate"))
                    .count(),
                usize::from(!prepared)
            );
            assert_eq!(
                fs::read_to_string(fixture.root().join("migrated")).unwrap(),
                resolved
            );
        }
        // A changed registry tag must not replace the locally cached identity during run.
        fixture.select_image("second");
        fs::write(fixture.root().join("calls"), "").unwrap();
        fixture
            .command()
            .env("EXPECTED_REFERENCE", &resolved)
            .args(["run", input.to_str().unwrap(), "true"])
            .assert()
            .success();
        assert!(
            !fixture
                .calls()
                .iter()
                .any(|entry| entry["tool"] == "skopeo")
        );
    }
}

#[test]
fn run_rejects_damaged_and_inaccessible_stores_without_acquisition() {
    for state in ["occupied", "damaged", "inaccessible"] {
        if state == "inaccessible" && users::get_effective_uid() == 0 {
            continue; // Root bypasses these permission restrictions.
        }
        let fixture = Fixture::new();
        let input = run_input(&fixture, false);
        let root = fixture.root().join("hpc-image-store");
        if state == "occupied" {
            fs::create_dir(&root).unwrap();
            fs::write(root.join("keep"), "preserved").unwrap();
        } else {
            fixture.store("hpc-image-store").list().unwrap();
            if state == "damaged" {
                fs::write(root.join("store.json"), "invalid marker").unwrap();
            } else {
                fs::set_permissions(
                    root.join("locks/store.lock"),
                    fs::Permissions::from_mode(0o000),
                )
                .unwrap();
            }
        }
        fixture
            .command()
            .args(["run", input.to_str().unwrap()])
            .assert()
            .code(1)
            .stderr(predicate::str::contains(match state {
                "damaged" => "invalid store metadata",
                "inaccessible" => "Permission denied",
                _ => "invalid store entry",
            }));
        if state == "inaccessible" {
            fs::set_permissions(
                root.join("locks/store.lock"),
                fs::Permissions::from_mode(0o600),
            )
            .unwrap();
        }
        assert!(
            !fixture
                .calls()
                .iter()
                .any(|entry| entry["tool"] == "skopeo")
        );
        if state == "occupied" {
            assert_eq!(fs::read_to_string(root.join("keep")).unwrap(), "preserved");
        }
    }
}

#[test]
fn run_retains_prepared_yaml_when_teardown_fails() {
    let fixture = Fixture::new();
    let input = run_input(&fixture, true);
    fixture
        .command()
        .env("FAIL_STAGE", "down")
        .args(["run", input.to_str().unwrap()])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("rootdirs retained"));
    let prepared = fs::read_to_string(fixture.root().join("manifest-path-down")).unwrap();
    assert!(Path::new(&prepared).is_file());
    assert_eq!(
        fs::read(&prepared).unwrap(),
        fs::read(fixture.root().join("manifest-play")).unwrap()
    );
}

#[test]
fn run_yaml_preserves_octal_numbers_and_other_scalar_spellings() {
    let fixture = Fixture::new();
    let input = fixture.root().join("pod.yaml");
    let original = format!(
        "# Grüße 🐧\r\napiVersion: v1\r\nkind: Pod\r\nmetadata:\r\n  name: training-pod\r\n  annotations:\r\n    quoted: '01000'\r\nspec:\r\n  securityContext:\r\n    runAsUser: 01000\r\n  containers:\r\n    - name: app\r\n      image: {SOURCE} # preserve comment\r\n      securityContext:\r\n        privileged: yes\r\n"
    );
    fs::write(&input, &original).unwrap();
    fixture
        .command()
        .args(["run", input.to_str().unwrap(), "true"])
        .assert()
        .success();

    let expected = original.replace(SOURCE, &format!("\"{}\"", fixture.resolved()));
    for phase in ["play", "down"] {
        let prepared =
            fs::read_to_string(fixture.root().join(format!("manifest-{phase}"))).unwrap();
        assert_eq!(prepared, expected);
        // Check the source spelling; the inspection tree is not the input passed to Podman.
        // Leaving 01000 unquoted preserves Podman's interpretation as UID 512.
        assert!(prepared.contains("runAsUser: 01000\r\n"));
    }
    assert_eq!(fs::read_to_string(input).unwrap(), original);
}

#[test]
fn run_cli_store_overrides_take_precedence_over_edf_annotations() {
    let fixture = Fixture::new();
    let input = run_input(&fixture, false);
    let annotated_hpc = fixture.root().join("annotated-hpc");
    let annotated_parallax = fixture.root().join("annotated-parallax");
    fs::write(
        &input,
        format!(
            "image = {SOURCE:?}\n[annotations]\n\"com.sarus.hpc_image_store\" = {annotated_hpc:?}\n\"com.sarus.parallax_imagestore\" = {annotated_parallax:?}\n"
        ),
    ).unwrap();
    let selected_parallax = fixture.root().join("selected-parallax");
    fixture
        .command()
        .arg("--hpc-image-store")
        .arg(fixture.root().join("selected-hpc"))
        .arg("--parallax-imagestore")
        .arg(&selected_parallax)
        .arg("run")
        .arg(&input)
        .arg("true")
        .assert()
        .success();

    let resolved = fixture.resolved();
    assert_eq!(
        fixture
            .store("selected-hpc")
            .resolve(&ImageSelector::new(SOURCE).unwrap())
            .unwrap(),
        Some(resolved.clone())
    );
    let calls = fixture.calls();
    let migration = calls
        .iter()
        .find(|entry| entry["tool"] == "parallax" && args(entry).contains(&"--migrate"))
        .unwrap();
    let arguments = args(migration);
    let store_index = arguments
        .iter()
        .position(|arg| *arg == "--roStoragePath")
        .unwrap()
        + 1;
    assert_eq!(arguments[store_index], selected_parallax.to_str().unwrap());
    assert_eq!(
        fs::read_to_string(fixture.root().join("migrated")).unwrap(),
        resolved
    );
    assert!(selected_parallax.is_dir());
    assert!(!annotated_hpc.exists());
    assert!(!annotated_parallax.exists());
}

#[test]
fn run_digest_inputs_honor_store_overrides() {
    for yaml in [false, true] {
        let fixture = Fixture::new();
        let input = run_input(&fixture, yaml);
        let resolved = fixture.resolved();
        let source = if yaml {
            resolved.replace('@', ":release@")
        } else {
            resolved.clone()
        };
        let contents = fs::read_to_string(&input).unwrap().replace(SOURCE, &source);
        fs::write(&input, &contents).unwrap();
        fixture
            .command()
            .arg("--hpc-image-store")
            .arg(fixture.root().join("selected-hpc"))
            .args([
                "--parallax-imagestore",
                "selected-parallax",
                "--verbose",
                "run",
                input.to_str().unwrap(),
                "true",
            ])
            .assert()
            .success();
        assert_eq!(
            fixture
                .store("selected-hpc")
                .resolve(&ImageSelector::new(&source).unwrap())
                .unwrap(),
            Some(resolved)
        );
        assert!(fixture.root().join("selected-parallax").is_dir());
        assert!(!fixture.root().join("hpc-image-store").exists());
        assert!(!fixture.root().join("parallax-store").exists());
        assert_eq!(fs::read_to_string(input).unwrap(), contents);
    }
}

#[test]
fn pull_cleans_runtime_directory_when_storage_path_is_invalid() {
    let fixture = Fixture::new();
    let runtime = fixture.root().join("runtime+invalid");
    fs::create_dir(&runtime).unwrap();
    fixture
        .command()
        .env("XDG_RUNTIME_DIR", &runtime)
        .args(["pull", SOURCE])
        .assert()
        .code(1)
        .stderr(predicate::str::contains(
            "cannot be represented in a storage specifier",
        ));
    assert_eq!(
        fs::read_dir(runtime.join("sarus-suite")).unwrap().count(),
        0
    );
    assert!(!fixture.root().join("export-storage").exists());
}

#[test]
fn relative_hpc_override_rejects_pull_and_run_before_running_tools() {
    for operation in ["pull", "run-edf", "run-yaml"] {
        let fixture = Fixture::new();
        let mut command = fixture.command();
        command.args(["--hpc-image-store", "selected-hpc"]);
        let input = if operation == "pull" {
            command.args(["pull", SOURCE]);
            None
        } else {
            let path = run_input(&fixture, operation == "run-yaml");
            let original = fs::read(&path).unwrap();
            command.arg("run").arg(&path).arg("true");
            Some((path, original))
        };
        command
            .assert()
            .code(1)
            .stdout(predicate::str::is_empty())
            .stderr(predicate::str::contains(
                "--hpc-image-store value must be an absolute path",
            ));
        assert!(fixture.calls().is_empty(), "{operation}");
        assert!(!fixture.root().join("selected-hpc").exists());
        assert!(!fixture.root().join("hpc-image-store").exists());
        assert!(!fixture.root().join("parallax-store").exists());
        assert_eq!(
            fs::read_dir(fixture.root().join("runtime"))
                .unwrap()
                .count(),
            0
        );
        if let Some((path, original)) = input {
            assert_eq!(fs::read(path).unwrap(), original);
        }
    }
}

#[test]
fn migration_error_retains_cleanup_failure_diagnostic() {
    let fixture = Fixture::new();
    fixture
        .command()
        .env("FAIL_STAGE", "migrate")
        .env("FAIL_CLEANUP", "1")
        .args(["pull", SOURCE])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("migrate diagnostic"))
        .stderr(predicate::str::contains(
            "failed to clean disposable Podman store",
        ))
        .stderr(predicate::str::contains("cleanup diagnostic"));
}

#[test]
fn podman_pull_uses_the_configured_containers_storage() {
    let fixture = Fixture::new();

    fixture
        .command()
        .args(["pull", &format!("podman:{SOURCE}")])
        .assert()
        .success();

    let expected_source = format!("containers-storage:{}", "b".repeat(64));
    let calls = fixture.calls();
    let import = calls
        .iter()
        .find(|entry| entry["tool"] == "skopeo" && args(entry).contains(&expected_source.as_str()))
        .expect("sarusctl should import the image from Podman storage");

    assert_eq!(
        import["storage"],
        fixture.root().join("storage.conf").to_str().unwrap()
    );
}
