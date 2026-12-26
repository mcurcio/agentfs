//! The refs Replication carries, at built points (docs/trees.md, "History
//! trails the files"): what a remote's mirror reads of a tree volume. Each
//! value is the built event's, read with its point under one lock, never
//! the store's refs, which the copy after a built event can leave stale
//! (`tree CopyStale`); the notes tips, which are not built values, are the
//! store's. It holds History weakly: between its waits a mirror keeps
//! neither the store nor the volume's lease.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use agentfs_contracts::ports::StoreError;
use agentfs_contracts::replication::{BuiltPoint, Carried, CommitId, RowRef};
use git2::Oid;

use crate::tree_actor::{CarriedPointers, Chain, History, Recording, WaitError, WeakHistory};

/// One volume's carried refs as built, for one mirror.
pub struct BuiltRefs {
    history: WeakHistory,
    store: PathBuf,
    /// Set once: every wait of this source ends with `Stopped`.
    cancelled: Arc<AtomicBool>,
}

impl BuiltRefs {
    pub fn new(recording: &Recording) -> Self {
        let history = recording.history();
        Self {
            history: history.downgrade(),
            store: history.store_path(),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The volume's bare repository, for the transport's read-only handle.
    pub fn store(&self) -> PathBuf {
        self.store.clone()
    }

    /// History, while the volume is served and this source not cancelled.
    fn history(&self) -> Result<History, StoreError> {
        if self.cancelled.load(Ordering::SeqCst) {
            return Err(StoreError::Stopped);
        }
        self.history.upgrade().ok_or(StoreError::Stopped)
    }

    /// The carried refs at the current built point, from History's snapshot
    /// (the built event's pointers, one lock with the point); the notes tips
    /// from the store's refs. `StoreError::Damaged` for a point without a
    /// root.
    pub fn carried(&self) -> Result<Carried, StoreError> {
        let snapshot = self.history()?.snapshot();
        let at = BuiltPoint(snapshot.at().get());
        let damaged = |why: String| StoreError::Damaged(format!("built point {}: {why}", at.0));
        let CarriedPointers {
            root,
            collisions,
            rows,
            verify,
            evidence,
        } = snapshot
            .carried()
            .map_err(|e| damaged(format!("the notes refs not read: {e}")))?;
        let root = root.ok_or_else(|| damaged("no root".to_owned()))?;
        Ok(Carried {
            at,
            root: commit(root),
            collisions: collisions
                .into_iter()
                .map(|(tree, loser)| (tree, commit(loser)))
                .collect(),
            rows: rows
                .into_iter()
                .map(|(chain, tip)| (row(chain), commit(tip)))
                .collect(),
            verify: verify.map(commit),
            evidence: evidence.map(commit),
        })
    }

    /// Blocks until a built event moves the built point past `after`, then
    /// `carried()`. Never asks the builder to build. `StoreError::Stopped`
    /// once `cancel` was called or the volume stopped.
    pub fn next(&self, after: BuiltPoint) -> Result<Carried, StoreError> {
        self.history()?
            .wait_built_past(after.0, &self.cancelled)
            .map_err(stopped)?;
        self.carried()
    }

    /// Blocks until a built event moves the built point past `after`, at
    /// most `at_most`: whether one did.
    ///
    /// # Errors
    ///
    /// As [`BuiltRefs::next`].
    pub fn moved_within(&self, after: BuiltPoint, at_most: Duration) -> Result<bool, StoreError> {
        self.history()?
            .wait_built_past_within(after.0, at_most, &self.cancelled)
            .map_err(stopped)
    }

    /// Waits `at_most` or until `cancel` or the stop: `Stopped` then,
    /// `Ok(())` at the deadline.
    pub fn rest(&self, at_most: Duration) -> Result<(), StoreError> {
        self.history()?
            .rest(at_most, &self.cancelled)
            .map_err(stopped)
    }

    /// The stop's: asks the builder to build every record appended before
    /// the call, waits for it, then `carried()`.
    pub fn built_all(&self) -> Result<Carried, StoreError> {
        self.history()?.wait_built_appended().map_err(stopped)?;
        self.carried()
    }

    /// Wakes every `next` and `rest` of this source with `Stopped`;
    /// idempotent.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Some(history) = self.history.upgrade() {
            history.wake();
        }
    }
}

fn stopped(e: WaitError) -> StoreError {
    match e {
        WaitError::Stopped => StoreError::Stopped,
        WaitError::Failed(e) => StoreError::Damaged(format!("history not built: {e}")),
    }
}

fn commit(oid: Oid) -> CommitId {
    let mut bytes = [0u8; 20];
    bytes.copy_from_slice(oid.as_bytes());
    CommitId::from_bytes(bytes)
}

fn row(chain: Chain) -> RowRef {
    match chain {
        Chain::Volume => RowRef::Volume,
        Chain::Trees(fork) => RowRef::Trees(fork),
        Chain::Clients(tree) => RowRef::Clients(tree),
        Chain::Patches => RowRef::Patches,
        Chain::Branch => RowRef::Branch,
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use agentfs_contracts::name::VolumeName;
    use agentfs_contracts::pod::PodContext;
    use agentfs_contracts::volume::{VolumeId, VolumeIdentity};

    use super::*;

    /// `git` in `dir`'s repository (`GIT_DIR`) with a fixed identity, so a
    /// commit it writes does not depend on the runner's git config.
    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .env("GIT_DIR", dir)
            .env("GIT_AUTHOR_NAME", "outside")
            .env("GIT_AUTHOR_EMAIL", "outside@example.invalid")
            .env("GIT_COMMITTER_NAME", "outside")
            .env("GIT_COMMITTER_EMAIL", "outside@example.invalid")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn served() -> (tempfile::TempDir, Arc<Recording>) {
        let dir = tempfile::tempdir().unwrap();
        let identity = VolumeIdentity {
            name: VolumeName::parse("t").unwrap(),
            id: VolumeId(uuid::Uuid::from_u128(1)),
        };
        let rec = Recording::create(dir.path(), &identity, None, &PodContext::default()).unwrap();
        rec.settle().unwrap();
        (dir, rec)
    }

    /// The built event's pointers, not the store's refs: a ref the copy
    /// left (or anything else) moved in `history.git` is not carried.
    #[test]
    fn carried_answers_the_built_pointers() {
        let (dir, rec) = served();
        let refs = BuiltRefs::new(&rec);
        let store = dir.path().join("history.git");
        assert_eq!(refs.store(), std::fs::canonicalize(&store).unwrap());
        let built = refs.carried().unwrap();
        let head = git(&store, &["rev-parse", "refs/heads/root"]);
        assert_eq!(built.root.to_string(), head);
        assert!(built.collisions.is_empty());
        let tree = git(&store, &["rev-parse", "refs/heads/root^{tree}"]);
        let other = git(&store, &["commit-tree", &tree, "-m", "not built"]);
        git(&store, &["update-ref", "refs/heads/root", &other]);
        let after = refs.carried().unwrap();
        assert_eq!(after, built, "the store's moved ref is not what was built");
        assert_ne!(after.root.to_string(), other);
    }

    #[test]
    fn a_cancel_ends_every_wait() {
        let (_dir, rec) = served();
        let refs = Arc::new(BuiltRefs::new(&rec));
        let at = refs.carried().unwrap().at;
        assert_eq!(refs.rest(Duration::from_millis(10)), Ok(()));
        let (sent, ended) = std::sync::mpsc::channel();
        let waiting = Arc::clone(&refs);
        let next = sent.clone();
        std::thread::spawn(move || next.send(waiting.next(at).map(drop)));
        let resting = Arc::clone(&refs);
        std::thread::spawn(move || sent.send(resting.rest(Duration::from_secs(3600))));
        std::thread::sleep(Duration::from_millis(50));
        refs.cancel();
        for _ in 0..2 {
            let answer = ended.recv_timeout(Duration::from_secs(5));
            assert_eq!(
                answer,
                Ok(Err(StoreError::Stopped)),
                "the cancel ends the wait"
            );
        }
        assert_eq!(refs.next(BuiltPoint(0)), Err(StoreError::Stopped));
        refs.cancel();
    }

    /// Once the volume is dropped, its source holds nothing and answers
    /// `Stopped`.
    #[test]
    fn a_dropped_volume_stops_its_source() {
        let (_dir, rec) = served();
        let refs = BuiltRefs::new(&rec);
        assert_eq!(refs.built_all().unwrap(), refs.carried().unwrap());
        drop(rec);
        assert_eq!(refs.carried(), Err(StoreError::Stopped));
        assert_eq!(refs.next(BuiltPoint(0)), Err(StoreError::Stopped));
    }
}
