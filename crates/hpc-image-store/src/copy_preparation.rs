use crate::{
    Error, Result, Store,
    error::io_error,
    locks::{LockIdentity, Operation, StoreGuard},
};
use std::{fs, path::PathBuf};

pub(crate) struct PreparedCopy<'a> {
    pub(crate) source_guard: StoreGuard<'a>,
    pub(crate) destination_guard: StoreGuard<'a>,
    pub(crate) canonical_source: PathBuf,
    pub(crate) canonical_destination: PathBuf,
}

pub(crate) fn prepare<'a>(source: &'a Store, destination: &'a Store) -> Result<PreparedCopy<'a>> {
    source.require_initialized()?;
    match destination.require_initialized() {
        Ok(()) => (),
        Err(Error::MissingStore(_) | Error::InitializationIncomplete { .. }) => {
            destination.initialize()?;
        }
        Err(error) => return Err(error),
    }

    let (canonical_source, source_lock) = resolve_store_identity(source)?;
    let (canonical_destination, destination_lock) = resolve_store_identity(destination)?;
    if canonical_source == canonical_destination || source_lock == destination_lock {
        return Err(Error::SameCopyStore {
            source_store: source.config().root().to_owned(),
            destination_store: destination.config().root().to_owned(),
        });
    }

    let source_endpoint = (source, Operation::CopySource, source_lock);
    let destination_endpoint = (destination, Operation::CopyDestination, destination_lock);
    let source_first = canonical_source < canonical_destination;
    let ((first, first_role, first_lock), (second, second_role, second_lock)) = if source_first {
        (source_endpoint, destination_endpoint)
    } else {
        (destination_endpoint, source_endpoint)
    };
    #[cfg(test)]
    crate::fsutil::checkpoint(
        "copy-preparation.before-operational-locks",
        first.config().root(),
    )?;
    let first_guard = first.prepare_with_lock_identity(first_role, Some(first_lock))?;
    #[cfg(test)]
    crate::fsutil::checkpoint("copy-preparation.first-prepared", first.config().root())?;
    let second_guard = second.prepare_with_lock_identity(second_role, Some(second_lock))?;
    let (source_guard, destination_guard) = if source_first {
        (first_guard, second_guard)
    } else {
        (second_guard, first_guard)
    };
    Ok(PreparedCopy {
        source_guard,
        destination_guard,
        canonical_source,
        canonical_destination,
    })
}

fn resolve_store_identity(store: &Store) -> Result<(PathBuf, LockIdentity)> {
    let root = store.config().root();
    let canonical =
        fs::canonicalize(root).map_err(|source| io_error("canonicalize store", root, source))?;
    let identity = LockIdentity::inspect(&store.layout.store_lock())?;
    Ok((canonical, identity))
}

#[cfg(test)]
mod tests;
