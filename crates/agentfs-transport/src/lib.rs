//! Git remotes for agentfs (docs/remotes.md). Every tree-volume remote, a
//! remote-backed volume's home and each mirror alike, is reached through
//! the `git` program: [`program::GitProgram`] implements the ports of
//! `agentfs_contracts::remote` (`Remote`, `LineObjects`) over git's smart
//! HTTP(S), OpenSSH and local paths, and [`program::check`] is its verdict
//! on whether a configured remote can be bound. The recording engine
//! (`agentfs-core`) still pushes, fetches and authenticates through
//! libgit2, agentfs's own SSH transport and the fast-forward claim here
//! ([`remote_auth`], [`claim`], `ssh_transport`) until it is deleted.
//!
//! [`connection::check_rules`] holds the rules one remote's URL, credential
//! files and keys must meet, for both engines; [`connection::check`] adds
//! the recording engine's build features.

pub mod claim;
pub mod connection;
pub mod credentials;
pub mod failure;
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
