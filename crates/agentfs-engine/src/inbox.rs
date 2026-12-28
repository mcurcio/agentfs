//! The volume's inbox (docs/patches.md): `<state>/inbox.git`, a bare
//! repository beside `history.git` whose objects it borrows as an alternate,
//! holding the patches fetched from the patch remote or pushed through
//! `serve-git`, under the volume's prefix exactly as a remote names them
//! (`Prefix::inbox`). Only the engine writes `history.git`; nothing here
//! does. The reader turns each patch's tip into the facts the Patches domain
//! orders ([`InboxPatch`]) and, for the patch the domain takes, its Apply
//! plan. A patch's commit is read in the producer's layout
//! (`crate::layout`): only its `files/` and `dirs/` entries may differ from
//! its parent.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::Path;

use agentfs_contracts::meta::Meta;
use agentfs_contracts::patches::{InboxPatch, MAX_PATCH_PATHS, PatchAuthor, PatchNumber, Unfit};
use agentfs_contracts::paths::TreeName;
use agentfs_contracts::replication::{CarriedRef, CommitId, Prefix, RemoteRef, RowRef};
use agentfs_os::fsutil::sync_dir;
use git2::{Delta, Oid, Repository};

use crate::layout;
use crate::tree_actor::{self, ApplyPlan, Chain, PlanError, Recording};

/// The inbox's directory in the state area.
const INBOX: &str = "inbox.git";
/// The volume's history repository in the state area.
const HISTORY: &str = "history.git";
/// Its alternate, relative to its `objects/`: `history.git`'s objects.
const ALTERNATE: &str = "../../history.git/objects";
/// The trailer that makes a patch a barrier, its key in any case as git
/// reads trailer keys.
const BARRIER_TRAILER: &str = "Agentfs-Barrier";

/// What a producer reads of a tree volume, named as a plain git remote that
/// carries the volume and holds its inbox names them (docs/patches.md, one
/// producer contract against any remote): the root's head and the Patches
/// row as `<state>/history.git` built them, at [`Prefix::carried`], and each
/// patch in `<state>/inbox.git`, landed or queued, at [`Prefix::inbox`].
/// Read with no lock, as `patch status` reads; what `serve-git` shows a
/// fetch. A ref not built yet, or an inbox not made yet, is left out.
///
/// # Errors
///
/// [`InboxError`]: a repository that cannot be read.
pub fn producer_refs(
    state: &Path,
    prefix: &Prefix,
) -> Result<Vec<(RemoteRef, CommitId)>, InboxError> {
    let history = state.join(HISTORY);
    let engine = |e: tree_actor::Error| InboxError::Git(e.to_string());
    let mut refs = Vec::new();
    if let Some(root) = tree_actor::root_built(&history).map_err(engine)? {
        refs.push((prefix.carried(CarriedRef::Root), commit_id(root)));
    }
    if let Some(row) = Chain::Patches.tip_built(&history).map_err(engine)? {
        refs.push((
            prefix.carried(CarriedRef::Row(RowRef::Patches)),
            commit_id(row),
        ));
    }
    if let Some(inbox) = InboxRepo::open(state, prefix)? {
        for (number, tip) in inbox.tips()? {
            refs.push((prefix.inbox(number), commit_id(tip)));
        }
    }
    Ok(refs)
}

/// The inbox could not be opened or read.
#[derive(Debug, thiserror::Error)]
pub enum InboxError {
    #[error("the inbox: {0}")]
    Io(#[from] std::io::Error),
    #[error("the inbox's repository: {0}")]
    Git(String),
}

impl From<git2::Error> for InboxError {
    fn from(e: git2::Error) -> Self {
        Self::Git(e.message().to_owned())
    }
}

/// One volume's `inbox.git`, opened.
#[derive(Debug)]
pub struct InboxRepo {
    path: std::path::PathBuf,
    prefix: Prefix,
}

/// One `files/` or `dirs/` entry a patch's tip changed from its parent, as
/// the tip holds it: what the engine's planner (`Recording::plan_inbox`)
/// reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchChange {
    /// A file or link: its blob and git mode at the tip; `None` removed.
    File {
        path: TreeName,
        to: Option<(Oid, u32)>,
    },
    /// A directory: its record's metadata at the tip; `None` removed.
    Dir { path: TreeName, to: Option<Meta> },
}

impl PatchChange {
    pub fn path(&self) -> &TreeName {
        match self {
            Self::File { path, .. } | Self::Dir { path, .. } => path,
        }
    }
}

/// What a tip changed from its parent, read from the two commits alone.
struct Changes {
    /// The entries in the layout, in git's path order.
    changes: Vec<PatchChange>,
    /// Each changed git path the layout does not place: outside `files/`
    /// and `dirs/`, keyed, misplaced, of a mode a file has not, or the root
    /// directory's record.
    unsupported: Vec<String>,
    /// Every changed git path.
    paths: u64,
}

impl InboxRepo {
    /// `<state>/inbox.git`, made bare with `history.git`'s objects as its
    /// alternate when missing (made under a temporary name, fsynced,
    /// renamed): what a patch run and `serve-git` open, holding the lease.
    /// Its patches are read under `prefix`.
    ///
    /// # Errors
    ///
    /// [`InboxError`].
    pub fn ensure(state: &Path, prefix: &Prefix) -> Result<Self, InboxError> {
        let path = state.join(INBOX);
        if !path.exists() {
            make(state, &path)?;
        }
        Ok(Self {
            path,
            prefix: prefix.clone(),
        })
    }

    /// `<state>/inbox.git` read only, as `patch status` reads it with no
    /// lock; `None` when the volume has none yet.
    ///
    /// # Errors
    ///
    /// [`InboxError`].
    pub fn open(state: &Path, prefix: &Prefix) -> Result<Option<Self>, InboxError> {
        let path = state.join(INBOX);
        if !path.try_exists()? {
            return Ok(None);
        }
        Ok(Some(Self {
            path,
            prefix: prefix.clone(),
        }))
    }

    /// The bare repository at `path` read as an inbox under `prefix`,
    /// nothing made or checked: `serve-git`'s `pre-receive` reads a pushed
    /// tip ([`InboxRepo::read_patch`]) through a scratch repository whose
    /// alternates hold the push's quarantined objects.
    pub fn reading(path: &Path, prefix: &Prefix) -> Self {
        Self {
            path: path.to_owned(),
            prefix: prefix.clone(),
        }
    }

    /// Removes what a fetch into it that was killed left: its ref locks,
    /// which every later fetch would be refused by, and its partial packs
    /// and objects. For the inbox's one writer, before its fetch: the holder
    /// of the volume's lease, whose fetches run one at a time. `serve-git`,
    /// which writes the inbox with no lease, refuses to start beside a patch
    /// remote.
    ///
    /// # Errors
    ///
    /// [`InboxError::Io`].
    pub fn clear_cut_fetch(&self) -> Result<(), InboxError> {
        agentfs_git::stale_locks::remove_stale_locks(&self.path)?;
        tree_actor::clean_packs(&self.path)?;
        let objects = self.path.join("objects");
        remove_partial_objects(&objects)?;
        for entry in std::fs::read_dir(&objects)? {
            let entry = entry?;
            if entry.file_name().len() == 2 && entry.file_type()?.is_dir() {
                remove_partial_objects(&entry.path())?;
            }
        }
        Ok(())
    }

    /// The repository's path, which a fetch and `serve-git` write.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The prefix its patches are read under.
    pub fn prefix(&self) -> &Prefix {
        &self.prefix
    }

    fn repo(&self) -> Result<Repository, InboxError> {
        agentfs_git::init();
        Ok(Repository::open_bare(&self.path)?)
    }

    /// Every ref under the prefix's `inbox/` named by a patch number, in
    /// number order, each tip read as facts: its one parent, author,
    /// barrier trailer, whether it changes nothing, and why it is unfit
    /// (more than one parent, more than `MAX_PATCH_PATHS` paths, a path
    /// outside `files/` and `dirs/` or a keyed one). A ref whose name is no
    /// patch number is left out.
    ///
    /// # Errors
    ///
    /// [`InboxError`].
    pub fn patches(&self) -> Result<Vec<InboxPatch>, InboxError> {
        self.tips()?
            .into_iter()
            .map(|(number, tip)| self.read_patch(number, commit_id(tip)))
            .collect()
    }

    /// Every ref under the prefix's `inbox/` named by a patch number, and
    /// its tip, in number order; a ref whose name is no patch number is
    /// left out.
    fn tips(&self) -> Result<BTreeMap<PatchNumber, Oid>, InboxError> {
        let repo = self.repo()?;
        let under = self.prefix.inbox_refs();
        let mut tips = BTreeMap::new();
        for reference in repo.references()? {
            let reference = reference?;
            let Some(number) = reference
                .name()
                .ok()
                .and_then(|name| name.strip_prefix(under.as_str()))
                .and_then(|rest| rest.parse::<PatchNumber>().ok())
            else {
                continue;
            };
            let tip = reference
                .resolve()?
                .target()
                .ok_or_else(|| InboxError::Git(format!("{under}{number} names no object")))?;
            tips.insert(number, tip);
        }
        Ok(tips)
    }

    /// One tip read as patch `number`'s facts, as [`InboxRepo::patches`]
    /// reads each ref's tip: the one reader of a patch, which `serve-git`'s
    /// `pre-receive` also runs on a pushed tip before it is admitted.
    ///
    /// # Errors
    ///
    /// [`InboxError`]: the tip is not a commit this repository can read.
    pub fn read_patch(&self, number: PatchNumber, tip: CommitId) -> Result<InboxPatch, InboxError> {
        let repo = self.repo()?;
        let commit = repo.find_commit(oid(tip))?;
        let signature = commit.author();
        let author = PatchAuthor {
            name: String::from_utf8_lossy(signature.name_bytes()).into_owned(),
            email: String::from_utf8_lossy(signature.email_bytes()).into_owned(),
            seconds: signature.when().seconds(),
            offset_minutes: signature.when().offset_minutes(),
        };
        let message = String::from_utf8_lossy(commit.message_raw_bytes()).into_owned();
        let barrier = is_barrier(&message);
        let live = agentfs_contracts::patches::is_live(&message);
        let (base, empty, unfit) = match commit.parent_count() {
            0 => (None, false, Some(Unfit::Unsupported { paths: Vec::new() })),
            1 => {
                let parent = commit.parent_id(0)?;
                let read = changes(&repo, parent, oid(tip))?;
                let unfit = if read.paths > MAX_PATCH_PATHS as u64 {
                    Some(Unfit::TooLarge { paths: read.paths })
                } else if !read.unsupported.is_empty() {
                    Some(Unfit::Unsupported {
                        paths: read.unsupported,
                    })
                } else {
                    None
                };
                (Some(commit_id(parent)), read.paths == 0, unfit)
            }
            _ => (None, false, Some(Unfit::MergeCommit)),
        };
        Ok(InboxPatch {
            number,
            tip,
            base,
            author,
            barrier,
            live,
            empty,
            unfit,
        })
    }

    /// The Apply plan of `patch`: every `files/` and `dirs/` entry its tip
    /// changed from its parent, as the tip holds it (a remove where the tip
    /// lacks it), its blobs read from this repository.
    ///
    /// # Errors
    ///
    /// `PlanRefusal::Untracked` or `GroupMember` for a path the volume's
    /// rules place so (the verdict `unsupported`); the engine's, among them
    /// `Invalid` for a patch that is unfit.
    pub fn plan(&self, patch: &InboxPatch, recording: &Recording) -> Result<ApplyPlan, PlanError> {
        let engine = |e: InboxError| -> PlanError {
            match e {
                InboxError::Io(e) => tree_actor::Error::Io(e).into(),
                InboxError::Git(message) => {
                    tree_actor::Error::Git(git2::Error::from_str(&message)).into()
                }
            }
        };
        let base = match (patch.base, &patch.unfit) {
            (Some(base), None) => base,
            _ => return Err(tree_actor::Error::Invalid.into()),
        };
        let repo = self.repo().map_err(engine)?;
        let read = changes(&repo, oid(base), oid(patch.tip)).map_err(engine)?;
        drop(repo);
        if !read.unsupported.is_empty() {
            return Err(tree_actor::Error::Invalid.into());
        }
        recording.plan_inbox(&self.path, base, &read.changes)
    }
}

/// The inbox made at `path`: a bare repository under a temporary name
/// beside it, its alternate written, every file and directory in it
/// fsynced, then renamed into place and the state area fsynced.
fn make(state: &Path, path: &Path) -> Result<(), InboxError> {
    let temporary = state.join(format!(".{INBOX}.{}", std::process::id()));
    if temporary.exists() {
        std::fs::remove_dir_all(&temporary)?;
    }
    agentfs_git::init();
    drop(Repository::init_bare(&temporary)?);
    let info = temporary.join("objects").join("info");
    std::fs::create_dir_all(&info)?;
    let mut alternates = std::fs::File::create(info.join("alternates"))?;
    alternates.write_all(format!("{ALTERNATE}\n").as_bytes())?;
    drop(alternates);
    sync_tree(&temporary)?;
    std::fs::rename(&temporary, path)?;
    sync_dir(state)?;
    Ok(())
}

/// The `tmp_obj_*` files directly in `dir`, removed: loose objects whose
/// writing was cut.
fn remove_partial_objects(dir: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with("tmp_obj_") {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Every file and directory under `dir`, fsynced, deepest first.
fn sync_tree(dir: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            sync_tree(&entry.path())?;
        } else if kind.is_file() {
            std::fs::File::open(entry.path())?.sync_all()?;
        }
    }
    sync_dir(dir)
}

/// What `tip`'s tree changed from `parent`'s, in the layout.
fn changes(repo: &Repository, parent: Oid, tip: Oid) -> Result<Changes, InboxError> {
    let old = repo.find_commit(parent)?.tree()?;
    let new = repo.find_commit(tip)?.tree()?;
    let diff = repo.diff_tree_to_tree(Some(&old), Some(&new), None)?;
    let mut read = Changes {
        changes: Vec::new(),
        unsupported: Vec::new(),
        paths: 0,
    };
    for delta in diff.deltas() {
        read.paths += 1;
        let removed = git2::DiffDelta::status(&delta) == Delta::Deleted;
        let side = if removed {
            delta.old_file()
        } else {
            delta.new_file()
        };
        let Some(path) = side.path_bytes().map(String::from_utf8_lossy) else {
            continue;
        };
        let path = path.into_owned();
        let mode = u32::from(side.mode());
        if let Some(name) = layout::file_of_entry(&path) {
            if !matches!(mode, 0o100644 | 0o100755 | 0o120000) {
                read.unsupported.push(path);
                continue;
            }
            read.changes.push(PatchChange::File {
                path: name,
                to: (!removed).then_some((side.id(), mode)),
            });
            continue;
        }
        let record = path
            .strip_prefix(layout::DIRS)
            .filter(|rest| rest.starts_with('/'))
            .filter(|_| mode == 0o100644)
            .map(|_| repo.find_blob(side.id()))
            .transpose()?
            .and_then(|blob| layout::read_dir_record(blob.content()))
            .filter(|(name, _)| layout::dir_entry(name) == path);
        match record {
            Some((name, meta)) => read.changes.push(PatchChange::Dir {
                path: name,
                to: (!removed).then_some(meta),
            }),
            None => read.unsupported.push(path),
        }
    }
    Ok(read)
}

/// Whether a tip's message makes its patch a barrier: a trailer
/// `Agentfs-Barrier: yes` in its last paragraph, as git reads trailers.
fn is_barrier(message: &str) -> bool {
    git2::message_trailers_strs(message).is_ok_and(|trailers| {
        trailers
            .iter()
            .any(|(key, value)| key.eq_ignore_ascii_case(BARRIER_TRAILER) && value.trim() == "yes")
    })
}

fn oid(commit: CommitId) -> Oid {
    Oid::from_bytes(commit.as_bytes()).unwrap_or(Oid::ZERO_SHA1)
}

fn commit_id(oid: Oid) -> CommitId {
    let mut bytes = [0; 20];
    bytes.copy_from_slice(oid.as_bytes());
    CommitId::from_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_barrier_is_its_trailer_in_the_last_paragraph() {
        assert!(is_barrier("one\n\nAgentfs-Barrier: yes\n"));
        assert!(is_barrier("one\n\nagentfs-barrier: yes"));
        assert!(!is_barrier("one\n\nAgentfs-Barrier: no\n"));
        assert!(!is_barrier("Agentfs-Barrier: yes\n\nthen a body\n"));
    }
}
