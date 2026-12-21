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
/// file's bytes or form. The git directory is the innermost of the path's
/// exact `.git` components ([`within_git_dir`]) and its ancestors
/// `is_git_dir` names, the root (`""`) included.
pub fn crossing(path: &str, is_git_dir: impl Fn(&str) -> bool) -> Crossing {
    let Some(inside) = inside_git_dir(path, is_git_dir) else {
        return Crossing::Crosses;
    };
    let name = inside.rsplit('/').next().unwrap_or(inside);
    let in_objects = inside.starts_with("objects/");
    if never_by_name(name, in_objects) {
        Crossing::Never
    } else if in_objects {
        Crossing::KeepsDeletes
    } else {
        Crossing::Crosses
    }
}

/// Whether a file named `name` inside a git directory never crosses: a
/// lock anywhere, a temporary object under `objects/` (`in_objects`). The
/// one home of the names [`crossing`] calls [`Crossing::Never`].
fn never_by_name(name: &str, in_objects: bool) -> bool {
    name.ends_with(".lock")
        || (in_objects && (name.starts_with("tmp_") || name.starts_with(".tmp-")))
}

/// Whether `path`'s name alone may make it a path that never crosses: true
/// for every path [`crossing`] calls [`Crossing::Never`], whatever
/// directories are git directories, so a caller that holds no snapshot
/// keeps only the paths that may never cross before it asks [`crossing`].
pub fn may_never_cross(path: &str) -> bool {
    never_by_name(path.rsplit('/').next().unwrap_or(path), true)
}

/// The part of `path` inside its innermost git directory, `None` outside one:
/// the nearest directory above it that is a `.git` (an exact component, as
/// [`within_git_dir`] reads it) or one `is_git_dir` names, the tree's root
/// (`""`) among them. A submodule's git directory under a `.git`
/// (`.git/modules/<name>`) judges its own files.
fn inside_git_dir(path: &str, is_git_dir: impl Fn(&str) -> bool) -> Option<&str> {
    let mut inside = is_git_dir("").then_some(path);
    for (at, _) in path.match_indices('/') {
        let Some(dir) = path.get(..at) else {
            continue;
        };
        if within_git_dir(dir) == Some("") || is_git_dir(dir) {
            inside = path.get(at + 1..);
        }
    }
    inside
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
                // The tree's root is one too: a volume that is a bare repository.
                if let Some(dir) = path
                    .strip_suffix("/HEAD")
                    .or((*path == "HEAD").then_some(""))
                    && is_dir(joined(dir, "objects"))
                    && is_dir(joined(dir, "refs"))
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

/// `name` in directory `dir`, the root being `""`.
fn joined(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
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

/// Whether the crossing rules leave one identity's change as it is ([`landing`]): neither side
/// holds it live at a `Never` path, and it is not a delete they keep back (live in `base` at a
/// `KeepsDeletes` path, not live in `tip`, and `taken` false for that path: no other file of
/// `tip` took it). `base` and `tip` are its live paths on each side; `is_git_dir` names the bare
/// repositories of either side. A change made on the upstream's current version whose every
/// changed identity crosses as it is lands whole as its own snapshot (R5.5, a fast-forward),
/// with no line judged. Pure and total.
pub fn crosses_as_is(
    base: Option<&str>,
    tip: Option<&str>,
    is_git_dir: impl Fn(&str) -> bool,
    taken: impl FnOnce(&str) -> bool,
) -> bool {
    let never = |path: &str| crossing(path, &is_git_dir) == Crossing::Never;
    if base.is_some_and(never) || tip.is_some_and(never) {
        return false;
    }
    match (base, tip) {
        (Some(path), None) if crossing(path, &is_git_dir) == Crossing::KeepsDeletes => taken(path),
        _ => true,
    }
}

/// What a sync shows of `upstream` to `fork`: the upstream's files live at
/// a `Never` path hidden, and each file live in the fork at a `Never` path
/// shown as the fork holds it (the fork keeps its own); each file live in
/// the fork at a `KeepsDeletes` path whose name the upstream ended (or never
/// had) kept as the fork holds it, where no other upstream file took its
/// path; and each file the upstream holds live at a `KeepsDeletes` path
/// whose name the fork ended shown ended, as the fork holds it (the fork's
/// prune stays the fork's, its landing having kept the upstream's). A kept
/// file brings the fork's directories above it.
pub(crate) fn syncing(upstream: &Snapshot, fork: &Snapshot) -> Result<Snapshot> {
    let bare = Bare::of(&[upstream, fork])?;
    let (mut shown, _) = without_never(upstream, &bare)?;
    for (id, name) in &fork.names {
        let pruned = name.is_ended()?
            && live(upstream, *id)?.is_some_and(|p| bare.crossing(p) == Crossing::KeepsDeletes);
        if pruned {
            shown.files.remove(id);
            shown.names.insert(*id, name.clone());
        }
    }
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

    /// The name test holds for every path that never crosses, wherever its
    /// git directory is, and for no name that crosses whatever it is under.
    #[test]
    fn the_name_test_holds_for_every_path_that_never_crosses() {
        let everywhere = |dir: &str| dir.is_empty() || dir == "c";
        for path in [
            "r/.git/index.lock",
            "x.lock",
            "c/objects/ab/tmp_obj_1",
            "objects/pack/.tmp-1-pack.pack",
        ] {
            assert_eq!(crossing(path, everywhere), Crossing::Never, "{path}");
            assert!(may_never_cross(path), "{path}");
        }
        for path in [
            "a.lock/x",
            "r/.git/index",
            "tmp_dir/x",
            "r/.git/objects/ab/cd",
        ] {
            assert_ne!(crossing(path, everywhere), Crossing::Never, "{path}");
            assert!(!may_never_cross(path), "{path}");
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
        // The innermost git directory judges: a `.git` below a bare one judges its own.
        assert_eq!(
            crossing("c/x/.git/objects/ab", bare),
            Crossing::KeepsDeletes
        );
        assert_eq!(crossing("c/x/.git/HEAD", bare), Crossing::Crosses);
    }

    /// A submodule's git directory under a `.git` (`.git/modules/x`, git's own layout for
    /// `clone --recurse-submodules`) judges its own objects, locks and temporary objects.
    #[test]
    fn a_submodules_git_directory_judges_its_own_files() {
        let module = |dir: &str| dir == "r/.git/modules/x";
        for (path, expected) in [
            ("r/.git/modules/x/objects/ab/cd", Crossing::KeepsDeletes),
            ("r/.git/modules/x/objects/ab/tmp_obj_1", Crossing::Never),
            ("r/.git/modules/x/index.lock", Crossing::Never),
            ("r/.git/modules/x/refs/heads/main", Crossing::Crosses),
            ("r/.git/modules/x/HEAD", Crossing::Crosses),
        ] {
            assert_eq!(crossing(path, module), expected, "{path}");
        }
    }

    /// A volume whose root is a bare repository: its own objects, locks and temporary objects.
    #[test]
    fn a_root_that_is_a_bare_repository_is_a_git_directory() {
        let root = |dir: &str| dir.is_empty();
        assert_eq!(crossing("objects/ab/cd", root), Crossing::KeepsDeletes);
        assert_eq!(crossing("objects/ab/tmp_obj_1", root), Crossing::Never);
        assert_eq!(crossing("packed-refs.lock", root), Crossing::Never);
        assert_eq!(crossing("refs/heads/main", root), Crossing::Crosses);

        let mut base = Snapshot::default();
        whole(&mut base, 1, "objects/ab/cd", 1);
        whole(&mut base, 2, "HEAD", 2);
        whole(&mut base, 3, "refs/heads/main", 3);
        let mut fork = base.clone();
        unlink(&mut fork, 1, 10, None);
        whole(&mut fork, 4, "packed-refs.lock", 11);
        let landed = land(&base, &base, &fork);
        assert_eq!(at(&landed, "objects/ab/cd"), Some(MergeFileIdentity(1)));
        assert!(!landed.files.contains_key(&MergeFileIdentity(4)));
    }

    /// A submodule's objects in a nested repository's `.git`: a fork's prune never lands.
    #[test]
    fn a_submodules_object_delete_never_lands() {
        let mut base = repository();
        whole(&mut base, 5, "r/.git/modules/x/HEAD", 5);
        whole(&mut base, 6, "r/.git/modules/x/objects/ab/cd", 6);
        whole(&mut base, 7, "r/.git/modules/x/refs/heads/main", 7);
        let mut fork = base.clone();
        unlink(&mut fork, 6, 10, None);
        whole(&mut fork, 8, "r/.git/modules/x/objects/ab/tmp_obj_1", 11);
        let landed = land(&base, &base, &fork);
        assert_eq!(
            at(&landed, "r/.git/modules/x/objects/ab/cd"),
            Some(MergeFileIdentity(6))
        );
        assert!(!landed.files.contains_key(&MergeFileIdentity(8)));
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

    /// R17.3: a fork's prune stays the fork's after its landing kept the upstream's object.
    #[test]
    fn a_forks_object_delete_stays_its_own_after_the_sync() {
        let base = repository();
        let mut fork = base.clone();
        unlink(&mut fork, 1, 10, None);
        let landed = land(&base, &base, &fork);
        assert_eq!(
            at(&landed, "r/.git/objects/ab/cd"),
            Some(MergeFileIdentity(1))
        );
        let synced = sync(&landed, &fork);
        assert_eq!(at(&synced, "r/.git/objects/ab/cd"), None);
        assert!(synced.names[&MergeFileIdentity(1)].is_ended().unwrap());
        // Its next landing deletes nothing in the upstream.
        assert_eq!(
            at(&land(&landed, &synced, &synced), "r/.git/objects/ab/cd"),
            Some(MergeFileIdentity(1))
        );
    }

    /// A kept delete never takes a path another file now holds: the landing's and the sync's.
    /// Another object renamed over it (`replaced_by`) takes the path.
    #[test]
    fn a_kept_object_never_takes_a_path_another_file_holds() {
        let path = "r/.git/objects/ab/cd";
        let replaced = |snapshot: &mut Snapshot| {
            whole(snapshot, 19, "r/.git/objects/ab/x", 20);
            rename(snapshot, 19, path, 21);
            unlink(snapshot, 1, 21, Some(19));
        };
        let base = repository();
        let mut fork = base.clone();
        replaced(&mut fork);
        let landed = land(&base, &base, &fork);
        assert_eq!(at(&landed, path), Some(MergeFileIdentity(19)));
        assert!(!landed.files.contains_key(&MergeFileIdentity(1)));

        // The fork holds 1; the upstream renamed 19 over it: 19 shows, 1 is not kept.
        let mut upstream = base.clone();
        replaced(&mut upstream);
        let synced = sync(&upstream, &base);
        assert_eq!(at(&synced, path), Some(MergeFileIdentity(19)));
        assert!(!synced.files.contains_key(&MergeFileIdentity(1)));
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

    /// The whole check `crosses_as_is` replaced: whether [`landing`] leaves both sides as they
    /// are. The test's oracle.
    fn crosses_whole(base: &Snapshot, incoming: &Snapshot) -> bool {
        let same = |a: &Snapshot, b: &Snapshot| {
            a.files == b.files && a.names == b.names && a.dirs == b.dirs
        };
        let (crossed_base, crossed) = landing(base, incoming).unwrap();
        same(&crossed_base, base) && same(&crossed, incoming)
    }

    /// `crosses_as_is` over every changed identity, its repositories judged on both sides
    /// and `taken` a live file of `incoming` at the path.
    fn crosses_streamed(base: &Snapshot, incoming: &Snapshot) -> bool {
        let bare = Bare::of(&[base, incoming]).unwrap();
        let taken = live_paths(incoming).unwrap();
        let ids: BTreeSet<MergeFileIdentity> = base
            .files
            .keys()
            .chain(incoming.files.keys())
            .chain(base.names.keys())
            .chain(incoming.names.keys())
            .copied()
            .collect();
        ids.into_iter()
            .filter(|id| {
                base.files.get(id) != incoming.files.get(id)
                    || base.names.get(id) != incoming.names.get(id)
            })
            .all(|id| {
                crosses_as_is(
                    live(base, id).unwrap(),
                    live(incoming, id).unwrap(),
                    |dir| bare.0.contains(dir),
                    |path| taken.contains(path),
                )
            })
    }

    /// Whether a file sits live at a `Never` path, unchanged, on both sides: the one case the
    /// whole check refused and the streamed check takes (the landing keeps the tree's copy,
    /// which is the change's).
    fn unchanged_never(base: &Snapshot, incoming: &Snapshot) -> bool {
        let bare = Bare::of(&[base, incoming]).unwrap();
        base.files.keys().any(|id| {
            base.files.get(id) == incoming.files.get(id)
                && base.names.get(id) == incoming.names.get(id)
                && live(base, *id)
                    .unwrap()
                    .is_some_and(|path| bare.crossing(path) == Crossing::Never)
        })
    }

    /// The streamed check asks only of the changed identities, and agrees with the whole one
    /// on every change but an unchanged lock on both sides.
    #[test]
    fn crossing_as_is_per_identity_agrees_with_the_whole_landing() {
        let base = repository();
        let mut cases = Vec::new();
        // A plain change: crosses.
        let mut plain = base.clone();
        whole(&mut plain, 9, "notes.md", 9);
        cases.push((base.clone(), plain));
        // A lock made: never.
        let mut lock = base.clone();
        whole(&mut lock, 9, "r/.git/index.lock", 9);
        cases.push((base.clone(), lock.clone()));
        // A lock renamed onto the index.
        let mut renamed = lock.clone();
        unlink(&mut renamed, 4, 10, Some(9));
        rename(&mut renamed, 9, "r/.git/index", 11);
        cases.push((lock.clone(), renamed));
        // An unchanged lock beside a plain change.
        let mut beside = lock.clone();
        whole(&mut beside, 10, "notes.md", 12);
        cases.push((lock.clone(), beside));
        // An object's delete, kept; and one whose path another file took.
        let mut deleted = base.clone();
        unlink(&mut deleted, 1, 10, None);
        cases.push((base.clone(), deleted.clone()));
        let mut took = deleted.clone();
        whole(&mut took, 11, "r/.git/objects/ab/cd", 13);
        cases.push((base.clone(), took));
        // A temporary object written.
        let mut tmp = base.clone();
        whole(&mut tmp, 12, "r/.git/objects/ab/tmp_obj_1", 14);
        cases.push((base.clone(), tmp));
        // A bare repository's object deleted.
        let mut bare_deleted = bare();
        unlink(&mut bare_deleted, 1, 10, None);
        cases.push((bare(), bare_deleted));
        for (n, (base, incoming)) in cases.iter().enumerate() {
            let whole = crosses_whole(base, incoming);
            let streamed = crosses_streamed(base, incoming);
            if whole {
                assert!(streamed, "case {n}: the whole check crosses");
            } else if streamed {
                assert!(
                    unchanged_never(base, incoming),
                    "case {n}: {whole} {streamed}"
                );
            }
        }
        assert!(!crosses_streamed(&cases[1].0, &cases[1].1));
        assert!(crosses_streamed(&cases[3].0, &cases[3].1));
        assert!(!crosses_whole(&cases[3].0, &cases[3].1));
        assert!(!crosses_streamed(&cases[4].0, &cases[4].1));
        assert!(crosses_streamed(&cases[5].0, &cases[5].1));
    }
}
