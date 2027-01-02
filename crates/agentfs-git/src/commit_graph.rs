//! A repository's commit-graph: git's index of its commits. Without one, a
//! walk that must show a commit is no ancestor (a push's, and a fetch's from
//! a clone that has part of the history) reads every newer commit itself,
//! each from wherever its pack lies.
//!
//! Whoever owns the repository's packs runs [`WRITE`] after it adds one, and
//! calls [`settle`] before git reads what an earlier run left.

use std::fs::{self, File};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use sha1::{Digest as _, Sha1};

/// `git`'s arguments for the write: the commits the refs reach that no layer
/// holds yet go into a new layer, and git merges layers as they grow
/// (`--split`'s own rule). A layer is fsynced before it is renamed in.
pub const WRITE: [&str; 7] = [
    "-c",
    "core.fsync=commit-graph",
    "commit-graph",
    "write",
    "--reachable",
    "--split",
    "--no-progress",
];

/// Makes the commit-graph of `gitdir` sound, and says whether it was: one
/// that is damaged or cannot be read goes whole. git trusts what a graph says
/// of a commit over the commit itself, so a damaged one would fail every read
/// of a history that is whole; it does without one, and the next [`WRITE`]
/// makes one. What a killed write left goes too, so no write may be running.
///
/// # Errors
///
/// A graph that had to go and could not be removed.
pub fn settle(gitdir: &Path) -> io::Result<bool> {
    let sound = is_sound(gitdir).unwrap_or(false);
    if !sound {
        remove(gitdir)?;
    }
    Ok(sound)
}

/// Whether the bytes of each of the graph's files are those its closing
/// checksum was taken over, and the chain, the list of them, names files that
/// are there: git syncs each file but not the chain, so a power cut can leave
/// it its length and only zeros, which git reads past but its `fsck` fails
/// on. A killed write's lock and unfinished layers (`tmp_graph_*`), which git
/// never removes, are removed.
fn is_sound(gitdir: &Path) -> io::Result<bool> {
    let mut sound = checksum_holds(&single(gitdir));
    let entries = match fs::read_dir(layers(gitdir)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(sound),
        other => other?,
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("tmp_graph_") || name == "commit-graph-chain.lock" {
            fs::remove_file(entry.path())?;
        } else if name == "commit-graph-chain" {
            sound &= chain_holds(&entry.path())?;
        } else {
            sound &= checksum_holds(&entry.path());
        }
    }
    Ok(sound)
}

/// Whether `gitdir` has a commit-graph, in either form git keeps one.
#[must_use]
pub fn exists(gitdir: &Path) -> bool {
    single(gitdir).exists() || layers(gitdir).join("commit-graph-chain").exists()
}

/// Removes the commit-graph of `gitdir`, in either form git keeps one.
///
/// # Errors
///
/// A file of it that could not be removed.
pub fn remove(gitdir: &Path) -> io::Result<()> {
    let gone = |result: io::Result<()>| match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    };
    gone(fs::remove_file(single(gitdir)))?;
    gone(fs::remove_dir_all(layers(gitdir)))
}

/// The graph as one file.
fn single(gitdir: &Path) -> PathBuf {
    gitdir.join("objects/info/commit-graph")
}

/// The graph as layers, and the chain that lists them.
fn layers(gitdir: &Path) -> PathBuf {
    gitdir.join("objects/info/commit-graphs")
}

/// Whether each line of the commit-graph chain at `path` names a file
/// beside it, `graph-<hash>.graph`.
fn chain_holds(path: &Path) -> io::Result<bool> {
    let chain = fs::read(path)?;
    Ok(String::from_utf8_lossy(&chain).lines().all(|hash| {
        hash.len() == 40
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
            && path.with_file_name(format!("graph-{hash}.graph")).is_file()
    }))
}

/// Whether the file at `path` ends with the SHA-1 of what precedes it, as
/// git ends each commit-graph file. A file that is not there holds.
fn checksum_holds(path: &Path) -> bool {
    fn sums(path: &Path) -> io::Result<bool> {
        let mut file = File::open(path)?;
        let Some(body) = file.metadata()?.len().checked_sub(20) else {
            return Ok(false);
        };
        let mut hash = Sha1::new();
        let mut buffer = vec![0; 64 << 10];
        let mut content = (&mut file).take(body);
        loop {
            let read = content.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hash.update(&buffer[..read]);
        }
        let mut end = [0; 20];
        file.read_exact(&mut end)?;
        Ok(hash.finalize()[..] == end)
    }
    match sums(path) {
        Ok(holds) => holds,
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}
