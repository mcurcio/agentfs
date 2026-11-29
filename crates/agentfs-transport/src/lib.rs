//! Git remotes for agentfs (docs/remotes.md): libgit2's smart HTTP(S) and
//! local transports and agentfs's own SSH transport, the credentials and host
//! keys bound to each remote, and the fast-forward claim judged in each
//! push's own connection. [`git_remote::GitRemote`] implements Replication's
//! `Remote` port (`agentfs_contracts::replication::Remote`) for the tree
//! engine's mirrors; the recording engine (`agentfs-core`) pushes through the
//! same code until it is deleted.
//!
//! Bodies marked unimplemented are filled by M4's slices S1 and S2
//! (`.claude/handoff/m4-pages.md`).

pub mod git_remote;

/// The process's libgit2 setup for remotes, and (with the `ssh` feature, S2)
/// the SSH transport's registration. Every caller that opens a remote calls
/// it first; idempotent. Unimplemented until S1.
pub fn init() {
    unimplemented!("M4 S1: agentfs_transport::init")
}
