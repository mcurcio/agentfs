//! The landing rules of agentfs's tree views, pure: every line, name,
//! metadata and directory rule of a fork and its upstream
//! (docs/target-architecture/git-model.md §7, §8) as plans the tree engine
//! carries out (`land` gives a decision, `sync` a fork's snapshot, `touches`
//! a step's lock keys); the queue's order and locks (§6); and the values
//! they read: event numbers, line versions, file identities and name
//! histories. It reads history only through its `Landed` port, writes
//! nothing and does no I/O: outside its tests the crate is `no_std`, so its
//! code cannot name the file system, a process or the network. The tree
//! engine is its one user; it is not part of the library's consumer API.
//!
//! See docs/library/referee.md.
#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod ancestry;
pub mod crossing;
mod entries;
mod names;
mod placing;
pub mod queue;
mod undecided;
mod values;
mod verdicts;
mod version;
mod whole;

use alloc::borrow::ToOwned;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;

use agentfs_contracts::meta::Meta;
use serde::{Deserialize, Serialize};

pub use ancestry::Broken;
pub use entries::{Cause, Record, with_directories};
pub use undecided::{Landed, Undecided, ended_files, undecided};
pub use values::{
    MergeFileIdentity, NameHistory, NameVersion, NameVersions, Opaque, OpaqueHistory, Value,
};
pub use version::{EventNumber, LineVersion, Lines, NotALineVersion, Versions};

/// Why the landing rules could not decide: the history they were given is
/// not one the rules wrote.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A snapshot or name history that breaks the rules' own invariants: a
    /// live name with no file, a version recorded twice differently, a
    /// clash the input fork cannot hold.
    #[error("the history the landing rules read is malformed")]
    Format,
    /// An ancestry that is not a forest.
    #[error(transparent)]
    Ancestry(#[from] Broken),
    /// A line map the rules built or read is not valid.
    #[error(transparent)]
    Lines(#[from] agentfs_lines::Error),
}

/// The landing rules' result.
pub type Result<T, E = Error> = core::result::Result<T, E>;

/// A tree's files, name histories and directories, each file's lines as
/// stored (runs) or, for the rules, line by line ([`ByLine`]). `dirs` holds
/// each directory's metadata by path, `""` the root.
#[derive(Clone, Debug, Default)]
pub struct Snapshot<L = Lines> {
    pub files: BTreeMap<MergeFileIdentity, File<L>>,
    pub names: BTreeMap<MergeFileIdentity, NameHistory>,
    pub dirs: BTreeMap<String, Meta>,
}

/// One file as the landing rules read it: its object, its value and its
/// metadata. Its value is flattened, so a lines file's JSON keeps today's
/// `"lines": ...` field.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct File<L = Lines> {
    pub object: u64,
    #[serde(flatten)]
    pub value: Value<L>,
    pub meta: Meta,
}

impl<L> File<L> {
    /// The file's line map: [`Error::Format`] for an opaque file, which the
    /// rules do not decide yet.
    pub(crate) fn lines(&self) -> Result<&L> {
        match &self.value {
            Value::Lines(lines) => Ok(lines),
            Value::Opaque(_) => Err(Error::Format),
        }
    }

    /// The file's line map, to change.
    #[cfg(test)]
    pub(crate) fn lines_mut(&mut self) -> &mut L {
        match &mut self.value {
            Value::Lines(lines) => lines,
            Value::Opaque(_) => panic!("an opaque file has no lines"),
        }
    }
}

/// A file's lines one by one, every version with its ancestor: what the rules read.
pub(crate) type Expanded = agentfs_lines::Expanded<LineVersion>;

/// A snapshot line by line.
pub(crate) type ByLine = Snapshot<Expanded>;

impl Snapshot {
    /// The snapshot line by line: a take's cost, its files' line counts. An
    /// opaque file stays as it is.
    pub(crate) fn by_line(&self) -> Result<ByLine> {
        Ok(Snapshot {
            files: self
                .files
                .iter()
                .map(|(id, f)| {
                    let value = match &f.value {
                        Value::Lines(lines) => Value::Lines(lines.expand()),
                        Value::Opaque(opaque) => Value::Opaque(opaque.clone()),
                    };
                    Ok((
                        *id,
                        File {
                            object: f.object,
                            value,
                            meta: f.meta,
                        },
                    ))
                })
                .collect::<Result<_>>()?,
            names: self.names.clone(),
            dirs: self.dirs.clone(),
        })
    }
}

impl ByLine {
    /// The snapshot as stored.
    pub(crate) fn stored(self) -> Result<Snapshot> {
        Ok(Snapshot {
            files: self
                .files
                .into_iter()
                .map(|(id, f)| {
                    let value = match f.value {
                        Value::Lines(lines) => Value::Lines(Lines::from_expanded(&lines)?),
                        Value::Opaque(opaque) => Value::Opaque(opaque),
                    };
                    Ok((
                        id,
                        File {
                            object: f.object,
                            value,
                            meta: f.meta,
                        },
                    ))
                })
                .collect::<Result<_>>()?,
            names: self.names,
            dirs: self.dirs,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Version {
    Name {
        file: MergeFileIdentity,
        version: EventNumber,
    },
    Line {
        file: MergeFileIdentity,
        version: LineVersion,
    },
    /// An entry rules 13 and 14 judged: a file's path, or a directory's and a `/`.
    Entry { path: String },
    /// A member's opaque value: the point that wrote it (R16.2).
    Opaque {
        file: MergeFileIdentity,
        version: EventNumber,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CollisionKind {
    Name,
    Line,
    Whole,
    /// Rule 13 or 14: its cause; the collision's `lost` and `winner` are the entry.
    Entry(Cause),
    /// R16.2: a member's point lost to the upstream's, which neither saw.
    Opaque,
}

/// One decision of a landing. In `Agentfs-Collisions` a line or name decision is
/// `{"lost":..,"winner":..,"kind":..}`; a decision by rule 13 or 14 is
/// `{"cause":"metadata"|"directory-not-empty"|"directory-gone","path":..}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "StoredCollision", into = "StoredCollision")]
pub struct Collision {
    pub lost: Version,
    pub winner: Version,
    pub kind: CollisionKind,
}

/// A [`Collision`] as history and the journal hold it.
#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum StoredCollision {
    Entry {
        cause: Cause,
        path: String,
    },
    Versions {
        lost: Version,
        winner: Version,
        kind: CollisionKind,
    },
}

impl From<Collision> for StoredCollision {
    fn from(c: Collision) -> Self {
        match (c.kind, c.lost) {
            (CollisionKind::Entry(cause), Version::Entry { path }) => Self::Entry { cause, path },
            (kind, lost) => Self::Versions {
                lost,
                winner: c.winner,
                kind,
            },
        }
    }
}

impl From<StoredCollision> for Collision {
    fn from(c: StoredCollision) -> Self {
        match c {
            StoredCollision::Entry { cause, path } => Self {
                lost: Version::Entry { path: path.clone() },
                winner: Version::Entry { path },
                kind: CollisionKind::Entry(cause),
            },
            StoredCollision::Versions { lost, winner, kind } => Self { lost, winner, kind },
        }
    }
}

#[derive(Clone, Debug)]
pub struct Decision<L = Lines> {
    pub snapshot: Snapshot<L>,
    pub collisions: Vec<Collision>,
}

/// Rule 3's answer for one incoming version against the upstream's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Verdict<V> {
    /// The version applies (agreeing deletes included).
    Apply,
    /// The upstream holds this version or one written over it.
    Drop,
    /// Concurrent versions: the upstream's wins.
    Lose { winner: V },
}

/// Earlier decisions in the upstream's history: each lost version and the version it lost to.
pub type PriorDecisions = BTreeMap<Version, Version>;

/// Rule 3 at the upstream's queue: one change (`incoming`, made on `base`) into the upstream's
/// head. Verdicts, names (R11.2), placing (R3e.1, R10.4, R10.8), whole (R3e). A transaction's
/// commit and a landing alike. What never crosses is taken out of the change first (R17.3,
/// R17.4, [`crossing`]).
pub fn land(
    upstream: &Snapshot,
    base: &Snapshot,
    incoming: &Snapshot,
    prior: &PriorDecisions,
) -> Result<Decision> {
    let (base, incoming) = crossing::landing(base, incoming)?;
    let decision = land_by_line(
        &upstream.by_line()?,
        &base.by_line()?,
        &incoming.by_line()?,
        prior,
    )?;
    Ok(Decision {
        snapshot: decision.snapshot.stored()?,
        collisions: decision.collisions,
    })
}

/// The answer for a change that may not land, whatever the upstream holds: `path` in it cannot be
/// kept. The upstream unchanged, every version of the change lost whole to that entry (R3e), its
/// own losses as [`land`] gives them.
pub fn refuse(
    upstream: &Snapshot,
    base: &Snapshot,
    incoming: &Snapshot,
    prior: &PriorDecisions,
    path: &str,
) -> Result<Decision> {
    let (base, incoming) = crossing::landing(base, incoming)?;
    let upstream = upstream.by_line()?;
    let mut judged = judge(&upstream, &base.by_line()?, &incoming.by_line()?, prior)?;
    let entry = Version::Entry {
        path: path.to_owned(),
    };
    for candidate in &mut judged.candidates {
        candidate
            .loss
            .get_or_insert_with(|| (entry.clone(), CollisionKind::Whole));
    }
    let decision = whole::whole(&upstream, upstream.clone(), judged.candidates);
    Ok(Decision {
        snapshot: decision.snapshot.stored()?,
        collisions: decision.collisions,
    })
}

/// A change judged: every version of it with its own loss, and the upstream with it applied.
struct Judged {
    candidates: Vec<verdicts::Candidate>,
    applied: ByLine,
}

fn land_by_line(
    upstream: &ByLine,
    base: &ByLine,
    incoming: &ByLine,
    prior: &PriorDecisions,
) -> Result<Decision<Expanded>> {
    let Judged {
        candidates,
        applied,
    } = judge(upstream, base, incoming, prior)?;
    Ok(whole::whole(upstream, applied, candidates))
}

fn judge(
    upstream: &ByLine,
    base: &ByLine,
    incoming: &ByLine,
    prior: &PriorDecisions,
) -> Result<Judged> {
    let verdicts::Verdicts {
        mut candidates,
        applied_names,
        files,
        opaque,
    } = verdicts::verdicts(upstream, base, incoming, prior)?;
    names::displace(upstream, base, incoming, &applied_names, &mut candidates)?;
    // Rules 13 and 14: the change's metadata and directories against the upstream's.
    for (at, loss) in entries::land(base, incoming, upstream)?
        .into_iter()
        .enumerate()
    {
        let entry = Version::Entry { path: loss.path };
        candidates.push(verdicts::Candidate {
            order: verdicts::Order {
                of: verdicts::Of::Entry,
                file: MergeFileIdentity(0),
                at,
            },
            lost: entry.clone(),
            loss: Some((entry, CollisionKind::Entry(loss.cause))),
        });
    }
    let mut applied = upstream.clone();
    for (id, name) in applied_names {
        if name.is_ended()? {
            applied.files.remove(&id);
        } else if let alloc::collections::btree_map::Entry::Vacant(entry) = applied.files.entry(id)
        {
            // A live name for an identity the upstream lacks makes an empty file. Only lines of
            // this change apply; lines of an earlier change that lost stay absent.
            let file = incoming.files.get(&id).ok_or(Error::Format)?;
            entry.insert(File {
                object: file.object,
                value: Value::Lines(Expanded::default()),
                meta: file.meta,
            });
        }
        applied.names.insert(id, name);
    }
    // R16.2: each member's value that lands, whole.
    applied.files.extend(opaque);
    let empty = Expanded::default();
    for (id, verdicts) in files {
        let file = incoming.files.get(&id).ok_or(Error::Format)?;
        let theirs = upstream.files.get(&id);
        let placed = placing::place(
            match theirs {
                Some(f) => f.lines()?,
                None => &empty,
            },
            file.lines()?,
            &verdicts,
        )?;
        for (lost, winner) in placed.joins {
            let lost = Version::Line {
                file: id,
                version: lost,
            };
            if let Some(candidate) = candidates.iter_mut().find(|c| c.lost == lost) {
                candidate.loss = Some((
                    Version::Line {
                        file: id,
                        version: winner,
                    },
                    CollisionKind::Line,
                ));
            }
        }
        applied.files.insert(
            id,
            File {
                object: theirs.map_or(file.object, |f| f.object),
                value: Value::Lines(placed.lines),
                meta: theirs.map_or(file.meta, |f| f.meta),
            },
        );
    }
    // Rule 13: each value the change wrote, over the upstream's.
    entries::apply(base, incoming, &mut applied)?;
    Ok(Judged {
        candidates,
        applied,
    })
}

/// The keys of the upstream a landing of the change from `base` to `incoming` reads beside its
/// own (rule 14): a later step touching one refuses the take.
pub fn consulted(base: &Snapshot, incoming: &Snapshot) -> Result<BTreeSet<queue::Key>> {
    entries::consulted(base, incoming)
}

/// A sync never decides (R3a): the upstream's snapshot with the fork's undecided versions kept
/// (R3d). Placing over every file either side holds, then names; a live name with no placed file
/// is [`Error::Format`]. `last` holds the upstream's last value of each file it ended that the
/// fork keeps under an undecided name: until the upstream decides, that file reads as any other
/// (R3a, R3d, finding 44). A member is not placed: a group the fork holds an undecided point of
/// shows the fork's members, every one and only those (its names kept, the upstream's other
/// members of it hidden); any other member shows the upstream's value (R16.2). The upstream's
/// files that never cross are hidden and the fork's kept first (R17.3, R17.4, [`crossing`]).
pub fn sync(
    upstream: &Snapshot,
    fork: &Snapshot,
    undecided: &Undecided,
    last: &BTreeMap<MergeFileIdentity, Value>,
) -> Result<Synced> {
    let upstream = &crossing::syncing(upstream, fork)?;
    let kept = kept_groups(upstream, fork, undecided)?;
    let in_kept = |name: Option<&NameHistory>| -> Result<bool> {
        Ok(match name {
            Some(name) => name
                .path()?
                .is_some_and(|p| kept.contains(&queue::group(p))),
            None => false,
        })
    };
    let mut upstream = upstream.clone();
    let mut own_names = undecided.names.clone();
    for (id, name) in &fork.names {
        if in_kept(Some(name))? {
            own_names.insert((*id, name.head));
        }
    }
    let hidden: Vec<MergeFileIdentity> = upstream
        .names
        .iter()
        .filter(|(id, _)| !fork.names.contains_key(id))
        .map(|(id, name)| Ok((*id, in_kept(Some(name))?)))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .filter_map(|(id, hide)| hide.then_some(id))
        .collect();
    for id in hidden {
        upstream.names.remove(&id);
        upstream.files.remove(&id);
    }
    let (upstream, fork) = (upstream.by_line()?, fork.by_line()?);
    let last_lines = last
        .iter()
        .filter_map(|(id, value)| match value {
            Value::Lines(lines) => Some((*id, lines.expand())),
            Value::Opaque(_) => None,
        })
        .collect();
    let mut placed = placing::sync_files(
        &lines_only(&upstream),
        &lines_only(&fork),
        &undecided.lines,
        &undecided.metas,
        &last_lines,
    )?;
    for (id, file) in sync_members(&upstream, &fork, &undecided.metas, |id| {
        in_kept(fork.names.get(&id))
    })? {
        placed.insert(id, file);
    }
    let mut names = names::sync_names(&upstream, &fork, &own_names)?;
    let mut files = BTreeMap::new();
    for (id, name) in &names {
        if !name.is_ended()? {
            files.insert(*id, placed.remove(id).ok_or(Error::Format)?);
        }
    }
    let (dirs, unruled) = entries::sync(&upstream, &fork, &undecided.dirs, &mut names, &mut files)?;
    Ok(Synced {
        snapshot: Snapshot { files, names, dirs }.stored()?,
        unruled,
    })
}

/// The groups whose members' values a sync keeps as the fork holds them: each of a member with
/// an undecided point (R16.2), by its lock key.
fn kept_groups(
    upstream: &Snapshot,
    fork: &Snapshot,
    undecided: &Undecided,
) -> Result<BTreeSet<queue::Key>> {
    let mut kept = BTreeSet::new();
    for id in undecided.opaque.keys() {
        let path = fork
            .names
            .get(id)
            .ok_or(Error::Format)?
            .path()?
            .ok_or(Error::Format)?;
        kept.insert(queue::group(path));
    }
    // A point that removed members is undecided by their ended names: its group is kept too
    // (G6: an undecided removal keeps the group absent). A member the upstream still holds.
    for (id, _) in &undecided.names {
        let Some(name) = fork.names.get(id) else {
            continue;
        };
        let member = upstream
            .files
            .get(id)
            .is_some_and(|file| matches!(file.value, Value::Opaque(_)));
        if fork.files.contains_key(id) || !member {
            continue;
        }
        if let Some(path) = last_path(name)? {
            kept.insert(queue::group(path));
        }
    }
    Ok(kept)
}

/// The last path a name had before it ended.
fn last_path(name: &NameHistory) -> Result<Option<&str>> {
    let mut at = Some(name.head);
    while let Some(event) = at {
        let version = name.versions.get(&event).ok_or(Error::Format)?;
        if let Some(path) = &version.path {
            return Ok(Some(path));
        }
        at = version.over;
    }
    Ok(None)
}

/// A snapshot without its members: what placing reads.
fn lines_only(snapshot: &ByLine) -> ByLine {
    Snapshot {
        files: snapshot
            .files
            .iter()
            .filter(|(_, file)| matches!(file.value, Value::Lines(_)))
            .map(|(id, file)| (*id, file.clone()))
            .collect(),
        names: snapshot.names.clone(),
        dirs: snapshot.dirs.clone(),
    }
}

/// Each member either side holds, as a sync shows it: the fork's where its group is kept
/// (`kept`), else the upstream's value on the fork's object, or the fork's own where the
/// upstream has none. Metadata as a lines file's (rule 13).
fn sync_members(
    upstream: &ByLine,
    fork: &ByLine,
    own_meta: &BTreeSet<MergeFileIdentity>,
    kept: impl Fn(MergeFileIdentity) -> Result<bool>,
) -> Result<BTreeMap<MergeFileIdentity, File<Expanded>>> {
    let is_member = |file: &&File<Expanded>| matches!(file.value, Value::Opaque(_));
    let ids: BTreeSet<_> = upstream
        .files
        .iter()
        .chain(fork.files.iter())
        .filter(|(_, file)| is_member(file))
        .map(|(id, _)| *id)
        .collect();
    let mut out = BTreeMap::new();
    for id in ids {
        let file = match (upstream.files.get(&id), fork.files.get(&id)) {
            (_, Some(own)) if kept(id)? => own.clone(),
            (Some(theirs), Some(own)) => File {
                object: own.object,
                value: theirs.value.clone(),
                meta: if own_meta.contains(&id) {
                    own.meta
                } else {
                    theirs.meta
                },
            },
            (Some(theirs), None) => File {
                object: fork
                    .names
                    .get(&id)
                    .map_or(theirs.object, |ended| ended.head.object()),
                value: theirs.value.clone(),
                meta: theirs.meta,
            },
            (None, Some(own)) => own.clone(),
            (None, None) => return Err(Error::Format),
        };
        out.insert(id, file);
    }
    Ok(out)
}

/// A sync's result: the fork's snapshot, and the first entry it left out because the
/// rules do not decide it ([`entries::sync`]).
pub struct Synced {
    pub snapshot: Snapshot,
    pub unruled: Option<String>,
}

/// One identity as one side of a change holds it: its file and its name history, each absent
/// where that side has none. What the per-identity rules ([`touches_file`], [`consulted_file`])
/// read, so a whole snapshot and a walk of two commits ask them the same question.
#[derive(Debug)]
pub struct Met<'a, L = Lines> {
    pub file: Option<&'a File<L>>,
    pub name: Option<&'a NameHistory>,
}

impl<L> Clone for Met<'_, L> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<L> Copy for Met<'_, L> {}

impl<'a, L> Met<'a, L> {
    /// Identity `id` as `snapshot` holds it.
    pub fn of(snapshot: &'a Snapshot<L>, id: MergeFileIdentity) -> Self {
        Self {
            file: snapshot.files.get(&id),
            name: snapshot.names.get(&id),
        }
    }

    /// Its path where this side holds it live: a file, and a name whose head has a path.
    ///
    /// # Errors
    ///
    /// [`Error::Format`] for a name history with no head version.
    pub fn live(&self) -> Result<Option<&'a str>> {
        match (self.file, self.name) {
            (Some(_), Some(name)) => name.path(),
            _ => Ok(None),
        }
    }
}

/// A step's lock keys (R9, R9.1): every file whose name head, lines or metadata differ, and each
/// path it had or has; every directory added, removed or changed. A member's change is its
/// group's key alone, for each path it had or has ([`queue::group`], R16.3): a group is one lock.
/// The same as [`touches_file`] over every identity either side holds and [`touches_dir`] over
/// every directory.
pub fn touches(before: &Snapshot, after: &Snapshot) -> BTreeSet<queue::Key> {
    let ids: BTreeSet<_> = before
        .names
        .keys()
        .chain(after.names.keys())
        .chain(before.files.keys())
        .chain(after.files.keys())
        .copied()
        .collect();
    let mut keys = BTreeSet::new();
    for id in ids {
        touches_file(id, Met::of(before, id), Met::of(after, id), &mut keys);
    }
    for path in before.dirs.keys().chain(after.dirs.keys()) {
        touches_dir(path, before.dirs.get(path), after.dirs.get(path), &mut keys);
    }
    keys
}

/// The keys one identity's change touches ([`touches`]): none where its name head, value and
/// metadata are the same on both sides; else its identity and each path it had or has, or a
/// member's group at each of those paths alone.
pub fn touches_file(
    id: MergeFileIdentity,
    before: Met<'_>,
    after: Met<'_>,
    keys: &mut BTreeSet<queue::Key>,
) {
    let (old, new) = (before.name, after.name);
    if old.map(|h| h.head) == new.map(|h| h.head)
        && before.file.map(|file| (&file.value, file.meta))
            == after.file.map(|file| (&file.value, file.meta))
    {
        return;
    }
    let member = before
        .file
        .or(after.file)
        .is_some_and(|file| matches!(file.value, Value::Opaque(_)));
    if member {
        for history in [old, new].into_iter().flatten() {
            if let Ok(Some(path)) = history.path() {
                keys.insert(queue::group(path));
            }
        }
        return;
    }
    keys.insert(queue::Key::File(id));
    for history in [old, new].into_iter().flatten() {
        // A history with no head version names no path.
        if let Ok(Some(path)) = history.path() {
            keys.insert(queue::Key::Name(path.to_owned()));
        }
    }
}

/// The key a directory's change touches ([`touches`]): its path, where its record differs.
pub fn touches_dir(
    path: &str,
    before: Option<&Meta>,
    after: Option<&Meta>,
    keys: &mut BTreeSet<queue::Key>,
) {
    if before != after {
        keys.insert(queue::Key::Name(path.to_owned()));
    }
}

/// Rule 14's keys for one identity ([`consulted`]): where the change puts it live at a path
/// where `base` did not hold it, that path and its directory.
///
/// # Errors
///
/// As [`Met::live`].
pub fn consulted_file(base: Met<'_>, tip: Met<'_>, keys: &mut BTreeSet<queue::Key>) -> Result<()> {
    entries::consulted_entry(base.live()?, tip.live()?, keys);
    Ok(())
}

/// Rule 14's keys for one directory ([`consulted`]): a directory the change removes, or one it
/// makes, with the directory it is made in. The root is never removed.
pub fn consulted_dir(path: &str, in_base: bool, in_tip: bool, keys: &mut BTreeSet<queue::Key>) {
    entries::consulted_dir(path, in_base, in_tip, keys);
}

/// A plain file's metadata, for unit tests.
#[cfg(test)]
pub(crate) const TEST_FILE: Meta = Meta {
    kind: agentfs_contracts::meta::Kind::File,
    mode: agentfs_contracts::meta::Perm::from_mode(0o644),
    uid: 1000,
    gid: 1000,
};

/// The rules' tests' bytes: a map holds none, so each test notes every new
/// line's bytes by its version (a version is written once) and renders a map
/// from them.
#[cfg(test)]
pub(crate) mod test_bytes {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::process::Command;

    use super::Expanded;
    use crate::{EventNumber, LineVersion, Lines, Versions};
    use agentfs_lines::Line;

    thread_local! {
        static NOTED: RefCell<HashMap<LineVersion, Vec<u8>>> = RefCell::new(HashMap::new());
    }

    fn note_live(lines: &Expanded, image: &[u8]) {
        let parts = image.split_inclusive(|b| *b == b'\n');
        NOTED.with(|noted| {
            let mut noted = noted.borrow_mut();
            for (line, part) in lines.lines.iter().filter(|l| l.live).zip(parts) {
                noted.entry(line.version).or_insert_with(|| part.to_vec());
            }
        });
    }

    /// The bytes of `lines`' live lines.
    pub(crate) fn of(lines: &Expanded) -> Vec<u8> {
        NOTED.with(|noted| {
            let noted = noted.borrow();
            lines
                .lines
                .iter()
                .filter(|l| l.live)
                .flat_map(|l| noted[&l.version].clone())
                .collect()
        })
    }

    /// The bytes of a stored map's live lines.
    pub(crate) fn of_map(lines: &Lines) -> Vec<u8> {
        of(&lines.expand())
    }

    /// `bytes` saved over `base` with `event`'s new versions.
    pub(crate) fn save(base: &Lines, bytes: &[u8], event: u64) -> Lines {
        let old = of_map(base);
        let mut versions = Versions::of(EventNumber::new(event));
        let map = base
            .align_bytes_with(&old, bytes, Command::spawn, |n| versions.take(n))
            .unwrap();
        note_live(&map.expand(), bytes);
        map
    }

    /// [`save`], line by line.
    pub(crate) fn save_lines(base: &Expanded, bytes: &[u8], event: u64) -> Expanded {
        save(&Lines::from_expanded(base).unwrap(), bytes, event).expand()
    }

    /// `line` now of these bytes.
    pub(crate) fn set(line: &mut Line<LineVersion>, bytes: &[u8]) {
        *line = self::line(line.identity, line.version, bytes);
    }

    /// A live line of these bytes.
    pub(crate) fn line(
        identity: LineVersion,
        version: LineVersion,
        bytes: &[u8],
    ) -> Line<LineVersion> {
        NOTED.with(|noted| noted.borrow_mut().insert(version, bytes.to_vec()));
        Line {
            identity,
            version,
            live: true,
            open: (!bytes.ends_with(b"\n")).then_some(bytes.len() as u64),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentfs_lines::Line;

    /// The landing's rules, as the referee's one entry runs them.
    fn judge(
        upstream: &Snapshot,
        base: &Snapshot,
        incoming: &Snapshot,
        prior: &PriorDecisions,
    ) -> Result<Decision> {
        land(upstream, base, incoming, prior)
    }

    fn path(history: &NameHistory) -> Result<Option<&str>> {
        history.path()
    }

    fn file(snapshot: &mut Snapshot, id: u64, path: &str, bytes: &[u8]) {
        let key = MergeFileIdentity(id);
        let lines = test_bytes::save(&Lines::default(), bytes, id);
        snapshot
            .names
            .insert(key, NameHistory::created(EventNumber::new(id), path.into()));
        snapshot.files.insert(
            key,
            File {
                object: id,
                value: Value::Lines(lines),
                meta: TEST_FILE,
            },
        );
    }
    fn edit(snapshot: &mut Snapshot, id: u64, bytes: &[u8], seq: u64) {
        let file = snapshot.files.get_mut(&MergeFileIdentity(id)).unwrap();
        let saved = test_bytes::save(file.lines().unwrap(), bytes, seq);
        *file.lines_mut() = saved;
    }
    /// A member at `path` whose value is the point `version`, written over `over`.
    fn member(snapshot: &mut Snapshot, id: u64, path: &str, version: u64, over: Option<u64>) {
        let key = MergeFileIdentity(id);
        snapshot
            .names
            .entry(key)
            .or_insert_with(|| NameHistory::created(EventNumber::new(id), path.into()));
        let opaque = match (snapshot.files.get(&key), over) {
            (
                Some(File {
                    value: Value::Opaque(old),
                    ..
                }),
                Some(over),
            ) => {
                assert_eq!(old.version, EventNumber::new(over));
                old.written_over(EventNumber::new(version))
            }
            _ => Opaque::first(EventNumber::new(version)),
        };
        snapshot.files.insert(
            key,
            File {
                object: id,
                value: Value::Opaque(opaque),
                meta: TEST_FILE,
            },
        );
    }

    /// A point of a group: every member present written at `version`.
    fn point(snapshot: &mut Snapshot, ids: &[u64], version: u64) {
        for id in ids {
            let key = MergeFileIdentity(*id);
            let Some(File {
                value: Value::Opaque(old),
                ..
            }) = snapshot.files.get(&key)
            else {
                panic!("no member {id}");
            };
            let over = old.version.get();
            let path = snapshot.names[&key].path().unwrap().unwrap().to_owned();
            member(snapshot, *id, &path, version, Some(over));
        }
    }

    /// A group `x.db` (1) and `x.db-wal` (2) at point 10, beside a lines file (3).
    fn grouped() -> Snapshot {
        let mut snapshot = Snapshot::default();
        member(&mut snapshot, 1, "x.db", 10, None);
        member(&mut snapshot, 2, "x.db-wal", 10, None);
        file(&mut snapshot, 3, "notes", b"one\n");
        snapshot
    }

    fn opaque_of(snapshot: &Snapshot, id: u64) -> EventNumber {
        match &snapshot.files[&MergeFileIdentity(id)].value {
            Value::Opaque(opaque) => opaque.version,
            Value::Lines(_) => panic!("{id} is no member"),
        }
    }

    /// R16.2: a fork's point lands whole over an upstream whose group is
    /// the one it was written over, a new member and all.
    #[test]
    fn a_forks_point_lands_whole_over_an_unchanged_group() {
        let base = grouped();
        let mut fork = base.clone();
        point(&mut fork, &[1, 2], 20);
        member(&mut fork, 4, "x.db-journal", 20, None);
        let decision = judge(&base, &base, &fork, &PriorDecisions::new()).unwrap();
        assert!(decision.collisions.is_empty());
        for id in [1, 2, 4] {
            assert_eq!(opaque_of(&decision.snapshot, id), EventNumber::new(20));
        }
        // The upstream already holding it, or a later point over it: dropped.
        let decision = judge(&fork, &base, &fork, &PriorDecisions::new()).unwrap();
        assert!(decision.collisions.is_empty());
        assert_eq!(opaque_of(&decision.snapshot, 1), EventNumber::new(20));
    }

    /// R16.2: both changed the group without seeing each other: the
    /// upstream's wins whole, every member of the fork's point recorded
    /// lost; the fork's line edit in the same change loses with it (3e).
    #[test]
    fn both_changed_the_upstreams_group_wins_whole() {
        let base = grouped();
        let mut upstream = base.clone();
        point(&mut upstream, &[1, 2], 15);
        let mut fork = base.clone();
        point(&mut fork, &[1], 20);
        member(&mut fork, 2, "x.db-wal", 20, Some(10));
        edit(&mut fork, 3, b"two\n", 20);
        let decision = judge(&upstream, &base, &fork, &PriorDecisions::new()).unwrap();
        assert_eq!(opaque_of(&decision.snapshot, 1), EventNumber::new(15));
        assert_eq!(opaque_of(&decision.snapshot, 2), EventNumber::new(15));
        assert_eq!(
            test_bytes::of_map(
                decision.snapshot.files[&MergeFileIdentity(3)]
                    .lines()
                    .unwrap()
            ),
            b"one\n"
        );
        let opaque: Vec<_> = decision
            .collisions
            .iter()
            .filter(|c| c.kind == CollisionKind::Opaque)
            .map(|c| (c.lost.clone(), c.winner.clone()))
            .collect();
        let v = |file, version| Version::Opaque {
            file: MergeFileIdentity(file),
            version: EventNumber::new(version),
        };
        assert_eq!(opaque, vec![(v(1, 20), v(1, 15)), (v(2, 20), v(2, 15))]);
        // A collision's stored text names the member's version.
        let text =
            serde_json::to_string(&decision.collisions[decision.collisions.len() - 1]).unwrap();
        assert_eq!(
            text,
            r#"{"lost":{"Opaque":{"file":2,"version":20}},"winner":{"Opaque":{"file":2,"version":15}},"kind":"Opaque"}"#
        );
    }

    /// Rule 3e for groups (rule16-fix M6): one change holding the points of
    /// two groups lands or loses whole; one group's loss keeps the other's
    /// point out too.
    #[test]
    fn a_change_holding_two_groups_lands_or_loses_whole() {
        let mut base = grouped();
        member(&mut base, 5, "y.db", 11, None);
        let mut fork = base.clone();
        point(&mut fork, &[1, 2, 5], 20);
        let landed = judge(&base, &base, &fork, &PriorDecisions::new()).unwrap();
        assert!(landed.collisions.is_empty());
        assert_eq!(opaque_of(&landed.snapshot, 5), EventNumber::new(20));
        let mut upstream = base.clone();
        point(&mut upstream, &[5], 15);
        let lost = judge(&upstream, &base, &fork, &PriorDecisions::new()).unwrap();
        assert_eq!(opaque_of(&lost.snapshot, 1), EventNumber::new(10));
        assert_eq!(opaque_of(&lost.snapshot, 5), EventNumber::new(15));
        assert_eq!(lost.collisions.len(), 3);
    }

    /// A member's removal or edit against the other side's change it never
    /// saw loses: the fork's point that ended a member the upstream wrote
    /// again, and a fork's point of a member the upstream ended.
    #[test]
    fn a_members_removal_against_an_unseen_point_loses() {
        let base = grouped();
        let mut upstream = base.clone();
        point(&mut upstream, &[1, 2], 15);
        let mut fork = base.clone();
        point(&mut fork, &[1], 20);
        unlink(&mut fork, 2, 20, None);
        let decision = judge(&upstream, &base, &fork, &PriorDecisions::new()).unwrap();
        assert!(decision.snapshot.files.contains_key(&MergeFileIdentity(2)));
        assert!(
            decision
                .collisions
                .iter()
                .any(|c| c.kind == CollisionKind::Opaque)
        );

        let mut upstream = base.clone();
        point(&mut upstream, &[1], 15);
        unlink(&mut upstream, 2, 15, None);
        let mut fork = base.clone();
        point(&mut fork, &[1, 2], 20);
        let decision = judge(&upstream, &base, &fork, &PriorDecisions::new()).unwrap();
        assert!(!decision.snapshot.files.contains_key(&MergeFileIdentity(2)));
        assert!(!decision.collisions.is_empty());
    }

    /// R16.3: a member's change is its group's key alone, for every member
    /// and path, never a per-file key; a lines file keeps its own.
    #[test]
    fn a_members_change_touches_its_group_alone() {
        let base = grouped();
        let mut after = base.clone();
        point(&mut after, &[2], 20);
        assert_eq!(
            touches(&base, &after),
            [queue::Key::Group("x.db".into())].into_iter().collect()
        );
        member(&mut after, 4, "x.db-journal", 20, None);
        edit(&mut after, 3, b"two\n", 20);
        assert_eq!(
            touches(&base, &after),
            [
                queue::Key::File(MergeFileIdentity(3)),
                queue::Key::Name("notes".into()),
                queue::Key::Group("x.db".into()),
            ]
            .into_iter()
            .collect()
        );
    }

    struct LandedBelow(u64);
    impl Landed for LandedBelow {
        type Error = Error;
        fn landed(&mut self, save: EventNumber) -> Result<bool> {
            Ok(save.get() < self.0)
        }
        fn record_landed(&mut self, _: Record<'_>) -> Result<bool> {
            Ok(true)
        }
    }

    /// R16.2 at a sync: a group the fork holds an undecided point of shows
    /// the fork's members, every one and only those; a decided one shows
    /// the upstream's, its new members included.
    #[test]
    fn a_sync_keeps_the_forks_undecided_group_whole() {
        let base = grouped();
        let mut upstream = base.clone();
        point(&mut upstream, &[1, 2], 15);
        member(&mut upstream, 4, "x.db-journal", 15, None);
        let mut fork = base.clone();
        point(&mut fork, &[1, 2], 20);
        let open = undecided(&fork, &upstream, &mut LandedBelow(16)).unwrap();
        assert_eq!(
            open.opaque.keys().copied().collect::<Vec<_>>(),
            [MergeFileIdentity(1), MergeFileIdentity(2)]
        );
        let synced = sync(&upstream, &fork, &open, &BTreeMap::new())
            .unwrap()
            .snapshot;
        assert_eq!(opaque_of(&synced, 1), EventNumber::new(20));
        assert_eq!(opaque_of(&synced, 2), EventNumber::new(20));
        assert!(!synced.files.contains_key(&MergeFileIdentity(4)));
        assert!(!synced.names.contains_key(&MergeFileIdentity(4)));

        let decided = undecided(&fork, &upstream, &mut LandedBelow(u64::MAX)).unwrap();
        assert!(decided.opaque.is_empty());
        let mut seen = upstream.clone();
        point(&mut seen, &[1, 2, 4], 25);
        let synced = sync(&seen, &fork, &decided, &BTreeMap::new())
            .unwrap()
            .snapshot;
        for id in [1, 2, 4] {
            assert_eq!(opaque_of(&synced, id), EventNumber::new(25));
        }
    }

    /// G6: a fork's undecided point that removed its group keeps it absent,
    /// even where the upstream made a new member of it since.
    #[test]
    fn a_sync_keeps_the_forks_undecided_removal() {
        let base = grouped();
        let mut upstream = base.clone();
        point(&mut upstream, &[1, 2], 15);
        member(&mut upstream, 4, "x.db-journal", 15, None);
        let mut fork = base.clone();
        unlink(&mut fork, 1, 20, None);
        unlink(&mut fork, 2, 20, None);
        let open = undecided(&fork, &upstream, &mut LandedBelow(16)).unwrap();
        let synced = sync(&upstream, &fork, &open, &BTreeMap::new())
            .unwrap()
            .snapshot;
        for id in [1, 2, 4] {
            assert!(!synced.files.contains_key(&MergeFileIdentity(id)), "{id}");
        }
        assert!(synced.files.contains_key(&MergeFileIdentity(3)));
    }
    fn rename(snapshot: &mut Snapshot, id: u64, path: &str, seq: u64) {
        snapshot
            .names
            .get_mut(&MergeFileIdentity(id))
            .unwrap()
            .advance(EventNumber::new(seq), Some(path.into()), None);
    }
    fn unlink(snapshot: &mut Snapshot, id: u64, seq: u64, replaced_by: Option<u64>) {
        snapshot
            .names
            .get_mut(&MergeFileIdentity(id))
            .unwrap()
            .advance(
                EventNumber::new(seq),
                None,
                replaced_by.map(MergeFileIdentity),
            );
        snapshot.files.remove(&MergeFileIdentity(id));
    }
    fn v(text: &str) -> LineVersion {
        text.parse().unwrap()
    }

    #[test]
    fn the_stored_text_is_unchanged() {
        let lines = Lines::from_expanded(&agentfs_lines::Expanded {
            lines: vec![
                Line {
                    identity: v("9:1"),
                    version: v("9:1"),
                    live: true,
                    open: None,
                },
                Line {
                    identity: v("9:2"),
                    version: v("10:1"),
                    live: false,
                    open: None,
                },
            ],
            ancestors: [
                (v("9:1"), None),
                (v("9:2"), None),
                (v("10:1"), Some(v("9:2"))),
            ]
            .into_iter()
            .collect(),
        })
        .unwrap();
        let stored = r#"{"lines":[{"identity":"9:1","version":"9:1","count":1},{"identity":"9:2","version":"10:1","count":1,"dead":true}],"ancestors":[{"version":"9:1","count":2},{"version":"10:1","count":1,"over":"9:2"}]}"#;
        assert_eq!(String::from_utf8(lines.encode().unwrap()).unwrap(), stored);
        assert_eq!(Lines::decode(stored.as_bytes()).unwrap(), lines);

        let mut name = NameHistory::created(EventNumber::new(9), "a".into());
        name.advance(EventNumber::new(10), Some("b".into()), None);
        assert_eq!(
            serde_json::to_string(&name).unwrap(),
            r#"{"head":10,"versions":{"9":{"path":"a","over":null,"replaced_by":null},"10":{"path":"b","over":9,"replaced_by":null}}}"#
        );

        let collision = Collision {
            lost: Version::Line {
                file: MergeFileIdentity(3),
                version: v("10:1"),
            },
            winner: Version::Name {
                file: MergeFileIdentity(2),
                version: EventNumber::new(9),
            },
            kind: CollisionKind::Line,
        };
        let text = r#"{"lost":{"Line":{"file":3,"version":"10:1"}},"winner":{"Name":{"file":2,"version":9}},"kind":"Line"}"#;
        assert_eq!(serde_json::to_string(&collision).unwrap(), text);
        assert_eq!(serde_json::from_str::<Collision>(text).unwrap(), collision);
    }

    fn base() -> Snapshot {
        let mut snapshot = Snapshot::default();
        file(&mut snapshot, 1, "a", b"one\ntwo\n");
        file(&mut snapshot, 2, "b", b"other\n");
        snapshot
    }

    #[test]
    fn rename_and_concurrent_edit_follow_the_identity() {
        let base = base();
        let mut parent = base.clone();
        let mut child = base.clone();
        edit(&mut parent, 1, b"ONE\ntwo\n", 10);
        rename(&mut child, 1, "renamed", 11);
        let decision = judge(&parent, &base, &child, &BTreeMap::new()).unwrap();
        assert!(decision.collisions.is_empty());
        assert_eq!(
            path(&decision.snapshot.names[&MergeFileIdentity(1)]).unwrap(),
            Some("renamed")
        );
        assert_eq!(
            test_bytes::of_map(
                decision.snapshot.files[&MergeFileIdentity(1)]
                    .lines()
                    .unwrap()
            ),
            b"ONE\ntwo\n"
        );
    }

    #[test]
    fn competing_names_keep_parent_and_reject_the_whole_save() {
        let base = base();
        let mut parent = base.clone();
        let mut child = base.clone();
        rename(&mut parent, 1, "shared", 10);
        rename(&mut child, 2, "shared", 11);
        let decision = judge(&parent, &base, &child, &BTreeMap::new()).unwrap();
        assert!(!decision.collisions.is_empty());
        assert_eq!(
            path(&decision.snapshot.names[&MergeFileIdentity(1)]).unwrap(),
            Some("shared")
        );
        assert_eq!(
            path(&decision.snapshot.names[&MergeFileIdentity(2)]).unwrap(),
            Some("b")
        );
    }

    #[test]
    fn unlink_loses_against_an_unseen_parent_edit() {
        let base = base();
        let mut parent = base.clone();
        let mut child = base.clone();
        edit(&mut parent, 1, b"one\nPARENT\n", 10);
        unlink(&mut child, 1, 11, None);
        let decision = judge(&parent, &base, &child, &BTreeMap::new()).unwrap();
        assert!(!decision.collisions.is_empty());
        assert_eq!(
            test_bytes::of_map(
                decision.snapshot.files[&MergeFileIdentity(1)]
                    .lines()
                    .unwrap()
            ),
            b"one\nPARENT\n"
        );
    }

    #[test]
    fn unlink_can_apply_when_parent_only_removed_an_unseen_line() {
        let base = base();
        let mut parent = base.clone();
        let mut child = base.clone();
        edit(&mut parent, 1, b"one\n", 10);
        unlink(&mut child, 1, 11, None);
        let decision = judge(&parent, &base, &child, &BTreeMap::new()).unwrap();
        assert!(decision.collisions.is_empty());
        assert!(!decision.snapshot.files.contains_key(&MergeFileIdentity(1)));
    }

    #[test]
    fn parent_unlink_beats_an_incoming_edit() {
        let base = base();
        let mut parent = base.clone();
        let mut child = base.clone();
        unlink(&mut parent, 1, 10, None);
        edit(&mut child, 1, b"one\nCHILD\n", 11);
        let decision = judge(&parent, &base, &child, &BTreeMap::new()).unwrap();
        assert!(!decision.collisions.is_empty());
        assert!(!decision.snapshot.files.contains_key(&MergeFileIdentity(1)));
    }

    #[test]
    fn an_edit_does_not_create_an_identity_whose_create_lost() {
        let mut base = base();
        file(&mut base, 3, "contested", b"first\n");
        let mut parent = base.clone();
        parent.files.remove(&MergeFileIdentity(3));
        parent.names.remove(&MergeFileIdentity(3));
        let mut child = base.clone();
        edit(&mut child, 3, b"later\n", 11);
        let lost = Version::Name {
            file: MergeFileIdentity(3),
            version: EventNumber::new(3),
        };
        let winner = Version::Name {
            file: MergeFileIdentity(2),
            version: EventNumber::new(2),
        };
        let prior = [(lost, winner.clone())].into_iter().collect();
        let decision = judge(&parent, &base, &child, &prior).unwrap();
        assert!(!decision.snapshot.files.contains_key(&MergeFileIdentity(3)));
        assert!(decision.collisions.iter().any(|c| c.winner == winner));
    }

    #[test]
    fn later_rename_of_rejected_create_has_no_rejected_content() {
        let mut base = base();
        file(&mut base, 3, "contested", b"rejected content\n");
        let mut parent = base.clone();
        parent.files.remove(&MergeFileIdentity(3));
        parent.names.remove(&MergeFileIdentity(3));
        rename(&mut parent, 2, "contested", 10);
        let mut child = base.clone();
        rename(&mut child, 3, "available", 11);
        let lost = Version::Name {
            file: MergeFileIdentity(3),
            version: EventNumber::new(3),
        };
        let winner = Version::Name {
            file: MergeFileIdentity(2),
            version: EventNumber::new(10),
        };
        let prior = [(lost, winner)].into_iter().collect();
        let decision = judge(&parent, &base, &child, &prior).unwrap();
        assert!(decision.collisions.is_empty());
        let renamed = MergeFileIdentity(3);
        assert_eq!(
            path(&decision.snapshot.names[&renamed]).unwrap(),
            Some("available")
        );
        assert_eq!(decision.snapshot.files[&renamed].object, 3);
        assert_eq!(
            test_bytes::of_map(decision.snapshot.files[&renamed].lines().unwrap()),
            b""
        );
        assert_eq!(
            path(&decision.snapshot.names[&MergeFileIdentity(2)]).unwrap(),
            Some("contested")
        );
    }

    #[test]
    fn rename_over_loses_as_one_when_replaced_file_changed() {
        let base = base();
        let mut parent = base.clone();
        let mut child = base.clone();
        edit(&mut parent, 2, b"parent\n", 10);
        unlink(&mut child, 2, 11, Some(1));
        rename(&mut child, 1, "b", 11);
        let decision = judge(&parent, &base, &child, &BTreeMap::new()).unwrap();
        assert_eq!(decision.collisions.len(), 2);
        assert_eq!(
            path(&decision.snapshot.names[&MergeFileIdentity(1)]).unwrap(),
            Some("a")
        );
        assert_eq!(
            test_bytes::of_map(
                decision.snapshot.files[&MergeFileIdentity(2)]
                    .lines()
                    .unwrap()
            ),
            b"parent\n"
        );
        assert!(
            decision
                .collisions
                .iter()
                .any(|c| c.kind == CollisionKind::Whole)
        );
    }

    // R11.2: only a rename-over onto the new name frees the path a live upstream file holds; the
    // same change's plain unlink of that file does not, and the new name loses whole.
    #[test]
    fn only_a_rename_over_onto_the_name_frees_its_path() {
        let base = base();
        let mut plain = base.clone();
        unlink(&mut plain, 2, 11, None);
        rename(&mut plain, 1, "b", 11);
        let decision = judge(&base, &base, &plain, &BTreeMap::new()).unwrap();
        assert!(
            decision
                .collisions
                .iter()
                .any(|c| c.kind == CollisionKind::Name)
        );
        assert_eq!(
            path(&decision.snapshot.names[&MergeFileIdentity(1)]).unwrap(),
            Some("a")
        );
        assert_eq!(
            path(&decision.snapshot.names[&MergeFileIdentity(2)]).unwrap(),
            Some("b")
        );

        let mut over = base.clone();
        unlink(&mut over, 2, 11, Some(1));
        rename(&mut over, 1, "b", 11);
        let decision = judge(&base, &base, &over, &BTreeMap::new()).unwrap();
        assert!(decision.collisions.is_empty());
        assert_eq!(
            path(&decision.snapshot.names[&MergeFileIdentity(1)]).unwrap(),
            Some("b")
        );
        assert!(!decision.snapshot.files.contains_key(&MergeFileIdentity(2)));
    }

    // R10.3, finding 31: an agreeing delete of a file a rename-over named.
    #[test]
    fn rename_over_then_unlink_agrees_with_a_sandbox_unlink() {
        let base = base();
        let mut parent = base.clone();
        let mut child = base.clone();
        unlink(&mut parent, 2, 10, Some(1));
        rename(&mut parent, 1, "b", 10);
        unlink(&mut parent, 1, 11, None);
        unlink(&mut child, 1, 12, None);
        let decision = judge(&parent, &base, &child, &BTreeMap::new()).unwrap();
        assert!(decision.collisions.is_empty());
        let name = &decision.snapshot.names[&MergeFileIdentity(1)];
        assert_eq!(path(name).unwrap(), None);
        assert_eq!(name.head, EventNumber::new(12));
        assert!(!decision.snapshot.files.contains_key(&MergeFileIdentity(1)));
    }

    // R10.8 through the whole-save judge: the later save, written over a save
    // that lost, loses whole to the parent's next line, by a line collision.
    #[test]
    fn unfinished_line_before_a_kept_line_is_a_line_collision() {
        let base = base();
        let mut first = base.clone();
        edit(&mut first, 1, b"y", 11);
        let mut parent = base.clone();
        edit(&mut parent, 1, b"one\nPARENT\n", 10);
        assert!(
            !judge(&parent, &base, &first, &BTreeMap::new())
                .unwrap()
                .collisions
                .is_empty()
        );
        let mut later = first.clone();
        edit(&mut later, 1, b"n6", 12);
        let decision = judge(&parent, &first, &later, &BTreeMap::new()).unwrap();
        assert_eq!(decision.collisions.len(), 1);
        assert_eq!(decision.collisions[0].kind, CollisionKind::Line);
        assert_eq!(
            test_bytes::of_map(
                decision.snapshot.files[&MergeFileIdentity(1)]
                    .lines()
                    .unwrap()
            ),
            b"one\nPARENT\n"
        );
    }

    #[test]
    fn atomic_rewrite_keeps_target_identity_and_merges_clean_lines() {
        let mut base = base();
        file(&mut base, 3, "temp", b"one\nCHILD\n");
        let mut parent = base.clone();
        let mut child = base.clone();
        edit(&mut parent, 1, b"PARENT\ntwo\n", 10);
        unlink(&mut child, 3, 11, None);
        edit(&mut child, 1, b"one\nCHILD\n", 12);
        child.files.get_mut(&MergeFileIdentity(1)).unwrap().object = 3;
        let decision = judge(&parent, &base, &child, &BTreeMap::new()).unwrap();
        assert!(decision.collisions.is_empty());
        assert_eq!(decision.snapshot.files[&MergeFileIdentity(1)].object, 1);
        assert_eq!(
            test_bytes::of_map(
                decision.snapshot.files[&MergeFileIdentity(1)]
                    .lines()
                    .unwrap()
            ),
            b"PARENT\nCHILD\n"
        );
        assert!(!decision.snapshot.files.contains_key(&MergeFileIdentity(3)));
    }
}

#[cfg(test)]
mod sync_tests {
    use super::*;

    /// A snapshot as the sync takes it.
    trait Stored {
        fn stored_snapshot(&self) -> Snapshot;
    }

    impl Stored for Snapshot {
        fn stored_snapshot(&self) -> Snapshot {
            self.clone()
        }
    }

    impl Stored for ByLine {
        fn stored_snapshot(&self) -> Snapshot {
            self.clone().stored().unwrap()
        }
    }

    /// A sync with these undecided versions.
    fn sync(
        upstream: &impl Stored,
        fork: &impl Stored,
        lines: &BTreeSet<LineVersion>,
        names: &BTreeSet<(MergeFileIdentity, EventNumber)>,
        last_lines: &BTreeMap<MergeFileIdentity, Lines>,
    ) -> Result<Snapshot> {
        let undecided = Undecided {
            lines: lines.clone(),
            names: names.clone(),
            ..Undecided::default()
        };
        super::sync(
            &upstream.stored_snapshot(),
            &fork.stored_snapshot(),
            &undecided,
            &last_lines
                .iter()
                .map(|(id, lines)| (*id, Value::Lines(lines.clone())))
                .collect(),
        )
        .map(|synced| synced.snapshot)
    }

    fn path(history: &NameHistory) -> Result<Option<&str>> {
        history.path()
    }

    /// A line version for each name the cases use.
    fn v(name: &str) -> LineVersion {
        let event = [
            "line1", "line2", "line3", "base", "parent", "fork", "insert", "later", "own", "one",
            "two", "three",
        ]
        .iter()
        .position(|known| *known == name)
        .expect("a known name");
        format!("{}:1", event + 1).parse().unwrap()
    }

    fn file(id: u64, path: &str, version: &str, bytes: &[u8]) -> ByLine {
        let identity = MergeFileIdentity(id);
        let line = test_bytes::line(v(&format!("line{id}")), v(version), bytes);
        Snapshot {
            names: [(
                identity,
                NameHistory::created(EventNumber::new(id), path.into()),
            )]
            .into_iter()
            .collect(),
            files: [(
                identity,
                File {
                    object: id,
                    value: Value::Lines(Expanded {
                        lines: vec![line],
                        ancestors: [(v(version), None)].into_iter().collect(),
                    }),
                    meta: TEST_FILE,
                },
            )]
            .into_iter()
            .collect(),
            dirs: BTreeMap::new(),
        }
    }

    #[test]
    fn undecided_line_is_kept_then_parent_decision_arrives() {
        let mut parent = file(1, "a", "base", b"old\n");
        let mut fork = parent.clone();
        parent
            .files
            .get_mut(&MergeFileIdentity(1))
            .unwrap()
            .lines_mut()
            .lines[0]
            .version = v("parent");
        test_bytes::set(
            &mut parent
                .files
                .get_mut(&MergeFileIdentity(1))
                .unwrap()
                .lines_mut()
                .lines[0],
            b"parent\n",
        );
        parent
            .files
            .get_mut(&MergeFileIdentity(1))
            .unwrap()
            .lines_mut()
            .ancestors
            .insert(v("parent"), Some(v("base")));
        fork.files
            .get_mut(&MergeFileIdentity(1))
            .unwrap()
            .lines_mut()
            .lines[0]
            .version = v("fork");
        test_bytes::set(
            &mut fork
                .files
                .get_mut(&MergeFileIdentity(1))
                .unwrap()
                .lines_mut()
                .lines[0],
            b"fork\n",
        );
        fork.files
            .get_mut(&MergeFileIdentity(1))
            .unwrap()
            .lines_mut()
            .ancestors
            .insert(v("fork"), Some(v("base")));
        let kept = sync(
            &parent,
            &fork,
            &[v("fork")].into_iter().collect(),
            &BTreeSet::new(),
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(
            test_bytes::of_map(kept.files[&MergeFileIdentity(1)].lines().unwrap()),
            b"fork\n"
        );
        let decided = sync(
            &parent,
            &kept,
            &BTreeSet::new(),
            &BTreeSet::new(),
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(
            test_bytes::of_map(decided.files[&MergeFileIdentity(1)].lines().unwrap()),
            b"parent\n"
        );
    }

    #[test]
    fn unfinished_parent_tail_does_not_acquire_a_phantom_newline() {
        let parent = file(1, "a", "parent", b"partial");
        let mut fork = parent.clone();
        fork.files
            .get_mut(&MergeFileIdentity(1))
            .unwrap()
            .lines_mut()
            .lines
            .push(test_bytes::line(v("insert"), v("insert"), b"own\n"));
        fork.files
            .get_mut(&MergeFileIdentity(1))
            .unwrap()
            .lines_mut()
            .ancestors
            .insert(v("insert"), None);
        let result = sync(
            &parent,
            &fork,
            &[v("insert")].into_iter().collect(),
            &BTreeSet::new(),
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(
            test_bytes::of_map(result.files[&MergeFileIdentity(1)].lines().unwrap()),
            b"own\n"
        );
        let result = sync(
            &parent,
            &result,
            &BTreeSet::new(),
            &BTreeSet::new(),
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(
            test_bytes::of_map(result.files[&MergeFileIdentity(1)].lines().unwrap()),
            b"partial"
        );
    }

    // R10.9: the parent's later line waits for the decision on the sandbox's
    // unfinished line, then the parent's version arrives whole.
    #[test]
    fn undecided_unfinished_line_hides_the_parents_later_line_until_decided() {
        let key = MergeFileIdentity(1);
        let mut parent = file(1, "a", "base", b"old\n");
        let mut fork = parent.clone();
        let lines = parent.files.get_mut(&key).unwrap().lines_mut();
        lines
            .lines
            .push(test_bytes::line(v("later"), v("later"), b"later\n"));
        lines.ancestors.insert(v("later"), None);
        let lines = fork.files.get_mut(&key).unwrap().lines_mut();
        lines.lines[0].version = v("own");
        test_bytes::set(&mut lines.lines[0], b"own");
        lines.ancestors.insert(v("own"), Some(v("base")));
        // Without the hide the sync would read `ownlater\n`.
        let kept = sync(
            &parent,
            &fork,
            &[v("own")].into_iter().collect(),
            &BTreeSet::new(),
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(
            test_bytes::of_map(kept.files[&key].lines().unwrap()),
            b"own"
        );
        let decided = sync(
            &parent,
            &kept,
            &BTreeSet::new(),
            &BTreeSet::new(),
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(
            test_bytes::of_map(decided.files[&key].lines().unwrap()),
            b"old\nlater\n"
        );
    }

    #[test]
    fn names_fall_back_through_a_chain_then_take_parent_decision() {
        let mut fork = file(1, "a", "one", b"one\n");
        for snapshot in [
            file(2, "b", "two", b"two\n"),
            file(3, "c", "three", b"three\n"),
        ] {
            fork.names.extend(snapshot.names);
            fork.files.extend(snapshot.files);
        }
        let mut parent = fork.clone();
        fork.names.get_mut(&MergeFileIdentity(1)).unwrap().advance(
            EventNumber::new(11),
            Some("target".into()),
            None,
        );
        parent
            .names
            .get_mut(&MergeFileIdentity(2))
            .unwrap()
            .advance(EventNumber::new(12), Some("target".into()), None);
        parent
            .names
            .get_mut(&MergeFileIdentity(3))
            .unwrap()
            .advance(EventNumber::new(13), Some("b".into()), None);
        let pending = [(MergeFileIdentity(1), EventNumber::new(11))]
            .into_iter()
            .collect();
        let result = sync(&parent, &fork, &BTreeSet::new(), &pending, &BTreeMap::new()).unwrap();
        assert_eq!(
            path(&result.names[&MergeFileIdentity(1)]).unwrap(),
            Some("target")
        );
        assert_eq!(
            path(&result.names[&MergeFileIdentity(2)]).unwrap(),
            Some("b")
        );
        assert_eq!(
            path(&result.names[&MergeFileIdentity(3)]).unwrap(),
            Some("c")
        );
        let result = sync(
            &parent,
            &result,
            &BTreeSet::new(),
            &BTreeSet::new(),
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(
            path(&result.names[&MergeFileIdentity(1)]).unwrap(),
            Some("a")
        );
        assert_eq!(
            path(&result.names[&MergeFileIdentity(2)]).unwrap(),
            Some("target")
        );
        assert_eq!(
            path(&result.names[&MergeFileIdentity(3)]).unwrap(),
            Some("b")
        );
    }
}
