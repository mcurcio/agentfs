//! The home protocol of remote-backed volumes, modelled on the real `git`
//! program (docs/remotes.md, whose invariants I1 to I6 it checks): a bare
//! home, nodes with caches and phase records, two mirrors, a producer, and
//! Kubernetes' attach-detach ([`kube`]). Each push
//! is split into Send and Apply so any action can run between them, and Lose
//! drops a reply. After every step [`check`] reads the home's refs and each
//! node's record and judges invariants I1 to I6. It shares no code with the
//! service it is checked against (`agentfs-conformance` replays its traces
//! there).
//!
//! What a node's host does follows the design page's phase table, one host
//! step per [`Action::Attempt`]:
//!
//! - Rule L: every write moves `line`, leased at the value the writer last
//!   landed, in one `git push --atomic` with the tip it changes sent plain.
//! - One pending: the next line value is minted, recorded in the phase record,
//!   then sent; a write whose reply is not "landed" is judged by reading
//!   `line` (equal to the pending: landed; to its previous: sent again; any
//!   other value of the writer's own hold: the home went back, so the pending
//!   is dropped and the next is minted from that value; else overtaken), and
//!   no new pending is minted while one is unresolved.
//! - A home can go back ([`Action::HomeBack`]): its disk loses the last write
//!   it reported, the line and the tip. Only a world made to
//!   ([`HomeWorld::going_back`]) does, and only while the hold that wrote it
//!   still has its cache: what a settled cache's release put on a disk that
//!   then lost it, no writer can put back.
//! - A take needs the grant a Publish carries; no take is resumed from disk.
//! - A divergence (a tip another writer moved) saves the writer's tip under
//!   `diverged/root/<found>`, create or forward; followers get landed values
//!   only.
//! - The NodeUnpublish table: OK only from a settled record; a fenced cache
//!   answers OK once its view is closed and its records are saved under
//!   `fenced/<hold>/`.
//!
//! The model keeps no cache across moves (slice S8): a cache that settles is
//! removed at once, and its data stays readable for the checks until the next
//! Publish on its node lays a cache out again.

pub mod check;
pub mod kube;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::git::{Output, try_git};
use kube::Kube;

/// One node of the world, by its index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(pub u8);

/// One step a run may take.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Action {
    /// Kubernetes attached the volume to `node` and the kubelet publishes.
    Publish(NodeId),
    /// The workload on `node` records a change.
    Record(NodeId),
    /// `node`'s journal is built through its last record.
    Build(NodeId),
    /// `node`'s host makes its next home attempt: up to its Send.
    Attempt(NodeId),
    /// `node`'s pending push reaches the home and is applied, or refused.
    Apply(NodeId),
    /// `node`'s pending push's reply is lost.
    Lose(NodeId),
    /// `node` pushes its landed values to mirror `mirror`.
    MirrorAttempt(NodeId, u8),
    /// The kubelet unpublishes on `node`.
    Unpublish(NodeId),
    /// `node`'s CSI plugin restarts: its host, the plugin's child, ends, and
    /// the new plugin starts one from the record, as after a crash.
    PluginRestart(NodeId),
    /// `node`'s host is killed and restarted.
    Crash(NodeId),
    /// `node` loses power: what was not durable is gone.
    PowerCut(NodeId),
    /// `node` dies and is unhealthy.
    Die(NodeId),
    /// A dead `node` returns with its disk.
    Return(NodeId),
    /// Kubernetes force-detaches the dead `node`.
    ForcedDetach(NodeId),
    /// An operator writes a tip on the home past the line.
    OperatorWrite,
    /// The producer adds a patch to the inbox.
    ProducerPush,
    HomeDown,
    HomeUp,
    /// The home's disk loses the last write to the line: it is back at the
    /// value before it.
    HomeBack,
}

/// One write of the line, every ref it moved with its value before it (none:
/// it made the ref) and after it. A push is atomic, so a home that loses the
/// line's move loses them all.
pub type Lost = BTreeMap<String, (Option<String>, String)>;

/// What a write that took a home's refs from `before` to `after` moved. No
/// write of the line deletes a ref.
pub fn moved(before: &BTreeMap<String, String>, after: &BTreeMap<String, String>) -> Lost {
    after
        .iter()
        .filter(|(name, at)| before.get(*name) != Some(at))
        .map(|(name, at)| (name.clone(), (before.get(name).cloned(), at.clone())))
        .collect()
}

/// The volume's id, named by every line value.
const VOLUME: &str = "vol-a";
/// The volume's prefix on the home, and the refs under it.
const LINE: &str = "refs/v/line";
const ROOT: &str = "refs/v/heads/root";
const INBOX: &str = "refs/v/inbox/";
const MIRRORS: u8 = 2;
/// Bounds on one run, so every run ends.
const RECORDS: u32 = 10;
const OPERATOR_WRITES: u32 = 2;
const PATCHES: u32 = 2;
const DEATHS: u32 = 2;
const CRASHES: u32 = 3;
const BACKS: u32 = 3;
/// The steps [`HomeWorld::finish`] may take for each of its two phases.
const FAIR_STEPS: usize = 300;

static WORLDS: AtomicU64 = AtomicU64::new(0);

/// What a line value says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Create,
    Take,
    Stage,
    Release,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Take => "take",
            Self::Stage => "stage",
            Self::Release => "release",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "create" => Self::Create,
            "take" => Self::Take,
            "stage" => Self::Stage,
            "release" => Self::Release,
            _ => return None,
        })
    }
}

/// One `line` commit, decoded: the empty tree, its fields in trailers.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Line {
    value: String,
    kind: Kind,
    volume: String,
    hold: Option<String>,
    previous: Option<String>,
    from: Option<String>,
    root: String,
    patches: u32,
}

impl Line {
    fn held(&self) -> bool {
        matches!(self.kind, Kind::Take | Kind::Stage)
    }
}

/// A node's phase record, as the design page's table has it. `Settled` is
/// not kept: with no kept cache a settling cache goes straight to
/// `Removing`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    LayingOut {
        pod: String,
        line: Option<String>,
        pending: Option<String>,
    },
    Serving {
        hold: String,
        line: String,
        pending: Option<String>,
    },
    Leaving {
        hold: String,
        line: String,
        pending: Option<String>,
    },
    Fenced {
        hold: String,
        view_open: bool,
        saved: bool,
    },
    Removing,
}

impl Phase {
    fn name(&self) -> &'static str {
        match self {
            Self::LayingOut { .. } => "laying_out",
            Self::Serving { .. } => "serving",
            Self::Leaving { .. } => "leaving",
            Self::Fenced { .. } => "fenced",
            Self::Removing => "removing",
        }
    }
}

/// Whether NodeUnpublish may answer OK for a cache whose record is `phase`
/// (the design page's table).
fn settled(phase: Option<&Phase>) -> bool {
    match phase {
        None | Some(Phase::Removing) => true,
        Some(Phase::LayingOut { line, pending, .. }) => line.is_none() && pending.is_none(),
        Some(_) => false,
    }
}

/// A host's memory, lost when it stops.
#[derive(Debug, Clone, Default)]
struct Host {
    /// The take grant the last Publish carried.
    grant: Option<String>,
    /// The flight this host awaits the reply of.
    waiting: Option<u64>,
    /// A reply that arrived: whether the push landed.
    reply: Option<bool>,
    /// A restart with nothing pending: `line` is read again before the next
    /// write.
    confirm: bool,
}

/// One node: its cache on disk, its phase record and its host.
#[derive(Debug)]
struct Node {
    dir: PathBuf,
    phase: Option<Phase>,
    alive: bool,
    host: Host,
    /// Records since the cache was laid out, and how many are built.
    records: u32,
    built: u32,
    /// The cache's tip: the laid-out root, patches, built records.
    tip: Option<String>,
    /// How many of the producer's patches the tip holds.
    patches: u32,
    /// The last built record's commit, none before the first.
    journal: Option<String>,
}

/// A push sent and not yet applied: it lives in the network, so a host that
/// stops leaves it behind and it can land later (F10).
#[derive(Debug, Clone)]
struct Flight {
    id: u64,
    node: NodeId,
    value: String,
    previous: Option<String>,
    args: Vec<String>,
    /// Each ref the push moves, with the home's value of it when it was sent
    /// (none: the push makes it).
    was: BTreeMap<String, Option<String>>,
}

/// What the last check saw on the home.
#[derive(Debug, Default)]
struct Seen {
    line: Option<String>,
    root: Option<String>,
}

/// How a pending write was judged.
enum Judged {
    Landed,
    NotLanded,
    /// The line is another value of the writer's own hold.
    Behind(Line),
    Overtaken(Line),
}

/// The world one run plays in.
pub struct HomeWorld {
    root: PathBuf,
    home: PathBuf,
    mirrors: Vec<PathBuf>,
    producer: PathBuf,
    nodes: Vec<Node>,
    kube: Kube,
    home_up: bool,
    flights: Vec<Flight>,
    next_flight: u64,
    /// A counter that makes every commit's message its own.
    stamp: u64,
    records_made: u32,
    operator_writes: u32,
    patches: u32,
    deaths: u32,
    crashes: u32,
    /// Whether the home may go back, how often it did, and what each write it
    /// can still lose moved.
    goes_back: bool,
    backs: u32,
    /// How often a writer went on from an older value of its own.
    behind: u32,
    before: Vec<Lost>,
    /// What the home took and lost when it went back: a follower may hold it
    /// before the home does once more.
    took: std::collections::BTreeSet<String>,
    /// Records the last step's PowerCut dropped unbuilt.
    lost: u32,
    /// Each line value decoded once; a commit never changes.
    lines: RefCell<BTreeMap<String, Line>>,
    /// What the last step did, for the checks.
    last: Option<Action>,
    ok_unpublish: Option<NodeId>,
    removed: Vec<(NodeId, Phase)>,
    minted_takes: Vec<(NodeId, String, bool)>,
    seen: RefCell<Seen>,
}

fn git_run(dir: &Path, args: &[String], input: Option<&str>) -> Output {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    try_git(dir, &args, input)
}

fn ok(dir: &Path, args: &[&str]) -> String {
    let o = try_git(dir, args, None);
    assert!(
        o.code == 0,
        "git {args:?} in {} failed: {}",
        dir.display(),
        o.stderr
    );
    o.stdout.trim_end().to_string()
}

fn path(p: &Path) -> String {
    p.display().to_string()
}

fn init(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let o = try_git(dir, &["init", "-q", "--bare"], None);
    if o.code != 0 {
        return Err(io::Error::other(o.stderr));
    }
    // The empty tree every commit of the model carries.
    let o = try_git(dir, &["mktree"], Some(""));
    if o.code != 0 {
        return Err(io::Error::other(o.stderr));
    }
    Ok(())
}

const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

fn encode(
    kind: Kind,
    hold: Option<&str>,
    previous: Option<&str>,
    from: Option<&str>,
    root: &str,
    patches: u32,
) -> String {
    let mut m = format!(
        "agentfs line {}\n\nAgentfs-Volume: {VOLUME}\n",
        kind.as_str()
    );
    if let Some(h) = hold {
        m.push_str(&format!("Agentfs-Hold: {h}\n"));
    }
    if let Some(p) = previous {
        m.push_str(&format!("Agentfs-Previous: {p}\n"));
    }
    if let Some(f) = from {
        m.push_str(&format!("Agentfs-From: {f}\n"));
    }
    m.push_str(&format!(
        "Agentfs-Root: {root}\nAgentfs-Patches: {patches}\n"
    ));
    m
}

fn decode(value: &str, commit: &str) -> Line {
    let message = commit.split_once("\n\n").map_or("", |(_, m)| m);
    let kind = message
        .lines()
        .next()
        .and_then(|s| s.strip_prefix("agentfs line "))
        .and_then(Kind::parse)
        .unwrap_or_else(|| panic!("{value} is not a line commit"));
    let field = |name: &str| {
        message
            .lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix(": "))
            .map(str::to_string)
    };
    Line {
        value: value.to_string(),
        kind,
        volume: field("Agentfs-Volume").unwrap_or_default(),
        hold: field("Agentfs-Hold"),
        previous: field("Agentfs-Previous"),
        from: field("Agentfs-From"),
        root: field("Agentfs-Root").unwrap_or_default(),
        patches: field("Agentfs-Patches")
            .and_then(|p| p.parse().ok())
            .unwrap_or(0),
    }
}

impl HomeWorld {
    /// A world of `nodes` nodes and two mirrors, the volume created on a
    /// fresh home.
    ///
    /// # Errors
    ///
    /// The repositories could not be made.
    pub fn new(nodes: u8) -> io::Result<Self> {
        let root = std::env::temp_dir().join(format!(
            "agentfs-home-{}-{}",
            std::process::id(),
            WORLDS.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home.git");
        init(&home)?;
        let mirrors: Vec<PathBuf> = (0..MIRRORS)
            .map(|m| root.join(format!("mirror{m}.git")))
            .collect();
        for m in &mirrors {
            init(m)?;
        }
        let producer = root.join("producer.git");
        init(&producer)?;
        let mut node_list = Vec::new();
        for i in 0..nodes {
            let dir = root.join(format!("node{i}.git"));
            init(&dir)?;
            node_list.push(Node {
                dir,
                phase: None,
                alive: true,
                host: Host::default(),
                records: 0,
                built: 0,
                tip: None,
                patches: 0,
                journal: None,
            });
        }
        let mut w = Self {
            root,
            home,
            mirrors,
            producer,
            nodes: node_list,
            kube: Kube::default(),
            home_up: true,
            flights: Vec::new(),
            next_flight: 1,
            stamp: 0,
            records_made: 0,
            operator_writes: 0,
            patches: 0,
            deaths: 0,
            crashes: 0,
            goes_back: false,
            backs: 0,
            behind: 0,
            before: Vec::new(),
            took: std::collections::BTreeSet::new(),
            lost: 0,
            lines: RefCell::new(BTreeMap::new()),
            last: None,
            ok_unpublish: None,
            removed: Vec::new(),
            minted_takes: Vec::new(),
            seen: RefCell::new(Seen::default()),
        };
        // The create: the volume's first commit and a released line.
        let first = w.commit(&w.home.clone(), &[], "agentfs volume created");
        let message = encode(Kind::Create, None, None, None, &first, 0);
        let line = w.commit_message(&w.home.clone(), std::slice::from_ref(&first), &message);
        ok(&w.home, &["update-ref", ROOT, &first]);
        ok(&w.home, &["update-ref", LINE, &line]);
        check::check(&w).map_err(|v| io::Error::other(v.to_string()))?;
        Ok(w)
    }

    /// This world, whose home can go back ([`Action::HomeBack`]).
    #[must_use]
    pub fn going_back(mut self) -> Self {
        self.goes_back = true;
        self
    }

    /// Whether the home can lose its last write now: one of the hold that
    /// has the line, whose cache is still there to write it again, and that
    /// no host has yet to hear of (a release heard of settles its cache).
    fn may_go_back(&self) -> bool {
        let Some(before) = self.before.last().and_then(|w| w[LINE].0.as_ref()) else {
            return false;
        };
        let hold = self.known(before).hold;
        self.goes_back
            && self.home_up
            && self.backs < BACKS
            && self.nodes.iter().all(|n| n.host.reply.is_none())
            && self.home_line().is_some_and(|line| line.hold == hold)
            && self.nodes.iter().any(|n| match &n.phase {
                Some(Phase::Serving { hold: h, .. } | Phase::Leaving { hold: h, .. }) => {
                    Some(h) == hold.as_ref()
                }
                Some(Phase::LayingOut {
                    pod, line: Some(_), ..
                }) => Some(pod) == hold.as_ref(),
                _ => false,
            })
    }

    fn go_back(&mut self) {
        self.backs += 1;
        let write = self.before.pop().expect("a write to lose");
        self.took.extend(check::holds(self));
        for (name, (was, _)) in &write {
            match was {
                Some(was) => ok(&self.home, &["update-ref", name, was]),
                None => ok(&self.home, &["update-ref", "-d", name]),
            };
        }
        // Each host's ref watch on its home ends with it, and reads the line
        // when it is back.
        for node in &mut self.nodes {
            if node.alive {
                node.host.confirm |= matches!(
                    node.phase,
                    Some(
                        Phase::Serving { pending: None, .. }
                            | Phase::Leaving { pending: None, .. }
                            | Phase::LayingOut {
                                line: Some(_),
                                pending: None,
                                ..
                            }
                    )
                );
            }
        }
    }

    /// The actions enabled now, in a fixed order a seed picks from.
    pub fn enabled(&self) -> Vec<Action> {
        let mut out = Vec::new();
        for (i, node) in self.nodes.iter().enumerate() {
            let n = NodeId(i as u8);
            if !node.alive {
                if self.flights.iter().any(|f| f.node == n) && self.home_up {
                    out.push(Action::Apply(n));
                }
                out.push(Action::Return(n));
                if self.kube.attached() == Some(n) {
                    out.push(Action::ForcedDetach(n));
                }
                continue;
            }
            if self.may_publish(n) {
                out.push(Action::Publish(n));
            }
            if self.records_made < RECORDS && self.view_open(n) {
                out.push(Action::Record(n));
            }
            if node.records > node.built {
                out.push(Action::Build(n));
            }
            if self.wants(n) {
                out.push(Action::Attempt(n));
            }
            if self.home_up && self.flights.iter().any(|f| f.node == n) {
                out.push(Action::Apply(n));
            }
            if node.host.waiting.is_some() || node.host.reply.is_some() {
                out.push(Action::Lose(n));
            }
            for m in 0..MIRRORS {
                if self.follower_due(n, m) {
                    out.push(Action::MirrorAttempt(n, m));
                }
            }
            if self.kube.attached() == Some(n) || !settled(node.phase.as_ref()) {
                out.push(Action::Unpublish(n));
            }
            // Faults only where a cache is: a fault on an idle node shows
            // nothing. A plugin restart ends the host as a crash does, and
            // shares its bound.
            let cache = !matches!(node.phase, None | Some(Phase::Removing));
            if cache && self.crashes < CRASHES {
                out.push(Action::PluginRestart(n));
                out.push(Action::Crash(n));
                out.push(Action::PowerCut(n));
            }
            if cache && self.deaths < DEATHS {
                out.push(Action::Die(n));
            }
        }
        if self.home_up {
            if self.operator_writes < OPERATOR_WRITES {
                out.push(Action::OperatorWrite);
            }
            if self.patches < PATCHES {
                out.push(Action::ProducerPush);
            }
            out.push(Action::HomeDown);
        } else {
            out.push(Action::HomeUp);
        }
        if self.may_go_back() {
            out.push(Action::HomeBack);
        }
        out
    }

    /// `action` taken, then every invariant checked.
    ///
    /// # Errors
    ///
    /// [`check::Violation`]: the first invariant the step broke.
    pub fn step(&mut self, action: &Action) -> Result<(), check::Violation> {
        self.ok_unpublish = None;
        self.removed.clear();
        self.minted_takes.clear();
        self.lost = 0;
        self.last = Some(action.clone());
        match *action {
            Action::Publish(n) => self.publish(n),
            Action::Record(n) => self.record(n),
            Action::Build(n) => self.build(n),
            Action::Attempt(n) => self.attempt(n),
            Action::Apply(n) => self.apply(n),
            Action::Lose(n) => {
                let h = &mut self.node_mut(n).host;
                h.waiting = None;
                h.reply = None;
            }
            Action::MirrorAttempt(n, m) => self.mirror_attempt(n, m),
            Action::Unpublish(n) => self.unpublish(n),
            // A plugin restart ends its host, and the new plugin's start gives
            // a host to every record not settled: a restart from the record.
            Action::Crash(n) | Action::PluginRestart(n) => {
                self.crashes += 1;
                self.restart(n);
            }
            Action::PowerCut(n) => {
                self.crashes += 1;
                // Records not built were not yet durable.
                let node = self.node_mut(n);
                let lost = node.records - node.built;
                node.records = node.built;
                self.lost = lost;
                self.restart(n);
            }
            Action::Die(n) => {
                self.deaths += 1;
                let node = self.node_mut(n);
                node.alive = false;
                node.host = Host::default();
            }
            Action::Return(n) => {
                self.node_mut(n).alive = true;
                self.restart(n);
            }
            Action::ForcedDetach(n) => {
                let healthy = self.node(n).alive;
                self.kube.force_detach(n, healthy);
            }
            Action::OperatorWrite => self.operator_write(),
            Action::ProducerPush => self.producer_push(),
            Action::HomeDown => self.home_up = false,
            Action::HomeUp => self.home_up = true,
            Action::HomeBack => self.go_back(),
        }
        check::check(self)
    }

    /// Liveness under a fair schedule with every node and the home up: the
    /// dead return, every planned stop settles and the volume is detached;
    /// then a start on node 0 serves. A test's last step.
    ///
    /// # Errors
    ///
    /// [`check::Violation`]: an invariant a step broke, or
    /// [`check::Invariant::Liveness`] when the schedule ran out first.
    pub fn finish(&mut self) -> Result<(), check::Violation> {
        self.finish_recorded(&mut |_, _| {})
    }

    /// [`HomeWorld::finish`], each step handed to `record` after it.
    fn finish_recorded(
        &mut self,
        record: &mut dyn FnMut(&Action, &HomeWorld),
    ) -> Result<(), check::Violation> {
        if !self.home_up {
            self.recorded(&Action::HomeUp, record)?;
        }
        for i in 0..self.nodes.len() {
            if !self.nodes[i].alive {
                self.recorded(&Action::Return(NodeId(i as u8)), record)?;
            }
        }
        let fair = |a: &Action| match a {
            Action::Apply(_) => Some(0),
            Action::Attempt(_) => Some(1),
            Action::Build(_) => Some(2),
            Action::Unpublish(_) => Some(3),
            _ => None,
        };
        self.drive(
            fair,
            |w| w.kube.attached().is_none() && w.nodes.iter().all(|n| settled(n.phase.as_ref())),
            record,
        )?;
        self.recorded(&Action::Publish(NodeId(0)), record)?;
        let serve = |a: &Action| match a {
            Action::Apply(_) => Some(0),
            Action::Attempt(_) => Some(1),
            Action::Build(_) => Some(2),
            _ => None,
        };
        self.drive(
            serve,
            |w| matches!(w.nodes[0].phase, Some(Phase::Serving { pending: None, .. })),
            record,
        )
    }

    /// `action` stepped, then handed to `record` with the world after it.
    fn recorded(
        &mut self,
        action: &Action,
        record: &mut dyn FnMut(&Action, &HomeWorld),
    ) -> Result<(), check::Violation> {
        self.step(action)?;
        record(action, self);
        Ok(())
    }

    /// The line's kind (`create`, `take`, `stage` or `release`) and hold,
    /// as the home holds it now; none before the volume is made.
    pub fn line(&self) -> Option<(&'static str, Option<String>)> {
        self.home_line().map(|l| (l.kind.as_str(), l.hold))
    }

    /// The records the last step's PowerCut dropped unbuilt; 0 after any
    /// other step. A PowerCut that lost none is the same step as a Crash.
    pub fn lost(&self) -> u32 {
        self.lost
    }

    /// How often a writer found the home at an older value of its own hold,
    /// and went on from it.
    pub fn behind(&self) -> u32 {
        self.behind
    }

    /// The pod the volume's attachment runs, whose uid a Publish carries.
    pub fn pod(&self) -> Option<&str> {
        self.kube.pod()
    }

    /// Whether `node`'s record holds a pending write.
    pub fn pending(&self, node: NodeId) -> bool {
        match &self.node(node).phase {
            Some(
                Phase::LayingOut { pending, .. }
                | Phase::Serving { pending, .. }
                | Phase::Leaving { pending, .. },
            ) => pending.is_some(),
            _ => false,
        }
    }

    /// Whether `node`'s lay-out has landed its take.
    pub fn taken(&self, node: NodeId) -> bool {
        matches!(
            self.node(node).phase,
            Some(Phase::LayingOut { line: Some(_), .. })
        )
    }

    /// Whether `node`'s fenced cache has saved what the home lacks.
    pub fn saved(&self, node: NodeId) -> bool {
        matches!(
            self.node(node).phase,
            Some(Phase::Fenced { saved: true, .. })
        )
    }

    /// How many of `node`'s pushes are sent and not yet applied.
    pub fn flights(&self, node: NodeId) -> usize {
        self.flights.iter().filter(|f| f.node == node).count()
    }

    /// Whether `node`'s host awaits the reply of a push.
    pub fn waiting(&self, node: NodeId) -> bool {
        self.node(node).host.waiting.is_some()
    }

    /// `node`'s writer sends its tip ahead of its next push, as it does
    /// where the home takes no push that large (docs/remotes.md, "A remote's
    /// largest push"), and is cut short there. Not an [`Action`]: it moves
    /// no ref a rule names, so the random runs have nothing to learn from it.
    ///
    /// # Panics
    ///
    /// `node` holds no pod or has nothing built.
    pub fn send_ahead(&mut self, node: NodeId) {
        let dir = self.node(node).dir.clone();
        let pod = self.pod().expect("a pod holds the volume").to_owned();
        let tip = self.node(node).tip.clone().expect("a built tip");
        let tree = ok(&dir, &["hash-object", "-t", "tree", "-w", "/dev/null"]);
        let part = ok(
            &dir,
            &["commit-tree", tree.trim(), "-p", &tip, "-m", "a part"],
        );
        let to = format!("+{}:refs/v/steps/{pod}/history", part.trim());
        let home = self.home.display().to_string();
        ok(&dir, &["push", "--quiet", &home, &to]);
    }

    /// The names of the home's refs, for a scenario's assertions.
    pub fn home_refs(&self) -> Vec<String> {
        ok(&self.home, &["for-each-ref", "--format=%(refname)"])
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// The home's refs and their values.
    fn home_values(&self) -> BTreeMap<String, String> {
        ok(
            &self.home,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
        .lines()
        .filter_map(|line| line.split_once(' '))
        .map(|(name, at)| (name.to_string(), at.to_string()))
        .collect()
    }

    /// `node`'s phase, by its name in the design page (`none` without a
    /// record), for a scenario's assertions.
    pub fn phase_name(&self, node: NodeId) -> &'static str {
        self.node(node).phase.as_ref().map_or("none", Phase::name)
    }

    /// Steps the first enabled action `rank` ranks lowest until `done`.
    fn drive(
        &mut self,
        rank: impl Fn(&Action) -> Option<u8>,
        done: impl Fn(&Self) -> bool,
        record: &mut dyn FnMut(&Action, &HomeWorld),
    ) -> Result<(), check::Violation> {
        for _ in 0..FAIR_STEPS {
            if done(self) {
                return Ok(());
            }
            let next = self
                .enabled()
                .into_iter()
                .filter_map(|a| rank(&a).map(|r| (r, a)))
                .min_by_key(|(r, _)| *r);
            let Some((_, a)) = next else { break };
            self.recorded(&a, record)?;
        }
        if done(self) {
            return Ok(());
        }
        let phases: Vec<String> = (0..self.nodes.len())
            .map(|i| format!("node {i} {}", self.phase_name(NodeId(i as u8))))
            .collect();
        Err(check::Violation {
            invariant: check::Invariant::Liveness,
            detail: format!(
                "a fair schedule did not settle in {FAIR_STEPS} steps: {}, attached {:?}",
                phases.join(", "),
                self.kube.attached()
            ),
        })
    }

    fn node(&self, n: NodeId) -> &Node {
        &self.nodes[n.0 as usize]
    }

    fn node_mut(&mut self, n: NodeId) -> &mut Node {
        &mut self.nodes[n.0 as usize]
    }

    fn next_stamp(&mut self) -> u64 {
        self.stamp += 1;
        self.stamp
    }

    fn commit(&mut self, dir: &Path, parents: &[String], subject: &str) -> String {
        let message = format!("{subject} ({})\n", self.next_stamp());
        self.commit_message(dir, parents, &message)
    }

    fn commit_message(&mut self, dir: &Path, parents: &[String], message: &str) -> String {
        let mut args = vec!["commit-tree".to_string(), EMPTY_TREE.to_string()];
        for p in parents {
            args.push("-p".to_string());
            args.push(p.clone());
        }
        let o = git_run(dir, &args, Some(message));
        assert!(
            o.code == 0,
            "commit-tree in {}: {}",
            dir.display(),
            o.stderr
        );
        o.stdout.trim().to_string()
    }

    /// `name`'s value in the bare repository `dir`.
    fn ref_in(dir: &Path, name: &str) -> Option<String> {
        let o = try_git(dir, &["rev-parse", "--verify", "-q", name], None);
        (o.code == 0).then(|| o.stdout.trim().to_string())
    }

    /// The line value `value`, decoded from `dir`, which holds it.
    fn line_in(&self, dir: &Path, value: &str) -> Line {
        if let Some(l) = self.lines.borrow().get(value) {
            return l.clone();
        }
        let line = decode(value, &ok(dir, &["cat-file", "commit", value]));
        self.lines
            .borrow_mut()
            .insert(value.to_string(), line.clone());
        line
    }

    /// A line value this world minted or read before.
    fn known(&self, value: &str) -> Line {
        self.lines
            .borrow()
            .get(value)
            .cloned()
            .unwrap_or_else(|| panic!("line {value} was never read"))
    }

    /// The home's `line`, read.
    fn home_line(&self) -> Option<Line> {
        let value = Self::ref_in(&self.home, LINE)?;
        Some(self.line_in(&self.home, &value))
    }

    /// Fetches everything under the volume's prefix into `n`'s cache.
    fn fetch(&self, n: NodeId) {
        let dir = &self.node(n).dir;
        ok(
            dir,
            &["fetch", "-q", &path(&self.home), "+refs/v/*:refs/home/*"],
        );
    }

    fn may_publish(&self, n: NodeId) -> bool {
        let node = self.node(n);
        if !(self.kube.may_attach(n) || self.kube.attached() == Some(n)) {
            return false;
        }
        match &node.phase {
            Some(Phase::Serving { hold, .. }) => self.kube.pod() != Some(hold.as_str()),
            _ => node.host.grant.is_none() || self.kube.attached() != Some(n),
        }
    }

    fn view_open(&self, n: NodeId) -> bool {
        matches!(
            self.node(n).phase,
            Some(
                Phase::Serving { .. }
                    | Phase::Fenced {
                        view_open: true,
                        ..
                    }
            )
        )
    }

    /// Whether `n`'s host has a step to take now.
    fn wants(&self, n: NodeId) -> bool {
        let node = self.node(n);
        if !node.alive || !self.home_up || node.host.waiting.is_some() {
            return false;
        }
        if node.host.confirm {
            return true;
        }
        match &node.phase {
            Some(Phase::LayingOut { .. }) => true,
            Some(Phase::Serving { line, pending, .. }) => {
                pending.is_some() || node.tip.as_deref() != Some(self.known(line).root.as_str())
            }
            Some(Phase::Leaving { pending, .. }) => pending.is_some() || node.records == node.built,
            Some(Phase::Fenced { saved, .. }) => !saved && node.records == node.built,
            Some(Phase::Removing) | None => false,
        }
    }

    // --- Kubernetes and the plugin -------------------------------------

    fn publish(&mut self, n: NodeId) {
        if self.kube.may_attach(n) {
            self.kube.attach(n);
        }
        let pod = self
            .kube
            .pod()
            .expect("an attachment runs a pod")
            .to_string();
        let node = self.node_mut(n);
        node.host.grant = Some(pod.clone());
        if matches!(node.phase, None | Some(Phase::Removing)) {
            // A new lay-out: the removed cache is gone.
            node.records = 0;
            node.built = 0;
            node.tip = None;
            node.journal = None;
            node.phase = Some(Phase::LayingOut {
                pod,
                line: None,
                pending: None,
            });
        }
    }

    /// The kubelet's NodeUnpublish, answered by the design page's table.
    fn unpublish(&mut self, n: NodeId) {
        let phase = self.node(n).phase.clone();
        let answer_ok = match phase {
            None | Some(Phase::Removing) => true,
            Some(Phase::LayingOut {
                line: None,
                pending: None,
                ..
            }) => {
                self.remove(n);
                true
            }
            Some(Phase::LayingOut {
                pod,
                line: Some(line),
                pending: None,
            }) => {
                self.set(
                    n,
                    Phase::Leaving {
                        hold: pod,
                        line,
                        pending: None,
                    },
                );
                false
            }
            Some(Phase::Serving {
                hold,
                line,
                pending: None,
            }) => {
                self.set(
                    n,
                    Phase::Leaving {
                        hold,
                        line,
                        pending: None,
                    },
                );
                false
            }
            Some(Phase::Fenced {
                hold,
                view_open: true,
                ..
            }) => {
                self.set(
                    n,
                    Phase::Fenced {
                        hold,
                        view_open: false,
                        saved: false,
                    },
                );
                false
            }
            Some(Phase::Fenced {
                view_open: false,
                saved: true,
                ..
            }) => {
                self.remove(n);
                true
            }
            // A pending write is resolved first; a leaving or an unsaved
            // fence waits (R1).
            Some(_) => false,
        };
        if answer_ok {
            self.ok_unpublish = Some(n);
            self.node_mut(n).host.grant = None;
            self.kube.detached(n);
        }
    }

    // --- The workload ---------------------------------------------------

    fn record(&mut self, n: NodeId) {
        self.records_made += 1;
        let node = self.node_mut(n);
        node.records += 1;
        if let Some(Phase::Fenced { saved, .. }) = &mut node.phase {
            *saved = false;
        }
    }

    fn build(&mut self, n: NodeId) {
        let (from, to) = (self.node(n).built, self.node(n).records);
        let dir = self.node(n).dir.clone();
        for k in from + 1..=to {
            let parents: Vec<String> = self.node(n).tip.iter().cloned().collect();
            let c = self.commit(&dir, &parents, &format!("record {k} on node {}", n.0));
            let node = self.node_mut(n);
            node.tip = Some(c.clone());
            node.journal = Some(c);
        }
        let node = self.node_mut(n);
        node.built = to;
        if let Some(Phase::Fenced { saved, .. }) = &mut node.phase {
            *saved = false;
        }
    }

    // --- A host's lifetime ----------------------------------------------

    /// The host starts again from its record (`--resume`).
    fn restart(&mut self, n: NodeId) {
        self.node_mut(n).host = Host::default();
        match self.node(n).phase.clone() {
            // No take is ever resumed from disk.
            Some(Phase::LayingOut {
                line: None,
                pending: None,
                ..
            }) => self.remove(n),
            Some(Phase::Fenced {
                view_open: false,
                saved: true,
                ..
            }) => self.remove(n),
            Some(Phase::Fenced { hold, saved, .. }) => self.set(
                n,
                Phase::Fenced {
                    hold,
                    view_open: false,
                    saved,
                },
            ),
            Some(
                Phase::LayingOut { pending: None, .. }
                | Phase::Serving { pending: None, .. }
                | Phase::Leaving { pending: None, .. },
            ) => self.node_mut(n).host.confirm = true,
            // A pending is judged at the next attempt.
            _ => {}
        }
    }

    fn set(&mut self, n: NodeId, phase: Phase) {
        self.node_mut(n).phase = Some(phase);
    }

    /// The cache settles: with no kept cache, it is removed.
    fn remove(&mut self, n: NodeId) {
        if let Some(from) = self.node(n).phase.clone() {
            self.removed.push((n, from));
        }
        let node = self.node_mut(n);
        node.phase = Some(Phase::Removing);
        node.host.grant = None;
        node.host.confirm = false;
    }

    // --- The host's home attempts ----------------------------------------

    fn attempt(&mut self, n: NodeId) {
        if self.node(n).host.confirm {
            self.confirm(n);
            return;
        }
        match self.node(n).phase.clone() {
            Some(Phase::LayingOut { pod, line, pending }) => self.laying_out(n, pod, line, pending),
            Some(Phase::Serving {
                hold,
                line,
                pending,
            }) => self.serving(n, hold, line, pending),
            Some(Phase::Leaving {
                hold,
                line,
                pending,
            }) => self.leaving(n, hold, line, pending),
            Some(Phase::Fenced {
                hold, view_open, ..
            }) => self.save_fenced(n, &hold, view_open),
            Some(Phase::Removing) | None => {}
        }
    }

    /// A restart with nothing pending reads `line` before writing again.
    fn confirm(&mut self, n: NodeId) {
        self.node_mut(n).host.confirm = false;
        let seen = self.home_line().expect("the home has a line");
        match self.node(n).phase.clone() {
            Some(
                Phase::LayingOut {
                    pod: hold,
                    line: Some(line),
                    ..
                }
                | Phase::Serving { hold, line, .. }
                | Phase::Leaving { hold, line, .. },
            ) if seen.value != line && seen.hold.as_ref() == Some(&hold) => {
                self.go_on_from(n, seen.value);
            }
            Some(Phase::LayingOut {
                line: Some(line), ..
            }) if seen.value != line => self.remove(n),
            Some(Phase::Serving { hold, line, .. }) if seen.value != line => {
                self.overtaken_serving(n, hold, seen);
            }
            Some(Phase::Leaving { hold, line, .. }) if seen.value != line => {
                self.overtaken_leaving(n, hold, &seen);
            }
            _ => {}
        }
    }

    /// The home went back to `at`, an older value of this cache's hold: what
    /// was pending is dropped, and the next write is minted from `at`.
    fn go_on_from(&mut self, n: NodeId, at: String) {
        self.behind += 1;
        let phase = match self.node(n).phase.clone() {
            // Nothing was served: laid out again from it.
            Some(Phase::LayingOut { pod, .. }) => Phase::LayingOut {
                pod,
                line: Some(at),
                pending: None,
            },
            Some(Phase::Serving { hold, .. }) => Phase::Serving {
                hold,
                line: at,
                pending: None,
            },
            Some(Phase::Leaving { hold, .. }) => Phase::Leaving {
                hold,
                line: at,
                pending: None,
            },
            phase => unreachable!("{phase:?} holds no line"),
        };
        self.set(n, phase);
    }

    fn laying_out(
        &mut self,
        n: NodeId,
        pod: String,
        line: Option<String>,
        pending: Option<String>,
    ) {
        if let Some(p) = pending {
            match self.judge(n, &p) {
                Judged::Landed if line.is_none() => {
                    // The take landed: fetch the history it reaches and lay
                    // the cache out at its tips.
                    self.fetch(n);
                    let laid = self.known(&p);
                    let node = self.node_mut(n);
                    node.tip = Some(laid.root);
                    node.patches = laid.patches;
                    self.set(
                        n,
                        Phase::LayingOut {
                            pod,
                            line: Some(p),
                            pending: None,
                        },
                    );
                }
                Judged::Landed => self.set(
                    n,
                    Phase::Serving {
                        hold: pod,
                        line: p,
                        pending: None,
                    },
                ),
                Judged::NotLanded => self.send(n, &p),
                Judged::Behind(seen) => self.go_on_from(n, seen.value),
                // Nothing was served: the cache holds nothing the home lacks.
                Judged::Overtaken(_) => self.remove(n),
            }
            return;
        }
        let Some(line) = line else {
            let Some(grant) = self.node(n).host.grant.clone() else {
                self.remove(n);
                return;
            };
            let seen = self.home_line().expect("the home has a line");
            self.take(n, grant, &seen);
            return;
        };
        // The take landed: lay out from it, run the patch queue, stage.
        self.fetch(n);
        let landed = self.known(&line);
        let dir = self.node(n).dir.clone();
        let mut tip = landed.root.clone();
        let mut applied = landed.patches;
        while Self::ref_in(&dir, &format!("refs/home/inbox/{}", applied + 1)).is_some() {
            applied += 1;
            tip = self.commit(&dir, &[tip], &format!("patch {applied} applied by {pod}"));
        }
        let node = self.node_mut(n);
        node.tip = Some(tip.clone());
        node.patches = applied;
        let message = encode(Kind::Stage, Some(&pod), Some(&line), None, &tip, applied);
        let value = self.mint(n, &[tip], &message);
        self.set(
            n,
            Phase::LayingOut {
                pod,
                line: Some(line),
                pending: Some(value.clone()),
            },
        );
        self.send(n, &value);
    }

    /// A take of `seen` for `hold`, the grant's pod: `line` fetched, a new
    /// value minted with `seen` its one parent (F11), recorded, sent.
    fn take(&mut self, n: NodeId, hold: String, seen: &Line) {
        self.fetch(n);
        let lawful = self.kube.attached() == Some(n) && self.kube.pod() == Some(hold.as_str());
        let from = if seen.held() { seen.hold.clone() } else { None };
        let message = encode(
            Kind::Take,
            Some(&hold),
            Some(&seen.value),
            from.as_deref(),
            &seen.root,
            seen.patches,
        );
        let value = self.mint(n, std::slice::from_ref(&seen.value), &message);
        self.minted_takes.push((n, hold.clone(), lawful));
        self.set(
            n,
            Phase::LayingOut {
                pod: hold,
                line: None,
                pending: Some(value.clone()),
            },
        );
        self.send(n, &value);
    }

    fn serving(&mut self, n: NodeId, hold: String, line: String, pending: Option<String>) {
        let tip = self.node(n).tip.clone().expect("a serving cache has a tip");
        if pending.is_none() && tip != self.known(&line).root {
            let message = encode(
                Kind::Stage,
                Some(&hold),
                Some(&line),
                None,
                &tip,
                self.node(n).patches,
            );
            let value = self.mint(n, &[tip], &message);
            self.set(
                n,
                Phase::Serving {
                    hold,
                    line,
                    pending: Some(value.clone()),
                },
            );
            self.send(n, &value);
            return;
        }
        let Some(p) = pending else { return };
        match self.judge(n, &p) {
            Judged::Landed => self.set(
                n,
                Phase::Serving {
                    hold,
                    line: p,
                    pending: None,
                },
            ),
            Judged::NotLanded => self.send(n, &p),
            Judged::Behind(seen) => self.go_on_from(n, seen.value),
            Judged::Overtaken(seen) => self.overtaken_serving(n, hold, seen),
        }
    }

    /// Another hold took the line while the view was open: fenced.
    fn overtaken_serving(&mut self, n: NodeId, hold: String, seen: Line) {
        let _ = seen;
        self.set(
            n,
            Phase::Fenced {
                hold,
                view_open: true,
                saved: false,
            },
        );
    }

    fn leaving(&mut self, n: NodeId, hold: String, line: String, pending: Option<String>) {
        if let Some(p) = pending {
            match self.judge(n, &p) {
                // The release landed, its tips the cache's.
                Judged::Landed => self.remove(n),
                Judged::NotLanded => self.send(n, &p),
                Judged::Behind(seen) => self.go_on_from(n, seen.value),
                Judged::Overtaken(seen) => self.overtaken_leaving(n, hold, &seen),
            }
            return;
        }
        let node = self.node(n);
        if node.records != node.built {
            return;
        }
        let tip = node.tip.clone().expect("a laid-out cache has a tip");
        let message = encode(
            Kind::Release,
            Some(&hold),
            Some(&line),
            None,
            &tip,
            self.node(n).patches,
        );
        let value = self.mint(n, &[tip], &message);
        self.set(
            n,
            Phase::Leaving {
                hold,
                line,
                pending: Some(value.clone()),
            },
        );
        self.send(n, &value);
    }

    /// Overtaken while leaving: settles only built and reached by the line.
    fn overtaken_leaving(&mut self, n: NodeId, hold: String, seen: &Line) {
        let built = self.node(n).records == self.node(n).built;
        let reached = self.reaches(n, seen);
        if built && reached {
            self.remove(n);
        } else {
            self.set(
                n,
                Phase::Fenced {
                    hold,
                    view_open: false,
                    saved: false,
                },
            );
        }
    }

    /// Whether `seen`'s tips reach `n`'s cache tip.
    fn reaches(&self, n: NodeId, seen: &Line) -> bool {
        let Some(tip) = self.node(n).tip.clone() else {
            return true;
        };
        self.fetch(n);
        let dir = &self.node(n).dir;
        try_git(
            dir,
            &["merge-base", "--is-ancestor", &tip, &seen.root],
            None,
        )
        .code
            == 0
    }

    /// Whether the home's `line`, fetched into `n`'s cache, reaches `tip`.
    fn line_reaches(&self, n: NodeId, tip: &str) -> bool {
        let Some(seen) = self.home_line() else {
            return false;
        };
        self.fetch(n);
        let dir = &self.node(n).dir;
        try_git(
            dir,
            &["merge-base", "--is-ancestor", tip, &seen.value],
            None,
        )
        .code
            == 0
    }

    /// Saves under `fenced/<hold>/` what the home lacks: the cache's tip,
    /// unless the home's `line` reaches it.
    fn save_fenced(&mut self, n: NodeId, hold: &str, view_open: bool) {
        if let Some(tip) = self.node(n).tip.clone()
            && !self.line_reaches(n, &tip)
        {
            let args = vec![
                "push".to_string(),
                "-q".to_string(),
                path(&self.home),
                format!("{tip}:refs/v/fenced/{hold}/root"),
            ];
            if git_run(&self.node(n).dir, &args, None).code != 0 {
                return;
            }
        }
        self.set(
            n,
            Phase::Fenced {
                hold: hold.to_string(),
                view_open,
                saved: true,
            },
        );
        if !view_open {
            self.remove(n);
        }
    }

    /// The pending `p` judged: a reply that says landed, else `line` read.
    fn judge(&mut self, n: NodeId, p: &str) -> Judged {
        if self.node_mut(n).host.reply.take() == Some(true) {
            return Judged::Landed;
        }
        let seen = self.home_line().expect("the home has a line");
        if seen.value == p {
            Judged::Landed
        } else if seen.value.as_str() == self.known(p).previous.as_deref().unwrap_or_default() {
            Judged::NotLanded
        } else if seen.hold == self.known(p).hold {
            Judged::Behind(seen)
        } else {
            Judged::Overtaken(seen)
        }
    }

    /// A line commit written into `n`'s cache, durable before it is
    /// recorded as the pending.
    fn mint(&mut self, n: NodeId, parents: &[String], message: &str) -> String {
        let dir = self.node(n).dir.clone();
        let value = self.commit_message(&dir, parents, message);
        self.line_in(&dir, &value);
        value
    }

    /// The pending `value` sent: its refs derived from a fresh listing.
    fn send(&mut self, n: NodeId, value: &str) {
        let line = self.known(value);
        let mut args = self.push_args(n, &line);
        let id = self.next_flight;
        self.next_flight += 1;
        // Each ref whose value the push leaves alone is not in its request.
        let mut was = BTreeMap::new();
        args.retain(|arg| {
            let Some((new, name)) = arg.split_once(":refs/").filter(|_| !arg.starts_with('-'))
            else {
                return true;
            };
            let name = format!("refs/{name}");
            let at = Self::ref_in(&self.home, &name);
            let moves = at.as_deref() != Some(new);
            if moves {
                was.insert(name, at);
            }
            moves
        });
        self.flights.push(Flight {
            id,
            was,
            node: n,
            value: value.to_string(),
            previous: line.previous.clone(),
            args,
        });
        self.node_mut(n).host.waiting = Some(id);
    }

    /// One atomic push: `line` leased at its previous value (Rule L), with
    /// the tip the write changes.
    fn push_args(&self, n: NodeId, line: &Line) -> Vec<String> {
        let previous = line
            .previous
            .clone()
            .expect("a write names its previous value");
        let mut args = vec![
            "push".to_string(),
            "-q".to_string(),
            "--atomic".to_string(),
            path(&self.home),
            format!("--force-with-lease={LINE}:{previous}"),
        ];
        args.push(format!("{}:{LINE}", line.value));
        let was = self.known(&previous);
        match line.kind {
            Kind::Take => {
                if let (true, Kind::Stage, Some(from)) = (was.held(), was.kind, &line.from) {
                    let fenced = format!("refs/v/fenced/{from}/line");
                    args.push(format!("--force-with-lease={fenced}:"));
                    args.push(format!("{previous}:{fenced}"));
                }
            }
            Kind::Stage | Kind::Release => {
                let found = Self::ref_in(&self.home, ROOT);
                let forward = found
                    .as_deref()
                    .is_some_and(|found| found != line.root && self.descends(n, &line.root, found));
                if found.as_deref() == Some(was.root.as_str()) || forward {
                    // The line's value of the tip, or, on a home that went
                    // back, any older one of this writer's.
                    args.push(format!("{}:{ROOT}", line.root));
                } else if line.root != was.root {
                    // A divergence: the ref keeps its value, the writer's
                    // goes beside it, create or forward (F12). A save there
                    // that this one does not follow (a write the home lost
                    // the line of) keeps its value too.
                    let mut found = found.unwrap_or_else(|| "none".to_string());
                    let saved = loop {
                        let saved = format!("refs/v/diverged/root/{found}");
                        match Self::ref_in(&self.home, &saved) {
                            Some(held) if !self.descends(n, &line.root, &held) => found = held,
                            _ => break saved,
                        }
                    };
                    args.push(format!("{}:{saved}", line.root));
                }
            }
            Kind::Create => unreachable!("hosts never create"),
        }
        args
    }

    /// Whether `tip` descends from `of`, in what `n`'s cache holds.
    fn descends(&self, n: NodeId, tip: &str, of: &str) -> bool {
        try_git(
            &self.node(n).dir,
            &["merge-base", "--is-ancestor", of, tip],
            None,
        )
        .code
            == 0
    }

    /// The oldest flight of `n` reaches the home.
    fn apply(&mut self, n: NodeId) {
        let at = self
            .flights
            .iter()
            .position(|f| f.node == n)
            .expect("a flight to apply");
        let flight = self.flights.remove(at);
        let before = self.goes_back.then(|| self.home_values());
        // A push names each ref's value as its sender listed it, and lands
        // whole or not at all: a copy that comes late lands only on a home
        // that holds those values.
        let landed = flight
            .was
            .iter()
            .all(|(name, was)| Self::ref_in(&self.home, name) == *was)
            && git_run(&self.node(n).dir, &flight.args, None).code == 0;
        if let Some(before) = before {
            let write = moved(&before, &self.home_values());
            // A second copy of a write already applied changes nothing.
            if write.contains_key(LINE) {
                self.before.push(write);
            }
        }
        let node = self.node_mut(n);
        if node.alive && node.host.waiting == Some(flight.id) {
            node.host.waiting = None;
            node.host.reply = Some(landed);
        }
    }

    // --- Followers ---------------------------------------------------------

    /// The point `n` feeds its followers: its last landed line's root.
    fn follower_point(&self, n: NodeId) -> Option<String> {
        match &self.node(n).phase {
            Some(Phase::Serving { line, .. } | Phase::Leaving { line, .. }) => {
                Some(self.known(line).root)
            }
            _ => None,
        }
    }

    fn follower_due(&self, n: NodeId, m: u8) -> bool {
        let node = self.node(n);
        if !node.alive || node.host.confirm {
            return false;
        }
        let Some(point) = self.follower_point(n) else {
            return false;
        };
        Self::ref_in(&self.mirrors[m as usize], ROOT).as_deref() != Some(point.as_str())
    }

    fn mirror_attempt(&mut self, n: NodeId, m: u8) {
        let point = self.follower_point(n).expect("a landed point");
        let args = vec![
            "push".to_string(),
            "-q".to_string(),
            path(&self.mirrors[m as usize]),
            format!("{point}:{ROOT}"),
        ];
        // A refusal alarms and never holds a stop.
        let _ = git_run(&self.node(n).dir, &args, None);
    }

    // --- The operator and the producer -------------------------------------

    fn operator_write(&mut self) {
        self.operator_writes += 1;
        // A write past the line is no writer's to put back.
        self.before.clear();
        let home = self.home.clone();
        let parents: Vec<String> = Self::ref_in(&home, ROOT).into_iter().collect();
        let c = self.commit(&home, &parents, "an operator's commit");
        ok(&home, &["update-ref", ROOT, &c]);
    }

    fn producer_push(&mut self) {
        self.patches += 1;
        let k = self.patches;
        let producer = self.producer.clone();
        let c = self.commit(&producer, &[], &format!("patch {k}"));
        let args = vec![
            "push".to_string(),
            "-q".to_string(),
            path(&self.home),
            format!("--force-with-lease={INBOX}{k}:"),
            format!("{c}:{INBOX}{k}"),
        ];
        let o = git_run(&producer, &args, None);
        assert!(o.code == 0, "the producer's push: {}", o.stderr);
    }
}

/// The random runs' regression seeds. Measured at seeds 1..=200 on
/// 2026-12-09, once a fenced save saved only what the home lacks (every
/// seed drew the same steps as before it): 194 seeds reach a leaving cache,
/// and only 3, 9, 22, 27 and 25 more reach a fenced one, so 22 joins for
/// the floor's third.
pub const REGRESSION: &[u64] = &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 13, 17, 22];
/// Steps of one random run before its fair finish.
pub const STEPS: usize = 80;

/// The random runs' generator, so every failure replays from its seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

/// How often a run picks `a` among the enabled actions: the hosts' own steps
/// most, so runs reach serving, moving and fenced caches; faults least.
fn weight(a: &Action) -> u64 {
    match a {
        Action::Attempt(_) | Action::Apply(_) => 8,
        Action::Build(_) | Action::Record(_) | Action::Publish(_) => 4,
        Action::ForcedDetach(_) | Action::HomeUp => 4,
        Action::Die(_) => 3,
        Action::MirrorAttempt(..) | Action::Unpublish(_) => 2,
        Action::Lose(_)
        | Action::Return(_)
        | Action::Crash(_)
        | Action::PowerCut(_)
        | Action::PluginRestart(_)
        | Action::OperatorWrite
        | Action::ProducerPush
        | Action::HomeDown => 1,
        Action::HomeBack => 6,
    }
}

/// One seed's random run on a world of three nodes: random steps, then the
/// fair finish ([`HomeWorld::finish`]), each step handed to `record` with
/// the world after it (the conformance replay makes the same steps on the
/// real service).
///
/// # Errors
///
/// [`check::Violation`]: the first invariant a step broke, its detail
/// naming the seed, the step and the trace.
///
/// # Panics
///
/// The world's repositories could not be made.
pub fn run(seed: u64, record: &mut dyn FnMut(&Action, &HomeWorld)) -> Result<(), check::Violation> {
    let w = HomeWorld::new(3).expect("the world's repositories");
    run_in(w, seed, record)
}

/// [`run`], its home one that goes back ([`HomeWorld::going_back`]).
///
/// # Errors
///
/// As [`run`].
///
/// # Panics
///
/// As [`run`].
pub fn run_back(
    seed: u64,
    record: &mut dyn FnMut(&Action, &HomeWorld),
) -> Result<(), check::Violation> {
    let w = HomeWorld::new(3).expect("the world's repositories");
    run_in(w.going_back(), seed, record)
}

fn run_in(
    mut w: HomeWorld,
    seed: u64,
    record: &mut dyn FnMut(&Action, &HomeWorld),
) -> Result<(), check::Violation> {
    let mut rng = Rng(seed);
    let mut trace = Vec::new();
    let traced = |v: check::Violation, k: usize, trace: &[String]| check::Violation {
        invariant: v.invariant,
        detail: format!(
            "seed {seed}, step {k}: {}\n  trace: {}",
            v.detail,
            trace.join(", ")
        ),
    };
    for k in 0..STEPS {
        let enabled = w.enabled();
        let total: u64 = enabled.iter().map(weight).sum();
        let mut at = rng.next() % total;
        let a = enabled
            .iter()
            .find(|a| {
                let w = weight(a);
                if at < w {
                    return true;
                }
                at -= w;
                false
            })
            .expect("a pick below the total weight")
            .clone();
        trace.push(format!("{a:?}"));
        w.step(&a).map_err(|v| traced(v, k, &trace))?;
        record(&a, &w);
    }
    w.finish_recorded(record)
        .map_err(|v| traced(v, STEPS, &trace))
}

impl Drop for HomeWorld {
    fn drop(&mut self) {
        if std::env::var_os("AGENTFS_MODEL_KEEP").is_none() {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}
