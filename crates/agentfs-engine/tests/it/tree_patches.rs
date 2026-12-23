//! The engine's patch adapters (docs/patches.md; docs/library/engine.md):
//! the Patches domain's row on `refs/agentfs/patches` through `TreeStore`,
//! read back after a restart, carried to remotes and read built with no
//! lock; the volume's inbox, whose patches are read from their commits
//! alone and planned against their parents; and the producer's layout,
//! which is history's.
#![allow(
    clippy::disallowed_methods,
    reason = "a test is its own composition root and reads the store History writes"
)]

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;

use agentfs_contracts::TreeId;
use agentfs_contracts::apply::{ApplyEntry, Source};
use agentfs_contracts::audit::Principal;
use agentfs_contracts::caps::{ClientCap, IntegratorCap, Minter};
use agentfs_contracts::clients::{ClientId, Ordinal};
use agentfs_contracts::meta::{Kind, Meta};
use agentfs_contracts::name::{ClientLabel, ForkKey, LauncherId};
use agentfs_contracts::patches::{
    InboxPatch, MAX_PATCH_PATHS, PatchNumber, PatchRecord, PatchesEvent, PatchesRow, Unfit, Verdict,
};
use agentfs_contracts::paths::TreeName;
use agentfs_contracts::pod::{PodContext, WriterAt};
use agentfs_contracts::ports::{Event, EventSink, PatchStore, SessionAuthority, SessionBinder};
use agentfs_contracts::replication::{CommitId, Prefix, RowRef};
use agentfs_contracts::trees::{ForkLookup as _, ForkPhase, Trees};
use agentfs_engine::built_refs::BuiltRefs;
use agentfs_engine::inbox::InboxRepo;
use agentfs_engine::layout;
use agentfs_engine::patch_store::read_built;
use agentfs_engine::session::{Sessions, TreeSession};
use agentfs_engine::store::TreeStore;
use agentfs_engine::tree_actor::{Applied, PathStep, Progress, Recording};
use agentfs_trees::TreesService;
use trees::{ATTRS, identity};

use crate::trees;

const ROOT: TreeId = TreeId::Root;

#[derive(Clone, Default)]
struct Events;

impl EventSink for Events {
    fn publish(&mut self, _: Event) {}
}

/// A served volume: its recording and its sessions.
struct Volume {
    rec: Arc<Recording>,
    sessions: Sessions,
    ordinal: u64,
}

impl Volume {
    fn create(dir: &Path) -> Self {
        let rec = Recording::create(dir, &identity(), None, &PodContext::default()).unwrap();
        let sessions = Sessions::new(Arc::clone(&rec));
        Self {
            rec,
            sessions,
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

    fn head(&self) -> CommitId {
        self.rec.head_commit(ROOT).unwrap()
    }

    fn read(&self, tree: TreeId, path: &str) -> Option<Vec<u8>> {
        let mut sessions = self.sessions.clone();
        let session = sessions.open();
        sessions.bind(session, SessionAuthority::Read(tree));
        let session = self.sessions.session(session)?;
        session.lock().unwrap().read(path).ok()
    }
}

/// `path` written whole as `bytes` and closed, its missing parent
/// directories made first.
fn save(session: &TreeSession, path: &str, bytes: &[u8]) {
    let mut guard = session.lock().unwrap();
    let mut dir = String::new();
    let parts: Vec<&str> = path.split('/').collect();
    for part in &parts[..parts.len() - 1] {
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

fn name(path: &str) -> TreeName {
    TreeName::new(path).unwrap()
}

fn prefix() -> Prefix {
    Prefix::of(&identity().name)
}

fn number(n: u64) -> PatchNumber {
    PatchNumber::new(n).unwrap()
}

/// `git` on the bare repository `repo` with a fixed identity and `env`;
/// `stdin` fed to it; its stdout, trimmed.
fn git_in(repo: &Path, env: &[(&str, &Path)], args: &[&str], stdin: &[u8]) -> String {
    let mut child = Command::new("git")
        .env("GIT_DIR", repo)
        .env("GIT_AUTHOR_NAME", "producer")
        .env("GIT_AUTHOR_EMAIL", "producer@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0100")
        .env("GIT_COMMITTER_NAME", "producer")
        .env("GIT_COMMITTER_EMAIL", "producer@example.invalid")
        .envs(env.iter().copied())
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// One edit of a patch's commit, in the git paths of the layout.
enum Edit<'a> {
    /// A blob at a git path, in a git mode.
    Put(String, u32, &'a [u8]),
    /// A git path removed.
    Delete(String),
}

/// A file's `files/` entry, as a producer writes it.
fn file<'a>(path: &str, bytes: &'a [u8]) -> Edit<'a> {
    let mode = layout::file_mode(&Meta::new(Kind::File, ATTRS));
    Edit::Put(layout::file_entry(&name(path)).unwrap(), mode, bytes)
}

/// A commit in the inbox on `parents` (each a revision), `edits` made to
/// the first parent's tree (none: an empty tree), with `message`.
fn commit(inbox: &Path, parents: &[&str], edits: &[Edit<'_>], message: &str) -> String {
    let index = inbox.join("test-index");
    let _ = std::fs::remove_file(&index);
    let env = [("GIT_INDEX_FILE", index.as_path())];
    match parents.first() {
        Some(first) => git_in(inbox, &env, &["read-tree", first], b""),
        None => git_in(inbox, &env, &["read-tree", "--empty"], b""),
    };
    let mut blobs = std::collections::BTreeMap::new();
    // By path, as the index holds them: each entry is appended, so a commit
    // of many paths costs no more than their count.
    let mut lines = std::collections::BTreeMap::new();
    for edit in edits {
        match edit {
            Edit::Put(path, mode, bytes) => {
                let blob = blobs.entry(*bytes).or_insert_with(|| {
                    git_in(inbox, &env, &["hash-object", "-w", "--stdin"], bytes)
                });
                lines.insert(path.as_str(), format!("{mode:o} {blob}\t{path}\n"));
            }
            Edit::Delete(path) => {
                lines.insert(path.as_str(), format!("0 {}\t{path}\n", "0".repeat(40)));
            }
        }
    }
    let info: String = lines.into_values().collect();
    git_in(
        inbox,
        &env,
        &["update-index", "--index-info"],
        info.as_bytes(),
    );
    let tree = git_in(inbox, &env, &["write-tree"], b"");
    let mut args = vec!["commit-tree", tree.as_str(), "-m", message];
    for parent in parents {
        args.extend(["-p", parent]);
    }
    git_in(inbox, &env, &args, b"")
}

/// Patch `n`'s ref in the inbox set to `tip`.
fn queue(inbox: &Path, n: u64, tip: &str) {
    let name = prefix().inbox(number(n));
    git_in(inbox, &[], &["update-ref", name.as_str(), tip], b"");
}

fn commit_id(text: &str) -> CommitId {
    text.parse().unwrap()
}

fn row(n: u64, tip: CommitId) -> PatchesRow {
    let mut row = PatchesRow::default();
    row.patches.insert(
        number(n),
        PatchRecord {
            tip,
            verdict: Verdict::Skipped,
        },
    );
    row
}

fn judged(n: u64, tip: CommitId) -> PatchesEvent {
    PatchesEvent::PatchJudged {
        number: number(n),
        tip,
        verdict: Verdict::Skipped,
    }
}

#[test]
fn the_row_survives_a_restart_and_is_carried_to_a_remote() {
    let dir = tempfile::tempdir().unwrap();
    let rec = Recording::create(dir.path(), &identity(), None, &PodContext::default()).unwrap();
    let tip = rec.head_commit(ROOT).unwrap();
    let mut store = TreeStore::new(Arc::clone(&rec));
    assert_eq!(
        store.load().unwrap(),
        None,
        "no row before the first judgement"
    );
    let first = store
        .record(&judged(1, tip), &Principal::Agentfs, &PodContext::default())
        .unwrap()
        .unwrap();
    assert_eq!(first.value, row(1, tip));
    assert_eq!(first.created, first.changed);
    assert_eq!(
        store.load().unwrap(),
        Some(first.clone()),
        "read from the journal"
    );

    // Built on its own chain, which a remote's mirror carries.
    let carried = BuiltRefs::new(&rec).built_all().unwrap();
    let (_, chain_tip) = carried
        .rows
        .iter()
        .find(|(chain, _)| *chain == RowRef::Patches)
        .expect("the patches row is carried");
    let log = git_in(
        &dir.path().join("history.git"),
        &[],
        &["log", "--format=%B", "refs/agentfs/patches"],
        b"",
    );
    assert!(log.contains("PatchJudged"), "{log}");
    assert!(log.contains(&format!("0000000001 {tip}")), "{log}");
    assert_eq!(
        git_in(
            &dir.path().join("history.git"),
            &[],
            &["rev-parse", "refs/agentfs/patches"],
            b""
        ),
        chain_tip.to_string()
    );

    drop(store);
    drop(rec);
    let rec = Recording::open(dir.path(), &PodContext::default()).unwrap();
    let mut store = TreeStore::new(Arc::clone(&rec));
    assert_eq!(
        store.load().unwrap(),
        Some(first.clone()),
        "after the restart"
    );
    let mut both = row(1, tip);
    both.patches.extend(row(2, tip).patches);
    let second = store
        .record(&judged(2, tip), &Principal::Agentfs, &PodContext::default())
        .unwrap()
        .unwrap();
    assert_eq!(second.value, both);
    assert_eq!(second.created, first.created, "created is kept");
    assert!(second.changed.at >= first.changed.at);
}

#[test]
fn read_built_trails_the_journal_with_no_lock() {
    let dir = tempfile::tempdir().unwrap();
    let rec = Recording::create(dir.path(), &identity(), None, &PodContext::default()).unwrap();
    rec.settle().unwrap();
    assert_eq!(read_built(dir.path()).unwrap(), None, "none before any run");
    let tip = rec.head_commit(ROOT).unwrap();
    let mut store = TreeStore::new(Arc::clone(&rec));
    let recorded = store
        .record(&judged(1, tip), &Principal::Agentfs, &PodContext::default())
        .unwrap()
        .unwrap();
    // Read while the volume is served, its lease held: no lock is taken.
    rec.settle().unwrap();
    assert_eq!(read_built(dir.path()).unwrap(), Some(recorded.clone()));
    // A row the journal holds is not built until history builds it.
    let next = store
        .record(&judged(2, tip), &Principal::Agentfs, &PodContext::default())
        .unwrap()
        .unwrap();
    let built = read_built(dir.path()).unwrap().unwrap();
    assert!(built == recorded || built == next, "{built:?}");
    rec.settle().unwrap();
    assert_eq!(read_built(dir.path()).unwrap(), Some(next));
}

#[test]
fn an_inbox_patch_plans_only_what_differs_from_its_parent() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = Volume::create(dir.path());
    let agent = v.client(ROOT, "cli", "agent");
    save(&agent, "a", b"a1\n");
    save(&agent, "c", b"c1\nc2\n");
    save(&agent, "r", b"gone\n");
    let base = v.head();
    // The agent goes on after the producer's base: `a` differs at the head.
    save(&agent, "a", b"agent's\n");
    let inbox = InboxRepo::ensure(dir.path(), &prefix()).unwrap();
    assert!(
        InboxRepo::open(dir.path(), &prefix()).unwrap().is_some(),
        "made"
    );
    let dir_meta = Meta::new(Kind::Dir, ATTRS);
    let tip = commit(
        inbox.path(),
        &[&base.to_string()],
        &[
            file("c", b"c1\nproducer's\n"),
            Edit::Put(
                layout::dir_entry(&name("n")),
                0o100644,
                layout::dir_record(&name("n"), &dir_meta).as_bytes(),
            ),
            file("n/x", b"new\n"),
            Edit::Delete(layout::file_entry(&name("r")).unwrap()),
        ],
        "the producer's change",
    );
    queue(inbox.path(), 1, &tip);
    let patches = inbox.patches().unwrap();
    let [patch] = patches.as_slice() else {
        panic!("{patches:?}");
    };
    assert_eq!(patch.base, Some(base));
    assert_eq!(patch.unfit, None);
    // The plan reads its base at its paths alone; the oracle, armed in every
    // test build, compares each read with the base's whole layout.
    let layouts = agentfs_engine::tree_actor::oracle::compared().layouts;
    let plan = inbox.plan(patch, &v.rec).unwrap();
    assert_eq!(
        agentfs_engine::tree_actor::oracle::compared().layouts,
        layouts + 1,
        "the plan's reads were compared with the whole layout"
    );
    let paths: Vec<(&str, &str)> = plan
        .entries()
        .iter()
        .map(|entry| {
            let kind = match entry {
                ApplyEntry::Remove { .. } => "remove",
                ApplyEntry::Dir { .. } => "dir",
                ApplyEntry::File { .. } => "file",
                ApplyEntry::Group { .. } => "group",
            };
            (kind, entry.path().as_str())
        })
        .collect();
    assert_eq!(
        paths,
        [
            ("remove", "r"),
            ("dir", "n"),
            ("file", "c"),
            ("file", "n/x")
        ],
        "only what the tip changed from its parent: never `a`"
    );
    let ApplyEntry::File { meta, .. } = &plan.entries()[2] else {
        panic!("{plan:?}");
    };
    assert_eq!(*meta, Meta::new(Kind::File, ATTRS), "c keeps its metadata");

    // Written on a fork at the base and landed, the agent's `a` stays.
    let mut trees = TreesService::restore(TreeStore::new(Arc::clone(&v.rec)), Events).unwrap();
    let fork = trees
        .create_at(
            ForkKey::parse(&format!("patch-1-{tip}")).unwrap(),
            base,
            &IntegratorCap::mint(&Minter::new()),
            &PodContext::default(),
        )
        .unwrap();
    let session = v.client(TreeId::from(fork), IntegratorCap::LAUNCHER, "integrator");
    let source = Source::Patch {
        number: number(1),
        tip: patch.tip,
        author: patch.author.clone(),
        live: false,
    };
    let step = session.lock().unwrap().apply(&plan, &source).unwrap();
    assert!(matches!(step, PathStep::Done(Applied::Recorded { .. })));
    loop {
        match v.rec.progress().unwrap() {
            Progress::Landed => {}
            Progress::Empty | Progress::Waiting => break,
            Progress::Failed => panic!("a take failed"),
        }
    }
    assert_eq!(v.read(ROOT, "a").unwrap(), b"agent's\n");
    assert_eq!(v.read(ROOT, "c").unwrap(), b"c1\nproducer's\n");
    assert_eq!(v.read(ROOT, "n/x").unwrap(), b"new\n");
    assert_eq!(v.read(ROOT, "r"), None);
}

#[test]
fn unfit_patches_are_read_from_the_commit_alone() {
    let dir = tempfile::tempdir().unwrap();
    let v = Volume::create(dir.path());
    let base = v.head().to_string();
    let inbox = InboxRepo::ensure(dir.path(), &prefix()).unwrap();
    let at = inbox.path();
    let fine = commit(at, &[&base], &[file("f", b"f\n")], "fine");
    let tips = [
        // 1: a merge commit.
        commit(at, &[&base, &fine], &[], "merge"),
        // 2: no parent.
        commit(at, &[], &[file("f", b"f\n")], "root"),
        // 3: entries outside files/ and dirs/, keyed, misplaced.
        commit(
            at,
            &[&base],
            &[
                Edit::Put("lines/00/00/f".to_owned(), 0o100644, b"[]"),
                Edit::Put("keyed-files/00/00/k".to_owned(), 0o100644, b"k"),
                Edit::Put("files/00/00/f".to_owned(), 0o100644, b"f"),
                Edit::Put("README".to_owned(), 0o100644, b"r"),
            ],
            "unsupported",
        ),
        // 4: nothing changed, a barrier.
        commit(at, &[&base], &[], "skip\n\nAgentfs-Barrier: yes"),
        // 5: fit.
        fine.clone(),
    ];
    for (n, tip) in tips.iter().enumerate() {
        queue(at, n as u64 + 1, tip);
    }
    // A ref whose name is no patch number is left out.
    let other = format!("{}latest", prefix().inbox_refs());
    git_in(at, &[], &["update-ref", &other, &fine], b"");

    let patches = inbox.patches().unwrap();
    let numbers: Vec<u64> = patches.iter().map(|p| p.number.get()).collect();
    assert_eq!(numbers, [1, 2, 3, 4, 5]);
    let by = |n: usize| -> &InboxPatch { &patches[n - 1] };
    assert_eq!(by(1).unfit, Some(Unfit::MergeCommit));
    assert_eq!(by(1).base, None);
    assert_eq!(by(2).unfit, Some(Unfit::Unsupported { paths: Vec::new() }));
    assert_eq!(by(2).base, None);
    let Some(Unfit::Unsupported { paths }) = &by(3).unfit else {
        panic!("{:?}", by(3));
    };
    assert_eq!(
        paths,
        &[
            "README",
            "files/00/00/f",
            "keyed-files/00/00/k",
            "lines/00/00/f"
        ]
    );
    assert!(by(4).empty && by(4).barrier && by(4).unfit.is_none());
    assert!(!by(5).empty && !by(5).barrier && by(5).unfit.is_none());
    assert_eq!(by(5).base, Some(commit_id(&base)));
    assert_eq!(by(5).author.name, "producer");
    assert_eq!(by(5).author.email, "producer@example.invalid");
    assert_eq!(by(5).author.seconds, 1_700_000_000);
    assert_eq!(by(5).author.offset_minutes, 60);
    // `read_patch` is the one reader: it answers what `patches` read.
    assert_eq!(
        &inbox.read_patch(number(5), commit_id(&fine)).unwrap(),
        by(5)
    );

    // More than MAX_PATCH_PATHS paths: too large.
    let names: Vec<String> = (0..=MAX_PATCH_PATHS).map(|i| format!("m/{i}")).collect();
    let many: Vec<Edit<'_>> = names.iter().map(|path| file(path, b"x")).collect();
    let large = commit(at, &[&base], &many, "large");
    let read = inbox.read_patch(number(6), commit_id(&large)).unwrap();

    assert_eq!(
        read.unfit,
        Some(Unfit::TooLarge {
            paths: MAX_PATCH_PATHS as u64 + 1
        })
    );
}

#[test]
fn layout_agrees_with_history_format() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = Volume::create(dir.path());
    let agent = v.client(ROOT, "cli", "agent");
    save(&agent, "d/e/f.txt", b"bytes\n");
    v.rec.settle().unwrap();
    let store = dir.path().join("history.git");
    let entry = |path: &str| {
        git_in(
            &store,
            &[],
            &["ls-tree", "refs/heads/root", "--", path],
            b"",
        )
    };
    let f = layout::file_entry(&name("d/e/f.txt")).unwrap();
    let mode = layout::file_mode(&Meta::new(Kind::File, ATTRS));
    let listed = entry(&f);
    assert!(
        listed.starts_with(&format!("{mode:06o} blob ")) && listed.ends_with(&f),
        "{listed}"
    );
    let shown = git_in(
        &store,
        &[],
        &["cat-file", "-p", &format!("refs/heads/root:{f}")],
        b"",
    );
    assert_eq!(shown, "bytes");
    for path in ["d", "d/e"] {
        let at = layout::dir_entry(&name(path));
        let record = git_in(
            &store,
            &[],
            &["cat-file", "-p", &format!("refs/heads/root:{at}")],
            b"",
        );
        assert_eq!(
            record,
            layout::dir_record(&name(path), &Meta::new(Kind::Dir, ATTRS))
        );
    }
    assert!(layout::file_entry(&name("r/.git/HEAD")).is_err());
}

/// Takes the root's queue until nothing more lands now.
fn take_until_quiet(rec: &Recording) {
    loop {
        rec.settle().unwrap();
        match rec.progress().unwrap() {
            Progress::Landed => {}
            Progress::Empty | Progress::Waiting => break,
            Progress::Failed => panic!("a take failed"),
        }
    }
}

/// The verdict the Patches row holds for patch `n`, as the actor's rows
/// leave it.
fn verdict_of(rec: &Arc<Recording>, n: u64) -> Option<PatchRecord> {
    TreeStore::new(Arc::clone(rec))
        .load()
        .unwrap()
        .and_then(|row| row.value.patches.get(&number(n)).cloned())
}

/// A live patch `n` changing `c` to `bytes`, made on `base`, written on its
/// keyed fork made at `base` as the run writes it, its Apply carrying the
/// trailer; answers the fork and the Apply's commit.
fn live_fork(
    v: &mut Volume,
    trees: &mut TreesService<TreeStore, Events>,
    inbox: &InboxRepo,
    n: u64,
    base: CommitId,
    bytes: &'static [u8],
) -> (agentfs_contracts::tree::ForkId, ForkKey) {
    let tip = commit(
        inbox.path(),
        &[&base.to_string()],
        &[file("c", bytes)],
        "a live change\n\nAgentfs-Land: live\n",
    );
    queue(inbox.path(), n, &tip);
    let patch = inbox
        .patches()
        .unwrap()
        .into_iter()
        .find(|p| p.number == number(n))
        .unwrap();
    assert!(patch.live, "the trailer is read from the tip");
    let plan = inbox.plan(&patch, &v.rec).unwrap();
    let key = ForkKey::parse(&format!("patch/{}/{tip}", number(n))).unwrap();
    let fork = trees
        .create_at(
            key.clone(),
            base,
            &IntegratorCap::mint(&Minter::new()),
            &PodContext::default(),
        )
        .unwrap();
    let session = v.client(TreeId::from(fork), IntegratorCap::LAUNCHER, "patches");
    let source = Source::Patch {
        number: number(n),
        tip: patch.tip,
        author: patch.author.clone(),
        live: true,
    };
    let step = session.lock().unwrap().apply(&plan, &source).unwrap();
    assert!(matches!(step, PathStep::Done(Applied::Recorded { .. })));
    (fork, key)
}

/// The phase of `fork`'s Trees row as the store holds it now.
fn phase_of(rec: &Arc<Recording>, fork: agentfs_contracts::tree::ForkId) -> ForkPhase {
    TreesService::restore(TreeStore::new(Arc::clone(rec)), Events)
        .unwrap()
        .facts(fork)
        .unwrap()
        .phase
}

/// R19, R19.1, R19.4: a live patch lands as a fast-forward of the root from
/// its parent, the root's next commit its Apply, with its verdict `landed`
/// and its fork's end in the take's own step; a live patch whose parent is
/// no longer the head is held `moved`, naming the head found, the root
/// untouched, its entry gone and its fork ended.
/// Mutation: let a live patch whose base is not the head be judged by the
/// referee → red (the root would take the patch's `c`).
#[test]
fn a_live_patch_lands_only_as_a_fast_forward_of_its_parent() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = Volume::create(dir.path());
    let agent = v.client(ROOT, "cli", "agent");
    save(&agent, "c", b"c1\n");
    let inbox = InboxRepo::ensure(dir.path(), &prefix()).unwrap();
    let mut trees = TreesService::restore(TreeStore::new(Arc::clone(&v.rec)), Events).unwrap();

    let base = v.head();
    let (fork, _) = live_fork(&mut v, &mut trees, &inbox, 1, base, b"live one\n");
    assert_eq!(phase_of(&v.rec, fork), ForkPhase::Open);
    let apply = v.rec.head_commit(TreeId::from(fork)).unwrap();
    take_until_quiet(&v.rec);
    assert_eq!(
        phase_of(&v.rec, fork),
        ForkPhase::Ended,
        "the take ended the fork (R19.4)"
    );
    assert_eq!(
        v.head(),
        apply,
        "a fast-forward: the root's next commit is the Apply"
    );
    assert_eq!(v.read(ROOT, "c").unwrap(), b"live one\n");
    let landed = verdict_of(&v.rec, 1).expect("the take recorded its verdict");
    assert_eq!(landed.verdict, Verdict::Landed { at: apply });

    // Patch 2 on the old base: the root moved off it.
    let (stale, _) = live_fork(&mut v, &mut trees, &inbox, 2, base, b"stale\n");
    let head = v.head();
    take_until_quiet(&v.rec);
    assert_eq!(v.head(), head, "a moved hold writes nothing");
    assert_eq!(v.read(ROOT, "c").unwrap(), b"live one\n");
    assert_eq!(
        verdict_of(&v.rec, 2).unwrap().verdict,
        Verdict::Held {
            reason: agentfs_contracts::patches::HoldReason::Moved,
            paths: Vec::new(),
            head: Some(head),
        }
    );
    assert!(
        v.rec.actor().unwrap().queued().is_empty(),
        "the hold removed its entry"
    );
    assert_eq!(phase_of(&v.rec, stale), ForkPhase::Ended);
}

/// R19, P2-1: the run's judgement and a live take's verdict are two
/// writers of one row. A run that loaded the row, then judged another
/// number after a live take landed patch 1 (the take worker's step, in
/// between), keeps that landing: the store applies the run's event to the
/// row as it holds it, under the actor's lock, never a copy the run loaded.
/// Mutation: record the run's row as loaded (a whole-row replace) → red
/// (patch 1's `landed` lost, so the number could be judged again).
#[test]
fn a_judgement_after_a_live_landing_keeps_the_landing() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = Volume::create(dir.path());
    let agent = v.client(ROOT, "cli", "agent");
    save(&agent, "c", b"c1\n");
    let inbox = InboxRepo::ensure(dir.path(), &prefix()).unwrap();
    let mut trees = TreesService::restore(TreeStore::new(Arc::clone(&v.rec)), Events).unwrap();
    let mut store = TreeStore::new(Arc::clone(&v.rec));
    // The run's row, as it loads it at its start.
    let loaded = store
        .load()
        .unwrap()
        .map(|row| row.value)
        .unwrap_or_default();
    let base = v.head();
    live_fork(&mut v, &mut trees, &inbox, 1, base, b"live one\n");
    take_until_quiet(&v.rec);
    let landed = verdict_of(&v.rec, 1).expect("the take recorded its verdict");
    assert!(
        matches!(landed.verdict, Verdict::Landed { .. }),
        "{landed:?}"
    );
    assert!(!loaded.patches.contains_key(&number(1)), "the run's copy");
    // The run then judges patch 2, its row loaded before the landing.
    let answered = store
        .record(
            &judged(2, base),
            &Principal::Agentfs,
            &PodContext::default(),
        )
        .unwrap()
        .expect("a step");
    assert_eq!(
        verdict_of(&v.rec, 1),
        Some(landed.clone()),
        "the landing is kept"
    );
    assert_eq!(answered.value.patches.get(&number(1)), Some(&landed));
    assert_eq!(verdict_of(&v.rec, 2).unwrap().verdict, Verdict::Skipped);
    // A judgement of patch 1 at another tip is superseded: no step.
    let other = commit_id(&commit(
        inbox.path(),
        &[&base.to_string()],
        &[file("c", b"x\n")],
        "x",
    ));
    assert_eq!(
        store
            .record(
                &judged(1, other),
                &Principal::Agentfs,
                &PodContext::default()
            )
            .unwrap(),
        None
    );
    assert_eq!(verdict_of(&v.rec, 1), Some(landed));
}

/// R19.1, the land re-checks the head: a live patch decided as a
/// fast-forward whose root moves before its land is refused (`HeadMoved`)
/// and decided again, which holds it `moved` naming the new head; the save
/// that moved the root is kept.
/// Mutation: drop `HeadMoved` for a live decision → red.
#[test]
fn a_live_patch_whose_head_moves_between_decide_and_land_is_held_moved() {
    use std::sync::Mutex;
    let dir = tempfile::tempdir().unwrap();
    let mut v = Volume::create(dir.path());
    let agent = v.client(ROOT, "cli", "agent");
    save(&agent, "c", b"c1\n");
    save(&agent, "d", b"d1\n");
    let inbox = InboxRepo::ensure(dir.path(), &prefix()).unwrap();
    let mut trees = TreesService::restore(TreeStore::new(Arc::clone(&v.rec)), Events).unwrap();
    let base = v.head();
    live_fork(&mut v, &mut trees, &inbox, 1, base, b"live\n");
    let editor = Mutex::new(Some(agent));
    v.rec.on_take_decided_with(move || {
        // Once: the editor saves another file between the decision and the land.
        if let Some(agent) = editor.lock().unwrap().take() {
            save(&agent, "d", b"the editor's\n");
        }
    });
    take_until_quiet(&v.rec);
    let head = v.head();
    assert_ne!(head, base, "the editor's save moved the root");
    assert_eq!(v.read(ROOT, "d").unwrap(), b"the editor's\n");
    assert_eq!(v.read(ROOT, "c").unwrap(), b"c1\n", "nothing of the patch");
    assert_eq!(
        verdict_of(&v.rec, 1).unwrap().verdict,
        Verdict::Held {
            reason: agentfs_contracts::patches::HoldReason::Moved,
            paths: Vec::new(),
            head: Some(head),
        }
    );
}

fn moved(head: CommitId) -> Verdict {
    Verdict::Held {
        reason: agentfs_contracts::patches::HoldReason::Moved,
        paths: Vec::new(),
        head: Some(head),
    }
}

/// R19.1: a live patch whose take found the head was its parent and waits
/// for a write-open of its file stays waiting while another save moves the
/// root: no verdict before the close. The close wakes it, and that take
/// holds it `moved` once, naming the head the close left.
/// Mutation: hold a live patch `moved` whenever its parent is not the head
/// → red (a verdict before the close).
#[test]
fn a_live_patch_waiting_on_an_open_file_stays_waiting_when_the_root_moves() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = Volume::create(dir.path());
    let agent = v.client(ROOT, "cli", "agent");
    let other = v.client(ROOT, "cli", "other");
    save(&agent, "c", b"c1\n");
    save(&agent, "d", b"d1\n");
    let inbox = InboxRepo::ensure(dir.path(), &prefix()).unwrap();
    let mut trees = TreesService::restore(TreeStore::new(Arc::clone(&v.rec)), Events).unwrap();
    let base = v.head();
    let handle = agent.lock().unwrap().write_open("c", Some(ATTRS)).unwrap();
    live_fork(&mut v, &mut trees, &inbox, 1, base, b"live\n");
    take_until_quiet(&v.rec);
    assert_eq!(verdict_of(&v.rec, 1), None, "it waits for the open file");
    save(&other, "d", b"d2\n");
    assert_ne!(v.head(), base, "another save moved the root");
    take_until_quiet(&v.rec);
    assert_eq!(verdict_of(&v.rec, 1), None, "it stays waiting (R19.1)");
    let verdicts = v.rec.actor().unwrap().live_verdicts();
    assert_eq!(verdicts.counts().moved, 0);
    {
        let mut guard = agent.lock().unwrap();
        guard.truncate(handle, 0).unwrap();
        guard.write(handle, 0, b"the agent's\n", false).unwrap();
        guard.close(handle).unwrap();
    }
    take_until_quiet(&v.rec);
    let head = v.head();
    assert_eq!(verdict_of(&v.rec, 1).unwrap().verdict, moved(head));
    assert_eq!(v.read(ROOT, "c").unwrap(), b"the agent's\n");
    assert_eq!(verdicts.counts().moved, 1, "one hold");
}

/// R19.2: the root a live patch expects is its tip's parent. A fork made
/// at a root holding a nested repository's lock is one `Sync` commit past
/// its start, which leaves the lock out: the head is the tip's parent (no
/// `moved`), but the fork's change cannot land as a fast-forward without
/// taking the root's lock away, so it is held `not_fast_forward` naming the
/// lock, nothing written.
/// Mutation: compare the head with the Apply's first parent → red (`moved`).
#[test]
fn a_live_patch_on_a_root_holding_a_nested_lock_is_held_naming_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = Volume::create(dir.path());
    let agent = v.client(ROOT, "cli", "agent");
    save(&agent, "r/.git/HEAD", b"ref: refs/heads/main\n");
    save(&agent, "r/.git/index.lock", b"lock\n");
    save(&agent, "c", b"c1\n");
    let inbox = InboxRepo::ensure(dir.path(), &prefix()).unwrap();
    let mut trees = TreesService::restore(TreeStore::new(Arc::clone(&v.rec)), Events).unwrap();
    let base = v.head();
    let (fork, _) = live_fork(&mut v, &mut trees, &inbox, 1, base, b"live\n");
    take_until_quiet(&v.rec);
    assert_eq!(v.head(), base, "nothing written");
    assert_eq!(v.read(ROOT, "r/.git/index.lock").unwrap(), b"lock\n");
    assert_eq!(v.read(ROOT, "c").unwrap(), b"c1\n");
    assert_eq!(
        verdict_of(&v.rec, 1).unwrap().verdict,
        Verdict::Held {
            reason: agentfs_contracts::patches::HoldReason::NotFastForward,
            paths: vec![name("r/.git/index.lock")],
            head: None,
        }
    );
    assert_eq!(phase_of(&v.rec, fork), ForkPhase::Ended);
    assert!(v.rec.actor().unwrap().queued().is_empty());
}

/// R19.1: a `moved` decision whose head moves before its land is refused
/// (`HeadMoved`) and decided again, so its verdict names the head at its
/// land, not the head it was decided on.
/// Mutation: drop `|| decision.live.is_some()` from `land` → red.
#[test]
fn a_moved_decision_names_the_head_at_its_land() {
    use std::sync::Mutex;
    let dir = tempfile::tempdir().unwrap();
    let mut v = Volume::create(dir.path());
    let agent = v.client(ROOT, "cli", "agent");
    save(&agent, "c", b"c1\n");
    save(&agent, "d", b"d1\n");
    let inbox = InboxRepo::ensure(dir.path(), &prefix()).unwrap();
    let mut trees = TreesService::restore(TreeStore::new(Arc::clone(&v.rec)), Events).unwrap();
    let base = v.head();
    save(&agent, "c", b"c2\n");
    let decided_on = v.head();
    live_fork(&mut v, &mut trees, &inbox, 1, base, b"live\n");
    let editor = Mutex::new(Some(agent));
    v.rec.on_take_decided_with(move || {
        if let Some(agent) = editor.lock().unwrap().take() {
            save(&agent, "d", b"the editor's\n");
        }
    });
    take_until_quiet(&v.rec);
    let head = v.head();
    assert_ne!(head, decided_on, "the editor's save moved the root");
    assert_eq!(verdict_of(&v.rec, 1).unwrap().verdict, moved(head));
}

/// A number that landed keeps its `landed` verdict: another tip's take
/// (held `moved`) never overwrites it, so the admission still refuses a
/// replacement of the number, and its skipped verdict is neither counted
/// nor said as a verdict (it logs `tree LivePatchSuperseded`).
/// Mutation: let `LiveRows::verdict` overwrite a landed record → red;
/// count a superseded tip's verdict → red.
#[test]
fn another_tips_take_never_overwrites_its_numbers_landing() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = Volume::create(dir.path());
    let agent = v.client(ROOT, "cli", "agent");
    save(&agent, "c", b"c1\n");
    let inbox = InboxRepo::ensure(dir.path(), &prefix()).unwrap();
    let mut trees = TreesService::restore(TreeStore::new(Arc::clone(&v.rec)), Events).unwrap();
    let base = v.head();
    // Two tips of patch 1 on `base`, queued in order: the first lands, the
    // second finds the root moved.
    let (first, _) = live_fork(&mut v, &mut trees, &inbox, 1, base, b"first tip\n");
    let (_, second) = live_fork(&mut v, &mut trees, &inbox, 1, base, b"second tip\n");
    take_until_quiet(&v.rec);
    let apply = v.rec.head_commit(TreeId::from(first)).unwrap();
    assert_eq!(v.head(), apply, "the first tip landed");
    let record = verdict_of(&v.rec, 1).unwrap();
    assert_eq!(record.verdict, Verdict::Landed { at: apply });
    assert_ne!(
        Some(record.tip.to_string().as_str()),
        second.as_str().rsplit('/').next(),
        "the landed tip's record"
    );
    let counts = v.rec.actor().unwrap().live_verdicts().counts();
    assert_eq!(
        (counts.landed, counts.moved),
        (1, 0),
        "the superseded tip is not counted"
    );
}

/// R19.4: a take that fails before its step leaves the live patch in
/// flight, whole: its fork open, its entry queued, no verdict. The next take
/// lands it, its verdict and its fork's end in that one step.
#[cfg(feature = "failpoints")]
#[test]
fn a_live_take_that_fails_before_its_step_leaves_it_in_flight_whole() {
    let dir = tempfile::tempdir().unwrap();
    let mut v = Volume::create(dir.path());
    let agent = v.client(ROOT, "cli", "agent");
    save(&agent, "c", b"c1\n");
    let inbox = InboxRepo::ensure(dir.path(), &prefix()).unwrap();
    let mut trees = TreesService::restore(TreeStore::new(Arc::clone(&v.rec)), Events).unwrap();
    let base = v.head();
    let (fork, _) = live_fork(&mut v, &mut trees, &inbox, 1, base, b"live\n");
    v.rec.settle().unwrap();
    {
        let _guard = agentfs_failpoints::configure("tree.take_apply=error@*").unwrap();
        assert!(!matches!(v.rec.progress(), Ok(Progress::Landed)));
        assert_eq!(verdict_of(&v.rec, 1), None);
        assert_eq!(phase_of(&v.rec, fork), ForkPhase::Open);
        assert!(!v.rec.actor().unwrap().queued().is_empty());
        assert_eq!(v.head(), base);
    }
    take_until_quiet(&v.rec);
    let apply = v.rec.head_commit(TreeId::from(fork)).unwrap();
    assert_eq!(v.head(), apply);
    assert_eq!(
        verdict_of(&v.rec, 1).unwrap().verdict,
        Verdict::Landed { at: apply }
    );
    assert_eq!(phase_of(&v.rec, fork), ForkPhase::Ended);
    assert!(v.rec.actor().unwrap().queued().is_empty());
}
