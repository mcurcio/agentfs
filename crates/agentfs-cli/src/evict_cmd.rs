//! `agentfs evict --cache ROOT --volume-id UUID`: a settled cache of a
//! remote-backed volume removed from this node, its phase record last
//! (docs/target-architecture/future/remote-backed-rework.md, "The cache on the
//! node and the plugin"). The node plugin runs it once the volume's
//! PersistentVolume is gone. A composition root of its own: it takes the
//! cache's lock (exit 75 while a host holds it) and calls
//! `agentfs_service::evict`; a cache that is not settled is refused (exit 1,
//! the cache left as it is); no cache is exit 0.

use std::path::Path;
use std::process::ExitCode;

use agentfs_contracts::name::Label;
use agentfs_contracts::volume::VolumeId;
use agentfs_engine::cache::CacheDir;
use agentfs_service::Evicted;
use anyhow::{Context as _, Result, bail};

/// The node an eviction's record is stamped with when `--node` names none.
const NO_NODE: &str = "unnamed-node";

/// `agentfs evict`'s flags.
#[derive(clap::Args)]
pub(crate) struct EvictArgs {
    /// The node plugin's node state directory, an absolute path:
    /// `caches/<id>/` is the cache, `locks/<id>` its lock.
    #[arg(long, value_name = "ROOT")]
    pub(crate) cache: std::path::PathBuf,
    /// The remote-backed volume's id, its PersistentVolume's handle.
    #[arg(long, value_name = "UUID")]
    pub(crate) volume_id: VolumeId,
    /// The node the record's last stamp names.
    #[arg(long, env = "AGENTFS_NODE", value_name = "NAME", default_value = "")]
    pub(crate) node: String,
}

/// The command: the cache of `volume` under `cache` evicted.
pub(crate) fn evict(cache: &Path, volume: VolumeId, node: &str) -> Result<ExitCode> {
    if !cache.is_absolute() {
        bail!("{}: give an absolute path", cache.display());
    }
    let node =
        Label::parse(if node.is_empty() { NO_NODE } else { node }).context("reading --node")?;
    let dir = CacheDir::at(cache, volume, node);
    let Some(lock) = dir.try_lock()? else {
        eprintln!(
            "error: a host holds the cache of volume {} under {}: it is not evicted while it \
             runs",
            volume.0,
            cache.display()
        );
        return Ok(crate::launcher::busy());
    };
    match agentfs_service::evict(&dir, lock)
        .with_context(|| format!("evicting the cache of volume {}", volume.0))?
    {
        Evicted::Removed => {
            println!("evicted {}", volume.0);
            Ok(ExitCode::SUCCESS)
        }
        Evicted::Absent => {
            println!("absent {}", volume.0);
            Ok(ExitCode::SUCCESS)
        }
        Evicted::NotSettled(phase) => {
            eprintln!(
                "error: the cache of volume {} is not settled ({phase:?}): it may hold what its \
                 home lacks, and is left as it is",
                volume.0
            );
            Ok(ExitCode::FAILURE)
        }
    }
}
