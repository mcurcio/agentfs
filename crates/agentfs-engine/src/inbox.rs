//! The volume's inbox (M6 slice S3b; docs/patches.md once it lands):
//! `<state>/inbox.git`, a bare repository beside `history.git` whose objects
//! it borrows as an alternate, holding the patches fetched from the patch
//! remote or pushed through `serve-git`, under the volume's prefix exactly
//! as a remote names them (`Prefix::inbox`). Only the engine writes
//! `history.git`; nothing here does. The reader turns each patch's tip into
//! the facts the Patches domain orders ([`InboxPatch`]) and, for the patch
//! the domain takes, its Apply plan.

use std::path::Path;

use agentfs_contracts::patches::{InboxPatch, PatchNumber};
use agentfs_contracts::replication::{CommitId, Prefix};

use crate::tree_actor::{ApplyPlan, PlanError, Recording};

/// The inbox could not be opened or read.
#[derive(Debug, thiserror::Error)]
pub enum InboxError {
    #[error("the inbox: {0}")]
    Io(#[from] std::io::Error),
    #[error("the inbox's repository: {0}")]
    Git(String),
}

/// One volume's `inbox.git`, opened.
#[derive(Debug)]
pub struct InboxRepo {
    path: std::path::PathBuf,
    prefix: Prefix,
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
    #[expect(
        unused_variables,
        reason = "the interface of M6 slice S3b; its body lands with the slice"
    )]
    pub fn ensure(state: &Path, prefix: &Prefix) -> Result<Self, InboxError> {
        unimplemented!("M6 slice S3b: InboxRepo::ensure")
    }

    /// `<state>/inbox.git` read only, as `patch status` reads it with no
    /// lock; `None` when the volume has none yet.
    ///
    /// # Errors
    ///
    /// [`InboxError`].
    #[expect(
        unused_variables,
        reason = "the interface of M6 slice S3b; its body lands with the slice"
    )]
    pub fn open(state: &Path, prefix: &Prefix) -> Result<Option<Self>, InboxError> {
        unimplemented!("M6 slice S3b: InboxRepo::open")
    }

    /// The repository's path, which a fetch and `serve-git` write.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The prefix its patches are read under.
    pub fn prefix(&self) -> &Prefix {
        &self.prefix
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
        unimplemented!("M6 slice S3b: InboxRepo::patches")
    }

    /// One tip read as patch `number`'s facts, as [`InboxRepo::patches`]
    /// reads each ref's tip: the one reader of a patch, which `serve-git`'s
    /// `pre-receive` also runs on a pushed tip before it is admitted
    /// (M6 slice S4).
    ///
    /// # Errors
    ///
    /// [`InboxError`]: the tip is not a commit this repository can read.
    #[expect(
        unused_variables,
        reason = "the interface of M6 slice S3b; its body lands with the slice"
    )]
    pub fn read_patch(&self, number: PatchNumber, tip: CommitId) -> Result<InboxPatch, InboxError> {
        unimplemented!("M6 slice S3b: InboxRepo::read_patch")
    }

    /// The Apply plan of `patch`: every `files/` and `dirs/` entry its tip
    /// changed from its parent, as the tip holds it (a remove where the tip
    /// lacks it), its blobs read from this repository.
    ///
    /// # Errors
    ///
    /// `PlanRefusal::Untracked` or `GroupMember` for a path the volume's
    /// rules place so (the verdict `unsupported`); the engine's.
    #[expect(
        unused_variables,
        reason = "the interface of M6 slice S3b; its body lands with the slice"
    )]
    pub fn plan(&self, patch: &InboxPatch, recording: &Recording) -> Result<ApplyPlan, PlanError> {
        unimplemented!("M6 slice S3b: InboxRepo::plan")
    }
}
