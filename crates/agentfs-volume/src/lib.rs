//! The Volume domain (docs/trees.md, "Volume lifecycle"): a volume's
//! identity check at every start (`ensure`), its lifecycle and the release
//! verdict, and the phase of a remote-backed volume's cache on one node
//! (`phase`, docs/remotes.md, "Homes"). Pure: the state area, rows and facts are reached through the ports
//! in `agentfs_contracts::ports`, and `decide_ensure` and `decide` take facts
//! and answer decisions.
#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod ensure;
pub mod phase;
pub mod release;
mod service;

pub use service::VolumeService;
