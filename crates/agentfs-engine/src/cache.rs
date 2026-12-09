//! One remote-backed volume's cache on a node, on disk
//! (docs/target-architecture/future/remote-backed-rework.md, "The cache on the
//! node and the plugin"): `<root>/locks/<id>`, the lock one host or one
//! eviction holds, never removed; `<root>/caches/<id>/`, holding
//! `phase.json`, the state area `state/` and each home's kept repository
//! `remotes/<name>.git`. [`CacheDir`] is the adapter of the phase record's
//! port ([`PhaseStore`]): each write a temporary file, fsync and rename, so a
//! read needs no lock; it stamps the audit fields. Removal goes through
//! `Removing` only, and the record is the last file removed.
//!
//! The interface is frozen by slice S1a; slice S2 writes the bodies.
#![allow(
    unused_variables,
    dead_code,
    reason = "slice S1a froze the interface; slice S2 writes the bodies"
)]

use std::io;
use std::path::{Path, PathBuf};

use agentfs_contracts::name::{Label, RemoteName};
use agentfs_contracts::phase::{Phase, PhaseRecord, PhaseStore, StoreError, Writer};
use agentfs_contracts::volume::VolumeId;
use agentfs_os::file_lock::FileLock;

/// Why a cache's directory or lock could not be used.
#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    #[error("{}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// The cache's lock: held by its one writer, the host or an eviction.
pub struct CacheLock {
    lock: FileLock,
}

/// One volume's cache directory and lock under the plugin's root.
pub struct CacheDir {
    root: PathBuf,
    volume: VolumeId,
    /// The node the records are stamped with.
    node: Label,
}

impl CacheDir {
    /// `volume`'s cache under `root`, its records stamped with `node`.
    pub fn at(root: &Path, volume: VolumeId, node: Label) -> Self {
        Self {
            root: root.to_owned(),
            volume,
            node,
        }
    }

    /// The record of `volume`'s cache under `root`, read without the lock:
    /// what the plugin answers from.
    ///
    /// # Errors
    ///
    /// [`CacheError`]: unreadable.
    pub fn read_phase(root: &Path, volume: VolumeId) -> Result<Option<PhaseRecord>, CacheError> {
        todo!("slice S2")
    }

    /// The lock, waiting for another holder.
    ///
    /// # Errors
    ///
    /// [`CacheError::Io`].
    pub fn lock(&self) -> Result<CacheLock, CacheError> {
        todo!("slice S2")
    }

    /// The lock, or none while another holds it.
    ///
    /// # Errors
    ///
    /// [`CacheError::Io`].
    pub fn try_lock(&self) -> Result<Option<CacheLock>, CacheError> {
        todo!("slice S2")
    }

    /// `<root>/caches/<id>/`.
    pub fn dir(&self) -> PathBuf {
        todo!("slice S2")
    }

    /// The state area: `<dir>/state/`.
    pub fn state(&self) -> PathBuf {
        todo!("slice S2")
    }

    /// `remote`'s kept repository: `<dir>/remotes/<remote>.git`.
    pub fn kept(&self, remote: &RemoteName) -> PathBuf {
        todo!("slice S2")
    }

    /// Every file of the cache removed, `phase.json` last, then the
    /// directory; the lock file stays. Only from a record in `Removing`.
    ///
    /// # Errors
    ///
    /// [`CacheError`]: the record is not `Removing`, or a removal failed.
    pub fn remove(&self, lock: &CacheLock) -> Result<(), CacheError> {
        todo!("slice S2")
    }
}

impl PhaseStore for CacheDir {
    type Lock = CacheLock;

    fn read(&self) -> Result<Option<PhaseRecord>, StoreError> {
        todo!("slice S2")
    }

    fn write(
        &mut self,
        phase: Phase,
        by: Writer,
        lock: &CacheLock,
    ) -> Result<PhaseRecord, StoreError> {
        todo!("slice S2")
    }
}
