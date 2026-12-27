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
use std::sync::Arc;
use std::time::Duration;

use agentfs_contracts::TreeId;
use agentfs_contracts::apply::Source;
use agentfs_contracts::audit::Principal;
use agentfs_contracts::caps::IntegratorCap;
use agentfs_contracts::name::{ClientLabel, ForkKey, VolumeName};
use agentfs_contracts::patches::{
    HoldReason, InboxPatch, PatchAccept, PatchNumber, PatchesEvent, PatchesRow, QueueCounts,
    QueueStop, StopReason, Verdict,
};
use agentfs_contracts::paths::TreeName;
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

/// How far a start's fetch may hold it, beyond the operator's settings.
#[derive(Debug, Clone, Default)]
pub struct FetchHold {
    /// How long the fetch may take in all, the patches' transfer included;
    /// `None`: a patch of any size is waited for. Set for a volume no remote
    /// may keep from starting.
    pub within: Option<Duration>,
    /// Cancels the fetch at once.
    pub stop: Arc<PushStop>,
}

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
    /// A live run that reached an at-start patch (ledger R19.3): the first
    /// live patch waiting behind it, and the at-start patch's number. What
    /// `PatchWaiting` and `agentfs.patch.live_waiting` read.
    pub waiting: Option<(PatchNumber, PatchNumber)>,
    /// A live run that ended at a live patch whose take is in flight (it
    /// waits for a write-open of its files to close): the take worker
    /// records its verdict, and the next live run goes on past it.
    pub in_flight: Option<PatchNumber>,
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

/// The inbox of the volume `recording` serves, at `state`, fetched from its
/// patch remote by `settings` (docs/patches.md, "Live patches"), apart from
/// any run: a served volume fetches on a thread of its own, so its loop is
/// never held by the remote, then runs the queue live with no fetch. A
/// failed fetch is logged (`tree PatchFetchFailed`) and answered. The
/// host's stop cancels it through `hold`, which kills it at once.
///
/// # Errors
///
/// The actor stopped, or the inbox could not be made.
pub fn fetch_inbox(
    recording: &agentfs_engine::tree_actor::Recording,
    state: &Path,
    settings: &PatchSettings,
    hold: &FetchHold,
) -> Result<Fetch, ServiceError> {
    let prefix = Prefix::of(
        &recording
            .actor()
            .map_err(|_| ServiceError::Patches(agentfs_contracts::ports::StoreError::Stopped))?
            .identity()
            .name,
    );
    let inbox = InboxRepo::ensure(state, &prefix)?;
    Ok(fetch(recording, state, &inbox, settings, hold))
}

/// Which run of the queue: a start's, with nothing attached, or a live run
/// while the volume serves (ledger R19.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Start,
    /// `fetch`: fetch the inbox first (an inbox change); without, a run
    /// again after a take (a live patch's take that was in flight).
    Live {
        fetch: bool,
    },
}

impl Domains {
    /// The live run of the queue of the served volume at `state` (ledger R19,
    /// docs/patches.md, "Live patches"): the inbox fetched when `fetch`,
    /// then live patches judged in number order, each taken as a keyed fork
    /// made at its parent whose landing the root's take lands only as a
    /// fast-forward, or holds `moved`, its verdict in the take's own step.
    /// It stops at the first at-start patch it has not judged
    /// ([`QueueRun::waiting`], nothing recorded), and at a live patch whose
    /// take waits for an open file ([`QueueRun::in_flight`]). It finishes no
    /// integration a kill left. Each patch's integration takes the root's
    /// queue until quiet on the calling thread ([`Domains::take_until_quiet`],
    /// beside the take worker), which never waits on an open file: a take
    /// one holds leaves the patch in flight, for the take worker to decide.
    ///
    /// # Errors
    ///
    /// As [`Domains::run_patches`].
    pub fn run_patches_live(
        &mut self,
        by: &IntegratorCap,
        state: &Path,
        settings: &PatchSettings,
        fetch: bool,
    ) -> Result<QueueRun, ServiceError> {
        self.run_queue(
            by,
            state,
            settings,
            Mode::Live { fetch },
            &FetchHold::default(),
        )
    }

    /// One run of the queue of the volume at `state` (the state area these
    /// domains opened: nothing ties the two) with `settings`, as the
    /// integrator `by`: [`Domains::finish_integrations`], the fetch within `hold`, the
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
        hold: &FetchHold,
    ) -> Result<QueueRun, ServiceError> {
        self.run_queue(by, state, settings, Mode::Start, hold)
    }

    fn run_queue(
        &mut self,
        by: &IntegratorCap,
        state: &Path,
        settings: &PatchSettings,
        mode: Mode,
        hold: &FetchHold,
    ) -> Result<QueueRun, ServiceError> {
        let start = mode == Mode::Start;
        // The forks a live patch's take ended in its own step (R19.4), as
        // the store holds them, before any open fork is read.
        self.adopt_ended();
        let recording = self.recording();
        let store = TreeStore::new(std::sync::Arc::clone(&recording));
        let row = store
            .load()
            .map_err(ServiceError::Patches)?
            .map(|audited| audited.value)
            .unwrap_or_default();
        let finished = if start {
            self.finish_integrations(by).map(drop)
        } else {
            Ok(())
        };
        let prefix = Prefix::of(
            &recording
                .actor()
                .map_err(|_| ServiceError::Patches(agentfs_contracts::ports::StoreError::Stopped))?
                .identity()
                .name,
        );
        let inbox = InboxRepo::ensure(state, &prefix)?;
        let fetch = match mode {
            Mode::Live { fetch: false } => Fetch::Skipped,
            _ => fetch(&recording, state, &inbox, settings, hold),
        };
        let patches = inbox.patches()?;
        let mut run = Recorder {
            run: if start {
                PatchRun::new(row, patches.clone(), settings.accept)
            } else {
                PatchRun::live(row, patches.clone(), settings.accept)
            },
            store,
            recording: std::sync::Arc::clone(&recording),
            by: Principal::Launcher(by.launch().launcher().clone()),
            verdicts: Vec::new(),
            stopped: None,
            waiting: None,
            in_flight: None,
        };
        // A run with no patch work takes nothing: a boot with an empty inbox
        // changes no view. Patches are planned against settled trees. A live
        // run takes nothing before its first patch: each patch's integration
        // takes the root's queue until quiet.
        let idle = !start
            || (self.open_patch_forks(by).is_empty()
                && matches!(run.run.clone().next_action(), Next::Done));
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
        let left = if start {
            self.open_patch_forks(by)
        } else {
            Vec::new()
        };
        for (number, tip) in left {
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
                live: patch.live,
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
            match self.take(by, &inbox, &patch, &take, settings.live) {
                Ok(taken) => run.taken(&self.at, number, tip, taken)?,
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
                Ok(ForkOutcome::Lost { paths, .. }) if record.is_none() => {
                    held(HoldReason::Conflict, paths)
                }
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
                    match self.take(by, &inbox, patch, &take, settings.live) {
                        Ok(Taken::InFlight) => {
                            run.in_flight = Some(take.number);
                            break;
                        }
                        Ok(taken) => run.taken(&self.at, take.number, take.tip, taken)?,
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
                Next::AtStart { at, waiting } => {
                    if let Some(waiting) = waiting {
                        eprintln!("tree PatchWaiting: patch={waiting} behind={at} reason=at_start");
                        run.waiting = Some((waiting, at));
                    }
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
        live_allowed: bool,
    ) -> Result<Taken, QueueStop> {
        let failed = |detail: String| failed_at(take.number, detail);
        let recording = self.recording();
        if take.live {
            // An earlier tip of the number still in flight (its fork open,
            // its landing queued) is decided first: this tip waits, so the
            // number is judged once (patches.md, "Live patches").
            if self
                .open_patch_forks(by)
                .iter()
                .any(|(number, tip)| *number == take.number && *tip != take.tip)
            {
                return Ok(Taken::InFlight);
            }
            if self.keyed(&take.key).is_none() {
                // A volume whose operator settings take no live patch holds
                // it, nothing written (`agentfs.livePatches`).
                if !live_allowed {
                    return Ok(Taken::Verdict(held(HoldReason::NotLive, Vec::new())));
                }
                // R19: a live patch whose parent is not the root's head is
                // held `moved` with no fork: the head only moves on, so its
                // take could find nothing else, and nothing is written. Its
                // fork, once made, is the root's take's to judge.
                let head = recording
                    .head_commit(TreeId::Root)
                    .map_err(|e| failed(format!("reading the root's head: {e}")))?;
                if head != take.base {
                    return Ok(Taken::Verdict(moved(head)));
                }
            }
        }
        let taken = self.integrate_patch(by, inbox, patch, take)?;
        // A live patch's take recorded its verdict in its own step (R19.4):
        // read back from the row, never recorded again.
        if take.live {
            let row = TreeStore::new(std::sync::Arc::clone(&recording))
                .load()
                .map_err(|e| failed(format!("reading the patch queue's row: {e}")))?;
            if let Some(record) = row.and_then(|row| row.value.patches.get(&take.number).cloned())
                && record.tip == take.tip
            {
                return Ok(Taken::Recorded(record.verdict));
            }
            if let Taken::Verdict(Verdict::Held {
                reason: HoldReason::Moved,
                ..
            }) = &taken
            {
                return Ok(taken);
            }
            // Its take waits for an open file: in flight, the take worker
            // records its verdict.
            if matches!(taken, Taken::InFlight) {
                return Ok(taken);
            }
        }
        match taken {
            Taken::InFlight => Err(failed(format!(
                "patch {} is recorded and its landing is not decided yet",
                take.number
            ))),
            other => Ok(other),
        }
    }

    /// [`Domains::take`]'s integration of one patch: its plan, then
    /// [`Domains::integrate`] under its key at its base.
    fn integrate_patch(
        &mut self,
        by: &IntegratorCap,
        inbox: &InboxRepo,
        patch: &InboxPatch,
        take: &Take,
    ) -> Result<Taken, QueueStop> {
        let failed = |detail: String| failed_at(take.number, detail);
        let plan = match inbox.plan(patch, &self.recording()) {
            Ok(plan) => plan,
            Err(PlanError::Refused(refused)) => {
                return Ok(Taken::Verdict(refused_verdict(refused)));
            }
            Err(PlanError::Engine(e)) => {
                return Err(failed(format!("planning patch {}: {e}", take.number)));
            }
        };
        let source = Source::Patch {
            number: take.number,
            tip: take.tip,
            author: take.author.clone(),
            live: take.live,
        };
        let writer = ClientLabel::parse(WRITER)
            .expect("`patches` is a safe client label (ClientLabel::parse's rule)");
        let integrated = self.integrate(by, &writer, take.key.clone(), take.base, &plan, &source);
        // A kill after the patch's fork ended, before its verdict's row step.
        agentfs_failpoints::hit("service.patch_integrated")
            .map_err(|e| failed(format!("patch {}: {e}", take.number)))?;
        let verdict = match integrated {
            Ok(Integrated::Landed { at }) => Verdict::Landed { at },
            Ok(Integrated::Lost { paths, .. }) => held(HoldReason::Conflict, paths),
            Ok(Integrated::Unchanged) => Verdict::Skipped,
            Ok(Integrated::Waiting { failing: true }) => {
                return Err(failed(format!(
                    "patch {} is recorded and its landing waits on a failing take of the root",
                    take.number
                )));
            }
            Ok(Integrated::Waiting { failing: false }) => return Ok(Taken::InFlight),
            Err(IntegrateError::NotOnLine(_)) => held(HoldReason::ParentNotInHistory, Vec::new()),
            // The fork took the root's later lines before its Apply: nothing
            // is written, the key is ended (a replaced tip is a new key) and
            // the patch is held, for its producer to replace: a live patch
            // `moved` (the root left its parent), any other as a conflict.
            Err(IntegrateError::Moved { key }) => {
                if let Some((fork, _)) = self.keyed(&key) {
                    self.end_integration(by, &key, fork)
                        .map_err(|e| failed(format!("ending {key}: {e}")))?;
                }
                if take.live {
                    let head = self
                        .recording()
                        .head_commit(TreeId::Root)
                        .map_err(|e| failed(format!("reading the root's head: {e}")))?;
                    moved(head)
                } else {
                    held(HoldReason::Conflict, Vec::new())
                }
            }
            Err(e) => return Err(failed(format!("integrating patch {}: {e}", take.number))),
        };
        Ok(Taken::Verdict(verdict))
    }
}

/// What one patch's take came to.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Taken {
    /// Its verdict, for the run to record in a row step.
    Verdict(Verdict),
    /// Its verdict, recorded already in its take's own step (a live patch,
    /// ledger R19.4).
    Recorded(Verdict),
    /// Its landing is not decided yet: a live patch's take waits for an
    /// open file. The take worker records its verdict.
    InFlight,
}

/// A hold for `reason` naming `paths`.
fn held(reason: HoldReason, paths: Vec<TreeName>) -> Verdict {
    Verdict::Held {
        reason,
        paths,
        head: None,
    }
}

/// A live patch's `moved` hold the run records itself, counted with the
/// takes' (`agentfs.patch.live_verdicts`).
fn count_moved(
    recording: &agentfs_engine::tree_actor::Recording,
    number: PatchNumber,
    tip: CommitId,
    head: CommitId,
) {
    if let Ok(actor) = recording.actor() {
        actor.live_verdicts().count(
            agentfs_engine::tree_actor::LivePatch { number, tip },
            &agentfs_engine::tree_actor::LiveOutcome::Moved { head },
        );
    }
}

/// A live patch held `moved`, the root's head found being `head`.
fn moved(head: CommitId) -> Verdict {
    Verdict::Held {
        reason: HoldReason::Moved,
        paths: Vec::new(),
        head: Some(head),
    }
}

/// The run's verdicts and stop, each recorded on the row before the next
/// action is asked.
struct Recorder {
    run: PatchRun,
    store: TreeStore,
    recording: std::sync::Arc<agentfs_engine::tree_actor::Recording>,
    by: Principal,
    verdicts: Vec<(PatchNumber, Verdict)>,
    stopped: Option<QueueStop>,
    waiting: Option<(PatchNumber, PatchNumber)>,
    in_flight: Option<PatchNumber>,
}

impl Recorder {
    /// A take's verdict: recorded in a row step, or folded in when its take
    /// recorded it. An in-flight take records nothing.
    fn taken(
        &mut self,
        at: &agentfs_contracts::pod::PodContext,
        number: PatchNumber,
        tip: CommitId,
        taken: Taken,
    ) -> Result<(), ServiceError> {
        match taken {
            Taken::Verdict(verdict) => self.judged(at, number, tip, verdict),
            Taken::Recorded(verdict) => {
                let event = self.run.recorded(number, tip, verdict.clone());
                report(&event);
                self.verdicts.push((number, verdict));
                Ok(())
            }
            Taken::InFlight => {
                self.in_flight = Some(number);
                Ok(())
            }
        }
    }

    fn judged(
        &mut self,
        at: &agentfs_contracts::pod::PodContext,
        number: PatchNumber,
        tip: CommitId,
        verdict: Verdict,
    ) -> Result<(), ServiceError> {
        // A superseded tip (its number landed at another tip): its verdict
        // is not recorded, so it is neither reported nor counted. The run's
        // row may not hold a landing the take worker recorded since; the
        // store's step reads the row it holds, and its answer says.
        if self.run.superseded(number, tip) {
            superseded(number, tip);
            return Ok(());
        }
        let (row, event) = self.run.judged(number, tip, verdict.clone());
        if row.is_some() {
            self.record(at, &event)?;
            if self.run.superseded(number, tip) {
                superseded(number, tip);
                return Ok(());
            }
        }
        report(&event);
        if let Verdict::Held {
            reason: HoldReason::Moved,
            head: Some(head),
            ..
        } = &verdict
        {
            count_moved(&self.recording, number, tip, *head);
        }
        self.verdicts.push((number, verdict));
        Ok(())
    }

    /// The row's stop cleared, for a run that reached its end with none.
    fn cleared(&mut self, at: &agentfs_contracts::pod::PodContext) -> Result<(), ServiceError> {
        if let Some((_, event)) = self.run.cleared() {
            self.record(at, &event)?;
        }
        Ok(())
    }

    fn stop(
        &mut self,
        at: &agentfs_contracts::pod::PodContext,
        stop: QueueStop,
    ) -> Result<(), ServiceError> {
        if let Some((_, event)) = self.run.stopped(stop.clone()) {
            self.record(at, &event)?;
        }
        report(&PatchesEvent::QueueStopped(stop.clone()));
        self.stopped = Some(stop);
        Ok(())
    }

    /// `event` applied by the store to the row it holds, under its lock:
    /// never the run's copy, which a live take's verdict recorded since the
    /// run began (the take worker's step) is missing. The run's row is then
    /// the store's, that verdict with it.
    fn record(
        &mut self,
        at: &agentfs_contracts::pod::PodContext,
        event: &PatchesEvent,
    ) -> Result<(), ServiceError> {
        let stored = match self
            .store
            .record(event, &self.by, at)
            .map_err(ServiceError::Patches)?
        {
            Some(stored) => Some(stored),
            // A superseded judgement wrote nothing: the row as it stands.
            None => self.store.load().map_err(ServiceError::Patches)?,
        };
        self.run
            .synced(stored.map(|row| row.value).unwrap_or_default());
        Ok(())
    }

    fn finish(self, fetch: Fetch, inbox: &[InboxPatch]) -> QueueRun {
        QueueRun {
            fetch,
            counts: counts(self.run.row(), inbox),
            verdicts: self.verdicts,
            stopped: self.stopped,
            waiting: self.waiting,
            in_flight: self.in_flight,
        }
    }
}

/// The line a superseded tip's verdict logs, in place of a verdict: its
/// number landed at another tip, whose `landed` record is kept.
fn superseded(number: PatchNumber, tip: CommitId) {
    eprintln!(
        "tree LivePatchSuperseded: patch={number} tip={tip}: the number landed at another tip; \
         its verdict is kept"
    );
}

/// The line each held patch and each stop logs (docs/telemetry.md):
/// `tree PatchHeld`, `tree PatchBlocked`.
fn report(event: &PatchesEvent) {
    match event {
        PatchesEvent::PatchJudged {
            number,
            tip,
            verdict: Verdict::Held { reason, paths, .. },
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

/// The fetch of the inbox from the patch remote within its timeout and
/// `hold`, what an earlier fetch left when it was killed removed first:
/// skipped with no patch remote or with the fetch off; a failure logged
/// (`tree PatchFetchFailed`), and the run goes on with what the inbox holds.
fn fetch(
    recording: &agentfs_engine::tree_actor::Recording,
    state: &Path,
    inbox: &InboxRepo,
    settings: &PatchSettings,
    hold: &FetchHold,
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
    let fetched = inbox
        .clear_cut_fetch()
        .map_err(|e| e.to_string())
        .and_then(|()| {
            GitProgram::bind(
                spec,
                &kept,
                &BuiltRefs::new(recording).store(),
                Arc::clone(&hold.stop),
            )
            .map_err(|e| e.to_string())
        })
        .and_then(|mut remote| {
            remote
                .fetch_inbox(inbox.path(), inbox.prefix(), timeout, hold.within)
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
        Next::AtStart { at, .. } => at,
        Next::Done => inbox
            .iter()
            .map(|patch| patch.number)
            .max()
            .and_then(|last| PatchNumber::new(last.get() + 1))
            .unwrap_or(PatchNumber::FIRST),
    }
}

/// A plan the volume's rules refuse, as its patch's verdict: off the
/// root's line `parent_not_in_history`, a file over the largest the volume
/// records `too_large`, else `unsupported`, naming the path.
fn refused_verdict(refused: PlanRefusal) -> Verdict {
    let held = held;
    match refused {
        PlanRefusal::NotOnLine(_) | PlanRefusal::UnknownCommit(_) => {
            held(HoldReason::ParentNotInHistory, Vec::new())
        }
        PlanRefusal::TooLarge { path, .. } => held(HoldReason::TooLarge, vec![path]),
        PlanRefusal::Untracked(path)
        | PlanRefusal::GroupMember(path)
        | PlanRefusal::NestedObjects(path)
        | PlanRefusal::NotADirectory(path)
        | PlanRefusal::TooLong(path)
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
