use assert_cmd::Command;
use predicates::prelude::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use tempfile::tempdir;

fn fixture(name: &str) -> String {
    format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn help_lists_subcommands() {
    let mut cmd = Command::cargo_bin("sarusctl").unwrap();
    cmd.arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("--verbose"))
        .stdout(predicate::str::contains("--parallax-imagestore"))
        .stdout(predicate::str::contains("--hpc-image-store"))
        .stdout(predicate::str::contains("validate"))
        .stdout(predicate::str::contains("render"))
        .stdout(predicate::str::contains("images"))
        .stdout(predicate::str::contains("  image "))
        .stdout(predicate::str::contains("pull"))
        .stdout(predicate::str::contains("rmi"))
        .stdout(predicate::str::contains("run"));
}

#[test]
fn version_prints_package_version() {
    let mut cmd = Command::cargo_bin("sarusctl").unwrap();
    cmd.arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains(env!("CARGO_PKG_VERSION")));
}

#[test]
fn help_accepts_top_level_verbose_flag() {
    let mut cmd = Command::cargo_bin("sarusctl").unwrap();
    cmd.args(["--verbose", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("--verbose"));
}

#[test]
fn validate_accepts_top_level_verbose_flag() {
    let mut cmd = Command::cargo_bin("sarusctl").unwrap();
    cmd.args(["--verbose", "validate", &fixture("valid.toml")])
        .assert()
        .success()
        .stdout(predicate::str::contains("is a valid EDF file"));
}

#[test]
fn validate_accepts_top_level_parallax_imagestore_flag() {
    let mut cmd = Command::cargo_bin("sarusctl").unwrap();
    cmd.args([
        "--parallax-imagestore",
        "/tmp/sarusctl-imagestore",
        "validate",
        &fixture("valid.toml"),
    ])
    .assert()
    .success()
    .stdout(predicate::str::contains("is a valid EDF file"));
}

#[test]
fn validate_rejects_parallax_imagestore_flag_after_subcommand() {
    let mut cmd = Command::cargo_bin("sarusctl").unwrap();
    cmd.args([
        "validate",
        &fixture("valid.toml"),
        "--parallax-imagestore",
        "/tmp/sarusctl-imagestore",
    ])
    .assert()
    .failure()
    .stderr(predicate::str::contains(
        "unexpected argument '--parallax-imagestore'",
    ));
}

#[test]
fn validate_valid_edf_text_output() {
    let mut cmd = Command::cargo_bin("sarusctl").unwrap();
    cmd.args(["validate", &fixture("valid.toml")])
        .assert()
        .success()
        .stdout(predicate::str::contains("is a valid EDF file"));
}

#[test]
fn validate_invalid_edf_text_output() {
    let mut cmd = Command::cargo_bin("sarusctl").unwrap();
    cmd.args(["validate", &fixture("invalid.toml")])
        .assert()
        .code(1)
        .stdout(predicate::str::contains("is an INVALID EDF file"))
        .stderr(predicate::str::contains(
            "not valid under any of the schemas",
        ));
}

#[test]
fn validate_valid_edf_json_output() {
    let mut cmd = Command::cargo_bin("sarusctl").unwrap();
    cmd.args(["validate", "--output", "json", &fixture("valid.toml")])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"return_code\": 0"))
        .stdout(predicate::str::contains("\"stderr\": \"\""));
}

#[test]
fn validate_invalid_edf_json_output() {
    let mut cmd = Command::cargo_bin("sarusctl").unwrap();
    cmd.args(["validate", "--output", "json", &fixture("invalid.toml")])
        .assert()
        .code(1)
        .stdout(predicate::str::contains("\"return_code\": 1"))
        .stdout(predicate::str::contains(
            "not valid under any of the schemas",
        ));
}

#[test]
fn render_valid_edf_output() {
    let mut cmd = Command::cargo_bin("sarusctl").unwrap();
    cmd.args(["render", &fixture("valid.toml")])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"image\": \"alpine:3.22\""));
}

#[test]
fn render_invalid_edf_output() {
    let mut cmd = Command::cargo_bin("sarusctl").unwrap();
    cmd.args(["render", &fixture("invalid.toml")])
        .assert()
        .code(1)
        .stderr(predicate::str::contains(
            "not valid under any of the schemas",
        ));
}

#[test]
fn run_invalid_input_returns_readable_error() {
    let mut cmd = Command::cargo_bin("sarusctl").unwrap();
    cmd.args(["run", &fixture("not-edf-not-yaml.txt")])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("Error 022"))
        .stderr(predicate::str::contains("doesn't end with .toml"));
}

#[test]
fn image_help_lists_copy() {
    Command::cargo_bin("sarusctl")
        .unwrap()
        .args(["image", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Usage: sarusctl image"))
        .stdout(predicate::str::contains("  copy "));
}

#[test]
fn image_copy_help_documents_arguments_and_endpoint_defaults() {
    Command::cargo_bin("sarusctl")
        .unwrap()
        .args(["image", "copy", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("<SOURCE>"))
        .stdout(predicate::str::contains("[DESTINATION]"))
        .stdout(predicate::str::contains(
            "name and tag derived from the source",
        ))
        .stdout(predicate::str::contains("--from-store <PATH>"))
        .stdout(predicate::str::contains("--to-store <PATH>"))
        .stdout(predicate::str::contains("--replace"))
        .stdout(predicate::str::contains(
            "Replace an existing destination reference",
        ))
        .stdout(predicate::str::contains(
            "Supply at least one of --from-store and --to-store",
        ))
        .stdout(predicate::str::contains("Both may be supplied"))
        .stdout(predicate::str::contains(
            "An omitted endpoint uses the HPC store from configuration files",
        ))
        .stdout(predicate::str::contains("top-level --hpc-image-store"));
}

#[test]
fn image_copy_requires_source_and_an_explicit_endpoint() {
    Command::cargo_bin("sarusctl")
        .unwrap()
        .args(["image", "copy", "--to-store", "/to"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("required arguments"))
        .stderr(predicate::str::contains("<SOURCE>"));

    for prefix in [&[][..], &["--hpc-image-store", "/default"][..]] {
        Command::cargo_bin("sarusctl")
            .unwrap()
            .args(prefix)
            .args(["image", "copy", "alpine"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("required arguments"))
            .stderr(predicate::str::contains("--from-store"))
            .stderr(predicate::str::contains("--to-store"));
    }
}

#[test]
fn image_copy_rejects_extra_positionals_and_unsupported_options() {
    for (extra_args, unexpected) in [
        (&["base:stable", "extra"][..], "extra"),
        (&["--notes", "note"][..], "--notes"),
        (&["--platform", "linux/amd64"][..], "--platform"),
        (&["--json"][..], "--json"),
        (&["--skopeo", "/bin/skopeo"][..], "--skopeo"),
        (&["--hpc-image-store", "/default"][..], "--hpc-image-store"),
    ] {
        Command::cargo_bin("sarusctl")
            .unwrap()
            .args(["image", "copy", "alpine", "--to-store", "/to"])
            .args(extra_args)
            .assert()
            .code(2)
            .stderr(predicate::str::contains(format!(
                "unexpected argument '{unexpected}'"
            )));
    }
}

#[test]
fn image_copy_accepts_either_or_both_endpoints_and_dispatches_to_validation() {
    let directory = tempdir().unwrap();
    let config_home = directory.path().join("config");
    let config = config_home.join("sarus-suite");
    fs::create_dir_all(&config).unwrap();
    let default_store = directory.path().join("default-store");
    fs::write(
        config.join("copy.conf"),
        format!("hpc_image_store = {default_store:?}\n"),
    )
    .unwrap();

    for (args, invalid_option) in [
        (
            &["image", "copy", "alpine", "--from-store", "relative"][..],
            "--from-store",
        ),
        (
            &["image", "copy", "alpine", "--to-store", "relative"][..],
            "--to-store",
        ),
        (
            &[
                "--hpc-image-store",
                "/override",
                "image",
                "copy",
                "alpine",
                "base:stable",
                "--from-store",
                "/from",
                "--to-store",
                "relative",
                "--replace",
            ][..],
            "--to-store",
        ),
    ] {
        Command::cargo_bin("sarusctl")
            .unwrap()
            .env("XDG_CONFIG_HOME", &config_home)
            .env("XDG_CONFIG_DIRS", directory.path().join("system-config"))
            .args(args)
            .assert()
            .code(1)
            .stdout(predicate::str::is_empty())
            .stderr(predicate::str::contains(format!(
                "{invalid_option} value must be an absolute path"
            )));
    }
}

#[test]
fn registry_auth_commands_forward_podman_args() {
    let directory = tempdir().unwrap();
    let config_home = directory.path().join("config");
    let config = config_home.join("sarus-suite");
    fs::create_dir_all(&config).unwrap();

    let podman = directory.path().join("podman");
    fs::write(&podman, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
    fs::set_permissions(&podman, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        config.join("auth.conf"),
        format!("podman_path = {podman:?}\n"),
    )
    .unwrap();

    for args in [
        &["login", "--username", "alice", "registry.example.com"][..],
        &["logout", "--all"][..],
        &["logout", "--", "--all"][..],
        &["login", "--", "registry.example.com"][..],
    ] {
        Command::cargo_bin("sarusctl")
            .unwrap()
            .env("XDG_CONFIG_HOME", &config_home)
            .env("XDG_CONFIG_DIRS", directory.path().join("system-config"))
            .args(args)
            .assert()
            .success()
            .stdout(format!("{}\n", args.join("\n")));
    }
}
