//! The host keeper, `agentfs-csi hosts` (docs/target-architecture/future/csi-hosts-pod.md):
//! the one process of the hosts pod, which starts and parents every
//! volume's `agentfs host` on its node and reports their exits, so a
//! restart of the node plugin leaves every host, and every file a pod holds
//! open through one, as it was. The long-lived side is kept small: it holds
//! no node record, no Kubernetes API token and no CSI concept; the
//! supervisor in the plugin decides every start and stop.
//!
//! At start it takes `<node-state>/run/keeper.lock` (waiting while an older
//! keeper of the node lives), clears the dead hosts' sockets
//! ([`crate::hosts::SpawnedHosts::new`]), binds its socket under a
//! temporary name and renames it to `run/keeper.sock` once it listens, so a
//! supervisor that sees the name can connect. It serves one connection at a
//! time ([`crate::keeper_protocol`]). On SIGTERM (its pod deleted) it starts
//! nothing more, sends SIGTERM to every host (each drains, or exits 3 with
//! its views left stale for the next host to stack over) and exits 0 once
//! every host has exited. Each host gets SIGTERM should the keeper die
//! first (`PR_SET_PDEATHSIG`): a host never outlives its hosts pod.
//!
//! The interface is frozen by the hosts pod's interface commit; slice S2
//! writes the bodies.
#![allow(
    dead_code,
    unused_variables,
    reason = "the hosts pod's interface commit froze the interface; slice S2 writes the bodies"
)]

use std::future::Future;
use std::io;
use std::sync::Arc;

use crate::launcher::{Launcher, PluginIdentity};
use crate::layout::Layout;

/// What the keeper runs with.
pub struct KeeperConfig {
    /// The node's paths: the same `--base-path`, `--node-state` and
    /// `--profiles-dir` as the node plugin's.
    pub layout: Layout,
    /// The hosts pod's own name, namespace and node: every host's
    /// `--namespace`, `--pod` and `--node`.
    pub identity: PluginIdentity,
    /// How hosts are spawned (`crate::launcher::AgentfsLauncher`).
    pub launcher: Arc<dyn Launcher>,
}

impl std::fmt::Debug for KeeperConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeeperConfig")
            .field("layout", &self.layout)
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

/// Why the keeper stopped before it served, or while it did.
#[derive(Debug, thiserror::Error)]
pub enum KeeperError {
    /// The run directory, the lock or the socket.
    #[error("{what}: {source}")]
    Io {
        what: String,
        #[source]
        source: io::Error,
    },
}

/// Runs the keeper until `shutdown` resolves (SIGTERM or SIGINT), then
/// stops every host and returns once each has exited.
///
/// # Errors
///
/// [`KeeperError::Io`]: the run directory, the lock or the socket.
pub async fn serve(
    config: KeeperConfig,
    shutdown: impl Future<Output = ()> + Send,
) -> Result<(), KeeperError> {
    todo!("slice S2")
}
