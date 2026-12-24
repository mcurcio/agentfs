//! The node plugin's eviction watch (docs/csi.md): a remote-backed volume's cache is
//! kept on a node after it settles, so a pod that comes back lays out only
//! the difference; it is evicted once the volume's PersistentVolume is gone.
//! The watch lists this driver's PersistentVolumes, then watches them from
//! the list's resource version (an event, never a timer), and runs `agentfs
//! evict` for each settled cache under `caches/` whose volume no
//! PersistentVolume names (its handle is the volume id). A cache that is not
//! settled is left: its host settles it, and the next event evicts it.

use std::collections::BTreeSet;
use std::path::PathBuf;

use agentfs_contracts::volume::VolumeId;
use serde_json::Value;
use tokio_stream::StreamExt as _;

use crate::DRIVER_NAME;
use crate::error::Error;
use crate::layout::Layout;
use agentfs_kube::{Kube, WatchEvent};

/// The PersistentVolumes, cluster-wide.
const PVS: &str = "/api/v1/persistentvolumes";

/// `agentfs evict`'s exit status while a host holds the cache.
const HELD: i32 = 75;

/// The caches of `cached` whose volume `live` does not name: what to evict.
/// Pure: the watch's one decision.
pub fn gone(cached: &BTreeSet<VolumeId>, live: &BTreeSet<VolumeId>) -> BTreeSet<VolumeId> {
    cached.difference(live).copied().collect()
}

/// The volume id a PersistentVolume of this driver names (its handle); none
/// for another driver's, or a handle that is no volume id.
fn volume_of(pv: &Value) -> Option<VolumeId> {
    let csi = pv.get("spec")?.get("csi")?;
    if csi.get("driver")?.as_str()? != DRIVER_NAME {
        return None;
    }
    csi.get("volumeHandle")?.as_str()?.parse().ok()
}

/// Whether the watch goes on after an event, or lists again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Watching {
    On,
    /// The version is gone, or the watch failed: list again.
    Relist,
}

/// One watch event followed: the volumes `live` names and the `version` to
/// watch from, as the event leaves them. Pure: the watch's other decision.
fn follow(
    live: &mut BTreeSet<VolumeId>,
    version: &mut String,
    event: Result<WatchEvent, agentfs_kube::KubeError>,
) -> Watching {
    let pv = match event {
        Ok(WatchEvent::Added(pv) | WatchEvent::Modified(pv)) => {
            live.extend(volume_of(&pv));
            pv
        }
        Ok(WatchEvent::Deleted(pv)) => {
            if let Some(id) = volume_of(&pv) {
                live.remove(&id);
            }
            pv
        }
        Ok(WatchEvent::Gone) => return Watching::Relist,
        Err(e) => {
            eprintln!("the eviction watch: {e}; listing again");
            return Watching::Relist;
        }
    };
    if let Some(at) = version_of(&pv) {
        *version = at;
    }
    Watching::On
}

/// The resource version an object carries.
fn version_of(object: &Value) -> Option<String> {
    Some(
        object
            .get("metadata")?
            .get("resourceVersion")?
            .as_str()?
            .to_owned(),
    )
}

/// The watch of one node plugin.
pub struct EvictWatch {
    layout: Layout,
    kube: Kube,
    /// The `agentfs` binary that runs each eviction.
    agentfs: PathBuf,
    /// The node an eviction's record names (`--node`).
    node: Option<String>,
}

impl EvictWatch {
    pub fn new(layout: Layout, kube: Kube, agentfs: PathBuf) -> Self {
        Self {
            layout,
            kube,
            agentfs,
            node: None,
        }
    }

    /// Each eviction's record names `node`.
    #[must_use]
    pub fn with_node(mut self, node: impl Into<String>) -> Self {
        self.node = Some(node.into());
        self
    }

    /// Lists, evicts what is gone, then watches until the watch's stream
    /// ends, when it lists again.
    ///
    /// # Errors
    ///
    /// [`Error`]: the API server refused the list (its RBAC, say).
    pub async fn run(self) -> Result<(), Error> {
        let unavailable = |e: agentfs_kube::KubeError| Error::Unavailable(e.to_string());
        loop {
            let (items, mut version) = self.kube.list(PVS).await.map_err(unavailable)?;
            let mut live: BTreeSet<VolumeId> = items.iter().filter_map(volume_of).collect();
            self.evict(&live).await;
            loop {
                let mut events =
                    Box::pin(self.kube.watch(PVS, &version).await.map_err(unavailable)?);
                let mut watching = Watching::On;
                while watching == Watching::On
                    && let Some(event) = events.next().await
                {
                    watching = follow(&mut live, &mut version, event);
                }
                if watching == Watching::Relist {
                    break;
                }
                self.evict(&live).await;
            }
        }
    }

    /// `agentfs evict` run for each cache on this node no live volume
    /// names, one at a time; its answer logged.
    async fn evict(&self, live: &BTreeSet<VolumeId>) {
        let cached: BTreeSet<VolumeId> = crate::supervisor::cache_ids(&self.layout)
            .into_iter()
            .collect();
        for id in gone(&cached, live) {
            let mut cmd = tokio::process::Command::new(&self.agentfs);
            cmd.arg("evict")
                .arg("--cache")
                .arg(self.layout.cache_root())
                .arg("--volume-id")
                .arg(id.0.hyphenated().to_string())
                .stdin(std::process::Stdio::null());
            if let Some(node) = &self.node {
                cmd.arg("--node").arg(node);
            }
            let id = id.0;
            match cmd.output().await {
                Ok(out) if out.status.success() => {
                    eprintln!("volume {id} is gone: its cache on this node is evicted");
                }
                Ok(out) if out.status.code() == Some(HELD) => eprintln!(
                    "volume {id} is gone, but a host holds its cache: it is evicted once the \
                     host ends"
                ),
                Ok(out) => eprintln!(
                    "volume {id} is gone, but its cache is not evicted ({}): {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
                Err(e) => eprintln!(
                    "volume {id} is gone, but {} did not run: {e}",
                    self.agentfs.display()
                ),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn id(n: u8) -> VolumeId {
        VolumeId(uuid::Uuid::from_bytes([n; 16]))
    }

    /// Only a cache no live volume names is evicted. Mutation: evict every
    /// cache (answer `cached`) → red.
    #[test]
    fn gone_is_what_no_volume_names() {
        let cached = BTreeSet::from([id(1), id(2), id(3)]);
        let live = BTreeSet::from([id(2), id(4)]);
        assert_eq!(gone(&cached, &live), BTreeSet::from([id(1), id(3)]));
        assert!(gone(&cached, &cached).is_empty());
        assert!(gone(&BTreeSet::new(), &live).is_empty());
    }

    /// An added volume is live, a deleted one is not, and the watch goes on
    /// from the last event's version; a gone version or a failure lists
    /// again. Mutation: ignore a deletion → red.
    #[test]
    fn a_deleted_volume_is_no_longer_live() {
        let pv = |n: u8, version: &str| {
            json!({"metadata": {"resourceVersion": version},
                   "spec": {"csi": {"driver": DRIVER_NAME,
                                    "volumeHandle": id(n).0.hyphenated().to_string()}}})
        };
        let mut live = BTreeSet::from([id(1)]);
        let mut version = "1".to_owned();
        let added = follow(&mut live, &mut version, Ok(WatchEvent::Added(pv(2, "2"))));
        assert_eq!(added, Watching::On);
        assert_eq!(live, BTreeSet::from([id(1), id(2)]));
        let deleted = follow(&mut live, &mut version, Ok(WatchEvent::Deleted(pv(1, "3"))));
        assert_eq!(deleted, Watching::On);
        assert_eq!(live, BTreeSet::from([id(2)]));
        assert_eq!(version, "3");
        assert_eq!(
            follow(&mut live, &mut version, Ok(WatchEvent::Gone)),
            Watching::Relist
        );
        assert_eq!(
            follow(
                &mut live,
                &mut version,
                Err(agentfs_kube::KubeError::Unreached("down".into()))
            ),
            Watching::Relist
        );
        assert_eq!(version, "3");
    }

    /// A PersistentVolume names a volume by its handle, and only this
    /// driver's do.
    #[test]
    fn a_volume_is_named_by_this_drivers_handle() {
        let pv = |driver: &str, handle: &str| {
            json!({"metadata": {"resourceVersion": "7"},
                   "spec": {"csi": {"driver": driver, "volumeHandle": handle}}})
        };
        let handle = id(1).0.hyphenated().to_string();
        assert_eq!(volume_of(&pv(DRIVER_NAME, &handle)), Some(id(1)));
        assert_eq!(volume_of(&pv("other.example.com", &handle)), None);
        assert_eq!(volume_of(&pv(DRIVER_NAME, "pvc-1")), None);
        assert_eq!(volume_of(&json!({"spec": {}})), None);
        assert_eq!(version_of(&pv(DRIVER_NAME, &handle)).as_deref(), Some("7"));
    }
}
