//! A landing on the tree's head decided by walking two commits
//! ([`super::walk`]): the change's identities and directories read where
//! their folders differ, each one judged by the referee's per-identity
//! rules (`touches_file`, `consulted_file`, `crossing::crosses_as_is`), its
//! files' bytes named on the tip commit and read from their stores one file
//! at a time. No whole snapshot, no line map beyond the record's and no
//! diff: what it holds grows with the change, never the tree (docs/trees.md,
//! "Takes").

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use git2::Oid;

use super::format::{self, Top};
use super::ports::{Blobs, KnownFile};
use super::take::{StoredFile, TakeBytes};
use super::walk::{Differs, walk};
use crate::tree_actor::journal::DecidedFile;
use crate::tree_actor::{Error, Result};
use crate::tree_git::TreeGit;
use agentfs_contracts::meta::Meta;
use agentfs_forms::keep::{Kept, Stores};
use agentfs_referee::queue::Key;
use agentfs_referee::{MergeFileIdentity, Met, NameHistory};

/// One change from `base` to `tip` as a take's record and keys need it.
pub(in crate::tree_actor) struct Streamed {
    /// Each file it leaves that differs (identity order), then each it ends.
    pub files: Vec<(MergeFileIdentity, Option<DecidedFile>)>,
    /// Each name history it changes, then each it drops.
    pub names: Vec<(MergeFileIdentity, Option<NameHistory>)>,
    /// Each directory it adds or changes (path order), then each it removes.
    pub dirs: Vec<(String, Option<Meta>)>,
    /// The keys the change touches: `agentfs_referee::touches(base, tip)`.
    pub plan: BTreeSet<Key>,
    /// Rule 14's keys: `agentfs_referee::consulted(base, tip)`.
    pub consulted: BTreeSet<Key>,
    /// The bytes of the files it leaves, read from their stores on `tip`.
    pub bytes: TakeBytes,
}

/// One identity's file on one side: its file as the rules read it, its
/// store's record where it keeps one, and its leaf's blob.
struct SideFile {
    file: agentfs_referee::File,
    kept: Option<Kept>,
    leaf: Oid,
}

/// One identity on one side.
#[derive(Default)]
struct Side {
    /// Its file, with the path its leaf was at.
    file: Option<(String, SideFile)>,
    name: Option<NameHistory>,
}

impl Side {
    fn met(&self) -> Met<'_> {
        Met {
            file: self.file.as_ref().map(|(_, f)| &f.file),
            name: self.name.as_ref(),
        }
    }
}

/// One identity the walk found changed.
#[derive(Default)]
struct Pair {
    base: Side,
    tip: Side,
    /// Whether its name history differed (else both sides hold the same).
    names_differ: bool,
}

/// The change between two commits as the walk read it.
struct Change {
    trees: (Oid, Oid),
    ids: BTreeMap<MergeFileIdentity, Pair>,
    dirs: BTreeMap<String, (Option<Meta>, Option<Meta>)>,
    /// The tip's `files/` blob of each changed file, by tree name.
    blobs: BTreeMap<String, Oid>,
}

/// Reads the change from commit `base` to commit `tip`: every identity
/// whose leaf or name history differs, with both sides' files and names
/// (those the walk did not read looked up by their paths), and every
/// directory whose record differs. With `bytes`, each changed `files/`
/// blob of the tip too.
fn read_change(repo: &TreeGit, base: Oid, tip: Oid, bytes: bool) -> Result<Change> {
    read_change_with(repo, base, tip, bytes, &[])
}

/// [`read_change`], with the identities `also` read on both sides whether
/// or not the walk found them changed.
fn read_change_with(
    repo: &TreeGit,
    base: Oid,
    tip: Oid,
    bytes: bool,
    also: &[MergeFileIdentity],
) -> Result<Change> {
    let trees = (repo.read_commit(base)?.tree, repo.read_commit(tip)?.tree);
    let mut change = Change {
        trees,
        ids: BTreeMap::new(),
        dirs: BTreeMap::new(),
        blobs: BTreeMap::new(),
    };
    let tops: &[Top] = if bytes {
        &[
            Top::Files,
            Top::KeyedFiles,
            Top::Lines,
            Top::KeyedLines,
            Top::Names,
            Top::Dirs,
        ]
    } else {
        &[Top::Lines, Top::KeyedLines, Top::Names, Top::Dirs]
    };
    // Keyed files' blobs by key, until their leaves give their paths.
    let mut keyed_blobs = BTreeMap::new();
    walk(repo, base, tip, tops, &mut |d: Differs| {
        let sides = [(d.base, false), (d.tip, true)];
        match d.top {
            Top::Files => {
                if let Some((oid, _)) = d.tip {
                    change.blobs.insert(d.name, oid);
                }
            }
            Top::KeyedFiles => {
                if let Some((oid, _)) = d.tip {
                    keyed_blobs.insert(d.name, oid);
                }
            }
            Top::Lines | Top::KeyedLines => {
                for (side, tip) in sides {
                    let Some((blob, _)) = side else { continue };
                    let (path, leaf) =
                        format::read_leaf(repo, d.top == Top::KeyedLines, &d.name, blob)?;
                    let pair = change.ids.entry(leaf.identity).or_default();
                    let slot = if tip { &mut pair.tip } else { &mut pair.base };
                    if slot.file.is_some() {
                        return Err(Error::Format);
                    }
                    let kept = leaf.value.needs_record().then(|| leaf.value.kept().clone());
                    slot.file = Some((
                        path,
                        SideFile {
                            file: agentfs_referee::File {
                                object: leaf.identity.0,
                                value: leaf.value.landing().clone(),
                                meta: leaf.meta,
                            },
                            kept,
                            leaf: blob,
                        },
                    ));
                }
            }
            Top::Names => {
                let id = MergeFileIdentity(d.name.parse().map_err(|_| Error::Format)?);
                let pair = change.ids.entry(id).or_default();
                pair.names_differ = true;
                for (side, tip) in sides {
                    let Some((blob, _)) = side else { continue };
                    let history = format::read_names(repo, blob)?;
                    let slot = if tip { &mut pair.tip } else { &mut pair.base };
                    slot.name = Some(history);
                }
            }
            Top::Dirs => {
                let mut path_of = None;
                let mut metas = (None, None);
                for (side, tip) in sides {
                    let Some((blob, _)) = side else { continue };
                    let (path, meta) = format::read_dir_at(repo, &d.name, blob)?;
                    if path_of.as_ref().is_some_and(|p| *p != path) {
                        return Err(Error::Format);
                    }
                    path_of = Some(path);
                    if tip {
                        metas.1 = Some(meta);
                    } else {
                        metas.0 = Some(meta);
                    }
                }
                if let Some(path) = path_of {
                    change.dirs.insert(path, metas);
                }
            }
        }
        Ok(())
    })?;
    for id in also {
        change.ids.entry(*id).or_default();
    }
    for (id, pair) in &mut change.ids {
        if !pair.names_differ {
            let held = format::lookup_leaf(repo, trees.1, &format::names_path(*id))?
                .map(|blob| format::read_names(repo, blob))
                .transpose()?
                .ok_or(Error::Format)?;
            pair.base.name = Some(held.clone());
            pair.tip.name = Some(held);
        }
        for (side, tree) in [(&mut pair.base, trees.0), (&mut pair.tip, trees.1)] {
            let live = side
                .name
                .as_ref()
                .map(NameHistory::path)
                .transpose()?
                .flatten()
                .map(str::to_owned);
            match (&side.file, live) {
                (Some((at, _)), Some(path)) if *at == path => {}
                (None, Some(path)) => {
                    let (leaf, blob) = format::leaf_at(repo, tree, &path)?.ok_or(Error::Format)?;
                    if leaf.identity != *id {
                        return Err(Error::Format);
                    }
                    let kept = leaf.value.needs_record().then(|| leaf.value.kept().clone());
                    side.file = Some((
                        path,
                        SideFile {
                            file: agentfs_referee::File {
                                object: id.0,
                                value: leaf.value.landing().clone(),
                                meta: leaf.meta,
                            },
                            kept,
                            leaf: blob,
                        },
                    ));
                }
                (None, None) => {}
                // A leaf at a path its name does not name, or a live file
                // with no name: no builder wrote it.
                _ => return Err(Error::Format),
            }
        }
    }
    if !keyed_blobs.is_empty() {
        // Each keyed file's leaf, changed with it, gave its path: one pass
        // over the tip's keyed files, each blob found by its key.
        for (path, _) in change
            .ids
            .values()
            .filter_map(|pair| pair.tip.file.as_ref())
        {
            if format::keyed(path)
                && let Some(oid) = keyed_blobs.remove(&format::key_of(path))
            {
                change.blobs.insert(path.clone(), oid);
            }
        }
    }
    Ok(change)
}

/// Whether a directory is a bare repository on either side of a change: a
/// live `HEAD` and the directories `objects` and `refs` recorded (D1: a
/// live file's directory is recorded), each looked up once.
struct Repositories<'a> {
    repo: &'a TreeGit,
    trees: (Oid, Oid),
    known: RefCell<BTreeMap<String, bool>>,
    failed: RefCell<Option<Error>>,
}

impl Repositories<'_> {
    fn is_git_dir(&self, dir: &str) -> bool {
        if let Some(known) = self.known.borrow().get(dir) {
            return *known;
        }
        let joined = |name: &str| {
            if dir.is_empty() {
                name.to_owned()
            } else {
                format!("{dir}/{name}")
            }
        };
        // Each a leaf, never a folder, as `Bare::of` reads a live file and
        // a recorded directory.
        let side = |tree: Oid| -> Result<bool> {
            let held = |path: String| -> Result<bool> {
                Ok(format::lookup_leaf(self.repo, tree, &path)?.is_some())
            };
            Ok(held(format::lines_path(&joined("HEAD")))?
                && held(format::dir_path(&joined("objects")))?
                && held(format::dir_path(&joined("refs")))?)
        };
        let answer = match side(self.trees.0).and_then(|b| Ok(b || side(self.trees.1)?)) {
            Ok(answer) => answer,
            Err(e) => {
                self.failed.borrow_mut().get_or_insert(e);
                false
            }
        };
        self.known.borrow_mut().insert(dir.to_owned(), answer);
        answer
    }

    fn checked(&self) -> Result<()> {
        match self.failed.borrow_mut().take() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

/// The keys a landing of `tip` over its first parent `base` touches (a
/// queue entry's plan, P1), by the same walk: `agentfs_referee::touches`.
///
/// # Errors
///
/// A failed read; [`Error::Format`] for a commit no builder wrote.
pub(in crate::tree_actor) fn plan_keys(
    repo: &TreeGit,
    base: Oid,
    tip: Oid,
) -> Result<BTreeSet<Key>> {
    let change = read_change(repo, base, tip, false)?;
    let mut keys = BTreeSet::new();
    for (id, pair) in &change.ids {
        agentfs_referee::touches_file(*id, pair.base.met(), pair.tip.met(), &mut keys);
    }
    for (path, (before, after)) in &change.dirs {
        agentfs_referee::touches_dir(path, before.as_ref(), after.as_ref(), &mut keys);
    }
    Ok(keys)
}

/// The paths of the files that differ from commit `base` to commit `tip`,
/// either side's, sorted: what a live patch held `not_fast_forward` names.
///
/// # Errors
///
/// A failed read; [`Error::Format`] for a commit no builder wrote.
pub(in crate::tree_actor) fn changed_paths(
    repo: &TreeGit,
    base: Oid,
    tip: Oid,
) -> Result<Vec<String>> {
    let change = read_change(repo, base, tip, false)?;
    let mut paths = BTreeSet::new();
    for pair in change.ids.values() {
        for side in [&pair.base, &pair.tip] {
            if let Some((path, _)) = &side.file {
                paths.insert(path.clone());
            }
        }
    }
    Ok(paths.into_iter().collect())
}

/// A fast-forward of `tip` over `base` (the tree's head), decided by the
/// walk; `None` when the crossing rules would take part of it out (a lock,
/// a kept delete: the judge decides it then).
///
/// # Errors
///
/// A failed read; [`Error::Format`] for a commit no builder wrote.
pub(in crate::tree_actor) fn fast_forward(
    repo: &TreeGit,
    base: Oid,
    tip: Oid,
) -> Result<Option<Streamed>> {
    let change = read_change(repo, base, tip, true)?;
    let repositories = Repositories {
        repo,
        trees: change.trees,
        known: RefCell::new(BTreeMap::new()),
        failed: RefCell::new(None),
    };
    for pair in change.ids.values() {
        let (was, now) = (pair.base.met().live()?, pair.tip.met().live()?);
        let mut taken = Ok(false);
        let crosses = agentfs_referee::crossing::crosses_as_is(
            was,
            now,
            |dir| repositories.is_git_dir(dir),
            |path| {
                taken = format::lookup_leaf(repo, change.trees.1, &format::lines_path(path))
                    .map(|leaf| leaf.is_some());
                *taken.as_ref().unwrap_or(&false)
            },
        );
        repositories.checked()?;
        taken?;
        if !crosses {
            return Ok(None);
        }
    }
    Ok(Some(streamed(repo, change)?))
}

/// A new fork's start, decided by the same walk: the take that moves a
/// copy of its upstream, whose head is `head`, to commit `at` (to `head`
/// itself without one) with every file at a path that never crosses left
/// out, and those files' paths, in path order. `held` names the upstream's
/// files whose paths may never cross (each identity and path): those the
/// walk does not find changed are judged at `at` too. `None` when the fork
/// is a plain copy (no `at`, and no such file).
///
/// # Errors
///
/// A failed read; [`Error::Format`] for a commit no builder wrote.
pub(in crate::tree_actor) fn fork_start(
    repo: &TreeGit,
    head: Oid,
    at: Option<Oid>,
    held: &[MergeFileIdentity],
) -> Result<Option<(Streamed, Vec<String>)>> {
    let tip = at.unwrap_or(head);
    let mut change = read_change_with(repo, head, tip, true, held)?;
    // Whether a path never crosses is read at the commit the fork starts
    // at, as a fork's start reads that commit's snapshot.
    let repositories = Repositories {
        repo,
        trees: (change.trees.1, change.trees.1),
        known: RefCell::new(BTreeMap::new()),
        failed: RefCell::new(None),
    };
    let mut locks = Vec::new();
    for pair in change.ids.values_mut() {
        let Some(path) = pair.tip.met().live()? else {
            continue;
        };
        let never = agentfs_referee::crossing::crossing(path, |dir| repositories.is_git_dir(dir))
            == agentfs_referee::crossing::Crossing::Never;
        repositories.checked()?;
        if never {
            locks.push(path.to_owned());
            pair.tip = Side::default();
        }
    }
    locks.sort();
    if at.is_none() && locks.is_empty() {
        return Ok(None);
    }
    Ok(Some((streamed(repo, change)?, locks)))
}

/// The change's lists, keys and bytes.
fn streamed(repo: &TreeGit, change: Change) -> Result<Streamed> {
    let Change {
        trees,
        ids,
        dirs,
        mut blobs,
    } = change;
    let mut plan = BTreeSet::new();
    let mut consulted = BTreeSet::new();
    let mut files = Vec::new();
    let mut ended = Vec::new();
    let mut names = Vec::new();
    let mut dropped = Vec::new();
    let mut stored = Vec::new();
    let mut kept = Vec::new();
    let stores = Stores::new();
    for (id, pair) in ids {
        agentfs_referee::touches_file(id, pair.base.met(), pair.tip.met(), &mut plan);
        agentfs_referee::consulted_file(pair.base.met(), pair.tip.met(), &mut consulted)?;
        let Pair { base, tip, .. } = pair;
        if tip.name != base.name {
            match tip.name {
                Some(name) => names.push((id, Some(name))),
                None => dropped.push((id, None)),
            }
        }
        match (base.file, tip.file) {
            (Some((_, was)), Some((_, now)))
                if was.file.value == now.file.value && was.file.meta == now.file.meta => {}
            (_, Some((path, now))) => {
                let blob = blobs.remove(&path);
                let images = Blobs::default();
                let value = match &now.kept {
                    Some(record) => {
                        agentfs_forms::keep::FileValue::taken_kept(now.file.value, record.clone())?
                    }
                    None => agentfs_forms::keep::FileValue::taken(now.file.value)?,
                };
                let len = {
                    let at = KnownFile::new(repo, trees.1, &images, &path, blob);
                    stores.store(value.keep()).bytes(&value, &path, &at)?.len()
                };
                if let Some(record) = now.kept {
                    kept.push((id, record));
                }
                stored.push(StoredFile {
                    path: path.into_boxed_str(),
                    len,
                    leaf: now.leaf,
                    blob,
                });
                let value = value.landing().clone();
                files.push((
                    id,
                    Some(DecidedFile {
                        value,
                        meta: now.file.meta,
                    }),
                ));
            }
            (Some(_), None) => ended.push((id, None)),
            (None, None) => {}
        }
    }
    files.extend(ended);
    names.extend(dropped);
    let mut added = Vec::new();
    let mut removed = Vec::new();
    for (path, (before, after)) in dirs {
        agentfs_referee::touches_dir(&path, before.as_ref(), after.as_ref(), &mut plan);
        agentfs_referee::consulted_dir(&path, before.is_some(), after.is_some(), &mut consulted);
        match after {
            Some(meta) if before != Some(meta) => added.push((path, Some(meta))),
            Some(_) => {}
            None => removed.push((path, None)),
        }
    }
    added.extend(removed);
    Ok(Streamed {
        files,
        names,
        dirs: added,
        plan,
        consulted,
        bytes: TakeBytes::stored(repo.clone(), trees.1, stored, kept),
    })
}
