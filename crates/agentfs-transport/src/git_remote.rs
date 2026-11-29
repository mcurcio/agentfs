//! One remote reached through libgit2 for a tree volume's mirror: pushes of
//! explicit `<commit>:<ref>` refspecs from the volume's store, each push's
//! claim judged in the push negotiation, and the owner of a foreign commit
//! read from its trailer (docs/remotes.md). [`check`] is the transport's one
//! verdict on whether a configured remote can be bound.
//!
//! Bodies marked unimplemented are filled by M4's slice S1
//! (`.claude/handoff/m4-pages.md`).

use std::path::{Path, PathBuf};

use agentfs_contracts::replication::{
    CommitId, PushReport, RefPush, Remote, RemoteError, RemoteRef, RemoteSpec, TipOwner,
};

/// Why a remote cannot be bound.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BindError {
    /// S1 only, removed by S2: the spec names credentials, an SSH URL or a
    /// proxy, which S2 moves here from the recording engine.
    #[error("remote {remote}: {what} is not built yet")]
    NotBuilt { remote: String, what: &'static str },
    /// The URL carries a password, or any user on `http(s)` (a token): a
    /// secret belongs in `agentfsCredentials`, never in the configuration.
    #[error(
        "remote {remote}: the URL carries a password or token; put it in \
         agentfsCredentials"
    )]
    Userinfo { remote: String },
}

/// Whether `spec` can be bound: the transport's rules for one remote, their
/// one home. The operator settings' read of the remotes calls it, so every
/// spec a launcher is handed binds. Unimplemented until S1.
///
/// # Errors
///
/// [`BindError`].
pub fn check(spec: &RemoteSpec) -> Result<(), BindError> {
    let _ = spec;
    unimplemented!("M4 S1: git_remote::check")
}

/// One remote over libgit2, pushing from one volume's store.
pub struct GitRemote {
    /// The volume's bare repository, opened read-only at each call.
    store: PathBuf,
    /// Where `owner_of` fetches a foreign commit from a smart remote:
    /// `<scratch>/<remote>.git`, created and removed by each call.
    scratch: PathBuf,
    spec: RemoteSpec,
}

impl GitRemote {
    /// A remote over `spec`, pushing from the bare repository `store`:
    /// [`check`], then nothing else can refuse.
    ///
    /// # Errors
    ///
    /// [`BindError`], as [`check`]. Unimplemented until S1.
    pub fn bind(store: &Path, scratch: &Path, spec: &RemoteSpec) -> Result<Self, BindError> {
        let _ = (store, scratch, spec);
        unimplemented!("M4 S1: GitRemote::bind")
    }

    /// The remote this binds.
    pub fn spec(&self) -> &RemoteSpec {
        &self.spec
    }
}

/// Refspecs only `"{new}:{dst}"`, the claim in the push negotiation, errors
/// classified and scrubbed of userinfo. Unimplemented until S1.
impl Remote for GitRemote {
    fn push(&mut self, pushes: &[RefPush]) -> Result<PushReport, RemoteError> {
        let _ = (pushes, &self.store);
        unimplemented!("M4 S1: GitRemote::push")
    }

    fn owner_of(&mut self, at: &RemoteRef, tip: CommitId) -> Result<TipOwner, RemoteError> {
        let _ = (at, tip, &self.scratch);
        unimplemented!("M4 S1: GitRemote::owner_of")
    }
}
