//! Git remotes for agentfs (docs/remotes.md): libgit2's smart HTTP(S) and
//! local transports and agentfs's own SSH transport, the credentials and host
//! keys bound to each remote, and the fast-forward claim judged in each
//! push's own connection. [`git_remote::GitRemote`] implements Replication's
//! `Remote` port (`agentfs_contracts::replication::Remote`) for the tree
//! engine's mirrors; the recording engine (`agentfs-core`) pushes through the
//! same code until it is deleted.
//!
//! Credentials, SSH, HTTPS and proxies are still the recording engine's
//! (`agentfs-core`): [`git_remote::check`] leaves out a tree volume's remote
//! that needs them ([`git_remote::BindError::NotBuilt`]).

pub mod claim;
pub mod failure;
pub mod git_remote;
pub mod stop;

/// The process's libgit2 setup for remotes (`agentfs_git::init`). Every
/// caller that opens a remote calls it first; idempotent.
pub fn init() {
    agentfs_git::init();
}
