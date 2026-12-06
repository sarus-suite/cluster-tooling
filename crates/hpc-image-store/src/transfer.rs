use crate::{
    ContentMetadata, Error, ImageId, ImageSelector, LocalRef, Platform, RefMetadata, Result,
    Sha256Digest, Store, fsutil,
    graph::GraphReader,
    initialization::require_directory,
    locks::{Operation, StoreGuard},
    mutation::{Kind, Mutation},
    oci::{self, Descriptor},
    refs,
    staging::{AcquisitionStage, BlobSpec},
    subprocess,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    ffi::{OsStr, OsString},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const OCI_CONFIG: &str = "application/vnd.oci.image.config.v1+json";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OverlayStorage {
    graphroot: PathBuf,
    runroot: PathBuf,
    transport_prefix: OsString,
}

impl OverlayStorage {
    pub fn new(graphroot: impl Into<PathBuf>, runroot: impl Into<PathBuf>) -> Result<Self> {
        let graphroot = graphroot.into();
        let runroot = runroot.into();
        validate_storage_path("graphroot", &graphroot)?;
        validate_storage_path("runroot", &runroot)?;
        // building the transport
        let mut transport_prefix = OsString::from("containers-storage:[overlay@");
        transport_prefix.push(&graphroot);
        transport_prefix.push("+");
        transport_prefix.push(&runroot);
        transport_prefix.push("]");
        Ok(Self {
            graphroot,
            runroot,
            transport_prefix,
        })
    }

    pub fn graphroot(&self) -> &Path {
        &self.graphroot
    }

    pub fn runroot(&self) -> &Path {
        &self.runroot
    }

    fn argument(&self, image: &str) -> OsString {
        let mut argument = self.transport_prefix.clone();
        argument.push(image);
        argument
    }
}

fn validate_storage_path(field: &'static str, path: &Path) -> Result<()> {
    if !path.is_absolute() {
        return Err(Error::InvalidTransfer(format!(
            "containers-storage {field} must be an absolute path"
        )));
    }
    if path
        .as_os_str()
        .as_bytes()
        .iter()
        .any(|byte| matches!(*byte, 0 | b':' | b'+' | b'[' | b']'))
    {
        return Err(Error::InvalidTransfer(format!(
            "containers-storage {field} contains a character that cannot be represented in a storage specifier"
        )));
    }
    Ok(())
}

/// Both tools inherit the caller's environment, storage configuration and
/// namespace, unless storage overlay with transport options graphroot and runroot is used.
#[derive(Clone, Debug)]
pub struct TransferContext {
    pub podman: PathBuf,
    pub skopeo: PathBuf,
    pub platform: Option<Platform>,
    pub storage: Option<OverlayStorage>,
}
impl Default for TransferContext {
    fn default() -> Self {
        Self {
            podman: "podman".into(),
            skopeo: "skopeo".into(),
            platform: None,
            storage: None,
        }
    }
}
impl TransferContext {
    fn validate(&self) -> Result<()> {
        if self.skopeo.as_os_str().is_empty() {
            return Err(Error::InvalidTransfer(
                "tool executable path is empty".into(),
            ));
        }
        if let Some(platform) = &self.platform {
            platform.validate()?;
        }
        Ok(())
    }
    fn copy_command(&self) -> Command {
        let mut command = Command::new(&self.skopeo);
        if let Some(platform) = &self.platform {
            command.args([
                "--override-os",
                &platform.os,
                "--override-arch",
                &platform.architecture,
            ]);
            if let Some(variant) = &platform.variant {
                command.args(["--override-variant", variant]);
            }
        }
        command.arg("copy");
        command
    }
    fn storage_argument(&self, image: &str) -> OsString {
        self.storage.as_ref().map_or_else(
            || OsString::from(format!("containers-storage:{image}")),
            |storage| storage.argument(image),
        )
    }
    fn configure_podman_storage(&self, command: &mut Command) {
        if let Some(storage) = &self.storage {
            command
                .args([OsStr::new("--storage-driver"), OsStr::new("overlay")])
                .arg("--root")
                .arg(storage.graphroot())
                .arg("--runroot")
                .arg(storage.runroot());
        }
    }
    fn check_capabilities(&self, required: &[&'static str]) -> Result<()> {
        check_skopeo_capabilities(
            &self.skopeo,
            &["copy", "--help"],
            "check copy capabilities",
            required.iter().copied(),
        )?;
        if let Some(platform) = &self.platform {
            check_skopeo_capabilities(
                &self.skopeo,
                &["--help"],
                "check platform capabilities",
                ["--override-os", "--override-arch"]
                    .into_iter()
                    .chain(platform.variant.as_ref().map(|_| "--override-variant")),
            )?;
        }
        Ok(())
    }
}
pub(crate) fn check_skopeo_capabilities(
    executable: &Path,
    help_args: &[&str],
    operation: &'static str,
    required: impl IntoIterator<Item = &'static str>,
) -> Result<()> {
    let output = subprocess::run(
        Command::new(executable).args(help_args),
        operation,
        executable,
        &[],
    )?;
    let help = String::from_utf8_lossy(&output.stdout);
    for capability in required {
        if !help.split_whitespace().any(|word| word == capability) {
            return Err(Error::ToolCapability {
                executable: executable.to_owned(),
                capability,
            });
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Default)]
pub struct ImportOptions {
    pub replace: bool,
    pub notes: Option<String>,
}
#[derive(Clone, Debug, Serialize)]
pub struct ImportReport {
    pub local_ref: LocalRef,
    pub stored_root: Sha256Digest,
    pub image_id: ImageId,
    pub content: ContentMetadata,
    /// An explicit destination digest is descriptive input only, never an
    /// assertion about transferred content or a source of a generated tag.
    pub ignored_destination_digest: Option<Sha256Digest>,
}
#[derive(Clone, Debug, Serialize)]
pub struct ExportReport {
    pub local_ref: LocalRef,
    pub stored_manifest: Sha256Digest,
    pub destination: String,
}

/// Naming is resolved before preparing the store or invoking either tool.
pub(crate) fn acquisition_destination(
    source: &ImageSelector,
    destination: Option<&ImageSelector>,
    operation: Operation,
) -> Result<LocalRef> {
    if matches!(operation, Operation::CopyDestination)
        && let Some(destination) = destination.filter(|selector| selector.tag().is_none())
    {
        return Err(Error::InvalidCopyDestination {
            source_selector: source.to_string(),
            destination: destination.to_string(),
        });
    }
    let effective = destination.unwrap_or(source);
    let tag = match effective.tag() {
        Some(tag) => tag,
        None => source
            .digest()
            .map(|digest| &digest.hex()[..12])
            .ok_or_else(|| match operation {
                Operation::Pull => Error::InvalidPullDestination {
                    source_selector: source.to_string(),
                    destination: effective.to_string(),
                },
                _ => Error::InvalidImportDestination {
                    source_selector: source.to_string(),
                    destination: effective.to_string(),
                },
            })?,
    };
    LocalRef::new(format!("{}:{tag}", effective.name()))
}
pub(crate) fn oci_argument(path: &Path) -> Result<OsString> {
    if path.as_os_str().as_bytes().contains(&b':') {
        return Err(Error::InvalidTransfer(
            "Skopeo's OCI transport cannot address a layout path containing ':'".into(),
        ));
    }
    let mut argument = OsString::from("oci:");
    argument.push(path);
    Ok(argument)
}
impl Store {
    /// Import a containers-storage image, retaining an effective destination
    /// tag or deriving one from the explicit source digest's first 12 hex digits.
    pub fn import(
        &self,
        source: &ImageSelector,
        destination: Option<&ImageSelector>,
        context: &TransferContext,
        options: &ImportOptions,
    ) -> Result<ImportReport> {
        let reference = acquisition_destination(source, destination, Operation::Import)?;
        let ignored_destination_digest = destination.and_then(ImageSelector::digest).cloned();
        context.validate()?;
        if context.podman.as_os_str().is_empty() {
            return Err(Error::InvalidTransfer(
                "Podman executable path is empty".into(),
            ));
        }
        // Fail on an unrepresentable OCI path before initializing the store.
        oci_argument(self.config().root())?;
        let store_guard = self.prepare(Operation::Import)?;
        refs::check_destination(&store_guard, &reference, options.replace)?;
        context.check_capabilities(&["--dest-shared-blob-dir"])?;

        let selected_source = match source.digest() {
            Some(digest) => format!("{}@{digest}", source.name()),
            None => source.to_string(),
        };
        let mut inspect = Command::new(&context.podman);
        context.configure_podman_storage(&mut inspect);
        inspect.args([
            "image",
            "inspect",
            "--format",
            "{{.Id}}",
            "--",
            &selected_source,
        ]);
        let output = subprocess::run(
            &mut inspect,
            "inspect source image ID",
            &context.podman,
            &[],
        )?;
        let image_id = std::str::from_utf8(&output.stdout)
            .ok()
            .and_then(|text| ImageId::new(text.trim()).ok())
            .ok_or_else(|| Error::ToolOutput {
                operation: "inspect source image ID",
                executable: context.podman.clone(),
                reason: "expected one complete containers-storage image ID".into(),
            })?;
        let mut mutation = Mutation::begin(&store_guard, &reference, Kind::Import)?;
        let stage = mutation.stage()?;
        let mut command = context.copy_command();
        command
            .arg("--dest-shared-blob-dir")
            .arg(stage.shared_blob_path())
            .arg(context.storage_argument(if source.digest().is_some() {
                &selected_source
            } else {
                image_id.as_str()
            }))
            .arg(oci_argument(&stage.layout_path()).map_err(|error| mutation.context(error))?);
        subprocess::run(
            &mut command,
            "import image",
            &context.skopeo,
            &[store_guard.transfer_fd()],
        )
        .map_err(|error| mutation.context(error))?;

        // Skopeo has exited: no writable producer may remain when staged
        // objects become aliases of the immutable CAS.
        let (root, content, objects) =
            acquired_content(&stage).map_err(|error| mutation.context(error))?;
        let acquired_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| {
                mutation.context(Error::InvalidTransfer(
                    "system clock is before the Unix epoch".into(),
                ))
            })?
            .as_secs();
        let metadata = RefMetadata::new_import(
            reference.clone(),
            root.digest.clone(),
            content.clone(),
            acquired_at,
            source.to_string(),
            image_id.clone(),
            options.notes.clone(),
        );
        let completed = stage
            .complete(&root.digest, metadata, objects)
            .map_err(|error| mutation.context(error))?;
        mutation.publish(completed)?;
        // Finish the durable lifecycle under the same exclusive guard. Errors
        // leave recorded work for preparation to recover forward, never rollback.
        mutation.finish()?;
        Ok(ImportReport {
            local_ref: reference.clone(),
            stored_root: root.digest,
            image_id,
            content,
            ignored_destination_digest,
        })
    }

    /// Export a committed name or repository-qualified root. An omitted destination
    /// uses the selector verbatim, including its digest spelling.
    ///
    /// Every export requires Skopeo to preserve the stored manifest digest,
    /// including images whose representation changed during import. Missing
    /// tool support or an inability to preserve that representation is an error;
    /// the operation never retries without preservation.
    pub fn export(
        &self,
        selector: &ImageSelector,
        destination: Option<&ImageSelector>,
        context: &TransferContext,
    ) -> Result<ExportReport> {
        let destination = destination.unwrap_or(selector).as_str();
        // Podman is never used by export, even to probe its availability.
        context.validate()?;
        let store_guard = self.prepare(Operation::Export)?;
        let (reference, resolved) = select_transfer_source(&store_guard, selector)?;
        context.check_capabilities(&["--src-shared-blob-dir", "--preserve-digests"])?;
        let mut command = context.copy_command();
        command
            .arg("--preserve-digests")
            .arg("--src-shared-blob-dir")
            .arg(self.layout.blobs().parent().unwrap())
            .arg(oci_argument(&resolved.raw_image)?)
            .arg(context.storage_argument(destination));
        subprocess::run(
            &mut command,
            "export image",
            &context.skopeo,
            &[store_guard.transfer_fd()],
        )?;
        Ok(ExportReport {
            local_ref: reference,
            stored_manifest: resolved.root.digest.clone(),
            destination: destination.into(),
        })
    }
}

pub(crate) fn select_transfer_source<'a>(
    guard: &'a StoreGuard<'a>,
    selector: &ImageSelector,
) -> Result<(LocalRef, refs::ResolvedRef<'a>)> {
    let reference = crate::inventory::select(guard, selector)?;
    let resolved = refs::read(guard, &reference)?;
    require_manifest(&resolved.root, &resolved.raw_image)?;
    Ok((reference, resolved))
}

fn require_manifest(root: &Descriptor, path: &Path) -> Result<()> {
    if root.media_type != OCI_MANIFEST {
        return Err(Error::InvalidObject {
            path: path.to_owned(),
            reason: "transfers require a single OCI manifest; index transfers are not implemented"
                .into(),
        });
    }
    Ok(())
}

#[derive(Deserialize)]
struct Manifest {
    #[serde(rename = "schemaVersion")]
    schema_version: u64,
    config: Descriptor,
    #[serde(default)]
    annotations: Value,
}
#[derive(Deserialize)]
struct Config {
    os: String,
    architecture: String,
    variant: Option<String>,
    created: Option<String>,
    #[serde(default, rename = "config")]
    runtime: Value,
}

fn image_created(config: &Config, manifest: &Manifest) -> Option<String> {
    const CREATED: &str = "org.opencontainers.image.created";
    let annotation = manifest.annotations.get(CREATED).and_then(Value::as_str);
    let label = config
        .runtime
        .get("Labels")
        .and_then(|labels| labels.get(CREATED))
        .and_then(Value::as_str);
    [config.created.as_deref(), annotation, label]
        .into_iter()
        .flatten()
        .find(|value| {
            OffsetDateTime::parse(value, &Rfc3339)
                .is_ok_and(|date| date.unix_timestamp_nanos() != 0)
        })
        .map(str::to_owned)
        .or_else(|| config.created.clone())
}

fn parse_object<T: serde::de::DeserializeOwned>(path: &Path, size: u64) -> Result<T> {
    fsutil::sized_object(path, size)?;
    serde_json::from_slice(&fsutil::read_regular(path)?).map_err(|source| Error::ContentJson {
        path: path.to_owned(),
        source,
    })
}
pub(crate) fn acquired_content(
    stage: &AcquisitionStage<'_>,
) -> Result<(Descriptor, ContentMetadata, Vec<BlobSpec>)> {
    require_directory(&stage.layout_path())?;
    require_directory(&stage.shared_blob_path())?;
    let blobs = stage.shared_blob_path().join("sha256");
    require_directory(&blobs)?;
    let root = oci::single_root(&stage.layout_path())?;
    require_manifest(&root, &stage.layout_path())?;
    // A successful transfer must also be a graph the store can reclaim later.
    // Use recovery's declaration rules while everything is still private; this
    // traversal does not open configuration or layer objects.
    let objects = GraphReader::dependencies(&blobs).dependency_objects(&root)?;
    let manifest: Manifest = parse_object(&blobs.join(root.digest.hex()), root.size)?;
    if manifest.schema_version != 2 || manifest.config.media_type != OCI_CONFIG {
        return Err(Error::InvalidObject {
            path: stage.layout_path(),
            reason: "unsupported manifest schema or config media type".into(),
        });
    }
    let config: Config = parse_object(
        &blobs.join(manifest.config.digest.hex()),
        manifest.config.size,
    )?;
    if config.os.is_empty() || config.architecture.is_empty() {
        return Err(Error::InvalidObject {
            path: blobs.join(manifest.config.digest.hex()),
            reason: "image config must specify OS and architecture".into(),
        });
    }
    let size_bytes = objects
        .iter()
        .try_fold(0_u64, |total, object| total.checked_add(object.size))
        .ok_or_else(|| Error::InvalidObject {
            path: stage.layout_path(),
            reason: "stored-content size overflows u64".into(),
        })?;
    let created = image_created(&config, &manifest);
    let content = ContentMetadata {
        config_digest: manifest.config.digest,
        platform: Platform {
            os: config.os,
            architecture: config.architecture,
            variant: config.variant,
        },
        created,
        size_bytes,
    };
    Ok((root, content, objects))
}

#[cfg(test)]
mod tests;
