//! The host of a remote-backed volume's cache (`HomeHost`), driven by a test
//! loop that does the host's work (`HostWork`) as the binary's loop does,
//! against a `file://` `TestHome` on real git: a Publish lays the cache out
//! and serves it, an Unpublish releases the line and removes the cache, and
//! the home's line, read with `git`, is the judge of what landed
//! (docs/target-architecture/future/remote-backed-rework.md, "Rule L").

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use agentfs_contracts::TreeId;
use agentfs_contracts::caps::{LaunchCap, LaunchScope, Minter, PublishCap};
use agentfs_contracts::clients::{Access, ClientId, FileOwner};
use agentfs_contracts::meta::{Attrs, Perm};
use agentfs_contracts::name::{ClientLabel, ForkKey, Label, LauncherId, RemoteName, VolumeName};
use agentfs_contracts::phase::{Answer, Blocked, Phase};
use agentfs_contracts::pod::PodContext;
use agentfs_contracts::replication::line::{LineCommit, LineKind, LineState, decode};
use agentfs_contracts::replication::{CarriedRef, CommitId, Prefix, RetrySchedule};
use agentfs_contracts::trees::{ForkSettings, Landing};
use agentfs_contracts::volume::{StartPoint, VolumeId, VolumeIdentity, VolumeSpec};
use agentfs_engine::built_refs::BuiltRefs;
use agentfs_engine::cache::CacheDir;
use agentfs_engine::operator_settings::{self, OperatorSettings};
use agentfs_replication::HomeLease;
use agentfs_service::{
    Domains, HomeEvent, HomeHost, HomeTurn, HomeVolume, HostWork, Launcher, Unstaged, home_spec,
    init,
};
use agentfs_test_home::{TestHome, git};
use agentfs_transport::program::GitProgram;
use agentfs_transport::stop::PushStop;

/// How long one wait for the host may take before the test fails.
const WAIT: Duration = Duration::from_secs(30);

const QUICK: RetrySchedule = RetrySchedule {
    base: Duration::from_millis(50),
    cap: Duration::from_millis(200),
};

const FILE: Attrs = Attrs {
    perm: Perm::from_mode(0o644),
    owner: FileOwner {
        uid: 1000,
        gid: 1000,
    },
};

/// A test is its own composition root: the launcher and the publish
/// capability minted from one minter.
#[expect(
    clippy::disallowed_methods,
    reason = "a test is its own composition root"
)]
fn launcher_and_publish() -> (Launcher, PublishCap) {
    let minter = Minter::new();
    let cap = LaunchCap::mint(
        &minter,
        LauncherId::parse("host").unwrap(),
        LaunchScope::Root,
    );
    let publish = PublishCap::mint(&minter);
    (
        Launcher::new(minter, cap, PodContext::default()).with_retry(QUICK),
        publish,
    )
}

fn label(text: &str) -> Label {
    Label::parse(text).unwrap()
}

fn home_name() -> RemoteName {
    RemoteName::parse("home").unwrap()
}

fn identity(id: VolumeId) -> VolumeIdentity {
    VolumeIdentity {
        name: VolumeName::parse("vol").unwrap(),
        id,
    }
}

fn prefix() -> Prefix {
    Prefix::of(&VolumeName::parse("vol").unwrap())
}

/// A volume made on a `TestHome`, and the settings each node's host reads.
struct Made {
    dir: tempfile::TempDir,
    home: TestHome,
    id: VolumeId,
    include: PathBuf,
    settings: OperatorSettings,
}

/// `vol` made on a new home by Rule L's create, its settings' remotes the
/// home and `extra`.
fn made(extra: &str) -> Made {
    let dir = tempfile::tempdir().unwrap();
    let home = TestHome::new().unwrap();
    let include = dir.path().join("home.conf");
    std::fs::write(
        &include,
        format!("[remote \"home\"]\n\turl = {}\n{extra}", home.url()),
    )
    .unwrap();
    let state = dir.path().join("made");
    let spec = VolumeSpec {
        id: None,
        name: VolumeName::parse("vol").unwrap(),
        start: StartPoint::Empty,
        root_owner: None,
    };
    let (launcher, _) = launcher_and_publish();
    let ensured = init(&state, spec, &launcher, std::slice::from_ref(&include)).unwrap();
    let settings = OperatorSettings::read(&state).unwrap();
    let spec = home_spec(&settings, &home_name()).unwrap();
    {
        let (launcher, _) = launcher_and_publish();
        let domains = Domains::open(&state, launcher).unwrap();
        let tips = BuiltRefs::new(domains.sessions().recording())
            .built_all()
            .unwrap();
        let program = GitProgram::bind(
            &spec,
            &dir.path().join("made-kept.git"),
            &state.join("history.git"),
            Arc::new(PushStop::default()),
        )
        .unwrap();
        let mut lease = HomeLease::new(program, identity(ensured.id), label("creator"));
        lease.create(&tips).unwrap();
    }
    std::fs::remove_dir_all(&state).unwrap();
    let settings_at = dir.path().join("settings");
    std::fs::create_dir_all(&settings_at).unwrap();
    operator_settings::write_includes(&settings_at, std::slice::from_ref(&include)).unwrap();
    let settings = OperatorSettings::read(&settings_at).unwrap();
    Made {
        dir,
        home,
        id: ensured.id,
        include,
        settings,
    }
}

impl Made {
    /// The home's `line`: its commit and what it says.
    fn line(&self) -> (String, LineCommit) {
        let refs = self.home.refs().unwrap();
        let at = refs
            .get(prefix().line().as_str())
            .expect("the home holds a line")
            .clone();
        (at.clone(), line_at(self.home.path(), &at))
    }

    /// Every value `line` took, oldest first, from the home's reflog.
    fn line_values(&self) -> Vec<LineCommit> {
        let out = git(
            self.home.path(),
            &[
                "reflog",
                "show",
                "--format=%H",
                prefix().line().as_str(),
                "--",
            ],
        )
        .unwrap();
        out.lines()
            .rev()
            .map(|at| line_at(self.home.path(), at))
            .collect()
    }

    fn refs(&self) -> BTreeMap<String, String> {
        self.home.refs().unwrap()
    }
}

/// The line commit `at` in `repo`.
fn line_at(repo: &Path, at: &str) -> LineCommit {
    let text = git(repo, &["cat-file", "commit", at]).unwrap();
    let message = text.split_once("\n\n").map_or("", |(_, m)| m);
    decode(message).unwrap()
}

/// One node: its cache root, its host, and the test loop that does the
/// host's work.
struct Node {
    root: tempfile::TempDir,
    uid: Label,
    host: Option<HomeHost>,
    events: mpsc::Receiver<HomeEvent>,
    ended: bool,
    /// The client a write bound, closed at `CloseViews`.
    client: Option<(agentfs_contracts::clients::SessionId, ClientId)>,
    /// `CloseViews` is left to the test.
    hold_close: bool,
    closes: usize,
}

impl Node {
    /// A host of `made`'s cache on a new node, for the pod `uid`.
    fn new(made: &Made, uid: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let (_, events) = mpsc::channel();
        let mut node = Self {
            root,
            uid: label(uid),
            host: None,
            events,
            ended: false,
            client: None,
            hold_close: false,
            closes: 0,
        };
        node.open(made);
        node
    }

    fn cache(&self, made: &Made) -> CacheDir {
        CacheDir::at(self.root.path(), made.id, label("node"))
    }

    /// The host opened on this node's cache: the record, if any, resumed.
    fn open(&mut self, made: &Made) {
        let cache = self.cache(made);
        let lock = cache.lock().unwrap();
        let (launcher, publish) = launcher_and_publish();
        let (sent, events) = mpsc::channel();
        self.events = events;
        let notify: agentfs_service::HomeNotify = Arc::new(move |event| {
            let _ = sent.send(event);
        });
        let volume = HomeVolume {
            identity: identity(made.id),
            home: home_name(),
            includes: vec![made.include.clone()],
            exclude: None,
            attributes: None,
            push_grace: Duration::from_secs(5),
        };
        let (host, turn) = HomeHost::open(
            cache,
            lock,
            volume,
            made.settings.clone(),
            launcher,
            publish,
            notify,
        )
        .unwrap();
        self.host = Some(host);
        self.ended = false;
        self.client = None;
        self.handle(turn);
    }

    fn host(&mut self) -> &mut HomeHost {
        self.host.as_mut().expect("a host")
    }

    fn phase(&self) -> Option<Phase> {
        self.host
            .as_ref()
            .and_then(|host| host.record())
            .map(|record| record.phase.clone())
    }

    /// The turn's work done as the binary's loop does it, each result fed
    /// back; `CloseViews` left to the test while `hold_close`.
    fn handle(&mut self, turn: HomeTurn) {
        let mut work: VecDeque<HostWork> = turn.work.into();
        self.ended |= turn.ended;
        while let Some(next) = work.pop_front() {
            let event = match next {
                HostWork::RunPatches => HomeEvent::PatchesRun,
                HostWork::OpenViews => HomeEvent::ViewOpened,
                HostWork::CloseViews => {
                    self.closes += 1;
                    if self.hold_close {
                        continue;
                    }
                    self.close_views();
                    HomeEvent::ViewClosed
                }
            };
            let turn = self.host().on(event).unwrap();
            self.ended |= turn.ended;
            work.extend(turn.work);
        }
    }

    /// Every view closed and Volume released, as `CloseViews` asks.
    fn close_views(&mut self) {
        let clients: Vec<ClientId> = self.client.take().map(|(_, c)| c).into_iter().collect();
        let domains = self.host().domains().expect("staged domains");
        assert_eq!(domains.unstage(&clients), Unstaged::Draining);
        assert!(domains.released());
    }

    /// `CloseViews` done after the test held it.
    fn closed(&mut self) {
        self.close_views();
        let turn = self.host().on(HomeEvent::ViewClosed).unwrap();
        self.handle(turn);
    }

    fn publish(&mut self) -> Answer {
        let pod = PodContext {
            pod_uid: Some(self.uid.clone()),
            ..PodContext::default()
        };
        let turn = self.host().publish(pod).unwrap();
        let answer = turn.answer.clone().expect("an answer").answer;
        self.handle(turn);
        answer
    }

    /// The Unpublish's answer and the work it asked for.
    fn unpublish(&mut self) -> (Answer, Vec<HostWork>) {
        let turn = self.host().unpublish().unwrap();
        let answer = turn.answer.clone().expect("an answer").answer;
        let work = turn.work.clone();
        self.handle(turn);
        (answer, work)
    }

    /// The host's wakes handed to it until `done` holds.
    fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + WAIT;
        while !done(self) {
            let left = deadline.saturating_duration_since(Instant::now());
            let event = self
                .events
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("waiting for {what}: the phase is {:?}", self.phase()));
            let turn = self.host().on(event).unwrap();
            self.handle(turn);
        }
    }

    fn serving(&self) -> bool {
        matches!(self.phase(), Some(Phase::Serving { pending: None, .. }))
    }

    /// Published and served.
    fn serve(&mut self) {
        assert_eq!(self.publish(), Answer::Unavailable(None));
        self.until("serving", Self::serving);
        assert_eq!(self.publish(), Answer::Ok);
    }

    /// `name` written whole in the root through a bound client.
    fn write(&mut self, name: &str, bytes: &[u8]) {
        let domains = self.host.as_mut().unwrap().domains().unwrap();
        let (session, _) = *self.client.get_or_insert_with(|| {
            let binding = domains
                .bind(
                    TreeId::Root,
                    ClientLabel::parse("docs").unwrap(),
                    Access::ReadWrite,
                    PodContext::default(),
                )
                .unwrap();
            (binding.session, binding.client)
        });
        let session = domains.sessions().session(session).unwrap();
        let handle = {
            let mut guard = session.lock().unwrap();
            let handle = guard.write_open(name, Some(FILE)).unwrap();
            guard.write(handle, 0, bytes, false).unwrap();
            handle
        };
        session.close(handle).unwrap();
    }

    /// The cache's root head, every record built.
    fn root_head(&mut self) -> CommitId {
        let domains = self.host().domains().unwrap();
        BuiltRefs::new(domains.sessions().recording())
            .built_all()
            .unwrap()
            .root
    }

    fn cache_dir(&self, made: &Made) -> PathBuf {
        self.cache(made).dir()
    }
}

fn hex(commit: CommitId) -> String {
    commit.to_string()
}

/// The tracer: Publish answers `Unavailable` while the cache is laid out,
/// then `Ok`; the record says `Serving` and the home's line is a stage held
/// by the pod carrying the cache's tips; Unpublish answers
/// `Aborted(Building)` and asks for the views' close; once closed the
/// release lands, the cache is removed (its lock file kept) and the line is
/// released with every tip.
#[test]
fn one_volume_from_publish_to_removal() {
    let made = made("");
    let mut node = Node::new(&made, "pod-a");
    assert_eq!(node.publish(), Answer::Unavailable(None));
    node.until("serving", Node::serving);
    assert_eq!(node.publish(), Answer::Ok);
    let record = CacheDir::read_phase(node.root.path(), made.id)
        .unwrap()
        .unwrap();
    assert!(matches!(record.phase, Phase::Serving { .. }), "{record:?}");
    let head = node.root_head();
    let (_, line) = made.line();
    assert_eq!(line.kind(), LineKind::Stage);
    assert_eq!(line.hold(), Some(&label("pod-a")));
    assert_eq!(line.tips().root, head);
    assert_eq!(
        made.refs().get(prefix().carried(CarriedRef::Root).as_str()),
        Some(&hex(head))
    );

    node.write("a.txt", b"one\n");
    node.hold_close = true;
    let (answer, work) = node.unpublish();
    assert_eq!(answer, Answer::Aborted(Some(Blocked::Building)));
    assert_eq!(work, vec![HostWork::CloseViews]);
    let head = node.root_head();
    node.closed();
    node.until("removed", |node| node.ended);
    assert!(!node.cache_dir(&made).exists());
    assert!(
        node.root
            .path()
            .join("locks")
            .join(made.id.0.hyphenated().to_string())
            .exists()
    );
    let (_, line) = made.line();
    assert_eq!(line.kind(), LineKind::Release);
    assert_eq!(line.state(), LineState::Released);
    assert_eq!(line.tips().root, head);
    assert_eq!(
        made.refs().get(prefix().carried(CarriedRef::Root).as_str()),
        Some(&hex(head))
    );
}

/// A serves, and serves `fenced` (the stale writer A paused in the home's
/// `pre-receive` while B takes the line, A judged overtaken and its tail
/// saved under `fenced/<A>/`).
fn fenced_writer(made: &Made) -> (Node, Node) {
    let mut a = Node::new(made, "pod-a");
    a.serve();
    let pause = made.home.pause_in_pre_receive().unwrap();
    a.write("a.txt", b"stale\n");
    a.until("a stage pending", |n| {
        matches!(
            n.phase(),
            Some(Phase::Serving {
                pending: Some(_),
                ..
            })
        )
    });
    pause.arrived().unwrap();
    let mut b = Node::new(made, "pod-b");
    b.serve();
    let (b_line, _) = made.line();
    let a_head = a.root_head();
    pause.release().unwrap();
    a.until("a fenced and saved", |n| {
        matches!(
            n.phase(),
            Some(Phase::Fenced {
                view_open: true,
                saved: true,
                ..
            })
        )
    });
    let (line, commit) = made.line();
    assert_eq!(line, b_line, "B's line is untouched");
    assert_eq!(commit.hold(), Some(&label("pod-b")));
    assert_eq!(
        made.refs()
            .get(prefix().fenced(&label("pod-a"), CarriedRef::Root).as_str()),
        Some(&hex(a_head)),
        "A's tail is saved under fenced/"
    );
    (a, b)
}

#[test]
fn stale_writer_refused_under_a_paused_push() {
    let made = made("");
    let (_a, _b) = fenced_writer(&made);
}

/// A stage whose reply is lost after the home applied it is judged landed by
/// reading the line: one line value per write.
#[test]
fn lost_reply_sent_again() {
    let made = made("");
    let mut node = Node::new(&made, "pod-a");
    node.serve();
    // A first write binds the client, so the next is one save.
    node.write("a.txt", b"one\n");
    let head = node.root_head();
    node.until("the first write staged", |n| {
        n.serving() && made.line().1.tips().root == head
    });
    let before = made.line_values().len();
    made.home.kill_client_keep_server().unwrap();
    node.write("a.txt", b"two\n");
    node.until("the stage sent", |n| {
        matches!(
            n.phase(),
            Some(Phase::Serving {
                pending: Some(_),
                ..
            })
        )
    });
    // Built before the host hears the lost reply: a new stage in place of
    // the judgement would carry it and never land.
    node.write("a.txt", b"three\n");
    let head = node.root_head();
    node.until("the stage judged landed", |n| {
        n.serving() && made.line().1.tips().root == head
    });
    // The lost write was judged, never prepared again: each line value
    // since carries a later built point than the one before it.
    let values = made.line_values();
    let since = &values[before - 1..];
    assert!(since.len() >= 2, "{since:?}");
    for pair in since.windows(2) {
        assert_eq!(pair[1].kind(), LineKind::Stage);
        assert!(
            pair[1].tips().at > pair[0].tips().at,
            "one line value per write: {pair:?}"
        );
    }
}

/// A host abandoned with a stage pending: the next host's `open` judges it
/// and serves, and the home holds one take.
#[test]
fn a_restart_resumes_its_pending() {
    let made = made("");
    let mut node = Node::new(&made, "pod-a");
    assert_eq!(node.publish(), Answer::Unavailable(None));
    node.hold_close = true;
    // Until the take landed; the lay-out's stage is the next push.
    node.until("the take landed", |n| {
        matches!(
            n.phase(),
            Some(Phase::LayingOut {
                line: Some(_),
                pending: None,
                ..
            })
        )
    });
    let pause = made.home.pause_in_pre_receive().unwrap();
    node.until("the stage pending", |n| {
        matches!(
            n.phase(),
            Some(Phase::LayingOut {
                line: Some(_),
                pending: Some(_),
                ..
            })
        )
    });
    pause.arrived().unwrap();
    // The host stops as a killed one does: nothing stepped, the record left
    // with its pending. (`HomeHost::abandon` forgets the domains, whose
    // state area only the process's exit frees: a test in one process
    // drops the host instead.)
    drop(node.host.take());
    pause.release().unwrap();
    node.open(&made);
    node.until("serving", Node::serving);
    assert_eq!(node.publish(), Answer::Ok);
    let values = made.line_values();
    let takes = values.iter().filter(|v| v.kind() == LineKind::Take).count();
    assert_eq!(takes, 1, "{values:?}");
    assert_eq!(made.line().1.kind(), LineKind::Stage);
}

/// A fenced cache with its view open answers `Aborted` until its view
/// closed and its tail is saved; then it is removed.
#[test]
fn fenced_unpublish_waits_for_save() {
    let made = made("");
    let (mut a, _b) = fenced_writer(&made);
    a.hold_close = true;
    let (answer, work) = a.unpublish();
    assert_eq!(answer, Answer::Aborted(None));
    assert_eq!(work, vec![HostWork::CloseViews]);
    assert!(a.cache_dir(&made).exists());
    let (answer, _) = a.unpublish();
    assert_eq!(answer, Answer::Aborted(None));
    let head = a.root_head();
    a.closed();
    a.until("removed", |n| n.ended);
    assert!(!a.cache_dir(&made).exists());
    assert_eq!(
        made.refs()
            .get(prefix().fenced(&label("pod-a"), CarriedRef::Root).as_str()),
        Some(&hex(head))
    );
}

/// A Publish while leaving answers `Unavailable` and changes nothing: the
/// home is not read and no lay-out begins.
#[test]
fn publish_while_leaving_waits() {
    let made = made("");
    let mut node = Node::new(&made, "pod-a");
    node.serve();
    node.hold_close = true;
    let (answer, _) = node.unpublish();
    assert_eq!(answer, Answer::Aborted(Some(Blocked::Building)));
    let leaving = node.phase();
    let (line, _) = made.line();
    let answer = node.publish();
    assert!(matches!(answer, Answer::Unavailable(_)), "{answer:?}");
    assert_eq!(node.phase(), leaving);
    assert_eq!(made.line().0, line);
    node.closed();
    node.until("removed", |n| n.ended);
}

/// A second remote gets nothing before the lay-out's stage lands on the
/// home, the landed point after, and nothing once the cache is fenced.
#[test]
fn followers_see_only_landed() {
    let mirror = TestHome::new().unwrap();
    let made = made(&format!(
        "[remote \"mirror\"]\n\turl = {}\n",
        mirror.path().display()
    ));
    let root = prefix().carried(CarriedRef::Root);
    let mut a = Node::new(&made, "pod-a");
    assert_eq!(a.publish(), Answer::Unavailable(None));
    a.until("the take landed", |n| {
        matches!(
            n.phase(),
            Some(Phase::LayingOut {
                line: Some(_),
                pending: None,
                ..
            })
        )
    });
    let pause = made.home.pause_in_pre_receive().unwrap();
    a.until("the stage pending", |n| {
        matches!(
            n.phase(),
            Some(Phase::LayingOut {
                pending: Some(_),
                ..
            })
        )
    });
    pause.arrived().unwrap();
    let _ = a
        .host()
        .domains()
        .unwrap()
        .settle_mirrors(Duration::from_secs(1));
    assert!(
        mirror.refs().unwrap().is_empty(),
        "nothing before the stage lands"
    );
    pause.release().unwrap();
    a.until("serving", Node::serving);
    let landed = made.line().1.tips().root;
    // The mirror is offered the landed point; records built after it wait
    // for the next stage, so its offers are waited for, not every record.
    let deadline = Instant::now() + WAIT;
    while mirror.refs().unwrap().get(root.as_str()) != Some(&hex(landed)) {
        assert!(Instant::now() < deadline, "the landed point after");
        let _ = a
            .host()
            .domains()
            .unwrap()
            .settle_mirrors(Duration::from_millis(100));
    }

    let mut b = Node::new(&made, "pod-b");
    b.serve();
    a.write("a.txt", b"fenced\n");
    a.until("fenced", |n| {
        matches!(n.phase(), Some(Phase::Fenced { saved: true, .. }))
    });
    let fenced_head = a.root_head();
    let _ = a
        .host()
        .domains()
        .unwrap()
        .settle_mirrors(Duration::from_secs(1));
    let on_mirror = mirror.refs().unwrap().get(root.as_str()).cloned();
    assert_ne!(on_mirror, Some(hex(fenced_head)), "nothing once fenced");
}

/// A fork not dropped holds the release: after the views closed the line is
/// still the stage; the fork's end releases it.
#[test]
fn a_live_fork_holds_the_release() {
    let made = made("");
    let mut node = Node::new(&made, "pod-a");
    node.serve();
    let key = ForkKey::parse("pvc-1").unwrap();
    node.host()
        .domains()
        .unwrap()
        .fork(
            TreeId::Root,
            Some(key.clone()),
            ForkSettings {
                landing: Landing::Automatic,
            },
        )
        .unwrap();
    let (answer, _) = node.unpublish();
    assert_eq!(answer, Answer::Aborted(Some(Blocked::Building)));
    node.until("forks live", |n| {
        matches!(
            n.phase(),
            Some(Phase::Leaving {
                blocked: Some(Blocked::ForksLive),
                pending: None,
                ..
            })
        )
    });
    assert_eq!(made.line().1.kind(), LineKind::Stage);
    let domains = node.host().domains().unwrap();
    domains.end_keyed(&key).unwrap();
    domains.settle();
    assert!(
        domains
            .keyed(&key)
            .is_none_or(|(_, phase)| phase == agentfs_contracts::trees::ForkPhase::Dropped),
        "the fork dropped"
    );
    let turn = node.host().on(HomeEvent::ForkEnded).unwrap();
    node.handle(turn);
    node.until("removed", |n| n.ended);
    assert_eq!(made.line().1.kind(), LineKind::Release);
}

/// A home that cannot be reached is tried again on the launcher's schedule:
/// once it is back, the stage lands.
#[test]
fn a_failing_home_retries_on_its_schedule() {
    let made = made("");
    let mut node = Node::new(&made, "pod-a");
    node.serve();
    let away = made.dir.path().join("away.git");
    std::fs::rename(made.home.path(), &away).unwrap();
    node.write("a.txt", b"one\n");
    node.until("a stage pending", |n| {
        matches!(
            n.phase(),
            Some(Phase::Serving {
                pending: Some(_),
                ..
            })
        )
    });
    // Several of the schedule's retries fail.
    let deadline = Instant::now() + Duration::from_millis(600);
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        if let Ok(event) = node.events.recv_timeout(left) {
            let turn = node.host().on(event).unwrap();
            node.handle(turn);
        }
    }
    assert!(matches!(
        node.phase(),
        Some(Phase::Serving {
            pending: Some(_),
            ..
        })
    ));
    std::fs::rename(&away, made.home.path()).unwrap();
    let head = node.root_head();
    node.until("the stage landed", |n| {
        n.serving() && made.line().1.tips().root == head
    });
}
