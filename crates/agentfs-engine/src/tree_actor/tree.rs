//! A tree's state as the actor and the builder hold it: its overlay of names, directories,
//! objects and files over a built shape, the saved tree and the tree the landing rules read
//! (docs/target-architecture/git-model.md §5, §7, §12).

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::{Bound, Deref};
use std::sync::{Arc, OnceLock};

use git2::Oid;

use super::history::format::{self, keyed};
use super::history::message::Envelope;
use super::history::retired::Retired;
use super::journal::{
    ApplyRecord, Change, PointGroup, PointMember, SaveOutcome, TakeRecord, TreeLocals,
};
use super::meta::Times;
use super::recording::FileMap;
use super::{Error, Result};
use crate::tree_git::TreeGit;
use agentfs_contracts::forms::{Form, GroupKind};
use agentfs_contracts::meta::{Attrs, Kind, Meta, Perm};
use agentfs_contracts::paths::parent_of;
use agentfs_forms::keep::{FileValue, Stores};
use agentfs_referee::{EventNumber, MergeFileIdentity, NameHistory, queue};

/// A built file's map and, once built, its blob. A new map is a new value,
/// so a blob found once holds for as long as the map is shared, and for
/// every map of the same bytes made from it ([`FileBytes::with_map`]): a
/// build stores only the blobs of the files it changed.
#[derive(Debug, Default)]
pub(super) struct FileBytes {
    map: FileMap,
    blob: Arc<OnceLock<Oid>>,
    /// Laid out: the bytes are the file's entries in history (a member's
    /// pieces), and the map holds only their length. A layout never reads
    /// them; a commit carries the entries from the commit it builds on.
    laid: bool,
}

impl FileBytes {
    /// The bytes' blob, once one is known to be stored.
    pub(super) fn known_blob(&self) -> Option<Oid> {
        self.blob.get().copied()
    }

    /// The same bytes' one key: every map made from these by
    /// [`FileBytes::with_map`] shares it, so a batch feeds their blob once.
    pub(super) fn bytes_key(&self) -> *const OnceLock<Oid> {
        Arc::as_ptr(&self.blob)
    }

    /// Where the bytes' stored blob is noted: every map made from these by
    /// [`FileBytes::with_map`] shares it.
    pub(super) fn blob_slot(&self) -> Arc<OnceLock<Oid>> {
        Arc::clone(&self.blob)
    }
}

impl FileBytes {
    /// The same bytes on another map (a rebase), keeping the blob, and
    /// laid out where these are.
    pub(super) fn with_map(&self, map: FileMap) -> Self {
        Self {
            map,
            blob: Arc::clone(&self.blob),
            laid: self.laid,
        }
    }

    /// `len` bytes laid out: history holds them as the file's entries
    /// (a member's pieces), and nothing here holds them.
    pub(super) fn laid(len: u64) -> Self {
        Self {
            map: FileMap::as_before(len),
            blob: Arc::default(),
            laid: true,
        }
    }

    /// Whether the bytes are laid out ([`FileBytes::laid`]): no layout may
    /// read them.
    pub(super) fn is_laid(&self) -> bool {
        self.laid
    }
}

impl From<FileMap> for FileBytes {
    fn from(map: FileMap) -> Self {
        Self {
            map,
            blob: Arc::default(),
            laid: false,
        }
    }
}

impl Deref for FileBytes {
    type Target = FileMap;

    fn deref(&self) -> &FileMap {
        &self.map
    }
}

/// One shared path string: every index of a tree holds the same allocation,
/// and so do the actor's overlay and the builder's shape it rests on. Orders,
/// compares and hashes as its text.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct PathName(Arc<str>);

impl Borrow<str> for PathName {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl Deref for PathName {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PathName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for PathName {
    fn from(path: &str) -> Self {
        Self(Arc::from(path))
    }
}

impl From<String> for PathName {
    fn from(path: String) -> Self {
        Self(Arc::from(path))
    }
}

/// What one changed entry of the overlay holds in memory, measured
/// (`tests/tree_overlay_alloc.rs` holds it to the allocation a create's
/// entries make): [`SavedTree::overlay_bytes`]'s unit.
pub(super) const OVERLAY_ENTRY_BYTES: u64 = 256;

/// The step an overlay entry is noted at before its step is known: a save,
/// a map or an object dropped, none of which is given its step. Sealed to the
/// actor's last record at a built event ([`SavedTree::seal`]), so it is never
/// dropped before the build that covers it.
const UNSEALED: EventNumber = EventNumber::new(u64::MAX);

/// The overlay's changed layer of one index: each key this actor's steps
/// changed since the built point the index rests on, with the last step that
/// changed it. `None` for the builder's own shapes, which rest on nothing.
/// Persistent, as the indexes are: a tree's copy (a fork's) is O(1).
#[derive(Clone, Debug)]
struct Changed<K: Clone + Ord>(Option<imbl::OrdMap<K, EventNumber>>);

impl<K: Clone + Ord> Default for Changed<K> {
    fn default() -> Self {
        Self(None)
    }
}

impl<K: Ord + Clone> Changed<K> {
    /// How many keys are noted: O(1).
    fn len(&self) -> usize {
        self.0.as_ref().map_or(0, imbl::OrdMap::len)
    }

    fn tracking() -> Self {
        Self(Some(imbl::OrdMap::new()))
    }

    /// `key` changed at `step`: steps come in order, so the last noted is
    /// the latest.
    fn note(&mut self, key: &K, step: EventNumber) {
        if let Some(changed) = &mut self.0 {
            changed.insert(key.clone(), step);
        }
    }

    /// Every entry noted at no known step is noted at `last`.
    fn seal(&mut self, last: EventNumber) {
        let Some(changed) = &mut self.0 else { return };
        let unsealed: Vec<K> = changed
            .iter()
            .filter(|(_, step)| **step == UNSEALED)
            .map(|(key, _)| key.clone())
            .collect();
        for key in unsealed {
            changed.insert(key, last);
        }
    }

    /// The keys changed after `through`, with their steps: what a build
    /// through `through` does not hold yet.
    fn after(&self, through: EventNumber) -> impl Iterator<Item = (&K, EventNumber)> {
        self.0
            .iter()
            .flatten()
            .filter(move |(_, step)| **step > through)
            .map(|(key, step)| (key, *step))
    }
}

/// A tree's names, by path and by object: a view's lookups by name and by
/// inode cost one map lookup, not a scan of the tree. Reads go through
/// `Deref` to the map by path; every change goes through these methods, so
/// the two maps cannot disagree. Persistent maps: a copy shares every node
/// and costs O(1), a change copies only its path. The actor's names are an
/// overlay: the builder's names at the built point, with each path changed
/// since laid over them ([`SavedTree::rebuilt`]).
#[derive(Clone, Debug, Default)]
pub(super) struct Names {
    by_path: imbl::OrdMap<PathName, u64>,
    /// One entry per (object, path), not a set per object: a set's node costs
    /// hundreds of bytes for the one path most objects have.
    by_object: imbl::OrdSet<(u64, PathName)>,
    /// How many paths history keys ([`keyed`]): kept at each change, so a
    /// commit's format is an O(1) look ([`Tree::envelope`]).
    keyed: usize,
    changed: Changed<PathName>,
}

impl Names {
    pub(super) fn insert(&mut self, path: PathName, object: u64, step: EventNumber) -> Option<u64> {
        self.changed.note(&path, step);
        self.put(path, object)
    }

    pub(super) fn remove(&mut self, path: &str, step: EventNumber) -> Option<u64> {
        let (path, object) = self.take(path)?;
        self.changed.note(&path, step);
        Some(object)
    }

    fn put(&mut self, path: PathName, object: u64) -> Option<u64> {
        let replaced = self.by_path.insert(path.clone(), object);
        match replaced {
            Some(replaced) => {
                self.by_object.remove(&(replaced, path.clone()));
            }
            None if keyed(&path) => self.keyed += 1,
            None => {}
        }
        self.by_object.insert((object, path));
        replaced
    }

    /// `path` removed from both maps and the count, unnoted.
    fn take(&mut self, path: &str) -> Option<(PathName, u64)> {
        let (path, object) = self.by_path.remove_with_key(path)?;
        self.by_object.remove(&(object, path.clone()));
        if keyed(&path) {
            self.keyed -= 1;
        }
        Some((path, object))
    }

    /// Whether any path is keyed in history: O(1).
    fn holds_keyed(&self) -> bool {
        self.keyed > 0
    }

    fn clear(&mut self, step: EventNumber) {
        if self.changed.0.is_some() {
            let paths: Vec<PathName> = self.by_path.keys().cloned().collect();
            for path in &paths {
                self.changed.note(path, step);
            }
        }
        self.by_path.clear();
        self.by_object.clear();
        self.keyed = 0;
    }

    /// The paths naming `object`, in path order.
    pub(super) fn of(&self, object: u64) -> impl Iterator<Item = &str> {
        self.by_object
            .range((object, PathName::from(""))..)
            .take_while(move |(o, _)| *o == object)
            .map(|(_, path)| &**path)
    }

    /// `built`'s names with every path this overlay changed after `through`
    /// as this overlay has it.
    fn rebuilt(&self, built: &Self, through: EventNumber) -> Self {
        let mut next = Self {
            by_path: built.by_path.clone(),
            by_object: built.by_object.clone(),
            keyed: built.keyed,
            changed: Changed::tracking(),
        };
        for (path, step) in self.changed.after(through) {
            match self.by_path.get(path) {
                Some(object) => {
                    next.put(path.clone(), *object);
                }
                None => {
                    next.take(path);
                }
            }
            next.changed.note(path, step);
        }
        next
    }
}

impl Deref for Names {
    type Target = imbl::OrdMap<PathName, u64>;

    fn deref(&self) -> &imbl::OrdMap<PathName, u64> {
        &self.by_path
    }
}

/// One directory of a tree: its number (its mkdir record's; the root's is 0
/// and never an inode's), its metadata and times, and how many directories
/// it holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DirState {
    pub(super) number: u64,
    pub(super) meta: Meta,
    pub(super) times: Times,
    pub(super) subdirs: u32,
}

/// A tree's directories, by path (`""` the root) and by number: a view's
/// lookups cost one map lookup. Reads go through `Deref` to the map by path;
/// every change goes through these methods, so the two maps cannot disagree.
/// Persistent maps and an overlay, as [`Names`].
#[derive(Clone, Debug, Default)]
pub(super) struct Dirs {
    by_path: imbl::OrdMap<PathName, DirState>,
    by_number: imbl::OrdMap<u64, PathName>,
    changed: Changed<PathName>,
}

impl Dirs {
    fn insert(&mut self, path: PathName, state: DirState, step: EventNumber) {
        self.changed.note(&path, step);
        self.put(path, state);
    }

    fn put(&mut self, path: PathName, state: DirState) {
        if let Some(old) = self.by_path.remove(&path) {
            self.unnumber(old.number, &path);
        }
        if !path.is_empty() {
            self.by_number.insert(state.number, path.clone());
        }
        self.by_path.insert(path, state);
    }

    /// Drops `number`'s entry while it names `path`: a directory renamed in
    /// an overlay may already be numbered at its new path.
    fn unnumber(&mut self, number: u64, path: &str) {
        if self.by_number.get(&number).is_some_and(|at| &**at == path) {
            self.by_number.remove(&number);
        }
    }

    fn remove(&mut self, path: &str, step: EventNumber) -> Option<DirState> {
        let (path, state) = self.by_path.remove_with_key(path)?;
        self.unnumber(state.number, &path);
        self.changed.note(&path, step);
        Some(state)
    }

    /// The directory's state, to change all but its number.
    fn get_mut(&mut self, path: &str, step: EventNumber) -> Option<&mut DirState> {
        if self.changed.0.is_some() {
            let (key, _) = self.by_path.get_key_value(path)?;
            let key = key.clone();
            self.changed.note(&key, step);
        }
        self.by_path.get_mut(path)
    }

    /// The path of directory `number`; never the root's.
    pub(super) fn path_of(&self, number: u64) -> Option<&str> {
        self.by_number.get(&number).map(|path| &**path)
    }

    fn clear(&mut self, step: EventNumber) {
        if self.changed.0.is_some() {
            let paths: Vec<PathName> = self.by_path.keys().cloned().collect();
            for path in &paths {
                self.changed.note(path, step);
            }
        }
        self.by_path.clear();
        self.by_number.clear();
    }

    /// As [`Names::rebuilt`].
    fn rebuilt(&self, built: &Self, through: EventNumber) -> Self {
        let mut next = Self {
            by_path: built.by_path.clone(),
            by_number: built.by_number.clone(),
            changed: Changed::tracking(),
        };
        for (path, step) in self.changed.after(through) {
            match self.by_path.get(path) {
                Some(state) => next.put(path.clone(), state.clone()),
                None => {
                    if let Some(state) = next.by_path.remove(path) {
                        next.unnumber(state.number, path);
                    }
                }
            }
            next.changed.note(path, step);
        }
        next
    }
}

impl Deref for Dirs {
    type Target = imbl::OrdMap<PathName, DirState>;

    fn deref(&self) -> &imbl::OrdMap<PathName, DirState> {
        &self.by_path
    }
}

/// One object's merge identity, explicit: never "absent means the object".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Identity {
    /// No identity: no merge file is on the object.
    None,
    /// The object's own: the identity numbered as the object.
    Own,
    /// Another's: a fresh name renamed over a file took that file's.
    Merged(MergeFileIdentity),
}

impl Identity {
    /// `object`'s identity `id`, as this type keeps it.
    const fn of(object: u64, id: MergeFileIdentity) -> Self {
        if id.0 == object {
            Self::Own
        } else {
            Self::Merged(id)
        }
    }

    /// The identity this is of `object`, if any.
    const fn of_object(self, object: u64) -> Option<MergeFileIdentity> {
        match self {
            Self::None => None,
            Self::Own => Some(MergeFileIdentity(object)),
            Self::Merged(id) => Some(id),
        }
    }
}

/// One object's state: its metadata, times, whether its name is fresh (made
/// by this tree's own create, never moved since), its merge identity and
/// its form, Rules' answer when it was named, which it keeps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ObjectState {
    pub(super) meta: Meta,
    pub(super) times: Times,
    pub(super) fresh: bool,
    pub(super) identity: Identity,
    pub(super) form: Form,
}

/// A tree's objects' states by object number: persistent, and an overlay, as
/// [`Names`].
#[derive(Clone, Debug, Default)]
struct Objects {
    map: imbl::OrdMap<u64, ObjectState>,
    changed: Changed<u64>,
}

impl Objects {
    fn get(&self, object: u64) -> Option<&ObjectState> {
        self.map.get(&object)
    }

    fn get_mut(&mut self, object: u64, step: EventNumber) -> Option<&mut ObjectState> {
        let state = self.map.get_mut(&object)?;
        self.changed.note(&object, step);
        Some(state)
    }

    fn insert(&mut self, object: u64, state: ObjectState, step: EventNumber) {
        self.changed.note(&object, step);
        self.map.insert(object, state);
    }

    fn remove(&mut self, object: u64, step: EventNumber) {
        if self.map.remove(&object).is_some() {
            self.changed.note(&object, step);
        }
    }

    /// As [`Names::rebuilt`].
    fn rebuilt(&self, built: &Self, through: EventNumber) -> Self {
        let mut next = Self {
            map: built.map.clone(),
            changed: Changed::tracking(),
        };
        for (object, step) in self.changed.after(through) {
            match self.map.get(object) {
                Some(state) => {
                    next.map.insert(*object, state.clone());
                }
                None => {
                    next.map.remove(object);
                }
            }
            next.changed.note(object, step);
        }
        next
    }
}

/// What [`Files::rebuilt`] let go, for its caller to drop: the old built
/// layer and the changed maps the built point covers.
type LetGo = (imbl::OrdMap<u64, Arc<TreeFile>>, Vec<Option<FileMap>>);

/// The actor's saved maps by object: the builder's files at the built point
/// (`built`, shared, never copied; the actor reads their bytes only) with
/// each map this actor saved, replaced or dropped since laid over them
/// (`changed`, read first).
#[derive(Clone, Default)]
pub(super) struct Files {
    built: imbl::OrdMap<u64, Arc<TreeFile>>,
    /// Persistent, as `built` is: a tree's copy (a fork's) is O(1).
    changed: imbl::OrdMap<u64, (EventNumber, Option<FileMap>)>,
}

impl Files {
    pub(super) fn get(&self, object: &u64) -> Option<&FileMap> {
        match self.changed.get(object) {
            Some((_, map)) => map.as_ref(),
            None => self.built.get(object).map(|file| &*file.bytes),
        }
    }

    /// `object`'s file at the built point, where no step since changed its
    /// map: what history's built head holds of it.
    pub(super) fn built_unchanged(&self, object: &u64) -> Option<&Arc<TreeFile>> {
        if self.changed.contains_key(object) {
            return None;
        }
        self.built.get(object)
    }

    /// The map, to change: a built one is first copied into the changed
    /// layer (O(1): a map's pieces are shared).
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "the saved maps' API; tests change maps through it"
        )
    )]
    pub(super) fn get_mut(&mut self, object: &u64) -> Option<&mut FileMap> {
        if !self.changed.contains_key(object) {
            let map = (*self.built.get(object)?.bytes).clone();
            self.changed.insert(*object, (UNSEALED, Some(map)));
        }
        self.changed_mut(object)
    }

    /// The map if it is in the changed layer: none for one the built layer
    /// gives.
    pub(super) fn changed_mut(&mut self, object: &u64) -> Option<&mut FileMap> {
        let (step, map) = self.changed.get_mut(object)?;
        *step = UNSEALED;
        map.as_mut()
    }

    pub(super) fn insert(&mut self, object: u64, map: FileMap) -> Option<FileMap> {
        let old = self.get(&object).cloned();
        self.changed.insert(object, (UNSEALED, Some(map)));
        old
    }

    /// Drops the map: a dropped map stays in the changed layer, as none,
    /// until a build drops it too.
    pub(super) fn remove(&mut self, object: &u64) -> Option<FileMap> {
        let old = self.get(object).cloned();
        if old.is_some() {
            self.changed.insert(*object, (UNSEALED, None));
        }
        old
    }

    /// Runs `f` on each of the changed layer's maps: the built layer's are
    /// the builder's to move.
    pub(super) fn for_each_changed(&mut self, mut f: impl FnMut(&mut FileMap)) {
        let objects: Vec<u64> = self
            .changed
            .iter()
            .filter(|(_, (_, map))| map.is_some())
            .map(|(object, _)| *object)
            .collect();
        for object in objects {
            if let Some((_, Some(map))) = self.changed.get_mut(&object) {
                f(map);
            }
        }
    }

    /// Every object's map, in object order.
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "the saved maps' API; tests read maps through it")
    )]
    pub(super) fn iter(&self) -> impl Iterator<Item = (&u64, &FileMap)> {
        let mut built = self
            .built
            .iter()
            .filter(|(object, _)| !self.changed.contains_key(*object))
            .map(|(object, file)| (object, &*file.bytes))
            .peekable();
        let mut changed = self
            .changed
            .iter()
            .filter_map(|(object, (_, map))| Some((object, map.as_ref()?)))
            .peekable();
        std::iter::from_fn(move || match (built.peek(), changed.peek()) {
            (Some((a, _)), Some((b, _))) if a < b => built.next(),
            (_, Some(_)) => changed.next(),
            (Some(_), None) => built.next(),
            (None, None) => None,
        })
    }

    fn seal(&mut self, last: EventNumber) {
        let unsealed: Vec<u64> = self
            .changed
            .iter()
            .filter(|(_, (step, _))| *step == UNSEALED)
            .map(|(object, _)| *object)
            .collect();
        for object in unsealed {
            if let Some((step, _)) = self.changed.get_mut(&object) {
                *step = last;
            }
        }
    }

    /// `built`'s maps with every map changed after `through` as this has it;
    /// answers what it let go, for the caller to drop.
    fn rebuilt(&mut self, built: &imbl::OrdMap<u64, Arc<TreeFile>>, through: EventNumber) -> LetGo {
        let old = std::mem::replace(&mut self.built, built.clone());
        let mut changed = Vec::new();
        self.changed = std::mem::take(&mut self.changed)
            .into_iter()
            .filter_map(|(object, (step, map))| {
                if step > through {
                    Some((object, (step, map)))
                } else {
                    changed.push(map);
                    None
                }
            })
            .collect();
        (old, changed)
    }
}

#[cfg(test)]
impl std::ops::Index<&u64> for Files {
    type Output = FileMap;

    fn index(&self, object: &u64) -> &FileMap {
        self.get(object).expect("a map for the object")
    }
}

/// `S_ISGID`.
const SET_GROUP_ID: u32 = 0o2000;

/// The prefix every path under directory `dir` starts with.
fn under(dir: &str) -> String {
    if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    }
}

/// `path` with its leading `from` replaced by `to`.
fn moved(path: &str, from: &str, to: &str) -> String {
    format!("{to}{}", &path[from.len()..])
}

/// The keys of `map` that are direct children of the directory whose paths
/// start with `prefix`, in order: a child directory's subtree is jumped
/// over, never walked.
fn direct_children<'a, V>(
    map: &'a imbl::OrdMap<PathName, V>,
    prefix: &'a str,
) -> impl Iterator<Item = (&'a str, &'a V)> + 'a {
    let mut cursor = prefix.to_owned();
    std::iter::from_fn(move || {
        loop {
            let (key, value) = map
                .range::<_, str>((
                    std::ops::Bound::Included(cursor.as_str()),
                    std::ops::Bound::Unbounded,
                ))
                .next()?;
            if !key.starts_with(prefix) {
                return None;
            }
            let rest = &key[prefix.len()..];
            match rest.find('/') {
                // The directory itself (the root's `""`), never its own child.
                _ if rest.is_empty() => cursor = format!("{key}\0"),
                // A deeper entry: past the whole subtree of its child, whose
                // paths all start with `<child>/` ('/' + 1 is '0').
                Some(at) => cursor = format!("{prefix}{}0", &rest[..at]),
                None => {
                    cursor = format!("{key}\0");
                    return Some((&**key, value));
                }
            }
        }
    })
}

/// What a take adds to its tree and numbers ([`taken_number`]), and a
/// group's member, which the actor numbers when a call first reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Taken {
    Dir,
    File,
    Member,
}

/// Every member's object number is at or above this and below
/// [`MEMBERS_END`]: `(1 << 63) | (1 << 61) | …` ([`taken_number`]).
pub(super) const MEMBERS: u64 = (1 << 63) | (1 << 61);
/// The end of the members' numbers.
pub(super) const MEMBERS_END: u64 = (1 << 63) | (1 << 62);

/// How many of each kind one take may add: the index field of
/// [`taken_number`].
pub(super) const TAKEN_INDEX: u64 = 1 << 20;

/// A take adding an entry at a step past this is [`Error::TooLarge`].
pub(super) const TAKEN_STEPS: u64 = 1 << 41;

/// The number of the `index`th entry of `kind` a take at `step` adds that
/// its tree lacks: `(1 << 63) | kind | (step << 20) | index`, kind 0 a
/// directory, `1 << 62` a file and `1 << 61` a member (the actor's, with
/// `step` the next record's number when a call first reports it). A take records directories by path only, and
/// a file new to its tree on no other tree's number, so their numbers are
/// its step's: unique by construction, apart from every create's object
/// (`EventNumber::object`, the top bit clear) and, a file's, from the view's
/// untracked inodes. [`Error::TooLarge`] for an index past [`TAKEN_INDEX`]
/// or a step past [`TAKEN_STEPS`], which would share a number. A
/// directory's number is the same as before files had one.
pub(super) const fn taken_number(kind: Taken, step: EventNumber, index: u64) -> Result<u64> {
    if index >= TAKEN_INDEX || step.get() >= TAKEN_STEPS {
        return Err(Error::TooLarge);
    }
    let kind = match kind {
        Taken::Dir => 0,
        Taken::File => 1 << 62,
        Taken::Member => 1 << 61,
    };
    Ok((1 << 63) | kind | (step.get() << 20) | index)
}

/// The names-level state of one tree, which both projections of the journal
/// keep: the actor's saved state and the builder's trees. [`Shape::apply`] is
/// its one transition. Each file's and link's state is by object (its
/// [`ObjectState`]), each directory's in its [`DirState`]. Every map is
/// persistent: a shape's copy is O(1), so the builder's batch and the actor's
/// saved state share what neither changed. The actor's shape is an overlay
/// on the builder's ([`SavedTree::rebuilt`]).
#[derive(Clone, Debug, Default)]
pub(super) struct Shape {
    pub(super) names: Names,
    pub(super) dirs: Dirs,
    pub(super) anonymous: imbl::OrdSet<u64>,
    objects: Objects,
}

impl Shape {
    /// Adds an object that has no name.
    pub(super) fn add_anonymous(&mut self, object: u64, meta: Meta, at_ns: u64) {
        self.anonymous.insert(object);
        // Lines until its first name is placed (`Change::Link`).
        self.add_object(object, meta, Form::LINES, at_ns, UNSEALED);
    }

    /// A new object's state: its own identity, a fresh name, `form`.
    fn add_object(&mut self, object: u64, meta: Meta, form: Form, at_ns: u64, step: EventNumber) {
        let state = ObjectState {
            meta,
            times: Times::at(at_ns),
            fresh: true,
            identity: Identity::Own,
            form,
        };
        self.objects.insert(object, state, step);
    }

    /// `object`'s state.
    pub(super) fn object(&self, object: u64) -> Option<&ObjectState> {
        self.objects.get(object)
    }

    /// `object`'s merge identity, if it has one.
    pub(super) fn identity_of(&self, object: u64) -> Option<MergeFileIdentity> {
        self.object(object)?.identity.of_object(object)
    }

    /// Whether `object`'s name is fresh: made by this tree's own create and
    /// never moved since.
    pub(super) fn is_fresh(&self, object: u64) -> bool {
        self.object(object).is_some_and(|state| state.fresh)
    }

    /// Every object whose name is fresh, in order.
    pub(super) fn fresh_objects(&self) -> impl Iterator<Item = u64> {
        self.objects
            .map
            .iter()
            .filter(|(_, state)| state.fresh)
            .map(|(object, _)| *object)
    }

    /// `object`'s form: Rules' answer when it was named, kept for its life.
    pub(super) fn form_of(&self, object: u64) -> Option<Form> {
        self.object(object).map(|state| state.form)
    }

    /// `object`'s metadata: the read the call path and the journal use, so
    /// the per-object state can change shape behind it.
    pub(super) fn meta_of(&self, object: u64) -> Option<&Meta> {
        self.object(object).map(|state| &state.meta)
    }

    /// `object`'s times, as [`Shape::meta_of`].
    pub(super) fn times_of(&self, object: u64) -> Option<&Times> {
        self.object(object).map(|state| &state.times)
    }

    /// The overlay's changed layer, kept from now on: the actor's shape.
    fn tracked(&self) -> Self {
        let mut shape = self.clone();
        shape.names.changed = Changed::tracking();
        shape.dirs.changed = Changed::tracking();
        shape.objects.changed = Changed::tracking();
        shape
    }

    /// As [`SavedTree::rebuilt`]: the anonymous objects are this shape's.
    fn rebuilt(&self, built: &Self, through: EventNumber) -> Self {
        Self {
            names: self.names.rebuilt(&built.names, through),
            dirs: self.dirs.rebuilt(&built.dirs, through),
            anonymous: self.anonymous.clone(),
            objects: self.objects.rebuilt(&built.objects, through),
        }
    }

    /// Every object a path or an object's state names differently here than
    /// in `before`: O(changes) where the two share their maps' nodes, as a
    /// shape and the copy it was changed from do.
    pub(super) fn objects_changed_since(&self, before: &Shape) -> BTreeSet<u64> {
        let mut changed = BTreeSet::new();
        for item in before.names.by_path.diff(&self.names.by_path) {
            match item {
                imbl::ordmap::DiffItem::Add(_, object)
                | imbl::ordmap::DiffItem::Remove(_, object) => {
                    changed.insert(*object);
                }
                imbl::ordmap::DiffItem::Update { old, new } => {
                    changed.insert(*old.1);
                    changed.insert(*new.1);
                }
            }
        }
        for item in before.objects.map.diff(&self.objects.map) {
            let object = match item {
                imbl::ordmap::DiffItem::Add(object, _)
                | imbl::ordmap::DiffItem::Remove(object, _) => object,
                imbl::ordmap::DiffItem::Update { new, .. } => new.0,
            };
            changed.insert(*object);
        }
        changed
    }

    /// Names `object` at `path`, its identity `id`: a test's tree, built
    /// without the steps that would make it.
    #[cfg(test)]
    pub(super) fn name(&mut self, path: &str, object: u64, id: MergeFileIdentity) {
        self.names.insert(path.into(), object, UNSEALED);
        let state = ObjectState {
            meta: super::meta::TEST_FILE,
            times: Times::default(),
            fresh: false,
            identity: Identity::of(object, id),
            form: Form::LINES,
        };
        self.objects.insert(object, state, UNSEALED);
    }

    /// No object's name is fresh, an unnamed object's included.
    fn clear_fresh(&mut self, step: EventNumber) {
        let fresh: Vec<u64> = self
            .objects
            .map
            .iter()
            .filter(|(_, state)| state.fresh)
            .map(|(object, _)| *object)
            .collect();
        for object in fresh {
            if let Some(state) = self.objects.get_mut(object, step) {
                state.fresh = false;
            }
        }
    }

    fn seal(&mut self, last: EventNumber) {
        self.names.changed.seal(last);
        self.dirs.changed.seal(last);
        self.objects.changed.seal(last);
    }

    /// The paths naming `object`, in path order.
    pub(super) fn paths_of(&self, object: u64) -> impl Iterator<Item = &str> {
        self.names.of(object)
    }

    /// Whether any name reaches `object`. One no name reaches is an orphan: its close saves
    /// nothing and its opens hold no keys.
    pub(super) fn is_named(&self, object: u64) -> bool {
        self.paths_of(object).next().is_some()
    }

    /// What `path` names: a file's or link's kind, or a directory.
    pub(super) fn kind_at(&self, path: &str) -> Option<Kind> {
        if self.dirs.contains_key(path) {
            return Some(Kind::Dir);
        }
        let object = self.names.get(path)?;
        Some(self.meta_of(*object).map_or(Kind::File, |meta| meta.kind))
    }

    /// The entries directly in directory `dir`, in name order: each one's
    /// name, number (a file's or link's object, a directory's number) and
    /// kind, the `skip`th on, at most `count`. Read from the sorted maps,
    /// jumping over each child directory's subtree.
    pub(super) fn children(
        &self,
        dir: &str,
        skip: usize,
        count: usize,
    ) -> Vec<(String, u64, Kind)> {
        self.children_where(dir, (skip, count), |_, _| true)
    }

    /// The listing above of the entries `keep` keeps, counted
    /// after it: one batch of a filtered listing.
    pub(super) fn children_where(
        &self,
        dir: &str,
        (skip, count): (usize, usize),
        keep: impl Fn(u64, Kind) -> bool,
    ) -> Vec<(String, u64, Kind)> {
        let prefix = under(dir);
        let mut files = direct_children(&*self.names, &prefix).peekable();
        let mut dirs = direct_children(&*self.dirs, &prefix).peekable();
        let entries = std::iter::from_fn(move || {
            let take_file = match (files.peek(), dirs.peek()) {
                (Some((f, _)), Some((d, _))) => f < d,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => return None,
            };
            if take_file {
                let (path, object) = files.next()?;
                let kind = self.meta_of(*object).map_or(Kind::File, |m| m.kind);
                Some((path, *object, kind))
            } else {
                let (path, state) = dirs.next()?;
                Some((path, state.number, Kind::Dir))
            }
        });
        entries
            .filter(|(_, number, kind)| keep(*number, *kind))
            .skip(skip)
            .take(count)
            .map(|(path, number, kind)| (path[prefix.len()..].to_owned(), number, kind))
            .collect()
    }

    /// Whether directory `dir` holds no entry.
    fn is_empty_dir(&self, dir: &str) -> bool {
        let prefix = under(dir);
        direct_children(&*self.names, &prefix).next().is_none()
            && direct_children(&*self.dirs, &prefix).next().is_none()
    }

    /// Every entry under directory `dir`: its files' and links' paths with
    /// their objects, and its directories' paths, in path order.
    pub(super) fn descendants(&self, dir: &str) -> (Vec<(String, u64)>, Vec<String>) {
        let prefix = under(dir);
        let files = self
            .names
            .range::<_, str>((Bound::Included(prefix.as_str()), Bound::Unbounded))
            .take_while(|(path, _)| path.starts_with(&prefix))
            .map(|(path, object)| (path.to_string(), *object))
            .collect();
        let dirs = self
            .dirs
            .range::<_, str>((Bound::Included(prefix.as_str()), Bound::Unbounded))
            .take_while(|(path, _)| path.starts_with(&prefix))
            .map(|(path, _)| path.to_string())
            .collect();
        (files, dirs)
    }

    /// [`Error::NotFound`] unless `path`'s parent is a directory of this
    /// tree, [`Error::NotADirectory`] when a file stands where a directory of
    /// its path should be.
    fn check_parent(&self, path: &str) -> Result<()> {
        let mut at = parent_of(path);
        if self.dirs.contains_key(at) {
            return Ok(());
        }
        loop {
            if self.names.contains_key(at) {
                return Err(Error::NotADirectory);
            }
            if self.dirs.contains_key(at) || at.is_empty() {
                return Err(Error::NotFound);
            }
            at = parent_of(at);
        }
    }

    /// The metadata a new entry of `kind` at `path` takes from `attrs`: in a
    /// set-group-ID directory, the directory's group, and a new directory
    /// keeps the set-group-ID bit (Linux's `inode_init_owner`).
    pub(super) fn new_meta(&self, path: &str, kind: Kind, attrs: Attrs) -> Meta {
        let mut meta = Meta::new(kind, attrs);
        if let Some(parent) = self.dirs.get(parent_of(path))
            && parent.meta.mode.bits() & SET_GROUP_ID != 0
        {
            meta.gid = parent.meta.gid;
            if kind == Kind::Dir {
                meta.mode = Perm::from_mode(meta.mode.bits() | SET_GROUP_ID);
            }
        }
        meta
    }

    /// A new entry at `path`: [`Error::Exists`] if one is there, else as
    /// [`Shape::check_parent`].
    pub(super) fn check_new(&self, path: &str) -> Result<()> {
        if self.kind_at(path).is_some() {
            return Err(Error::Exists);
        }
        self.check_parent(path)
    }

    /// Whether `change` applies to this tree, as [`Shape::apply`] would
    /// find: what a step checks before its record, so it applies after.
    ///
    /// # Errors
    ///
    /// As [`Shape::apply`].
    pub(super) fn check(&self, change: &Change) -> Result<()> {
        match change {
            Change::Create { path, .. }
            | Change::Mkdir { path, .. }
            | Change::Symlink { path, .. } => self.check_new(path),
            Change::Link { object, path, .. } => {
                if !self.anonymous.contains(object) {
                    return Err(Error::NotFound);
                }
                self.check_new(path)
            }
            Change::Rmdir { path, .. } => match self.kind_at(path) {
                _ if path.is_empty() => Err(Error::Name),
                Some(Kind::Dir) if self.is_empty_dir(path) => Ok(()),
                Some(Kind::Dir) => Err(Error::NotEmpty),
                Some(_) => Err(Error::NotADirectory),
                None => Err(Error::NotFound),
            },
            Change::Unlink { path, .. } => match self.kind_at(path) {
                Some(Kind::Dir) => Err(Error::IsADirectory),
                Some(_) => Ok(()),
                None => Err(Error::NotFound),
            },
            Change::Rename { from, to, .. } => self.check_rename(from, to),
            Change::SetMeta { path, meta, .. } => match self.kind_at(path) {
                Some(kind) if kind == meta.kind => Ok(()),
                Some(_) => Err(Error::Format),
                None => Err(Error::NotFound),
            },
            Change::SetTimes { path, .. } => self.kind_at(path).map(drop).ok_or(Error::NotFound),
            Change::Replace { path, meta, .. } => match self.kind_at(path) {
                _ if meta.kind != Kind::File => Err(Error::Format),
                Some(Kind::File) => Ok(()),
                Some(Kind::Dir) => Err(Error::IsADirectory),
                Some(Kind::Symlink) => Err(Error::Invalid),
                None => self.check_parent(path),
            },
            Change::Point { .. } => {
                for member in change.point_members() {
                    match self.names.get(member.path.as_str()) {
                        Some(object) if *object == member.object => {}
                        Some(object) if self.is_member(*object) => {}
                        Some(_) => return Err(Error::Exists),
                        None if self.dirs.contains_key(member.path.as_str()) => {
                            return Err(Error::IsADirectory);
                        }
                        None => self.check_parent(&member.path)?,
                    }
                }
                Ok(())
            }
            // Each entry is checked as it applies, on the shape the ones
            // before it left: the call path tries the whole on a copy first.
            Change::Save { .. }
            | Change::Fork { .. }
            | Change::Rows
            | Change::Drop { .. }
            | Change::Take { .. }
            | Change::Apply { .. }
            | Change::Outside { .. } => Ok(()),
        }
    }

    /// Every member the shape names: its path and form, by the members'
    /// numbers only ([`MEMBERS`]).
    pub(super) fn members(&self) -> Vec<(String, Form)> {
        self.objects
            .map
            .range(MEMBERS..MEMBERS_END)
            .flat_map(|(object, state)| {
                self.paths_of(*object)
                    .map(|path| (path.to_owned(), state.form))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Whether `object` is a group's member: its form is recorded at points.
    pub(super) fn is_member(&self, object: u64) -> bool {
        self.form_of(object)
            .is_some_and(|form| form.group().is_some())
    }

    /// The members of the group whose main path is `group` this shape
    /// names, each path with its object.
    pub(super) fn group_members(&self, group: &str) -> Vec<(String, u64)> {
        self.names
            .range::<_, str>((Bound::Included(group), Bound::Unbounded))
            .take_while(|(path, _)| path.starts_with(group))
            .filter(|(path, object)| {
                self.form_of(**object)
                    .and_then(|form| form.group())
                    .and_then(|of| of.kind.member(path))
                    .is_some_and(|(main, _)| main == group)
            })
            .map(|(path, object)| (path.to_string(), *object))
            .collect()
    }

    /// Whether a name of the group whose main path is `main` is an entry of
    /// this shape that is no member of it: a file of another form, a link
    /// or a directory, which keeps the group from being adopted.
    pub(super) fn holds_other_at_group(&self, kind: GroupKind, main: &str) -> bool {
        let at = |path: &str| kind.role(main, path).is_some();
        self.names
            .range::<_, str>((Bound::Included(main), Bound::Unbounded))
            .take_while(|(path, _)| path.starts_with(main))
            .any(|(path, object)| at(path) && !self.is_member(*object))
            || self
                .dirs
                .range::<_, str>((Bound::Included(main), Bound::Unbounded))
                .take_while(|(path, _)| path.starts_with(main))
                .any(|(path, _)| at(path))
    }

    /// A rename's errors, as POSIX gives them.
    fn check_rename(&self, from: &str, to: &str) -> Result<()> {
        let kind = self.kind_at(from).ok_or(Error::NotFound)?;
        if from == to {
            return Ok(());
        }
        self.check_parent(to)?;
        let replaced = self.kind_at(to);
        match (kind, replaced) {
            (Kind::Dir, _) if to.starts_with(&under(from)) => Err(Error::Invalid),
            (Kind::Dir, Some(Kind::Dir)) if !self.is_empty_dir(to) => Err(Error::NotEmpty),
            (Kind::Dir, Some(Kind::File | Kind::Symlink)) => Err(Error::NotADirectory),
            (Kind::File | Kind::Symlink, Some(Kind::Dir)) => Err(Error::IsADirectory),
            _ => Ok(()),
        }
    }

    /// The keys a change to `object` touches, as a set.
    pub(super) fn keys(&self, object: u64) -> BTreeSet<queue::Key> {
        let mut keys = BTreeSet::new();
        self.keys_of(object, &mut keys);
        keys
    }

    /// The keys a tree's write-opens hold (R9): each open object's identity and every path naming
    /// it; an object no name reaches holds none.
    pub(super) fn held(&self, open_objects: impl IntoIterator<Item = u64>) -> BTreeSet<queue::Key> {
        let mut keys = BTreeSet::new();
        for object in open_objects {
            if self.is_named(object) {
                self.keys_of(object, &mut keys);
            }
        }
        keys
    }

    /// The keys a change to `object` touches: its identity and every path naming it, and a
    /// member's group at each ([`Shape::name_keys`]).
    fn keys_of(&self, object: u64, keys: &mut BTreeSet<queue::Key>) {
        if let Some(id) = self.identity_of(object) {
            keys.insert(queue::Key::File(id));
        }
        for path in self.paths_of(object) {
            self.name_keys(object, path, keys);
        }
    }

    /// The keys `object` at `path` touches: the name's, and the group's of a file whose value
    /// is opaque (a member, R16.3; a file kept whole): a decision locks such a file by its
    /// group's key alone, so every step that changes it touches the key that decision reads
    /// ([`agentfs_referee::touches`]).
    fn name_keys(&self, object: u64, path: &str, keys: &mut BTreeSet<queue::Key>) {
        keys.insert(queue::Key::Name(path.to_owned()));
        if self.is_member(object) || self.form_of(object).is_some_and(|form| form.opaque()) {
            keys.insert(queue::group(path));
        }
    }

    /// Directory `dir`'s entries changed at `at_ns`: its mtime and ctime move.
    fn dir_modified(&mut self, dir: &str, at_ns: u64, step: EventNumber) {
        if let Some(state) = self.dirs.get_mut(dir, step) {
            state.times.modified(at_ns);
        }
    }

    fn object_changed(&mut self, object: u64, at_ns: u64, step: EventNumber) {
        if let Some(state) = self.objects.get_mut(object, step) {
            state.times.changed(at_ns);
        }
    }

    /// Adds a file or link object at `path`, new at `at_ns`.
    fn add_named(
        &mut self,
        path: &str,
        object: u64,
        (meta, form): (Meta, Form),
        at_ns: u64,
        step: EventNumber,
    ) {
        self.names.insert(path.into(), object, step);
        self.add_object(object, meta, form, at_ns, step);
        self.dir_modified(parent_of(path), at_ns, step);
    }

    fn add_dir(&mut self, path: &str, number: u64, meta: Meta, at_ns: u64, step: EventNumber) {
        self.dirs.insert(
            path.into(),
            DirState {
                number,
                meta,
                times: Times::at(at_ns),
                subdirs: 0,
            },
            step,
        );
        let parent = parent_of(path);
        if let Some(state) = self.dirs.get_mut(parent, step) {
            state.subdirs += 1;
        }
        self.dir_modified(parent, at_ns, step);
    }

    fn remove_dir(&mut self, path: &str, at_ns: u64, step: EventNumber) -> Option<DirState> {
        let state = self.dirs.remove(path, step)?;
        let parent = parent_of(path);
        if let Some(state) = self.dirs.get_mut(parent, step) {
            state.subdirs = state.subdirs.saturating_sub(1);
        }
        self.dir_modified(parent, at_ns, step);
        Some(state)
    }

    /// The one transition of names, directories, objects, identities, their
    /// metadata and times for a step of this tree, which the actor runs at the
    /// call and the builder at the build; the keys it touched. `at_ns` is the
    /// step's record's time. A fork's step is the caller's (it copies another
    /// tree), and a save's is [`Shape::save`].
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`], [`Error::Exists`], [`Error::NotADirectory`],
    /// [`Error::IsADirectory`], [`Error::NotEmpty`] and [`Error::Invalid`] as
    /// POSIX gives them ([`Shape::check`], before anything changes), and
    /// [`Error::Format`] for a take that would put two files on one object or
    /// leave an entry without its directory.
    pub(super) fn apply(
        &mut self,
        change: &Change,
        step: EventNumber,
        at_ns: u64,
    ) -> Result<BTreeSet<queue::Key>> {
        self.check(change)?;
        let mut keys = BTreeSet::new();
        match change {
            Change::Create {
                path, meta, form, ..
            } => {
                let object = step.object();
                self.add_named(path, object, (*meta, *form), at_ns, step);
                self.keys_of(object, &mut keys);
            }
            Change::Symlink { path, meta, .. } => {
                let object = step.object();
                self.add_named(path, object, (*meta, Form::LINES), at_ns, step);
                self.keys_of(object, &mut keys);
            }
            Change::Mkdir { path, meta, .. } => {
                self.add_dir(path, step.get(), *meta, at_ns, step);
                keys.insert(queue::Key::Name(path.clone()));
            }
            Change::Rmdir { path, .. } => {
                self.remove_dir(path, at_ns, step);
                keys.insert(queue::Key::Name(path.clone()));
            }
            Change::Link {
                object, path, form, ..
            } => {
                self.anonymous.remove(object);
                if let Some(state) = self.objects.get_mut(*object, step) {
                    state.form = *form;
                }
                self.names.insert(path.as_str().into(), *object, step);
                self.object_changed(*object, at_ns, step);
                self.dir_modified(parent_of(path), at_ns, step);
                self.keys_of(*object, &mut keys);
            }
            Change::Rename { from, to, .. } if from == to => {}
            Change::Rename { from, to, .. } if self.dirs.contains_key(from.as_str()) => {
                self.rename_dir(from, to, at_ns, step, &mut keys);
            }
            Change::Rename { from, to, .. } => {
                let object = self
                    .names
                    .get(from.as_str())
                    .copied()
                    .ok_or(Error::NotFound)?;
                self.keys_of(object, &mut keys);
                let replaced = self.names.get(to.as_str()).copied();
                if let Some(replaced) = replaced {
                    self.keys_of(replaced, &mut keys);
                }
                self.names.remove(from, step);
                let (identity, fresh) = match replaced {
                    Some(replaced) if self.is_fresh(object) => {
                        let id = self.identity_of(replaced).ok_or(Error::Format)?;
                        (Some(Identity::of(object, id)), self.is_fresh(replaced))
                    }
                    _ => (None, false),
                };
                if let Some(state) = self.objects.get_mut(object, step) {
                    state.identity = identity.unwrap_or(state.identity);
                    state.fresh = fresh;
                    state.times.changed(at_ns);
                }
                self.names.insert(to.as_str().into(), object, step);
                self.dir_modified(parent_of(from), at_ns, step);
                self.dir_modified(parent_of(to), at_ns, step);
                self.name_keys(object, to, &mut keys);
            }
            Change::Unlink { path, .. } => {
                let object = self
                    .names
                    .get(path.as_str())
                    .copied()
                    .ok_or(Error::NotFound)?;
                self.keys_of(object, &mut keys);
                self.names.remove(path, step);
                self.object_changed(object, at_ns, step);
                self.dir_modified(parent_of(path), at_ns, step);
            }
            Change::SetMeta { path, meta, .. } => {
                if let Some(state) = self.dirs.get_mut(path, step) {
                    state.meta = *meta;
                    state.times.changed(at_ns);
                    keys.insert(queue::Key::Name(path.clone()));
                } else {
                    let object = self
                        .names
                        .get(path.as_str())
                        .copied()
                        .ok_or(Error::NotFound)?;
                    if let Some(state) = self.objects.get_mut(object, step) {
                        state.meta = *meta;
                        state.times.changed(at_ns);
                    }
                    self.keys_of(object, &mut keys);
                }
            }
            Change::SetTimes {
                path, atime, mtime, ..
            } => {
                let times = match self.dirs.get_mut(path, step) {
                    Some(state) => &mut state.times,
                    None => {
                        let object = self
                            .names
                            .get(path.as_str())
                            .copied()
                            .ok_or(Error::NotFound)?;
                        &mut self
                            .objects
                            .get_mut(object, step)
                            .ok_or(Error::NotFound)?
                            .times
                    }
                };
                if let Some(atime) = atime {
                    times.atime_ns = atime.resolve(at_ns);
                }
                if let Some(mtime) = mtime {
                    times.mtime_ns = mtime.resolve(at_ns);
                }
                times.changed(at_ns);
            }
            Change::Take { take, .. } => keys = self.apply_take(take, step, at_ns)?,
            // A save of the file there, with its new metadata; for a new
            // path, a create and then a save.
            Change::Replace {
                path, meta, form, ..
            } => {
                let object = match self.names.get(path.as_str()).copied() {
                    Some(object) => {
                        if let Some(state) = self.objects.get_mut(object, step) {
                            state.meta = *meta;
                        }
                        object
                    }
                    None => {
                        let object = step.object();
                        self.add_named(path, object, (*meta, *form), at_ns, step);
                        object
                    }
                };
                if let Some(state) = self.objects.get_mut(object, step) {
                    state.times.modified(at_ns);
                }
                self.keys_of(object, &mut keys);
            }
            Change::Point { groups, .. } => self.point(groups, (step, at_ns), &mut keys),
            Change::Apply {
                entries, groups, ..
            } => {
                self.apply_entries(entries, (step, at_ns), &mut keys)?;
                self.point(groups, (step, at_ns), &mut keys);
            }
            Change::Save { .. }
            | Change::Fork { .. }
            | Change::Outside { .. }
            | Change::Rows
            | Change::Drop { .. } => {}
        }
        Ok(keys)
    }

    /// [`Shape::apply`] of a take, borrowed where it lies: a fork's start
    /// is applied without being cloned into a [`Change::Take`].
    ///
    /// # Errors
    ///
    /// As [`Shape::apply`] for a take.
    pub(super) fn apply_take(
        &mut self,
        take: &TakeRecord,
        step: EventNumber,
        at_ns: u64,
    ) -> Result<BTreeSet<queue::Key>> {
        let mut keys = BTreeSet::new();
        self.take(take, step, at_ns, &mut keys)?;
        Ok(keys)
    }

    /// An Apply step's entries, in order, each checked on the shape the
    /// ones before it left: a remove as an unlink or an rmdir, a directory
    /// as a mkdir or a chmod, a file as a replace (a link too). The `i`th
    /// directory and file it makes are on its step's taken numbers.
    fn apply_entries(
        &mut self,
        entries: &[ApplyRecord],
        (step, at_ns): (EventNumber, u64),
        keys: &mut BTreeSet<queue::Key>,
    ) -> Result<()> {
        let (mut dirs, mut files) = (0, 0);
        for entry in entries {
            match entry {
                ApplyRecord::Remove { path } => match self.kind_at(path) {
                    _ if path.is_empty() => return Err(Error::Name),
                    Some(Kind::Dir) if self.is_empty_dir(path) => {
                        self.remove_dir(path, at_ns, step);
                        keys.insert(queue::Key::Name(path.clone()));
                    }
                    Some(Kind::Dir) => return Err(Error::NotEmpty),
                    Some(_) => {
                        let object = self
                            .names
                            .get(path.as_str())
                            .copied()
                            .ok_or(Error::NotFound)?;
                        self.keys_of(object, keys);
                        self.names.remove(path, step);
                        self.object_changed(object, at_ns, step);
                        self.dir_modified(parent_of(path), at_ns, step);
                    }
                    None => return Err(Error::NotFound),
                },
                ApplyRecord::Dir { path, meta } => match self.kind_at(path) {
                    _ if meta.kind != Kind::Dir => return Err(Error::Format),
                    Some(Kind::Dir) => {
                        if let Some(state) = self.dirs.get_mut(path, step) {
                            state.meta = *meta;
                            state.times.changed(at_ns);
                        }
                        keys.insert(queue::Key::Name(path.clone()));
                    }
                    Some(_) => return Err(Error::Exists),
                    None => {
                        self.check_parent(path)?;
                        let number = taken_number(Taken::Dir, step, dirs)?;
                        dirs += 1;
                        self.add_dir(path, number, *meta, at_ns, step);
                        keys.insert(queue::Key::Name(path.clone()));
                    }
                },
                ApplyRecord::File { path, meta, form } => {
                    let object = match self.kind_at(path) {
                        _ if meta.kind == Kind::Dir => return Err(Error::Format),
                        Some(kind) if kind == meta.kind => {
                            let object = self
                                .names
                                .get(path.as_str())
                                .copied()
                                .ok_or(Error::NotFound)?;
                            if let Some(state) = self.objects.get_mut(object, step) {
                                state.meta = *meta;
                            }
                            object
                        }
                        Some(Kind::Dir) => return Err(Error::IsADirectory),
                        Some(_) => return Err(Error::Exists),
                        None => {
                            self.check_parent(path)?;
                            let object = taken_number(Taken::File, step, files)?;
                            files += 1;
                            self.add_named(path, object, (*meta, *form), at_ns, step);
                            object
                        }
                    };
                    if let Some(state) = self.objects.get_mut(object, step) {
                        state.times.modified(at_ns);
                    }
                    self.keys_of(object, keys);
                }
            }
        }
        Ok(())
    }

    /// A point: the group's members as `members` lists them. A member the
    /// shape names and the list lacks is gone; a listed object at another
    /// path moved there; a listed object the shape lacks is new, of `form`.
    /// Each listed member's metadata is its own at the point.
    fn point(
        &mut self,
        groups: &[PointGroup],
        (step, at_ns): (EventNumber, u64),
        keys: &mut BTreeSet<queue::Key>,
    ) {
        let listed: BTreeMap<u64, &PointMember> = groups
            .iter()
            .flat_map(|g| g.members.iter())
            .map(|m| (m.object, m))
            .collect();
        for g in groups {
            for (path, object) in self.group_members(&g.group) {
                let stays = listed.get(&object).is_some_and(|m| m.path == path);
                if stays {
                    continue;
                }
                self.keys_of(object, keys);
                self.names.remove(&path, step);
                self.dir_modified(parent_of(&path), at_ns, step);
                if !listed.contains_key(&object) {
                    self.objects.remove(object, step);
                }
            }
        }
        for g in groups {
            self.point_members(g, (step, at_ns), keys);
        }
    }

    /// A point's members of group `g` named as it lists them: each its
    /// metadata at the point; one that moved here from another name (of
    /// this group or another the point holds) keeps its object, now of
    /// `g`'s form; one the shape lacks is new.
    fn point_members(
        &mut self,
        g: &PointGroup,
        (step, at_ns): (EventNumber, u64),
        keys: &mut BTreeSet<queue::Key>,
    ) {
        let form = g.form;
        for member in &g.members {
            if self.names.get(member.path.as_str()) == Some(&member.object) {
                if let Some(state) = self.objects.get_mut(member.object, step) {
                    state.meta = member.meta;
                    state.times.modified(at_ns);
                }
            } else if let Some(state) = self.objects.get_mut(member.object, step) {
                state.meta = member.meta;
                state.form = form;
                state.fresh = false;
                state.times.changed(at_ns);
                self.names
                    .insert(member.path.as_str().into(), member.object, step);
                self.dir_modified(parent_of(&member.path), at_ns, step);
            } else {
                if let Some(other) = self.names.get(member.path.as_str()).copied() {
                    // A member the list moved away left its old name above;
                    // a member's name another member holds is that one's.
                    self.keys_of(other, keys);
                    self.names.remove(&member.path, step);
                    self.objects.remove(other, step);
                }
                self.add_named(
                    &member.path,
                    member.object,
                    (member.meta, form),
                    at_ns,
                    step,
                );
            }
            self.keys_of(member.object, keys);
        }
    }

    /// A directory's rename: every entry under it moves with it, each
    /// directory keeping its number and each file its object and identity.
    /// A moved file's name is no longer fresh. An empty directory at `to` is
    /// replaced.
    fn rename_dir(
        &mut self,
        from: &str,
        to: &str,
        at_ns: u64,
        step: EventNumber,
        keys: &mut BTreeSet<queue::Key>,
    ) {
        let (files, dirs) = self.descendants(from);
        if self.dirs.contains_key(to) {
            self.remove_dir(to, at_ns, step);
        }
        keys.insert(queue::Key::Name(from.to_owned()));
        keys.insert(queue::Key::Name(to.to_owned()));
        if let Some(mut state) = self.remove_dir(from, at_ns, step) {
            state.times.changed(at_ns);
            let subdirs = state.subdirs;
            self.add_dir(to, state.number, state.meta, at_ns, step);
            if let Some(moved_state) = self.dirs.get_mut(to, step) {
                moved_state.times = state.times;
                moved_state.subdirs = subdirs;
            }
        }
        for dir in dirs {
            if let Some(state) = self.dirs.remove(&dir, step) {
                let new = moved(&dir, from, to);
                keys.insert(queue::Key::Name(dir));
                keys.insert(queue::Key::Name(new.clone()));
                self.dirs.insert(new.into(), state, step);
            }
        }
        for (path, object) in files {
            self.keys_of(object, keys);
            self.names.remove(&path, step);
            let new = moved(&path, from, to);
            self.name_keys(object, &new, keys);
            self.names.insert(new.into(), object, step);
            if let Some(state) = self.objects.get_mut(object, step) {
                state.fresh = false;
            }
        }
    }

    /// A close's part: an anonymous object's close drops it; any other
    /// changes nothing. A save moves no time: its file's mtime and ctime
    /// moved at each call that changed its bytes ([`Shape::written`]), so a
    /// time set on the open after its last write is kept. The keys a saved
    /// file's change touches.
    pub(super) fn save(&mut self, object: u64, outcome: SaveOutcome) -> BTreeSet<queue::Key> {
        let mut keys = BTreeSet::new();
        match outcome {
            SaveOutcome::AnonymousDropped => self.drop_object(object),
            SaveOutcome::Saved { .. } => self.keys_of(object, &mut keys),
            SaveOutcome::Unchanged | SaveOutcome::OrphanDropped => {}
        }
        keys
    }

    /// A call that changed `object`'s bytes (a write, a truncate, a page
    /// write), recorded at `at_ns`: its mtime and ctime move, at the call
    /// and not at its save (docs/trees.md, "Recording and durability"). Its
    /// step is not known yet, as a save's is not.
    pub(super) fn written(&mut self, object: u64, at_ns: u64) {
        if let Some(state) = self.objects.get_mut(object, UNSEALED) {
            state.times.modified(at_ns);
        }
    }

    pub(super) fn drop_object(&mut self, object: u64) {
        self.anonymous.remove(&object);
        self.objects.remove(object, UNSEALED);
    }

    /// A take: the files, names and directories it changed laid over this
    /// tree's, as installing its whole snapshot would leave them, in time and
    /// memory of the take's lists (docs/trees.md, "Takes"); then D1 at the
    /// paths it touched: every entry's directory is a directory of the tree,
    /// and a path names one entry at most. A take that would name a path an
    /// identity it does not move still names, or put two of its files on one
    /// object, is [`Error::Format`]. `keys` gets the take's own keys: each
    /// identity it moves, the paths it had and has, its directories.
    fn take(
        &mut self,
        take: &TakeRecord,
        step: EventNumber,
        at_ns: u64,
        keys: &mut BTreeSet<queue::Key>,
    ) -> Result<()> {
        #[cfg(test)]
        let whole = {
            let mut whole = self.clone();
            whole
                .take_whole(take, step, at_ns, &mut BTreeSet::new())
                .map(|()| whole)
        };
        let taken = self.take_lists(take, step, at_ns, keys);
        #[cfg(test)]
        match (&taken, whole) {
            (Ok(()), Ok(whole)) => assert!(
                *self.names == *whole.names
                    && *self.dirs == *whole.dirs
                    && self.objects.map == whole.objects.map
                    && self.anonymous == whole.anonymous,
                "a take by its lists left another shape than the whole take"
            ),
            (Err(_), Err(_)) => {}
            (taken, whole) => panic!(
                "a take by its lists ({taken:?}) and the whole take ({:?}) disagree",
                whole.err()
            ),
        }
        taken
    }

    /// [`Shape::take`]'s transition.
    fn take_lists(
        &mut self,
        take: &TakeRecord,
        step: EventNumber,
        at_ns: u64,
        keys: &mut BTreeSet<queue::Key>,
    ) -> Result<()> {
        /// One identity the take moves: its object and path before, and
        /// after.
        #[derive(Default)]
        struct Moved {
            before: Option<(u64, PathName)>,
            object: Option<u64>,
            path: Option<String>,
            fresh: bool,
            gone: bool,
        }
        let mut moved: BTreeMap<MergeFileIdentity, Moved> = take
            .files
            .iter()
            .map(|(id, _)| *id)
            .chain(take.names.iter().map(|(id, _)| *id))
            .map(|id| (id, Moved::default()))
            .collect();
        // Each identity's named object: its own number, or found by one
        // pass over the objects for those another's number carries.
        let mut unfound = 0;
        for (id, m) in &mut moved {
            m.before = self.named(id.0, *id);
            unfound += usize::from(m.before.is_none());
        }
        if unfound > 0 {
            for (object, state) in self.objects.map.iter() {
                let Some(id) = state.identity.of_object(*object) else {
                    continue;
                };
                if let Some(m) = moved.get_mut(&id)
                    && let Some(path) = self.names.of(*object).next()
                    && m.before.as_ref().is_none_or(|(_, p)| **p > *path)
                {
                    m.before = Some((*object, path.into()));
                }
            }
        }
        for m in moved.values_mut() {
            if let Some((object, _)) = &m.before {
                m.object = Some(*object);
                m.fresh = self.is_fresh(*object);
            }
        }
        let forms: BTreeMap<MergeFileIdentity, Form> = take.forms.iter().copied().collect();
        for (id, file) in &take.files {
            keys.insert(queue::Key::File(*id));
            let m = moved.get_mut(id).ok_or(Error::Format)?;
            if let Some((object, path)) = &m.before {
                self.name_keys(*object, path, keys);
            }
            match file {
                Some(file) => {
                    m.object = Some(file.object);
                    let mut state = self.object(file.object).cloned().unwrap_or(ObjectState {
                        meta: file.meta,
                        times: Times::at(at_ns),
                        fresh: false,
                        identity: Identity::None,
                        form: Form::LINES,
                    });
                    state.meta = file.meta;
                    if let Some(form) = forms.get(id) {
                        state.form = *form;
                    }
                    state.times.modified(at_ns);
                    self.objects.insert(file.object, state, step);
                }
                None => m.gone = true,
            }
        }
        for (id, history) in &take.names {
            keys.insert(queue::Key::File(*id));
            let m = moved.get_mut(id).ok_or(Error::Format)?;
            let Some(object) = m.object.filter(|_| !m.gone) else {
                continue;
            };
            let history = history.as_ref().ok_or(Error::Format)?;
            if let Some((_, path)) = &m.before {
                self.name_keys(object, path, keys);
            }
            m.path = Some(history.path()?.ok_or(Error::Format)?.to_owned());
            m.fresh = history.head_version()?.over.is_none();
        }
        // Whether each path the take names was named before it.
        let mut placed: Vec<(MergeFileIdentity, u64, String, bool, bool)> = Vec::new();
        for (id, m) in &moved {
            if m.gone {
                continue;
            }
            let Some(object) = m.object else { continue };
            let path = match (&m.path, &m.before) {
                (Some(path), _) => path.clone(),
                (None, Some((_, path))) => path.to_string(),
                (None, None) => return Err(Error::Format),
            };
            let was = self.names.contains_key(path.as_str());
            placed.push((*id, object, path, m.fresh, was));
        }
        // The paths it had go, then the paths it has come.
        let mut gone = Vec::new();
        for m in moved.values() {
            if let Some((object, path)) = &m.before
                && self.names.get(&**path) == Some(object)
            {
                self.names.remove(path, step);
                gone.push(path.clone());
            }
        }
        let mut objects = BTreeSet::new();
        for (id, object, path, fresh, _) in &placed {
            if !objects.insert(*object)
                || self.names.contains_key(path.as_str())
                || self.names.of(*object).next().is_some()
            {
                return Err(Error::Format);
            }
            self.name_keys(*object, path, keys);
            self.names.insert(path.as_str().into(), *object, step);
            let state = self.objects.get_mut(*object, step).ok_or(Error::Format)?;
            state.identity = Identity::of(*object, *id);
            state.fresh = *fresh;
        }
        // No name is fresh but those the tree names.
        let unnamed: Vec<u64> = self
            .fresh_objects()
            .filter(|object| self.names.of(*object).next().is_none())
            .collect();
        for object in unnamed {
            if let Some(state) = self.objects.get_mut(object, step) {
                state.fresh = false;
            }
        }
        // Directories: parents before children when adding, children
        // before parents when removing.
        let mut dirs: Vec<&(String, Option<Meta>)> = take.dirs.iter().collect();
        dirs.sort_by(|a, b| a.0.cmp(&b.0));
        let mut added = 0;
        for (path, meta) in &dirs {
            let Some(meta) = meta else { continue };
            keys.insert(queue::Key::Name(path.clone()));
            match self.dirs.get_mut(path, step) {
                Some(state) => {
                    state.meta = *meta;
                    state.times.changed(at_ns);
                }
                None => {
                    self.add_dir(
                        path,
                        taken_number(Taken::Dir, step, added)?,
                        *meta,
                        at_ns,
                        step,
                    );
                    added += 1;
                }
            }
        }
        for (path, meta) in dirs.iter().rev() {
            if meta.is_none() {
                keys.insert(queue::Key::Name(path.clone()));
                self.remove_dir(path, at_ns, step).ok_or(Error::Format)?;
            }
        }
        // Entries added or removed: their directories' mtimes move.
        for path in &gone {
            if !self.names.contains_key(&**path) {
                self.dir_modified(parent_of(path), at_ns, step);
            }
        }
        for (_, _, path, _, was) in &placed {
            if !was {
                self.dir_modified(parent_of(path), at_ns, step);
            }
        }
        // D1 at what the take touched, on a tree that held it before.
        let files_ok = placed.iter().all(|(_, _, path, _, _)| {
            self.dirs.contains_key(parent_of(path)) && !self.dirs.contains_key(path.as_str())
        });
        let dirs_ok = dirs.iter().all(|(path, meta)| match meta {
            Some(_) => {
                (path.is_empty() || self.dirs.contains_key(parent_of(path)))
                    && !self.names.contains_key(path.as_str())
            }
            None => !self.holds_under(path),
        });
        if self.dirs.contains_key("") && files_ok && dirs_ok {
            Ok(())
        } else {
            Err(Error::Format)
        }
    }

    /// `object` and its first path, when the tree names it and its identity
    /// is `id`.
    fn named(&self, object: u64, id: MergeFileIdentity) -> Option<(u64, PathName)> {
        if self.identity_of(object) != Some(id) {
            return None;
        }
        let path = self.names.of(object).next()?;
        Some((object, path.into()))
    }

    /// Whether any entry or directory is under directory `dir`.
    fn holds_under(&self, dir: &str) -> bool {
        let below = format!("{dir}/");
        let bounds = (
            std::ops::Bound::Included(below.as_str()),
            std::ops::Bound::Unbounded,
        );
        self.names
            .range::<_, str>(bounds)
            .next()
            .is_some_and(|(path, _)| path.starts_with(&below))
            || self
                .dirs
                .range::<_, str>(bounds)
                .next()
                .is_some_and(|(path, _)| path.starts_with(&below))
    }

    /// The take as it was before it went by the take's lists: every name
    /// of the tree read and laid again. Unit tests run it beside
    /// [`Shape::take`] after every take and compare the shapes.
    #[cfg(test)]
    fn take_whole(
        &mut self,
        take: &TakeRecord,
        step: EventNumber,
        at_ns: u64,
        keys: &mut BTreeSet<queue::Key>,
    ) -> Result<()> {
        // Each named file: its object, path and whether its name is fresh.
        let mut files: BTreeMap<MergeFileIdentity, (u64, String, bool)> = BTreeMap::new();
        for (path, object) in self.names.iter() {
            let id = self.identity_of(*object).ok_or(Error::Format)?;
            files
                .entry(id)
                .or_insert_with(|| (*object, path.to_string(), self.is_fresh(*object)));
        }
        let before: BTreeSet<PathName> = self.names.keys().cloned().collect();
        let forms: BTreeMap<MergeFileIdentity, Form> = take.forms.iter().copied().collect();
        for (id, file) in &take.files {
            keys.insert(queue::Key::File(*id));
            if let Some((object, path, _)) = files.get(id) {
                self.name_keys(*object, path, keys);
            }
            match file {
                Some(file) => {
                    match files.get_mut(id) {
                        Some(entry) => entry.0 = file.object,
                        None => {
                            files.insert(*id, (file.object, String::new(), false));
                        }
                    }
                    let mut state = self.object(file.object).cloned().unwrap_or(ObjectState {
                        meta: file.meta,
                        times: Times::at(at_ns),
                        fresh: false,
                        identity: Identity::None,
                        form: Form::LINES,
                    });
                    state.meta = file.meta;
                    if let Some(form) = forms.get(id) {
                        state.form = *form;
                    }
                    state.times.modified(at_ns);
                    self.objects.insert(file.object, state, step);
                }
                None => {
                    files.remove(id);
                }
            }
        }
        for (id, history) in &take.names {
            keys.insert(queue::Key::File(*id));
            let Some(entry) = files.get_mut(id) else {
                continue;
            };
            let history = history.as_ref().ok_or(Error::Format)?;
            self.name_keys(entry.0, &entry.1, keys);
            entry.1 = history.path()?.ok_or(Error::Format)?.to_owned();
            entry.2 = history.head_version()?.over.is_none();
        }
        // No name is fresh but those the take leaves.
        self.names.clear(step);
        self.clear_fresh(step);
        let mut objects = BTreeSet::new();
        for (id, (object, path, fresh)) in files {
            if !objects.insert(object) || path.is_empty() {
                return Err(Error::Format);
            }
            self.name_keys(object, &path, keys);
            self.names.insert(path.into(), object, step);
            let state = self.objects.get_mut(object, step).ok_or(Error::Format)?;
            state.identity = Identity::of(object, id);
            state.fresh = fresh;
        }
        // Directories: parents before children when adding, children
        // before parents when removing.
        let mut dirs: Vec<&(String, Option<Meta>)> = take.dirs.iter().collect();
        dirs.sort_by(|a, b| a.0.cmp(&b.0));
        let mut added = 0;
        for (path, meta) in &dirs {
            let Some(meta) = meta else { continue };
            keys.insert(queue::Key::Name(path.clone()));
            match self.dirs.get_mut(path, step) {
                Some(state) => {
                    state.meta = *meta;
                    state.times.changed(at_ns);
                }
                None => {
                    self.add_dir(
                        path,
                        taken_number(Taken::Dir, step, added)?,
                        *meta,
                        at_ns,
                        step,
                    );
                    added += 1;
                }
            }
        }
        for (path, meta) in dirs.iter().rev() {
            if meta.is_none() {
                keys.insert(queue::Key::Name(path.clone()));
                self.remove_dir(path, at_ns, step).ok_or(Error::Format)?;
            }
        }
        // Entries added or removed: their directories' mtimes move.
        let after: BTreeSet<PathName> = self.names.keys().cloned().collect();
        for path in before.symmetric_difference(&after) {
            self.dir_modified(parent_of(path), at_ns, step);
        }
        self.check_d1()
    }

    /// D1: every entry's directory is a directory of this tree, and no path
    /// is both a file and a directory. [`Error::Format`] otherwise.
    pub(super) fn check_d1(&self) -> Result<()> {
        if !self.dirs.contains_key("") {
            return Err(Error::Format);
        }
        let dirs_ok = self
            .dirs
            .keys()
            .filter(|path| !path.is_empty())
            .all(|path| self.dirs.contains_key(parent_of(path)));
        let files_ok = self.names.keys().all(|path| {
            self.dirs.contains_key(parent_of(path)) && !self.dirs.contains_key(&**path)
        });
        if dirs_ok && files_ok {
            Ok(())
        } else {
            Err(Error::Format)
        }
    }

    /// What a checkpoint keeps of this shape that history never holds.
    pub(super) fn locals(&self) -> TreeLocals {
        TreeLocals {
            dirs: self
                .dirs
                .iter()
                .map(|(path, state)| (path.to_string(), (state.number, state.times)))
                .collect(),
            files: self
                .names
                .values()
                .chain(self.anonymous.iter())
                .filter_map(|object| Some((self.identity_of(*object)?.0, *self.times_of(*object)?)))
                .collect(),
            forms: self
                .names
                .values()
                .chain(self.anonymous.iter())
                .filter_map(|object| {
                    let form = self.form_of(*object).filter(|form| !form.is_lines())?;
                    Some((self.identity_of(*object)?.0, form))
                })
                .collect(),
        }
    }

    /// Restores what [`Shape::locals`] kept, on a shape read from history:
    /// each directory's number and times, each file's times and form.
    /// [`Error::Format`] for a directory `locals` lacks.
    pub(super) fn restore_locals(&mut self, locals: &TreeLocals) -> Result<()> {
        let dirs: Vec<(PathName, DirState)> = self
            .dirs
            .iter()
            .map(|(path, state)| {
                let (number, times) = *locals.dirs.get(&**path).ok_or(Error::Format)?;
                Ok((
                    path.clone(),
                    DirState {
                        number,
                        times,
                        ..state.clone()
                    },
                ))
            })
            .collect::<Result<_>>()?;
        self.dirs.clear(UNSEALED);
        for (path, state) in dirs {
            self.dirs.insert(path, state, UNSEALED);
        }
        let objects: Vec<u64> = self.names.values().copied().collect();
        for object in objects {
            let Some(id) = self.identity_of(object) else {
                continue;
            };
            if let Some(times) = locals.files.get(&id.0)
                && let Some(state) = self.objects.get_mut(object, UNSEALED)
            {
                state.times = *times;
            }
            if let Some(state) = self.objects.get_mut(object, UNSEALED) {
                state.form = locals.forms.get(&id.0).copied().unwrap_or(Form::LINES);
            }
        }
        Ok(())
    }

    /// Installs `dirs`, each directory's metadata, as this shape's
    /// directories: numbers and times wait for [`Shape::restore_locals`].
    fn install_dirs(&mut self, dirs: &BTreeMap<String, Meta>) {
        self.dirs.clear(UNSEALED);
        for (path, meta) in dirs {
            self.dirs.insert(
                path.as_str().into(),
                DirState {
                    number: 0,
                    meta: *meta,
                    times: Times::default(),
                    subdirs: 0,
                },
                UNSEALED,
            );
        }
        let parents: Vec<String> = dirs
            .keys()
            .filter(|path| !path.is_empty())
            .map(|path| parent_of(path).to_owned())
            .collect();
        for parent in parents {
            if let Some(state) = self.dirs.get_mut(&parent, UNSEALED) {
                state.subdirs += 1;
            }
        }
    }
}

/// The actor's saved state of one tree: its shape and each object's saved
/// map. No line map and no name history: those are the builder's.
///
/// An overlay: the builder's
/// shape and maps at the last built point, shared, with each name,
/// directory, object and map the actor's steps changed since laid over them.
/// A built event moves it onto the new built point ([`SavedTree::rebuilt`]),
/// so the actor holds one copy of what is built, the builder's.
#[derive(Clone, Default)]
pub(super) struct SavedTree {
    pub(super) shape: Shape,
    pub(super) bytes: Files,
}

impl Deref for SavedTree {
    type Target = Shape;

    fn deref(&self) -> &Shape {
        &self.shape
    }
}

impl SavedTree {
    /// The saved state a built tree shows: its shape and maps shared (O(1)),
    /// never copied, with nothing changed over them.
    pub(super) fn of(tree: &Tree) -> Self {
        Self {
            shape: tree.shape.tracked(),
            bytes: Files {
                built: tree.files.clone(),
                changed: imbl::OrdMap::new(),
            },
        }
    }

    /// At a built event through `through`: adopt the builder's shape and maps
    /// and drop every changed entry whose step <= through, keeping the rest
    /// over them. O(entries changed since the last built event). Entries noted
    /// at no step must be sealed first ([`SavedTree::seal`]), or they stay.
    /// The maps and the shape let go are returned, never dropped here: the
    /// caller hands them to `History::defer_drops`.
    pub(super) fn rebuilt(&mut self, built: &Tree, through: EventNumber) -> Retired {
        let shape = self.shape.rebuilt(&built.shape, through);
        let old = std::mem::replace(&mut self.shape, shape);
        let maps = self.bytes.rebuilt(&built.files, through);
        let mut retired = Retired::default();
        retired.push((old, maps));
        retired
    }

    /// Every changed entry noted at no step (a save, a map, a drop) is noted
    /// at `last`, the last record whose step the actor applied: none is newer.
    pub(super) fn seal(&mut self, last: EventNumber) {
        self.shape.seal(last);
        self.bytes.seal(last);
    }

    pub(super) fn add_anonymous(&mut self, object: u64, meta: Meta, at_ns: u64) {
        self.shape.add_anonymous(object, meta, at_ns);
        self.bytes.insert(object, FileMap::empty());
    }

    /// The overlay's memory, estimated: its changed entries (names,
    /// directories, objects and maps changed since the built point) at
    /// [`OVERLAY_ENTRY_BYTES`] each. O(1): each changed layer's length. A
    /// changed map's own pieces are not counted (the lag gate's byte term
    /// covers a save's bytes).
    pub(super) fn overlay_bytes(&self) -> u64 {
        let entries = self.shape.names.changed.len()
            + self.shape.dirs.changed.len()
            + self.shape.objects.changed.len()
            + self.bytes.changed.len();
        (entries as u64).saturating_mul(OVERLAY_ENTRY_BYTES)
    }

    pub(super) fn drop_object(&mut self, object: u64) {
        self.shape.drop_object(object);
        self.bytes.remove(&object);
    }
}

/// One built file: its bytes and the value its store derived from them
/// (docs/library/forms.md).
#[derive(Debug)]
pub(super) struct TreeFile {
    pub(super) bytes: FileBytes,
    pub(super) value: FileValue,
}

impl TreeFile {
    /// A file of form `form` with no bytes: an object with no saved state.
    fn empty(form: Form) -> Self {
        Self::fresh(FileMap::empty(), form)
    }

    /// `map`'s bytes in form `form`, with no value derived yet: its store's
    /// empty value.
    pub(super) fn fresh(map: FileMap, form: Form) -> Self {
        Self {
            bytes: map.into(),
            value: Stores::new().store(form.keep).empty(),
        }
    }

    /// The same value on other bytes of the same content (a rebase, a
    /// relocation), keeping the blob.
    pub(super) fn with_map(&self, map: FileMap) -> Self {
        Self {
            bytes: self.bytes.with_map(map),
            value: self.value.clone(),
        }
    }
}

/// The builder's state of one tree: its shape, its files (bytes and value)
/// and name histories. A batch builds on a copy and keeps it once its
/// commits are built: every map is persistent, so the copy is O(1), and
/// each file sits behind `Arc`.
#[derive(Clone, Default)]
pub(super) struct Tree {
    pub(super) shape: Shape,
    pub(super) files: imbl::OrdMap<u64, Arc<TreeFile>>,
    pub(super) namespace: imbl::OrdMap<MergeFileIdentity, NameHistory>,
}

impl Deref for Tree {
    type Target = Shape;

    fn deref(&self) -> &Shape {
        &self.shape
    }
}

impl Tree {
    /// Adds an object that has no name and no saved state.
    pub(super) fn add_anonymous(&mut self, object: u64, meta: Meta, at_ns: u64) {
        self.shape.add_anonymous(object, meta, at_ns);
        let form = self.form(object);
        self.files.insert(object, Arc::new(TreeFile::empty(form)));
    }

    pub(super) fn drop_object(&mut self, object: u64) {
        self.shape.drop_object(object);
        self.files.remove(&object);
    }

    /// A step's change of the tree's shape ([`Shape::apply`]), the builder's
    /// one way to make it: every object the step left with no name lets its
    /// line map go, whatever the step. O(the step's own changes).
    pub(super) fn apply(
        &mut self,
        change: &Change,
        step: EventNumber,
        at_ns: u64,
    ) -> Result<BTreeSet<queue::Key>> {
        self.moving(|shape| shape.apply(change, step, at_ns))
    }

    /// As [`Tree::apply`], a take's change ([`Shape::apply_take`]).
    pub(super) fn apply_take(
        &mut self,
        take: &TakeRecord,
        step: EventNumber,
        at_ns: u64,
    ) -> Result<BTreeSet<queue::Key>> {
        self.moving(|shape| shape.apply_take(take, step, at_ns))
    }

    /// The tree `commit` holds, for one change made on it off the volume's
    /// trees: every file's value, none of its bytes.
    pub(super) fn of_commit(repo: &TreeGit, commit: Oid) -> Result<Self> {
        let (snapshot, kept) = format::read_commit_kept(repo, commit)?;
        let mut tree = Self::default();
        tree.install(
            snapshot,
            |id, _| kept.get(&id).cloned(),
            |_, _, _| Ok(FileMap::empty().into()),
        )?;
        Ok(tree)
    }

    /// As [`Tree::apply`], an Apply step's entries alone.
    pub(super) fn apply_entries(
        &mut self,
        entries: &[ApplyRecord],
        step: EventNumber,
        at_ns: u64,
    ) -> Result<BTreeSet<queue::Key>> {
        self.moving(|shape| {
            let mut keys = BTreeSet::new();
            shape.apply_entries(entries, (step, at_ns), &mut keys)?;
            Ok(keys)
        })
    }

    fn moving(
        &mut self,
        change: impl FnOnce(&mut Shape) -> Result<BTreeSet<queue::Key>>,
    ) -> Result<BTreeSet<queue::Key>> {
        let before = self.shape.clone();
        let keys = change(&mut self.shape)?;
        for object in self.shape.objects_changed_since(&before) {
            self.let_lines_go(object);
        }
        Ok(keys)
    }

    /// Lets the line map of `object` go once no name reaches it (unlinked, or
    /// renamed over): an open of it reads its bytes, which stay, and its
    /// close saves nothing, so nothing derives from its lines again. A line
    /// map lists every version its file's lines ever had, so keeping each
    /// replaced version's costs the square of the saves. An anonymous
    /// object's stays: a link may name it. So does a value its store keeps a
    /// record beside: it holds no line map, and a take may read the record.
    fn let_lines_go(&mut self, object: u64) {
        if self.shape.is_named(object) || self.shape.anonymous.contains(&object) {
            return;
        }
        let Some(file) = self.files.get(&object) else {
            return;
        };
        if file.value.needs_record() {
            return;
        }
        let bare = TreeFile {
            bytes: file.bytes.with_map((*file.bytes).clone()),
            value: Stores::new().store(file.value.keep()).empty(),
        };
        self.files.insert(object, Arc::new(bare));
    }

    /// `object`'s form: Rules' answer kept in its state, [`Form::LINES`]
    /// for an object with none.
    pub(super) fn form(&self, object: u64) -> Form {
        self.shape.form_of(object).unwrap_or(Form::LINES)
    }

    /// The format trailer the tree's commit needs (docs/trees.md, "What a
    /// commit holds"): [`Envelope::Keyed`] where a name is keyed, else
    /// [`Envelope::Pieces`] where it holds a member (a look at the members'
    /// numbers only, [`MEMBERS`]), else [`Envelope::Lines`]. O(1).
    pub(super) fn envelope(&self) -> Envelope {
        if self.shape.names.holds_keyed() {
            Envelope::Keyed
        } else if self.files.range(MEMBERS..MEMBERS_END).next().is_some() {
            Envelope::Pieces
        } else {
            Envelope::Lines
        }
    }

    /// `object`'s bytes as built.
    pub(super) fn bytes_of(&self, object: u64) -> Option<&FileBytes> {
        self.files.get(&object).map(|file| &file.bytes)
    }

    /// Replaces the names, directories and files with `snapshot`'s, each
    /// file's map from `map` (given its identity, object and path) and its
    /// value the snapshot's, kept as lines. Two files
    /// on one object would read each other's bytes, so a view could differ
    /// from its commit: a step that would do it fails before its record
    /// (finding 39). Directory numbers and times wait for
    /// [`Shape::restore_locals`].
    ///
    /// A file whose store keeps a record beside its landing value takes
    /// its value from `kept`, given its identity and object: a member's
    /// (its length) with a map of its length only, as its bytes are
    /// history's pieces and its untracked area's file, never a map's; any
    /// other's (a file kept whole) over its mapped bytes.
    pub(super) fn install(
        &mut self,
        snapshot: agentfs_referee::Snapshot,
        kept: impl Fn(MergeFileIdentity, u64) -> Option<FileValue>,
        mut map: impl FnMut(MergeFileIdentity, u64, &str) -> Result<FileBytes>,
    ) -> Result<()> {
        self.shape.names.clear(UNSEALED);
        self.shape.clear_fresh(UNSEALED);
        self.shape.install_dirs(&snapshot.dirs);
        let mut objects = BTreeSet::new();
        for (id, file) in snapshot.files {
            if !objects.insert(file.object) {
                return Err(Error::Format);
            }
            let history = snapshot.names.get(&id).ok_or(Error::Format)?;
            let path = history.path()?.ok_or(Error::Format)?;
            let fresh = history.head_version()?.over.is_none();
            self.shape.names.insert(path.into(), file.object, UNSEALED);
            let kept = kept(id, file.object).filter(|value| *value.landing() == file.value);
            let (bytes, value) = match kept {
                Some(value) => match value.length() {
                    Some(len) => (FileMap::as_before(len).into(), value),
                    None => (map(id, file.object, path)?, value),
                },
                None => (map(id, file.object, path)?, FileValue::taken(file.value)?),
            };
            self.files
                .insert(file.object, Arc::new(TreeFile { bytes, value }));
            let times = self
                .shape
                .times_of(file.object)
                .copied()
                .unwrap_or_default();
            let form = self.shape.form_of(file.object).unwrap_or(Form::LINES);
            let state = ObjectState {
                meta: file.meta,
                times,
                fresh,
                identity: Identity::of(file.object, id),
                form,
            };
            self.shape.objects.insert(file.object, state, UNSEALED);
        }
        self.namespace = snapshot.names.into_iter().collect();
        self.shape.check_d1()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_actor::meta::SetTime;

    #[test]
    fn held_keys_are_an_open_objects_identity_and_names_and_none_unnamed() {
        let key = |n| queue::Key::File(MergeFileIdentity(n));
        let mut tree = Shape::default();
        tree.name("a", 5, MergeFileIdentity(50));
        tree.name("b", 5, MergeFileIdentity(50));
        tree.name("c", 6, MergeFileIdentity(60));
        tree.add_anonymous(7, super::super::meta::TEST_FILE, 0);
        assert_eq!(
            tree.held([7, 5]),
            [
                key(50),
                queue::Key::Name("a".into()),
                queue::Key::Name("b".into())
            ]
            .into_iter()
            .collect()
        );
        assert!(tree.held([7]).is_empty());
        assert!(tree.held([]).is_empty());
    }

    #[test]
    fn identities_map_to_object_states_and_back() {
        // Today's three cases of an object's entry in a map of identities:
        // none, its own number, another's.
        let object = 7;
        let cases = [
            (None, Identity::None),
            (Some(MergeFileIdentity(7)), Identity::Own),
            (
                Some(MergeFileIdentity(3)),
                Identity::Merged(MergeFileIdentity(3)),
            ),
        ];
        for (entry, identity) in cases {
            let state = entry.map_or(Identity::None, |id| Identity::of(object, id));
            assert_eq!(state, identity, "{entry:?}");
            let mut shape = Shape::default();
            let times = Times::default();
            let meta = super::super::meta::TEST_FILE;
            let state = ObjectState {
                meta,
                times,
                fresh: false,
                identity: state,
                form: Form::LINES,
            };
            shape.objects.insert(object, state, UNSEALED);
            assert_eq!(shape.identity_of(object), entry, "{identity:?}");
        }
    }

    #[test]
    fn an_object_without_identity_reads_none() {
        // A take's new object before it is named has metadata and times but
        // no identity: it is not its own, and its change touches no file key.
        let mut shape = Shape::default();
        let state = ObjectState {
            meta: super::super::meta::TEST_FILE,
            times: Times::default(),
            fresh: false,
            identity: Identity::None,
            form: Form::LINES,
        };
        shape.objects.insert(9, state, UNSEALED);
        assert_eq!(shape.identity_of(9), None);
        assert!(shape.keys(9).is_empty());
        assert!(shape.meta_of(9).is_some());
    }

    /// splitmix64: a test's seeded random numbers.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            (z ^ (z >> 31)) % n.max(1)
        }

        fn pick<'a, T>(&mut self, all: &'a [T]) -> Option<&'a T> {
            all.get(usize::try_from(self.below(all.len() as u64)).unwrap())
        }
    }

    const DIR: Meta = Meta {
        kind: Kind::Dir,
        mode: Perm::from_mode(0o755),
        uid: 1000,
        gid: 1000,
    };

    /// One step of the overlay test, as the actor and the builder each run it.
    #[derive(Clone)]
    enum Op {
        Change(Change),
        Save(u64),
        Anonymous,
        Drop(u64),
        Remap(u64),
    }

    /// A saved map of step `seq`.
    fn map_at(seq: u64) -> FileMap {
        let mut map = FileMap::empty();
        map.saved_at(crate::tree_actor::journal::durable::RecordNo::new(seq));
        map
    }

    /// The actor's run of one step on its saved tree, or the oracle's on a
    /// plain shape and map of maps.
    fn run_saved(
        shape: &mut Shape,
        bytes: &mut dyn FnMut(u64, Option<FileMap>),
        op: &Op,
        seq: u64,
    ) {
        let at_ns = seq * 10;
        match op {
            Op::Change(change) => {
                shape.apply(change, EventNumber::new(seq), at_ns).unwrap();
                if matches!(change, Change::Create { .. } | Change::Symlink { .. }) {
                    bytes(seq, Some(map_at(seq)));
                }
            }
            Op::Save(object) => {
                let outcome = SaveOutcome::Saved { len: 0, chunks: 0 };
                shape.save(*object, outcome);
                bytes(*object, Some(map_at(seq)));
            }
            Op::Anonymous => {
                shape.add_anonymous(seq, super::super::meta::TEST_FILE, at_ns);
                bytes(seq, Some(FileMap::empty()));
            }
            Op::Drop(object) => {
                shape.save(*object, SaveOutcome::AnonymousDropped);
                shape.drop_object(*object);
                bytes(*object, None);
            }
            Op::Remap(object) => bytes(*object, Some(map_at(seq))),
        }
    }

    /// A random step the oracle's tree takes.
    fn random_op(rng: &mut Rng, shape: &Shape) -> Option<Op> {
        let dirs: Vec<String> = shape.dirs.keys().map(|p| p.to_string()).collect();
        let files: Vec<(String, u64)> = shape
            .names
            .iter()
            .map(|(p, o)| (p.to_string(), *o))
            .collect();
        let anonymous: Vec<u64> = shape.anonymous.iter().copied().collect();
        let path = |rng: &mut Rng| {
            let dir = rng.pick(&dirs).cloned().unwrap_or_default();
            let name = format!("n{}", rng.below(5));
            if dir.is_empty() {
                name
            } else {
                format!("{dir}/{name}")
            }
        };
        let tree = "root".to_owned();
        let existing = |rng: &mut Rng| -> Option<String> {
            if rng.below(2) == 0 {
                rng.pick(&files).map(|(p, _)| p.clone())
            } else {
                rng.pick(&dirs).cloned()
            }
        };
        let change = match rng.below(14) {
            0 | 1 => Change::Create {
                tree,
                path: path(rng),
                meta: super::super::meta::TEST_FILE,
                form: Form::LINES,
            },
            2 => Change::Symlink {
                tree,
                path: path(rng),
                meta: Meta {
                    kind: Kind::Symlink,
                    ..super::super::meta::TEST_FILE
                },
            },
            3 => Change::Mkdir {
                tree,
                path: path(rng),
                meta: DIR,
            },
            4 => Change::Rmdir {
                tree,
                path: rng.pick(&dirs)?.clone(),
            },
            5 => Change::Unlink {
                tree,
                path: rng.pick(&files)?.0.clone(),
            },
            6 | 7 => Change::Rename {
                tree,
                from: existing(rng)?,
                to: if rng.below(3) == 0 {
                    existing(rng)?
                } else {
                    path(rng)
                },
            },
            8 => {
                let path = existing(rng)?;
                let kind = shape.kind_at(&path)?;
                Change::SetMeta {
                    tree,
                    path,
                    meta: Meta {
                        kind,
                        mode: Perm::from_mode(0o600 + rng.below(0o100) as u32),
                        uid: 1000,
                        gid: 1000,
                    },
                }
            }
            9 => Change::SetTimes {
                tree,
                path: existing(rng)?,
                atime: Some(SetTime::At(rng.below(1000))),
                mtime: (rng.below(2) == 0).then_some(SetTime::Now),
            },
            10 => Change::Link {
                tree,
                object: *rng.pick(&anonymous)?,
                path: path(rng),
                form: Form::LINES,
            },
            11 => return Some(Op::Save(rng.pick(&files)?.1)),
            12 => {
                return Some(if rng.below(2) == 0 || anonymous.is_empty() {
                    Op::Anonymous
                } else {
                    Op::Drop(*rng.pick(&anonymous)?)
                });
            }
            _ => return Some(Op::Remap(rng.pick(&files)?.1)),
        };
        shape.check(&change).ok()?;
        Some(Op::Change(change))
    }

    /// Every read the call path makes of a saved tree, the actor's and the
    /// oracle's, equal.
    fn assert_reads_equal(
        actor: &SavedTree,
        oracle: &Shape,
        bytes: &BTreeMap<u64, FileMap>,
        at: &str,
    ) {
        let names = |s: &Shape| -> Vec<(String, u64)> {
            s.names.iter().map(|(p, o)| (p.to_string(), *o)).collect()
        };
        assert_eq!(names(actor), names(oracle), "names, {at}");
        let dirs = |s: &Shape| -> Vec<(String, DirState)> {
            s.dirs
                .iter()
                .map(|(p, d)| (p.to_string(), d.clone()))
                .collect()
        };
        assert_eq!(dirs(actor), dirs(oracle), "dirs, {at}");
        assert_eq!(actor.anonymous, oracle.anonymous, "anonymous, {at}");
        let objects: BTreeSet<u64> = oracle
            .objects
            .map
            .keys()
            .chain(actor.objects.map.keys())
            .copied()
            .collect();
        for object in objects {
            assert_eq!(
                actor.object(object),
                oracle.object(object),
                "{object}, {at}"
            );
            assert_eq!(actor.meta_of(object), oracle.meta_of(object), "{at}");
            assert_eq!(actor.times_of(object), oracle.times_of(object), "{at}");
            assert!(actor.paths_of(object).eq(oracle.paths_of(object)), "{at}");
            assert_eq!(actor.keys(object), oracle.keys(object), "{at}");
        }
        for (path, state) in oracle.dirs.iter() {
            assert_eq!(
                actor.children(path, 0, usize::MAX),
                oracle.children(path, 0, usize::MAX),
                "children of {path:?}, {at}"
            );
            if !path.is_empty() {
                assert_eq!(actor.dirs.path_of(state.number), Some(&**path), "{at}");
            }
        }
        for path in oracle.names.keys().chain(oracle.dirs.keys()) {
            assert_eq!(actor.kind_at(path), oracle.kind_at(path), "{path}, {at}");
            assert_eq!(actor.names.get(&**path), oracle.names.get(&**path), "{at}");
        }
        let actor_maps: Vec<(u64, Option<u64>)> = actor
            .bytes
            .iter()
            .map(|(o, m)| (*o, m.step().map(|s| s.get())))
            .collect();
        let oracle_maps: Vec<(u64, Option<u64>)> = bytes
            .iter()
            .map(|(o, m)| (*o, m.step().map(|s| s.get())))
            .collect();
        assert_eq!(actor_maps, oracle_maps, "maps, {at}");
        for object in bytes.keys() {
            assert_eq!(
                actor.bytes.get(object).map(FileMap::step),
                bytes.get(object).map(FileMap::step),
                "{at}"
            );
        }
    }

    #[test]
    fn the_overlay_reads_as_the_shape_it_stands_for() {
        for seed in 1..=64 {
            let mut rng = Rng(seed);
            let mut built = Tree::default();
            built
                .shape
                .install_dirs(&BTreeMap::from([(String::new(), DIR)]));
            let mut oracle = built.shape.clone();
            let mut oracle_bytes: BTreeMap<u64, FileMap> = BTreeMap::new();
            let mut actor = SavedTree::of(&built);
            let mut ops: Vec<(u64, Op)> = Vec::new();
            let mut through = 0;
            let mut seq = 0;
            while seq < 300 {
                let Some(op) = random_op(&mut rng, &oracle) else {
                    continue;
                };
                seq += 1;
                run_saved(
                    &mut oracle,
                    &mut |o, map| match map {
                        Some(map) => {
                            oracle_bytes.insert(o, map);
                        }
                        None => {
                            oracle_bytes.remove(&o);
                        }
                    },
                    &op,
                    seq,
                );
                let files = &mut actor.bytes;
                run_saved(
                    &mut actor.shape,
                    &mut |o, map| match map {
                        Some(map) if matches!(op, Op::Remap(_)) => {
                            *files.get_mut(&o).unwrap() = map;
                        }
                        Some(map) => {
                            files.insert(o, map);
                        }
                        None => {
                            files.remove(&o);
                        }
                    },
                    &op,
                    seq,
                );
                ops.push((seq, op));
                if rng.below(6) == 0 {
                    // A built event: the builder runs the steps through a
                    // point at or behind the actor's last.
                    let next = through + rng.below(seq - through + 1);
                    for (step, op) in ops.iter().filter(|(s, _)| *s > through && *s <= next) {
                        let tree = &mut built;
                        let mut maps = Vec::new();
                        run_saved(
                            &mut tree.shape,
                            &mut |o, map| maps.push((o, map)),
                            op,
                            *step,
                        );
                        for (o, map) in maps {
                            match map {
                                Some(map) => tree
                                    .files
                                    .insert(o, Arc::new(TreeFile::fresh(map, tree.form(o)))),
                                None => tree.files.remove(&o),
                            };
                        }
                    }
                    through = next;
                    actor.seal(EventNumber::new(seq));
                    drop(actor.rebuilt(&built, EventNumber::new(through)));
                }
                let at = format!("seed {seed}, step {seq}, built through {through}");
                assert_reads_equal(&actor, &oracle, &oracle_bytes, &at);
            }
        }
    }

    #[test]
    fn taken_numbers_never_meet() {
        for step in [1, 7, TAKEN_STEPS - 1] {
            let step = EventNumber::new(step);
            for index in [0, TAKEN_INDEX - 1] {
                let dir = taken_number(Taken::Dir, step, index).unwrap();
                let file = taken_number(Taken::File, step, index).unwrap();
                assert_ne!(dir, file);
                assert_eq!((dir >> 62, file >> 62), (2, 3));
                assert_eq!(
                    dir & !(1 << 63),
                    file & !(3 << 62),
                    "the same step and index"
                );
            }
        }
        // A directory's number is the one it had before files had numbers.
        assert_eq!(
            taken_number(Taken::Dir, EventNumber::new(7), 3).unwrap(),
            (1 << 63) | (7 << 20) | 3
        );
        let step = EventNumber::new(7);
        assert_ne!(
            taken_number(Taken::File, step, TAKEN_INDEX - 1).unwrap(),
            taken_number(Taken::File, EventNumber::new(8), 0).unwrap()
        );
        for kind in [Taken::Dir, Taken::File] {
            assert!(matches!(
                taken_number(kind, step, TAKEN_INDEX),
                Err(Error::TooLarge)
            ));
            assert!(matches!(
                taken_number(kind, EventNumber::new(TAKEN_STEPS), 0),
                Err(Error::TooLarge)
            ));
        }
    }

    #[test]
    fn names_index_each_object_by_its_paths() {
        let mut names = Names::default();
        let step = EventNumber::new(1);
        names.insert("b".into(), 2, step);
        names.insert("a".into(), 2, step);
        names.insert("c".into(), 3, step);
        assert_eq!(names.of(2).collect::<Vec<_>>(), ["a", "b"]);
        // Renaming over a name moves it to the new object.
        assert_eq!(names.insert("a".into(), 3, step), Some(2));
        assert_eq!(names.of(2).collect::<Vec<_>>(), ["b"]);
        assert_eq!(names.of(3).collect::<Vec<_>>(), ["a", "c"]);
        assert_eq!(names.remove("b", step), Some(2));
        assert_eq!(names.of(2).count(), 0);
        assert_eq!(names.of(1).count(), 0);
    }

    /// The count of keyed names follows every insert, replace, remove,
    /// clear and overlay rebuild, so a commit's format needs no scan.
    #[test]
    fn the_keyed_count_follows_every_change() {
        let step = EventNumber::new(1);
        let mut names = Names::default();
        names.insert("a".into(), 1, step);
        assert!(!names.holds_keyed());
        names.insert("r/.GIT/HEAD".into(), 2, step);
        names.insert("git~1/x".into(), 3, step);
        // A replace keeps the count: the path was keyed already.
        names.insert("git~1/x".into(), 4, step);
        assert_eq!(names.keyed, 2);
        names.remove("git~1/x", step);
        assert_eq!(names.keyed, 1);
        let built = names.clone();
        let mut overlay = Names {
            changed: Changed::tracking(),
            ..built.clone()
        };
        let later = EventNumber::new(2);
        overlay.remove("r/.GIT/HEAD", later);
        overlay.insert("a\\.git\\b".into(), 5, later);
        overlay.insert(".GIT".into(), 6, later);
        let rebuilt = overlay.rebuilt(&built, step);
        assert_eq!((rebuilt.keyed, overlay.keyed), (2, 2));
        names.clear(step);
        assert!(!names.holds_keyed());
    }
}
