//! A staged volume's files branch (docs/branches.md): one thread,
//! `tree-branch-<remote>`, that keeps one folder of an ordinary branch equal
//! to the live files and hands every commit someone else puts there to the
//! root as a change of its own. It reads facts and carries out one step at a
//! time; which one is `agentfs_replication::branch`'s. It wakes on built
//! history, and every `agentfsFilesCheck` to read the branch. It has a
//! repository of its own, `<state>/branches/<remote>.git`, a cache: losing
//! it loses nothing. Beside the mirrors, never through them: a refused push
//! of the branch stops no history, and the reverse. The stop waits for no
//! publish: the next start sends what is due. A publish of changes waits out
//! the remote's interval; one that answers a merge does not. On a
//! remote-backed volume nothing is pushed before the home holds the record
//! of it (`HomeGate`), so a host on another node knows every publish that
//! may be on the branch; commits land all the same while the home is down.
//! Where the settings name a place on the host that shows what became of each
//! change, a second thread tells it (`reporter`), and the first never waits
//! for it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agentfs_contracts::branch::{
    BranchEvent, BranchRow, BranchSource, FilesBranch, Place, Publish, Tip, Unsettled,
};
use agentfs_contracts::name::{PublishedName, RemoteName};
use agentfs_contracts::ports::{BranchStore, StoreError};
use agentfs_contracts::remote::{AlarmLabel, Pushed, RefUpdate, Remote as _, RemoteFailure};
use agentfs_contracts::replication::{BuiltPoint, CommitId, RemoteRef, RemoteSpec, RetrySchedule};
use agentfs_engine::built_refs::BuiltRefs;
use agentfs_engine::plain::{PlainError, PlainRepo, PlainTree, Shown, ShownError};
use agentfs_engine::store::TreeStore;
use agentfs_engine::tree_actor::{self, Recording};
use agentfs_replication::branch::{self, Did, Step};
use agentfs_replication::{Pace, Why};
use agentfs_transport::program::{BindError, GitProgram};
use agentfs_transport::stop::{LOCAL_UPDATE_CAP, PushStop};

use crate::error::ServiceError;
use crate::home_gate::{HomeGate, Pass, Until};
use crate::reporter::Reporter;

/// The state area's folder of the branches' own repositories.
const BRANCHES: &str = "branches";

/// What a files branch is doing.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FilesBranchState {
    /// Not read yet since the start.
    #[default]
    Starting,
    /// It shows the live files and every verdict.
    UpToDate,
    /// It shows every verdict, and not yet the newest files: they go once
    /// the remote's interval has passed since the last publish.
    Resting,
    /// A commit of it waits for the root's take, which waits for the files
    /// it writes to be closed; nothing is published meanwhile.
    Landing,
    /// A publish waits for the remote-backed volume's home to hold its
    /// record; others' commits land meanwhile.
    AwaitingHome,
    /// Nothing is done until someone acts: why.
    Stopped(&'static str),
    /// The last attempt failed and is retried: why.
    Failed(String),
}

/// One files branch and its state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilesBranchStatus {
    pub remote: RemoteName,
    pub branch: PublishedName,
    pub state: FilesBranchState,
}

struct Running {
    status: Arc<Mutex<FilesBranchStatus>>,
    source: Arc<BuiltRefs>,
    stop: Arc<PushStop>,
    /// A remote-backed volume's: what its home lets the branch be sent.
    gate: Option<Arc<HomeGate>>,
    /// What the thread will run, until it is started.
    ready: Option<(Worker, mpsc::Sender<()>)>,
    /// Disconnected once the thread has ended.
    ended: mpsc::Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

/// The files branches of one staged volume: none or one, as the settings
/// name.
#[derive(Default)]
pub(crate) struct FilesBranches {
    running: Vec<Running>,
}

impl FilesBranches {
    /// The files branch of each of `remotes` that names one, not followed
    /// until [`FilesBranches::start`]; with a home (`homed`), sent only what
    /// [`FilesBranches::lead`] lets through.
    pub(crate) fn ready(
        state: &Path,
        recording: &Arc<Recording>,
        remotes: &[RemoteSpec],
        retry: RetrySchedule,
        homed: bool,
    ) -> Result<Self, ServiceError> {
        let mut branches = Self::default();
        for spec in remotes {
            let Some(files) = spec.branch.clone() else {
                continue;
            };
            let source = Arc::new(BuiltRefs::new(recording));
            let stop = Arc::new(PushStop::default());
            let gate = homed.then(|| Arc::new(HomeGate::default()));
            let status = Arc::new(Mutex::new(FilesBranchStatus {
                remote: spec.name.clone(),
                branch: files.branch.clone(),
                state: FilesBranchState::Starting,
            }));
            let (alive, ended) = mpsc::channel();
            let worker = Worker {
                place: files.place(&spec.name),
                into: RemoteRef::published(&files.branch),
                kept: state.join(BRANCHES).join(format!("{}.git", spec.name)),
                spec: spec.clone(),
                recording: Arc::downgrade(recording),
                source: Arc::clone(&source),
                stop: Arc::clone(&stop),
                gate: gate.clone(),
                status: Arc::clone(&status),
                pace: Pace::of_mirror(spec.push_interval),
                retry,
                published: None,
                shown: Shown::new(&files)
                    .map_err(|e| ServiceError::BranchPatterns(e.to_string()))?,
                row: None,
                trouble: Trouble::default(),
                reporter: None,
                files,
            };
            branches.running.push(Running {
                status,
                source,
                stop,
                gate,
                ready: Some((worker, alive)),
                ended,
                thread: None,
            });
        }
        Ok(branches)
    }

    /// Each branch followed, on its own thread. Idempotent.
    pub(crate) fn start(&mut self) -> Result<(), ServiceError> {
        for running in &mut self.running {
            let Some((worker, alive)) = running.ready.take() else {
                continue;
            };
            let thread = std::thread::Builder::new()
                .name(format!("tree-branch-{}", worker.spec.name))
                .spawn(move || {
                    let _alive = alive;
                    worker.run();
                })
                .map_err(ServiceError::BranchThread)?;
            running.thread = Some(thread);
        }
        Ok(())
    }

    /// A led home holds this cache's values through `through`, and, once
    /// `fenced`, nothing more is sent.
    pub(crate) fn lead(&self, through: Option<BuiltPoint>, fenced: bool) {
        for gate in self.running.iter().filter_map(|r| r.gate.as_ref()) {
            gate.lead(through, fenced);
        }
    }

    pub(crate) fn statuses(&self) -> Vec<FilesBranchStatus> {
        self.running
            .iter()
            .map(|running| lock(&running.status).clone())
            .collect()
    }

    /// Cancels each branch's attempt and waits for its thread, which a push
    /// to a path remote may keep for at most [`LOCAL_UPDATE_CAP`].
    /// Idempotent.
    pub(crate) fn stop(&mut self) {
        for running in &mut self.running {
            running.ready = None;
            running.source.cancel();
            running.stop.cancel();
            if let Some(gate) = &running.gate {
                gate.stop();
            }
        }
        let cap = Instant::now() + LOCAL_UPDATE_CAP;
        for running in &mut self.running {
            let left = cap.saturating_duration_since(Instant::now());
            let ended = matches!(
                running.ended.recv_timeout(left),
                Err(mpsc::RecvTimeoutError::Disconnected)
            );
            if ended && let Some(thread) = running.thread.take() {
                // A panic on the thread was reported there.
                let _ = thread.join();
            }
        }
    }
}

impl Drop for FilesBranches {
    fn drop(&mut self) {
        self.stop();
    }
}

fn lock(status: &Mutex<FilesBranchStatus>) -> std::sync::MutexGuard<'_, FilesBranchStatus> {
    status.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Why a turn ended before the branch was up to date.
#[derive(Debug, thiserror::Error)]
enum Failure {
    /// The volume stops: the thread ends.
    #[error("the volume stopped")]
    Stopped,
    #[error("local: {0}")]
    Bind(#[from] BindError),
    #[error("local: {0}")]
    Plain(#[from] PlainError),
    #[error("local: {0}")]
    Store(StoreError),
    #[error("local: {0}")]
    Engine(#[from] tree_actor::Error),
    #[error("{label}: {message}")]
    Remote { label: AlarmLabel, message: String },
}

impl From<StoreError> for Failure {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::Stopped => Self::Stopped,
            e => Self::Store(e),
        }
    }
}

impl From<ShownError> for Failure {
    fn from(e: ShownError) -> Self {
        match e {
            ShownError::Engine(e) => Self::Engine(e),
            ShownError::Plain(e) => Self::Plain(e),
        }
    }
}

impl From<RemoteFailure> for Failure {
    fn from(e: RemoteFailure) -> Self {
        match e {
            RemoteFailure::Cancelled => Self::Stopped,
            RemoteFailure::NotSent { label, message }
            | RemoteFailure::Unknown { label, message } => Self::Remote { label, message },
        }
    }
}

/// The remote and the branch's own repository, once bound.
struct Bound {
    remote: GitProgram,
    repo: PlainRepo,
}

struct Worker {
    spec: RemoteSpec,
    files: FilesBranch,
    place: Place,
    /// The branch's ref on the remote.
    into: RemoteRef,
    kept: PathBuf,
    recording: Weak<Recording>,
    source: Arc<BuiltRefs>,
    stop: Arc<PushStop>,
    gate: Option<Arc<HomeGate>>,
    status: Arc<Mutex<FilesBranchStatus>>,
    pace: Pace,
    retry: RetrySchedule,
    /// When the last publish was made or sent; none before the first.
    published: Option<Instant>,
    /// The live files the branch shows, as last read.
    shown: Shown,
    /// The row as it stands, and a built point that holds it.
    row: Option<(BranchRow, BuiltPoint)>,
    /// The stop or failure last told, until the branch is up to date.
    trouble: Trouble,
    /// Who tells the host what became of each change, once started; none
    /// where nobody is told. It ends with this thread.
    reporter: Option<Reporter>,
}

/// What an operator was told is wrong, until the branch is up to date.
#[derive(Default)]
struct Trouble(Option<FilesBranchState>);

impl Trouble {
    /// The line for `state` at the branch `at`: one it stopped or failed
    /// with, said once, or that it is up to date after one, whatever came
    /// between.
    fn hears(&mut self, at: &str, state: &FilesBranchState) -> Option<String> {
        let line = match state {
            _ if self.0.as_ref() == Some(state) => return None,
            FilesBranchState::Stopped(why) => format!("tree BranchStopped: {at}: {why}"),
            FilesBranchState::Failed(why) => format!("tree BranchFailed: {at}: {why}; retried"),
            FilesBranchState::UpToDate => {
                self.0.take()?;
                return Some(format!("tree BranchRecovered: {at}"));
            }
            _ => return None,
        };
        self.0 = Some(state.clone());
        Some(line)
    }
}

/// Why a fenced cache's branch is left alone.
const FENCED: &str = "another host holds the home's line; it follows the branch";

impl Worker {
    fn run(mut self) {
        self.reporter = Reporter::start(&self.spec, self.place.clone(), &self.kept, self.retry);
        let mut bound = None;
        let mut failures = 0u32;
        // The branch's newest commit as last read; none before a read.
        let mut read: Option<Option<CommitId>> = None;
        let mut due = Instant::now();
        let mut waited_for = None;
        loop {
            if self.gate.as_ref().is_some_and(|gate| gate.closed()) {
                self.tell(FilesBranchState::Stopped(FENCED));
                return;
            }
            // What is built before the facts are read: anything recorded
            // after it wakes the wait below.
            let seen = self.source.carried().map(|carried| carried.at);
            let check = Instant::now() >= due;
            if check {
                read = None;
            }
            let unread = read.is_none();
            self.stop.begin_attempt();
            let turned = self.turn(&mut bound, &mut read);
            self.stop.end_attempt();
            if check || (unread && read.is_some()) {
                due = Instant::now() + self.files.check;
            }
            if check {
                // Still queued a whole check later: say what holds it.
                if matches!(turned, Ok(FilesBranchState::Landing)) {
                    self.waiting(&mut waited_for);
                } else {
                    waited_for = None;
                }
            }
            let waited = match (turned, seen) {
                (Err(Failure::Stopped), _) | (_, Err(StoreError::Stopped)) => return,
                (Ok(state), Ok(seen)) => {
                    failures = 0;
                    let check = due.saturating_duration_since(Instant::now());
                    let resting = state == FilesBranchState::Resting;
                    let awaiting = state == FilesBranchState::AwaitingHome;
                    self.tell(state);
                    if awaiting {
                        // Nor does a save here: the home's landing, the
                        // stop or a check does.
                        self.home_holds(Instant::now() + check);
                        Ok(())
                    } else if resting {
                        // A save adds nothing to do before then, and only a
                        // check brings a commit to land.
                        self.source.rest(check.min(self.rest(Why::Changes)))
                    } else {
                        self.source.moved_within(seen, check).map(|_| ())
                    }
                }
                (Ok(_), Err(e)) => self.failed(&Failure::Store(e), &mut failures, &mut read),
                (Err(e), _) => self.failed(&e, &mut failures, &mut read),
            };
            if waited.is_err() {
                return;
            }
        }
    }

    /// Whether the home holds the row as it stands, waited for until `by` or
    /// the stop; always, for a volume with no home. A row the home lacks
    /// goes with this node, so what it says is pushed only once it is held.
    fn home_holds(&self, by: Instant) -> bool {
        match (&self.gate, &self.row) {
            (None, _) => true,
            (Some(gate), Some((_, at))) => gate.wait(*at, Until::StopOr(by)) == Pass::Send,
            (Some(_), None) => false,
        }
    }

    /// How long a publish for `why` still waits.
    fn rest(&self, why: Why) -> Duration {
        self.pace.rest(self.published.map(|at| at.elapsed()), why)
    }

    /// A line, once for each commit, where the one queued at this check was
    /// queued at the last one too (`before`: that one, and whether it was
    /// said).
    fn waiting(&self, before: &mut Option<(CommitId, bool)>) {
        let queued = self.recording().and_then(|r| Ok(r.outside_queued()?));
        let Some(commit) = queued.ok().and_then(|q| q.first().map(|s| s.commit)) else {
            *before = None;
            return;
        };
        let again = before.filter(|(seen, _)| *seen == commit);
        if let Some((_, false)) = again {
            eprintln!(
                "tree BranchWaiting: {} {}: {commit} waits to land until the files it changes \
                 are closed; nothing is published meanwhile",
                self.spec.name, self.files.branch
            );
        }
        *before = Some((commit, again.is_some()));
    }

    /// `why` told, and the wait before the branch is read and tried again.
    fn failed(
        &mut self,
        why: &Failure,
        failures: &mut u32,
        read: &mut Option<Option<CommitId>>,
    ) -> Result<(), StoreError> {
        *failures = failures.saturating_add(1);
        *read = None;
        self.tell(FilesBranchState::Failed(why.to_string()));
        self.source.rest(self.retry.delay(*failures))
    }

    /// The state shared, and its line, if it has one.
    fn tell(&mut self, state: FilesBranchState) {
        let at = format!("{} {}", self.spec.name, self.files.branch);
        if let Some(line) = self.trouble.hears(&at, &state) {
            eprintln!("{line}");
        }
        lock(&self.status).state = state;
    }

    fn recording(&self) -> Result<Arc<Recording>, Failure> {
        self.recording.upgrade().ok_or(Failure::Stopped)
    }

    /// Steps taken until the branch is up to date, waits or stops. The
    /// branch is read when `read` holds nothing, and before a publish is
    /// recorded on it.
    fn turn(
        &mut self,
        bound: &mut Option<Bound>,
        read: &mut Option<Option<CommitId>>,
    ) -> Result<FilesBranchState, Failure> {
        let mut fresh = false;
        let mut sent = None;
        loop {
            // The queue before the row: with nothing queued, only this
            // thread moves the row. The version after both, so it holds
            // what every settled commit did.
            let queued = !self.recording()?.outside_queued()?.is_empty();
            let row = BranchStore::load(&TreeStore::new(self.recording()?))?.unwrap_or_default();
            let built = self.source.built_all()?;
            let version = built.root;
            if self.row.as_ref().is_none_or(|(known, _)| *known != row) {
                self.row = Some((row.clone(), built.at));
            }
            let (tip, shown) = match (&*read, &*bound) {
                (Some(Some(at)), Some(bound)) => {
                    let tip = self.tip(&bound.repo, &row, *at)?;
                    let shown = match row.settled {
                        // Asked only where it decides between a publish and
                        // nothing: the tree reads what changed.
                        Some(settled)
                            if settled.commit == *at
                                && !queued
                                && row.sending.is_none()
                                && row.untold.is_empty() =>
                        {
                            let tree = self.plain(&bound.repo, version)?;
                            bound.repo.shows(*at, &self.files.folder, tree)?
                        }
                        _ => false,
                    };
                    (Some(Some(tip)), shown)
                }
                (Some(None), _) => (Some(None), false),
                _ => (None, false),
            };
            let tip = tip.as_ref().map(Option::as_ref);
            match branch::next(&row, &self.place, queued, tip, shown) {
                Step::Wait => return Ok(FilesBranchState::Landing),
                Step::Idle => return Ok(FilesBranchState::UpToDate),
                Step::Stopped(why) => return Ok(FilesBranchState::Stopped(why.describe())),
                Step::Place => self.record(&BranchEvent::Placed(self.place.clone()))?,
                Step::Confirm => self.record(&BranchEvent::Confirmed)?,
                Step::Drop => self.record(&BranchEvent::Dropped)?,
                Step::StartOver => self.record(&BranchEvent::StartedOver)?,
                Step::Read => {
                    let tip = self.bound(bound)?.remote.fetch_branch(&self.into)?;
                    if let (Some(reporter), Some(tip)) = (&self.reporter, tip) {
                        reporter.read(tip);
                    }
                    *read = Some(tip);
                    fresh = true;
                }
                Step::Judge(judged) => {
                    let bound = self.bound(bound)?;
                    self.judge(&bound.repo, &row, &judged)?;
                }
                Step::Publish { .. }
                    if !self
                        .rest(if row.untold.is_empty() {
                            Why::Changes
                        } else {
                            Why::Answer
                        })
                        .is_zero() =>
                {
                    return Ok(FilesBranchState::Resting);
                }
                // Decided on an earlier read: read again first.
                Step::Publish { .. } if !fresh => *read = None,
                // Its retry branches are pushed first.
                Step::Publish { .. }
                    if row.untold.iter().any(|told| told.verdict.held())
                        && !self.home_holds(Instant::now()) =>
                {
                    return Ok(FilesBranchState::AwaitingHome);
                }
                Step::Publish { on } => {
                    self.published = Some(Instant::now());
                    let bound = self.bound(bound)?;
                    let retries = self.retries(bound, &row)?;
                    let tree = self.plain(&bound.repo, version)?;
                    let at = now();
                    let message = branch::message(&self.place, version, &row.untold, &retries);
                    let commit = bound
                        .repo
                        .publish(on, &self.files.folder, tree, &message, at)?;
                    // One that did not would be made again without end.
                    if !bound.repo.shows(commit, &self.files.folder, tree)? {
                        return Err(StoreError::Damaged(format!(
                            "the publish {commit} does not show the live files"
                        ))
                        .into());
                    }
                    self.record(&BranchEvent::Sending(Publish {
                        commit,
                        version,
                        on,
                        at,
                        retries,
                        patterns: self.files.patterns.clone(),
                    }))?;
                }
                Step::Send(_) if !self.home_holds(Instant::now()) => {
                    return Ok(FilesBranchState::AwaitingHome);
                }
                Step::Send(publish) => {
                    let bound = self.bound(bound)?;
                    if sent == Some(publish.commit) {
                        return Err(Failure::Remote {
                            label: AlarmLabel::Unreachable,
                            message: format!(
                                "{} was pushed and the branch lacks it",
                                publish.commit
                            ),
                        });
                    }
                    if bound.repo.holds(publish.commit) || self.again(bound, &row, &publish)? {
                        self.published = Some(Instant::now());
                        self.send(bound, publish.commit)?;
                        sent = Some(publish.commit);
                        // The branch says whether it arrived.
                        *read = None;
                    } else {
                        // Made by a release that made it otherwise: another
                        // is made on the same commit, so only one can arrive.
                        self.record(&BranchEvent::Dropped)?;
                    }
                }
            }
        }
    }

    /// The publish being sent made again where it went with a cache; `false`
    /// where what it is made of gives another commit here.
    fn again(
        &mut self,
        bound: &Bound,
        row: &BranchRow,
        publish: &Publish,
    ) -> Result<bool, Failure> {
        let tree = if publish.patterns == self.files.patterns {
            self.plain(&bound.repo, publish.version)?
        } else {
            // Made before the operator changed them.
            let Ok(mut shown) = Shown::new(&FilesBranch {
                patterns: publish.patterns.clone(),
                ..self.files.clone()
            }) else {
                return Ok(false);
            };
            let recording = self.recording()?;
            shown.tree(&recording, &bound.repo, publish.version)?
        };
        let message = branch::message(&self.place, publish.version, &row.untold, &publish.retries);
        let folder = &self.files.folder;
        let made = bound
            .repo
            .publish(publish.on, folder, tree, &message, publish.at)?;
        Ok(made == publish.commit)
    }

    fn bound<'a>(&self, bound: &'a mut Option<Bound>) -> Result<&'a mut Bound, Failure> {
        if bound.is_none() {
            if let Some(parent) = self.kept.parent() {
                std::fs::create_dir_all(parent).map_err(|e| Failure::Remote {
                    label: AlarmLabel::Local,
                    message: format!("{}: {e}", parent.display()),
                })?;
            }
            let remote = GitProgram::bind(
                &self.spec,
                &self.kept,
                &self.source.store(),
                Arc::clone(&self.stop),
            )?;
            let repo = PlainRepo::open(&self.kept)?;
            *bound = Some(Bound { remote, repo });
        }
        bound.as_mut().ok_or(Failure::Stopped)
    }

    fn record(&self, event: &BranchEvent) -> Result<(), Failure> {
        Ok(TreeStore::new(self.recording()?).record(event)?)
    }

    /// The branch's newest commit `at`, as `row` stands on it.
    fn tip(&self, repo: &PlainRepo, row: &BranchRow, at: CommitId) -> Result<Tip, Failure> {
        Ok(Tip {
            commit: at,
            folder: repo.has(at, &self.files.folder)?,
            sent: match &row.sending {
                Some(sending) => repo.reaches(at, sending.commit)?,
                None => false,
            },
            since: match row.settled {
                Some(settled) => repo.since(settled.commit, at, &self.files.folder)?,
                None => agentfs_contracts::branch::Since::Nothing,
            },
        })
    }

    /// The files of `version` the branch shows as one plain tree, made from
    /// what changed since the last version asked for.
    fn plain(&mut self, repo: &PlainRepo, version: CommitId) -> Result<PlainTree, Failure> {
        let recording = self.recording()?;
        Ok(self.shown.tree(&recording, repo, version)?)
    }

    /// `judged` recorded as a change made to the version the last settled
    /// commit stands for, and queued for the root, whose take settles it; or
    /// settled at once where it leaves nothing to record.
    fn judge(&self, repo: &PlainRepo, row: &BranchRow, judged: &Unsettled) -> Result<(), Failure> {
        let settled = row.settled.ok_or(StoreError::Damaged(
            "a files branch's commit judged with none settled".to_owned(),
        ))?;
        let theirs = repo.changes(settled.commit, judged.commit, &self.files.folder)?;
        let did = if theirs.is_empty() {
            // One that leaves the folder as it was, such as one that takes
            // back a path that was refused, is live as it is.
            if judged.also.is_empty() && !repo.changed(judged.commit, &self.files.folder)? {
                Did::Elsewhere
            } else {
                Did::Unrecordable { lost: Vec::new() }
            }
        } else {
            let recording = self.recording()?;
            let theirs = self.shown.admit(&recording, settled.beneath, theirs)?;
            let change = recording.plan_outside(
                repo.path(),
                settled.beneath,
                &theirs.changes,
                theirs.unsupported,
            )?;
            if !change.is_empty() {
                let source = BranchSource {
                    remote: self.spec.name.clone(),
                    commit: judged.commit,
                    also: judged.also.clone(),
                };
                recording.record_outside(&change, &source)?;
                return Ok(());
            }
            Did::Unrecordable {
                lost: change.unsupported().to_vec(),
            }
        };
        if let Some(event) = branch::settled_without_change(row, judged, did) {
            self.record(&event)?;
        }
        Ok(())
    }

    /// Makes the retry branch of each refused commit `row` has not told yet,
    /// unless the remote has it: those it holds now. One the host refuses, or
    /// whose commit went with the cache and the branch, is told without its
    /// branch.
    fn retries(&self, bound: &mut Bound, row: &BranchRow) -> Result<Vec<CommitId>, Failure> {
        let held: Vec<_> = row.untold.iter().filter(|t| t.verdict.held()).collect();
        if held.is_empty() {
            return Ok(Vec::new());
        }
        let there = bound
            .remote
            .list(&[&format!("refs/heads/{}*", agentfs_contracts::branch::RETRY)])?;
        let mut made = Vec::new();
        for told in held {
            let Ok(name) = PublishedName::parse(&branch::retry_branch(told.commit)) else {
                continue;
            };
            let name = RemoteRef::published(&name);
            if !there.contains_key(name.as_str()) {
                if !(bound.repo.holds(told.commit) && bound.repo.holds(told.on)) {
                    continue;
                }
                let again = bound.repo.again(told.commit, told.on)?;
                match bound
                    .remote
                    .push(&[RefUpdate::create(name, again)], false)?
                {
                    Pushed::Landed => {}
                    Pushed::NotLanded { label, message } => {
                        eprintln!(
                            "tree BranchFailed: {} {}: no retry branch for {}: {label}: {message}",
                            self.spec.name, self.files.branch, told.commit
                        );
                        continue;
                    }
                }
            }
            made.push(told.commit);
        }
        Ok(made)
    }

    /// `publish` pushed as a fast-forward. Another's push that came first is
    /// no failure: the next read shows it.
    fn send(&self, bound: &mut Bound, publish: CommitId) -> Result<(), Failure> {
        let update = RefUpdate::forward(self.into.clone(), publish);
        match bound.remote.push(&[update], false)? {
            Pushed::Landed
            | Pushed::NotLanded {
                label: AlarmLabel::NonFastForward,
                ..
            } => Ok(()),
            Pushed::NotLanded { label, message } => Err(Failure::Remote { label, message }),
        }
    }
}

/// Unix seconds: the date a person reads on the publish.
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trouble_is_said_once_and_its_end_whatever_came_between() {
        let mut trouble = Trouble::default();
        let failed = FilesBranchState::Failed("refused".to_owned());
        let mut said = |state: &FilesBranchState| {
            let line = trouble.hears("site main", state);
            line.map(|line| line.split(':').next().unwrap_or_default().to_owned())
        };
        assert_eq!(said(&FilesBranchState::UpToDate), None);
        assert_eq!(said(&failed).as_deref(), Some("tree BranchFailed"));
        assert_eq!(said(&FilesBranchState::AwaitingHome), None);
        assert_eq!(said(&failed), None);
        let stopped = FilesBranchState::Stopped(FENCED);
        assert_eq!(said(&stopped).as_deref(), Some("tree BranchStopped"));
        assert_eq!(said(&FilesBranchState::Resting), None);
        let up = said(&FilesBranchState::UpToDate);
        assert_eq!(up.as_deref(), Some("tree BranchRecovered"));
        assert_eq!(said(&FilesBranchState::UpToDate), None);
    }
}
