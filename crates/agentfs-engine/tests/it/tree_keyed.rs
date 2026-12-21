//! Keyed entries: a tree records a path with a component git refuses (a
//! `.git` spelling, docs/trees.md, "What a commit holds") under its path's
//! key, through every history reader: a reopen, a take, a landing, a sync.
#![allow(
    clippy::disallowed_methods,
    reason = "a test reads the store History writes"
)]
use std::path::Path;

use agentfs_contracts::TreeId;
use agentfs_contracts::clients::FileOwner;
use agentfs_contracts::meta::Kind;
use agentfs_engine::tree_actor::{Error, RenameMode, Took, TreeActor};
use agentfs_engine::tree_git::TreeGit;
use git2::Oid;

use crate::trees::{self, ATTRS, new_actor, reopen, rowless_fork, writer};

const ROOT: TreeId = TreeId::Root;

/// A file, a directory and a link under each spelling git refuses; files
/// also at NTFS stream spellings (`.git:x`), which fsck's `hasDotgit` refuses.
const FILES: [&str; 5] = [
    "r/.GIT/config",
    "git~1/x",
    "a\\.git\\b",
    ".git:x",
    "r/git~1:y",
];
const DIRS: [&str; 4] = ["r", "r/.GIT", "git~1", "a\\.git\\d"];
const LINKS: [(&str, &str); 3] = [
    ("r/.GIT/link", "config"),
    ("git~1/l", "x"),
    ("a\\.git\\l", "a\\.git\\b"),
];

fn repo(root: &Path) -> TreeGit {
    TreeGit::open(root.join("history.git")).unwrap()
}

fn git(root: &Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new("git")
        .arg("--git-dir")
        .arg(root.join("history.git"))
        .args(args)
        .output()
        .unwrap()
}

/// A path's key: its bytes' whole blob id, as `git hash-object --stdin`.
fn key(path: &str) -> String {
    Oid::hash_object(git2::ObjectType::Blob, path.as_bytes())
        .unwrap()
        .to_string()
}

/// `keyed-<top>/<aa>/<bb>/<key>` of `path`.
fn keyed(top: &str, path: &str) -> String {
    let key = key(path);
    format!("keyed-{top}/{}/{}/{key}", &key[..2], &key[2..4])
}

/// The entry at the slash-separated `path` of `commit`'s tree: its id and
/// mode.
fn entry_at(repo: &TreeGit, commit: Oid, path: &str) -> Option<(Oid, u32)> {
    let mut at = (repo.read_commit(commit).unwrap().tree, 0o040000);
    for part in path.split('/') {
        at = repo
            .list_tree(at.0)
            .unwrap()
            .into_iter()
            .find(|e| e.name == part.as_bytes())
            .map(|e| (e.oid, e.mode))?;
    }
    Some(at)
}

/// The commit's top folders.
fn tops(repo: &TreeGit, commit: Oid) -> Vec<String> {
    let tree = repo.read_commit(commit).unwrap().tree;
    repo.list_tree(tree)
        .unwrap()
        .into_iter()
        .map(|e| String::from_utf8(e.name).unwrap())
        .collect()
}

fn format_of(repo: &TreeGit, commit: Oid) -> String {
    let message = String::from_utf8(repo.read_commit(commit).unwrap().message).unwrap();
    message
        .lines()
        .find_map(|line| line.strip_prefix("Agentfs-Format: "))
        .unwrap()
        .to_owned()
}

fn put(v: &mut TreeActor, tree: TreeId, path: &str, bytes: &[u8]) {
    let h = v.write_open(tree, path, &writer("w"), Some(ATTRS)).unwrap();
    v.truncate(h, 0).unwrap();
    v.write(h, 0, bytes, false).unwrap();
    v.close(h).unwrap();
}

const OWNER: FileOwner = FileOwner {
    uid: 1000,
    gid: 1000,
};

/// Every keyed file, directory and link of [`FILES`], [`DIRS`] and
/// [`LINKS`] made in `tree`, each file holding its path and `tag`.
fn make_all(v: &mut TreeActor, tree: TreeId, tag: &str) {
    for dir in DIRS {
        v.mkdir(tree, dir, ATTRS, &writer("w")).unwrap();
    }
    for file in FILES {
        put(v, tree, file, format!("{file} {tag}\n").as_bytes());
    }
    for (link, target) in LINKS {
        v.symlink(tree, link, target, OWNER, &writer("w")).unwrap();
    }
}

/// `tree` reads back every file's bytes and mode, every link's target and
/// every directory, under its tree name.
fn reads_back(v: &TreeActor, tree: TreeId, tag: &str) {
    for file in FILES {
        assert_eq!(
            v.read(tree, file).unwrap(),
            format!("{file} {tag}\n").as_bytes(),
            "{tree} {file}"
        );
        let node = v.node(tree, file).unwrap();
        assert_eq!(node.meta.kind, Kind::File, "{file}");
        assert_eq!(node.meta.mode, ATTRS.perm, "{file}");
    }
    for (link, target) in LINKS {
        assert_eq!(v.readlink(tree, link).unwrap(), target.as_bytes(), "{link}");
        assert_eq!(v.node(tree, link).unwrap().meta.kind, Kind::Symlink);
    }
    for dir in DIRS {
        assert_eq!(v.node(tree, dir).unwrap().meta.kind, Kind::Dir, "{dir}");
    }
}

/// Git's strictest check of the whole store, `v` closed first: no builder
/// or child of its lease writes a pack while git reads them.
fn fsck(v: TreeActor, root: &Path) {
    drop(v);
    trees::wait_for_lease(root);
    let fsck = git(root, &["fsck", "--full", "--strict", "--no-progress"]);
    assert!(fsck.status.success(), "{fsck:?}");
}

/// Acceptance 1: each path git refuses is recorded keyed, its leaf naming
/// it, its link's target in `keyed-files/`; history passes git's fsck; the
/// commit says `envelope-4`, and once the keyed names are gone `envelope-2`.
#[test]
fn a_path_git_refuses_is_recorded_keyed_and_passes_fsck() {
    let tmp = tempfile::tempdir().unwrap();
    let mut v = new_actor(tmp.path());
    put(&mut v, ROOT, "plain", b"plain\n");
    make_all(&mut v, ROOT, "one");
    let head = v.head(ROOT).unwrap();
    let repo = repo(tmp.path());
    assert_eq!(format_of(&repo, head), "envelope-4");
    fsck(v, tmp.path());
    let mut v = reopen(tmp.path());
    for file in FILES {
        let (blob, mode) = entry_at(&repo, head, &keyed("files", file)).unwrap();
        assert_eq!(
            repo.read_blob(blob).unwrap(),
            format!("{file} one\n").as_bytes()
        );
        assert_eq!(mode, 0o100644, "{file}");
        let (leaf, _) = entry_at(&repo, head, &keyed("lines", file)).unwrap();
        let leaf: serde_json::Value =
            serde_json::from_slice(&repo.read_blob(leaf).unwrap()).unwrap();
        assert_eq!(leaf["path"], *file, "{leaf}");
        assert!(leaf["leaf"].is_array(), "{leaf}");
    }
    for (link, target) in LINKS {
        let (blob, mode) = entry_at(&repo, head, &keyed("files", link)).unwrap();
        assert_eq!(repo.read_blob(blob).unwrap(), target.as_bytes());
        assert_eq!(mode, 0o120000, "{link}");
        assert!(entry_at(&repo, head, &keyed("lines", link)).is_some());
    }
    // A named file stays where it was.
    assert!(entry_at(&repo, head, &format!("lines/{}", trees::fanned("plain"))).is_some());
    reads_back(&v, ROOT, "one");

    for file in FILES {
        v.unlink(ROOT, file, &writer("w")).unwrap();
    }
    for (link, _) in LINKS {
        v.unlink(ROOT, link, &writer("w")).unwrap();
    }
    let head = v.head(ROOT).unwrap();
    assert_eq!(format_of(&repo, head), "envelope-2");
    let tops = tops(&repo, head);
    assert!(!tops.iter().any(|t| t.starts_with("keyed-")), "{tops:?}");
    fsck(v, tmp.path());
}

/// Acceptance 2: keyed files read back their bytes, mode and name after a
/// reopen from history and from a checkpoint, in a fork's take, after a
/// landing into the root and after a sync.
#[test]
fn keyed_files_read_back_through_every_history_reader() {
    let tmp = tempfile::tempdir().unwrap();
    let mut v = trees::new_actor_with(tmp.path(), trees::compacting());
    make_all(&mut v, ROOT, "one");
    let settled = v.settle().unwrap();
    trees::compacted_through(&v, settled);
    drop(v);
    // From the checkpoint, the journal compacted: trees read from history.
    let mut v = reopen(tmp.path());
    reads_back(&v, ROOT, "one");
    for file in FILES {
        // The private checkout holds each keyed file as built.
        let at = tmp
            .path()
            .join("trees/root/keyed-files")
            .join(&keyed("files", file)["keyed-files/".len()..]);
        assert_eq!(
            std::fs::read(at).unwrap(),
            format!("{file} one\n").as_bytes()
        );
    }

    // A fork's take of the root.
    let fork = rowless_fork(&mut v);
    while v.progress().unwrap() {}
    reads_back(&v, fork, "one");
    // A landing: the fork's saves into the root.
    for file in FILES {
        put(&mut v, fork, file, format!("{file} two\n").as_bytes());
    }
    assert_eq!(v.take_next(ROOT).unwrap(), Took::Taken);
    while v.progress().unwrap() {}
    reads_back(&v, ROOT, "two");
    // A sync: the root's saves into the fork.
    for file in FILES {
        put(&mut v, ROOT, file, format!("{file} three\n").as_bytes());
    }
    while v.progress().unwrap() {}
    reads_back(&v, fork, "three");
    v.head(fork).unwrap();
    drop(v);
    // From history, the journal's records after the checkpoint replayed.
    let v = reopen(tmp.path());
    reads_back(&v, ROOT, "three");
    reads_back(&v, fork, "three");
    fsck(v, tmp.path());
}

/// The private checkout removes a keyed file whose key is gone: renamed to a
/// named path, or unlinked, its `keyed-files/` copy goes at the next build.
#[test]
fn the_private_checkout_removes_a_keyed_file_that_is_gone() {
    let tmp = tempfile::tempdir().unwrap();
    let mut v = new_actor(tmp.path());
    v.mkdir(ROOT, "r", ATTRS, &writer("w")).unwrap();
    v.mkdir(ROOT, "r/.GIT", ATTRS, &writer("w")).unwrap();
    put(&mut v, ROOT, "r/.GIT/HEAD", b"ref: refs/heads/main\n");
    put(&mut v, ROOT, "r/.GIT/config", b"[core]\n");
    v.settle().unwrap();
    let checked_out = |path: &str| {
        tmp.path()
            .join("trees/root/keyed-files")
            .join(&keyed("files", path)["keyed-files/".len()..])
    };
    for path in ["r/.GIT/HEAD", "r/.GIT/config"] {
        assert!(checked_out(path).exists(), "{path}");
    }
    v.rename(
        ROOT,
        "r/.GIT/HEAD",
        "r/HEAD",
        RenameMode::Replace,
        &writer("w"),
    )
    .unwrap();
    v.unlink(ROOT, "r/.GIT/config", &writer("w")).unwrap();
    v.settle().unwrap();
    for path in ["r/.GIT/HEAD", "r/.GIT/config"] {
        assert!(!checked_out(path).exists(), "{path} left in the checkout");
    }
}

/// Acceptance 3: a rename from a keyed name to a named one and back moves
/// the entries between the folders, leaving none behind.
#[test]
fn a_rename_moves_a_files_entries_between_keyed_and_named() {
    let tmp = tempfile::tempdir().unwrap();
    let mut v = new_actor(tmp.path());
    v.mkdir(ROOT, "r", ATTRS, &writer("w")).unwrap();
    v.mkdir(ROOT, "r/.GIT", ATTRS, &writer("w")).unwrap();
    put(&mut v, ROOT, "r/.GIT/HEAD", b"ref: refs/heads/main\n");
    let repo = repo(tmp.path());
    let named = |top: &str, path: &str| format!("{top}/{}", trees::fanned(path));

    v.rename(
        ROOT,
        "r/.GIT/HEAD",
        "r/HEAD",
        RenameMode::Replace,
        &writer("w"),
    )
    .unwrap();
    let head = v.head(ROOT).unwrap();
    assert_eq!(format_of(&repo, head), "envelope-2");
    assert!(entry_at(&repo, head, &named("files", "r/HEAD")).is_some());
    assert!(entry_at(&repo, head, &named("lines", "r/HEAD")).is_some());
    let tops_now = tops(&repo, head);
    assert!(
        !tops_now.iter().any(|t| t.starts_with("keyed-")),
        "{tops_now:?}"
    );

    v.rename(
        ROOT,
        "r/HEAD",
        "r/.GIT/HEAD",
        RenameMode::Replace,
        &writer("w"),
    )
    .unwrap();
    let head = v.head(ROOT).unwrap();
    assert_eq!(format_of(&repo, head), "envelope-4");
    assert!(entry_at(&repo, head, &keyed("files", "r/.GIT/HEAD")).is_some());
    assert!(entry_at(&repo, head, &keyed("lines", "r/.GIT/HEAD")).is_some());
    let tops_now = tops(&repo, head);
    assert!(
        !tops_now.iter().any(|t| t == "files" || t == "lines"),
        "{tops_now:?}"
    );
    assert_eq!(
        v.read(ROOT, "r/.GIT/HEAD").unwrap(),
        b"ref: refs/heads/main\n"
    );
    drop(v);
    let v = reopen(tmp.path());
    assert_eq!(
        v.read(ROOT, "r/.GIT/HEAD").unwrap(),
        b"ref: refs/heads/main\n"
    );
    assert!(matches!(v.read(ROOT, "r/HEAD"), Err(Error::NotFound)));
    fsck(v, tmp.path());
}

/// Acceptance 4: an exact `.git` is a tree name Rules record (docs/trees.md,
/// "Nested repositories"): a gitfile and a nested repository's files
/// keyed and whole, history passing git's fsck; a path of another shape is
/// no name.
#[test]
fn an_exact_dotgit_is_recorded_keyed_and_a_bad_shape_is_no_name() {
    let tmp = tempfile::tempdir().unwrap();
    let mut v = new_actor(tmp.path());
    v.mkdir(ROOT, "d", ATTRS, &writer("w")).unwrap();
    put(&mut v, ROOT, ".git", b"gitdir: elsewhere\n");
    v.mkdir(ROOT, "d/.git", ATTRS, &writer("w")).unwrap();
    put(&mut v, ROOT, "d/.git/HEAD", b"ref: refs/heads/main\n");
    let head = v.head(ROOT).unwrap();
    let repo = repo(tmp.path());
    for (file, bytes) in [
        (".git", &b"gitdir: elsewhere\n"[..]),
        ("d/.git/HEAD", b"ref: refs/heads/main\n"),
    ] {
        let (blob, _) = entry_at(&repo, head, &keyed("files", file)).unwrap();
        assert_eq!(repo.read_blob(blob).unwrap(), bytes, "{file}");
        let (leaf, _) = entry_at(&repo, head, &keyed("lines", file)).unwrap();
        let leaf: serde_json::Value =
            serde_json::from_slice(&repo.read_blob(leaf).unwrap()).unwrap();
        assert_eq!(leaf["path"], file, "{leaf}");
        assert_eq!(leaf["leaf"][3], serde_json::json!({"whole": {}}), "{leaf}");
    }
    for path in ["../a", "a//b", ""] {
        assert!(
            matches!(
                v.write_open(ROOT, path, &writer("w"), Some(ATTRS)),
                Err(Error::Name)
            ),
            "{path}"
        );
    }
    fsck(v, tmp.path());
}

/// The CI's history readers (`ci/tree_git_read.py`'s `read_once` and
/// `ci/tree-git-test-lib.sh`'s `tree_git_file`) read history the engine
/// built: once the tree holds a keyed entry (its commits `envelope-4`), a
/// plain name at its `files/` entry and a nested repository's file at its
/// `keyed-files/` entry.
#[test]
fn the_ci_readers_read_plain_and_keyed_files_of_an_envelope_4_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let mut v = new_actor(tmp.path());
    // As `git init repo` does.
    v.mkdir(ROOT, "repo", ATTRS, &writer("w")).unwrap();
    v.mkdir(ROOT, "repo/.git", ATTRS, &writer("w")).unwrap();
    put(&mut v, ROOT, "repo/.git/HEAD", b"ref: refs/heads/main\n");
    put(&mut v, ROOT, "mapped", b"new!");
    let head = v.head(ROOT).unwrap();
    assert_eq!(format_of(&repo(tmp.path()), head), "envelope-4");
    let ci = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ci");
    let gitdir = tmp.path().join("history.git");
    for (path, bytes) in [
        ("mapped", &b"new!"[..]),
        ("repo/.git/HEAD", b"ref: refs/heads/main\n"),
    ] {
        let python = std::process::Command::new("python3")
            .arg("-I")
            .arg("-c")
            .arg(
                "import sys; sys.path.insert(0, sys.argv[1]); \
                 from tree_git_read import read_once; \
                 sys.stdout.buffer.write(read_once(sys.argv[2], sys.argv[3], sys.argv[4]))",
            )
            .arg(&ci)
            .arg(&gitdir)
            .arg(head.to_string())
            .arg(path)
            .output()
            .unwrap();
        assert!(
            python.status.success(),
            "ci/tree_git_read.py cannot read {path} at {head}: {}",
            String::from_utf8_lossy(&python.stderr)
        );
        assert_eq!(python.stdout, bytes, "ci/tree_git_read.py {path}");
        let bash = std::process::Command::new("bash")
            .arg("-c")
            .arg(r#". "$1/tree-git-test-lib.sh" && tree_git_file "$2" "$3" "$4""#)
            .arg("bash")
            .arg(&ci)
            .arg(&gitdir)
            .arg(head.to_string())
            .arg(path)
            .output()
            .unwrap();
        assert!(
            bash.status.success(),
            "ci/tree-git-test-lib.sh cannot read {path} at {head}: {}",
            String::from_utf8_lossy(&bash.stderr)
        );
        assert_eq!(bash.stdout, bytes, "ci/tree-git-test-lib.sh {path}");
    }
}

/// A landing of 5,000 changed keyed files is decided in time: each keyed
/// file's bytes are found by its key in one pass, never by a search of
/// every changed file for each one (which takes minutes at this size). The
/// files are made in the root and a fork renames their directory onto a
/// `.git` spelling: one step that changes every one of them.
#[test]
fn a_landing_of_many_keyed_files_is_decided_in_time() {
    const FILES: usize = 5_000;
    let tmp = tempfile::tempdir().unwrap();
    let mut v = new_actor(tmp.path());
    v.mkdir(ROOT, "r", ATTRS, &writer("w")).unwrap();
    v.mkdir(ROOT, "r/x", ATTRS, &writer("w")).unwrap();
    for i in 0..FILES {
        put(
            &mut v,
            ROOT,
            &format!("r/x/f{i:05}"),
            format!("{i}\n").as_bytes(),
        );
    }
    while v.progress().unwrap() {}
    let fork = rowless_fork(&mut v);
    while v.progress().unwrap() {}
    v.rename(fork, "r/x", "r/.GIT", RenameMode::Replace, &writer("w"))
        .unwrap();
    v.settle().unwrap();
    let started = std::time::Instant::now();
    assert_eq!(v.take_next(ROOT).unwrap(), Took::Taken);
    let took = started.elapsed();
    eprintln!("{FILES} keyed files landed in {took:?}");
    assert_eq!(
        v.read(ROOT, &format!("r/.GIT/f{:05}", FILES - 1)).unwrap(),
        format!("{}\n", FILES - 1).into_bytes()
    );
    assert!(
        took < std::time::Duration::from_secs(20),
        "{FILES} keyed files took {took:?} to land"
    );
}
