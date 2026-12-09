//! One remote-backed volume's cache on a node, on disk
//! (docs/target-architecture/future/remote-backed-rework.md, "The cache on the
//! node and the plugin"): `<root>/locks/<id>`, the lock one host or one
//! eviction holds, never removed; `<root>/caches/<id>/`, holding
//! `phase.json`, the state area `state/` and each home's kept repository
//! `remotes/<name>.git`. [`CacheDir`] is the adapter of the phase record's
//! port ([`PhaseStore`]): each write a temporary file, fsync and rename, so a
//! read needs no lock; it stamps the audit fields. Removal goes through
//! `Removing` only, and the record is the last file removed.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use agentfs_contracts::name::{Label, RemoteName};
use agentfs_contracts::phase::{Phase, PhaseRecord, PhaseStamp, PhaseStore, StoreError, Writer};
use agentfs_contracts::volume::VolumeId;
use agentfs_os::file_lock::{FileLock, Mode};
use agentfs_os::fsutil;

use crate::store::now;

/// The record's file in the cache's directory.
const RECORD: &str = "phase.json";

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
    /// Held until dropped.
    _lock: FileLock,
    /// The lock file: which cache the lock is of.
    path: PathBuf,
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
        let path = cache_dir(root, volume).join(RECORD);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(CacheError::Io { path, source }),
        };
        let record: PhaseRecord =
            serde_json::from_slice(&bytes).map_err(|e| StoreError::Unreadable {
                message: format!("{}: {e}", path.display()),
            })?;
        if record.version != PhaseRecord::VERSION {
            return Err(StoreError::Unreadable {
                message: format!(
                    "{}: version {}, not {}",
                    path.display(),
                    record.version,
                    PhaseRecord::VERSION
                ),
            }
            .into());
        }
        if record.volume != volume {
            return Err(StoreError::OtherVolume {
                found: record.volume,
            }
            .into());
        }
        Ok(Some(record))
    }

    /// The lock, waiting for another holder.
    ///
    /// # Errors
    ///
    /// [`CacheError::Io`].
    pub fn lock(&self) -> Result<CacheLock, CacheError> {
        let path = self.lock_path()?;
        let lock = FileLock::open(&path)
            .and_then(|file| FileLock::wait(file, Mode::Exclusive))
            .map_err(|source| CacheError::Io {
                path: path.clone(),
                source,
            })?;
        Ok(CacheLock { _lock: lock, path })
    }

    /// The lock, or none while another holds it.
    ///
    /// # Errors
    ///
    /// [`CacheError::Io`].
    pub fn try_lock(&self) -> Result<Option<CacheLock>, CacheError> {
        let path = self.lock_path()?;
        let lock = FileLock::try_take(&path, Mode::Exclusive).map_err(|source| CacheError::Io {
            path: path.clone(),
            source,
        })?;
        Ok(lock.map(|lock| CacheLock { _lock: lock, path }))
    }

    /// `<root>/locks/<id>`, its directory made.
    fn lock_path(&self) -> Result<PathBuf, CacheError> {
        let locks = self.root.join("locks");
        fsutil::create_dir_durably(&locks).map_err(|source| CacheError::Io {
            path: locks.clone(),
            source,
        })?;
        Ok(locks.join(id(self.volume)))
    }

    /// Whether `lock` is this cache's.
    fn holds(&self, lock: &CacheLock) -> bool {
        lock.path == self.root.join("locks").join(id(self.volume))
    }

    /// `<root>/caches/<id>/`.
    pub fn dir(&self) -> PathBuf {
        cache_dir(&self.root, self.volume)
    }

    /// The state area: `<dir>/state/`.
    pub fn state(&self) -> PathBuf {
        self.dir().join("state")
    }

    /// `remote`'s kept repository: `<dir>/remotes/<remote>.git`.
    pub fn kept(&self, remote: &RemoteName) -> PathBuf {
        self.dir()
            .join("remotes")
            .join(format!("{}.git", remote.as_str()))
    }

    /// Every file of the cache removed, `phase.json` last, then the
    /// directory; the lock file stays. Only from a record in `Removing`.
    ///
    /// # Errors
    ///
    /// [`CacheError`]: the record is not `Removing`, or a removal failed.
    pub fn remove(&self, lock: &CacheLock) -> Result<(), CacheError> {
        let dir = self.dir();
        let record = dir.join(RECORD);
        if !self.holds(lock) {
            return Err(CacheError::Io {
                path: lock.path.clone(),
                source: io::Error::other("the lock is another cache's"),
            });
        }
        match Self::read_phase(&self.root, self.volume)? {
            // No record: a removal that stopped after the record went, or a
            // directory made before its first record. Either holds nothing.
            None
            | Some(PhaseRecord {
                phase: Phase::Removing,
                ..
            }) => {}
            Some(_) => {
                return Err(CacheError::Io {
                    path: record,
                    source: io::Error::other("the cache's phase is not removing"),
                });
            }
        }
        let io = |path: &Path| {
            let path = path.to_owned();
            move |source| CacheError::Io { path, source }
        };
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(source) => return Err(CacheError::Io { path: dir, source }),
        };
        for entry in entries {
            let entry = entry.map_err(io(&dir))?;
            let path = entry.path();
            if path == record {
                continue;
            }
            if entry.file_type().map_err(io(&path))?.is_dir() {
                fs::remove_dir_all(&path).map_err(io(&path))?;
            } else {
                fs::remove_file(&path).map_err(io(&path))?;
            }
        }
        fsutil::sync_dir(&dir).map_err(io(&dir))?;
        // The record last: a removal that stops before here is resumed.
        match fs::remove_file(&record) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(CacheError::Io {
                    path: record,
                    source,
                });
            }
        }
        fs::remove_dir(&dir).map_err(io(&dir))?;
        let caches = self.root.join("caches");
        fsutil::sync_dir(&caches).map_err(io(&caches))
    }
}

/// `<root>/caches/<id>/`.
fn cache_dir(root: &Path, volume: VolumeId) -> PathBuf {
    root.join("caches").join(id(volume))
}

/// A volume's id as its cache's and its lock's file name.
fn id(volume: VolumeId) -> String {
    volume.0.hyphenated().to_string()
}

/// A store error from a cache error: an I/O failure's message, or the
/// store's own.
fn store_error(e: CacheError) -> StoreError {
    match e {
        CacheError::Store(e) => e,
        e @ CacheError::Io { .. } => StoreError::Io {
            message: e.to_string(),
        },
    }
}

impl PhaseStore for CacheDir {
    type Lock = CacheLock;

    fn read(&self) -> Result<Option<PhaseRecord>, StoreError> {
        Self::read_phase(&self.root, self.volume).map_err(store_error)
    }

    /// The record written whole: a temporary file, fsync, rename, fsync of
    /// the directory. `created` is the first write's stamp, kept; `changed`
    /// is this one's.
    fn write(
        &mut self,
        phase: Phase,
        by: Writer,
        lock: &CacheLock,
    ) -> Result<PhaseRecord, StoreError> {
        if !self.holds(lock) {
            return Err(StoreError::Io {
                message: format!("{}: the lock is another cache's", lock.path.display()),
            });
        }
        let changed = PhaseStamp {
            at: now(),
            node: self.node.clone(),
            pid: std::process::id(),
            by,
        };
        let created = self
            .read()?
            .map_or_else(|| changed.clone(), |record| record.created);
        let record = PhaseRecord {
            version: PhaseRecord::VERSION,
            volume: self.volume,
            phase,
            created,
            changed,
        };
        let dir = self.dir();
        let path = dir.join(RECORD);
        fsutil::create_dir_durably(&dir)
            .and_then(|()| fsutil::write_json_atomic(&path, &record))
            .map_err(|e| StoreError::Io {
                message: format!("{}: {e}", path.display()),
            })?;
        Ok(record)
    }
}

#[cfg(test)]
mod tests;
