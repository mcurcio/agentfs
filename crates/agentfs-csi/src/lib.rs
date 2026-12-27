//! The agentfs CSI driver (docs/csi.md).
//!
//! One binary, `agentfs-csi`, runs in the node plugin DaemonSet on every
//! node, beside csi-provisioner in `--node-deployment` mode, and serves all
//! three CSI services on a Unix socket; with `--controller-only` it runs in
//! the controller Deployment beside external-attacher and serves the attach
//! step ([`attach`]). Every volume is a tree volume: a node-homed one on
//! one node's own disk, for good, one on a disk of its own, which follows
//! its pod ([`disk_holding`], [`node_disk`]), or a remote-backed one on its
//! home, a git remote, with a cache on its pod's node:
//!
//! - the controller ([`controller`]) makes a claim's tree volume on this
//!   node with `agentfs init` and answers this node's topology, or makes a
//!   remote-backed one on its home; DeleteVolume drains a node-homed
//!   volume through its host and keeps its directory;
//! - the attach step ([`attach`]) lets Kubernetes attach a volume to one
//!   node at a time, so a remote-backed volume's new pod starts after its
//!   old pod's leaving;
//! - the node plugin ([`node`], [`supervisor`]) runs one `agentfs host` per
//!   volume ([`launcher`]), drives it over its standard input
//!   ([`host_client`]), and opens each pod's view at the kubelet's target;
//! - on the chart's git server ([`server_home`]), each remote-backed volume
//!   has a repository and a login of its own: the server's admin service
//!   ([`server_admin`]) and setup ([`server_setup`]) run in its pod, and
//!   CreateVolume stores each login in a Secret ([`kube`]).

/// The CSI driver name (CSIDriver object, StorageClass provisioner).
pub const DRIVER_NAME: &str = "agentfs.mcurcio.github.io";

pub mod claim;
pub mod csi;
pub mod error;
pub mod layout;
pub mod params;
pub mod records;
pub mod remotes;

pub use error::Error;
pub mod attach;
pub mod bound_claim;
pub mod controller;
pub mod disk;
pub mod disk_api;
pub mod disk_holding;
pub mod disk_objects;
pub mod evict;
#[cfg(test)]
mod fake_cluster;
pub mod helper;
pub mod host_client;
pub mod hosts;
pub mod identity;
pub mod keeper;
pub mod keeper_client;
pub mod keeper_protocol;
pub mod kube;
pub mod launcher;
pub mod mounter;
pub mod node;
pub mod node_disk;
pub mod node_switch;
pub mod rollout;
pub mod server;
pub mod server_admin;
pub mod server_home;
pub mod server_setup;
pub mod server_watch;
pub mod supervisor;
pub mod volume;
pub mod volume_locks;
