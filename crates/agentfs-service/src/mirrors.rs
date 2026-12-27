//! A staged volume's mirrors (docs/library/service.md): one thread per
//! remote the operator settings mirror (`OperatorSettings::remotes`), named
//! `tree-mirror-<remote>`, that only waits for what its domain object asks
//! (`agentfs_replication::Mirror::wait`) and offers what is built; every
//! decision is the domain's. Each mirror reaches its remote through the
//! `git` program (`agentfs_transport::program::GitProgram`), its kept
//! repository `<state>/replication/<remote>.git` borrowing the volume's
//! store's objects. Mirrors read only built values, so a remote never
//! delays a save. The stop reuses the recording engine's shutdown: the
//! records appended are built, each mirror not settled through them gets
//! one last attempt within the grace, then every attempt is cancelled; a
//! push to a path remote runs to its end and is waited for at most
//! `LOCAL_UPDATE_CAP`, and a network call is killed with its process
//! group. A
//! remote-backed volume's home is no mirror: its host
//! ([`crate::HomeHost`]) writes it by Rule L, and the volume's mirrors are
//! sent only values at or before the home's last landed write, and nothing
//! once the cache is fenced (`HomeGate`): a cache never served, or one
//! another host took the line from, reaches no mirror.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use agentfs_contracts::name::RemoteName;
use agentfs_contracts::ports::StoreError;
use agentfs_contracts::remote::AlarmLabel;
use agentfs_contracts::replication::{
    BuiltPoint, Carried, CarriedRef, Outcome, Prefix, PushSettled, RemoteSpec, RetrySchedule,
    StepWriter,
};
use agentfs_contracts::volume::VolumeIdentity;
use agentfs_engine::built_refs::BuiltRefs;
use agentfs_engine::tree_actor::Recording;
use agentfs_replication::{Mirror, Offered, Pace, Replica, Wait, Woke};
use agentfs_transport::program::GitProgram;
use agentfs_transport::stop::{LOCAL_UPDATE_CAP, PushStop};

use crate::domains::Domains;
use crate::error::ServiceError;

/// One mirror's last offer and result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorStatus {
    pub remote: RemoteName,
    /// The last built point offered; none before the first offer.
    pub seen: Option<BuiltPoint>,
    /// The last attempt's result; none before the first.
    pub last: Option<PushSettled>,
    /// Why the last read of the built values failed, until a read succeeds;
    /// the read is retried on the mirror's schedule.
    pub unread: Option<String>,
}

/// A mirrored remote's credential file at or under a view's mount point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialUnderView {
    pub remote: RemoteName,
    /// The key naming the file (`agentfsCredentials`, ...).
    pub key: &'static str,
    pub path: PathBuf,
}

/// What one mirror's thread and the service share, behind one lock.
#[derive(Default)]
struct State {
    seen: Option<BuiltPoint>,
    last: Option<PushSettled>,
    /// The last failed read of the built values, until one succeeds.
    unread: Option<String>,
    /// Inside an offer or the last attempt.
    attempting: bool,
    /// The stop has begun: no new offer starts.
    stopping: bool,
    /// The stop's built point, for the last attempt (none: no last attempt).
    last_attempt: Option<Carried>,
    /// The end of the stop's grace, for a remote-backed volume's other
    /// mirror waiting for its home to hold the last values.
    grace_ends: Option<Instant>,
    /// What the last attempt did: `Some(None)` when it was not needed.
    finished: Option<Option<Outcome>>,
    /// The thread has ended.
    done: bool,
    /// Another mirror of a remote-backed volume: why the home held it back,
    /// once it stopped offering.
    held_back: Option<HeldBack>,
}

/// Why a remote-backed volume's mirror (not its home) was sent nothing
/// more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeldBack {
    /// The home's line did not hold the values within the stop's grace.
    NotOnLine,
    /// The cache is fenced: another host holds the line.
    Fenced,
}

impl HeldBack {
    fn describe(self) -> &'static str {
        match self {
            Self::NotOnLine => {
                "held back: the home's line did not hold the last values within the push grace, \
                 so they were not sent"
            }
            Self::Fenced => {
                "held back: another host holds the home's line, so nothing more is sent"
            }
        }
    }
}

/// What a remote-backed volume's home lets its mirrors send
/// (docs/remotes.md, "Homes"): the values built through the last landed
/// write's built point, as its host leads it ([`Mirrors::lead`]), and
/// nothing once the cache is fenced. A mirror so trails the home: a stage
/// the home never took, or a tail another host's take fenced, reaches no
/// mirror.
struct HomeGate {
    state: Mutex<GateState>,
    changed: Condvar,
}

#[derive(Default)]
struct GateState {
    /// The last landed write's built point.
    through: Option<BuiltPoint>,
    /// The cache is fenced.
    closed: bool,
    /// The stop has begun: a mirror's offers no longer wait.
    stopping: bool,
}

/// What a mirror may do with values built at one point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pass {
    /// The home's line held them: send.
    Send,
    /// This hold is fenced: send nothing more.
    Closed,
    /// Not yet: the stop began, or the deadline passed.
    NotYet,
}

impl HomeGate {
    fn new() -> Self {
        Self {
            state: Mutex::new(GateState::default()),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A host that leads the home (`crate::HomeHost`): its line holds this
    /// cache's values through `through`, the last landed write's built
    /// point, and once `fenced` nothing more is sent.
    fn lead(&self, through: Option<BuiltPoint>, fenced: bool) {
        let mut state = self.lock();
        state.closed |= fenced;
        state.through = state.through.max(through);
        drop(state);
        self.changed.notify_all();
    }

    /// The stop has begun.
    fn stop(&self) {
        self.lock().stopping = true;
        self.changed.notify_all();
    }

    /// Waits until the home's line held the values built at `at`, or this
    /// hold is fenced; with no `deadline`, until the stop begins, else
    /// until the deadline.
    fn wait(&self, at: BuiltPoint, deadline: Option<Instant>) -> Pass {
        let mut state = self.lock();
        loop {
            if state.closed {
                return Pass::Closed;
            }
            if state.through >= Some(at) {
                return Pass::Send;
            }
            state = match deadline {
                None if state.stopping => return Pass::NotYet,
                None => self
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner),
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Pass::NotYet;
                    }
                    self.changed
                        .wait_timeout(state, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
            };
        }
    }
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn update(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.lock());
        self.changed.notify_all();
    }
}

/// One remote's running mirror.
struct Running {
    remote: RemoteName,
    shared: Arc<Shared>,
    source: Arc<BuiltRefs>,
    stop: Arc<PushStop>,
    thread: Option<JoinHandle<()>>,
}

/// Every mirror of one staged volume, in remote name order.
#[derive(Default)]
pub(crate) struct Mirrors {
    specs: Vec<RemoteSpec>,
    running: Vec<Running>,
    /// The stop ran: a second one answers the statuses.
    stopped: bool,
    /// A remote-backed volume's: what its home lets the mirrors send.
    gate: Option<Arc<HomeGate>>,
}

impl Mirrors {
    /// One mirror per spec of `remotes`, each on its own thread; the spec
    /// `home` names, a remote-backed volume's home its host leads, no
    /// mirror at all.
    pub(crate) fn start(
        state: &Path,
        recording: &Recording,
        identity: &VolumeIdentity,
        remotes: Vec<RemoteSpec>,
        retry: RetrySchedule,
        home: Option<&RemoteName>,
    ) -> Result<Self, ServiceError> {
        let gate = home.map(|_| Arc::new(HomeGate::new()));
        let mut mirrors = Self {
            gate: gate.clone(),
            ..Self::default()
        };
        let replication = state.join("replication");
        for spec in remotes {
            if home == Some(&spec.name) {
                continue;
            }
            let source = Arc::new(BuiltRefs::new(recording));
            let shared = Arc::new(Shared {
                state: Mutex::new(State::default()),
                changed: Condvar::new(),
            });
            let stop = Arc::new(PushStop::default());
            let kept = replication.join(format!("{}.git", spec.name));
            let driver = {
                let (source, stop, shared) =
                    (Arc::clone(&source), Arc::clone(&stop), Arc::clone(&shared));
                let spec = spec.clone();
                let identity = identity.clone();
                let prefix = Prefix::of(&identity.name);
                let gate = gate.clone();
                move || {
                    // The first offer is of what is built as the mirror
                    // starts, read before the bind's own calls.
                    let first = source.carried();
                    // Bound on the mirror's thread, retried on its
                    // schedule: a remote's files never delay a stage.
                    let Some(remote) = bind(&spec, &kept, &source, &stop, retry, &shared) else {
                        shared.update(|state| state.done = true);
                        return;
                    };
                    let remote = remote.with_steps(prefix.steps(StepWriter::Mirror));
                    let pace = Pace::of_mirror(spec.push_interval);
                    let mirror = Mirror::new(
                        spec.name.clone(),
                        spec.published.clone(),
                        identity,
                        pace,
                        retry,
                        remote,
                    );
                    Driver {
                        mirror,
                        source,
                        stop,
                        shared,
                        prefix,
                        retry,
                        gate,
                        started: None,
                    }
                    .run(first);
                }
            };
            let thread = std::thread::Builder::new()
                .name(format!("tree-mirror-{}", spec.name))
                .spawn(driver)
                .map_err(ServiceError::MirrorThread)?;
            mirrors.running.push(Running {
                remote: spec.name.clone(),
                shared,
                source,
                stop,
                thread: Some(thread),
            });
            mirrors.specs.push(spec);
        }
        Ok(mirrors)
    }

    pub(crate) fn statuses(&self) -> Vec<MirrorStatus> {
        self.running
            .iter()
            .map(|running| {
                let state = running.shared.lock();
                MirrorStatus {
                    remote: running.remote.clone(),
                    seen: state.seen,
                    last: state.last.clone(),
                    unread: state.unread.clone(),
                }
            })
            .collect()
    }

    pub(crate) fn settle(&self, recording: &Recording, at_most: Duration) -> Vec<MirrorStatus> {
        let deadline = Instant::now() + at_most;
        if self.stopped {
            return self.statuses();
        }
        let Some(first) = self.running.first() else {
            // Zero remotes: only the build is waited for. A failed build
            // has no mirror to report it; the caller's next read of
            // history meets it.
            let _ = BuiltRefs::new(recording).built_all();
            return Vec::new();
        };
        // A built point the store cannot read is waited for as each
        // mirror's failed read of it.
        let built = match first.source.built_all() {
            Ok(built) => Some(built.at),
            Err(StoreError::Stopped) => return self.statuses(),
            Err(_) => None,
        };
        for running in &self.running {
            let mut state = running.shared.lock();
            while !(!state.attempting
                && (built.is_some_and(|at| state.seen >= Some(at)) || state.unread.is_some()))
                && !state.done
            {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                state = running
                    .shared
                    .changed
                    .wait_timeout(state, left)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
        }
        self.statuses()
    }

    /// The stop: with a grace, every record appended is built and each
    /// mirror gets its last attempt within it; then every attempt is
    /// cancelled and only a local update is waited for, at most
    /// [`LOCAL_UPDATE_CAP`]. Prints a `final push:` line per remote when
    /// `report`.
    pub(crate) fn stop(&mut self, grace: Duration, report: bool) -> Vec<MirrorStatus> {
        if std::mem::replace(&mut self.stopped, true) || self.running.is_empty() {
            return self.statuses();
        }
        let last_attempt = if grace.is_zero() {
            None
        } else {
            self.running
                .first()
                .and_then(|first| first.source.built_all().ok())
        };
        let deadline = Instant::now() + grace;
        for running in &self.running {
            running.shared.update(|state| {
                state.stopping = true;
                state.grace_ends = Some(deadline);
                state.last_attempt = last_attempt.clone();
            });
            running.source.cancel();
        }
        if let Some(gate) = &self.gate {
            gate.stop();
        }
        // The last attempts, within the grace.
        for running in &self.running {
            wait_until(&running.shared, deadline, |state| state.done);
        }
        // At the grace's end every attempt is cancelled.
        let cap = Instant::now() + LOCAL_UPDATE_CAP;
        let mut ends = Vec::new();
        for running in &mut self.running {
            let phase = running.stop.cancel();
            let attempting = running.shared.lock().attempting;
            if phase.must_wait() {
                wait_until(&running.shared, cap, |state| state.done);
            }
            let state = running.shared.lock();
            let end = if state.done {
                drop(state);
                if let Some(thread) = running.thread.take() {
                    let _ = thread.join();
                }
                End::Ended
            } else if phase.must_wait() {
                End::StillUpdating
            } else if attempting {
                End::StillRunning
            } else {
                drop(state);
                // Not attempting and not stopping an update: it ends at
                // once on its cancelled source, and is joined once it has.
                wait_until(&running.shared, cap, |state| state.done);
                if running.shared.lock().done {
                    if let Some(thread) = running.thread.take() {
                        let _ = thread.join();
                    }
                    End::Ended
                } else {
                    End::StillRunning
                }
            };
            ends.push(end);
        }
        if report {
            for (running, end) in self.running.iter().zip(ends) {
                let state = running.shared.lock();
                let line = describe(&state, end, grace);
                println!("final push: {}: {line}", running.remote);
            }
        }
        self.statuses()
    }

    /// A led home's line holds this cache's values through `through`, and,
    /// once `fenced`, nothing more is sent to the other mirrors.
    pub(crate) fn lead(&self, through: Option<BuiltPoint>, fenced: bool) {
        if let Some(gate) = &self.gate {
            gate.lead(through, fenced);
        }
    }

    /// The stop with no last attempt and no report, waiting only for a
    /// local update; never joins a thread.
    pub(crate) fn abandon(&mut self) {
        if std::mem::replace(&mut self.stopped, true) {
            return;
        }
        let cap = Instant::now() + LOCAL_UPDATE_CAP;
        if let Some(gate) = &self.gate {
            gate.stop();
        }
        for running in &self.running {
            running.shared.update(|state| state.stopping = true);
            running.source.cancel();
            if running.stop.cancel().must_wait() {
                wait_until(&running.shared, cap, |state| state.done);
            }
        }
    }

    pub(crate) fn credentials_under(&self, at: &Path) -> Option<CredentialUnderView> {
        credentials_under(&self.specs, at)
    }
}

/// A credential file of `remotes` at or under the mount point `at` (both
/// resolved), if any: the one rule [`Domains::credentials_under`] applies to
/// the mirrored remotes. A launcher asks it of
/// `OperatorSettings::remotes().mirrored` before it stages a volume, so a
/// refused view starts no mirror.
#[must_use]
pub fn credentials_under(remotes: &[RemoteSpec], at: &Path) -> Option<CredentialUnderView> {
    let at = resolved(at);
    remotes.iter().find_map(|spec| {
        spec.files.paths().into_iter().find_map(|(key, path)| {
            resolved(path)
                .starts_with(&at)
                .then(|| CredentialUnderView {
                    remote: spec.name.clone(),
                    key,
                    path: path.to_path_buf(),
                })
        })
    })
}

/// How a mirror's thread ended at the stop.
#[derive(Clone, Copy)]
enum End {
    Ended,
    /// A network attempt still running at the grace's end: left on its
    /// thread.
    StillRunning,
    /// A push to a path remote past the cap: left to run to its end.
    StillUpdating,
}

/// The `final push:` line's outcome.
fn describe(state: &State, end: End, grace: Duration) -> String {
    if let Some(held_back) = state.held_back {
        return held_back.describe().to_owned();
    }
    if grace.is_zero() {
        // `--push-grace 0`, or a drop with no stop (a start refused after
        // the stage): no last push, whatever the mirror was doing. An
        // attempt it had begun was cancelled as at any stop.
        return "skipped (stopped without a last push)".to_owned();
    }
    match end {
        End::StillRunning => {
            return "still running at the push grace's end; abandoned".to_owned();
        }
        End::StillUpdating => {
            return format!(
                "still updating the local remote {LOCAL_UPDATE_CAP:?} after the push grace's \
                 end; left to run to its end"
            );
        }
        End::Ended => {}
    }
    match &state.finished {
        None => "not attempted within the push grace".to_owned(),
        Some(None) => "nothing to push: the remote holds what is built".to_owned(),
        Some(Some(outcome)) => match outcome {
            Outcome::Pushed {
                root_held: true,
                diverged,
                refused,
            } if diverged.is_empty() && refused.is_empty() => "pushed".to_owned(),
            Outcome::Pushed { .. } => "pushed, with refs diverged or refused".to_owned(),
            Outcome::HeldBy { holder } => format!("held by volume {}", holder.0),
            Outcome::Failed { label, message, .. } => format!("failed: {label}: {message}"),
            Outcome::Cancelled => "cancelled at the push grace's end; no ref was moved".to_owned(),
        },
    }
}

/// Waits on `shared` until `done(state)` or `deadline`.
fn wait_until(shared: &Shared, deadline: Instant, done: impl Fn(&State) -> bool) {
    let mut state = shared.lock();
    while !done(&state) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        state = shared
            .changed
            .wait_timeout(state, left)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
}

/// `path` with its symbolic links resolved, as far as it exists.
fn resolved(path: &Path) -> PathBuf {
    if let Ok(path) = std::fs::canonicalize(path) {
        return path;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => resolved(parent).join(name),
        _ => path.to_path_buf(),
    }
}

/// `spec` bound to the `git` program, its kept repository at `kept`
/// borrowing the volume's store: a failure (no `git` or `ssh`, an
/// unreadable login or key, the kept repository not made) is printed and
/// shared as the mirror's unread values, and retried on `retry`; none once
/// the volume stops.
fn bind(
    spec: &RemoteSpec,
    kept: &Path,
    source: &BuiltRefs,
    stop: &Arc<PushStop>,
    retry: RetrySchedule,
    shared: &Shared,
) -> Option<GitProgram> {
    let mut failures = 0u32;
    loop {
        match GitProgram::bind(spec, kept, &source.store(), Arc::clone(stop)) {
            Ok(remote) => return Some(remote),
            Err(e) => {
                failures = failures.saturating_add(1);
                let delay = retry.delay(failures);
                let why = format!("the remote not bound: {e}");
                eprintln!(
                    "tree PushFailed: {}: {}: {why}; retry in {delay:?}",
                    spec.name,
                    AlarmLabel::Local
                );
                shared.update(|state| state.unread = Some(why));
                if source.rest(delay).is_err() {
                    return None;
                }
            }
        }
    }
}

/// One mirror's thread: it waits as its mirror asks and offers.
struct Driver<M> {
    mirror: M,
    source: Arc<BuiltRefs>,
    stop: Arc<PushStop>,
    shared: Arc<Shared>,
    prefix: Prefix,
    /// The schedule a failed read of the built values is retried on.
    retry: RetrySchedule,
    /// A remote-backed volume's gate: the mirror offers only what its home
    /// lets through.
    gate: Option<Arc<HomeGate>>,
    /// When the last attempt started; none before the first.
    started: Option<Instant>,
}

impl<M: Replica> Driver<M> {
    /// Offers `first`, what was built as the mirror started, at once,
    /// then waits as the mirror asks.
    fn run(mut self, first: Result<Carried, StoreError>) {
        let mut next = first.map(|carried| (carried, Woke::Built));
        // Consecutive reads of the built values that failed.
        let mut read_failures = 0u32;
        loop {
            let (carried, woke) = match next {
                Ok(next) => next,
                Err(StoreError::Stopped) => break,
                // Any other read failure is this side's, retried on the
                // schedule: it never ends the mirror.
                Err(e) => {
                    read_failures = read_failures.saturating_add(1);
                    let since = self.started.map(|at| at.elapsed());
                    let delay = self.retry.delay(read_failures).max(self.mirror.rest(since));
                    let why = format!("the built values not read: {e}");
                    eprintln!(
                        "tree PushFailed: {}: {}: {why}; retry in {delay:?}",
                        self.mirror.remote(),
                        AlarmLabel::Local
                    );
                    self.shared.update(|state| state.unread = Some(why));
                    let woke = match self.mirror.wait() {
                        Wait::Retry { .. } => Woke::Retry,
                        Wait::Built { .. } => Woke::Built,
                    };
                    next = self
                        .source
                        .rest(delay)
                        .and_then(|()| self.source.carried())
                        .map(|c| (c, woke));
                    continue;
                }
            };
            read_failures = 0;
            if !self.may_offer(carried.at, None) {
                break;
            }
            if !self.begin() {
                break;
            }
            let start = Instant::now();
            let offered = self.mirror.offer(&carried, woke);
            if offered.is_some() {
                self.started = Some(start);
            }
            self.end(offered.as_ref());
            next = match self.mirror.wait() {
                Wait::Built { after } => self.built(after).map(|c| (c, Woke::Built)),
                Wait::Retry { at_most } => self
                    .source
                    .rest(at_most)
                    .and_then(|()| self.source.carried())
                    .map(|c| (c, Woke::Retry)),
            };
        }
        self.last_attempt();
        self.shared.update(|state| state.done = true);
    }

    /// What is built once the point has moved past `after` and the mirror
    /// has rested: changes that come during the rest go in one attempt.
    fn built(&self, after: BuiltPoint) -> Result<Carried, StoreError> {
        let carried = self.source.next(after)?;
        let rest = self.mirror.rest(self.started.map(|at| at.elapsed()));
        if rest.is_zero() {
            return Ok(carried);
        }
        self.source.rest(rest)?;
        self.source.carried()
    }

    /// Whether this mirror may offer the values built at `at`: always, but
    /// for a remote-backed volume's mirror, which waits until the home's
    /// line held them (until `deadline`, or with none until the stop), and
    /// offers nothing once the cache is fenced (`tree MirrorHeldBack`).
    fn may_offer(&self, at: BuiltPoint, deadline: Option<Instant>) -> bool {
        let Some(gate) = &self.gate else {
            return true;
        };
        match gate.wait(at, deadline) {
            Pass::Send => true,
            Pass::Closed => {
                self.hold_back(HeldBack::Fenced);
                false
            }
            Pass::NotYet => {
                if deadline.is_some() {
                    self.hold_back(HeldBack::NotOnLine);
                }
                false
            }
        }
    }

    /// This mirror sends nothing more: `why` kept for the `final push:`
    /// line, and printed once.
    fn hold_back(&self, why: HeldBack) {
        let mut state = self.shared.lock();
        if state.held_back.is_none() {
            state.held_back = Some(why);
            drop(state);
            self.shared.changed.notify_all();
            eprintln!(
                "tree MirrorHeldBack: {}: {}",
                self.mirror.remote(),
                why.describe()
            );
        }
    }

    /// Marks an offer begun, unless the stop has begun.
    fn begin(&self) -> bool {
        let mut state = self.shared.lock();
        if state.stopping {
            return false;
        }
        state.attempting = true;
        state.unread = None;
        drop(state);
        self.stop.begin_attempt();
        true
    }

    /// An offer ended: its result shared, and a line for each change.
    fn end(&self, offered: Option<&Offered>) {
        self.stop.end_attempt();
        let seen = self.mirror.seen();
        let last = self.mirror.last().cloned();
        self.shared.update(|state| {
            state.attempting = false;
            state.seen = seen;
            state.last = last;
        });
        if let Some(offered) = offered
            && offered.changed
        {
            self.print(&offered.settled);
        }
    }

    /// The stop's last attempt, once the source is cancelled.
    fn last_attempt(&mut self) {
        let (carried, grace_ends) = {
            let mut state = self.shared.lock();
            let Some(carried) = state.last_attempt.take() else {
                return;
            };
            (carried, state.grace_ends)
        };
        if !self.may_offer(carried.at, Some(grace_ends.unwrap_or_else(Instant::now))) {
            return;
        }
        self.shared.update(|state| state.attempting = true);
        self.stop.begin_attempt();
        let offered = self.mirror.finish(&carried);
        let outcome = offered.as_ref().map(|o| o.settled.outcome.clone());
        self.end(offered.as_ref());
        self.shared.update(|state| state.finished = Some(outcome));
    }

    /// The stderr line of one changed result (M5 replaces these with
    /// alarms).
    fn print(&self, settled: &PushSettled) {
        let remote = &settled.remote;
        match &settled.outcome {
            Outcome::Pushed {
                diverged, refused, ..
            } => {
                for divergence in diverged {
                    let saved = match &divergence.saved_as {
                        Some(save) => format!("saved as {}", save.as_str()),
                        None => "left as it is".to_owned(),
                    };
                    eprintln!(
                        "tree PushDiverged: {remote}: {} holds {}; {saved}",
                        divergence.at.as_str(),
                        divergence.found
                    );
                }
                for (at, message) in refused {
                    eprintln!("tree PushRefused: {remote}: {}: {message}", at.as_str());
                }
                if diverged.is_empty() && refused.is_empty() {
                    eprintln!("tree PushSettled: {remote}: held through {}", settled.at.0);
                }
            }
            Outcome::HeldBy { holder } => eprintln!(
                "tree PushHeldBy: {remote}: {} holds volume {}'s history; nothing is pushed there",
                self.prefix.carried(CarriedRef::Root).as_str(),
                holder.0
            ),
            Outcome::Failed {
                label,
                message,
                retry_in,
            } => eprintln!("tree PushFailed: {remote}: {label}: {message}; retry in {retry_in:?}"),
            Outcome::Cancelled => {}
        }
    }
}

impl Domains {
    /// Each mirror's last offer and result, in remote name order; none for
    /// zero remotes.
    pub fn mirrors(&self) -> Vec<MirrorStatus> {
        self.mirrors.statuses()
    }

    /// Waits until history has built every record appended before the call
    /// (with zero remotes too; a save still pending is not waited for:
    /// `Recording::settle` waits for those), then until each mirror has been offered that point, or failed
    /// to read it ([`MirrorStatus::unread`]), and is not mid-attempt, or
    /// `at_most` passes, which a remote's interval can outlast; answers `mirrors()`. `at_most` bounds the wait for
    /// the mirrors, not the build's.
    pub fn settle_mirrors(&self, at_most: Duration) -> Vec<MirrorStatus> {
        self.mirrors.settle(self.sessions().recording(), at_most)
    }

    /// The stop's last push and the mirrors' end: every record appended is
    /// built, each mirror not settled through it gets one last attempt
    /// within `grace` (none for zero), then every attempt is cancelled; a
    /// local update past its negotiation is waited for at most
    /// `LOCAL_UPDATE_CAP` more and a network attempt is left on its thread.
    /// Prints `final push:` lines. The files branch and the take worker are
    /// stopped first, so neither appends a record after the stop's build. Idempotent: a second
    /// call answers `mirrors()`.
    pub fn stop_mirrors(&mut self, grace: Duration) -> Vec<MirrorStatus> {
        self.leave_branches();
        self.takes.stop(true);
        self.mirrors.stop(grace, true)
    }

    /// A mirrored remote's credential path at or under `at` (both
    /// resolved), if any.
    pub fn credentials_under(&self, at: &Path) -> Option<CredentialUnderView> {
        self.mirrors.credentials_under(at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stop with no grace has no last push, whatever each mirror was
    /// doing: every end reports `skipped`, never a grace that never ran.
    #[test]
    fn a_zero_grace_always_reports_skipped() {
        let state = State {
            attempting: true,
            ..State::default()
        };
        for end in [End::Ended, End::StillRunning, End::StillUpdating] {
            assert_eq!(
                describe(&state, end, Duration::ZERO),
                "skipped (stopped without a last push)"
            );
        }
        assert_eq!(
            describe(&state, End::StillRunning, Duration::from_secs(1)),
            "still running at the push grace's end; abandoned"
        );
    }

    #[test]
    fn a_path_is_resolved_as_far_as_it_exists() {
        let dir = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(dir.path()).unwrap();
        assert_eq!(resolved(&dir.path().join("a/b")), real.join("a/b"));
        assert!(Mirrors::default().credentials_under(dir.path()).is_none());
    }
}
