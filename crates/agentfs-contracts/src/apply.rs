//! An integrator's change (docs/patches.md and
//! docs/runbooks/recovery-and-undo.md): a restore, a revert or a patch, each one Apply step written for someone
//! outside the mount. These are the values its plan, its step and its record
//! name; the engine plans and writes them, the service decides where. The
//! journal keeps its own record of a step (the engine's), never these.

use crate::meta::Meta;
use crate::patches::{PatchAuthor, PatchNumber};
use crate::paths::TreeName;
use crate::replication::CommitId;

/// A git object's id (SHA-1): the blob an Apply step's file or link takes its
/// bytes from. Only the engine's plans name one, from a store it reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjectId([u8; 20]);

impl ObjectId {
    pub const fn from_bytes(bytes: [u8; 20]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 20] {
        &self.0
    }
}

/// 40 lower-case hex digits.
impl std::fmt::Display for ObjectId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

/// One entry an Apply step leaves in its tree. A plan lists them in the
/// order the step applies them: every `Remove` deepest path first, then
/// every `Dir` parent first, then every `File` and `Group`. The step is
/// whole: all its entries are one journal record and one commit, or none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyEntry {
    /// A regular file or a symbolic link, by `meta`'s kind, with the bytes
    /// of `blob` (a link's are its target). A file there keeps its object
    /// and identity, as a save; a missing one is created.
    File {
        path: TreeName,
        blob: ObjectId,
        meta: Meta,
    },
    /// A directory with `meta`: made where none is, its metadata set where
    /// one is.
    Dir { path: TreeName, meta: Meta },
    /// The entry at `path` removed: a file, a link, or a directory empty
    /// once the removes before it in the plan are applied.
    Remove { path: TreeName },
    /// A database group whole, as `point`, a commit of the tree's line,
    /// holds it: every member at that point, members it lacks removed
    /// (docs/trees.md, "Members and points"). A restore or a revert that
    /// touches a member plans its group whole as one.
    Group { group: TreeName, point: CommitId },
}

impl ApplyEntry {
    /// The path the entry writes or removes: a group's main path for a group.
    pub fn path(&self) -> &TreeName {
        match self {
            Self::File { path, .. } | Self::Dir { path, .. } | Self::Remove { path } => path,
            Self::Group { group, .. } => group,
        }
    }
}

/// What a restore writes back: the whole tree (`restore .`) or the entries
/// under one path, that path included.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RestoreScope {
    Whole,
    Under(TreeName),
}

/// Who an integrator's change is for and what it does: the one value its
/// commit's `Agentfs-Source` trailer and subject are rendered from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// `restore PATH C`: the scope as C holds it, written at the head.
    Restore { from: CommitId, scope: RestoreScope },
    /// `revert C`: C's first parent's version of every entry C changed.
    Revert { commit: CommitId },
    /// Patch `number` of the inbox: its tip's entries, authored by its
    /// tip's author.
    Patch {
        number: PatchNumber,
        tip: CommitId,
        author: PatchAuthor,
        /// A live patch (ledger R19): the Apply's commit carries
        /// `Agentfs-Land: live`, which the root's take reads.
        live: bool,
    },
}
