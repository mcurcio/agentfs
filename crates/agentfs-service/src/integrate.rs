//! An integrator's change on a keyed fork (docs/library/service.md,
//! "Restores and reverts"): a revert or a patch is a real fork of the root
//! made at the commit it was written against, holding one Apply step written
//! by a client of the launcher `integrator`, landed by the ordinary fork
//! rules. The root's queue is taken until quiet first and after the Apply,
//! so the outcome is read before the call returns; a rerun after a kill
//! finds the fork by its key and finishes the job. The service wires; Trees,
//! the engine's step and the referee decide.
//!
//! R18 here rests on quiescence, not on one step: no client is bound while
//! an integration runs (a stopped volume, or a start before any view), so
//! nothing lands in the root between the quiet queue and the fork's Apply. A
//! caller beside bound writers must first make `create_at` and the Apply one
//! journal step.

use std::sync::{Arc, mpsc};

use agentfs_contracts::TreeId;
use agentfs_contracts::apply::Source;
use agentfs_contracts::caps::IntegratorCap;
use agentfs_contracts::clients::{
    Access, Binding, ClientError, ClientId, Clients as _, Consistency, Grant,
};
use agentfs_contracts::name::{ClientLabel, ForkKey};
use agentfs_contracts::paths::TreeName;
use agentfs_contracts::replication::CommitId;
use agentfs_contracts::trees::{ForkLookup as _, ForkPhase, TreeError, Trees as _};
use agentfs_engine::tree_actor::{
    self, Applied, ApplyPlan, ForkOutcome, PathStep, PlanError, Progress, Recording,
};

use crate::domains::Domains;
use crate::recover::reverted;

/// Where an integrator's change on a fork stands when the call returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Integrated {
    /// In the root, at `at` (its fast-forward or landing merge).
    Landed { at: CommitId },
    /// Lost whole to a later write of a line it writes: kept under
    /// `refs/collisions/root/<kept>`; `paths` are its collisions' paths.
    Lost {
        kept: CommitId,
        paths: Vec<TreeName>,
    },
    /// Recorded, its landing not decided: the root's take failed after the
    /// Apply (`failing`); the next start's takes decide it.
    Waiting { failing: bool },
    /// The plan wrote nothing (every entry already as it writes them): no
    /// Apply recorded, the fork ended.
    Unchanged,
}

/// The root's queue holds an entry whose take keeps failing: every later
/// entry waits behind it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the take of {entry} into {tree} keeps failing: {reason}")]
pub struct TakeFailing {
    pub tree: TreeId,
    /// The failing entry's queue ref.
    pub entry: String,
    pub reason: String,
}

/// An integration that did not run to an outcome.
#[derive(Debug, thiserror::Error)]
pub enum IntegrateError {
    /// Trees refused the fork's start: `base` is not on the root's line.
    #[error("commit {0} is not on the root's line")]
    NotOnLine(CommitId),
    /// The fork under `key` holds no Apply and has moved past its start (it
    /// took a sync of the root's later changes): an Apply written over it
    /// would land over those changes, so nothing is written and the fork is
    /// left open.
    #[error(
        "the fork {key} took the root's later changes before its change was written; \
         nothing was written"
    )]
    Moved { key: ForkKey },
    /// Another launcher's fork holds `key`: the integrator's keys
    /// (`revert/...`, `patch/...`) are its own, and nothing is written.
    #[error("the fork key {key} is another launcher's")]
    KeyTaken { key: ForkKey },
    /// The root's queue was failing before anything was recorded.
    #[error(transparent)]
    TakeFailing(#[from] TakeFailing),
    #[error(transparent)]
    Trees(TreeError),
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error(transparent)]
    Engine(#[from] tree_actor::Error),
}

impl Domains {
    /// Takes the root's queue until quiet ([`Domains::take_until_quiet`]),
    /// then the keyed fork `key` of the root made at `base`
    /// (`Trees::create_at`, as `by`): an open one found by the key, else
    /// made. While the fork holds no Apply (`Recording::outcome(fork, base)`
    /// is `Unwritten`; never "the fork's head is `base`": a start holding a
    /// lock is one agentfs commit past it), its one writer writes the Apply
    /// step of `plan` as `source`: the integrator's client on the fork whose
    /// view host died with a kill, rebound, else a new one labelled `writer`;
    /// only while the fork stands at its start (`Recording::at_start`):
    /// one that moved, a sync of the root taken in, is
    /// [`IntegrateError::Moved`], nothing written and the fork left open.
    /// A key another launcher's fork holds is
    /// [`IntegrateError::KeyTaken`], nothing written. Then the client
    /// detached, the key ended (the fork drops at the next settle; a live
    /// patch's fork is ended by the root's take that records its verdict,
    /// ledger R19.4), the root's queue taken until quiet again, and the outcome
    /// read. A key whose fork has ended answers that fork's outcome and
    /// records nothing; an ended fork that holds no Apply answers
    /// [`Integrated::Unchanged`] (its Apply wrote nothing). An integrator's
    /// fork's writer ends only here, after its Apply step returned, so an
    /// open fork that holds no Apply never has an ended writer.
    ///
    /// # Errors
    ///
    /// [`IntegrateError::TakeFailing`] when a root entry's take fails before
    /// anything is recorded; `NotOnLine`; Trees', Clients' and the engine's.
    pub fn integrate(
        &mut self,
        by: &IntegratorCap,
        writer: &ClientLabel,
        key: ForkKey,
        base: CommitId,
        plan: &ApplyPlan,
        source: &Source,
    ) -> Result<Integrated, IntegrateError> {
        self.take_until_quiet()?;
        self.adopt_ended();
        let recording = self.recording();
        let integrator = by.launch().launcher();
        if let Some(facts) = self.trees.get_mut().keyed(&key)
            && facts.created_by != *integrator
        {
            return Err(IntegrateError::KeyTaken { key });
        }
        let fork = match self.keyed(&key) {
            Some((fork, ForkPhase::Ended | ForkPhase::Dropped)) => {
                return Ok(answer(recording.outcome(fork, base)?));
            }
            Some((fork, ForkPhase::Open)) => fork,
            None => {
                let created = self
                    .trees
                    .get_mut()
                    .create_at(key.clone(), base, by, &self.at);
                self.dispatch();
                match created {
                    Ok(fork) => TreeId::from(fork),
                    Err(TreeError::NotOnLine(commit)) => {
                        return Err(IntegrateError::NotOnLine(commit));
                    }
                    Err(e) => return Err(IntegrateError::Trees(e)),
                }
            }
        };
        if recording.outcome(fork, base)? == ForkOutcome::Unwritten {
            // R18: an Apply is written only over the fork's start, never over
            // a sync of the root's later lines (rules ledger, R18).
            if !recording.at_start(fork, base)? {
                return Err(IntegrateError::Moved { key });
            }
            // An error from here on leaves the writer attached, as a kill
            // does: the fork's one writer claim outlives its client (C4),
            // so ending it would leave the fork unwritable; the next
            // integration of the key rebinds it and writes once.
            let binding = self.bind_writer(by, fork, writer)?;
            agentfs_failpoints::hit("service.integrate_attached").map_err(tree_actor::Error::Io)?;
            let applied = self.apply_through(&binding, plan, source)?;
            if let Applied::Recorded { .. } = applied {
                agentfs_failpoints::hit("service.integrate_applied")
                    .map_err(tree_actor::Error::Io)?;
            }
        }
        // A live patch's fork is ended by the root's take, in the one step
        // that records its verdict (R19.4): only its writer ends here.
        if matches!(source, Source::Patch { live: true, .. }) {
            self.end_writers(by, fork)?;
        } else {
            self.end_integration(by, &key, fork).map_err(|e| match e {
                Ended::Client(e) => IntegrateError::Client(e),
                Ended::Trees(e) => IntegrateError::Trees(e),
            })?;
        }
        let quiet = self.take_until_quiet();
        let outcome = recording.outcome(fork, base)?;
        Ok(match (quiet, outcome) {
            (Err(_), ForkOutcome::Waiting { .. }) => Integrated::Waiting { failing: true },
            (_, outcome) => answer(outcome),
        })
    }

    /// Takes until no take can land now: history settled
    /// (`Recording::settle`), then `Recording::progress` until it answers
    /// `Empty`, or `Waiting` (every entry left is held, or refused by the
    /// rules: nothing more lands before another event), with
    /// [`Domains::settle`] after each landing. Drives the takes itself
    /// whether or not a staged volume's take worker runs: the engine makes
    /// a volume's takes one at a time, whichever thread asks. Never waits on
    /// a timer, and never for `Empty` (a held root entry would keep it
    /// waiting for ever). A stopped actor ends it with `Ok`: the next call
    /// that records answers `Stopped`.
    ///
    /// # Errors
    ///
    /// [`TakeFailing`]: `progress` answered `Failed` while an entry of the
    /// root's queue is failing (`TakeFailures::failing`), naming it; nothing
    /// more is taken by this call. A failing entry of a fork's queue alone
    /// (a sync) is no error: it is logged where it is judged.
    pub fn take_until_quiet(&mut self) -> Result<(), TakeFailing> {
        let recording = self.recording();
        loop {
            // Every record so far built, so an entry not built yet is never
            // read as waiting. A stopped actor ends the loop: the next call
            // that records answers `Stopped`.
            if recording.settle().is_err() {
                return Ok(());
            }
            match recording.progress() {
                Ok(Progress::Landed) => self.settle(),
                Ok(Progress::Waiting | Progress::Empty) | Err(_) => return Ok(()),
                Ok(Progress::Failed) => {
                    return match root_failing(&recording) {
                        Some(failing) => Err(failing),
                        None => Ok(()),
                    };
                }
            }
        }
    }

    /// Finishes what a kill left of the integrator's work, from the keys
    /// and the rows alone, as `by`: each open fork keyed `revert/<C>` is
    /// finished as a rerun of that revert would (its plan
    /// `Recording::plan_revert(C)`), when it holds its Apply already or an
    /// integrator's client is still attached to it; one that holds no Apply
    /// and has no client is left open, for the next `revert C` to finish;
    /// one that holds no Apply and moved past its start has its client
    /// ended and is left open, for the next `revert C` to report.
    /// Then each integrator's client attached to the root (a restore's) is
    /// ended: a restore killed before its Apply wrote nothing, and one
    /// killed after it is recorded. A fork keyed `patch/...` is left to the
    /// next patch run, which plans it from the inbox. Called by `restore`
    /// and `revert` first, and by a mount and a host after the stage and
    /// before binding any view, so no integrator's client is left to block
    /// a drain. Answers each fork it finished with its outcome.
    ///
    /// # Errors
    ///
    /// As [`Domains::integrate`].
    pub fn finish_integrations(
        &mut self,
        by: &IntegratorCap,
    ) -> Result<Vec<(ForkKey, Integrated)>, IntegrateError> {
        let integrator = by.launch().launcher();
        let reverts: Vec<(TreeId, ForkKey, CommitId)> = {
            let trees = self.trees.get_mut();
            trees
                .live()
                .into_iter()
                .filter_map(|fork| trees.facts(fork))
                .filter(|facts| facts.phase == ForkPhase::Open && facts.created_by == *integrator)
                .filter_map(|facts| {
                    let key = facts.key?;
                    let commit = reverted(&key)?;
                    Some((TreeId::from(facts.fork), key, commit))
                })
                .collect()
        };
        let recording = self.recording();
        let mut finished = Vec::new();
        for (fork, key, commit) in reverts {
            let left = self.integrators_on(fork, by);
            let written = recording.outcome(fork, commit)? != ForkOutcome::Unwritten;
            if !written && left.is_empty() {
                continue;
            }
            // A moved fork is never written: its client is ended, and the
            // next `revert C` reports it.
            if !written && !recording.at_start(fork, commit)? {
                self.end_writers(by, fork)?;
                continue;
            }
            let plan = recording.plan_revert(commit).map_err(|e| match e {
                PlanError::Engine(e) => IntegrateError::Engine(e),
                // The plan was made once for this fork, from history that
                // does not change: only a changed engine refuses it now.
                PlanError::Refused(refused) => {
                    IntegrateError::Engine(tree_actor::Error::Io(std::io::Error::other(refused)))
                }
            })?;
            // The left client keeps its own label; a written fork attaches
            // no writer.
            let writer = match left.first() {
                Some(client) => client.label.clone(),
                None => ClientLabel::parse(FINISHER)
                    .expect("`revert` is a safe client label (ClientLabel::parse's rule)"),
            };
            let source = Source::Revert { commit };
            let integrated = self.integrate(by, &writer, key.clone(), commit, &plan, &source)?;
            finished.push((key, integrated));
        }
        self.end_writers(by, TreeId::Root)?;
        Ok(finished)
    }

    /// Trees takes in the forks a live patch's take ended in its own step
    /// (`TreesService::adopt_ended`), each with `ForkEnded` dispatched. A
    /// failure is logged: the next call asks again.
    pub(crate) fn adopt_ended(&mut self) {
        let adopted = self.trees.get_mut().adopt_ended();
        if let Err(e) = adopted {
            eprintln!("tree SettleFailed: {e}");
        }
        self.dispatch();
    }

    /// The volume served.
    pub(crate) fn recording(&self) -> Arc<Recording> {
        Arc::clone(self.sessions().recording())
    }

    /// The integrator's clients attached to `tree`, bound or not.
    fn integrators_on(&self, tree: TreeId, by: &IntegratorCap) -> Vec<ClientId> {
        let integrator = by.launch().launcher();
        self.clients()
            .attached(tree)
            .into_iter()
            .filter(|client| client.launcher == *integrator)
            .collect()
    }

    /// Every integrator's client on `tree` ended, its opens saved first.
    pub(crate) fn end_writers(
        &mut self,
        by: &IntegratorCap,
        tree: TreeId,
    ) -> Result<(), ClientError> {
        for client in self.integrators_on(tree, by) {
            let detached = self.clients().detach(&client, by.launch(), &self.at);
            self.dispatch();
            detached?;
        }
        Ok(())
    }

    /// The integrator's keyed fork `key` (`fork`) ended: its integrator's
    /// clients first ([`Domains::end_writers`]), so an ended fork never
    /// keeps one to block a drain; the fork drops at the next settle. The
    /// one way an integrator ends its key.
    pub(crate) fn end_integration(
        &mut self,
        by: &IntegratorCap,
        key: &ForkKey,
        fork: TreeId,
    ) -> Result<(), Ended> {
        self.adopt_ended();
        self.end_writers(by, fork).map_err(Ended::Client)?;
        let ended = self.trees.get_mut().end_keyed(key, by.launch(), &self.at);
        self.dispatch();
        ended.map_err(Ended::Trees)
    }

    /// The integrator's one read-write client on `tree`, on a new session:
    /// one left attached by a kill (its view host died with the process),
    /// rebound whatever its label, else a new one labelled `writer`.
    pub(crate) fn bind_writer(
        &mut self,
        by: &IntegratorCap,
        tree: TreeId,
        writer: &ClientLabel,
    ) -> Result<Binding, ClientError> {
        let session = self.sessions().open();
        let left = self
            .integrators_on(tree, by)
            .into_iter()
            .find_map(|client| {
                self.clients()
                    .resumable(by.launch(), tree, &client.label, Access::ReadWrite)
            });
        let bound = match left {
            Some(client) => self
                .clients()
                .rebind(&client, self.at.clone(), session, by.launch()),
            None => self.clients().attach(
                Grant::live_read_write(tree, Consistency::PerFile),
                writer.clone(),
                self.at.clone(),
                session,
                by.launch(),
            ),
        };
        self.dispatch();
        bound
    }

    /// `plan` written as one Apply step through `binding`'s session: a call
    /// refused while a save of a path it writes is in flight
    /// ([`PathStep::WaitFor`]) is retried once that save has landed or
    /// failed, as a view retries it.
    pub(crate) fn apply_through(
        &self,
        binding: &Binding,
        plan: &ApplyPlan,
        source: &Source,
    ) -> Result<Applied, tree_actor::Error> {
        let session = self
            .sessions()
            .session(binding.session)
            .ok_or(tree_actor::Error::NotFound)?;
        let mut refused = None;
        loop {
            let step = session.lock_retrying(refused)?.apply(plan, source)?;
            match step {
                PathStep::Done(applied) => return Ok(applied),
                PathStep::WaitFor(pending) => {
                    let (saved, landed) = mpsc::channel();
                    session.when_saved_then(
                        pending,
                        Box::new(move |result| {
                            // The receiver waits below until this runs.
                            let _ = saved.send(result);
                        }),
                    );
                    landed.recv().map_err(|_| tree_actor::Error::Stopped)??;
                    refused = Some(pending);
                }
            }
        }
    }
}

/// Whether `key` is one the integrator makes: a patch's
/// ([`agentfs_patches::fork_key`]) or a revert's ([`crate::revert_key`]).
pub(crate) fn integrators(key: &ForkKey) -> bool {
    crate::patches::patch_of(key).is_some() || reverted(key).is_some()
}

/// Why an integrator's key did not end.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Ended {
    #[error(transparent)]
    Client(ClientError),
    #[error(transparent)]
    Trees(TreeError),
}

/// The client label `finish_integrations` hands `integrate` for a fork whose
/// Apply is written: no writer is attached under it.
const FINISHER: &str = "revert";

/// The failing entry of the root's queue, if one is.
fn root_failing(recording: &Recording) -> Option<TakeFailing> {
    let actor = recording.actor().ok()?;
    let failing = actor.take_failures().failing();
    failing
        .into_iter()
        .find(|(_, tree, _)| *tree == TreeId::Root)
        .map(|(entry, tree, reason)| TakeFailing {
            tree,
            entry,
            reason,
        })
}

/// A fork's outcome as the caller reads it.
fn answer(outcome: ForkOutcome) -> Integrated {
    match outcome {
        ForkOutcome::Unwritten => Integrated::Unchanged,
        ForkOutcome::Waiting { failing } => Integrated::Waiting { failing },
        ForkOutcome::Landed { at } => Integrated::Landed { at },
        ForkOutcome::Lost { kept, paths } => Integrated::Lost { kept, paths },
    }
}
