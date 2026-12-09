//! The one transport of tree-volume remotes: the `git` program
//! (docs/target-architecture/future/remote-backed-rework.md, "One transport").
//! [`GitProgram`] implements the network port [`Remote`] and the kept
//! repository's [`LineObjects`]. git runs as `agentfs_git::git_cli::command`
//! runs it (its own environment, no system or global configuration), with
//! `protocol.allow` for `file`, `https` and `http` only (SSH is slice S6's),
//! `http.followRedirects=false`, and the remote's login handed only to a
//! credential helper scoped to the remote's URL. A login over `http://` is
//! refused at bind. Whether a write landed is never read from git's text:
//! the text sets an [`AlarmLabel`] only.
//!
//! The interface is frozen by slice S1a; slice S1b writes the bodies.
#![allow(
    unused_variables,
    dead_code,
    reason = "slice S1a froze the interface; slice S1b writes the bodies"
)]

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentfs_contracts::remote::{
    AlarmLabel, Depth, LineObjects, LineReadError, LocalFailure, Pushed, RefUpdate, Remote,
    RemoteFailure,
};
use agentfs_contracts::replication::line::{LineCommit, LineValue};
use agentfs_contracts::replication::{CommitId, RemoteRef, RemoteSpec};

use crate::stop::PushStop;

/// Why a remote cannot be bound.
#[derive(Debug, thiserror::Error)]
pub enum BindError {
    /// A login on an `http://` URL: it would cross the network in clear.
    #[error("remote {remote}: a login is never sent over http://; use https://")]
    LoginOverHttp { remote: String },
    /// A protocol other than `file`, `https` and `http` (SSH: slice S6).
    #[error("remote {remote}: the {protocol} protocol is not served by the git program yet")]
    Protocol { remote: String, protocol: String },
    /// The remote's credential file could not be read.
    #[error("remote {remote}: its credentials: {source}")]
    Credentials {
        remote: String,
        #[source]
        source: io::Error,
    },
    /// No `git` program at the fixed `PATH`.
    #[error("no git program was found")]
    NoGit,
    /// The kept repository could not be made.
    #[error("the kept repository {}: {source}", path.display())]
    Kept {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// One remote reached through the `git` program, with its kept repository.
pub struct GitProgram {
    git: PathBuf,
    spec: RemoteSpec,
    /// The kept repository, `remotes/<name>.git`: line commits only, its
    /// objects borrowing the state area's.
    kept: PathBuf,
    /// The state area's repository, where every fetch lands.
    state: PathBuf,
    stop: Arc<PushStop>,
}

impl GitProgram {
    /// `spec` bound: its URL checked, its kept repository at `kept` made if
    /// absent (bare, borrowing `state`'s objects, `core.fsync=objects,reference`),
    /// its stop `stop`.
    ///
    /// # Errors
    ///
    /// [`BindError`].
    pub fn bind(
        spec: &RemoteSpec,
        kept: &Path,
        state: &Path,
        stop: Arc<PushStop>,
    ) -> Result<Self, BindError> {
        todo!("slice S1b")
    }

    pub fn spec(&self) -> &RemoteSpec {
        &self.spec
    }
}

impl Remote for GitProgram {
    fn list(&mut self, patterns: &[&str]) -> Result<BTreeMap<String, CommitId>, RemoteFailure> {
        todo!("slice S1b")
    }

    fn fetch(&mut self, refs: &[RemoteRef], depth: Depth) -> Result<(), RemoteFailure> {
        todo!("slice S1b")
    }

    fn push(&mut self, updates: &[RefUpdate], atomic: bool) -> Result<Pushed, RemoteFailure> {
        todo!("slice S1b")
    }
}

impl LineObjects for GitProgram {
    fn write_line(&mut self, line: &LineCommit) -> Result<LineValue, LocalFailure> {
        todo!("slice S1b")
    }

    fn read_line(&mut self, at: CommitId) -> Result<(LineValue, LineCommit), LineReadError> {
        todo!("slice S1b")
    }

    fn reaches(&mut self, tip: CommitId, of: CommitId) -> Result<bool, LocalFailure> {
        todo!("slice S1b")
    }
}

/// The alarm label of one of git's refusal texts (`(stale info)`, `File
/// exists`, `but expected`, ...): for an alarm only.
pub fn label_of(git_says: &str) -> AlarmLabel {
    todo!("slice S1b")
}
