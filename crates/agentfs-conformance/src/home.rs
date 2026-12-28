//! The model's home traces replayed on the real service
//! (crates/agentfs-model/VERIFYING.md, "The home traces replayed on the service"):
//! the home protocol's world (`agentfs_model::home`) runs a seed and records
//! each action; [`HomeReplay`] makes the same actions on real hosts of a
//! cache (`agentfs_service::HomeHost`, one cache root per node) against a
//! `agentfs_test_home::TestHome`, each node's host reaching it through its
//! own `agentfs_test_home::HeldFront`: an Attempt's push held unsent at the
//! front until the Apply, its answer held until the host takes it, a Lose as
//! the client's connection closed. After each step the real system must
//! show what the model shows ([`HomeReplay::agrees`]): the home's ref names,
//! the line's kind and hold, and each node's phase (a real `Settled` and no
//! record both stand for the model's settled or absent cache, so a kept
//! cache agrees with a removed one). Actions the replay cannot make in one
//! process ([`scope`]: a power cut that lost records) end the replay of that
//! trace where they occur, counted, never skipped silently; a power cut that
//! lost nothing is made as a crash.
//!
//! How the real side keeps step with the model:
//!
//! - Each node's host is driven by a loop that does its `HostWork` as the
//!   binary's host does (the patch queue's run answered at once, the views
//!   opened and closed, each landed or failed take settled and told to the
//!   host as a fork that may have ended). The host's wakes are held until a
//!   step of the model's host for that node (an Attempt) asks for them: then
//!   they are handed over, in order, until the node's record shows what the
//!   model's does and the replay holds the model's flights of the node.
//! - Every push reaching a node's front is held there. A push that moves
//!   the line is the node's flight once the model has sent it: one the host
//!   sends first waits, unsent, until the model does. Any other (a fenced
//!   save) is applied and answered in the first step whose world shows each
//!   ref it writes; one still held at the trace's end is a disagreement
//!   ([`HomeReplay::finish`]). A send the client refused before it reached
//!   the front (its lease against a line already moved, which `git` checks
//!   on the advertisement) stands for the model's flight when the model has
//!   one more in flight than the replay holds: the host's answer to it is
//!   held as a flight's is. Refused when the model sent nothing, its answer
//!   is the host's next wake. An Apply applies the node's oldest flight and
//!   keeps its answer until the node's next Attempt; a Lose closes the
//!   client's connection of its newest flight not yet lost, or hands a
//!   refused send's answer over.
//! - A lay-out not yet begun (the model's `LayingOut` with no take landed or
//!   pending) agrees with no record: the real Publish is made at the
//!   model's first Attempt of it, so the take reads the line the model
//!   reads.
//! - PluginRestart, Crash (and a power cut that lost nothing) lose every
//!   flight of the node, drop its host and open it again on the same root;
//!   Die loses them, drops the host and marks the node dead; Return opens it
//!   again. A dropped host's pushes the model never counted are dropped
//!   unsent. (`HomeHost::abandon` forgets the domains, whose state area only
//!   the process's exit frees, so a replay in one process drops the host.)
//!
//! Each host is minted its `PublishCap` and launcher by the replay, its own
//! composition root: `HomeHost::open` takes the capability by value.

use std::collections::{BTreeSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use agentfs_contracts::TreeId;
use agentfs_contracts::caps::{IntegratorCap, LaunchCap, LaunchScope, Minter, PublishCap};
use agentfs_contracts::clients::{Access, ClientId, FileOwner, SessionId};
use agentfs_contracts::meta::{Attrs, Perm};
use agentfs_contracts::name::{ClientLabel, Label, LauncherId, RemoteName, VolumeName};
use agentfs_contracts::patches::PatchNumber;
use agentfs_contracts::phase::{Phase, PhaseRecord};
use agentfs_contracts::pod::PodContext;
use agentfs_contracts::replication::line::{LineCommit, LineKind, decode};
use agentfs_contracts::replication::{CarriedRef, CommitId, Prefix, RetrySchedule};
use agentfs_contracts::volume::{StartPoint, VolumeId, VolumeIdentity, VolumeSpec};
use agentfs_engine::built_refs::BuiltRefs;
use agentfs_engine::cache::CacheDir;
use agentfs_engine::operator_settings::{self, OperatorSettings};
use agentfs_model::home::check::Violation;
use agentfs_model::home::{self, Action, HomeWorld, NodeId};
use agentfs_replication::HomeLease;
use agentfs_service::{
    Domains, HomeEvent, HomeHost, HomeNotify, HomeTurn, HomeVolume, HostWork, Launcher, TakeEvent,
    home_spec, init,
};
use agentfs_test_home::{HeldFront, HeldPush, RefUpdate, TestHome, git};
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

/// Whether `action` is replayed, `after` the model's world after it: a
/// power cut that lost records (`after.lost() > 0`) is not (the power-loss
/// job's); one that lost none is the same step as a crash, and is made as
/// one.
pub fn scope(action: &Action, after: &HomeWorld) -> Scope {
    match action {
        Action::PowerCut(_) if after.lost() > 0 => Scope::Outside("power-loss job"),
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

/// What the replay's one channel carries: a host's wake, a take of a
/// node's domains that landed or failed, or a push that reached a node's
/// front.
enum Msg {
    Host {
        node: usize,
        generation: u64,
        event: HomeEvent,
    },
    Took {
        node: usize,
        generation: u64,
    },
    Pushed {
        node: usize,
        push: HeldPush,
    },
}

/// One of the model's flights on the real side.
enum Flight {
    /// A push held unsent at the node's front; `lost`: its client's
    /// connection was closed (a Lose).
    Held { push: HeldPush, lost: bool },
    /// A send the client refused before it reached the front: the host's
    /// answer to it, held until the model's host takes its reply; none once
    /// handed over by a Lose or dropped with its host.
    Refused { answer: Option<HomeEvent> },
}

impl Flight {
    /// Whether a Lose may still lose this flight's reply.
    fn replying(&self) -> bool {
        match self {
            Flight::Held { lost, .. } => !lost,
            Flight::Refused { answer } => answer.is_some(),
        }
    }
}

/// A flight's answer, held until the model's host takes its reply.
enum Reply {
    /// An applied push: its answer written to the client at hand-over.
    Push(HeldPush),
    /// A refused send: the host's answer, handed to it.
    Refused(HomeEvent),
}

/// One node: its cache root, its host and what the replay holds for it.
struct Node {
    root: tempfile::TempDir,
    host: Option<HomeHost>,
    /// Bumped at each open: a dropped host's late wakes are dropped.
    generation: u64,
    /// The host's wakes, not yet handed over.
    held: VecDeque<HomeEvent>,
    /// The model's flights of this node, oldest first.
    flights: VecDeque<Flight>,
    /// Sends of its host held at the front beyond the model's flights,
    /// oldest first: each becomes a flight when the model sends.
    early: VecDeque<HeldPush>,
    /// Its host's other pushes held at the front (fenced saves), each
    /// applied once the model's world shows every ref it writes.
    saves: Vec<HeldPush>,
    /// Line pushes of its host that reached the front, their answers not
    /// yet seen: a send's answer beyond them was refused before the front.
    fronted: usize,
    /// Its flights' answers, held until its host takes them (its next
    /// Attempt).
    answers: Vec<Reply>,
    /// The front its host reaches the home through.
    _front: HeldFront,
    /// Its operator settings file, naming its front as the home.
    include: PathBuf,
    /// Its operator settings.
    settings: OperatorSettings,
    alive: bool,
    /// A Publish made on the model whose lay-out has not begun: the pod.
    deferred: Option<Label>,
    /// The client a write bound, closed at `CloseViews`.
    client: Option<(SessionId, ClientId)>,
    /// The integrator its host's patch runs act as.
    by: Option<IntegratorCap>,
    /// Its host's domains' takes are observed.
    observed: bool,
}

/// The real side of one trace: hosts of `nodes` caches and their home.
pub struct HomeReplay {
    steps: usize,
    /// Holds the settings files.
    _dir: tempfile::TempDir,
    home: TestHome,
    /// Where the home's directory is while it is down.
    away: PathBuf,
    home_up: bool,
    /// The two followers, kept for as long as the hosts push to them.
    _followers: Vec<TestHome>,
    /// The producer's repository, its `base` the volume's first root.
    producer: TestHome,
    id: VolumeId,
    nodes: Vec<Node>,
    sent: mpsc::Sender<Msg>,
    received: mpsc::Receiver<Msg>,
    /// The model's pushes in flight per node, as the last world showed.
    want: Vec<usize>,
    /// The home's refs the last world showed, in the model's vocabulary.
    shown: BTreeSet<String>,
    /// The last action stepped.
    last: Option<Action>,
    /// How the last applied flight went, for a disagreement to name.
    applied: String,
    patches: u32,
    writes: u32,
    /// What each write of the line the home can still lose moved.
    before: Vec<home::Lost>,
    /// The values of the line the home lost.
    lost: BTreeSet<String>,
}

/// A replay is its own composition root: each host's launcher and publish
/// capability are minted here.
#[expect(
    clippy::disallowed_methods,
    reason = "the replay is its own composition root"
)]
fn launcher_and_publish() -> (Launcher, PublishCap, IntegratorCap) {
    let minter = Minter::new();
    let cap = LaunchCap::mint(
        &minter,
        LauncherId::parse("host").expect("a launcher id"),
        LaunchScope::Root,
    );
    let publish = PublishCap::mint(&minter);
    let by = IntegratorCap::mint(&minter);
    (
        Launcher::new(minter, cap, PodContext::default())
            .with_retry(QUICK)
            .with_home_away(QUICK.base),
        publish,
        by,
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
        let mut mirrors = String::new();
        for (i, f) in followers.iter().enumerate() {
            mirrors.push_str(&format!(
                "[remote \"mirror{i}\"]\n\turl = {}\n\tagentfsPushInterval = 0\n",
                f.path().display()
            ));
        }
        let include = dir.path().join("home.conf");
        std::fs::write(
            &include,
            format!("[remote \"home\"]\n\turl = {}\n{mirrors}", home.url()),
        )?;
        let state = dir.path().join("made");
        let spec = VolumeSpec {
            id: None,
            name: VolumeName::parse(VOLUME).map_err(other)?,
            start: StartPoint::Empty,
            root_owner: None,
        };
        let (launcher, _, _) = launcher_and_publish();
        let ensured =
            init(&state, spec, &launcher, std::slice::from_ref(&include)).map_err(other)?;
        let made = OperatorSettings::read(&state).map_err(other)?;
        let remote = home_spec(&made, &home_name()).map_err(other)?;
        {
            let (launcher, _, _) = launcher_and_publish();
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
        let producer = TestHome::new()?;
        let root = format!("{}root", base());
        git(
            producer.path(),
            &[
                "fetch",
                "-q",
                &home.url(),
                &format!("{root}:refs/heads/base"),
            ],
        )?;
        let (sent, received) = mpsc::channel();
        let mut node_list = Vec::new();
        for n in 0..usize::from(nodes) {
            let to = sent.clone();
            let front = home.held_front(move |push| {
                let _ = to.send(Msg::Pushed { node: n, push });
            })?;
            let include = dir.path().join(format!("node{n}.conf"));
            std::fs::write(
                &include,
                format!(
                    "[remote \"home\"]\n\turl = {}\n{mirrors}[agentfs]\n\tpatchRemote = home\n",
                    front.url()
                ),
            )?;
            let settings_at = dir.path().join(format!("settings{n}"));
            std::fs::create_dir_all(&settings_at)?;
            operator_settings::write_includes(&settings_at, std::slice::from_ref(&include))
                .map_err(other)?;
            let settings = OperatorSettings::read(&settings_at).map_err(other)?;
            node_list.push(Node {
                root: tempfile::tempdir()?,
                host: None,
                generation: 0,
                held: VecDeque::new(),
                flights: VecDeque::new(),
                early: VecDeque::new(),
                saves: Vec::new(),
                fronted: 0,
                answers: Vec::new(),
                _front: front,
                include,
                settings,
                alive: true,
                deferred: None,
                client: None,
                by: None,
                observed: false,
            });
        }
        let away = dir.path().join("away.git");
        Ok(Self {
            steps: 0,
            _dir: dir,
            home,
            away,
            home_up: true,
            _followers: followers,
            producer,
            id: ensured.id,
            nodes: node_list,
            sent,
            received,
            want: vec![0; usize::from(nodes)],
            shown: BTreeSet::new(),
            last: None,
            applied: "none".to_owned(),
            patches: 0,
            writes: 0,
            before: Vec::new(),
            lost: BTreeSet::new(),
        })
    }

    /// `action` made on the real system, waiting on the hosts' wakes and
    /// the fronts' pushes until it shows what `after` (the model's world
    /// after `action`) shows, or a deadline fails the step.
    ///
    /// # Errors
    ///
    /// [`Disagreement`]: the real system refused what the model did, or did
    /// not reach it by the deadline.
    pub fn step(&mut self, action: &Action, after: &HomeWorld) -> Result<(), Disagreement> {
        self.last = Some(action.clone());
        for (n, want) in self.want.iter_mut().enumerate() {
            *want = after.flights(node_id(n));
        }
        self.shown = model_names(after);
        let mut made = Ok(());
        for n in 0..self.nodes.len() {
            self.promote(n);
            made = made.and_then(|()| self.release_saves(n));
        }
        let before = self.home.refs().ok();
        let made = made.and_then(|()| self.make(action, after));
        if let (Some(before), Ok(now)) = (before, self.home.refs())
            && *action != Action::HomeBack
        {
            let write = home::moved(&before, &now);
            if write.contains_key(prefix().line().as_str()) {
                self.before.push(write);
            }
        }
        self.steps += 1;
        made.map_err(|detail| self.disagree(detail))
    }

    fn disagree(&self, detail: String) -> Disagreement {
        Disagreement {
            step: self.steps.saturating_sub(1),
            action: self.last.clone().unwrap_or(Action::HomeUp),
            detail: format!("{detail}; the last flight applied: {}", self.applied),
        }
    }

    fn make(&mut self, action: &Action, after: &HomeWorld) -> Result<(), String> {
        let made = match *action {
            Action::Publish(NodeId(n)) => self.publish(usize::from(n), after),
            Action::Attempt(NodeId(n)) => self.attempt(usize::from(n), after),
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
            // A plugin restart ends the host as a crash does; a power cut the
            // replay makes lost nothing: a crash.
            Action::PluginRestart(NodeId(n))
            | Action::Crash(NodeId(n))
            | Action::PowerCut(NodeId(n)) => {
                let n = usize::from(n);
                self.lose_all(n);
                self.drop_host(n);
                self.nodes[n].deferred = None;
                self.open(n)
            }
            Action::Die(NodeId(n)) => {
                let n = usize::from(n);
                self.lose_all(n);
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
            Action::HomeBack => self.go_back(),
        };
        made?;
        for n in 0..self.nodes.len() {
            if self.nodes[n].deferred.is_some() && after.phase_name(node_id(n)) != "laying_out" {
                self.nodes[n].deferred = None;
            }
        }
        // Pushes that reached the fronts in this step held, and those the
        // model's world now shows applied.
        while self.pump(Duration::ZERO)? {}
        for n in 0..self.nodes.len() {
            self.release_saves(n)?;
        }
        Ok(())
    }

    /// Waits, on the fronts' pushes, until `node`'s front holds a push that
    /// is not a send (a fenced save) the model's world has not shown.
    ///
    /// # Errors
    ///
    /// [`Disagreement`]: none was held by the deadline.
    pub fn until_save_held(&mut self, node: NodeId) -> Result<(), Disagreement> {
        let n = usize::from(node.0);
        let deadline = Instant::now() + WAIT;
        while self.nodes[n].saves.is_empty() {
            let left = deadline.saturating_duration_since(Instant::now());
            let pumped = if left.is_zero() {
                Ok(false)
            } else {
                self.pump(left)
            };
            match pumped {
                Ok(true) => {}
                Ok(false) => {
                    return Err(self.disagree(format!("node {n}'s front holds no save")));
                }
                Err(detail) => return Err(self.disagree(detail)),
            }
        }
        Ok(())
    }

    /// The end of a trace: every push still held must be one the model
    /// counts.
    ///
    /// # Errors
    ///
    /// [`Disagreement`]: a node holds a send the model never made, or a push
    /// the model never showed.
    pub fn finish(&mut self) -> Result<(), Disagreement> {
        for (n, node) in self.nodes.iter().enumerate() {
            let saves: Vec<Vec<RefUpdate>> = node.saves.iter().map(HeldPush::updates).collect();
            if !saves.is_empty() || !node.early.is_empty() {
                return Err(self.disagree(format!(
                    "at the trace's end node {n} holds {} send(s) the model never made and \
                     pushes the model never showed: {saves:?}",
                    node.early.len()
                )));
            }
        }
        Ok(())
    }

    /// Whether the real system shows what `world` shows now.
    ///
    /// # Errors
    ///
    /// [`Disagreement`] naming the first difference.
    pub fn agrees(&mut self, world: &HomeWorld) -> Result<(), Disagreement> {
        self.compare(world).map_err(|detail| self.disagree(detail))
    }

    fn compare(&mut self, world: &HomeWorld) -> Result<(), String> {
        let real = self.home_names()?;
        let model = model_names(world);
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
        // The model's host takes its reply.
        let mut refused = Vec::new();
        for reply in std::mem::take(&mut self.nodes[n].answers) {
            match reply {
                Reply::Push(push) => push
                    .deliver()
                    .map_err(|e| format!("node {n}'s answer: {e}"))?,
                Reply::Refused(answer) => refused.push(answer),
            }
        }
        // Answered before any wake held since.
        for answer in refused.into_iter().rev() {
            self.nodes[n].held.push_front(answer);
        }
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
    /// does, its held pushes are the model's in flight, and every save under
    /// its fenced hold the model shows reached its front or the home.
    fn drive(&mut self, n: usize, world: &HomeWorld) -> Result<(), String> {
        let deadline = Instant::now() + WAIT;
        loop {
            let real = self.real_phase(n)?;
            if self.nodes[n].deferred.is_none()
                && same_shape(world, node_id(n), real.as_ref())
                && self.nodes[n].flights.len() == self.want[n]
                && !self.owes_save(n, real.as_ref())?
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
        let refs = BuiltRefs::new(domains.sessions().recording());
        let built = refs.built_all().map_err(|e| e.to_string())?;
        // The journal builds on its own, so a stage sent before this step may
        // carry the records it builds. The model's next stage carries them:
        // one record more gives the host's next stage something to carry.
        let Some(Phase::Serving { line, pending, .. }) = self.real_phase(n)? else {
            return Ok(());
        };
        let kept =
            CacheDir::at(self.nodes[n].root.path(), self.id, label("node")).kept(&home_name());
        let last = pending.unwrap_or(line).commit().to_string();
        let last = line_commit(&kept, &last)?;
        // A take's point is another cache's numbering.
        if last.kind() != LineKind::Take && last.tips().at >= built.at {
            self.record(n)?;
            refs.built_all().map(drop).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Whether `n`, fenced, has yet to save a ref under its hold that the
    /// model's world shows: neither on the home nor held at its front. A
    /// fenced host saves at its wake on a new built point, which the model
    /// makes at its next Attempt.
    fn owes_save(&self, n: usize, real: Option<&Phase>) -> Result<bool, String> {
        let Some(Phase::Fenced { hold, .. }) = real else {
            return Ok(false);
        };
        let root = real_name(prefix().fenced(hold, CarriedRef::Root).as_str())
            .ok_or("a fenced ref the model does not name")?;
        let under = root.strip_suffix("root").unwrap_or(&root);
        let home = self.home_names()?;
        let held: BTreeSet<String> = self.nodes[n]
            .saves
            .iter()
            .flat_map(HeldPush::updates)
            .filter_map(|u| real_name(&u.name))
            .collect();
        Ok(self
            .shown
            .iter()
            .any(|name| name.starts_with(under) && !home.contains(name) && !held.contains(name)))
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

    /// The oldest of `n`'s flights applied at the home (a refused send
    /// applies nothing, as the model's push against a moved line does not);
    /// its answer kept for the host's next Attempt, or dropped when its
    /// reply was lost.
    fn apply(&mut self, n: usize) -> Result<(), String> {
        let flight = self.nodes[n].flights.pop_front().ok_or_else(|| {
            format!("the model applied node {n}'s push, which the host never sent")
        })?;
        match flight {
            Flight::Held { mut push, lost } => {
                push.apply().map_err(|e| format!("node {n}'s push: {e}"))?;
                self.applied = format!(
                    "node {n}'s push of {:?}, answered {:?}",
                    push.updates(),
                    push.answer()
                );
                if lost {
                    push.deliver().map_err(|e| e.to_string())?;
                } else {
                    self.nodes[n].answers.push(Reply::Push(push));
                }
            }
            Flight::Refused {
                answer: Some(answer),
            } => {
                self.applied = format!("node {n}'s, refused before the front: {answer:?}");
                self.nodes[n].answers.push(Reply::Refused(answer));
            }
            Flight::Refused { answer: None } => {}
        }
        Ok(())
    }

    /// `n`'s newest flight not yet lost, applied or not, loses its reply:
    /// its client's connection closed, or a refused send's answer handed
    /// over (the host judges what it never heard).
    fn lose(&mut self, n: usize) -> Result<(), String> {
        let node = &mut self.nodes[n];
        if let Some(flight) = node.flights.iter_mut().rev().find(|f| f.replying()) {
            match flight {
                Flight::Held { push, lost } => {
                    *lost = true;
                    push.lose();
                }
                Flight::Refused { answer } => {
                    if let Some(answer) = answer.take() {
                        node.held.push_back(answer);
                    }
                }
            }
            return Ok(());
        }
        match node
            .answers
            .pop()
            .ok_or_else(|| format!("the model lost node {n}'s reply, which the front never held"))?
        {
            Reply::Push(mut push) => {
                push.lose();
                push.deliver().map_err(|e| e.to_string())
            }
            Reply::Refused(answer) => {
                node.held.push_back(answer);
                Ok(())
            }
        }
    }

    /// Every flight of `n` loses its reply, before its host is dropped: a
    /// held push still applies at its Apply.
    fn lose_all(&mut self, n: usize) {
        let node = &mut self.nodes[n];
        for flight in &mut node.flights {
            match flight {
                Flight::Held { push, lost } => {
                    *lost = true;
                    push.lose();
                }
                Flight::Refused { answer } => *answer = None,
            }
        }
        for reply in node.answers.drain(..) {
            if let Reply::Push(mut push) = reply {
                push.lose();
                let _ = push.deliver();
            }
        }
    }

    /// The home loses its last write of the line: every ref the write moved is
    /// back at its value before it, as the model's are, and each host's watch
    /// on its home reads the line.
    fn go_back(&mut self) -> Result<(), String> {
        let write = self
            .before
            .pop()
            .ok_or("the model lost a write never made")?;
        self.lost.insert(write[prefix().line().as_str()].1.clone());
        for (name, (was, _)) in &write {
            let args = match was {
                Some(was) => vec!["update-ref", name.as_str(), was.as_str()],
                None => vec!["update-ref", "-d", name.as_str()],
            };
            git(self.home.path(), &args).map_err(|e| e.to_string())?;
        }
        let at: CommitId = write[prefix().line().as_str()]
            .0
            .as_ref()
            .ok_or("the home had no line")?
            .parse()
            .map_err(|e| format!("the line's value: {e}"))?;
        for n in 0..self.nodes.len() {
            self.refuse_lost(n)?;
            if self.nodes[n].host.is_some() {
                self.on(n, HomeEvent::HomeLine(at))?;
            }
        }
        Ok(())
    }

    fn operator_write(&mut self) -> Result<(), String> {
        self.before.clear();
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

    /// The producer pushes `inbox/<n>` with `git`, straight to the home's
    /// path: a patch at the volume's first root that adds the file
    /// `patch-<n>.txt`,
    /// so it lands whole whatever the root holds since.
    fn producer_push(&mut self) -> Result<(), String> {
        self.patches += 1;
        let producer = self.producer.path();
        let blob = written(
            producer,
            &["hash-object", "-w", "--stdin"],
            &format!("patch {}\n", self.patches),
        )?;
        let index = producer.join("patch.index");
        let indexed = |args: &[&str]| -> Result<String, String> {
            let out = agentfs_test_home::git_command(producer)
                .env("GIT_INDEX_FILE", &index)
                .args(args)
                .output()
                .map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err(format!(
                    "git {}: {}",
                    args.join(" "),
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
        };
        // History's layout: `files/<aa>/<bb>/<name>`, the fan-out the
        // name's own blob id (docs/trees.md, "What a commit holds").
        let name = format!("patch-{}.txt", self.patches);
        let fan = written(producer, &["hash-object", "--stdin"], &name)?;
        let entry = format!("files/{}/{}/{name}", &fan[..2], &fan[2..4]);
        indexed(&["read-tree", "base"])?;
        indexed(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{blob},{entry}"),
        ])?;
        let tree = indexed(&["write-tree"])?;
        let commit = git(
            producer,
            &[
                "commit-tree",
                &tree,
                "-p",
                "base",
                "-m",
                &format!("patch {}", self.patches),
            ],
        )
        .map_err(|e| e.to_string())?;
        let number = PatchNumber::try_from(u64::from(self.patches)).map_err(|e| e.to_string())?;
        let inbox = prefix().inbox(number);
        let inbox = inbox.as_str();
        git(
            producer,
            &[
                "push",
                "-q",
                &format!("--force-with-lease={inbox}:"),
                &self.home.url(),
                &format!("{commit}:{inbox}"),
            ],
        )
        .map(drop)
        .map_err(|e| format!("the producer's push failed: {e}"))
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
        let (launcher, publish, by) = launcher_and_publish();
        let node = &mut self.nodes[n];
        node.by = Some(by);
        node.generation += 1;
        node.held.clear();
        node.client = None;
        node.fronted = 0;
        node.observed = false;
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
            includes: vec![self.nodes[n].include.clone()],
            exclude: None,
            attributes: None,
            push_grace: Duration::from_secs(2),
        };
        let (host, turn) = HomeHost::open(
            cache,
            lock,
            volume,
            self.nodes[n].settings.clone(),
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
        node.fronted = 0;
        node.observed = false;
        // Its pushes the model never counted die with it, unsent.
        for mut push in node.early.drain(..).chain(node.saves.drain(..)) {
            push.lose();
        }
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
                HostWork::RunPatches => {
                    self.observe_takes(n);
                    self.run_patches(n);
                    HomeEvent::PatchesRun
                }
                HostWork::OpenViews => {
                    self.observe_takes(n);
                    HomeEvent::ViewOpened
                }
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

    /// `n`'s domains' takes observed, once a host, as the binary's host
    /// observes them: each landed or failed take settles the domains (a
    /// patch's fork ends) and tells the host a fork may have ended.
    fn observe_takes(&mut self, n: usize) {
        let node = &mut self.nodes[n];
        let generation = node.generation;
        let Some(domains) = node.host.as_mut().and_then(HomeHost::domains) else {
            return;
        };
        if node.observed {
            return;
        }
        node.observed = true;
        let sent = self.sent.clone();
        domains.observe_takes(Arc::new(move |event: TakeEvent<'_>| {
            if matches!(event, TakeEvent::Landed | TakeEvent::Failed) {
                let _ = sent.send(Msg::Took {
                    node: n,
                    generation,
                });
            }
        }));
    }

    /// The patch queue's run at `n`'s lay-out, as the binary's host runs it:
    /// its failures are the run's stop, never the host's.
    fn run_patches(&mut self, n: usize) {
        let state = CacheDir::at(self.nodes[n].root.path(), self.id, label("node")).state();
        let node = &mut self.nodes[n];
        let settings = match node.settings.patches() {
            Ok(settings) => settings,
            Err(e) => {
                eprintln!("node {n}'s patch run did not start: {e}");
                return;
            }
        };
        let (Some(by), Some(domains)) = (
            node.by.as_ref(),
            node.host.as_mut().and_then(HomeHost::domains),
        ) else {
            return;
        };
        if let Err(e) = domains.finish_integrations(by) {
            eprintln!("node {n}'s integrations did not finish: {e}");
        }
        if let Err(e) = domains.run_patches(by, &state, &settings, &Default::default()) {
            eprintln!("node {n}'s patch run failed: {e}");
        }
    }

    // --- The channel -------------------------------------------------------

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
                let n = node;
                let lost = is_send_answer(&event) && self.sends_from_lost(n)?;
                let node = &mut self.nodes[n];
                if node.generation != generation || node.host.is_none() {
                    return Ok(true);
                }
                if !is_send_answer(&event) {
                    node.held.push_back(event);
                } else if node.fronted > 0 {
                    node.fronted -= 1;
                    node.held.push_back(event);
                } else if node.flights.len() < self.want[n] && !lost {
                    // Refused before it reached the front: the model's
                    // flight.
                    node.flights.push_back(Flight::Refused {
                        answer: Some(event),
                    });
                } else {
                    // A send the model never made, refused: what it
                    // judges next is what the model judges.
                    node.held.push_back(event);
                }
            }
            Msg::Took { node, generation } => {
                let node = &mut self.nodes[node];
                if node.generation == generation
                    && let Some(domains) = node.host.as_mut().and_then(HomeHost::domains)
                {
                    domains.settle();
                    node.held.push_back(HomeEvent::ForkEnded);
                }
            }
            Msg::Pushed { node, push } => self.arrived(node, push)?,
        }
        Ok(true)
    }

    /// A push reached `n`'s front, held: one that moves the line is a send,
    /// the model's flight once the model has sent it; any other waits for
    /// the model's world to show what it writes.
    fn arrived(&mut self, n: usize, push: HeldPush) -> Result<(), String> {
        let line = prefix().line();
        let node = &mut self.nodes[n];
        if push.updates().iter().any(|u| u.name == line.as_str()) {
            node.fronted += 1;
            node.early.push_back(push);
            self.refuse_lost(n)?;
            self.promote(n);
            Ok(())
        } else {
            node.saves.push(push);
            self.release_saves(n)
        }
    }

    /// Whether `n`'s host writes from a value the home lost since: its client
    /// refuses the send, which the model's host, reading the line first, never
    /// makes.
    fn sends_from_lost(&self, n: usize) -> Result<bool, String> {
        if self.lost.is_empty() {
            return Ok(false);
        }
        let from = match self.real_phase(n)? {
            Some(Phase::LayingOut { line, .. }) => line,
            Some(Phase::Serving { line, .. } | Phase::Leaving { line, .. }) => Some(line),
            _ => None,
        };
        let at = self.home_line_at();
        Ok(from
            .map(|line| line.commit().to_string())
            .is_some_and(|line| self.lost.contains(&line) && at.as_ref() != Some(&line)))
    }

    /// `n`'s early sends leased at a value the home lost since, handed over:
    /// the model's host reads the line before it sends, so it never makes
    /// them; the home refuses each, and its host judges and sends anew.
    fn refuse_lost(&mut self, n: usize) -> Result<(), String> {
        if self.lost.is_empty() {
            return Ok(());
        }
        let line = prefix().line();
        let at = self.home_line_at();
        let (gone, kept): (VecDeque<HeldPush>, VecDeque<HeldPush>) =
            std::mem::take(&mut self.nodes[n].early)
                .into_iter()
                .partition(|push| {
                    push.updates().iter().any(|u| {
                        u.name == line.as_str()
                            && at.as_ref() != Some(&u.old)
                            && self.lost.contains(&u.old)
                    })
                });
        self.nodes[n].early = kept;
        for push in gone {
            push.deliver()
                .map_err(|e| format!("node {n}'s send: {e}"))?;
        }
        Ok(())
    }

    /// `n`'s early sends made its flights while the model has more in
    /// flight than the replay holds.
    fn promote(&mut self, n: usize) {
        let node = &mut self.nodes[n];
        while node.flights.len() < self.want[n] {
            let Some(push) = node.early.pop_front() else {
                break;
            };
            node.flights.push_back(Flight::Held { push, lost: false });
        }
    }

    /// `n`'s held saves whose every ref the model's world shows, applied and
    /// answered.
    fn release_saves(&mut self, n: usize) -> Result<(), String> {
        let (shown, held): (Vec<HeldPush>, Vec<HeldPush>) =
            std::mem::take(&mut self.nodes[n].saves)
                .into_iter()
                .partition(|push| shows(&self.shown, &push.updates()));
        self.nodes[n].saves = held;
        for push in shown {
            push.deliver()
                .map_err(|e| format!("node {n}'s save: {e}"))?;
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

    /// The home line's value.
    fn home_line_at(&self) -> Option<String> {
        let line = format!("{}line", base());
        git(self.home_dir(), &["rev-parse", "--verify", "-q", &line]).ok()
    }

    /// The home line's kind and hold.
    fn home_line(&self) -> Result<Option<(&'static str, Option<String>)>, String> {
        let Some(at) = self.home_line_at() else {
            return Ok(None);
        };
        let commit = line_commit(self.home_dir(), &at)?;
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
    /// Every held push's client let go, so no git process outlives the
    /// replay.
    fn drop(&mut self) {
        for node in &mut self.nodes {
            drop(node.host.take());
            for flight in node.flights.drain(..) {
                if let Flight::Held { mut push, .. } = flight {
                    push.lose();
                }
            }
            for mut push in node.early.drain(..).chain(node.saves.drain(..)) {
                push.lose();
            }
            for reply in node.answers.drain(..) {
                if let Reply::Push(mut push) = reply {
                    push.lose();
                }
            }
        }
    }
}

/// `git args` in `dir` with `input` on its standard input: its standard
/// output, trimmed.
fn written(dir: &Path, args: &[&str], input: &str) -> Result<String, String> {
    use std::io::Write as _;
    let mut child = agentfs_test_home::git_command(dir)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    child
        .stdin
        .take()
        .ok_or("no standard input")?
        .write_all(input.as_bytes())
        .map_err(|e| e.to_string())?;
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// The replay volume's prefix on its home.
/// The line value `at`, read from the repository `dir`.
fn line_commit(dir: &Path, at: &str) -> Result<LineCommit, String> {
    let text = git(dir, &["cat-file", "commit", at]).map_err(|e| e.to_string())?;
    let message = text.split_once("\n\n").map_or("", |(_, m)| m);
    decode(message).map_err(|e| e.to_string())
}

fn prefix() -> Prefix {
    Prefix::of(&VolumeName::parse(VOLUME).expect("a volume name"))
}

/// `refs/agentfs/<volume>/v<MAJOR>/`: the volume's refs on its home.
fn base() -> String {
    let line = prefix().line();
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
    } else if rest == "line" {
        rest.to_owned()
    } else if let Some(number) = rest.strip_prefix("inbox/") {
        let number: PatchNumber = number.parse().ok()?;
        format!("inbox/{}", u64::from(number))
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

/// The home's refs `world` shows, in the model's vocabulary.
fn model_names(world: &HomeWorld) -> BTreeSet<String> {
    world
        .home_refs()
        .iter()
        .filter_map(|r| model_name(r))
        .collect()
}

/// Whether `shown` (the model's home refs) shows what a push's `updates`
/// write: each created or moved ref the model keeps among them there, each
/// deleted one gone. Refs the model does not keep (the rows, the notes)
/// show nothing.
fn shows(shown: &BTreeSet<String>, updates: &[RefUpdate]) -> bool {
    updates.iter().all(|u| match real_name(&u.name) {
        None => true,
        Some(name) => shown.contains(&name) != u.deletes(),
    })
}

/// Whether a host's event is its worker's answer to a send.
fn is_send_answer(event: &HomeEvent) -> bool {
    matches!(event, HomeEvent::Woke(woke) if woke.is_send_answer())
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
    replay_run(seed, home::run)
}

/// As [`replay_seed`], on a home that goes back
/// (`agentfs_model::home::run_back`).
///
/// # Errors
///
/// As [`replay_seed`].
///
/// # Panics
///
/// As [`replay_seed`].
pub fn replay_seed_back(seed: u64) -> Result<Replayed, Disagreement> {
    replay_run(seed, home::run_back)
}

/// One of the model's random runs, each step handed to the recorder.
type Run = fn(u64, &mut dyn FnMut(&Action, &HomeWorld)) -> Result<(), Violation>;

fn replay_run(seed: u64, run: Run) -> Result<Replayed, Disagreement> {
    let mut replay = HomeReplay::new(3).expect("the replay's home");
    let mut replayed = Replayed {
        steps: 0,
        ended_at: None,
    };
    let mut failed: Option<Disagreement> = None;
    let mut k = 0;
    let model = run(seed, &mut |action, world| {
        let at = k;
        k += 1;
        if failed.is_some() || replayed.ended_at.is_some() {
            return;
        }
        if let Scope::Outside(_) = scope(action, world) {
            replayed.ended_at = Some(at);
            return;
        }
        match replay
            .step(action, world)
            .and_then(|()| replay.agrees(world))
        {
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
    if replayed.ended_at.is_none() {
        replay.finish().map_err(|mut d| {
            d.detail = format!("seed {seed}: {}", d.detail);
            d
        })?;
    }
    Ok(replayed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const N0: NodeId = NodeId(0);

    /// A model world whose node 0 serves.
    fn serving() -> HomeWorld {
        let mut w = HomeWorld::new(3).expect("the world");
        w.step(&Action::Publish(N0)).expect("a publish");
        for _ in 0..50 {
            if w.phase_name(N0) == "serving" {
                return w;
            }
            let enabled = w.enabled();
            let next = [Action::Apply(N0), Action::Attempt(N0)]
                .into_iter()
                .find(|a| enabled.contains(a))
                .expect("node 0's host has a step");
            w.step(&next).expect("a host step");
        }
        panic!("node 0 never served");
    }

    #[test]
    fn a_save_is_shown_once_the_world_has_each_ref_it_writes() {
        let update = |name: &str, new: &str| RefUpdate {
            old: "0".repeat(40),
            new: new.repeat(40),
            name: format!("{}{name}", base()),
        };
        let save = [
            update("fenced/pod-1/root", "a"),
            // A ref the model does not keep shows nothing.
            update("fenced/pod-1/fork/3", "b"),
        ];
        let mut world: BTreeSet<String> = ["refs/v/line".to_owned()].into();
        assert!(!shows(&world, &save), "the model has not saved yet");
        world.insert("refs/v/fenced/pod-1/root".to_owned());
        assert!(shows(&world, &save));
        let deleted = [update("fenced/pod-1/root", "0")];
        assert!(!shows(&world, &deleted), "the world still has it");
    }

    #[test]
    fn a_power_cut_is_replayed_only_when_it_lost_nothing() {
        let cut = Action::PowerCut(N0);

        let mut w = serving();
        w.step(&Action::Record(N0)).expect("a record");
        w.step(&cut).expect("a power cut");
        assert_eq!(w.lost(), 1);
        assert_eq!(scope(&cut, &w), Scope::Outside("power-loss job"));

        let mut w = serving();
        w.step(&Action::Record(N0)).expect("a record");
        w.step(&Action::Build(N0)).expect("a build");
        w.step(&cut).expect("a power cut");
        assert_eq!(w.lost(), 0);
        assert_eq!(scope(&cut, &w), Scope::Replayed);

        for a in [
            Action::Publish(N0),
            Action::Crash(NodeId(1)),
            Action::Die(NodeId(2)),
            Action::Lose(N0),
            Action::HomeDown,
        ] {
            assert_eq!(scope(&a, &w), Scope::Replayed, "{a:?}");
        }
    }
}
