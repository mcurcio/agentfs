//! The two `pre-receive` hooks a volume's repository runs, each judging a
//! whole push before git keeps it (docs/patches.md, "Serving the queue over
//! git"; docs/target-architecture/future/remote-backed-rework.md, "The
//! chart's git server as a full remote"). The judges are the domains'
//! (`agentfs_replication::admit`, `agentfs_patches::admit`); this module
//! reads what they judge: the hook's input (`ProposedUpdate`), the pushed
//! objects in quarantine with `git cat-file` (fact E1), the repository's
//! volume and role from its git config (`agentfs.volume`, `agentfs.volumeId`,
//! `agentfs.role`, written once by the server's admin), and the verdicts
//! from the Patches row the home's line carries, or the state area's.
//!
//! The interface is frozen by milestone 2's interface commit; slice S5 writes
//! the bodies.
#![allow(
    dead_code,
    unused_variables,
    reason = "milestone 2's interface commit froze the interface; slice S5 writes the bodies"
)]

use std::path::Path;

use agentfs_contracts::patches::ProducerRights;

/// Why a push is refused whole: the line git relays to the pusher.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct HookRefusal(pub String);

/// The chart's git server's hook in the repository `git_dir`, for the login
/// `user` (nginx's `REMOTE_USER`), over the hook's `input`: refused with no
/// user, a user that is not `<id>-<kind>.<generation>` of this repository's
/// volume, or a push its kind may not make (a writer's by the repository's
/// role, a producer's by the inbox's one judge with `offer` only).
///
/// # Errors
///
/// [`HookRefusal`].
pub fn server_pre_receive(
    git_dir: &Path,
    user: Option<&str>,
    input: &str,
) -> Result<(), HookRefusal> {
    todo!()
}

/// `agentfs serve-git`'s hook for the tree volume at `state`, for a pusher
/// with `rights`: the inbox's one judge, the verdicts read from the state
/// area's Patches row.
///
/// # Errors
///
/// [`HookRefusal`].
pub fn inbox_pre_receive(
    state: &Path,
    rights: ProducerRights,
    input: &str,
) -> Result<(), HookRefusal> {
    todo!()
}
