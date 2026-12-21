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
use agentfs_contracts::trees::Trees;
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
        .record(
            row(1, tip),
            &judged(1, tip),
            &Principal::Agentfs,
            &PodContext::default(),
        )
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
        .record(
            both.clone(),
            &judged(2, tip),
            &Principal::Agentfs,
            &PodContext::default(),
        )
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
        .record(
            row(1, tip),
            &judged(1, tip),
            &Principal::Agentfs,
            &PodContext::default(),
        )
        .unwrap();
    // Read while the volume is served, its lease held: no lock is taken.
    rec.settle().unwrap();
    assert_eq!(read_built(dir.path()).unwrap(), Some(recorded.clone()));
    // A row the journal holds is not built until history builds it.
    let next = store
        .record(
            row(2, tip),
            &judged(2, tip),
            &Principal::Agentfs,
            &PodContext::default(),
        )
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
