//! High-level image store operations and provisioning into the Parallax runtime store.

use crate::{
    CopyContext, CopyOptions, CopyReport, Error, ImageSelector, ImportOptions, ListReport,
    LocalRef, OverlayStorage, PullContext, PullOptions, RemoveReport, Store, StoreConfig,
    TransferContext,
};
use oci_spec::distribution::{ParseError, Reference};
use raster::{Config, hook_run};
use sarus_suite_podman_driver::{self as podman_driver, PodmanCtx};
use std::{
    ffi::OsString,
    fs::{DirBuilder, File, OpenOptions},
    io,
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    str,
};

pub type ProvisionResult<T> = std::result::Result<T, ProvisionError>;

/// Failure while performing an image service operation.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ProvisionError {
    #[error(transparent)]
    Store(#[from] Error),
    #[error(transparent)]
    Driver(#[from] podman_driver::DriverError),
    #[error("Sarus Suite configuration operation failed: {source}")]
    Configuration {
        #[from]
        source: raster::error::SarusError,
    },
    #[error("failed to {operation} {path}: {source}")]
    Io {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("invalid {kind} store location {path}: {reason}")]
    InvalidStoreLocation {
        kind: &'static str,
        path: PathBuf,
        reason: &'static str,
    },
    #[error("hook `{command}` failed ({status}): {stderr}")]
    HookFailed {
        command: String,
        status: std::process::ExitStatus,
        stderr: String,
    },
    #[error("cannot derive provisioning lock path from store root {store_root}")]
    InvalidLockPath { store_root: PathBuf },
    #[error("image {reference} is unavailable in Parallax after migration")]
    ImageUnavailable { reference: String },
    #[error("Podman returned an invalid default graphroot: {reason}")]
    InvalidGraphroot { reason: String },
    #[error("invalid image reference {reference}: {source}")]
    InvalidReference {
        reference: String,
        #[source]
        source: ParseError,
    },
    #[error("image copy requires an explicit source or destination store")]
    MissingCopyEndpoint,
}

/// Coordinates the image store and the Parallax runtime cache
pub struct ImageService<'a> {
    config: &'a Config,
    store: Store,
    lock_path: PathBuf,
    stream_output: bool,
}

impl<'a> ImageService<'a> {
    pub fn new(config: &'a Config) -> ProvisionResult<Self> {
        let store_config = StoreConfig::new(&config.hpc_image_store)?;
        let lock_path = provision_lock_path(store_config.root())?;
        Ok(Self {
            config,
            store: Store::new(store_config),
            lock_path,
            stream_output: false,
        })
    }

    /// Stream Parallax migration output to the caller's terminal
    pub fn with_streaming_output(mut self, enabled: bool) -> Self {
        self.stream_output = enabled;
        self
    }

    /// Ensure that an image is available to Parallax and return its resolved selector.
    pub fn ensure_image(
        &self,
        reference: &str,
        temporary_directory: &Path,
    ) -> ProvisionResult<ImageSelector> {
        self.provision_image(reference, temporary_directory, Acquisition::CachedOrPull)
    }

    /// Refresh an image, make it available to Parallax, and return its resolved selector.
    pub fn pull_image(
        &self,
        reference: &str,
        temporary_directory: &Path,
    ) -> ProvisionResult<ImageSelector> {
        self.provision_image(reference, temporary_directory, Acquisition::Refresh)
    }

    /// Import an image from the caller's Podman storage, make it available to Parallax, and
    /// return its resolved selector.
    pub fn import_image(
        &self,
        reference: &str,
        temporary_directory: &Path,
    ) -> ProvisionResult<ImageSelector> {
        self.provision_image(reference, temporary_directory, Acquisition::Import)
    }

    /// Copy an image between distinct HPC image stores.
    ///
    /// Supply at least one of `from_store` or `to_store`. An omitted endpoint
    /// uses the configured HPC store. The source must already be initialized.
    ///
    /// The service applies Docker-compatible normalization to `source` and any
    /// supplied `destination` without contacting a registry. A bare name gets
    /// the `latest` tag. Every explicit destination requires a tag after
    /// normalization. If it also has a digest, the report records the ignored
    /// digest. An omitted destination uses the normalized source name and tag,
    /// or the first 12 hexadecimal digits as the tag for a digest-only source.
    ///
    /// The service holds the effective destination's provisioner lock while
    /// [`Store::copy_from`] performs a local OCI transfer with the configured
    /// Skopeo. Copy only updates persistent storage and performs no runtime
    /// preparation. [`CopyOptions`] controls replacement and notes. The
    /// returned [`CopyReport`] identifies the committed destination ref,
    /// stored root digest, and content metadata.
    ///
    /// # Errors
    ///
    /// Returns [`ProvisionError::MissingCopyEndpoint`] if both endpoints are
    /// omitted and [`ProvisionError::InvalidReference`] if a reference fails
    /// Docker-compatible parsing. Store failures are preserved in
    /// [`ProvisionError::Store`], including [`Error::InvalidCopyDestination`]
    /// for an explicit digest-only destination. An [`Error::Recovery`] may
    /// report that the destination ref is already visible.
    pub fn copy_image(
        &self,
        source: &str,
        destination: Option<&str>,
        from_store: Option<&Path>,
        to_store: Option<&Path>,
        options: &CopyOptions,
    ) -> ProvisionResult<CopyReport> {
        if from_store.is_none() && to_store.is_none() {
            return Err(ProvisionError::MissingCopyEndpoint);
        }
        let normalized_source = Self::normalized_selector(source)?;
        let normalized_destination = destination.map(Self::normalized_selector).transpose()?;

        let source_store = from_store
            .map(StoreConfig::new)
            .transpose()?
            .map(Store::new);
        let source_store_ref = source_store.as_ref().unwrap_or(&self.store);

        let destination_store = to_store.map(StoreConfig::new).transpose()?.map(Store::new);
        let destination_store_ref = destination_store.as_ref().unwrap_or(&self.store);

        let lock_path = provision_lock_path(destination_store_ref.config().root())?;
        let _mutation_lock = ProvisionLock::acquire(&lock_path)?;

        let context = CopyContext {
            skopeo: PathBuf::from(&self.config.skopeo_path),
        };
        destination_store_ref
            .copy_from(
                source_store_ref,
                &normalized_source,
                normalized_destination.as_ref(),
                &context,
                options,
            )
            .map_err(Into::into)
    }

    /// Ensure that the configured Parallax runtime store is ready for use.
    pub fn prepare_runtime_store(&self) -> ProvisionResult<()> {
        if self.inspect_parallax_store()? == StoreState::Ready {
            return Ok(());
        }

        let _mutation_lock = ProvisionLock::acquire(&self.lock_path)?;
        // Another process may have initialized the runtime store while this
        // process waited for the service-wide mutation lock.
        self.ensure_runtime_store()
    }

    /// Return the authoritative image inventory.
    pub fn list_images(&self) -> ProvisionResult<ListReport> {
        self.store.list().map_err(Into::into)
    }

    /// Remove an exact tagged reference from Parallax and the authoritative image store.
    /// Runtime cleanup happens first, so its failure leaves the authoritative ref retryable.
    pub fn remove_image(&self, reference: &str) -> ProvisionResult<RemoveReport> {
        let selector = Self::normalized_selector(reference)?;
        let reference = LocalRef::new(selector.as_str())?;
        let _mutation_lock = ProvisionLock::acquire(&self.lock_path)?;

        // Resolve before touching Parallax so a missing or damaged
        // reference has no runtime-store side effects. Provisioning migrates the
        // digest selector, so use that same identity for removal.
        let resolved = self
            .store
            .resolve(&selector)?
            .ok_or_else(|| Error::RefMissing(reference.clone()))?;

        let context = self.parallax_removal_context()?;
        podman_driver::parallax_rmi(
            &PathBuf::from(&self.config.parallax_path),
            &context,
            &resolved,
        )?;

        // Parallax is a runtime cache. Removing it first leaves the
        // hpc store reference available if the runtime cleanup fails.
        self.store.remove(&reference).map_err(Into::into)
    }

    fn provision_image(
        &self,
        reference: &str,
        temporary_directory: &Path,
        acquisition: Acquisition,
    ) -> ProvisionResult<ImageSelector> {
        let selector = Self::normalized_selector(reference)?;
        // Cached fast lookup, return if in-cache, else continue to full path.
        if acquisition == Acquisition::CachedOrPull
            && let Some(reference) = self.cached_in_parallax(&selector, temporary_directory)?
        {
            return Ok(reference);
        }

        // Acquire mutation lock: another process may try to change
        // either store since the cached fast lookup.
        let _mutation_lock = ProvisionLock::acquire(&self.lock_path)?;

        self.ensure_store_locations()?;
        let digest_reference = match acquisition {
            Acquisition::CachedOrPull => self.resolve_or_pull(&selector)?,
            Acquisition::Refresh => self.pull(&selector, true)?,
            Acquisition::Import => self.import_from_podman(&selector)?,
        };
        let parallax_context = self.parallax_context(temporary_directory);
        let parallax_path = PathBuf::from(&self.config.parallax_path);

        // Acquisition may have selected an image already provisioned in Parallax.
        if podman_driver::parallax_exist(&parallax_path, &parallax_context, &digest_reference)? {
            return ImageSelector::new(digest_reference).map_err(Into::into);
        }

        let local_context = self.local_context(temporary_directory);
        let _staging_cleanup = StagingImageCleanup::new(digest_reference.clone(), local_context);

        self.export_to_job_storage(&digest_reference, temporary_directory)?;

        let migration_error = if self.stream_output {
            podman_driver::parallax_migrate_streaming(
                &parallax_path,
                &parallax_context,
                &digest_reference,
            )
            .err()
        } else {
            podman_driver::parallax_migrate(&parallax_path, &parallax_context, &digest_reference)
                .err()
        };

        // As we migrated, image should now be present or we return an error
        if !podman_driver::parallax_exist(&parallax_path, &parallax_context, &digest_reference)? {
            return match migration_error {
                Some(error) => Err(error.into()),
                None => Err(ProvisionError::ImageUnavailable {
                    reference: digest_reference,
                }),
            };
        }

        ImageSelector::new(digest_reference).map_err(Into::into)
    }

    fn cached_in_parallax(
        &self,
        selector: &ImageSelector,
        temporary_directory: &Path,
    ) -> ProvisionResult<Option<ImageSelector>> {
        // Resolution retains the store's normal shared-lock and recovery behavior.
        // Missing or unfinished stores are prepared by the slow path instead.
        let reference = match self.store.resolve(selector) {
            Ok(Some(reference)) => reference,
            Ok(None) | Err(Error::MissingStore(_) | Error::InitializationIncomplete { .. }) => {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        if self.inspect_parallax_store()? == StoreState::NeedsInitialization {
            return Ok(None);
        }
        let context = self.parallax_context(temporary_directory);
        let path = PathBuf::from(&self.config.parallax_path);
        if podman_driver::parallax_exist(&path, &context, &reference)? {
            Ok(Some(ImageSelector::new(reference)?))
        } else {
            Ok(None)
        }
    }

    fn resolve_or_pull(&self, selector: &ImageSelector) -> ProvisionResult<String> {
        match self.store.resolve(selector)? {
            Some(reference) => Ok(reference),
            None => self.pull(selector, false),
        }
    }

    fn pull(&self, selector: &ImageSelector, replace: bool) -> ProvisionResult<String> {
        let context = PullContext {
            skopeo: PathBuf::from(&self.config.skopeo_path),
            ..PullContext::default()
        };
        match self.store.pull(
            selector,
            None,
            &context,
            &PullOptions {
                replace,
                ..PullOptions::default()
            },
        ) {
            Ok(report) => Ok(format!(
                "{}@{}",
                report.local_ref.name(),
                report.stored_root
            )),
            // A concurrent job pull might have completed as we waited the pull lock.
            // Treat the conflict as a handoff and read the result rather than replacing it.
            Err(Error::RefExists(_)) => self
                .store
                .resolve(selector)?
                .ok_or_else(|| Error::DigestMissing(selector.clone()).into()),
            Err(error) => Err(error.into()),
        }
    }

    fn import_from_podman(&self, selector: &ImageSelector) -> ProvisionResult<String> {
        let context = TransferContext {
            podman: PathBuf::from(&self.config.podman_path),
            skopeo: PathBuf::from(&self.config.skopeo_path),
            platform: None,
            storage: None,
        };
        let report = self.store.import(
            selector,
            None,
            &context,
            &ImportOptions {
                replace: true,
                ..ImportOptions::default()
            },
        )?;
        Ok(format!(
            "{}@{}",
            report.local_ref.name(),
            report.stored_root
        ))
    }

    fn export_to_job_storage(
        &self,
        digest_reference: &str,
        temporary_directory: &Path,
    ) -> ProvisionResult<()> {
        let graphroot = temporary_directory.join("graphroot");
        let runroot = temporary_directory.join("runroot");
        let context = TransferContext {
            podman: PathBuf::from(&self.config.podman_path),
            skopeo: PathBuf::from(&self.config.skopeo_path),
            platform: None,
            storage: Some(OverlayStorage::new(graphroot, runroot)?),
        };
        let selector = ImageSelector::new(digest_reference)?;
        self.store.export(&selector, None, &context)?;
        Ok(())
    }

    fn ensure_store_locations(&self) -> ProvisionResult<()> {
        // Quickly check both stores without modifying them
        let parallax_state = self.inspect_parallax_store()?;
        let hpc_state = self.inspect_hpc_store()?;

        // Initialize missing stores and resume interrupted initialization.
        match hpc_state {
            StoreState::Ready => {}
            StoreState::NeedsInitialization => {
                self.store.initialize()?;
                self.store.require_initialized()?;
            }
        }

        match parallax_state {
            StoreState::Ready => {}
            StoreState::NeedsInitialization => {
                self.initialize_parallax_store()?;
            }
        }
        Ok(())
    }

    fn ensure_runtime_store(&self) -> ProvisionResult<()> {
        match self.inspect_parallax_store()? {
            StoreState::Ready => Ok(()),
            StoreState::NeedsInitialization => self.initialize_parallax_store(),
        }
    }

    // TODO: this should be a parallax store function
    fn inspect_parallax_store(&self) -> ProvisionResult<StoreState> {
        let path = Path::new(&self.config.parallax_imagestore);
        if path.as_os_str().is_empty() {
            return Err(ProvisionError::InvalidStoreLocation {
                kind: "Parallax image",
                path: path.to_owned(),
                reason: "path is empty",
            });
        }

        match std::fs::metadata(path) {
            Ok(metadata) if metadata.is_dir() => Ok(StoreState::Ready),
            Ok(_) => Err(ProvisionError::InvalidStoreLocation {
                kind: "Parallax image",
                path: path.to_owned(),
                reason: "location exists but is not a directory",
            }),
            Err(source) if source.kind() == io::ErrorKind::NotFound => {
                Ok(StoreState::NeedsInitialization)
            }
            Err(source) => Err(ProvisionError::Io {
                operation: "inspect Parallax image store",
                path: path.to_owned(),
                source,
            }),
        }
    }

    // TODO: This should be a hpc store function in the future
    fn inspect_hpc_store(&self) -> ProvisionResult<StoreState> {
        match self.store.require_initialized() {
            Ok(()) => Ok(StoreState::Ready),
            Err(Error::MissingStore(_) | Error::InitializationIncomplete { .. }) => {
                Ok(StoreState::NeedsInitialization)
            }
            Err(error) => Err(error.into()),
        }
    }

    // TODO: this should be a parallax function in the future
    fn initialize_parallax_store(&self) -> ProvisionResult<()> {
        let location = self.config.parallax_imagestore.as_str();
        let path = Path::new(location);

        if let Some(execution) =
            hook_run(self.config, "parallax_imagestore_create", vec![location])?
            && !execution.output.status.success()
        {
            return Err(ProvisionError::HookFailed {
                command: execution.command,
                status: execution.output.status,
                stderr: String::from_utf8_lossy(&execution.output.stderr).into_owned(),
            });
        }

        std::fs::create_dir_all(path).map_err(|source| ProvisionError::Io {
            operation: "create Parallax image-store directory",
            path: path.to_owned(),
            source,
        })?;

        match std::fs::metadata(path) {
            Ok(metadata) if metadata.is_dir() => Ok(()),
            Ok(_) => Err(ProvisionError::InvalidStoreLocation {
                kind: "Parallax image",
                path: path.to_owned(),
                reason: "initialization did not produce a directory",
            }),
            Err(source) => Err(ProvisionError::Io {
                operation: "validate initialized Parallax image store",
                path: path.to_owned(),
                source,
            }),
        }
    }

    fn parallax_context(&self, temporary_directory: &Path) -> PodmanCtx {
        self.context(
            temporary_directory,
            Some(PathBuf::from(&self.config.parallax_imagestore)),
            Some(PathBuf::from(&self.config.mksquashfs_path)),
        )
    }

    fn local_context(&self, temporary_directory: &Path) -> PodmanCtx {
        self.context(temporary_directory, None, None)
    }

    fn parallax_removal_context(&self) -> ProvisionResult<PodmanCtx> {
        let mut context = PodmanCtx {
            podman_path: PathBuf::from(&self.config.podman_path),
            conmon_path: Some(PathBuf::from(&self.config.conmon_path)),
            module: None,
            graphroot: None,
            runroot: None,
            parallax_mount_program: None,
            ro_store: Some(PathBuf::from(&self.config.parallax_imagestore)),
            mksquashfs_path: Some(PathBuf::from(&self.config.mksquashfs_path)),
            podman_env: None,
        };
        let output = podman_driver::info(Some("{{.Store.GraphRoot}}"), Some(&context))?;
        let graphroot =
            str::from_utf8(&output.stdout).map_err(|error| ProvisionError::InvalidGraphroot {
                reason: error.to_string(),
            })?;
        context.graphroot = Some(PathBuf::from(graphroot.trim()));
        Ok(context)
    }

    fn context(
        &self,
        temporary_directory: &Path,
        read_only_store: Option<PathBuf>,
        mksquashfs_path: Option<PathBuf>,
    ) -> PodmanCtx {
        PodmanCtx {
            podman_path: PathBuf::from(&self.config.podman_path),
            conmon_path: Some(PathBuf::from(&self.config.conmon_path)),
            module: None,
            graphroot: Some(temporary_directory.join("graphroot")),
            runroot: Some(temporary_directory.join("runroot")),
            parallax_mount_program: None,
            ro_store: read_only_store,
            mksquashfs_path,
            podman_env: None,
        }
        .with_env("PARALLAX_MP_UID", self.config.parallax_mp_uid.to_string())
        .with_env("PARALLAX_MP_GID", self.config.parallax_mp_gid.to_string())
        .with_env(
            "PARALLAX_MP_SQUASHFUSE_CMD",
            self.config.parallax_mp_squashfuse_path.clone(),
        )
        .with_env(
            "PARALLAX_MP_LOGFILE",
            self.config.parallax_mp_logfile.clone(),
        )
    }

    /// Use the oci-spec crate to obtain an offline docker-compatible short-name normalization
    pub fn normalized_selector(reference: &str) -> ProvisionResult<ImageSelector> {
        // Check if a bare digest or ID is being passed like it was a shortname reference
        if is_bare_digest_or_id(reference) {
            return Err(ProvisionError::Store(Error::InvalidSelector {
                value: reference.to_owned(),
                reason: "bare digests and image IDs are unsupported; qualify with a repository name",
            }));
        }

        let normalized =
            reference
                .parse::<Reference>()
                .map_err(|source| ProvisionError::InvalidReference {
                    reference: reference.to_owned(),
                    source,
                })?;
        ImageSelector::new(normalized.to_string()).map_err(Into::into)
    }
}

fn is_bare_digest_or_id(value: &str) -> bool {
    let hex = value.strip_prefix("sha256:").unwrap_or(value);
    hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Acquisition {
    CachedOrPull,
    Refresh,
    Import,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StoreState {
    Ready,
    NeedsInitialization,
}

/// Removes the image exported to the job's temporary Podman storage when provisioning ends.
///
/// The guard is created before export so cleanup also runs when export only partially completes,
/// or when migration or Parallax verification fails afterwards.
struct StagingImageCleanup {
    image: String,
    context: PodmanCtx,
}

impl StagingImageCleanup {
    fn new(image: String, context: PodmanCtx) -> Self {
        Self { image, context }
    }
}

impl Drop for StagingImageCleanup {
    fn drop(&mut self) {
        if let Err(error) = podman_driver::rmi(&self.image, Some(&self.context)) {
            eprintln!(
                "hpc-image-store: warning: failed to remove provisioned image {} from temporary Podman storage: {error}",
                self.image
            );
        }
    }
}

fn provision_lock_path(store_root: &Path) -> ProvisionResult<PathBuf> {
    let parent = store_root
        .parent()
        .ok_or_else(|| ProvisionError::InvalidLockPath {
            store_root: store_root.to_owned(),
        })?;
    let file_name = store_root
        .file_name()
        .ok_or_else(|| ProvisionError::InvalidLockPath {
            store_root: store_root.to_owned(),
        })?;
    let mut lock_name = OsString::from(file_name);
    lock_name.push(".provision.lock");
    Ok(parent.join(lock_name))
}

#[cfg(test)]
mod normalization_tests {
    use super::{Error, ImageService, ParseError, ProvisionError};

    #[test]
    fn image_service_applies_docker_compatible_reference_defaults() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let cases = [
            ("alpine", "docker.io/library/alpine:latest".to_owned()),
            ("alpine:3.20", "docker.io/library/alpine:3.20".to_owned()),
            (
                "team/tool:release",
                "docker.io/team/tool:release".to_owned(),
            ),
            ("quay.io/team/tool:1", "quay.io/team/tool:1".to_owned()),
            (
                "registry.example:5000/team/tool",
                "registry.example:5000/team/tool:latest".to_owned(),
            ),
            (
                "registry.example:5000/team/tool:Release",
                "registry.example:5000/team/tool:Release".to_owned(),
            ),
            (
                &format!("alpine@{digest}"),
                format!("docker.io/library/alpine@{digest}"),
            ),
            (
                &format!("alpine:3.20@{digest}"),
                format!("docker.io/library/alpine:3.20@{digest}"),
            ),
        ];

        for (input, expected) in cases {
            assert_eq!(
                ImageService::normalized_selector(input).unwrap().as_str(),
                expected
            );
        }
    }

    #[test]
    fn normalized_selector_rejects_bare_image_ids_and_digests() {
        let image_id = "a".repeat(64);
        let digest = format!("sha256:{image_id}");
        for input in [&image_id, &digest] {
            let error = ImageService::normalized_selector(input).unwrap_err();
            assert!(
                matches!(&error, ProvisionError::Store(Error::InvalidSelector { value, .. })
                    if value == input),
                "unexpected error for {input:?}: {error:?}",
            );
        }
    }

    #[test]
    fn malformed_reference_returns_the_typed_parse_error() {
        let input = "alpine:";
        let error = ImageService::normalized_selector(input).unwrap_err();
        assert!(
            matches!(&error, ProvisionError::InvalidReference {
                reference,
                source: ParseError::ReferenceInvalidFormat,
            } if reference == input),
            "unexpected error for {input:?}: {error:?}",
        );
    }
}

#[derive(Debug)]
struct ProvisionLock {
    _lock_file: File,
}

impl ProvisionLock {
    fn acquire(path: &Path) -> ProvisionResult<Self> {
        let parent = path
            .parent()
            .ok_or_else(|| ProvisionError::InvalidLockPath {
                store_root: path.to_owned(),
            })?;
        match DirBuilder::new().mode(0o700).create(parent) {
            Ok(()) => {}
            Err(source) if source.kind() == io::ErrorKind::AlreadyExists => {
                let metadata =
                    std::fs::symlink_metadata(parent).map_err(|source| ProvisionError::Io {
                        operation: "inspect provisioner lock parent",
                        path: parent.to_owned(),
                        source,
                    })?;
                if !metadata.is_dir() {
                    return Err(ProvisionError::InvalidStoreLocation {
                        kind: "HPC image-store parent",
                        path: parent.to_owned(),
                        reason: "location exists but is not a directory",
                    });
                }
            }
            Err(source) => {
                return Err(ProvisionError::Io {
                    operation: "create provisioner lock parent",
                    path: parent.to_owned(),
                    source,
                });
            }
        }

        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(path)
            .map_err(|source| ProvisionError::Io {
                operation: "open provisioner lock",
                path: path.to_owned(),
                source,
            })?;
        let metadata = lock_file.metadata().map_err(|source| ProvisionError::Io {
            operation: "inspect provisioner lock",
            path: path.to_owned(),
            source,
        })?;
        if !metadata.is_file() {
            return Err(ProvisionError::Io {
                operation: "validate provisioner lock",
                path: path.to_owned(),
                source: io::Error::new(io::ErrorKind::InvalidInput, "lock is not a regular file"),
            });
        }

        loop {
            // `lock_file` owns this descriptor for the lifetime of the lock.
            // Note: the flock call is a blocking one if held by another process as per LOCK_EX
            // Note 2: If provisioner dies, the kernel will free the flock
            if unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                // The descriptor is live and owned by `lock_file`.
                let flags = unsafe { libc::fcntl(lock_file.as_raw_fd(), libc::F_GETFD) };
                if flags == -1 {
                    return Err(ProvisionError::Io {
                        operation: "read provisioner lock descriptor flags",
                        path: path.to_owned(),
                        source: io::Error::last_os_error(),
                    });
                }

                let inheritable_flags = flags & !libc::FD_CLOEXEC;
                // The descriptor is live and `inheritable_flags` was
                // derived from the descriptor flags returned by F_GETFD.
                if unsafe { libc::fcntl(lock_file.as_raw_fd(), libc::F_SETFD, inheritable_flags) }
                    == -1
                {
                    return Err(ProvisionError::Io {
                        operation: "configure provisioner lock inheritance",
                        path: path.to_owned(),
                        source: io::Error::last_os_error(),
                    });
                }
                return Ok(Self {
                    _lock_file: lock_file,
                });
            }
            let source = io::Error::last_os_error();
            if source.kind() != io::ErrorKind::Interrupted {
                return Err(ProvisionError::Io {
                    operation: "acquire provisioner lock",
                    path: path.to_owned(),
                    source,
                });
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/support/image_service_tools.rs"]
mod image_service_tools;

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn provisioner_config(directory: &Path) -> Config {
        Config {
            hpc_image_store: directory.join("store").display().to_string(),
            parallax_imagestore: directory.join("parallax").display().to_string(),
            ..Config::default()
        }
    }

    fn write_hook(path: &Path, body: &str) {
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut permissions = std::fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(path, permissions).unwrap();
    }

    #[test]
    fn copy_preserves_published_ref_context_and_allows_recovery() {
        use crate::{NamespaceChange, fsutil, oci, refs};

        let directory = tempfile::tempdir().unwrap();
        let mut config = provisioner_config(directory.path());
        let tool = directory.path().join("skopeo");
        super::image_service_tools::install(directory.path(), &tool, "skopeo");
        let prepared = std::process::Command::new(&tool)
            .args(["--prepare", "first"])
            .output()
            .unwrap();
        assert!(prepared.status.success(), "{prepared:?}");
        config.skopeo_path = tool.display().to_string();
        let source = Store::new(StoreConfig::new(&config.hpc_image_store).unwrap());
        let destination =
            Store::new(StoreConfig::new(directory.path().join("destination")).unwrap());
        let requested = "registry.example/image:release";
        let digest = source
            .pull(
                &ImageSelector::new(requested).unwrap(),
                None,
                &PullContext {
                    skopeo: tool,
                    ..PullContext::default()
                },
                &PullOptions::default(),
            )
            .unwrap()
            .stored_root;
        std::fs::write(directory.path().join("calls"), "").unwrap();
        let reference = LocalRef::new("docker.io/library/base:latest").unwrap();
        let service = ImageService::new(&config).unwrap();

        fsutil::fail_once("ref.destination-sync", libc::EIO);
        let error = service
            .copy_image(
                requested,
                Some("base"),
                None,
                Some(destination.config().root()),
                &CopyOptions::default(),
            )
            .unwrap_err();

        let ProvisionError::Store(Error::Recovery {
            record_path,
            reference: published,
            phase: "intent",
            change: Some(NamespaceChange::RefPublished),
            source: cause,
            ..
        }) = error
        else {
            panic!("expected published-ref context: {error:?}");
        };
        assert_eq!(published.as_ref(), Some(&reference));
        assert_eq!(record_path, destination.layout.pending_mutation());
        assert!(record_path.is_file());
        assert!(matches!(*cause, Error::Durability {
            change: NamespaceChange::RefPublished, path, source, ..
        } if path == destination.layout.ref_entry(&reference)
            && source.raw_os_error() == Some(libc::EIO)));
        let raw = refs::pointer_identity(&destination.layout, &reference)
            .unwrap()
            .unwrap();
        assert_eq!(
            oci::single_root(&destination.layout.raw_image(&raw))
                .unwrap()
                .digest,
            digest
        );

        let resolved = destination
            .resolve(&ImageSelector::new(reference.as_str()).unwrap())
            .unwrap();
        assert_eq!(resolved, Some(format!("docker.io/library/base@{digest}")));
        assert!(!record_path.exists());
    }

    #[test]
    fn provision_lock_is_a_sibling_of_the_store() {
        assert_eq!(
            provision_lock_path(Path::new("/scratch/user/images")).unwrap(),
            PathBuf::from("/scratch/user/images.provision.lock")
        );
    }

    #[test]
    fn provision_lock_does_not_create_missing_ancestors() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing");
        let lock = missing.join("images/store.provision.lock");

        let error = ProvisionLock::acquire(&lock).unwrap_err();

        assert!(matches!(error, ProvisionError::Io { .. }));
        assert!(!missing.exists());
    }

    #[test]
    fn provision_lock_rejects_symlink_parent() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let parent = directory.path().join("images");
        symlink(&target, &parent).unwrap();

        let error = ProvisionLock::acquire(&parent.join("store.provision.lock")).unwrap_err();

        assert!(matches!(
            error,
            ProvisionError::InvalidStoreLocation {
                kind: "HPC image-store parent",
                ..
            }
        ));
        assert!(std::fs::read_dir(target).unwrap().next().is_none());
    }

    #[test]
    fn provision_lock_rejects_symlink_redirection() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target");
        File::create(&target).unwrap();
        let lock = directory.path().join("store.provision.lock");
        symlink(&target, &lock).unwrap();

        let error = ProvisionLock::acquire(&lock).unwrap_err();
        assert!(matches!(error, ProvisionError::Io { .. }));
    }

    #[test]
    fn provision_lock_excludes_other_writers_and_releases_on_drop() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("store.provision.lock");
        let lock = ProvisionLock::acquire(&path).unwrap();
        // SAFETY: the lock owns this live descriptor.
        let flags = unsafe { libc::fcntl(lock._lock_file.as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0);
        assert_eq!(flags & libc::FD_CLOEXEC, 0);
        let contender = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();

        // SAFETY: `contender` owns this descriptor for the duration of the calls.
        let result = unsafe { libc::flock(contender.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(result, -1);
        assert_eq!(io::Error::last_os_error().kind(), io::ErrorKind::WouldBlock);

        drop(lock);

        // SAFETY: `contender` still owns this descriptor.
        assert_eq!(
            unsafe { libc::flock(contender.as_raw_fd(), libc::LOCK_EX) },
            0
        );
    }

    #[test]
    fn ready_store_locations_skip_the_creation_hook() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = provisioner_config(directory.path());
        let hook = directory.path().join("create-parallax");
        write_hook(&hook, "exit 97");
        config.hooks.parallax_imagestore_create = hook.display().to_string();

        std::fs::create_dir(&config.parallax_imagestore).unwrap();
        let store = Store::new(StoreConfig::new(&config.hpc_image_store).unwrap());
        store.initialize().unwrap();

        let provisioner = ImageService::new(&config).unwrap();
        provisioner.ensure_store_locations().unwrap();
    }

    #[test]
    fn missing_store_locations_are_initialized_once() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = provisioner_config(directory.path());
        let hook = directory.path().join("create-parallax");
        write_hook(&hook, "mkdir -p \"$1\"");
        config.hooks.parallax_imagestore_create = hook.display().to_string();

        let provisioner = ImageService::new(&config).unwrap();
        provisioner.ensure_store_locations().unwrap();
        assert!(Path::new(&config.parallax_imagestore).is_dir());
        provisioner.store.require_initialized().unwrap();

        // Once both stores are ready, even a failing hook is not invoked.
        write_hook(&hook, "exit 97");
        provisioner.ensure_store_locations().unwrap();
    }

    #[test]
    fn preparing_runtime_store_does_not_initialize_authoritative_store() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = provisioner_config(directory.path());
        let hpc_parent = directory.path().join("images");
        config.hpc_image_store = hpc_parent.join("store").display().to_string();
        let hook = directory.path().join("create-parallax");
        write_hook(&hook, "mkdir -p \"$1\"");
        config.hooks.parallax_imagestore_create = hook.display().to_string();

        let provisioner = ImageService::new(&config).unwrap();
        provisioner.prepare_runtime_store().unwrap();

        assert_eq!(
            std::fs::metadata(hpc_parent).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(Path::new(&config.parallax_imagestore).is_dir());
        assert!(matches!(
            provisioner.store.require_initialized(),
            Err(Error::MissingStore(_))
        ));
    }

    #[test]
    fn ready_runtime_store_does_not_require_the_mutation_lock() {
        let directory = tempfile::tempdir().unwrap();
        let config = provisioner_config(directory.path());
        std::fs::create_dir(&config.parallax_imagestore).unwrap();
        let lock_path = provision_lock_path(Path::new(&config.hpc_image_store)).unwrap();
        std::fs::create_dir(&lock_path).unwrap();

        let provisioner = ImageService::new(&config).unwrap();
        provisioner.prepare_runtime_store().unwrap();
    }

    #[test]
    fn interrupted_hpc_store_initialization_is_resumed() {
        let directory = tempfile::tempdir().unwrap();
        let config = provisioner_config(directory.path());
        std::fs::create_dir(&config.parallax_imagestore).unwrap();
        let store = Store::new(StoreConfig::new(&config.hpc_image_store).unwrap());
        store.initialize().unwrap();
        File::create(Path::new(&config.hpc_image_store).join(crate::layout::INIT_PENDING)).unwrap();
        assert!(matches!(
            store.require_initialized(),
            Err(Error::InitializationIncomplete { .. })
        ));

        let provisioner = ImageService::new(&config).unwrap();
        provisioner.ensure_store_locations().unwrap();
        provisioner.store.require_initialized().unwrap();
    }

    #[test]
    fn invalid_parallax_location_is_not_replaced() {
        let directory = tempfile::tempdir().unwrap();
        let config = provisioner_config(directory.path());
        File::create(&config.parallax_imagestore).unwrap();

        let provisioner = ImageService::new(&config).unwrap();
        let error = provisioner.ensure_store_locations().unwrap_err();
        assert!(matches!(
            error,
            ProvisionError::InvalidStoreLocation {
                kind: "Parallax image",
                ..
            }
        ));
        assert!(matches!(
            provisioner.store.require_initialized(),
            Err(Error::MissingStore(_))
        ));
    }

    #[test]
    fn malformed_hpc_location_does_not_initialize_parallax() {
        let directory = tempfile::tempdir().unwrap();
        let config = provisioner_config(directory.path());
        std::fs::create_dir(&config.hpc_image_store).unwrap();
        File::create(Path::new(&config.hpc_image_store).join("unexpected")).unwrap();

        let provisioner = ImageService::new(&config).unwrap();
        let error = provisioner.ensure_store_locations().unwrap_err();
        assert!(matches!(
            error,
            ProvisionError::Store(Error::InvalidStore { .. })
        ));
        assert!(!Path::new(&config.parallax_imagestore).exists());
    }

    #[test]
    fn contexts_are_derived_from_config_and_job_directory() {
        let directory = tempfile::tempdir().unwrap();
        let config = Config {
            hpc_image_store: directory.path().join("store").display().to_string(),
            parallax_imagestore: directory.path().join("parallax").display().to_string(),
            podman_path: "/tools/podman".into(),
            conmon_path: "/tools/conmon".into(),
            mksquashfs_path: "/tools/mksquashfs".into(),
            ..Config::default()
        };
        let provisioner = ImageService::new(&config).unwrap();
        let job = directory.path().join("job");

        let context = provisioner.parallax_context(&job);
        assert_eq!(context.podman_path, Path::new("/tools/podman"));
        assert_eq!(
            context.conmon_path.as_deref(),
            Some(Path::new("/tools/conmon"))
        );
        assert_eq!(
            context.graphroot.as_deref(),
            Some(job.join("graphroot").as_path())
        );
        assert_eq!(
            context.runroot.as_deref(),
            Some(job.join("runroot").as_path())
        );
        assert_eq!(
            context.ro_store.as_deref(),
            Some(Path::new(&config.parallax_imagestore))
        );
    }
}
