//! What `mount` and `host` share once their flags are read (docs/trees.md,
//! "Volume lifecycle"): the volume staged and its domains restored as one
//! launcher through the service (`agentfs_service::Domains`), whose take
//! worker lands the forks, what a kill left of a restore, a revert or a
//! patch finished and the patch queue run before any view is bound
//! (`crate::patch_cmd::at_boot`), the view host started and its page dropper given
//! to that worker, the domains settled at each landing and failed take,
//! each view's client detached as its view ends (a view at a mounted point
//! holding a mirrored remote's credential refused before it mounts), the drain at a stop (every client of the launcher ended, every
//! view closed) until Volume releases, and the mirrors' last push within
//! the push grace. A remote-backed volume's host serves the same loop on
//! the domains its [`HomeHost`] stages ([`Held::Home`]): the view host
//! starts only once the host asks for its views (`HostWork::OpenViews`),
//! the patch queue runs when it asks (`HostWork::RunPatches`), and the
//! views close and the drain runs when it asks (`HostWork::CloseViews`),
//! each result fed back. One channel carries every trigger of the loop; a
//! [`Driver`] adds the command's own. It wires domains to adapters and
//! decides nothing.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::Duration;

use agentfs_contracts::caps::IntegratorCap;
use agentfs_contracts::clients::{Binding, ClientId};
use agentfs_contracts::patches::QueueCounts;
use agentfs_contracts::views::{MountOptions, MountPoint, ViewError, ViewId, Views};
use agentfs_contracts::volume::VolumeError;
use agentfs_engine::operator_settings::OperatorSettings;
use agentfs_fuse::stale::{MountState, mount_state};
use agentfs_fuse::tree_view::{HostEvent, OpenFiles, ViewHost};
use agentfs_service::{
    CredentialUnderView, Domains, Fetch, FetchHold, HomeEvent, HomeHost, HomeTurn, HostWork,
    Launcher, QueueRun, ServiceError, TakeEvent, Unstaged,
};
use agentfs_transport::stop::PushStop;
use anyhow::{Context as _, Result, bail};
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

use super::{busy, other_format};

/// Every trigger of the loop, on its one channel: the view host's events,
/// the take worker's landings and failed takes, a stop (SIGTERM or SIGINT,
/// or the command's own), a remote-backed host's own wakes, and the
/// command's own triggers.
pub(super) enum Trigger<T> {
    Host(HostEvent),
    /// A [`HomeHost`]'s own wake (`HomeNotify`), fed back to it.
    Home(HomeEvent),
    /// The service's take worker landed a take, or failed one
    /// (`TakeEvent::Landed`, `TakeEvent::Failed`), or recording stopped
    /// (`TakeEvent::Stopped`).
    Took,
    /// The volume's inbox may have changed (`super::inbox_watch`): the queue
    /// runs live, its inbox fetched first when `fetch`.
    Inbox {
        fetch: bool,
    },
    Stop,
    Own(T),
}

/// A volume staged and its domains restored, before its view host starts.
pub(super) struct Staged<T> {
    pub(super) domains: Domains,
    /// How the patch queue stands, from the boot's run on: what the patch
    /// gauges read.
    pub(super) patches: PatchReadings,
    /// What its live runs act as and read.
    live: LiveQueue,
    /// The boot's fetch failed or was given up for the time a start may
    /// take: the served volume fetches again.
    fetch_again: bool,
    pub(super) sender: mpsc::Sender<Trigger<T>>,
    triggers: mpsc::Receiver<Trigger<T>>,
}

/// How the patch queue stands, as its last run left it: what the patch
/// gauges read (`agentfs.patch.*`, docs/telemetry.md), shared by the loop
/// that runs the queue and the gauges that read it.
#[derive(Clone, Default)]
pub(super) struct PatchReadings(Arc<Mutex<Readings>>);

#[derive(Default)]
struct Readings {
    now: PatchesNow,
    /// The served volume's last fetch failed: patches may wait at the remote
    /// that it cannot see, whatever its runs of the inbox find.
    unfetched: bool,
}

/// What [`PatchReadings`] holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct PatchesNow {
    pub(super) counts: QueueCounts,
    /// The last live run stopped at an at-start patch with a live patch
    /// behind it (ledger R19.3).
    pub(super) waiting: bool,
}

impl PatchReadings {
    /// As the last run left it, and blocked too while the patch remote
    /// cannot be fetched from.
    pub(super) fn now(&self) -> PatchesNow {
        let readings = self.readings();
        let mut now = readings.now;
        now.counts.blocked |= readings.unfetched;
        now
    }

    fn readings(&self) -> MutexGuard<'_, Readings> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A served volume's fetch ended.
    fn fetched(&self, failed: bool) {
        self.readings().unfetched = failed;
    }

    /// A start's run: its counts, and nothing waiting.
    pub(super) fn started(&self, counts: QueueCounts) {
        self.readings().now = PatchesNow {
            counts,
            waiting: false,
        };
    }

    /// A live run's counts and whether a live patch waits.
    fn live(&self, run: &QueueRun) {
        self.readings().now = PatchesNow {
            counts: run.counts,
            waiting: run.waiting.is_some(),
        };
    }
}

/// What a node-homed volume's live runs act as and read: the integrator of
/// its boot, and the operator settings read at boot. A remote-backed
/// host's are its [`HomeServing`]'s.
struct LiveQueue {
    by: IntegratorCap,
    settings: OperatorSettings,
}

/// How long a volume whose state is its own, not a home remote's, waits at
/// its start for the patch remote, transfer included: a remote never keeps it
/// from serving.
const START_FETCH: Duration = Duration::from_secs(30);

/// How far such a volume's start is held by its fetch: [`START_FETCH`], or
/// its stop.
pub(super) fn start_hold() -> FetchHold {
    FetchHold {
        within: Some(START_FETCH),
        stop: Arc::default(),
    }
}

/// Installs the stop on SIGTERM and SIGINT, then stages the volume as
/// `launcher` with the operator settings read at boot
/// ([`Domains::stage`]: it recovers it, and never creates one; the lag
/// gate's overlay limit is set before any view opens; Trees and Clients
/// are restored on one store), finishes what a kill left of an integrator's
/// change as `by`, before any view is bound, with `observe` called first, so
/// the queue's landings show
/// ([`Domains::finish_integrations`]: a failure is the line `tree
/// IntegrationFailed: <error>` and never fails the boot), runs the patch
/// queue as `by` (`crate::patch_cmd::at_boot`, which never fails the boot
/// either; its fetch holds the boot as `hold` says), and follows the files
/// branch ([`Domains::follow_branches`]). A stop while it boots cancels that
/// fetch and waits in the channel for the loop, so
/// the boot ends and the volume drains, never killed by the signal's
/// default. `Err` holds the exit status of a refusal: busy (75) or another
/// format (1).
///
/// # Errors
///
/// A failed stage or restore, or signal install.
pub(super) fn stage<T: Send + 'static>(
    state: &Path,
    launcher: Launcher,
    by: &IntegratorCap,
    settings: &OperatorSettings,
    hold: &FetchHold,
    observe: impl FnOnce(&Domains),
) -> Result<std::result::Result<Staged<T>, ExitCode>> {
    stage_with(state, by, settings, hold, observe, || {
        Domains::stage(state, launcher, settings)
    })
}

fn stage_with<T: Send + 'static>(
    state: &Path,
    by: &IntegratorCap,
    settings: &OperatorSettings,
    hold: &FetchHold,
    observe: impl FnOnce(&Domains),
    staged: impl FnOnce() -> std::result::Result<Domains, ServiceError>,
) -> Result<std::result::Result<Staged<T>, ExitCode>> {
    let (sender, triggers) = mpsc::channel();
    stop_on_signals(sender.clone(), Arc::clone(&hold.stop))?;
    let mut domains = match staged() {
        Ok(domains) => domains,
        Err(ServiceError::Volume(VolumeError::Busy)) => return Ok(Err(busy())),
        Err(ServiceError::Volume(VolumeError::OtherFormat)) => {
            return Ok(Err(other_format(state)));
        }
        Err(ServiceError::Volume(e)) => bail!("opening tree state: {e}"),
        Err(e) => return Err(e.into()),
    };
    observe(&domains);
    if let Err(e) = domains.finish_integrations(by) {
        eprintln!("tree IntegrationFailed: {e}");
    }
    let patches = PatchReadings::default();
    let (counts, failed) = crate::patch_cmd::at_boot(&mut domains, by, state, settings, hold);
    patches.started(counts);
    // Last: a commit of the branch landing meanwhile would move the forks
    // those two write.
    domains.follow_branches()?;
    Ok(Ok(Staged {
        domains,
        patches,
        live: LiveQueue {
            by: by.clone(),
            settings: settings.clone(),
        },
        fetch_again: failed,
        sender,
        triggers,
    }))
}

/// Sends a [`Trigger::Stop`] at each SIGTERM or SIGINT, from a thread of its
/// own: installed before the volume is staged, so a signal while it boots
/// waits in the channel for the loop, and cancels the boot's `fetch`.
pub(super) fn stop_on_signals<T: Send + 'static>(
    sender: mpsc::Sender<Trigger<T>>,
    fetch: Arc<PushStop>,
) -> Result<()> {
    let mut signals = Signals::new([SIGTERM, SIGINT]).context("installing signal handlers")?;
    std::thread::Builder::new()
        .name("tree-signals".into())
        .spawn(move || {
            for _ in signals.forever() {
                fetch.cancel();
                if sender.send(Trigger::Stop).is_err() {
                    break;
                }
            }
        })
        .context("starting the signal thread")?;
    Ok(())
}

/// What a command adds to the shared loop.
pub(super) trait Driver<T> {
    /// A stop has come (SIGTERM, SIGINT, or a [`Trigger::Stop`] of the
    /// command's): before the volume unstages.
    fn stopping(&mut self, serving: &mut Serving<T>);
    /// A view's mount is gone and its client detached.
    fn view_ended(&mut self, serving: &mut Serving<T>, view: ViewId);
    /// One of the command's own triggers.
    fn own(&mut self, serving: &mut Serving<T>, trigger: T);
    /// A remote-backed host's views began, or stopped, being served
    /// ([`Serving::serves`]): requests held for them are looked at again.
    fn serving_changed(&mut self, _serving: &mut Serving<T>) {}
}

/// Whose domains a [`Serving`] serves.
#[allow(
    clippy::large_enum_variant,
    reason = "one per process, never moved in a loop"
)]
pub(super) enum Held {
    /// A volume of its own, staged at boot.
    Volume(Domains),
    /// A remote-backed volume's cache: its host stages the domains when an
    /// effect first needs them.
    Home(Box<HomeServing>),
}

/// What a remote-backed host's loop keeps beside its [`HomeHost`].
pub(super) struct HomeServing {
    pub(super) host: HomeHost,
    /// The integrator a lay-out's patch run and finish act as.
    pub(super) by: IntegratorCap,
    pub(super) settings: OperatorSettings,
    /// How far a lay-out's fetch may hold it: a stop cancels it.
    hold: FetchHold,
    /// The cache's state area.
    pub(super) state: PathBuf,
    /// `HostWork::CloseViews` asked: once every view has ended and Volume
    /// released, the view host stops and `ViewClosed` is fed.
    closing: bool,
    /// The host removed its cache: nothing more is served.
    pub(super) ended: bool,
    /// The volume's gauges, once its domains are staged.
    pub(super) gauges: Option<Box<dyn std::any::Any>>,
    /// Registers the volume's gauges on staged domains.
    observe: Observe,
    /// Registers history's lag, taken at the first turn that leaves the
    /// domains staged: before the patch queue runs, so a landing shows.
    observe_history: Option<ObserveHistory>,
}

/// Registers how far a staged volume's history trails, once.
pub(super) type ObserveHistory = Box<dyn FnOnce(&Domains)>;

/// Registers a staged volume's gauges, kept while the returned handle lives.
pub(super) type Observe = Box<dyn Fn(&Domains, PatchReadings) -> Option<Box<dyn std::any::Any>>>;

impl HomeServing {
    pub(super) fn new(
        host: HomeHost,
        by: IntegratorCap,
        settings: OperatorSettings,
        hold: FetchHold,
        state: PathBuf,
        observe: Observe,
        observe_history: ObserveHistory,
    ) -> Self {
        Self {
            host,
            by,
            settings,
            hold,
            state,
            closing: false,
            ended: false,
            gauges: None,
            observe,
            observe_history: Some(observe_history),
        }
    }

    /// History's lag registered, the first time the domains are staged.
    fn history_staged(&mut self) {
        if let Some(domains) = self.host.domains()
            && let Some(observe) = self.observe_history.take()
        {
            observe(domains);
        }
    }
}

/// Why [`Serving::open`] mounted no view.
#[derive(Debug, thiserror::Error)]
pub(super) enum OpenError {
    /// A mirrored remote's credential file is at or under the mount point,
    /// where the workload could read it.
    #[error(
        "remote {}'s {} {} is under the mount point, where the workload could read it: \
         keep a remote's credentials outside every view",
        .0.remote,
        .0.key,
        .0.path.display()
    )]
    Credential(CredentialUnderView),
    #[error(transparent)]
    View(#[from] ViewError),
}

/// A staged volume served: its domains, its view host, and each open view's
/// client.
pub(super) struct Serving<T> {
    held: Held,
    /// None for a remote-backed host until its views are asked for, and
    /// again once they are closed.
    host: Option<ViewHost>,
    /// Each open view's client: detached when the view ends.
    pub(super) views: BTreeMap<ViewId, ClientId>,
    triggers: mpsc::Receiver<Trigger<T>>,
    /// [`Self::leave`] was asked: the loop ends with the views left mounted.
    left: bool,
    /// Whether the end of recording ends the loop too
    /// ([`Serving::leave_when_stopped`]).
    leave_when_stopped: bool,
    /// [`Self::stop`] has run: the drain was asked for.
    stop_asked: bool,
    /// What a view host started later is given.
    sender: mpsc::Sender<Trigger<T>>,
    state: PathBuf,
    metrics_output: Option<PathBuf>,
    /// A remote-backed host's failure, which ends the loop.
    failed: Option<anyhow::Error>,
    /// Files open across every view of every view host it starts.
    files: Arc<OpenFiles>,
    /// How the patch queue stands: what the patch gauges read.
    patches: PatchReadings,
    /// A node-homed volume's live runs' integrator and settings.
    live: Option<LiveQueue>,
    /// The last live run left a live patch's take in flight: the next
    /// landing or failed take runs the queue live again.
    rerun: bool,
    /// The inbox's fetch, run on a thread of its own ([`Fetcher`]).
    fetcher: Arc<Fetcher>,
}

/// The inbox's fetch of a served volume, off the serving loop: one at a
/// time, so a remote that is slow to answer never holds the loop (a stop,
/// a take's trigger); a change heard while one runs fetches once more
/// after it. A fetch that failed is run again after [`RETRY_FIRST`], doubled
/// to [`RETRY_MOST`], or at the next change heard, until one succeeds. Each
/// fetch but such a retry's failure ends in [`Trigger::Inbox`] with no
/// fetch, and the loop runs the queue live then.
/// At the host's stop ([`Fetcher::end`]) no fetch starts again, and a running
/// one is cancelled and waited for, so no git fetch writes the state area
/// once the host has stopped.
#[derive(Default)]
struct Fetcher {
    /// (a fetch runs, another is asked after it, the host stopped).
    state: Mutex<(bool, bool, bool)>,
    /// Another was asked, or the host stopped: ends a retry's wait.
    asked: Condvar,
    /// The running thread.
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Cancels the running fetch; its time is not limited.
    hold: FetchHold,
}

/// How long after a failed fetch the next one runs; doubled at each failure.
const RETRY_FIRST: Duration = Duration::from_secs(5);
/// And at most.
const RETRY_MOST: Duration = Duration::from_secs(600);

/// How long a stop waits for the fetch it has cancelled: the git child's
/// end, or, from a path remote, the copy it finishes.
const FETCH_END: Duration = Duration::from_secs(10);

impl Fetcher {
    /// Asks for a fetch: `true` when the caller is to start the thread (no
    /// fetch runs), `false` when the running one will fetch again, or the
    /// host has stopped.
    fn ask(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.2 {
            false
        } else if state.0 {
            state.1 = true;
            self.asked.notify_all();
            false
        } else {
            *state = (true, false, false);
            true
        }
    }

    /// A fetch ended: `true` when another was asked meanwhile and the host
    /// has not stopped (the thread fetches again), else the thread ends.
    /// After a failure, `retry`, one is asked once that time has passed.
    fn again(&self, retry: Option<Duration>) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(retry) = retry {
            let timed_out;
            (state, timed_out) = self
                .asked
                .wait_timeout_while(state, retry, |state| !state.1 && !state.2)
                .unwrap_or_else(PoisonError::into_inner);
            state.1 |= timed_out.timed_out();
        }
        if state.1 && !state.2 {
            state.1 = false;
            true
        } else {
            state.0 = false;
            state.1 = false;
            false
        }
    }

    /// The thread [`Fetcher::ask`] had started.
    fn started(&self, thread: std::thread::JoinHandle<()>) {
        *self.thread.lock().unwrap_or_else(PoisonError::into_inner) = Some(thread);
    }

    /// The host stops: no fetch starts again, and a running one is
    /// cancelled and joined, waited for at most [`FETCH_END`]; one still
    /// running then is logged (`tree PatchFetchLeft`).
    fn end(&self) {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).2 = true;
        self.asked.notify_all();
        self.hold.stop.cancel();
        let Some(thread) = self
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        else {
            return;
        };
        let deadline = std::time::Instant::now() + FETCH_END;
        while !thread.is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        if thread.is_finished() {
            let _ = thread.join();
        } else {
            eprintln!(
                "tree PatchFetchLeft: the inbox's fetch did not end within {}s of the stop",
                FETCH_END.as_secs()
            );
        }
    }
}

impl<T: Send + 'static> Serving<T> {
    /// Starts the view host over the staged volume, its events sent on the
    /// loop's channel, and observes the service's take worker
    /// ([`Domains::observe_takes`], which settles the domains): each take's
    /// changed files have their kernel pages dropped
    /// ([`ViewHost::page_dropper`]), then its landing or failure is a
    /// [`Trigger::Took`]. Answers the channel's sender too.
    ///
    /// # Errors
    ///
    /// The view host's start.
    pub(super) fn start(
        staged: Staged<T>,
        state: &Path,
        metrics_output: Option<&Path>,
    ) -> Result<(Self, mpsc::Sender<Trigger<T>>)> {
        let Staged {
            domains,
            patches,
            live,
            fetch_again,
            sender,
            triggers,
        } = staged;
        if fetch_again {
            // The receiver is held here: the send cannot fail.
            let _ = sender.send(Trigger::Inbox { fetch: true });
        }
        let mut serving = Self::new(Held::Volume(domains), sender.clone(), triggers, state);
        serving.patches = patches;
        serving.live = Some(live);
        serving.metrics_output = metrics_output.map(Path::to_path_buf);
        serving.start_views()?;
        Ok((serving, sender))
    }

    /// A remote-backed volume's host served: no view host until its
    /// [`HomeHost`] asks for the views.
    pub(super) fn home(
        home: HomeServing,
        sender: mpsc::Sender<Trigger<T>>,
        triggers: mpsc::Receiver<Trigger<T>>,
    ) -> Self {
        let state = home.state.clone();
        Self::new(Held::Home(Box::new(home)), sender, triggers, &state)
    }

    fn new(
        held: Held,
        sender: mpsc::Sender<Trigger<T>>,
        triggers: mpsc::Receiver<Trigger<T>>,
        state: &Path,
    ) -> Self {
        Self {
            held,
            host: None,
            views: BTreeMap::new(),
            triggers,
            left: false,
            leave_when_stopped: false,
            stop_asked: false,
            sender,
            state: state.to_path_buf(),
            metrics_output: None,
            failed: None,
            files: Arc::default(),
            patches: PatchReadings::default(),
            live: None,
            rerun: false,
            fetcher: Arc::default(),
        }
    }

    /// The inbox fetched from the patch remote on a thread of its own
    /// ([`Fetcher`]), then a live run with no fetch through the loop's
    /// channel. Settings the run refuses fetch nothing: the run logs them.
    fn fetch_inbox(&mut self) {
        let settings = match (&self.held, &self.live) {
            (Held::Volume(_), Some(live)) => live.settings.patches(),
            (Held::Volume(_), None) => return,
            (Held::Home(home), _) => home.settings.patches(),
        };
        let Ok(settings) = settings else {
            self.run_live(false);
            return;
        };
        let Some(recording) = self
            .staged()
            .map(|domains| Arc::clone(domains.sessions().recording()))
        else {
            return;
        };
        if !self.fetcher.ask() {
            return;
        }
        let (fetcher, sender, state, patches) = (
            Arc::clone(&self.fetcher),
            self.sender.clone(),
            self.state.clone(),
            self.patches.clone(),
        );
        let started = std::thread::Builder::new()
            .name("inbox-fetch".into())
            .spawn(move || {
                let mut retry = None;
                loop {
                    let fetched =
                        agentfs_service::fetch_inbox(&recording, &state, &settings, &fetcher.hold);
                    if let Err(e) = &fetched {
                        eprintln!(
                            "tree PatchFetchFailed: {e}; the queue runs with what the inbox holds"
                        );
                    }
                    let failed = matches!(fetched, Err(_) | Ok(Fetch::Failed(_)));
                    // A fetch the host's own stop cut says nothing of the remote.
                    if !fetcher.hold.stop.cancelled() {
                        patches.fetched(failed);
                    }
                    if !(failed && retry.is_some())
                        && sender.send(Trigger::Inbox { fetch: false }).is_err()
                    {
                        return;
                    }
                    retry = failed.then(|| {
                        retry.map_or(RETRY_FIRST, |last: Duration| (last * 2).min(RETRY_MOST))
                    });
                    if !fetcher.again(retry) {
                        return;
                    }
                }
            });
        match started {
            Ok(thread) => self.fetcher.started(thread),
            Err(e) => {
                eprintln!(
                    "tree PatchFetchFailed: starting the fetch: {e}; the queue runs with what the inbox holds"
                );
                self.patches.fetched(true);
                self.fetcher.again(None);
                self.run_live(false);
            }
        }
    }

    /// The volume's ref prefix; none while no domains are staged or once
    /// the actor stopped.
    pub(super) fn prefix(&mut self) -> Option<agentfs_contracts::replication::Prefix> {
        let actor = self.staged()?.sessions().recording().actor().ok()?;
        Some(agentfs_contracts::replication::Prefix::of(
            &actor.identity().name,
        ))
    }

    /// One live run of the queue (docs/patches.md, "Live patches"), its
    /// inbox fetched first when `fetch`: only while views are served and no
    /// stop was asked; a remote-backed host's cache that is leaving or
    /// fenced leaves its inbox for the next start. A run that leaves a live
    /// patch's take in flight runs again at the next landing or failed
    /// take.
    fn run_live(&mut self, fetch: bool) {
        if self.stop_asked || !self.serves() {
            return;
        }
        if fetch {
            self.fetch_inbox();
            return;
        }
        let state = self.state.clone();
        let run = match (&mut self.held, &self.live) {
            (Held::Volume(domains), Some(live)) => {
                crate::patch_cmd::live_run(domains, &live.by, &state, &live.settings, false)
            }
            (Held::Volume(_), None) => None,
            (Held::Home(home), _) => {
                let (by, settings) = (home.by.clone(), home.settings.clone());
                match home.host.domains() {
                    Some(domains) => {
                        crate::patch_cmd::live_run(domains, &by, &state, &settings, false)
                    }
                    None => None,
                }
            }
        };
        if let Some(run) = run {
            self.patches.live(&run);
            self.rerun = run.in_flight.is_some();
        }
    }

    /// Files open across every view it serves, for the host's telemetry.
    pub(super) fn open_files(&self) -> Arc<OpenFiles> {
        Arc::clone(&self.files)
    }

    /// The view host started on the staged domains, and the take worker
    /// observed.
    fn start_views(&mut self) -> Result<()> {
        let notify = {
            let sender = self.sender.clone();
            Arc::new(move |event: HostEvent| {
                // The receiver goes only once the loop has ended.
                let _ = sender.send(Trigger::Host(event));
            })
        };
        let state = self.state.clone();
        let metrics = self.metrics_output.clone();
        let took = self.sender.clone();
        let files = Arc::clone(&self.files);
        let domains = self.domains();
        let host = ViewHost::new(
            domains.sessions().clone(),
            &state,
            metrics.as_deref(),
            notify,
        )
        .context("serving tree views")?
        .with_open_files(files);
        let drop_pages = host.page_dropper();
        domains.observe_takes(Arc::new(move |event: TakeEvent<'_>| match event {
            TakeEvent::Changed(changed) => drop_pages(changed),
            // The receiver goes only once the loop has ended.
            TakeEvent::Landed | TakeEvent::Failed | TakeEvent::Stopped => {
                let _ = took.send(Trigger::Took);
            }
        }));
        self.host = Some(host);
        Ok(())
    }

    /// One call's turn of a remote-backed host: its work carried out in
    /// order, each result fed back, until none is left; then, if the views
    /// closed meanwhile, their end fed back.
    ///
    /// # Errors
    ///
    /// The host's refusal or failure (it ends: the next host resumes from
    /// its record), or the view host's start.
    pub(super) fn home_turn(&mut self, driver: &mut impl Driver<T>, turn: HomeTurn) -> Result<()> {
        let served = self.serves();
        let mut work: std::collections::VecDeque<HostWork> = turn.work.into();
        self.home_mut().ended |= turn.ended;
        self.home_mut().history_staged();
        while let Some(next) = work.pop_front() {
            let event = match next {
                HostWork::RunPatches => {
                    let home = self.home_mut();
                    let domains = home
                        .host
                        .domains()
                        .context("the host asked for a patch run with no domains staged")?;
                    if let Err(e) = domains.finish_integrations(&home.by) {
                        eprintln!("tree IntegrationFailed: {e}");
                    }
                    let (counts, _) = crate::patch_cmd::at_boot(
                        domains,
                        &home.by,
                        &home.state,
                        &home.settings,
                        &home.hold,
                    );
                    self.patches.started(counts);
                    HomeEvent::PatchesRun
                }
                HostWork::OpenViews => {
                    if self.host.is_none() {
                        self.start_views()?;
                        let patches = self.patches.clone();
                        let home = self.home_mut();
                        if let Some(domains) = home.host.domains() {
                            let gauges = (home.observe)(domains, patches);
                            home.gauges = gauges;
                        }
                    }
                    HomeEvent::ViewOpened
                }
                HostWork::CloseViews => {
                    self.home_mut().closing = true;
                    self.stop();
                    continue;
                }
            };
            let turn = self.home_mut().host.on(event)?;
            self.home_mut().ended |= turn.ended;
            self.home_mut().history_staged();
            work.extend(turn.work);
        }
        driver.serving_changed(self);
        // Patches pushed while the cache was not serving: its live queue
        // runs once it serves.
        if !served && self.serves() {
            self.run_live(true);
        }
        self.home_views_closed(driver)
    }

    /// A remote-backed host's views asked closed: once every view has ended
    /// and Volume released, the view host stopped and `ViewClosed` fed.
    fn home_views_closed(&mut self, driver: &mut impl Driver<T>) -> Result<()> {
        let Held::Home(home) = &mut self.held else {
            return Ok(());
        };
        if !home.closing
            || !self.views.is_empty()
            || !home
                .host
                .domains()
                .is_some_and(|d| d.released() || d.stopped())
        {
            return Ok(());
        }
        home.closing = false;
        if let Some(host) = self.host.take() {
            host.wait().context("serving tree views")?;
        }
        let turn = self.home_mut().host.on(HomeEvent::ViewClosed)?;
        self.home_turn(driver, turn)
    }

    /// The loop, until Volume releases (or, with the actor stopped, every
    /// view has ended), or a remote-backed host's cache is removed. Each
    /// trigger is an event: no flag is polled and no timer runs. A stopped
    /// actor records nothing more, so no drain can finish: serving ends once
    /// its views have, and [`Self::finish`] reports the stop. A remote-backed
    /// host's failure ends the loop with it.
    pub(super) fn run(&mut self, driver: &mut impl Driver<T>) -> Result<()> {
        loop {
            if self.leave_when_stopped && self.stopped() {
                self.leave();
            }
            let done = match &mut self.held {
                Held::Volume(domains) => {
                    domains.released() || (self.views.is_empty() && domains.stopped())
                }
                Held::Home(home) => home.ended,
            };
            if self.left || done {
                return Ok(());
            }
            let Some(trigger) = self.next() else {
                return Ok(());
            };
            match trigger {
                Trigger::Stop => {
                    driver.stopping(self);
                    if !self.left {
                        self.stop();
                    }
                }
                Trigger::Host(HostEvent::ViewEnded(view)) => {
                    if let Some(client) = self.views.remove(&view)
                        && let Some(domains) = self.staged()
                    {
                        domains.detach_all(&[client]);
                    }
                    driver.view_ended(self, view);
                    self.home_views_closed(driver)?;
                }
                // A failed take re-judges too: a drain does not wait for a
                // failing tree.
                Trigger::Took => {
                    if let Some(domains) = self.staged() {
                        domains.settle();
                    }
                    if std::mem::take(&mut self.rerun) {
                        self.run_live(false);
                    }
                    self.fork_ended(driver)?;
                    self.home_views_closed(driver)?;
                }
                Trigger::Inbox { fetch } => self.run_live(fetch),
                Trigger::Home(event) => {
                    let turn = self.home_mut().host.on(event)?;
                    self.home_turn(driver, turn)?;
                }
                Trigger::Own(own) => {
                    driver.own(self, own);
                    if let Some(e) = self.failed.take() {
                        return Err(e);
                    }
                    self.home_views_closed(driver)?;
                }
            }
        }
    }

    /// A remote-backed host told that a fork may have ended (a settle after
    /// a take, a `fork_end`): a release held by a live fork is judged
    /// again.
    pub(super) fn fork_ended(&mut self, driver: &mut impl Driver<T>) -> Result<()> {
        if self.home_serving().is_none() {
            return Ok(());
        }
        let turn = self.home_mut().host.on(HomeEvent::ForkEnded)?;
        self.home_turn(driver, turn)
    }
}

impl<T> Serving<T> {
    /// The staged domains.    ///
    /// # Panics
    ///
    /// On a remote-backed host before its domains are staged: callers ask
    /// only while [`Self::serves`] or after a view opened, when they are.
    pub(super) fn domains(&mut self) -> &mut Domains {
        match &mut self.held {
            Held::Volume(domains) => domains,
            #[allow(clippy::expect_used)]
            Held::Home(home) => home
                .host
                .domains()
                .expect("a remote-backed host's domains are staged while it serves"),
        }
    }

    /// The domains, if staged: always for a volume of its own.
    fn staged(&mut self) -> Option<&mut Domains> {
        match &mut self.held {
            Held::Volume(domains) => Some(domains),
            Held::Home(home) => home.host.domains(),
        }
    }

    /// Whether the actor has stopped; false while no domains are staged.
    pub(super) fn stopped(&mut self) -> bool {
        match &mut self.held {
            Held::Volume(domains) => domains.stopped(),
            Held::Home(home) => home.host.domains().is_some_and(|d| d.stopped()),
        }
    }

    /// The remote-backed host's part, if this serves one.
    pub(super) fn home_serving(&self) -> Option<&HomeServing> {
        match &self.held {
            Held::Volume(_) => None,
            Held::Home(home) => Some(home),
        }
    }

    /// The remote-backed host, if this serves one: the plugin's Publish and
    /// Unpublish are its calls.
    pub(super) fn home_host(&mut self) -> Option<&mut HomeHost> {
        match &mut self.held {
            Held::Volume(_) => None,
            Held::Home(home) => Some(&mut home.host),
        }
    }

    /// # Panics
    ///
    /// When this serves no remote-backed host: called only on its paths.
    #[allow(clippy::panic)]
    fn home_mut(&mut self) -> &mut HomeServing {
        match &mut self.held {
            Held::Home(home) => home,
            Held::Volume(_) => panic!("a remote-backed host's call on a node-homed volume"),
        }
    }

    /// Whether views are served now: always for a volume of its own; for a
    /// remote-backed host, once its views were asked for and its phase is
    /// `Serving`.
    pub(super) fn serves(&self) -> bool {
        match &self.held {
            Held::Volume(_) => true,
            Held::Home(home) => {
                self.host.is_some()
                    && !home.ended
                    && matches!(
                        home.host.record().map(|r| &r.phase),
                        Some(agentfs_contracts::phase::Phase::Serving { .. })
                    )
            }
        }
    }

    /// Whether a remote-backed host can no longer serve views: its cache is
    /// leaving, fenced or removed. Requests held for its views are refused
    /// then.
    pub(super) fn cannot_serve(&self) -> bool {
        use agentfs_contracts::phase::Phase;
        match &self.held {
            Held::Volume(_) => false,
            Held::Home(home) => {
                home.ended
                    || matches!(
                        home.host.record().map(|r| &r.phase),
                        Some(Phase::Leaving { .. } | Phase::Fenced { .. } | Phase::Removing)
                    )
            }
        }
    }

    /// A remote-backed host's failure, which ends the loop: [`Self::run`]
    /// answers it.
    pub(super) fn fail(&mut self, error: anyhow::Error) {
        self.failed.get_or_insert(error);
    }

    /// Mounts `binding`'s view at `at`; its client is detached when it ends.
    /// Answers whether it was stacked over a stale mount (allowed by
    /// `options.over_stale`), which it logs. The one path both launchers
    /// open a view through: a mount point a mirrored remote's credential
    /// file is at or under ([`Domains::credentials_under`]) is refused
    /// before anything is mounted.
    ///
    /// # Errors
    ///
    /// [`OpenError::Credential`], or the view host's refusal (no view host:
    /// `ViewError::UnknownSession`); the client stays attached.
    pub(super) fn open(
        &mut self,
        at: &Path,
        binding: Binding,
        options: MountOptions,
    ) -> std::result::Result<(ViewId, bool), OpenError> {
        if let Some(credential) = self.domains().credentials_under(at) {
            return Err(OpenError::Credential(credential));
        }
        let client = binding.client.clone();
        let stacked = options.over_stale && matches!(mount_state(at), Ok(MountState::Stale { .. }));
        let Some(host) = self.host.as_mut() else {
            return Err(OpenError::View(ViewError::UnknownSession));
        };
        let view = host.open(MountPoint(at.to_path_buf()), binding, options)?;
        self.views.insert(view, client);
        if stacked {
            eprintln!(
                "stacked over a stale mount at {} left by a crashed daemon",
                at.display()
            );
        }
        Ok((view, stacked))
    }

    /// Asks the view host to unmount `view`: [`Driver::view_ended`] follows.
    pub(super) fn close(&mut self, view: ViewId) {
        if let Some(host) = self.host.as_mut() {
            host.close(view);
        }
    }

    /// Closes every open view.
    pub(super) fn close_all(&mut self) {
        if let Some(host) = self.host.as_mut() {
            for view in self.views.keys() {
                host.close(*view);
            }
        }
    }

    /// The Stop drain begins: the volume unstages, its views' clients
    /// detached if that begins the drain ([`Domains::unstage`]); every view
    /// is closed then, or at once when the actor has stopped, as it records
    /// nothing more. Every unstage goes through here. A remote-backed host
    /// with no domains staged has nothing to drain.
    pub(super) fn stop(&mut self) {
        self.stop_asked = true;
        let views: Vec<ClientId> = self.views.values().cloned().collect();
        let close = match &mut self.held {
            Held::Volume(domains) => {
                domains.unstage(&views) == Unstaged::Draining || domains.stopped()
            }
            Held::Home(home) => match home.host.domains() {
                Some(domains) => domains.unstage(&views) == Unstaged::Draining || domains.stopped(),
                None => false,
            },
        };
        if close {
            self.close_all();
        }
    }

    /// Ends the loop at once, with no drain: every open view stays mounted
    /// and its client attached. The caller must then end the process
    /// without dropping `self` (see [`Self::abandon`]), so each mount goes
    /// stale as at a crash, and the next start rebinds its client and
    /// stacks over it (docs/csi.md, "Recovery").
    pub(super) fn leave(&mut self) {
        self.left = true;
    }

    /// The loop ends as [`Self::leave`] ends it once recording has stopped,
    /// whatever views are open: whoever started the host starts another,
    /// on a disk mounted afresh.
    pub(super) fn leave_when_stopped(&mut self) {
        self.leave_when_stopped = true;
    }

    /// Whether a stop has asked for the drain already ([`Self::stop`]).
    pub(super) fn stop_asked(&self) -> bool {
        self.stop_asked
    }

    /// Whether [`Self::leave`] ended the loop.
    pub(super) fn left(&self) -> bool {
        self.left
    }

    /// After a [`Self::leave`]: ends the volume's own processes and forgets
    /// the domains ([`Domains::abandon`], or a remote-backed host's
    /// [`HomeHost::abandon`], which leaves its record and line as they are),
    /// forgets the view host without unmounting anything, and answers how
    /// many views were open. Every change a view took is in the journal
    /// already (docs/trees.md, "Recording and durability"); the process's
    /// exit closes each view's kernel channel and frees the volume's lease.
    /// An end that failed is logged (`tree AbandonIncomplete`): the lease is
    /// then free only once each git child has exited.
    pub(super) fn abandon(self) -> usize {
        self.fetcher.end();
        let Serving {
            held,
            host,
            views,
            triggers,
            ..
        } = self;
        let ended = match held {
            Held::Volume(domains) => domains.abandon(),
            Held::Home(home) => home.host.abandon(),
        };
        if let Err(e) = ended {
            eprintln!(
                "tree AbandonIncomplete: {e}: the volume's lease is free once each of its git \
                 children has exited"
            );
        }
        // Dropping the view host would unmount its views.
        std::mem::forget((host, triggers));
        views.len()
    }

    /// The next trigger; `None` once every sender is gone.
    pub(super) fn next(&self) -> Option<Trigger<T>> {
        self.triggers.recv().ok()
    }

    /// Once the loop of a volume of its own has ended: the view host's
    /// workers stopped and joined, then the take worker's and the mirrors'
    /// stop before the domains drop ([`Domains::stop_mirrors`]): every
    /// record appended built, one last push within `push_grace` to each
    /// mirrored remote that does not hold it, a `final push:` line per
    /// remote. A remote-backed host's views and pushes are its
    /// [`HomeHost`]'s: nothing is left to finish.
    ///
    /// # Errors
    ///
    /// A worker's failure, or a volume whose last writes may not be on its
    /// disk ([`Domains::stop_report`]).
    pub(super) fn finish(self, push_grace: Duration) -> Result<()> {
        self.fetcher.end();
        let Serving { held, host, .. } = self;
        let waited = match host {
            Some(host) => host.wait().context("serving tree views"),
            None => Ok(()),
        };
        if let Held::Volume(mut domains) = held {
            domains.stop_mirrors(push_grace);
            let report = domains.stop_report();
            drop(domains);
            return waited.and(report.outcome().map_err(Into::into));
        }
        waited
    }
}

#[cfg(test)]
mod tests {
    use super::Fetcher;

    /// One fetch at a time: a change heard while one runs asks for one
    /// more after it, however many changes come, and then the thread ends.
    #[test]
    fn a_fetch_asked_while_one_runs_runs_once_after_it() {
        let fetcher = Fetcher::default();
        assert!(fetcher.ask(), "none runs: start the thread");
        assert!(!fetcher.ask(), "one runs: it fetches again");
        assert!(!fetcher.ask());
        assert!(fetcher.again(None), "once more");
        assert!(!fetcher.again(None), "then the thread ends");
        assert!(fetcher.ask(), "a later change starts a thread again");
    }

    /// A failed fetch is asked again once its time has passed, at once when a
    /// change is heard meanwhile, and never once the host has stopped.
    /// Mutation: end the thread at a failure → red.
    #[test]
    fn a_failed_fetch_runs_again() {
        use std::time::{Duration, Instant};
        const LONG: Duration = Duration::from_secs(600);
        let fetcher = std::sync::Arc::new(Fetcher::default());
        assert!(fetcher.ask());
        assert!(fetcher.again(Some(Duration::from_millis(1))), "its time");
        let began = Instant::now();
        let wait = || {
            let fetcher = std::sync::Arc::clone(&fetcher);
            std::thread::spawn(move || fetcher.again(Some(LONG)))
        };
        let heard = wait();
        assert!(!fetcher.ask(), "the waiting thread fetches");
        assert!(heard.join().unwrap(), "a change");
        let stopped = wait();
        fetcher.end();
        assert!(!stopped.join().unwrap(), "the stop");
        assert!(began.elapsed() < LONG / 10);
    }

    /// The host's stop waits for a running fetch, so no git fetch writes
    /// the state area after it; no fetch starts after it.
    /// Mutation: leave the thread detached in `Fetcher::end` → red.
    #[test]
    fn the_stop_waits_for_a_running_fetch() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;
        let fetcher = Arc::new(Fetcher::default());
        assert!(fetcher.ask());
        let done = Arc::new(AtomicBool::new(false));
        let (running, finished) = (Arc::clone(&fetcher), Arc::clone(&done));
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            finished.store(true, Ordering::SeqCst);
            assert!(!running.again(None), "no fetch again after the stop");
        });
        assert!(!fetcher.ask(), "asked again while it runs");
        fetcher.started(thread);
        fetcher.end();
        assert!(done.load(Ordering::SeqCst), "the stop waited for the fetch");
        assert!(!fetcher.ask(), "no fetch starts after the stop");
    }
}
