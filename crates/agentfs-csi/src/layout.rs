//! Where the driver keeps things (docs/csi.md).
//!
//! ```text
//! <base>/                         --base-path: a directory on this node's own
//!                                 disk, never a network filesystem
//!   <handle>/                     a claim's volume directory (its id; a fork claim's PV name), 0700
//!     state/                      the tree state area (history in state/history.git)
//!     rules/exclude, rules/attributes  the claim's rules as composed (the
//!                                 SQLite lines first), written before
//!                                 every host start
//!     volume.config               the volume's own settings (its
//!                                 agentfs.patchRemote), written likewise
//!     csi.json                    the claim record (CreateVolume, or a static
//!                                 PV over a kept volume; a remote-backed
//!                                 claim's, written by NodePublish, is the
//!                                 directory's one file)
//!     csi.retained.json           the record once DeleteVolume kept the volume
//!                                 (a fork claim's directory holds only its
//!                                 csi.json: its fork is in its source's state)
//! <node-state>/                   --node-state: on the node, survives plugin restarts
//!   published/<handle>.json       the claim's published target
//!   locks/<id>, caches/<id>/      a remote-backed volume's cache, its host's
//!                                 `--cache` root (agentfs_engine::cache)
//!   disks/<pod uid>.json          the device a helper's mount of a volume's own
//!                                 disk is on (crate::node_disk)
//!   run/                          0700: the node lock, the host keeper's lock
//!                                 and socket, the hosts' control sockets
//!                                 (docs/csi.md)
//!   remotes/<name>/               0700: a remote's node-state copy, which
//!                                 the hosts read: its files (0600), then
//!                                 `config` (crate::remotes)
//!   checking/                     CreateVolume's scratch checks of remote
//!                                 objects' configs
//! ```

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use agentfs_contracts::name::is_safe_name;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LayoutError {
    #[error(
        "volume id {0:?} is not a valid agentfs-csi volume handle ([A-Za-z0-9][A-Za-z0-9._-]*, \
         no '..', no .lock suffix)"
    )]
    BadHandle(String),
    #[error("node id {0:?} is not a valid node name")]
    BadNode(String),
}

/// The driver's directories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// `--base-path`: the volumes.
    pub base: PathBuf,
    /// `--node-state`: the published records.
    pub node_state: PathBuf,
}

impl Layout {
    /// `<base>/<handle>`.
    pub fn volume_dir(&self, handle: &str) -> PathBuf {
        self.base.join(handle)
    }

    /// The volume's tree state area, `<base>/<handle>/state`.
    pub fn state(&self, handle: &str) -> PathBuf {
        self.volume_dir(handle).join("state")
    }

    /// The root of the remote-backed volumes' caches on this node, a home
    /// host's `--cache`: the node state, whose `caches/<id>/` is a cache
    /// and `locks/<id>` its lock (`agentfs_engine::cache::CacheDir`).
    pub fn cache_root(&self) -> &Path {
        &self.node_state
    }

    /// The claim record; the claim exists while it does.
    pub fn csi_json(&self, handle: &str) -> PathBuf {
        self.volume_dir(handle).join("csi.json")
    }

    /// The claim record once DeleteVolume kept the volume.
    pub fn retained_json(&self, handle: &str) -> PathBuf {
        self.volume_dir(handle).join("csi.retained.json")
    }

    /// The directory of the published records.
    pub fn published_dir(&self) -> PathBuf {
        self.node_state.join("published")
    }

    /// The claim's published target, `<node_state>/published/<handle>.json`.
    pub fn published(&self, handle: &str) -> PathBuf {
        self.published_dir().join(format!("{handle}.json"))
    }

    /// `<base>/<handle>/rules`: the claim's composed rule files,
    /// `exclude` and `attributes`, removed with the volume directory.
    pub fn rules_dir(&self, handle: &str) -> PathBuf {
        self.volume_dir(handle).join("rules")
    }

    /// `<base>/<handle>/volume.config`: the volume's own settings, its
    /// `agentfs.patchRemote`, included last.
    pub fn volume_settings(&self, handle: &str) -> PathBuf {
        self.volume_dir(handle).join("volume.config")
    }

    /// `<base>/<handle>/files-branch/<remote>.config`: the files branch the
    /// remote's object gives this volume's claim
    /// (`crate::remotes::FilesBranch`), included after the remotes' copies.
    pub fn files_branch(&self, handle: &str, remote: &str) -> PathBuf {
        self.volume_dir(handle)
            .join("files-branch")
            .join(format!("{remote}.config"))
    }

    /// `<base>/<handle>/files-branch.checking`: a files branch while it is
    /// checked.
    pub fn files_branch_scratch(&self, handle: &str) -> PathBuf {
        self.volume_dir(handle).join("files-branch.checking")
    }

    /// `<base>/<handle>/logins` (mode 0700): where the host of a volume on a
    /// disk of its own keeps its copies of its remotes' logins
    /// (`agentfs.loginDir`), so none is ever on that disk. Removed with the
    /// volume directory, when the disk leaves this node.
    pub fn disk_logins(&self, handle: &str) -> PathBuf {
        self.volume_dir(handle).join("logins")
    }

    /// `<node_state>/remotes/<name>`: the remote's node-state copy (mode
    /// 0700), which the hosts read (`crate::remotes::lay_out`).
    pub fn remote_copy(&self, remote: &str) -> PathBuf {
        self.node_state.join("remotes").join(remote)
    }

    /// The config of the remote's node-state copy, which a volume's
    /// settings include.
    pub fn remote_config(&self, remote: &str) -> PathBuf {
        self.remote_copy(remote).join(crate::remotes::CONFIG_KEY)
    }

    /// `<node_state>/creating`: CreateVolume's scratch state areas of
    /// remote-backed volumes, each removed after its call and every one at
    /// the plugin's start.
    pub fn creating_dir(&self) -> PathBuf {
        self.node_state.join("creating")
    }

    /// `<node_state>/checking`: where CreateVolume writes a remote's config
    /// to check it, each file removed after, and every one at the plugin's
    /// start.
    pub fn checking_dir(&self) -> PathBuf {
        self.node_state.join("checking")
    }

    /// `<node_state>/disks`: which device each helper's mount is on
    /// ([`crate::node_disk`]).
    pub fn disks_dir(&self) -> PathBuf {
        self.node_state.join("disks")
    }

    /// The directory of the logins of volumes on the chart's git server
    /// (mode 0700): never under the base path, which a view's state is in.
    pub fn logins_dir(&self) -> PathBuf {
        self.node_state.join("logins")
    }

    /// A volume's login on the chart's git server,
    /// `<node_state>/logins/<handle>` (mode 0600), as NodePublish last
    /// brought it.
    pub fn login(&self, handle: &str) -> PathBuf {
        self.logins_dir().join(handle)
    }

    /// `<node_state>/run`, mode 0700, root's: the node lock, the host
    /// keeper's lock and socket, and the hosts' control sockets. Never
    /// under a mount (docs/csi.md).
    pub fn run_dir(&self) -> PathBuf {
        self.node_state.join("run")
    }

    /// `<node_state>/run/hosts`: the hosts' control sockets, cleared by
    /// each new host keeper.
    pub fn hosts_dir(&self) -> PathBuf {
        self.run_dir().join("hosts")
    }

    /// `<node_state>/run/hosts/<generation>.sock`: a host's control socket,
    /// bound by its starter before the host is spawned.
    pub fn host_socket(&self, generation: crate::hosts::Generation) -> PathBuf {
        self.hosts_dir().join(format!("{}.sock", generation.0))
    }

    /// `<node_state>/run/supervisor.lock`: the node lock. Only its holder
    /// starts hosts or talks to them.
    pub fn supervisor_lock(&self) -> PathBuf {
        self.run_dir().join("supervisor.lock")
    }

    /// `<node_state>/run/keeper.lock`: one host keeper per node.
    pub fn keeper_lock(&self) -> PathBuf {
        self.run_dir().join("keeper.lock")
    }

    /// `<node_state>/run/keeper.sock`: the host keeper's socket, renamed
    /// into place only once it listens.
    pub fn keeper_socket(&self) -> PathBuf {
        self.run_dir().join("keeper.sock")
    }

    /// The settings a volume on the chart's git server includes first,
    /// `<node_state>/homes/<handle>.config`: its remote, login and CA.
    pub fn home_settings(&self, handle: &str) -> PathBuf {
        self.node_state
            .join("homes")
            .join(format!("{handle}.config"))
    }
}

/// A volume handle is a directory name and an agentfs name component.
pub fn validate_handle(handle: &str) -> Result<(), LayoutError> {
    if is_safe_name(handle) {
        Ok(())
    } else {
        Err(LayoutError::BadHandle(handle.to_owned()))
    }
}

/// A node id names a topology segment.
pub fn validate_node(node: &str) -> Result<(), LayoutError> {
    if is_safe_name(node) {
        Ok(())
    } else {
        Err(LayoutError::BadNode(node.to_owned()))
    }
}

/// The first 16 hex digits of the SHA-256 of `target`: a short, stable
/// name for a kubelet target path.
pub fn target_key(target: &Path) -> String {
    let digest = Sha256::digest(target.as_os_str().as_encoded_bytes());
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_are_safe_directory_names() {
        for good in ["pvc-0b1c", "sanity-node-full-1-ABC", "a.b_c"] {
            validate_handle(good).unwrap();
        }
        for bad in [
            "", "a/b", "..", "a..b", ".nodes", "x.lock", "-x", "a b", "a.",
        ] {
            assert!(validate_handle(bad).is_err(), "{bad:?}");
        }
        validate_node("kind-control-plane").unwrap();
        assert!(validate_node("../x").is_err());
    }

    #[test]
    fn target_keys_are_stable_and_short() {
        let a = target_key(Path::new("/var/lib/kubelet/pods/1/volumes/x/mount"));
        let b = target_key(Path::new("/var/lib/kubelet/pods/2/volumes/x/mount"));
        assert_eq!(a.len(), 16);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
        assert_eq!(
            a,
            target_key(Path::new("/var/lib/kubelet/pods/1/volumes/x/mount"))
        );
    }

    #[test]
    fn paths() {
        let l = Layout {
            base: "/b".into(),
            node_state: "/n".into(),
        };
        assert_eq!(l.volume_dir("v"), Path::new("/b/v"));
        assert_eq!(l.state("v"), Path::new("/b/v/state"));
        assert_eq!(l.csi_json("v"), Path::new("/b/v/csi.json"));
        assert_eq!(l.retained_json("v"), Path::new("/b/v/csi.retained.json"));
        assert_eq!(l.published("v"), Path::new("/n/published/v.json"));
        assert_eq!(l.cache_root(), Path::new("/n"));
        assert_eq!(l.rules_dir("h"), Path::new("/b/h/rules"));
        assert_eq!(l.volume_settings("h"), Path::new("/b/h/volume.config"));
        assert_eq!(l.disk_logins("h"), Path::new("/b/h/logins"));
        assert_eq!(l.login("v"), Path::new("/n/logins/v"));
        assert_eq!(l.home_settings("v"), Path::new("/n/homes/v.config"));
        assert_eq!(l.run_dir(), Path::new("/n/run"));
        assert_eq!(
            l.host_socket(crate::hosts::Generation(7)),
            Path::new("/n/run/hosts/7.sock")
        );
        assert_eq!(l.supervisor_lock(), Path::new("/n/run/supervisor.lock"));
        assert_eq!(l.keeper_lock(), Path::new("/n/run/keeper.lock"));
        assert_eq!(l.keeper_socket(), Path::new("/n/run/keeper.sock"));
    }
}
