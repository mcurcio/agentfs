//! Tree history: the builder that makes commits behind the call path, History that owns the
//! store, snapshots read from commits, and checkouts (target git-model §4, §5, §12;
//! docs/trees.md, "History trails the files").

pub(super) mod builder;
pub(super) mod built;
pub(super) mod built_log;
pub(super) mod compactor;
pub(super) mod fast_forward;
pub(super) mod feed;
pub(super) mod format;
pub(super) mod lag;
pub(super) mod message;
pub(super) mod ports;
pub(super) mod refs;
pub(super) mod repack;
pub(super) mod retired;
pub(super) mod take;
pub(super) mod upstreams;
pub(super) mod verify;
pub(super) mod walk;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentfs_contracts::forms::Form;
use agentfs_forms::keep::Stores;
use agentfs_os::inherited_lock::InheritedLock;
use git2::Oid;
use sha1::{Digest as _, Sha1};

use super::pointers::Pointers;
use super::stages::{Timer, Which};
use super::tree::{FileBytes, Shape, Tree};
use super::{Error, Result};
use crate::tree_git::TreeGit;
use agentfs_contracts::TreeId;

/// One tree's object numbers: each named file's object, by its identity's
/// number. The journal's, never history's (git-model §3): a checkpoint holds
/// them as of its built point, and the steps after it move them. Persistent:
/// a batch changes only what its steps moved, and hands the map over in O(1).
pub(in crate::tree_actor) type Objects = imbl::OrdMap<u64, u64>;

/// The object each named file of `shape` is on, by identity.
pub(in crate::tree_actor) fn objects_of(shape: &Shape) -> Result<Objects> {
    #[cfg(test)]
    VISITS.with(|visits| visits.set(visits.get() + 1));
    shape
        .names
        .values()
        .map(|object| Ok((shape.identity_of(*object).ok_or(Error::Format)?.0, *object)))
        .collect()
}

#[cfg(test)]
thread_local! {
    /// How many times this thread visited a whole tree's names
    /// ([`objects_of`]): the unit tests' check that a take costs its own
    /// changes.
    pub(in crate::tree_actor) static VISITS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// [`objects_of`] `after`, from `objects`, those of `before`, which `after`
/// was changed from: only the objects a name or a state moved are visited,
/// so a batch costs its own steps, never every name.
pub(in crate::tree_actor) fn objects_after(
    before: &Shape,
    objects: &Objects,
    after: &Shape,
) -> Result<Objects> {
    let mut next = objects.clone();
    let moved = after.objects_changed_since(before);
    for object in &moved {
        if let Some(id) = before.identity_of(*object)
            && next.get(&id.0) == Some(object)
        {
            next.remove(&id.0);
        }
    }
    for object in &moved {
        if after.is_named(*object) {
            next.insert(after.identity_of(*object).ok_or(Error::Format)?.0, *object);
        }
    }
    Ok(next)
}

/// What one batch moved of one tree's object numbers and locals (directory
/// numbers and times, files' times): the built log's record of them, so a
/// start after a kill folds the checkpoint's objects and locals forward to
/// the built point without reading any tree (the checkpoint branch of
/// `TreeActor::start_history`). O(what the batch moved), never the tree's
/// size, but for a tree the batch made (a fork: every entry) or dropped.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(in crate::tree_actor) struct TreeMoved {
    /// The tree, as the journal writes it (`TreeId`'s text).
    pub tree: String,
    /// The batch dropped the tree (a fork's drop): every other field empty.
    pub dropped: bool,
    /// Each identity whose object the batch set: (identity, object).
    pub objects: Vec<(u64, u64)>,
    /// Each identity the batch left with no object (unnamed, dropped).
    pub unnamed: Vec<u64>,
    /// Each directory whose number or times the batch set, `None` for one
    /// it removed: path (`""` the root) and (number, times).
    pub dirs: Vec<(String, Option<(u64, super::Times)>)>,
    /// Each identity whose file times the batch set, `None` for one it
    /// dropped.
    pub files: Vec<(u64, Option<super::Times>)>,
    /// Each identity whose form the batch set, `None` for one now
    /// [`Form::LINES`] or dropped. Skipped when empty, so a batch of lines
    /// files keeps its bytes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forms: Vec<(u64, Option<Form>)>,
}

impl TreeMoved {
    /// What the batch moved of `tree` from `before` (its shape and objects
    /// at the last built point; `None` for a tree the batch made) to `after`
    /// (`None` for a tree the batch dropped): imbl's diff of the persistent
    /// maps, so O(changes). `None` when nothing moved.
    ///
    /// # Errors
    ///
    /// [`Error::Format`] for an object with no identity.
    pub(in crate::tree_actor) fn between(
        tree: TreeId,
        before: Option<(&Shape, &Objects)>,
        after: Option<(&Shape, &Objects)>,
    ) -> Result<Option<Self>> {
        let mut moved = Self {
            tree: tree.to_string(),
            ..Self::default()
        };
        match (before, after) {
            (None, None) => return Ok(None),
            (Some(_), None) => moved.dropped = true,
            (None, Some((shape, objects))) => {
                moved.objects = objects.iter().map(|(id, object)| (*id, *object)).collect();
                let locals = shape.locals();
                moved.dirs = locals
                    .dirs
                    .into_iter()
                    .map(|(path, local)| (path, Some(local)))
                    .collect();
                moved.files = locals
                    .files
                    .into_iter()
                    .map(|(id, times)| (id, Some(times)))
                    .collect();
                moved.forms = locals
                    .forms
                    .into_iter()
                    .map(|(id, form)| (id, Some(form)))
                    .collect();
            }
            (Some((was, was_objects)), Some((shape, objects))) => {
                moved.diff(was, was_objects, shape, objects)?;
            }
        }
        let empty = Self {
            tree: moved.tree.clone(),
            ..Self::default()
        };
        Ok((moved != empty).then_some(moved))
    }

    /// What moved from `was` to `shape`, two shapes that share what neither
    /// changed: only the diffs of their persistent maps are visited.
    fn diff(
        &mut self,
        was: &Shape,
        was_objects: &Objects,
        shape: &Shape,
        objects: &Objects,
    ) -> Result<()> {
        use imbl::ordmap::DiffItem;
        for item in was_objects.diff(objects) {
            match item {
                DiffItem::Add(id, object)
                | DiffItem::Update {
                    new: (id, object), ..
                } => {
                    self.objects.push((*id, *object));
                }
                DiffItem::Remove(id, _) => self.unnamed.push(*id),
            }
        }
        for item in was.dirs.diff(&shape.dirs) {
            match item {
                DiffItem::Add(path, dir) => {
                    self.dirs
                        .push((path.to_string(), Some((dir.number, dir.times))));
                }
                DiffItem::Update {
                    old,
                    new: (path, dir),
                } => {
                    if (old.1.number, old.1.times) != (dir.number, dir.times) {
                        self.dirs
                            .push((path.to_string(), Some((dir.number, dir.times))));
                    }
                }
                DiffItem::Remove(path, _) => self.dirs.push((path.to_string(), None)),
            }
        }
        // A file's times are kept by identity: each identity an object that
        // moved had, before or after, is read again on both sides.
        let mut touched: BTreeSet<u64> = shape.objects_changed_since(was);
        for item in was.anonymous.diff(&shape.anonymous) {
            match item {
                imbl::ordset::DiffItem::Add(object) | imbl::ordset::DiffItem::Remove(object) => {
                    touched.insert(*object);
                }
            }
        }
        let mut ids: BTreeSet<u64> = touched
            .iter()
            .flat_map(|object| [was.identity_of(*object), shape.identity_of(*object)])
            .flatten()
            .map(|id| id.0)
            .collect();
        ids.extend(self.objects.iter().map(|(id, _)| *id));
        ids.extend(self.unnamed.iter().copied());
        let (was_anonymous, anonymous) = (anonymous_times(was), anonymous_times(shape));
        for id in ids {
            let old = file_times(was, was_objects, &was_anonymous, id);
            let new = file_times(shape, objects, &anonymous, id);
            if old != new {
                self.files.push((id, new));
            }
            let (old, new) = (
                file_form(was, was_objects, id),
                file_form(shape, objects, id),
            );
            if old != new {
                self.forms.push((id, new));
            }
        }
        Ok(())
    }

    /// Moves `objects` and `locals` (every tree's, as a checkpoint holds
    /// them) by this batch's change of its tree: the inverse of
    /// [`TreeMoved::between`], so folding a batch's moves onto its
    /// before-state gives `objects_of` and `Shape::locals` of its
    /// after-state.
    ///
    /// # Errors
    ///
    /// [`Error::Format`] for a tree text that is no [`TreeId`], or a move of a
    /// tree `objects` lacks that the batch did not make.
    pub(in crate::tree_actor) fn apply(
        &self,
        objects: &mut BTreeMap<TreeId, Objects>,
        locals: &mut BTreeMap<TreeId, super::journal::TreeLocals>,
    ) -> Result<()> {
        let tree: TreeId = self.tree.parse().map_err(|_| Error::Format)?;
        if self.dropped {
            objects.remove(&tree);
            locals.remove(&tree);
            return Ok(());
        }
        // A tree the batch made lists every directory, its root among them.
        let made = self
            .dirs
            .iter()
            .any(|(path, dir)| path.is_empty() && dir.is_some());
        if !locals.contains_key(&tree) && !made {
            return Err(Error::Format);
        }
        let tree_objects = objects.entry(tree).or_default();
        for id in &self.unnamed {
            tree_objects.remove(id);
        }
        for (id, object) in &self.objects {
            tree_objects.insert(*id, *object);
        }
        let tree_locals = locals.entry(tree).or_default();
        for (path, dir) in &self.dirs {
            match dir {
                Some(dir) => tree_locals.dirs.insert(path.clone(), *dir),
                None => tree_locals.dirs.remove(path),
            };
        }
        for (id, times) in &self.files {
            match times {
                Some(times) => tree_locals.files.insert(*id, *times),
                None => tree_locals.files.remove(id),
            };
        }
        for (id, form) in &self.forms {
            match form {
                Some(form) => tree_locals.forms.insert(*id, *form),
                None => tree_locals.forms.remove(id),
            };
        }
        Ok(())
    }
}

/// Each anonymous object's times by identity, as [`Shape::locals`] keeps
/// them: a later object wins. O(anonymous objects), which are open files
/// with no name.
fn anonymous_times(shape: &Shape) -> BTreeMap<u64, super::Times> {
    shape
        .anonymous
        .iter()
        .filter_map(|object| Some((shape.identity_of(*object)?.0, *shape.times_of(*object)?)))
        .collect()
}

/// The times [`Shape::locals`] keeps for identity `id`: an anonymous object's
/// (those come after the names), else the named file's `objects` gives it,
/// the last by path as there.
fn file_times(
    shape: &Shape,
    objects: &Objects,
    anonymous: &BTreeMap<u64, super::Times>,
    id: u64,
) -> Option<super::Times> {
    anonymous
        .get(&id)
        .copied()
        .or_else(|| shape.times_of(*objects.get(&id)?).copied())
}

/// The form [`Shape::locals`] keeps for identity `id`: its named file's,
/// where it is not [`Form::LINES`] (an object with no name is lines until
/// its first name).
fn file_form(shape: &Shape, objects: &Objects, id: u64) -> Option<Form> {
    shape
        .form_of(*objects.get(&id)?)
        .filter(|form| !form.is_lines())
}

// What is lost of any pointer's commit, tree and blobs refuses to serve. The
// second pass, on this failure path only, names the pointer.
pub(in crate::tree_actor) fn check_objects(repo: &TreeGit, pointers: &Pointers) -> Result<()> {
    let missing = repo.missing_objects(&pointers.tips())?;
    let Some(first) = missing.first() else {
        return Ok(());
    };
    for (name, tip) in pointers.under(refs::ALL) {
        if let Some(oid) = repo.missing_objects(&[tip])?.first() {
            return Err(Error::MissingObject { name, oid: *oid });
        }
    }
    Err(Error::MissingObject {
        name: refs::ALL.to_owned(),
        oid: *first,
    })
}

// The store's one writer calls it, before any program of its own runs there:
// no one else can own these.
pub(crate) fn remove_stale_locks(gitdir: &Path) -> io::Result<()> {
    fn refs(dir: &Path) -> io::Result<()> {
        if !dir.exists() {
            return Ok(());
        }
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                refs(&entry.path())?;
            } else if entry.file_type()?.is_file()
                && entry.path().extension().is_some_and(|s| s == "lock")
            {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }
    refs(&gitdir.join("refs"))?;
    for name in [
        "HEAD.lock",
        "config.lock",
        "packed-refs.lock",
        "index.lock",
        "objects/pack/multi-pack-index.lock",
    ] {
        let path = gitdir.join(name);
        if path.is_file() {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

/// Makes the store's commit-graph sound before anything reads it. Its lock
/// and its unfinished layers (`tmp_graph_*`) are a killed write's, which git
/// never removes. A file whose bytes are not the ones its closing checksum
/// was taken over takes the whole graph with it: git trusts what a graph
/// says of a commit over the commit itself, so a damaged one would fail
/// every read of a history that is whole. So does a chain, the list of the
/// graph's files, that does not name them: git syncs each file but not the
/// chain, so a power cut can leave it its length and only zeros, which git
/// reads past but its `fsck` fails on. git does without a graph, and the
/// next roll-up writes one (repack.rs). A graph that cannot be read or
/// removed is said, not an error.
pub(in crate::tree_actor) fn settle_commit_graph(gitdir: &Path) {
    let info = gitdir.join("objects").join("info");
    let graphs = info.join("commit-graphs");
    let settle = || -> io::Result<()> {
        let mut files = vec![info.join("commit-graph")];
        match fs::read_dir(&graphs) {
            Ok(entries) => {
                for entry in entries {
                    files.push(entry?.path());
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let mut sound = true;
        for path in files {
            let name = path.file_name().map(|n| n.to_string_lossy());
            let name = name.as_deref().unwrap_or_default();
            if name.starts_with("tmp_graph_") || name == "commit-graph-chain.lock" {
                fs::remove_file(&path)?;
            } else if name == "commit-graph-chain" {
                sound &= chain_holds(&path)?;
            } else {
                sound &= checksum_holds(&path);
            }
        }
        if !sound {
            eprintln!(
                "tree RepackFailed: a commit-graph file of {} is damaged; \
                 the next roll-up writes the graph again",
                gitdir.display()
            );
            drop_commit_graph(gitdir)?;
        }
        Ok(())
    };
    if let Err(e) = settle() {
        eprintln!("tree RepackFailed: {}: {e}", graphs.display());
        if let Err(e) = drop_commit_graph(gitdir) {
            eprintln!("tree RepackFailed: removing {}: {e}", graphs.display());
        }
    }
}

/// Removes the store's commit-graph, in either form git keeps one.
fn drop_commit_graph(gitdir: &Path) -> io::Result<()> {
    let gone = |result: io::Result<()>| match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    };
    let info = gitdir.join("objects").join("info");
    gone(fs::remove_file(info.join("commit-graph")))?;
    gone(fs::remove_dir_all(info.join("commit-graphs")))
}

/// Whether each line of the commit-graph chain at `path` names a file
/// beside it, `graph-<hash>.graph`.
fn chain_holds(path: &Path) -> io::Result<bool> {
    let chain = fs::read(path)?;
    Ok(String::from_utf8_lossy(&chain).lines().all(|hash| {
        hash.len() == 40
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
            && path.with_file_name(format!("graph-{hash}.graph")).is_file()
    }))
}

/// Whether the file at `path` ends with the SHA-1 of what precedes it, as
/// git ends each commit-graph file. A file that is not there holds.
fn checksum_holds(path: &Path) -> bool {
    fn sums(path: &Path) -> io::Result<bool> {
        let mut file = File::open(path)?;
        let Some(body) = file.metadata()?.len().checked_sub(20) else {
            return Ok(false);
        };
        let mut hash = Sha1::new();
        let mut buffer = vec![0; 64 << 10];
        let mut content = (&mut file).take(body);
        loop {
            let read = content.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hash.update(&buffer[..read]);
        }
        let mut end = [0; 20];
        file.read_exact(&mut end)?;
        Ok(hash.finalize()[..] == end)
    }
    match sums(path) {
        Ok(holds) => holds,
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

/// Creates a volume's Git store: the one place that does (clippy.toml).
pub(in crate::tree_actor) fn init_store(
    git_dir: &Path,
    lease: Arc<InheritedLock>,
) -> Result<TreeGit> {
    #[expect(clippy::disallowed_methods, reason = "History's store is made here")]
    Ok(TreeGit::init_with_lease(git_dir, lease)?)
}

/// Opens a volume's Git store for History: the one place that does.
pub(in crate::tree_actor) fn open_store(
    git_dir: &Path,
    lease: Arc<InheritedLock>,
) -> Result<TreeGit> {
    #[expect(clippy::disallowed_methods, reason = "History's store is opened here")]
    Ok(TreeGit::open_with_lease(git_dir, lease)?)
}

/// `tree`'s snapshot as built: its head's, each file on the object its tree's
/// map at the same point gives it. A named file the map lacks is
/// [`Error::Format`].
pub(in crate::tree_actor) fn tree_snapshot(
    repo: &TreeGit,
    at: built::TreeAt<'_>,
) -> Result<agentfs_referee::Snapshot> {
    format::read_tree(repo, at)
}

#[cfg(test)]
thread_local! {
    /// The [`read_trees`] calls this thread made, for tests: a start after a
    /// kill reads every tree once.
    pub(in crate::tree_actor) static TREE_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Every tree as built: each branch's snapshot installed, each file's map
/// from `map` (given its tree, object and path).
pub(in crate::tree_actor) fn read_trees(
    repo: &TreeGit,
    pointers: &Pointers,
    objects: &built::BuiltObjects,
    mut map: impl FnMut(TreeId, u64, &str) -> Result<FileBytes>,
) -> Result<BTreeMap<TreeId, Tree>> {
    #[cfg(test)]
    TREE_READS.with(|n| n.set(n.get() + 1));
    let mut trees = BTreeMap::new();
    for id in refs::branches(pointers)?.into_keys() {
        let mut tree = Tree::default();
        let (snapshot, kept) =
            format::read_tree_kept(repo, built::TreeAt::of(pointers, objects, id)?)?;
        tree.install(
            snapshot,
            |id, _| kept.get(&id).cloned(),
            |_, object, path| map(id, object, path),
        )?;
        trees.insert(id, tree);
    }
    if !trees.contains_key(&TreeId::Root) {
        return Err(Error::Format);
    }
    Ok(trees)
}

/// The commit of every direct save the pointers reach, by its event number,
/// and every one of them history flagged unverified (`verify`): one Git
/// child, its messages folded in as they stream, none held.
pub(in crate::tree_actor) fn owners(
    repo: &TreeGit,
    pointers: &Pointers,
) -> Result<(built::Owners, Vec<verify::Unverified>)> {
    let _timer = Timer::start(Which::EventOwners);
    let mut owners = built::Owners::new();
    let mut flagged = Vec::new();
    repo.for_each_commit_message(&refs::owner_tips(pointers), |oid, message| {
        if let Some(event) = message::direct_event(message) {
            owners.insert(event, oid);
            flagged.extend(verify::Unverified::of_commit(oid, message));
        }
    })?;
    Ok((owners, flagged))
}

/// The state area's directory of links to checked-out files as built
/// (`recording::file_map::BaseFile`).
pub(in crate::tree_actor) const BASES: &str = "bases";

/// Where `tree`'s checkout holds the file named `name`: its `files/` path
/// under `trees/<tree>/` (`format::entry_path`), a keyed file's under
/// `trees/<tree>/keyed-files/`.
pub(in crate::tree_actor) fn checkout_path(root: &Path, tree: TreeId, name: &str) -> PathBuf {
    // `files/<aa>/<bb>/<name>` at `<aa>/<bb>/<name>`; a keyed file's
    // `keyed-files/<aa>/<bb>/<key>` as it is, a folder `files/`' checkout
    // never names.
    let at = format::entry_path(agentfs_forms::ports::Folder::Files.name(), name);
    let at = at.strip_prefix("files/").unwrap_or(&at);
    root.join("trees").join(tree.to_string()).join(at)
}

/// Makes `tree`'s checkout `head`'s files, rewriting only what differs from
/// `previous`, what the checkout holds now: the store's own checkout
/// (lines: `files/` whole, then each keyed file changed). Returns what it
/// holds after.
pub(in crate::tree_actor) fn checkout(
    repo: &TreeGit,
    root: &Path,
    tree: TreeId,
    head: Oid,
    previous: Option<format::CheckedOut>,
) -> Result<format::CheckedOut> {
    let _timer = Timer::start(Which::Checkout);
    let mut out = ports::PrivateCheckout::new(repo, root, tree, head, previous);
    let blobs = ports::Blobs::default();
    let to = ports::GitCommit::new(repo, head, &blobs)?;
    Stores::new().check_out(&to, &mut out)?;
    out.files()
}

/// The marker blob of a sync queue entry, written at create.
pub(in crate::tree_actor) fn sync_marker() -> Oid {
    Oid::hash_object(git2::ObjectType::Blob, b"sync").unwrap_or(Oid::ZERO_SHA1)
}

/// What a cut-short build, a killed repack or a killed fetch left in the
/// store, which nothing names: fast-import's and index-pack's temporary packs, `.keep` files, an index without its
/// pack, and `git repack`'s `.tmp-*` files.
pub(crate) fn clean_packs(gitdir: &Path) -> io::Result<()> {
    let dir = gitdir.join("objects").join("pack");
    let Ok(entries) = fs::read_dir(&dir) else {
        return Ok(());
    };
    for entry in entries {
        let path = entry?.path();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let orphan_index =
            path.extension().is_some_and(|e| e == "idx") && !path.with_extension("pack").exists();
        if name.starts_with("tmp_")
            || name.starts_with(".tmp-")
            || path.extension().is_some_and(|e| e == "keep")
            || orphan_index
        {
            fs::remove_file(&path)?;
        }
    }
    File::open(&dir)?.sync_all()
}
