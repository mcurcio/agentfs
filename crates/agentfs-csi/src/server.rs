//! Serving the CSI services on a Unix socket.

use std::fs;
use std::future::Future;
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};

use agentfs_os::listening_socket::{AsyncListener, Listener, Stopper};

use crate::attach::AttachService;
use crate::controller::ControllerService;
use crate::csi::v1::controller_server::{Controller, ControllerServer};
use crate::csi::v1::identity_server::IdentityServer;
use crate::csi::v1::node_server::{Node, NodeServer};
use crate::identity::IdentityService;
use crate::node::NodeService;

#[derive(Debug, thiserror::Error)]
pub enum EndpointError {
    #[error("endpoint {0:?} is not a Unix socket (unix:///path/to/csi.sock)")]
    NotUnix(String),
}

#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("{what} {}: {source}", path.display())]
    Io {
        what: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    #[error("serving gRPC: {0}")]
    Transport(#[from] tonic::transport::Error),
}

/// `unix:///csi/csi.sock`, `unix:/csi/csi.sock` or `/csi/csi.sock`.
pub fn parse_endpoint(endpoint: &str) -> Result<PathBuf, EndpointError> {
    let path = endpoint
        .strip_prefix("unix://")
        .or_else(|| endpoint.strip_prefix("unix:"))
        .unwrap_or(endpoint);
    if path.starts_with('/') && path.len() > 1 {
        Ok(PathBuf::from(path))
    } else {
        Err(EndpointError::NotUnix(endpoint.to_owned()))
    }
}

/// A socket that is listening and not yet served. Dropping it
/// stops the listener, so a connect is refused, and leaves the file behind.
pub struct BoundSocket {
    path: PathBuf,
    listener: AsyncListener,
    stopper: Stopper,
}

/// Binds `socket`, replacing a stale one, with mode 0660. When this returns
/// the socket is listening: a connect succeeds and queues until
/// [`BoundSocket::serve`] takes it, so the return is the readiness to wait
/// on, not the path's existence. Must run inside a tokio
/// runtime.
pub fn bind(socket: &Path) -> Result<BoundSocket, ServerError> {
    let io_err = |what, source| ServerError::Io {
        what,
        path: socket.to_path_buf(),
        source,
    };
    if let Some(dir) = socket.parent() {
        fs::create_dir_all(dir).map_err(|e| io_err("creating the directory of", e))?;
    }
    match fs::symlink_metadata(socket) {
        Ok(m) if m.file_type().is_socket() => {
            fs::remove_file(socket).map_err(|e| io_err("removing the stale socket", e))?;
        }
        Ok(_) => {
            return Err(io_err(
                "refusing to replace",
                io::Error::new(io::ErrorKind::AlreadyExists, "not a socket"),
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_err("inspecting", e)),
    }
    let listener = Listener::bind(socket)
        .and_then(Listener::into_async)
        .map_err(|e| io_err("binding", e))?;
    let stopper = listener.stopper().map_err(|e| io_err("binding", e))?;
    fs::set_permissions(socket, fs::Permissions::from_mode(0o660))
        .map_err(|e| io_err("setting the mode of", e))?;
    Ok(BoundSocket {
        path: socket.to_path_buf(),
        listener,
        stopper,
    })
}

impl BoundSocket {
    /// Serves Identity, Controller and Node (every node plugin serves all
    /// three) until `shutdown` completes; then stops accepting calls,
    /// lets running ones finish, and removes the socket.
    pub async fn serve<N: Node>(
        self,
        identity: IdentityService,
        controller: ControllerService,
        node: N,
        shutdown: impl Future<Output = ()>,
    ) -> Result<(), ServerError> {
        self.serve_services(identity, controller, Some(node), shutdown)
            .await
    }

    /// Serves Identity and the attach step's Controller service, and no
    /// Node service: the controller Deployment, beside external-attacher
    /// (`agentfs-csi --controller-only`).
    pub async fn serve_attach(
        self,
        identity: IdentityService,
        attach: AttachService,
        shutdown: impl Future<Output = ()>,
    ) -> Result<(), ServerError> {
        self.serve_services(identity, attach, None::<NodeService>, shutdown)
            .await
    }

    async fn serve_services<C: Controller, N: Node>(
        self,
        identity: IdentityService,
        controller: C,
        node: Option<N>,
        shutdown: impl Future<Output = ()>,
    ) -> Result<(), ServerError> {
        let Self {
            path,
            listener,
            stopper,
        } = self;
        // Stops the listener once `shutdown` completes: tonic keeps its
        // incoming stream while calls finish, and a connect then must be
        // refused, not left unanswered (`agentfs_os::listening_socket`).
        let shutdown = async move {
            shutdown.await;
            let _ = stopper.stop();
        };
        let result = tonic::transport::Server::builder()
            .add_service(IdentityServer::new(identity))
            .add_service(ControllerServer::new(controller))
            .add_optional_service(node.map(NodeServer::new))
            .serve_with_incoming_shutdown(listener, shutdown)
            .await;
        let _ = fs::remove_file(&path);
        result.map_err(ServerError::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints() {
        for (s, p) in [
            ("unix:///csi/csi.sock", "/csi/csi.sock"),
            ("unix:/csi/csi.sock", "/csi/csi.sock"),
            ("/csi/csi.sock", "/csi/csi.sock"),
        ] {
            assert_eq!(parse_endpoint(s).unwrap(), Path::new(p));
        }
        for bad in ["tcp://127.0.0.1:10000", "unix://", "csi.sock", ""] {
            assert!(parse_endpoint(bad).is_err(), "{bad}");
        }
    }
}
