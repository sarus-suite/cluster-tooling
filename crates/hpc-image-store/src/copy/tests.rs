use super::*;
use crate::{
    Acquisition,
    mutation::{Phase, Record},
    oci,
    test_snapshot::snapshot,
    test_support::{NestedImages, SharedImages, SyntheticImage, complete_image_with_metadata},
};
use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    fs,
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::Path,
};

const FLAGS: [&str; 3] = [
    "--preserve-digests",
    "--src-shared-blob-dir",
    "--dest-shared-blob-dir",
];

const TOOL: &str = r#"#!/usr/bin/python3
import json, os, pathlib, sys

a = sys.argv[1:]
tool = pathlib.Path(__file__)
config = json.loads(tool.with_suffix('.json').read_text())
with tool.with_suffix('.log').open('a') as log:
    log.write(json.dumps(a) + '\n')
if a == ['copy', '--help']:
    print(config['help'])
    sys.exit(0)

assert len(a) == 8
assert a[:3] == ['copy', '--preserve-digests', '--src-shared-blob-dir']
assert a[4] == '--dest-shared-blob-dir'
assert a[6].startswith('oci:') and a[7].startswith('oci:')
source = pathlib.Path(os.path.normpath(a[6][4:]))
stage = pathlib.Path(os.path.normpath(a[7][4:]))
source_blobs = pathlib.Path(os.path.normpath(a[3]))
stage_blobs = pathlib.Path(os.path.normpath(a[5]))
assert source.parent.name == 'raw_images'
assert source_blobs == source.parent.parent / 'blobs'
assert stage.name == 'layout' and stage.parent.name.startswith('operation-')
assert stage.parent.parent.name == 'tmp' and stage_blobs == stage.parent / 'blobs'

lock_ids = set()
for name in os.listdir('/proc/self/fd'):
    try:
        stat = os.fstat(int(name))
    except OSError:
        continue
    lock_ids.add((stat.st_dev, stat.st_ino))
for root in [source.parent.parent, stage.parent.parent.parent]:
    stat = (root / 'locks/store.lock').stat()
    assert (stat.st_dev, stat.st_ino) in lock_ids

if config.get('fail'):
    sys.exit('controlled Skopeo failure')
if 'fixture' in config:
    source = pathlib.Path(config['fixture'])
    source_blobs = source / 'blobs'
for name in ['oci-layout', 'index.json']:
    (stage / name).write_bytes((source / name).read_bytes())
root, = json.loads((source / 'index.json').read_bytes())['manifests']
def copy_blob(descriptor):
    digest = descriptor['digest'].split(':')[1]
    data = (source_blobs / 'sha256' / digest).read_bytes()
    (stage_blobs / 'sha256' / digest).write_bytes(data)
    return data
manifest = json.loads(copy_blob(root))
copy_blob(manifest['config'])
for layer in manifest['layers']:
    copy_blob(layer)
"#;

struct Fixture {
    directory: tempfile::TempDir,
    source: Store,
    destination: Store,
    context: CopyContext,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let source = store(&directory.path().join("source"));
        let destination = store(&directory.path().join("destination"));
        let skopeo = directory.path().join("skopeo");
        fs::write(&skopeo, TOOL).unwrap();
        fs::set_permissions(&skopeo, fs::Permissions::from_mode(0o700)).unwrap();
        let fixture = Self {
            directory,
            source,
            destination,
            context: CopyContext { skopeo },
        };
        fixture.configure(json!({"help": FLAGS.join(" ")}));
        fixture
    }

    fn configure(&self, config: Value) {
        fs::write(
            self.context.skopeo.with_extension("json"),
            serde_json::to_vec(&config).unwrap(),
        )
        .unwrap();
    }

    fn tool_calls(&self) -> Vec<Vec<String>> {
        let log = self.context.skopeo.with_extension("log");
        if !log.exists() {
            return Vec::new();
        }
        fs::read_to_string(log)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn copy(
        &self,
        source: &str,
        destination: Option<&str>,
        options: &CopyOptions,
    ) -> Result<CopyReport> {
        self.destination.copy_from(
            &self.source,
            &selector(source),
            destination.map(selector).as_ref(),
            &self.context,
            options,
        )
    }

    fn tool_output(&self, image: &SyntheticImage) -> PathBuf {
        let path = self.directory.path().join(image.root.digest.hex());
        let blobs = path.join("blobs/sha256");
        fs::create_dir_all(&blobs).unwrap();
        oci::write_layout(&path, &image.root).unwrap();
        for (digest, bytes) in &image.objects {
            fs::write(blobs.join(digest.hex()), bytes).unwrap();
        }
        path
    }
}

fn store(path: &Path) -> Store {
    Store::new(crate::StoreConfig::new(path).unwrap())
}

fn selector(value: &str) -> ImageSelector {
    ImageSelector::new(value).unwrap()
}

fn seed(store: &Store, name: &str, image: &SyntheticImage, notes: Option<&str>) -> PathBuf {
    let reference = LocalRef::new(name).unwrap();
    let guard = store.prepare(Operation::Import).unwrap();
    let mut mutation = Mutation::begin(&guard, &reference, Kind::Import).unwrap();
    let mut metadata = RefMetadata::new(reference, image.root.digest.clone());
    metadata.notes = notes.map(str::to_owned);
    metadata.acquired_at_unix_seconds = 1;
    metadata.content.size_bytes = 1; // Deliberately stale cached display data.
    let stage = complete_image_with_metadata(mutation.stage().unwrap(), image, metadata);
    let raw = mutation.publish(stage).unwrap();
    mutation.finish().unwrap();
    raw
}

fn assert_idle(store: &Store) {
    assert!(!crate::recovery::pending(&store.layout).unwrap());
    assert!(
        fs::read_dir(store.layout.staging())
            .unwrap()
            .next()
            .is_none()
    );
}

#[test]
fn literal_naming_uses_the_requested_selector_and_pins_content_by_digest() {
    let fixture = Fixture::new();
    let images = SharedImages::new();
    seed(
        &fixture.source,
        "analysis/tool:release",
        &images.original,
        None,
    );
    seed(&fixture.source, "analysis/tool:old", &images.keeper, None);
    seed(
        &fixture.source,
        "Host.example:5000/team/tool:Release",
        &images.original,
        None,
    );
    let digest = &images.original.root.digest;
    let ignored = &images.keeper.root.digest;
    let prefix = &digest.hex()[..12];
    let tag = "analysis/tool:release";
    let by_digest = format!("analysis/tool@{digest}");
    let combined = format!("analysis/tool:old@{digest}");
    let combined_destination = format!("base:stable@{ignored}");
    for (source, destination, expected, ignored_digest) in [
        (tag, None, tag.to_owned(), None),
        (tag, Some("base:stable"), "base:stable".into(), None),
        (&by_digest, None, format!("analysis/tool:{prefix}"), None),
        (
            tag,
            Some(combined_destination.as_str()),
            "base:stable".into(),
            Some(ignored),
        ),
        (&combined, None, "analysis/tool:old".into(), None),
        (
            "Host.example:5000/team/tool:Release",
            None,
            "Host.example:5000/team/tool:Release".into(),
            None,
        ),
    ] {
        let report = fixture
            .copy(
                source,
                destination,
                &CopyOptions {
                    replace: true,
                    notes: None,
                },
            )
            .unwrap();
        assert_eq!(report.local_ref.as_str(), expected);
        assert_eq!(&report.stored_root, digest);
        assert_eq!(report.ignored_destination_digest.as_ref(), ignored_digest);
    }
    assert_idle(&fixture.destination);
}

#[test]
fn copy_builds_fresh_metadata_and_uses_private_staging() {
    let fixture = Fixture::new();
    let image = SharedImages::new().original;
    let source_raw = seed(
        &fixture.source,
        "analysis/tool:release",
        &image,
        Some("source notes"),
    );
    let root = fixture.source.config().root();
    let alias = fixture.directory.path().join("alias");
    std::os::unix::fs::symlink(fixture.directory.path(), &alias).unwrap();
    let anchored_source = store(&alias.join("source"));
    let source_before = snapshot(root);
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let requested = selector("analysis/tool:release");
    for (index, (notes, expected)) in [
        (None, "source notes"),
        (Some("override"), "override"),
        (Some(""), ""),
    ]
    .into_iter()
    .enumerate()
    {
        let destination = selector(&format!("copy:case{index}"));
        let report = fixture
            .destination
            .copy_from(
                &anchored_source,
                &requested,
                Some(&destination),
                &fixture.context,
                &CopyOptions {
                    replace: false,
                    notes: notes.map(str::to_owned),
                },
            )
            .unwrap();
        let guard = fixture.destination.prepare(Operation::Export).unwrap();
        let resolved = refs::read(&guard, &report.local_ref).unwrap();
        let metadata = resolved.metadata;
        assert_eq!(metadata.local_ref.as_str(), destination.as_str());
        assert_eq!(metadata.stored_root, image.root.digest);
        assert_eq!(metadata.content, report.content);
        assert_eq!(
            metadata.content.size_bytes,
            image
                .objects
                .values()
                .map(|bytes| bytes.len() as u64)
                .sum::<u64>()
        );
        let manifest: Value = serde_json::from_slice(&image.objects[&image.root.digest]).unwrap();
        assert_eq!(
            metadata.content.config_digest.as_str(),
            manifest["config"]["digest"]
        );
        assert_eq!(metadata.content.platform.architecture, "amd64");
        assert!(metadata.acquired_at_unix_seconds >= started);
        assert_eq!(metadata.notes.as_deref(), Some(expected));
        assert_eq!(
            metadata.acquisition,
            Acquisition::Copy {
                source_store: fs::canonicalize(root).unwrap(),
                requested_reference: requested.to_string(),
                resolved_digest: image.root.digest.clone(),
            }
        );
        assert_eq!(
            serde_json::to_value(&report).unwrap(),
            json!({
                "local_ref": destination.as_str(),
                "stored_root": image.root.digest,
                "content": metadata.content,
                "ignored_destination_digest": null,
            })
        );
        assert_idle(&fixture.destination);
    }
    let calls = fixture.tool_calls();
    assert_eq!(calls.len(), 6);
    let (pairs, _) = calls.as_chunks::<2>();
    for [probe, transfer] in pairs {
        assert_eq!(probe, &["copy", "--help"]);
        assert_eq!(
            Path::new(transfer[3].as_str()),
            fs::canonicalize(root).unwrap().join("blobs")
        );
        assert_eq!(
            Path::new(transfer[6].strip_prefix("oci:").unwrap()),
            fs::canonicalize(&source_raw).unwrap()
        );
    }
    assert_eq!(snapshot(root), source_before);
}

#[test]
fn symlink_parent_components_copy_between_the_locked_stores() {
    let fixture = Fixture::new();
    let root = fixture.directory.path();
    let actual = root.join("actual");
    fs::create_dir_all(actual.join("child")).unwrap();
    let alias = root.join("alias");
    std::os::unix::fs::symlink(actual.join("child"), &alias).unwrap();
    let actual_source = store(&actual.join("source"));
    let actual_destination = store(&actual.join("destination"));
    let aliased_source = store(&alias.join("../source"));
    let aliased_destination = store(&alias.join("../destination"));

    let name = "analysis/tool:release";
    let images = SharedImages::new();
    let source_raw = seed(&actual_source, name, &images.original, None);
    seed(&fixture.source, name, &images.keeper, None);
    fixture.destination.initialize().unwrap();
    let decoy_source_before = snapshot(fixture.source.config().root());
    let decoy_destination_before = snapshot(fixture.destination.config().root());
    let source_before = snapshot(actual_source.config().root());
    let report = aliased_destination
        .copy_from(
            &aliased_source,
            &selector(name),
            None,
            &fixture.context,
            &CopyOptions::default(),
        )
        .unwrap();
    assert_eq!(report.stored_root, images.original.root.digest);
    let guard = actual_destination.prepare(Operation::Export).unwrap();
    let committed = refs::read(&guard, &report.local_ref).unwrap();
    assert_eq!(committed.root.digest, report.stored_root);
    assert_idle(&actual_destination);
    assert_eq!(snapshot(actual_source.config().root()), source_before);
    assert_eq!(
        snapshot(fixture.source.config().root()),
        decoy_source_before
    );
    assert_eq!(
        snapshot(fixture.destination.config().root()),
        decoy_destination_before
    );

    let calls = fixture.tool_calls();
    let [probe, transfer] = calls.as_slice() else {
        panic!("expected a capability probe and one transfer: {calls:?}");
    };
    assert_eq!(probe, &["copy", "--help"]);
    assert_eq!(
        Path::new(&transfer[3]),
        fs::canonicalize(actual_source.config().root())
            .unwrap()
            .join("blobs")
    );
    assert_eq!(
        Path::new(transfer[6].strip_prefix("oci:").unwrap()),
        fs::canonicalize(source_raw).unwrap()
    );
    let stage_layout = Path::new(transfer[7].strip_prefix("oci:").unwrap());
    let stage = stage_layout.parent().unwrap();
    assert_eq!(stage_layout, stage.join("layout"));
    assert_eq!(Path::new(&transfer[5]), stage.join("blobs"));
    assert_eq!(
        stage.parent().unwrap(),
        fs::canonicalize(actual_destination.layout.staging()).unwrap()
    );
}

#[test]
fn replacement_reuses_immutable_blobs_and_reclaims_only_retired_content() {
    let fixture = Fixture::new();
    let images = SharedImages::new();
    let name = "analysis/tool:release";
    seed(&fixture.source, name, &images.original, None);
    let retired = seed(&fixture.destination, name, &images.original, None);
    let keeper = seed(
        &fixture.destination,
        "analysis/tool:keeper",
        &images.keeper,
        None,
    );
    let target = LocalRef::new(name).unwrap();
    assert!(
        matches!(fixture.copy(name, None, &CopyOptions::default()), Err(Error::RefExists(found)) if found == target)
    );
    assert!(fixture.tool_calls().is_empty());
    assert_idle(&fixture.destination);
    let options = CopyOptions {
        replace: true,
        notes: None,
    };
    assert!(matches!(
        fixture.source.copy_from(
            &fixture.source,
            &selector(name),
            None,
            &fixture.context,
            &options
        ),
        Err(Error::SameCopyStore { .. })
    ));

    seed(
        &fixture.source,
        "analysis/tool:update",
        &images.replacement,
        None,
    );
    let shared = fixture
        .destination
        .layout
        .blob(images.shared.first().unwrap());
    let shared_before = snapshot(&shared);
    let keeper_before = snapshot(&keeper);
    let report = fixture
        .copy("analysis/tool:update", Some(name), &options)
        .unwrap();
    assert_eq!(report.local_ref, target);
    assert_eq!(report.stored_root, images.replacement.root.digest);
    assert!(!retired.exists());
    for digest in &images.original_only {
        assert!(!fixture.destination.layout.blob(digest).exists());
    }
    for digest in images.keeper.digests().union(&images.replacement.digests()) {
        assert_eq!(
            fs::read(fixture.destination.layout.blob(digest)).unwrap(),
            *images
                .keeper
                .objects
                .get(digest)
                .or_else(|| images.replacement.objects.get(digest))
                .unwrap()
        );
    }
    assert_eq!(snapshot(&shared), shared_before);
    assert_eq!(snapshot(&keeper), keeper_before);
    assert_idle(&fixture.destination);
}

#[test]
fn invalid_naming_executable_and_oci_paths_fail_before_setup() {
    let fixture = Fixture::new();
    let image = SharedImages::new().original;
    let name = "analysis/tool:release";
    seed(&fixture.source, name, &image, None);
    let digest = &image.root.digest;
    let destination = format!("base@{digest}");
    let by_digest = format!("analysis/tool@{digest}");
    let combined = format!("{name}@{digest}");
    for source in [name, &by_digest, &combined] {
        let error = fixture
            .copy(source, Some(&destination), &CopyOptions::default())
            .unwrap_err();
        assert!(
            matches!(error, Error::InvalidCopyDestination { source_selector, destination: rejected }
            if source_selector == source && rejected == destination)
        );
        assert!(!fixture.destination.config().root().exists());
    }
    let source = selector(name);
    let options = CopyOptions::default();
    let no_executable = CopyContext {
        skopeo: PathBuf::new(),
    };
    assert!(
        matches!(fixture.destination.copy_from(&fixture.source, &source, None, &no_executable, &options),
        Err(Error::InvalidTransfer(reason)) if reason.contains("executable path is empty"))
    );

    let colon_source = store(&fixture.directory.path().join("colon:source"));
    let colon_destination = store(&fixture.directory.path().join("colon:destination"));
    seed(&colon_source, name, &image, None);
    for (source_store, destination_store) in [
        (&colon_source, &fixture.destination),
        (&fixture.source, &colon_destination),
    ] {
        assert!(
            matches!(destination_store.copy_from(source_store, &source, None, &fixture.context, &options),
            Err(Error::InvalidTransfer(reason)) if reason.contains("layout path containing ':'"))
        );
        assert!(!destination_store.config().root().exists());
    }
    assert!(fixture.tool_calls().is_empty());
}

#[test]
fn invalid_sources_and_missing_capabilities_create_no_mutation() {
    let fixture = Fixture::new();
    let image = SharedImages::new().original;
    let name = "analysis/tool:release";
    let invalid_parent = fixture
        .directory
        .path()
        .join(OsStr::from_bytes(b"parent-\xff"));
    fs::create_dir(&invalid_parent).unwrap();
    let invalid_source = store(&invalid_parent.join("store"));
    seed(&invalid_source, name, &image, None);
    let alias = fixture.directory.path().join("utf8-alias");
    std::os::unix::fs::symlink(&invalid_parent, &alias).unwrap();
    let source = store(&alias.join("store"));
    assert!(
        matches!(fixture.destination.copy_from(&source, &selector(name), None, &fixture.context, &CopyOptions::default()),
        Err(Error::InvalidTransfer(reason)) if reason.contains("must be UTF-8"))
    );
    assert_idle(&fixture.destination);

    let bad_raw = seed(&fixture.source, name, &image, None);
    let index_path = bad_raw.join("index.json");
    let index = fs::read(&index_path).unwrap();
    fs::write(&index_path, b"malformed").unwrap();
    assert!(fixture.copy(name, None, &CopyOptions::default()).is_err());
    assert_idle(&fixture.destination);
    fs::write(index_path, index).unwrap();
    let index_name = "analysis/tool:index";
    seed(&fixture.source, index_name, &NestedImages::new().top, None);
    assert!(
        matches!(fixture.copy(index_name, None, &CopyOptions::default()),
        Err(Error::InvalidObject { reason, .. }) if reason.contains("single OCI manifest"))
    );
    assert_idle(&fixture.destination);
    assert!(fixture.tool_calls().is_empty());

    let good_name = "analysis/tool:good";
    seed(&fixture.source, good_name, &image, None);
    for missing in FLAGS {
        let remaining = FLAGS
            .into_iter()
            .filter(|flag| *flag != missing)
            .collect::<Vec<_>>();
        fixture.configure(json!({"help": remaining.join(" ")}));
        assert!(
            matches!(fixture.copy(good_name, None, &CopyOptions::default()),
            Err(Error::ToolCapability { capability, .. }) if capability == missing)
        );
        assert_idle(&fixture.destination);
    }
    assert_eq!(fixture.tool_calls(), vec![vec!["copy", "--help"]; 3]);
}

#[test]
fn colon_in_canonical_store_paths_fails_before_recording_or_probing() {
    let fixture = Fixture::new();
    let parent = fixture.directory.path().join("colon:parent");
    fs::create_dir(&parent).unwrap();
    let alias = fixture.directory.path().join("alias");
    std::os::unix::fs::symlink(&parent, &alias).unwrap();
    let aliased_source = store(&alias.join("source"));
    let aliased_destination = store(&alias.join("destination"));
    let image = SharedImages::new().original;
    let name = "analysis/tool:release";
    seed(&fixture.source, name, &image, None);
    seed(&aliased_source, name, &image, None);
    for (source, destination) in [
        (&aliased_source, &fixture.destination),
        (&fixture.source, &aliased_destination),
    ] {
        assert!(matches!(
            destination.copy_from(source, &selector(name), None, &fixture.context, &CopyOptions::default()),
            Err(Error::InvalidTransfer(reason)) if reason.contains("layout path containing ':'")
        ));
        assert_idle(destination);
    }
    assert!(fixture.tool_calls().is_empty());
}

#[test]
fn transfer_and_validation_failures_leave_only_the_acquiring_record() {
    let fixture = Fixture::new();
    let images = SharedImages::new();
    let name = "analysis/tool:release";
    let target = LocalRef::new(name).unwrap();
    seed(&fixture.source, name, &images.replacement, None);
    let old_raw = seed(&fixture.destination, name, &images.original, None);
    let pointer = fixture.destination.layout.ref_entry(&target);
    let old_pointer = snapshot(&pointer);
    let raw_before = snapshot(&old_raw);
    let cas_before = snapshot(&fixture.destination.layout.blobs());
    let invalid = images.replacement.with_manifest_change(|manifest| {
        manifest["artifactType"] = json!("example/unsupported");
    });
    for (fail, output) in [
        (true, None),
        (false, Some(&invalid)),
        (false, Some(&images.keeper)),
    ] {
        fixture.configure(json!({
            "help": FLAGS.join(" "),
            "fail": fail,
            "fixture": output.map(|image| fixture.tool_output(image)),
        }));
        let error = fixture
            .copy(
                name,
                None,
                &CopyOptions {
                    replace: true,
                    notes: None,
                },
            )
            .unwrap_err();
        let Error::Recovery {
            change: None,
            source,
            ..
        } = error
        else {
            panic!("{error:?}")
        };
        match (*source, output) {
            (
                Error::ToolFailed {
                    operation: "copy image",
                    ..
                },
                None,
            ) => (),
            (Error::InvalidObject { reason, .. }, Some(image)) if image.root == invalid.root => {
                assert!(
                    reason.contains("artifact and subject-bearing objects"),
                    "{reason}"
                );
            }
            (Error::InvalidObject { path, reason }, Some(image)) => {
                assert!(path.starts_with(fixture.destination.layout.staging()));
                assert!(
                    reason.contains(images.replacement.root.digest.as_str()),
                    "{reason}"
                );
                assert!(reason.contains(image.root.digest.as_str()), "{reason}");
            }
            (other, _) => panic!("{other:?}"),
        }
        let record: Record = serde_json::from_slice(
            &fs::read(fixture.destination.layout.pending_mutation()).unwrap(),
        )
        .unwrap();
        assert_eq!(record.kind, Kind::Copy);
        assert_eq!(record.phase, Phase::Acquiring);
        assert!(record.new_raw.is_none() && record.owned.is_empty());
        assert_eq!(snapshot(&pointer), old_pointer);
        assert_eq!(snapshot(&old_raw), raw_before);
        assert_eq!(snapshot(&fixture.destination.layout.blobs()), cas_before);
        fixture.destination.list().unwrap();
        assert_idle(&fixture.destination);
    }
}
