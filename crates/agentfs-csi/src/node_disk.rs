//! The node plugin's side of a volume's own disk (docs/csi.md): it claims
//! the disk when the volume is made, finds where the kubelet mounted it,
//! and takes the hold off a helper once this node's kernel no longer uses
//! the disk. It can ask nothing about another node.
//!
//! What a mount is on is written down before a host opens it (one file a
//! helper under `<node-state>/disks/`), because once the mount is gone
//! nothing else says which device to ask about. A helper without that file
//! never had a host.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentfs_os::block_device::{BlockDevice, DeviceError};
use agentfs_os::fsutil::write_json_atomic;
use agentfs_os::mountinfo::{self, MountEntry};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::time::Instant;

use crate::DRIVER_NAME;
use crate::disk::NodeName;
use crate::disk_holding::{lift_hold, tell};
use crate::disk_objects::{
    self as objects, ClaimRef, HELPER_LABEL, MADE_ANNOTATION, Paths, SELECTED_NODE_ANNOTATION,
    VOLUME_LABEL, annotation,
};
use crate::error::Error;
use crate::helper;
use crate::kube::{Api, KubeError};
use crate::layout::Layout;

/// How long CreateVolume waits for the disk; the provisioner asks again.
const MAKE_LIMIT: Duration = Duration::from_secs(120);
/// How long one question to the kernel may take before the next round
/// leaves it behind.
const ASK_LIMIT: Duration = Duration::from_secs(10);
/// The first and the longest pause while a disk stays in use.
const BUSY_FIRST: Duration = Duration::from_millis(500);
const BUSY_MOST: Duration = Duration::from_secs(30);
/// Rounds a disk stays in use before the claim is told who keeps it.
const TOLD_AFTER: u32 = 6;
/// The reason of that event.
pub const IN_USE_REASON: &str = "DiskStillInUse";

/// One mount of a disk: the helper's pod it was made for, and the boot of
/// the node. A host that did not end cleanly spends it (docs/csi.md).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MountUse {
    pub helper: String,
    pub boot: String,
}

/// A volume's disk on this node, now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskHere {
    /// Where it is mounted.
    pub dir: PathBuf,
    pub mount: MountUse,
    /// A volume was made on it once: blank, it is a lost volume.
    pub made: bool,
}

/// Volumes' own disks, as the node plugin uses them.
#[tonic::async_trait]
pub trait NodeDisks: Send + Sync + std::fmt::Debug {
    /// Whether this node's volumes may have disks of their own.
    fn offered(&self) -> bool {
        true
    }
    /// Claims a disk of `bytes` from `class` for `volume`, and answers once
    /// it is there and one agentfs can use. Safe to repeat.
    async fn make(
        &self,
        volume: &str,
        class: &str,
        bytes: u64,
        claim: Option<&ClaimRef>,
    ) -> Result<(), Error>;
    /// Where `volume`'s disk is mounted on this node: the only way to get
    /// its directory. `UNAVAILABLE` while it is not.
    async fn here(&self, volume: &str) -> Result<DiskHere, Error>;
    /// Marks that a volume is on the disk.
    async fn mark_made(&self, volume: &str) -> Result<(), Error>;
    /// Asks for a new mount in place of `spent`. No host of the volume may
    /// be running. The new one is found by a later [`NodeDisks::here`].
    async fn fresh_mount(&self, volume: &str, spent: &MountUse) -> Result<(), Error>;
}

/// No disks: outside a cluster, or a driver installed without them.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoDisks;

fn no_disks<T>() -> Result<T, Error> {
    Err(Error::FailedPrecondition(
        "this node plugin gives no volume a disk of its own (--disks-namespace is not set)".into(),
    ))
}

#[tonic::async_trait]
impl NodeDisks for NoDisks {
    fn offered(&self) -> bool {
        false
    }
    async fn make(&self, _: &str, _: &str, _: u64, _: Option<&ClaimRef>) -> Result<(), Error> {
        no_disks()
    }
    async fn here(&self, _: &str) -> Result<DiskHere, Error> {
        no_disks()
    }
    async fn mark_made(&self, _: &str) -> Result<(), Error> {
        no_disks()
    }
    async fn fresh_mount(&self, _: &str, _: &MountUse) -> Result<(), Error> {
        no_disks()
    }
}

/// A process that has a disk mounted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub process: String,
    pub mounted_at: PathBuf,
}

/// What is asked of this node's kernel.
pub trait Kernel: Send + Sync + std::fmt::Debug {
    fn mounts(&self) -> io::Result<Vec<MountEntry>>;
    fn device(&self, mount: &MountEntry) -> Result<BlockDevice, DeviceError>;
    fn in_use(&self, device: &BlockDevice) -> io::Result<bool>;
    /// An ordinary unmount: refused while something uses the mount.
    fn unmount(&self, path: &Path) -> io::Result<()>;
    /// The processes whose mount table has the device.
    fn holders(&self, device: &BlockDevice) -> Vec<Holder>;
}

/// The real one. The plugin sees every process of the node (`hostPID`).
#[derive(Debug, Clone, Copy, Default)]
pub struct NodeKernel;

impl Kernel for NodeKernel {
    fn mounts(&self) -> io::Result<Vec<MountEntry>> {
        mountinfo::read()
    }

    fn device(&self, mount: &MountEntry) -> Result<BlockDevice, DeviceError> {
        BlockDevice::of(mount)
    }

    fn in_use(&self, device: &BlockDevice) -> io::Result<bool> {
        device.in_use(Path::new("/dev"))
    }

    fn unmount(&self, path: &Path) -> io::Result<()> {
        rustix::mount::unmount(path, rustix::mount::UnmountFlags::empty()).map_err(io::Error::from)
    }

    fn holders(&self, device: &BlockDevice) -> Vec<Holder> {
        let mut found: Vec<Holder> = Vec::new();
        let processes = std::fs::read_dir("/proc").into_iter().flatten().flatten();
        for process in processes {
            let name = process.file_name();
            let Some(pid) = name.to_str().filter(|n| n.parse::<u32>().is_ok()) else {
                continue;
            };
            let Ok(table) = std::fs::read_to_string(process.path().join("mountinfo")) else {
                continue;
            };
            let Some(mount) = mountinfo::parse(&table)
                .into_iter()
                .find(|m| BlockDevice::of(m).is_ok_and(|d| d == *device))
            else {
                continue;
            };
            let command = std::fs::read_to_string(process.path().join("comm")).unwrap_or_default();
            let holder = Holder {
                process: format!("{} (pid {pid})", command.trim()),
                mounted_at: mount.mountpoint,
            };
            // The processes of one container show the same table.
            if !found.iter().any(|h| h.mounted_at == holder.mounted_at) {
                found.push(holder);
            }
        }
        found
    }
}

/// What a helper's mount is on, `<node-state>/disks/<pod uid>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiskRecord {
    v: u32,
    volume: String,
    boot: String,
    major: u32,
    minor: u32,
    diskseq: Option<u64>,
}

const DISK_RECORD_VERSION: u32 = 1;

impl DiskRecord {
    fn device(&self) -> BlockDevice {
        BlockDevice {
            major: self.major,
            minor: self.minor,
            diskseq: self.diskseq,
        }
    }
}

/// [`NodeDisks`] through the cluster's API and this node's kernel.
#[derive(Debug, Clone)]
pub struct LiveNodeDisks {
    pub api: Arc<dyn Api>,
    pub paths: Paths,
    pub node: NodeName,
    pub layout: Layout,
    /// The kubelet's directory.
    pub kubelet: PathBuf,
    /// This boot of the node.
    pub boot: String,
    pub kernel: Arc<dyn Kernel>,
    /// How long [`NodeDisks::make`] waits.
    pub make_limit: Duration,
    /// Helpers whose question to the kernel is not answered yet.
    asking: Arc<Mutex<HashSet<String>>>,
}

fn api(e: KubeError) -> Error {
    Error::Unavailable(format!("the Kubernetes API: {e}"))
}

fn record_path(layout: &Layout, helper: &str) -> PathBuf {
    layout.disks_dir().join(format!("{helper}.json"))
}

/// The answer of the kernel about an ended helper's disk.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Answer {
    Free,
    InUse(Vec<Holder>),
}

/// How a round of the release loop ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Round {
    /// Helpers that ended and whose disk is still in use.
    busy: HashSet<String>,
    /// Where the next change is waited for from.
    version: String,
}

impl LiveNodeDisks {
    pub fn new(
        api: Arc<dyn Api>,
        namespace: String,
        node: NodeName,
        layout: Layout,
        kubelet: PathBuf,
        kernel: Arc<dyn Kernel>,
    ) -> io::Result<Self> {
        let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
        Ok(Self {
            api,
            paths: Paths { namespace },
            node,
            layout,
            kubelet,
            boot: boot.trim().to_owned(),
            kernel,
            make_limit: MAKE_LIMIT,
            asking: Arc::default(),
        })
    }

    async fn claim(&self, volume: &str) -> Result<Option<Value>, Error> {
        self.api.get(&self.paths.claim(volume)).await.map_err(api)
    }

    /// The disk claim, which every volume on a disk has.
    async fn claim_of(&self, volume: &str) -> Result<Value, Error> {
        self.claim(volume).await?.ok_or_else(|| {
            Error::FailedPrecondition(format!(
                "volume {volume}: its disk's claim {} is gone from namespace {} \
                 (docs/runbooks/disk-volumes.md)",
                objects::claim_name(volume),
                self.paths.namespace
            ))
        })
    }

    /// Refuses a class whose disks agentfs cannot move between nodes.
    async fn check_class(&self, class: &str) -> Result<(), Error> {
        let refuse = |why: String| {
            Err(Error::InvalidArgument(format!(
                "baseStorageClass {class}: {why}"
            )))
        };
        let path = format!("/apis/storage.k8s.io/v1/storageclasses/{class}");
        let Some(object) = self.api.get(&path).await.map_err(api)? else {
            return refuse("there is no such StorageClass".into());
        };
        let provisioner = object["provisioner"].as_str().unwrap_or_default();
        if provisioner == DRIVER_NAME {
            return refuse("it is a class of agentfs itself; name one that makes disks".into());
        }
        if provisioner == "kubernetes.io/no-provisioner" {
            return refuse("it makes no disks by itself".into());
        }
        let path = format!("/apis/storage.k8s.io/v1/csidrivers/{provisioner}");
        match self.api.get(&path).await.map_err(api)? {
            None => refuse(format!("its provisioner {provisioner} is no CSI driver")),
            Some(driver) if driver["spec"]["attachRequired"].as_bool() == Some(false) => refuse(
                format!("its driver {provisioner} does not attach a disk to one node at a time"),
            ),
            Some(_) => Ok(()),
        }
    }

    /// Refuses a disk agentfs cannot use, once it is there.
    async fn check_disk(&self, volume: &str, name: &str) -> Result<(), Error> {
        let path = format!("/api/v1/persistentvolumes/{name}");
        let disk = self.api.get(&path).await.map_err(api)?.ok_or_else(|| {
            Error::Unavailable(format!("volume {volume}: its disk {name} is not there yet"))
        })?;
        let spec = &disk["spec"];
        let why = if !spec["csi"].is_object() {
            "is not a CSI driver's"
        } else if !spec["nodeAffinity"].is_null() {
            "can be used on some nodes only, which is not built"
        } else if spec["volumeMode"].as_str() == Some("Block") {
            "has no filesystem"
        } else {
            return Ok(());
        };
        Err(Error::FailedPrecondition(format!(
            "volume {volume}: its disk {name} {why}"
        )))
    }

    /// Withdraws the disk claim made for this node: nothing is on it.
    async fn unmake(&self, volume: &str, claim: &Value) -> Result<(), Error> {
        if annotation(claim, MADE_ANNOTATION).is_some() {
            return Err(Error::Internal(format!(
                "volume {volume}: its disk holds a volume and is not withdrawn"
            )));
        }
        self.api
            .delete(&self.paths.claim(volume), &objects::uid_of(claim).0, false)
            .await
            .map_err(api)?;
        Ok(())
    }

    /// The helper's pod of `volume` on this node, not being deleted.
    async fn pod_here(&self, volume: &str) -> Result<Value, Error> {
        let query = format!(
            "{}?labelSelector={VOLUME_LABEL}%3D{volume}&fieldSelector=spec.nodeName%3D{}",
            self.paths.pods(),
            self.node
        );
        let (pods, _) = self.api.list(&query).await.map_err(api)?;
        pods.into_iter()
            .find(|pod| !pod["metadata"]["deletionTimestamp"].is_string())
            .ok_or_else(|| {
                Error::Unavailable(format!(
                    "volume {volume}: its disk is not on node {} yet",
                    self.node
                ))
            })
    }

    /// Where the kubelet mounts the disk `name` for the pod `helper`.
    fn mount_path(&self, helper: &str, name: &str) -> PathBuf {
        self.kubelet
            .join("pods")
            .join(helper)
            .join("volumes/kubernetes.io~csi")
            .join(name)
            .join("mount")
    }

    /// The kubelet's own mount of a disk, behind every pod's.
    fn node_mount_path(&self, driver: &str, handle: &str) -> PathBuf {
        let hash: String = Sha256::digest(handle.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        self.kubelet
            .join("plugins/kubernetes.io/csi")
            .join(driver)
            .join(hash)
            .join("globalmount")
    }

    /// The disk mounted for `helper`, its device written down.
    fn find(&self, volume: &str, helper: &str, disk: &str) -> Result<PathBuf, Error> {
        let dir = self.mount_path(helper, disk);
        let mounts = self
            .kernel
            .mounts()
            .map_err(|e| Error::io("reading the mount table", e))?;
        let mount = mounts
            .iter()
            .rev()
            .find(|m| m.mountpoint == dir)
            .ok_or_else(|| {
                Error::Unavailable(format!(
                    "volume {volume}: its disk is not mounted on node {} yet",
                    self.node
                ))
            })?;
        let device = self.kernel.device(mount).map_err(|e| match e {
            DeviceError::NotABlockDevice { .. } => Error::FailedPrecondition(format!(
                "volume {volume}: its disk: {e}, so nothing could say when a node has let it go"
            )),
            DeviceError::Io { .. } => Error::Internal(e.to_string()),
        })?;
        let record = DiskRecord {
            v: DISK_RECORD_VERSION,
            volume: volume.to_owned(),
            boot: self.boot.clone(),
            major: device.major,
            minor: device.minor,
            diskseq: device.diskseq,
        };
        let path = record_path(&self.layout, helper);
        std::fs::create_dir_all(self.layout.disks_dir())
            .and_then(|()| write_json_atomic(&path, &record))
            .map_err(|e| Error::io(format!("writing {}", path.display()), e))?;
        Ok(dir)
    }

    /// Lifts the hold of this node's ended helpers as their disks come
    /// free, for as long as the plugin runs.
    pub async fn release_loop(self) {
        let here = self.pods_here();
        let mut pause = BUSY_FIRST;
        let mut told: std::collections::HashMap<String, u32> = Default::default();
        loop {
            let round = match self.round(&mut told).await {
                Ok(round) => round,
                Err(e) => {
                    eprintln!("this node's volume disks: {e}; asked again in {BUSY_MOST:?}");
                    tokio::time::sleep(BUSY_MOST).await;
                    continue;
                }
            };
            let changed = self.api.changed(&here, &round.version);
            if round.busy.is_empty() {
                pause = BUSY_FIRST;
                if let Err(e) = changed.await {
                    eprintln!("this node's volume disks: {e}; asked again in {BUSY_MOST:?}");
                    tokio::time::sleep(BUSY_MOST).await;
                }
            } else {
                // Nothing tells when the kernel lets a device go.
                tokio::time::sleep(pause).await;
                pause = (pause * 2).min(BUSY_MOST);
            }
        }
    }

    fn pods_here(&self) -> String {
        format!(
            "{}?labelSelector={HELPER_LABEL}%3Dtrue&fieldSelector=spec.nodeName%3D{}",
            self.paths.pods(),
            self.node
        )
    }

    /// Asks once about each ended helper of this node.
    async fn round(
        &self,
        told: &mut std::collections::HashMap<String, u32>,
    ) -> Result<Round, Error> {
        let (pods, version) = self.api.list(&self.pods_here()).await.map_err(api)?;
        let mut busy = HashSet::new();
        for pod in &pods {
            let helper = objects::uid_of(pod).0;
            if !objects::has_ended(pod) || !objects::has_hold(pod) {
                continue;
            }
            match self.release(pod, &helper).await {
                Ok(Answer::Free) => {}
                Ok(Answer::InUse(holders)) => {
                    let rounds = told.entry(helper.clone()).or_default();
                    *rounds += 1;
                    if *rounds == TOLD_AFTER {
                        self.tell_holders(pod, &holders).await;
                    }
                    busy.insert(helper);
                }
                Err(e) => {
                    eprintln!("helper {}: {e}", objects::name_of(pod));
                    busy.insert(helper);
                }
            }
        }
        told.retain(|helper, _| busy.contains(helper));
        Ok(Round { busy, version })
    }

    /// Asks the kernel about one ended helper's disk, and lifts its hold
    /// when it is free.
    async fn release(&self, pod: &Value, helper: &str) -> Result<Answer, Error> {
        let volume = pod["metadata"]["labels"][VOLUME_LABEL]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let node_mount = self.forgotten_mount(&volume).await?;
        let answer = self.ask(helper, node_mount).await?;
        if answer == Answer::Free {
            self.forget(&volume, helper)?;
            lift_hold(&*self.api, &self.paths, pod).await?;
            eprintln!("volume {volume}: node {} let its disk go", self.node);
        }
        Ok(answer)
    }

    /// The kubelet's own mount of the volume's disk, when the kubelet no
    /// longer knows of it: one that restarts between a pod's unmount and the
    /// node's forgets the second, and nobody else would undo it.
    async fn forgotten_mount(&self, volume: &str) -> Result<Option<PathBuf>, Error> {
        let Some(claim) = self.claim(volume).await? else {
            return Ok(None);
        };
        let Some(name) = claim["spec"]["volumeName"].as_str() else {
            return Ok(None);
        };
        let path = format!("/api/v1/persistentvolumes/{name}");
        let Some(disk) = self.api.get(&path).await.map_err(api)? else {
            return Ok(None);
        };
        let csi = &disk["spec"]["csi"];
        let (Some(driver), Some(handle)) = (csi["driver"].as_str(), csi["volumeHandle"].as_str())
        else {
            return Ok(None);
        };
        let path = format!("/api/v1/nodes/{}", self.node);
        let node = self.api.get(&path).await.map_err(api)?;
        let known = format!("kubernetes.io/csi/{driver}^{handle}");
        let knows = node.as_ref().is_none_or(|node| {
            node["status"]["volumesInUse"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|v| v.as_str() == Some(&known))
        });
        Ok((!knows).then(|| self.node_mount_path(driver, handle)))
    }

    /// One question to the kernel, off the runtime's threads: a disk that
    /// does not answer may keep it for long. While it does, the disk is in
    /// use, and it is not asked twice.
    async fn ask(&self, helper: &str, forgotten: Option<PathBuf>) -> Result<Answer, Error> {
        if !lock(&self.asking).insert(helper.to_owned()) {
            return Ok(Answer::InUse(Vec::new()));
        }
        let asked = tokio::task::spawn_blocking({
            let (this, helper) = (self.clone(), helper.to_owned());
            move || {
                let answer = this.ask_kernel(&helper, forgotten.as_deref());
                lock(&this.asking).remove(&helper);
                answer
            }
        });
        match tokio::time::timeout(ASK_LIMIT, asked).await {
            Ok(Ok(answer)) => answer.map_err(|e| Error::io("asking the kernel", e)),
            Ok(Err(e)) => Err(Error::Internal(e.to_string())),
            Err(_) => Ok(Answer::InUse(Vec::new())),
        }
    }

    fn ask_kernel(&self, helper: &str, forgotten: Option<&Path>) -> io::Result<Answer> {
        let path = record_path(&self.layout, helper);
        let record: Option<DiskRecord> = match std::fs::read(&path) {
            Ok(bytes) => Some(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        // Every device of an earlier boot was let go by the reboot.
        let device = record
            .filter(|record| record.boot == self.boot)
            .map(|record| record.device());
        let in_use = |device: &Option<BlockDevice>| match device {
            Some(device) => self.kernel.in_use(device),
            None => Ok(false),
        };
        if let Some(node_mount) = forgotten
            && self
                .kernel
                .mounts()?
                .iter()
                .any(|m| m.mountpoint == node_mount)
        {
            match self.kernel.unmount(node_mount) {
                Ok(()) => eprintln!(
                    "unmounted {}, which the kubelet had forgotten",
                    node_mount.display()
                ),
                Err(e) => eprintln!("{} is still in use: {e}", node_mount.display()),
            }
        }
        // Without a record no host opened it, but it may still be mounted.
        let pod_dir = self.kubelet.join("pods").join(helper).join("volumes");
        let mounted = self
            .kernel
            .mounts()?
            .iter()
            .any(|m| m.mountpoint.starts_with(&pod_dir) || Some(&*m.mountpoint) == forgotten);
        if mounted || in_use(&device)? {
            let holders = device.map_or_else(Vec::new, |d| self.kernel.holders(&d));
            return Ok(Answer::InUse(holders));
        }
        Ok(Answer::Free)
    }

    /// Removes what this node kept of the volume, whose disk is leaving.
    fn forget(&self, volume: &str, helper: &str) -> Result<(), Error> {
        let gone = |path: &Path, removed: io::Result<()>| match removed {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                Err(Error::io(format!("removing {}", path.display()), e))
            }
            _ => Ok(()),
        };
        // A published volume comes back on a fresh mount.
        if !self.layout.published(volume).exists() {
            let dir = self.layout.volume_dir(volume);
            gone(&dir, std::fs::remove_dir_all(&dir))?;
        }
        let record = record_path(&self.layout, helper);
        gone(&record, std::fs::remove_file(&record))
    }

    async fn tell_holders(&self, pod: &Value, holders: &[Holder]) {
        let volume = pod["metadata"]["labels"][VOLUME_LABEL]
            .as_str()
            .unwrap_or_default();
        let who = if holders.is_empty() {
            "no process shows it mounted, so the kernel itself still works on it".to_owned()
        } else {
            holders
                .iter()
                .map(|h| format!("{} has it mounted at {}", h.process, h.mounted_at.display()))
                .collect::<Vec<_>>()
                .join("; ")
        };
        let message = format!(
            "volume {volume}: node {} cannot let its disk go: {who} \
             (docs/runbooks/disk-volumes.md)",
            self.node
        );
        eprintln!("{message}");
        let claim = match self.claim(volume).await {
            Ok(claim) => claim.as_ref().and_then(objects::claim_served),
            Err(_) => None,
        };
        let Some(claim) = claim else { return };
        if let Err(e) = tell(&*self.api, &claim, IN_USE_REASON, &self.node.0, &message).await {
            eprintln!("volume {volume}: no event on its claim: {e}");
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[tonic::async_trait]
impl NodeDisks for LiveNodeDisks {
    async fn make(
        &self,
        volume: &str,
        class: &str,
        bytes: u64,
        claim: Option<&ClaimRef>,
    ) -> Result<(), Error> {
        let until = Instant::now() + self.make_limit;
        loop {
            let query = objects::of_volume(&self.paths.claims(), volume);
            let (claims, version) = self.api.list(&query).await.map_err(api)?;
            let Some(found) = claims.first() else {
                self.check_class(class).await?;
                let wanted = objects::disk_claim(volume, class, bytes, &self.node, claim);
                self.api
                    .create(&self.paths.claims(), &wanted)
                    .await
                    .map_err(api)?;
                continue;
            };
            let bound = found["status"]["phase"].as_str() == Some("Bound");
            if let (true, Some(name)) = (bound, found["spec"]["volumeName"].as_str()) {
                if let Err(e) = self.check_disk(volume, name).await {
                    if matches!(e, Error::FailedPrecondition(_)) {
                        self.unmake(volume, found).await?;
                    }
                    return Err(e);
                }
                return Ok(());
            }
            match annotation(found, SELECTED_NODE_ANNOTATION) {
                Some(node) if node == self.node.0 => {}
                // The provisioner took the node back: it cannot make the
                // disk for this one. Or the pod was placed elsewhere before.
                _ => {
                    self.unmake(volume, found).await?;
                    return Err(Error::ResourceExhausted(format!(
                        "volume {volume}: StorageClass {class} makes no disk for node {}",
                        self.node
                    )));
                }
            }
            if Instant::now() >= until {
                return Err(Error::Unavailable(format!(
                    "volume {volume}: its disk is not made yet: see `kubectl describe pvc -n {} \
                     {}`",
                    self.paths.namespace,
                    objects::claim_name(volume)
                )));
            }
            tokio::select! {
                changed = self.api.changed(&query, &version) => changed.map_err(api)?,
                () = tokio::time::sleep_until(until) => {}
            }
        }
    }

    async fn here(&self, volume: &str) -> Result<DiskHere, Error> {
        let claim = self.claim_of(volume).await?;
        let pod = self.pod_here(volume).await?;
        let helper = objects::uid_of(&pod).0;
        let disk = claim["spec"]["volumeName"].as_str().unwrap_or_default();
        let dir = self.find(volume, &helper, disk)?;
        if !helper::mark_of(&dir).exists() {
            return Err(Error::Unavailable(format!(
                "volume {volume}: its disk on node {} is not open yet",
                self.node
            )));
        }
        Ok(DiskHere {
            dir,
            mount: MountUse {
                helper,
                boot: self.boot.clone(),
            },
            made: annotation(&claim, MADE_ANNOTATION).is_some(),
        })
    }

    async fn mark_made(&self, volume: &str) -> Result<(), Error> {
        let mut claim = self.claim_of(volume).await?;
        if annotation(&claim, MADE_ANNOTATION).is_some() {
            return Ok(());
        }
        claim["metadata"]["annotations"][MADE_ANNOTATION] = json!("true");
        self.api
            .replace(&self.paths.claim(volume), &claim)
            .await
            .map_err(api)
    }

    async fn fresh_mount(&self, volume: &str, spent: &MountUse) -> Result<(), Error> {
        let pod = match self.pod_here(volume).await {
            Ok(pod) => pod,
            // It is on its way already.
            Err(Error::Unavailable(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        if objects::uid_of(&pod).0 != spent.helper {
            return Ok(());
        }
        let path = format!("{}/{}", self.paths.pods(), objects::name_of(&pod));
        self.api
            .delete(&path, &spent.helper, false)
            .await
            .map_err(api)?;
        eprintln!("volume {volume}: its host did not end cleanly, so its disk is mounted afresh");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk_objects::{HelperImage, HelperObjects, disk_claim, helper as helper_set};
    use crate::fake_cluster::FakeCluster;

    const ID: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";
    const DISKS: &str = "/api/v1/namespaces/disks/persistentvolumeclaims";
    const DISK_DRIVER: &str = "disks.example.com";

    /// A kernel in memory: what is mounted, and which devices something
    /// keeps although no mount shows it here.
    #[derive(Debug, Default)]
    struct FakeKernel {
        mounts: Mutex<Vec<MountEntry>>,
        kept: Mutex<bool>,
    }

    const DEVICE: BlockDevice = BlockDevice {
        major: 8,
        minor: 16,
        diskseq: Some(7),
    };

    impl FakeKernel {
        fn mount(&self, at: &Path, fstype: &str) {
            let line = format!("1 0 8:16 / {} rw - {fstype} /dev/sdb rw", at.display());
            lock(&self.mounts).extend(mountinfo::parse(&line));
        }
    }

    impl Kernel for FakeKernel {
        fn mounts(&self) -> io::Result<Vec<MountEntry>> {
            Ok(lock(&self.mounts).clone())
        }
        fn device(&self, mount: &MountEntry) -> Result<BlockDevice, DeviceError> {
            if mount.fstype == "nfs4" {
                return Err(DeviceError::NotABlockDevice {
                    mountpoint: mount.mountpoint.clone(),
                    fstype: mount.fstype.clone(),
                });
            }
            Ok(DEVICE)
        }
        fn in_use(&self, _: &BlockDevice) -> io::Result<bool> {
            Ok(*lock(&self.kept) || !lock(&self.mounts).is_empty())
        }
        fn unmount(&self, path: &Path) -> io::Result<()> {
            lock(&self.mounts).retain(|m| m.mountpoint != path);
            Ok(())
        }
        fn holders(&self, _: &BlockDevice) -> Vec<Holder> {
            vec![Holder {
                process: "backup (pid 7)".into(),
                mounted_at: "/copy".into(),
            }]
        }
    }

    struct Bench {
        cluster: Arc<FakeCluster>,
        kernel: Arc<FakeKernel>,
        disks: LiveNodeDisks,
        _dir: tempfile::TempDir,
    }

    fn bench() -> Bench {
        let dir = tempfile::tempdir().unwrap();
        let cluster = FakeCluster::new("disks");
        cluster.add_node("a");
        let class = |name: &str, provisioner: &str| {
            cluster.put(
                "/apis/storage.k8s.io/v1/storageclasses",
                json!({"metadata": {"name": name}, "provisioner": provisioner}),
            );
        };
        class("fast", DISK_DRIVER);
        class("loop", DRIVER_NAME);
        class("by-hand", "kubernetes.io/no-provisioner");
        class("shared", "files.example.com");
        class("unknown", "gone.example.com");
        for (driver, attaches) in [(DISK_DRIVER, true), ("files.example.com", false)] {
            cluster.put(
                "/apis/storage.k8s.io/v1/csidrivers",
                json!({"metadata": {"name": driver}, "spec": {"attachRequired": attaches}}),
            );
        }
        let kernel = Arc::new(FakeKernel::default());
        let mut disks = LiveNodeDisks::new(
            cluster.clone(),
            "disks".into(),
            NodeName("a".into()),
            Layout {
                base: dir.path().join("base"),
                node_state: dir.path().join("node"),
            },
            dir.path().join("kubelet"),
            kernel.clone(),
        )
        .unwrap();
        disks.make_limit = Duration::from_millis(50);
        Bench {
            cluster,
            kernel,
            disks,
            _dir: dir,
        }
    }

    impl Bench {
        /// What the class's provisioner does.
        fn bind(&self, spec: Value) {
            let mut claim = self
                .cluster
                .at(&format!("{DISKS}/{}", objects::claim_name(ID)))
                .unwrap();
            claim["spec"]["volumeName"] = json!("pv-1");
            claim["status"]["phase"] = json!("Bound");
            self.cluster.put(
                "/api/v1/persistentvolumes",
                json!({"metadata": {"name": "pv-1"}, "spec": spec}),
            );
            self.cluster.put(DISKS, claim);
        }

        /// A made disk, mounted for a helper on node a, its open mark there.
        async fn mounted(&self, fstype: &str) -> PathBuf {
            let node = NodeName("a".into());
            let claim = ClaimRef {
                namespace: "apps".into(),
                name: "data".into(),
                uid: "u".into(),
            };
            self.cluster
                .put(DISKS, disk_claim(ID, "fast", 1, &node, Some(&claim)));
            self.bind(csi());
            self.cluster.put(
                "/apis/apps/v1/namespaces/disks/statefulsets",
                helper_set(ID, &node, &image()),
            );
            let dir = self.disks.mount_path(&self.helper(), "pv-1");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(helper::mark_of(&dir), "").unwrap();
            self.kernel.mount(&dir, fstype);
            dir
        }

        fn helper(&self) -> String {
            let pods = self.cluster.helper_pods();
            assert_eq!(pods.len(), 1);
            objects::uid_of(&pods[0]).0
        }

        /// Ends the helper for good, as a detach does.
        async fn end_helper(&self) {
            let sets = self
                .cluster
                .all("/apis/apps/v1/namespaces/disks/statefulsets");
            let path = format!(
                "/apis/apps/v1/namespaces/disks/statefulsets/{}",
                objects::name_of(&sets[0])
            );
            self.cluster
                .delete(&path, &objects::uid_of(&sets[0]).0, true)
                .await
                .unwrap();
        }

        async fn round(&self) -> usize {
            self.disks
                .round(&mut Default::default())
                .await
                .unwrap()
                .busy
                .len()
        }

        fn held(&self) -> bool {
            HelperObjects::read(vec![], self.cluster.helper_pods())
                .iter()
                .any(HelperObjects::is_held)
        }
    }

    fn csi() -> Value {
        json!({"csi": {"driver": DISK_DRIVER, "volumeHandle": "vol-1"}})
    }

    fn image() -> HelperImage {
        HelperImage {
            image: "example/agentfs:1".into(),
            pull_policy: "IfNotPresent".into(),
            pull_secrets: vec![],
        }
    }

    #[tokio::test]
    async fn a_class_that_makes_no_movable_disk_is_refused_before_a_claim() {
        let bench = bench();
        for class in ["missing", "loop", "by-hand", "shared", "unknown"] {
            let e = bench.disks.make(ID, class, 1, None).await.unwrap_err();
            assert!(matches!(e, Error::InvalidArgument(_)), "{class}: {e:?}");
        }
        assert_eq!(bench.cluster.all(DISKS).len(), 0);
    }

    #[tokio::test]
    async fn a_disk_is_claimed_once_and_waited_for() {
        let bench = bench();
        let e = bench.disks.make(ID, "fast", 5, None).await.unwrap_err();
        assert!(matches!(e, Error::Unavailable(_)), "{e:?}");
        let claims = bench.cluster.all(DISKS);
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0]["spec"]["resources"]["requests"]["storage"], "5");
        let made = tokio::spawn({
            let mut disks = bench.disks.clone();
            disks.make_limit = Duration::from_secs(20);
            async move { disks.make(ID, "fast", 5, None).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        bench.bind(csi());
        made.await.unwrap().unwrap();
    }

    /// The provisioner takes the node back when it cannot make a disk for it.
    #[tokio::test]
    async fn a_node_that_cannot_have_the_disk_sends_the_pod_elsewhere() {
        let bench = bench();
        bench.disks.make(ID, "fast", 5, None).await.unwrap_err();
        let mut claim = bench.cluster.all(DISKS).remove(0);
        claim["metadata"]["annotations"] = json!({});
        bench.cluster.put(DISKS, claim);
        let e = bench.disks.make(ID, "fast", 5, None).await.unwrap_err();
        assert!(matches!(e, Error::ResourceExhausted(_)), "{e:?}");
        assert_eq!(bench.cluster.all(DISKS).len(), 0, "withdrawn");
    }

    #[tokio::test]
    async fn a_disk_agentfs_cannot_use_is_given_back() {
        let bench = bench();
        for spec in [
            json!({"csi": csi()["csi"], "nodeAffinity": {"required": {}}}),
            json!({"csi": csi()["csi"], "volumeMode": "Block"}),
            json!({"nfs": {}}),
        ] {
            bench.disks.make(ID, "fast", 5, None).await.unwrap_err();
            bench.bind(spec);
            let e = bench.disks.make(ID, "fast", 5, None).await.unwrap_err();
            assert!(matches!(e, Error::FailedPrecondition(_)), "{e:?}");
            assert_eq!(bench.cluster.all(DISKS).len(), 0);
        }
    }

    #[tokio::test]
    async fn the_directory_is_the_mount_and_nothing_else() {
        let bench = bench();
        let dir = bench.mounted("ext4").await;
        let here = bench.disks.here(ID).await.unwrap();
        assert_eq!((&here.dir, here.made), (&dir, false));
        bench.disks.mark_made(ID).await.unwrap();
        assert!(bench.disks.here(ID).await.unwrap().made);
        // Its helper has not opened it.
        std::fs::remove_file(helper::mark_of(&dir)).unwrap();
        assert!(matches!(
            bench.disks.here(ID).await,
            Err(Error::Unavailable(_))
        ));
        // The directory is there, but nothing is mounted on it.
        std::fs::write(helper::mark_of(&dir), "").unwrap();
        bench.kernel.unmount(&dir).unwrap();
        assert!(matches!(
            bench.disks.here(ID).await,
            Err(Error::Unavailable(_))
        ));
    }

    #[tokio::test]
    async fn a_network_filesystem_is_refused() {
        let bench = bench();
        bench.mounted("nfs4").await;
        let e = bench.disks.here(ID).await.unwrap_err();
        assert!(matches!(e, Error::FailedPrecondition(_)), "{e:?}");
    }

    /// The hold stays for as long as the kernel uses the device, whatever
    /// the mount table says.
    #[tokio::test]
    async fn the_hold_is_lifted_once_the_kernel_lets_the_device_go() {
        let bench = bench();
        let dir = bench.mounted("ext4").await;
        bench.disks.here(ID).await.unwrap();
        assert_eq!(bench.round().await, 0, "a live helper is left alone");
        assert!(bench.held());
        bench.end_helper().await;
        assert_eq!(bench.round().await, 1, "still mounted");
        *lock(&bench.kernel.kept) = true;
        bench.kernel.unmount(&dir).unwrap();
        assert_eq!(bench.round().await, 1, "kept by another mount namespace");
        assert!(bench.held());
        *lock(&bench.kernel.kept) = false;
        std::fs::create_dir_all(bench.disks.layout.volume_dir(ID)).unwrap();
        assert_eq!(bench.round().await, 0);
        assert_eq!(bench.cluster.helper_nodes(), [""; 0]);
        assert!(!bench.disks.layout.volume_dir(ID).exists());
        assert_eq!(
            std::fs::read_dir(bench.disks.layout.disks_dir())
                .unwrap()
                .count(),
            0
        );
    }

    #[tokio::test]
    async fn a_disk_that_stays_in_use_names_who_keeps_it() {
        let bench = bench();
        bench.mounted("ext4").await;
        bench.disks.here(ID).await.unwrap();
        bench.end_helper().await;
        let mut told = Default::default();
        for _ in 0..TOLD_AFTER {
            bench.disks.round(&mut told).await.unwrap();
        }
        let events = bench.cluster.all("/api/v1/namespaces/apps/events");
        assert_eq!(events.len(), 1);
        let message = events[0]["message"].as_str().unwrap();
        assert!(
            message.contains("backup (pid 7) has it mounted at /copy"),
            "{message}"
        );
    }

    /// A kubelet that forgot its own mount never undoes it; one that still
    /// knows of it is left to do so.
    #[tokio::test]
    async fn a_mount_the_kubelet_forgot_is_undone() {
        let bench = bench();
        let dir = bench.mounted("ext4").await;
        bench.disks.here(ID).await.unwrap();
        let node_mount = bench.disks.node_mount_path(DISK_DRIVER, "vol-1");
        bench.kernel.mount(&node_mount, "ext4");
        bench.end_helper().await;
        bench.kernel.unmount(&dir).unwrap();
        let in_use = |volumes: Value| {
            let mut node = bench.cluster.at("/api/v1/nodes/a").unwrap();
            node["status"]["volumesInUse"] = volumes;
            bench.cluster.put("/api/v1/nodes", node);
        };
        in_use(json!([format!("kubernetes.io/csi/{DISK_DRIVER}^vol-1")]));
        assert_eq!(bench.round().await, 1);
        assert!(bench.held());
        in_use(json!([]));
        assert_eq!(bench.round().await, 0);
        assert!(!bench.held());
    }

    /// A reboot lets every device go, and the number may be another's now.
    #[tokio::test]
    async fn a_device_of_an_earlier_boot_is_not_asked_about() {
        let mut bench = bench();
        let dir = bench.mounted("ext4").await;
        bench.disks.here(ID).await.unwrap();
        bench.end_helper().await;
        bench.kernel.unmount(&dir).unwrap();
        *lock(&bench.kernel.kept) = true;
        assert_eq!(bench.round().await, 1);
        bench.disks.boot = "the next".into();
        assert_eq!(bench.round().await, 0);
    }

    #[tokio::test]
    async fn a_spent_mount_is_replaced_once() {
        let bench = bench();
        bench.mounted("ext4").await;
        let here = bench.disks.here(ID).await.unwrap();
        bench.disks.fresh_mount(ID, &here.mount).await.unwrap();
        assert!(matches!(
            bench.disks.here(ID).await,
            Err(Error::Unavailable(_))
        ));
        bench.kernel.mounts.lock().unwrap().clear();
        assert_eq!(bench.round().await, 0);
        // Its StatefulSet made another pod; the old mount's name is spent.
        let next = bench.helper();
        assert_ne!(next, here.mount.helper);
        bench.disks.fresh_mount(ID, &here.mount).await.unwrap();
        assert_eq!(bench.helper(), next);
    }
}
