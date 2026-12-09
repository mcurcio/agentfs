//! The node plugin's eviction watch (docs/target-architecture/future/remote-backed-rework.md,
//! "The cache on the node and the plugin"): a remote-backed volume's cache is
//! kept on a node after it settles, so a pod that comes back lays out only
//! the difference; it is evicted once the volume's PersistentVolume is gone.
//! The watch lists this driver's PersistentVolumes, then watches them from
//! the list's resource version (an event, never a timer), and runs `agentfs
//! evict` for each settled cache under `caches/` whose volume no
//! PersistentVolume names (its handle is the volume id). A cache that is not
//! settled is left: its host settles it, and the next event evicts it.
//!
//! The interface is frozen by milestone 2's interface commit; slice S8 writes
//! the bodies.
#![allow(
    dead_code,
    unused_variables,
    reason = "milestone 2's interface commit froze the interface; slice S8 writes the bodies"
)]

use std::collections::BTreeSet;
use std::path::PathBuf;

use agentfs_contracts::volume::VolumeId;

use crate::error::Error;
use crate::kube::Kube;
use crate::layout::Layout;

/// The caches of `cached` whose volume `live` does not name: what to evict.
/// Pure: the watch's one decision.
pub fn gone(cached: &BTreeSet<VolumeId>, live: &BTreeSet<VolumeId>) -> BTreeSet<VolumeId> {
    todo!()
}

/// The watch of one node plugin.
pub struct EvictWatch {
    layout: Layout,
    kube: Kube,
    /// The `agentfs` binary that runs each eviction.
    agentfs: PathBuf,
}

impl EvictWatch {
    pub fn new(layout: Layout, kube: Kube, agentfs: PathBuf) -> Self {
        Self {
            layout,
            kube,
            agentfs,
        }
    }

    /// Lists, evicts what is gone, then watches until the watch's stream
    /// ends, when it lists again.
    ///
    /// # Errors
    ///
    /// [`Error`]: the API server refused the list (its RBAC, say).
    pub async fn run(self) -> Result<(), Error> {
        todo!()
    }
}
