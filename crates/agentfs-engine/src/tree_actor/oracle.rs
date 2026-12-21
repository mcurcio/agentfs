//! Test builds only (the `oracle` feature): every streamed decision checked
//! against the judge's whole reading, in a process that armed it
//! (docs/library/engine.md, "Test builds"). A fast-forward walked from two
//! commits is compared with `agentfs_referee::land`, `touches` and
//! `consulted` on whole snapshots and with the bytes `take_bytes`
//! assembles; a fork's start with the whole one; and the commit after either
//! with the tree id a whole listing of the tree gives.
//!
//! Cargo unifies a feature across a workspace build, so the feature only
//! compiles the checks in: [`arm`] turns them on. A test that measures
//! memory leaves them off and asserts `!armed()`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use git2::Oid;
use sha2::{Digest as _, Sha256};

use super::history::built::BuiltSnapshot;
use super::history::fast_forward::Streamed;
use super::history::take::TakeBytes;
use super::history::{self, format, take};
use super::journal::{DecidedFile, TakeHead};
use super::takes::take_diff;
use super::{Error, Result};
use agentfs_contracts::TreeId;
use agentfs_referee::MergeFileIdentity;

static ARMED: AtomicBool = AtomicBool::new(false);
static COMPARED: AtomicU64 = AtomicU64::new(0);

/// Arms the comparisons in this process.
pub fn arm() {
    ARMED.store(true, Ordering::SeqCst);
}

/// Whether the comparisons run in this process.
pub fn armed() -> bool {
    ARMED.load(Ordering::SeqCst)
}

/// The comparisons run since the process started: a test reads it before
/// and after, so it proves it compared.
pub fn compared() -> u64 {
    COMPARED.load(Ordering::SeqCst)
}

fn disagrees(what: impl Into<String>) -> Error {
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
    COMPARED.fetch_add(1, Ordering::SeqCst);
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
    COMPARED.fetch_add(1, Ordering::SeqCst);
    Ok(())
}
