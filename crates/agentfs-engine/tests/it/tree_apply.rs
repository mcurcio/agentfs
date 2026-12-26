//! An integrator's change on a tree volume (docs/trees.md, "Forks made at a
//! commit" and "The Apply step"; docs/library/engine.md): a keyed fork made at
//! a commit of the root's line, read as a take of that commit reads it; one
//! Apply step writing a plan as one record and one commit; the restore and
//! revert plans from two snapshots; a fork's outcome from history alone; and
//! the owner's lock rule at every fork's start. Through `Recording`,
//! `TreeStore`, Trees and `Sessions`, as the service composes them.
#![allow(
    clippy::disallowed_methods,
    reason = "a test is its own composition root and reads the store History writes"
)]

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use agentfs_contracts::TreeId;
use agentfs_contracts::apply::{ApplyEntry, RestoreScope, Source};
use agentfs_contracts::caps::{ClientCap, IntegratorCap, LaunchCap, LaunchScope, Minter};
use agentfs_contracts::clients::{AttachedLookup, ClientId, ClientSet, FileOwner, Ordinal};
use agentfs_contracts::name::{ClientLabel, ForkKey, LauncherId};
use agentfs_contracts::paths::TreeName;
use agentfs_contracts::pod::{PodContext, WriterAt};
use agentfs_contracts::ports::{Event, EventSink, SessionAuthority, SessionBinder};
use agentfs_contracts::replication::CommitId;
use agentfs_contracts::tree::ForkId;
use agentfs_contracts::trees::{ForkLookup, ForkPhase, ForkSettings, Landing, TreeError, Trees};
use agentfs_engine::session::{Sessions, TreeSession};
use agentfs_engine::store::TreeStore;
use agentfs_engine::tree_actor::{
    Applied, ForkOutcome, PathStep, PlanError, PlanRefusal, Progress, Recording,
};
use agentfs_trees::TreesService;
use trees::{ATTRS, identity};

use crate::trees;

const ROOT: TreeId = TreeId::Root;

#[derive(Clone, Default)]
struct Events;

impl EventSink for Events {
    fn publish(&mut self, _: Event) {}
}

struct Nobody;

impl AttachedLookup for Nobody {
    fn attached_any(&self) -> ClientSet {
        ClientSet::new()
    }
}

type Service = TreesService<TreeStore, Events>;

/// A served volume: its recording, its sessions and Trees on its store.
pub(crate) struct Volume {
    pub(crate) rec: Arc<Recording>,
    sessions: Sessions,
    trees: Service,
    ordinal: u64,
}

impl Volume {
    pub(crate) fn create(dir: &Path) -> Self {
        Self::serving(Recording::create(dir, &identity(), None, &PodContext::default()).unwrap())
    }

    /// The volume in `dir`, recovered and served again.
    pub(crate) fn open(dir: &Path) -> Self {
        Self::serving(Recording::open(dir, &PodContext::default()).unwrap())
    }

    fn serving(rec: Arc<Recording>) -> Self {
        let sessions = Sessions::new(Arc::clone(&rec));
        let trees = TreesService::restore(TreeStore::new(Arc::clone(&rec)), Events).unwrap();
        Self {
            rec,
            sessions,
            trees,
            ordinal: 0,
        }
    }

    /// A session writing `tree` as client `label` of `launcher`.
    fn client(&mut self, tree: TreeId, launcher: &str, label: &str) -> TreeSession {
        self.ordinal += 1;
        let id = ClientId {
            launcher: LauncherId::parse(launcher).unwrap(),
            tree,
            label: ClientLabel::parse(label).unwrap(),
            n: Ordinal(self.ordinal),
        };
        let writes_as = WriterAt {
            writer: id.writer(),
            at: PodContext::default(),
        };
        let session = self.sessions.open();
        let cap = ClientCap::mint(&Minter::new(), id, tree, writes_as);
        self.sessions.bind(session, SessionAuthority::Write(cap));
        self.sessions.session(session).unwrap()
    }

    pub(crate) fn agent(&mut self) -> TreeSession {
        self.client(ROOT, "cli", "agent")
    }

    pub(crate) fn head(&self) -> CommitId {
        self.rec.head_commit(ROOT).unwrap()
    }

    /// Every take until no tree has one to land.
    pub(crate) fn take_all(&self) {
        loop {
            match self.rec.progress().unwrap() {
                Progress::Landed => {}
                Progress::Empty | Progress::Waiting => return,
                Progress::Failed => panic!("a take failed"),
            }
        }
    }

    /// The keyed fork at `base`, as the integrator makes it.
    fn fork_at(&mut self, key: &str, base: CommitId) -> Result<ForkId, TreeError> {
        self.trees.create_at(
            ForkKey::parse(key).unwrap(),
            base,
            &IntegratorCap::mint(&Minter::new()),
            &PodContext::default(),
        )
    }

    /// `plan` applied on `tree` by an integrator's client.
    fn apply(
        &mut self,
        tree: TreeId,
        plan: &agentfs_engine::tree_actor::ApplyPlan,
        source: &Source,
    ) -> Applied {
        let session = self.client(tree, IntegratorCap::LAUNCHER, "integrator");
        let step = session.lock().unwrap().apply(plan, source).unwrap();
        match step {
            PathStep::Done(applied) => applied,
            PathStep::WaitFor(pending) => panic!("the Apply waited for {pending:?}"),
        }
    }

    pub(crate) fn read(&self, tree: TreeId, path: &str) -> Option<Vec<u8>> {
        let session = self.sessions.session(self.read_session(tree))?;
        session.lock().unwrap().read(path).ok()
    }

    fn read_session(&self, tree: TreeId) -> agentfs_contracts::clients::SessionId {
        let mut sessions = self.sessions.clone();
        let session = sessions.open();
        sessions.bind(session, SessionAuthority::Read(tree));
        session
    }

    /// The last record appended.
    fn appended(&self) -> u64 {
        self.rec.actor().unwrap().metrics().history.appended
    }
}

/// `path` written whole as `bytes` and closed, its missing parent
/// directories made first.
pub(crate) fn save(session: &TreeSession, path: &str, bytes: &[u8]) {
    let mut guard = session.lock().unwrap();
    let mut dir = String::new();
    for part in path
        .split('/')
        .rev()
        .skip(1)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        if !dir.is_empty() {
            dir.push('/');
        }
        dir.push_str(part);
        if guard.node(&dir).is_err() {
            guard.mkdir(&dir, ATTRS).unwrap();
        }
    }
    let handle = guard.write_open(path, Some(ATTRS)).unwrap();
    guard.truncate(handle, 0).unwrap();
    guard.write(handle, 0, bytes, false).unwrap();
    guard.close(handle).unwrap();
}

fn tree_name(path: &str) -> TreeName {
    TreeName::new(path).unwrap()
}

/// `git` in the state area's store; its stdout, trimmed.
pub(crate) fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .env("GIT_DIR", dir.join("history.git"))
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// A commit C on the root that changes two files' line 2 back from what
/// the agent wrote, as one Apply step (a restore), and the commit before
/// the agent's change. Before it: `a` = a1 A2 a3 a4, `b` = b1 B2; after
/// it: `a` = a1 a2 a3 a4, `b` = b1 b2.
fn two_file_commit(v: &mut Volume) -> CommitId {
    let agent = v.agent();
    save(&agent, "a", b"a1\na2\na3\na4\n");
    save(&agent, "b", b"b1\nb2\n");
    let before = v.head();
    save(&agent, "a", b"a1\nA2\na3\na4\n");
    save(&agent, "b", b"b1\nB2\n");
    let plan = v
        .rec
        .plan_restore(ROOT, &RestoreScope::Whole, before)
        .unwrap();
    assert_eq!(plan.entries().len(), 2, "{plan:?}");
    let source = Source::Restore {
        from: before,
        scope: RestoreScope::Whole,
    };
    assert!(matches!(
        v.apply(ROOT, &plan, &source),
        Applied::Recorded { .. }
    ));
    v.head()
}

/// A revert of `commit` as the service runs one: its plan, the keyed fork
/// at `commit`, the Apply there, every take.
fn revert(v: &mut Volume, commit: CommitId) -> ForkId {
    let plan = v.rec.plan_revert(commit).unwrap();
    let fork = v.fork_at(&format!("revert-{commit}"), commit).unwrap();
    let applied = v.apply(TreeId::from(fork), &plan, &Source::Revert { commit });
    assert!(matches!(applied, Applied::Recorded { .. }));
    v.take_all();
    fork
}

#[test]
fn a_fork_made_at_an_old_commit_keeps_the_agents_later_line() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = Volume::create(dir.path());
    let c = two_file_commit(&mut v);
    let agent = v.agent();
    save(&agent, "a", b"a1\na2\na3\nA4\n");
    let fork = revert(&mut v, c);
    assert_eq!(v.read(ROOT, "a").unwrap(), b"a1\nA2\na3\nA4\n");
    assert_eq!(v.read(ROOT, "b").unwrap(), b"b1\nB2\n");
    let outcome = v.rec.outcome(TreeId::from(fork), c).unwrap();
    assert!(matches!(outcome, ForkOutcome::Landed { .. }), "{outcome:?}");
    // The Apply's commit names its source.
    let log = git(dir.path(), &["log", "--format=%B", "refs/heads/root"]);
    assert!(
        log.contains(&format!("Agentfs-Source: revert {c}")),
        "{log}"
    );
    assert!(log.contains("Restore by "), "{log}");
}

#[test]
fn a_revert_after_cs_line_changed_again_loses_whole() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = Volume::create(dir.path());
    let c = two_file_commit(&mut v);
    let agent = v.agent();
    save(&agent, "a", b"a1\nagain\na3\na4\n");
    let fork = revert(&mut v, c);
    // Neither file changes: the change lost whole.
    assert_eq!(v.read(ROOT, "a").unwrap(), b"a1\nagain\na3\na4\n");
    assert_eq!(v.read(ROOT, "b").unwrap(), b"b1\nb2\n");
    let outcome = v.rec.outcome(TreeId::from(fork), c).unwrap();
    let ForkOutcome::Lost { kept, paths } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(paths, [tree_name("a")]);
    let kept_ref = git(
        dir.path(),
        &["rev-parse", &format!("refs/collisions/root/{kept}")],
    );
    assert_eq!(kept_ref, kept.to_string());
}

#[test]
fn outcome_answers_after_the_fork_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = Volume::create(dir.path());
    let c = two_file_commit(&mut v);
    let fork = revert(&mut v, c);
    let before = v.rec.outcome(TreeId::from(fork), c).unwrap();
    assert!(matches!(before, ForkOutcome::Landed { .. }), "{before:?}");
    let key = ForkKey::parse(&format!("revert-{c}")).unwrap();
    v.trees
        .end_keyed(
            &key,
            IntegratorCap::mint(&Minter::new()).launch(),
            &PodContext::default(),
        )
        .unwrap();
    v.trees.settle(&Nobody).unwrap();
    assert_eq!(
        v.trees.facts(fork).unwrap().phase,
        ForkPhase::Dropped,
        "dropped"
    );
    assert_eq!(v.rec.outcome(TreeId::from(fork), c).unwrap(), before);
    // A rerun under the key answers Ended: its outcome is read, never redone.
    assert_eq!(v.fork_at(&format!("revert-{c}"), c), Err(TreeError::Ended));
}

#[test]
fn create_at_off_the_line_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = Volume::create(dir.path());
    let agent = v.agent();
    save(&agent, "a", b"one\n");
    // A fork's own commit is not on the root's line.
    let settings = ForkSettings {
        landing: Landing::Automatic,
    };
    let cap = LaunchCap::mint(
        &Minter::new(),
        LauncherId::parse("cli").unwrap(),
        LaunchScope::Root,
    );
    let other = v
        .trees
        .create(ROOT, None, settings, &cap, &PodContext::default())
        .unwrap();
    let writer = v.client(TreeId::from(other), "cli", "w");
    save(&writer, "a", b"fork\n");
    let own = v.rec.head_commit(TreeId::from(other)).unwrap();
    let appended = v.appended();
    assert_eq!(v.fork_at("revert-x", own), Err(TreeError::NotOnLine(own)));
    assert_eq!(v.appended(), appended, "nothing appended");
    // No fork number was taken: the next fork's is the next record's.
    let next = v
        .trees
        .create(ROOT, None, settings, &cap, &PodContext::default())
        .unwrap();
    assert_eq!(next.0, appended + 1);
}

/// A new fork's tree holds no git lock: neither a fork made at the head
/// nor one made at a commit holding `.git/index.lock`. Its branch is one
/// agentfs commit removing it.
#[test]
fn a_new_fork_copies_no_lock_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = Volume::create(dir.path());
    let agent = v.agent();
    save(&agent, "r/.git/HEAD", b"ref: refs/heads/main\n");
    save(&agent, "r/.git/index.lock", b"lock\n");
    let base = v.head();
    let settings = ForkSettings {
        landing: Landing::Automatic,
    };
    let cap = LaunchCap::mint(
        &Minter::new(),
        LauncherId::parse("cli").unwrap(),
        LaunchScope::Root,
    );
    let plain = v
        .trees
        .create(ROOT, None, settings, &cap, &PodContext::default())
        .unwrap();
    save(&agent, "later", b"later\n");
    let at = v.fork_at("revert-lock", base).unwrap();
    for fork in [plain, at] {
        let tree = TreeId::from(fork);
        assert_eq!(
            v.read(tree, "r/.git/HEAD").unwrap(),
            b"ref: refs/heads/main\n"
        );
        assert_eq!(v.read(tree, "r/.git/index.lock"), None, "{tree}");
        let head = v.rec.head_commit(tree).unwrap();
        let parent = git(dir.path(), &["rev-parse", &format!("{head}^")]);
        assert_eq!(parent, base.to_string(), "{tree}: one commit on its start");
        let subject = git(dir.path(), &["log", "-1", "--format=%s", &head.to_string()]);
        assert_eq!(subject, "Sync");
    }
    // The root keeps its lock.
    assert_eq!(v.read(ROOT, "r/.git/index.lock").unwrap(), b"lock\n");
    // A start holding a lock is still the fork's start; a sync of the
    // root's later lines moves it past (R18: no Apply over a sync).
    let at = TreeId::from(at);
    assert!(v.rec.at_start(at, base).unwrap());
    save(&agent, "later", b"later again\n");
    v.take_all();
    assert_eq!(v.read(at, "later").unwrap(), b"later again\n");
    assert!(!v.rec.at_start(at, base).unwrap());
}

/// The files of a commit's layout, as `git ls-tree -r` lists them: every
/// entry under `files/`, `keyed-files/` and `dirs/`.
fn layout(dir: &Path, commit: CommitId) -> Vec<String> {
    git(dir, &["ls-tree", "-r", &commit.to_string()])
        .lines()
        .filter(|line| {
            let path = line.split('\t').nth(1).unwrap_or("");
            ["files/", "keyed-files/", "dirs/"]
                .iter()
                .any(|top| path.starts_with(top))
        })
        .map(str::to_owned)
        .collect()
}

/// A restore never writes a nested repository's lock from its commit, nor
/// removes one the head holds: a lock is git's own, from a call in flight
/// (the owner's lock rule, as at a fork's start).
#[test]
fn restore_leaves_nested_locks_out() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = Volume::create(dir.path());
    let agent = v.agent();
    save(&agent, "r/.git/HEAD", b"ref: refs/heads/main\n");
    save(&agent, "r/.git/objects/ab/cdef", b"object\n");
    save(&agent, "r/.git/refs/heads/main", b"0000\n");
    save(&agent, "r/.git/index.lock", b"lock\n");
    save(&agent, "r/f", b"one\n");
    let c = v.head();
    let PathStep::Done(()) = agent.lock().unwrap().unlink("r/.git/index.lock").unwrap() else {
        panic!("waited");
    };
    save(&agent, "r/.git/refs/heads/main.lock", b"now\n");
    save(&agent, "r/f", b"two\n");
    let plan = v.rec.plan_restore(ROOT, &RestoreScope::Whole, c).unwrap();
    let source = Source::Restore {
        from: c,
        scope: RestoreScope::Whole,
    };
    assert!(matches!(
        v.apply(ROOT, &plan, &source),
        Applied::Recorded { .. }
    ));
    assert_eq!(v.read(ROOT, "r/f").unwrap(), b"one\n");
    assert_eq!(
        v.read(ROOT, "r/.git/index.lock"),
        None,
        "not written from C"
    );
    assert_eq!(
        v.read(ROOT, "r/.git/refs/heads/main.lock").unwrap(),
        b"now\n",
        "the head's lock kept"
    );
}

#[test]
fn restore_whole_equals_the_commit_read_by_git() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = Volume::create(dir.path());
    let agent = v.agent();
    agent.lock().unwrap().mkdir("d", ATTRS).unwrap();
    save(&agent, "d/f", b"one\ntwo\n");
    agent
        .lock()
        .unwrap()
        .symlink("l", "d/f", FileOwner { uid: 0, gid: 0 })
        .unwrap();
    save(&agent, "r/.git/HEAD", b"ref: refs/heads/main\n");
    save(&agent, "r/.git/objects/ab/cdef", b"object\n");
    let c = v.head();
    save(&agent, "d/f", b"one\nchanged\n");
    let PathStep::Done(()) = agent.lock().unwrap().unlink("l").unwrap() else {
        panic!("waited");
    };
    save(&agent, "r/.git/HEAD", b"ref: refs/heads/other\n");
    save(&agent, "r/.git/objects/12/3456", b"gained\n");
    let plan = v.rec.plan_restore(ROOT, &RestoreScope::Whole, c).unwrap();
    let source = Source::Restore {
        from: c,
        scope: RestoreScope::Whole,
    };
    assert!(matches!(
        v.apply(ROOT, &plan, &source),
        Applied::Recorded { .. }
    ));
    assert_eq!(layout(dir.path(), v.head()), layout(dir.path(), c));
    assert_eq!(v.read(ROOT, "l").unwrap(), b"d/f");
    assert_eq!(v.read(ROOT, "r/.git/objects/12/3456"), None);
    let subject = git(dir.path(), &["log", "-1", "--format=%s", "refs/heads/root"]);
    assert!(subject.starts_with("Restore by "), "{subject}");
}

#[test]
fn restore_removes_entries_the_commit_lacks() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = Volume::create(dir.path());
    let agent = v.agent();
    save(&agent, "keep", b"keep\n");
    let c = v.head();
    agent.lock().unwrap().mkdir("e", ATTRS).unwrap();
    save(&agent, "e/extra", b"extra\n");
    save(&agent, "extra", b"extra\n");
    let plan = v.rec.plan_restore(ROOT, &RestoreScope::Whole, c).unwrap();
    assert_eq!(
        plan.entries(),
        [
            ApplyEntry::Remove {
                path: tree_name("e/extra")
            },
            ApplyEntry::Remove {
                path: tree_name("e")
            },
            ApplyEntry::Remove {
                path: tree_name("extra")
            },
        ]
    );
    let source = Source::Restore {
        from: c,
        scope: RestoreScope::Whole,
    };
    assert!(matches!(
        v.apply(ROOT, &plan, &source),
        Applied::Recorded { .. }
    ));
    assert_eq!(layout(dir.path(), v.head()), layout(dir.path(), c));
    assert_eq!(v.read(ROOT, "extra"), None);
}

#[test]
fn an_apply_already_matching_records_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = Volume::create(dir.path());
    let agent = v.agent();
    save(&agent, "f", b"one\n");
    let c = v.head();
    save(&agent, "f", b"two\n");
    let plan = v
        .rec
        .plan_restore(ROOT, &RestoreScope::Under(tree_name("f")), c)
        .unwrap();
    let source = Source::Restore {
        from: c,
        scope: RestoreScope::Under(tree_name("f")),
    };
    assert!(matches!(
        v.apply(ROOT, &plan, &source),
        Applied::Recorded { .. }
    ));
    let appended = v.appended();
    assert_eq!(v.apply(ROOT, &plan, &source), Applied::Unchanged);
    assert_eq!(v.appended(), appended, "nothing appended");
    // Planned again, the plan is empty.
    let again = v
        .rec
        .plan_restore(ROOT, &RestoreScope::Under(tree_name("f")), c)
        .unwrap();
    assert!(again.is_empty(), "{again:?}");
}

/// Each refusal of a plan, with nothing appended.
#[test]
fn each_refusal_records_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = Volume::create(dir.path());
    let root_commit = v.head();
    let agent = v.agent();
    save(&agent, "f", b"one\n");
    save(&agent, "r/.git/HEAD", b"ref: refs/heads/main\n");
    save(&agent, "r/.git/objects/ab/cdef", b"object\n");
    let objects = v.head();
    let settings = ForkSettings {
        landing: Landing::Automatic,
    };
    let cap = LaunchCap::mint(
        &Minter::new(),
        LauncherId::parse("cli").unwrap(),
        LaunchScope::Root,
    );
    let other = v
        .trees
        .create(ROOT, None, settings, &cap, &PodContext::default())
        .unwrap();
    let writer = v.client(TreeId::from(other), "cli", "w");
    save(&writer, "f", b"fork\n");
    let own = v.rec.head_commit(TreeId::from(other)).unwrap();
    // A landing that lost whole is a merge that changes no entry.
    save(&agent, "g", b"line\n");
    let g = v.client(TreeId::from(other), "cli", "w2");
    v.take_all();
    save(&g, "g", b"fork's\n");
    save(&agent, "g", b"root's\n");
    v.take_all();
    let lost_merge = v.head();
    let appended = v.appended();
    assert_eq!(
        refused(v.rec.resolve("no-such-rev")),
        PlanRefusal::UnknownCommit("no-such-rev".to_owned())
    );
    assert_eq!(refused(v.rec.plan_revert(own)), PlanRefusal::NotOnLine(own));
    assert_eq!(
        refused(v.rec.plan_restore(ROOT, &RestoreScope::Whole, own)),
        PlanRefusal::NotOnLine(own)
    );
    assert_eq!(
        refused(v.rec.plan_revert(root_commit)),
        PlanRefusal::RootCommit
    );
    assert_eq!(
        refused(
            v.rec
                .plan_restore(ROOT, &RestoreScope::Under(tree_name("nothing")), objects)
        ),
        PlanRefusal::NothingAt(tree_name("nothing"))
    );
    assert_eq!(
        refused(v.rec.plan_revert(objects)),
        PlanRefusal::NestedObjects(tree_name("r/.git/objects/ab/cdef"))
    );
    assert_eq!(
        refused(v.rec.plan_revert(lost_merge)),
        PlanRefusal::RevertsNothing
    );
    assert_eq!(v.appended(), appended, "nothing appended");
}

/// A plan's refusal.
fn refused<T: std::fmt::Debug>(result: Result<T, PlanError>) -> PlanRefusal {
    match result {
        Err(PlanError::Refused(refusal)) => refusal,
        other => panic!("not refused: {other:?}"),
    }
}

/// A path the operator's rules keep untracked, read when the volume opens.
#[test]
fn a_restore_of_an_untracked_path_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let git_dir = dir.path().join("history.git");
    {
        let v = Volume::create(dir.path());
        drop(v);
    }
    std::fs::create_dir_all(git_dir.join("info")).unwrap();
    std::fs::write(git_dir.join("info/exclude"), "*.tmp\n").unwrap();
    let rec = Recording::open(dir.path(), &PodContext::default()).unwrap();
    let sessions = Sessions::new(Arc::clone(&rec));
    let trees = TreesService::restore(TreeStore::new(Arc::clone(&rec)), Events).unwrap();
    let mut v = Volume {
        rec,
        sessions,
        trees,
        ordinal: 0,
    };
    let agent = v.agent();
    save(&agent, "f", b"one\n");
    let c = v.head();
    let appended = v.appended();
    assert_eq!(
        refused(
            v.rec
                .plan_restore(ROOT, &RestoreScope::Under(tree_name("x.tmp")), c)
        ),
        PlanRefusal::Untracked(tree_name("x.tmp"))
    );
    assert_eq!(v.appended(), appended, "nothing appended");
}

/// A fork made at a commit, holding a lock at its start, and an Apply on it
/// are replayed at the next open as the call path applied them: a kill
/// leaves both in the journal, and the reopened volume reads and lands them.
#[test]
fn a_fork_start_and_an_apply_replay_after_a_kill() {
    let dir = tempfile::tempdir().unwrap();
    let (c, fork) = {
        let mut v = Volume::create(dir.path());
        let agent = v.agent();
        save(&agent, "r/.git/HEAD", b"ref: refs/heads/main\n");
        save(&agent, "r/.git/index.lock", b"lock\n");
        let c = two_file_commit(&mut v);
        save(&agent, "a", b"a1\na2\na3\nA4\n");
        let plan = v.rec.plan_revert(c).unwrap();
        let fork = v.fork_at(&format!("revert-{c}"), c).unwrap();
        let applied = v.apply(TreeId::from(fork), &plan, &Source::Revert { commit: c });
        assert!(matches!(applied, Applied::Recorded { .. }));
        v.rec.kill();
        (c, fork)
    };
    trees::wait_for_lease(dir.path());
    let rec = Recording::open(dir.path(), &PodContext::default()).unwrap();
    let sessions = Sessions::new(Arc::clone(&rec));
    let trees = TreesService::restore(TreeStore::new(Arc::clone(&rec)), Events).unwrap();
    let v = Volume {
        rec,
        sessions,
        trees,
        ordinal: 0,
    };
    let tree = TreeId::from(fork);
    assert_eq!(v.read(tree, "a").unwrap(), b"a1\nA2\na3\na4\n");
    assert_eq!(v.read(tree, "b").unwrap(), b"b1\nB2\n");
    v.take_all();
    assert_eq!(v.read(ROOT, "a").unwrap(), b"a1\nA2\na3\nA4\n");
    assert_eq!(v.read(ROOT, "r/.git/index.lock").unwrap(), b"lock\n");
    let outcome = v.rec.outcome(tree, c).unwrap();
    assert!(matches!(outcome, ForkOutcome::Landed { .. }), "{outcome:?}");
    assert_eq!(v.read(tree, "r/.git/index.lock"), None);
}

/// R18's equivalence: a fork made at an old commit B and saved decides as a
/// fork made when the head was B whose sync was not taken before its save,
/// both when it lands beside the root's later line and when it loses to it.
#[test]
fn r18_a_fork_made_at_b_decides_as_one_made_when_the_head_was_b() {
    for (root_line, expect_lost) in [
        (b"a1\na2\na3\nROOT\n", false),
        (b"a1\nROOT\na3\na4\n", true),
    ] {
        let mut results = Vec::new();
        for at_b in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut v = Volume::create(dir.path());
            let agent = v.agent();
            save(&agent, "a", b"a1\na2\na3\na4\n");
            let b = v.head();
            let fork = if at_b {
                save(&agent, "a", root_line);
                v.fork_at("r18", b).unwrap()
            } else {
                // A plain fork, made while the head was B.
                let cap = LaunchCap::mint(
                    &Minter::new(),
                    LauncherId::parse("cli").unwrap(),
                    LaunchScope::Root,
                );
                let settings = ForkSettings {
                    landing: Landing::Automatic,
                };
                let fork = v
                    .trees
                    .create(ROOT, None, settings, &cap, &PodContext::default())
                    .unwrap();
                save(&agent, "a", root_line);
                fork
            };
            let tree = TreeId::from(fork);
            assert_eq!(
                v.read(tree, "a").unwrap(),
                b"a1\na2\na3\na4\n",
                "at_b={at_b}"
            );
            let writer = v.client(tree, IntegratorCap::LAUNCHER, "w");
            save(&writer, "a", b"a1\nFORK\na3\na4\n");
            v.take_all();
            let outcome = v.rec.outcome(tree, b).unwrap();
            let lost = match outcome {
                ForkOutcome::Lost { paths, .. } => Some(paths),
                ForkOutcome::Landed { .. } => None,
                other => panic!("{other:?}"),
            };
            assert_eq!(lost.is_some(), expect_lost, "at_b={at_b}");
            results.push((v.read(ROOT, "a").unwrap(), lost));
        }
        assert_eq!(results[0], results[1]);
    }
}

/// The operator's rules that make `*.db*` a SQLite group's members.
const DB_RULES: &str = "*.db* agentfs.commit=fsync agentfs.group=sqlite\n";

/// A volume whose rules make `*.db*` a database group, read at its open.
fn db_volume(dir: &Path) -> Volume {
    drop(Volume::create(dir));
    let info = dir.join("history.git/info");
    std::fs::create_dir_all(&info).unwrap();
    std::fs::write(info.join("attributes"), DB_RULES).unwrap();
    let rec = Recording::open(dir, &PodContext::default()).unwrap();
    let sessions = Sessions::new(Arc::clone(&rec));
    let trees = TreesService::restore(TreeStore::new(Arc::clone(&rec)), Events).unwrap();
    Volume {
        rec,
        sessions,
        trees,
        ordinal: 0,
    }
}

fn owner() -> FileOwner {
    FileOwner {
        uid: rustix::process::getuid().as_raw(),
        gid: rustix::process::getgid().as_raw(),
    }
}

/// Member `path` of `session`'s tree written whole as `bytes` in the
/// tree's untracked area, with the calls a view reports around SQLite's,
/// and synced: one point, before the sync returns.
fn put_member(session: &TreeSession, path: &str, bytes: &[u8]) {
    use std::os::unix::fs::FileExt;
    let area = session.untracked_area().unwrap().path().join(path);
    let call = || {
        session
            .member(agentfs_engine::session::MemberAt::Name(path))
            .unwrap()
    };
    let handle = if area.exists() {
        call().opened().unwrap()
    } else {
        call().create(0o644, owner()).unwrap().1
    };
    call().truncating(handle, 0).unwrap();
    let file = std::fs::OpenOptions::new().write(true).open(&area).unwrap();
    file.set_len(0).unwrap();
    call().truncated(handle, 0).unwrap();
    call().writing(handle, 0..bytes.len() as u64).unwrap();
    file.write_all_at(bytes, 0).unwrap();
    call().wrote(handle, false).unwrap();
    call().synced(handle).unwrap();
    call().closed(handle).unwrap();
}

/// Member `path` of `tree` as its untracked area holds it.
fn area_member(v: &mut Volume, tree: TreeId, path: &str) -> Option<Vec<u8>> {
    let session = v.client(tree, "cli", "reader");
    let area = session.untracked_area().unwrap().path().join(path);
    std::fs::read(area).ok()
}

/// A SQLite database (`journal_mode=DELETE`, one file) at `file`, with
/// `rows` more rows of 3000 random bytes each: its bytes.
fn sqlite(file: &Path, rows: usize) -> Vec<u8> {
    let script = "import sqlite3, sys\n\
        c = sqlite3.connect(sys.argv[1])\n\
        c.execute('pragma journal_mode=delete')\n\
        c.execute('create table if not exists t(x)')\n\
        c.executemany('insert into t values(randomblob(3000))', [()] * int(sys.argv[2]))\n\
        c.commit()\n\
        c.close()\n";
    let status = Command::new("python3")
        .args(["-c", script])
        .arg(file)
        .arg(rows.to_string())
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::read(file).unwrap()
}

/// `bytes` as a SQLite database: its `integrity_check` answer and its rows.
fn sqlite_check(bytes: &[u8]) -> (String, u64) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("check.db");
    std::fs::write(&file, bytes).unwrap();
    let script = "import sqlite3, sys\n\
        c = sqlite3.connect(sys.argv[1])\n\
        print(c.execute('pragma integrity_check').fetchone()[0])\n\
        print(c.execute('select count(*) from t').fetchone()[0])\n";
    let output = Command::new("python3")
        .args(["-c", script])
        .arg(&file)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    let mut lines = text.lines();
    let check = lines.next().unwrap().to_owned();
    let rows = lines.next().unwrap().parse().unwrap();
    (check, rows)
}

/// A SQLite database restored whole to an earlier point of the root's
/// line: one Apply step, its plan one `Group` entry; the untracked area
/// and history's head hold the point's bytes, which pass
/// `integrity_check` with the point's rows. Planned again, the group
/// already matches.
#[test]
fn a_group_restored_to_a_point_passes_integrity_check() {
    let dir = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let db = scratch.path().join("state.db");
    let mut v = db_volume(dir.path());
    let agent = v.agent();
    let first = sqlite(&db, 10);
    put_member(&agent, "state.db", &first);
    save(&agent, "notes", b"one\n");
    let point = v.head();
    let later = sqlite(&db, 200);
    assert!(later != first);
    put_member(&agent, "state.db", &later);
    let plan = v
        .rec
        .plan_restore(ROOT, &RestoreScope::Under(tree_name("state.db")), point)
        .unwrap();
    assert_eq!(
        plan.entries(),
        [ApplyEntry::Group {
            group: tree_name("state.db"),
            point,
        }]
    );
    let source = Source::Restore {
        from: point,
        scope: RestoreScope::Under(tree_name("state.db")),
    };
    assert!(matches!(
        v.apply(ROOT, &plan, &source),
        Applied::Recorded { .. }
    ));
    let restored = area_member(&mut v, ROOT, "state.db").unwrap();
    assert!(
        restored == first,
        "the area: {} bytes, the point's {}",
        restored.len(),
        first.len()
    );
    assert_eq!(sqlite_check(&restored), ("ok".to_owned(), 10));
    // History trails the call: the Apply step is built on the builder's
    // thread, so the ref is read once `head` has waited for it.
    let head = v.head();
    assert_eq!(
        git(dir.path(), &["rev-parse", "refs/heads/root"]),
        head.to_string()
    );
    let subject = git(dir.path(), &["log", "-1", "--format=%s", "refs/heads/root"]);
    assert!(subject.starts_with("Restore by "), "{subject}");
    // History's head holds the point's bytes: planned again, nothing.
    let again = v
        .rec
        .plan_restore(ROOT, &RestoreScope::Whole, point)
        .unwrap();
    assert!(again.is_empty(), "{again:?}");
    // And a reopen lays nothing else out: the area keeps them.
    v.rec.kill();
    drop((agent, v));
    trees::wait_for_lease(dir.path());
    let rec = Recording::open(dir.path(), &PodContext::default()).unwrap();
    let sessions = Sessions::new(Arc::clone(&rec));
    let trees = TreesService::restore(TreeStore::new(Arc::clone(&rec)), Events).unwrap();
    let mut v = Volume {
        rec,
        sessions,
        trees,
        ordinal: 0,
    };
    assert!(area_member(&mut v, ROOT, "state.db").unwrap() == first);
}

/// A stop after a group restore's Apply step is recorded and before its
/// group is laid out (the failpoint, then a kill): the next open lays the
/// group out from history, and it passes `integrity_check` at the point.
#[cfg(feature = "failpoints")]
#[test]
fn a_group_restore_stopped_before_its_layout_is_laid_out_at_the_next_open() {
    let dir = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let db = scratch.path().join("state.db");
    let mut v = db_volume(dir.path());
    let agent = v.agent();
    let first = sqlite(&db, 10);
    put_member(&agent, "state.db", &first);
    let point = v.head();
    let later = sqlite(&db, 200);
    put_member(&agent, "state.db", &later);
    let scope = RestoreScope::Under(tree_name("state.db"));
    let plan = v.rec.plan_restore(ROOT, &scope, point).unwrap();
    let source = Source::Restore { from: point, scope };
    let session = v.client(ROOT, IntegratorCap::LAUNCHER, "integrator");
    {
        let _guard = agentfs_failpoints::configure("tree.apply_before_lay=error").unwrap();
        assert!(session.lock().unwrap().apply(&plan, &source).is_err());
    }
    assert!(area_member(&mut v, ROOT, "state.db").unwrap() == later);
    v.rec.kill();
    drop((agent, session, v));
    trees::wait_for_lease(dir.path());
    let rec = Recording::open(dir.path(), &PodContext::default()).unwrap();
    let sessions = Sessions::new(Arc::clone(&rec));
    let trees = TreesService::restore(TreeStore::new(Arc::clone(&rec)), Events).unwrap();
    let mut v = Volume {
        rec,
        sessions,
        trees,
        ordinal: 0,
    };
    let restored = area_member(&mut v, ROOT, "state.db").unwrap();
    assert!(restored == first, "{} bytes", restored.len());
    assert_eq!(sqlite_check(&restored), ("ok".to_owned(), 10));
}

/// A group restore while a member is open for writing is refused `Busy`
/// and records nothing; once the member is closed it is recorded.
#[test]
fn a_group_restore_with_a_member_write_open_is_busy() {
    let dir = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let db = scratch.path().join("state.db");
    let mut v = db_volume(dir.path());
    let agent = v.agent();
    let first = sqlite(&db, 10);
    put_member(&agent, "state.db", &first);
    let point = v.head();
    put_member(&agent, "state.db", &sqlite(&db, 200));
    let scope = RestoreScope::Under(tree_name("state.db"));
    let plan = v.rec.plan_restore(ROOT, &scope, point).unwrap();
    let source = Source::Restore { from: point, scope };
    let handle = agent
        .member(agentfs_engine::session::MemberAt::Name("state.db"))
        .unwrap()
        .opened()
        .unwrap();
    let appended = v.appended();
    let session = v.client(ROOT, IntegratorCap::LAUNCHER, "integrator");
    let refused = session.lock().unwrap().apply(&plan, &source);
    assert!(
        matches!(refused, Err(agentfs_engine::tree_actor::Error::Busy)),
        "{refused:?}"
    );
    assert_eq!(v.appended(), appended, "nothing recorded");
    agent
        .member(agentfs_engine::session::MemberAt::Name("state.db"))
        .unwrap()
        .closed(handle)
        .unwrap();
    assert!(matches!(
        v.apply(ROOT, &plan, &source),
        Applied::Recorded { .. }
    ));
    assert!(area_member(&mut v, ROOT, "state.db").unwrap() == first);
}

/// A revert of a point is one `Group` entry at the point's parent, written
/// on a keyed fork made at the point and judged whole: it lands while the
/// root's database is still the point's, and loses whole, kept under
/// `refs/collisions/root/`, once a later point changed it.
#[test]
fn a_group_revert_is_judged_whole() {
    for later_point in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let db = scratch.path().join("state.db");
        let mut v = db_volume(dir.path());
        let agent = v.agent();
        let first = sqlite(&db, 5);
        put_member(&agent, "state.db", &first);
        let second = sqlite(&db, 50);
        put_member(&agent, "state.db", &second);
        let c = v.head();
        let third = sqlite(&db, 100);
        if later_point {
            put_member(&agent, "state.db", &third);
        }
        let plan = v.rec.plan_revert(c).unwrap();
        let parent: CommitId = git(dir.path(), &["rev-parse", &format!("{c}^")])
            .parse()
            .unwrap();
        assert_eq!(
            plan.entries(),
            [ApplyEntry::Group {
                group: tree_name("state.db"),
                point: parent,
            }]
        );
        let fork = revert(&mut v, c);
        let outcome = v.rec.outcome(TreeId::from(fork), c).unwrap();
        let root_db = area_member(&mut v, ROOT, "state.db").unwrap();
        if later_point {
            assert!(matches!(outcome, ForkOutcome::Lost { .. }), "{outcome:?}");
            assert!(root_db == third, "the root's later point stays whole");
            assert_ne!(
                git(dir.path(), &["for-each-ref", "refs/collisions/root/"]),
                ""
            );
        } else {
            assert!(matches!(outcome, ForkOutcome::Landed { .. }), "{outcome:?}");
            assert!(root_db == first, "the point's parent, whole");
            assert_eq!(sqlite_check(&root_db), ("ok".to_owned(), 5));
        }
    }
}

/// A restore to a point before the database was made removes its group
/// whole: every member gone from the tree and its untracked area, beside
/// the file the point holds.
#[test]
fn a_group_its_point_lacks_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let mut v = db_volume(dir.path());
    let agent = v.agent();
    save(&agent, "notes", b"one\n");
    let point = v.head();
    put_member(&agent, "state.db", &sqlite(&scratch.path().join("a.db"), 3));
    let plan = v
        .rec
        .plan_restore(ROOT, &RestoreScope::Whole, point)
        .unwrap();
    assert_eq!(
        plan.entries(),
        [ApplyEntry::Group {
            group: tree_name("state.db"),
            point,
        }]
    );
    let source = Source::Restore {
        from: point,
        scope: RestoreScope::Whole,
    };
    assert!(matches!(
        v.apply(ROOT, &plan, &source),
        Applied::Recorded { .. }
    ));
    assert_eq!(area_member(&mut v, ROOT, "state.db"), None);
    assert_eq!(layout(dir.path(), v.head()), layout(dir.path(), point));
    assert!(
        v.rec
            .plan_restore(ROOT, &RestoreScope::Whole, point)
            .unwrap()
            .is_empty()
    );
}
