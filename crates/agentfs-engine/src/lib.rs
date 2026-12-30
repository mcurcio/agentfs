//! The tree engine of agentfs: a tree view's one actor over its journal,
//! history and rows ([`tree_actor`]), the git store it writes
//! ([`tree_git`]), the refs a remote's mirror carries ([`built_refs`]), sessions and the store adapters of the Clients and Trees
//! domains ([`session`], [`store`]), the volume's state area
//! ([`state_area`]), the operator's settings ([`operator_settings`]), its
//! OpenTelemetry instruments ([`telemetry`]), and for integrators the
//! volume's inbox ([`inbox`]) and the history layout a patch is written in
//! ([`layout`]). It is the sibling of the
//! recording engine (`agentfs-core`): neither depends on the other, and the
//! ranks refuse an edge between them (docs/architecture.md). See
//! docs/library/engine.md.

mod at_once;
pub mod built_refs;
pub mod cache;
pub mod inbox;
pub mod layout;
pub mod operator_settings;
pub mod patch_store;
pub mod plain;
pub mod session;
pub mod state_area;
pub mod store;
pub mod telemetry;
pub mod tree_actor;
pub mod tree_git;
