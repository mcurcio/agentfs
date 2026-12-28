//! Queue takes off the actor (target git-model §6; docs/trees.md, "Takes").
//!
//! A take runs in three parts, one at a time per volume: the actor reads its
//! inputs under its lock ([`TreeActor::take_inputs`]); [`decide`] plans and
//! judges it on a [`BuiltSnapshot`], with the actor unlocked; the actor lands
//! the decision under its lock ([`TreeActor::land`]), or refuses it when a
//! step after the decision changed what it read. A landed decision read
//! nothing that changed and writes nothing an open file holds, so it is the
//! take an atomic decision at the land would have made.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use super::history::built::{BuiltSnapshot, History};
use super::history::take::{self as plan, Decided};
use super::history::{self, refs};
use super::journal::durable::RecordNo;
use super::journal::{Change, DecidedFile, TakeHead, TakeRecord, Target};
use super::live::{LiveOutcome, LivePatch};
use super::outside::OutsideTaken;
use super::stages::{Hold, Timer, Which, section};
use super::{Error, Result, Took, TreeActor};
use agentfs_contracts::TreeId;
use agentfs_forms::when::GroupKey;
use agentfs_referee::queue::{self, Key};
use agentfs_referee::{EventNumber, MergeFileIdentity, Value};

/// What a decision needs from the actor, read under its lock.
#[derive(Clone, Debug)]
pub(in crate::tree_actor) struct TakeInputs {
    pub tree: TreeId,
    /// The keys the tree's write-opens hold (R9).
    pub held: BTreeSet<Key>,
    /// The last step that moved the tree's head when the inputs were read.
    pub head_step: RecordNo,
    /// A fork's upstream, which its entries sync from.
    pub upstream: Option<TreeId>,
    /// Every record appended when the inputs were read: the decision waits
    /// for history built through it, so it sees every step its inputs saw.
    pub through: RecordNo,
    /// The root's live patches' entries whose take found the head was the
    /// patch's parent and waits for a write-open of its files: each stays
    /// waiting when the root moves meanwhile, and the take after the close
    /// holds it `moved` (R19.1).
    pub parent_waits: BTreeSet<String>,
}

/// A take decided on a built snapshot, not yet landed.
#[derive(Debug)]
pub(in crate::tree_actor) struct Decision {
    pub tree: TreeId,
    /// The tree whose change it takes: a landing's fork, a sync's upstream.
    pub source: TreeId,
    pub entry: String,
    /// The built point the decision read.
    pub decided_at: RecordNo,
    /// The tree's head step the decision saw ([`TakeInputs::head_step`]).
    pub head_at: RecordNo,
    /// The keys it read beside those it writes: rule 14's, and held keys
    /// that cut its sync or blocked an earlier entry.
    pub reads: BTreeSet<Key>,
    /// Its plan's keys (a losing change's files included, R9.1).
    pub writes: BTreeSet<Key>,
    /// Its record, each file on no object until it lands.
    pub take: TakeRecord<DecidedFile>,
    /// Where the bytes of the files it leaves are, written before its record.
    pub bytes: plan::TakeBytes,
    /// A live patch's take (R19): the patch and its outcome, whose verdict
    /// the take's own step records (R19.4).
    pub live: Option<(LivePatch, LiveOutcome)>,
    /// A change made outside the volume: what the take's own step settles.
    pub outside: Option<OutsideTaken>,
    started: Instant,
}

/// Why [`TreeActor::land`] did not land a decision. The take stays queued and
/// is decided again at the next built event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tree_actor) enum Refused {
    /// A step after the decision touched a key it read.
    FilesChanged,
    /// A write-open holds a key it writes.
    Held,
    /// A fast-forward's head moved after the decision.
    HeadMoved,
    /// Its queue entry is no longer queued.
    EntryGone,
}

/// The tree's first entry P1 lets go, decided on `snapshot`; none when every
/// entry waits, the queue as built is empty, or the snapshot is older than
/// the inputs. Pure over the snapshot's Git reads and the inputs. `deciding`
/// is the entry it is deciding when it fails: the queue's first, or the one
/// it planned or decided last.
///
/// A root entry made on the tree's head is decided by walking its commit
/// ([`plan::fast_forward`]); entries are planned only while a held key
/// keeps one waiting (with none held, the first is let go). Any other
/// landing, and a fork's sync, is judged on whole snapshots.
///
/// # Errors
///
/// A failed read of history, or a judgement that fails.
#[cfg(test)]
pub(in crate::tree_actor) fn decide(
    snapshot: &BuiltSnapshot,
    inputs: &TakeInputs,
    deciding: &mut Option<String>,
) -> Result<Option<Decision>> {
    decide_noting(snapshot, inputs, deciding, &mut BTreeSet::new())
}

/// [`decide`], with `parent_waits` given each live patch's entry found on
/// its parent and left waiting for a write-open ([`TakeInputs::parent_waits`]).
///
/// # Errors
///
/// As [`decide`].
pub(in crate::tree_actor) fn decide_noting(
    snapshot: &BuiltSnapshot,
    inputs: &TakeInputs,
    deciding: &mut Option<String>,
    parent_waits: &mut BTreeSet<String>,
) -> Result<Option<Decision>> {
    let started = Instant::now();
    let tree = inputs.tree;
    let entries = snapshot.queue(tree);
    if snapshot.at() < inputs.through || entries.is_empty() {
        return Ok(None);
    }
    *deciding = Some(entries[0].0.clone());
    agentfs_failpoints::hit("tree.take_decide")?;
    let open = &inputs.held;
    let Some(upstream) = inputs.upstream else {
        return decide_landing(snapshot, inputs, &entries, deciding, parent_waits, started);
    };
    let mine = history::tree_snapshot(snapshot.repo(), snapshot.tree_at(tree)?)?;
    // A fork's entries are sync markers, each planned alike from the
    // upstream's commits the fork lacks: P1 takes the first or none.
    let cut = {
        let _planning = Timer::start(Which::QueuePlan);
        plan::plan_sync(snapshot, tree, upstream, &mine, open)?
    };
    let plans = [queue::Plan {
        source: upstream,
        files: cut.keys().clone(),
    }];
    if queue::eligible(&plans, open).is_none() {
        return Ok(None);
    }
    let [plan_of] = plans;
    let mut reads: BTreeSet<Key> = cut.held().iter().cloned().collect();
    let entry = entries[0].0.clone();
    let decided = plan::decide_sync(snapshot, tree, upstream, cut)?;
    reads.extend(decided.reads.iter().cloned());
    judged(
        snapshot,
        inputs,
        (entry, plan_of),
        &mine,
        decided,
        reads,
        started,
    )
    .map(Some)
}

/// A root entry decided: planned in order while held keys keep entries
/// waiting (P1), then walked when it is a fast-forward of the tree's head,
/// else judged. A live patch's (R19) lands only as a fast-forward of the
/// head from its tip's parent, else is held, never judged.
fn decide_landing(
    snapshot: &BuiltSnapshot,
    inputs: &TakeInputs,
    entries: &[(String, git2::Oid)],
    deciding: &mut Option<String>,
    parent_waits: &mut BTreeSet<String>,
    started: Instant,
) -> Result<Option<Decision>> {
    let tree = inputs.tree;
    let open = &inputs.held;
    let repo = snapshot.repo();
    let current = snapshot.head(tree).ok_or(Error::NotFound)?;
    // P1 (`queue::eligible`), with a live patch's landing (R19): one whose
    // tip's parent is not the head is held `moved`, reading and writing
    // nothing, so no open file holds it back (R19.1); unless an earlier
    // take found the head was its parent and it still waits for a
    // write-open of its files: it stays waiting, and the take after the
    // close holds it.
    let mut plans = Vec::new();
    let mut waiting_files = BTreeSet::new();
    let mut waiting_sources = BTreeSet::new();
    let mut found = None;
    {
        let _planning = (!open.is_empty()).then(|| Timer::start(Which::QueuePlan));
        for (at, (entry, oid)) in entries.iter().enumerate() {
            *deciding = Some(entry.clone());
            let commit = repo.read_commit(*oid)?;
            let source = history::message::tree_of(&commit.message)?.ok_or(Error::Format)?;
            let live = history::message::live_patch(&commit.message);
            let on_parent = match live {
                Some((number, tip)) => {
                    let parent = tip_parent(repo, &commit, source)?;
                    if parent != current && !waiting_sources.contains(&source) {
                        let plan_of = plan::plan_landing(snapshot, *oid)?;
                        if inputs.parent_waits.contains(entry) && !plan_of.files.is_disjoint(open) {
                            parent_waits.insert(entry.clone());
                            waiting_files.extend(plan_of.files.iter().cloned());
                            waiting_sources.insert(plan_of.source);
                            plans.push(plan_of);
                            continue;
                        }
                        let patch = LivePatch { number, tip };
                        let outcome = LiveOutcome::Moved {
                            head: commit_id(current),
                        };
                        return Ok(Some(held(
                            snapshot, inputs, entry, source, patch, outcome, started,
                        )));
                    }
                    parent == current
                }
                None => false,
            };
            if open.is_empty() && waiting_files.is_empty() && waiting_sources.is_empty() {
                found = Some((at, None));
                break;
            }
            let plan_of = plan::plan_landing(snapshot, *oid)?;
            if plan_of.files.is_disjoint(open)
                && plan_of.files.is_disjoint(&waiting_files)
                && !waiting_sources.contains(&plan_of.source)
            {
                found = Some((at, Some(plan_of)));
                break;
            }
            if on_parent {
                parent_waits.insert(entry.clone());
            }
            waiting_files.extend(plan_of.files.iter().cloned());
            waiting_sources.insert(plan_of.source);
            plans.push(plan_of);
        }
    }
    let Some((index, chosen)) = found else {
        return Ok(None);
    };
    // The held keys that blocked an earlier entry: were one let go, an atomic
    // take would take that entry first.
    let mut reads: BTreeSet<Key> = plans
        .iter()
        .flat_map(|p| p.files.intersection(open).cloned())
        .collect();
    let (entry, incoming) = entries[index].clone();
    *deciding = Some(entry.clone());
    let commit = repo.read_commit(incoming)?;
    let base = *commit.parents.first().ok_or(Error::Format)?;
    let source = history::message::tree_of(&commit.message)?.ok_or(Error::Format)?;
    let live = history::message::live_patch(&commit.message);
    if let Some((number, tip)) = live {
        // R19: only a fast-forward of the head from the tip's parent. A
        // fork whose start left out what the crossing rules never carry (a
        // nested repository's lock the root holds) stands between them, and
        // a walk the crossing rules would cut is no fast-forward either:
        // held, never merged, nothing written.
        let patch = LivePatch { number, tip };
        let parent = tip_parent(repo, &commit, source)?;
        if parent != current {
            let outcome = LiveOutcome::Moved {
                head: commit_id(current),
            };
            return Ok(Some(held(
                snapshot, inputs, &entry, source, patch, outcome, started,
            )));
        }
        if base != current {
            let paths = history::fast_forward::changed_paths(repo, current, base)?;
            let outcome = LiveOutcome::NotFastForward { paths };
            return Ok(Some(held(
                snapshot, inputs, &entry, source, patch, outcome, started,
            )));
        }
        if history::fast_forward::fast_forward(repo, base, incoming)?.is_none() {
            let outcome = LiveOutcome::NotFastForward { paths: Vec::new() };
            return Ok(Some(held(
                snapshot, inputs, &entry, source, patch, outcome, started,
            )));
        }
    }
    // A change that may not land is judged, never walked: it loses whole.
    let unsupported = history::message::unsupported(&commit.message)?;
    if base == current
        && unsupported.is_empty()
        && let Some(streamed) = history::fast_forward::fast_forward(repo, base, incoming)?
    {
        #[cfg(feature = "oracle")]
        super::oracle::fast_forward(snapshot, tree, incoming, &streamed)?;
        let history::fast_forward::Streamed {
            files,
            names,
            dirs,
            plan: writes,
            consulted,
            bytes,
        } = streamed;
        reads.extend(consulted);
        let lens = bytes.lens();
        let chunks = TakeRecord::chunks_for(lens.iter().sum());
        return Ok(Some(Decision {
            tree,
            source,
            entry: entry.clone(),
            decided_at: snapshot.at(),
            head_at: inputs.head_step,
            reads,
            writes,
            take: TakeRecord {
                entry,
                whole: true,
                decided_at: snapshot.at(),
                head: TakeHead::FastForward {
                    to: incoming.to_string(),
                },
                files,
                names,
                collisions: Vec::new(),
                dirs,
                lens,
                chunks,
                forms: Vec::new(),
                kept: bytes.kept(),
            },
            bytes,
            // R19: a live patch on its parent lands as this fast-forward,
            // the root's next commit its Apply.
            live: live.map(|(number, tip)| {
                (
                    LivePatch { number, tip },
                    LiveOutcome::Landed {
                        at: commit_id(incoming),
                    },
                )
            }),
            outside: OutsideTaken::of(repo, incoming, &[])?,
            started,
        }));
    }
    // A live patch is never judged: it landed or was held above.
    let plan_of = match chosen {
        Some(plan_of) => plan_of,
        None => plan::plan_landing(snapshot, incoming)?,
    };
    let mine = history::tree_snapshot(repo, snapshot.tree_at(tree)?)?;
    let decided = plan::decide_landing(snapshot, tree, &mine, incoming)?;
    #[cfg(feature = "oracle")]
    if base == current && unsupported.is_empty() {
        super::oracle::refused(&decided.head)?;
    }
    reads.extend(decided.reads.iter().cloned());
    let outside = OutsideTaken::of(repo, incoming, &decided.collisions)?;
    let decision = judged(
        snapshot,
        inputs,
        (entry, plan_of),
        &mine,
        decided,
        reads,
        started,
    )?;
    Ok(Some(Decision {
        outside,
        ..decision
    }))
}

/// The parent a live patch's tip was written on (R19.2), read from its
/// Apply `commit` on fork `source`: the Apply's first parent, or that
/// commit's when it is the fork's own start commit (a fork whose start left
/// out a nested repository's lock is one `Sync` commit past its start,
/// docs/trees.md, "Forks made at a commit").
fn tip_parent(
    repo: &crate::tree_git::TreeGit,
    commit: &crate::tree_git::Commit,
    source: TreeId,
) -> Result<git2::Oid> {
    let first = *commit.parents.first().ok_or(Error::Format)?;
    let start = repo.read_commit(first)?;
    if let [parent] = start.parents.as_slice()
        && history::message::tree_of(&start.message)? == Some(source)
    {
        return Ok(*parent);
    }
    Ok(first)
}

/// A live patch's take held (R19.1; `not_fast_forward`): it deletes its
/// entry, ends its fork and records its verdict, and writes no file, so it
/// reads and writes no key: no open file holds it back. Its land is refused
/// when the head moves after it (`HeadMoved`), so a `moved` verdict names
/// the head at its land.
fn held(
    snapshot: &BuiltSnapshot,
    inputs: &TakeInputs,
    entry: &str,
    source: TreeId,
    patch: LivePatch,
    outcome: LiveOutcome,
    started: Instant,
) -> Decision {
    Decision {
        tree: inputs.tree,
        source,
        entry: entry.to_owned(),
        decided_at: snapshot.at(),
        head_at: inputs.head_step,
        reads: BTreeSet::new(),
        writes: BTreeSet::new(),
        take: TakeRecord {
            entry: entry.to_owned(),
            whole: true,
            decided_at: snapshot.at(),
            head: TakeHead::Stay,
            files: Vec::new(),
            names: Vec::new(),
            collisions: Vec::new(),
            dirs: Vec::new(),
            lens: Vec::new(),
            chunks: 0,
            forms: Vec::new(),
            kept: Vec::new(),
        },
        bytes: plan::TakeBytes::Assembled {
            images: Vec::new(),
            files: Vec::new(),
            kept: Vec::new(),
        },
        live: Some((patch, outcome)),
        outside: None,
        started,
    }
}

/// A commit's id as the contracts name it.
fn commit_id(oid: git2::Oid) -> agentfs_contracts::replication::CommitId {
    let mut bytes = [0; 20];
    bytes.copy_from_slice(oid.as_bytes());
    agentfs_contracts::replication::CommitId::from_bytes(bytes)
}

/// A judged take's decision: its record diffed from the tree as built
/// (`mine`), its bytes assembled from its sources.
fn judged(
    snapshot: &BuiltSnapshot,
    inputs: &TakeInputs,
    (entry, plan_of): (String, queue::Plan),
    mine: &agentfs_referee::Snapshot,
    decided: Decided,
    reads: BTreeSet<Key>,
    started: Instant,
) -> Result<Decision> {
    let tree = inputs.tree;
    let Decided {
        head,
        snapshot: after,
        collisions,
        entry_done,
        sources,
        reads: _,
    } = decided;
    let mut writes = plan_of.files;
    let (files, names, dirs) = match &after {
        Some(after) => {
            writes.extend(agentfs_referee::touches(mine, after));
            take_diff(mine, after)
        }
        None => Default::default(),
    };
    let bytes = plan::take_bytes(snapshot, tree, &files, &sources)?;
    let lens = bytes.lens();
    let chunks = TakeRecord::chunks_for(lens.iter().sum());
    Ok(Decision {
        tree,
        source: plan_of.source,
        entry: entry.clone(),
        decided_at: snapshot.at(),
        head_at: inputs.head_step,
        reads,
        writes,
        take: TakeRecord {
            entry,
            whole: entry_done,
            decided_at: snapshot.at(),
            head,
            files,
            names,
            collisions,
            dirs,
            lens,
            chunks,
            // Each member's form is Rules' answer for its name, given when
            // the take lands ([`TreeActor::record_take`]).
            forms: Vec::new(),
            kept: bytes.kept(),
        },
        bytes,
        live: None,
        outside: None,
        started,
    })
}

/// The actor as a take reaches it: locked only to read inputs and to land.
pub(in crate::tree_actor) trait Lands {
    /// Runs `f` on the actor, locked.
    ///
    /// # Errors
    ///
    /// [`Error::Stopped`] when the actor stopped; `f`'s.
    fn with<R>(&mut self, f: impl FnOnce(&mut TreeActor) -> Result<R>) -> Result<R>;

    /// Runs `f` on the actor, locked, with the gate of each of `tree`'s
    /// `groups` held, each taken once no member call of its group is
    /// queued, in [`GroupKey`] order, before the lock. A member write-open
    /// refuses the land there (its group's key is held).
    ///
    /// # Errors
    ///
    /// As [`Lands::with`].
    fn with_groups<R>(
        &mut self,
        tree: TreeId,
        groups: &BTreeSet<GroupKey>,
        f: impl FnOnce(&mut TreeActor) -> Result<R>,
    ) -> Result<R>;

    /// A take is decided and begins to land: before its groups are read.
    /// Nothing but a test's hook (`Recording::on_take_decided_with`).
    fn decided(&mut self) {}

    /// The volume's failed takes, reached without the lock.
    fn failures(&self) -> &TakeFailures;
}

impl Lands for &mut TreeActor {
    fn with<R>(&mut self, f: impl FnOnce(&mut TreeActor) -> Result<R>) -> Result<R> {
        f(self)
    }

    /// The actor alone runs no member call: nothing to wait for.
    fn with_groups<R>(
        &mut self,
        _: TreeId,
        _: &BTreeSet<GroupKey>,
        f: impl FnOnce(&mut TreeActor) -> Result<R>,
    ) -> Result<R> {
        f(self)
    }

    fn failures(&self) -> &TakeFailures {
        &self.take_failures
    }
}

/// One take in `tree`, as the view's worker, `take_next` and the CLI run it:
/// inputs under the lock, the decision on history built through them with the
/// actor unlocked, the land under the lock. A refused decision is decided
/// again on the history that refused it. The one place a take's failure is
/// judged: [`Error::Stopped`] and [`Error::Unruled`] (a sync that waits for
/// its upstream) are none; any other error is counted and named
/// ([`TakeFailures::failed`]) and returned; a take clears its entry.
///
/// # Errors
///
/// [`Error::Stopped`], a failed build, a failed decision or land.
pub(in crate::tree_actor) fn take_one(
    actor: &mut impl Lands,
    history: &History,
    tree: TreeId,
) -> Result<Took> {
    let mut deciding = None;
    let result = attempt(actor, history, tree, &mut deciding);
    match &result {
        Ok(Took::Taken) => {
            if let Some(entry) = &deciding {
                actor.failures().cleared(entry);
            }
        }
        Ok(Took::Waiting | Took::Empty) | Err(Error::Stopped | Error::Unruled { .. }) => {}
        // A fork dropped while its take ran (its upstream's settle, on
        // another thread): its queue went with it, so the take is empty,
        // whichever read found the fork gone. Not a failure.
        Err(_) if dropped(actor, tree) => {
            if let Some(entry) = &deciding {
                actor.failures().cleared(entry);
            }
            return Ok(Took::Empty);
        }
        Err(error) => {
            // Failed before a decision named an entry: the queue's first.
            if deciding.is_none() {
                deciding = actor
                    .with(|a| Ok(a.pointers.under(&refs::queue(tree)).into_iter().next()))
                    .ok()
                    .flatten()
                    .map(|(name, _)| name);
            }
            actor.failures().failed(tree, deciding.as_deref(), error);
        }
    }
    result
}

/// Whether `tree` is a fork dropped since its take began: the actor runs and
/// no longer serves it.
fn dropped(actor: &mut impl Lands, tree: TreeId) -> bool {
    actor
        .with(|a| Ok(!a.is_stopped() && !a.trees.contains_key(&tree)))
        .unwrap_or(false)
}

/// [`take_one`]'s take, `deciding` the entry it decides or lands last.
fn attempt(
    actor: &mut impl Lands,
    history: &History,
    tree: TreeId,
    deciding: &mut Option<String>,
) -> Result<Took> {
    loop {
        let inputs = actor.with(|a| {
            // A dropped fork's queue went with it: nothing to take.
            if !a.is_stopped() && !a.trees.contains_key(&tree) {
                return Ok(None);
            }
            a.tree(tree)?;
            if !a.queue_holds(tree) {
                return Ok(None);
            }
            // A take is a step: pending closes save first, and its plan reads
            // the tree they leave, as built.
            a.run_pending_closes(tree, None)?;
            a.take_inputs(tree).map(Some)
        })?;
        let Some(inputs) = inputs else {
            return Ok(Took::Empty);
        };
        history.wait_built(inputs.through)?;
        let snapshot = history.snapshot();
        let mut parent_waits = BTreeSet::new();
        let decision = decide_noting(&snapshot, &inputs, deciding, &mut parent_waits)?;
        // The entries before the one decided, or all of them, wait.
        let waiting: Vec<String> = snapshot
            .queue(tree)
            .into_iter()
            .map(|(name, _)| name)
            .filter(|name| decision.as_ref().is_none_or(|d| *name < d.entry))
            .collect();
        actor.with(|a| {
            a.note_waiting(&waiting, parent_waits);
            Ok(())
        })?;
        let Some(decision) = decision else {
            return Ok(Took::Waiting);
        };
        *deciding = Some(decision.entry.clone());
        actor.decided();
        // A take writing a member waits for its group's queued calls, then
        // holds its gate, before the actor's lock (R16.3).
        let groups = actor.with(|a| a.take_groups(&decision))?;
        match actor.with_groups(tree, &groups, |a| a.land(decision))? {
            Ok(_) => return Ok(Took::Taken),
            Err(refused) => {
                eprintln!("tree TakeRefused: tree={tree} {refused:?}");
            }
        }
    }
}

/// The volume's failed takes, shared with the gauge, which reads them without
/// the actor's lock. Kept by queue entry: an entry is failing from its failed
/// take until it is taken or leaves its queue (landed whole, its fork
/// dropped), so another entry's take never hides it (docs/trees.md, "Takes").
#[derive(Clone, Debug, Default)]
pub struct TakeFailures {
    inner: Arc<Mutex<FailedTakes>>,
}

#[derive(Debug, Default)]
struct FailedTakes {
    /// Each failing entry: its tree and its last error, as written.
    failing: BTreeMap<String, (TreeId, String)>,
    failed: u64,
}

/// What [`TakeFailures::counts`] answers: `failing`, the trees with a queue
/// entry whose last take failed and that is still queued; `failed`, the takes
/// failed since the volume opened.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TakeFailureCounts {
    pub failing: u64,
    pub failed: u64,
}

impl TakeFailures {
    fn lock(&self) -> std::sync::MutexGuard<'_, FailedTakes> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The failing trees and the failed takes now.
    pub fn counts(&self) -> TakeFailureCounts {
        let failed = self.lock();
        let trees: BTreeSet<TreeId> = failed.failing.values().map(|(tree, _)| *tree).collect();
        TakeFailureCounts {
            failing: trees.len() as u64,
            failed: failed.failed,
        }
    }

    /// Each failing entry, by name: its tree and its last error. What a
    /// release that leaves them queued names (docs/trees.md, "Volume
    /// lifecycle").
    pub fn failing(&self) -> Vec<(String, TreeId, String)> {
        self.lock()
            .failing
            .iter()
            .map(|(entry, (tree, error))| (entry.clone(), *tree, error.clone()))
            .collect()
    }

    /// Counts a failed take of `tree`'s `entry` (none when its queue is
    /// empty) and marks the entry failing. Writes `tree TakeFailed: tree=<t>
    /// entry=<e>: <error>; its entry stays queued` to stderr when the entry
    /// starts failing or fails otherwise: a take retried at every built event
    /// writes once, and the counter carries the rate.
    pub(in crate::tree_actor) fn failed(&self, tree: TreeId, entry: Option<&str>, error: &Error) {
        let text = error.to_string();
        let mut failed = self.lock();
        failed.failed = failed.failed.saturating_add(1);
        let Some(entry) = entry else {
            eprintln!("tree TakeFailed: tree={tree}: {text}");
            return;
        };
        let known = failed.failing.get(entry).map(|(_, last)| last);
        if known != Some(&text) {
            eprintln!("tree TakeFailed: tree={tree} entry={entry}: {text}; its entry stays queued");
            failed.failing.insert(entry.to_owned(), (tree, text));
        }
    }

    /// `entry` was taken, or left its queue: it is no longer failing.
    pub(in crate::tree_actor) fn cleared(&self, entry: &str) {
        self.lock().failing.remove(entry);
    }
}

/// A landing that dropped a fork's save, as it landed: the tree it landed
/// in, the fork, the ref that keeps the fork's commit, and its decisions'
/// kinds.
struct Collided {
    tree: TreeId,
    from: TreeId,
    kept: String,
    kinds: Vec<&'static str>,
}

/// The kinds of `collisions`, each once, in order of first appearance:
/// `Line`, `Name`, `Whole`, `Opaque`, or `Entry` (rules 13 and 14).
fn kinds_of(collisions: &[agentfs_referee::Collision]) -> Vec<&'static str> {
    use agentfs_referee::CollisionKind;
    let mut kinds = Vec::new();
    for collision in collisions {
        let kind = match collision.kind {
            CollisionKind::Name => "Name",
            CollisionKind::Line => "Line",
            CollisionKind::Whole => "Whole",
            CollisionKind::Entry(_) => "Entry",
            CollisionKind::Opaque => "Opaque",
        };
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    kinds
}

/// A tree volume's landings that dropped a fork's save (its loser kept under
/// `refs/collisions/<tree>/<loser>`, named in the landing's
/// `Agentfs-Collisions` trailer), counted by the tree each landed in:
/// `agentfs.takes.collided` reads it (docs/trees.md, "Takes"). One home: the
/// take's land, where the collision is recorded, says and counts it.
#[derive(Clone, Debug, Default)]
pub struct Collisions {
    inner: Arc<Mutex<CollisionCounts>>,
}

/// What [`Collisions::counts`] answers: the landings that dropped a fork's
/// save since the volume opened, by the tree each landed in.
pub type CollisionCounts = BTreeMap<TreeId, u64>;

impl Collisions {
    /// The landings that collided since the volume opened, by tree.
    pub fn counts(&self) -> CollisionCounts {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Counts one landing that collided, and writes `tree Collision:
    /// tree=<t> from=<fork> kept=<ref> kinds=<k,...>: the fork's save lost to
    /// the upstream's` to stderr.
    fn collided(&self, collided: &Collided) {
        let Collided {
            tree,
            from,
            kept,
            kinds,
        } = collided;
        eprintln!(
            "tree Collision: tree={tree} from={from} kept={kept} kinds={}: the fork's save lost \
             to the upstream's",
            kinds.join(",")
        );
        let mut counts = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let count = counts.entry(*tree).or_default();
        *count = count.saturating_add(1);
    }
}

/// The live patches' verdicts (ledger R19) recorded since the volume opened,
/// shared with the counter `agentfs.patch.live_verdicts`, which reads them
/// without the actor's lock. Each take that records one counts it (a
/// superseded tip's, whose verdict is not recorded, is not) and writes `tree LivePatch: patch=<n> tip=<t> landed at=<c>` or `... held
/// moved head=<h>` to stderr; the service counts the holds it records
/// itself ([`LiveVerdicts::count`]).
#[derive(Clone, Debug, Default)]
pub struct LiveVerdicts {
    inner: Arc<Mutex<LiveVerdictCounts>>,
}

/// What [`LiveVerdicts::counts`] answers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LiveVerdictCounts {
    pub landed: u64,
    pub moved: u64,
    /// Held `not_fast_forward`.
    pub not_fast_forward: u64,
}

impl LiveVerdicts {
    /// The live verdicts so far.
    pub fn counts(&self) -> LiveVerdictCounts {
        *self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Counts one live verdict and says it.
    pub fn count(&self, patch: LivePatch, outcome: &LiveOutcome) {
        let mut counts = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        match outcome {
            LiveOutcome::Landed { at } => {
                counts.landed = counts.landed.saturating_add(1);
                eprintln!(
                    "tree LivePatch: patch={} tip={} landed at={at}",
                    patch.number, patch.tip
                );
            }
            LiveOutcome::Moved { head } => {
                counts.moved = counts.moved.saturating_add(1);
                eprintln!(
                    "tree LivePatch: patch={} tip={} held moved head={head}",
                    patch.number, patch.tip
                );
            }
            LiveOutcome::NotFastForward { paths } => {
                counts.not_fast_forward = counts.not_fast_forward.saturating_add(1);
                eprintln!(
                    "tree LivePatch: patch={} tip={} held not_fast_forward paths={}",
                    patch.number,
                    patch.tip,
                    paths.join(",")
                );
            }
        }
    }
}

impl TreeActor {
    /// Whether `tree`'s queue holds an entry, as the journal's records name it.
    pub(in crate::tree_actor) fn queue_holds(&self, tree: TreeId) -> bool {
        !self.pointers.under(&refs::queue(tree)).is_empty()
    }

    /// The last step that moved `tree`'s head since this actor opened.
    fn head_step(&self, tree: TreeId) -> RecordNo {
        self.heads.get(&tree).copied().unwrap_or(RecordNo::ZERO)
    }

    /// What a decision on `tree` reads from the actor: the keys its
    /// write-opens hold, its head step, its upstream, and the last record.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] for no such tree; [`Error::Stopped`].
    pub(in crate::tree_actor) fn take_inputs(&self, tree: TreeId) -> Result<TakeInputs> {
        let _kind = section(Hold::Take);
        let t = self.tree(tree)?;
        let mut held = t.held(
            self.handles
                .values()
                .filter(|h| h.tree == tree)
                .map(|h| h.object),
        );
        // A member's write-open holds its group (R16.3).
        held.extend(
            self.member_open_groups(tree)
                .iter()
                .map(|key| queue::group(&key.0)),
        );
        // Only the root lands patches.
        let parent_waits = if tree.is_root() {
            self.live_parent_waits.clone()
        } else {
            BTreeSet::new()
        };
        Ok(TakeInputs {
            tree,
            held,
            head_step: self.head_step(tree),
            upstream: self.upstream_of(tree),
            through: self.durability().appended(),
            parent_waits,
        })
    }

    /// Notes when each waiting entry started waiting (the wait metrics), and
    /// the live patches' entries a take found on their parent and left
    /// waiting (R19.1): each stays noted until it leaves the queue.
    pub(in crate::tree_actor) fn note_waiting(
        &mut self,
        waiting: &[String],
        parent_waits: BTreeSet<String>,
    ) {
        let _kind = section(Hold::Take);
        self.live_parent_waits.extend(parent_waits);
        for reference in waiting {
            if !self.waiting_since.contains_key(reference) {
                self.waiting_since.insert(reference.clone(), Instant::now());
                self.metrics.waits = self.metrics.waits.saturating_add(1);
            }
        }
    }

    /// Records the keys a step of `tree` touched, while its queue holds an
    /// entry a decision may read: a decision reads a queue as built, so a
    /// step before the entry was queued is before every decision on it. A
    /// name touches every directory above it too: a take that judged a
    /// directory (rule 14) is refused by an entry made, moved or removed
    /// under it.
    pub(in crate::tree_actor) fn touch(
        &mut self,
        tree: TreeId,
        seq: u64,
        keys: impl IntoIterator<Item = Key>,
    ) {
        if !self.queue_holds(tree) {
            return;
        }
        let touched = self.touched.entry(tree).or_default();
        for key in agentfs_referee::with_directories(keys) {
            touched.insert(key, RecordNo::new(seq));
        }
    }

    /// Appends the take if no step after `decided_at` touched a key of
    /// `reads`, no write-open holds a key of `writes`, the entry is still
    /// queued, and (a fast-forward) the head has not moved; enqueues its
    /// moves under this record's number. A sync whose upstream moved since
    /// its decision lands as the take at its decision would: the upstream's
    /// later saves queue later entries.
    ///
    /// # Errors
    ///
    /// A failed record ([`Error::Stopped`], an I/O error), a failed read of
    /// the tree's write-opens, or a take whose shape does not apply.
    pub(in crate::tree_actor) fn land(
        &mut self,
        decision: Decision,
    ) -> Result<std::result::Result<EventNumber, Refused>> {
        let _kind = section(Hold::Take);
        let tree = decision.tree;
        // A fork dropped after the decision: its entry went with it.
        if !self.is_stopped() && !self.trees.contains_key(&tree) {
            return Ok(Err(Refused::EntryGone));
        }
        self.tree(tree)?;
        self.run_pending_closes(tree, None)?;
        if let Some(refused) = self.refusal(&decision)? {
            return Ok(Err(refused));
        }
        let event = self.record_take(decision)?;
        self.prune_touched(tree);
        Ok(Ok(event))
    }

    /// Why `decision` may not land now, or `None`. A failed read of the
    /// tree's write-opens is an error, never a land.
    fn refusal(&self, decision: &Decision) -> Result<Option<Refused>> {
        let tree = decision.tree;
        if self.pointers.get(&decision.entry).is_none() {
            return Ok(Some(Refused::EntryGone));
        }
        let changed = self.touched.get(&tree).is_some_and(|touched| {
            decision
                .reads
                .iter()
                .chain(&decision.writes)
                .any(|key| touched.get(key).is_some_and(|at| *at > decision.decided_at))
        });
        if changed {
            return Ok(Some(Refused::FilesChanged));
        }
        let held = self.take_inputs(tree)?.held;
        if !decision.writes.is_disjoint(&held) {
            return Ok(Some(Refused::Held));
        }
        // A live patch's hold names the head at its land (R19.1).
        let fast_forward =
            matches!(decision.take.head, TakeHead::FastForward { .. }) || decision.live.is_some();
        if fast_forward && self.head_step(tree) != decision.head_at {
            return Ok(Some(Refused::HeadMoved));
        }
        Ok(None)
    }

    /// Drops touched keys no later decision reads: those at or before the
    /// built point (every later decision is at or after it), and every key
    /// of a tree whose queue is empty.
    fn prune_touched(&mut self, tree: TreeId) {
        if !self.queue_holds(tree) {
            self.touched.remove(&tree);
            return;
        }
        let built = self.history.built_through();
        for touched in self.touched.values_mut() {
            touched.retain(|_, at| *at > built);
        }
    }

    /// Records a decided take and applies it: its shape's transition and the
    /// bytes of the files it changed.
    fn record_take(&mut self, decision: Decision) -> Result<EventNumber> {
        let Decision {
            tree,
            source,
            entry,
            take,
            bytes,
            started,
            live,
            outside,
            ..
        } = decision;
        // Its chunk records come first: the step's number is after them.
        let seq = self.next + take.chunks;
        let event = EventNumber::new(seq);
        let landing = tree.is_root();
        let mut pointers = Vec::new();
        match &take.head {
            TakeHead::FastForward { to } => {
                pointers.push(self.change(refs::branch(tree), Some(Target::Oid(to.clone()))));
            }
            TakeHead::Landing { .. } | TakeHead::Sync { .. } => {
                pointers
                    .push(self.change(refs::branch(tree), Some(Target::Step(RecordNo::new(seq)))));
            }
            TakeHead::Stay => {}
        }
        if take.whole {
            pointers.push(self.change(entry.clone(), None));
        }
        let mut collided = None;
        if let TakeHead::Landing { incoming } = &take.head
            && !take.collisions.is_empty()
        {
            let incoming: git2::Oid = incoming.parse().map_err(|_| Error::Format)?;
            let name = refs::collision(tree, incoming);
            if self.pointers.get(&name).is_none() {
                pointers.push(self.change(name.clone(), Some(Target::Oid(incoming.to_string()))));
            }
            collided = Some(Collided {
                tree,
                from: source,
                kept: name,
                kinds: kinds_of(&take.collisions),
            });
        }
        let mut enqueued = 0;
        if landing {
            enqueued = self.enqueue_syncs(tree, event, &mut pointers);
        }
        let whole = take.whole;
        // Each file the tree lacks on this step's own numbers, in the record:
        // the actor, its replay and the builder read one number; a member's
        // in the members' range, with its form, Rules' answer for its name.
        let held = self.held_objects(tree)?;
        let mut take = take;
        take.forms = self.take_forms(tree, &take, &held)?;
        let change = Change::Take {
            tree: tree.to_string(),
            take: Box::new(take.numbered(event, &held, &mut || self.mint_member())?),
        };
        let before = self.tree(tree)?.clone();
        // The shape's transition, tried before the record: a take that would
        // put two files on one object or leave an entry without its
        // directory fails here (finding 39, D1).
        let mut trial = before.clone();
        agentfs_failpoints::hit("tree.take_apply")
            .map_err(Error::from)
            .and_then(|()| trial.shape.apply(&change, event, 0))
            .map_err(|source| Error::TakeDoesNotApply {
                entry: entry.clone(),
                source: Box::new(source),
            })?;
        // The members it places, noted durably before its record: a stop
        // before they are placed leaves the note, and the next open lays
        // the groups out from history (`relay_placings`).
        let placement = match &change {
            Change::Take { take, .. } => self.placement(tree, (&before, &held), take, &trial),
            _ => Placement::default(),
        };
        if !placement.placed.is_empty() {
            self.refuse_over_untracked(tree, &placement.groups)?;
        }
        // Tried: what it added is let go of before the take is applied
        // again, so the two never stand together.
        drop(trial);
        if !placement.groups.is_empty() {
            self.areas.note_placing(
                tree,
                placement.groups.iter().map(|key| key.0.clone()).collect(),
            )?;
        }
        // A live patch's verdict and its fork's end, in the take's own step
        // (R19.4).
        let (mut rows, counted) = match live {
            Some((patch, outcome)) => {
                let writes = self.live.clone().verdict(self, source, patch, &outcome)?;
                (writes.rows, writes.recorded.then_some((patch, outcome)))
            }
            None => (Vec::new(), None),
        };
        // So is what became of a change made outside.
        if let Some(taken) = &outside {
            rows.extend(self.outside.clone().settled(self, taken)?);
        }
        let by = self.agentfs();
        // The files the take leaves are in its chunk records: each saved map
        // reads them there, never from memory.
        let (recorded, chunks, _) =
            self.record(by, &change, pointers, (&mut bytes.chunks(), &[]), rows)?;
        if recorded != seq {
            return Err(Error::Format);
        }
        // Again at the record's time, which gives the times it sets.
        let mut after = self.tree(tree)?.clone();
        let keys = after.shape.apply(&change, event, self.last_at_ns)?;
        self.touch(tree, seq, keys);
        if let Change::Take { take, .. } = &change {
            // The view drops each taken file's pages: a take that left one
            // as it was costs a page fill, never a byte compare. A member's
            // map keeps its length only: its bytes are the area's, placed
            // by a rename onto its name (`place_members`), so its view's
            // next lookup finds the new file and no page of it is old.
            for (object, map) in take.maps(&chunks, RecordNo::new(seq))? {
                let map = if after.is_member(object) {
                    super::recording::FileMap::as_before(map.len())
                } else {
                    self.changed.push((tree, object));
                    map
                };
                after.bytes.insert(object, map);
            }
        }
        self.trees.insert(tree, after);
        if let Change::Take { take, .. } = &change {
            self.place_members(tree, placement, take, &bytes);
        }
        self.live_parent_waits.remove(&entry);
        if let Some(since) = self.waiting_since.remove(&entry) {
            let nanos = u64::try_from(since.elapsed().as_nanos()).unwrap_or(u64::MAX);
            self.metrics.wait_nanos = self.metrics.wait_nanos.saturating_add(nanos);
            self.metrics.max_wait_nanos = self.metrics.max_wait_nanos.max(nanos);
        }
        self.metrics.queued = self
            .metrics
            .queued
            .saturating_sub(u64::from(whole))
            .saturating_add(enqueued);
        let nanos = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.metrics.takes = self.metrics.takes.saturating_add(1);
        self.metrics.take_nanos = self.metrics.take_nanos.saturating_add(nanos);
        self.metrics.max_take_nanos = self.metrics.max_take_nanos.max(nanos);
        if landing {
            self.metrics.landings = self.metrics.landings.saturating_add(1);
            self.metrics.landing_nanos = self.metrics.landing_nanos.saturating_add(nanos);
        } else {
            self.metrics.syncs = self.metrics.syncs.saturating_add(1);
            self.metrics.sync_nanos = self.metrics.sync_nanos.saturating_add(nanos);
        }
        self.after_step();
        if let Some(collided) = collided {
            self.collisions.collided(&collided);
        }
        if let Some((patch, outcome)) = counted {
            self.live_verdicts.count(patch, &outcome);
        }
        Ok(event)
    }
}

impl TreeActor {
    /// The groups of `tree` a decision writes a member of, by the names
    /// each such member has before and after it: what a take waits on
    /// and holds before it lands.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] for no such tree.
    pub(in crate::tree_actor) fn take_groups(
        &mut self,
        decision: &Decision,
    ) -> Result<BTreeSet<GroupKey>> {
        let held = self.held_objects(decision.tree)?;
        let t = self.tree(decision.tree)?;
        let mut groups = BTreeSet::new();
        let mut paths: Vec<String> = Vec::new();
        for (id, file) in &decision.take.files {
            let object = held.get(&id.0).copied();
            let member = match file {
                Some(file) => matches!(file.value, Value::Opaque(_)),
                None => object.is_some_and(|object| t.is_member(object)),
            };
            if !member {
                continue;
            }
            if let Some(object) = object {
                paths.extend(t.paths_of(object).map(str::to_owned));
            }
            if let Some((_, Some(history))) = decision.take.names.iter().find(|(of, _)| of == id)
                && let Ok(Some(path)) = history.path()
            {
                paths.push(path.to_owned());
            }
        }
        for path in paths {
            if let Ok((key, ..)) = self.member_of(decision.tree, &path) {
                groups.insert(key);
            }
        }
        Ok(groups)
    }

    /// The form of each file of an opaque value (a member, a file kept
    /// whole) the take adds or moves: the form at its new name
    /// ([`TreeActor::file_form`], Rules' answer for a new name)
    /// (`TakeRecord.forms`).
    fn take_forms(
        &self,
        tree: TreeId,
        take: &TakeRecord<DecidedFile>,
        held: &history::Objects,
    ) -> Result<Vec<(MergeFileIdentity, agentfs_contracts::forms::Form)>> {
        let t = self.tree(tree)?;
        let mut forms = Vec::new();
        for (id, file) in &take.files {
            let Some(file) = file else { continue };
            if !matches!(file.value, Value::Opaque(_)) {
                continue;
            }
            let moved = take.names.iter().find(|(of, _)| of == id);
            let path = match moved {
                Some((_, Some(history))) => history.path()?.map(str::to_owned),
                _ => held
                    .get(&id.0)
                    .and_then(|object| t.paths_of(*object).next().map(str::to_owned)),
            };
            let path = path.ok_or(Error::Format)?;
            if moved.is_some() || !held.contains_key(&id.0) {
                forms.push((*id, self.file_form(tree, &path)?));
            }
        }
        Ok(forms)
    }

    /// Where a take's members go in `tree`'s untracked area, from the tree
    /// `before` it and `after` it: each member it leaves at its name, from
    /// the `n`th file's bytes with its metadata; each member it moved or
    /// ended gone from its old name (a rename leaves the old name first);
    /// and the groups they are of.
    fn placement(
        &self,
        tree: TreeId,
        (before, held): (&super::tree::SavedTree, &history::Objects),
        take: &super::journal::TakeRecord,
        after: &super::tree::SavedTree,
    ) -> Placement {
        let mut placement = Placement::default();
        let mut index = 0;
        for (id, file) in &take.files {
            let old: Vec<String> = held
                .get(&id.0)
                .copied()
                .filter(|object| before.is_member(*object))
                .map(|object| before.paths_of(object).map(str::to_owned).collect())
                .unwrap_or_default();
            let at = index;
            if file.is_some() {
                index += 1;
            }
            let new = match file {
                Some(file) if after.is_member(file.object) => after
                    .paths_of(file.object)
                    .next()
                    .map(|path| (path.to_owned(), (at, file.meta))),
                _ => None,
            };
            for path in old {
                if new.as_ref().is_none_or(|(to, _)| *to != path) {
                    placement.work.push((path, None));
                }
            }
            if let Some((path, place)) = new {
                placement.placed.insert(path.clone());
                placement.work.push((path, Some(place)));
            }
        }
        placement
            .work
            .sort_by_key(|(path, place)| (place.is_some(), path.clone()));
        for (path, _) in &placement.work {
            if let Ok((key, ..)) = self.member_of(tree, path) {
                placement.groups.insert(key);
            }
        }
        placement
    }

    /// After a take recorded in `tree`: its [`Placement`] made in the
    /// tree's untracked area, each member placed from its bytes whole and
    /// atomically. Its groups' triggers start over from the take (their
    /// next point copies every member). Run with the groups' gates held and
    /// none of their members open, so no call sees a member half placed.
    /// Then the take's note goes. A failure is said, never the take's: the
    /// take is recorded, and the group's next point records what the area
    /// holds. A stop before the end leaves the note, and the next open lays
    /// the groups out from history ([`TreeActor::relay_placings`]).
    fn place_members(
        &mut self,
        tree: TreeId,
        placement: Placement,
        take: &super::journal::TakeRecord,
        bytes: &super::history::take::TakeBytes,
    ) {
        let Placement {
            work,
            placed,
            groups,
        } = placement;
        if work.is_empty() {
            return;
        }
        let Ok(after) = self.tree(tree).cloned() else {
            return;
        };
        let dirs: BTreeMap<String, agentfs_contracts::meta::Meta> = after
            .dirs
            .iter()
            .map(|(path, state)| (path.to_string(), state.meta))
            .collect();
        match self.areas.open(tree) {
            Ok(area) => {
                for (path, place) in work {
                    let writing = area.writing();
                    let done =
                        agentfs_failpoints::hit("tree.take_place").and_then(|()| match place {
                            None if placed.contains(&path) => Ok(()),
                            None => match writing.unlink_file(&path) {
                                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                                other => other,
                            },
                            Some((at, meta)) => {
                                let len = take.lens.get(at).copied().unwrap_or(0);
                                writing
                                    .containers(&path, &mut |dir| dirs.get(dir).copied())
                                    .and_then(|()| {
                                        writing.place(&path, &mut bytes.reader(at), len, meta)
                                    })
                            }
                        });
                    if let Err(e) = done {
                        eprintln!("tree TakeAreaFailed: tree={tree} path={path}: {e}");
                    }
                }
            }
            Err(e) => eprintln!("tree TakeAreaFailed: tree={tree}: {e}"),
        }
        for key in groups {
            let members = after.group_members(&key.0);
            self.group_taken(tree, &key, members);
        }
        if let Err(e) = self.areas.placed(tree) {
            eprintln!(
                "tree TakeAreaFailed: tree={tree}: its note stays, so the next open lays its groups out from history: {e}"
            );
        }
    }

    /// The object each named file of `tree` is on now, by identity: the
    /// tree's shape under the lock is the one judge
    /// ([`TakeRecord::numbered`]). Moved forward
    /// ([`history::objects_after`]) from the builder's at the built point the
    /// actor's shape rests on, or from the shape the tree's last take
    /// classified against since, so a take costs what its tree changed since,
    /// never every name; a tree no batch has moved since open visits its
    /// names once.
    pub(super) fn held_objects(&mut self, tree: TreeId) -> Result<history::Objects> {
        let shape = self.tree(tree)?.shape.clone();
        let objects = match self.take_objects.get(&tree) {
            Some((before, objects)) => history::objects_after(before, objects, &shape)?,
            None => history::objects_of(&shape)?,
        };
        // The unit tests' check, at every take: moved forward, the map is
        // the shape's.
        #[cfg(test)]
        {
            let visits = history::VISITS.with(std::cell::Cell::get);
            assert!(
                history::objects_of(&shape).is_ok_and(|all| all == objects),
                "{tree}: the objects moved forward disagree with its tree's"
            );
            history::VISITS.with(|v| v.set(visits));
        }
        let trees = &self.trees;
        self.take_objects.retain(|t, _| trees.contains_key(t));
        self.take_objects.insert(tree, (shape, objects.clone()));
        Ok(objects)
    }
}

/// Where a take's members go ([`TreeActor::placement`]): each name, gone
/// (`None`) or placed from the `n`th file's bytes with its metadata, in
/// order; the names placed; the groups they are of.
#[derive(Debug, Default)]
pub(in crate::tree_actor) struct Placement {
    work: Vec<(String, Option<(usize, agentfs_contracts::meta::Meta)>)>,
    placed: BTreeSet<String>,
    groups: BTreeSet<GroupKey>,
}

/// Each tree's shape as its last take classified against, and the object of
/// each named file there, by identity: where [`TreeActor::held_objects`]
/// moves forward from. Exact for any pair of shapes, and O(changes) between
/// two that share their maps' nodes, as a tree's shapes do.
pub(in crate::tree_actor) type TakeObjects =
    BTreeMap<TreeId, (super::tree::Shape, history::Objects)>;

/// At a new built point, each saved tree's take objects become the
/// builder's there, which its shape now rests on ([`TakeObjects`]): its
/// trees and their object numbers, published together. A tree without
/// published numbers, or no longer saved, has none.
pub(in crate::tree_actor) fn rebase_take_objects(
    take_objects: &mut TakeObjects,
    trees: &BTreeMap<TreeId, super::tree::SavedTree>,
    built: &imbl::OrdMap<TreeId, super::tree::Tree>,
    objects: &history::built::BuiltObjects,
) {
    take_objects.clear();
    for tree in trees.keys() {
        if let (Some(t), Some(objects)) = (built.get(tree), objects.get(tree)) {
            take_objects.insert(*tree, (t.shape.clone(), objects.clone()));
        }
    }
}

/// The touched keys of each tree, each key's last touching step.
pub(in crate::tree_actor) type Touched = BTreeMap<TreeId, BTreeMap<Key, RecordNo>>;

/// A take's changed files, names and directories, as its record holds them.
pub(in crate::tree_actor) type TakeDiff = (
    Vec<(agentfs_referee::MergeFileIdentity, Option<DecidedFile>)>,
    Vec<(
        agentfs_referee::MergeFileIdentity,
        Option<agentfs_referee::NameHistory>,
    )>,
    Vec<(String, Option<agentfs_contracts::meta::Meta>)>,
);

/// A take's decision on a built tree as a record: the files, names and
/// directories that differ from `mine`. A file is its value and metadata:
/// the object it is on is the tree's, given when the take lands
/// ([`TakeRecord::numbered`]).
pub(in crate::tree_actor) fn take_diff(
    mine: &agentfs_referee::Snapshot,
    decided: &agentfs_referee::Snapshot,
) -> TakeDiff {
    let mut files = Vec::new();
    for (id, file) in &decided.files {
        let same = mine
            .files
            .get(id)
            .is_some_and(|m| m.value == file.value && m.meta == file.meta);
        if !same {
            files.push((
                *id,
                Some(DecidedFile {
                    value: file.value.clone(),
                    meta: file.meta,
                }),
            ));
        }
    }
    for id in mine.files.keys() {
        if !decided.files.contains_key(id) {
            files.push((*id, None));
        }
    }
    let mut names = Vec::new();
    for (id, history) in &decided.names {
        if mine.names.get(id) != Some(history) {
            names.push((*id, Some(history.clone())));
        }
    }
    for id in mine.names.keys() {
        if !decided.names.contains_key(id) {
            names.push((*id, None));
        }
    }
    let mut dirs = Vec::new();
    for (path, meta) in &decided.dirs {
        if mine.dirs.get(path) != Some(meta) {
            dirs.push((path.clone(), Some(*meta)));
        }
    }
    for path in mine.dirs.keys() {
        if !decided.dirs.contains_key(path) {
            dirs.push((path.clone(), None));
        }
    }
    (files, names, dirs)
}

#[cfg(test)]
mod tests {
    use super::super::history::message;
    use super::super::test_support::{ATTRS, new_actor, rowless_fork, writer};
    use super::*;

    const ROOT: TreeId = TreeId::Root;

    /// The `kinds=` of a `tree Collision` line: each kind's label once, in
    /// the order the landing's decisions first name it.
    #[test]
    fn a_collisions_kinds_are_named_once_each() {
        use agentfs_referee::{Cause, Collision, CollisionKind, Version};

        let decision = |kind| Collision {
            lost: Version::Entry { path: "a".into() },
            winner: Version::Entry { path: "a".into() },
            kind,
        };
        let collisions = [
            CollisionKind::Line,
            CollisionKind::Line,
            CollisionKind::Name,
            CollisionKind::Whole,
            CollisionKind::Entry(Cause::Metadata),
            CollisionKind::Opaque,
            CollisionKind::Name,
            CollisionKind::Entry(Cause::DirectoryGone),
        ]
        .map(decision);
        assert_eq!(
            kinds_of(&collisions),
            ["Line", "Name", "Whole", "Entry", "Opaque"]
        );
        assert!(kinds_of(&[]).is_empty());
    }

    fn put(v: &mut TreeActor, tree: TreeId, path: &str, bytes: &[u8]) {
        let create = v.read(tree, path).is_err();
        let h = v
            .write_open(tree, path, &writer("w"), create.then_some(ATTRS))
            .unwrap();
        v.truncate(h, 0).unwrap();
        v.write(h, 0, bytes, false).unwrap();
        v.close(h).unwrap();
    }

    /// A root with `a` and `b`, a fork, and the fork's save of `a` queued
    /// in the root; with `collide`, the root's own save of `a` after the fork.
    fn queued_landing(dir: &std::path::Path, collide: bool) -> (TreeActor, TreeId) {
        let mut v = new_actor(dir);
        put(&mut v, ROOT, "a", b"one\n");
        put(&mut v, ROOT, "b", b"x\n");
        let fork = rowless_fork(&mut v);
        put(&mut v, fork, "a", b"fork\n");
        if collide {
            put(&mut v, ROOT, "a", b"root\n");
        }
        assert!(v.queue_holds(ROOT));
        (v, fork)
    }

    /// The take of `tree`'s next entry, decided on history built through now.
    fn decided(v: &TreeActor, tree: TreeId) -> Decision {
        let inputs = v.take_inputs(tree).unwrap();
        v.history.wait_built(inputs.through).unwrap();
        decide(&v.history.snapshot(), &inputs, &mut None)
            .unwrap()
            .unwrap()
    }

    /// What history says of the root as built: its head's tree and the
    /// collisions its head's message names.
    fn root_as_built(v: &TreeActor) -> (git2::Oid, Vec<String>) {
        v.settle().unwrap();
        let snapshot = v.history.snapshot();
        let commit = snapshot
            .repo()
            .read_commit(snapshot.head(ROOT).unwrap())
            .unwrap();
        let collisions = message::collisions(&commit.message)
            .unwrap()
            .iter()
            .map(|c| format!("{c:?}"))
            .collect();
        (commit.tree, collisions)
    }

    /// A take classifies its files against the receiving tree's objects
    /// moved forward from the built point, never by visiting every name of
    /// the tree under the lock: a landing in a large root costs its own size.
    #[test]
    fn a_landing_never_visits_every_name_of_its_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let mut v = new_actor(tmp.path());
        for i in 0..64 {
            put(&mut v, ROOT, &format!("f{i}"), b"x\n");
        }
        let fork = rowless_fork(&mut v);
        put(&mut v, fork, "f3", b"fork\n");
        put(&mut v, fork, "new", b"new\n");
        v.settle().unwrap();
        // Saves since the built point: the overlay the classification moves over.
        put(&mut v, ROOT, "f9", b"root\n");
        history::VISITS.with(|visits| visits.set(0));
        // Each of the fork's saves lands as its own take.
        let mut taken = 0;
        while v.take_next(ROOT).unwrap() == Took::Taken {
            taken += 1;
            assert_eq!(history::VISITS.with(std::cell::Cell::get), 0);
        }
        assert!(taken >= 2, "{taken}");
        assert_eq!(v.read(ROOT, "f3").unwrap(), b"fork\n");
        assert_eq!(v.read(ROOT, "new").unwrap(), b"new\n");
        assert_eq!(v.read(ROOT, "f9").unwrap(), b"root\n");
    }

    #[test]
    fn a_take_decided_before_disjoint_saves_lands_as_one_decided_after() {
        let (early, late) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (mut a, _) = queued_landing(early.path(), true);
        let decision = decided(&a, ROOT);
        put(&mut a, ROOT, "b", b"y\n");
        assert!(a.land(decision).unwrap().is_ok());
        let (mut b, _) = queued_landing(late.path(), true);
        put(&mut b, ROOT, "b", b"y\n");
        assert_eq!(b.take_next(ROOT).unwrap(), Took::Taken);
        let built = root_as_built(&a);
        assert!(!built.1.is_empty(), "the landing collides on a");
        assert_eq!(built, root_as_built(&b));
        for path in ["a", "b"] {
            assert_eq!(a.read(ROOT, path).unwrap(), b.read(ROOT, path).unwrap());
        }
    }

    #[test]
    fn a_take_whose_read_key_changed_is_refused_then_redecided() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut v, _) = queued_landing(tmp.path(), true);
        let decision = decided(&v, ROOT);
        put(&mut v, ROOT, "a", b"again\n");
        assert_eq!(v.land(decision).unwrap(), Err(Refused::FilesChanged));
        assert_eq!(v.take_next(ROOT).unwrap(), Took::Taken);
        assert!(!v.queue_holds(ROOT));
    }

    /// Rule 14's read keys: a landing that judged directory `q` (the fork's
    /// create under it) is refused by the root's rmdir of `q` after the
    /// decision, though the take writes nothing of `q`; decided again, the
    /// create loses whole as `directory-gone`.
    #[test]
    fn a_take_refused_for_a_consulted_directory_key_is_decided_again() {
        let tmp = tempfile::tempdir().unwrap();
        let mut v = new_actor(tmp.path());
        put(&mut v, ROOT, "a", b"one\n");
        v.mkdir(ROOT, "q", ATTRS, &writer("w")).unwrap();
        let fork = rowless_fork(&mut v);
        put(&mut v, fork, "q/x", b"");
        // Not a fast-forward: the root moved past the fork's first parent.
        put(&mut v, ROOT, "b", b"b\n");
        let decision = decided(&v, ROOT);
        assert!(decision.take.collisions.is_empty(), "q is there");
        assert!(decision.reads.contains(&Key::Name("q".to_owned())));
        assert!(!decision.writes.contains(&Key::Name("q".to_owned())));
        v.rmdir(ROOT, "q", &writer("w")).unwrap();
        assert_eq!(v.land(decision).unwrap(), Err(Refused::FilesChanged));
        while v.take_next(ROOT).unwrap() == Took::Taken {}
        assert!(!v.queue_holds(ROOT));
        assert!(v.read(ROOT, "q/x").is_err());
        let (_, collisions) = root_as_built(&v);
        assert!(
            collisions.iter().any(|c| c.contains("DirectoryGone")),
            "{collisions:?}"
        );
    }

    /// The root and a fork that removed `q` (undecided), the root moved past
    /// the fork's first parent, so the fork's landing is no fast-forward.
    fn fork_removed_q(dir: &std::path::Path) -> (TreeActor, TreeId) {
        let mut v = new_actor(dir);
        put(&mut v, ROOT, "a", b"one\n");
        v.mkdir(ROOT, "q", ATTRS, &writer("w")).unwrap();
        let fork = rowless_fork(&mut v);
        v.rmdir(fork, "q", &writer("w")).unwrap();
        put(&mut v, ROOT, "b", b"b\n");
        (v, fork)
    }

    /// Rule 14's read keys reach above a name: a landing that judged the
    /// fork's rmdir of `q` is refused by the root's create of `q/x` after the
    /// decision, which names only `q/x`; decided again, the rmdir loses whole
    /// as `directory-not-empty`.
    #[test]
    fn a_take_refused_for_an_entry_made_under_a_consulted_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut v, _) = fork_removed_q(tmp.path());
        let decision = decided(&v, ROOT);
        assert!(decision.take.collisions.is_empty(), "q is empty");
        assert!(decision.reads.contains(&Key::Name("q".to_owned())));
        put(&mut v, ROOT, "q/x", b"x\n");
        assert_eq!(v.land(decision).unwrap(), Err(Refused::FilesChanged));
        while v.take_next(ROOT).unwrap() == Took::Taken {}
        assert_eq!(v.read(ROOT, "q/x").unwrap(), b"x\n");
        let (_, collisions) = root_as_built(&v);
        assert!(
            collisions.iter().any(|c| c.contains("DirectoryNotEmpty")),
            "{collisions:?}"
        );
    }

    /// The case the rules leave out: the upstream's `q/x`, under the `q` the
    /// fork's undecided rmdir removed. The fork's sync fails, shows nothing of
    /// it and stays queued; once the upstream decides the rmdir (it loses),
    /// the sync brings `q` and `q/x`.
    #[test]
    fn a_sync_under_a_directory_the_forks_undecided_change_removed_waits() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut v, fork) = fork_removed_q(tmp.path());
        put(&mut v, ROOT, "q/x", b"x\n");
        match v.take_next(fork) {
            Err(Error::Unruled { path }) => assert_eq!(path, "q/x"),
            other => panic!("{other:?}"),
        }
        // A sync that waits for its upstream is no failed take.
        assert_eq!(v.take_failures().counts(), TakeFailureCounts::default());
        assert!(v.read(fork, "q/x").is_err());
        assert!(v.queue_holds(fork));
        while v.take_next(ROOT).unwrap() == Took::Taken {}
        while v.take_next(fork).unwrap() == Took::Taken {}
        assert_eq!(v.read(fork, "q/x").unwrap(), b"x\n");
    }

    /// D1 is the last guard of a take's record: a take that would remove a
    /// directory an entry is still under fails before anything is recorded,
    /// and the tree stays as it was.
    #[test]
    fn a_take_that_would_break_d1_is_refused_before_its_record() {
        let tmp = tempfile::tempdir().unwrap();
        let mut v = new_actor(tmp.path());
        put(&mut v, ROOT, "a", b"one\n");
        v.mkdir(ROOT, "q", ATTRS, &writer("w")).unwrap();
        put(&mut v, ROOT, "q/x", b"x\n");
        let fork = rowless_fork(&mut v);
        put(&mut v, fork, "a", b"fork\n");
        put(&mut v, ROOT, "b", b"b\n");
        let mut decision = decided(&v, ROOT);
        decision.take.dirs.push(("q".to_owned(), None));
        let next = v.next;
        match v.land(decision) {
            Err(Error::TakeDoesNotApply { source, .. }) => {
                assert!(matches!(*source, Error::Format), "{source}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(v.next, next, "nothing recorded");
        assert_eq!(v.read(ROOT, "q/x").unwrap(), b"x\n");
        assert_eq!(v.take_next(ROOT).unwrap(), Took::Taken);
        assert_eq!(v.read(ROOT, "a").unwrap(), b"fork\n");
    }

    /// An entry is failing until it is taken or leaves its queue: another
    /// entry's take does not clear it.
    #[test]
    fn a_failing_entry_is_cleared_only_by_its_own_take_or_removal() {
        let failures = TakeFailures::default();
        let fork = TreeId::Fork(1);
        failures.failed(ROOT, Some("e1"), &Error::Format);
        failures.failed(ROOT, Some("e1"), &Error::Format);
        failures.failed(fork, Some("f1"), &Error::Format);
        failures.failed(ROOT, None, &Error::Format);
        assert_eq!(
            failures.counts(),
            TakeFailureCounts {
                failing: 2,
                failed: 4
            }
        );
        failures.cleared("e2");
        assert_eq!(failures.counts().failing, 2);
        failures.cleared("f1");
        failures.cleared("e1");
        assert_eq!(
            failures.counts(),
            TakeFailureCounts {
                failing: 0,
                failed: 4
            }
        );
    }

    /// A fork dropped while its sync entry fails is no longer failing.
    #[cfg(feature = "failpoints")]
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "a tree actor test drops a rowless fork below the store"
    )]
    fn a_dropped_forks_failing_entry_is_cleared() {
        let tmp = tempfile::tempdir().unwrap();
        let mut v = new_actor(tmp.path());
        put(&mut v, ROOT, "a", b"one\n");
        let fork = rowless_fork(&mut v);
        put(&mut v, ROOT, "a", b"two\n");
        {
            let _guard = agentfs_failpoints::configure("tree.take_decide=error@*").unwrap();
            assert!(v.take_next(fork).is_err());
        }
        assert_eq!(v.take_failures().counts().failing, 1);
        v.drop_fork(fork, |_| Ok(Vec::new())).unwrap();
        assert_eq!(v.take_failures().counts().failing, 0);
    }

    #[test]
    fn a_take_whose_written_key_is_held_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut v, _) = queued_landing(tmp.path(), true);
        let decision = decided(&v, ROOT);
        let held = v.write_open(ROOT, "a", &writer("w"), None).unwrap();
        assert_eq!(v.land(decision).unwrap(), Err(Refused::Held));
        assert_eq!(v.take_next(ROOT).unwrap(), Took::Waiting);
        v.close(held).unwrap();
        assert_eq!(v.take_next(ROOT).unwrap(), Took::Taken);
    }

    #[test]
    fn a_fast_forward_after_a_head_move_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut v, _) = queued_landing(tmp.path(), false);
        let decision = decided(&v, ROOT);
        assert!(matches!(decision.take.head, TakeHead::FastForward { .. }));
        put(&mut v, ROOT, "b", b"y\n");
        assert_eq!(v.land(decision).unwrap(), Err(Refused::HeadMoved));
        assert_eq!(v.take_next(ROOT).unwrap(), Took::Taken);
        assert_eq!(v.read(ROOT, "a").unwrap(), b"fork\n");
        assert_eq!(v.read(ROOT, "b").unwrap(), b"y\n");
        let snapshot = {
            v.settle().unwrap();
            v.history.snapshot()
        };
        let head = snapshot
            .repo()
            .read_commit(snapshot.head(ROOT).unwrap())
            .unwrap();
        assert_eq!(
            head.parents.len(),
            2,
            "a landing, not the refused fast-forward"
        );
    }

    #[test]
    fn a_sync_decided_before_an_upstream_save_lands_and_the_save_follows() {
        let tmp = tempfile::tempdir().unwrap();
        let mut v = new_actor(tmp.path());
        put(&mut v, ROOT, "a", b"one\n");
        let fork = rowless_fork(&mut v);
        put(&mut v, ROOT, "a", b"two\n");
        assert!(v.queue_holds(fork));
        let decision = decided(&v, fork);
        put(&mut v, ROOT, "b", b"new\n");
        assert!(v.land(decision).unwrap().is_ok());
        assert_eq!(v.read(fork, "a").unwrap(), b"two\n");
        assert!(v.read(fork, "b").is_err(), "synced as decided");
        while v.take_next(fork).unwrap() == Took::Taken {}
        assert_eq!(v.read(fork, "b").unwrap(), b"new\n");
    }

    /// A landing that removes a file, and one that puts another over it, let
    /// its line map go: the builder's own check, at each batch of the unit
    /// tests (`BuildState::check_unnamed_lines`), fails the batch otherwise.
    #[test]
    fn a_file_a_landing_removes_or_replaces_lets_its_lines_go() {
        let tmp = tempfile::tempdir().unwrap();
        let mut v = new_actor(tmp.path());
        put(&mut v, ROOT, "removed", b"one\n");
        put(&mut v, ROOT, "replaced", b"two\n");
        let fork = rowless_fork(&mut v);
        v.unlink(fork, "removed", &writer("w")).unwrap();
        put(&mut v, fork, "new", b"three\n");
        v.rename(
            fork,
            "new",
            "replaced",
            super::super::RenameMode::Replace,
            &writer("w"),
        )
        .unwrap();
        while v.take_next(ROOT).unwrap() == Took::Taken {}
        v.settle().unwrap();
        assert!(v.read(ROOT, "removed").is_err());
        assert_eq!(v.read(ROOT, "replaced").unwrap(), b"three\n");
    }
}
