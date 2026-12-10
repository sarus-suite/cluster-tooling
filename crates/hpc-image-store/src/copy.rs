use crate::{
    ContentMetadata, Error, ImageSelector, LocalRef, RefMetadata, Result, Sha256Digest, Store,
    copy_preparation::{self, PreparedCopy},
    error::io_error,
    locks::Operation,
    mutation::{Kind, Mutation},
    refs, subprocess,
    transfer::{
        acquired_content, acquisition_destination, check_skopeo_capabilities, oci_argument,
        select_transfer_source,
    },
};
use serde::Serialize;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

/// Skopeo executable used for the local OCI transfer.
#[derive(Clone, Debug)]
pub struct CopyContext {
    pub skopeo: PathBuf,
}

impl Default for CopyContext {
    fn default() -> Self {
        Self {
            skopeo: "skopeo".into(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct CopyOptions {
    /// Allow replacing an existing destination ref.
    pub replace: bool,
    /// Override the source notes. By default, the destination inherits them.
    pub notes: Option<String>,
}

/// The committed destination acquisition.
#[derive(Clone, Debug, Serialize)]
pub struct CopyReport {
    pub local_ref: LocalRef,
    pub stored_root: Sha256Digest,
    pub content: ContentMetadata,
    /// Digest supplied on an explicit destination and ignored for naming and selection.
    pub ignored_destination_digest: Option<Sha256Digest>,
}

impl Store {
    /// Copy a single committed OCI manifest from a distinct, initialized source store.
    ///
    /// An explicit destination requires a tag. When omitted, copy uses the
    /// source tag or derives a tag from the first 12 hex digits of a digest-only source.
    /// The destination may be initialized beneath an existing parent directory.
    ///
    /// Success includes durable publication and cleanup. A failure after recording
    /// starts can leave work for destination recovery and may report a visible ref.
    pub fn copy_from(
        &self,
        source_store: &Store,
        source: &ImageSelector,
        destination: Option<&ImageSelector>,
        context: &CopyContext,
        options: &CopyOptions,
    ) -> Result<CopyReport> {
        let reference = acquisition_destination(source, destination, Operation::CopyDestination)?;
        if context.skopeo.as_os_str().is_empty() {
            return Err(Error::InvalidTransfer(
                "tool executable path is empty".into(),
            ));
        }

        // Reject configured paths containing the OCI transport separator before setup.
        oci_argument(source_store.config().root())?;
        oci_argument(self.config().root())?;

        let PreparedCopy {
            source_guard,
            destination_guard,
            canonical_source,
            canonical_destination,
        } = copy_preparation::prepare(source_store, self)?;
        if canonical_source.to_str().is_none() {
            return Err(Error::InvalidTransfer(format!(
                "canonical copy source path {canonical_source:?} must be UTF-8 for ref metadata"
            )));
        }
        let (_, resolved) = select_transfer_source(&source_guard, source)?;
        refs::check_destination(&destination_guard, &reference, options.replace)?;

        // Skopeo can collapse `alias/..` before following the symlink, so an
        // argument such as `alias/../store` can send it to a different store.
        // Preparation resolves the canonical roots for lock ordering and opens
        // the locks through the configured paths (i.e. from StoreConfig).
        // Before handing canonical paths to Skopeo, compare their lock identities
        // with the held descriptors and check that the source layout, source blobs,
        // and destination staging parent resolve beneath the corresponding roots.
        // Check this before recording the mutation so a bad path leaves no
        // new acquisition for recovery.
        source_guard.verify_lock_identity(&canonical_source.join("locks/store.lock"))?;
        destination_guard.verify_lock_identity(&canonical_destination.join("locks/store.lock"))?;
        let source_layout = verified_transfer_directory(
            &resolved.raw_image,
            &canonical_source.join("raw_images").join(
                resolved
                    .raw_image
                    .file_name()
                    .expect("validated raw-image ID"),
            ),
        )?;
        let source_layout = oci_argument(&source_layout)?;
        let source_blobs = verified_transfer_directory(
            &source_guard.layout().root().join("blobs"),
            &canonical_source.join("blobs"),
        )?;
        let staging = destination_guard.layout().staging();
        let canonical_staging =
            verified_transfer_directory(&staging, &canonical_destination.join("tmp"))?;
        oci_argument(&canonical_staging)?;

        check_skopeo_capabilities(
            &context.skopeo,
            &["copy", "--help"],
            "check copy capabilities",
            [
                "--preserve-digests",
                "--src-shared-blob-dir",
                "--dest-shared-blob-dir",
            ],
        )?;

        let mut mutation = Mutation::begin(&destination_guard, &reference, Kind::Copy)?;
        let stage = mutation.stage()?;
        // The recorded stage is a direct child of tmp with a generated ID.
        let canonical_stage_path = |path: PathBuf| {
            canonical_staging.join(path.strip_prefix(&staging).expect("path in recorded stage"))
        };
        let destination_layout = oci_argument(&canonical_stage_path(stage.layout_path()))
            .map_err(|error| mutation.context(error))?;
        let mut command = Command::new(&context.skopeo);
        command
            .args(["copy", "--preserve-digests", "--src-shared-blob-dir"])
            .arg(source_blobs)
            .arg("--dest-shared-blob-dir")
            .arg(canonical_stage_path(stage.shared_blob_path()))
            .arg(source_layout)
            .arg(destination_layout);
        subprocess::run(
            &mut command,
            "copy image",
            &context.skopeo,
            &[source_guard.transfer_fd(), destination_guard.transfer_fd()],
        )
        .map_err(|error| mutation.context(error))?;

        let (root, content, objects) =
            acquired_content(&stage).map_err(|error| mutation.context(error))?;
        let pinned_digest = &resolved.root.digest;
        if &root.digest != pinned_digest {
            return Err(mutation.context(Error::InvalidObject {
                path: stage.layout_path(),
                reason: format!(
                    "completed root {} differs from pinned source manifest {pinned_digest}",
                    root.digest
                ),
            }));
        }
        let acquired_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| {
                mutation.context(Error::InvalidTransfer(
                    "system clock is before the Unix epoch".into(),
                ))
            })?
            .as_secs();
        let metadata = RefMetadata::new_copy(
            reference.clone(),
            root.digest.clone(),
            content.clone(),
            acquired_at,
            canonical_source,
            source.to_string(),
            options.notes.clone().or(resolved.metadata.notes),
        );
        let completed = stage
            .complete(&root.digest, metadata, objects)
            .map_err(|error| mutation.context(error))?;
        mutation.publish(completed)?;
        mutation.finish()?;
        Ok(CopyReport {
            local_ref: reference,
            stored_root: root.digest,
            content,
            ignored_destination_digest: destination.and_then(ImageSelector::digest).cloned(),
        })
    }
}

fn verified_transfer_directory(configured: &Path, expected: &Path) -> Result<PathBuf> {
    let actual = fs::canonicalize(configured)
        .map_err(|source| io_error("resolve copy transfer directory", configured, source))?;
    if actual != expected {
        return Err(Error::InvalidTransfer(format!(
            "copy transfer directory {configured:?} resolved to {actual:?}, expected {expected:?}"
        )));
    }
    Ok(actual)
}

#[cfg(test)]
mod lifecycle_tests;
#[cfg(test)]
mod tests;
