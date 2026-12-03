//! The crossing rules of a nested repository's git directory: which of its
//! files a landing carries into the upstream and a sync carries into a fork
//! (docs/trees.md, "Nested repositories"). Git's objects are immutable and
//! union-safe, so each tree prunes its own: a delete under `objects/` never
//! crosses. A lock or a temporary object is one process's, in one tree:
//! it never crosses at all. Every other path crosses as any file does.
//!
//! A git directory is a `.git` ([`within_git_dir`]) or a bare repository: a
//! directory holding `HEAD`, a directory `objects/` and a directory `refs/`.
//! Only [`crossing`] judges a path; `land` and `sync` apply its answer
//! through [`landing`] and [`syncing`], before their rules run.

use alloc::borrow::ToOwned;
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;

use agentfs_contracts::paths::{parent_of, within_git_dir};

use crate::{MergeFileIdentity, Result, Snapshot};

/// How a file at a tree path crosses between a fork and its upstream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Crossing {
    /// Every change crosses: a path outside a git directory, or one inside
    /// it that is neither under `objects/` nor transient (refs, `HEAD`,
    /// `packed-refs`, the index, `config`, logs).
    Crosses,
    /// Its creates and writes cross; its delete never lands or syncs: a
    /// file under a git directory's `objects/`, loose objects and packs
    /// alike.
    KeepsDeletes,
    /// Never lands or syncs, neither its writes nor its delete: a lock
    /// (`*.lock`) anywhere in a git directory, or a temporary file under
    /// its `objects/` (git's `tmp_*`, `git repack`'s `.tmp-*`).
    Never,
}

/// How the file at `path` crosses. Pure and total: judged from the path
/// and the directories `is_git_dir` names as bare repositories, never from a
/// file's bytes or form. The git directory is the outermost of the path's
/// first exact `.git` component ([`within_git_dir`]) and its ancestors
/// `is_git_dir` names.
pub fn crossing(path: &str, is_git_dir: impl Fn(&str) -> bool) -> Crossing {
    let Some(inside) = inside_git_dir(path, is_git_dir) else {
        return Crossing::Crosses;
    };
    let name = inside.rsplit('/').next().unwrap_or(inside);
    let in_objects = inside.starts_with("objects/");
    if name.ends_with(".lock")
        || (in_objects && (name.starts_with("tmp_") || name.starts_with(".tmp-")))
    {
        Crossing::Never
    } else if in_objects {
        Crossing::KeepsDeletes
    } else {
        Crossing::Crosses
    }
}

/// The part of `path` inside its outermost git directory, `None` outside one.
fn inside_git_dir(path: &str, is_git_dir: impl Fn(&str) -> bool) -> Option<&str> {
    let dotgit = within_git_dir(path);
    // Where the part inside the `.git` starts: only a directory above it can be outer.
    let limit = dotgit.map_or(path.len(), |inside| path.len() - inside.len());
    path.match_indices('/')
        .map(|(at, _)| at)
        .take_while(|at| *at < limit)
        .find(|at| path.get(..*at).is_some_and(&is_git_dir))
        .and_then(|at| path.get(at + 1..))
        .or(dotgit)
}

/// The bare repositories of the snapshots judged: each directory one of
/// them holds a file `HEAD`, a directory `objects/` and a directory `refs/`
/// in. A directory is one `dirs` records or one a live file is under.
struct Bare(BTreeSet<String>);

impl Bare {
    fn of(snapshots: &[&Snapshot]) -> Result<Self> {
        let mut bare = BTreeSet::new();
        for snapshot in snapshots {
            let files = live_paths(snapshot)?;
            let is_dir = |dir: String| {
                let under = format!("{dir}/");
                snapshot.dirs.contains_key(&dir) || files.iter().any(|p| p.starts_with(&under))
            };
            for path in &files {
                if let Some(dir) = path.strip_suffix("/HEAD")
                    && is_dir(format!("{dir}/objects"))
                    && is_dir(format!("{dir}/refs"))
                {
                    bare.insert(dir.to_owned());
                }
            }
        }
        Ok(Self(bare))
    }

    /// How `path` crosses in these snapshots.
    fn crossing(&self, path: &str) -> Crossing {
        crossing(path, |dir| self.0.contains(dir))
    }
}

/// The path of every file live in `snapshot`.
fn live_paths(snapshot: &Snapshot) -> Result<BTreeSet<&str>> {
    let mut paths = BTreeSet::new();
    for id in snapshot.files.keys() {
        if let Some(path) = live(snapshot, *id)? {
            paths.insert(path);
        }
    }
    Ok(paths)
}

/// File `id`'s path in `snapshot`, if it is live there.
fn live(snapshot: &Snapshot, id: MergeFileIdentity) -> Result<Option<&str>> {
    match (snapshot.files.get(&id), snapshot.names.get(&id)) {
        (Some(_), Some(name)) => name.path(),
        _ => Ok(None),
    }
}

/// `snapshot` with every file live at a path that never crosses taken out,
/// its name with it; and those files.
fn without_never(
    snapshot: &Snapshot,
    bare: &Bare,
) -> Result<(Snapshot, BTreeSet<MergeFileIdentity>)> {
    let mut out = snapshot.clone();
    let mut never = BTreeSet::new();
    for id in snapshot.files.keys() {
        if live(snapshot, *id)?.is_some_and(|path| bare.crossing(path) == Crossing::Never) {
            out.files.remove(id);
            out.names.remove(id);
            never.insert(*id);
        }
    }
    Ok((out, never))
}

/// `into` holding `from`'s file `id` and its name as `from` holds them, and
/// each directory above it that `from` holds and `into` lacks.
fn keep(into: &mut Snapshot, from: &Snapshot, id: MergeFileIdentity, path: &str) {
    if let (Some(file), Some(name)) = (from.files.get(&id), from.names.get(&id)) {
        into.files.insert(id, file.clone());
        into.names.insert(id, name.clone());
    }
    let mut dir = parent_of(path);
    while !dir.is_empty() {
        if let Some(meta) = from.dirs.get(dir) {
            into.dirs.entry(dir.to_owned()).or_insert(*meta);
        }
        dir = parent_of(dir);
    }
}

/// The change `base` → `incoming` with what never crosses taken out, as the
/// pair of snapshots a landing judges: each file live at a `Never` path in
/// either taken out of that side, so a lock's writes and delete never land
/// and a lock renamed onto a path that crosses lands as a new file there
/// (git's `index.lock` onto `index`); and each file live in `base` at a
/// `KeepsDeletes` path that `incoming` no longer holds live kept as `base`
/// holds it, where no other file took its path, with the directories above it.
pub(crate) fn landing(base: &Snapshot, incoming: &Snapshot) -> Result<(Snapshot, Snapshot)> {
    let bare = Bare::of(&[base, incoming])?;
    let (base, locks) = without_never(base, &bare)?;
    let (mut incoming, _) = without_never(incoming, &bare)?;
    // A lock's delete: its ended name goes with the file `base` no longer shows.
    for id in locks {
        if live(&incoming, id)?.is_none() {
            incoming.files.remove(&id);
            incoming.names.remove(&id);
        }
    }
    let taken: BTreeSet<String> = live_paths(&incoming)?
        .into_iter()
        .map(str::to_owned)
        .collect();
    for id in base.files.keys() {
        let Some(path) = live(&base, *id)? else {
            continue;
        };
        if bare.crossing(path) == Crossing::KeepsDeletes
            && live(&incoming, *id)?.is_none()
            && !taken.contains(path)
        {
            keep(&mut incoming, &base, *id, path);
        }
    }
    Ok((base, incoming))
}

/// What a sync shows of `upstream` to `fork`: the upstream's files live at
/// a `Never` path hidden, and each file live in the fork at a `Never` path
/// shown as the fork holds it (the fork keeps its own); each file live in
/// the fork at a `KeepsDeletes` path whose name the upstream ended (or never
/// had) kept as the fork holds it, where no other upstream file took its
/// path. A kept file brings the fork's directories above it.
pub(crate) fn syncing(upstream: &Snapshot, fork: &Snapshot) -> Result<Snapshot> {
    let bare = Bare::of(&[upstream, fork])?;
    let (mut shown, _) = without_never(upstream, &bare)?;
    let taken: BTreeSet<String> = live_paths(&shown)?.into_iter().map(str::to_owned).collect();
    for id in fork.files.keys() {
        let Some(path) = live(fork, *id)? else {
            continue;
        };
        let kept = match bare.crossing(path) {
            Crossing::Never => true,
            Crossing::KeepsDeletes => live(upstream, *id)?.is_none() && !taken.contains(path),
            Crossing::Crosses => false,
        };
        if kept {
            keep(&mut shown, fork, *id, path);
        }
    }
    Ok(shown)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        EventNumber, File, NameHistory, Opaque, PriorDecisions, TEST_FILE, Undecided, Value,
    };
    use agentfs_contracts::meta::{Kind, Meta};
    use std::collections::BTreeMap;

    const DIR: Meta = Meta {
        kind: Kind::Dir,
        ..TEST_FILE
    };

    fn plain(path: &str) -> Crossing {
        crossing(path, |_| false)
    }

    #[test]
    fn each_path_crosses_as_its_place_in_the_git_directory_says() {
        for path in [
            "notes.md",
            "r/src/main.rs",
            "r/.git",
            "r/.git/HEAD",
            "r/.git/index",
            "r/.git/refs/heads/main",
            "r/.git/packed-refs",
            "r/.git/logs/HEAD",
            "r/x.lock",
            "r/.GIT/objects/ab/cd",
        ] {
            assert_eq!(plain(path), Crossing::Crosses, "{path}");
        }
        for path in [
            "r/.git/objects/ab/cdef",
            "r/.git/objects/pack/pack-1.pack",
            "r/.git/objects/info/packs",
        ] {
            assert_eq!(plain(path), Crossing::KeepsDeletes, "{path}");
        }
        for path in [
            "r/.git/index.lock",
            "r/.git/refs/heads/main.lock",
            "r/.git/objects/ab/tmp_obj_x1",
            "r/.git/objects/pack/tmp_pack_x2",
            "r/.git/objects/pack/.tmp-12-pack-x3.pack",
        ] {
            assert_eq!(plain(path), Crossing::Never, "{path}");
        }
    }

    #[test]
    fn a_bare_repository_is_a_git_directory_where_the_caller_names_it() {
        let bare = |dir: &str| dir == "c";
        assert_eq!(crossing("c/objects/ab/cd", bare), Crossing::KeepsDeletes);
        assert_eq!(crossing("c/objects/ab/tmp_obj_1", bare), Crossing::Never);
        assert_eq!(crossing("c/packed-refs.lock", bare), Crossing::Never);
        assert_eq!(crossing("c/refs/heads/main", bare), Crossing::Crosses);
        assert_eq!(crossing("c", bare), Crossing::Crosses);
        // The outermost git directory judges: a `.git` below a bare one is inside it.
        assert_eq!(crossing("c/x/.git/objects/ab", bare), Crossing::Crosses);
        // Only an ancestor of a `.git` can be outer: a `.git`'s own `objects/` is its.
        let inner = |dir: &str| dir == "r/.git/objects";
        assert_eq!(
            crossing("r/.git/objects/ab/cd", inner),
            Crossing::KeepsDeletes
        );
    }

    /// A kept-whole file (`Value::Opaque`, R17.1) at `path`, written at `version` over the
    /// value it held.
    fn whole(snapshot: &mut Snapshot, id: u64, path: &str, version: u64) {
        let key = MergeFileIdentity(id);
        snapshot
            .names
            .entry(key)
            .or_insert_with(|| NameHistory::created(EventNumber::new(id), path.into()));
        let value = match snapshot.files.get(&key).map(|file| &file.value) {
            Some(Value::Opaque(old)) => old.written_over(EventNumber::new(version)),
            _ => Opaque::first(EventNumber::new(version)),
        };
        snapshot.files.insert(
            key,
            File {
                object: id,
                value: Value::Opaque(value),
                meta: TEST_FILE,
            },
        );
        let mut dir = parent_of(path);
        while !dir.is_empty() {
            snapshot.dirs.insert(dir.to_owned(), DIR);
            dir = parent_of(dir);
        }
    }

    fn unlink(snapshot: &mut Snapshot, id: u64, event: u64, replaced_by: Option<u64>) {
        let key = MergeFileIdentity(id);
        snapshot.names.get_mut(&key).unwrap().advance(
            EventNumber::new(event),
            None,
            replaced_by.map(MergeFileIdentity),
        );
        snapshot.files.remove(&key);
    }

    fn rename(snapshot: &mut Snapshot, id: u64, path: &str, event: u64) {
        snapshot
            .names
            .get_mut(&MergeFileIdentity(id))
            .unwrap()
            .advance(EventNumber::new(event), Some(path.into()), None);
    }

    fn land(upstream: &Snapshot, base: &Snapshot, incoming: &Snapshot) -> Snapshot {
        let decision = crate::land(upstream, base, incoming, &PriorDecisions::new()).unwrap();
        assert!(decision.collisions.is_empty(), "{:?}", decision.collisions);
        decision.snapshot
    }

    /// A sync whose fork has nothing undecided.
    fn sync(upstream: &Snapshot, fork: &Snapshot) -> Snapshot {
        crate::sync(upstream, fork, &Undecided::default(), &BTreeMap::new())
            .unwrap()
            .snapshot
    }

    fn at(snapshot: &Snapshot, path: &str) -> Option<MergeFileIdentity> {
        snapshot
            .files
            .keys()
            .find(|id| live(snapshot, **id).unwrap() == Some(path))
            .copied()
    }

    /// A nested repository `r` with one object (1), a ref (2), `HEAD` (3) and the index (4).
    fn repository() -> Snapshot {
        let mut snapshot = Snapshot::default();
        whole(&mut snapshot, 1, "r/.git/objects/ab/cd", 1);
        whole(&mut snapshot, 2, "r/.git/refs/heads/main", 2);
        whole(&mut snapshot, 3, "r/.git/HEAD", 3);
        whole(&mut snapshot, 4, "r/.git/index", 4);
        snapshot
    }

    /// Acceptance 1 (R17.3): an object's delete never crosses, either way.
    #[test]
    fn an_objects_delete_never_lands_and_never_syncs() {
        let base = repository();
        let mut fork = base.clone();
        unlink(&mut fork, 1, 10, None);
        // `git gc` removes the emptied fan-out directory too.
        fork.dirs.remove("r/.git/objects/ab");
        let landed = land(&base, &base, &fork);
        assert_eq!(
            at(&landed, "r/.git/objects/ab/cd"),
            Some(MergeFileIdentity(1))
        );
        assert!(landed.dirs.contains_key("r/.git/objects/ab"));

        let mut upstream = base.clone();
        unlink(&mut upstream, 1, 11, None);
        upstream.dirs.remove("r/.git/objects/ab");
        let synced = sync(&upstream, &base);
        assert_eq!(
            at(&synced, "r/.git/objects/ab/cd"),
            Some(MergeFileIdentity(1))
        );
        assert!(synced.dirs.contains_key("r/.git/objects/ab"));
    }

    /// Acceptance 2 (R17.4): locks and temporary objects never land and never sync.
    #[test]
    fn locks_and_temporary_objects_never_cross() {
        let transient = [
            (5, "r/.git/index.lock"),
            (6, "r/.git/objects/ab/tmp_obj_1"),
            (7, "r/.git/objects/pack/.tmp-1-pack-x.pack"),
        ];
        let base = repository();
        let mut fork = base.clone();
        for (id, path) in transient {
            whole(&mut fork, id, path, 10 + id);
        }
        let landed = land(&base, &base, &fork);
        for (id, path) in transient {
            assert!(!landed.files.contains_key(&MergeFileIdentity(id)), "{path}");
        }

        // The upstream's own never show in a fork; the fork's own stay.
        let mut upstream = base.clone();
        let mut own = base.clone();
        for (id, path) in transient {
            whole(&mut upstream, id, path, 20 + id);
            whole(&mut own, id + 10, path, 30 + id);
        }
        let synced = sync(&upstream, &base);
        for (id, path) in transient {
            assert!(!synced.files.contains_key(&MergeFileIdentity(id)), "{path}");
        }
        let synced = sync(&upstream, &own);
        for (id, path) in transient {
            assert_eq!(
                at(&synced, path),
                Some(MergeFileIdentity(id + 10)),
                "{path}"
            );
        }
        // A lock the fork deleted is not deleted in the upstream.
        let mut base = repository();
        whole(&mut base, 5, "r/.git/index.lock", 15);
        let mut fork = base.clone();
        unlink(&mut fork, 5, 40, None);
        let landed = land(&base, &base, &fork);
        assert_eq!(at(&landed, "r/.git/index.lock"), Some(MergeFileIdentity(5)));
    }

    /// Acceptance 3: a new object, a ref, `HEAD` and the index cross as any file; a ref's
    /// delete crosses.
    #[test]
    fn objects_refs_head_and_the_index_cross_as_any_file() {
        let base = repository();
        let mut fork = base.clone();
        whole(&mut fork, 8, "r/.git/objects/ef/01", 50);
        whole(&mut fork, 9, "r/.git/refs/heads/topic", 51);
        whole(&mut fork, 3, "r/.git/HEAD", 52);
        whole(&mut fork, 4, "r/.git/index", 53);
        unlink(&mut fork, 2, 54, None);
        let landed = land(&base, &base, &fork);
        assert_eq!(
            at(&landed, "r/.git/objects/ef/01"),
            Some(MergeFileIdentity(8))
        );
        assert_eq!(
            at(&landed, "r/.git/refs/heads/topic"),
            Some(MergeFileIdentity(9))
        );
        assert_eq!(at(&landed, "r/.git/refs/heads/main"), None);
        for id in [3, 4] {
            assert_eq!(
                landed.files[&MergeFileIdentity(id)].value,
                fork.files[&MergeFileIdentity(id)].value
            );
        }
        let synced = sync(&landed, &base);
        assert_eq!(at(&synced, "r/.git/refs/heads/main"), None);
        assert_eq!(
            at(&synced, "r/.git/objects/ef/01"),
            Some(MergeFileIdentity(8))
        );
    }

    /// Acceptance 4: git's `index.lock` renamed onto `index` lands as the file at `index`,
    /// whether or not the fork's base held the lock.
    #[test]
    fn a_lock_renamed_onto_the_index_lands_as_the_index() {
        let base = repository();
        let mut fork = base.clone();
        whole(&mut fork, 5, "r/.git/index.lock", 60);
        rename(&mut fork, 5, "r/.git/index", 61);
        unlink(&mut fork, 4, 61, Some(5));
        let landed = land(&base, &base, &fork);
        assert_eq!(at(&landed, "r/.git/index"), Some(MergeFileIdentity(5)));

        let mut base = repository();
        whole(&mut base, 5, "r/.git/index.lock", 60);
        let mut fork = base.clone();
        rename(&mut fork, 5, "r/.git/index", 61);
        unlink(&mut fork, 4, 61, Some(5));
        let landed = land(&repository(), &base, &fork);
        assert_eq!(at(&landed, "r/.git/index"), Some(MergeFileIdentity(5)));
        assert_eq!(at(&landed, "r/.git/index.lock"), None);
    }

    /// A bare repository `c` with one object (1), its `HEAD` (2) and a ref (3).
    fn bare() -> Snapshot {
        let mut snapshot = Snapshot::default();
        whole(&mut snapshot, 1, "c/objects/ab/cd", 1);
        whole(&mut snapshot, 2, "c/HEAD", 2);
        whole(&mut snapshot, 3, "c/refs/heads/main", 3);
        snapshot
    }

    /// Acceptance 5: a bare repository's objects, locks and temporary objects cross as a
    /// `.git`'s; a folder with `HEAD` and `objects/` but no `refs/` is no repository.
    #[test]
    fn a_bare_repositorys_files_cross_as_a_git_directorys() {
        let base = bare();
        let mut fork = base.clone();
        unlink(&mut fork, 1, 10, None);
        whole(&mut fork, 4, "c/objects/ab/tmp_obj_1", 11);
        whole(&mut fork, 5, "c/packed-refs.lock", 12);
        let landed = land(&base, &base, &fork);
        assert_eq!(at(&landed, "c/objects/ab/cd"), Some(MergeFileIdentity(1)));
        for id in [4, 5] {
            assert!(!landed.files.contains_key(&MergeFileIdentity(id)), "{id}");
        }

        let mut base = Snapshot::default();
        whole(&mut base, 1, "d/objects/ab/cd", 1);
        whole(&mut base, 2, "d/HEAD", 2);
        let mut fork = base.clone();
        unlink(&mut fork, 1, 10, None);
        let landed = land(&base, &base, &fork);
        assert_eq!(at(&landed, "d/objects/ab/cd"), None);
    }
}
