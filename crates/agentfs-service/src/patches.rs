//! The patch queue's run on a tree volume (docs/patches.md,
//! docs/library/service.md): at a mount's or a host's boot, after the stage and
//! before any view is bound, and for `patch apply` on a stopped volume. The
//! inbox is fetched from the patch remote into `<state>/inbox.git`, the
//! root's queue taken until quiet when there is patch work (a run with
//! none takes nothing), then the Patches domain names each next
//! action: each patch it takes is an integrator's change on the keyed fork
//! `patch/<n>/<tip>` made at the patch's parent ([`Domains::integrate`]),
//! and each verdict is one row step on `refs/agentfs/patches`. The run
//! never fails a boot.

use std::path::Path;

use agentfs_contracts::TreeId;
use agentfs_contracts::apply::Source;
use agentfs_contracts::audit::Principal;
use agentfs_contracts::caps::IntegratorCap;
use agentfs_contracts::name::{ClientLabel, ForkKey, VolumeName};
use agentfs_contracts::patches::{
    HoldReason, InboxPatch, PatchAccept, PatchNumber, PatchesEvent, PatchesRow, QueueCounts,
    QueueStop, StopReason, Verdict,
};
use agentfs_contracts::ports::PatchStore as _;
use agentfs_contracts::replication::{CommitId, Prefix};
use agentfs_contracts::trees::{ForkLookup as _, ForkPhase, Trees as _};
use agentfs_engine::built_refs::BuiltRefs;
use agentfs_engine::inbox::InboxRepo;
use agentfs_engine::operator_settings::PatchSettings;
use agentfs_engine::patch_store::read_built;
use agentfs_engine::store::TreeStore;
use agentfs_engine::tree_actor::{ForkOutcome, PlanError, PlanRefusal};
use agentfs_patches::{Next, PatchRun, Take, counts, fork_key};
use agentfs_transport::program::{FetchedInbox, GitProgram};
use agentfs_transport::stop::PushStop;

use crate::domains::Domains;
use crate::error::ServiceError;
use crate::integrate::{IntegrateError, Integrated};

/// The label of the integrator's client that writes each patch's Apply.
const WRITER: &str = "patches";

/// What the run's fetch did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fetch {
    /// No patch remote, or `agentfs.patchFetchTimeout` off.
    Skipped,
    Fetched(FetchedInbox),
    /// Logged as `tree PatchFetchFailed`; the run went on with what the
    /// inbox held.
    Failed(String),
}

/// One run of the queue: the fetch, each verdict recorded, in order, and
/// where it stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueRun {
    pub fetch: Fetch,
    pub verdicts: Vec<(PatchNumber, Verdict)>,
    pub stopped: Option<QueueStop>,
    /// How the queue stands after the run (`agentfs_patches::counts` of
    /// the row and the inbox): what the patch gauges read.
    pub counts: QueueCounts,
}

impl QueueRun {
    /// Whether a patch is held or the run stopped: `patch apply` exits 1.
    pub fn held_or_stopped(&self) -> bool {
        self.stopped.is_some()
            || self
                .verdicts
                .iter()
                .any(|(_, verdict)| matches!(verdict, Verdict::Held { .. }))
    }
}

/// How the queue of the volume `volume` at `state` stands, read with no
/// lock and no volume opened (`patch status`): the Patches row
/// `history.git` holds (`read_built`, which trails the journal; empty
/// before any run) and its counts against what the inbox holds now.
///
/// # Errors
///
/// [`ServiceError::Patches`] for a row that cannot be read,
/// [`ServiceError::Inbox`] for an inbox that cannot be read.
pub fn queue_status(
    state: &Path,
    volume: &VolumeName,
) -> Result<(PatchesRow, QueueCounts), ServiceError> {
    let row = read_built(state)
        .map_err(ServiceError::Patches)?
        .map(|audited| audited.value)
        .unwrap_or_default();
    let inbox = match InboxRepo::open(state, &Prefix::of(volume))? {
        Some(inbox) => inbox.patches()?,
        None => Vec::new(),
    };
    let counts = counts(&row, &inbox);
    Ok((row, counts))
}

impl Domains {
    /// One run of the queue of the volume at `state` (the state area these
    /// domains opened: nothing ties the two) with `settings`, as the
    /// integrator `by`: [`Domains::finish_integrations`], the fetch, the
    /// root's queue taken until quiet when the run has patch work (a
    /// failing take stops the run, `failed`; a run with none takes nothing),
    /// then each action the Patches domain names, each verdict recorded
    /// before the next is asked.
    ///
    /// # Errors
    ///
    /// [`ServiceError`] only for a row that could not be read or recorded,
    /// or an inbox that could not be opened; every other failure is the
    /// run's stop, recorded.
    pub fn run_patches(
        &mut self,
        by: &IntegratorCap,
        state: &Path,
        settings: &PatchSettings,
    ) -> Result<QueueRun, ServiceError> {
        let recording = self.recording();
        let store = TreeStore::new(std::sync::Arc::clone(&recording));
        let row = store
            .load()
            .map_err(ServiceError::Patches)?
            .map(|audited| audited.value)
            .unwrap_or_default();
        let finished = self.finish_integrations(by).map(drop);
        let prefix = Prefix::of(
            &recording
                .actor()
                .map_err(|_| ServiceError::Patches(agentfs_contracts::ports::StoreError::Stopped))?
                .identity()
                .name,
        );
        let inbox = InboxRepo::ensure(state, &prefix)?;
        let fetch = fetch(&recording, state, &inbox, settings);
        let patches = inbox.patches()?;
        let mut run = Recorder {
            run: PatchRun::new(row, patches.clone(), settings.accept),
            store,
            by: Principal::Launcher(by.launch().launcher().clone()),
            verdicts: Vec::new(),
            stopped: None,
        };
        // A run with no patch work takes nothing: a boot with an empty inbox
        // changes no view. Patches are planned against settled trees.
        let idle = self.open_patch_forks(by).is_empty()
            && matches!(run.run.clone().next_action(), Next::Done);
        let failed = finished
            .map_err(|e| format!("finishing an integration a kill left: {e}"))
            .and_then(|()| {
                if idle {
                    return Ok(());
                }
                self.take_until_quiet()
                    .map_err(|failing| format!("the root's queue: {failing}"))
            });
        if let Err(detail) = failed {
            let at = first_queued(&run.run, &patches);
            run.stop(
                &self.at,
                QueueStop {
                    at,
                    reason: StopReason::Failed { detail },
                },
            )?;
            return Ok(run.finish(fetch, &patches));
        }
        // Each patch fork a kill left open is finished first, from its key
        // alone: its tip read by id, whether or not the inbox still names it.
        for (number, tip) in self.open_patch_forks(by) {
            let patch = match inbox.read_patch(number, tip) {
                Ok(patch) => patch,
                Err(e) => {
                    let detail = format!("reading patch {number} at {tip}: {e}");
                    run.stop(&self.at, failed_at(number, detail))?;
                    return Ok(run.finish(fetch, &patches));
                }
            };
            // An invariant: a patch is taken only at its base, so a fork
            // keyed by its tip names a tip with one.
            let Some(base) = patch.base else {
                let detail = format!("patch {number} at {tip} has no parent");
                run.stop(&self.at, failed_at(number, detail))?;
                return Ok(run.finish(fetch, &patches));
            };
            let take = Take {
                number,
                tip,
                base,
                key: fork_key(number, tip),
                author: patch.author.clone(),
            };
            // A fork that holds no Apply has decided nothing: the producer's
            // move of its ref, and the accept gate, win over finishing it.
            if let Some((fork, _)) = self.keyed(&take.key) {
                let unwritten = match recording.outcome(fork, base) {
                    Ok(outcome) => outcome == ForkOutcome::Unwritten,
                    Err(e) => {
                        let detail = format!("reading patch {number}'s outcome: {e}");
                        run.stop(&self.at, failed_at(number, detail))?;
                        return Ok(run.finish(fetch, &patches));
                    }
                };
                let queued = patches.iter().any(|p| p.number == number && p.tip == tip);
                if unwritten && !queued {
                    if let Err(e) = self.end_integration(by, &take.key, fork) {
                        let detail = format!("ending {}: {e}", take.key);
                        run.stop(&self.at, failed_at(number, detail))?;
                        return Ok(run.finish(fetch, &patches));
                    }
                    continue;
                }
                if unwritten && settings.accept != PatchAccept::CleanMerge {
                    continue;
                }
            }
            match self.take(by, &inbox, &patch, &take) {
                Ok(verdict) => run.judged(&self.at, number, tip, verdict)?,
                Err(stop) => {
                    run.stop(&self.at, stop)?;
                    return Ok(run.finish(fetch, &patches));
                }
            }
        }
        // A patch fork that ended without its verdict on the row (a kill
        // after its landing and before the row step) is judged from its
        // outcome first, so a moved or skipped ref meets a patch already
        // landed or held, never a second change.
        for (fork, number, tip) in self.ended_patch_forks(by) {
            let record = run.run.row().patches.get(&number);
            if record.is_some_and(|r| matches!(r.verdict, Verdict::Landed { .. }) || r.tip == tip) {
                continue;
            }
            let base = match inbox.read_patch(number, tip) {
                Ok(InboxPatch {
                    base: Some(base), ..
                }) => base,
                // Never taken: a fork is made only at a patch's base.
                Ok(_) => continue,
                Err(e) => {
                    let detail = format!("reading patch {number} at {tip}: {e}");
                    run.stop(&self.at, failed_at(number, detail))?;
                    return Ok(run.finish(fetch, &patches));
                }
            };
            let verdict = match recording.outcome(fork, base) {
                Ok(ForkOutcome::Landed { at }) => Verdict::Landed { at },
                Ok(ForkOutcome::Lost { paths, .. }) if record.is_none() => Verdict::Held {
                    reason: HoldReason::Conflict,
                    paths,
                },
                // Unwritten, waiting, or lost behind a later verdict: the
                // walk decides it as before.
                Ok(_) => continue,
                Err(e) => {
                    let detail = format!("reading patch {number}'s outcome: {e}");
                    run.stop(&self.at, failed_at(number, detail))?;
                    return Ok(run.finish(fetch, &patches));
                }
            };
            run.judged(&self.at, number, tip, verdict)?;
        }
        loop {
            match run.run.next_action() {
                Next::Take(take) => {
                    let Some(patch) = patches.iter().find(|p| p.number == take.number) else {
                        // An invariant: the run takes only the inbox's patches.
                        let detail = "a patch the inbox does not hold".to_owned();
                        run.stop(&self.at, failed_at(take.number, detail))?;
                        break;
                    };
                    match self.take(by, &inbox, patch, &take) {
                        Ok(verdict) => run.judged(&self.at, take.number, take.tip, verdict)?,
                        Err(stop) => {
                            run.stop(&self.at, stop)?;
                            break;
                        }
                    }
                }
                Next::Decide {
                    number,
                    tip,
                    verdict,
                } => run.judged(&self.at, number, tip, verdict)?,
                Next::Stop(stop) => {
                    run.stop(&self.at, stop)?;
                    break;
                }
                Next::Done => {
                    run.cleared(&self.at)?;
                    break;
                }
            }
        }
        Ok(run.finish(fetch, &patches))
    }

    /// The patch and tip of each open fork the integrator keyed
    /// `patch/<n>/<tip>`: what a kill left of a patch run.
    fn open_patch_forks(&self, by: &IntegratorCap) -> Vec<(PatchNumber, CommitId)> {
        let integrator = by.launch().launcher();
        let trees = self.trees.get_mut();
        trees
            .live()
            .into_iter()
            .filter_map(|fork| trees.facts(fork))
            .filter(|facts| facts.phase == ForkPhase::Open && facts.created_by == *integrator)
            .filter_map(|facts| patch_of(facts.key.as_ref()?))
            .collect()
    }

    /// The fork, patch and tip of each ended or dropped fork the integrator
    /// keyed `patch/<n>/<tip>`, by number.
    fn ended_patch_forks(&self, by: &IntegratorCap) -> Vec<(TreeId, PatchNumber, CommitId)> {
        let integrator = by.launch().launcher();
        let trees = self.trees.get_mut();
        let mut ended: Vec<_> = trees
            .all()
            .filter(|facts| facts.phase != ForkPhase::Open && facts.created_by == *integrator)
            .filter_map(|facts| {
                let (number, tip) = patch_of(facts.key.as_ref()?)?;
                Some((TreeId::from(facts.fork), number, tip))
            })
            .collect();
        ended.sort_by_key(|(_, number, _)| *number);
        ended
    }

    /// One patch taken: its plan from the inbox, then
    /// [`Domains::integrate`] under its key at its base. Its verdict, or the
    /// run's stop.
    fn take(
        &mut self,
        by: &IntegratorCap,
        inbox: &InboxRepo,
        patch: &InboxPatch,
        take: &Take,
    ) -> Result<Verdict, QueueStop> {
        let failed = |detail: String| failed_at(take.number, detail);
        let plan = match inbox.plan(patch, &self.recording()) {
            Ok(plan) => plan,
            Err(PlanError::Refused(refused)) => return Ok(refused_verdict(refused)),
            Err(PlanError::Engine(e)) => {
                return Err(failed(format!("planning patch {}: {e}", take.number)));
            }
        };
        let source = Source::Patch {
            number: take.number,
            tip: take.tip,
            author: take.author.clone(),
        };
        let writer = ClientLabel::parse(WRITER)
            .expect("`patches` is a safe client label (ClientLabel::parse's rule)");
        let integrated = self.integrate(by, &writer, take.key.clone(), take.base, &plan, &source);
        // A kill after the patch's fork ended, before its verdict's row step.
        agentfs_failpoints::hit("service.patch_integrated")
            .map_err(|e| failed(format!("patch {}: {e}", take.number)))?;
        match integrated {
            Ok(Integrated::Landed { at }) => Ok(Verdict::Landed { at }),
            Ok(Integrated::Lost { paths, .. }) => Ok(Verdict::Held {
                reason: HoldReason::Conflict,
                paths,
            }),
            Ok(Integrated::Unchanged) => Ok(Verdict::Skipped),
            Ok(Integrated::Waiting { failing: true }) => Err(failed(format!(
                "patch {} is recorded and its landing waits on a failing take of the root",
                take.number
            ))),
            Ok(Integrated::Waiting { failing: false }) => Err(failed(format!(
                "patch {} is recorded and its landing is not decided yet",
                take.number
            ))),
            Err(IntegrateError::NotOnLine(_)) => Ok(Verdict::Held {
                reason: HoldReason::ParentNotInHistory,
                paths: Vec::new(),
            }),
            // The fork took the root's later lines before its Apply: nothing
            // is written, the key is ended (a replaced tip is a new key) and
            // the patch is held as a conflict, for its producer to replace.
            Err(IntegrateError::Moved { key }) => {
                if let Some((fork, _)) = self.keyed(&key) {
                    self.end_integration(by, &key, fork)
                        .map_err(|e| failed(format!("ending {key}: {e}")))?;
                }
                Ok(Verdict::Held {
                    reason: HoldReason::Conflict,
                    paths: Vec::new(),
                })
            }
            Err(e) => Err(failed(format!("integrating patch {}: {e}", take.number))),
        }
    }
}

/// The run's verdicts and stop, each recorded on the row before the next
/// action is asked.
struct Recorder {
    run: PatchRun,
    store: TreeStore,
    by: Principal,
    verdicts: Vec<(PatchNumber, Verdict)>,
    stopped: Option<QueueStop>,
}

impl Recorder {
    fn judged(
        &mut self,
        at: &agentfs_contracts::pod::PodContext,
        number: PatchNumber,
        tip: CommitId,
        verdict: Verdict,
    ) -> Result<(), ServiceError> {
        let (row, event) = self.run.judged(number, tip, verdict.clone());
        if let Some(row) = row {
            self.record(at, row, &event)?;
        }
        report(&event);
        self.verdicts.push((number, verdict));
        Ok(())
    }

    /// The row's stop cleared, for a run that reached its end with none.
    fn cleared(&mut self, at: &agentfs_contracts::pod::PodContext) -> Result<(), ServiceError> {
        if let Some((row, event)) = self.run.cleared() {
            self.record(at, row, &event)?;
        }
        Ok(())
    }

    fn stop(
        &mut self,
        at: &agentfs_contracts::pod::PodContext,
        stop: QueueStop,
    ) -> Result<(), ServiceError> {
        if let Some((row, event)) = self.run.stopped(stop.clone()) {
            self.record(at, row, &event)?;
        }
        report(&PatchesEvent::QueueStopped(stop.clone()));
        self.stopped = Some(stop);
        Ok(())
    }

    fn record(
        &mut self,
        at: &agentfs_contracts::pod::PodContext,
        row: PatchesRow,
        event: &PatchesEvent,
    ) -> Result<(), ServiceError> {
        self.store
            .record(row, event, &self.by, at)
            .map(drop)
            .map_err(ServiceError::Patches)
    }

    fn finish(self, fetch: Fetch, inbox: &[InboxPatch]) -> QueueRun {
        QueueRun {
            fetch,
            counts: counts(self.run.row(), inbox),
            verdicts: self.verdicts,
            stopped: self.stopped,
        }
    }
}

/// The line each held patch and each stop logs (docs/telemetry.md):
/// `tree PatchHeld`, `tree PatchBlocked`.
fn report(event: &PatchesEvent) {
    match event {
        PatchesEvent::PatchJudged {
            number,
            tip,
            verdict: Verdict::Held { reason, paths },
        } => {
            let paths: Vec<&str> = paths.iter().map(|path| path.as_str()).collect();
            eprintln!(
                "tree PatchHeld: patch={number} tip={tip} reason={}{}",
                reason.as_str(),
                if paths.is_empty() {
                    String::new()
                } else {
                    format!(" paths={}", paths.join(","))
                }
            );
        }
        PatchesEvent::QueueStopped(QueueStop { at, reason }) => match reason {
            StopReason::Gap => eprintln!("tree PatchBlocked: patch={at} reason=gap"),
            StopReason::Failed { detail } => {
                eprintln!("tree PatchBlocked: patch={at} reason=failed: {detail}");
            }
        },
        PatchesEvent::PatchJudged { .. } | PatchesEvent::QueueCleared => {}
    }
}

/// The fetch of the inbox from the patch remote within its timeout:
/// skipped with no patch remote or with the fetch off; a failure logged
/// (`tree PatchFetchFailed`), and the run goes on with what the inbox holds.
fn fetch(
    recording: &agentfs_engine::tree_actor::Recording,
    state: &Path,
    inbox: &InboxRepo,
    settings: &PatchSettings,
) -> Fetch {
    let (Some(spec), Some(timeout)) = (&settings.remote, settings.fetch_timeout) else {
        return Fetch::Skipped;
    };
    // A kept repository of its own: a mirror of the same remote may be
    // running.
    let kept = state
        .join("replication")
        .join("patches")
        .join(format!("{}.git", spec.name));
    let fetched = GitProgram::bind(
        spec,
        &kept,
        &BuiltRefs::new(recording).store(),
        std::sync::Arc::new(PushStop::default()),
    )
    .map_err(|e| e.to_string())
    .and_then(|mut remote| {
        remote
            .fetch_inbox(inbox.path(), inbox.prefix(), timeout)
            .map_err(|e| e.to_string())
    });
    match fetched {
        Ok(fetched) => Fetch::Fetched(fetched),
        Err(message) => {
            eprintln!(
                "tree PatchFetchFailed: remote={}: {message}; the queue runs with what the inbox holds",
                spec.name
            );
            Fetch::Failed(message)
        }
    }
}

/// A stop `failed` at `number`.
fn failed_at(number: PatchNumber, detail: String) -> QueueStop {
    QueueStop {
        at: number,
        reason: StopReason::Failed { detail },
    }
}

/// Where a run that failed before its walk stops: at the patch its walk
/// would act on first, else the number after the inbox's last.
fn first_queued(run: &PatchRun, inbox: &[InboxPatch]) -> PatchNumber {
    match run.clone().next_action() {
        Next::Take(take) => take.number,
        Next::Decide { number, .. } => number,
        Next::Stop(stop) => stop.at,
        Next::Done => inbox
            .iter()
            .map(|patch| patch.number)
            .max()
            .and_then(|last| PatchNumber::new(last.get() + 1))
            .unwrap_or(PatchNumber::FIRST),
    }
}

/// A plan the volume's rules refuse, as its patch's verdict: off the
/// root's line `parent_not_in_history`, else `unsupported`, naming the path.
fn refused_verdict(refused: PlanRefusal) -> Verdict {
    let held = |reason, paths| Verdict::Held { reason, paths };
    match refused {
        PlanRefusal::NotOnLine(_) | PlanRefusal::UnknownCommit(_) => {
            held(HoldReason::ParentNotInHistory, Vec::new())
        }
        PlanRefusal::Untracked(path)
        | PlanRefusal::GroupMember(path)
        | PlanRefusal::NestedObjects(path)
        | PlanRefusal::NotADirectory(path)
        | PlanRefusal::NothingAt(path) => held(HoldReason::Unsupported, vec![path]),
        PlanRefusal::RootCommit | PlanRefusal::RevertsNothing => {
            held(HoldReason::Unsupported, Vec::new())
        }
    }
}

/// The patch number and tip a patch fork's key names; none for any other
/// key. [`fork_key`] is the format's one home: a key is a patch's only when
/// it spells back the same.
pub(crate) fn patch_of(key: &ForkKey) -> Option<(PatchNumber, CommitId)> {
    let (number, tip) = key.as_str().strip_prefix("patch/")?.split_once('/')?;
    let number: PatchNumber = number.parse().ok()?;
    let tip: CommitId = tip.parse().ok()?;
    (fork_key(number, tip) == *key).then_some((number, tip))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_patch_forks_key_names_its_number_and_tip() {
        let number = PatchNumber::new(12).unwrap();
        let tip = CommitId::from_bytes([0xAB; 20]);
        assert_eq!(patch_of(&fork_key(number, tip)), Some((number, tip)));
        for other in [
            "patch/12/ab",
            "revert/abababababababababababababababababababab",
            "patch/x/y",
        ] {
            assert_eq!(patch_of(&ForkKey::parse(other).unwrap()), None, "{other}");
        }
    }
}
