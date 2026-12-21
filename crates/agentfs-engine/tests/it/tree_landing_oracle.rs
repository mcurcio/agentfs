//! The streamed landing checked against the judge (docs/trees.md, "Takes";
//! docs/library/engine.md, "Test builds"): with the oracle armed, every
//! fast-forward the walk decides is compared with `agentfs_referee::land`,
//! `touches` and `consulted` on whole snapshots and with the bytes the
//! judge's take assembles, and every landing the walk leaves to the judge
//! must not be one the judge takes whole. Each case lands a fork's change
//! into the root and reads the root back.

use crate::trees;

use agentfs_contracts::TreeId;
use agentfs_contracts::meta::{Attrs, Kind, Perm};
use agentfs_engine::tree_actor::{RenameMode, TreeActor, oracle};
use trees::{ATTRS, new_actor, rowless_fork, writer};

const ROOT: TreeId = TreeId::Root;

fn put(v: &mut TreeActor, tree: TreeId, path: &str, bytes: &[u8]) {
    let mut dir = String::new();
    let parts: Vec<&str> = path.split('/').collect();
    for part in &parts[..parts.len() - 1] {
        if !dir.is_empty() {
            dir.push('/');
        }
        dir.push_str(part);
        if v.node(tree, &dir).is_err() {
            v.mkdir(tree, &dir, ATTRS, &writer("w")).unwrap();
        }
    }
    let create = v.node(tree, path).is_err();
    let h = v
        .write_open(tree, path, &writer("w"), create.then_some(ATTRS))
        .unwrap();
    v.truncate(h, 0).unwrap();
    v.write(h, 0, bytes, false).unwrap();
    v.close(h).unwrap();
}

fn rename(v: &mut TreeActor, tree: TreeId, from: &str, to: &str) {
    v.rename(tree, from, to, RenameMode::Replace, &writer("w"))
        .unwrap();
}

fn unlink(v: &mut TreeActor, tree: TreeId, path: &str) {
    v.unlink(tree, path, &writer("w")).unwrap();
}

fn symlink(v: &mut TreeActor, tree: TreeId, path: &str, target: &str) {
    v.symlink(tree, path, target, ATTRS.owner, &writer("w"))
        .unwrap();
}

fn chmod(v: &mut TreeActor, tree: TreeId, path: &str, mode: u32) {
    let attrs = Attrs {
        perm: Perm::from_mode(mode),
        ..ATTRS
    };
    v.set_meta(tree, path, attrs, &writer("w")).unwrap();
}

/// Every entry of `tree`, by path, with a file's bytes or a link's target.
fn contents(v: &TreeActor, tree: TreeId) -> Vec<(String, Vec<u8>)> {
    fn walk(v: &TreeActor, tree: TreeId, dir: &str, out: &mut Vec<(String, Vec<u8>)>) {
        for entry in v.children(tree, dir, 0, usize::MAX).unwrap() {
            let path = if dir.is_empty() {
                entry.name
            } else {
                format!("{dir}/{}", entry.name)
            };
            match entry.kind {
                Kind::Dir => {
                    out.push((format!("{path}/"), Vec::new()));
                    walk(v, tree, &path, out);
                }
                Kind::Symlink => {
                    let target = v.readlink(tree, &path).unwrap();
                    out.push((path, target));
                }
                Kind::File => {
                    let bytes = v.read(tree, &path).unwrap();
                    out.push((path, bytes));
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(v, tree, "", &mut out);
    out
}

type Ops = fn(&mut TreeActor, TreeId);

/// `entries` without the paths that never cross (a lock, a temporary
/// object): a fork keeps its own.
fn crossing(entries: Vec<(String, Vec<u8>)>) -> Vec<(String, Vec<u8>)> {
    entries
        .into_iter()
        .filter(|(p, _)| !p.ends_with(".lock") && !p.contains("tmp_obj"))
        .collect()
}

/// One case: the root seeded by `seed`, a fork changed by `change`, its
/// change landed; the oracle compared it, and the root reads as the fork
/// but for what never crosses (and an object the fork deleted, which the
/// root keeps).
fn case(name: &str, seed: Ops, change: Ops) {
    oracle::arm();
    let tmp = tempfile::tempdir().unwrap();
    let mut v = new_actor(tmp.path());
    seed(&mut v, ROOT);
    while v.progress().unwrap() {}
    let fork = rowless_fork(&mut v);
    while v.progress().unwrap() {}
    // A lock held in the root is left out of the fork by the fork's own
    // start commit, so its change is no fast-forward of the root: the judge
    // decides it, and the oracle checks only that the walk did too.
    let at_root = v.head(ROOT).unwrap() == v.head(fork).unwrap();
    let before = oracle::compared();
    change(&mut v, fork);
    while v.progress().unwrap() {}
    assert!(
        oracle::compared() > before || !at_root,
        "{name}: no landing was compared"
    );
    let (mut root, mut theirs) = (crossing(contents(&v, ROOT)), crossing(contents(&v, fork)));
    // The root keeps an object a fork deletes; a new file at its path is
    // another identity, whose name collides with the kept one and loses.
    if name.starts_with("an object deleted") {
        root.retain(|(p, _)| p != "r/objects/ab/cd");
        theirs.retain(|(p, _)| p != "r/objects/ab/cd");
    }
    assert_eq!(root, theirs, "{name}");
}

/// A nested repository `r` with its `HEAD`, an object and a ref, and its index.
fn repository(v: &mut TreeActor, tree: TreeId) {
    put(v, tree, "r/HEAD", b"ref: refs/heads/main\n");
    put(v, tree, "r/objects/ab/cd", b"object\n");
    put(v, tree, "r/refs/heads/main", b"0000\n");
    put(v, tree, "r/index", b"index\n");
    put(v, tree, "k/.git/HEAD", b"ref: refs/heads/main\n");
    put(v, tree, "k/.git/config", b"[core]\n");
}

#[test]
fn fast_forward_matches_the_judge() {
    let cases: &[(&str, Ops, Ops)] = &[
        (
            "a plain edit",
            |v, t| put(v, t, "a", b"a\n"),
            |v, t| put(v, t, "a", b"a2\n"),
        ),
        ("a lock made", repository, |v, t| {
            put(v, t, "r/index.lock", b"lock\n");
        }),
        (
            "an unchanged lock beside an edit",
            |v, t| {
                repository(v, t);
                put(v, t, "r/index.lock", b"lock\n");
            },
            |v, t| put(v, t, "notes", b"notes\n"),
        ),
        // A fork never sees the root's locks: it takes its own, as git does
        // to write an index.
        ("a lock renamed onto the index", repository, |v, t| {
            put(v, t, "r/index.lock", b"new index\n");
            rename(v, t, "r/index.lock", "r/index");
        }),
        ("a temporary object written", repository, |v, t| {
            put(v, t, "r/objects/ab/tmp_obj_1", b"tmp\n");
        }),
        ("an object deleted", repository, |v, t| {
            unlink(v, t, "r/objects/ab/cd");
        }),
        (
            "an object deleted and its path taken",
            repository,
            |v, t| {
                unlink(v, t, "r/objects/ab/cd");
                put(v, t, "r/objects/ab/cd", b"another\n");
            },
        ),
        ("keyed paths changed and removed", repository, |v, t| {
            put(v, t, "k/.git/HEAD", b"ref: refs/heads/other\n");
            unlink(v, t, "k/.git/config");
        }),
        (
            "a keyed path renamed onto a plain one",
            repository,
            |v, t| {
                rename(v, t, "k/.git/config", "k/config");
            },
        ),
        (
            "a deep path",
            |v, t| put(v, t, "a", b"a\n"),
            |v, t| {
                let deep = (0..40).map(|i| format!("p{i}")).collect::<Vec<_>>();
                put(v, t, &format!("{}/leaf", deep.join("/")), b"deep\n");
            },
        ),
        (
            "a directory's mode",
            |v, t| put(v, t, "d/a", b"a\n"),
            |v, t| {
                chmod(v, t, "d", 0o700);
            },
        ),
        (
            "a directory removed whole",
            |v, t| put(v, t, "d/a", b"a\n"),
            |v, t| {
                unlink(v, t, "d/a");
                v.rmdir(t, "d", &writer("w")).unwrap();
            },
        ),
        (
            "an empty directory made",
            |v, t| put(v, t, "a", b"a\n"),
            |v, t| {
                v.mkdir(t, "e", ATTRS, &writer("w")).unwrap();
            },
        ),
        (
            "a link made",
            |v, t| put(v, t, "a", b"a\n"),
            |v, t| {
                symlink(v, t, "l", "a");
            },
        ),
        (
            "a link retargeted",
            |v, t| {
                put(v, t, "a", b"a\n");
                symlink(v, t, "l", "a");
            },
            |v, t| {
                symlink(v, t, "l.tmp", "b");
                rename(v, t, "l.tmp", "l");
            },
        ),
        (
            "a link replaced by a file",
            |v, t| symlink(v, t, "l", "a"),
            |v, t| {
                put(v, t, "l.tmp", b"file\n");
                rename(v, t, "l.tmp", "l");
            },
        ),
        (
            "a rename",
            |v, t| put(v, t, "a", b"a\n"),
            |v, t| {
                rename(v, t, "a", "b");
            },
        ),
        (
            "a swap",
            |v, t| {
                put(v, t, "a", b"a\n");
                put(v, t, "b", b"b\n");
            },
            |v, t| {
                rename(v, t, "a", "t");
                rename(v, t, "b", "a");
                rename(v, t, "t", "b");
            },
        ),
        (
            "a rename over a file",
            |v, t| {
                put(v, t, "a", b"a\n");
                put(v, t, "b", b"b\n");
            },
            |v, t| rename(v, t, "a", "b"),
        ),
        (
            "a rename with an edit",
            |v, t| put(v, t, "a", b"a\n"),
            |v, t| {
                rename(v, t, "a", "b");
                put(v, t, "b", b"b2\n");
            },
        ),
    ];
    for (name, seed, change) in cases {
        case(name, *seed, *change);
    }
}

/// splitmix64: the generated cases' seeded random numbers.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % n.max(1)
    }
}

/// The generated cases' paths: plain, nested-repository and keyed.
const UNIVERSE: [&str; 12] = [
    "a",
    "b",
    "d/c",
    "d/e",
    "r/index",
    "r/index.lock",
    "r/objects/ab/cd",
    "r/objects/ab/tmp_obj_9",
    "k/.git/HEAD",
    "k/.git/index.lock",
    "deep/x/y/z",
    "l",
];

/// 6 to 20 operations over [`UNIVERSE`] drawn by `rng`.
fn operations(v: &mut TreeActor, tree: TreeId, rng: &mut Rng) {
    for _ in 0..6 + rng.below(15) {
        let path = UNIVERSE[rng.below(UNIVERSE.len() as u64) as usize];
        let other = UNIVERSE[rng.below(UNIVERSE.len() as u64) as usize];
        let exists = v.node(tree, path).is_ok_and(|n| n.meta.kind != Kind::Dir);
        match rng.below(5) {
            0 | 1 => {
                let parent_is_file = path.rsplit_once('/').is_some_and(|(dir, _)| {
                    v.node(tree, dir).is_ok_and(|n| n.meta.kind != Kind::Dir)
                });
                if !parent_is_file {
                    put(
                        v,
                        tree,
                        path,
                        format!("{path} {}\n", rng.below(100)).as_bytes(),
                    );
                }
            }
            2 if exists => unlink(v, tree, path),
            3 if exists => {
                let same_dir =
                    path.rsplit_once('/').map(|p| p.0) == other.rsplit_once('/').map(|p| p.0);
                let free = v
                    .node(tree, other)
                    .map_or(true, |n| n.meta.kind != Kind::Dir);
                if same_dir && free && path != other {
                    rename(v, tree, path, other);
                }
            }
            4 if exists => chmod(v, tree, path, 0o600 + rng.below(2) as u32 * 0o100),
            _ => {}
        }
    }
}

/// Seeds 1 to 24: a root and a fork each given random operations, the
/// fork's change landed; a failing seed is named.
#[test]
fn generated_changes_match_the_judge() {
    oracle::arm();
    let mut compared = 0;
    for seed in 1..=24 {
        let tmp = tempfile::tempdir().unwrap();
        let mut v = new_actor(tmp.path());
        let mut rng = Rng(seed);
        put(&mut v, ROOT, "r/HEAD", b"ref: refs/heads/main\n");
        put(&mut v, ROOT, "r/refs/heads/main", b"0\n");
        operations(&mut v, ROOT, &mut rng);
        while v.progress().unwrap() {}
        let fork = rowless_fork(&mut v);
        while v.progress().unwrap() {}
        let start = v.head(fork).unwrap();
        let at_root = v.head(ROOT).unwrap() == start;
        let before = oracle::compared();
        operations(&mut v, fork, &mut rng);
        let changed = v.head(fork).unwrap() != start;
        while v.progress().unwrap() {}
        assert!(
            oracle::compared() > before || !(at_root && changed),
            "seed {seed}: a change landed with no comparison"
        );
        compared += u64::from(oracle::compared() > before);
    }
    assert!(
        compared >= 8,
        "only {compared} of 24 seeds compared a landing"
    );
}

/// After a head moved to a commit the builder did not write, the next
/// commit's tree is the tree a whole listing gives: after a fast-forward,
/// after a fork at an older commit, and after forks whose start leaves out
/// a lock, at the root's head and at a commit.
#[test]
fn the_commit_after_a_moved_head_lists_as_a_whole() {
    oracle::arm();
    let tmp = tempfile::tempdir().unwrap();
    let mut v = new_actor(tmp.path());
    repository(&mut v, ROOT);
    put(&mut v, ROOT, "a", b"a\n");
    let older = v.head(ROOT).unwrap();
    let listed = |what: &str, v: &mut TreeActor, change: &mut dyn FnMut(&mut TreeActor)| {
        let before = oracle::compared();
        change(v);
        while v.progress().unwrap() {}
        v.settle().unwrap();
        assert!(oracle::compared() > before, "{what}: nothing compared");
    };
    // A fast-forward, then a save in the root.
    listed("a fast-forward", &mut v, &mut |v| {
        let fork = rowless_fork(v);
        put(v, fork, "b", b"b\n");
        while v.progress().unwrap() {}
        v.settle().unwrap();
        put(v, ROOT, "c", b"c\n");
    });
    // A fork at an older commit, then a save in it.
    listed("a fork at a commit", &mut v, &mut |v| {
        let fork = v.fork_at_with(older, |_, _| Ok(Vec::new())).unwrap();
        v.settle().unwrap();
        put(v, fork, "d", b"d\n");
    });
    put(&mut v, ROOT, "r/index.lock", b"lock\n");
    let locked = v.head(ROOT).unwrap();
    put(&mut v, ROOT, "a", b"a2\n");
    // A fork at the root's head, which holds a lock: its first commit
    // removes it.
    listed("a fork at the head with a lock", &mut v, &mut |v| {
        let fork = rowless_fork(v);
        v.settle().unwrap();
        put(v, fork, "e", b"e\n");
    });
    // A fork at a commit that holds a lock the root has changed since.
    put(&mut v, ROOT, "r/index.lock", b"lock2\n");
    listed("a fork at a commit with a lock", &mut v, &mut |v| {
        let fork = v.fork_at_with(locked, |_, _| Ok(Vec::new())).unwrap();
        v.settle().unwrap();
        put(v, fork, "f", b"f\n");
    });
}
