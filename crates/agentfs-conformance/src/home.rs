//! The model's home traces replayed on the real service
//! (docs/target-architecture/future/remote-backed-rework.md, "Verification"):
//! the home protocol's world (`agentfs_model::home`) runs a seed and records
//! each action; [`HomeReplay`] makes the same actions on real hosts of a
//! cache (`agentfs_service::HomeHost`, one cache root per node) against a
//! `file://` `agentfs_test_home::TestHome`, an Attempt held in its
//! `pre-receive` until the Apply, a Lose as a client killed after the server
//! applied. After each step the real system must show what the model shows
//! ([`HomeReplay::agrees`]): the home's ref names, the line's kind and hold,
//! and each node's phase (a real `Settled` and no record both stand for the
//! model's settled or absent cache, so a kept cache agrees with a removed
//! one). Actions the replay cannot make in one process ([`scope`]) end the
//! replay of that trace where they occur, counted, never skipped silently.
//!
//! How the real side keeps step with the model:
//!
//! - Each node's host is driven by a loop that does its `HostWork` as the
//!   service's own tests do (the patch queue's run answered at once, the
//!   views opened and closed). The host's wakes are held until a step of the
//!   model's host for that node (an Attempt) asks for them: then they are
//!   handed over, in order, until the node's record shows what the model's
//!   does and its pushes held at the home are the model's in flight.
//! - The home's `pre-receive` always holds the next push
//!   (`TestHome::pause_in_pre_receive`). A held push is the model's flight
//!   when the model has one more in flight for that node than the replay
//!   holds; any other (a fenced save, the producer's push, a write the model
//!   makes in the same step) goes on at once. An Apply lets the node's oldest
//!   held push go and waits for its end; a Lose kills the waiting client,
//!   its receive-pack held until the Apply.
//! - A lay-out not yet begun (the model's `LayingOut` with no take landed or
//!   pending) is settled on both sides: the real Publish is made at the
//!   model's first Attempt of it, so the take reads the line the model
//!   reads.
//! - PluginRestart and Crash drop the host and open it again on the same
//!   root; Die drops it and marks the node dead; Return opens it again.
//!   (`HomeHost::abandon` forgets the domains, whose state area only the
//!   process's exit frees, so a replay in one process drops the host.)
//!
//! Each host is minted its `PublishCap` and launcher by the replay, its own
//! composition root: `HomeHost::open` takes the capability by value.

use std::collections::{BTreeSet, VecDeque};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use agentfs_contracts::TreeId;
use agentfs_contracts::caps::{LaunchCap, LaunchScope, Minter, PublishCap};
use agentfs_contracts::clients::{Access, ClientId, FileOwner, SessionId};
use agentfs_contracts::meta::{Attrs, Perm};
use agentfs_contracts::name::{ClientLabel, Label, LauncherId, RemoteName, VolumeName};
use agentfs_contracts::phase::{Phase, PhaseRecord};
use agentfs_contracts::pod::PodContext;
use agentfs_contracts::replication::line::decode;
use agentfs_contracts::replication::{Prefix, RetrySchedule};
use agentfs_contracts::volume::{StartPoint, VolumeId, VolumeIdentity, VolumeSpec};
use agentfs_engine::built_refs::BuiltRefs;
use agentfs_engine::cache::CacheDir;
use agentfs_engine::operator_settings::{self, OperatorSettings};
use agentfs_model::home::{self, Action, HomeWorld, NodeId};
use agentfs_replication::HomeLease;
use agentfs_service::{
    Domains, HomeEvent, HomeHost, HomeNotify, HomeTurn, HomeVolume, HostWork, Launcher, home_spec,
    init,
};
use agentfs_test_home::{Pause, TestHome, git};
use agentfs_transport::program::GitProgram;
use agentfs_transport::stop::PushStop;

/// How long the real side may take to show what one step of the model shows.
const WAIT: Duration = Duration::from_secs(20);

/// The hosts' retries, quick so a home back up is tried again at once.
const QUICK: RetrySchedule = RetrySchedule {
    base: Duration::from_millis(20),
    cap: Duration::from_millis(100),
};

const FILE: Attrs = Attrs {
    perm: Perm::from_mode(0o644),
    owner: FileOwner {
        uid: 1000,
        gid: 1000,
    },
};

/// The replay's volume.
const VOLUME: &str = "vol";

/// Whether the replay makes an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Replayed,
    /// Not made in one process; the reason, for the count.
    Outside(&'static str),
}

/// Whether `action` is replayed: a power cut is not (the power-loss job's).
pub fn scope(action: &Action) -> Scope {
    match action {
        Action::PowerCut(_) => Scope::Outside("power-loss job"),
        _ => Scope::Replayed,
    }
}

/// Where the real system showed something the model did not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disagreement {
    /// The step's index in the trace.
    pub step: usize,
    pub action: Action,
    pub detail: String,
}

impl std::fmt::Display for Disagreement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "step {} ({:?}): {}", self.step, self.action, self.detail)
    }
}

/// What the replay's one channel carries: a host's wake, or a push that
/// reached the home's `pre-receive`.
enum Msg {
    Host {
        node: usize,
        generation: u64,
        event: HomeEvent,
    },
    Arrived(Pause),
}

/// A push held in the home's `pre-receive`, and its processes.
struct Held {
    pause: Pause,
    /// The `git push` client.
    push: Option<i32>,
    /// The home's `receive-pack`.
    receive: Option<i32>,
    /// The hook's shell.
    hook: i32,
    /// The host generation that sent it.
    generation: u64,
    /// Its client was killed (a Lose).
    lost: bool,
}

/// One node: its cache root, its host and what the replay holds for it.
struct Node {
    root: tempfile::TempDir,
    host: Option<HomeHost>,
    /// Bumped at each open: a dropped host's late wakes are dropped.
    generation: u64,
    /// The host's wakes, not yet handed over.
    held: VecDeque<HomeEvent>,
    /// Its pushes held in the home's `pre-receive`, oldest first.
    flights: VecDeque<Held>,
    alive: bool,
    /// A Publish made on the model whose lay-out has not begun: the pod.
    deferred: Option<Label>,
    /// The client a write bound, closed at `CloseViews`.
    client: Option<(SessionId, ClientId)>,
}

/// The real side of one trace: hosts of `nodes` caches and their home.
pub struct HomeReplay {
    steps: usize,
    dir: tempfile::TempDir,
    home: TestHome,
    /// Where the home's directory is while it is down.
    away: PathBuf,
    home_up: bool,
    /// The two followers, kept for as long as the hosts push to them.
    _followers: Vec<TestHome>,
    id: VolumeId,
    include: PathBuf,
    settings: OperatorSettings,
    nodes: Vec<Node>,
    sent: mpsc::Sender<Msg>,
    received: mpsc::Receiver<Msg>,
    /// The hook shells of pushes already held.
    hooks: BTreeSet<i32>,
    /// The model's pushes in flight per node, as the last world showed.
    want: Vec<usize>,
    /// The last action stepped.
    last: Option<Action>,
    patches: u32,
    writes: u32,
}

/// A replay is its own composition root: each host's launcher and publish
/// capability are minted here.
#[expect(
    clippy::disallowed_methods,
    reason = "the replay is its own composition root"
)]
fn launcher_and_publish() -> (Launcher, PublishCap) {
    let minter = Minter::new();
    let cap = LaunchCap::mint(
        &minter,
        LauncherId::parse("host").expect("a launcher id"),
        LaunchScope::Root,
    );
    let publish = PublishCap::mint(&minter);
    (
        Launcher::new(minter, cap, PodContext::default()).with_retry(QUICK),
        publish,
    )
}

fn label(text: &str) -> Label {
    Label::parse(text).expect("a label")
}

fn home_name() -> RemoteName {
    RemoteName::parse("home").expect("a remote name")
}

fn other(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

impl HomeReplay {
    /// A fresh home with the volume made on it, and `nodes` empty cache
    /// roots.
    ///
    /// # Errors
    ///
    /// The home or the volume could not be made.
    pub fn new(nodes: u8) -> io::Result<Self> {
        let dir = tempfile::tempdir()?;
        let home = TestHome::new()?;
        let followers = vec![TestHome::new()?, TestHome::new()?];
        let include = dir.path().join("home.conf");
        let mut conf = format!("[remote \"home\"]\n\turl = {}\n", home.url());
        for (i, f) in followers.iter().enumerate() {
            conf.push_str(&format!(
                "[remote \"mirror{i}\"]\n\turl = {}\n",
                f.path().display()
            ));
        }
        std::fs::write(&include, conf)?;
        let state = dir.path().join("made");
        let spec = VolumeSpec {
            id: None,
            name: VolumeName::parse(VOLUME).map_err(other)?,
            start: StartPoint::Empty,
            root_owner: None,
        };
        let (launcher, _) = launcher_and_publish();
        let ensured =
            init(&state, spec, &launcher, std::slice::from_ref(&include)).map_err(other)?;
        let made = OperatorSettings::read(&state).map_err(other)?;
        let remote = home_spec(&made, &home_name()).map_err(other)?;
        {
            let (launcher, _) = launcher_and_publish();
            let domains = Domains::open(&state, launcher).map_err(other)?;
            let tips = BuiltRefs::new(domains.sessions().recording())
                .built_all()
                .map_err(other)?;
            let program = GitProgram::bind(
                &remote,
                &dir.path().join("made-kept.git"),
                &state.join("history.git"),
                Arc::new(PushStop::default()),
            )
            .map_err(other)?;
            let identity = VolumeIdentity {
                name: VolumeName::parse(VOLUME).map_err(other)?,
                id: ensured.id,
            };
            let mut lease = HomeLease::new(program, identity, label("creator"));
            lease
                .create(&tips)
                .map_err(|e| io::Error::other(format!("{e:?}")))?;
        }
        std::fs::remove_dir_all(&state)?;
        let settings_at = dir.path().join("settings");
        std::fs::create_dir_all(&settings_at)?;
        operator_settings::write_includes(&settings_at, std::slice::from_ref(&include))
            .map_err(other)?;
        let settings = OperatorSettings::read(&settings_at).map_err(other)?;
        let mut node_list = Vec::new();
        for _ in 0..nodes {
            node_list.push(Node {
                root: tempfile::tempdir()?,
                host: None,
                generation: 0,
                held: VecDeque::new(),
                flights: VecDeque::new(),
                alive: true,
                deferred: None,
                client: None,
            });
        }
        let (sent, received) = mpsc::channel();
        let away = dir.path().join("away.git");
        let mut replay = Self {
            steps: 0,
            dir,
            home,
            away,
            home_up: true,
            _followers: followers,
            id: ensured.id,
            include,
            settings,
            nodes: node_list,
            sent,
            received,
            hooks: BTreeSet::new(),
            want: vec![0; usize::from(nodes)],
            last: None,
            patches: 0,
            writes: 0,
        };
        replay.arm()?;
        Ok(replay)
    }

    /// `action` made on the real system, waiting until its effects are done.
    /// A Publish's pod and an Attempt's lay-out are read from the world the
    /// model shows after it, so [`HomeReplay::agrees`] finishes both.
    ///
    /// # Errors
    ///
    /// [`Disagreement`]: the real system refused what the model did.
    pub fn step(&mut self, action: &Action) -> Result<(), Disagreement> {
        self.last = Some(action.clone());
        let made = self.make(action);
        self.steps += 1;
        made.map_err(|detail| self.disagree(detail))
    }

    fn disagree(&self, detail: String) -> Disagreement {
        Disagreement {
            step: self.steps.saturating_sub(1),
            action: self.last.clone().unwrap_or(Action::HomeUp),
            detail,
        }
    }

    fn make(&mut self, action: &Action) -> Result<(), String> {
        match *action {
            // Finished by `agrees`, which reads the pod and the model's
            // lay-out.
            Action::Publish(_) | Action::Attempt(_) => Ok(()),
            Action::Record(NodeId(n)) => self.record(usize::from(n)),
            Action::Build(NodeId(n)) => self.build(usize::from(n)),
            Action::Apply(NodeId(n)) => self.apply(usize::from(n)),
            Action::Lose(NodeId(n)) => self.lose(usize::from(n)),
            Action::MirrorAttempt(NodeId(n), _) => {
                let n = usize::from(n);
                if let Some(domains) = self.nodes[n].host.as_mut().and_then(HomeHost::domains) {
                    let _ = domains.settle_mirrors(Duration::from_millis(500));
                }
                Ok(())
            }
            Action::Unpublish(NodeId(n)) => self.unpublish(usize::from(n)),
            Action::PluginRestart(NodeId(n)) => {
                let n = usize::from(n);
                self.drop_host(n);
                self.open(n)
            }
            Action::Crash(NodeId(n)) => {
                let n = usize::from(n);
                self.drop_host(n);
                self.nodes[n].deferred = None;
                self.open(n)
            }
            Action::PowerCut(_) => Err("a power cut is outside the replay".to_owned()),
            Action::Die(NodeId(n)) => {
                let n = usize::from(n);
                self.drop_host(n);
                self.nodes[n].alive = false;
                Ok(())
            }
            Action::Return(NodeId(n)) => {
                let n = usize::from(n);
                self.nodes[n].alive = true;
                self.open(n)
            }
            Action::ForcedDetach(_) => Ok(()),
            Action::OperatorWrite => self.operator_write(),
            Action::ProducerPush => self.producer_push(),
            Action::HomeDown => {
                std::fs::rename(self.home.path(), &self.away).map_err(|e| e.to_string())?;
                self.home_up = false;
                Ok(())
            }
            Action::HomeUp => {
                std::fs::rename(&self.away, self.home.path()).map_err(|e| e.to_string())?;
                self.home_up = true;
                Ok(())
            }
        }
    }

    /// Whether the real system shows what `world` shows now: the step's
    /// Publish or Attempt finished first, from what `world` shows.
    ///
    /// # Errors
    ///
    /// [`Disagreement`] naming the first difference.
    pub fn agrees(&mut self, world: &HomeWorld) -> Result<(), Disagreement> {
        for (n, want) in self.want.iter_mut().enumerate() {
            *want = world.flights(node_id(n));
        }
        for n in 0..self.nodes.len() {
            if self.nodes[n].deferred.is_some() && world.phase_name(node_id(n)) != "laying_out" {
                self.nodes[n].deferred = None;
            }
        }
        let finished = match self.last.clone() {
            Some(Action::Publish(NodeId(n))) => self.publish(usize::from(n), world),
            Some(Action::Attempt(NodeId(n))) => self.attempt(usize::from(n), world),
            _ => Ok(()),
        };
        finished.map_err(|detail| self.disagree(detail))?;
        self.compare(world).map_err(|detail| self.disagree(detail))
    }

    fn compare(&mut self, world: &HomeWorld) -> Result<(), String> {
        let real = self.home_names()?;
        let model: BTreeSet<String> = world
            .home_refs()
            .iter()
            .filter_map(|r| model_name(r))
            .collect();
        if real != model {
            return Err(format!(
                "the home's refs differ: real {real:?}, model {model:?}"
            ));
        }
        let line = self.home_line()?;
        let want = world.line();
        if line != want {
            return Err(format!("the line differs: real {line:?}, model {want:?}"));
        }
        for n in 0..self.nodes.len() {
            let real = self.real_phase(n)?;
            let model = world.phase_name(node_id(n));
            let deferred = self.nodes[n].deferred.is_some();
            if !same_name(model, real.as_ref(), deferred) {
                return Err(format!(
                    "node {n}'s phase differs: real {real:?}, model {model}"
                ));
            }
        }
        Ok(())
    }

    // --- The steps ---------------------------------------------------------

    fn publish(&mut self, n: usize, world: &HomeWorld) -> Result<(), String> {
        let node = node_id(n);
        let pod = label(world.pod().ok_or("a Publish with no pod attached")?);
        let real = self.real_phase(n)?;
        let begun = matches!(
            real,
            Some(Phase::LayingOut { .. } | Phase::Serving { .. } | Phase::Leaving { .. })
                | Some(Phase::Fenced { .. })
        );
        if !begun && world.phase_name(node) == "laying_out" && !world.taken(node) {
            // A lay-out not yet begun: made at the model's Attempt.
            self.nodes[n].deferred = Some(pod);
            return Ok(());
        }
        self.real_publish(n, pod)
    }

    fn real_publish(&mut self, n: usize, pod: Label) -> Result<(), String> {
        self.ensure_host(n)?;
        let pod = PodContext {
            pod_uid: Some(pod),
            ..PodContext::default()
        };
        let turn = self.host(n)?.publish(pod).map_err(|e| e.to_string())?;
        self.handle(n, turn)
    }

    fn attempt(&mut self, n: usize, world: &HomeWorld) -> Result<(), String> {
        let node = node_id(n);
        if let Some(pod) = self.nodes[n].deferred.clone()
            && world.pending(node)
        {
            self.nodes[n].deferred = None;
            self.real_publish(n, pod)?;
        }
        self.ensure_host(n)?;
        self.drive(n, world)
    }

    /// `n`'s held wakes handed over until its record shows what the model's
    /// does and its held pushes are the model's in flight.
    fn drive(&mut self, n: usize, world: &HomeWorld) -> Result<(), String> {
        let deadline = Instant::now() + WAIT;
        loop {
            let real = self.real_phase(n)?;
            if self.nodes[n].deferred.is_none()
                && same_shape(world, node_id(n), real.as_ref())
                && self.nodes[n].flights.len() == self.want[n]
            {
                return Ok(());
            }
            if let Some(event) = self.nodes[n].held.pop_front() {
                self.on(n, event)?;
                continue;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || !self.pump(left)? {
                return Err(format!(
                    "node {n} did not reach the model's {} (pending {}, taken {}, saved {}, \
                     {} in flight) in {WAIT:?}: real {real:?}, {} held",
                    world.phase_name(node_id(n)),
                    world.pending(node_id(n)),
                    world.taken(node_id(n)),
                    world.saved(node_id(n)),
                    self.want[n],
                    self.nodes[n].flights.len()
                ));
            }
        }
    }

    fn record(&mut self, n: usize) -> Result<(), String> {
        self.ensure_host(n)?;
        self.until_domains(n)?;
        self.writes += 1;
        let bytes = format!("record {}\n", self.writes);
        let node = &mut self.nodes[n];
        let host = node.host.as_mut().ok_or("no host")?;
        let domains = host.domains().ok_or("no domains")?;
        let (session, _) = match node.client.clone() {
            Some(c) => c,
            None => {
                let binding = domains
                    .bind(
                        TreeId::Root,
                        ClientLabel::parse("docs").map_err(|e| e.to_string())?,
                        Access::ReadWrite,
                        PodContext::default(),
                    )
                    .map_err(|e| e.to_string())?;
                let c = (binding.session, binding.client);
                node.client = Some(c.clone());
                c
            }
        };
        let session = domains
            .sessions()
            .session(session)
            .ok_or("the client's session is gone")?;
        let handle = {
            let mut guard = session.lock().map_err(|e| e.to_string())?;
            let handle = guard
                .write_open("a.txt", Some(FILE))
                .map_err(|e| e.to_string())?;
            guard
                .write(handle, 0, bytes.as_bytes(), false)
                .map_err(|e| e.to_string())?;
            handle
        };
        session.close(handle).map(drop).map_err(|e| e.to_string())
    }

    fn build(&mut self, n: usize) -> Result<(), String> {
        self.ensure_host(n)?;
        let Some(domains) = self.nodes[n].host.as_mut().and_then(HomeHost::domains) else {
            // A restarted host's journal is built when its domains are
            // staged.
            return Ok(());
        };
        BuiltRefs::new(domains.sessions().recording())
            .built_all()
            .map(drop)
            .map_err(|e| e.to_string())
    }

    /// `n`'s wakes handed over until its domains are staged.
    fn until_domains(&mut self, n: usize) -> Result<(), String> {
        let deadline = Instant::now() + WAIT;
        loop {
            if self.nodes[n]
                .host
                .as_mut()
                .and_then(HomeHost::domains)
                .is_some()
            {
                return Ok(());
            }
            if let Some(event) = self.nodes[n].held.pop_front() {
                self.on(n, event)?;
                continue;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || !self.pump(left)? {
                return Err(format!(
                    "node {n} has no view to record in: {:?}",
                    self.real_phase(n)?
                ));
            }
        }
    }

    fn unpublish(&mut self, n: usize) -> Result<(), String> {
        if self.nodes[n].deferred.take().is_some() {
            // A lay-out never begun: settled on both sides.
            return Ok(());
        }
        self.ensure_host(n)?;
        if self.nodes[n].host.is_none() {
            return Ok(());
        }
        let turn = self.host(n)?.unpublish().map_err(|e| e.to_string())?;
        self.handle(n, turn)
    }

    /// The oldest of `n`'s held pushes goes on; waits for its end.
    fn apply(&mut self, n: usize) -> Result<(), String> {
        let held = self.nodes[n].flights.pop_front().ok_or_else(|| {
            format!("the model applied node {n}'s push, which the host never sent")
        })?;
        let Held {
            pause,
            push,
            receive,
            hook,
            lost,
            ..
        } = held;
        self.hooks.remove(&hook);
        pause.release().map_err(|e| e.to_string())?;
        let deadline = Instant::now() + WAIT;
        for pid in [Some(hook), receive, push.filter(|_| !lost)]
            .into_iter()
            .flatten()
        {
            wait_exit(pid, deadline)?;
        }
        Ok(())
    }

    /// The reply of `n`'s push in flight is lost: its client killed, its
    /// receive-pack held until the Apply.
    fn lose(&mut self, n: usize) -> Result<(), String> {
        let generation = self.nodes[n].generation;
        let Some(held) = self.nodes[n]
            .flights
            .iter_mut()
            .rev()
            .find(|h| !h.lost && h.generation == generation)
        else {
            // The reply already reached the host: the replay cannot lose it.
            return Ok(());
        };
        held.lost = true;
        if let Some(push) = held.push {
            // SAFETY: a plain signal to a pid this replay found as the
            // client of its own held push.
            unsafe {
                libc::kill(push, libc::SIGKILL);
            }
            wait_exit(push, Instant::now() + WAIT)?;
        }
        Ok(())
    }

    fn operator_write(&mut self) -> Result<(), String> {
        let root = format!("{}root", base());
        let at =
            git(self.home.path(), &["rev-parse", "--verify", &root]).map_err(|e| e.to_string())?;
        let at = at.trim();
        let tree = format!("{at}^{{tree}}");
        let commit = git(
            self.home.path(),
            &["commit-tree", &tree, "-p", at, "-m", "an operator's commit"],
        )
        .map_err(|e| e.to_string())?;
        self.home
            .operator_write(&root, commit.trim())
            .map_err(|e| e.to_string())
    }

    /// The producer pushes `inbox/<n>` with `git`; held at the home's
    /// `pre-receive` like any push, it goes on at once.
    fn producer_push(&mut self) -> Result<(), String> {
        self.patches += 1;
        let producer = self.dir.path().join("producer.git");
        if !producer.exists() {
            std::fs::create_dir_all(&producer).map_err(|e| e.to_string())?;
            git(&producer, &["init", "-q", "--bare"]).map_err(|e| e.to_string())?;
        }
        let tree = git(&producer, &["mktree"]).map_err(|e| e.to_string())?;
        let commit = git(
            &producer,
            &[
                "commit-tree",
                tree.trim(),
                "-m",
                &format!("patch {}", self.patches),
            ],
        )
        .map_err(|e| e.to_string())?;
        let inbox = format!("{}inbox/{}", base(), self.patches);
        let mut child = agentfs_test_home::git_command(&producer)
            .args([
                "push",
                "-q",
                &format!("--force-with-lease={inbox}:"),
                &self.home.url(),
                &format!("{}:{inbox}", commit.trim()),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                if status.success() {
                    return Ok(());
                }
                return Err(format!("the producer's push failed: {status}"));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let _ = child.kill();
                return Err("the producer's push did not end".to_owned());
            }
            // An arrival is the producer's: released by `arrived`.
            self.pump(left.min(Duration::from_millis(50)))?;
        }
    }

    // --- Hosts -------------------------------------------------------------

    fn host(&mut self, n: usize) -> Result<&mut HomeHost, String> {
        self.nodes[n]
            .host
            .as_mut()
            .ok_or_else(|| format!("node {n} has no host"))
    }

    fn ensure_host(&mut self, n: usize) -> Result<(), String> {
        if self.nodes[n].host.is_none() && self.nodes[n].alive {
            self.open(n)?;
        }
        Ok(())
    }

    /// The host opened on `n`'s cache: the record, if any, resumed.
    fn open(&mut self, n: usize) -> Result<(), String> {
        let cache = CacheDir::at(self.nodes[n].root.path(), self.id, label("node"));
        let lock = cache.lock().map_err(|e| e.to_string())?;
        let (launcher, publish) = launcher_and_publish();
        let node = &mut self.nodes[n];
        node.generation += 1;
        node.held.clear();
        node.client = None;
        let generation = node.generation;
        let sent = self.sent.clone();
        let notify: HomeNotify = Arc::new(move |event| {
            let _ = sent.send(Msg::Host {
                node: n,
                generation,
                event,
            });
        });
        let volume = HomeVolume {
            identity: VolumeIdentity {
                name: VolumeName::parse(VOLUME).map_err(|e| e.to_string())?,
                id: self.id,
            },
            home: home_name(),
            includes: vec![self.include.clone()],
            exclude: None,
            attributes: None,
            push_grace: Duration::from_secs(2),
        };
        let (host, turn) = HomeHost::open(
            cache,
            lock,
            volume,
            self.settings.clone(),
            launcher,
            publish,
            notify,
        )
        .map_err(|e| format!("node {n}'s host did not open: {e}"))?;
        self.nodes[n].host = Some(host);
        self.handle(n, turn)
    }

    /// The host stops as a killed one does: nothing stepped, its record
    /// left as it is.
    fn drop_host(&mut self, n: usize) {
        let node = &mut self.nodes[n];
        drop(node.host.take());
        node.held.clear();
        node.client = None;
        node.generation += 1;
    }

    fn on(&mut self, n: usize, event: HomeEvent) -> Result<(), String> {
        let Some(host) = self.nodes[n].host.as_mut() else {
            return Ok(());
        };
        let turn = host.on(event).map_err(|e| format!("node {n}: {e}"))?;
        self.handle(n, turn)
    }

    /// The turn's work done as the service's loop does it, each result fed
    /// back; an ended host dropped.
    fn handle(&mut self, n: usize, turn: HomeTurn) -> Result<(), String> {
        let mut ended = turn.ended;
        let mut work: VecDeque<HostWork> = turn.work.into();
        while let Some(next) = work.pop_front() {
            let event = match next {
                HostWork::RunPatches => HomeEvent::PatchesRun,
                HostWork::OpenViews => HomeEvent::ViewOpened,
                HostWork::CloseViews => {
                    let node = &mut self.nodes[n];
                    let clients: Vec<ClientId> =
                        node.client.take().map(|(_, c)| c).into_iter().collect();
                    if let Some(domains) = node.host.as_mut().and_then(HomeHost::domains) {
                        let _ = domains.unstage(&clients);
                    }
                    HomeEvent::ViewClosed
                }
            };
            let turn = self
                .host(n)?
                .on(event)
                .map_err(|e| format!("node {n}: {e}"))?;
            ended |= turn.ended;
            work.extend(turn.work);
        }
        if ended {
            self.drop_host(n);
        }
        Ok(())
    }

    // --- The home's pre-receive ---------------------------------------------

    /// The next push to the home waits in its `pre-receive`; its arrival is
    /// a message on the replay's channel.
    fn arm(&mut self) -> io::Result<()> {
        let pause = self.home.pause_in_pre_receive()?;
        let sent = self.sent.clone();
        std::thread::Builder::new()
            .name("home-pause".to_owned())
            .spawn(move || {
                if pause.arrived().is_ok() {
                    let _ = sent.send(Msg::Arrived(pause));
                }
            })?;
        Ok(())
    }

    /// One message taken within `timeout`; false when none came.
    fn pump(&mut self, timeout: Duration) -> Result<bool, String> {
        let msg = match self.received.recv_timeout(timeout) {
            Ok(msg) => msg,
            Err(mpsc::RecvTimeoutError::Timeout) => return Ok(false),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err("the channel ended".to_owned()),
        };
        match msg {
            Msg::Host {
                node,
                generation,
                event,
            } => {
                let node = &mut self.nodes[node];
                if node.generation == generation && node.host.is_some() {
                    node.held.push_back(event);
                }
            }
            Msg::Arrived(pause) => self.arrived(pause)?,
        }
        Ok(true)
    }

    /// A push reached the home's `pre-receive`: the model's flight of its
    /// node when the model has one more in flight, else let go at once.
    fn arrived(&mut self, pause: Pause) -> Result<(), String> {
        self.arm().map_err(|e| e.to_string())?;
        let home = std::fs::canonicalize(self.home.path()).map_err(|e| e.to_string())?;
        let hook = hook_shells(&home)
            .into_iter()
            .find(|pid| !self.hooks.contains(pid))
            .ok_or("a held push whose hook was not found")?;
        let (receive, push) = ancestors(hook);
        let owner = push.and_then(|pid| {
            let cwd = std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
            self.nodes.iter().position(|node| {
                std::fs::canonicalize(node.root.path()).is_ok_and(|root| cwd.starts_with(root))
            })
        });
        match owner {
            Some(n) if self.nodes[n].flights.len() < self.want[n] => {
                self.hooks.insert(hook);
                let generation = self.nodes[n].generation;
                self.nodes[n].flights.push_back(Held {
                    pause,
                    push,
                    receive,
                    hook,
                    generation,
                    lost: false,
                });
            }
            _ => pause.release().map_err(|e| e.to_string())?,
        }
        Ok(())
    }

    // --- What the real side shows -------------------------------------------

    fn home_dir(&self) -> &Path {
        if self.home_up {
            self.home.path()
        } else {
            &self.away
        }
    }

    /// The home's ref names in the model's vocabulary.
    fn home_names(&self) -> Result<BTreeSet<String>, String> {
        let out = git(self.home_dir(), &["for-each-ref", "--format=%(refname)"])
            .map_err(|e| e.to_string())?;
        Ok(out.lines().filter_map(real_name).collect())
    }

    /// The home line's kind and hold.
    fn home_line(&self) -> Result<Option<(&'static str, Option<String>)>, String> {
        let line = format!("{}line", base());
        let Ok(at) = git(self.home_dir(), &["rev-parse", "--verify", "-q", &line]) else {
            return Ok(None);
        };
        let text =
            git(self.home_dir(), &["cat-file", "commit", at.trim()]).map_err(|e| e.to_string())?;
        let message = text.split_once("\n\n").map_or("", |(_, m)| m);
        let commit = decode(message).map_err(|e| e.to_string())?;
        Ok(Some((
            commit.kind().as_str(),
            commit.hold().map(ToString::to_string),
        )))
    }

    fn real_phase(&self, n: usize) -> Result<Option<Phase>, String> {
        CacheDir::read_phase(self.nodes[n].root.path(), self.id)
            .map(|record| record.map(|r: PhaseRecord| r.phase))
            .map_err(|e| e.to_string())
    }
}

impl Drop for HomeReplay {
    /// Every held push let go, so no git process outlives the replay.
    fn drop(&mut self) {
        for node in &mut self.nodes {
            drop(node.host.take());
            for held in node.flights.drain(..) {
                let _ = held.pause.release();
            }
        }
    }
}

/// `refs/agentfs/<volume>/v<MAJOR>/`: the volume's refs on its home.
fn base() -> String {
    let prefix = Prefix::of(&VolumeName::parse(VOLUME).expect("a volume name"));
    let line = prefix.line();
    line.as_str()
        .strip_suffix("line")
        .expect("the line ends the prefix")
        .to_owned()
}

fn node_id(n: usize) -> NodeId {
    NodeId(u8::try_from(n).expect("a node index"))
}

/// A real ref name in the model's vocabulary; none for refs the model does
/// not keep (the rows, collisions and notes).
fn real_name(name: &str) -> Option<String> {
    let rest = name.strip_prefix(&base())?;
    let named = if rest == "root" {
        "heads/root".to_owned()
    } else if rest == "line" || rest.starts_with("inbox/") {
        rest.to_owned()
    } else if rest.starts_with("diverged/root/") {
        "diverged/root/*".to_owned()
    } else {
        let (hold, of) = rest.strip_prefix("fenced/")?.split_once('/')?;
        if of != "root" && of != "line" {
            return None;
        }
        format!("fenced/{hold}/{of}")
    };
    Some(format!("refs/v/{named}"))
}

/// A model ref name, its commit ids made a wildcard as [`real_name`] does.
fn model_name(name: &str) -> Option<String> {
    if name.starts_with("refs/v/diverged/root/") {
        return Some("refs/v/diverged/root/*".to_owned());
    }
    name.starts_with("refs/v/").then(|| name.to_owned())
}

/// Whether the real record stands for the model's phase `model` by name: a
/// real `Settled`, `Removing` or no record for the model's removed or absent
/// cache, and for a lay-out not yet begun (`deferred`).
fn same_name(model: &str, real: Option<&Phase>, deferred: bool) -> bool {
    let real = match real {
        None | Some(Phase::Settled { .. } | Phase::Removing) => "none",
        Some(Phase::LayingOut { .. }) => "laying_out",
        Some(Phase::Serving { .. }) => "serving",
        Some(Phase::Leaving { .. }) => "leaving",
        Some(Phase::Fenced { .. }) => "fenced",
    };
    match model {
        "none" | "removing" => real == "none",
        "laying_out" if deferred => real == "none",
        _ => real == model,
    }
}

/// Whether the real record has the model's phase, its pending, its take and
/// its fenced save.
fn same_shape(world: &HomeWorld, n: NodeId, real: Option<&Phase>) -> bool {
    if !same_name(world.phase_name(n), real, false) {
        return false;
    }
    match real {
        Some(Phase::LayingOut { line, pending, .. }) => {
            pending.is_some() == world.pending(n) && line.is_some() == world.taken(n)
        }
        Some(Phase::Serving { pending, .. } | Phase::Leaving { pending, .. }) => {
            pending.is_some() == world.pending(n)
        }
        Some(Phase::Fenced { saved, .. }) => *saved == world.saved(n),
        _ => true,
    }
}

// --- Processes, read from /proc ------------------------------------------------

fn cmdline(pid: i32) -> Vec<String> {
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|bytes| {
            bytes
                .split(|b| *b == 0)
                .filter(|a| !a.is_empty())
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn parent(pid: i32) -> Option<i32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, after) = stat.rsplit_once(") ")?;
    after.split(' ').nth(1)?.parse().ok()
}

/// The shells running the `pre-receive` hook of the home at `home`.
fn hook_shells(home: &Path) -> Vec<i32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut pids: Vec<i32> = entries
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
        .filter(|pid: &i32| {
            cmdline(*pid)
                .iter()
                .any(|a| a.ends_with("hooks/pre-receive"))
                && std::fs::read_link(format!("/proc/{pid}/cwd")).is_ok_and(|cwd| cwd == home)
        })
        .collect();
    pids.sort_unstable();
    pids
}

/// The hook's `receive-pack` and its `git push` client, walking up from it.
fn ancestors(hook: i32) -> (Option<i32>, Option<i32>) {
    let mut receive = None;
    let mut pid = parent(hook);
    while let Some(p) = pid.filter(|p| *p > 1) {
        let args = cmdline(p);
        if receive.is_none() && args.iter().any(|a| a.contains("receive-pack")) {
            receive = Some(p);
        }
        if args.get(1).is_some_and(|a| a == "push") {
            return (receive, Some(p));
        }
        pid = parent(p);
    }
    (receive, None)
}

/// Waits for `pid` to end (a zombie has ended), through a pidfd.
fn wait_exit(pid: i32, deadline: Instant) -> Result<(), String> {
    // SAFETY: pidfd_open takes a pid and flags and returns a new fd or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        // Already reaped.
        return Ok(());
    }
    // SAFETY: the fd was just opened and is owned here alone.
    let fd = unsafe { OwnedFd::from_raw_fd(i32::try_from(fd).map_err(|e| e.to_string())?) };
    let left = deadline.saturating_duration_since(Instant::now());
    let mut poll = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let ms = i32::try_from(left.as_millis()).unwrap_or(i32::MAX);
    // SAFETY: one valid pollfd.
    let ready = unsafe { libc::poll(&raw mut poll, 1, ms) };
    if ready == 1 {
        Ok(())
    } else {
        Err(format!("process {pid} did not end in {WAIT:?}"))
    }
}

/// What one seed's replay did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Replayed {
    /// Steps made and agreed.
    pub steps: usize,
    /// The step an out-of-scope action ended the replay at, if any.
    pub ended_at: Option<usize>,
}

/// The model's run of `seed` (`agentfs_model::home::run`), replayed and
/// compared after every step.
///
/// # Errors
///
/// The first [`Disagreement`].
///
/// # Panics
///
/// The replay's home could not be made.
pub fn replay_seed(seed: u64) -> Result<Replayed, Disagreement> {
    let mut replay = HomeReplay::new(3).expect("the replay's home");
    let mut replayed = Replayed {
        steps: 0,
        ended_at: None,
    };
    let mut failed: Option<Disagreement> = None;
    let mut k = 0;
    let model = home::run(seed, &mut |action, world| {
        let at = k;
        k += 1;
        if failed.is_some() || replayed.ended_at.is_some() {
            return;
        }
        if let Scope::Outside(_) = scope(action) {
            replayed.ended_at = Some(at);
            return;
        }
        match replay.step(action).and_then(|()| replay.agrees(world)) {
            Ok(()) => replayed.steps += 1,
            Err(mut d) => {
                d.step = at;
                d.detail = format!("seed {seed}: {}", d.detail);
                failed = Some(d);
            }
        }
    });
    if let Some(d) = failed {
        return Err(d);
    }
    model.map_err(|v| Disagreement {
        step: k,
        action: Action::HomeUp,
        detail: format!("the model's run of seed {seed} failed: {v}"),
    })?;
    Ok(replayed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_cut_is_outside_and_counted() {
        assert_eq!(
            scope(&Action::PowerCut(NodeId(0))),
            Scope::Outside("power-loss job")
        );
        for a in [
            Action::Publish(NodeId(0)),
            Action::Crash(NodeId(1)),
            Action::Die(NodeId(2)),
            Action::Lose(NodeId(0)),
            Action::HomeDown,
        ] {
            assert_eq!(scope(&a), Scope::Replayed, "{a:?}");
        }
    }
}
