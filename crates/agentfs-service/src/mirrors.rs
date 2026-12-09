//! A staged volume's mirrors (docs/library/service.md): one thread per
//! remote the operator settings mirror (`OperatorSettings::remotes`), named
//! `tree-mirror-<remote>`, that only waits for what its domain object asks
//! (`agentfs_replication::Mirror::wait`) and offers what is built; every
//! decision is the domain's. Before its first push a mirror removes the ref
//! locks a killed push left under the volume's prefix on a local remote
//! (`GitRemote::clear_stale_locks`). Mirrors read only built values, so a
//! remote never delays a save. The stop reuses the recording engine's shutdown: the
//! records appended are built, each mirror not settled through them gets
//! one last attempt within the grace, then every attempt is cancelled; a
//! local update past its negotiation is waited for at most
//! `LOCAL_UPDATE_CAP`, and a network attempt is left on its thread. A
//! remote-backed volume's home is one of them, its own mirror
//! (`agentfs_replication::HomeMirror`, as the cache's hold) over the
//! transport's `HomeRemote`; its stop may settle it: the last attempt, which
//! releases the line, repeated on the mirror's schedule, with no deadline,
//! until the home holds every record built (docs/remotes.md, "Homes"). The
//! home's mirror keeps when the home stopped holding every recorded change:
//! from the read of the built values whose attempt first left it unsettled
//! (`agentfs_replication::settles`) until an attempt settles it, which
//! [`HomeWatch`] answers for the `agentfs.home.unsettled_age` gauge. A
//! remote-backed volume's other mirrors are sent nothing until the home's
//! mirror landed the start's stage on the line, and nothing more once an
//! attempt of it found this hold fenced (`HomeGate`): a cache never served,
//! or one another start took the line from, reaches no mirror.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use agentfs_contracts::name::{Label, RemoteName};
use agentfs_contracts::ports::StoreError;
use agentfs_contracts::replication::{
    BuiltPoint, Carried, CarriedRef, LineSnapshot, Outcome, Prefix, PublishedMiss, PushFailureKind,
    PushSettled, RemoteRef, RemoteSpec, RetrySchedule,
};
use agentfs_contracts::volume::VolumeIdentity;
use agentfs_engine::built_refs::BuiltRefs;
use agentfs_engine::tree_actor::Recording;
use agentfs_replication::{HomeMirror, Mirror, Offered, Replica, Wait, Woke};
use agentfs_transport::git_remote::{GitRemote, StaleLocks};
use agentfs_transport::home::HomeRemote;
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
    /// The last attempt is repeated until the remote holds its point: the
    /// home's, at a stop that settles.
    settle: bool,
    /// What the last attempt did: `Some(None)` when it was not needed.
    finished: Option<Option<Outcome>>,
    /// The settling stop may end: its home's line holds every record built
    /// through the stop's point, released, or, fenced, every value it lacks
    /// is saved under `fenced/` (`Replica::stop_may_end`).
    stop_ended: bool,
    /// The thread has ended.
    done: bool,
    /// The home's mirror: since when the home has not held every recorded
    /// change (none while it holds them).
    unsettled_since: Option<Instant>,
    /// The home's mirror: the read of the values its attempt in flight
    /// carries (none between attempts), so a hung attempt is counted too.
    attempt_from: Option<Instant>,
    /// The home's mirror: its attempts that saved values under `fenced/`.
    fenced_saves: u64,
    /// The home's mirror: settling stops refused, by why.
    stops_refused: StopsRefused,
    /// The home's mirror: forks whose rows the lay-out left on the home.
    forks_left: u64,
    /// Another mirror of a remote-backed volume: why the home held it back,
    /// once it stopped offering.
    held_back: Option<HeldBack>,
}

/// A remote-backed volume's settling stops that ended refused, by why
/// (the `agentfs.home.stops_refused` counter).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StopsRefused {
    /// Forks not dropped kept the line held (`ServiceError::ForksLive`).
    pub forks_live: u64,
    /// The stop ended without the home settled
    /// (`ServiceError::HomeNotSettled`).
    pub unsettled: u64,
}

/// Why a settling stop was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopRefusal {
    ForksLive,
    Unsettled,
}

/// Why a remote-backed volume's mirror (not its home) was sent nothing
/// more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeldBack {
    /// The home's line did not hold the values within the stop's grace.
    NotOnLine,
    /// The home's mirror found this hold fenced: another start holds the
    /// line.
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
                "held back: another start holds the home's line, so nothing more is sent"
            }
        }
    }
}

/// What a remote-backed volume's home lets its other mirrors send
/// (docs/remotes.md, "Homes"): the values built through the last point the
/// home's line held as this hold's (`HomeMirror::line_held`, which counts
/// nothing before the start's stage is on the line), and nothing once an
/// attempt found this hold fenced. A mirror so trails the home: a stage the
/// home never took, or a tail another start's take fenced, reaches no
/// mirror.
struct HomeGate {
    state: Mutex<GateState>,
    changed: Condvar,
}

#[derive(Default)]
struct GateState {
    /// The last built point the home's line held as this hold's.
    through: Option<BuiltPoint>,
    /// An attempt of the home's mirror found this hold fenced.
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

    /// The home's line held this hold's values through `held`
    /// (`HomeMirror::line_held`); its mirror's last attempt was `last`.
    fn saw(&self, held: Option<BuiltPoint>, last: Option<&Outcome>) {
        let mut state = self.lock();
        if matches!(last, Some(Outcome::Fenced { .. })) {
            state.closed = true;
        }
        state.through = state.through.max(held);
        drop(state);
        self.changed.notify_all();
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

/// A remote-backed volume's home as its mirror last left it: what the
/// `agentfs.home.unsettled_age` gauge reads, from any thread, without the
/// mirror's offers waiting on it.
#[derive(Clone)]
pub struct HomeWatch {
    remote: RemoteName,
    shared: Arc<Shared>,
}

impl HomeWatch {
    /// The home's remote name.
    pub fn remote(&self) -> &RemoteName {
        &self.remote
    }

    /// How long the home has not held every recorded change: from the read
    /// of the built values whose attempt first left it unsettled (failed,
    /// refused, held by another volume, a ref diverged and not saved,
    /// fenced by another start's volume row, or cancelled) until an attempt
    /// settles it, or from the read of the values an attempt still in
    /// flight carries; zero while the home holds them and no attempt runs.
    pub fn unsettled_for(&self) -> Duration {
        let state = self.shared.lock();
        [state.unsettled_since, state.attempt_from]
            .into_iter()
            .flatten()
            .min()
            .map_or(Duration::ZERO, |since| since.elapsed())
    }

    /// How many of the home's attempts saved values only under `fenced/`
    /// since the volume was served: another start holds the line, and what
    /// this host recorded is not on it (the `agentfs.home.fenced_saves`
    /// counter).
    pub fn fenced_saves(&self) -> u64 {
        self.shared.lock().fenced_saves
    }

    /// The settling stops this host refused, by why (the
    /// `agentfs.home.stops_refused` counter): the cache is kept and the
    /// stop runs again.
    pub fn stops_refused(&self) -> StopsRefused {
        self.shared.lock().stops_refused
    }

    /// How many forks' rows the lay-out of this host's cache left on the
    /// home, not dropped (`tree ForkLeftOnHome`; the `agentfs.home.forks_left`
    /// gauge): their changes not landed in the root are only on the home.
    pub fn forks_left(&self) -> u64 {
        self.shared.lock().forks_left
    }
}

/// One remote's running mirror.
struct Running {
    remote: RemoteName,
    /// The volume's home.
    home: bool,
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
    /// The schedule a settling stop retries a failed read of the built
    /// values on.
    retry: Option<RetrySchedule>,
    /// A remote-backed volume's: what its home lets the other mirrors send.
    gate: Option<Arc<HomeGate>>,
}

/// A remote-backed volume's home as its mirror starts: the remote, the hold
/// it pushes as, and the line its first push leases (a lay-out's; none:
/// read at the first attempt).
pub(crate) struct HomeBind<'a> {
    pub(crate) remote: &'a RemoteName,
    pub(crate) hold: Label,
    pub(crate) line: Option<LineSnapshot>,
}

/// How a remote-backed volume's home is reached at a stage.
pub(crate) enum HomeOf<'a> {
    /// The home is one of the volume's mirrors (`HomeMirror`), and its
    /// outcomes open the other mirrors' gate.
    Mirror(HomeBind<'a>),
    /// A [`crate::HomeHost`] leads the home: the home is no mirror, and the
    /// host opens the other mirrors' gate at each landed write
    /// ([`Mirrors::lead`]).
    Led(&'a RemoteName),
}

impl Mirrors {
    /// One mirror per spec of `remotes`, each on its own thread; the spec
    /// `home` names, a remote-backed volume's home, its `HomeMirror` over
    /// `HomeRemote`, or, led by a host, no mirror at all.
    pub(crate) fn start(
        state: &Path,
        recording: &Recording,
        identity: &VolumeIdentity,
        remotes: Vec<RemoteSpec>,
        retry: RetrySchedule,
        home: Option<HomeOf<'_>>,
    ) -> Result<Self, ServiceError> {
        let gate = home.as_ref().map(|_| Arc::new(HomeGate::new()));
        let (mut home, led) = match home {
            Some(HomeOf::Mirror(bind)) => (Some(bind), None),
            Some(HomeOf::Led(remote)) => (None, Some(remote)),
            None => (None, None),
        };
        let mut mirrors = Self {
            retry: Some(retry),
            gate: gate.clone(),
            ..Self::default()
        };
        let scratch = state.join("replication");
        for spec in remotes {
            let source = Arc::new(BuiltRefs::new(recording));
            let shared = Arc::new(Shared {
                state: Mutex::new(State::default()),
                changed: Condvar::new(),
            });
            if led.is_some_and(|remote| *remote == spec.name) {
                continue;
            }
            let bound = home.take_if(|bind| *bind.remote == spec.name);
            if let Some(bind) = bound {
                let prefix = Prefix::of(&identity.name);
                let remote =
                    HomeRemote::bind(Some(&source.store()), &scratch, &spec, prefix.clone())?;
                let stop = remote.stop_handle();
                let mirror = HomeMirror::new(
                    spec.name.clone(),
                    identity.clone(),
                    bind.hold,
                    retry,
                    remote,
                    bind.line,
                    spec.published.clone(),
                );
                let driver = Driver {
                    mirror,
                    source: Arc::clone(&source),
                    stop: Arc::clone(&stop),
                    shared: Arc::clone(&shared),
                    prefix,
                    retry,
                    home: true,
                    gate: gate.clone().map(Role::Opens),
                };
                let thread = std::thread::Builder::new()
                    .name(format!("tree-mirror-{}", spec.name))
                    .spawn(move || driver.run())
                    .map_err(ServiceError::MirrorThread)?;
                mirrors.running.push(Running {
                    remote: spec.name.clone(),
                    home: true,
                    shared,
                    source,
                    stop,
                    thread: Some(thread),
                });
                mirrors.specs.push(spec);
                continue;
            }
            if spec.files.ca_info.is_some() {
                // libgit2 reads no CA file of a remote: only a home (the
                // `git` program) does (docs/remotes.md "Homes").
                eprintln!(
                    "tree CAInfoIgnored: {}: agentfsCAInfo is read only by a home; this \
                     mirror checks the server's certificate against the system's",
                    spec.name
                );
            }
            // An invariant: `OperatorSettings::remotes` mirrors only specs
            // the transport's `check` admitted, and `bind` refuses nothing
            // else.
            let remote = GitRemote::bind(&source.store(), &scratch, &spec)
                .expect("a mirrored remote binds (OperatorSettings::remotes checked it)");
            let stop = remote.stop_handle();
            let driver = {
                let (source, stop, shared) =
                    (Arc::clone(&source), Arc::clone(&stop), Arc::clone(&shared));
                let (name, published) = (spec.name.clone(), spec.published.clone());
                let identity = identity.clone();
                let prefix = Prefix::of(&identity.name);
                let gate = gate.clone().map(Role::Waits);
                move || {
                    // Before the first push, on the mirror's thread: a
                    // remote's disk never delays a stage.
                    report_stale_locks(&name, &remote.clear_stale_locks(&prefix));
                    let mirror = Mirror::new(name, published, identity, retry, remote);
                    Driver {
                        mirror,
                        source,
                        stop,
                        shared,
                        prefix,
                        retry,
                        home: false,
                        gate,
                    }
                    .run();
                }
            };
            let thread = std::thread::Builder::new()
                .name(format!("tree-mirror-{}", spec.name))
                .spawn(driver)
                .map_err(ServiceError::MirrorThread)?;
            mirrors.running.push(Running {
                remote: spec.name.clone(),
                home: false,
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
    /// `report`. With `settle_home`, the home's last attempt is repeated on
    /// its schedule until the home holds the stop's point, with no
    /// deadline, and never cancelled.
    pub(crate) fn stop(
        &mut self,
        grace: Duration,
        report: bool,
        settle_home: bool,
    ) -> Vec<MirrorStatus> {
        if std::mem::replace(&mut self.stopped, true) || self.running.is_empty() {
            return self.statuses();
        }
        let settles = |running: &Running| settle_home && running.home;
        let settling = self.running.iter().any(settles);
        let last_attempt = if grace.is_zero() && !settling {
            None
        } else {
            self.running.first().and_then(|first| {
                if settling {
                    built_for_settling(first, self.retry)
                } else {
                    first.source.built_all().ok()
                }
            })
        };
        let deadline = Instant::now() + grace;
        for running in &self.running {
            let settle = settles(running);
            running.shared.update(|state| {
                state.stopping = true;
                state.settle = settle;
                state.grace_ends = Some(deadline);
                state.last_attempt = if settle || !grace.is_zero() {
                    last_attempt.clone()
                } else {
                    None
                };
            });
            running.source.cancel();
        }
        if let Some(gate) = &self.gate {
            gate.stop();
        }
        // The last attempts, within the grace; the home's that settles,
        // until it has.
        for running in &self.running {
            if settles(running) {
                wait_done(&running.shared);
            } else {
                wait_until(&running.shared, deadline, |state| state.done);
            }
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
                let fenced = matches!(state.finished, Some(Some(Outcome::Fenced { .. })));
                let line = if settles(running) && state.stop_ended && fenced {
                    "fenced: another start holds the line; every recorded change it lacks is \
                     saved under fenced/"
                        .to_owned()
                } else if settles(running) && state.stop_ended {
                    "settled: the home holds every recorded change".to_owned()
                } else if settles(running) {
                    format!(
                        "not settled: the home does not hold every recorded change ({})",
                        describe(&state, end, Duration::MAX)
                    )
                } else {
                    describe(&state, end, grace)
                };
                println!("final push: {}: {line}", running.remote);
            }
        }
        self.statuses()
    }

    /// The home's watch, for a remote-backed volume.
    pub(crate) fn home_watch(&self) -> Option<HomeWatch> {
        self.running
            .iter()
            .find(|running| running.home)
            .map(|running| HomeWatch {
                remote: running.remote.clone(),
                shared: Arc::clone(&running.shared),
            })
    }

    /// The home's push of a start's stage, once its mirror has been offered
    /// every record built so far (a lay-out's `VolumeStaged` among them) and
    /// is not mid-attempt, or its last attempt did not hold the line: that
    /// attempt's result, with no deadline (the home's calls are bounded).
    /// None with no home, or a home whose mirror ended before an attempt.
    pub(crate) fn home_stage(&self) -> Option<PushSettled> {
        let running = self.running.iter().find(|running| running.home)?;
        let built = running.source.built_all().ok()?.at;
        let mut state = running.shared.lock();
        loop {
            if !state.attempting
                && let Some(last) = &state.last
                && (state.seen >= Some(built) || !matches!(last.outcome, Outcome::Held { .. }))
            {
                return state.last.clone();
            }
            if state.done {
                return state.last.clone();
            }
            state = running
                .shared
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// A led home's line holds this cache's values through `through`, and,
    /// once `fenced`, nothing more is sent to the other mirrors.
    pub(crate) fn lead(&self, through: Option<BuiltPoint>, fenced: bool) {
        if let Some(gate) = &self.gate {
            gate.lead(through, fenced);
        }
    }

    /// A settling stop refused, counted on the home's watch.
    pub(crate) fn refused(&self, why: StopRefusal) {
        for running in self.running.iter().filter(|running| running.home) {
            running.shared.update(|state| match why {
                StopRefusal::ForksLive => state.stops_refused.forks_live += 1,
                StopRefusal::Unsettled => state.stops_refused.unsettled += 1,
            });
        }
    }

    /// The forks the lay-out left on the home, kept on the home's watch.
    pub(crate) fn left_on_home(&self, forks: u64) {
        for running in self.running.iter().filter(|running| running.home) {
            running.shared.update(|state| state.forks_left = forks);
        }
    }

    /// Whether a settling stop may end: true with no home, or when its last
    /// attempt released the line through the stop's point, or, fenced,
    /// saved every value the line lacks.
    pub(crate) fn home_stop_ended(&self) -> bool {
        self.running
            .iter()
            .filter(|running| running.home)
            .all(|running| running.shared.lock().stop_ended)
    }

    /// The stop with no last attempt and no report, then every mirror's
    /// thread joined, however long the attempt it had in flight takes (each
    /// call to a remote is bounded, and a cancelled attempt starts no new
    /// one): what removes a cache, never served, waits for, so no attempt
    /// writes under the state area once it is removed.
    pub(crate) fn stop_and_join(&mut self) {
        self.stop(Duration::ZERO, false, false);
        for running in &mut self.running {
            if let Some(thread) = running.thread.take() {
                let _ = thread.join();
            }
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

/// The built values for a settling stop: a failed read is retried on
/// `retry` (default: `RetrySchedule::DEFAULT`), with no deadline, as the
/// home's attempts are; none only once history has stopped (or the
/// failpoint `service.settle_history_stopped` says it has), and the stop
/// then ends with the home not settled.
fn built_for_settling(first: &Running, retry: Option<RetrySchedule>) -> Option<Carried> {
    let retry = retry.unwrap_or(RetrySchedule::DEFAULT);
    let mut failures = 0u32;
    if agentfs_failpoints::hit("service.settle_history_stopped").is_err() {
        return None;
    }
    loop {
        match first.source.built_all() {
            Ok(carried) => return Some(carried),
            Err(StoreError::Stopped) => return None,
            Err(e) => {
                failures = failures.saturating_add(1);
                let delay = retry.delay(failures);
                eprintln!(
                    "tree PushNotSettled: the built values not read at the stop: {e}; read \
                     again in {delay:?}"
                );
                std::thread::sleep(delay);
            }
        }
    }
}

/// How a mirror's thread ended at the stop.
#[derive(Clone, Copy)]
enum End {
    Ended,
    /// A network attempt still running at the grace's end: left on its
    /// thread.
    StillRunning,
    /// A local update past the cap: a ref lock may remain in the remote.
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
                 end; abandoned, and a ref lock may remain in the remote"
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
            Outcome::Failed { kind, message, .. } => format!("failed: {kind}: {message}"),
            Outcome::Cancelled => "cancelled at the push grace's end; nothing was sent".to_owned(),
            Outcome::Held {
                released: false, ..
            } => "pushed".to_owned(),
            Outcome::Held { released: true, .. } => "pushed, and the line released".to_owned(),
            Outcome::Fenced { saved, .. } => format!(
                "fenced: another start holds the line; {} value(s) saved under fenced/",
                saved.len()
            ),
            Outcome::LineMoved { .. } => {
                "the line moved under the holder; nothing was sent".to_owned()
            }
        },
    }
}

/// Waits on `shared` until its thread has ended, however long that takes.
fn wait_done(shared: &Shared) {
    let mut state = shared.lock();
    while !state.done {
        state = shared
            .changed
            .wait(state)
            .unwrap_or_else(PoisonError::into_inner);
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

/// A line for each ref lock a killed push left under the volume's prefix on
/// a local remote, removed at the mirror's start, and for each not removed.
fn report_stale_locks(remote: &RemoteName, locks: &StaleLocks) {
    for lock in &locks.removed {
        eprintln!("tree RefLockRemoved: {remote}: {lock}: left by a push that was killed; removed");
    }
    for failed in &locks.not_removed {
        eprintln!("tree RefLockNotRemoved: {remote}: {failed}");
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
    /// The volume's home: when it stopped holding every recorded change is
    /// kept ([`HomeWatch`]).
    home: bool,
    /// A remote-backed volume's gate: the home's mirror sets it, every
    /// other mirror offers only what it lets through.
    gate: Option<Role>,
}

/// A mirror's part in a remote-backed volume's [`HomeGate`].
enum Role {
    /// The home's mirror: its outcomes set the gate.
    Opens(Arc<HomeGate>),
    /// Another mirror: it offers only values the home's line held.
    Waits(Arc<HomeGate>),
}

impl<M: Replica> Driver<M> {
    fn run(mut self) {
        // The first offer, at once: whatever is built.
        let mut next = self.source.carried().map(|carried| (carried, Woke::Built));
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
                    let delay = self.retry.delay(read_failures);
                    let why = format!("the built values not read: {e}");
                    eprintln!(
                        "tree PushFailed: {}: {}: {why}; retry in {delay:?}",
                        self.mirror.remote(),
                        PushFailureKind::Local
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
            let read_at = Instant::now();
            if !self.begin(read_at) {
                break;
            }
            let offered = self.mirror.offer(&carried, woke);
            self.track(offered.as_ref(), read_at);
            self.end(offered.as_ref());
            next = match self.mirror.wait() {
                Wait::Built { after } => self.source.next(after).map(|c| (c, Woke::Built)),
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

    /// Whether this mirror may offer the values built at `at`: always, but
    /// for a remote-backed volume's other mirror, which waits until the
    /// home's line held them (until `deadline`, or with none until the
    /// stop), and offers nothing once an attempt of the home found this
    /// hold fenced (`tree MirrorHeldBack`).
    fn may_offer(&self, at: BuiltPoint, deadline: Option<Instant>) -> bool {
        let Some(Role::Waits(gate)) = &self.gate else {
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

    /// Marks an offer of the values read at `read_at` begun, unless the
    /// stop has begun.
    fn begin(&self, read_at: Instant) -> bool {
        let mut state = self.shared.lock();
        if state.stopping {
            return false;
        }
        state.attempting = true;
        state.unread = None;
        if self.home {
            state.attempt_from = Some(read_at);
        }
        drop(state);
        self.stop.begin_attempt();
        true
    }

    /// An offer ended: its result shared, and a line for each change.
    fn end(&self, offered: Option<&Offered>) {
        self.stop.end_attempt();
        if let Some(Role::Opens(gate)) = &self.gate {
            gate.saw(
                self.mirror.line_held(),
                self.mirror.last().map(|last| &last.outcome),
            );
        }
        let seen = self.mirror.seen();
        let last = self.mirror.last().cloned();
        self.shared.update(|state| {
            state.attempting = false;
            state.attempt_from = None;
            state.seen = seen;
            state.last = last;
        });
        if let Some(offered) = offered
            && offered.changed
        {
            self.print(&offered.settled);
        }
    }

    /// The stop's last attempt, once the source is cancelled. A home that
    /// settles is attempted on the mirror's schedule until it is settled
    /// through the stop's point (`Mirror::settle`, `Mirror::stop_may_end`): a
    /// failed, refused or held attempt is retried, with no deadline.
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
        let settle = {
            let mut state = self.shared.lock();
            state.attempting = true;
            state.settle
        };
        let mut failures = 0u32;
        let read_at = Instant::now();
        loop {
            self.stop.begin_attempt();
            if self.home {
                self.shared
                    .update(|state| state.attempt_from = Some(read_at));
            }
            let offered = if settle {
                self.mirror.settle(&carried)
            } else {
                self.mirror.finish(&carried)
            };
            let outcome = offered.as_ref().map(|o| o.settled.outcome.clone());
            self.track(offered.as_ref(), read_at);
            self.end(offered.as_ref());
            let ended = settle && self.mirror.stop_may_end(carried.at);
            self.shared.update(|state| {
                state.finished = Some(outcome);
                state.stop_ended = ended;
            });
            if !settle || ended {
                return;
            }
            failures = failures.saturating_add(1);
            let delay = self.retry.delay(failures);
            eprintln!(
                "tree PushNotSettled: {}: the home does not hold every recorded change yet; the \
                 stop pushes again in {delay:?}",
                self.mirror.remote()
            );
            std::thread::sleep(delay);
            self.shared.update(|state| state.attempting = true);
        }
    }

    /// The home's mirror keeps whether an attempt left the home's line
    /// holding every carried ref's value: an attempt that settles (held)
    /// clears when it stopped; one that does not marks it at `read_at`, the
    /// read of the values it carried, unless an earlier one marked it
    /// already. A fenced attempt may end a stop (its saves hold every value)
    /// but leaves the line without them, so it counts here. No attempt
    /// (none due) changes nothing.
    fn track(&self, offered: Option<&Offered>, read_at: Instant) {
        let Some(offered) = offered.filter(|_| self.home) else {
            return;
        };
        let settled = agentfs_replication::settles(&offered.settled.outcome);
        let fenced =
            matches!(&offered.settled.outcome, Outcome::Fenced { saved, .. } if !saved.is_empty());
        self.shared.update(|state| {
            if fenced {
                state.fenced_saves += 1;
            }
            if settled {
                state.unsettled_since = None;
            } else if state.unsettled_since.is_none() {
                state.unsettled_since = Some(read_at);
            }
        });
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
                kind,
                message,
                retry_in,
            } => eprintln!("tree PushFailed: {remote}: {kind}: {message}; retry in {retry_in:?}"),
            Outcome::Held {
                line,
                released,
                published,
            } => {
                eprintln!(
                    "tree PushSettled: {remote}: the line holds {} through {}{}",
                    self.prefix.line().as_str(),
                    settled.at.0,
                    if *released {
                        format!("; released at {line}")
                    } else {
                        String::new()
                    }
                );
                match published {
                    Some(PublishedMiss::Diverged(divergence)) => eprintln!(
                        "tree PushDiverged: {remote}: {} holds {}; left as it is",
                        divergence.at.as_str(),
                        divergence.found
                    ),
                    Some(PublishedMiss::NotPushed { at, kind, message }) => eprintln!(
                        "tree PushRefused: {remote}: {}: {kind}: {message}; the line holds \
                         every value; the branch is pushed again at the home's next attempt",
                        at.as_str()
                    ),
                    None => {}
                }
            }
            Outcome::Fenced { by, saved } => eprintln!(
                "tree PushFenced: {remote}: {} names {}: another start holds the volume's line; \
                 nothing lands on it, and {} value(s) it lacks are saved under {}fenced/",
                self.prefix.holder().as_str(),
                by.as_ref()
                    .map_or_else(|| "no hold".to_owned(), |by| format!("pod {by}")),
                saved.len(),
                self.prefix.refs()
            ),
            Outcome::LineMoved { refs } => eprintln!(
                "tree LineMoved: {remote}: {} not on this hold's line (written under the holder); \
                 nothing is sent, retried on the schedule",
                refs.iter()
                    .map(RemoteRef::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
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

    /// A remote-backed volume's home as its mirror leaves it, readable from
    /// any thread for as long as the caller keeps it (the
    /// `agentfs.home.unsettled_age` gauge); none for a node-homed volume.
    pub fn home_watch(&self) -> Option<HomeWatch> {
        self.mirrors.home_watch()
    }

    /// Waits until history has built every record appended before the call
    /// (with zero remotes too; a save still pending is not waited for:
    /// `Recording::settle` waits for those), then until each mirror has been offered that point, or failed
    /// to read it ([`MirrorStatus::unread`]), and is not mid-attempt, or
    /// `at_most` passes; answers `mirrors()`. `at_most` bounds the wait for
    /// the mirrors, not the build's.
    pub fn settle_mirrors(&self, at_most: Duration) -> Vec<MirrorStatus> {
        self.mirrors.settle(self.sessions().recording(), at_most)
    }

    /// The stop's last push and the mirrors' end: every record appended is
    /// built, each mirror not settled through it gets one last attempt
    /// within `grace` (none for zero), then every attempt is cancelled; a
    /// local update past its negotiation is waited for at most
    /// `LOCAL_UPDATE_CAP` more and a network attempt is left on its thread.
    /// Prints `final push:` lines. The take worker is stopped first, so no
    /// take appends a record after the stop's build. Idempotent: a second
    /// call answers `mirrors()`.
    pub fn stop_mirrors(&mut self, grace: Duration) -> Vec<MirrorStatus> {
        self.takes.stop(true);
        self.mirrors.stop(grace, true, false)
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
