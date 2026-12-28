//! Rule L on real git: `HomeLease` over `GitProgram`, each node a state
//! area and a kept repository of its own, against a `TestHome` that pauses,
//! loses replies and holds stale locks.

use std::path::Path;
use std::sync::Arc;

use agentfs_contracts::audit::UnixNanos;
use agentfs_contracts::caps::{Minter, PublishCap, TakeGrant};
use agentfs_contracts::name::{Label, RemoteName, VolumeName};
use agentfs_contracts::phase::{
    Phase, PhaseRecord, PhaseStamp, PhaseStore, Recorded, StoreError, Writer,
};
use agentfs_contracts::remote::AlarmLabel;
use agentfs_contracts::replication::line::PendingLine;
use agentfs_contracts::replication::{
    BuiltPoint, Carried, CarriedRef, CommitId, CredentialFiles, Prefix, RemoteSpec, StepWriter,
};
use agentfs_contracts::volume::{VolumeId, VolumeIdentity};
use agentfs_replication::{CreateRefused, HomeLease, Judged, Landed, WriteResult};
use agentfs_test_home::{TestHome, git};
use agentfs_transport::program::GitProgram;
use agentfs_transport::stop::PushStop;

/// The test's own minter: a test is its own composition root.
#[allow(
    clippy::disallowed_methods,
    reason = "a test is its own composition root"
)]
fn minter() -> Minter {
    Minter::new()
}

fn label(text: &str) -> Label {
    Label::parse(text).unwrap()
}

fn identity() -> VolumeIdentity {
    VolumeIdentity {
        name: VolumeName::parse("vol").unwrap(),
        id: VolumeId(uuid::Uuid::from_u128(7)),
    }
}

fn prefix() -> Prefix {
    Prefix::of(&identity().name)
}

fn line_ref() -> String {
    prefix().line().as_str().to_owned()
}

fn root_ref() -> String {
    prefix().carried(CarriedRef::Root).as_str().to_owned()
}

fn tips(root: CommitId) -> Carried {
    Carried {
        at: BuiltPoint(1),
        root,
        collisions: Vec::new(),
        rows: Vec::new(),
        verify: None,
        evidence: None,
    }
}

/// A phase record in memory: the only way to a [`Recorded`].
#[derive(Default)]
struct Memory(Option<PhaseRecord>);

impl PhaseStore for Memory {
    type Lock = ();

    fn read(&self) -> Result<Option<PhaseRecord>, StoreError> {
        Ok(self.0.clone())
    }

    fn write(&mut self, phase: Phase, by: Writer, (): &()) -> Result<PhaseRecord, StoreError> {
        let stamp = PhaseStamp {
            at: UnixNanos(1),
            node: label("node"),
            pid: 1,
            by,
        };
        let record = PhaseRecord {
            version: PhaseRecord::VERSION,
            volume: identity().id,
            phase,
            created: stamp.clone(),
            changed: stamp,
        };
        self.0 = Some(record.clone());
        Ok(record)
    }
}

fn recorded(pending: PendingLine) -> Recorded<PendingLine> {
    let phase = Phase::Serving {
        hold: label("pod"),
        line: pending.value,
        pending: Some(pending.value),
    };
    Memory::default().record(phase, pending, &()).unwrap()
}

/// One node: its state area, its kept repository, and its lease as `hold`.
struct Node {
    dir: tempfile::TempDir,
    lease: HomeLease<GitProgram>,
}

impl Node {
    fn new(url: &str, hold: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "--quiet", "--bare", "state"]).unwrap();
        let lease = Self::bound(dir.path(), url, hold);
        Self { dir, lease }
    }

    /// The node after a restart: its repositories as they are, bound again.
    fn restarted(self, url: &str) -> Self {
        let Self { dir, lease } = self;
        let hold = lease.hold().as_str().to_owned();
        drop(lease);
        let lease = Self::bound(dir.path(), url, &hold);
        Self { dir, lease }
    }

    fn bound(dir: &Path, url: &str, hold: &str) -> HomeLease<GitProgram> {
        let spec = RemoteSpec {
            name: RemoteName::parse("home").unwrap(),
            push_url: url.to_owned(),
            published: None,
            branch: None,
            push_interval: None,
            max_blob: None,
            max_push: None,
            files: CredentialFiles::default(),
            proxy: None,
        };
        let program = GitProgram::bind(
            &spec,
            &dir.join("remotes/home.git"),
            &dir.join("state"),
            Arc::new(PushStop::default()),
        )
        .unwrap();
        HomeLease::new(program, identity(), label(hold))
    }

    fn state(&self) -> std::path::PathBuf {
        self.dir.path().join("state")
    }

    fn kept(&self) -> std::path::PathBuf {
        self.dir.path().join("remotes/home.git")
    }

    /// A commit in the state area, with a file of its own, after `parents`.
    fn commit(&self, parents: &[CommitId], text: &str) -> CommitId {
        commit_in(&self.state(), parents, text)
    }

    /// Whether the state area holds `commit`.
    fn holds(&self, commit: CommitId) -> bool {
        git(
            &self.state(),
            &["cat-file", "-e", &format!("{commit}^{{commit}}")],
        )
        .is_ok()
    }

    /// The line read and taken under an attached grant for this hold.
    fn take(&mut self) -> Landed {
        let seen = self.lease.read().unwrap().unwrap();
        let grant = TakeGrant::attached(&PublishCap::mint(&minter()), self.lease.hold().clone());
        let take = recorded(self.lease.prepare_take(&seen, &grant).unwrap());
        landed(self.lease.send(&take))
    }

    /// This hold's stage of `root` after `from`, recorded.
    fn stage(&mut self, from: &Landed, root: CommitId) -> Recorded<PendingLine> {
        recorded(self.lease.prepare_stage(from, &tips(root)).unwrap())
    }
}

/// A commit in the repository at `dir`, its tree one file of `text`.
fn commit_in(dir: &Path, parents: &[CommitId], text: &str) -> CommitId {
    let blob = {
        let mut cmd = agentfs_test_home::git_command(dir);
        let mut child = cmd
            .args(["hash-object", "-w", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(child.stdin.as_mut().unwrap(), text.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let tree = {
        let mut child = agentfs_test_home::git_command(dir)
            .args(["mktree"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(
            child.stdin.as_mut().unwrap(),
            format!("100644 blob {blob}\tfile\n").as_bytes(),
        )
        .unwrap();
        let out = child.wait_with_output().unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let mut args = vec!["commit-tree".to_owned(), tree];
    for parent in parents {
        args.push("-p".into());
        args.push(parent.to_string());
    }
    args.push("-m".into());
    args.push(text.into());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    git(dir, &args).unwrap().parse().unwrap()
}

fn landed(result: WriteResult) -> Landed {
    match result {
        WriteResult::Landed { line, .. } => line,
        WriteResult::JudgeNext { label, message } => panic!("not landed: {label}: {message}"),
    }
}

/// The home's value of `name`.
fn on_home(home: &TestHome, name: &str) -> Option<String> {
    home.refs().unwrap().get(name).cloned()
}

/// A home made by A, whose line A took: A, its take, and its root.
fn taken(home: &TestHome) -> (Node, Landed, CommitId) {
    let mut a = Node::new(&home.url(), "pod-a");
    let root = a.commit(&[], "r0");
    a.lease.create(&tips(root)).unwrap();
    let took = a.take();
    (a, took, root)
}

/// A's stage waits in `pre-receive` while B takes the line: A's stage is
/// refused inside the home's ref transaction, and the home keeps B's line
/// and the root as it was (F1, D1). Mutation: send a stage without `line` →
/// red.
#[test]
fn stale_writer_refused_while_paused() {
    let home = TestHome::new().unwrap();
    let (mut a, took, r0) = taken(&home);
    let r1 = a.commit(&[r0], "r1");
    let stage = a.stage(&took, r1);
    let pause = home.pause_in_pre_receive().unwrap();
    let sending = std::thread::spawn(move || {
        let result = a.lease.send(&stage);
        (a, stage, result)
    });
    pause.arrived().unwrap();
    let mut b = Node::new(&home.url(), "pod-b");
    let b_took = b.take();
    pause.release().unwrap();
    let (mut a, stage, result) = sending.join().unwrap();
    assert!(
        matches!(
            result,
            WriteResult::JudgeNext {
                label: AlarmLabel::SwapLost,
                ..
            }
        ),
        "{result:?}"
    );
    assert_eq!(on_home(&home, &root_ref()), Some(r0.to_string()));
    assert_eq!(
        on_home(&home, &line_ref()),
        Some(b_took.value().to_string())
    );
    assert_eq!(
        a.lease.judge(&stage).unwrap(),
        Judged::Overtaken {
            by: Some(label("pod-b"))
        }
    );
}

/// The client is killed after the home applied its stage: the send reports
/// no landing, the same pending sent again lands without moving `line`
/// twice, and a read of `line` judges it landed (F10). Mutation: build a
/// new pending for the second send → red.
#[test]
fn lost_reply_sent_again() {
    let home = TestHome::new().unwrap();
    let (mut a, took, r0) = taken(&home);
    let r1 = a.commit(&[r0], "r1");
    let stage = a.stage(&took, r1);
    home.kill_client_keep_server().unwrap();
    let first = a.lease.send(&stage);
    assert!(matches!(first, WriteResult::JudgeNext { .. }), "{first:?}");
    let value = stage.get().value.to_string();
    assert_eq!(on_home(&home, &line_ref()), Some(value.clone()));
    let again = landed(a.lease.send(&stage));
    assert_eq!(again.value(), &stage.get().value);
    assert!(matches!(a.lease.judge(&stage).unwrap(), Judged::Landed(_)));
    let reflog = git(home.path(), &["reflog", "show", "--format=%H", &line_ref()]).unwrap();
    assert_eq!(
        reflog.lines().filter(|l| *l == value).count(),
        1,
        "{reflog}"
    );
}

/// git's text says the swap was lost; `line` alone decides: overtaken while
/// B's take is there, not landed once an operator puts A's value back, and
/// the same pending then lands. Mutation: take git's text as the verdict →
/// red.
#[test]
fn swap_lost_is_judged_by_reading_line() {
    let home = TestHome::new().unwrap();
    let (mut a, took, r0) = taken(&home);
    let r1 = a.commit(&[r0], "r1");
    let stage = a.stage(&took, r1);
    let mut b = Node::new(&home.url(), "pod-b");
    b.take();
    let refused = a.lease.send(&stage);
    assert!(
        matches!(
            refused,
            WriteResult::JudgeNext {
                label: AlarmLabel::SwapLost,
                ..
            }
        ),
        "{refused:?}"
    );
    assert_eq!(
        a.lease.judge(&stage).unwrap(),
        Judged::Overtaken {
            by: Some(label("pod-b"))
        }
    );
    home.operator_write(&line_ref(), &took.value().to_string())
        .unwrap();
    assert_eq!(a.lease.judge(&stage).unwrap(), Judged::NotLanded);
    landed(a.lease.send(&stage));
    assert_eq!(on_home(&home, &root_ref()), Some(r1.to_string()));
}

/// A ref lock a killed receive-pack left refuses the write with a label of
/// its own, `line` says not landed, and once the lock is removed the same
/// pending lands (F15). Mutation: label a ref lock `SwapLost` → red.
#[test]
fn stale_lock_is_its_own_label() {
    let home = TestHome::new().unwrap();
    let (mut a, took, r0) = taken(&home);
    let r1 = a.commit(&[r0], "r1");
    let stage = a.stage(&took, r1);
    home.plant_ref_lock(&line_ref()).unwrap();
    let refused = a.lease.send(&stage);
    assert!(
        matches!(
            refused,
            WriteResult::JudgeNext {
                label: AlarmLabel::RefLocked,
                ..
            }
        ),
        "{refused:?}"
    );
    assert_eq!(a.lease.judge(&stage).unwrap(), Judged::NotLanded);
    std::fs::remove_file(home.path().join(format!("{}.lock", line_ref()))).unwrap();
    landed(a.lease.send(&stage));
}

/// A, overtaken by B's take, is told by content whether it lost anything:
/// B's line reaches A's staged tips, and not A's later commit, which A then
/// saves under `fenced/pod-a/` and the home lists as an exception.
/// Mutation: judge by the line's chain of holds → red.
#[test]
fn overtaken_by_content() {
    let home = TestHome::new().unwrap();
    let (mut a, took, r0) = taken(&home);
    let r1 = a.commit(&[r0], "r1");
    let stage = a.stage(&took, r1);
    let staged = landed(a.lease.send(&stage));
    let mut b = Node::new(&home.url(), "pod-b");
    b.take();
    assert_eq!(
        a.lease.confirm(staged.value()).unwrap(),
        Judged::Overtaken {
            by: Some(label("pod-b"))
        }
    );
    assert!(a.lease.reaches_all(&tips(r1)).unwrap());
    let r2 = a.commit(&[r1], "r2");
    assert!(!a.lease.reaches_all(&tips(r2)).unwrap());
    let saved = a.lease.save_fenced(&tips(r2)).unwrap();
    let fenced = prefix().fenced(&label("pod-a"), CarriedRef::Root);
    assert_eq!(saved, std::slice::from_ref(&fenced));
    assert_eq!(on_home(&home, fenced.as_str()), Some(r2.to_string()));
    // B's take saved A's staged line, which B's history stops reaching at
    // its next stage.
    let fenced_line = prefix()
        .under(&format!("{}fenced/pod-a/line", prefix().refs()))
        .unwrap();
    assert_eq!(a.lease.exceptions().unwrap(), [fenced_line, fenced]);
}

/// The root moved by another writer stays where it is; A's value goes to
/// `diverged/root/<found>`, and the next two stages forward that save and
/// land (F12). Mutation: save the divergence create-only → red.
#[test]
fn divergence_converges() {
    let home = TestHome::new().unwrap();
    let (mut a, took, r0) = taken(&home);
    let foreign = commit_in(home.path(), &[], "foreign");
    home.operator_write(&root_ref(), &foreign.to_string())
        .unwrap();
    let saved_as = prefix().diverged(CarriedRef::Root, foreign);
    let mut from = took;
    let mut parent = r0;
    for n in 1..=3 {
        let root = a.commit(&[parent], &format!("r{n}"));
        let stage = a.stage(&from, root);
        let WriteResult::Landed { line, diverged } = a.lease.send(&stage) else {
            panic!("stage {n} did not land");
        };
        assert_eq!(diverged.len(), 1);
        assert_eq!(diverged[0].found, foreign);
        assert_eq!(diverged[0].saved_as.as_ref(), Some(&saved_as));
        assert_eq!(on_home(&home, &root_ref()), Some(foreign.to_string()));
        assert_eq!(on_home(&home, saved_as.as_str()), Some(root.to_string()));
        from = line;
        parent = root;
    }
    assert_eq!(a.lease.exceptions().unwrap(), [saved_as]);
}

/// B, with an empty cache, reads A's staged line at depth 1, takes it from
/// its shallow kept repository, and fetches the full history only after;
/// A's stage, which B's next stage would stop reaching, is saved under
/// `fenced/pod-a/line` by the take (F11). Mutation: give a take its tips as
/// parents → red.
#[test]
fn take_from_depth_one() {
    let home = TestHome::new().unwrap();
    let (mut a, took, r0) = taken(&home);
    let r1 = a.commit(&[r0], "r1");
    let stage = a.stage(&took, r1);
    let staged = landed(a.lease.send(&stage));
    let mut b = Node::new(&home.url(), "pod-b");
    let b_took = b.take();
    assert!(!b.holds(r1), "a take reads the line alone");
    let fenced_line = format!("{}fenced/pod-a/line", prefix().refs());
    assert_eq!(
        on_home(&home, &fenced_line),
        Some(staged.value().to_string())
    );
    b.lease.fetch_history(&b_took).unwrap();
    assert!(b.holds(r1) && b.holds(r0));
    let r2 = b.commit(&[r1], "r2");
    let next = b.stage(&b_took, r2);
    landed(b.lease.send(&next));
    assert_eq!(on_home(&home, &root_ref()), Some(r2.to_string()));
}

/// A writes the line, reads it back at depth 1, and the home then goes back
/// to the value before it (a restored home, a lost disk): A sends the same
/// line again and it lands. A repository still shallow at that line has the
/// home refuse it (`shallow update not allowed`), at every retry. Both of a
/// line's shapes: a take, whose parent is a line only the kept repository
/// holds, and a stage, whose parents are tips. Mutations: read the shallow
/// marks at every push → red; judge by the state area's objects alone → the
/// take is red.
#[test]
fn a_line_read_back_is_sent_again_to_a_home_that_went_back() {
    fn go_back(home: &TestHome, line: &str) {
        home.operator_write(&line_ref(), line).unwrap();
        git(home.path(), &["reflog", "expire", "--expire=now", "--all"]).unwrap();
        git(home.path(), &["gc", "--quiet", "--prune=now"]).unwrap();
    }
    let home = TestHome::new().unwrap();
    let mut a = Node::new(&home.url(), "pod-a");
    let r0 = a.commit(&[], "r0");
    let made = a.lease.create(&tips(r0)).unwrap();

    let seen = a.lease.read().unwrap().unwrap();
    let grant = TakeGrant::attached(&PublishCap::mint(&minter()), a.lease.hold().clone());
    let take = recorded(a.lease.prepare_take(&seen, &grant).unwrap());
    let took = landed(a.lease.send(&take));
    a.lease.read().unwrap().unwrap();
    assert!(a.kept().join("shallow").exists(), "the read marks the take");
    go_back(&home, &made.value().to_string());
    assert_eq!(landed(a.lease.send(&take)).value(), took.value());

    let r1 = a.commit(&[r0], "r1");
    let stage = a.stage(&took, r1);
    let staged = landed(a.lease.send(&stage));
    a.lease.read().unwrap().unwrap();
    go_back(&home, &took.value().to_string());
    assert_eq!(landed(a.lease.send(&stage)).value(), staged.value());
    assert_eq!(
        on_home(&home, &line_ref()),
        Some(staged.value().to_string())
    );
}

/// A power cut or a kill leaves the kept repository with git's locks, and
/// with files git renames in unsynced holding zeros. The next start serves
/// it: a take recorded before the cut, its line read at depth 1 alone, is
/// read back and lands, and so do a fresh read, the history and a stage.
/// A second cut, once the history is here, leaves nothing to mark.
/// Mutations: leave the locks, or the shallow marks, or `HEAD` and `config`,
/// or mark a commit whose parents the state area holds → red.
#[test]
fn a_kept_repository_a_cut_damaged_serves_again() {
    let home = TestHome::new().unwrap();
    let (mut a, took, r0) = taken(&home);
    let r1 = a.commit(&[r0], "r1");
    let stage = a.stage(&took, r1);
    landed(a.lease.send(&stage));

    let mut b = Node::new(&home.url(), "pod-b");
    let seen = b.lease.read().unwrap().unwrap();
    let grant = TakeGrant::attached(&PublishCap::mint(&minter()), b.lease.hold().clone());
    let take = b.lease.prepare_take(&seen, &grant).unwrap();
    let kept = b.kept();
    let marks = marks(&kept);
    assert!(!marks.is_empty(), "the read was at depth 1");
    for name in ["shallow", "HEAD", "config"] {
        let len = std::fs::read(kept.join(name)).unwrap().len();
        std::fs::write(kept.join(name), vec![0; len]).unwrap();
    }
    let fetched = kept.join("refs/keep/fetched");
    let line = fetched.join(line_ref().strip_prefix("refs/").unwrap());
    assert!(line.is_file(), "the read's own ref");
    for lock in [
        kept.join("shallow.lock"),
        kept.join("config.lock"),
        kept.join("refs/keep/pending.lock"),
        line.with_extension("lock"),
    ] {
        std::fs::write(lock, b"").unwrap();
    }

    let mut b = b.restarted(&home.url());
    assert_eq!(self::marks(&kept), marks);
    let b_took = landed(b.lease.send(&recorded(take)));
    b.lease.read().unwrap().unwrap();
    b.lease.fetch_history(&b_took).unwrap();
    assert!(b.holds(r1) && b.holds(r0));
    let r2 = b.commit(&[r1], "r2");
    let next = b.stage(&b_took, r2);
    let b_next = landed(b.lease.send(&next));
    assert_eq!(on_home(&home, &root_ref()), Some(r2.to_string()));

    // The state area holds the history now: no commit needs a mark.
    std::fs::write(kept.join("shallow"), b"").unwrap();
    let mut b = b.restarted(&home.url());
    assert!(!kept.join("shallow").exists());
    let r3 = b.commit(&[r2], "r3");
    let last = b.stage(&b_next, r3);
    landed(b.lease.send(&last));
}

/// The shallow marks of a kept repository, in order.
fn marks(kept: &std::path::Path) -> Vec<String> {
    let text = std::fs::read_to_string(kept.join("shallow")).unwrap_or_default();
    let mut marks: Vec<String> = text.lines().map(str::to_owned).collect();
    marks.sort();
    marks
}

/// A line read at depth 1, its marks lost to a power cut (empty, or full of
/// zeros), then moved on by its writer: the next read, which tells the home
/// what this side holds, walks the old value and still lands. Mutation: drop
/// damaged marks instead of making them again, or take an empty file as
/// whole → red.
#[test]
fn a_line_whose_marks_a_cut_damaged_is_read_after_it_moved() {
    for zeros in [false, true] {
        let home = TestHome::new().unwrap();
        let (mut a, took, r0) = taken(&home);
        let r1 = a.commit(&[r0], "r1");
        let stage = a.stage(&took, r1);
        let first = landed(a.lease.send(&stage));
        let mut b = Node::new(&home.url(), "pod-b");
        b.lease.read().unwrap().unwrap();
        let kept = b.kept();
        let before = marks(&kept);
        let len = if zeros { 41 } else { 0 };
        std::fs::write(kept.join("shallow"), vec![0; len]).unwrap();
        let r2 = a.commit(&[r1], "r2");
        let stage = a.stage(&first, r2);
        let second = landed(a.lease.send(&stage));

        let mut b = b.restarted(&home.url());
        assert_eq!(marks(&kept), before, "zeros: {zeros}");
        let read = b.lease.read().unwrap().unwrap();
        assert_eq!(read.value, *second.value());
    }
}

/// A full fetch killed while it unpacked leaves the state area a commit
/// without that commit's parent. With the marks damaged by the same cut,
/// that commit is not held whole, so its child keeps a mark and the line is
/// still read. Mutation: ask only whether the state area has the parent →
/// red.
#[test]
fn a_half_fetched_history_does_not_unmark_the_line() {
    let home = TestHome::new().unwrap();
    let (mut a, took, r0) = taken(&home);
    let r1 = a.commit(&[r0], "r1");
    let stage = a.stage(&took, r1);
    let first = landed(a.lease.send(&stage));
    let mut b = Node::new(&home.url(), "pod-b");
    b.lease.read().unwrap().unwrap();
    let kept = b.kept();
    let before = marks(&kept);
    let parents = |commit: &str| {
        let line = git(home.path(), &["rev-list", "--no-walk", "--parents", commit]).unwrap();
        let ids = line.split_whitespace().skip(1).map(str::to_owned);
        ids.collect::<Vec<_>>()
    };
    let half = parents(&before[0]);
    assert!(half.iter().any(|id| !parents(id).is_empty()));
    for id in &half {
        let object = format!("objects/{}/{}", &id[..2], &id[2..]);
        let text = git(home.path(), &["cat-file", "commit", id]).unwrap();
        let file = b.dir.path().join("half");
        std::fs::write(&file, format!("{}\n", text.trim_end())).unwrap();
        let args = ["hash-object", "-t", "commit", "-w", "--literally"];
        let args = [&args[..], &[file.to_str().unwrap()]].concat();
        git(&b.state(), &args).unwrap();
        assert!(b.state().join(object).is_file(), "the same commit");
    }
    std::fs::write(kept.join("shallow"), b"").unwrap();
    let r2 = a.commit(&[r1], "r2");
    let stage = a.stage(&first, r2);
    let second = landed(a.lease.send(&stage));

    let mut b = b.restarted(&home.url());
    assert_eq!(marks(&kept), before);
    let read = b.lease.read().unwrap().unwrap();
    assert_eq!(read.value, *second.value());
}

/// A home that does not advertise `atomic` cannot be made a home, and
/// nothing is written to it; one that does gets every tip and the line,
/// and a retried create adopts it. Mutation: push the create without
/// `--atomic` → red.
#[test]
fn create_needs_atomic() {
    let home = TestHome::without_atomic().unwrap();
    let a = Node::new(&home.url(), "pod-a");
    let root = a.commit(&[], "r0");
    let mut a = a;
    assert_eq!(
        a.lease.create(&tips(root)).unwrap_err(),
        CreateRefused::NoAtomic
    );
    assert!(home.refs().unwrap().is_empty());
    let home = TestHome::new().unwrap();
    let mut a = Node::new(&home.url(), "pod-a");
    let root = a.commit(&[], "r0");
    let made = a.lease.create(&tips(root)).unwrap();
    assert_eq!(on_home(&home, &root_ref()), Some(root.to_string()));
    assert_eq!(on_home(&home, &line_ref()), Some(made.value().to_string()));
    let mut again = Node::new(&home.url(), "pod-b");
    assert_eq!(again.lease.create(&tips(root)).unwrap(), made);
}

/// A create cut short after a step of its push leaves that step alone on the
/// home: the next create goes on from it. A prefix that holds anything else
/// and no line is refused. Mutation: count a step as another volume's → red.
#[test]
fn a_create_goes_on_past_its_steps() {
    let home = TestHome::new().unwrap();
    let mut a = Node::new(&home.url(), "pod-a");
    let root = a.commit(&[], "r0");
    let other = commit_in(home.path(), &[], "a step");
    let step = prefix().steps(StepWriter::Hold(&label("create"))).history;
    home.operator_write(step.as_str(), &other.to_string())
        .unwrap();
    home.operator_write(&root_ref(), &other.to_string())
        .unwrap();
    assert_eq!(
        a.lease.create(&tips(root)).unwrap_err(),
        CreateRefused::Unmarked
    );
    git(home.path(), &["update-ref", "-d", &root_ref()]).unwrap();
    let made = a.lease.create(&tips(root)).unwrap();
    assert_eq!(on_home(&home, &line_ref()), Some(made.value().to_string()));
}
