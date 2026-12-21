//! The CSI driver on tree volumes, end to end (docs/csi.md): the real
//! `agentfs` binary under the driver's Controller and Node services, over a
//! gRPC socket. A launcher wrapping `AgentfsLauncher` logs each child's
//! start, exit and every line its host writes back, so a test waits for
//! those events, never for a timer.
//!
//! Without root: CreateVolume makes a tree volume with the templated name,
//! its claim's settings frozen into its context and its rules installed; DeleteVolume drains it
//! through a host (no view, so no FUSE) and keeps it; a recording-format
//! volume is refused; a fork claim is a keyed fork in its source's volume,
//! approvals and forks of forks are refused, and DeleteVolume ends it.
//! With root and /dev/fuse (ignored by default; run by ci/fuse-tests.sh
//! with sudo): NodePublish mounts a view at the target, a write is
//! committed with the pod's trailers, a second pod is refused, a killed
//! host comes back with the view live, NodeUnpublish leaves nothing
//! behind; a fork claim's view runs beside its source's on one host and
//! lands in it; a close held open by a file stalls only its own claim; and
//! a remote-backed claim on a local bare home goes from NodePublish to a
//! settled NodeUnpublish through the host of its cache.

use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use agentfs_contracts::host::{Envelope, Reply, Request};
use agentfs_contracts::identity::{self, claim_id};
use agentfs_contracts::name::Label;
use agentfs_contracts::ports::{Found, StateArea as _};
use agentfs_contracts::volume::VolumeHome;
use agentfs_csi::claim::EXCLUDE_ANNOTATION;
use agentfs_csi::controller::{ClaimObject, ClaimReader, ControllerService};
use agentfs_csi::csi::v1::controller_client::ControllerClient;
use agentfs_csi::csi::v1::node_client::NodeClient;
use agentfs_csi::csi::v1::volume_capability::access_mode::Mode;
use agentfs_csi::csi::v1::volume_capability::{AccessMode, AccessType, MountVolume};
use agentfs_csi::csi::v1::*;
use agentfs_csi::hosts::{HostSpec, Hosts, HostsError, HostsFuture, KeptHost, SpawnedHosts};
use agentfs_csi::identity::IdentityService;
use agentfs_csi::launcher::{AgentfsLauncher, Launcher, PluginIdentity, ProcessSpec, Spawned};
use agentfs_csi::layout::Layout;
use agentfs_csi::mounter::KernelMounter;
use agentfs_csi::node::NodeService;
use agentfs_csi::remotes::FixedRemotes;
use agentfs_csi::server;
use agentfs_csi::supervisor::{NodeConfig, Supervisor};
use agentfs_engine::state_area::TreeStateArea;
use agentfs_fuse::stale::{MountState, mount_state};
use agentfs_rules::SQLITE_GROUP_ATTRIBUTES;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{oneshot, watch};
use tonic::Code;
use tonic::transport::{Channel, Endpoint, Uri};
use tower::service_fn;

/// `AgentfsLauncher`, with every child's start (`spawn <label>`) and exit
/// (`exit <label> <exit>`) logged as an event.
struct Tap {
    inner: AgentfsLauncher,
    log: Arc<watch::Sender<Vec<String>>>,
}

fn event(log: &watch::Sender<Vec<String>>, event: String) {
    log.send_modify(|l| l.push(event));
}

/// Copies lines from `from` to `to`, logging each with `tag` (`line
/// <label>` or `send <label>`); at EOF shuts `to`'s write side, so the
/// other end sees EOF too.
async fn copy_lines(
    from: OwnedReadHalf,
    mut to: OwnedWriteHalf,
    tag: (String, Arc<watch::Sender<Vec<String>>>),
) {
    let mut lines = BufReader::new(from).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let (tag, log) = &tag;
        let shown = if let Ok(sent) = serde_json::from_str::<Envelope<Request>>(&line) {
            serde_json::to_string(&sent.body).unwrap()
        } else if let Ok(reply) = serde_json::from_str::<Envelope<Reply>>(&line) {
            serde_json::to_string(&reply.body).unwrap()
        } else {
            line.clone()
        };
        event(log, format!("{tag} {shown}"));
        if to.write_all(format!("{line}\n").as_bytes()).await.is_err() {
            break;
        }
    }
    let _ = to.shutdown().await;
}

impl Launcher for Tap {
    fn spawn(&self, spec: ProcessSpec) -> std::io::Result<Spawned> {
        let label = spec.label.clone();
        let spawned = self.inner.spawn(spec)?;
        event(&self.log, format!("spawn {label}"));
        let mut exited = spawned.exited.clone();
        let log = self.log.clone();
        tokio::spawn(async move {
            let exit = exited.wait_for(Option::is_some).await.ok().and_then(|e| *e);
            let exit = exit.map_or_else(|| "unknown".to_owned(), |e| e.to_string());
            event(&log, format!("exit {label} {exit}"));
        });
        Ok(spawned)
    }

    fn signal(&self, pid: u32, signal: rustix::process::Signal) -> std::io::Result<()> {
        self.inner.signal(pid, signal)
    }
}

/// The node's hosts as the host keeper runs them, in this process: each
/// control connection piped through the test, every line a host writes
/// back (`line host <volume> <line>`) and every request written to it
/// (`send host <volume> <request>`) logged as an event; an envelope is
/// logged as its body. It outlives a plugin's restart, as the hosts pod
/// does.
struct TapHosts {
    inner: SpawnedHosts,
    log: Arc<watch::Sender<Vec<String>>>,
}

impl Hosts for TapHosts {
    fn start(&self, spec: HostSpec) -> HostsFuture<'_, Result<KeptHost, HostsError>> {
        self.inner.start(spec)
    }

    fn connect(&self, host: &KeptHost) -> HostsFuture<'_, std::io::Result<UnixStream>> {
        let label = format!("host {}", host.volume);
        let connected = self.inner.connect(host);
        Box::pin(async move {
            let host = connected.await?;
            let (ours, theirs) = UnixStream::pair()?;
            let (host_read, host_write) = host.into_split();
            let (their_read, their_write) = theirs.into_split();
            tokio::spawn(copy_lines(
                their_read,
                host_write,
                (format!("send {label}"), self.log.clone()),
            ));
            tokio::spawn(copy_lines(
                host_read,
                their_write,
                (format!("line {label}"), self.log.clone()),
            ));
            Ok(ours)
        })
    }
}

struct Driver {
    dir: tempfile::TempDir,
    layout: Layout,
    channel: Channel,
    log: Arc<watch::Sender<Vec<String>>>,
    hosts: Arc<TapHosts>,
    claims: Arc<FakeClaims>,
    /// The remote objects the plugin reads, kept across its restarts.
    remotes: Arc<FixedRemotes>,
    stop: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

const EXCLUDE: &str = "*.log\ntmp/\n";

/// The claims CreateVolume reads: `apps/data`, PV `pvc-1`, annotated with
/// [`EXCLUDE`]; a fork claim `apps/fork-<pv>` has uid `<pv>` and no
/// annotations.
struct FakeClaims {
    data_uid: std::sync::Mutex<String>,
}

impl Default for FakeClaims {
    fn default() -> Self {
        Self {
            data_uid: std::sync::Mutex::new("pvc-1".into()),
        }
    }
}

#[tonic::async_trait]
impl ClaimReader for FakeClaims {
    async fn claim(
        &self,
        namespace: &Label,
        name: &Label,
    ) -> Result<Option<ClaimObject>, agentfs_csi::Error> {
        assert_eq!(namespace.as_str(), "apps");
        if let Some(pv) = name.as_str().strip_prefix("fork-") {
            return Ok(Some(ClaimObject {
                uid: pv.to_owned(),
                annotations: Default::default(),
            }));
        }
        if name.as_str() != "data" {
            return Ok(None);
        }
        Ok(Some(ClaimObject {
            uid: self.data_uid.lock().unwrap().clone(),
            annotations: [(EXCLUDE_ANNOTATION.to_owned(), EXCLUDE.to_owned())]
                .into_iter()
                .collect(),
        }))
    }
}

impl Driver {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        // Absolute: `agentfs init --include` takes an absolute path.
        let root = dir.path().canonicalize().unwrap();
        let layout = Layout {
            base: root.join("base"),
            node_state: root.join("node"),
        };
        let log = Arc::new(watch::channel(Vec::new()).0);
        let launcher = Arc::new(Tap {
            inner: AgentfsLauncher::new(env!("CARGO_BIN_EXE_agentfs")),
            log: log.clone(),
        });
        let hosts = Arc::new(TapHosts {
            inner: SpawnedHosts::new(launcher.clone(), layout.clone(), PluginIdentity::default())
                .unwrap(),
            log: log.clone(),
        });
        let remotes = Arc::new(FixedRemotes::default());
        Self::start_in(dir, layout, launcher, hosts, log, remotes).await
    }

    /// The plugin started over `dir` with the node's `hosts`, reconciling
    /// its records with the hosts running first, as `agentfs-csi` starts.
    async fn start_in(
        dir: tempfile::TempDir,
        layout: Layout,
        launcher: Arc<Tap>,
        hosts: Arc<TapHosts>,
        log: Arc<watch::Sender<Vec<String>>>,
        remotes: Arc<FixedRemotes>,
    ) -> Self {
        let claims = Arc::new(FakeClaims::default());
        let root = dir.path().canonicalize().unwrap();
        let mut config = NodeConfig::new("node-1", layout.clone());
        config.remotes = remotes.clone();
        let supervisor = Supervisor::new(config, launcher, hosts.clone(), Arc::new(KernelMounter));
        supervisor.reconcile(hosts.inner.running()).await;
        let socket = root.join("csi.sock");
        let bound = server::bind(&socket).unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn({
            let controller =
                ControllerService::new(layout.clone(), "node-1".into(), supervisor.clone())
                    .with_claims(claims.clone());
            let node = NodeService::new(supervisor.clone());
            async move {
                bound
                    .serve(IdentityService::new(), controller, node, async {
                        let _ = stopped.await;
                    })
                    .await
                    .unwrap();
                supervisor.shutdown().await;
            }
        });
        let channel = Endpoint::try_from("http://[::]:50051")
            .unwrap()
            .connect_with_connector(service_fn(move |_: Uri| {
                let socket = socket.clone();
                async move { UnixStream::connect(socket).await.map(TokioIo::new) }
            }))
            .await
            .unwrap();
        Self {
            dir,
            layout,
            channel,
            log,
            hosts,
            claims,
            remotes,
            stop: Some(stop),
            task: Some(task),
        }
    }

    fn controller(&self) -> ControllerClient<Channel> {
        ControllerClient::new(self.channel.clone())
    }

    fn node(&self) -> NodeClient<Channel> {
        NodeClient::new(self.channel.clone())
    }

    fn events(&self) -> Vec<String> {
        self.log.borrow().clone()
    }

    /// Waits until `count` events start with `prefix`.
    async fn until(&self, prefix: &str, count: usize) {
        let mut rx = self.log.subscribe();
        rx.wait_for(|l| l.iter().filter(|e| e.starts_with(prefix)).count() >= count)
            .await
            .unwrap();
    }

    /// The events so far that start with `prefix`. A child's exit is
    /// logged from the tap's own task, after the supervisor has seen it:
    /// wait for it with [`Driver::until`] before counting it.
    fn count(&self, prefix: &str) -> usize {
        self.events()
            .iter()
            .filter(|e| e.starts_with(prefix))
            .count()
    }

    fn target(&self, pod: &str) -> PathBuf {
        let target = self
            .layout
            .base
            .parent()
            .unwrap()
            .join("pods")
            .join(pod)
            .join("mount");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        target
    }

    /// The plugin stopped, then the node's hosts, as the hosts pod stops
    /// them: SIGTERM to each, its exit awaited.
    async fn stop(mut self) {
        let _ = self.stop.take().unwrap().send(());
        self.task.take().unwrap().await.unwrap();
        self.hosts.inner.terminate_all().await;
    }

    /// The plugin stopped (its control connections closed, its hosts left
    /// running) and started again over the same node and hosts.
    async fn restart(mut self) -> Self {
        let _ = self.stop.take().unwrap().send(());
        self.task.take().unwrap().await.unwrap();
        let launcher = Arc::new(Tap {
            inner: AgentfsLauncher::new(env!("CARGO_BIN_EXE_agentfs")),
            log: self.log.clone(),
        });
        let remotes = self.remotes.clone();
        Self::start_in(
            self.dir,
            self.layout,
            launcher,
            self.hosts,
            self.log,
            remotes,
        )
        .await
    }
}

/// The CSI handle of the claim whose PV is `pv`: its volume id.
fn handle_of(pv: &str) -> String {
    claim_id(pv).0.hyphenated().to_string()
}

fn mount_cap() -> VolumeCapability {
    VolumeCapability {
        access_mode: Some(AccessMode {
            mode: Mode::SingleNodeWriter as i32,
        }),
        access_type: Some(AccessType::Mount(MountVolume::default())),
    }
}

/// CreateVolume of `pvc-1` in namespace `apps`, claim `data`.
fn create_req(capacity: i64) -> CreateVolumeRequest {
    CreateVolumeRequest {
        name: "pvc-1".into(),
        capacity_range: Some(CapacityRange {
            required_bytes: capacity,
            limit_bytes: 0,
        }),
        volume_capabilities: vec![mount_cap()],
        parameters: [
            ("csi.storage.k8s.io/pvc/name", "data"),
            ("csi.storage.k8s.io/pvc/namespace", "apps"),
            ("csi.storage.k8s.io/pv/name", "pvc-1"),
        ]
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect(),
        ..Default::default()
    }
}

/// CreateVolume of the fork claim `name` of the claim `source`, with the
/// fork class's `extra` parameters.
fn fork_req(name: &str, source: &str, extra: &[(&str, &str)]) -> CreateVolumeRequest {
    let claim = format!("fork-{name}");
    let mut parameters: HashMap<String, String> = [
        ("fork", "true"),
        ("csi.storage.k8s.io/pvc/name", claim.as_str()),
        ("csi.storage.k8s.io/pvc/namespace", "apps"),
        ("csi.storage.k8s.io/pv/name", name),
    ]
    .iter()
    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
    .collect();
    parameters.extend(
        extra
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned())),
    );
    CreateVolumeRequest {
        name: name.into(),
        volume_capabilities: vec![mount_cap()],
        parameters,
        volume_content_source: Some(VolumeContentSource {
            r#type: Some(volume_content_source::Type::Volume(
                volume_content_source::VolumeSource {
                    volume_id: source.into(),
                },
            )),
        }),
        ..Default::default()
    }
}

fn publish_req(target: &Path, context: HashMap<String, String>) -> NodePublishVolumeRequest {
    publish_claim_req(&handle_of("pvc-1"), target, context)
}

fn publish_claim_req(
    claim: &str,
    target: &Path,
    context: HashMap<String, String>,
) -> NodePublishVolumeRequest {
    NodePublishVolumeRequest {
        volume_id: claim.into(),
        target_path: target.to_str().unwrap().into(),
        volume_capability: Some(mount_cap()),
        volume_context: context,
        ..Default::default()
    }
}

fn unpublish_req(target: &Path) -> NodeUnpublishVolumeRequest {
    unpublish_claim_req(&handle_of("pvc-1"), target)
}

fn unpublish_claim_req(claim: &str, target: &Path) -> NodeUnpublishVolumeRequest {
    NodeUnpublishVolumeRequest {
        volume_id: claim.into(),
        target_path: target.to_str().unwrap().into(),
    }
}

fn delete_req() -> DeleteVolumeRequest {
    delete_claim_req(&handle_of("pvc-1"))
}

fn delete_claim_req(claim: &str) -> DeleteVolumeRequest {
    DeleteVolumeRequest {
        volume_id: claim.into(),
        ..Default::default()
    }
}

/// The trees the source's hosts answered fork creates with, in order
/// (`fork/<n>`).
fn forked_trees(d: &Driver) -> Vec<String> {
    let prefix = format!(
        "line host {} {{\"forked\":{{\"tree\":\"",
        handle_of("pvc-1")
    );
    d.events()
        .iter()
        .filter_map(|e| {
            e.strip_prefix(&prefix)?
                .split('"')
                .next()
                .map(str::to_owned)
        })
        .collect()
}

/// The refs of the volume's history under `prefix`.
fn refs(state: &Path, prefix: &str) -> Vec<String> {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(state.join("history.git"))
        .args(["for-each-ref", "--format=%(refname)", prefix])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    text(&out.stdout).lines().map(str::to_owned).collect()
}

/// The volume context the kubelet sends with `podInfoOnMount`.
fn pod_info(volume_context: &HashMap<String, String>) -> HashMap<String, String> {
    let mut context = volume_context.clone();
    for (k, v) in [
        ("csi.storage.k8s.io/pod.name", "writer-0"),
        ("csi.storage.k8s.io/pod.namespace", "apps"),
        ("csi.storage.k8s.io/pod.uid", "u-1"),
        ("csi.storage.k8s.io/serviceAccount.name", "default"),
    ] {
        context.insert(k.into(), v.into());
    }
    context
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Every commit message of the root's history that touched `path`.
fn messages(state: &Path, path: &str) -> String {
    messages_at(&state.join("history.git"), "root", path)
}

/// Every commit message of `rev`'s history in `git_dir` that touched the
/// tree volume's `path`.
fn messages_at(git_dir: &Path, rev: &str, path: &str) -> String {
    let hash = Command::new("git")
        .args(["hash-object", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .and_then(|mut git| {
            git.stdin.take().unwrap().write_all(path.as_bytes())?;
            git.wait_with_output()
        })
        .unwrap();
    let hex = text(&hash.stdout).trim().to_owned();
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["log", "--format=%B", rev, "--"])
        .arg(format!("files/{}/{}/{path}", &hex[..2], &hex[2..4]))
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    text(&out.stdout)
}

/// The pids of processes running `agentfs --state <state> host`: hosts,
/// not their children. A child the host forks (a git child of a builder
/// batch) carries its parent's command line until it execs, so one caught
/// between its fork and its exec matches too; it is dropped by its parent.
fn host_pids(state: &Path) -> Vec<i32> {
    let mut matched = Vec::new();
    for entry in fs::read_dir("/proc").unwrap().filter_map(Result::ok) {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        let Ok(cmdline) = fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let args: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
        let at_state = args.windows(3).any(|w| {
            w[0] == b"--state" && w[1] == state.as_os_str().as_encoded_bytes() && w[2] == b"host"
        });
        if at_state {
            let parent = fs::read_to_string(entry.path().join("status"))
                .ok()
                .and_then(|status| {
                    status
                        .lines()
                        .find_map(|line| line.strip_prefix("PPid:"))
                        .and_then(|ppid| ppid.trim().parse::<i32>().ok())
                });
            matched.push((pid, parent));
        }
    }
    not_forked_from_one(&matched)
}

/// The pids of `matched` (each with its parent's pid) whose parent is not
/// itself in `matched`.
fn not_forked_from_one(matched: &[(i32, Option<i32>)]) -> Vec<i32> {
    matched
        .iter()
        .filter(|(_, parent)| !matched.iter().any(|(pid, _)| Some(*pid) == *parent))
        .map(|(pid, _)| *pid)
        .collect()
}

/// A host's child caught between its fork and its exec matches the host's
/// command line: it is not counted as a second host.
#[test]
fn a_hosts_forked_child_is_not_a_second_host() {
    use std::io::BufRead;
    let state = tempfile::tempdir().unwrap();
    // `sh -c SCRIPT --state <state> host`: the shell's command line ends as
    // a host's does. Its subshell is a fork that never execs: it says so,
    // then waits for the end of its parent's stdin.
    let mut host = Command::new("sh")
        .args([
            "-c",
            "exec 3<&0; (echo forked; read -r line <&3; :) & wait",
            "--state",
        ])
        .arg(state.path())
        .arg("host")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut said = String::new();
    std::io::BufReader::new(host.stdout.take().unwrap())
        .read_line(&mut said)
        .unwrap();
    assert_eq!(said, "forked\n");
    let pids = host_pids(state.path());
    drop(host.stdin.take());
    assert!(host.wait().unwrap().success());
    assert_eq!(pids, vec![i32::try_from(host.id()).unwrap()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_volume_makes_a_tree_volume_and_delete_keeps_it() {
    let d = Driver::start().await;
    let mut c = d.controller();
    let created = c
        .create_volume(create_req(1 << 30))
        .await
        .unwrap()
        .into_inner()
        .volume
        .unwrap();
    let v1 = handle_of("pvc-1");
    assert_eq!(created.volume_id, v1);
    assert_eq!(created.volume_context["exclude"], EXCLUDE);
    assert_eq!(created.volume_context["sqlite"], "true");
    let claim =
        identity::parse(&v1, &created.volume_context.clone().into_iter().collect()).unwrap();
    assert_eq!(claim.volume.name.as_str(), "apps.data.pvc-1");
    assert_eq!(claim.home, VolumeHome::Node);
    let state = d.layout.state(&v1);
    let Found::Volume(identity) = TreeStateArea::at(&state).inspect().unwrap() else {
        panic!("no tree volume at {}", state.display());
    };
    assert_eq!(identity.name.as_str(), "apps.data.pvc-1");
    let config = fs::read_to_string(state.join("config")).unwrap();
    let volume_config = d.layout.volume_settings(&v1);
    assert!(
        config.contains(&volume_config.display().to_string()),
        "{config}"
    );
    assert_eq!(
        fs::read_to_string(&volume_config).unwrap(),
        "[agentfs]\n\tpatchRemote = none\n"
    );
    let installed = state.join("history.git/info/exclude");
    assert_eq!(fs::read_to_string(&installed).unwrap(), EXCLUDE);
    assert_eq!(
        fs::read_to_string(state.join("history.git/info/attributes")).unwrap(),
        SQLITE_GROUP_ATTRIBUTES
    );
    assert!(d.layout.csi_json(&v1).exists());
    assert_eq!(d.count(&format!("spawn init {v1}")), 1);

    // Idempotent; another capacity is ALREADY_EXISTS.
    let again = c
        .create_volume(create_req(1 << 30))
        .await
        .unwrap()
        .into_inner()
        .volume
        .unwrap();
    assert_eq!(again, created);
    let err = c.create_volume(create_req(1 << 20)).await.unwrap_err();
    assert_eq!(err.code(), Code::AlreadyExists, "{err:?}");

    // The installed rules edited on the node: the host DeleteVolume starts
    // installs the claim's frozen rules again before it opens the volume.
    fs::write(&installed, "*.log\n").unwrap();
    c.delete_volume(delete_req()).await.unwrap();
    assert_eq!(d.count(&format!("spawn host {v1}")), 1, "{:?}", d.events());
    d.until(&format!("exit host {v1} exit code 0"), 1).await;
    assert_eq!(
        d.count(&format!("exit host {v1} exit code 0")),
        1,
        "the host drained and Volume released the volume: {:?}",
        d.events()
    );
    assert_eq!(fs::read_to_string(&installed).unwrap(), EXCLUDE);
    assert!(!d.layout.csi_json(&v1).exists());
    assert!(d.layout.retained_json(&v1).exists());
    assert!(matches!(
        TreeStateArea::at(&state).inspect().unwrap(),
        Found::Volume(_)
    ));
    // Gone already: done.
    c.delete_volume(delete_req()).await.unwrap();
    assert_eq!(d.count(&format!("spawn host {v1}")), 1);
    d.stop().await;
}

/// A fork claim is a keyed fork, under its handle, in its source's volume,
/// made on a host started for the call and stopped after it; a repeat
/// answers the same; DeleteVolume ends the fork by key, removes the
/// claim's directory, and is idempotent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fork_claim_is_a_keyed_fork_and_delete_ends_it() {
    let d = Driver::start().await;
    let v1 = handle_of("pvc-1");
    let mut c = d.controller();
    c.create_volume(create_req(1 << 30)).await.unwrap();
    let state = d.layout.state(&v1);
    let req = fork_req(
        "pvc-2",
        &v1,
        &[("landing", "automatic"), ("link", "linked")],
    );
    let created = c
        .create_volume(req.clone())
        .await
        .unwrap()
        .into_inner()
        .volume
        .unwrap();
    assert_eq!(created.volume_id, "pvc-2");
    assert_eq!(
        created.volume_context,
        HashMap::from([("source".to_owned(), v1.clone())])
    );
    assert_eq!(created.content_source, req.volume_content_source);
    let trees = forked_trees(&d);
    assert_eq!(trees.len(), 1, "{:?}", d.events());
    let fork_ref = format!("refs/agentfs/trees/{}", trees[0]);
    assert_eq!(refs(&state, &fork_ref), vec![fork_ref.clone()]);
    assert_eq!(d.count(&format!("spawn host {v1}")), 1);
    d.until(&format!("exit host {v1} exit code 0"), 1).await;
    assert_eq!(
        d.count(&format!("exit host {v1} exit code 0")),
        1,
        "the host started for the call stopped after it: {:?}",
        d.events()
    );
    let record = fs::read_to_string(d.layout.csi_json("pvc-2")).unwrap();
    assert!(record.contains("\"kind\": \"fork\""), "{record}");
    assert!(
        record.contains(&format!("\"source\": \"{v1}\"")),
        "{record}"
    );
    assert!(
        !d.layout.state("pvc-2").exists(),
        "a fork claim has no state"
    );

    // Idempotent: the same answer, no host.
    let again = c
        .create_volume(req.clone())
        .await
        .unwrap()
        .into_inner()
        .volume
        .unwrap();
    assert_eq!(again, created);
    assert_eq!(d.count(&format!("spawn host {v1}")), 1);

    c.delete_volume(delete_claim_req("pvc-2")).await.unwrap();
    assert!(!d.layout.volume_dir("pvc-2").exists());
    // The fork ended in the store: its key is not made again.
    let err = c.create_volume(req).await.unwrap_err();
    assert_eq!(err.code(), Code::AlreadyExists, "{err:?}");
    assert!(err.message().contains("ended"), "{}", err.message());
    assert!(!d.layout.csi_json("pvc-2").exists());
    // A host for each call, each stopped after it.
    assert_eq!(d.count(&format!("spawn host {v1}")), 3);
    d.until(&format!("exit host {v1} exit code 0"), 3).await;
    assert_eq!(d.count(&format!("exit host {v1} exit code 0")), 3);
    c.delete_volume(delete_claim_req("pvc-2")).await.unwrap();
    assert_eq!(
        d.count(&format!("spawn host {v1}")),
        3,
        "gone already: no host"
    );
    d.stop().await;
}

/// Trees refuses a fork claim that needs approval, writing nothing, and a
/// fork of a fork claim; each is INVALID_ARGUMENT with Trees' words.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approvals_and_forks_of_forks_are_refused_by_trees() {
    let d = Driver::start().await;
    let v1 = handle_of("pvc-1");
    let mut c = d.controller();
    c.create_volume(create_req(1 << 30)).await.unwrap();
    let state = d.layout.state(&v1);
    let before = refs(&state, "refs/agentfs/trees/");
    let err = c
        .create_volume(fork_req("pvc-2", &v1, &[("landing", "approval")]))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument, "{err:?}");
    assert!(
        err.message().contains("landing approvals are not built"),
        "{}",
        err.message()
    );
    assert!(!d.layout.csi_json("pvc-2").exists());
    assert_eq!(refs(&state, "refs/agentfs/trees/"), before, "no fork made");
    assert!(forked_trees(&d).is_empty(), "{:?}", d.events());

    c.create_volume(fork_req("pvc-3", &v1, &[])).await.unwrap();
    assert_eq!(forked_trees(&d).len(), 1, "{:?}", d.events());
    assert_eq!(refs(&state, "refs/agentfs/trees/").len(), before.len() + 1);

    let err = c
        .create_volume(fork_req("pvc-4", "pvc-3", &[]))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument, "{err:?}");
    assert!(
        err.message().contains("forks of forks are not built"),
        "{}",
        err.message()
    );
    assert!(!d.layout.csi_json("pvc-4").exists());
    assert_eq!(forked_trees(&d).len(), 1);
    d.stop().await;
}

/// The recording driver's volume directory: never served.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recording_format_volume_is_not_published() {
    let d = Driver::start().await;
    let v1 = handle_of("pvc-1");
    let state = d.layout.state(&v1);
    fs::create_dir_all(&state).unwrap();
    fs::write(state.join("journal"), "recording\n").unwrap();
    let target = d.target("p0");
    let err = d
        .node()
        .node_publish_volume(publish_req(&target, HashMap::new()))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    assert!(
        err.message().contains("recording-format"),
        "{}",
        err.message()
    );
    assert_eq!(d.count("spawn"), 0, "{:?}", d.events());
    d.stop().await;
}

/// The root tests, one after the other: ci/fuse-tests.sh runs this one
/// ignored test and checks that it ran.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs root and /dev/fuse: ci/fuse-tests.sh"]
async fn views_at_the_kubelet_target() {
    if !root_and_fuse() {
        return;
    }
    a_pod_view_at_the_kubelet_target().await;
    volumes_of_a_release_with_profiles_rebind().await;
    a_fork_claims_view_beside_its_source().await;
    a_held_close_stalls_only_its_claim().await;
    the_tracer_through_the_plugin().await;
}

fn root_and_fuse() -> bool {
    if !rustix::process::geteuid().is_root() || !Path::new("/dev/fuse").exists() {
        eprintln!("skipped: needs root and /dev/fuse (ci/fuse-tests.sh)");
        return false;
    }
    true
}

/// A pod's view at the kubelet target: a live agentfs mount, its writes
/// committed with the pod's trailers; one pod per claim; a killed host
/// comes back with the view live; NodeUnpublish leaves nothing; and
/// DeleteVolume keeps the volume.
async fn a_pod_view_at_the_kubelet_target() {
    let d = Driver::start().await;
    let v1 = handle_of("pvc-1");
    let created = d
        .controller()
        .create_volume(create_req(1 << 30))
        .await
        .unwrap()
        .into_inner()
        .volume
        .unwrap();
    let context = pod_info(&created.volume_context);
    let state = d.layout.state(&v1);
    let target = d.target("p0");
    // The installed rules edited on the node: the host the publish starts
    // installs the context's rules again before it opens the volume.
    fs::write(state.join("history.git/info/exclude"), "scratch/\n").unwrap();
    let mut n = d.node();
    n.node_publish_volume(publish_req(&target, context.clone()))
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(state.join("history.git/info/exclude")).unwrap(),
        EXCLUDE
    );
    assert_eq!(
        mount_state(&target).unwrap(),
        MountState::Live {
            source: "agentfs:apps.data.pvc-1".into()
        }
    );
    fs::write(target.join("notes.md"), "first\n").unwrap();

    // One pod per claim; the same target again is done already.
    let other = d.target("p1");
    let err = n
        .node_publish_volume(publish_req(&other, context.clone()))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    assert!(
        err.message()
            .contains("several pods on one volume are not built"),
        "{}",
        err.message()
    );
    n.node_publish_volume(publish_req(&target, context.clone()))
        .await
        .unwrap();
    assert_eq!(d.count(&format!("spawn host {v1}")), 1);

    // A killed host comes back: its view opened again over the stale mount.
    let pids = host_pids(&state);
    assert_eq!(pids.len(), 1, "{pids:?}");
    let killed = Command::new("kill")
        .args(["-9", &pids[0].to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    d.until(&format!("exit host {v1} killed by SIGKILL"), 1)
        .await;
    d.until(&format!("line host {v1} {{\"reconciled\""), 2)
        .await;
    assert_eq!(d.count(&format!("spawn host {v1}")), 2);
    assert!(
        matches!(mount_state(&target).unwrap(), MountState::Live { .. }),
        "{:?}",
        mount_state(&target)
    );
    assert_eq!(
        fs::read_to_string(target.join("notes.md")).unwrap(),
        "first\n"
    );
    fs::write(target.join("after.md"), "after the restart\n").unwrap();

    n.node_unpublish_volume(unpublish_req(&target))
        .await
        .unwrap();
    assert!(!target.exists(), "the target directory is removed");
    assert_eq!(
        agentfs_fuse::stale::agentfs_layers(&target).unwrap_or(0),
        0,
        "no agentfs mount is left"
    );
    d.until(&format!("exit host {v1} exit code 0"), 1).await;
    assert_eq!(
        d.count(&format!("exit host {v1} exit code 0")),
        1,
        "the host stopped after its last view: {:?}",
        d.events()
    );
    let first = messages(&state, "notes.md");
    assert!(first.contains("Agentfs-Pod: writer-0"), "{first}");
    assert!(first.contains("Agentfs-Namespace: apps"), "{first}");
    assert!(
        messages(&state, "after.md").contains("Agentfs-Pod: writer-0"),
        "the restarted view kept the pod"
    );

    d.controller().delete_volume(delete_req()).await.unwrap();
    assert!(d.layout.retained_json(&v1).exists());
    d.until(&format!("exit host {v1} exit code 0"), 2).await;
    assert_eq!(d.count(&format!("exit host {v1} exit code 0")), 2);
    let _ = &d.dir;
    d.stop().await;
}

/// A volume a release with named profiles made (its `csi.json` version 1)
/// after the upgrade: its PV's context with `profile` is refused naming the
/// key; a static PV with the six keys rebinds it, and its record is
/// written again at version 2.
async fn volumes_of_a_release_with_profiles_rebind() {
    let d = Driver::start().await;
    let v1 = handle_of("pvc-1");
    let created = d
        .controller()
        .create_volume(create_req(1 << 30))
        .await
        .unwrap()
        .into_inner()
        .volume
        .unwrap();
    fs::write(
        d.layout.csi_json(&v1),
        r#"{"v":1,"capacity_bytes":1073741824,"claim":{"kind":"volume","name":"apps.data.pvc-1","profile":"p"}}"#,
    )
    .unwrap();
    let mut n = d.node();
    let target = d.target("p0");
    let old: HashMap<String, String> = [
        ("profile".to_owned(), "p".to_owned()),
        (
            "identity".to_owned(),
            created.volume_context["identity"].clone(),
        ),
    ]
    .into_iter()
    .collect();
    let err = n
        .node_publish_volume(publish_req(&target, pod_info(&old)))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument, "{err:?}");
    assert!(err.message().contains("profile"), "{err:?}");
    n.node_publish_volume(publish_req(&target, pod_info(&created.volume_context)))
        .await
        .unwrap();
    fs::write(target.join("after-upgrade.md"), "kept\n").unwrap();
    n.node_unpublish_volume(unpublish_req(&target))
        .await
        .unwrap();
    d.until(&format!("exit host {v1} exit code 0"), 1).await;
    assert!(messages(&d.layout.state(&v1), "after-upgrade.md").contains("Agentfs-Pod: writer-0"));
    let record = fs::read_to_string(d.layout.csi_json(&v1)).unwrap();
    let record: serde_json::Value = serde_json::from_str(&record).unwrap();
    assert_eq!(record["v"], 2, "{record}");
    assert_eq!(
        record["claim"]["settings"]["mirrors"],
        serde_json::json!([]),
        "{record}"
    );
    d.stop().await;
}

/// A fork claim's pod beside its source's, on one host: its write lands in
/// the root with its own pod; one pod per fork claim; the source is in use
/// while only the fork's view is open; once the fork's view has closed, the
/// fork has had its writer.
async fn a_fork_claims_view_beside_its_source() {
    let d = Driver::start().await;
    let v1 = handle_of("pvc-1");
    let mut c = d.controller();
    let source = c
        .create_volume(create_req(1 << 30))
        .await
        .unwrap()
        .into_inner()
        .volume
        .unwrap();
    let fork = c
        .create_volume(fork_req("pvc-2", &v1, &[]))
        .await
        .unwrap()
        .into_inner()
        .volume
        .unwrap();
    let tree = forked_trees(&d).pop().unwrap();
    let state = d.layout.state(&v1);
    let (a, b) = (d.target("a"), d.target("b"));
    let mut n = d.node();
    n.node_publish_volume(publish_req(&a, pod_info(&source.volume_context)))
        .await
        .unwrap();
    let mut fork_pod = fork.volume_context.clone();
    for (k, v) in [
        ("csi.storage.k8s.io/pod.name", "forker-0"),
        ("csi.storage.k8s.io/pod.namespace", "apps"),
        ("csi.storage.k8s.io/pod.uid", "u-2"),
    ] {
        fork_pod.insert(k.into(), v.into());
    }
    n.node_publish_volume(publish_claim_req("pvc-2", &b, fork_pod.clone()))
        .await
        .unwrap();
    // CreateVolume's host, then one host for both views.
    assert_eq!(d.count(&format!("spawn host {v1}")), 2, "{:?}", d.events());
    assert_eq!(
        mount_state(&b).unwrap(),
        MountState::Live {
            source: format!("agentfs:apps.data.pvc-1:{tree}")
        }
    );
    fs::write(b.join("forked.md"), "from the fork\n").unwrap();

    // A killed host comes back with both views, the fork's writer rebound.
    let pids = host_pids(&state);
    assert_eq!(pids.len(), 1, "{pids:?}");
    let killed = Command::new("kill")
        .args(["-9", &pids[0].to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    d.until(&format!("exit host {v1} killed by SIGKILL"), 1)
        .await;
    d.until(&format!("line host {v1} {{\"reconciled\""), 3)
        .await;
    for at in [&a, &b] {
        assert!(
            matches!(mount_state(at).unwrap(), MountState::Live { .. }),
            "{at:?}: {:?}",
            d.events()
        );
    }
    fs::write(b.join("after-kill.md"), "after the kill\n").unwrap();

    // The plugin restarts with both pods running: the host goes on serving
    // both views, and the new plugin reconnects to it, starting none.
    let d = d.restart().await;
    assert_eq!(d.count(&format!("spawn host {v1}")), 3, "{:?}", d.events());
    let mut c = d.controller();
    let mut n = d.node();
    for at in [&a, &b] {
        assert!(
            matches!(mount_state(at).unwrap(), MountState::Live { .. }),
            "{at:?}: {:?}",
            d.events()
        );
    }
    assert_eq!(
        fs::read_to_string(b.join("after-kill.md")).unwrap(),
        "after the kill\n"
    );
    n.node_publish_volume(publish_claim_req("pvc-2", &b, fork_pod.clone()))
        .await
        .unwrap();
    fs::write(b.join("after-restart.md"), "after the restart\n").unwrap();

    // One pod per fork claim.
    let other = d.target("c");
    let err = n
        .node_publish_volume(publish_claim_req("pvc-2", &other, fork_pod.clone()))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    assert!(
        err.message()
            .contains("several pods on one volume are not built"),
        "{}",
        err.message()
    );

    // The source's own pod gone, the fork's keeps it in use.
    n.node_unpublish_volume(unpublish_req(&a)).await.unwrap();
    let err = c.delete_volume(delete_req()).await.unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    assert_eq!(
        err.message(),
        format!(
            "volume {v1} is in use on this node (published at {}); nothing deleted",
            b.display()
        )
    );
    assert!(d.layout.csi_json(&v1).exists(), "nothing deleted");

    // The last view closed: the host drains, and Volume releases only with
    // every queue empty, so its exit is the landing's event.
    n.node_unpublish_volume(unpublish_claim_req("pvc-2", &b))
        .await
        .unwrap();
    // CreateVolume's host and the one since the kill have exited, each
    // once: the restart was only a reconnect.
    d.until(&format!("exit host {v1} exit code 0"), 2).await;
    assert_eq!(
        d.count(&format!("exit host {v1} exit code 0")),
        2,
        "{:?}",
        d.events()
    );
    for file in ["forked.md", "after-kill.md", "after-restart.md"] {
        let landed = messages(&state, file);
        assert!(landed.contains("Agentfs-Pod: forker-0"), "{file}: {landed}");
    }

    // The fork has had its writer.
    let err = n
        .node_publish_volume(publish_claim_req("pvc-2", &b, fork_pod))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    assert_eq!(
        err.message(),
        "the fork of claim pvc-2 has had its writer: a fork claim serves one pod (docs/csi.md)"
    );

    // Through the source's view.
    n.node_publish_volume(publish_req(&a, pod_info(&source.volume_context)))
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(a.join("forked.md")).unwrap(),
        "from the fork\n"
    );
    n.node_unpublish_volume(unpublish_req(&a)).await.unwrap();
    c.delete_volume(delete_claim_req("pvc-2")).await.unwrap();
    c.delete_volume(delete_req()).await.unwrap();
    assert!(d.layout.retained_json(&v1).exists());
    d.stop().await;
}

/// A file held open in claim A's view keeps A's NodeUnpublish pending (its
/// close waits for the view's end). Meanwhile a second NodeUnpublish of A
/// is ABORTED at once, and a NodePublish of claim B, a fork claim on the
/// same volume and host, completes with its view live. Releasing the file
/// completes A's NodeUnpublish.
async fn a_held_close_stalls_only_its_claim() {
    let d = Driver::start().await;
    let v1 = handle_of("pvc-1");
    let mut c = d.controller();
    let source = c
        .create_volume(create_req(1 << 30))
        .await
        .unwrap()
        .into_inner()
        .volume
        .unwrap();
    let fork = c
        .create_volume(fork_req("pvc-2", &v1, &[]))
        .await
        .unwrap()
        .into_inner()
        .volume
        .unwrap();
    let (a, b) = (d.target("a"), d.target("b"));
    let mut n = d.node();
    n.node_publish_volume(publish_req(&a, pod_info(&source.volume_context)))
        .await
        .unwrap();
    fs::write(a.join("held.md"), "held\n").unwrap();
    let held = fs::File::open(a.join("held.md")).unwrap();
    let unpublish = tokio::spawn({
        let mut n = d.node();
        let a = a.clone();
        async move { n.node_unpublish_volume(unpublish_req(&a)).await }
    });
    d.until(&format!("send host {v1} {{\"op\":\"close\""), 1)
        .await;
    let err = n
        .node_unpublish_volume(unpublish_req(&a))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::Aborted, "{err:?}");

    let mut fork_pod = fork.volume_context.clone();
    for (k, v) in [
        ("csi.storage.k8s.io/pod.name", "forker-1"),
        ("csi.storage.k8s.io/pod.namespace", "apps"),
        ("csi.storage.k8s.io/pod.uid", "u-3"),
    ] {
        fork_pod.insert(k.into(), v.into());
    }
    n.node_publish_volume(publish_claim_req("pvc-2", &b, fork_pod))
        .await
        .unwrap();
    assert!(
        matches!(mount_state(&b).unwrap(), MountState::Live { .. }),
        "{:?}",
        d.events()
    );
    assert!(!unpublish.is_finished(), "A's close is still pending");

    drop(held);
    unpublish.await.unwrap().unwrap();
    assert!(!a.exists(), "the target directory is removed");
    n.node_unpublish_volume(unpublish_claim_req("pvc-2", &b))
        .await
        .unwrap();
    d.until(&format!("exit host {v1} exit code 0"), 2).await;
    c.delete_volume(delete_claim_req("pvc-2")).await.unwrap();
    c.delete_volume(delete_req()).await.unwrap();
    d.stop().await;
}

/// A remote-backed claim's PV name, as csi-provisioner makes it
/// (`pvc-<claim UID>`).
const HOME_PV: &str = "pvc-0b1c2d3e-4f50-6172-8394-a5b6c7d8e9f0";

/// The tracer through the plugin (docs/csi.md, "Remote-backed volumes"): a
/// claim homed on a local bare repository. NodePublish answers
/// UNAVAILABLE while the host lays the cache out, then OK with a live view;
/// a write is recorded and reaches the home; NodeUnpublish answers ABORTED
/// until the home holds every change and the line is released, then OK;
/// nothing of the claim is left on the node, and its cache is kept,
/// settled.
///
/// Mutation: map the host's `Aborted` to OK in the supervisor's
/// NodeUnpublish of a remote-backed claim.
async fn the_tracer_through_the_plugin() {
    let d = Driver::start().await;
    let root = d.dir.path().canonicalize().unwrap();
    let home = root.join("home.git");
    let made = Command::new("git")
        .args(["init", "-q", "--bare"])
        .arg(&home)
        .status()
        .unwrap();
    assert!(made.success());
    d.remotes.set(
        "home",
        &[
            (
                "config",
                &format!("[remote \"home\"]\n\turl = {}\n", home.display()),
            ),
            ("claimNamespaces", "apps"),
        ],
    );
    *d.claims.data_uid.lock().unwrap() = HOME_PV.to_owned();
    let request = CreateVolumeRequest {
        name: HOME_PV.into(),
        volume_capabilities: vec![VolumeCapability {
            access_mode: Some(AccessMode {
                mode: Mode::SingleNodeSingleWriter as i32,
            }),
            access_type: Some(AccessType::Mount(MountVolume::default())),
        }],
        parameters: [
            ("homeRemote", "home"),
            ("csi.storage.k8s.io/pvc/name", "data"),
            ("csi.storage.k8s.io/pvc/namespace", "apps"),
            ("csi.storage.k8s.io/pv/name", HOME_PV),
        ]
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect(),
        ..Default::default()
    };
    let created = d
        .controller()
        .create_volume(request)
        .await
        .unwrap()
        .into_inner()
        .volume
        .unwrap();
    let handle = created.volume_id.clone();
    let claim = identity::parse(
        &handle,
        &created.volume_context.clone().into_iter().collect(),
    )
    .unwrap();
    let id = claim.volume.id.0.hyphenated().to_string();
    let volume = claim.volume.name.as_str().to_owned();
    let line = format!("refs/agentfs/{volume}/v0/line");
    let cache = d.layout.node_state.join("caches").join(&id);
    let target = d.target("home-0");
    let mut publish = publish_claim_req(&handle, &target, pod_info(&created.volume_context));
    publish.volume_capability = created_capability();
    let mut n = d.node();

    // The kubelet asks again until the cache serves.
    let mut waited = Vec::new();
    loop {
        match n.node_publish_volume(publish.clone()).await {
            Ok(_) => break,
            Err(e) => {
                assert_eq!(e.code(), Code::Unavailable, "{e:?}");
                waited.push(e.code());
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
    }
    assert!(
        !waited.is_empty(),
        "the first publish waits for the lay-out"
    );
    assert!(
        matches!(mount_state(&target).unwrap(), MountState::Live { .. }),
        "{:?}",
        mount_state(&target)
    );
    assert!(
        fs::read_to_string(cache.join("phase.json"))
            .unwrap()
            .contains("\"serving\""),
        "the cache serves"
    );
    fs::write(target.join("homed.md"), "on the home\n").unwrap();

    // The kubelet asks again until the cache has settled on its home.
    let unpublish = unpublish_claim_req(&handle, &target);
    let mut answers = Vec::new();
    loop {
        match n.node_unpublish_volume(unpublish.clone()).await {
            Ok(_) => break,
            Err(e) => {
                assert!(
                    matches!(e.code(), Code::Aborted | Code::Unavailable),
                    "{e:?}"
                );
                answers.push(e.code());
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
    }
    assert_eq!(
        answers.first(),
        Some(&Code::Aborted),
        "the first unpublish waits for the release: {answers:?}"
    );
    assert!(!target.exists(), "the target directory is removed");
    assert!(
        fs::read_to_string(cache.join("phase.json"))
            .unwrap()
            .contains("\"settled\""),
        "the cache is kept on the node, settled"
    );
    assert!(
        !d.layout.volume_dir(&handle).exists(),
        "the claim's files are removed"
    );
    let released = Command::new("git")
        .arg("--git-dir")
        .arg(&home)
        .args(["log", "-1", "--format=%B", &line])
        .output()
        .unwrap();
    assert!(
        text(&released.stdout).contains("Agentfs-Line-State: released"),
        "{}",
        text(&released.stdout)
    );
    let written = messages_at(&home, &format!("refs/agentfs/{volume}/v0/root"), "homed.md");
    assert!(written.contains("Agentfs-Pod: writer-0"), "{written}");
    d.stop().await;
}

/// A remote-backed claim's capability: ReadWriteOncePod.
fn created_capability() -> Option<VolumeCapability> {
    Some(VolumeCapability {
        access_mode: Some(AccessMode {
            mode: Mode::SingleNodeSingleWriter as i32,
        }),
        access_type: Some(AccessType::Mount(MountVolume::default())),
    })
}
