use std::{fs, os::unix::fs::PermissionsExt, path::Path};

const TOOL: &str = include_str!("../fixtures/image-service-tools.py");

pub fn install(directory: &Path, path: &Path, name: &str) {
    let root = serde_json::to_string(directory.to_str().unwrap()).unwrap();
    let script = TOOL
            .replace(
                "directory = pathlib.Path(os.environ[\"PULL_FIXTURE\"])",
                &format!(
                    "directory = pathlib.Path({root})\nos.environ.pop(\"EXPECTED_REFERENCE\", None)"
                ),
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
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}
