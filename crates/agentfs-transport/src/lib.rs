//! Git remotes for agentfs (docs/remotes.md): libgit2's smart HTTP(S) and
//! local transports and agentfs's own SSH transport, the credentials and host
//! keys bound to each remote, and the fast-forward claim judged in each
//! push's own connection. [`git_remote::GitRemote`] implements Replication's
//! `Remote` port (`agentfs_contracts::replication::Remote`) for the tree
//! engine's mirrors, and [`home::HomeRemote`] its `Home` port for a
//! remote-backed volume's home, through the `git` program's atomic push; the recording engine (`agentfs-core`) pushes, fetches
//! and authenticates through the same code until it is deleted.
//!
//! [`connection::check`] holds the rules one remote's URL, credential files
//! and keys must meet, for both engines.

pub mod claim;
pub mod connection;
pub mod credentials;
pub mod failure;
pub mod git_remote;
pub mod home;
pub mod known_hosts;
pub mod program;
pub mod proxy;
pub mod remote_auth;
pub mod remote_url;
#[cfg(feature = "ssh")]
pub mod ssh_transport;
pub mod stop;
pub(crate) mod watched;

/// The process's git setup for remotes, done once before any remote is
/// used: [`agentfs_git::init`], then, with the `ssh` feature, the SSH
/// transport (`ssh_transport::register`). The transport is registered
/// inside this `Once`, so no call returns before it is, and every caller
/// that opens a remote calls this first. Idempotent.
pub fn init() {
    agentfs_git::init();
    #[cfg(feature = "ssh")]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(ssh_transport::register);
    }
}
