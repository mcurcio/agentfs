//! The host of a remote-backed volume's cache (`HomeHost`), driven by a test
//! loop that does the host's work (`HostWork`) as the binary's loop does,
//! against a `file://` `TestHome` on real git (or its HTTP front): a Publish
//! lays the cache out and serves it, an Unpublish releases the line and
//! keeps the cache, settled, on its node (a later Publish reopens it or
//! fetches only the difference), an eviction removes it, and the home's
//! line, read with `git`, is the judge of what landed
//! (docs/remotes.md).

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
use agentfs_contracts::replication::Carried;
use agentfs_contracts::replication::line::{LineCommit, LineKind, LineState, decode};
use agentfs_contracts::replication::{CarriedRef, CommitId, Prefix, RetrySchedule, StepWriter};
use agentfs_contracts::trees::{ForkSettings, Landing};
use agentfs_contracts::volume::{StartPoint, VolumeId, VolumeIdentity, VolumeSpec};
use agentfs_engine::built_refs::BuiltRefs;
use agentfs_engine::cache::CacheDir;
use agentfs_engine::operator_settings::{self, OperatorSettings};
use agentfs_replication::HomeLease;
use agentfs_service::{
    Domains, Evicted, FilesBranchState, HomeEvent, HomeHost, HomeTurn, HomeVolume, HostWork,
    Launcher, Unstaged, evict, home_spec, init,
};
use agentfs_test_home::{HttpHome, TestHome, git};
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
    /// The HTTP front the settings name, when they name one.
    _http: Option<HttpHome>,
    home: TestHome,
    id: VolumeId,
    include: PathBuf,
    settings: OperatorSettings,
}

/// `vol` made on a new home by Rule L's create, its settings' remotes the
/// home and `extra`.
fn made(extra: &str) -> Made {
    made_on(extra, false)
}

/// As [`made`], the home reached through its HTTP front when `http`.
fn made_on(extra: &str, http: bool) -> Made {
    let dir = tempfile::tempdir().unwrap();
    let home = TestHome::new().unwrap();
    let front = http.then(|| home.http(None).unwrap());
    let url = front
        .as_ref()
        .map_or_else(|| home.url(), |front| front.url().to_owned());
    let include = dir.path().join("home.conf");
    std::fs::write(
        &include,
        format!("[remote \"home\"]\n\turl = {url}\n{extra}"),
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
        _http: front,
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
    /// How many times the host asked for its views served.
    opens: usize,
    /// How long its host waits after a call its home refused.
    retry: RetrySchedule,
    /// The same after one that did not reach its home.
    home_away: Duration,
    /// The volume's `info/attributes`, when its claim has any.
    attributes: Option<PathBuf>,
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
            opens: 0,
            retry: QUICK,
            home_away: QUICK.base,
            attributes: None,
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
        let launcher = launcher
            .with_retry(self.retry)
            .with_home_away(self.home_away);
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
            attributes: self.attributes.clone(),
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
                HostWork::OpenViews => {
                    self.opens += 1;
                    HomeEvent::ViewOpened
                }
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

    /// The host's wakes handed to it for `span`, whatever they do.
    fn handle_for(&mut self, span: Duration) {
        let deadline = Instant::now() + span;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            if let Ok(event) = self.events.recv_timeout(left) {
                let turn = self.host().on(event).unwrap();
                self.handle(turn);
            }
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
/// release lands, the line is released with every tip, and the host ends
/// with the cache kept on its node, settled at the release.
#[test]
fn one_volume_from_publish_to_settled() {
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
    node.until("settled", |node| node.ended);
    let (released, line) = made.line();
    assert_eq!(
        node.phase(),
        Some(Phase::Settled {
            line: Some(line_value(&made, &released)),
        })
    );
    assert!(node.cache(&made).history().exists(), "the cache is kept");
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

/// A save begun before the views closed does not remove the cache: what the
/// draining views recorded after it took its tips is saved first, by the
/// save begun once they closed.
#[test]
fn a_save_begun_before_the_close_does_not_remove() {
    let made = made("");
    let (mut a, _b) = fenced_writer(&made);
    a.hold_close = true;
    let (answer, _) = a.unpublish();
    assert_eq!(answer, Answer::Aborted(None));
    let pause = made.home.pause_in_pre_receive().unwrap();
    a.write("b.txt", b"before the close\n");
    a.until("a save under way", |n| {
        matches!(n.phase(), Some(Phase::Fenced { saved: false, .. }))
    });
    pause.arrived().unwrap();
    // Recorded while the views drain, after the first save took its tips.
    a.write("c.txt", b"while draining\n");
    let head = a.root_head();
    a.closed();
    pause.release().unwrap();
    a.until("removed", |n| n.ended);
    assert_eq!(
        made.refs()
            .get(prefix().fenced(&label("pod-a"), CarriedRef::Root).as_str()),
        Some(&hex(head)),
        "the records of the drain are saved before the cache is removed"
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

/// A home with an interval: a serving cache's changes wait it out, all in
/// one stage at its end, and the pod's leaving waits for none of it.
#[test]
fn a_home_is_synced_once_an_interval_and_at_once_at_a_leaving() {
    let made_with = |interval: &str| made(&format!("\tagentfsPushInterval = {interval}\n"));
    let made = made_with("1h");
    let mut node = Node::new(&made, "pod-a");
    node.serve();
    let values = made.line_values().len();
    node.write("a.txt", b"one\n");
    node.write("a.txt", b"two\n");
    let head = node.root_head();
    node.handle_for(Duration::from_millis(500));
    assert_eq!(made.line_values().len(), values, "nothing before its end");
    assert!(node.serving());
    let _ = node.unpublish();
    node.until("settled", |node| node.ended);
    let (_, line) = made.line();
    assert_eq!(line.kind(), LineKind::Release);
    assert_eq!(line.tips().root, head);
    assert_eq!(made.line_values().len(), values + 1);

    let made = made_with("2s");
    let mut node = Node::new(&made, "pod-a");
    node.serve();
    node.write("a.txt", b"one\n");
    node.handle_for(Duration::from_millis(100));
    node.write("a.txt", b"two\n");
    let head = node.root_head();
    let values = made.line_values().len();
    node.until("the interval's stage", |_| {
        made.line().1.tips().root == head
    });
    assert_eq!(made.line_values().len(), values + 1, "one stage for both");
}

/// A volume records no file larger than its home takes, whatever another
/// remote of it takes.
#[test]
fn a_volume_records_no_file_its_home_would_refuse() {
    let write = |made: &Made, len: usize| {
        let mut node = Node::new(made, "pod-a");
        node.serve();
        node.write("a.txt", b"one\n");
        let (session, _) = node.client.unwrap();
        let domains = node.host.as_mut().unwrap().domains().unwrap();
        let session = domains.sessions().session(session).unwrap();
        let mut guard = session.lock().unwrap();
        let handle = guard.write_open("a.txt", None).unwrap();
        guard
            .write(handle, 0, &vec![b'x'; len], false)
            .map_err(|e| std::io::Error::from_raw_os_error(e.errno()).kind())
    };
    let made_with = made("\tagentfsMaxBlobSize = 1k\n");
    assert_eq!(write(&made_with, 1024), Ok(()));
    assert_eq!(
        write(&made_with, 1025),
        Err(std::io::ErrorKind::FileTooLarge)
    );
    let other =
        made("[remote \"copy\"]\n\turl = /nonexistent/copy.git\n\tagentfsMaxBlobSize = 1k\n");
    assert_eq!(write(&other, 1025), Ok(()));
}

/// A home with an interval, away for a moment: what a serving
/// host asks it is asked again on the retry schedule, so the pod leaves once
/// the home is back, a stage unresolved or a restart's confirm owed.
#[test]
fn a_leaving_waits_for_no_interval_after_a_failed_call() {
    // A stage whose answer is unknown, judged by a home that is away.
    let made = made("\tagentfsPushInterval = 4s\n");
    let mut node = Node::new(&made, "pod-a");
    node.serve();
    node.write("a.txt", b"one\n");
    let away = Node::home_away(&made);
    node.until("the stage unresolved", |n| {
        matches!(
            n.phase(),
            Some(Phase::Serving {
                pending: Some(_),
                ..
            })
        )
    });
    node.handle_for(Duration::from_millis(500));
    Node::home_back(&made, &away);
    let back = Instant::now();
    node.until("the stage landed", Node::serving);
    assert!(back.elapsed() < Duration::from_secs(3));

    let made = made_on("\tagentfsPushInterval = 1h\n", false);
    let mut node = Node::new(&made, "pod-a");
    node.serve();
    node.host = None;
    let away = Node::home_away(&made);
    node.open(&made);
    node.handle_for(Duration::from_millis(500));
    Node::home_back(&made, &away);
    let _ = node.unpublish();
    node.until("settled", |node| node.ended);
}

/// A serving host asks a home it does not reach again and again, a short
/// fixed wait apart however long the home is away, and one that refuses a
/// write, whatever its words, on the schedule. Mutations, each red: ask a home
/// not reached on the schedule; send again soon after an unexplained refusal.
#[test]
fn a_home_away_is_asked_soon_and_a_refusing_one_on_the_schedule() {
    let made = made("");
    let mut node = Node::new(&made, "pod-a");
    node.host = None;
    node.retry = RetrySchedule {
        base: Duration::from_secs(3600),
        cap: Duration::from_secs(3600),
    };
    node.home_away = Duration::from_millis(100);
    node.open(&made);
    node.serve();
    node.until("serving, nothing pending", Node::serving);
    let away = Node::home_away(&made);
    node.write("a.txt", b"one\n");
    node.until_a_call_failed();
    node.handle_for(Duration::from_secs(1));
    Node::home_back(&made, &away);
    let head = node.root_head();
    node.until("the write staged", |n| {
        n.serving() && made.line().1.tips().root == head
    });

    // Refused in words `label_of` does not know.
    let hidden = |set: &[&str]| git(made.home.path(), &[&["config"], set].concat()).unwrap();
    hidden(&["receive.hideRefs", "refs/agentfs"]);
    node.write("a.txt", b"two\n");
    node.until_a_call_failed();
    node.handle_for(Duration::from_secs(1));
    hidden(&["--unset", "receive.hideRefs"]);
    node.handle_for(Duration::from_secs(1));
    assert_eq!(
        made.line().1.tips().root,
        head,
        "the schedule waits an hour"
    );
}

/// A pod that leaves while its home is down is asked to again and again;
/// once the home is back the first of those calls ends it, whatever is left
/// of the retry schedule's wait, a restart's confirm among what waited.
/// Mutation: let an Unpublish wait for the retry → red.
#[test]
fn a_repeated_unpublish_asks_a_sleeping_home_at_once() {
    let slow = RetrySchedule {
        base: Duration::from_secs(3600),
        cap: Duration::from_secs(3600),
    };
    for restarted in [false, true] {
        let made = made("");
        let mut node = Node::new(&made, "pod-a");
        node.host = None;
        node.retry = slow;
        node.home_away = slow.base;
        node.open(&made);
        node.serve();
        let away = Node::home_away(&made);
        if restarted {
            node.host = None;
            node.open(&made);
            node.until_a_call_failed();
        }
        let _ = node.unpublish();
        node.until_a_call_failed();
        node.handle_for(Duration::from_millis(500));
        // Still down: the call is made, fails and waits again.
        let _ = node.unpublish();
        node.handle_for(Duration::from_millis(500));
        assert!(!node.ended);
        Node::home_back(&made, &away);
        node.handle_for(Duration::from_millis(500));
        assert!(!node.ended, "the schedule alone would wait an hour");
        let _ = node.unpublish();
        node.until("settled", |node| node.ended);
        assert_eq!(made.line().1.kind(), LineKind::Release, "{restarted}");
    }
}

/// The same for a pod that starts: the Publish after the home is back lays
/// its cache out. Mutation: let a Publish wait for the retry → red.
#[test]
fn a_repeated_publish_asks_a_sleeping_home_at_once() {
    let made = made("");
    let mut node = Node::new(&made, "pod-a");
    node.host = None;
    node.retry = RetrySchedule {
        base: Duration::from_secs(3600),
        cap: Duration::from_secs(3600),
    };
    node.home_away = node.retry.base;
    node.open(&made);
    let away = Node::home_away(&made);
    assert_eq!(node.publish(), Answer::Unavailable(None));
    node.until_a_call_failed();
    Node::home_back(&made, &away);
    node.handle_for(Duration::from_millis(500));
    assert!(!node.serving(), "the schedule alone would wait an hour");
    let _ = node.publish();
    node.until("serving", Node::serving);
}

/// The timer of a wait an Unpublish ended wakes nothing: the call that
/// failed since waits its own time. Mutation: let any timer wake what
/// waits → red.
#[test]
fn a_timer_of_an_ended_wait_wakes_nothing() {
    let wait = Duration::from_secs(4);
    let made = made("");
    let mut node = Node::new(&made, "pod-a");
    node.host = None;
    node.retry = RetrySchedule {
        base: wait,
        cap: wait,
    };
    node.home_away = wait;
    node.open(&made);
    node.serve();
    let away = Node::home_away(&made);
    let _ = node.unpublish();
    node.until_a_call_failed();
    // Half of the first wait gone, the call is made, fails and waits anew.
    node.handle_for(wait / 2);
    let asked = Instant::now();
    let _ = node.unpublish();
    node.handle_for(Duration::from_millis(500));
    Node::home_back(&made, &away);
    // Past the first wait's end, before the second's.
    node.handle_for(wait * 3 / 4 - Duration::from_millis(500));
    assert!(!node.ended || asked.elapsed() >= wait);
    node.until("settled", |node| node.ended);
    assert!(asked.elapsed() >= wait);
}

/// A second remote gets nothing before the lay-out's stage lands on the
/// home, the landed point after, and nothing once the cache is fenced.
#[test]
fn followers_see_only_landed() {
    let mirror = TestHome::new().unwrap();
    let made = made(&format!(
        "[remote \"mirror\"]\n\turl = {}\n\tagentfsPushInterval = 0\n",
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
    // A fork's end that leaves another alive finds the same reason again:
    // the wait's time goes on.
    let held = node.host().watch().now().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    let turn = node.host().on(HomeEvent::ForkEnded).unwrap();
    node.handle(turn);
    let now = node.host().watch().now().unwrap();
    assert_eq!((now.phase, now.blocked), ("leaving", "forks_live"));
    assert!(now.age >= held.age + Duration::from_millis(20), "{now:?}");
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
    node.handle_for(Duration::from_millis(600));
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

/// The line value of the home's commit `at`.
fn line_value(made: &Made, at: &str) -> agentfs_contracts::replication::line::LineValue {
    let text = git(made.home.path(), &["cat-file", "commit", at]).unwrap();
    let message = text.split_once("\n\n").map_or("", |(_, m)| m);
    agentfs_contracts::replication::line::LineValue::decoded(at.parse().unwrap(), message)
        .unwrap()
        .0
}

/// Every commit `tips` names.
fn commits(tips: &Carried) -> Vec<String> {
    let mut out = vec![hex(tips.root)];
    out.extend(tips.rows.iter().map(|(_, tip)| hex(*tip)));
    out.extend(tips.collisions.iter().map(|(_, loser)| hex(*loser)));
    out.extend(
        tips.verify
            .iter()
            .chain(&tips.evidence)
            .map(|tip| hex(*tip)),
    );
    out
}

/// Every object `repo` holds; none when it is not there.
fn objects(repo: &Path) -> std::collections::BTreeSet<String> {
    if !repo.join("HEAD").exists() {
        return std::collections::BTreeSet::new();
    }
    git(
        repo,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname)",
        ],
    )
    .unwrap()
    .lines()
    .map(str::to_owned)
    .collect()
}

/// The inode of `path`: the same directory, not one made anew.
fn inode(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(path).unwrap().ino()
}

impl Node {
    /// Unpublished, every view closed, and settled: the host ended with
    /// its cache kept.
    fn settle(&mut self) {
        let (answer, _) = self.unpublish();
        assert_eq!(answer, Answer::Aborted(Some(Blocked::Building)));
        self.until("settled", |n| n.ended);
        assert!(
            matches!(self.phase(), Some(Phase::Settled { line: Some(_) })),
            "{:?}",
            self.phase()
        );
    }

    /// The host of an ended node dropped, and a new one opened on the same
    /// root.
    fn restart(&mut self, made: &Made) {
        drop(self.host.take());
        self.open(made);
    }

    /// `name` written, and staged on the home.
    fn write_staged(&mut self, made: &Made, name: &str, bytes: &[u8]) {
        self.write(name, bytes);
        let head = self.root_head();
        self.until("the write staged", |n| {
            n.serving() && made.line().1.tips().root == head
        });
    }
}

/// A leaving cache whose views never end says so: its watch names the step,
/// and the kubelet's repeated Unpublish, which asks for no work, neither
/// clears it nor starts its time again.
///
/// Mutation: read the step from the turn's work alone (drop `asked`) → red.
#[test]
fn a_leaving_whose_views_do_not_close_names_its_step() {
    let made = made("");
    let mut node = Node::new(&made, "pod-a");
    let watch = node.host().watch();
    assert_eq!(watch.now(), None, "no cache on the node");
    assert_eq!(node.publish(), Answer::Unavailable(None));
    assert_eq!(watch.now().unwrap().phase, "laying_out");
    node.until("serving", Node::serving);
    let now = watch.now().unwrap();
    assert_eq!((now.phase, now.blocked), ("serving", "none"));

    node.hold_close = true;
    let (_, work) = node.unpublish();
    assert_eq!(work, vec![HostWork::CloseViews]);
    let step = |at: &str| {
        let now = watch.now().unwrap();
        assert_eq!((now.phase, now.blocked), ("leaving", "building"));
        let [(step, age)] = now.steps[..] else {
            panic!("one step: {now:?}");
        };
        assert_eq!(step, at);
        age
    };
    let first = step("close_views");
    std::thread::sleep(Duration::from_millis(20));
    let (answer, work) = node.unpublish();
    assert_eq!(answer, Answer::Aborted(Some(Blocked::Building)));
    assert_eq!(work, vec![]);
    assert!(step("close_views") >= first + Duration::from_millis(20));

    node.close_views();
    let turn = node.host().on(HomeEvent::ViewClosed).unwrap();
    step("build_journal");
    node.handle(turn);
    node.until("settled", |node| node.ended);
    let now = watch.now().unwrap();
    assert_eq!((now.phase, now.steps), ("settled", vec![]));
}

/// A restart whose home is down says it waits for its confirm, serving or
/// leaving, and each wait keeps its own time: the confirm's failed retries
/// neither hide the views that do not close nor start their time again.
///
/// Mutations, each red: leave the owed confirm out of the steps; report one
/// step at a time.
#[test]
fn a_restarts_confirm_is_named_beside_the_views() {
    let made = made("");
    let mut node = Node::new(&made, "pod-a");
    node.serve();
    drop(node.host.take());
    let away = Node::home_away(&made);
    node.hold_close = true;
    node.open(&made);
    node.until_a_call_failed();
    let watch = node.host().watch();
    let age = |step: &str| {
        let now = watch.now().unwrap();
        now.steps
            .iter()
            .find(|(at, _)| *at == step)
            .map(|(_, a)| *a)
    };
    assert_eq!(watch.now().unwrap().phase, "serving");
    assert!(age("confirm").is_some(), "{:?}", watch.now());
    node.unpublish();
    let span = Duration::from_millis(600);
    node.handle_for(span);
    assert!(age("close_views").unwrap() >= span, "{:?}", watch.now());
    assert!(age("confirm").unwrap() >= span, "{:?}", watch.now());
    Node::home_back(&made, &away);
    node.closed();
    node.until("settled", |n| n.ended);
    assert_eq!(watch.now().unwrap().steps, vec![]);
}

/// Every request a plugin may ask again (a reply lost with a dead plugin):
/// a Publish repeated for the pod the cache was taken for answers what it
/// answered first, `unavailable` while the lay-out runs and `ok` once it
/// serves, with no work asked and nothing granted again: one take on the
/// home's line, one lay-out, the views opened once, and later writes
/// staged on the first take. An Unpublish repeated after `ok` answers `ok`
/// again, asking for nothing, on the host that answered and on the next.
///
/// Mutation: begin a lay-out on every Publish of a laying-out cache (drop
/// `!was_laying_out`) → red.
#[test]
fn a_repeated_publish_or_unpublish_answers_as_the_first() {
    let made = made("");
    let mut node = Node::new(&made, "pod-a");
    let repeat = |node: &mut Node| {
        let pod = PodContext {
            pod_uid: Some(node.uid.clone()),
            ..PodContext::default()
        };
        let turn = node.host().publish(pod).unwrap();
        let work = turn.work.clone();
        let answer = turn.answer.clone().expect("an answer").answer;
        node.handle(turn);
        (answer, work)
    };
    assert_eq!(node.publish(), Answer::Unavailable(None));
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
    let laying_out = node.phase();
    assert_eq!(repeat(&mut node), (Answer::Unavailable(None), vec![]));
    assert_eq!(node.phase(), laying_out, "the repeat changed nothing");
    node.until("serving", Node::serving);
    for _ in 0..2 {
        assert_eq!(repeat(&mut node), (Answer::Ok, vec![]));
    }
    node.write_staged(&made, "a.txt", b"one\n");
    let kinds: Vec<LineKind> = made.line_values().iter().map(LineCommit::kind).collect();
    assert_eq!(
        kinds.iter().filter(|k| **k == LineKind::Take).count(),
        1,
        "one take: {kinds:?}"
    );
    assert_eq!(node.opens, 1, "the views were opened once");
    let (_, line) = made.line();
    assert_eq!(line.hold(), Some(&label("pod-a")));

    node.settle();
    let settled = node.phase();
    for _ in 0..2 {
        assert_eq!(node.unpublish(), (Answer::Ok, vec![]));
        assert_eq!(node.phase(), settled);
    }
    node.restart(&made);
    for _ in 0..2 {
        assert_eq!(node.unpublish(), (Answer::Ok, vec![]));
    }
    assert_eq!(made.line().1.kind(), LineKind::Release);
}

/// A cache kept at the line its home still holds is served again with no
/// lay-out: the same state area, the take's previous value the release
/// that settled it. Mutation: lay the kept cache out anew (emit `LayOut`
/// when the take's previous is `kept`) → red.
#[test]
fn the_same_line_reopens() {
    let made = made("");
    let mut node = Node::new(&made, "pod-a");
    node.serve();
    node.write_staged(&made, "a.txt", b"one\n");
    node.settle();
    let (released, _) = made.line();
    let history = node.cache(&made).history();
    let before = inode(&history);
    node.restart(&made);
    assert!(
        matches!(node.phase(), Some(Phase::Settled { .. })),
        "a resumed settled cache waits for its Publish: {:?}",
        node.phase()
    );
    assert!(!node.ended);
    node.serve();
    assert_eq!(
        inode(&history),
        before,
        "the kept state area is served as it is"
    );
    assert!(
        !node.cache(&made).fetched().exists(),
        "fetch.git is never made"
    );
    let values = made.line_values();
    let take = values
        .iter()
        .rev()
        .find(|v| v.kind() == LineKind::Take)
        .unwrap();
    assert_eq!(
        take.previous(),
        Some(&line_value(&made, &released)),
        "the take follows the release that settled the cache"
    );
    // What was recorded before is served, and a new write lands.
    node.write_staged(&made, "b.txt", b"two\n");
    node.settle();
}

/// A cache kept on one node while another served the volume (two stages)
/// is laid out over its kept history: the fetch brings only what the home's
/// line gained since the cache settled. Mutation: remove `state/` at
/// settle → red.
#[test]
fn a_return_fetches_only_the_difference() {
    let made = made_on("", true);
    let mut a = Node::new(&made, "pod-a");
    a.serve();
    a.write_staged(&made, "a.txt", b"a\n");
    a.settle();
    let a_release = made.line().1;
    let had = objects(&a.cache(&made).history());

    let mut b = Node::new(&made, "pod-b");
    b.serve();
    b.write_staged(&made, "b.txt", b"b\n");
    b.write_staged(&made, "c.txt", b"c\n");
    b.settle();

    a.restart(&made);
    assert_eq!(a.publish(), Answer::Unavailable(None));
    a.until("the take landed", |n| {
        matches!(
            n.phase(),
            Some(Phase::LayingOut {
                line: Some(_),
                pending: None,
                kept: None,
                ..
            })
        )
    });
    // The fetch of the line's history is the one call in flight: its
    // answer is held until the objects it brought are read.
    let fetched = a.events.recv_timeout(WAIT).expect("the fetch's answer");
    let now = objects(&a.cache(&made).fetched());
    let brought: Vec<&String> = now.difference(&had).collect();
    let mut gained = vec![
        "rev-list".to_owned(),
        "--objects".to_owned(),
        prefix().line().as_str().to_owned(),
        "--not".to_owned(),
    ];
    gained.extend(commits(a_release.tips()));
    let gained: Vec<&str> = gained.iter().map(String::as_str).collect();
    let gained: std::collections::BTreeSet<String> = git(made.home.path(), &gained)
        .unwrap()
        .lines()
        .filter_map(|line| line.split_whitespace().next().map(str::to_owned))
        .collect();
    assert!(!brought.is_empty(), "B's stages were fetched");
    let extra: Vec<&&String> = brought.iter().filter(|o| !gained.contains(**o)).collect();
    assert!(
        extra.is_empty(),
        "fetched {} object(s) the kept cache held or the line did not gain: {extra:?}",
        extra.len()
    );
    let turn = a.host().on(fetched).unwrap();
    a.handle(turn);
    a.until("serving", Node::serving);
    assert!(!a.cache(&made).fetched().exists());
}

/// An eviction removes a settled cache, its record last, and leaves any
/// other: a serving cache's record stays. Mutation: evict a `Serving`
/// record → red.
#[test]
fn evict_removes_only_a_settled_cache() {
    let made = made("");
    let mut node = Node::new(&made, "pod-a");
    node.serve();
    // A host that stops as a killed one does leaves its record serving.
    drop(node.host.take());
    let cache = node.cache(&made);
    let evicted = evict(&cache, cache.lock().unwrap()).unwrap();
    assert!(
        matches!(&evicted, Evicted::NotSettled(phase) if matches!(**phase, Phase::Serving { .. })),
        "{evicted:?}"
    );
    assert!(cache.history().exists());
    node.open(&made);
    // The restart confirms its line, then opens the views again.
    let confirmed = node
        .events
        .recv_timeout(WAIT)
        .expect("the confirm's answer");
    let turn = node.host().on(confirmed).unwrap();
    node.handle(turn);
    assert!(node.serving());
    node.settle();
    drop(node.host.take());
    assert_eq!(
        evict(&cache, cache.lock().unwrap()).unwrap(),
        Evicted::Removed
    );
    assert!(!cache.dir().exists());
    assert!(
        node.root
            .path()
            .join("locks")
            .join(made.id.0.hyphenated().to_string())
            .exists(),
        "the lock outlives the cache"
    );
    assert_eq!(
        evict(&cache, cache.lock().unwrap()).unwrap(),
        Evicted::Absent
    );
}

impl Node {
    /// The home moved away: every call on it fails until [`Node::home_back`].
    fn home_away(made: &Made) -> PathBuf {
        let away = made.dir.path().join("away.git");
        std::fs::rename(made.home.path(), &away).unwrap();
        away
    }

    fn home_back(made: &Made, away: &Path) {
        std::fs::rename(away, made.home.path()).unwrap();
    }

    /// The host's wakes handed to it until a call on the home failed.
    fn until_a_call_failed(&mut self) {
        self.until("a call on the home failed", |n| {
            n.host
                .as_ref()
                .is_some_and(|host| host.watch().unsettled_for() > Duration::ZERO)
        });
    }
}

/// A host stopped while serving and opened again while its home is down
/// serves its views at once: the record proves the stage landed. What the
/// pod writes meanwhile is staged once the home is back. Mutation: drop
/// `OpenView` from a resumed `Serving` → red.
#[test]
fn a_restart_serves_while_the_home_is_down() {
    let made = made("");
    let mut node = Node::new(&made, "pod-a");
    node.serve();
    node.write_staged(&made, "a.txt", b"one\n");
    drop(node.host.take());
    let away = Node::home_away(&made);
    node.opens = 0;
    node.open(&made);
    assert_eq!(node.opens, 1, "the views are served at the restart");
    node.until_a_call_failed();
    assert!(node.serving(), "{:?}", node.phase());
    node.write("b.txt", b"two\n");
    Node::home_back(&made, &away);
    let head = node.root_head();
    node.until("the write staged", |n| {
        n.serving() && made.line().1.tips().root == head
    });
    assert_eq!(made.line().1.hold(), Some(&label("pod-a")));
}

/// A restart whose line another pod took meanwhile serves at once, keeps
/// recording, and is fenced once its confirm reads the line: what it
/// recorded is saved under `fenced/<its hold>/`, the other pod's line
/// untouched. Mutation: drop `OpenView` from a resumed `Serving` → red.
#[test]
fn a_restart_overtaken_keeps_recording_and_fences() {
    let made = made("");
    let mut a = Node::new(&made, "pod-a");
    a.serve();
    drop(a.host.take());
    let mut b = Node::new(&made, "pod-b");
    b.serve();
    let (b_line, _) = made.line();
    a.opens = 0;
    a.open(&made);
    assert_eq!(a.opens, 1, "the views are served at the restart");
    a.write("a.txt", b"kept\n");
    let head = a.root_head();
    let fenced = prefix().fenced(&label("pod-a"), CarriedRef::Root);
    a.until("fenced and saved", |n| {
        matches!(
            n.phase(),
            Some(Phase::Fenced {
                view_open: true,
                saved: true,
                ..
            })
        ) && made.refs().get(fenced.as_str()) == Some(&hex(head))
    });
    assert_eq!(made.line().0, b_line, "B's line is untouched");
}

/// A restart's confirm, owed while the home is down, survives an
/// Unpublish: the leaving cache waits for its answer, then releases the
/// line with every recorded change and settles, its views closed once.
/// Mutations, each red: drop the confirm's retry once the phase changed
/// kind (the turn never ends); step the journal's built wait while the
/// confirm is owed (a release before the answer); ask the views closed
/// again at the confirm's answer.
#[test]
fn a_restarts_confirm_survives_an_unpublish() {
    let made = made("");
    let mut node = Node::new(&made, "pod-a");
    node.serve();
    node.write_staged(&made, "a.txt", b"one\n");
    drop(node.host.take());
    let away = Node::home_away(&made);
    node.open(&made);
    node.until_a_call_failed();
    node.write("b.txt", b"two\n");
    let head = node.root_head();
    let (answer, work) = node.unpublish();
    assert_eq!(answer, Answer::Aborted(Some(Blocked::Building)));
    assert_eq!(work, vec![HostWork::CloseViews]);
    // Several of the confirm's retries fail; meanwhile the journal is built,
    // and the release waits for the confirm's answer.
    node.handle_for(Duration::from_millis(600));
    assert!(
        matches!(node.phase(), Some(Phase::Leaving { pending: None, .. })),
        "no release before the confirm's answer: {:?}",
        node.phase()
    );
    Node::home_back(&made, &away);
    node.until("settled", |n| n.ended);
    let (released, line) = made.line();
    assert_eq!(line.kind(), LineKind::Release);
    assert_eq!(line.tips().root, head);
    assert_eq!(
        node.phase(),
        Some(Phase::Settled {
            line: Some(line_value(&made, &released)),
        })
    );
    assert_eq!(node.closes, 1, "the views are closed once");
}

/// A record built before the host stopped, and never staged, is staged by
/// the next host: it compares its built points with what the home holds of
/// them, not with the first point it reads (R1: a planned move waits until
/// the home holds everything). Mutation: the built points' watch takes its
/// first read as its baseline → red. A point the restart itself builds
/// after that first read hides the mutation in about one round in five, so
/// the test stops and restarts three times.
#[test]
fn a_restart_stages_what_was_built_before_it_stopped() {
    let made = made("");
    let mut node = Node::new(&made, "pod-a");
    node.serve();
    node.write_staged(&made, "a.txt", b"one\n");
    for round in 0..3 {
        node.write(&format!("b{round}.txt"), b"two\n");
        let built = {
            let domains = node.host().domains().unwrap();
            BuiltRefs::new(domains.sessions().recording())
                .built_all()
                .unwrap()
        };
        // The host stops before its loop hears of the new point.
        drop(node.host.take());
        assert!(made.line().1.tips().at < built.at, "nothing staged yet");
        node.open(&made);
        node.until("what was built before the stop staged", |n| {
            n.serving() && made.line().1.tips().at >= built.at
        });
        assert_eq!(made.line().1.kind(), LineKind::Stage);
    }
}

/// A lay-out sends twice, its take and its stage: `is_send_answer` names
/// those two wakes and no other. Mutation: answer `true` for every done
/// call → red.
#[test]
fn a_send_answer_is_told_apart() {
    let made = made("");
    let mut node = Node::new(&made, "pod-a");
    assert_eq!(node.publish(), Answer::Unavailable(None));
    let (mut sends, mut others) = (0, 0);
    let deadline = Instant::now() + WAIT;
    while !node.serving() {
        let left = deadline.saturating_duration_since(Instant::now());
        let event = node.events.recv_timeout(left).expect("a wake");
        match &event {
            HomeEvent::Woke(woke) if woke.is_send_answer() => sends += 1,
            _ => others += 1,
        }
        let turn = node.host().on(event).unwrap();
        node.handle(turn);
    }
    assert_eq!(sends, 2, "the take's and the stage's");
    assert!(
        others >= 2,
        "the read and the fetch are not sends: {others}"
    );
}

/// An Unpublish after the take landed but before the lay-out finished
/// releases the line and leaves no cache kept: nothing was laid out, so
/// there is no state area to reopen. The next Publish lays the cache out
/// anew and serves. Mutation: keep such a cache, settled at its release →
/// red (its reopen is refused).
#[test]
fn an_unpublish_before_the_lay_out_keeps_no_cache() {
    let made = made("");
    let mut node = Node::new(&made, "pod-a");
    assert_eq!(node.publish(), Answer::Unavailable(None));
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
    assert!(!node.cache(&made).history().exists(), "nothing laid out");
    let (answer, _) = node.unpublish();
    assert_eq!(answer, Answer::Aborted(Some(Blocked::Building)));
    node.until("ended", |n| n.ended);
    assert_eq!(made.line().1.kind(), LineKind::Release);
    assert_eq!(node.phase(), None, "no cache is kept");
    node.restart(&made);
    assert_eq!(node.unpublish().0, Answer::Ok);
    node.serve();
    node.write_staged(&made, "a.txt", b"one\n");
    node.settle();
}

/// A take that lands while the home goes down before the lay-out's fetch
/// leaves the cache with none of the line's tips: an Unpublish then
/// releases the line over tips only the home's history holds. The release
/// is retried while the home is down, survives a crash, and once the home
/// is back fetches the history its line commit names before writing it:
/// the line is released at the take's tips and no cache is kept (the
/// model's seed 22). Mutation: write the line commit without fetching the
/// parents the cache lacks → red (`<root> is not a valid object` ends the
/// host).
#[test]
fn a_release_over_unfetched_tips_fetches_them() {
    let made = made("");
    let (_, created) = made.line();
    let mut node = Node::new(&made, "pod-a");
    assert_eq!(node.publish(), Answer::Unavailable(None));
    // The take's send answer is held until the home is down: the lay-out's
    // fetch of the line's history then fails.
    let deadline = Instant::now() + WAIT;
    let taken = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let event = node.events.recv_timeout(left).expect("the take's answer");
        if matches!(&event, HomeEvent::Woke(woke) if woke.is_send_answer()) {
            break event;
        }
        let turn = node.host().on(event).unwrap();
        node.handle(turn);
    };
    let away = Node::home_away(&made);
    let turn = node.host().on(taken).unwrap();
    node.handle(turn);
    node.until_a_call_failed();
    assert!(!node.cache(&made).history().exists(), "nothing laid out");
    let (answer, _) = node.unpublish();
    assert_eq!(answer, Answer::Aborted(Some(Blocked::Building)));
    // Several of the release's retries fail while the home is down.
    node.handle_for(Duration::from_millis(600));
    assert!(!node.ended);
    assert!(
        matches!(node.phase(), Some(Phase::Leaving { .. })),
        "{:?}",
        node.phase()
    );
    // A crash; the host opened again, and the home back.
    drop(node.host.take());
    node.open(&made);
    Node::home_back(&made, &away);
    node.until("ended", |n| n.ended);
    let line = made.line().1;
    assert_eq!(line.kind(), LineKind::Release);
    assert_eq!(line.tips(), created.tips(), "released at the take's tips");
    assert_eq!(node.phase(), None, "no cache is kept");
}

/// The home's `line` and every tip it names put back to an older value.
fn put_back(made: &Made, at: &str) {
    let line = line_at(made.home.path(), at);
    let root = prefix().carried(CarriedRef::Root);
    let set = |name: &str, to: &str| {
        git(made.home.path(), &["update-ref", name, to]).unwrap();
    };
    set(prefix().line().as_str(), at);
    set(root.as_str(), &hex(line.tips().root));
}

/// The home of an idle serving host loses its stages, all of them: told of
/// the line by its watch, the host stages what it holds again from its own
/// take, though the take's built point is another cache's number and no
/// record follows. A leaving host whose stage is lost settles only on a
/// release that carries it. Mutations: skip a stage after a take whose point
/// is not older, or judge the line another's → red.
#[test]
fn a_home_that_lost_writes_gets_them_again() {
    let made = made("");
    // An earlier cache with more built points than the next will have.
    let mut first = Node::new(&made, "pod-a");
    first.serve();
    for text in ["1\n", "2\n", "3\n", "4\n"] {
        first.write("a.txt", text.as_bytes());
        let head = first.root_head();
        first.until("staged", |n| {
            n.serving() && made.line().1.tips().root == head
        });
    }
    first.unpublish();
    first.until("settled", |n| n.ended);
    let mut node = Node::new(&made, "pod-b");
    node.serve();
    node.write("a.txt", b"kept\n");
    let head = node.root_head();
    node.until("the write staged", |n| {
        n.serving() && made.line().1.tips().root == head
    });
    let take = git(
        made.home.path(),
        &["reflog", "show", "--format=%H", prefix().line().as_str()],
    )
    .unwrap()
    .lines()
    .find(|at| line_at(made.home.path(), at).kind() == LineKind::Take)
    .expect("the take")
    .to_owned();
    put_back(&made, &take);
    assert_ne!(made.line().1.tips().root, head, "the write is lost");
    let turn = node
        .host()
        .on(HomeEvent::HomeLine(take.parse().unwrap()))
        .unwrap();
    node.handle(turn);
    node.until("the write staged again", |n| {
        n.serving() && made.line().1.tips().root == head
    });
    assert_eq!(made.line().1.hold(), Some(&label("pod-b")));
    // Lost again as the host leaves: told nothing, its release finds out.
    put_back(&made, &take);
    node.unpublish();
    node.until("settled", |n| n.ended);
    let (_, line) = made.line();
    assert_eq!((line.kind(), line.tips().root), (LineKind::Release, head));
    let refs = made.refs();
    assert!(
        !refs
            .keys()
            .any(|name| name.contains("/fenced/") || name.contains("/diverged/")),
        "{refs:?}"
    );
}

/// A pod whose volume was stopped and published again, on a home that then
/// goes back to its own release: a freed line, though the volume is served.
/// The host takes hold of it again with a stage, though no file changed.
#[test]
fn a_served_volume_is_not_left_on_its_own_release() {
    let made = made("");
    let mut node = Node::new(&made, "pod-a");
    node.serve();
    node.write("a.txt", b"kept\n");
    node.settle();
    let (release, line) = made.line();
    assert_eq!(line.kind(), LineKind::Release);
    node.restart(&made);
    node.serve();
    put_back(&made, &release.to_string());
    let turn = node
        .host()
        .on(HomeEvent::HomeLine(release.to_string().parse().unwrap()))
        .unwrap();
    node.handle(turn);
    node.until("staged", |n| {
        n.serving() && made.line().1.kind() == LineKind::Stage
    });
}

/// What gathered while the home was away is larger than it takes in one
/// push: it lands in steps the home takes, this pod's own. Mutation: bind the
/// program without steps → it never lands.
#[test]
fn more_than_the_home_takes_at_once_lands_in_steps() {
    let made = made("\tagentfsMaxPushSize = 30000\n");
    git(
        made.home.path(),
        &["config", "receive.maxInputSize", "30000"],
    )
    .unwrap();
    let mut node = Node::new(&made, "pod-a");
    node.serve();
    let away = Node::home_away(&made);
    for n in 0..5_u8 {
        node.write(
            &format!("{n}.bin"),
            &agentfs_test_home::random(n.into(), 15_000),
        );
        node.handle_for(Duration::from_millis(100));
    }
    Node::home_back(&made, &away);
    let root = prefix().carried(CarriedRef::Root);
    let files = ["ls-tree", "-r", "--name-only", root.as_str(), "files/"];
    node.until("every file landed", |_| {
        git(made.home.path(), &files).is_ok_and(|named| named.lines().count() == 5)
    });
    git(made.home.path(), &["fsck", "--connectivity-only"]).unwrap();
    let refs = made.refs();
    let step = prefix().steps(StepWriter::Hold(&label("pod-a"))).history;
    assert!(refs.contains_key(step.as_str()), "{refs:?}");
}

/// Every push to `repo` refused by its `pre-receive` hook.
fn refuse_pushes(repo: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let hook = repo.join("hooks/pre-receive");
    std::fs::create_dir_all(repo.join("hooks")).unwrap();
    std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// A repository with a branch `main`, and a person's clone of it.
struct Site {
    dir: tempfile::TempDir,
    repo: PathBuf,
}

const FILES: &str = "\tagentfsFilesBranch = main\n\tagentfsFilesFolder = config\n\
                     \tagentfsFilesCheck = 1s\n\tagentfsPushInterval = 0\n";

impl Site {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("site.git");
        git(
            dir.path(),
            &["init", "-q", "--bare", "-b", "main", "site.git"],
        )
        .unwrap();
        Self::seeded(dir, repo)
    }

    /// `main` begun in the repository at `repo`.
    fn seeded(dir: tempfile::TempDir, repo: PathBuf) -> Self {
        let site = Self { dir, repo };
        let url = site.repo.to_str().unwrap();
        git(site.dir.path(), &["clone", "-q", url, "person"]).unwrap();
        site.person(&["checkout", "-q", "-B", "main"]);
        site.commit("README", "read me\n");
        site.person(&["push", "-q", "origin", "main"]);
        site
    }

    /// The remote's section, for [`made`].
    fn remote(&self) -> String {
        format!(
            "[remote \"site\"]\n\turl = {}\n{FILES}",
            self.repo.display()
        )
    }

    fn person(&self, args: &[&str]) -> String {
        let as_one = ["-c", "user.name=p", "-c", "user.email=p@example.invalid"];
        git(&self.dir.path().join("person"), &[&as_one, args].concat()).unwrap()
    }

    fn commit(&self, path: &str, text: &str) {
        let at = self.dir.path().join("person").join(path);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(at, text).unwrap();
        self.person(&["add", "-A"]);
        self.person(&["commit", "-q", "-m", "change it"]);
    }

    /// Someone's commit on `main`: `path` with `text`.
    fn push(&self, path: &str, text: &str) {
        self.person(&["fetch", "-q", "origin"]);
        self.person(&["checkout", "-q", "-B", "main", "origin/main"]);
        self.commit(path, text);
        self.person(&["push", "-q", "origin", "main"]);
    }

    /// `path` as `main` shows it.
    fn shown(&self, path: &str) -> Option<String> {
        git(&self.repo, &["show", &format!("main:{path}")]).ok()
    }

    /// Every push to the repository refused, until [`Site::allow`].
    fn refuse(&self) {
        refuse_pushes(&self.repo);
    }

    fn allow(&self) {
        std::fs::remove_file(self.repo.join("hooks/pre-receive")).unwrap();
    }

    fn retries(&self) -> String {
        git(&self.repo, &["branch", "--list", "agentfs-retry/*"]).unwrap()
    }

    /// Every message on `main`.
    fn log(&self) -> String {
        git(&self.repo, &["log", "--format=%B", "main"]).unwrap()
    }
}

impl Node {
    /// The host's wakes handed to it until `done`, asked again and again:
    /// the branch's thread tells the host nothing.
    fn eventually(&mut self, what: &str, mut done: impl FnMut(&mut Self) -> bool) {
        let deadline = Instant::now() + WAIT;
        while !done(self) {
            assert!(
                Instant::now() < deadline,
                "waiting for {what}: {:?}",
                self.branch()
            );
            self.handle_for(Duration::from_millis(20));
        }
    }

    fn branch(&mut self) -> FilesBranchState {
        let branches = self.host().domains().unwrap().files_branches();
        branches.into_iter().next().expect("one branch").state
    }

    fn store(&mut self) -> PathBuf {
        let domains = self.host().domains().unwrap();
        BuiltRefs::new(domains.sessions().recording()).store()
    }

    /// The branch's row, as it is stored.
    fn refs_row(&mut self) -> String {
        self.root_head();
        let store = self.store();
        git(&store, &["log", "--format=%B", "refs/agentfs/branch"]).unwrap_or_default()
    }

    /// `name` as the live files hold it.
    fn read(&mut self, name: &str) -> Option<String> {
        let store = self.store();
        let recording = self.host().domains().unwrap().sessions().recording();
        recording.settle().unwrap();
        let version = recording.head_commit(TreeId::Root).unwrap();
        let files = recording.plain_files(version).unwrap();
        let file = files.into_iter().find(|file| file.path.as_str() == name)?;
        Some(git(&store, &["cat-file", "blob", &file.blob.to_string()]).unwrap())
    }
}

/// The home down: a save reaches no branch, for the publish's record would
/// go with this node; someone's commit lands live all the same; both show
/// once the home is back.
#[test]
fn a_files_branch_is_sent_only_what_the_home_holds() {
    let site = Site::new();
    let made = made(&site.remote());
    let mut node = Node::new(&made, "pod-a");
    node.serve();
    node.write("a.txt", b"one\n");
    node.eventually("a save shown", |_| site.shown("config/a.txt").is_some());
    let away = Node::home_away(&made);
    node.write("b.txt", b"two\n");
    node.eventually("the publish held back", |n| {
        n.branch() == FilesBranchState::AwaitingHome
    });
    site.push("config/c.txt", "three\n");
    node.eventually("the commit landed", |n| n.read("c.txt").is_some());
    node.handle_for(Duration::from_millis(1500));
    assert_eq!(
        site.shown("config/b.txt"),
        None,
        "the home lacks its record"
    );
    Node::home_back(&made, &away);
    node.eventually("both shown", |n| {
        site.shown("config/b.txt").is_some() && n.branch() == FilesBranchState::UpToDate
    });
    assert!(site.shown("config/c.txt").is_some());
    assert_eq!(site.retries(), "");
}

/// A refused commit's retry branch waits for the home too: another node
/// would judge the commit again.
#[test]
fn a_retry_branch_waits_for_the_home() {
    let site = Site::new();
    let made = made(&site.remote());
    let mut node = Node::new(&made, "pod-a");
    node.serve();
    node.write("a.txt", b"one\n");
    node.eventually("a save shown", |_| site.shown("config/a.txt").is_some());
    let away = Node::home_away(&made);
    node.write("a.txt", b"live\n");
    site.push("config/a.txt", "theirs\n");
    node.eventually("the commit judged", |n| {
        n.branch() == FilesBranchState::AwaitingHome && n.refs_row().contains("conflict")
    });
    node.handle_for(Duration::from_millis(1500));
    assert_eq!(site.retries(), "");
    Node::home_back(&made, &away);
    node.eventually("the verdict told", |_| {
        site.shown("config/a.txt").as_deref() == Some("live")
    });
    assert!(site.retries().contains("agentfs-retry/"));
    assert!(site.log().contains("held conflict"), "{}", site.log());
}

/// The volume moved, its pod stopped or its node gone: the next node goes on
/// from what the home holds, and takes no publish of the first for someone's
/// commit.
#[test]
fn a_files_branch_moves_with_its_volume() {
    for planned in [true, false] {
        let site = Site::new();
        let made = made(&site.remote());
        let mut a = Node::new(&made, "pod-a");
        a.serve();
        a.write("a.txt", b"one\n");
        if planned {
            a.settle();
        } else {
            a.eventually("a save shown", |_| site.shown("config/a.txt").is_some());
            // Landed here; the home may hold that or not.
            site.push("config/c.txt", "three\n");
            a.eventually("a commit landed", |n| n.read("c.txt").is_some());
        }
        drop(a);
        let mut b = Node::new(&made, "pod-b");
        b.serve();
        b.write("b.txt", b"two\n");
        b.eventually("the second node's save shown", |_| {
            site.shown("config/b.txt").is_some()
        });
        assert!(site.shown("config/a.txt").is_some(), "planned: {planned}");
        site.push("config/a.txt", "theirs\n");
        b.eventually("a commit landed", |n| {
            n.read("a.txt").as_deref() == Some("theirs")
        });
        // One for each commit, whichever node landed it.
        let told = if planned { 1 } else { 2 };
        b.eventually("each verdict told", |_| {
            site.log().matches(" landed").count() == told
        });
        b.handle_for(Duration::from_millis(1500));
        let log = site.log();
        assert_eq!(log.matches("Agentfs-Verdict").count(), told, "{log}");
        assert_eq!(site.retries(), "");
    }
}

/// A host whose line another took sends its branch nothing more and leaves
/// it alone; the other's follows it.
#[test]
fn a_fenced_host_leaves_the_files_branch() {
    let site = Site::new();
    let made = made(&site.remote());
    let (mut a, mut b) = fenced_writer(&made);
    a.eventually("the fenced host's branch stopped", |n| {
        matches!(n.branch(), FilesBranchState::Stopped(_))
    });
    b.write("b.txt", b"two\n");
    b.eventually("the holder's save shown", |_| {
        site.shown("config/b.txt").is_some()
    });
    site.push("config/c.txt", "three\n");
    b.eventually("a commit landed", |n| n.read("c.txt").is_some());
    b.eventually("its verdict told", |_| site.log().contains(" landed"));
    assert_eq!(site.shown("config/a.txt"), None, "the fenced save");
    assert_eq!(a.read("c.txt"), None, "the fenced host judged it too");
}

/// Once the views have closed nothing of the branch is recorded: the release
/// carries every record, or the cache kept here would hold one the home
/// lacks. The next node lands the commit.
#[test]
fn a_leaving_host_leaves_the_files_branch() {
    let site = Site::new();
    let made = made(&site.remote());
    let mut a = Node::new(&made, "pod-a");
    a.serve();
    a.write("a.txt", b"one\n");
    a.eventually("a save shown", |n| {
        site.shown("config/a.txt").is_some() && n.branch() == FilesBranchState::UpToDate
    });
    // A write still under way would keep the cache serving.
    a.eventually("the home holds the publish's record", |n| {
        let kept = n.store();
        let here = git(&kept, &["rev-parse", "refs/agentfs/branch"]);
        let home = &["rev-parse", "refs/agentfs/vol/v0/rows/branch"];
        n.serving() && here.is_ok_and(|here| git(made.home.path(), home).is_ok_and(|at| at == here))
    });
    let away = Node::home_away(&made);
    let _ = a.unpublish();
    assert_eq!(a.closes, 1);
    site.push("config/c.txt", "three\n");
    a.handle_for(Duration::from_millis(1500));
    let recording = a.host().domains().unwrap().sessions().recording();
    assert_eq!(recording.outside_queued().unwrap(), []);
    Node::home_back(&made, &away);
    a.until("settled", |n| n.ended);
    drop(a);
    let mut b = Node::new(&made, "pod-b");
    b.serve();
    b.eventually("the commit landed", |n| n.read("c.txt").is_some());
}

/// A publish its node recorded on the home and lost the volume before the
/// branch took it: the next node makes that very commit, so the first's
/// late push is known for agentfs's own. Neither a first publish nor one
/// whose files the workload has changed since stops the branch, undoes the
/// change or gets a verdict. Mutation: drop the publish instead → red.
#[test]
fn a_lost_nodes_late_publish_is_no_ones_commit() {
    for first in [true, false] {
        let site = Site::new();
        let made = made(&site.remote());
        let mut a = Node::new(&made, "pod-a");
        a.serve();
        if !first {
            a.write("a.txt", b"one\n");
            a.eventually("a save shown", |_| site.shown("config/a.txt").is_some());
        }
        site.refuse();
        a.write("b.txt", b"from a\n");
        let refused = |n: &mut Node| matches!(n.branch(), FilesBranchState::Failed(_));
        a.eventually("a publish refused", refused);
        // Its commit, as the row and the first node's cache hold it.
        let row = a.refs_row();
        let sent = row.lines().find(|line| line.contains("BranchSending"));
        let sent = sent.unwrap().split(' ').next_back().unwrap().to_owned();
        let kept = a.cache(&made).state().join("branches/site.git");
        git(&kept, &["cat-file", "-e", &sent]).unwrap();
        let mut b = Node::new(&made, "pod-b");
        b.serve();
        drop(a.host.take());
        b.write("b.txt", b"from b\n");
        b.eventually("the publish refused again", refused);
        site.allow();
        // The late push, before the second node's or after it.
        let late = format!("{sent}:refs/heads/main");
        let _ = git(&kept, &["push", "-q", site.repo.to_str().unwrap(), &late]);
        b.eventually("the second node's save shown", |n| {
            site.shown("config/b.txt").as_deref() == Some("from b")
                && n.branch() == FilesBranchState::UpToDate
        });
        assert_eq!(b.read("b.txt").as_deref(), Some("from b"), "first: {first}");
        let on_main = git(&site.repo, &["log", "--format=%H", "main"]).unwrap();
        assert!(on_main.contains(&sent), "first: {first}: {sent}: {on_main}");
        assert!(!site.log().contains("Verdict"), "{}", site.log());
        assert_eq!(site.retries(), "");
    }
}

/// A home that lost writes holds back what it no longer has a record of.
/// Mutation: let the gate only rise → red.
#[test]
fn a_home_that_lost_writes_holds_the_files_branch_back() {
    let site = Site::new();
    let made = made(&site.remote());
    let mut node = Node::new(&made, "pod-a");
    node.serve();
    let (old, _) = made.line();
    site.refuse();
    node.write("a.txt", b"one\n");
    node.eventually("a publish refused", |n| {
        n.serving() && matches!(n.branch(), FilesBranchState::Failed(_))
    });
    refuse_pushes(made.home.path());
    put_back(&made, &old.to_string());
    let lost = HomeEvent::HomeLine(old.to_string().parse().unwrap());
    let turn = node.host().on(lost).unwrap();
    node.handle(turn);
    node.eventually("the publish held back", |n| {
        n.branch() == FilesBranchState::AwaitingHome
    });
    site.allow();
    node.handle_for(Duration::from_millis(1500));
    assert_eq!(site.shown("config/a.txt"), None);
    std::fs::remove_file(made.home.path().join("hooks/pre-receive")).unwrap();
    node.eventually("a save shown", |_| site.shown("config/a.txt").is_some());
}

/// With no check due for an hour: a publish goes as soon as the home holds
/// its record, saves that go on without a pause do not put it off, and a
/// stop ends its wait at once.
#[test]
fn a_publish_waits_for_the_home_and_nothing_else() {
    let site = Site::new();
    let made = made(&site.remote().replace("Check = 1s", "Check = 1h"));
    let mut node = Node::new(&made, "pod-a");
    node.serve();
    let deadline = Instant::now() + WAIT;
    let mut saves = 0;
    while site.shown("config/5.txt").is_none() {
        assert!(Instant::now() < deadline, "{saves} saves, none shown");
        node.write(&format!("{saves}.txt"), b"one\n");
        node.handle_for(Duration::from_millis(20));
        saves += 1;
    }
    node.eventually("up to date", |n| n.branch() == FilesBranchState::UpToDate);
    let awaiting = |n: &mut Node| n.branch() == FilesBranchState::AwaitingHome;
    let away = Node::home_away(&made);
    node.write("late.txt", b"two\n");
    node.eventually("the publish held back", awaiting);
    Node::home_back(&made, &away);
    node.eventually("it is shown", |_| site.shown("config/late.txt").is_some());
    node.eventually("up to date", |n| n.branch() == FilesBranchState::UpToDate);
    let _away = Node::home_away(&made);
    node.write("last.txt", b"three\n");
    node.eventually("the publish held back", awaiting);
    let asked = Instant::now();
    drop(node);
    assert!(asked.elapsed() < Duration::from_secs(5), "{asked:?}");
}

/// One repository may be the volume's home and show its files.
#[test]
fn a_home_may_hold_the_files_branch_too() {
    let made = made(FILES);
    let site = Site::seeded(tempfile::tempdir().unwrap(), made.home.path().to_owned());
    let mut node = Node::new(&made, "pod-a");
    node.serve();
    node.write("a.txt", b"one\n");
    node.eventually("a save shown", |_| site.shown("config/a.txt").is_some());
    site.push("config/a.txt", "theirs\n");
    node.eventually("a commit landed", |n| {
        n.read("a.txt").as_deref() == Some("theirs")
    });
}

/// The cache a settled volume left on its node takes the rules its next
/// start is given, as a new node's would: a file they mark leaves history,
/// and a new one of its kind is not recorded.
#[test]
fn a_reopened_cache_takes_the_rules_it_is_given() {
    let made = made("");
    let mut node = Node::new(&made, "pod-a");
    node.serve();
    node.write_staged(&made, "a.key", b"old\n");
    node.settle();
    let rules = made.dir.path().join("attributes");
    std::fs::write(&rules, "*.key -agentfs\n").unwrap();
    node.attributes = Some(rules);
    node.restart(&made);
    node.serve();
    let recording = node
        .host()
        .domains()
        .unwrap()
        .sessions()
        .recording()
        .clone();
    assert!(
        recording.actor().unwrap().rules().never_records("b.key"),
        "the pod's next start did not take the edited rules"
    );
    assert!(
        recording
            .actor()
            .unwrap()
            .read(TreeId::Root, "a.key")
            .is_err()
    );
}
