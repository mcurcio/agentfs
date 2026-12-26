//! A change made outside the volume (docs/branches.md; docs/trees.md, "A
//! change made outside"): what someone else did to the files of a commit of
//! history, recorded as the one commit of a fork made there that no one
//! opened, and queued for the root like any fork's. One journal record: no
//! branch moves, no untracked area is copied, and nothing of the fork is
//! left but its commit. The landing rules answer for it as for any fork; a
//! change with a path that cannot be recorded is recorded without it and
//! loses whole.

use std::path::{Path, PathBuf};

use agentfs_contracts::branch::{BranchSource, BranchVerdict};
use agentfs_contracts::replication::CommitId;
use agentfs_contracts::tree::TreeId;
use agentfs_referee::EventNumber;
use git2::Oid;

use super::apply::{ByteSource, PlanError, StreamedBytes, WrittenBlobs, commit_id, lost_in, oid};
use super::history::{message, refs};
use super::journal::durable::RecordNo;
use super::journal::{ApplyRecord, Change, TakeRecord};
use super::tree::Tree;
use super::{Error, PointerChange, Recording, Result, Target, TreeActor};
use crate::inbox::PatchChange;
use crate::tree_git::TreeGit;

/// The most unsupported paths a change names; more are left out.
const NAMED: usize = 20;

/// A change made outside, planned on its base off the actor's lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutsideChange {
    base: CommitId,
    records: Vec<ApplyRecord>,
    /// Each written file's blob and length, in `records`' order.
    blobs: WrittenBlobs,
    /// The repository those blobs are read from.
    from: PathBuf,
    /// The volume's `history.git`, which the plan was read against.
    store: PathBuf,
    unsupported: Vec<String>,
}

impl OutsideChange {
    /// Whether nothing of it can be recorded: it changes nothing, or only
    /// what [`OutsideChange::unsupported`] names.
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// The paths that keep it from landing, the first [`NAMED`] of them.
    pub fn unsupported(&self) -> &[String] {
        &self.unsupported
    }
}

/// What a take found of a change made outside: what its row step records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutsideTaken {
    pub source: BranchSource,
    /// The change's own commit in history, landed or lost: what a later
    /// change made over it is judged on.
    pub change: CommitId,
    pub verdict: BranchVerdict,
}

impl OutsideTaken {
    /// The change `incoming`, its take decided with `collisions`; none for a
    /// commit that is no files branch's change.
    pub(super) fn of(
        repo: &TreeGit,
        incoming: Oid,
        collisions: &[agentfs_referee::Collision],
    ) -> Result<Option<Self>> {
        let text = repo.read_commit(incoming)?.message;
        let Some(source) = message::source_of(&text).and_then(|s| s.parse().ok()) else {
            return Ok(None);
        };
        let unsupported = message::unsupported(&text)?;
        let verdict = if !unsupported.is_empty() {
            BranchVerdict::Unsupported { paths: unsupported }
        } else if collisions.is_empty() {
            BranchVerdict::Landed
        } else {
            BranchVerdict::Conflict {
                paths: lost_in(repo, incoming, collisions)?
                    .into_iter()
                    .take(NAMED)
                    .map(|path| path.as_str().to_owned())
                    .collect(),
            }
        };
        Ok(Some(Self {
            source,
            change: commit_id(incoming),
            verdict,
        }))
    }
}

impl Recording {
    /// `changes`, made outside the volume to the files `base` holds, planned
    /// as the entries that make `base`'s version of those paths what they
    /// say. `base` is any commit of a tree in history, the root's line or a
    /// fork's own; each blob is read from the repository `from`.
    /// `unsupported` are paths of the change that no entry can say; a
    /// change this volume cannot record joins them and the rest is planned.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] for a `base` that is no tree's commit; a failed
    /// read.
    pub fn plan_outside(
        &self,
        from: &Path,
        base: CommitId,
        changes: &[PatchChange],
        unsupported: Vec<String>,
    ) -> Result<OutsideChange> {
        self.settle()?;
        let snapshot = self.history().snapshot();
        let repo = snapshot.repo();
        repo.read_commit(oid(base)).map_err(|_| Error::NotFound)?;
        let mut unsupported = unsupported;
        let entries = self
            .plan_changes(base, changes, &mut |refusal| {
                unsupported.extend(refusal.path().map(|path| path.as_str().to_owned()));
                Ok(())
            })
            .map_err(|e| match e {
                PlanError::Engine(e) => e,
                PlanError::Refused(_) => Error::Invalid,
            })?;
        let mut tree = Tree::of_commit(repo, oid(base))?;
        let (lease, last) = {
            let actor = self.actor()?;
            (std::sync::Arc::clone(&actor.lease), actor.next)
        };
        #[expect(
            clippy::disallowed_methods,
            reason = "the branch's repository, not history: a change's blobs are read from it, and it never writes history.git"
        )]
        let store = TreeGit::open_with_lease(from, lease)?;
        let (mut records, blobs) = super::apply::outside_records(self, &store, &tree, entries)?;
        // Tried on its base before anything is recorded: the builder makes
        // it there, where a failure would stop history.
        let step = EventNumber::new(last);
        let blobs = match tree.apply_entries(&records, step, 0) {
            Ok(_) => blobs,
            Err(_) => {
                unsupported.extend(changes.first().map(|c| c.path().as_str().to_owned()));
                records.clear();
                Vec::new()
            }
        };
        unsupported.sort();
        unsupported.dedup();
        unsupported.truncate(NAMED);
        Ok(OutsideChange {
            base,
            records,
            blobs,
            from: from.to_owned(),
            store: repo.path().to_owned(),
            unsupported,
        })
    }

    /// `change` recorded as one step by agentfs and queued for the root, which
    /// lands or refuses it as a fork's change and settles `source` in the
    /// take's own step.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for an empty change or another volume's; a failed
    /// read of a blob or a failed record, which change nothing.
    pub fn record_outside(
        &self,
        change: &OutsideChange,
        source: &BranchSource,
    ) -> Result<RecordNo> {
        self.actor()?.record_outside(change, source)
    }

    /// The commits of `remote`'s files branch whose changes are still
    /// queued for the root.
    ///
    /// # Errors
    ///
    /// The engine's.
    pub fn outside_queued(&self) -> Result<Vec<BranchSource>> {
        self.settle()?;
        let snapshot = self.history().snapshot();
        let mut queued = Vec::new();
        for (_, commit) in snapshot.queue(TreeId::Root) {
            let text = snapshot.repo().read_commit(commit)?.message;
            queued.extend(message::source_of(&text).and_then(|s| s.parse().ok()));
        }
        Ok(queued)
    }
}

impl TreeActor {
    fn record_outside(
        &mut self,
        planned: &OutsideChange,
        source: &BranchSource,
    ) -> Result<RecordNo> {
        if planned.is_empty() || planned.store != self.history.snapshot().repo().path() {
            return Err(Error::Invalid);
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "the branch's repository, not history: a change's blobs are read from it, and it never writes history.git"
        )]
        let store = TreeGit::open_with_lease(&planned.from, std::sync::Arc::clone(&self.lease))?;
        let sources: Vec<ByteSource> = planned
            .blobs
            .iter()
            .map(|(oid, len)| ByteSource::Blob {
                oid: *oid,
                len: *len,
            })
            .collect();
        let lens: Vec<u64> = sources.iter().map(ByteSource::len).collect();
        let chunks = TakeRecord::chunks_for(lens.iter().sum());
        let seq = self.next + chunks;
        let change = Change::Outside {
            upstream: TreeId::Root.to_string(),
            base: planned.base.to_string(),
            entries: planned.records.clone(),
            lens,
            chunks,
            source: source.to_string(),
            unsupported: planned.unsupported.clone(),
        };
        let pointers = vec![PointerChange {
            name: refs::queue_entry(TreeId::Root, EventNumber::new(seq)),
            new: Some(Target::Step(RecordNo::new(seq))),
            old: None,
        }];
        let mut bytes = StreamedBytes::new(&store, &sources);
        let (recorded, _, _) = self.record(
            self.agentfs(),
            &change,
            pointers,
            (&mut bytes, &[]),
            Vec::new(),
        )?;
        if recorded != seq {
            return Err(Error::Format);
        }
        self.metrics.queued = self.metrics.queued.saturating_add(1);
        self.after_step();
        Ok(RecordNo::new(seq))
    }
}
