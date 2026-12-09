//! What a writer's push may change on the chart's git server
//! (docs/target-architecture/future/remote-backed-rework.md, "The chart's git
//! server as a full remote"): the judge `agentfs server-hook pre-receive`
//! runs over a whole push, before git keeps anything, by the repository's
//! role. A home ([`home`]) takes Rule L: every changed tip is the new line's,
//! `line` moves only to a commit whose `previous` is its old value, and
//! `fenced/<hold>/*` and `diverged/*` are created or moved forward. A plain
//! repository ([`plain`]) takes the volume's refs and its published branch,
//! created or moved forward. Nothing is ever deleted, and nothing outside the
//! volume's prefix and `refs/heads/` is written. Producer logins are judged
//! by the inbox's one judge, `agentfs_patches::admit::inbox`, never here.
//!
//! The server's compare-and-swap is the lock (Rule L); this judge is defence
//! in depth where hooks run, so it refuses only what agentfs never writes.
//!
//! The interface is frozen by milestone 2's interface commit; slice S5 writes
//! the bodies.
#![allow(
    unused_variables,
    dead_code,
    reason = "milestone 2's interface commit froze the interface; slice S5 writes the bodies"
)]

use alloc::string::String;

use agentfs_contracts::remote::{LineReadError, LocalFailure, ProposedUpdate};
use agentfs_contracts::replication::CommitId;
use agentfs_contracts::replication::line::{LineCommit, LineValue};
use agentfs_contracts::volume::{VolumeId, VolumeIdentity};

/// The pushed objects, read where git holds them in quarantine (fact E1).
pub trait PushedObjects {
    /// The line commit `at`.
    ///
    /// # Errors
    ///
    /// [`LineReadError`]: no such commit, or not a line commit.
    fn read_line(&mut self, at: CommitId) -> Result<(LineValue, LineCommit), LineReadError>;

    /// Whether `of` is `tip` or one of its ancestors.
    ///
    /// # Errors
    ///
    /// [`LocalFailure`]: the objects could not be read.
    fn reaches(&mut self, tip: CommitId, of: CommitId) -> Result<bool, LocalFailure>;
}

/// Why a writer's push is refused whole. Each names the ref it is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// `{name}: a ref is never deleted over the network`
    Deletion { name: String },
    /// `{name}: outside this volume's prefix and its published branch`
    Outside { name: String },
    /// `{name}: not a fast-forward`
    NotForward { name: String },
    /// `{name}: a collision is created once and never moved`
    CollisionMoved { name: String },
    /// `{name}: a tip of the line moved in a push that does not move the line`
    TipWithoutLine { name: String },
    /// `{name}: the new line names another value for this tip`
    TipOffLine { name: String },
    /// `{name}: the new line's previous value is not the value it replaces`
    LineNotNext { name: String },
    /// `{name}: the new line names volume {found}, not this repository's`
    OtherVolume { name: String, found: VolumeId },
    /// `{name}: {message}`
    NotALine { name: String, message: String },
    /// `reading the pushed objects: {0}`
    Local(LocalFailure),
}

/// The refusal's line, which git relays to the pusher: each variant's text
/// above.
impl core::fmt::Display for Refusal {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        todo!()
    }
}

/// A writer's push to `volume`'s home, judged whole by Rule L.
///
/// # Errors
///
/// The first [`Refusal`] in the push's order.
pub fn home(
    volume: &VolumeIdentity,
    updates: &[ProposedUpdate],
    objects: &mut dyn PushedObjects,
) -> Result<(), Refusal> {
    todo!()
}

/// A writer's push to a plain repository of `volume` (a follower), judged
/// whole: the volume's refs and one `refs/heads/` branch, each created or
/// moved forward.
///
/// # Errors
///
/// The first [`Refusal`] in the push's order.
pub fn plain(
    volume: &VolumeIdentity,
    updates: &[ProposedUpdate],
    objects: &mut dyn PushedObjects,
) -> Result<(), Refusal> {
    todo!()
}
