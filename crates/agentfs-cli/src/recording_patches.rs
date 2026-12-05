//! The recording engine's patch queue, as its daemons still run it until
//! `serve-git` moves to tree volumes and the recording engine is deleted
//! (docs/target-architecture/future/one-engine.md): `serve-history`'s patch
//! phase at its start ([`queue_at_start`]) and the queue judged when a push
//! arrives at `serve-git` ([`serve_judge`] under a daemon, [`judge`] under
//! the lock; bead agentfs-mia.9). No command reaches it: `agentfs patch`
//! runs on tree volumes only (`crate::patch_cmd`).
//!
//! - With nothing attached a start fetches and applies the queue; with a
//!   workload attached it only judges it ([`Queue::judge`]).
//! - Every queue run and every judging tells the integrator what changed
//!   ([`notify`]: the `patch-notify` hook, the notify webhook).

use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context as _, Result};

use agentfs_core::config::Settings;
use agentfs_core::events::{Event, Events};
use agentfs_core::history::History;
use agentfs_core::identity::Identity;
use agentfs_core::lfs::fetch::Fetcher;
use agentfs_core::patch::accept;
use agentfs_core::patch::attached::Deferred;
use agentfs_core::patch::fetch::{FetchOutcome, fetch_inbox};
use agentfs_core::patch::integrate;
use agentfs_core::patch::notify;
use agentfs_core::patch::queue::{JudgeContext, Queue, QueueContext, QueueReport, record_failure};
use agentfs_core::patch::status::PatchState;
use agentfs_core::patch::{BlockReason, PatchError, Verdict};
use agentfs_core::record::Caller;
use agentfs_core::telemetry::Telemetry;
use agentfs_core::volume::{Committer, Recorder, StateDir};
use agentfs_os::confined::Dir;

use crate::control::Reply;
use crate::{current_gid, current_uid};

/// A verdict as the queue's lines print it: its label
/// (`held`, `waiting`, `awaiting`, `not judged`) and what follows the
/// patch's number.
pub(crate) fn verdict_parts(verdict: &Verdict) -> (&'static str, String) {
    match verdict {
        Verdict::Held {
            reason, message, ..
        } => ("held", format!(" ({reason}): {message}")),
        Verdict::Waiting { why, behind } => (
            "waiting",
            format!(
                " behind {} ({})",
                behind
                    .iter()
                    .map(u64::to_string)
                    .collect::<Vec<_>>()
                    .join(","),
                why.as_str()
            ),
        ),
        Verdict::Awaiting { what } => ("awaiting", format!(" ({})", what.as_str())),
        Verdict::NotJudged { rule, message } => ("not judged", format!(" ({rule}): {message}")),
        Verdict::Ready => ("ready", String::new()),
    }
}

/// What a daemon judges the queue with (bead agentfs-mia.9): its alarms,
/// its telemetry and its committer identity, which signs the status.
#[derive(Clone)]
pub struct Applier {
    events: Events,
    telemetry: Telemetry,
    committer: Identity,
}

impl Applier {
    pub fn new(committer: &Committer, events: Events, telemetry: &Telemetry) -> Self {
        Self::with_identity(committer.committer_identity(), events, telemetry)
    }

    /// With no volume open (`serve-git`'s arrival hook under the lock):
    /// the committer identity rendered from the settings.
    pub fn with_identity(committer: Identity, events: Events, telemetry: &Telemetry) -> Self {
        Self {
            events,
            telemetry: telemetry.clone(),
            committer,
        }
    }
}

/// One judging at a time: they write one status ref and one cursor.
static APPLYING: Mutex<()> = Mutex::new(());

/// The control socket's `judge` (bead agentfs-mia.9): [`judge`].
pub fn serve_judge(state: &StateDir, applier: &Applier) -> Reply {
    match judge(state, applier) {
        Ok(verdicts) => Reply::Judged { verdicts },
        Err(e) => Reply::Error(format!("judging the patch queue: {e:#}")),
    }
}

/// A push arrived at `serve-git` (bead agentfs-mia.9): the queue as it is
/// is judged ([`Queue::judge`], no fetch: serve-git is the patch source)
/// and the integrator notified. Nothing lands. Run by
/// a daemon, or by the arrival hook holding the state-area lock.
pub(crate) fn judge(state: &StateDir, applier: &Applier) -> Result<Vec<(u64, Verdict)>> {
    let _one = APPLYING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    judge_and_tell(state, applier, false)
}

/// Fetches (when `fetch`), judges and notifies.
fn judge_and_tell(state: &StateDir, applier: &Applier, fetch: bool) -> Result<Vec<(u64, Verdict)>> {
    let settings = Settings::load(&state.git())
        .with_context(|| format!("reading {}", state.git().display()))?;
    let fetched = fetch_queue(state, &settings, &applier.events, fetch);
    // Opened after the fetch, so it sees the objects it brought.
    let history = History::open(&state.git())
        .with_context(|| format!("opening {}", state.root().display()))?;
    let settings = history.settings();
    let integrator = integrate::integrator(settings.patch_integrate, &state.git());
    let rule = accept::rule(
        settings.patch_accept,
        &state.git(),
        settings.patch_accept_timeout,
    );
    let judgement = Queue::judge(&JudgeContext {
        state,
        history: &history,
        integrator: integrator.as_ref(),
        rule: rule.as_ref(),
        events: &applier.events,
        telemetry: &applier.telemetry,
        committer: &applier.committer,
        fetch: fetched.as_ref(),
    })
    .context("judging patches")?;
    warn_unnotified(notify::tell(
        state,
        &history,
        judgement.status,
        &[],
        None,
        &applier.events,
    ));
    Ok(judgement.verdicts)
}

/// A failed notify method is alarmed by [`notify::deliver`]; failing to
/// read or write the state is a warning: the queue's work stands.
fn warn_unnotified(result: std::result::Result<notify::Delivery, PatchError>) {
    if let Err(e) = result {
        eprintln!("warning: telling the integrator of the patch queue's changes: {e}");
    }
}

/// The patch phase of a daemon's start: with
/// nothing attached (`deferred` is `None`) the queue lands
/// ([`apply_queue`]). Otherwise it is judged as a push arriving
/// is ([`Queue::judge`], fetching the inbox), the integrator is told, and
/// when anything is queued `PatchQueueDeferred` is raised: those patches
/// land at the next start with nothing attached. Never fails: the volume
/// serves anyway.
#[allow(clippy::too_many_arguments)]
pub fn queue_at_start(
    state: &StateDir,
    settings: &Settings,
    recorder: &Recorder,
    committer: &Committer,
    root: &Path,
    telemetry: &Telemetry,
    events: &Events,
    deferred: Option<Deferred>,
) {
    let Some(reason) = deferred else {
        if let Err(e) = apply_queue(
            state, settings, recorder, committer, root, telemetry, events,
        ) {
            eprintln!("patches: the queue could not run: {e:#}");
        }
        return;
    };
    let applier = Applier::new(committer, events.clone(), telemetry);
    let judged = {
        let _one = APPLYING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        judge_and_tell(state, &applier, true)
    };
    if let Err(e) = &judged {
        eprintln!("patches: judging the queue: {e:#}");
    }
    let queued = PatchState::load(&state.patch_state()).queue_depth as usize;
    eprintln!(
        "patches: not applied at this start: {}; {queued} patch(es) stay queued and land at the \
         next start with nothing attached",
        reason.describe()
    );
    if queued > 0 {
        events.emit(Event::PatchQueueDeferred {
            reason: reason.as_str(),
            queued,
        });
    }
}

/// The patch phase: with the volume open and nothing
/// serving the tree, fetch the inbox from the patch remote (best effort,
/// unless `agentfs.patchFetchTimeout` is 0), apply the queue, and tell the
/// integrator what changed. A blocked queue is an alarm, not an error: the
/// volume serves anyway. An `Err` is a failure to run the queue at all
/// (reading the history or the state area, opening the tree or the LFS
/// cache): it raises a `PatchBlocked` alarm (reason `failed`, inbox 0) and
/// is recorded as blocked in `meta/patch.json` and the status ref, so the
/// gauges and `agentfs status` show it.
#[allow(clippy::too_many_arguments)]
fn apply_queue(
    state: &StateDir,
    settings: &Settings,
    recorder: &Recorder,
    committer: &Committer,
    root: &Path,
    telemetry: &Telemetry,
    events: &Events,
) -> Result<QueueReport> {
    let report = apply_queue_inner(
        state, settings, recorder, committer, root, telemetry, events,
    )
    .inspect_err(|e| {
        let message = format!("the patch queue could not run: {e:#}");
        record_failure(state, Some(committer), &message);
        events.emit(Event::PatchBlocked {
            inbox: 0,
            patch: None,
            reason: BlockReason::Failed.as_str(),
            message,
            queued: 0,
        });
    })?;
    warn_unnotified(notify::tell(
        state,
        committer.history(),
        report.status,
        &report.applied,
        None,
        events,
    ));
    Ok(report)
}

/// Fetches the inbox from the patch remote, best effort, unless `fetch`
/// is false, there is no patch remote, or `agentfs.patchFetchTimeout` is
/// 0; a failure is alarmed (`PatchFetchFailed`) and the queue runs with
/// what it has.
fn fetch_queue(
    state: &StateDir,
    settings: &Settings,
    events: &Events,
    fetch: bool,
) -> Option<FetchOutcome> {
    let remote = settings.patch_remote()?;
    if !fetch || settings.patch_fetch_timeout.is_zero() {
        return None;
    }
    let outcome = fetch_inbox(
        &state.git(),
        remote,
        &settings.volume,
        settings.patch_fetch_timeout,
    );
    if !outcome.ok {
        events.emit(Event::PatchFetchFailed {
            remote: outcome.remote.clone(),
            kind: outcome
                .kind
                .unwrap_or(agentfs_contracts::replication::PushFailureKind::Unreachable),
            message: outcome.message.clone().unwrap_or_default(),
        });
    }
    Some(outcome)
}

#[allow(clippy::too_many_arguments)]
fn apply_queue_inner(
    state: &StateDir,
    settings: &Settings,
    recorder: &Recorder,
    committer: &Committer,
    root: &Path,
    telemetry: &Telemetry,
    events: &Events,
) -> Result<QueueReport> {
    let fetched = fetch_queue(state, settings, events, true);
    let tree = Dir::open(root).with_context(|| format!("opening {}", root.display()))?;
    let objects = Fetcher::new(state, settings).context("opening the LFS cache")?;
    let integrator = integrate::integrator(settings.patch_integrate, &state.git());
    let rule = accept::rule(
        settings.patch_accept,
        &state.git(),
        settings.patch_accept_timeout,
    );
    let mut queue = Queue::new(QueueContext {
        state,
        recorder,
        committer,
        tree: &tree,
        objects: &objects,
        telemetry,
        caller: Caller {
            uid: current_uid(),
            gid: current_gid(),
            pid: std::process::id(),
        },
        integrator: integrator.as_ref(),
        rule: rule.as_ref(),
    });
    let report = queue
        .process(fetched.as_ref())
        .context("applying patches")?;
    for (n, commit) in &report.applied {
        eprintln!("patch {n} applied as {commit}");
    }
    if !report.already.is_empty() {
        eprintln!(
            "patch(es) {} were already applied; their refs are moved",
            report
                .already
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    for ignored in &report.ignored {
        eprintln!(
            "patch queue: ignoring {} ({})",
            ignored.ref_name, ignored.why
        );
    }
    for (n, verdict) in &report.set_aside {
        let (label, detail) = verdict_parts(verdict);
        eprintln!("patch {n} {label}{detail}");
    }
    match &report.blocked {
        Some(b) => eprintln!(
            "patches: blocked at {} ({}): {}; {} queued. {}",
            b.inbox,
            b.reason,
            b.message,
            report.queue_depth,
            b.hint()
        ),
        None if !report.set_aside.is_empty() => eprintln!(
            "patches: through {} applied, {} queued ({} set aside)",
            report.last_applied,
            report.queue_depth,
            report.set_aside.len()
        ),
        None if !report.applied.is_empty() || fetched.is_some() => eprintln!(
            "patches: through {} applied, none queued",
            report.last_applied
        ),
        None => {}
    }
    Ok(report)
}
