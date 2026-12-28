//! The locks a killed `git` leaves in a repository. git takes each before a
//! write and never removes another's, so one left behind fails every later
//! write of its ref or file.

use std::path::Path;
use std::{fs, io};

/// Removes every lock left in the repository `gitdir`. The repository's one
/// writer calls it, before any program of its own runs there: no one else
/// can own these.
///
/// # Errors
///
/// A directory not listed or a lock not removed.
pub fn remove_stale_locks(gitdir: &Path) -> io::Result<()> {
    fn refs(dir: &Path) -> io::Result<()> {
        if !dir.exists() {
            return Ok(());
        }
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                refs(&entry.path())?;
            } else if entry.file_type()?.is_file()
                && entry.path().extension().is_some_and(|s| s == "lock")
            {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }
    refs(&gitdir.join("refs"))?;
    for name in [
        "HEAD.lock",
        "config.lock",
        "packed-refs.lock",
        "index.lock",
        "shallow.lock",
        "objects/pack/multi-pack-index.lock",
    ] {
        let path = gitdir.join(name);
        if path.is_file() {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}
