//! The call path as a view host, the CLI and the conformance replay reach it:
//! the tree actor behind its one lock, with the lock discipline in this one
//! place. Under the lock a call decides, appends (no fsync) and applies;
//! durability waits, lag-gate waits and a close's decision run outside it
//! (docs/trees.md, "Recording and durability"). Each hold is measured
//! (`Stages::actor_lock`, and by kind of work in `Stages::lock_hold`), and
//! so is each wait to take the lock (`Stages::lock_wait`).
//!
//! A RELEASE is begun under the lock ([`Recording::start_close_with`]) and
//! its save, a pending save, is decided and landed later by
//! [`SaveToDecide::finish`], on a view's save worker. A file's saves land in
//! the order their closes began: a later one waits on the close epoch, a
//! counter bumped at every landing or failure of a pending save. Lock order:
//! the actor, then the waiters of [`Recording::when_saved_then`], then the
//! epoch (docs/trees.md, "Recording and durability").

use std::collections::BTreeMap;
use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};

use agentfs_contracts::clients::FileOwner;
use agentfs_contracts::pod::{PodContext, WriterAt};
use agentfs_contracts::volume::VolumeIdentity;
use agentfs_forms::when::{GroupKey, Written};

use crate::session::MemberAt;

use super::due::{Adoption, Answered};
use super::groups::{GroupHeld, GroupJob, Groups};
use super::history::built::History;
use super::journal::durable::{Durability, RecordNo, Recorded};
use super::points::PointStart;
use super::recording::{CloseStart, CloseWork};
use super::stages::{self, Held};
use super::takes::{self, Lands};
use super::{Error, Saved, Took, TreeActor, Upkeep};
use agentfs_contracts::TreeId;

/// The actor, locked through the call path: [`TreeActor`] by `Deref`. Each
/// hold, from the lock taken to its release, adds one run of
/// `Stages::actor_lock`, with each kind of work's share of it in
/// `Stages::lock_hold`, and reports each tree's overlay to the lag gate
/// before the lock is released. [`ActorGuard::unlocked`] ends one hold and
/// begins another.
pub struct ActorGuard<'a> {
    /// The lock: `Some` except while [`ActorGuard::unlocked`] runs its
    /// work, when the guard itself is borrowed mutably and unreachable.
    guard: Option<MutexGuard<'a, TreeActor>>,
    held: Option<Held>,
    recording: &'a Recording,
}

impl Drop for ActorGuard<'_> {
    /// Ends the hold: see `ActorGuard::release`.
    fn drop(&mut self) {
        self.release();
    }
}

impl<'a> ActorGuard<'a> {
    /// A hold of `recording`'s actor, its lock just taken.
    fn hold(recording: &'a Recording, guard: MutexGuard<'a, TreeActor>) -> Self {
        Self {
            guard: Some(guard),
            held: Some(Held::start()),
            recording,
        }
    }

    /// Ends this hold. Every step and every rebuild at a built event runs
    /// under a guard, so the gate sees each tree's overlay grow at each
    /// step and shrink at each rebuild: event-driven. The overlays are
    /// reported with the actor still locked (lock order: the actor, then
    /// History), then the hold's measure ends, then the lock is released:
    /// a hold is counted before the next caller's wait ends, so a snapshot
    /// of the stages read in a hold counts every earlier hold and exactly
    /// one wait more (its own hold's).
    fn release(&mut self) {
        if let Some(guard) = self.guard.take() {
            guard.history().overlays(
                guard
                    .trees
                    .iter()
                    .map(|(tree, saved)| (*tree, saved.overlay_bytes())),
            );
            drop(self.held.take());
            let stopped = std::thread::panicking() || guard.is_stopped();
            drop(guard);
            if stopped {
                self.recording.tell_stopped();
            }
        }
        drop(self.held.take());
    }

    /// Runs `work` with the actor's lock released, then takes it again, as
    /// parking_lot's `MutexGuard::unlocked` does: the one way a call path
    /// that holds the lock does slow work without it (a pending fold,
    /// `PendingFold::fold`). Each side is its own measured hold, its
    /// overlays reported as at a drop, and the wait to take the lock again
    /// is measured as every wait is. Whatever the caller read through the
    /// guard before may have moved by the time it returns. The guard cannot
    /// be reached while `work` runs: it is borrowed mutably.
    ///
    /// # Errors
    ///
    /// [`Error::Stopped`] when the actor stopped meanwhile, or its lock was
    /// poisoned; `work` has run, and the guard holds the lock again.
    pub(crate) fn unlocked<R>(&mut self, work: impl FnOnce() -> R) -> Result<R, Error> {
        self.release();
        #[cfg(test)]
        if let Some(hook) = &*self
            .recording
            .in_unlocked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        {
            hook();
        }
        let done = work();
        let waiting = std::time::Instant::now();
        let (guard, poisoned) = match self.recording.actor.lock() {
            Ok(guard) => (guard, false),
            Err(poisoned) => (poisoned.into_inner(), true),
        };
        stages::waited(waiting);
        self.held = Some(Held::start());
        let stopped = poisoned || guard.is_stopped();
        self.guard = Some(guard);
        if stopped {
            return Err(Error::Stopped);
        }
        Ok(done)
    }

    /// The lock, held whenever the guard can be reached: only
    /// [`ActorGuard::unlocked`]'s work runs without it, with the guard
    /// borrowed mutably.
    fn locked(&self) -> &MutexGuard<'a, TreeActor> {
        self.guard
            .as_ref()
            .expect("the actor's guard is reached only while it holds the lock")
    }

    /// [`ActorGuard::locked`], mutably.
    fn locked_mut(&mut self) -> &mut MutexGuard<'a, TreeActor> {
        self.guard
            .as_mut()
            .expect("the actor's guard is reached only while it holds the lock")
    }
}

impl Deref for ActorGuard<'_> {
    type Target = TreeActor;

    fn deref(&self) -> &TreeActor {
        self.locked()
    }
}

impl DerefMut for ActorGuard<'_> {
    fn deref_mut(&mut self) -> &mut TreeActor {
        self.locked_mut()
    }
}

/// What runs when a deferred call may go on: given the durability or gate
/// outcome, it sends the FUSE reply. Runs on the journal's waiter thread or
/// the gate's, never with the actor locked.
pub type Then = Box<dyn FnOnce(Result<(), Error>) + Send + 'static>;

/// A refused call's retry ([`Recording::when_saved_then`]), with the record
/// its refusal waits below.
type Refused = (RecordNo, Then);

/// Tests: what a settle tells its hook as it begins to wait
/// (`Recording::on_settle_wait_with`).
#[cfg(any(test, feature = "test-util"))]
type SettleHook = Box<dyn Fn(Option<RecordNo>) + Send>;

/// How a RELEASE goes on after its first half
/// ([`Recording::start_close_with`]): saved already, under the one hold, or
/// a pending save for the view's save worker to decide and land
/// (docs/trees.md, "Pending saves").
#[must_use = "a pending save must be finished or dropped, which leaves it a failed pending save"]
pub enum Closing {
    /// Saved under the lock: an unchanged open, a quick save, an anonymous
    /// or orphaned file's, or one after the tree's failed closes.
    Saved(Saved),
    /// The file is a pending save until [`SaveToDecide::finish`] lands it:
    /// held for takes (model rule 9), its content served to its own client.
    Decide(SaveToDecide),
}

/// A pending save: a closed file's save, begun under the lock and not yet
/// landed. Its open takes no more calls; its file counts as open for every
/// take, sync and landing until it lands; opens by its own client read its
/// pending content ([`crate::session::SessionGuard::open_map`]).
///
/// Dropped unfinished, a panic's unwinding included, it becomes a failed
/// pending save: its handle stays open, saved again at its tree's next step
/// and at restart, and every [`Recording::when_saved_then`] waiting on its
/// file runs.
pub struct SaveToDecide {
    recording: Arc<Recording>,
    handle: u64,
    /// The file it saves, by tree and object: whose waiters run once it
    /// lands or fails.
    file: (TreeId, u64),
    /// The snapshot taken when the close began; None for a close queued
    /// behind an earlier save of its file, which snapshots at its turn.
    work: Option<Box<CloseWork>>,
    /// Finished: its drop leaves the save alone.
    done: bool,
}

impl SaveToDecide {
    /// The open this save closes.
    pub fn handle(&self) -> u64 {
        self.handle
    }

    /// Decides the save with the lock released and lands it under the lock.
    /// Same-file order: when an earlier-begun save of this file has not
    /// landed, waits for its landing event (never a timer), then takes its
    /// snapshot. Waits only on saves begun before it, so no two saves wait
    /// on each other. Runs the [`Recording::when_saved_then`] callbacks of
    /// its file once no save of it is pending, after the lock is released.
    /// Never call it with the actor locked.
    ///
    /// # Errors
    ///
    /// [`Error::Stopped`]; a failed decision or land, which leaves the save
    /// pending as [`TreeActor::close`]'s failure does.
    pub fn finish(mut self) -> Result<Saved, Error> {
        let recording = Arc::clone(&self.recording);
        let (saved, waiters) = match self.land() {
            Ok(landed) => landed,
            // The actor stopped: nothing lands, and every waiter of the
            // file, and of the close epoch, hears so.
            Err(e) => (Err(e), recording.stopped_settled(self.file)),
        };
        self.done = true;
        recording.run_waiters(waiters);
        saved
    }

    /// The decision and its land. `Ok` carries the save's outcome and the
    /// file's waiters, taken in the landing's hold once no save of the file
    /// is in flight; `Err` only when the actor's lock could not be taken.
    fn land(&mut self) -> Result<(Result<Saved, Error>, Vec<Then>), Error> {
        let recording = Arc::clone(&self.recording);
        let handle = self.handle;
        let work = match self.work.take() {
            Some(work) => *work,
            None => loop {
                let mut actor = recording.actor()?;
                match actor.close_resume(handle) {
                    Ok(CloseStart::Queued) => {
                        // Read under the actor's lock with the state it
                        // checked: a landing after this moves it.
                        let seen = recording.epoch();
                        drop(actor);
                        recording.wait_epoch(seen);
                    }
                    Ok(CloseStart::Decide(work)) => break work,
                    Ok(CloseStart::Done(saved)) => {
                        return Ok((Ok(saved), recording.settled(&actor, self.file)));
                    }
                    Err(e) => return Ok((Err(e), recording.settled(&actor, self.file))),
                }
            },
        };
        let decided = agentfs_failpoints::hit("tree.close_decide")
            .map_err(Error::from)
            .and_then(|()| {
                #[cfg(test)]
                if let Some(hook) = &*recording
                    .in_decide
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                {
                    hook();
                }
                work.decide()
            });
        let mut actor = recording.actor()?;
        let saved = match decided {
            Ok(decision) => actor.close_finish(decision),
            Err(e) => Err(actor.close_failed(handle, e)),
        };
        Ok((saved, recording.settled(&actor, self.file)))
    }
}

impl Drop for SaveToDecide {
    /// Unfinished, a panic's unwinding included: the save stays pending as
    /// a failed one ([`TreeActor::close_failed`], counted in
    /// `failed_saves`), saved at its tree's next step or at restart, and its
    /// file's [`Recording::when_saved_then`] callbacks run.
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let recording = Arc::clone(&self.recording);
        let waiters = match recording.actor() {
            Ok(mut actor) => {
                let _ = actor.close_failed(self.handle, Error::Stopped);
                recording.settled(&actor, self.file)
            }
            Err(_) => recording.stopped_settled(self.file),
        };
        eprintln!(
            "tree SaveFailed: tree={} open={}: dropped unfinished, it stays pending",
            self.file.0, self.handle
        );
        recording.run_waiters(waiters);
    }
}

/// A path call refused, nothing done, because a file it would delete or
/// replace has a pending save: an `unlink(2)`, a `rename(2)` onto it, a
/// whole-file replace of it, a path `truncate(2)`, a move out
/// of the tree. Made only by the core; handed to
/// [`Recording::when_saved_then`] to retry the call once the saves it
/// waits for have landed or failed (the owner, 2026-11-23: the delete
/// waits). It carries the journal's next record at the refusal: it waits
/// only for the file's saves whose close record is below it, the saves
/// begun before it, and its retry, made through a guard taken with
/// [`crate::session::TreeSession::lock_retrying`], is refused only for
/// those. A save begun later lands after the retried call, so a client
/// that keeps closing the file never keeps the call waiting.
#[must_use = "the refused call must be retried once the save lands"]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SavePending {
    tree: TreeId,
    object: u64,
    before: RecordNo,
}

impl SavePending {
    /// The refusal for `object` in `tree`, waiting for its saves begun
    /// before record `before`: the core's alone.
    pub(in crate::tree_actor) fn new(tree: TreeId, object: u64, before: RecordNo) -> Self {
        Self {
            tree,
            object,
            before,
        }
    }

    /// The journal's next record when the call was first refused: the
    /// file's saves whose close record is below it are the ones it waits
    /// for.
    pub fn before(&self) -> RecordNo {
        self.before
    }

    /// The tree whose file has the pending save.
    pub fn tree(&self) -> TreeId {
        self.tree
    }

    /// The file's object.
    pub fn object(&self) -> u64 {
        self.object
    }
}

/// What a path call that may delete or replace a file did: ran, or was
/// refused for that file's pending save.
#[must_use = "a refused call must be retried once the save lands"]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathStep<T> {
    /// The call ran: recorded before this returned.
    Done(T),
    /// Nothing was done: retry the call through
    /// [`Recording::when_saved_then`].
    WaitFor(SavePending),
}

/// What [`Recording::progress`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    /// A take landed: ask again.
    Landed,
    /// Every queued entry waits (held, refused, or not built yet).
    Waiting,
    /// No take landed and at least one failed: its entry stays queued, and
    /// a stop's drain does not wait for its tree (docs/trees.md, "Volume
    /// lifecycle").
    Failed,
    /// No tree has a queued entry.
    Empty,
}

/// One tree volume, served: the actor, its journal's durability, and
/// History with the builder behind it. Shared as `Arc<Recording>`. Dropping
/// the last one makes every record durable and builds every step appended,
/// so a clean shutdown leaves history built through its last record.
pub struct Recording {
    actor: Mutex<TreeActor>,
    /// The actor's journal's group commit, reached without its lock.
    durability: Arc<Durability>,
    /// The one owner of the Git store, reached without the actor's lock.
    history: History,
    /// The operator's rules, read once at open, reached without the actor's lock.
    rules: Arc<agentfs_rules::RuleSet>,
    /// The state area's lease, reached without the actor's lock: its
    /// children are ended through it ([`Recording::end_git_children`]).
    lease: Arc<agentfs_os::inherited_lock::InheritedLock>,
    /// How the stop went, told once it has ended ([`Recording::stop_report`]).
    stop_report: StopReport,
    /// The actor's failed takes, reached without its lock.
    take_failures: takes::TakeFailures,
    /// Whether the end of a hold that found the actor stopped has woken
    /// the workers ([`Recording::tell_stopped`]).
    stop_told: AtomicBool,
    /// Held across each take ([`Recording::take_next`]): takes run one at
    /// a time per volume, whoever calls them (the service's take worker, a
    /// test's gate, or a library caller beside them).
    taking: Mutex<()>,
    /// The gate thread, joined at drop: it holds the store (and the state
    /// area's lease) until the builder has stopped.
    gate: Option<std::thread::JoinHandle<()>>,
    /// Tests: runs where a close's decision runs, with the lock released.
    #[cfg(test)]
    in_decide: Mutex<Option<Box<dyn Fn() + Send>>>,
    /// Tests: runs as a close or a settle begins to wait on the close
    /// epoch, with the epoch's lock held, so no bump is missed.
    #[cfg(test)]
    in_wait: Mutex<Option<Box<dyn Fn() + Send>>>,
    /// Tests: runs inside every [`ActorGuard::unlocked`], lock released.
    #[cfg(test)]
    in_unlocked: Mutex<Option<Box<dyn Fn() + Send>>>,
    /// Tests: runs as a settle begins to wait: `None` for the member calls
    /// queued before it, with the queues locked (a job's end from here on
    /// answers that wait); `Some(through)` for the builder, after it has
    /// asked for its records through `through` (a built or failed event
    /// from here on answers that wait).
    #[cfg(any(test, feature = "test-util"))]
    in_settle_wait: Mutex<Option<SettleHook>>,
    /// Tests: runs as a take, decided, begins to land, before its groups
    /// are read, their gates and the actor's lock, neither held.
    #[cfg(any(test, feature = "test-util"))]
    in_take_decided: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Each file's [`Recording::when_saved_then`] callbacks, each with the
    /// record its refusal waits below, run once no save of the file begun
    /// before that record is in flight. Locked only under the actor's lock.
    waiters: Mutex<BTreeMap<(TreeId, u64), Vec<Refused>>>,
    /// The close epoch: bumped at every landing or failure of a pending
    /// save; read under the actor's lock with the state a waiter checks.
    epoch: Mutex<u64>,
    epoch_moved: Condvar,
    /// Each group's gate, outside the actor's lock.
    groups: Groups,
    /// Tests: runs after each batch of a point's copy is appended, with the
    /// actor's lock released and the group's gate held.
    #[cfg(test)]
    in_copy: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl Drop for Recording {
    fn drop(&mut self) {
        // Every group's worker first: what is queued runs, so the stop's
        // point follows every member call.
        self.groups.close(None);
        // A failure is logged where the fsync failed, and the stop's report
        // says it; the next open recovers.
        let _ = self.durability.make_all_durable();
        // Build every record appended, then stop the builder and the gate
        // thread, so the lease is free once the drop returns. A drop on the
        // gate thread itself (its last reply held the last handle) leaves it
        // to end on its own.
        let stopped = self
            .actor
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .shut_down();
        if let Some(gate) = self.gate.take()
            && gate.thread().id() != std::thread::current().id()
        {
            let _ = gate.join();
        }
        self.stop_report.tell(stopped);
    }
}

/// How a volume's stop went, for whoever outlives its [`Recording`]: a drop
/// answers nobody.
#[derive(Debug, Clone, Default)]
pub struct StopReport(Arc<OnceLock<Result<(), StopFailed>>>);

/// The stop's last writes may not be on disk, though every write an fsync
/// confirmed is. What the page cache shows of them says nothing about the
/// disk: they are to be read again from it, on a new mount.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the stop did not write everything: {0}")]
pub struct StopFailed(pub(in crate::tree_actor) String);

impl StopReport {
    fn tell(&self, stopped: Result<(), StopFailed>) {
        let _ = self.0.set(stopped);
    }

    /// The stop's outcome.
    ///
    /// # Errors
    ///
    /// Recording had failed before the stop or failed in it, or the volume
    /// has not stopped: something still holds its [`Recording`].
    pub fn outcome(&self) -> Result<(), StopFailed> {
        self.0
            .get()
            .cloned()
            .unwrap_or_else(|| Err(StopFailed("the volume is still open".into())))
    }
}

impl Lands for &Recording {
    fn with<R>(&mut self, f: impl FnOnce(&mut TreeActor) -> Result<R, Error>) -> Result<R, Error> {
        let mut actor = self.actor()?;
        f(&mut actor)
    }

    fn decided(&mut self) {
        // Called with the hook's lock released: takes on other threads
        // reach their own hook meanwhile.
        #[cfg(any(test, feature = "test-util"))]
        {
            let hook = self
                .in_take_decided
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            if let Some(hook) = hook {
                hook();
            }
        }
    }

    fn with_groups<R>(
        &mut self,
        tree: TreeId,
        groups: &std::collections::BTreeSet<GroupKey>,
        f: impl FnOnce(&mut TreeActor) -> Result<R, Error>,
    ) -> Result<R, Error> {
        let mut gates = Vec::with_capacity(groups.len());
        for group in groups {
            self.groups.wait_idle(tree, group);
            gates.push(self.groups.hold(tree, group));
        }
        let mut actor = self.actor()?;
        f(&mut actor)
    }

    fn failures(&self) -> &takes::TakeFailures {
        &self.take_failures
    }
}

impl Recording {
    /// Serves `actor`, with the volume's gate thread: one thread answers
    /// every gated call that waits ([`Recording::admit_then`]) and ends once
    /// the builder has stopped.
    fn serve(actor: TreeActor) -> Result<Arc<Self>, Error> {
        let durability = Arc::clone(actor.durability());
        let history = actor.history().clone();
        let rules = Arc::clone(actor.rules());
        let lease = Arc::clone(actor.lease());
        let take_failures = actor.take_failures();
        let failed = history.downgrade();
        durability.on_failure(move || {
            if let Some(history) = failed.upgrade() {
                history.wake_waiters();
            }
        });
        let gate = history.clone();
        let owner = agentfs_failpoints::owner();
        let gate = std::thread::Builder::new()
            .name("tree-gate".into())
            .spawn(move || {
                agentfs_failpoints::adopt(owner);
                gate.serve_gate();
            })?;
        Ok(Arc::new(Self {
            actor: Mutex::new(actor),
            durability,
            history,
            rules,
            lease,
            stop_report: StopReport::default(),
            take_failures,
            stop_told: AtomicBool::new(false),
            taking: Mutex::new(()),
            gate: Some(gate),
            #[cfg(test)]
            in_decide: Mutex::new(None),
            #[cfg(test)]
            in_wait: Mutex::new(None),
            #[cfg(test)]
            in_unlocked: Mutex::new(None),
            #[cfg(any(test, feature = "test-util"))]
            in_settle_wait: Mutex::new(None),
            #[cfg(any(test, feature = "test-util"))]
            in_take_decided: Mutex::new(None),
            waiters: Mutex::default(),
            epoch: Mutex::new(0),
            epoch_moved: Condvar::new(),
            groups: Groups::default(),
            #[cfg(test)]
            in_copy: Mutex::new(None),
        }))
    }

    /// Creates a volume as [`TreeActor::create`] does, then serves it.
    ///
    /// # Errors
    ///
    /// As [`TreeActor::create`].
    #[cfg(any(test, feature = "test-util"))]
    pub fn create(
        root: &Path,
        identity: &VolumeIdentity,
        root_owner: Option<FileOwner>,
        service: &PodContext,
    ) -> Result<Arc<Self>, Error> {
        Self::create_with(root, identity, root_owner, service, Upkeep::default())
    }

    /// [`Recording::create`] with the volume's `upkeep`
    /// ([`TreeActor::create_with`]).
    ///
    /// # Errors
    ///
    /// As [`TreeActor::create`].
    #[cfg_attr(feature = "test-util", visibility::make(pub))]
    pub(crate) fn create_with(
        root: &Path,
        identity: &VolumeIdentity,
        root_owner: Option<FileOwner>,
        service: &PodContext,
        upkeep: Upkeep,
    ) -> Result<Arc<Self>, Error> {
        Self::serve(TreeActor::create_with(
            root, identity, root_owner, service, upkeep,
        )?)
    }

    /// Writes a volume's state area laid out at a home's line, as
    /// `TreeActor::lay_out` does: nothing is served; open it after. Answers
    /// the forks left on the home.
    ///
    /// # Errors
    ///
    /// As `TreeActor::lay_out`.
    pub(crate) fn lay_out(
        root: &Path,
        identity: &VolumeIdentity,
        line: &agentfs_contracts::replication::LineSnapshot,
        objects: &Path,
        rules: crate::operator_settings::RuleFiles<'_>,
    ) -> Result<Vec<TreeId>, Error> {
        TreeActor::lay_out(root, identity, line, objects, rules)
    }

    /// Recovers a volume as [`TreeActor::open`] does, then serves it.
    ///
    /// # Errors
    ///
    /// As [`TreeActor::open`].
    #[cfg(any(test, feature = "test-util"))]
    pub fn open(root: &Path, service: &PodContext) -> Result<Arc<Self>, Error> {
        Self::open_with(root, service, Upkeep::default())
    }

    /// [`Recording::open`] with the volume's `upkeep`
    /// ([`TreeActor::open_with`]).
    ///
    /// # Errors
    ///
    /// As [`TreeActor::open`].
    #[cfg_attr(feature = "test-util", visibility::make(pub))]
    pub(crate) fn open_with(
        root: &Path,
        service: &PodContext,
        upkeep: Upkeep,
    ) -> Result<Arc<Self>, Error> {
        Self::serve(TreeActor::open_with(root, service, upkeep)?)
    }

    /// Ends every git child of the volume (the builder's packer and its
    /// alignment's `git diff`, a read's git, the repack's) at once, as a
    /// crash ends them (SIGKILL), and returns once each has exited. Every
    /// process the engine starts holds the volume's lease and starts no
    /// process of its own (`agentfs_os::inherited_lock::InheritedLock`), so
    /// when it returns none holds the lease, and none starts after it. For
    /// a process that ends without a drain (`agentfs host` stopped with
    /// views open): its exit then frees the lease, unless a process it
    /// started outside the engine is between its fork and its exec.
    ///
    /// After it, a call that needs git answers `Error::TreeGit(Io)` with
    /// `ENOTCONN`, the errno a view answers once its server has ended; a
    /// git that it killed reads the same. A batch or a repack run that it
    /// ends is a stop, not a failure: neither logs an alarm, and the repack
    /// drops no index. Dropping the Recording after it makes the journal
    /// durable, stops the builder and unlocks the lease.
    /// What the journal holds and history lacks is built at the next open,
    /// as after a crash (docs/trees.md, "Recording and durability").
    ///
    /// # Errors
    ///
    /// A signal or a wait the kernel refused
    /// (`agentfs_os::inherited_lock::InheritedLock::end_children`).
    pub fn end_git_children(&self) -> std::io::Result<()> {
        self.lease.end_children()
    }

    /// Stops the volume as a kill would, for a test of the restart: from
    /// here every call answers [`Error::Stopped`], and the drop that follows
    /// makes no stop's point and leaves no clean stop's mark, so the next
    /// open recovers every group (docs/trees.md, "Members and points"). What
    /// is appended stays, as a kill leaves it in the page cache.
    #[cfg(any(test, feature = "test-util"))]
    pub fn kill(&self) {
        if let Ok(mut actor) = self.actor.lock() {
            actor.kill();
        }
    }

    /// The operator's rules, read when the volume opened: where each new
    /// name of a tree lives (docs/trees.md, "Rules and the untracked area").
    pub fn rules(&self) -> &Arc<agentfs_rules::RuleSet> {
        &self.rules
    }

    /// `tree`'s untracked area, made if it has none.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] for no such tree; [`Error::Io`].
    pub fn untracked_area(&self, tree: TreeId) -> Result<super::UntrackedArea, Error> {
        self.actor()?.untracked_area(tree)
    }

    /// The actor, locked, for work that decides, appends and applies. The
    /// actor has no journal fsync and no wait on its call path, so nothing
    /// done through this guard waits on a disk flush or the builder.
    ///
    /// # Errors
    ///
    /// [`Error::Stopped`] when the actor stopped or its lock is poisoned.
    pub fn actor(&self) -> Result<ActorGuard<'_>, Error> {
        let waiting = std::time::Instant::now();
        let actor = self.actor.lock().map_err(|_| Error::Stopped)?;
        stages::waited(waiting);
        let guard = ActorGuard::hold(self, actor);
        if guard.is_stopped() {
            return Err(Error::Stopped);
        }
        Ok(guard)
    }

    /// The actor, locked, with the gate of every group `tree` holds (its
    /// shape's members' and those adopted and not yet pointed), each taken
    /// in [`GroupKey`] order before the lock: what a fork of `tree` holds
    /// while its point is copied, so the point is its groups at one instant.
    /// Under the lock the set is checked again; a group adopted meanwhile
    /// sends it round again, after the adoption's record.
    ///
    /// # Errors
    ///
    /// As [`Recording::actor`].
    pub(crate) fn actor_holding_groups(
        &self,
        tree: TreeId,
    ) -> Result<(Vec<GroupHeld<'_>>, ActorGuard<'_>), Error> {
        loop {
            let keys = self.actor()?.groups_of(tree);
            let gates: Vec<GroupHeld<'_>> =
                keys.iter().map(|key| self.groups.hold(tree, key)).collect();
            let actor = self.actor()?;
            if actor.groups_of(tree) == keys {
                return Ok((gates, actor));
            }
        }
    }

    /// RELEASE on the caller's thread, for the CLI, tests and recovery:
    /// [`Recording::start_close_with`], then [`SaveToDecide::finish`]. Other
    /// calls of the volume run while the save is decided. The save is
    /// recorded before this returns, or the close stays pending as any
    /// failed close does.
    ///
    /// # Errors
    ///
    /// `check`'s error, with nothing done; as [`TreeActor::close`].
    pub fn close_with(
        self: &Arc<Self>,
        handle: u64,
        check: impl FnOnce(&TreeActor) -> Result<(), Error>,
    ) -> Result<Saved, Error> {
        match self.start_close_with(handle, check)? {
            Closing::Saved(saved) => Ok(saved),
            Closing::Decide(save) => save.finish(),
        }
    }

    /// RELEASE's first half: `check` and [`TreeActor::release`] under one
    /// hold, O(1) plus the file's page writes; no decision runs here. Never
    /// saved ahead of an earlier-begun save of the same file in flight: such
    /// a close is a [`Closing::Decide`] that snapshots at its turn.
    /// [`Recording::close_with`] is this and [`SaveToDecide::finish`] on the
    /// caller's thread.
    ///
    /// # Errors
    ///
    /// `check`'s error, with nothing done; as [`TreeActor::close`] for a
    /// save made under this hold.
    pub fn start_close_with(
        self: &Arc<Self>,
        handle: u64,
        check: impl FnOnce(&TreeActor) -> Result<(), Error>,
    ) -> Result<Closing, Error> {
        let mut actor = self.actor()?;
        check(&actor)?;
        let file = (actor.open_by(handle)?.0, actor.open_object(handle)?);
        let work = match TreeActor::release(&mut actor, handle)? {
            Answered::Closing(CloseStart::Done(saved)) => return Ok(Closing::Saved(saved)),
            Answered::Closing(CloseStart::Decide(work)) => Some(Box::new(work)),
            Answered::Closing(CloseStart::Queued) => None,
            // No save was due at this release: nothing of the file changes.
            Answered::Nothing => return Ok(Closing::Saved(Saved::Unchanged)),
            // A tracked file's release begins no point.
            Answered::Point(_) => return Err(Error::Invalid),
        };
        Ok(Closing::Decide(SaveToDecide {
            recording: Arc::clone(self),
            handle,
            file,
            work,
            done: false,
        }))
    }

    /// Runs `then` once no save of `pending`'s file begun before the
    /// refusal is in flight: at once on this thread when they have already
    /// landed or failed, else on the thread that lands or fails the last of
    /// them (a view's save worker, or a [`Recording::close_with`] caller),
    /// with the actor unlocked. A save of the file begun after the refusal
    /// does not hold it. The check and the registration are under the
    /// actor's lock, so no landing is missed. `then` gets [`Error::Stopped`]
    /// when the actor stops first; it retries the refused call through
    /// [`crate::session::TreeSession::lock_retrying`], which refuses it
    /// again only for a save begun before the first refusal.
    pub fn when_saved_then(&self, pending: SavePending, then: Then) {
        let file = (pending.tree, pending.object);
        let actor = match self.actor() {
            Ok(actor) => actor,
            Err(e) => return then(Err(e)),
        };
        if actor.save_in_flight(file.0, file.1, Some(pending.before)) {
            self.waiters
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(file)
                .or_default()
                .push((pending.before, then));
            return;
        }
        drop(actor);
        then(Ok(()));
    }

    /// In a landing's or failure's hold of `actor`: the close epoch bumped,
    /// and each of `file`'s waiters taken once no save of the file begun
    /// before its refusal is in flight.
    fn settled(&self, actor: &TreeActor, file: (TreeId, u64)) -> Vec<Then> {
        let mut waiters = self.waiters.lock().unwrap_or_else(PoisonError::into_inner);
        let mut due = Vec::new();
        if let Some(all) = waiters.remove(&file) {
            let (held, ready): (Vec<_>, Vec<_>) = all
                .into_iter()
                .partition(|(before, _)| actor.save_in_flight(file.0, file.1, Some(*before)));
            due = ready.into_iter().map(|(_, then)| then).collect();
            if !held.is_empty() {
                waiters.insert(file, held);
            }
        }
        drop(waiters);
        self.bump_epoch();
        due
    }

    /// A save ended with the actor stopped or its lock poisoned: `file`'s
    /// waiters taken, and the close epoch bumped, so a close queued behind
    /// it and [`Recording::settle`] wake and hear [`Error::Stopped`] rather
    /// than wait for a landing that never comes.
    fn stopped_settled(&self, file: (TreeId, u64)) -> Vec<Then> {
        let waiters = self.take_waiters(file);
        self.bump_epoch();
        waiters
    }

    /// `file`'s waiters, taken.
    fn take_waiters(&self, file: (TreeId, u64)) -> Vec<Then> {
        self.waiters
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&file)
            .unwrap_or_default()
            .into_iter()
            .map(|(_, then)| then)
            .collect()
    }

    /// Runs `waiters` with the actor unlocked: each retries its refused
    /// call, or hears [`Error::Stopped`] once the actor has stopped.
    fn run_waiters(&self, waiters: Vec<Then>) {
        if waiters.is_empty() {
            return;
        }
        let stopped = self.is_stopped();
        for then in waiters {
            then(if stopped { Err(Error::Stopped) } else { Ok(()) });
        }
    }

    /// The close epoch now.
    fn epoch(&self) -> u64 {
        *self.epoch.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Bumps the close epoch and wakes its waiters.
    fn bump_epoch(&self) {
        let mut epoch = self.epoch.lock().unwrap_or_else(PoisonError::into_inner);
        *epoch = epoch.wrapping_add(1);
        self.epoch_moved.notify_all();
    }

    /// Blocks until the close epoch moves past `seen`: an event, never a
    /// timer.
    fn wait_epoch(&self, seen: u64) {
        let epoch = self.epoch.lock().unwrap_or_else(PoisonError::into_inner);
        #[cfg(test)]
        if *epoch == seen
            && let Some(hook) = &*self.in_wait.lock().unwrap_or_else(PoisonError::into_inner)
        {
            hook();
        }
        drop(
            self.epoch_moved
                .wait_while(epoch, |now| *now == seen)
                .unwrap_or_else(PoisonError::into_inner),
        );
    }

    /// Tests: `hook` runs in every close's decision, with the lock released.
    #[cfg(test)]
    pub(in crate::tree_actor) fn hold_decide_with(&self, hook: impl Fn() + Send + 'static) {
        *self
            .in_decide
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Box::new(hook));
    }

    /// Tests: `hook` runs as a settle begins to wait, with what it waits
    /// for (`Recording::in_settle_wait`).
    #[cfg_attr(feature = "test-util", visibility::make(pub))]
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn on_settle_wait_with(&self, hook: impl Fn(Option<RecordNo>) + Send + 'static) {
        *self
            .in_settle_wait
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(hook));
    }

    /// Tests: `hook` runs as each decided take begins to land, before its
    /// groups are read, their gates and the actor's lock, neither held.
    #[cfg_attr(feature = "test-util", visibility::make(pub))]
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn on_take_decided_with(&self, hook: impl Fn() + Send + Sync + 'static) {
        *self
            .in_take_decided
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(hook));
    }

    /// Tests: the settle hook, if set, told what the settle waits for.
    #[cfg(any(test, feature = "test-util"))]
    fn settle_waits(&self, through: Option<RecordNo>) {
        if let Some(hook) = &*self
            .in_settle_wait
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        {
            hook(through);
        }
    }

    /// Tests: `hook` runs whenever a close or a settle begins to wait on
    /// the close epoch.
    #[cfg(test)]
    pub(in crate::tree_actor) fn on_wait_with(&self, hook: impl Fn() + Send + 'static) {
        *self
            .in_wait
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Box::new(hook));
    }

    /// Tests: `hook` runs inside every [`ActorGuard::unlocked`], with the
    /// actor's lock released, before its work.
    #[cfg(test)]
    pub(crate) fn on_unlocked_with(&self, hook: impl Fn() + Send + 'static) {
        *self
            .in_unlocked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Box::new(hook));
    }

    /// The last record an fsync of `open` must cover, read under the lock
    /// ([`TreeActor::durable_through`]).
    fn durable_through(&self, open: u64) -> Result<Recorded, Error> {
        self.actor()?.durable_through(open)
    }

    /// FSYNC, `msync(MS_SYNC)` and each write of an `O_SYNC` or `O_DSYNC`
    /// open: every record so far made durable, the file's metadata steps
    /// included. A FLUSH does not wait ([`Recording::flush`]). Locks the actor only to read the last record; the
    /// fsync runs outside the lock.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] for no such open, and a failed fsync (the actor stops).
    pub fn durable(&self, open: u64) -> Result<(), Error> {
        let through = self.durable_through(open)?;
        self.durability.make_durable(through)?;
        Ok(())
    }

    /// [`Recording::durable`] without blocking the caller (a view's one FUSE
    /// thread): `then` runs once the records are durable or the fsync failed.
    /// Every call one fsync covers is answered by that fsync (group commit).
    pub fn durable_then(&self, open: u64, then: Then) {
        match self.durable_through(open) {
            Ok(through) => self.durability.then(through, then),
            Err(e) => then(Err(e)),
        }
    }

    /// FLUSH (close(2)) of write-open `open`: its records were appended at
    /// each call, so it answers at once, never waiting for an fsync and never
    /// returning a journal fsync's error. A power cut then loses a suffix of
    /// the journal: every record since the last fsync, FSYNCDIR or `O_SYNC`
    /// write that returned, or since the builder's last batch
    /// (docs/trees.md, "Recording and durability"). Takes neither the
    /// actor's lock nor Durability's fsync, so it does not look `open` up: a
    /// view answers a FLUSH of a handle it does not hold itself.
    ///
    /// # Errors
    ///
    /// [`Error::Stopped`] once a journal fsync has failed: sticky, as for
    /// every later call (`Durability::has_failed`).
    pub fn flush(&self, open: u64) -> Result<(), Error> {
        let _ = open;
        if self.durability.has_failed() {
            return Err(Error::Stopped);
        }
        Ok(())
    }

    /// [`Recording::durable_all`] without blocking the caller.
    pub fn durable_all_then(&self, then: Then) {
        self.durability.then(self.durability.last(), then);
    }

    /// FSYNCDIR and a read-only descriptor's fsync: every record appended so far.
    ///
    /// # Errors
    ///
    /// A failed fsync (the actor stops).
    pub fn durable_all(&self) -> Result<(), Error> {
        self.durability.make_all_durable()?;
        Ok(())
    }

    /// The lag gate, before a call that starts new work in `tree` (a create,
    /// a write-open, `O_TMPFILE`, a link, `mkdir(2)`, `rmdir(2)`,
    /// `rename(2)`, `unlink`, `chmod(2)`, a path `truncate(2)`): returns at once while the tree's lag is under the
    /// limit or the builder has failed, else on the built event that brings
    /// it under. Never called with the actor locked; never before a write
    /// call or a RELEASE.
    ///
    /// # Errors
    ///
    /// [`Error::Stopped`] at shutdown.
    pub fn admit(&self, tree: TreeId) -> Result<(), Error> {
        Ok(self.history.admit(tree)?)
    }

    /// [`Recording::admit`] without blocking the caller: `then` runs at once on
    /// this thread when admitted, else on the volume's one gate thread at the
    /// built or failed event that admits it. The call it wraps is concurrent
    /// with every later request, as an unreturned syscall is.
    pub fn admit_then(&self, tree: TreeId, then: Then) {
        self.history.admit_then(tree, then);
    }

    /// The lag gate's overlay limit (`agentfs.overlayLimit`, read by the
    /// launcher from the operator settings): over it, a tree's new work waits
    /// for the builder as it does over the lag limit.
    pub fn set_overlay_limit(&self, bytes: u64) {
        self.history.set_overlay_limit(bytes);
    }

    /// The largest file this volume records from now on, in bytes (none:
    /// any size). A call that could leave a recorded file larger, whatever
    /// order its opens close in, answers `EFBIG`, and so does a move of a
    /// larger untracked file in; a patch that writes one is not planned
    /// (`PlanRefusal::TooLarge`). A database group's members, kept in
    /// pieces, are never judged.
    ///
    /// # Errors
    ///
    /// [`Error::Stopped`].
    pub fn set_largest_file(&self, bytes: Option<u64>) -> Result<(), Error> {
        self.actor()?.largest_file = bytes;
        Ok(())
    }

    /// History, the one owner of the Git store.
    pub fn history(&self) -> &History {
        &self.history
    }

    /// At most one take: the root first, then the forks by number. Each is
    /// decided on history built through every record appended before it,
    /// with the actor unlocked, and landed under the lock (docs/trees.md,
    /// "Takes"). A failed take, counted and written as `tree TakeFailed`
    /// where it is judged ([`TreeActor::take_failures`]), stays queued for the
    /// next event, and the next tree is tried; with none landed, `Failed`.
    ///
    /// # Errors
    ///
    /// [`Error::Stopped`] when the actor stopped.
    pub fn progress(&self) -> Result<Progress, Error> {
        let trees: Vec<TreeId> = {
            let mut actor = self.actor()?;
            actor.on_built();
            actor.queued()
        };
        if trees.is_empty() {
            return Ok(Progress::Empty);
        }
        let mut failed = false;
        for tree in trees {
            match self.take_next(tree) {
                Ok(Took::Taken) => return Ok(Progress::Landed),
                Ok(Took::Waiting | Took::Empty) => {}
                Err(Error::Unruled { .. }) => {}
                Err(_) if !self.is_stopped() => failed = true,
                Err(e) => return Err(e),
            }
        }
        Ok(if failed {
            Progress::Failed
        } else {
            Progress::Waiting
        })
    }

    /// Wakes every [`Recording::wait_for_work`] caller, once, at the first
    /// hold of the actor that ends with it stopped: a worker's next call
    /// then answers [`Error::Stopped`]. A failed journal fsync, which holds
    /// no actor, wakes them itself.
    fn tell_stopped(&self) {
        if !self.stop_told.swap(true, Ordering::AcqRel) {
            self.wake_workers();
        }
    }

    /// What will say how the stop went, once the last holder of this has let
    /// go of it.
    pub fn stop_report(&self) -> StopReport {
        self.stop_report.clone()
    }

    /// Whether the actor has stopped (or its lock is poisoned).
    fn is_stopped(&self) -> bool {
        self.actor.lock().map_or(true, |actor| actor.is_stopped())
    }

    /// One take in `tree`, as [`Recording::progress`] takes one: the
    /// conformance replay's `take_next`. Takes run one at a time per
    /// volume: a take begun while another runs waits for it, whichever
    /// thread called each (the service's take worker, or a test).
    ///
    /// # Errors
    ///
    /// [`Error::Stopped`] when the actor stopped; a failed decision or land.
    pub fn take_next(&self, tree: TreeId) -> Result<Took, Error> {
        let _one = self.taking.lock().unwrap_or_else(PoisonError::into_inner);
        let mut this = self;
        takes::take_one(&mut this, &self.history, tree)
    }

    /// A test's takes, when `AGENTFS_TAKE_GATE` names a gate
    /// (`agentfs_failpoints::TakeGate`), in place of a take worker's until
    /// the gate ends: one [`Recording::take_next`] at each line, the actor
    /// locked only for that take, or a [`Recording::settle`] at a `settle`
    /// line. After each take, `changed` gets the objects it changed (none
    /// is not called). Returns at once with no gate. What a take worker runs
    /// first in a failpoints build (git-model §18's replay).
    ///
    /// # Errors
    ///
    /// The gate's fifos failed, or the actor stopped.
    #[cfg(feature = "failpoints")]
    pub fn run_take_gate(&self, changed: impl Fn(&[(TreeId, u64)])) -> std::io::Result<()> {
        let Some(mut gate) = agentfs_failpoints::take_gate() else {
            return Ok(());
        };
        while let Some(tree) = gate.next_tree()? {
            if tree == "settle" {
                let answer = match self.settle() {
                    Ok(_) => "settled".to_owned(),
                    Err(e) => format!("error {e}"),
                };
                gate.answer(&answer)?;
                continue;
            }
            let took = tree
                .parse::<TreeId>()
                .map_err(|e| e.to_string())
                .and_then(|tree| self.take_next(tree).map_err(|e| e.to_string()));
            let objects = self.drain_changed().map_err(std::io::Error::other)?;
            if !objects.is_empty() {
                changed(&objects);
            }
            let answer = match took {
                Ok(Took::Taken) => "taken".to_owned(),
                Ok(Took::Waiting) => "waiting".to_owned(),
                Ok(Took::Empty) => "empty".to_owned(),
                Err(e) => format!("error {e}"),
            };
            gate.answer(&answer)?;
        }
        Ok(())
    }

    /// Objects takes changed since the last ask: the pages a view drops.
    ///
    /// # Errors
    ///
    /// [`Error::Stopped`] when the actor stopped.
    pub fn drain_changed(&self) -> Result<Vec<(TreeId, u64)>, Error> {
        Ok(self.actor()?.drain_changed())
    }

    /// Wakes every [`Recording::wait_for_work`] caller, as an event would:
    /// what a view's shutdown calls before it joins its worker.
    pub fn wake_workers(&self) {
        self.history.wake_waiters();
    }

    /// Blocks until something a take may wait for has happened since `seen`
    /// (a built or failed event), or the actor has stopped: returns the new epoch. Event-driven; no
    /// timer.
    pub fn wait_for_work(&self, seen: u64) -> u64 {
        self.history.wait_epoch(seen)
    }

    /// [`Recording::wait_for_work`], returning by `at_most` at the latest: what
    /// a metrics export waits on, so each built or failed event is written
    /// at once and the gauges between events still move.
    pub fn wait_for_event_or(&self, seen: u64, at_most: std::time::Duration) -> u64 {
        self.history.wait_epoch_for(seen, at_most)
    }

    /// Waits until every member call queued before it on a group's worker
    /// has run (a RELEASE's `closed` among them, which may make the
    /// group's point), then until no save begun before it is in flight
    /// (being decided or queued; a failed one waits for a step): those
    /// whose close record is below the journal's next record at its first
    /// hold. A close begun after it, of any file, does not hold it. Then
    /// waits until every record appended by then is built: what a test,
    /// the CLI or a replay calls before it reads history. Never called
    /// from a save worker or a group's worker, or with a [`SaveToDecide`]
    /// or a group's gate held: it would wait for itself.
    ///
    /// # Errors
    ///
    /// [`Error::Stopped`] once the actor has stopped, at whichever wait the
    /// stop finds it: the stop is the one answer, whatever the builder
    /// said of it. Else as [`History::wait_built`], as an [`Error`].
    pub fn settle(&self) -> Result<RecordNo, Error> {
        let queued = self.groups.queued();
        drop(self.actor()?);
        self.groups.wait_run(queued, || {
            #[cfg(any(test, feature = "test-util"))]
            self.settle_waits(None);
        });
        let mut before = None;
        let through = loop {
            let actor = self.actor()?;
            // Read under the lock: every close begun so far has its record.
            let before = *before.get_or_insert_with(|| self.durability.appended().next());
            if !actor.saves_in_flight(before) {
                break self.durability.appended();
            }
            // Read under the actor's lock with the state it checked.
            let seen = self.epoch();
            drop(actor);
            self.wait_epoch(seen);
        };
        #[cfg(any(test, feature = "test-util"))]
        self.settle_waits(Some(through));
        match self.history.wait_built(through) {
            Ok(built) => Ok(built),
            // A stop fails the builder too (a failed fsync): the stop
            // answers, as every other waiter of the volume hears it.
            Err(_) if self.is_stopped() => Err(Error::Stopped),
            Err(e) => Err(e.into()),
        }
    }
}

/// Whether group `main`'s `-journal` in `area` is hot as SQLite reads it at
/// an open with none open (`hasHotJournal`'s byte test): not empty, and its
/// first byte not zero. A group with no `-journal` has none.
///
/// # Errors
///
/// The area's open or read of the journal.
fn journal_hot(
    area: &super::UntrackedArea,
    kind: agentfs_contracts::forms::GroupKind,
    main: &str,
) -> Result<bool, Error> {
    use std::os::unix::fs::FileExt;
    let journal = format!("{main}-journal");
    if kind.role(main, &journal) != Some(agentfs_contracts::forms::Role::Journal) {
        return Ok(false);
    }
    let file = match area.open_file(&journal) {
        Ok(fd) => std::fs::File::from(fd),
        Err(e) if agentfs_os::confined::is_gone(&e) => return Ok(false),
        Err(e) => return Err(Error::Io(e)),
    };
    let mut first = [0_u8; 1];
    let read = file.read_at(&mut first, 0)?;
    Ok(read == 1 && first[0] != 0)
}

/// An area call's failure as the call's error: the errno a view answers.
fn area_error(e: std::io::Error) -> Error {
    match e.raw_os_error() {
        Some(libc::ENOENT) => Error::NotFound,
        Some(libc::EEXIST) => Error::Exists,
        Some(libc::EISDIR) => Error::IsADirectory,
        Some(libc::ENOTDIR) => Error::NotADirectory,
        Some(libc::ENOTEMPTY) => Error::NotEmpty,
        _ => Error::Io(e),
    }
}

/// A member call's work through the recording: its group's gate, its lag,
/// its worker, and a point's copy off the actor's lock (docs/trees.md,
/// "Members and points").
impl Recording {
    /// The groups a call at `at` holds, in [`GroupKey`] order, each adopted
    /// or adopted by this call, in one short hold of the actor.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a name of no group, a group not adoptable, or
    /// a rename's `from` that is no adopted group's; [`Error::Stopped`].
    fn member_groups(&self, tree: TreeId, at: MemberAt<'_>) -> Result<Vec<GroupKey>, Error> {
        let actor = self.actor()?;
        let key = |path: &str, from: bool| -> Result<GroupKey, Error> {
            match actor.adoption(tree, path)? {
                Adoption::Adopted(_) => {}
                Adoption::Adopts(_) if !from => {}
                Adoption::Adopts(_) | Adoption::Taken => return Err(Error::Invalid),
            }
            Ok(actor.member_of(tree, path)?.0)
        };
        let mut groups = match at {
            MemberAt::Name(path) => vec![key(path, false)?],
            MemberAt::Rename { from, to } => vec![key(from, true)?, key(to, false)?],
        };
        groups.sort();
        groups.dedup();
        Ok(groups)
    }

    /// The group whose worker runs a call at `at`: the first in
    /// [`GroupKey`] order of a rename of two groups.
    ///
    /// # Errors
    ///
    /// As [`Recording::hold_member`].
    pub(crate) fn member_worker(&self, tree: TreeId, at: MemberAt<'_>) -> Result<GroupKey, Error> {
        self.member_groups(tree, at)?
            .into_iter()
            .next()
            .ok_or(Error::Invalid)
    }

    /// Queues `job` on `group`'s worker in `tree` ([`Groups::submit`]).
    ///
    /// # Errors
    ///
    /// [`Error::Stopped`] once the tree's groups are closed (the volume's
    /// stop, or the fork's drop): `job` dropped unrun.
    pub(crate) fn submit_member(
        &self,
        tree: TreeId,
        group: &GroupKey,
        job: GroupJob,
    ) -> Result<(), Error> {
        self.groups
            .submit(tree, group, job)
            .map_err(|_| Error::Stopped)
    }

    /// Holds the gates of a call at `at` in `tree`, in [`GroupKey`] order,
    /// then waits for each group's own lag (`History::admit_group`). Never
    /// with the actor locked: the gates come first (lock order).
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a name of no group or a group not adoptable;
    /// [`Error::Stopped`].
    pub(crate) fn hold_member(
        &self,
        tree: TreeId,
        at: MemberAt<'_>,
    ) -> Result<Vec<GroupHeld<'_>>, Error> {
        let groups = self.member_groups(tree, at)?;
        let held: Vec<GroupHeld<'_>> = groups
            .iter()
            .map(|group| self.groups.hold(tree, group))
            .collect();
        for group in &groups {
            self.history.admit_group(tree, &group.0)?;
        }
        Ok(held)
    }

    /// Holds the gate of `path`'s group in `tree` for one member call, as
    /// [`Recording::hold_member`] does.
    ///
    /// # Errors
    ///
    /// As [`Recording::hold_member`].
    #[cfg(test)]
    pub(crate) fn hold_group(&self, tree: TreeId, path: &str) -> Result<GroupHeld<'_>, Error> {
        self.hold_member(tree, MemberAt::Name(path))?
            .pop()
            .ok_or(Error::Invalid)
    }

    /// A client's end: each of `by`'s member write-opens in `tree` closed,
    /// `closed` reported, by a job on its group's worker. Called unlocked
    /// (`Sessions::unbind`). A failure is said; once the volume stops its
    /// stop's point holds what the opens changed.
    pub(crate) fn end_member_opens(self: &Arc<Self>, tree: TreeId, by: &WriterAt) {
        let opens = match self.actor() {
            Ok(actor) => actor.member_opens_by(tree, by),
            Err(_) => return,
        };
        for (handle, group) in opens {
            let recording = Arc::clone(self);
            let key = group.clone();
            let job: GroupJob = Box::new(move || {
                let held = recording.groups.hold(tree, &key);
                let closed = recording
                    .history
                    .admit_group(tree, &key.0)
                    .map_err(Error::from)
                    .and_then(|()| recording.member_closed(std::slice::from_ref(&held), handle));
                if let Err(e) = closed {
                    eprintln!(
                        "tree PointFailed: tree={tree} group={}: a client's end: {e}",
                        key.0
                    );
                }
            });
            if self.groups.submit(tree, &group, job).is_err() {
                eprintln!(
                    "tree PointFailed: tree={tree} group={}: a client's end: stopped",
                    group.0
                );
            }
        }
    }

    /// No more member jobs for `tree`'s groups: each worker runs what is
    /// queued and ends ([`Groups::close`]). A fork's drop, unlocked.
    pub(crate) fn close_groups(&self, tree: TreeId) {
        self.groups.close(Some(tree));
    }

    /// The groups whose worker runs now (tests).
    #[cfg_attr(feature = "test-util", visibility::make(pub))]
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn group_workers(&self) -> Vec<(TreeId, String)> {
        self.groups
            .running()
            .into_iter()
            .map(|(tree, group)| (tree, group.0))
            .collect()
    }

    /// Waits for group `group`'s worker in `tree` to end (tests), on the
    /// worker's own event.
    #[cfg_attr(feature = "test-util", visibility::make(pub))]
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn wait_group_worker_ended(&self, tree: TreeId, group: &str) {
        self.groups.wait_ended(tree, &GroupKey(group.to_owned()));
    }

    /// A member call's answer acted on: a point begun is copied off the
    /// lock, with its group's gate among `held`, and recorded before the
    /// call returns; the point's record, if one was made.
    ///
    /// # Errors
    ///
    /// As [`Recording::copy_point`]; [`Error::Invalid`] for a close, or a
    /// point of a group `held` lacks.
    fn member_answered(
        &self,
        held: &[GroupHeld<'_>],
        answered: Answered,
    ) -> Result<Option<RecordNo>, Error> {
        match answered {
            Answered::Nothing => Ok(None),
            Answered::Point(start) => {
                let Some(gate) = held
                    .iter()
                    .find(|gate| *gate.key() == (start.tree, start.group.clone()))
                else {
                    self.actor()?.point_lost(start.tree, &start.group, None);
                    return Err(Error::Invalid);
                };
                self.copy_point(gate, start)
            }
            Answered::Closing(_) => Err(Error::Invalid),
        }
    }

    /// The copy off the lock, with `held`: batches read through the
    /// untracked area, each appended in its own hold, then the step. A
    /// group that is as its last point holds it is not copied, and nothing
    /// is recorded ([`PointStart::unchanged`]).
    /// Failpoints `tree.point_copy` (between batches),
    /// `tree.point_before_step`. A failure records no step, leaves the
    /// batches unread and makes the group's next point copy every member.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a point of another group than `held`'s; the
    /// copy's read, an append's or the step's failure.
    pub(in crate::tree_actor) fn copy_point(
        &self,
        held: &GroupHeld<'_>,
        start: PointStart,
    ) -> Result<Option<RecordNo>, Error> {
        self.copy_points(std::slice::from_ref(held), vec![start])
    }

    /// [`Recording::copy_point`] of every point of `starts`, each with its
    /// group's gate among `held`, copied in order and recorded as one step:
    /// two groups' points of a rename between them. Nothing is recorded
    /// where every one is unchanged. A failure loses every one.
    ///
    /// # Errors
    ///
    /// As [`Recording::copy_point`].
    pub(in crate::tree_actor) fn copy_points(
        &self,
        held: &[GroupHeld<'_>],
        starts: Vec<PointStart>,
    ) -> Result<Option<RecordNo>, Error> {
        let mut lost: Vec<(TreeId, GroupKey, Option<u64>)> = starts
            .iter()
            .map(|start| (start.tree, start.group.clone(), None))
            .collect();
        let gated = starts.iter().all(|start| {
            held.iter()
                .any(|gate| *gate.key() == (start.tree, start.group.clone()))
        });
        if gated && starts.iter().all(PointStart::unchanged) {
            let mut actor = self.actor()?;
            for start in &starts {
                actor.point_made(start.tree, &start.group);
            }
            return Ok(None);
        }
        let copied: Result<Vec<_>, Error> = if gated {
            starts
                .into_iter()
                .zip(&mut lost)
                .map(|(start, (_, _, opened))| {
                    let point = *opened.insert(self.actor()?.point_open()?);
                    let copied = start.copy(|batch| {
                        self.actor()?.point_bytes(point, batch)?;
                        #[cfg(test)]
                        {
                            let hook = self
                                .in_copy
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .clone();
                            if let Some(hook) = hook {
                                hook();
                            }
                        }
                        Ok(())
                    })?;
                    Ok((start, point, copied))
                })
                .collect()
        } else {
            Err(Error::Invalid)
        };
        let mut actor = self.actor()?;
        let done = copied.and_then(|parts| actor.point_finish(parts));
        if let Err(e) = &done {
            for (tree, group, point) in &lost {
                eprintln!("tree PointFailed: tree={tree} group={}: {e}", group.0);
                actor.point_lost(*tree, group, *point);
            }
        }
        done.map(Some)
    }

    /// A member's write-open in `tree` by `by`: its handle. Its group's
    /// worker stays while it lives. The group's first write-open (none
    /// other left) reads the `-journal`'s first byte in the area, as SQLite
    /// judges a hot journal at an open, and hands the trigger what it found.
    ///
    /// # Errors
    ///
    /// As [`TreeActor::member_open`]; the area's read of the journal.
    pub(crate) fn member_open(
        &self,
        held: &[GroupHeld<'_>],
        tree: TreeId,
        path: &str,
        by: WriterAt,
    ) -> Result<u64, Error> {
        let (key, group) = {
            let actor = self.actor()?;
            let (key, group, ..) = actor.member_of(tree, path)?;
            let first = !actor.member_group_open(tree, &key);
            (key, first.then_some(group))
        };
        let hot = match group {
            Some(group) => journal_hot(&self.untracked_area(tree)?, group.kind, &key.0)?,
            None => false,
        };
        let mut actor = self.actor()?;
        let handle = actor.member_open(tree, path, by)?;
        let opened = actor.on_member_opened(handle, (group.is_some(), hot));
        let group = actor.member_open_of(handle)?.group.clone();
        drop(actor);
        self.groups.open_began(tree, &group);
        if let Err(e) = opened.and_then(|answered| self.member_answered(held, answered)) {
            self.member_open_dropped(handle);
            return Err(e);
        }
        Ok(handle)
    }

    /// A free member name `path` of `tree` made by `by`, in this order: the
    /// group's record appended and made durable when this file adopts it;
    /// a write of `0..0` asked (another writer's change makes its point
    /// first; the empty member is pointed); the area's file made
    /// (`O_CREAT | O_EXCL | O_RDWR`, `mode`, given to `owner`); its
    /// write-open's handle.
    ///
    /// # Errors
    ///
    /// [`Error::Exists`] for a taken name; [`Error::Invalid`] for a group
    /// not adoptable; [`Error::NotFound`] or [`Error::NotADirectory`] for a
    /// parent that is no directory of the tree; a point's or the area's
    /// failure.
    pub(crate) fn member_create(
        &self,
        held: &[GroupHeld<'_>],
        tree: TreeId,
        path: &str,
        by: WriterAt,
        (mode, owner): (u32, FileOwner),
    ) -> Result<(std::os::fd::OwnedFd, u64), Error> {
        let area = self.untracked_area(tree)?;
        let (adoption, key, containers) = {
            let actor = self.actor()?;
            let parent = path.rsplit_once('/').map_or("", |(dir, _)| dir);
            if !parent.is_empty() {
                match actor.node(tree, parent) {
                    Ok(node) if node.meta.kind == agentfs_contracts::meta::Kind::Dir => {}
                    Ok(_) => return Err(Error::NotADirectory),
                    Err(e) => return Err(e),
                }
            }
            let mut containers = BTreeMap::new();
            let mut at = parent;
            while !at.is_empty() {
                if let Ok(node) = actor.node(tree, at) {
                    containers.insert(at.to_owned(), node.meta);
                }
                at = at.rsplit_once('/').map_or("", |(dir, _)| dir);
            }
            (
                actor.adoption(tree, path)?,
                actor.member_of(tree, path)?.0,
                containers,
            )
        };
        if area.stat(path)?.is_some() {
            return Err(Error::Exists);
        }
        match adoption {
            Adoption::Taken => return Err(Error::Invalid),
            Adoption::Adopts(form) => {
                self.actor()?.on_group_adopted(tree, &key, form, &by)?;
                self.durable_all()?;
            }
            Adoption::Adopted(_) => {}
        }
        let handle = self.member_open(held, tree, path, by)?;
        let made = (|| -> Result<std::os::fd::OwnedFd, Error> {
            let answered = self
                .actor()?
                .on_member_writing(handle, Written::Range(0..0))?;
            self.member_answered(held, answered)?;
            let writing = area.writing();
            writing.containers(path, &mut |dir| containers.get(dir).copied())?;
            writing
                .create_file(path, mode, (owner.uid, owner.gid))
                .map_err(|e| match e.raw_os_error() {
                    Some(libc::EEXIST) => Error::Exists,
                    _ => Error::Io(e),
                })
        })();
        match made {
            Ok(fd) => Ok((fd, handle)),
            Err(e) => {
                self.member_open_dropped(handle);
                Err(e)
            }
        }
    }

    /// Member write-open `handle` that made no file: let go with no report.
    fn member_open_dropped(&self, handle: u64) {
        let dropped = self
            .actor()
            .ok()
            .and_then(|mut actor| actor.member_open_dropped(handle));
        if let Some((tree, group)) = dropped {
            self.member_open_ended(tree, &group);
        }
    }

    /// A member write-open of `tree`'s `group` ended (closed, dropped or
    /// moved to another group). The group's last one ending frees its lock
    /// key, which a queued take may wait on: an event for the take worker
    /// ([`Recording::wait_for_work`]), though it appends no record.
    fn member_open_ended(&self, tree: TreeId, group: &GroupKey) {
        if self.groups.open_ended(tree, group) {
            self.history.wake_waiters();
        }
    }

    /// Before a write of `range` to member open `handle`: a point due
    /// before it is copied and recorded first.
    ///
    /// # Errors
    ///
    /// As [`TreeActor::on_member_writing`] and [`Recording::copy_point`].
    pub(crate) fn member_writing(
        &self,
        held: &[GroupHeld<'_>],
        handle: u64,
        range: std::ops::Range<u64>,
    ) -> Result<(), Error> {
        let answered = self
            .actor()?
            .on_member_writing(handle, Written::Range(range))?;
        self.member_answered(held, answered).map(drop)
    }

    /// After a write's bytes through member open `handle` took effect,
    /// `zeroes_first` when it began at offset 0 with a zero byte: a point
    /// due after it (a `-journal`'s header zeroed, the commit) is copied
    /// and recorded.
    ///
    /// # Errors
    ///
    /// As [`Recording::member_writing`].
    pub(crate) fn member_wrote(
        &self,
        held: &[GroupHeld<'_>],
        handle: u64,
        zeroes_first: bool,
    ) -> Result<(), Error> {
        let answered = self.actor()?.on_member_wrote(handle, zeroes_first)?;
        self.member_answered(held, answered).map(drop)
    }

    /// Before member open `handle`'s file is cut or extended to `to`.
    ///
    /// # Errors
    ///
    /// As [`Recording::member_writing`].
    pub(crate) fn member_truncating(
        &self,
        held: &[GroupHeld<'_>],
        handle: u64,
        to: u64,
    ) -> Result<(), Error> {
        let answered = self
            .actor()?
            .on_member_writing(handle, Written::Truncate { to })?;
        self.member_answered(held, answered).map(drop)
    }

    /// After member open `handle`'s file was cut or extended to `to`.
    ///
    /// # Errors
    ///
    /// As [`Recording::member_writing`].
    pub(crate) fn member_truncated(
        &self,
        held: &[GroupHeld<'_>],
        handle: u64,
        to: u64,
    ) -> Result<(), Error> {
        let answered = self.actor()?.on_member_truncated(handle, to)?;
        self.member_answered(held, answered).map(drop)
    }

    /// After member open `handle`'s file was synced: a point due is
    /// recorded, appended; this does not wait for the disk. The caller
    /// answers the fsync once every record is durable
    /// ([`Recording::durable_all_then`]).
    ///
    /// # Errors
    ///
    /// As [`Recording::member_writing`].
    pub(crate) fn member_synced(&self, held: &[GroupHeld<'_>], handle: u64) -> Result<(), Error> {
        let answered = self.actor()?.on_member_synced(handle)?;
        self.member_answered(held, answered).map(drop)
    }

    /// RELEASE of member open `handle`: `closed` of the object it opened,
    /// then its group's count of write-opens ([`Recording::member_open_ended`]).
    ///
    /// # Errors
    ///
    /// As [`Recording::member_writing`].
    pub(crate) fn member_closed(&self, held: &[GroupHeld<'_>], handle: u64) -> Result<(), Error> {
        let tree = self.actor()?.member_open_of(handle)?.tree;
        let (group, answered) = self.actor()?.on_member_closed(handle)?;
        let done = self.member_answered(held, answered).map(drop);
        self.member_open_ended(tree, &group);
        done
    }

    /// The area's unlink of member `path` of `tree`, by `by`, then its
    /// report (a point if due).
    ///
    /// # Errors
    ///
    /// The unlink's failure; as [`Recording::member_writing`].
    pub(crate) fn member_unlink(
        &self,
        held: &[GroupHeld<'_>],
        tree: TreeId,
        path: &str,
        by: &WriterAt,
    ) -> Result<(), Error> {
        let area = self.untracked_area(tree)?;
        if area.stat(path)?.is_some() {
            let answered = self.actor()?.on_member_changing(tree, (path, path), by)?;
            self.member_answered(held, answered)?;
        }
        area.writing().unlink_file(path).map_err(area_error)?;
        let answered = self.actor()?.on_member_unlinked(tree, path, by)?;
        self.member_answered(held, answered).map(drop)
    }

    /// Member `from` of `tree` renamed to `to` by `by`: `to`'s group
    /// adopted first, durably, when this adopts it; the area's rename; then
    /// its report: a point of the group, or, between two groups, one point
    /// holding both.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for a group not adoptable; the rename's failure;
    /// as [`Recording::member_writing`].
    pub(crate) fn member_rename(
        &self,
        held: &[GroupHeld<'_>],
        tree: TreeId,
        (from, to): (&str, &str),
        by: &WriterAt,
    ) -> Result<(), Error> {
        let area = self.untracked_area(tree)?;
        {
            let mut actor = self.actor()?;
            if !matches!(actor.adoption(tree, from)?, Adoption::Adopted(_)) {
                return Err(Error::Invalid);
            }
            match actor.adoption(tree, to)? {
                Adoption::Taken => return Err(Error::Invalid),
                Adoption::Adopts(form) => {
                    let key = actor.member_of(tree, to)?.0;
                    actor.on_group_adopted(tree, &key, form, by)?;
                    drop(actor);
                    self.durable_all()?;
                }
                Adoption::Adopted(_) => {}
            }
        }
        if area.stat(from)?.is_some() {
            for path in [from, to] {
                let answered = self.actor()?.on_member_changing(tree, (path, from), by)?;
                self.member_answered(held, answered)?;
            }
        }
        area.writing().rename(from, to).map_err(area_error)?;
        let renames = self.actor()?.on_member_renamed(tree, (from, to), by)?;
        for (_, left, joined) in &renames.moved {
            self.groups.open_began(tree, joined);
            self.member_open_ended(tree, left);
        }
        // Across two groups both answer a point: one step holding both, so
        // the change lands or loses whole (rule 3e).
        if renames.answers.len() > 1
            && renames
                .answers
                .iter()
                .all(|a| matches!(a, Answered::Point(_)))
        {
            let starts = renames
                .answers
                .into_iter()
                .filter_map(|a| match a {
                    Answered::Point(start) => Some(start),
                    _ => None,
                })
                .collect();
            return self.copy_points(held, starts).map(drop);
        }
        let mut done = Ok(());
        for answered in renames.answers {
            let answer = self.member_answered(held, answered);
            if done.is_ok() {
                done = answer.map(drop);
            }
        }
        done
    }

    /// Tests: `hook` runs after each batch of a point's copy is appended,
    /// the actor's lock released and the group's gate held.
    #[cfg(test)]
    pub(in crate::tree_actor) fn in_copy_with(&self, hook: impl Fn() + Send + Sync + 'static) {
        *self.in_copy.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(hook));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{self, sync_channel};

    use super::super::meta::SetTime;
    use super::super::test_support::{ATTRS, new_actor, writer};
    use super::*;
    use agentfs_contracts::meta::{Attrs, Perm};

    #[test]
    fn a_flush_waits_without_the_actor_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let rec = Recording::serve(new_actor(tmp.path())).unwrap();
        let h = rec
            .actor()
            .unwrap()
            .write_open(TreeId::Root, "a", &writer("w"), Some(ATTRS))
            .unwrap();
        // The create is a step: once it is built, the builder has made its
        // fsync and waits for the next step, so the flush leads the one held.
        rec.settle().unwrap();
        rec.actor().unwrap().write(h, 0, b"x", false).unwrap();
        let (entered, inside) = sync_channel::<()>(0);
        let (release, released) = mpsc::channel::<()>();
        let released = Mutex::new(released);
        rec.durability.hold_fsync_with(move || {
            // Later fsyncs (the drop's) find both ends gone and pass.
            let _ = entered.send(());
            let _ = released.lock().map(|r| r.recv());
        });
        std::thread::scope(|scope| {
            let flush = scope.spawn(|| rec.durable(h));
            inside.recv().unwrap();
            // The leader is inside its fsync: the actor still serves calls.
            rec.actor().unwrap().write(h, 1, b"y", false).unwrap();
            release.send(()).unwrap();
            flush.join().unwrap().unwrap();
        });
        assert!(rec.durability.mark() >= RecordNo::new(h));
        assert!(rec.durability.mark() < rec.durability.appended());
    }

    #[test]
    fn a_flush_covers_its_open_and_a_deferred_one_answers() {
        let tmp = tempfile::tempdir().unwrap();
        let rec = Recording::serve(new_actor(tmp.path())).unwrap();
        let h = rec
            .actor()
            .unwrap()
            .write_open(TreeId::Root, "a", &writer("w"), Some(ATTRS))
            .unwrap();
        rec.actor().unwrap().write(h, 0, b"x", false).unwrap();
        let through = rec.actor().unwrap().durable_through(h).unwrap().record();
        assert_eq!(through, rec.durability.appended());
        let (answered, answer) = mpsc::channel();
        rec.durable_then(h, Box::new(move |r| answered.send(r.is_ok()).unwrap()));
        assert!(answer.recv().unwrap());
        assert!(rec.durability.mark() >= through);
        let (answered, answer) = mpsc::channel();
        rec.durable_then(
            999,
            Box::new(move |r| answered.send(r.err().map(|e| e.errno())).unwrap()),
        );
        assert_eq!(answer.recv().unwrap(), Some(libc::ENOENT));
    }

    /// A bound on a hang, never a coordination: each answer comes on an event.
    const HANG: std::time::Duration = std::time::Duration::from_secs(10);

    /// The fsync's leader held in its fsync: `inside` says it is there, and
    /// it goes on at `release`. Later fsyncs find both ends gone and pass.
    fn hold_fsync(rec: &Recording) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered, inside) = sync_channel::<()>(0);
        let (release, released) = mpsc::channel::<()>();
        let released = Mutex::new(released);
        rec.durability.hold_fsync_with(move || {
            let _ = entered.send(());
            let _ = released.lock().map(|r| r.recv());
        });
        (inside, release)
    }

    /// A served volume at rest, with one write of an open not yet durable.
    fn unsynced_write(state: &std::path::Path) -> (Arc<Recording>, u64) {
        let rec = Recording::serve(new_actor(state)).unwrap();
        let h = rec
            .actor()
            .unwrap()
            .write_open(TreeId::Root, "a", &writer("w"), Some(ATTRS))
            .unwrap();
        // The create is a step: once it is built, the builder has made its
        // fsync and waits for the next step, so the next fsync is the test's.
        rec.settle().unwrap();
        rec.actor().unwrap().write(h, 0, b"x", false).unwrap();
        (rec, h)
    }

    /// close(2) does not wait for the disk: with the journal's fsync held
    /// and an FSYNCDIR waiting on it, a FLUSH of the open answers.
    #[test]
    fn a_close_answers_while_the_fsync_is_held() {
        let tmp = tempfile::tempdir().unwrap();
        let (rec, h) = unsynced_write(tmp.path());
        let (inside, release) = hold_fsync(&rec);
        std::thread::scope(|scope| {
            let rec = &rec;
            let (synced, sync) = mpsc::channel();
            scope.spawn(move || synced.send(rec.durable_all()).unwrap());
            inside.recv().unwrap();
            let (flushed, flush) = mpsc::channel();
            scope.spawn(move || flushed.send(rec.flush(h)).unwrap());
            let answered = flush.recv_timeout(HANG);
            let waiting = sync.try_recv().is_err();
            // Released before any assertion, so a failure never hangs the scope.
            release.send(()).unwrap();
            assert!(
                matches!(answered, Ok(Ok(()))),
                "the flush waited: {answered:?}"
            );
            assert!(waiting, "the FSYNCDIR answered inside the held fsync");
            sync.recv().unwrap().unwrap();
        });
        assert_eq!(rec.durability.mark(), rec.durability.appended());
    }

    /// A journal fsync's failure is never a FLUSH's own error: before any
    /// failure it answers, and once one has stopped the actor it says so.
    #[test]
    fn flush_reports_only_a_stopped_actor() {
        let tmp = tempfile::tempdir().unwrap();
        let (rec, h) = unsynced_write(tmp.path());
        assert!(rec.durability.mark() < rec.durability.appended());
        assert!(matches!(rec.flush(h), Ok(())));
        assert!(
            rec.durability.mark() < rec.durability.appended(),
            "the flush made no fsync"
        );
        rec.durability
            .fsync_failed(&std::io::Error::from_raw_os_error(libc::EIO));
        let stopped = rec.flush(h);
        assert!(matches!(stopped, Err(Error::Stopped)), "{stopped:?}");
        assert_eq!(stopped.unwrap_err().errno(), libc::EIO);
    }

    /// fsync(2), and so FSYNCDIR and an `O_SYNC` write, still wait for the
    /// disk: with the journal's fsync held, none has answered.
    #[test]
    fn fsync_still_waits() {
        let tmp = tempfile::tempdir().unwrap();
        let (rec, h) = unsynced_write(tmp.path());
        let through = rec.durability.appended();
        let (inside, release) = hold_fsync(&rec);
        let (answered, answer) = mpsc::channel();
        let (all_answered, all_answer) = mpsc::channel();
        // Queued for the waiter thread, which leads the fsync held.
        rec.durable_then(h, Box::new(move |r| answered.send(r.is_ok()).unwrap()));
        inside.recv().unwrap();
        rec.durable_all_then(Box::new(move |r| all_answered.send(r.is_ok()).unwrap()));
        let waiting = answer.try_recv().is_err() && all_answer.try_recv().is_err();
        let unmoved = rec.durability.mark() < through;
        // Released before any assertion, so a failure never hangs the drop.
        release.send(()).unwrap();
        assert!(waiting, "an fsync answered inside the held fsync");
        assert!(unmoved, "the mark moved inside the held fsync");
        assert_eq!(answer.recv_timeout(HANG), Ok(true));
        assert_eq!(all_answer.recv_timeout(HANG), Ok(true));
        assert!(rec.durability.mark() >= through);
    }

    /// fsync(2) covers a file's metadata: a chmod and a `futimens` of the
    /// open's file, each a step of its own, are inside the flush's records.
    #[test]
    fn a_flush_covers_its_files_metadata_steps() {
        let tmp = tempfile::tempdir().unwrap();
        let rec = Recording::serve(new_actor(tmp.path())).unwrap();
        let mut actor = rec.actor().unwrap();
        let h = actor
            .write_open(TreeId::Root, "a", &writer("w"), Some(ATTRS))
            .unwrap();
        actor.write(h, 0, b"x", false).unwrap();
        let written = actor.durable_through(h).unwrap();
        let exec = Attrs {
            perm: Perm::from_mode(0o755),
            ..ATTRS
        };
        actor
            .set_meta(TreeId::Root, "a", exec, &writer("w"))
            .unwrap();
        let chmod = actor.durable_through(h).unwrap();
        assert!(chmod > written, "the chmod's step is covered");
        actor
            .set_times(TreeId::Root, "a", Some(SetTime::Now), None, &writer("w"))
            .unwrap();
        assert!(actor.durable_through(h).unwrap() > chmod);
        assert_eq!(
            actor.durable_through(h).unwrap().record(),
            rec.durability.appended()
        );
    }

    #[test]
    fn a_save_is_visible_before_it_is_built() {
        let tmp = tempfile::tempdir().unwrap();
        let rec = Recording::serve(new_actor(tmp.path())).unwrap();
        rec.settle().unwrap();
        let before = rec.history().snapshot();
        // Hold the builder in the fsync it makes before each batch.
        let (entered, inside) = sync_channel::<()>(0);
        let (release, released) = mpsc::channel::<()>();
        let released = Mutex::new(released);
        rec.durability.hold_fsync_with(move || {
            let _ = entered.send(());
            let _ = released.lock().map(|r| r.recv());
        });
        let h = rec
            .actor()
            .unwrap()
            .write_open(TreeId::Root, "a", &writer("w"), Some(ATTRS))
            .unwrap();
        rec.actor().unwrap().write(h, 0, b"saved", false).unwrap();
        let saved = rec.actor().unwrap().close(h).unwrap();
        let super::super::Saved::Commit(step) = saved else {
            panic!("the close saves: {saved:?}");
        };
        inside.recv().unwrap();
        // The builder is held before its batch: the save is visible, not built.
        assert_eq!(
            rec.actor().unwrap().read(TreeId::Root, "a").unwrap(),
            b"saved"
        );
        let snapshot = rec.history().snapshot();
        assert!(snapshot.at() < step);
        assert_eq!(snapshot.head(TreeId::Root), before.head(TreeId::Root));
        // Later fsyncs find both ends gone and pass.
        release.send(()).unwrap();
        drop((release, inside));
        rec.settle().unwrap();
        assert!(rec.history().snapshot().at() >= step);
        assert_ne!(
            rec.history().snapshot().head(TreeId::Root),
            before.head(TreeId::Root)
        );
    }

    /// A failed batch releases every waiter on its event: a gated create
    /// held over the lag limit goes on (a failed builder holds nothing back),
    /// a wait for the built point gets the failure, recording goes on, and a
    /// retry builds.
    #[cfg(feature = "failpoints")]
    #[test]
    fn a_failed_builder_releases_the_gate_and_recording_goes_on() {
        use std::time::Duration;
        // A bound on a hang, never a coordination: each answer comes on an event.
        const HANG: Duration = Duration::from_secs(60);
        let tmp = tempfile::tempdir().unwrap();
        let rec = Recording::serve(new_actor(tmp.path())).unwrap();
        rec.settle().unwrap();
        rec.history.set_lag_limits(Duration::ZERO, Duration::ZERO);
        let failing = agentfs_failpoints::configure("tree.build_after_pack=error@*").unwrap();
        // Hold the builder in the fsync it makes before its batch.
        let (entered, inside) = sync_channel::<()>(0);
        let (release, released) = mpsc::channel::<()>();
        let released = Mutex::new(released);
        rec.durability.hold_fsync_with(move || {
            let _ = entered.send(());
            let _ = released.lock().map(|r| r.recv());
        });
        let h = rec
            .actor()
            .unwrap()
            .write_open(TreeId::Root, "a", &writer("w"), Some(ATTRS))
            .unwrap();
        inside.recv().unwrap();
        // The create is unbuilt and the limit is zero: a gated call waits.
        assert!(!rec.history.admits(TreeId::Root));
        let (admitted, admission) = mpsc::channel();
        rec.admit_then(
            TreeId::Root,
            Box::new(move |r| admitted.send(r.is_ok()).unwrap()),
        );
        assert!(admission.try_recv().is_err(), "held by the gate");
        let through = rec.durability.appended();
        let (waited, wait) = mpsc::channel();
        let history = rec.history.clone();
        let asked = history.requests();
        std::thread::spawn(move || waited.send(history.wait_built(through)).unwrap());
        // The waiter asks under History's lock and waits in the same hold.
        while rec.history.requests() == asked {
            std::thread::yield_now();
        }
        release.send(()).unwrap();
        drop((release, inside));
        assert_eq!(admission.recv_timeout(HANG), Ok(true), "the gate let go");
        assert!(matches!(
            wait.recv_timeout(HANG),
            Ok(Err(super::super::history::built::WaitError::Failed(_)))
        ));
        // Recording goes on while the builder fails.
        rec.actor().unwrap().write(h, 0, b"saved", false).unwrap();
        rec.actor().unwrap().close(h).unwrap();
        assert_eq!(
            rec.actor().unwrap().read(TreeId::Root, "a").unwrap(),
            b"saved"
        );
        drop(failing);
        let built = rec.settle().unwrap();
        assert_eq!(built, rec.durability.appended(), "a retry built it all");
    }

    /// A saved file `a` of ten bytes, and an open of it whose close keeps the
    /// length: decided with the lock released.
    fn held_close(rec: &Arc<Recording>) -> u64 {
        let w = writer("w");
        let h = rec
            .actor()
            .unwrap()
            .write_open(TreeId::Root, "a", &w, Some(ATTRS))
            .unwrap();
        rec.actor()
            .unwrap()
            .write(h, 0, b"0123456789", false)
            .unwrap();
        rec.close_with(h, |_| Ok(())).unwrap();
        let h = rec
            .actor()
            .unwrap()
            .write_open(TreeId::Root, "a", &w, None)
            .unwrap();
        rec.actor().unwrap().write(h, 2, b"AB", false).unwrap();
        h
    }

    /// The first close's decision waits for `release`; `inside` says it is
    /// there. Later decisions pass.
    fn hold_first_decide(rec: &Recording) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered, inside) = mpsc::channel::<()>();
        let (release, released) = mpsc::channel::<()>();
        let released = Mutex::new(released);
        let first = std::sync::atomic::AtomicBool::new(true);
        rec.hold_decide_with(move || {
            if first.swap(false, std::sync::atomic::Ordering::SeqCst) {
                let _ = entered.send(());
                let _ = released.lock().map(|r| r.recv());
            }
        });
        (inside, release)
    }

    /// A3: while one close is being decided, the actor's lock is free and
    /// another client's open, write and close complete.
    #[test]
    fn a_close_decides_with_the_lock_released() {
        let tmp = tempfile::tempdir().unwrap();
        let rec = Recording::serve(new_actor(tmp.path())).unwrap();
        let h = held_close(&rec);
        let (inside, release) = hold_first_decide(&rec);
        std::thread::scope(|scope| {
            let closing = scope.spawn(|| rec.close_with(h, |_| Ok(())));
            inside.recv().unwrap();
            if rec.actor.try_lock().is_err() {
                // Let the close go first, so the failure is a failure, not a hang.
                release.send(()).unwrap();
                let _ = closing.join();
                panic!("the lock is held in the decision");
            }
            let other = writer("other");
            let g = rec
                .actor()
                .unwrap()
                .write_open(TreeId::Root, "b", &other, Some(ATTRS))
                .unwrap();
            rec.actor().unwrap().write(g, 0, b"b", false).unwrap();
            let saved = rec.close_with(g, |_| Ok(())).unwrap();
            assert!(matches!(saved, Saved::Commit(_)), "{saved:?}");
            release.send(()).unwrap();
            let saved = closing.join().unwrap().unwrap();
            assert!(matches!(saved, Saved::Commit(_)), "{saved:?}");
        });
        let actor = rec.actor().unwrap();
        assert_eq!(actor.read(TreeId::Root, "a").unwrap(), b"01AB456789");
        assert_eq!(actor.read(TreeId::Root, "b").unwrap(), b"b");
    }

    /// A second open of `a`, by another client, its write `bytes` at 2.
    fn second_open(rec: &Recording, bytes: &[u8]) -> u64 {
        let g = rec
            .actor()
            .unwrap()
            .write_open(TreeId::Root, "a", &writer("other"), None)
            .unwrap();
        rec.actor().unwrap().write(g, 2, bytes, false).unwrap();
        g
    }

    /// Says on the returned receiver whenever a close or a settle begins
    /// to wait on the close epoch.
    fn note_waits(rec: &Recording) -> mpsc::Receiver<()> {
        let (waiting, waits) = mpsc::channel::<()>();
        let waiting = Mutex::new(waiting);
        rec.on_wait_with(move || {
            let _ = waiting.lock().map(|w| w.send(()));
        });
        waits
    }

    /// A close of a file whose earlier-begun save is being decided waits
    /// for that save's landing, then saves on it: the later close's bytes
    /// win where the two overlap.
    #[test]
    fn a_queued_close_waits_for_the_earlier_landing() {
        let tmp = tempfile::tempdir().unwrap();
        let rec = Recording::serve(new_actor(tmp.path())).unwrap();
        let h = held_close(&rec);
        let g = second_open(&rec, b"zz");
        let (inside, release) = hold_first_decide(&rec);
        let waits = note_waits(&rec);
        let first = {
            let rec = Arc::clone(&rec);
            std::thread::spawn(move || rec.close_with(h, |_| Ok(())))
        };
        inside.recv_timeout(HANG).unwrap();
        let second = {
            let rec = Arc::clone(&rec);
            std::thread::spawn(move || rec.close_with(g, |_| Ok(())))
        };
        waits
            .recv_timeout(HANG)
            .expect("the later close waits its turn");
        release.send(()).unwrap();
        assert!(matches!(first.join().unwrap(), Ok(Saved::Commit(_))));
        assert!(matches!(second.join().unwrap(), Ok(Saved::Commit(_))));
        assert_eq!(
            rec.actor().unwrap().read(TreeId::Root, "a").unwrap(),
            b"01zz456789"
        );
    }

    /// `settle` waits only for the closes begun before it: a save of
    /// another file begun while it waits does not hold it, so a workload
    /// that keeps closing files cannot keep a settle waiting.
    #[test]
    fn settle_waits_only_for_closes_begun_before_it() {
        const BOUND: std::time::Duration = std::time::Duration::from_secs(60);
        let tmp = tempfile::tempdir().unwrap();
        let rec = Recording::serve(new_actor(tmp.path())).unwrap();
        let h = held_close(&rec);
        let w = writer("w");
        let g = rec
            .actor()
            .unwrap()
            .write_open(TreeId::Root, "b", &w, Some(ATTRS))
            .unwrap();
        rec.actor().unwrap().write(g, 0, b"0123", false).unwrap();
        rec.close_with(g, |_| Ok(())).unwrap();
        let g = rec
            .actor()
            .unwrap()
            .write_open(TreeId::Root, "b", &w, None)
            .unwrap();
        rec.actor().unwrap().write(g, 0, b"BB", false).unwrap();
        let (inside, release) = hold_first_decide(&rec);
        let waits = note_waits(&rec);
        let first = {
            let rec = Arc::clone(&rec);
            std::thread::spawn(move || rec.close_with(h, |_| Ok(())))
        };
        inside.recv_timeout(HANG).unwrap();
        let (answer, answered) = mpsc::channel();
        {
            let rec = Arc::clone(&rec);
            std::thread::spawn(move || answer.send(rec.settle()));
        }
        waits.recv_timeout(HANG).expect("the settle waits");
        let Closing::Decide(later) = rec.start_close_with(g, |_| Ok(())).unwrap() else {
            panic!("b's close saved at its start");
        };
        release.send(()).unwrap();
        assert!(matches!(first.join().unwrap(), Ok(Saved::Commit(_))));
        let settled = answered.recv_timeout(BOUND);
        // Released either way, so a failure is a failure, not a hang.
        assert!(matches!(later.finish(), Ok(Saved::Commit(_))));
        assert!(
            matches!(settled, Ok(Ok(_))),
            "settle waited for a close begun after it: {settled:?}"
        );
    }

    /// The actor stops while a save is decided: the close of its file
    /// queued behind it, and a settle, wake and hear so rather than wait for
    /// a landing that never comes.
    #[test]
    fn a_stop_mid_decision_wakes_a_queued_close_and_settle() {
        let tmp = tempfile::tempdir().unwrap();
        let rec = Recording::serve(new_actor(tmp.path())).unwrap();
        let h = held_close(&rec);
        let g = second_open(&rec, b"zz");
        let (inside, release) = hold_first_decide(&rec);
        let waits = note_waits(&rec);
        let first = {
            let rec = Arc::clone(&rec);
            std::thread::spawn(move || rec.close_with(h, |_| Ok(())))
        };
        inside.recv_timeout(HANG).unwrap();
        let (answer, answered) = mpsc::channel();
        {
            let rec = Arc::clone(&rec);
            let answer = answer.clone();
            std::thread::spawn(move || answer.send(rec.close_with(g, |_| Ok(())).map(drop)));
        }
        waits
            .recv_timeout(HANG)
            .expect("the later close waits its turn");
        {
            let rec = Arc::clone(&rec);
            std::thread::spawn(move || answer.send(rec.settle().map(drop)));
        }
        waits.recv_timeout(HANG).expect("the settle waits");
        rec.durability
            .fsync_failed(&std::io::Error::from_raw_os_error(libc::EIO));
        release.send(()).unwrap();
        assert!(matches!(first.join().unwrap(), Err(Error::Stopped)));
        let heard = [
            answered.recv_timeout(HANG).expect("a waiter woke"),
            answered.recv_timeout(HANG).expect("both waiters woke"),
        ];
        assert!(
            heard.iter().all(|r| matches!(r, Err(Error::Stopped))),
            "each waiter hears the stop, and only it: {heard:?}"
        );
    }

    /// Principle 1 at the end of the git children: a batch whose packer
    /// (`git fast-import`) the end kills mid-pack loses no write. The
    /// Recording is forgotten after the end, as `agentfs host` forgets it
    /// before it exits 3, and a copy of its state area, what that exit
    /// leaves, opens and builds every write into history.
    #[test]
    fn a_packer_the_end_kills_mid_pack_loses_no_write() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, copy) = (tmp.path().join("state"), tmp.path().join("copy"));
        let rec = Recording::serve(new_actor(&dir)).unwrap();
        rec.settle().unwrap();
        // The first batch that packs waits there, its packer running,
        // until `resume` is dropped; every later one passes.
        let (packing, packs) = mpsc::channel::<()>();
        let (resume, held) = mpsc::channel::<()>();
        let hook = Mutex::new((packing, held));
        rec.history().on_batch_packing(move |()| {
            if let Ok(hook) = hook.lock() {
                let _ = hook.0.send(());
                let _ = hook.1.recv();
            }
        });
        let names: Vec<String> = (0..8).map(|i| format!("f{i}")).collect();
        {
            let mut actor = rec.actor().unwrap();
            for name in &names {
                let h = actor
                    .write_open(TreeId::Root, name, &writer("w"), Some(ATTRS))
                    .unwrap();
                actor.write(h, 0, name.as_bytes(), false).unwrap();
                actor.close(h).unwrap();
            }
        }
        packs
            .recv_timeout(HANG)
            .expect("a batch reaches its packer");
        rec.end_git_children().unwrap();
        drop(resume);
        // The killed batch has failed: a settle hears it, or the refused
        // retry after it.
        assert!(rec.settle().is_err(), "a batch built after the end");
        std::mem::forget(rec);

        let copied = std::process::Command::new("cp")
            .arg("-a")
            .arg(&dir)
            .arg(&copy)
            .status()
            .unwrap();
        assert!(copied.success());
        let v = super::super::test_support::reopen(&copy);
        v.settle().unwrap();
        for name in &names {
            let rev = format!(
                "{}:{}",
                TreeId::Root,
                super::super::history::format::file_path(name)
            );
            let shown = std::process::Command::new("git")
                .arg("--git-dir")
                .arg(copy.join("history.git"))
                .args(["show", &rev])
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&shown.stdout),
                *name,
                "{name} is not in history: {}",
                String::from_utf8_lossy(&shown.stderr)
            );
        }
    }

    /// The other ordering: the stop finds a settle waiting for the
    /// builder, not for a save. The stop fails the builder's batch too
    /// (its fsync), and the settle answers the stop, not that failure.
    #[test]
    fn a_stop_while_settle_waits_for_the_builder_is_its_answer() {
        let tmp = tempfile::tempdir().unwrap();
        let rec = Recording::serve(new_actor(tmp.path())).unwrap();
        rec.settle().unwrap();
        // Every batch from here waits at its start until `resume` is dropped.
        let (resume, held) = mpsc::channel::<()>();
        let held = Mutex::new(held);
        rec.history().on_batch_read(move |_| {
            let _ = held.lock().map(|h| h.recv());
        });
        {
            let mut actor = rec.actor().unwrap();
            let h = actor
                .write_open(TreeId::Root, "a", &writer("w"), Some(ATTRS))
                .unwrap();
            actor.close(h).unwrap();
        }
        let (waiting, waits) = mpsc::channel::<()>();
        let waiting = Mutex::new(waiting);
        rec.on_settle_wait_with(move |_| {
            let _ = waiting.lock().map(|w| w.send(()));
        });
        let settling = {
            let rec = Arc::clone(&rec);
            std::thread::spawn(move || rec.settle())
        };
        waits
            .recv_timeout(HANG)
            .expect("the settle waits for the builder");
        rec.durability
            .fsync_failed(&std::io::Error::from_raw_os_error(libc::EIO));
        drop(resume);
        let heard = settling.join().unwrap();
        assert!(matches!(heard, Err(Error::Stopped)), "{heard:?}");
    }

    /// The overlay is let go once the builder catches up, though the last
    /// record is no step: a batch reads its record to build through after
    /// the last save, and a write to another open is appended before that
    /// batch's built event. The saves' entries are sealed at the write's
    /// record, which no step asks the builder to build; the actor asks for
    /// it, so the overlay empties with no step after it and no settle.
    #[test]
    fn the_overlay_goes_when_the_last_record_is_no_step() {
        let tmp = tempfile::tempdir().unwrap();
        let rec = Recording::serve(new_actor(tmp.path())).unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        // The view's take worker: at each built event it moves the actor
        // onto the built point.
        let worker = {
            let (rec, stop) = (Arc::clone(&rec), Arc::clone(&stop));
            std::thread::spawn(move || {
                let mut epoch = 0;
                while !stop.load(std::sync::atomic::Ordering::Acquire) {
                    rec.progress().unwrap();
                    epoch = rec.wait_for_work(epoch);
                }
            })
        };
        let w = writer("w");
        let log = rec
            .actor()
            .unwrap()
            .write_open(TreeId::Root, "log", &w, Some(ATTRS))
            .unwrap();
        rec.settle().unwrap();
        // Quiet before the hook goes in: every built event taken by the
        // actor and nothing left for the builder. A batch begun before the
        // hook (one the actor asked for at the create's built event) would
        // take no gate, and its built event, taken after the saves and
        // before the write, would seal the saves' entries short of the
        // write: the overlay would go at a build that stops before it.
        let history = rec.history().clone();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let mut epoch = 0;
        while history.overlay_bytes(TreeId::Root) > 0
            || history.built_through() < rec.durability.appended()
        {
            assert!(std::time::Instant::now() < deadline, "never quiet");
            epoch = history.wait_epoch_for(epoch, std::time::Duration::from_millis(100));
        }
        let (wrote, written) = mpsc::channel::<RecordNo>();
        let (open_gate, gate) = mpsc::channel::<()>();
        let last_save = Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX));
        {
            let (writer_rec, last_save) = (Arc::clone(&rec), Arc::clone(&last_save));
            let (mut gate, mut once) = (Some(gate), Some(wrote));
            rec.history().on_batch_read(move |read| match read {
                // The next batch waits at its start until every save is
                // appended: no built event comes between the saves and the
                // write, so no rebuild dates the saves' entries before it.
                None => {
                    if let Some(gate) = gate.take() {
                        let _ = gate.recv();
                    }
                }
                // The batch that reads through the last save: the write
                // comes after its read and before its built event.
                Some(through) => {
                    if through.get() >= last_save.load(std::sync::atomic::Ordering::Acquire)
                        && let Some(wrote) = once.take()
                    {
                        let mut actor = writer_rec.actor().unwrap();
                        actor.write(log, 0, b"a line", false).unwrap();
                        let _ = wrote.send(actor.durability().appended());
                    }
                }
            });
        }
        {
            let mut actor = rec.actor().unwrap();
            for i in 0..20 {
                let h = actor
                    .write_open(TreeId::Root, &format!("f{i}"), &w, Some(ATTRS))
                    .unwrap();
                actor.write(h, 0, b"saved", false).unwrap();
                actor.close(h).unwrap();
            }
            last_save.store(
                actor.durability().appended().get(),
                std::sync::atomic::Ordering::Release,
            );
        }
        open_gate.send(()).unwrap();
        let call = written
            .recv_timeout(std::time::Duration::from_secs(60))
            .unwrap();
        let history = rec.history().clone();
        // Event-driven: each built event wakes this; the deadline only
        // guards against a hang.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let mut epoch = 0;
        while history.overlay_bytes(TreeId::Root) > 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the overlay stayed at {} B, built through {:?}, the write at {call:?}",
                history.overlay_bytes(TreeId::Root),
                history.built_through()
            );
            epoch = history.wait_epoch_for(epoch, std::time::Duration::from_millis(100));
        }
        assert!(history.built_through() >= call);
        rec.actor().unwrap().close(log).unwrap();
        rec.settle().unwrap();
        history.on_batch_read(|_| {});
        stop.store(true, std::sync::atomic::Ordering::Release);
        rec.wake_workers();
        worker.join().unwrap();
    }

    /// A write to the open being closed, while its close is decided with
    /// the lock released, is refused: the decision is on the calls the open
    /// had, so an accepted write would be journalled and left out of the
    /// save.
    #[test]
    fn a_write_to_an_open_being_closed_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let rec = Recording::serve(new_actor(tmp.path())).unwrap();
        let h = held_close(&rec);
        let (inside, release) = hold_first_decide(&rec);
        let saved = std::thread::scope(|scope| {
            let closing = scope.spawn(|| rec.close_with(h, |_| Ok(())));
            inside.recv().unwrap();
            let late = rec.actor().unwrap().write(h, 5, b"ZZ", false);
            release.send(()).unwrap();
            assert!(matches!(late, Err(Error::NotFound)), "{late:?}");
            closing.join().unwrap().unwrap()
        });
        assert!(matches!(saved, Saved::Commit(_)), "{saved:?}");
        rec.settle().unwrap();
        let actor = rec.actor().unwrap();
        assert_eq!(actor.read(TreeId::Root, "a").unwrap(), b"01AB456789");
        assert_eq!(
            actor.verification().counts().unresolved,
            0,
            "no save is flagged"
        );
    }

    /// A5: another client's mapping writes the file's pages back while a
    /// close is being decided (a page write does not wait for the file's
    /// pending save): the decision is stale, the close is redone under the
    /// lock with the page write, and its save is in the journal before
    /// `close_with` returns.
    #[test]
    fn a_close_whose_file_moved_meanwhile_is_redone_and_recorded() {
        let tmp = tempfile::tempdir().unwrap();
        let rec = Recording::serve(new_actor(tmp.path())).unwrap();
        let h = held_close(&rec);
        let (inside, release) = hold_first_decide(&rec);
        let saved = std::thread::scope(|scope| {
            let closing = scope.spawn(|| rec.close_with(h, |_| Ok(())));
            inside.recv().unwrap();
            let other = writer("other");
            let g = rec
                .actor()
                .unwrap()
                .write_open(TreeId::Root, "a", &other, None)
                .unwrap();
            rec.actor().unwrap().page_writeback(g, 0, b"zz").unwrap();
            release.send(()).unwrap();
            closing.join().unwrap().unwrap()
        });
        let Saved::Commit(step) = saved else {
            panic!("the close saves: {saved:?}");
        };
        let (_, frames) = super::super::journal::Journal::open(
            &tmp.path().join(super::super::JOURNAL),
            RecordNo::ZERO,
        )
        .unwrap();
        let recorded = frames.iter().any(|(record, _)| {
            record.seq == step
                && matches!(
                    &record.entry,
                    super::super::journal::Entry::Step {
                        change: super::super::journal::Change::Save {
                            handle,
                            outcome: super::super::journal::SaveOutcome::Saved { len: 10, .. },
                            ..
                        },
                        ..
                    } if *handle == h
                )
        });
        assert!(recorded, "the close's save is in the journal");
        assert_eq!(
            rec.actor().unwrap().read(TreeId::Root, "a").unwrap(),
            b"zzAB456789"
        );
    }

    #[test]
    fn the_builder_never_reads_past_the_mark() {
        let tmp = tempfile::tempdir().unwrap();
        let rec = Recording::serve(new_actor(tmp.path())).unwrap();
        for name in ["a", "b", "c"] {
            let h = rec
                .actor()
                .unwrap()
                .write_open(TreeId::Root, name, &writer("w"), Some(ATTRS))
                .unwrap();
            rec.actor().unwrap().write(h, 0, b"x", false).unwrap();
            rec.actor().unwrap().close(h).unwrap();
        }
        // No caller asked for durability: whatever is built, the builder made
        // durable first.
        let built = rec.settle().unwrap();
        assert_eq!(built, rec.durability.appended());
        assert!(rec.durability.mark() >= rec.history().built_through());
    }

    #[test]
    fn drop_builds_everything() {
        let tmp = tempfile::tempdir().unwrap();
        let rec = Recording::serve(new_actor(tmp.path())).unwrap();
        for n in 0..20 {
            let h = rec
                .actor()
                .unwrap()
                .write_open(TreeId::Root, &format!("f{n}"), &writer("w"), Some(ATTRS))
                .unwrap();
            rec.actor().unwrap().write(h, 0, b"x", false).unwrap();
            rec.actor().unwrap().close(h).unwrap();
        }
        // Calls after the last step: no step asks the builder for them.
        rec.settle().unwrap();
        let h = rec
            .actor()
            .unwrap()
            .write_open(TreeId::Root, "f0", &writer("w"), None)
            .unwrap();
        rec.actor().unwrap().write(h, 0, b"y", false).unwrap();
        let last = rec.durability.appended();
        assert!(rec.history().built_through() < last);
        drop(rec);
        // Read before the reopen, which would build what the drop did not.
        let (_, entries) =
            super::super::history::built_log::BuiltLog::open(&tmp.path().join("built.log"))
                .unwrap();
        assert_eq!(
            super::super::history::built_log::built_through(&entries),
            last,
            "the drop built through the last record"
        );
        let v = super::super::test_support::reopen(tmp.path());
        assert_eq!(v.history().built_through(), last);
    }

    /// A session bound to write the root as client `label`.
    #[allow(
        clippy::disallowed_methods,
        reason = "a test is its own composition root"
    )]
    fn client(rec: &Arc<Recording>, label: &str) -> crate::session::TreeSession {
        use agentfs_contracts::caps::{ClientCap, Minter};
        use agentfs_contracts::clients::{ClientId, Ordinal};
        use agentfs_contracts::name::{ClientLabel, LauncherId};
        use agentfs_contracts::pod::WriterAt;
        use agentfs_contracts::ports::{SessionAuthority, SessionBinder};
        let mut sessions = crate::session::Sessions::new(Arc::clone(rec));
        let id = ClientId {
            launcher: LauncherId::parse("cli").unwrap(),
            tree: TreeId::Root,
            label: ClientLabel::parse(label).unwrap(),
            n: Ordinal(1),
        };
        let writes_as = WriterAt {
            writer: id.writer(),
            at: PodContext::default(),
        };
        let session = sessions.open();
        let cap = ClientCap::mint(&Minter::new(), id, TreeId::Root, writes_as);
        sessions.bind(session, SessionAuthority::Write(cap));
        sessions.session(session).unwrap()
    }

    /// `f` saved as `00000000` by `session`'s client, then two of its opens
    /// of `f`, `AA` written at 0 through the first and `BB` at 4 through the
    /// second, each closed and its save held pending: an open by the client
    /// must fold both.
    fn two_pending_saves(session: &crate::session::TreeSession) -> (SaveToDecide, SaveToDecide) {
        let (one, two) = {
            let mut guard = session.lock().unwrap();
            let h = guard.write_open("f", Some(ATTRS)).unwrap();
            guard.write(h, 0, b"00000000", false).unwrap();
            guard.close(h).unwrap();
            let one = guard.write_open("f", None).unwrap();
            guard.write(one, 0, b"AA", false).unwrap();
            let two = guard.write_open("f", None).unwrap();
            guard.write(two, 4, b"BB", false).unwrap();
            (one, two)
        };
        let mut held = [one, two].map(|h| match session.start_close(h).unwrap() {
            Closing::Decide(save) => Some(save),
            Closing::Saved(saved) => panic!("the close saved at its start: {saved:?}"),
        });
        (held[0].take().unwrap(), held[1].take().unwrap())
    }

    /// An open of a file with two pending saves by its own client folds
    /// them with the volume's lock released: inside the fold the lock is
    /// free, and the open reads both saves in close order.
    #[test]
    fn an_opens_fold_runs_with_the_lock_released() {
        let tmp = tempfile::tempdir().unwrap();
        let rec = Recording::serve(new_actor(tmp.path())).unwrap();
        let a = client(&rec, "a");
        let (first, second) = two_pending_saves(&a);
        let (seen, free) = mpsc::channel::<bool>();
        let seen = Mutex::new(seen);
        let weak = Arc::downgrade(&rec);
        rec.on_unlocked_with(move || {
            let unlocked = weak
                .upgrade()
                .is_some_and(|rec| rec.actor.try_lock().is_ok());
            let _ = seen.lock().map(|s| s.send(unlocked));
        });
        let map = a.lock().unwrap().open_map("f").unwrap();
        assert_eq!(map.to_vec().unwrap(), b"AA00BB00");
        assert_eq!(free.try_recv(), Ok(true), "the fold ran under the lock");
        assert!(free.try_recv().is_err(), "the lock was released twice");
        first.finish().unwrap();
        second.finish().unwrap();
        assert_eq!(
            rec.actor().unwrap().read(TreeId::Root, "f").unwrap(),
            b"AA00BB00"
        );
    }

    /// A write-open's fold runs with the lock released, and a page write of
    /// the file made meanwhile by another client's open is on its view, as
    /// it is on every open view of the file at its call.
    #[test]
    fn a_write_opens_fold_keeps_page_writes_made_meanwhile() {
        let tmp = tempfile::tempdir().unwrap();
        let rec = Recording::serve(new_actor(tmp.path())).unwrap();
        let a = client(&rec, "a");
        let (first, second) = two_pending_saves(&a);
        let (seen, free) = mpsc::channel::<bool>();
        let seen = Mutex::new(seen);
        let weak = Arc::downgrade(&rec);
        rec.on_unlocked_with(move || {
            let Some(rec) = weak.upgrade() else { return };
            let mut actor = rec.actor().unwrap();
            let g = actor
                .write_open(TreeId::Root, "f", &writer("other"), None)
                .unwrap();
            actor.page_writeback(g, 8, b"PP").unwrap();
            let _ = seen.lock().map(|s| s.send(true));
        });
        let mut guard = a.lock().unwrap();
        let h = guard.write_open("f", None).unwrap();
        assert_eq!(free.try_recv(), Ok(true), "the fold ran under the lock");
        assert_eq!(guard.read_open(h).unwrap().to_vec().unwrap(), b"AA00BB00PP");
        drop(guard);
        first.finish().unwrap();
        second.finish().unwrap();
    }

    /// A failed fold closes the write-open as a client's end closes an
    /// open: saved, unchanged, after the pending saves it would have
    /// folded, and never a failed save of its own.
    #[cfg(feature = "failpoints")]
    #[test]
    fn a_failed_fold_closes_the_write_open_after_the_saves_it_folded() {
        let tmp = tempfile::tempdir().unwrap();
        let rec = Recording::serve(new_actor(tmp.path())).unwrap();
        let a = client(&rec, "a");
        let (first, second) = two_pending_saves(&a);
        {
            let _fold = agentfs_failpoints::configure("tree.pending_fold=error").unwrap();
            assert!(a.lock().unwrap().write_open("f", None).is_err());
        }
        let metrics = rec.actor().unwrap().metrics();
        assert_eq!(
            (metrics.failed_saves, metrics.pending_saves),
            (0, 3),
            "the open is held behind both saves, not failed"
        );
        first.finish().unwrap();
        second.finish().unwrap();
        let actor = rec.actor().unwrap();
        assert_eq!(actor.metrics().pending_saves, 0);
        assert_eq!(actor.metrics().failed_saves, 0);
        assert_eq!(actor.read(TreeId::Root, "f").unwrap(), b"AA00BB00");
    }

    /// A client's end while its write-open folds with the lock released:
    /// the open is closed with the client's, and the write-open answers
    /// NotFound rather than hand out an open already closing. Also when an
    /// earlier open's close record could not be appended, which leaves the
    /// rest of the client's opens pending with no record.
    #[cfg(feature = "failpoints")]
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "a client's end, below the sessions that make one"
    )]
    fn a_client_end_during_a_write_opens_fold_answers_not_found() {
        for append_fails in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let rec = Recording::serve(new_actor(tmp.path())).unwrap();
            let a = client(&rec, "a");
            let (first, second) = two_pending_saves(&a);
            let older = a.lock().unwrap().write_open("g", Some(ATTRS)).unwrap();
            let by = rec.actor().unwrap().open_by(older).unwrap().1.clone();
            let weak = Arc::downgrade(&rec);
            rec.on_unlocked_with(move || {
                let Some(rec) = weak.upgrade() else { return };
                let _append = append_fails.then(|| {
                    agentfs_failpoints::configure("tree.wal_before_header=error").unwrap()
                });
                let ended = rec.actor().unwrap().close_writer(TreeId::Root, &by);
                assert_eq!(ended.is_err(), append_fails, "{ended:?}");
            });
            let late = a.lock().unwrap().write_open("f", None);
            assert!(matches!(late, Err(Error::NotFound)), "{late:?}");
            rec.on_unlocked_with(|| {});
            first.finish().unwrap();
            second.finish().unwrap();
            if append_fails {
                rec.actor()
                    .unwrap()
                    .mkdir(TreeId::Root, "d", ATTRS, &writer("w"))
                    .unwrap();
            }
            let actor = rec.actor().unwrap();
            assert_eq!(actor.metrics().pending_saves, 0);
            assert_eq!(actor.read(TreeId::Root, "f").unwrap(), b"AA00BB00");
        }
    }

    /// The actor stopping while the lock is released is the answer of the
    /// work's guard: the caller learns it before it uses what it read.
    #[test]
    fn a_stop_while_the_lock_is_released_is_the_answer() {
        let tmp = tempfile::tempdir().unwrap();
        let rec = Recording::serve(new_actor(tmp.path())).unwrap();
        let mut guard = rec.actor().unwrap();
        let ran = guard.unlocked(|| {
            rec.durability
                .fsync_failed(&std::io::Error::from_raw_os_error(libc::EIO));
        });
        assert!(matches!(ran, Err(Error::Stopped)), "{ran:?}");
    }

    /// A path truncate of a file its client has failed saves of reads no
    /// fold of them: a fold that would fail does not fail it, and the
    /// truncate lands after both saves.
    #[cfg(feature = "failpoints")]
    #[test]
    fn a_path_truncate_reads_no_fold_of_its_clients_saves() {
        let tmp = tempfile::tempdir().unwrap();
        let rec = Recording::serve(new_actor(tmp.path())).unwrap();
        let a = client(&rec, "a");
        let (first, second) = two_pending_saves(&a);
        {
            let _decide = agentfs_failpoints::configure("tree.close_decide=error").unwrap();
            assert!(first.finish().is_err());
        }
        // Dropped unfinished: failed too.
        drop(second);
        let metrics = rec.actor().unwrap().metrics();
        assert_eq!((metrics.failed_saves, metrics.pending_saves), (2, 2));
        {
            let _fold = agentfs_failpoints::configure("tree.pending_fold=error@*").unwrap();
            let truncated = a.lock().unwrap().truncate_path("f", 6).unwrap();
            assert!(matches!(truncated, PathStep::Done(())));
        }
        assert_eq!(
            rec.actor().unwrap().read(TreeId::Root, "f").unwrap(),
            b"AA00BB"
        );
    }
}
