//! agentfs's shared kernel and contracts (docs/target-architecture/system.md):
//! the values every domain shares, the capabilities and their minter, each
//! domain's trait, error and events, and the ports their adapters implement.
//! No I/O: the domain crates (`agentfs-volume`, `agentfs-clients`,
//! `agentfs-trees`, `agentfs-replication`) and the adapters in
//! `agentfs-engine` and `agentfs-transport` depend on it, and it depends on
//! no other agentfs crate.

pub mod apply;
pub mod audit;
pub mod bridge;
pub mod caps;
pub mod clients;
pub mod forms;
pub mod host;
pub mod identity;
pub mod meta;
pub mod name;
pub mod patches;
pub mod paths;
pub mod phase;
pub mod pod;
pub mod ports;
pub mod remote;
pub mod replication;
pub mod settings;
pub mod tree;
pub mod trees;
pub mod units;
pub mod views;
pub mod volume;

pub use tree::{ForkId, NotATree, TreeId};
