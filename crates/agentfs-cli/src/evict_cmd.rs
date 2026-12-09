//! `agentfs evict --cache ROOT --volume-id UUID`: a settled cache of a
//! remote-backed volume removed from this node, its phase record last
//! (docs/target-architecture/future/remote-backed-rework.md, "The cache on the
//! node and the plugin"). The node plugin runs it once the volume's
//! PersistentVolume is gone. A composition root of its own: it takes the
//! cache's lock (exit 75 while a host holds it) and calls
//! `agentfs_service::evict`; a cache that is not settled is refused (exit 1,
//! the cache left as it is); no cache is exit 0.
//!
//! The interface is frozen by milestone 2's interface commit; slice S8 writes
//! the body and its subcommand.
#![allow(
    dead_code,
    unused_variables,
    reason = "milestone 2's interface commit froze the interface; slice S8 writes the body"
)]

use std::path::Path;
use std::process::ExitCode;

use agentfs_contracts::volume::VolumeId;

/// The command: the cache of `volume` under `cache` evicted.
pub(crate) fn evict(cache: &Path, volume: VolumeId) -> anyhow::Result<ExitCode> {
    todo!()
}
