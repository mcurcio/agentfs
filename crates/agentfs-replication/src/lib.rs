//! The Replication domain (docs/remotes.md): when a volume's carried refs
//! are due at a remote, what one attempt sends, and how it judges what the
//! remote answers. Pure, over the `Remote` port in
//! `agentfs_contracts::replication`; the transport (`agentfs-transport`)
//! talks to the remote, and the service runs one mirror per remote on its
//! own thread, which only waits and offers.
#![cfg_attr(not(test), no_std)]

extern crate alloc;

mod mirror;

pub use mirror::{Mirror, Offered, Wait, Woke, settles};
