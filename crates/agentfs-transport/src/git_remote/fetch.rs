//! The patch remote's inbox fetched into the volume's `inbox.git` (M6
//! slice S3b; docs/patches.md once it lands): every `<prefix>inbox/<n>` ref
//! of the remote, authenticated as a push is ([`super::RemoteAuth`]), each
//! local ref set to the remote's value (a producer's leased `--replace`
//! moves one). It writes only the inbox repository it is given, never the
//! volume's `history.git`, and deletes no ref.

use std::path::Path;
use std::time::Duration;

use agentfs_contracts::patches::PatchNumber;
use agentfs_contracts::replication::{CommitId, Prefix, RemoteError};

use super::GitRemote;

/// What one fetch of the inbox brought: each patch ref it created or moved,
/// with its new tip, in number order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchedInbox {
    pub updated: Vec<(PatchNumber, CommitId)>,
}

impl GitRemote {
    /// Fetches `prefix`'s `inbox/*` from this remote into the bare
    /// repository at `inbox`, within `timeout` (the transfer is cancelled
    /// past it, as the remote's stop cancels it). A remote ref whose name is
    /// no patch number is not fetched.
    ///
    /// # Errors
    ///
    /// [`RemoteError::Failed`] (unreachable, refused credentials, the
    /// timeout: `PushFailureKind`'s kinds); [`RemoteError::Cancelled`] by
    /// the stop. A failed fetch leaves every local ref as it was.
    #[expect(
        unused_variables,
        reason = "the interface of M6 slice S3b; its body lands with the slice"
    )]
    pub fn fetch_inbox(
        &self,
        inbox: &Path,
        prefix: &Prefix,
        timeout: Duration,
    ) -> Result<FetchedInbox, RemoteError> {
        unimplemented!("M6 slice S3b: GitRemote::fetch_inbox")
    }
}
