//! A mark on a disk that says "you may open this", and proves when nobody
//! does any more (docs/library/core.md).
//!
//! One process, the **keeper** of the disk's mount, makes the mark
//! ([`make`]). Every process that writes the disk holds it ([`hold`]) for as
//! long as it does. To have the disk unmounted, the keeper withdraws the
//! mark ([`withdraw`]): that waits, with no time limit, until the last
//! holder let go, and removes the file. A later [`hold`] finds no mark and
//! is refused, so nothing opens the disk again between the withdrawal and
//! the unmount. A path the disk is not mounted at has no mark either, so a
//! holder never writes beneath a missing mount.
//!
//! Holders share the mark's lock and the withdrawal takes it alone. The lock
//! is released by the kernel when its holder ends, however it ends.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::file_lock::{FileLock, Mode};

/// The keeper's side: the mark it made, kept open. Dropping it leaves the
/// mark in place: a keeper that is restarted makes it again, which changes
/// nothing for its holders.
#[derive(Debug)]
pub struct Mark {
    path: PathBuf,
    file: File,
}

/// A holder's side: the disk may be written while this lives.
#[derive(Debug)]
pub struct Held {
    _lock: FileLock,
}

/// Why the mark could not be held.
#[derive(Debug, thiserror::Error)]
pub enum HoldError {
    /// There is no mark, or it is being withdrawn: the disk is not mounted
    /// here, or is on its way out.
    #[error("{} is not there: its disk is not mounted here, or is being let go", path.display())]
    NotOpen { path: PathBuf },
    #[error("{}: {error}", path.display())]
    Io { path: PathBuf, error: io::Error },
}

/// Makes the mark at `path`, or opens the one a former keeper left.
pub fn make(path: &Path) -> io::Result<Mark> {
    let file = FileLock::open(path)?;
    Ok(Mark {
        path: path.to_owned(),
        file,
    })
}

impl Mark {
    /// Waits until nothing holds the mark, then removes it. The file was
    /// opened when the mark was made, so this ends on a disk that no longer
    /// answers as soon as the last holder is gone; the removal may then
    /// fail, and the caller unmounts all the same.
    pub fn withdraw(self) -> io::Result<()> {
        let _alone = FileLock::wait(self.file, Mode::Exclusive)?;
        match std::fs::remove_file(&self.path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

/// Holds the mark at `path`, which this never makes. The file is looked at
/// again once locked: one that was withdrawn while this waited is refused.
pub fn hold(path: &Path) -> Result<Held, HoldError> {
    let not_open = || HoldError::NotOpen {
        path: path.to_owned(),
    };
    let failed = |error: io::Error| {
        if error.kind() == io::ErrorKind::NotFound {
            not_open()
        } else {
            HoldError::Io {
                path: path.to_owned(),
                error,
            }
        }
    };
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(failed)?;
    let lock = FileLock::wait(file, Mode::Shared).map_err(failed)?;
    let locked = lock.file().metadata().map_err(failed)?;
    let there = std::fs::symlink_metadata(path).map_err(failed)?;
    if (locked.dev(), locked.ino()) != (there.dev(), there.ino()) {
        return Err(not_open());
    }
    Ok(Held { _lock: lock })
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    fn refused(path: &Path) -> bool {
        matches!(hold(path), Err(HoldError::NotOpen { .. }))
    }

    #[test]
    fn a_disk_without_a_mark_is_never_opened() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("open");
        assert!(refused(&path));
        assert!(!path.exists(), "holding must not make the mark");
    }

    /// Mutation: take the lock shared in `withdraw`.
    #[test]
    fn a_withdrawal_waits_for_every_holder_and_then_refuses_new_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("open");
        let mark = make(&path).unwrap();
        let one = hold(&path).unwrap();
        let two = hold(&path).unwrap();
        let (done, withdrawn) = mpsc::channel();
        let waiting = std::thread::spawn(move || done.send(mark.withdraw()).unwrap());
        drop(one);
        assert!(
            withdrawn.recv_timeout(Duration::from_millis(200)).is_err(),
            "withdrawn while held"
        );
        drop(two);
        withdrawn
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap();
        waiting.join().unwrap();
        assert!(!path.exists());
        assert!(refused(&path));
    }

    /// A holder that was already waiting when the mark went is refused, even
    /// when a new mark is there by then. Mutation: drop the second look.
    #[test]
    fn a_holder_that_waited_through_a_withdrawal_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("open");
        drop(make(&path).unwrap());
        let alone = FileLock::try_take(&path, Mode::Exclusive).unwrap().unwrap();
        let late = path.clone();
        let (started, running) = mpsc::channel();
        let waiting = std::thread::spawn(move || {
            started.send(()).unwrap();
            refused(&late)
        });
        running.recv().unwrap();
        // Until it waits on the lock: it opened the file by then.
        let held_open = || {
            std::fs::read_dir("/proc/self/fd")
                .unwrap()
                .filter_map(|fd| std::fs::read_link(fd.unwrap().path()).ok())
                .filter(|target| *target == path)
                .count()
        };
        while held_open() < 2 {
            std::thread::yield_now();
        }
        std::fs::remove_file(&path).unwrap();
        drop(make(&path).unwrap());
        drop(alone);
        assert!(waiting.join().unwrap());
    }

    #[test]
    fn a_restarted_keeper_keeps_the_mark_and_its_holders() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("open");
        let first = make(&path).unwrap();
        let held = hold(&path).unwrap();
        drop(first);
        let second = make(&path).unwrap();
        let also = hold(&path).unwrap();
        drop((held, also));
        second.withdraw().unwrap();
    }
}
