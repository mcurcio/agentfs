//! A remote-backed volume's cache laid out from its home's line
//! (docs/remotes.md): the state area a create would write, from the
//! line's root instead of an empty root. The history repository holds every
//! object of the line's full history, as its fetch brought them; each
//! carried ref's tip is its built pointer; the journal's checkpoint is built
//! at the record before the floors' next, with every file and directory of
//! the root's tree on a new number and with times now, and each file's form
//! read from how history keeps it. A database group's members are laid out
//! in the untracked area at the open, from history, as a take's members a
//! stop left unplaced are (`TreeActor::relay_placings`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;

use agentfs_contracts::TreeId;
use agentfs_contracts::audit::Audited;
use agentfs_contracts::forms::Form;
use agentfs_contracts::ports::Found;
use agentfs_contracts::replication::{LineSnapshot, Prefix, RemoteRef};
use agentfs_contracts::trees::{ForkFacts, ForkPhase};
use agentfs_contracts::volume::VolumeIdentity;
use agentfs_referee::EventNumber;
use git2::Oid;

use super::RecordNo;
use super::history::{self, format, refs, verify};
use super::journal::compaction::Checkpoint;
use super::journal::{self, Journal};
use super::meta::Times;
use super::tree::{TAKEN_INDEX, Taken, taken_number};
use super::{
    CLEAN_STOP, Error, IDENTITY, INITIALIZING, JOURNAL, Result, TreeActor, clear_cut_create,
    inspect, lock_area, now_ns, read_rules, write_durably,
};
use crate::operator_settings::{RuleFiles, install_rules};
use crate::tree_git::RefUpdate;
use agentfs_os::fsutil::sync_dir;

/// The local name of a ref the home carries under `prefix`: `root` is the
/// root's branch, `rows/<chain>` the chain's row, `collisions/<tree>/<loser>`
/// the collision ref, `verify` and `verify-evidence` the notes refs.
fn local_name(prefix: &Prefix, remote: &RemoteRef) -> Option<String> {
    let name = remote.as_str();
    if let Some(rest) = name.strip_prefix(&prefix.refs()) {
        if rest == "root" {
            return Some(refs::branch(TreeId::Root));
        }
        if let Some(row) = rest.strip_prefix("rows/") {
            return Some(format!("{}{row}", refs::ROWS));
        }
        return rest
            .strip_prefix("collisions/")
            .map(|collision| format!("refs/collisions/{collision}"));
    }
    match name.strip_prefix(&prefix.notes())? {
        "verify" => Some(verify::VERIFY_REF.to_owned()),
        "verify-evidence" => Some(verify::EVIDENCE_REF.to_owned()),
        _ => None,
    }
}

/// Copies every object file and pack under `from/objects` into
/// `to/objects`, each file and every directory written into fsynced: the
/// line's full history, as its fetch brought it. `info` (the fetch
/// repository's alternates) is never copied.
fn copy_objects(from: &Path, to: &Path) -> std::io::Result<()> {
    fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
        fs::create_dir_all(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            let target = to.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                if entry.file_name() != "info" {
                    copy_dir(&entry.path(), &target)?;
                }
            } else if entry.file_type()?.is_file() {
                fs::copy(entry.path(), &target)?;
                File::open(&target)?.sync_all()?;
            }
        }
        sync_dir(to)
    }
    copy_dir(&from.join("objects"), &to.join("objects"))?;
    sync_dir(to)
}

/// The numbers the lay-out hands out at the built point: each a take's
/// number of the kind, at `built` and the steps before it, so none meets a
/// number a later record mints (every one is past `built`).
struct Numbers {
    built: u64,
    next: BTreeMap<u8, u64>,
}

impl Numbers {
    fn mint(&mut self, kind: Taken) -> Result<u64> {
        let key = match kind {
            Taken::Dir => 0,
            Taken::File => 1,
            Taken::Member => 2,
        };
        let n = self.next.entry(key).or_insert(0);
        let (back, index) = (*n / TAKEN_INDEX, *n % TAKEN_INDEX);
        *n += 1;
        let step = self.built.checked_sub(back).ok_or(Error::TooLarge)?;
        taken_number(kind, EventNumber::new(step), index)
    }
}

impl TreeActor {
    /// Writes a volume's state area at `root`, laid out at the home's `line`
    /// from the objects of the bare repository `objects`, with the rule files `rules`
    /// installed: the marker, `volume`, the repository, the journal, then
    /// `format`, each fsynced, as a create writes them. Serves nothing: the
    /// caller opens it. Answers the forks whose rows were left on the home.
    ///
    /// # Errors
    ///
    /// [`Error::Exists`] for any other directory, [`Error::LeaseHeld`];
    /// [`Error::HomeUnfit`] for a line that lacks the root (a fork row that is
    /// not dropped is left out, `tree ForkLeftOnHome`: forks do not move); [`Error::TooLarge`] past the numbers'
    /// fields; any failed read or write.
    pub(crate) fn lay_out(
        root: &Path,
        identity: &VolumeIdentity,
        line: &LineSnapshot,
        objects: &Path,
        rules: RuleFiles<'_>,
    ) -> Result<Vec<TreeId>> {
        agentfs_git::init();
        if !root.exists() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(root)?;
        }
        let root = root.canonicalize()?;
        let lock = lock_area(&root)?;
        if inspect(&root)? != Found::Nothing {
            return Err(Error::Exists);
        }
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        let marker = root.join(INITIALIZING);
        if marker.exists() {
            clear_cut_create(&root)?;
        }
        fs::write(&marker, b"")?;
        File::open(&marker)?.sync_all()?;
        sync_dir(&root)?;
        let mut text = serde_json::to_string(identity)?;
        text.push('\n');
        write_durably(&root, IDENTITY, text.as_bytes())?;
        let git_dir = root.join("history.git");
        let repo = history::init_store(&git_dir, Arc::clone(&lock))?;
        repo.write_config(&refs::head(), &BTreeMap::new())?;
        copy_objects(objects, &git_dir)?;
        install_rules(&root, rules)?;
        let rule_set = read_rules(&root)?;

        let prefix = Prefix::of(&identity.name);
        let mut pointers = BTreeMap::new();
        let mut notes = Vec::new();
        for (remote, tip) in &line.carried {
            let Some(name) = local_name(&prefix, remote) else {
                continue;
            };
            let oid = Oid::from_bytes(tip.as_bytes())?;
            if name.starts_with("refs/notes/") {
                notes.push(RefUpdate {
                    refname: name,
                    new: Some(oid),
                    expected_old: None,
                });
            } else {
                pointers.insert(name, oid);
            }
        }
        // A fork does not move with its volume: a row of one not dropped is
        // what a holder moved off without its stop left (its unlanded
        // changes were never on the home). The cache is laid out without
        // it and without its clients row; the home keeps both, and the
        // fork's number stays taken (the floors).
        let mut left = Vec::new();
        for (name, tip) in &pointers {
            if let Some(super::rows::Chain::Trees(fork)) = refs::chain_of_row(name) {
                let row: Audited<ForkFacts> =
                    serde_json::from_str(&format::read_row(&repo, *tip)?)?;
                if row.value.phase != ForkPhase::Dropped {
                    left.push((TreeId::from(fork), row.value.phase));
                }
            }
        }
        for (tree, phase) in &left {
            pointers.retain(|name, _| {
                !matches!(
                    refs::chain_of_row(name),
                    Some(super::rows::Chain::Trees(fork)) if TreeId::from(fork) == *tree
                ) && refs::chain_of_row(name) != Some(super::rows::Chain::Clients(*tree))
            });
            eprintln!(
                "tree ForkLeftOnHome: {}: the home's row of {tree} is {phase:?}, not dropped \
                 (its holder was moved off without its stop); laid out without it, and its \
                 changes not landed in the root are not on the home",
                identity.name
            );
        }
        let head = *pointers
            .get(&refs::branch(TreeId::Root))
            .ok_or_else(|| Error::HomeUnfit("the line holds no root".to_owned()))?;
        repo.ref_transaction(&notes)?;
        // Every commit with no file names the empty tree; every sync queue
        // entry names this blob.
        repo.write_tree(&[])?;
        repo.write_blob(b"sync")?;
        repo.sync_objects()?;

        let (snapshot, kept) = format::read_commit_kept(&repo, head)?;
        let built = line.floors.next_record().saturating_sub(1);
        let mut numbers = Numbers {
            built,
            next: BTreeMap::new(),
        };
        let now = Times::at(now_ns());
        let mut dirs = BTreeMap::new();
        for path in snapshot.dirs.keys() {
            let number = if path.is_empty() {
                0
            } else {
                numbers.mint(Taken::Dir)?
            };
            dirs.insert(path.clone(), (number, now));
        }
        dirs.entry(String::new()).or_insert((0, now));
        let mut objects_of = BTreeMap::new();
        let mut files = BTreeMap::new();
        let mut forms = BTreeMap::new();
        let mut groups = BTreeSet::new();
        for id in snapshot.files.keys() {
            let path = snapshot
                .names
                .get(id)
                .ok_or(Error::Format)?
                .path()?
                .ok_or(Error::Format)?
                .to_owned();
            let facts = agentfs_rules::PathFacts {
                parent_untracked: false,
            };
            let placed = match rule_set.place(&path, agentfs_rules::NewKind::File, facts) {
                agentfs_rules::Placement::Tracked(form) => Some(form),
                _ => None,
            };
            let form = kept
                .get(id)
                .map_or(Form::LINES, |value| value.laid_out_form(placed));
            // A member's number is a member's: its group's points.
            let kind = if form.group().is_some() {
                Taken::Member
            } else {
                Taken::File
            };
            objects_of.insert(id.0, numbers.mint(kind)?);
            files.insert(id.0, now);
            if let Some(group) = form.group()
                && let Some((main, _)) = group.kind.member(&path)
            {
                groups.insert(main.to_owned());
            }
            if !form.is_lines() {
                forms.insert(id.0, form);
            }
        }
        Journal::create(
            &root.join(JOURNAL),
            &Checkpoint {
                salt: 0,
                built: RecordNo::new(built),
                pointers: pointers
                    .iter()
                    .map(|(name, oid)| (name.clone(), oid.to_string()))
                    .collect(),
                upstreams: BTreeMap::new(),
                opens: Vec::new(),
                page_saved: Vec::new(),
                page_writes: Vec::new(),
                chunks: Vec::new(),
                point_bytes: Vec::new(),
                groups: Vec::new(),
                objects: [(TreeId::Root.to_string(), objects_of)]
                    .into_iter()
                    .collect(),
                locals: [(
                    TreeId::Root.to_string(),
                    journal::TreeLocals { dirs, files, forms },
                )]
                .into_iter()
                .collect(),
                step_heads: BTreeMap::new(),
                carried: Vec::new(),
            },
        )?;
        drop(repo);
        if !groups.is_empty() {
            // The members are laid out from history at the open, before any
            // point; the stop's mark says no point is owed.
            super::untracked::Areas::new(&root)
                .note_placing(TreeId::Root, groups.into_iter().collect())?;
            write_durably(&root, CLEAN_STOP, b"")?;
        }
        write_durably(&root, "format", super::FORMAT.as_bytes())?;
        fs::remove_file(&marker)?;
        sync_dir(&root)?;
        drop(lock);
        Ok(left.into_iter().map(|(tree, _)| tree).collect())
    }
}
