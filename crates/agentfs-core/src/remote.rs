//! The recording engine's git remotes over libgit2 (docs/remotes.md): its
//! smart HTTP(S) and local transports, agentfs's own SSH transport on russh
//! (`ssh`, the `ssh` feature), each push's credentials and host-key checks
//! ([`auth`]), the branch rule's fast-forward claim ([`claim`]), a failed
//! push's kind ([`failure`]), libgit2's proxy options ([`proxy`]) and a
//! push's stop at shutdown as libgit2 reads it ([`stop`]).
//!
//! What the tree volumes' remotes share with these (each remote's rules,
//! credential and known_hosts files, proxies, URL redaction, the stop
//! itself) is `agentfs_transport`. This module stays until the recording
//! engine is deleted.

pub mod auth;
pub mod claim;
pub mod failure;
pub mod proxy;
#[cfg(feature = "ssh")]
pub mod ssh;
pub mod stop;

/// Whether this build pushes to `https://` remotes and LFS endpoints (core's
/// `https` feature, which cargo unifies across a build).
pub const HTTPS: bool = cfg!(feature = "https");

/// Whether this build pushes to `ssh://` and scp-like remotes (core's `ssh`
/// feature).
pub const SSH: bool = cfg!(feature = "ssh");

/// The process's git setup for remotes, done once before any remote is
/// used: [`agentfs_git::init`], then, with the `ssh` feature, the SSH
/// transport (`ssh::register`). The transport is registered inside this
/// `Once`, so no call returns before it is, and every caller that opens a
/// remote calls this first. Idempotent.
pub fn init() {
    agentfs_git::init();
    #[cfg(feature = "ssh")]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(ssh::register);
    }
}
