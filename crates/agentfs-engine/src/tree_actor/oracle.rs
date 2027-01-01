//! Test builds only (the `oracle` feature): every streamed decision checked
//! against the judge's whole reading (docs/library/engine.md, "Test
//! builds"). A fast-forward walked from two commits is compared with
//! `agentfs_referee::land`, `touches` and `consulted` on whole snapshots and
//! with the bytes `take_bytes` assembles; a landing the walk refuses with
//! the judge's decision; a fork's start with the whole one; a patch's plan's
//! reads of its base with the base's whole layout; and the commit after a
//! head moved to a commit the builder did not write with the tree id a whole
//! listing of the tree gives.
//!
//! Armed from the start in every process the feature is compiled into:
//! Cargo unifies a feature across a workspace build, so every test that
//! links the engine checks its landings. A test that measures memory calls
//! [`disarm`] first and asserts `!armed()`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use git2::Oid;
use sha2::{Digest as _, Sha256};

use std::collections::BTreeSet;

use super::history::built::BuiltSnapshot;
use super::history::fast_forward::Streamed;
use super::history::feed::Edit;
use super::history::format::BlobRef;
use super::history::ports::BlobOf;
use super::history::take::TakeBytes;
use super::history::{self, format, take};
use super::journal::{DecidedFile, TakeHead};
use super::takes::take_diff;
use super::tree::Tree;
use super::{Error, Result};
use crate::tree_git::TreeGit;
use agentfs_contracts::TreeId;
use agentfs_referee::MergeFileIdentity;
use agentfs_referee::queue::Key;

static ARMED: AtomicBool = AtomicBool::new(true);

/// One kind of comparison, each counted on its own.
#[derive(Clone, Copy, Debug)]
pub(in crate::tree_actor) enum Check {
    FastForward,
    Refusal,
    Start,
    Listing,
    Layout,
    Plain,
}

static COUNTS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// The comparisons this process has made, by kind: a test reads them
/// before and after, so it shows which check ran.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Compared {
    /// Fast-forwards the walk decided, compared with the judge's landing.
    pub fast_forwards: u64,
    /// Landings on the tree's head the walk left to the judge, which the
    /// judge did not take whole either.
    pub refusals: u64,
    /// Forks' starts the walk decided, compared with the whole start.
    pub starts: u64,
    /// Commits after a moved head, compared with a whole listing.
    pub listings: u64,
    /// Patch plans whose reads of their base were compared with its whole
    /// layout.
    pub layouts: u64,
    /// Plain files read as the change from another version, compared with
    /// both whole layouts.
    pub plains: u64,
}

impl Compared {
    /// Every comparison, of any kind.
    pub fn total(&self) -> u64 {
        self.fast_forwards
            + self.refusals
            + self.starts
            + self.listings
            + self.layouts
            + self.plains
    }
}

/// Turns the comparisons off in this process: a test that measures memory
/// the comparisons' whole readings would add to.
pub fn disarm() {
    ARMED.store(false, Ordering::SeqCst);
}

/// Whether the comparisons run in this process.
pub fn armed() -> bool {
    ARMED.load(Ordering::SeqCst)
}

/// The comparisons made since the process started, by kind.
pub fn compared() -> Compared {
    let count = |check: Check| COUNTS[check as usize].load(Ordering::SeqCst);
    Compared {
        fast_forwards: count(Check::FastForward),
        refusals: count(Check::Refusal),
        starts: count(Check::Start),
        listings: count(Check::Listing),
        layouts: count(Check::Layout),
        plains: count(Check::Plain),
    }
}

/// One comparison of `check` made and agreed.
pub(in crate::tree_actor) fn counted(check: Check) {
    COUNTS[check as usize].fetch_add(1, Ordering::SeqCst);
}

/// A disagreement, said on stderr and returned.
pub(in crate::tree_actor) fn disagrees(what: impl Into<String>) -> Error {
    let what = what.into();
    eprintln!("tree OracleDisagrees: {what}");
    Error::OracleDisagrees(what)
}

/// The SHA-256 of a take's bytes and their lengths.
fn digest(bytes: &TakeBytes) -> Result<([u8; 32], Vec<u64>)> {
    let mut hash = Sha256::new();
    for chunk in bytes.chunks() {
        hash.update(chunk?);
    }
    Ok((hash.finalize().into(), bytes.lens()))
}

type Lists = (
    Vec<(MergeFileIdentity, Option<DecidedFile>)>,
    Vec<(MergeFileIdentity, Option<agentfs_referee::NameHistory>)>,
    Vec<(String, Option<agentfs_contracts::meta::Meta>)>,
);

/// Compares one list of a record with the judge's.
fn same<T: PartialEq + std::fmt::Debug>(what: &str, streamed: &[T], judged: &[T]) -> Result<()> {
    if streamed == judged {
        return Ok(());
    }
    Err(disagrees(format!(
        "{what}: streamed {} entries, judged {}; first differing: {:?} against {:?}",
        streamed.len(),
        judged.len(),
        streamed.iter().zip(judged).find(|(a, b)| a != b),
        (streamed.len() != judged.len()).then_some(()),
    )))
}

/// A fast-forward of `incoming` into `tree` decided by walking, checked
/// against the judge on the snapshot it was decided on.
///
/// # Errors
///
/// [`Error::OracleDisagrees`]; a failed read.
pub(in crate::tree_actor) fn fast_forward(
    snapshot: &BuiltSnapshot,
    tree: TreeId,
    incoming: Oid,
    streamed: &Streamed,
) -> Result<()> {
    if !armed() {
        return Ok(());
    }
    let repo = snapshot.repo();
    let current = snapshot.head(tree).ok_or(Error::NotFound)?;
    let base_commit = *repo
        .read_commit(incoming)?
        .parents
        .first()
        .ok_or(Error::Format)?;
    let mine = history::tree_snapshot(repo, snapshot.tree_at(tree)?)?;
    let base = format::read_commit_snapshot(repo, base_commit)?;
    let theirs = format::read_commit_snapshot(repo, incoming)?;
    let prior = take::prior_decisions(repo, current)?;
    let judged = agentfs_referee::land(&mine, &base, &theirs, &prior)?;
    if !judged.collisions.is_empty() {
        return Err(disagrees("the judge found collisions in a fast-forward"));
    }
    let (files, names, dirs): Lists = take_diff(&mine, &judged.snapshot);
    same("files", &streamed.files, &files)?;
    same("names", &streamed.names, &names)?;
    same("dirs", &streamed.dirs, &dirs)?;
    let plan = agentfs_referee::touches(&base, &theirs);
    if streamed.plan != plan {
        return Err(disagrees(format!(
            "plan keys: streamed {:?}, judged {plan:?}",
            streamed.plan
        )));
    }
    if agentfs_referee::touches(&mine, &judged.snapshot) != plan {
        return Err(disagrees("the take's writes differ from its plan"));
    }
    let consulted = agentfs_referee::consulted(&base, &theirs)?;
    if streamed.consulted != consulted {
        return Err(disagrees(format!(
            "read keys: streamed {:?}, judged {consulted:?}",
            streamed.consulted
        )));
    }
    let whole = take::take_bytes(snapshot, tree, &files, &[incoming])?;
    if streamed.bytes.kept() != whole.kept() {
        return Err(disagrees("the members' records differ"));
    }
    if digest(&streamed.bytes)? != digest(&whole)? {
        return Err(disagrees("the files' bytes differ"));
    }
    counted(Check::FastForward);
    Ok(())
}

/// A fork's start decided by walking, checked against the start read from
/// whole snapshots: the upstream's built tree against `at`'s (the
/// upstream's own without one), every file at a path that never crosses
/// left out.
///
/// # Errors
///
/// [`Error::OracleDisagrees`]; a failed read.
pub(in crate::tree_actor) fn fork_start(
    snapshot: &BuiltSnapshot,
    upstream: TreeId,
    at: Option<Oid>,
    streamed: &Streamed,
    locks: &[String],
) -> Result<()> {
    if !armed() {
        return Ok(());
    }
    let repo = snapshot.repo();
    let mine = format::read_tree(repo, snapshot.tree_at(upstream)?)?;
    let target = match at {
        Some(at) => format::read_commit_snapshot(repo, at)?,
        None => mine.clone(),
    };
    let (decided, whole_locks) = take::without_never(&target)?;
    if locks != whole_locks.as_slice() {
        return Err(disagrees(format!(
            "a fork's start leaves out {locks:?}, the whole start {whole_locks:?}"
        )));
    }
    let (files, names, dirs): Lists = take_diff(&mine, &decided);
    same("a start's files", &streamed.files, &files)?;
    same("a start's names", &streamed.names, &names)?;
    same("a start's dirs", &streamed.dirs, &dirs)?;
    let sources: Vec<Oid> = at.into_iter().collect();
    let whole = take::take_bytes(snapshot, upstream, &files, &sources)?;
    if streamed.bytes.kept() != whole.kept() {
        return Err(disagrees("a start's members' records differ"));
    }
    if digest(&streamed.bytes)? != digest(&whole)? {
        return Err(disagrees("a start's files' bytes differ"));
    }
    counted(Check::Start);
    Ok(())
}

/// A landing the walk did not take as a fast-forward: the judge must not
/// have taken it whole either.
///
/// # Errors
///
/// [`Error::OracleDisagrees`].
pub(in crate::tree_actor) fn refused(head: &TakeHead) -> Result<()> {
    if !armed() {
        return Ok(());
    }
    if matches!(head, TakeHead::FastForward { .. }) {
        return Err(disagrees(
            "the walk refused a change the judge took whole as a fast-forward",
        ));
    }
    counted(Check::Refusal);
    Ok(())
}

/// One commit's entries by path, folders listed through: what a tree id
/// stands for.
type Listing = std::collections::BTreeMap<String, (Oid, u32)>;

/// The folder mode in a git tree.
const FOLDER: u32 = 0o040_000;

fn listed(repo: &TreeGit, tree: Oid, prefix: &str, out: &mut Listing) -> Result<()> {
    for entry in repo.list_tree(tree)? {
        let name = String::from_utf8(entry.name).map_err(|_| Error::Format)?;
        let path = format!("{prefix}{name}");
        if entry.mode == FOLDER {
            listed(repo, entry.oid, &format!("{path}/"), out)?;
        } else {
            out.insert(path, (entry.oid, entry.mode));
        }
    }
    Ok(())
}

/// `edits` applied to `listing` as `git fast-import` applies them, an
/// entry carried from `parent`.
fn edited(listing: &mut Listing, edits: Vec<Edit>, parent: &Listing) -> Result<()> {
    let under = |path: &str, of: &str| path == of || path.starts_with(&format!("{of}/"));
    for edit in edits {
        match edit {
            Edit::DeleteAll => listing.clear(),
            Edit::Stored { path, oid, mode } => {
                listing.retain(|p, _| !under(p, &path));
                listing.insert(path, (oid, mode));
            }
            Edit::Inline { path, bytes } => {
                let oid = Oid::hash_object(git2::ObjectType::Blob, &bytes)?;
                listing.retain(|p, _| !under(p, &path));
                listing.insert(path, (oid, 0o100_644));
            }
            Edit::Delete { path } => listing.retain(|p, _| !under(p, &path)),
            Edit::Carry { path } => {
                listing.retain(|p, _| !under(p, &path));
                listing.extend(
                    parent
                        .iter()
                        .filter(|(p, _)| under(p, &path))
                        .map(|(p, e)| (p.clone(), *e)),
                );
            }
            Edit::Blob { .. } => return Err(Error::Format),
        }
    }
    Ok(())
}

/// The commit after a head moved to a commit the builder did not write (a
/// fast-forward's tip, a fork's start) is the edits of `changed` over
/// `parent`: its tree must be the tree a whole listing of `after` gives.
/// Not compared over a parent of the same batch, which has no tree yet.
///
/// # Errors
///
/// [`Error::OracleDisagrees`] naming the first path the two differ at; a
/// failed read.
pub(in crate::tree_actor) fn whole_listing(
    repo: &TreeGit,
    after: &Tree,
    parent: Option<Oid>,
    changed: &BTreeSet<Key>,
) -> Result<()> {
    let Some(parent) = parent.filter(|_| armed()) else {
        return Ok(());
    };
    let mut base = Listing::new();
    listed(repo, repo.read_commit(parent)?.tree, "", &mut base)?;
    let mut blob = |of: BlobOf<'_>| -> Result<BlobRef> {
        let bytes = match of {
            BlobOf::File(file) => {
                if let Some(oid) = file.bytes.known_blob() {
                    return Ok(BlobRef::Stored(oid));
                }
                let mut bytes = Vec::new();
                std::io::Read::read_to_end(&mut file.bytes.reader(), &mut bytes)?;
                bytes
            }
            BlobOf::Bytes(bytes) => bytes.to_vec(),
        };
        Ok(BlobRef::Stored(Oid::hash_object(
            git2::ObjectType::Blob,
            &bytes,
        )?))
    };
    let mut whole = Listing::new();
    edited(&mut whole, format::edits(after, None, &mut blob)?, &base)?;
    let mut commit = base.clone();
    edited(
        &mut commit,
        format::edits(after, Some(changed), &mut blob)?,
        &base,
    )?;
    if whole != commit {
        let differ = whole
            .iter()
            .find(|(path, entry)| commit.get(*path) != Some(entry))
            .map(|(path, _)| path.clone())
            .or_else(|| {
                commit
                    .keys()
                    .find(|path| !whole.contains_key(*path))
                    .cloned()
            })
            .unwrap_or_default();
        return Err(disagrees(format!(
            "the commit after a head the builder did not write lists otherwise than the whole tree at {differ}"
        )));
    }
    counted(Check::Listing);
    Ok(())
}
