//! The host of one remote-backed volume's cache on one node
//! (docs/csi.md): the phase record kept through the cache's
//! `PhaseStore`, each event fed to the Volume domain's `phase::step`, and the
//! effects it answers carried out in order: the home's reads and writes by
//! Rule L (`agentfs_replication::HomeLease` over the transport's
//! `GitProgram`, on a worker thread of its own, so the caller's loop never
//! waits on the network), the lay-out, the domains staged on the cache, the
//! followers gated on the landed line, and the cache kept once it settles
//! (the host ends; a later Publish reopens it when the home's line is still
//! the one it settled at, else lays it out over its kept history, so only
//! the difference is fetched), or removed once fenced and saved. Only
//! [`evict`] removes a settled cache, once its volume is gone, but for one
//! settled before its lay-out finished: it has no state area to reopen, so
//! its host removes it at once. A served cache's new built points are
//! those past the last stage the home holds, so a point built before a
//! restart is staged by the next host. Three effects
//! are the caller's (`HostWork`): the patch queue's run and the views'
//! open and close. The plugin's Publish and Unpublish are named methods; the
//! engine's notifications and the host's own wakes come through
//! [`HomeHost::on`]. It mints nothing: a take grant is made on each Publish
//! from the `PublishCap` its caller's composition root handed it.
//!
//! The caller's loop owns the order: each call steps the record's phase,
//! writes the record, carries out the effects in order and returns. An
//! effect that talks to the home waits for the worker's answer, which comes
//! back as [`HomeEvent::Woke`]; only the loop's thread writes the record,
//! and a prepared line is recorded there before the worker sends it. An
//! answer that comes back after the phase changed kind (an Unpublish while
//! a stage was being prepared, say) is dropped, with what was queued
//! behind it; but a restart's confirm is owed until it is answered, whatever
//! the phase's kind meanwhile, and its retry survives a change of kind.
//! While it is owed, a new built point and a fork's end wait for its answer;
//! the views' close does not. The last value this hold landed is the
//! record's, read back from the cache's own objects at `open`, never only
//! remembered. The host prints a line per landed write, take, fence,
//! refusal and wait: lines are for people, and no test or program waits on
//! one.
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use agentfs_contracts::caps::{PublishCap, TakeGrant};
use agentfs_contracts::name::{Label, RemoteName};
use agentfs_contracts::phase::{
    Answer, Blocked, Judgment, LineSummary, Phase, PhaseRecord, PhaseStore as _, Recorded,
    WriteOutcome, Writer,
};
use agentfs_contracts::pod::PodContext;
use agentfs_contracts::ports::{StateArea as _, StoreError};
use agentfs_contracts::remote::{AlarmLabel, LocalFailure, RemoteFailure};
use agentfs_contracts::replication::line::{LineKind, LineSeen, LineValue, PendingLine};
use agentfs_contracts::replication::{
    BuiltPoint, Carried, CommitId, Prefix, RemoteRef, RemoteSpec, RetrySchedule, StepWriter,
};
use agentfs_contracts::volume::{Cache as _, VolumeError, VolumeIdentity};
use agentfs_engine::built_refs::BuiltRefs;
use agentfs_engine::cache::{self, CacheDir, CacheError, CacheLock};
use agentfs_engine::operator_settings::{self, OperatorSettings};
use agentfs_engine::state_area::TreeStateArea;
use agentfs_replication::{
    HomeLease, Judged, Landed, LeaseError, Pace, TakeRefused, Why, WriteResult,
};
use agentfs_transport::program::{BindError, GitProgram};
use agentfs_transport::stop::PushStop;
use agentfs_volume::phase::{Effect, PhaseEvent, Refused, step};

use crate::domains::{Domains, HomeStage};
use crate::error::ServiceError;
use crate::launch::Launcher;

/// What one host's cache is: the volume as its claim names it, the remote of
/// its operator settings that is its home, and what a lay-out and a stop of
/// the cache take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeVolume {
    /// The volume's name and id, as its claim carries them: a record or a
    /// home line of another id is refused.
    pub identity: VolumeIdentity,
    /// The remote of the operator settings that is the volume's home; the
    /// settings' other remotes are its followers.
    pub home: RemoteName,
    /// The operator settings files a laid-out cache includes, as `init`'s
    /// `--include` writes them.
    pub includes: Vec<PathBuf>,
    /// The operator's `info/exclude` and `info/attributes` a laid-out cache
    /// installs before it reads each file's form.
    pub exclude: Option<PathBuf>,
    pub attributes: Option<PathBuf>,
    /// How long the followers' last push may take when the cache is
    /// removed; the home's writes have no deadline.
    pub push_grace: Duration,
}

/// What the plugin's Publish or Unpublish gets: the record after the step,
/// and the answer (the host protocol's `Phase` reply).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhaseAnswer {
    pub record: Option<PhaseRecord>,
    pub answer: Answer,
}

/// What one call left for its caller.
#[must_use = "a turn's work is the caller's, and an ended host serves nothing more"]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HomeTurn {
    /// The plugin's answer: for [`HomeHost::publish`] and
    /// [`HomeHost::unpublish`] only, before any effect that talks to the
    /// home has run.
    pub answer: Option<PhaseAnswer>,
    /// What the caller carries out now, in order, each reported back through
    /// [`HomeHost::on`].
    pub work: Vec<HostWork>,
    /// The cache was removed: nothing more is served; the caller ends the
    /// host.
    pub ended: bool,
}

/// An effect the caller carries out, because the views and the patch queue's
/// lines are its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostWork {
    /// The domains were staged on a cache just laid out: finish what a kill
    /// left of an integrator's change and run the patch queue on
    /// [`HomeHost::domains`], then feed [`HomeEvent::PatchesRun`].
    RunPatches,
    /// Serve the views on [`HomeHost::domains`] (opens are answered from
    /// now), then feed [`HomeEvent::ViewOpened`] before any other call.
    OpenViews,
    /// Close every view and begin the drain (`Domains::unstage`); once every
    /// view has ended, the view host is stopped and Volume has released, feed
    /// [`HomeEvent::ViewClosed`]. Nothing outside the host then holds the
    /// volume.
    CloseViews,
}

/// What the caller feeds [`HomeHost::on`]: the result of its own work, an
/// engine notification it saw, or one of the host's own wakes.
#[derive(Debug)]
pub enum HomeEvent {
    /// [`HostWork::RunPatches`] is done.
    PatchesRun,
    /// [`HostWork::OpenViews`] is done.
    ViewOpened,
    /// [`HostWork::CloseViews`] is done.
    ViewClosed,
    /// A call on [`HomeHost::domains`] may have ended a fork (a `fork_end`,
    /// a settle after a take): a stop held by a live fork is judged again.
    ForkEnded,
    /// The home's ref watch read the volume's `line` at this commit. One the
    /// serving or leaving host did not land is read again once it is idle: the home lost
    /// writes, or another pod took the volume.
    HomeLine(CommitId),
    /// The host's own: a worker's result, a new built point, a retry due, the
    /// home's interval passed.
    /// Made only by the host, handed to the caller through the
    /// [`HomeNotify`] given at [`HomeHost::open`].
    Woke(HomeWoke),
}

/// One of the host's own wakes, opaque to its caller but for
/// [`HomeWoke::is_send_answer`].
#[derive(Debug)]
pub struct HomeWoke(Wake);

impl HomeWoke {
    /// Whether this wake is the home's answer to a send (a take's, a
    /// stage's or a release's push), whatever it answered: landed, or to be
    /// judged.
    pub fn is_send_answer(&self) -> bool {
        matches!(&self.0, Wake::Done { answered, .. } if matches!(**answered, Answered::Sent(_)))
    }
}

/// What woke the host.
#[derive(Debug)]
enum Wake {
    /// The worker answered `effect`, issued while the phase was of
    /// `epoch`.
    Done {
        epoch: u64,
        effect: Effect,
        answered: Box<Answered>,
    },
    /// The journal built a new point (`all`: the one wait for every record
    /// appended before the views closed).
    Built { all: bool },
    /// The effect parked as this number is due again.
    Retry(u64),
    /// The home's interval has passed since its last sync started.
    Rested,
}

/// The worker's answer to one call.
#[derive(Debug)]
enum Answered {
    Read(Result<Option<LineSeen>, LeaseError>),
    Prepared(Result<PendingLine, Prep>),
    Sent(WriteResult),
    Judged(Result<Judged, LeaseError>),
    Reached(Result<bool, LeaseError>),
    Fetched(Result<(), LeaseError>),
    Saved(Result<Vec<RemoteRef>, LeaseError>),
}

/// Why a line was not prepared.
#[derive(Debug)]
enum Prep {
    Take(TakeRefused),
    Lease(LeaseError),
    /// The home could not be bound again (its hold or objects changed).
    Unbound(String),
}

/// How the host hands its own wakes to the caller's loop: called from the
/// host's threads, never on the caller's.
pub type HomeNotify = Arc<dyn Fn(HomeEvent) + Send + Sync>;

/// A remote-backed volume's settling waits, by why (the
/// `agentfs.home.stops_refused` counter): each time a leaving cache could
/// not release its line yet.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StopsRefused {
    /// Forks not dropped kept the line held: a fork does not move with its
    /// volume.
    pub forks_live: u64,
    /// The home could not be reached.
    pub home_unreachable: u64,
    /// The home refused the write, or its line names another volume.
    pub refused: u64,
}

/// What [`HomeWatch`] reads, kept by the host's loop.
#[derive(Debug, Default)]
struct Stats {
    /// Since when the home has not held every change the cache recorded:
    /// from the first write prepared, or failed, after the last landed
    /// stage or release, until one lands.
    unsettled_since: Option<Instant>,
    fenced_saves: u64,
    stops_refused: StopsRefused,
    forks_left: u64,
    ref_locked: u64,
    writes_lost: u64,
    /// The phase's name, why it waits, and since when; none with no cache.
    phase: Option<(&'static str, &'static str, Instant)>,
    /// What the host waits for, each since when.
    steps: Vec<(&'static str, Instant)>,
}

/// Where a remote-backed volume's host stands ([`HomeWatch::now`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostNow {
    /// The phase, as its record spells it (`laying_out`, `serving`,
    /// `leaving`, `settled`, `fenced`, `removing`).
    pub phase: &'static str,
    /// Why a leaving cache waits (`building`, `forks_live`,
    /// `home_unreachable`, `refused`), else `none`.
    pub blocked: &'static str,
    /// How long in that phase, for that reason.
    pub age: Duration,
    /// The steps the host waits for, each with how long, retries included:
    /// an effect of the phase machine, a restart's `confirm`, work asked of
    /// the caller (`run_patches`, `open_views`, `close_views`), and
    /// `build_journal`, every record built. Several may be waited for at once;
    /// empty when nothing is.
    pub steps: Vec<(&'static str, Duration)>,
}

/// A remote-backed volume's home as its host last left it: what the
/// `agentfs.home.*` figures read, from any thread, without the host's loop
/// waiting on it ([`HomeHost::watch`]).
#[derive(Debug, Clone)]
pub struct HomeWatch {
    remote: RemoteName,
    stats: Arc<Mutex<Stats>>,
}

impl HomeWatch {
    fn new(remote: RemoteName) -> Self {
        Self {
            remote,
            stats: Arc::new(Mutex::new(Stats::default())),
        }
    }

    fn update(&self, f: impl FnOnce(&mut Stats)) {
        f(&mut self.stats.lock().unwrap_or_else(PoisonError::into_inner));
    }

    fn read<T>(&self, f: impl FnOnce(&Stats) -> T) -> T {
        f(&self.stats.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// The home's remote name.
    pub fn remote(&self) -> &RemoteName {
        &self.remote
    }

    /// How long the home has not held every change the cache recorded:
    /// from the first write prepared or failed after the last landed stage
    /// or release, until one lands; zero while it holds them.
    pub fn unsettled_for(&self) -> Duration {
        self.read(|stats| stats.unsettled_since)
            .map_or(Duration::ZERO, |since| since.elapsed())
    }

    /// How many fenced saves landed values under `fenced/` (the
    /// `agentfs.home.fenced_saves` counter): another host holds the line.
    pub fn fenced_saves(&self) -> u64 {
        self.read(|stats| stats.fenced_saves)
    }

    /// The leaving cache's waits, by why (the `agentfs.home.stops_refused`
    /// counter).
    pub fn stops_refused(&self) -> StopsRefused {
        self.read(|stats| stats.stops_refused)
    }

    /// How many forks' rows the lay-out of this cache left on the home, not
    /// dropped (the `agentfs.home.forks_left` gauge).
    pub fn forks_left(&self) -> u64 {
        self.read(|stats| stats.forks_left)
    }

    /// Where the host stands now; none with no cache on this node.
    pub fn now(&self) -> Option<HostNow> {
        self.read(|stats| {
            stats.phase.map(|(phase, blocked, since)| HostNow {
                phase,
                blocked,
                age: since.elapsed(),
                steps: stats
                    .steps
                    .iter()
                    .map(|(step, since)| (*step, since.elapsed()))
                    .collect(),
            })
        })
    }

    /// The host waits for `steps` now, and nothing else: one it waited for
    /// before keeps its time.
    fn at_steps(&self, steps: impl Iterator<Item = &'static str>) {
        self.update(|stats| {
            stats.steps = steps
                .map(|step| {
                    let since = stats.steps.iter().find(|(at, _)| *at == step);
                    (step, since.map_or_else(Instant::now, |(_, since)| *since))
                })
                .collect();
        });
    }

    /// The host's own thread begins `step` in the middle of a turn, whose
    /// end says what is still waited for.
    fn begins(&self, step: &'static str) {
        self.update(|stats| {
            if !stats.steps.iter().any(|(at, _)| *at == step) {
                stats.steps.push((step, Instant::now()));
            }
        });
    }

    /// The cache is in `phase` now: true when its name or reason changed.
    fn at_phase(&self, phase: Option<&Phase>) -> bool {
        let named = phase.map(phase_name);
        let mut changed = false;
        self.update(|stats| {
            changed = stats.phase.map(|(phase, blocked, _)| (phase, blocked)) != named;
            if changed {
                stats.phase = named.map(|(phase, blocked)| (phase, blocked, Instant::now()));
            }
        });
        changed
    }

    /// How many of the home's writes a stale ref lock refused
    /// (`AlarmLabel::RefLocked`; the `agentfs.home.ref_locked` counter).
    pub fn ref_locked(&self) -> u64 {
        self.read(|stats| stats.ref_locked)
    }

    /// How often the home was found to have lost writes it had taken
    /// ([`Judged::Behind`]; the `agentfs.home.writes_lost` counter).
    pub fn writes_lost(&self) -> u64 {
        self.read(|stats| stats.writes_lost)
    }
}

/// How a restart's domains are staged by the first effect that needs them
/// (a lay-out stages them anew itself).
enum Staging {
    /// A restart's view: staged for the hold.
    For(Label),
    /// Anything else of a restart: resumed as the volume was left, no
    /// `VolumeStaged` recorded.
    AsIs,
}

/// Whether the effect queue goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    Next,
    Wait,
}

/// The one host of a remote-backed volume's cache on this node. Not `Send`:
/// it holds the volume's domains once staged, which live on the caller's
/// thread.
pub struct HomeHost {
    cache: CacheDir,
    lock: CacheLock,
    volume: HomeVolume,
    settings: OperatorSettings,
    /// Until the domains are staged.
    launcher: Option<Launcher>,
    /// A home that answers and refuses, and a failed local read.
    retry: RetrySchedule,
    /// How soon a home not reached is asked again.
    home_away: Duration,
    /// The home's: how far apart a serving cache's stages start.
    pace: Pace,
    /// When the last stage or send started; none before the first.
    synced: Option<Instant>,
    /// A [`Wake::Rested`] is on its way.
    resting: bool,
    publish: PublishCap,
    notify: HomeNotify,
    record: Option<PhaseRecord>,
    domains: Option<Domains>,
    worker: Worker,
    /// The last Publish's grant and pod, for the take of a lay-out.
    grant: Option<TakeGrant>,
    pod: Option<PodContext>,
    /// The last read of `line`, for a take.
    seen: Option<LineSeen>,
    /// The last value this hold landed or read back as its own: at `open`,
    /// the record's, read back from the cache's objects.
    landed: Option<Landed>,
    /// A restart's confirm of the last value its record says this hold
    /// landed: owed from the resume until its answer, whatever the phase's
    /// kind meanwhile, so it never holds the queue.
    confirm: bool,
    /// A fork's end seen while the confirm was owed.
    fork_ended: bool,
    /// The views were closed in this leaving: a confirm's `CloseView` asks
    /// for nothing more.
    closed: bool,
    /// The pending line the record holds.
    pending: Option<Recorded<PendingLine>>,
    /// Bumped whenever the phase changes kind: answers and retries of an
    /// older epoch are dropped.
    epoch: u64,
    queue: VecDeque<Effect>,
    /// The effect whose answer or retry the queue waits for.
    busy: Option<Effect>,
    /// The effects that wait for their retry (the queue's, and a restart's
    /// confirm beside it), each with its number: a timer of any other number
    /// is of a wait already ended.
    parked: Vec<(u64, Effect)>,
    /// The number the last parked effect got.
    parkings: u64,
    /// The parked effect's retry is due: it runs without waiting again.
    retry_due: bool,
    /// Consecutive effects a home reached failed, for the retry's delay.
    failures: u32,
    /// Consecutive sends judged not landed, for the next send's delay.
    sends: u32,
    /// A new built point was seen while a write was unresolved, a confirm
    /// owed or the home rested (in a leaving cache, the one wait for every record built).
    dirty: bool,
    /// The line the home's watch last read, not yet compared with the last
    /// landed one.
    line_at: Option<CommitId>,
    /// The watch on new built points while serving or fenced.
    watch: Option<Watch>,
    /// The one wait for every record built, once a leaving's views closed.
    leaving: Option<Watch>,
    /// The work asked of the caller and not reported done.
    asked: Option<HostWork>,
    /// What the `agentfs.home.*` and `agentfs.host.*` figures read.
    stats: HomeWatch,
}

impl HomeHost {
    /// The host of `cache`, whose lock the caller took: the home bound
    /// through the `git` program (`volume.home` among `settings`' remotes),
    /// and the record, if any, resumed (`PhaseEvent::Resumed`: a pending
    /// judged, a landed value confirmed, a cache with no take settled; never
    /// a take). `launcher` stages the domains when an effect first needs
    /// them; `publish` mints the grant of each Publish; `notify` carries the
    /// host's own wakes. The turn is the resume's: a removed cache answers
    /// `ended`.
    ///
    /// # Errors
    ///
    /// [`ServiceError::NoHome`], [`ServiceError::HomeProgram`],
    /// [`ServiceError::CacheDir`] (the record unreadable or of another
    /// volume), [`ServiceError::PhaseRefused`].
    pub fn open(
        cache: CacheDir,
        lock: CacheLock,
        volume: HomeVolume,
        settings: OperatorSettings,
        launcher: Launcher,
        publish: PublishCap,
        notify: HomeNotify,
    ) -> Result<(Self, HomeTurn), ServiceError> {
        let record = cache.read().map_err(CacheError::from)?;
        let spec = crate::home::home_spec(&settings, &volume.home)?;
        let phase = record.as_ref().map(|record| &record.phase);
        let objects = objects_for(&cache);
        if objects == cache.fetched() {
            init_bare(&objects)?;
        }
        let kept = cache.kept(&volume.home);
        let stop = Arc::new(PushStop::default());
        let mut program = GitProgram::bind(&spec, &kept, &objects, Arc::clone(&stop))?;
        let pending = cache.recorded(&mut program).map_err(CacheError::from)?;
        // The record, not memory, holds the last value this hold landed: a
        // restart builds its next write from it (a settled cache's is read
        // again by its next take).
        let landed = phase
            .filter(|phase| !matches!(phase, Phase::Settled { .. }))
            .and_then(line_of)
            .map(|value| Landed::read_back(&mut program, &value))
            .transpose()
            .map_err(|e| CacheError::from(agentfs_contracts::phase::StoreError::from(e)))?;
        drop(program);
        let retry = launcher.retry();
        let home_away = launcher.home_away();
        let pace = Pace::of_home(spec.push_interval);
        let worker = Worker::start(
            Bound {
                spec,
                kept,
                identity: volume.identity.clone(),
                stop,
                objects,
                hold: phase.and_then(hold_of),
                lease: None,
            },
            Arc::clone(&notify),
        )?;
        let stats = HomeWatch::new(volume.home.clone());
        let mut host = Self {
            cache,
            lock,
            volume,
            settings,
            launcher: Some(launcher),
            retry,
            home_away,
            pace,
            synced: None,
            resting: false,
            publish,
            notify,
            record,
            domains: None,
            worker,
            grant: None,
            pod: None,
            seen: None,
            landed,
            confirm: false,
            fork_ended: false,
            closed: false,
            pending,
            epoch: 0,
            queue: VecDeque::new(),
            busy: None,
            parked: Vec::new(),
            parkings: 0,
            retry_due: false,
            failures: 0,
            sends: 0,
            dirty: false,
            line_at: None,
            watch: None,
            leaving: None,
            asked: None,
            stats,
        };
        let mut turn = HomeTurn::default();
        host.stats.at_phase(host.phase());
        if host.record.is_some() {
            host.apply(PhaseEvent::Resumed, &mut turn)?;
            // A host stopped between the settle and its keep.
            if host.nothing_to_reopen() {
                host.not_kept(&mut turn)?;
            }
            host.drive(&mut turn)?;
        }
        Ok((host, turn))
    }

    /// The plugin's Publish for `pod`: a `TakeGrant::attached` minted for its
    /// uid and `PhaseEvent::Published` stepped. The answer is the step's, at
    /// once: a lay-out goes on through the host's wakes. The grant is kept
    /// only by the step that begins a lay-out.
    ///
    /// Safe to repeat (a plugin that died before the answer reached the
    /// kubelet asks again): repeated with the uid it already took for, it
    /// answers what it answered first, `unavailable` while the lay-out runs
    /// and `ok` once the cache serves, nothing granted again and no lay-out
    /// begun again. A call on the home that waits for its retry is made at
    /// once: a pod waits on it, and the kubelet, which asks again on a
    /// schedule of its own, sets the pace.
    ///
    /// # Errors
    ///
    /// [`ServiceError::NoPod`]: `pod` names no uid;
    /// [`ServiceError::CacheDir`]: the record not written;
    /// [`ServiceError::PhaseRefused`].
    pub fn publish(&mut self, pod: PodContext) -> Result<HomeTurn, ServiceError> {
        let uid = pod.pod_uid.clone().ok_or(ServiceError::NoPod)?;
        let grant = TakeGrant::attached(&self.publish, uid.clone());
        let was_laying_out = matches!(self.phase(), Some(Phase::LayingOut { .. }));
        let mut turn = HomeTurn::default();
        let answer = self.apply(
            PhaseEvent::Published {
                pod: uid.clone(),
                grant: grant.clone(),
            },
            &mut turn,
        )?;
        if !was_laying_out && matches!(self.phase(), Some(Phase::LayingOut { .. })) {
            // A lay-out for this pod begins: the home is read as its hold,
            // its objects landing in `fetch.git`.
            self.grant = Some(grant);
            self.pod = Some(pod);
            self.seen = None;
            self.landed = None;
            if matches!(self.phase(), Some(Phase::LayingOut { kept: None, .. })) {
                self.set_aside()?;
            }
            let objects = objects_for(&self.cache);
            if objects == self.cache.fetched() {
                init_bare(&objects)?;
            }
            self.worker.bind(uid, objects);
            eprintln!(
                "tree HomePublished: {}: the lay-out for pod {} begins{}; the home {}'s line is \
                 read",
                self.volume.identity.name,
                self.pod_uid_text(),
                match self.phase() {
                    Some(Phase::LayingOut {
                        kept: Some(kept), ..
                    }) => format!(" from the cache kept at {kept}"),
                    _ => String::new(),
                },
                self.volume.home
            );
        }
        turn.answer = Some(PhaseAnswer {
            record: self.record.clone(),
            answer: answer.unwrap_or(Answer::Unavailable(None)),
        });
        self.ask_again(&mut turn)?;
        self.drive(&mut turn)?;
        Ok(turn)
    }

    /// The plugin's Unpublish: `PhaseEvent::Unpublished` stepped, its answer
    /// by the NodeUnpublish table. Safe to repeat: repeated after `ok`, it
    /// answers `ok` again and asks for nothing. A call on the home that
    /// waits for its retry is made at once, as at a Publish.
    ///
    /// # Errors
    ///
    /// As [`HomeHost::publish`], but for `NoPod`.
    pub fn unpublish(&mut self) -> Result<HomeTurn, ServiceError> {
        let mut turn = HomeTurn::default();
        let answer = self.apply(PhaseEvent::Unpublished, &mut turn)?;
        turn.answer = Some(PhaseAnswer {
            record: self.record.clone(),
            answer: answer.unwrap_or(Answer::Ok),
        });
        self.ask_again(&mut turn)?;
        self.drive(&mut turn)?;
        Ok(turn)
    }

    /// One event: the caller's work done, an engine notification, or one of
    /// the host's own wakes, stepped and its effects carried out.
    ///
    /// # Errors
    ///
    /// [`ServiceError::CacheDir`]; [`ServiceError::HomeLocal`]: the cache's
    /// own objects failed (the host ends; the next one resumes from the
    /// record); [`ServiceError::PhaseRefused`]; as `Domains::stage` while
    /// staging.
    pub fn on(&mut self, event: HomeEvent) -> Result<HomeTurn, ServiceError> {
        let mut turn = HomeTurn::default();
        if self.record.is_none() && !matches!(event, HomeEvent::Woke(_)) {
            // Nothing on this node: the caller's events are of a cache
            // already removed.
            return Ok(turn);
        }
        if matches!(
            event,
            HomeEvent::PatchesRun | HomeEvent::ViewOpened | HomeEvent::ViewClosed
        ) {
            self.asked = None;
        }
        match event {
            HomeEvent::PatchesRun => {
                self.apply(PhaseEvent::PatchesRun, &mut turn)?;
            }
            HomeEvent::ViewOpened => {
                self.apply(PhaseEvent::ViewOpened, &mut turn)?;
                // After the start's patches, as a volume with no home; never
                // in a fenced cache: the line's holder follows the branch.
                if matches!(self.phase(), Some(Phase::Serving { .. }))
                    && let Some(domains) = &mut self.domains
                {
                    domains.follow_branches()?;
                }
            }
            HomeEvent::ViewClosed => self.views_closed(&mut turn)?,
            HomeEvent::ForkEnded if self.confirm => self.fork_ended = true,
            HomeEvent::ForkEnded => {
                self.apply(PhaseEvent::ForkEnded, &mut turn)?;
            }
            HomeEvent::HomeLine(at) => self.line_at = Some(at),
            HomeEvent::Woke(HomeWoke(wake)) => self.woke(wake, &mut turn)?,
        }
        self.drive(&mut turn)?;
        Ok(turn)
    }

    /// The home's figures, as this host keeps them, readable from any thread
    /// for as long as the caller keeps the watch.
    pub fn watch(&self) -> HomeWatch {
        self.stats.clone()
    }

    /// The record as last written; none: no cache on this node.
    pub fn record(&self) -> Option<&PhaseRecord> {
        self.record.as_ref()
    }

    /// The volume's domains, from the first effect that stages them until
    /// the cache is removed; none before and after.
    pub fn domains(&mut self) -> Option<&mut Domains> {
        self.domains.as_mut()
    }

    /// The stop with nothing stepped (end of input, a signal): the worker
    /// cancelled (a push to a path home runs to its end), the domains
    /// abandoned (`Domains::abandon`), the record left as it is for the next
    /// host to resume. Never releases the line.
    ///
    /// # Errors
    ///
    /// As `Domains::abandon`.
    pub fn abandon(mut self) -> std::io::Result<()> {
        for watch in [self.watch.take(), self.leaving.take()]
            .into_iter()
            .flatten()
        {
            watch.cancel();
        }
        self.worker.abandon();
        match self.domains.take() {
            Some(domains) => domains.abandon(),
            None => Ok(()),
        }
    }

    fn phase(&self) -> Option<&Phase> {
        self.record.as_ref().map(|record| &record.phase)
    }

    fn pod_uid_text(&self) -> String {
        self.pod
            .as_ref()
            .and_then(|pod| pod.pod_uid.as_ref())
            .map_or_else(|| "?".to_owned(), ToString::to_string)
    }

    /// `event` stepped from the record's phase: the record written when the
    /// phase changed, and the effects queued. A change of the phase's kind
    /// drops whatever was queued or awaited for the old one, and a built
    /// point seen meanwhile, but for a restart's confirm, still owed.
    fn apply(
        &mut self,
        event: PhaseEvent,
        turn: &mut HomeTurn,
    ) -> Result<Option<Answer>, ServiceError> {
        let before = self.phase().cloned();
        if let (Some(Phase::Leaving { .. }), PhaseEvent::Failed(why)) = (&before, &event) {
            let why = *why;
            self.stats.update(|stats| match why {
                Blocked::ForksLive => stats.stops_refused.forks_live += 1,
                Blocked::HomeUnreachable => stats.stops_refused.home_unreachable += 1,
                Blocked::Refused => stats.stops_refused.refused += 1,
                Blocked::Building => {}
            });
        }
        let stepped = step(before.as_ref(), event)
            .map_err(|refused| ServiceError::PhaseRefused(Box::new(refused)))?;
        if kind(before.as_ref()) != kind(stepped.next.as_ref()) {
            self.epoch += 1;
            self.queue.clear();
            self.busy = None;
            // A restart's confirm is owed whatever the kind.
            self.parked.retain(|(_, effect)| *effect == Effect::Confirm);
            self.retry_due = false;
            self.failures = 0;
            // A built point of the old kind: a serving cache's is not the
            // leaving one's wait for every record built.
            self.dirty = false;
            self.closed = false;
            self.asked = None;
        }
        if let Some(next) = &stepped.next
            && before.as_ref() != Some(next)
        {
            let written = self
                .cache
                .write(next.clone(), Writer::Host, &self.lock)
                .map_err(CacheError::from)?;
            self.record = Some(written);
            // The reason alone waits for the turn's end ([`HomeHost::note`]).
            if before.as_ref().map(|phase| phase_name(phase).0) != Some(phase_name(next).0) {
                self.note_phase();
            }
            if matches!(next, Phase::Fenced { .. }) && !matches!(before, Some(Phase::Fenced { .. }))
            {
                // Nothing more reaches a follower.
                if let Some(domains) = &self.domains {
                    domains.lead(None, true);
                }
            }
        }
        self.queue.extend(stepped.effects);
        let _ = turn;
        Ok(stepped.answer)
    }

    /// The effects queued, in order, until one waits for the worker, the
    /// cache is removed, or none is left; then a built point seen while a
    /// write was unresolved, or the home rested, is stepped, and the watch on built points kept.
    fn drive(&mut self, turn: &mut HomeTurn) -> Result<(), ServiceError> {
        loop {
            while self.busy.is_none() && !turn.ended {
                let Some(effect) = self.queue.pop_front() else {
                    break;
                };
                if self.run(effect, turn)? == Flow::Wait {
                    break;
                }
            }
            if turn.ended {
                self.note(turn);
                return Ok(());
            }
            if (self.idle() || self.leaving_idle())
                && let Some(at) = self.line_at.take()
                && matches!(
                    self.phase(),
                    Some(
                        Phase::Serving { line, pending: None, .. }
                            | Phase::Leaving { line, pending: None, .. }
                    ) if line.commit() != at
                )
            {
                // Before the next stage or release, which would be built from a value
                // the home may have lost.
                self.queue.push_back(Effect::Confirm);
                continue;
            }
            if self.dirty && (self.idle() || self.leaving_idle()) && !self.rests() {
                self.dirty = false;
                self.apply(PhaseEvent::Built, turn)?;
                continue;
            }
            if self.fork_ended && !self.confirm {
                self.fork_ended = false;
                self.apply(PhaseEvent::ForkEnded, turn)?;
                continue;
            }
            break;
        }
        self.keep_watch();
        self.note(turn);
        Ok(())
    }

    /// Where this turn leaves the host: its phase, once the turn's effects
    /// have run (a reason dropped and found again within one is no change),
    /// and all it waits for. These are the effect awaited, a restart's confirm
    /// owed, the work the caller was asked for and has not reported done (a
    /// repeated Unpublish asks for none and ends none), and a leaving cache's
    /// wait for every record built.
    fn note(&mut self, turn: &HomeTurn) {
        self.note_phase();
        if let Some(work) = turn.work.last() {
            self.asked = Some(*work);
        }
        let asked = self.asked.map(|work| match work {
            HostWork::RunPatches => "run_patches",
            HostWork::OpenViews => "open_views",
            HostWork::CloseViews => "close_views",
        });
        let waits = [
            self.busy.map(effect_name),
            self.confirm.then_some("confirm"),
            asked,
            self.leaving.is_some().then_some("build_journal"),
        ];
        self.stats.at_steps(waits.into_iter().flatten());
    }

    /// The phase as recorded, a change of its name or reason printed.
    fn note_phase(&self) {
        if self.stats.at_phase(self.phase())
            && let Some((phase, blocked)) = self.phase().map(phase_name)
        {
            let why = match blocked {
                "none" => String::new(),
                blocked => format!(", waiting: {blocked}"),
            };
            eprintln!(
                "tree HomePhase: {}: {phase}{why}",
                self.volume.identity.name
            );
        }
    }

    /// Serving or fenced, nothing queued, awaited, owed or pending.
    fn idle(&self) -> bool {
        self.settled_calls()
            && matches!(
                self.phase(),
                Some(Phase::Serving { pending: None, .. } | Phase::Fenced { .. })
            )
    }

    /// Leaving, nothing queued, awaited or owed: the wait for every record
    /// built, held while a confirm was owed, is stepped.
    fn leaving_idle(&self) -> bool {
        self.settled_calls() && matches!(self.phase(), Some(Phase::Leaving { .. }))
    }

    /// Nothing queued, awaited or owed.
    fn settled_calls(&self) -> bool {
        self.busy.is_none() && self.queue.is_empty() && !self.confirm
    }

    /// The watch on new built points runs while serving or fenced with the
    /// domains staged.
    fn keep_watch(&mut self) {
        let wanted = matches!(
            self.phase(),
            Some(
                Phase::Serving { .. }
                    | Phase::Fenced {
                        view_open: true,
                        ..
                    }
            )
        );
        if !wanted {
            if let Some(watch) = self.watch.take() {
                watch.cancel();
            }
            return;
        }
        if self.watch.is_none()
            && let Some(domains) = &self.domains
        {
            // The baseline is what the home holds of this cache's points,
            // not the watch's first read: a point built before a restart,
            // or built from the journal as the cache reopened, is past the
            // last stage and wakes the host at once.
            let from = self
                .landed
                .as_ref()
                .filter(|landed| {
                    matches!(landed.line().kind(), LineKind::Stage | LineKind::Release)
                })
                .map(|landed| landed.line().tips().at);
            let refs = BuiltRefs::new(domains.sessions().recording());
            match Watch::start(
                refs,
                Arc::clone(&self.notify),
                self.retry,
                Since::Point(from),
            ) {
                Ok(watch) => self.watch = Some(watch),
                Err(e) => eprintln!("tree HomeWatchFailed: the built points' watch: {e}"),
            }
        }
    }

    /// One effect: a call on the worker (the queue waits for its answer),
    /// the caller's work, or a local step.
    fn run(&mut self, effect: Effect, turn: &mut HomeTurn) -> Result<Flow, ServiceError> {
        if matches!(effect, Effect::LayOut | Effect::Reopen) {
            // It runs here, on the caller's thread.
            self.stats.begins(effect_name(effect));
        }
        let call = match effect {
            Effect::Read => Call::Read,
            Effect::Take => {
                let (Some(seen), Some(grant)) = (self.seen.clone(), self.grant.clone()) else {
                    return self.refuse(effect);
                };
                Call::Take(seen, grant)
            }
            Effect::Send => {
                let Some(pending) = self.pending.clone() else {
                    return self.refuse(effect);
                };
                if self.sends > 0 && !std::mem::take(&mut self.retry_due) {
                    // A home that refused the last send is sent to again on
                    // the schedule: it answered since, so it is there.
                    self.park(effect, self.retry.delay(self.sends));
                    return Ok(Flow::Wait);
                }
                self.synced = Some(Instant::now());
                Call::Send(pending)
            }
            Effect::Judge => {
                let Some(pending) = self.pending.clone() else {
                    return self.refuse(effect);
                };
                Call::Judge(pending)
            }
            Effect::Confirm => {
                let Some(line) = self.phase().and_then(line_of) else {
                    return self.refuse(effect);
                };
                // Owed until answered: it holds no effect behind it.
                self.confirm = true;
                self.worker.call(self.epoch, effect, Call::Confirm(line));
                return Ok(Flow::Next);
            }
            Effect::Reach => {
                self.stage_domains(Staging::AsIs)?;
                Call::Reach(self.cache_tips(false)?)
            }
            Effect::FetchHistory => {
                let Some(landed) = self.landed.clone() else {
                    return self.refuse(effect);
                };
                Call::FetchHistory(landed)
            }
            Effect::LayOut => {
                self.lay_out()?;
                self.apply(PhaseEvent::LaidOut, turn)?;
                return Ok(Flow::Next);
            }
            Effect::Reopen => {
                self.reopen()?;
                self.apply(PhaseEvent::LaidOut, turn)?;
                return Ok(Flow::Next);
            }
            Effect::RunPatches => {
                turn.work.push(HostWork::RunPatches);
                return Ok(Flow::Next);
            }
            Effect::Stage => {
                let Some(landed) = self.landed.clone() else {
                    return self.refuse(effect);
                };
                self.stage_domains(Staging::AsIs)?;
                // A lay-out's stage carries every record its stage and
                // patches appended; a serving cache's, the point built.
                let laying_out = matches!(self.phase(), Some(Phase::LayingOut { .. }));
                let tips = self.cache_tips(laying_out)?;
                // A take's point is another cache's numbering: a serving cache
                // stages after one only once the home lost its own stages.
                let staged = matches!(landed.line().kind(), LineKind::Stage | LineKind::Release);
                if !laying_out && staged && tips.at <= landed.line().tips().at {
                    // Nothing built since the last stage: no new line value.
                    if self.queue.front() == Some(&Effect::Send) {
                        self.queue.pop_front();
                    }
                    return Ok(Flow::Next);
                }
                self.synced = Some(Instant::now());
                Call::Stage(landed, tips)
            }
            Effect::OpenView => {
                let hold = self.phase().and_then(hold_of);
                if let Some(hold) = hold {
                    self.stage_domains(Staging::For(hold))?;
                }
                self.lead_followers();
                self.closed = false;
                turn.work.push(HostWork::OpenViews);
                return Ok(Flow::Next);
            }
            Effect::Release => {
                let Some(landed) = self.landed.clone() else {
                    return self.refuse(effect);
                };
                self.stage_domains(Staging::AsIs)?;
                let live = self
                    .domains
                    .as_ref()
                    .map(Domains::live_forks)
                    .unwrap_or_default();
                if !live.is_empty() {
                    eprintln!(
                        "tree HomeForksLive: {}: {} fork(s) not dropped; a fork does not move \
                         with its volume, so the line is not released until each ends",
                        self.volume.identity.name,
                        live.len()
                    );
                    // The send of a release never prepared.
                    if self.queue.front() == Some(&Effect::Send) {
                        self.queue.pop_front();
                    }
                    self.apply(PhaseEvent::Failed(Blocked::ForksLive), turn)?;
                    return Ok(Flow::Next);
                }
                Call::Release(landed, self.cache_tips(false)?)
            }
            Effect::SaveFenced => {
                self.stage_domains(Staging::AsIs)?;
                Call::SaveFenced(self.cache_tips(true)?)
            }
            Effect::CloseView if self.closed => {
                // A confirm answered after this leaving's views closed: its
                // wait for every record built is already under way.
                return Ok(Flow::Next);
            }
            Effect::CloseView => {
                self.stage_domains(Staging::AsIs)?;
                if let Some(watch) = self.watch.take() {
                    watch.cancel();
                }
                if self.domains.is_some() {
                    turn.work.push(HostWork::CloseViews);
                } else {
                    // Nothing was laid out: no view to close.
                    self.views_closed(turn)?;
                }
                return Ok(Flow::Next);
            }
            Effect::Remove => {
                self.remove(turn)?;
                return Ok(Flow::Next);
            }
            Effect::Keep if self.nothing_to_reopen() => {
                self.not_kept(turn)?;
                return Ok(Flow::Next);
            }
            Effect::Keep => {
                self.keep(turn);
                return Ok(Flow::Next);
            }
        };
        self.busy = Some(effect);
        self.worker.call(self.epoch, effect, call);
        Ok(Flow::Wait)
    }

    /// An effect the host cannot carry out in its phase: a bug in the host.
    fn refuse(&self, _effect: Effect) -> Result<Flow, ServiceError> {
        Err(ServiceError::PhaseRefused(Box::new(Refused {
            phase: self.phase().cloned().map(Box::new),
            event: Box::new(PhaseEvent::Failed(Blocked::Refused)),
        })))
    }

    /// Whether a serving cache's next stage still waits out the home's
    /// interval; [`Wake::Rested`] then comes at its end. The pod's leaving
    /// ends the rest: a leaving cache releases at once.
    fn rests(&mut self) -> bool {
        if !matches!(self.phase(), Some(Phase::Serving { .. })) {
            return false;
        }
        let since = self.synced.map(|at| at.elapsed());
        let rest = self.pace.rest(since, Why::Changes);
        if rest.is_zero() {
            return false;
        }
        if !self.resting {
            // With no timer the stage goes now rather than never.
            self.resting = self.wake_after(rest, Wake::Rested);
        }
        self.resting
    }

    /// `wake` sent to the host after `delay`; whether it will be.
    fn wake_after(&self, delay: Duration, wake: Wake) -> bool {
        let notify = Arc::clone(&self.notify);
        let spawned = std::thread::Builder::new()
            .name("tree-home-timer".to_owned())
            .spawn(move || {
                std::thread::sleep(delay);
                notify(HomeEvent::Woke(HomeWoke(wake)));
            });
        if let Err(e) = &spawned {
            eprintln!("tree HomeTimerFailed: {e}");
        }
        spawned.is_ok()
    }

    /// `effect` parked until its retry is due, after `delay`
    /// (only a failing home backs off).
    fn park(&mut self, effect: Effect, delay: Duration) {
        if effect == Effect::Confirm {
            // Owed, not awaited: nothing behind it waits for its retry.
            self.confirm = true;
        } else {
            self.busy = Some(effect);
        }
        self.parkings += 1;
        self.parked.push((self.parkings, effect));
        self.wake_after(delay, Wake::Retry(self.parkings));
    }

    /// Every call on the home that waits for its retry made now.
    fn ask_again(&mut self, turn: &mut HomeTurn) -> Result<(), ServiceError> {
        for (number, _) in self.parked.clone() {
            self.retry_now(number, turn)?;
        }
        Ok(())
    }

    /// The effect parked as `number` run again, if it still waits.
    fn retry_now(&mut self, number: u64, turn: &mut HomeTurn) -> Result<(), ServiceError> {
        let Some(at) = self.parked.iter().position(|(n, _)| *n == number) else {
            return Ok(());
        };
        let (_, effect) = self.parked.remove(at);
        if effect == Effect::Confirm {
            self.run(effect, turn)?;
        } else {
            self.busy = None;
            self.retry_due = true;
            self.queue.push_front(effect);
        }
        Ok(())
    }

    /// One of the host's own wakes.
    fn woke(&mut self, wake: Wake, turn: &mut HomeTurn) -> Result<(), ServiceError> {
        match wake {
            Wake::Built { all } => self.built(all, turn),
            Wake::Rested => {
                self.resting = false;
                Ok(())
            }
            Wake::Retry(number) => self.retry_now(number, turn),
            // A restart's confirm, whatever the phase's kind now.
            Wake::Done {
                effect: Effect::Confirm,
                answered,
                ..
            } => {
                if !self.confirm {
                    return Ok(());
                }
                self.confirm = false;
                self.answered(Effect::Confirm, *answered, turn)
            }
            Wake::Done {
                epoch,
                effect,
                answered,
            } => {
                if epoch != self.epoch || self.busy != Some(effect) {
                    // Of a phase since left: dropped with what followed it.
                    return Ok(());
                }
                self.busy = None;
                self.answered(effect, *answered, turn)
            }
        }
    }

    /// A new built point: stepped, unless a write is unresolved or the home
    /// rests (then once it is, or has). In a leaving cache only the wait for every record counts.
    fn built(&mut self, all: bool, turn: &mut HomeTurn) -> Result<(), ServiceError> {
        match self.phase() {
            Some(Phase::Serving { .. } | Phase::Fenced { .. }) => {
                if self.idle() && !self.rests() {
                    self.apply(PhaseEvent::Built, turn)?;
                } else {
                    self.dirty = true;
                }
            }
            // While a restart's confirm is owed, the release waits for it.
            Some(Phase::Leaving { .. }) if all && self.confirm => {
                self.leaving = None;
                self.dirty = true;
            }
            Some(Phase::Leaving { .. }) if all => {
                self.leaving = None;
                self.apply(PhaseEvent::Built, turn)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Every view closed and Volume released: in a leaving cache, the files
    /// branch and the take worker stopped and one wait for every record built begins, so the
    /// release carries every record appended before the views closed.
    fn views_closed(&mut self, turn: &mut HomeTurn) -> Result<(), ServiceError> {
        self.apply(PhaseEvent::ViewClosed, turn)?;
        if !matches!(self.phase(), Some(Phase::Leaving { .. })) {
            return Ok(());
        }
        self.closed = true;
        let Some(domains) = &mut self.domains else {
            if self.confirm {
                // The release waits for a restart's confirm, as a built
                // journal's does.
                self.dirty = true;
            } else {
                self.apply(PhaseEvent::Built, turn)?;
            }
            return Ok(());
        };
        // Neither appends a record after the release's.
        domains.leave_branches();
        domains.takes.stop(true);
        let refs = BuiltRefs::new(domains.sessions().recording());
        match Watch::start(refs, Arc::clone(&self.notify), self.retry, Since::All) {
            Ok(wait) => self.leaving = Some(wait),
            Err(e) => {
                eprintln!("tree HomeWatchFailed: the wait for every record built: {e}");
                self.apply(PhaseEvent::Failed(Blocked::Building), turn)?;
            }
        }
        Ok(())
    }

    /// The worker's answer to `effect`, as the machine's event.
    fn answered(
        &mut self,
        effect: Effect,
        answered: Answered,
        turn: &mut HomeTurn,
    ) -> Result<(), ServiceError> {
        let name = self.volume.identity.name.clone();
        let home = self.volume.home.clone();
        match answered {
            Answered::Read(Ok(seen)) => {
                self.failures = 0;
                let summary = seen.as_ref().map(LineSummary::of);
                if summary.is_none() {
                    eprintln!("tree HomeNoLine: {name}: the home {home} holds no line of it");
                }
                self.seen = seen;
                let kept = matches!(self.phase(), Some(Phase::LayingOut { kept: Some(_), .. }));
                self.apply(PhaseEvent::Read(summary), turn)?;
                if kept
                    && let Some(Phase::LayingOut {
                        pod, kept: None, ..
                    }) = self.phase().cloned()
                {
                    // The home's line moved since the cache settled: it is
                    // laid out anew, over its kept history.
                    self.set_aside()?;
                    let fetched = self.cache.fetched();
                    init_bare(&fetched)?;
                    self.worker.bind(pod, fetched);
                }
            }
            Answered::Prepared(Ok(pending)) => {
                self.failures = 0;
                self.record_pending(pending)?;
            }
            // A tip's history not fetched: tried again.
            Answered::Prepared(Err(Prep::Lease(e))) => self.failed(effect, e, turn)?,
            Answered::Prepared(Err(Prep::Take(TakeRefused::Remote(failure)))) => {
                self.failed(effect, LeaseError::Remote(failure), turn)?;
            }
            Answered::Prepared(Err(Prep::Take(refused))) => {
                eprintln!("tree HomeTakeRefused: {name}: the home {home}'s line: {refused:?}");
                if let TakeRefused::Local(failure) = refused {
                    return Err(ServiceError::HomeLocal(failure));
                }
                // The take is prepared again from a new read.
                if self.queue.front() == Some(&Effect::Send) {
                    self.queue.pop_front();
                }
                self.apply(PhaseEvent::Failed(Blocked::Refused), turn)?;
                self.failed_again(Effect::Read);
            }
            Answered::Prepared(Err(Prep::Unbound(message))) => {
                eprintln!("tree HomeUnreachable: {name}: the home {home}: {message}");
                self.apply(PhaseEvent::Failed(Blocked::HomeUnreachable), turn)?;
                self.failed_again(effect);
            }
            Answered::Sent(WriteResult::Landed { line, diverged }) => {
                let value = *line.value();
                for divergence in &diverged {
                    eprintln!(
                        "tree PushDiverged: {home}: {} holds {}; saved as {}",
                        divergence.at.as_str(),
                        divergence.found,
                        divergence
                            .saved_as
                            .as_ref()
                            .map_or("nothing", RemoteRef::as_str)
                    );
                }
                self.landed(line);
                self.apply(
                    PhaseEvent::Written(WriteOutcome::Landed {
                        line: value,
                        diverged: diverged.len(),
                    }),
                    turn,
                )?;
            }
            Answered::Sent(WriteResult::JudgeNext { label, message }) => {
                if label == AlarmLabel::RefLocked {
                    self.stats.update(|stats| stats.ref_locked += 1);
                    eprintln!(
                        "tree HomeRefLocked: {home}: a ref lock a killed push left refuses every \
                         write; remove it (docs/runbooks): {message}"
                    );
                } else {
                    eprintln!(
                        "tree HomeWriteUnresolved: {home}: {label:?}: {message}; the line is \
                         read to judge it"
                    );
                }
                self.apply(PhaseEvent::Written(WriteOutcome::JudgeNext), turn)?;
            }
            Answered::Judged(Ok(Judged::Landed(line))) => {
                let value = *line.value();
                self.landed(line);
                self.apply(PhaseEvent::Judged(Judgment::Landed(value)), turn)?;
            }
            Answered::Judged(Ok(Judged::NotLanded)) => {
                self.failures = 0;
                self.sends = self.sends.saturating_add(1);
                self.apply(PhaseEvent::Judged(Judgment::NotLanded), turn)?;
            }
            Answered::Judged(Ok(Judged::Behind(line))) => {
                self.failures = 0;
                self.sends = 0;
                self.pending = None;
                let value = *line.value();
                eprintln!(
                    "tree HomeBehind: {name}: the home {home} lost writes: its line is this \
                     hold's {} at {value}; what the cache holds is sent again from it",
                    line.line().kind().as_str()
                );
                self.stats.update(|stats| {
                    stats.writes_lost += 1;
                    stats.unsettled_since.get_or_insert_with(Instant::now);
                });
                self.landed = Some(line);
                self.lead_followers();
                self.apply(PhaseEvent::Judged(Judgment::Behind(value)), turn)?;
            }
            Answered::Judged(Ok(Judged::Overtaken { by })) => {
                self.failures = 0;
                self.sends = 0;
                self.pending = None;
                eprintln!(
                    "tree HomeOvertaken: {name}: the home {home}'s line was written by {}",
                    by.as_ref()
                        .map_or_else(|| "no hold".to_owned(), |by| format!("pod {by}"))
                );
                self.apply(PhaseEvent::Judged(Judgment::Overtaken { by }), turn)?;
            }
            Answered::Reached(Ok(reached)) => {
                self.failures = 0;
                self.apply(PhaseEvent::Reached(reached), turn)?;
            }
            Answered::Fetched(Ok(())) => self.failures = 0,
            Answered::Saved(Ok(saved)) => {
                self.failures = 0;
                if !saved.is_empty() {
                    self.stats.update(|stats| stats.fenced_saves += 1);
                }
                eprintln!(
                    "tree PushFenced: {home}: another start holds the volume's line; {} \
                     value(s) it lacks are saved under fenced/",
                    saved.len()
                );
                self.apply(PhaseEvent::Saved, turn)?;
            }
            Answered::Read(Err(e))
            | Answered::Judged(Err(e))
            | Answered::Reached(Err(e))
            | Answered::Fetched(Err(e))
            | Answered::Saved(Err(e)) => self.failed(effect, e, turn)?,
        }
        Ok(())
    }

    /// A call on the home that reached no result: `Failed` stepped and the
    /// effect run again, soon when the home was not reached, else on the
    /// schedule; the cache's own objects end the host.
    fn failed(
        &mut self,
        effect: Effect,
        e: LeaseError,
        turn: &mut HomeTurn,
    ) -> Result<(), ServiceError> {
        let home = &self.volume.home;
        let mut away = false;
        let why = match e {
            LeaseError::Local(failure) => return Err(ServiceError::HomeLocal(failure)),
            LeaseError::Remote(failure) => {
                if matches!(
                    &failure,
                    RemoteFailure::NotSent { label, .. } | RemoteFailure::Unknown { label, .. }
                        if *label == AlarmLabel::RefLocked
                ) {
                    self.stats.update(|stats| stats.ref_locked += 1);
                }
                away = not_reached(&failure);
                self.stats.update(|stats| {
                    stats.unsettled_since.get_or_insert_with(Instant::now);
                });
                eprintln!("tree HomeUnreachable: {home}: {}", remote_text(&failure));
                Blocked::HomeUnreachable
            }
            LeaseError::OtherVolume { found } => {
                eprintln!(
                    "tree HomeRefused: {home}: the line names volume {}, not this one",
                    found.0.hyphenated()
                );
                Blocked::Refused
            }
        };
        self.apply(PhaseEvent::Failed(why), turn)?;
        if away {
            self.again(effect, self.home_away);
        } else {
            self.failed_again(effect);
        }
        Ok(())
    }

    /// `effect` run again after the schedule's delay.
    fn failed_again(&mut self, effect: Effect) {
        self.failures = self.failures.saturating_add(1);
        self.again(effect, self.retry.delay(self.failures));
    }

    /// `effect` run again after `delay`, and the log told.
    fn again(&mut self, effect: Effect, delay: Duration) {
        eprintln!(
            "tree HomeRetry: {}: {effect:?} again in {delay:?}",
            self.volume.home
        );
        self.park(effect, delay);
    }

    /// `pending`, prepared on the worker, recorded with the phase: from here
    /// it may be sent.
    fn record_pending(&mut self, pending: PendingLine) -> Result<(), ServiceError> {
        let value = pending.value;
        self.stats.update(|stats| {
            stats.unsettled_since.get_or_insert_with(Instant::now);
        });
        let Some(phase) = self.phase().and_then(|phase| with_pending(phase, value)) else {
            return self.refuse(Effect::Send).map(drop);
        };
        let recorded = self
            .cache
            .record(phase, pending, &self.lock)
            .map_err(CacheError::from)?;
        self.record = self.cache.read().map_err(CacheError::from)?;
        self.pending = Some(recorded);
        Ok(())
    }

    /// A value this hold landed: the next write is built from it, and a
    /// stage's or a release's point is let through to the followers.
    fn landed(&mut self, line: Landed) {
        self.failures = 0;
        self.sends = 0;
        self.pending = None;
        eprintln!(
            "tree HomeLanded: {}: the home {}'s line is {} at {}",
            self.volume.identity.name,
            self.volume.home,
            line.line().kind().as_str(),
            line.value()
        );
        if matches!(line.line().kind(), LineKind::Stage | LineKind::Release) {
            self.stats.update(|stats| stats.unsettled_since = None);
        }
        self.landed = Some(line);
        self.lead_followers();
    }

    /// The followers' gate at the last landed write's built point: a stage's
    /// or a release's, none at a take, whose tips are another cache's points.
    fn lead_followers(&self) {
        let (Some(landed), Some(domains)) = (&self.landed, &self.domains) else {
            return;
        };
        if !matches!(self.phase(), Some(Phase::Fenced { .. })) {
            let ours = matches!(landed.line().kind(), LineKind::Stage | LineKind::Release);
            domains.lead(ours.then(|| landed.line().tips().at), false);
        }
    }

    /// The cache's tips: every record built (`all`: every record appended
    /// built first), or, with nothing laid out, the landed line's.
    fn cache_tips(&self, all: bool) -> Result<Carried, ServiceError> {
        let Some(domains) = &self.domains else {
            return self
                .landed
                .as_ref()
                .map(|landed| landed.line().tips().clone())
                .ok_or_else(|| {
                    ServiceError::HomeLocal(LocalFailure {
                        message: "no tips: nothing laid out and no line landed".to_owned(),
                    })
                });
        };
        let refs = BuiltRefs::new(domains.sessions().recording());
        let carried = if all {
            self.stats.begins("build_journal");
            refs.built_all()
        } else {
            refs.carried()
        };
        carried.map_err(unreadable)
    }

    /// The domains staged on the cache, if they are not and a state area
    /// is laid out; whether they are.
    fn stage_domains(&mut self, how: Staging) -> Result<bool, ServiceError> {
        if self.domains.is_some() {
            return Ok(true);
        }
        let state = self.cache.state();
        if !self.cache.history().exists() {
            return Ok(false);
        }
        let Some(launcher) = self.launcher.take() else {
            return Ok(false);
        };
        let hold = self.phase().and_then(hold_of);
        let (minter, cap, at, upkeep, retry) = launcher.into_parts();
        let mut area = TreeStateArea::at(&state)
            .with_upkeep(upkeep)
            .with_rules(self.volume.exclude.clone(), self.volume.attributes.clone());
        let pod_of = |uid: Option<Label>| PodContext {
            pod_uid: uid,
            ..PodContext::default()
        };
        let (pod, resume) = match how {
            Staging::For(hold) => (pod_of(Some(hold)), None),
            Staging::AsIs => {
                area.open(&at)?;
                let state = area.volume_state()?;
                (pod_of(hold.clone()), Some(state))
            }
        };
        let stage = HomeStage {
            home: &self.volume.home,
            pod: &pod,
            anew: false,
            resume,
        };
        let domains = Domains::stage_area(
            &state,
            area,
            (minter, cap, at, retry),
            &self.settings,
            Some(stage),
        )?;
        self.domains = Some(domains);
        self.lead_followers();
        Ok(true)
    }

    /// The lay-out at the landed take: any earlier lay-out of this cache
    /// removed (nothing was served from it), the state area laid out at the
    /// line's snapshot from `fetch.git` with the volume's rule files and
    /// includes, `fetch.git` removed, the home rebound with the state
    /// area's repository as its objects, and the domains staged anew for
    /// the publishing pod.
    fn lay_out(&mut self) -> Result<(), ServiceError> {
        let Some(landed) = self.landed.clone() else {
            return self.refuse(Effect::LayOut).map(drop);
        };
        if self.domains.is_some() {
            return self.refuse(Effect::LayOut).map(drop);
        }
        let state = self.cache.state();
        let fetched = self.cache.fetched();
        // An earlier lay-out's state area (a restart's): its history, where
        // the home's fetches landed, is what the lay-out copies from.
        self.set_aside()?;
        let snapshot = cache::line_snapshot(
            &fetched,
            &self.volume.identity,
            landed.value(),
            landed.line().tips(),
        )?;
        let Some(launcher) = self.launcher.take() else {
            return self.refuse(Effect::LayOut).map(drop);
        };
        let (minter, cap, at, upkeep, retry) = launcher.into_parts();
        let mut area = TreeStateArea::at(&state)
            .with_upkeep(upkeep)
            .with_rules(self.volume.exclude.clone(), self.volume.attributes.clone());
        let laid = area.lay_out(&self.volume.identity, &snapshot, &fetched, &at)?;
        let left = u64::try_from(laid.forks_left.len()).unwrap_or(u64::MAX);
        self.stats.update(|stats| stats.forks_left = left);
        if !self.volume.includes.is_empty() {
            operator_settings::write_includes(&state, &self.volume.includes)?;
        }
        let hold = self.phase().and_then(hold_of).ok_or(ServiceError::NoPod)?;
        let pod = self.pod.clone().unwrap_or_else(|| PodContext {
            pod_uid: Some(hold.clone()),
            ..PodContext::default()
        });
        let stage = HomeStage {
            home: &self.volume.home,
            pod: &pod,
            anew: true,
            resume: None,
        };
        let domains = Domains::stage_area(
            &state,
            area,
            (minter, cap, at, retry),
            &self.settings,
            Some(stage),
        )?;
        self.domains = Some(domains);
        remove_dir(&fetched)?;
        self.worker.bind(hold, self.cache.history());
        eprintln!(
            "tree CacheLaidOut: {}: at {} of the home {}{}",
            self.volume.identity.name,
            landed.value(),
            self.volume.home,
            if laid.forks_left.is_empty() {
                String::new()
            } else {
                format!("; {} fork(s) left on the home", laid.forks_left.len())
            }
        );
        Ok(())
    }

    /// A kept state area that will not be reopened set aside before a take:
    /// its history becomes `fetch.git` (unless one is there), where the
    /// home's fetches land, so they bring only the difference, and the rest
    /// is removed. Nothing but this lay-out's own, or a kept cache the take
    /// reopens, is ever staged from the state area.
    fn set_aside(&mut self) -> Result<(), ServiceError> {
        let (state, fetched) = (self.cache.state(), self.cache.fetched());
        if !state.exists() {
            return Ok(());
        }
        if !fetched.join("HEAD").exists() && self.cache.history().exists() {
            remove_dir(&fetched)?;
            rename_dir(&self.cache.history(), &fetched)?;
        }
        remove_dir(&state)
    }

    /// A kept cache reopened at the landed take, which followed the line
    /// it settled at: its state area as it is (nothing fetched, no
    /// `fetch.git`), the volume's includes written again, and the domains
    /// staged anew for the publishing pod.
    fn reopen(&mut self) -> Result<(), ServiceError> {
        let Some(landed) = self.landed.clone() else {
            return self.refuse(Effect::Reopen).map(drop);
        };
        if self.domains.is_some() || !self.cache.history().exists() {
            return self.refuse(Effect::Reopen).map(drop);
        }
        let Some(launcher) = self.launcher.take() else {
            return self.refuse(Effect::Reopen).map(drop);
        };
        let state = self.cache.state();
        if !self.volume.includes.is_empty() {
            operator_settings::write_includes(&state, &self.volume.includes)?;
        }
        let (minter, cap, at, upkeep, retry) = launcher.into_parts();
        let area = TreeStateArea::at(&state)
            .with_upkeep(upkeep)
            .with_rules(self.volume.exclude.clone(), self.volume.attributes.clone());
        let hold = self.phase().and_then(hold_of).ok_or(ServiceError::NoPod)?;
        let pod = self.pod.clone().unwrap_or_else(|| PodContext {
            pod_uid: Some(hold.clone()),
            ..PodContext::default()
        });
        let stage = HomeStage {
            home: &self.volume.home,
            pod: &pod,
            anew: true,
            resume: None,
        };
        let domains = Domains::stage_area(
            &state,
            area,
            (minter, cap, at, retry),
            &self.settings,
            Some(stage),
        )?;
        self.domains = Some(domains);
        eprintln!(
            "tree CacheReopened: {}: the cache kept on this node is served again at {} of the \
             home {}; nothing was fetched",
            self.volume.identity.name,
            landed.value(),
            self.volume.home
        );
        Ok(())
    }

    /// The host's end: the watches cancelled, the followers' last push
    /// within the push grace, the domains dropped, the worker stopped and
    /// joined; nothing more is served.
    fn end(&mut self, turn: &mut HomeTurn) {
        for watch in [self.watch.take(), self.leaving.take()]
            .into_iter()
            .flatten()
        {
            watch.cancel();
        }
        if let Some(mut domains) = self.domains.take() {
            domains.stop_mirrors(self.volume.push_grace);
            drop(domains);
        }
        self.worker.stop();
        self.queue.clear();
        self.busy = None;
        self.parked.clear();
        self.confirm = false;
        self.asked = None;
        turn.ended = true;
    }

    /// The cache kept on this node, its record `Settled`, and the host
    /// ended: nothing is removed until the volume is evicted ([`evict`]).
    fn keep(&mut self, turn: &mut HomeTurn) {
        self.end(turn);
        eprintln!(
            "tree CacheKept: {}: the cache holds nothing the home {} lacks; kept on this node{} \
             until its volume is gone",
            self.volume.identity.name,
            self.volume.home,
            match self.phase() {
                Some(Phase::Settled { line: Some(line) }) => format!(" at {line}"),
                _ => String::new(),
            }
        );
    }

    /// Settled at a line with no state area laid out (an Unpublish after
    /// the take landed and before the lay-out finished): no cache can be
    /// reopened at that line, so none is kept.
    fn nothing_to_reopen(&self) -> bool {
        matches!(self.phase(), Some(Phase::Settled { line: Some(_) }))
            && !self.cache.history().exists()
    }

    /// A cache settled with nothing to reopen removed at once, as an
    /// eviction removes it (`PhaseEvent::Evict`): the home holds everything
    /// it recorded, and the next Publish lays it out anew.
    fn not_kept(&mut self, turn: &mut HomeTurn) -> Result<(), ServiceError> {
        eprintln!(
            "tree CacheNotKept: {}: settled before its lay-out finished; nothing to reopen, so \
             the cache is removed",
            self.volume.identity.name
        );
        self.apply(PhaseEvent::Evict, turn)?;
        Ok(())
    }

    /// The cache removed: the host ended, then the cache's files removed
    /// with the record last.
    fn remove(&mut self, turn: &mut HomeTurn) -> Result<(), ServiceError> {
        self.end(turn);
        self.cache.remove(&self.lock)?;
        self.record = None;
        eprintln!(
            "tree CacheRemoved: {}: the cache holds nothing the home {} lacks; removed",
            self.volume.identity.name, self.volume.home
        );
        Ok(())
    }
}

/// What [`evict`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Evicted {
    /// The cache was removed, its record last.
    Removed,
    /// No cache is on this node.
    Absent,
    /// The cache holds what its home may lack (its phase): left as it is;
    /// its host settles it.
    NotSettled(Box<Phase>),
}

/// A settled cache of a volume that is gone, removed from this node by its
/// eviction (the plugin's `agentfs evict`, docs/csi.md): `Evict` stepped
/// from the record, `Removing` written by [`Writer::Evict`], then the cache
/// removed with the record last. `lock` is the cache's, which no host
/// holds meanwhile. A removal an earlier eviction or host left is carried
/// out again; a directory with no record is a removal that stopped after
/// the record went.
///
/// # Errors
///
/// [`ServiceError::CacheDir`]: the record unreadable or of another volume,
/// or a file not removed; [`ServiceError::PhaseRefused`]: the step asked
/// for anything but the removal.
pub fn evict(cache: &CacheDir, lock: CacheLock) -> Result<Evicted, ServiceError> {
    let Some(record) = cache.read().map_err(CacheError::from)? else {
        if !cache.dir().exists() {
            return Ok(Evicted::Absent);
        }
        cache.remove(&lock)?;
        return Ok(Evicted::Removed);
    };
    let stepped = match step(Some(&record.phase), PhaseEvent::Evict) {
        Ok(stepped) => stepped,
        Err(_) => return Ok(Evicted::NotSettled(Box::new(record.phase))),
    };
    if stepped.next != Some(Phase::Removing) || stepped.effects != [Effect::Remove] {
        return Err(ServiceError::PhaseRefused(Box::new(Refused {
            phase: Some(Box::new(record.phase)),
            event: Box::new(PhaseEvent::Evict),
        })));
    }
    if record.phase != Phase::Removing {
        cache
            .clone()
            .write(Phase::Removing, Writer::Evict, &lock)
            .map_err(CacheError::from)?;
    }
    cache.remove(&lock)?;
    Ok(Evicted::Removed)
}

/// The phase's kind, whatever its fields.
/// A phase's kind, a fenced cache's open view and closed view told apart:
/// a save begun while a view was open cannot count as the save of what the
/// views recorded until they closed, so its answer is of a phase since left.
fn kind(phase: Option<&Phase>) -> Option<(std::mem::Discriminant<Phase>, bool)> {
    phase.map(|phase| {
        let view_open = matches!(
            phase,
            Phase::Fenced {
                view_open: true,
                ..
            }
        );
        (std::mem::discriminant(phase), view_open)
    })
}

/// A phase's name as its record spells it, and why it waits.
fn phase_name(phase: &Phase) -> (&'static str, &'static str) {
    match phase {
        Phase::LayingOut { .. } => ("laying_out", "none"),
        Phase::Serving { .. } => ("serving", "none"),
        Phase::Leaving { blocked, .. } => (
            "leaving",
            match blocked {
                None => "none",
                Some(Blocked::Building) => "building",
                Some(Blocked::ForksLive) => "forks_live",
                Some(Blocked::HomeUnreachable) => "home_unreachable",
                Some(Blocked::Refused) => "refused",
            },
        ),
        Phase::Settled { .. } => ("settled", "none"),
        Phase::Fenced { .. } => ("fenced", "none"),
        Phase::Removing => ("removing", "none"),
    }
}

/// An effect's name, as the `steps` of [`HostNow`] spell it.
fn effect_name(effect: Effect) -> &'static str {
    match effect {
        Effect::Read => "read",
        Effect::Take => "take",
        Effect::Send => "send",
        Effect::Judge => "judge",
        Effect::Confirm => "confirm",
        Effect::Reach => "reach",
        Effect::FetchHistory => "fetch_history",
        Effect::LayOut => "lay_out",
        Effect::Reopen => "reopen",
        Effect::RunPatches => "run_patches",
        Effect::Stage => "stage",
        Effect::OpenView => "open_views",
        Effect::Release => "release",
        Effect::SaveFenced => "save_fenced",
        Effect::CloseView => "close_views",
        Effect::Remove => "remove",
        Effect::Keep => "keep",
    }
}

/// The hold a phase writes the line as.
fn hold_of(phase: &Phase) -> Option<Label> {
    match phase {
        Phase::LayingOut { pod, .. } => Some(pod.clone()),
        Phase::Serving { hold, .. } | Phase::Leaving { hold, .. } | Phase::Fenced { hold, .. } => {
            Some(hold.clone())
        }
        Phase::Settled { .. } | Phase::Removing => None,
    }
}

/// The last value a phase says this hold landed.
fn line_of(phase: &Phase) -> Option<LineValue> {
    match phase {
        Phase::LayingOut { line, .. } => *line,
        Phase::Serving { line, .. } | Phase::Leaving { line, .. } => Some(*line),
        Phase::Settled { line } => *line,
        Phase::Fenced { .. } | Phase::Removing => None,
    }
}

/// `phase` holding `value` as its pending; none for a phase that holds no
/// pending.
fn with_pending(phase: &Phase, value: LineValue) -> Option<Phase> {
    let mut phase = phase.clone();
    match &mut phase {
        Phase::LayingOut { pending, .. }
        | Phase::Serving { pending, .. }
        | Phase::Leaving { pending, .. } => *pending = Some(value),
        Phase::Settled { .. } | Phase::Fenced { .. } | Phase::Removing => return None,
    }
    Some(phase)
}

/// Where the home's fetches land for `cache`: `fetch.git` while it exists
/// (a lay-out's, until the state area holds everything), else the state
/// area's repository when there is one (a cache laid out, or kept: a fetch
/// then brings only the difference), else a new `fetch.git`.
fn objects_for(cache: &CacheDir) -> PathBuf {
    let fetched = cache.fetched();
    if !fetched.join("HEAD").exists() && cache.history().exists() {
        cache.history()
    } else {
        fetched
    }
}

/// A bare repository at `path`, made when absent.
fn init_bare(path: &Path) -> Result<(), ServiceError> {
    if path.join("HEAD").exists() {
        return Ok(());
    }
    let io = |source: std::io::Error| {
        ServiceError::CacheDir(CacheError::Io {
            path: path.to_path_buf(),
            source,
        })
    };
    std::fs::create_dir_all(path).map_err(io)?;
    let git =
        agentfs_git::git_cli::find_git().ok_or(ServiceError::HomeProgram(BindError::NoGit))?;
    let out = agentfs_git::git_cli::command(&git, path)
        .args(["init", "--quiet", "--bare"])
        .output()
        .map_err(io)?;
    if out.status.success() {
        Ok(())
    } else {
        Err(io(std::io::Error::other(format!(
            "git init: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))))
    }
}

/// `from` renamed to `to`, durably.
fn rename_dir(from: &Path, to: &Path) -> Result<(), ServiceError> {
    let io = |source: std::io::Error| {
        ServiceError::CacheDir(CacheError::Io {
            path: from.to_path_buf(),
            source,
        })
    };
    std::fs::rename(from, to).map_err(io)?;
    for dir in [from.parent(), to.parent()].into_iter().flatten() {
        std::fs::File::open(dir)
            .and_then(|dir| dir.sync_all())
            .map_err(io)?;
    }
    Ok(())
}

/// `path` and everything under it removed; none is fine.
fn remove_dir(path: &Path) -> Result<(), ServiceError> {
    match std::fs::remove_dir_all(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(ServiceError::CacheDir(CacheError::Io {
                path: path.to_path_buf(),
                source: e,
            }))
        }
        _ => Ok(()),
    }
}

fn unreadable(e: StoreError) -> ServiceError {
    ServiceError::Volume(VolumeError::Unreadable(e.to_string()))
}

fn remote_text(failure: &RemoteFailure) -> String {
    match failure {
        RemoteFailure::NotSent { label, message } | RemoteFailure::Unknown { label, message } => {
            format!("{label:?}: {message}")
        }
        RemoteFailure::Cancelled => "cancelled by the stop".to_owned(),
    }
}

/// What a [`Watch`] waits for.
#[derive(Debug, Clone, Copy)]
enum Since {
    /// The one wait for every record appended.
    All,
    /// Each point built past this one, the first at once when the journal
    /// is already past it; with none, past the watch's first read.
    Point(Option<BuiltPoint>),
}

/// A thread waiting on the journal's built points: each new one, or the
/// one wait for every record appended, handed to the host as a wake.
struct Watch {
    refs: Arc<BuiltRefs>,
    thread: Option<JoinHandle<()>>,
}

impl Watch {
    fn start(
        refs: BuiltRefs,
        notify: HomeNotify,
        retry: RetrySchedule,
        since: Since,
    ) -> std::io::Result<Self> {
        let refs = Arc::new(refs);
        let waiting = Arc::clone(&refs);
        let thread = std::thread::Builder::new()
            .name("tree-home-built".to_owned())
            .spawn(move || watch(&waiting, &notify, retry, since))?;
        Ok(Self {
            refs,
            thread: Some(thread),
        })
    }

    /// The wait ended, and its thread joined.
    fn cancel(mut self) {
        self.refs.cancel();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Whether a call failed because the home was away. An answer git gives no
/// known reason for counts too: it only makes the next call come sooner.
fn not_reached(failure: &RemoteFailure) -> bool {
    matches!(
        failure,
        RemoteFailure::NotSent { label, .. } | RemoteFailure::Unknown { label, .. }
            if *label == AlarmLabel::Unreachable
    )
}

/// The watch's thread: a failed read is retried on the schedule; the stop
/// ends it.
fn watch(refs: &BuiltRefs, notify: &HomeNotify, retry: RetrySchedule, since: Since) {
    let mut failures = 0u32;
    let (all, mut after) = match since {
        Since::All => (true, None),
        Since::Point(from) => (false, from),
    };
    loop {
        let read = match (all, after) {
            (true, _) => refs.built_all(),
            (false, None) => refs.carried(),
            (false, Some(at)) => refs.next(at),
        };
        match read {
            Ok(carried) => {
                failures = 0;
                if all {
                    notify(HomeEvent::Woke(HomeWoke(Wake::Built { all: true })));
                    return;
                }
                if after.is_some() {
                    notify(HomeEvent::Woke(HomeWoke(Wake::Built { all: false })));
                }
                after = Some(carried.at);
            }
            Err(StoreError::Stopped) => return,
            Err(e) => {
                failures = failures.saturating_add(1);
                let delay = retry.delay(failures);
                eprintln!(
                    "tree HomeBuiltUnread: the built values not read: {e}; read again in {delay:?}"
                );
                if refs.rest(delay).is_err() {
                    return;
                }
            }
        }
    }
}

/// One call on the home, on the worker's thread.
enum Call {
    Read,
    Take(LineSeen, TakeGrant),
    Stage(Landed, Carried),
    Release(Landed, Carried),
    Send(Recorded<PendingLine>),
    Judge(Recorded<PendingLine>),
    Confirm(LineValue),
    Reach(Carried),
    FetchHistory(Landed),
    SaveFenced(Carried),
}

enum Job {
    /// The lease as `hold`, its fetches landing in `objects`.
    Bind { hold: Label, objects: PathBuf },
    Run {
        epoch: u64,
        effect: Effect,
        call: Box<Call>,
    },
}

/// The host's worker thread, `tree-home`: it owns the lease on the home and
/// runs each call in order.
struct Worker {
    jobs: Option<mpsc::Sender<Job>>,
    thread: Option<JoinHandle<()>>,
    stop: Arc<PushStop>,
}

impl Worker {
    fn start(bound: Bound, notify: HomeNotify) -> Result<Self, ServiceError> {
        let (jobs, received) = mpsc::channel();
        let stop = Arc::clone(&bound.stop);
        let thread = std::thread::Builder::new()
            .name("tree-home".to_owned())
            .spawn(move || work(bound, &received, &notify))
            .map_err(ServiceError::MirrorThread)?;
        Ok(Self {
            jobs: Some(jobs),
            thread: Some(thread),
            stop,
        })
    }

    fn send(&self, job: Job) {
        if let Some(jobs) = &self.jobs {
            // A worker that ended answers nothing: the host's caller ends.
            let _ = jobs.send(job);
        }
    }

    fn bind(&self, hold: Label, objects: PathBuf) {
        self.send(Job::Bind { hold, objects });
    }

    fn call(&self, epoch: u64, effect: Effect, call: Call) {
        self.send(Job::Run {
            epoch,
            effect,
            call: Box::new(call),
        });
    }

    /// No more calls; the call in flight runs to its end and the thread is
    /// joined.
    fn stop(&mut self) {
        self.jobs = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    /// No more calls, and the one in flight cancelled where it has not
    /// begun to send (a push to a path home runs to its end); the thread is
    /// left to end.
    fn abandon(&mut self) {
        self.jobs = None;
        self.stop.cancel();
        self.thread = None;
    }
}

/// The worker's own state: how to bind the home, and the lease once bound.
struct Bound {
    spec: RemoteSpec,
    kept: PathBuf,
    identity: VolumeIdentity,
    stop: Arc<PushStop>,
    objects: PathBuf,
    hold: Option<Label>,
    lease: Option<HomeLease<GitProgram>>,
}

impl Bound {
    fn lease(&mut self) -> Result<&mut HomeLease<GitProgram>, String> {
        if self.lease.is_none() {
            let hold = self
                .hold
                .clone()
                .ok_or_else(|| "no hold to write the line as".to_owned())?;
            let program = GitProgram::bind(
                &self.spec,
                &self.kept,
                &self.objects,
                Arc::clone(&self.stop),
            )
            .map_err(|e| e.to_string())?
            .with_steps(Prefix::of(&self.identity.name).steps(StepWriter::Hold(&hold)));
            self.lease = Some(HomeLease::new(program, self.identity.clone(), hold));
        }
        self.lease
            .as_mut()
            .ok_or_else(|| "the home is not bound".to_owned())
    }

    fn answer(&mut self, call: Call) -> Answered {
        let unbound = |message: String| {
            LeaseError::Remote(RemoteFailure::NotSent {
                label: AlarmLabel::Local,
                message,
            })
        };
        let lease = match self.lease() {
            Ok(lease) => lease,
            Err(message) => {
                return match call {
                    Call::Read => Answered::Read(Err(unbound(message))),
                    Call::Take(..) | Call::Stage(..) | Call::Release(..) => {
                        Answered::Prepared(Err(Prep::Unbound(message)))
                    }
                    Call::Send(_) => Answered::Sent(WriteResult::JudgeNext {
                        label: AlarmLabel::Local,
                        message,
                    }),
                    Call::Judge(_) | Call::Confirm(_) => Answered::Judged(Err(unbound(message))),
                    Call::Reach(_) => Answered::Reached(Err(unbound(message))),
                    Call::FetchHistory(_) => Answered::Fetched(Err(unbound(message))),
                    Call::SaveFenced(_) => Answered::Saved(Err(unbound(message))),
                };
            }
        };
        match call {
            Call::Read => Answered::Read(lease.read()),
            Call::Take(seen, grant) => {
                Answered::Prepared(lease.prepare_take(&seen, &grant).map_err(Prep::Take))
            }
            Call::Stage(from, tips) => {
                Answered::Prepared(lease.prepare_stage(&from, &tips).map_err(Prep::Lease))
            }
            Call::Release(from, tips) => {
                Answered::Prepared(lease.prepare_release(&from, &tips).map_err(Prep::Lease))
            }
            Call::Send(pending) => Answered::Sent(lease.send(&pending)),
            Call::Judge(pending) => Answered::Judged(lease.judge(&pending)),
            Call::Confirm(last) => Answered::Judged(lease.confirm(&last)),
            Call::Reach(tips) => Answered::Reached(lease.reaches_all(&tips)),
            Call::FetchHistory(at) => Answered::Fetched(lease.fetch_history(&at)),
            Call::SaveFenced(tips) => Answered::Saved(lease.save_fenced(&tips)),
        }
    }
}

/// The worker's thread: each job in order until the host stops sending.
fn work(mut bound: Bound, jobs: &mpsc::Receiver<Job>, notify: &HomeNotify) {
    while let Ok(job) = jobs.recv() {
        match job {
            Job::Bind { hold, objects } => {
                bound.hold = Some(hold);
                bound.objects = objects;
                bound.lease = None;
            }
            Job::Run {
                epoch,
                effect,
                call,
            } => {
                let answered = Box::new(bound.answer(*call));
                notify(HomeEvent::Woke(HomeWoke(Wake::Done {
                    epoch,
                    effect,
                    answered,
                })));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a home that was not reached is asked soon: a refused login waits
    /// for the schedule. Mutation: count every failure as not reached → red.
    #[test]
    fn a_refused_login_is_not_a_home_away() {
        let failure = |label| RemoteFailure::NotSent {
            label,
            message: String::new(),
        };
        assert!(not_reached(&failure(AlarmLabel::Unreachable)));
        for label in [AlarmLabel::Auth, AlarmLabel::RefLocked, AlarmLabel::Local] {
            assert!(!not_reached(&failure(label)), "{label:?}");
        }
        assert!(!not_reached(&RemoteFailure::Cancelled));
    }
}
