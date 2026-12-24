//! The driver's own reads through the Kubernetes client `agentfs_kube`
//! (docs/csi.md "Security"): the server's setup reading its own install's
//! login. Every call the driver makes goes through `agentfs_kube::Kube`:
//! a volume's login Secret probed (a dry-run create of it without its data)
//! and created by CreateVolume on the chart's git server, which never reads
//! one, the server's setup reading and publishing its own install's login
//! and publishing its CA, the node plugin's eviction watch listing and
//! watching PersistentVolumes (`crate::evict`), the node's switch to a new
//! release watching its two agentfs pods and their DaemonSets' revisions,
//! and deleting those pods (`crate::rollout`), CreateVolume reading the
//! claim it provisions once, for its uid and annotations
//! (`crate::controller::LiveClaims`), and the node plugin reading the
//! remote objects its classes name, each by its name, and watching those
//! its hosts use (`crate::remotes::LiveRemotes`). Every other call is
//! csi-provisioner's.

use std::collections::BTreeMap;

use agentfs_kube::{Kube, KubeError, data_of};

use crate::server_home::INSTALL_SECRET;

/// The data of the install's own login Secret ([`INSTALL_SECRET`]) in
/// `namespace`, decoded; none when it does not exist. The server's
/// setup reads it.
///
/// # Errors
///
/// [`KubeError`].
pub async fn install_secret_data(
    kube: &Kube,
    namespace: &str,
) -> Result<Option<BTreeMap<String, String>>, KubeError> {
    Ok(kube
        .get(&format!(
            "/api/v1/namespaces/{namespace}/secrets/{INSTALL_SECRET}"
        ))
        .await?
        .map(|secret| data_of(&secret, true)))
}
