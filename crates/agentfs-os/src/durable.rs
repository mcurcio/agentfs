//! What has been written to a filesystem made to outlive a power cut, before
//! anything is said about it (docs/csi.md, the git server).
//!
//! The kernel reports a failed write to one `syncfs` and forgets it: the
//! next one says all is well over a disk that lost data. Two processes each
//! syncing alone would share out one failure, and the one that hears nothing
//! would promise what is gone. So every process of a server syncs through
//! [`Durable`], one at a time, and a failure marks the server **closed** for
//! all of them, before the next can sync, until a new one starts on an empty
//! directory.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use crate::file_lock::{FileLock, Mode};

/// The file in the shared directory that says a sync failed: its text says
/// why.
const CLOSED: &str = "closed";

/// Where the git server's containers share theirs, unless told otherwise.
pub const SHARED: &str = "/run/git-server/admin";

/// The synced content of `file` dropped from memory, so that what is read
/// next is what the disk holds: after a failed write, memory still has what
/// the disk lost.
///
/// # Errors
///
/// The kernel's.
pub fn forget(file: &File) -> io::Result<()> {
    rustix::fs::fadvise(file, 0, None, rustix::fs::Advice::DontNeed).map_err(io::Error::from)
}

/// The sync every process of one server shares, by the directory `shared`
/// they all see: its lock orders them, and a file in it says one failed.
#[derive(Debug, Clone)]
pub struct Durable {
    shared: PathBuf,
}

/// Why nothing may be said to be on disk.
#[derive(Debug, thiserror::Error)]
pub enum NotDurable {
    /// A write was lost, now or earlier: `why` is the first failure's.
    #[error(
        "the disk lost a write, so nothing is accepted until the server is started anew: {why}"
    )]
    Closed { why: String },
    /// The shared directory or the filesystem could not be read.
    #[error("{what}: {source}")]
    Io {
        what: String,
        #[source]
        source: io::Error,
    },
}

impl Durable {
    /// The sync shared by `shared`, a directory outside the filesystem
    /// synced, gone with the server's start.
    pub fn at(shared: impl Into<PathBuf>) -> Self {
        Self {
            shared: shared.into(),
        }
    }

    /// Everything written to the filesystem that holds `on` before this
    /// call is on disk when it returns.
    ///
    /// # Errors
    ///
    /// [`NotDurable::Closed`] once any sync of this server failed.
    pub fn sync(&self, on: &Path) -> Result<(), NotDurable> {
        // Not opened, nothing was asked of the disk, so nothing was lost.
        let fs = File::open(on).map_err(|source| NotDurable::Io {
            what: format!("opening {}", on.display()),
            source,
        })?;
        self.sync_with(|| rustix::fs::syncfs(&fs).map_err(io::Error::from))
    }

    /// Why the server is closed, if it is.
    ///
    /// # Errors
    ///
    /// [`NotDurable::Io`] when the shared directory cannot be read.
    pub fn closed(&self) -> Result<Option<String>, NotDurable> {
        match std::fs::read_to_string(self.shared.join(CLOSED)) {
            Ok(why) => Ok(Some(why.trim_end().to_owned())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(self.io("reading", e)),
        }
    }

    fn sync_with(&self, sync: impl FnOnce() -> io::Result<()>) -> Result<(), NotDurable> {
        // The directory itself is locked: a file in it would belong to one of
        // the server's users.
        let dir = File::open(&self.shared).map_err(|e| self.io("opening", e))?;
        let _alone = FileLock::wait(dir, Mode::Exclusive).map_err(|e| self.io("locking", e))?;
        if let Some(why) = self.closed()? {
            return Err(NotDurable::Closed { why });
        }
        let Err(failed) = sync() else { return Ok(()) };
        let why = failed.to_string();
        // Not written, the next sync would say ok: this call fails either
        // way, and says so.
        std::fs::write(self.shared.join(CLOSED), format!("{why}\n"))
            .map_err(|e| self.io(&format!("{why}; marking the server closed in"), e))?;
        Err(NotDurable::Closed { why })
    }

    fn io(&self, doing: &str, source: io::Error) -> NotDurable {
        NotDurable::Io {
            what: format!("{doing} {}", self.shared.display()),
            source,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lost() -> io::Result<()> {
        Err(io::Error::from_raw_os_error(libc::EIO))
    }

    #[test]
    fn a_sync_reaches_the_filesystem() {
        let shared = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let durable = Durable::at(shared.path());
        durable.sync(data.path()).unwrap();
        assert_eq!(durable.closed().unwrap(), None);
        // No disk was asked, so none lost a write.
        assert!(durable.sync(&data.path().join("gone")).is_err());
        assert_eq!(durable.closed().unwrap(), None);
    }

    #[test]
    fn a_failed_sync_closes_the_server_for_every_process() {
        let shared = tempfile::tempdir().unwrap();
        let failed = Durable::at(shared.path()).sync_with(lost).unwrap_err();
        assert!(matches!(failed, NotDurable::Closed { .. }), "{failed}");
        // Another process, whose own sync the kernel would call a success.
        let other = Durable::at(shared.path());
        let refused = other
            .sync_with(|| panic!("no sync once one failed"))
            .unwrap_err();
        assert!(
            matches!(&refused, NotDurable::Closed { why } if why.contains("os error 5")),
            "{refused}"
        );
        // A new start's directory is empty.
        std::fs::remove_file(shared.path().join(CLOSED)).unwrap();
        other.sync_with(|| Ok(())).unwrap();
    }

    #[test]
    fn a_failure_is_known_before_the_next_sync_begins() {
        let shared = tempfile::tempdir().unwrap();
        let durable = Durable::at(shared.path());
        let (in_sync, begun) = std::sync::mpsc::channel();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|threads| {
            let first = threads.spawn(|| {
                durable.sync_with(move || {
                    in_sync.send(()).unwrap();
                    wait.recv().unwrap();
                    lost()
                })
            });
            begun.recv().unwrap();
            let second = threads.spawn(|| durable.sync_with(|| Ok(())));
            go.send(()).unwrap();
            assert!(first.join().unwrap().is_err());
            assert!(second.join().unwrap().is_err());
        });
    }

    #[test]
    fn a_missing_shared_directory_is_no_success() {
        let shared = tempfile::tempdir().unwrap();
        let durable = Durable::at(shared.path().join("gone"));
        assert!(matches!(
            durable.sync(shared.path()),
            Err(NotDurable::Io { .. })
        ));
    }
}
