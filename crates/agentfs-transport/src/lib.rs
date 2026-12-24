//! Git remotes for agentfs (docs/remotes.md). Every tree-volume remote, a
//! remote-backed volume's home and each mirror alike, is reached through
//! the `git` program: [`program::GitProgram`] implements the ports of
//! `agentfs_contracts::remote` (`Remote`, `LineObjects`) over git's smart
//! HTTP(S), OpenSSH and local paths, and [`program::check`] is its verdict
//! on whether a configured remote can be bound.
//!
//! What both engines share is here too, with no libgit2: the rules one
//! remote's URL, credential files and keys must meet
//! ([`connection::check_rules`]), the credential and known_hosts files,
//! proxies, URL redaction and the push stop at shutdown. The recording
//! engine's libgit2 transports, its SSH transport and the fast-forward
//! claim are `agentfs_core::remote`. A producer's push to a volume's inbox
//! (numbering, leases, `--replace` and `--skip`) is [`inbox`], free of the
//! volume's layout.

pub mod connection;
pub mod credentials;
pub mod failure;
pub mod inbox;
pub mod known_hosts;
pub mod program;
pub mod proxy;
pub mod ref_watch;
pub mod remote_url;
pub mod stop;
pub(crate) mod watched;
