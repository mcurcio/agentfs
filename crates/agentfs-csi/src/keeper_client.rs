//! The node plugin's end of the host keeper's socket
//! (docs/target-architecture/future/csi-hosts-pod.md): [`KeeperClient`], the
//! plugin's [`Hosts`]. It waits for the keeper's socket by an inotify event on
//! `<node-state>/run/` (the keeper renames its socket into place once it
//! listens), never by polling; reads the hello, refuses a keeper of another
//! release, and hands the supervisor the hosts running now. Starts are
//! requests on the connection, answered by id in any order; each host's exit
//! arrives as an event and is sent on that host's
//! [`crate::hosts::KeptHost::exited`]. A control connection to a host is a
//! connect to its socket.
//!
//! The keeper is a required dependency: when its connection ends, every host
//! has ended with it, and [`KeeperClient::lost`] resolves. The plugin then
//! exits, and its next start waits for the next keeper and opens every view
//! again, stacked over the stale mounts (crash-only: one path for every
//! recovery).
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

use tokio::net::UnixStream;

use crate::hosts::{HostSpec, Hosts, HostsError, HostsFuture, KeptHost};
use crate::keeper_protocol::Release;
use crate::layout::Layout;

/// Why [`KeeperClient::connect`] has no client.
#[derive(Debug, thiserror::Error)]
pub enum KeeperClientError {
    /// The run directory not watched or made, or the connect failed with
    /// something other than "not there yet".
    #[error("the host keeper's socket {what}: {source}")]
    Io {
        what: String,
        #[source]
        source: io::Error,
    },
    /// The keeper runs another release: the plugin drives only hosts of its
    /// own release. Permanent until one of the node's two pods is replaced.
    #[error(
        "the host keeper on this node runs release {keeper}, this plugin {plugin}: the node \
         plugin and the hosts pod run one release; delete the node's hosts pod (it cuts the \
         node's open files), or bring the node plugin back to the hosts pod's release"
    )]
    OtherRelease { keeper: String, plugin: String },
    /// The keeper wrote something that is no hello of any release.
    #[error("the host keeper wrote no hello: {0}")]
    Malformed(String),
}

/// The plugin's connection to its node's host keeper.
#[derive(Clone)]
pub struct KeeperClient {
    _private: (),
}

impl std::fmt::Debug for KeeperClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeeperClient").finish_non_exhaustive()
    }
}

impl KeeperClient {
    /// Waits until `layout`'s keeper socket answers (an inotify event on
    /// the run directory, then a connect), reads the hello and checks its
    /// release against `release` (this binary's). Returns the client and
    /// every host the keeper runs, each with its exit watched. The caller
    /// holds the node lock.
    ///
    /// # Errors
    ///
    /// [`KeeperClientError`].
    pub async fn connect(
        layout: &Layout,
        release: &Release,
    ) -> Result<(Self, Vec<KeptHost>), KeeperClientError> {
        todo!("slice S2")
    }

    /// Resolves once the keeper's connection has ended: every host is gone.
    /// `'static`, so the plugin's main selects on it beside the CSI server.
    #[allow(
        clippy::manual_async_fn,
        reason = "the skeleton's body; slice S2's captures the client's state and needs no allow"
    )]
    pub fn lost(&self) -> impl Future<Output = ()> + Send + 'static {
        async { todo!("slice S2") }
    }
}

impl Hosts for KeeperClient {
    fn start(&self, spec: HostSpec) -> HostsFuture<'_, Result<KeptHost, HostsError>> {
        todo!("slice S2")
    }

    fn connect(&self, host: &KeptHost) -> HostsFuture<'_, io::Result<UnixStream>> {
        todo!("slice S2")
    }
}
