//! The Replication domain (docs/remotes.md): what one attempt sends a remote
//! of a volume's record, and how it judges what the remote answers. Pure,
//! over the `Remote` port in `agentfs_contracts::replication`; the transport
//! (`agentfs-transport`) talks to the remote, and the service runs one
//! mirror per remote on its own thread.
#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod mirror;

pub use mirror::Mirror;
