//! `agentfs-csi`: the agentfs CSI driver (docs/csi.md).
//!
//! Runs in the node DaemonSet on every node, privileged, beside
//! csi-provisioner (`--node-deployment`) and node-driver-registrar, and
//! serves the Identity, Controller and Node services. Its base path must
//! be on the node's own disk: a network filesystem is refused before
//! anything is served. It takes the node lock, connects to the node's host
//! keeper and reconnects to its running hosts before it serves; it stops no
//! host when it ends, and exits 1 when the keeper is gone (its next start
//! opens every view again). As `agentfs-csi hosts` it is the host keeper,
//! the one process of the hosts DaemonSet's pod
//! (docs/csi.md). With `--controller-only` it runs in the controller
//! Deployment beside external-attacher and serves only Identity and the
//! attach step (`agentfs_csi::attach`).
//!
//! In the chart's git server's pod it runs as `agentfs-csi server-setup`
//! (the pod's init step) and `agentfs-csi server-admin serve` (the admin
//! service); the operator runs the admin's other commands there
//! (docs/runbooks/home-server.md).

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;

use agentfs_contracts::units::duration_arg;

use agentfs_contracts::identity::{InstallId, ServerPath};
use agentfs_csi::attach::AttachService;
use agentfs_csi::controller::ControllerService;
use agentfs_csi::disk::NodeName;
use agentfs_csi::disk_holding::DiskHolding;
use agentfs_csi::disk_objects::HelperImage;
use agentfs_csi::hosts::take_run_lock;
use agentfs_csi::identity::IdentityService;
use agentfs_csi::keeper::KeeperConfig;
use agentfs_csi::keeper_client::{KeeperClient, KeeperClientError};
use agentfs_csi::keeper_protocol::Release;
use agentfs_csi::kube::{Api, Kube, KubeError};
use agentfs_csi::launcher::{AgentfsLauncher, PluginIdentity};
use agentfs_csi::layout::{Layout, validate_node};
use agentfs_csi::mounter::KernelMounter;
use agentfs_csi::node::NodeService;
use agentfs_csi::node_disk::{LiveNodeDisks, NodeKernel};
use agentfs_csi::node_switch::{NodeSwitch, RolloutState, SwitchEvent, SwitchState, SwitchStep};
use agentfs_csi::rollout::NodeRollout;
use agentfs_csi::server;
use agentfs_csi::server_admin::{Admin, ServerRoot};
use agentfs_csi::server_home::ServerConfig;
use agentfs_csi::supervisor::{Backoff, NodeConfig, Supervisor};
use agentfs_os::durable::Durable;

/// The agentfs CSI driver.
#[derive(Debug, Parser)]
#[command(version, about)]
struct Cli {
    /// The CSI socket.
    #[arg(long, env = "CSI_ENDPOINT", default_value = "unix:///csi/csi.sock")]
    endpoint: String,
    /// This node's name: `spec.nodeName`. Required, except with
    /// `--controller-only`.
    #[arg(long, env = "NODE_NAME", default_value = "")]
    node_id: String,
    /// Serve only the Identity service and the attach step
    /// (ControllerPublish, ControllerUnpublish), holding no volume: the
    /// controller Deployment, beside external-attacher. Every other flag
    /// but `--endpoint`, and `--disks-namespace` with `--pod` and
    /// `--namespace`, is unused.
    #[arg(long)]
    controller_only: bool,
    /// Where this node's volumes live: a directory on the node's own disk
    /// (a network filesystem is refused).
    #[arg(long, default_value = "/var/lib/agentfs-csi/volumes")]
    base_path: PathBuf,
    /// The node's records of published volumes; must survive plugin
    /// restarts.
    #[arg(long, default_value = "/var/lib/agentfs-csi/node")]
    node_state: PathBuf,
    /// The `agentfs` binary the node plugin runs.
    #[arg(long, default_value = "/usr/local/bin/agentfs")]
    agentfs_bin: PathBuf,
    /// The longest delay between restarts of a crashed host.
    #[arg(long, default_value = "30s", value_parser = duration_arg)]
    backoff_max: Duration,
    /// The plugin pod's name, for its children's identity.
    #[arg(long, env = "AGENTFS_CSI_POD", default_value = "")]
    pod: String,
    /// The plugin pod's namespace.
    #[arg(long, env = "AGENTFS_CSI_NAMESPACE", default_value = "")]
    namespace: String,
    /// The chart's git server (`https://host:port`): the home of
    /// `homeRemote: agentfs-server`. Empty: this plugin reaches none.
    #[arg(long, default_value = "")]
    server_url: String,
    /// The chart's git server's CA (PEM), read at each use; while it is
    /// missing, server-homed calls are UNAVAILABLE.
    #[arg(long, default_value = "/etc/agentfs-csi/server-ca/ca.crt")]
    server_ca: PathBuf,
    /// The namespace of volumes' own disks (`baseStorageClass`): their
    /// claims and their helpers. Empty: no volume gets one.
    #[arg(long, env = "AGENTFS_CSI_DISKS_NAMESPACE", default_value = "")]
    disks_namespace: String,
    /// The kubelet's directory, where it mounts every pod's volumes.
    #[arg(long, default_value = "/var/lib/kubelet")]
    kubelet_dir: PathBuf,
    #[command(subcommand)]
    command: Option<Command>,
}

/// The chart's git server's commands, run in its pod.
#[derive(Debug, clap::Subcommand)]
enum Command {
    /// The server's setup, its pod's init step: the default certificate and
    /// its CA's ConfigMap, and this install's login Secret.
    ServerSetup(SetupArgs),
    /// The server's admin service (`serve`), and the operator's commands
    /// on its repositories and logins.
    ServerAdmin(AdminArgs),
    /// The host keeper: the hosts pod's one process, which starts and
    /// parents every volume's `agentfs host` on its node and reports their
    /// exits to the node plugin. It reads `--base-path`, `--node-state`,
    /// `--agentfs-bin`, `--node-id`, `--pod` and `--namespace`.
    Hosts,
    /// The helper pod's one process: it keeps the base disk mounted at
    /// `disk` open for its volume's hosts, and at SIGTERM ends once the
    /// last of them has.
    Helper {
        /// Where the pod mounts the disk.
        disk: PathBuf,
    },
}

#[derive(Debug, clap::Args)]
struct SetupArgs {
    /// The server's claim.
    #[arg(long, default_value = "/srv/git")]
    root: PathBuf,
    /// The namespace the CA's ConfigMap and the install's Secret go in.
    #[arg(long, env = "AGENTFS_CSI_NAMESPACE")]
    namespace: String,
    /// This install's name on the server (a DNS label).
    #[arg(long)]
    install: String,
    /// Where the server's certificate comes from: `generated` (made here,
    /// its CA published) or `external` (a Secret the server mounts).
    #[arg(long, value_enum, default_value = "generated")]
    tls: agentfs_csi::server_setup::TlsSource,
    /// A DNS name of the default certificate; repeatable.
    #[arg(long = "name")]
    names: Vec<String>,
    /// The `git` program.
    #[arg(long, default_value = "git")]
    git: PathBuf,
}

#[derive(Debug, clap::Args)]
struct AdminArgs {
    /// The server's claim.
    #[arg(long, default_value = "/srv/git")]
    root: PathBuf,
    /// The `git` program.
    #[arg(long, default_value = "git")]
    git: PathBuf,
    /// The directory the git server's containers share.
    #[arg(long, default_value = agentfs_os::durable::SHARED)]
    shared: PathBuf,
    #[command(subcommand)]
    command: AdminCommand,
}

#[derive(Debug, clap::Subcommand)]
enum AdminCommand {
    /// Serve the admin requests on a Unix socket, for nginx.
    Serve {
        #[arg(long, default_value = "/run/git-server/admin/admin.sock")]
        socket: PathBuf,
    },
    /// The repositories of an install: each one's path, volume, role and
    /// login users.
    List { install: String },
    /// The installs: `install add <name>` adds one and prints its login;
    /// `install rotate <name>` prints a new one, the old one refused.
    #[command(subcommand)]
    Install(InstallCommand),
    /// A volume's login rotated in two steps: `rotate begin` adds the next
    /// generation and prints its credentials file once; `rotate finish`
    /// removes the older generations once the home allows it, else exits
    /// 75 and is run again.
    #[command(subcommand)]
    Rotate(RotateCommand),
    /// Delete one `fenced/*` or `diverged/*` save of a volume's repository,
    /// once its contents are kept elsewhere; prints the commit it named.
    /// Any other ref is refused.
    Resolve {
        /// The repository, `<install>/<id>.git`.
        #[arg(long)]
        repository: String,
        /// The save's full ref name.
        #[arg(long = "ref")]
        name: String,
    },
}

#[derive(Debug, clap::Subcommand)]
enum RotateCommand {
    /// Add the login's next generation; prints its credentials file.
    Begin(RotateArgs),
    /// Remove the login's older generations, or exit 75 while the home
    /// still needs them.
    Finish(RotateArgs),
}

#[derive(Debug, clap::Args)]
struct RotateArgs {
    /// The repository, `<install>/<id>.git`.
    #[arg(long)]
    repository: String,
    /// Which login: `writer` (the volume's host) or `producer`.
    #[arg(long, value_enum)]
    kind: Kind,
}

/// A login's kind, as the operator names it.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum Kind {
    Writer,
    Producer,
}

impl From<Kind> for agentfs_contracts::identity::LoginKind {
    fn from(kind: Kind) -> Self {
        match kind {
            Kind::Writer => Self::Writer,
            Kind::Producer => Self::Producer,
        }
    }
}

/// `rotate finish`'s exit status while the home still needs an older login
/// (EX_TEMPFAIL): run it again later.
const ROTATION_PENDING: i32 = 75;

#[derive(Debug, clap::Subcommand)]
enum InstallCommand {
    /// Add an install, refused when the name is taken; prints its login.
    Add { name: String },
    /// A new login for an install, the old one refused at once; prints it.
    Rotate { name: String },
}

fn main() -> ExitCode {
    // Before tokio's threads start: arenas made before it stay.
    agentfs_os::allocator::limit_arenas();
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("agentfs-csi: the async runtime did not start: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("agentfs-csi: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<(), String> {
    match cli.command {
        Some(Command::ServerSetup(args)) => return server_setup(args).await,
        Some(Command::ServerAdmin(args)) => return server_admin(args).await,
        Some(Command::Hosts) => return keeper(&cli).await,
        Some(Command::Helper { disk }) => {
            return agentfs_csi::helper::run(&disk, shutdown_signal())
                .await
                .map_err(|e| format!("{}: {e}", disk.display()));
        }
        None => {}
    }
    let socket = server::parse_endpoint(&cli.endpoint).map_err(|e| e.to_string())?;
    if cli.controller_only {
        eprintln!(
            "agentfs-csi {} serving the attach step on {} (the controller; it holds no volume)",
            env!("CARGO_PKG_VERSION"),
            socket.display()
        );
        let attach = AttachService {
            disks: disk_holding(&cli).await?,
        };
        let bound = server::bind(&socket).map_err(|e| e.to_string())?;
        return bound
            .serve_attach(IdentityService::new(), attach, shutdown_signal())
            .await
            .map_err(|e| e.to_string());
    }
    let node_id = cli.node_id.clone();
    if node_id.is_empty() {
        return Err("--node-id (or NODE_NAME) is required".into());
    }
    let signalled = shutdown_signal();
    validate_node(&node_id).map_err(|e| e.to_string())?;
    // Volumes live on this node's own disk: a network filesystem is
    // refused before anything is served, naming its type.
    std::fs::create_dir_all(&cli.base_path)
        .map_err(|e| agentfs_csi::volume::chain(&e))
        .and_then(|()| {
            agentfs_os::shared_fs::network_filesystem(&cli.base_path)
                .map_err(|e| agentfs_csi::volume::chain(&e))
        })
        .and_then(|network| match network {
            None => Ok(()),
            Some(mount) => Err(format!(
                "it is on {} ({} at {}), a network filesystem: each node keeps its volumes \
                 on its own disk; use a local directory, ideally on a disk of its \
                 own",
                mount.fstype,
                mount.source,
                mount.mountpoint.display()
            )),
        })
        .map_err(|e| format!("base path {}: {e}", cli.base_path.display()))?;
    let layout = Layout {
        base: cli.base_path.clone(),
        node_state: cli.node_state.clone(),
    };
    let mut cfg = NodeConfig::new(node_id.clone(), layout.clone());
    cfg.plugin = PluginIdentity {
        namespace: cli.namespace.clone(),
        pod: cli.pod.clone(),
        node: node_id.clone(),
    };
    cfg.backoff = Backoff {
        max: cli.backoff_max,
        ..Backoff::default()
    };
    // The remote objects, Secrets of the plugin's own namespace, read with
    // its token; outside a pod, none (only classes naming no remote serve).
    let kube = Kube::in_cluster();
    let disks = node_disks(&cli, &node_id, &layout, &kube)?;
    if let Some(disks) = &disks {
        cfg.disks = Arc::new(disks.clone());
        cfg.starts = disks.starts.clone();
    }
    match kube {
        Ok(kube) if !cli.namespace.is_empty() => {
            cfg.claims = Arc::new(agentfs_csi::bound_claim::LiveBoundClaims { kube: kube.clone() });
            cfg.remotes = Arc::new(agentfs_csi::remotes::LiveRemotes {
                kube,
                namespace: cli.namespace.clone(),
            });
        }
        Ok(_) => eprintln!("no remote object is read: AGENTFS_CSI_NAMESPACE is not set"),
        Err(e) => eprintln!("no remote object is read: {e}"),
    }
    if !cli.server_url.is_empty() {
        if !cli.server_url.starts_with("https://") {
            return Err(format!(
                "--server-url {}: the chart's git server is reached over HTTPS only",
                cli.server_url
            ));
        }
        cfg.server = Some(ServerConfig {
            url: cli.server_url.clone(),
            ca: cli.server_ca.clone(),
        });
    }
    // One supervisor per node: a second plugin pod (a delete and its
    // replacement) waits here, and its CSI socket is not bound meanwhile.
    let lock = layout.supervisor_lock();
    let _node_lock = take_run_lock(&lock)
        .await
        .map_err(|e| format!("taking the node lock {}: {e}", lock.display()))?;
    // This node's ended helpers wait for it, whatever becomes of the hosts.
    if let Some(disks) = disks {
        tokio::spawn(disks.release_loop());
    }
    let release = Release::of_this_binary().map_err(|e| format!("reading this binary: {e}"))?;
    let (keeper, running) = match KeeperClient::connect(&layout, &release).await {
        Ok(connected) => connected,
        Err(e @ KeeperClientError::OtherRelease { hosts: 0, .. }) => {
            // Nothing on the node is in use: it switches at once.
            return switch_at_once(&cli, &node_id, e, signalled).await;
        }
        Err(e @ KeeperClientError::OtherRelease { .. }) => {
            return Err(refuse_other_release(&cli, &node_id, e).await);
        }
        Err(e) => return Err(e.to_string()),
    };
    eprintln!(
        "connected to the host keeper: {} host(s) running",
        running.len()
    );
    let launcher = Arc::new(AgentfsLauncher::new(cli.agentfs_bin.clone()));
    let supervisor = Supervisor::new(
        cfg,
        launcher,
        Arc::new(keeper.clone()),
        Arc::new(KernelMounter),
    );
    let report = supervisor.reconcile(running).await;
    eprintln!(
        "reconciled: {} host(s) reconnected, {} host(s) started, {} view(s) opened again, {} \
         record(s) dropped, {} unsettled cache(s) given a host, {} unreadable",
        report.reconnected,
        report.hosts,
        report.views,
        report.dropped,
        report.caches,
        report.unreadable.len()
    );
    watch_evictions(&layout, &node_id, &cli.agentfs_bin);
    let abandoned = Arc::new(tokio::sync::Notify::new());
    watch_rollout(&cli, &node_id, &supervisor, &abandoned);
    eprintln!(
        "agentfs-csi {} serving on {} for node {node_id} (base path {})",
        env!("CARGO_PKG_VERSION"),
        socket.display(),
        layout.base.display()
    );
    let gone = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let lost = keeper.lost();
    let stop = {
        let gone = gone.clone();
        let supervisor = supervisor.clone();
        async move {
            tokio::pin!(signalled);
            tokio::select! {
                () = &mut signalled => return,
                () = lost => {}
            }
            if supervisor.switch_state() == SwitchState::Switching {
                // The switch deleted the hosts pod: this pod's delete follows.
                eprintln!(
                    "the host keeper is gone with the hosts pod the node's switch deleted; this \
                     plugin's pod is deleted next"
                );
                tokio::select! {
                    () = &mut signalled => return,
                    () = abandoned.notified() => {}
                }
            }
            eprintln!(
                "the host keeper is gone: every host with it; exiting to open the views again"
            );
            gone.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    };
    let result = match server::bind(&socket) {
        Ok(bound) => {
            bound
                .serve(
                    IdentityService::new(),
                    ControllerService::new(layout, node_id, supervisor.clone()),
                    NodeService::new(supervisor.clone()),
                    stop,
                )
                .await
        }
        Err(e) => Err(e),
    };
    supervisor.shutdown().await;
    result.map_err(|e| e.to_string())?;
    if gone.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("the host keeper is gone".into());
    }
    Ok(())
}

/// This node's part of volumes' own disks; none when it was not told where
/// they are.
fn node_disks(
    cli: &Cli,
    node_id: &str,
    layout: &Layout,
    kube: &Result<Kube, KubeError>,
) -> Result<Option<LiveNodeDisks>, String> {
    if cli.disks_namespace.is_empty() {
        return Ok(None);
    }
    let kube = kube
        .as_ref()
        .map_err(|e| format!("--disks-namespace: {e}"))?;
    LiveNodeDisks::new(
        Arc::new(kube.clone()),
        cli.disks_namespace.clone(),
        NodeName(node_id.to_owned()),
        layout.clone(),
        cli.kubelet_dir.clone(),
        Arc::new(NodeKernel),
    )
    .map(Some)
    .map_err(|e| format!("reading this node's boot id: {e}"))
}

/// What the controller moves volumes' own disks with; none when it was not
/// told where they are. The helpers it makes run the image of its own pod.
async fn disk_holding(cli: &Cli) -> Result<Option<DiskHolding>, String> {
    if cli.disks_namespace.is_empty() {
        return Ok(None);
    }
    if cli.pod.is_empty() || cli.namespace.is_empty() {
        return Err("--disks-namespace needs --pod and --namespace".into());
    }
    let kube = Kube::in_cluster().map_err(|e| e.to_string())?;
    let own = format!("/api/v1/namespaces/{}/pods/{}", cli.namespace, cli.pod);
    let image = Api::get(&kube, &own)
        .await
        .map_err(|e| format!("reading this pod: {e}"))?
        .as_ref()
        .and_then(HelperImage::of_pod)
        .ok_or_else(|| {
            format!("{own} has no container agentfs-csi: which image do helpers run?")
        })?;
    Ok(Some(DiskHolding::new(
        Arc::new(kube),
        cli.disks_namespace.clone(),
        image,
    )))
}

/// `agentfs-csi hosts`: the host keeper of this node, until SIGTERM or
/// SIGINT; then every host is stopped and awaited.
async fn keeper(cli: &Cli) -> Result<(), String> {
    if cli.node_id.is_empty() {
        return Err("--node-id (or NODE_NAME) is required".into());
    }
    validate_node(&cli.node_id).map_err(|e| e.to_string())?;
    let config = KeeperConfig {
        layout: Layout {
            base: cli.base_path.clone(),
            node_state: cli.node_state.clone(),
        },
        identity: PluginIdentity {
            namespace: cli.namespace.clone(),
            pod: cli.pod.clone(),
            node: cli.node_id.clone(),
        },
        launcher: Arc::new(AgentfsLauncher::new(cli.agentfs_bin.clone())),
    };
    eprintln!(
        "agentfs-csi {} host keeper for node {} (node state {})",
        env!("CARGO_PKG_VERSION"),
        cli.node_id,
        cli.node_state.display()
    );
    let shutdown = shutdown_signal();
    agentfs_csi::keeper::serve(config, shutdown)
        .await
        .map_err(|e| e.to_string())
}

/// The first delay before an API watch starts again after a failure.
const BACKOFF_FIRST: Duration = Duration::from_secs(5);
/// The longest delay, once a watch keeps failing.
const BACKOFF_MOST: Duration = Duration::from_secs(300);

/// The eviction watch (`agentfs_csi::evict`), on its own task: started
/// again after a failure on a backoff that doubles to five minutes, as
/// only a failing API server backs off. Outside a pod it is not run.
fn watch_evictions(layout: &Layout, node: &str, agentfs: &std::path::Path) {
    const FIRST: Duration = BACKOFF_FIRST;
    const MOST: Duration = BACKOFF_MOST;
    let kube = match agentfs_csi::kube::Kube::in_cluster() {
        Ok(kube) => kube,
        Err(e) => {
            eprintln!("settled caches of remote-backed volumes are not evicted on this node: {e}");
            return;
        }
    };
    let (layout, node, agentfs) = (layout.clone(), node.to_owned(), agentfs.to_path_buf());
    tokio::spawn(async move {
        let mut delay = FIRST;
        loop {
            let watch =
                agentfs_csi::evict::EvictWatch::new(layout.clone(), kube.clone(), agentfs.clone())
                    .with_node(node.clone());
            let started = std::time::Instant::now();
            if let Err(e) = watch.run().await {
                if started.elapsed() > MOST {
                    delay = FIRST;
                }
                eprintln!(
                    "the eviction watch of settled caches stopped: {e}; it starts again in \
                     {delay:?}"
                );
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(MOST);
            }
        }
    });
}

/// This node's rollout, as the plugin pod `cli.pod` sees it; none outside a
/// pod.
fn node_rollout(cli: &Cli, node: &str) -> Result<NodeRollout, String> {
    if cli.pod.is_empty() || cli.namespace.is_empty() {
        return Err("AGENTFS_CSI_POD and AGENTFS_CSI_NAMESPACE are not set".into());
    }
    let kube = agentfs_csi::kube::Kube::in_cluster().map_err(|e| e.to_string())?;
    Ok(NodeRollout::new(
        kube,
        cli.namespace.clone(),
        node.to_owned(),
        cli.pod.clone(),
    ))
}

/// The rollout watch (`agentfs_csi::rollout`) feeding the node's switch,
/// on its own task, started again after a failure on the eviction watch's
/// backoff; and the switch's steps carried out on another: a delete that
/// fails is reported back, and a failed delete of this plugin's pod after
/// its hosts pod's wakes `abandoned` (the keeper is gone: the plugin
/// exits). Outside a pod neither runs.
fn watch_rollout(
    cli: &Cli,
    node: &str,
    supervisor: &Arc<Supervisor>,
    abandoned: &Arc<tokio::sync::Notify>,
) {
    let rollout = match node_rollout(cli, node) {
        Ok(rollout) => rollout,
        Err(e) => {
            eprintln!("this node does not switch to a new release by itself: {e}");
            return;
        }
    };
    let (states, mut received) = tokio::sync::mpsc::channel(8);
    {
        let rollout = rollout.clone();
        tokio::spawn(async move {
            let mut delay = BACKOFF_FIRST;
            loop {
                let started = std::time::Instant::now();
                match rollout.watch(states.clone()).await {
                    Ok(()) => return,
                    Err(e) => {
                        if started.elapsed() > BACKOFF_MOST {
                            delay = BACKOFF_FIRST;
                        }
                        eprintln!(
                            "the watch of this node's agentfs pods stopped: {e}; it starts again \
                             in {delay:?}"
                        );
                        tokio::time::sleep(delay).await;
                        delay = (delay * 2).min(BACKOFF_MOST);
                    }
                }
            }
        });
    }
    {
        let supervisor = supervisor.clone();
        tokio::spawn(async move {
            while let Some(state) = received.recv().await {
                supervisor.on_switch(SwitchEvent::Rollout(state));
            }
        });
    }
    let mut steps = supervisor.switch_steps();
    let (supervisor, abandoned) = (supervisor.clone(), abandoned.clone());
    tokio::spawn(async move {
        while let Some(step) = steps.recv().await {
            match carry_out(&rollout, &step).await {
                Carried::Done => {}
                Carried::Failed => supervisor.on_switch(SwitchEvent::DeleteFailed),
                Carried::HostsOnly => {
                    supervisor.on_switch(SwitchEvent::DeleteFailed);
                    abandoned.notify_one();
                }
            }
        }
    });
}

/// How far a step of the switch went.
enum Carried {
    Done,
    /// Nothing was deleted.
    Failed,
    /// The hosts pod was deleted, this plugin's pod not.
    HostsOnly,
}

/// Carries out one step of the node's switch, logging each delete.
async fn carry_out(rollout: &NodeRollout, step: &SwitchStep) -> Carried {
    let delete = |pod: &agentfs_csi::node_switch::NodePod, what: &'static str| {
        let (rollout, pod) = (rollout.clone(), pod.clone());
        async move {
            eprintln!("deleting {what} {} for the node's switch", pod.name);
            match rollout.delete(&pod).await {
                Ok(()) => true,
                Err(e) => {
                    eprintln!("{what} {} was not deleted: {e}", pod.name);
                    false
                }
            }
        }
    };
    match step {
        SwitchStep::DeletePlugin(plugin) => {
            if delete(plugin, "this plugin's pod").await {
                Carried::Done
            } else {
                Carried::Failed
            }
        }
        SwitchStep::DeleteBoth { hosts, plugin } => {
            if !delete(hosts, "the hosts pod").await {
                Carried::Failed
            } else if delete(plugin, "this plugin's pod").await {
                Carried::Done
            } else {
                Carried::HostsOnly
            }
        }
    }
}

/// A keeper of another release with no host: nothing on the node is in
/// use, so the node switches at once, by the first rollout state: the
/// outdated pods deleted, then this plugin waits for its own pod's delete.
/// When neither pod is outdated, `refused` stands.
async fn switch_at_once(
    cli: &Cli,
    node: &str,
    refused: KeeperClientError,
    signalled: impl std::future::Future<Output = ()>,
) -> Result<(), String> {
    let (rollout, state) = match first_rollout(cli, node).await {
        Ok(read) => read,
        Err(e) => return Err(format!("{refused}; it does not switch by itself: {e}")),
    };
    let current = both_current(&state).then(|| another_build(node, &refused, &state));
    let step = NodeSwitch::new(std::collections::BTreeSet::new()).on(SwitchEvent::Rollout(state));
    let Some(step) = step else {
        return Err(current.unwrap_or_else(|| refused.to_string()));
    };
    eprintln!("{refused}; it runs no host, so the node switches at once");
    match carry_out(&rollout, &step).await {
        Carried::Done => {
            signalled.await;
            Ok(())
        }
        Carried::Failed | Carried::HostsOnly => Err("the node's switch failed".into()),
    }
}

/// The node's first rollout state, read once.
async fn first_rollout(cli: &Cli, node: &str) -> Result<(NodeRollout, RolloutState), String> {
    let rollout = node_rollout(cli, node)?;
    let (states, mut received) = tokio::sync::mpsc::channel(1);
    let watch = {
        let rollout = rollout.clone();
        tokio::spawn(async move { rollout.watch(states).await })
    };
    let first = received.recv().await;
    drop(received);
    match first {
        Some(state) => Ok((rollout, state)),
        None => Err(format!(
            "its pods were not read: {}",
            match watch.await {
                Ok(Err(e)) => e.to_string(),
                _ => "the watch ended".to_owned(),
            }
        )),
    }
}

/// Whether both of the node's pods run their DaemonSets' current
/// templates: no switch is due, so a keeper of another build was not
/// started by another release's template.
fn both_current(state: &RolloutState) -> bool {
    !state.plugin.outdated
        && !state.hosts_pending
        && state.hosts.as_ref().is_some_and(|h| !h.outdated)
}

/// A keeper of another build that runs hosts: the plugin does not replace
/// it. When both pods run their current templates, the cause is named
/// ([`another_build`]); otherwise the refusal stands, or its pods could not
/// be read.
async fn refuse_other_release(cli: &Cli, node: &str, refused: KeeperClientError) -> String {
    match first_rollout(cli, node).await {
        Ok((_, state)) if both_current(&state) => another_build(node, &refused, &state),
        Ok(_) => refused.to_string(),
        Err(e) => format!("{refused}; {e}"),
    }
}

/// The exit of a plugin whose keeper is another build while both pods run
/// their DaemonSets' current templates. Both pods naming one image: it
/// resolved to two builds (a mutable tag such as `latest` pulled again).
/// Two images: the two DaemonSets were changed apart (one release applied
/// to one of them). Either image unknown: the refusal stands.
fn another_build(node: &str, refused: &KeeperClientError, state: &RolloutState) -> String {
    let KeeperClientError::OtherRelease {
        keeper,
        plugin,
        hosts,
    } = refused
    else {
        return refused.to_string();
    };
    let (Some(plugin_image), Some(hosts_image)) = (
        state.plugin.image.as_deref(),
        state.hosts.as_ref().and_then(|h| h.image.as_deref()),
    ) else {
        return refused.to_string();
    };
    let short = |release: &str| release.chars().take(12).collect::<String>();
    let replace = if *hosts == 0 {
        "It runs no host, yet no switch is due".to_owned()
    } else {
        format!("The keeper runs {hosts} host(s), so the plugin does not replace it")
    };
    if plugin_image != hosts_image {
        return format!(
            "node {node}: this plugin's agentfs-csi (sha256 {}, image {plugin_image}) is another \
             build than the host keeper's (sha256 {}, image {hosts_image}): the two DaemonSets \
             name different images, so one was changed without the other. {replace}. Apply one \
             release to both DaemonSets (docs/runbooks/upgrading-the-csi-driver.md \"A plugin \
             refuses its hosts pod\").",
            short(plugin),
            short(keeper),
        );
    }
    format!(
        "node {node}: this plugin's agentfs-csi (sha256 {}) is another build than the host \
         keeper's (sha256 {}), yet both pods run their DaemonSets' current templates and name \
         one image, {plugin_image}: it was re-pushed or re-resolved (a mutable tag such as \
         latest). {replace}. Pin the image by version or digest (docs/helm.md \"Upgrades\"; \
         docs/runbooks/upgrading-the-csi-driver.md \"A plugin refuses its hosts pod\").",
        short(plugin),
        short(keeper),
    )
}

/// `agentfs-csi server-setup`.
async fn server_setup(args: SetupArgs) -> Result<(), String> {
    let install = InstallId::parse(&args.install).map_err(|e| e.to_string())?;
    let setup = agentfs_csi::server_setup::Setup {
        root: ServerRoot(args.root),
        namespace: args.namespace,
        install,
        tls: args.tls,
        names: args.names,
        git: args.git,
    };
    let kube = agentfs_csi::kube::Kube::in_cluster().map_err(|e| e.to_string())?;
    agentfs_csi::server_setup::run(&setup, &kube)
        .await
        .map_err(|e| e.to_string())
}

/// `agentfs-csi server-admin`.
async fn server_admin(args: AdminArgs) -> Result<(), String> {
    let admin = Admin::open(ServerRoot(args.root), args.git, Durable::at(args.shared))
        .map_err(|e| e.to_string())?;
    match args.command {
        AdminCommand::Serve { socket } => {
            agentfs_csi::server_admin::serve(Arc::new(admin), &socket, shutdown_signal())
                .await
                .map_err(|e| e.to_string())
        }
        AdminCommand::List { install } => {
            let install = InstallId::parse(&install).map_err(|e| e.to_string())?;
            for listed in admin.list(&install).map_err(|e| e.to_string())? {
                println!(
                    "{}\tvolume={}\trole={}\tlogins={}",
                    listed.path,
                    listed.volume.as_deref().unwrap_or("?"),
                    listed.role.as_deref().unwrap_or("?"),
                    listed.users.join(",")
                );
            }
            Ok(())
        }
        AdminCommand::Install(command) => {
            let login = match command {
                InstallCommand::Add { name } => {
                    let name = InstallId::parse(&name).map_err(|e| e.to_string())?;
                    admin.install_add(&name)
                }
                InstallCommand::Rotate { name } => {
                    let name = InstallId::parse(&name).map_err(|e| e.to_string())?;
                    admin.install_rotate(&name)
                }
            }
            .map_err(|e| e.to_string())?;
            print!("{}", login.credentials_file());
            Ok(())
        }
        AdminCommand::Rotate(RotateCommand::Begin(args)) => {
            let path = ServerPath::parse(&args.repository).map_err(|e| e.to_string())?;
            let login = admin
                .rotate_begin(&path, args.kind.into())
                .map_err(|e| e.to_string())?;
            print!("{}", login.credentials_file());
            Ok(())
        }
        AdminCommand::Rotate(RotateCommand::Finish(args)) => {
            let path = ServerPath::parse(&args.repository).map_err(|e| e.to_string())?;
            match admin.rotate_finish(&path, args.kind.into()) {
                Ok(rotated) => {
                    for user in &rotated.removed {
                        println!("removed {user}");
                    }
                    println!("kept {}", rotated.user);
                    Ok(())
                }
                Err(e @ agentfs_csi::server_admin::AdminError::RotationPending { .. }) => {
                    eprintln!("agentfs-csi: {e}");
                    std::process::exit(ROTATION_PENDING);
                }
                Err(e) => Err(e.to_string()),
            }
        }
        AdminCommand::Resolve { repository, name } => {
            let path = ServerPath::parse(&repository).map_err(|e| e.to_string())?;
            let value = admin.resolve(&path, &name).map_err(|e| e.to_string())?;
            println!("{value}");
            Ok(())
        }
    }
}

/// Resolves at SIGTERM or SIGINT. The handlers are installed at the call,
/// not at the first poll: a signal that comes while the caller still
/// prepares (a plugin's reconcile, a keeper's socket) waits for it rather
/// than killing the process.
fn shutdown_signal() -> impl std::future::Future<Output = ()> + Send + 'static {
    use tokio::signal::unix::{SignalKind, signal};
    let signals = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    );
    async move {
        let (Ok(mut term), Ok(mut int)) = signals else {
            eprintln!("warning: cannot handle SIGTERM/SIGINT");
            return std::future::pending().await;
        };
        let name = tokio::select! {
            _ = term.recv() => "SIGTERM",
            _ = int.recv() => "SIGINT",
        };
        eprintln!("{name}: shutting down");
    }
}

/// Checks the `agentfs-csi` flags table of docs/configuration.md against
/// [`Cli`]: every flag and its environment variable, and no stale rows.
#[cfg(test)]
mod reference_tests {
    use clap::CommandFactory;

    use agentfs_repo::doc_tables;

    use super::Cli;

    /// The `agentfs-csi` flags table: the table headed `Flag` in the CSI
    /// section, and the section's text.
    fn table() -> (doc_tables::Table, String) {
        let sections = doc_tables::sections(&doc_tables::read_doc("configuration.md"));
        let section = doc_tables::section(&sections, "The CSI driver (`agentfs-csi`)")
            .expect("docs/configuration.md has no `## The CSI driver (`agentfs-csi`)` section");
        let table = section
            .tables
            .iter()
            .find(|t| t.header.first().map(String::as_str) == Some("Flag"))
            .expect("the CSI section has no table headed `Flag`")
            .clone();
        let env = doc_tables::section(&sections, "Environment variables")
            .expect("docs/configuration.md has no `## Environment variables` section")
            .text
            .clone();
        (table, env)
    }

    fn long_flags(cell: &str) -> Vec<String> {
        doc_tables::code_spans(cell)
            .iter()
            .filter_map(|s| {
                s.split_whitespace()
                    .next()?
                    .strip_prefix("--")
                    .map(str::to_owned)
            })
            .collect()
    }

    #[test]
    fn every_flag_is_documented() {
        let (table, env_section) = table();
        let env_spans = doc_tables::code_spans(&env_section);
        let cli = Cli::command();
        let mut missing = Vec::new();
        let mut longs = Vec::new();
        for arg in cli.get_arguments() {
            let Some(long) = arg.get_long() else { continue };
            if matches!(long, "help" | "version") {
                continue;
            }
            longs.push(long.to_owned());
            let env = arg.get_env().map(|e| e.to_string_lossy().into_owned());
            let row = table
                .rows
                .iter()
                .find(|row| long_flags(&row[0]).iter().any(|l| l == long));
            match (row, &env) {
                (None, _) => missing.push(format!("a row for --{long}")),
                (Some(row), Some(env))
                    if !row.iter().any(|c| doc_tables::code_spans(c).contains(env)) =>
                {
                    missing.push(format!("`{env}` in the row of --{long}"))
                }
                _ => {}
            }
            if let Some(env) = env
                && !env_spans.contains(&env)
            {
                missing.push(format!("`{env}` under \"Environment variables\""));
            }
        }
        assert!(
            missing.is_empty(),
            "docs/configuration.md, `agentfs-csi` flags: add {missing:?}"
        );
        let stale: Vec<String> = table
            .rows
            .iter()
            .flat_map(|row| long_flags(&row[0]))
            .filter(|l| !longs.contains(l))
            .collect();
        assert!(
            stale.is_empty(),
            "docs/configuration.md documents agentfs-csi flags it does not have: {stale:?}"
        );
    }
}

#[cfg(test)]
mod tests {
    use agentfs_csi::keeper_client::KeeperClientError;
    use agentfs_csi::node_switch::{NodePod, PodUid, RolloutState};

    use super::{another_build, both_current};

    fn state(plugin: bool, hosts: Option<bool>, hosts_pending: bool) -> RolloutState {
        imaged(plugin, hosts, hosts_pending, "agentfs:1", "agentfs:1")
    }

    fn imaged(
        plugin: bool,
        hosts: Option<bool>,
        hosts_pending: bool,
        plugin_image: &str,
        hosts_image: &str,
    ) -> RolloutState {
        let pod = |name: &str, outdated, image: &str| NodePod {
            name: name.into(),
            uid: PodUid(name.into()),
            outdated,
            image: Some(image.into()),
        };
        RolloutState {
            plugin: pod("plugin", plugin, plugin_image),
            hosts: hosts.map(|outdated| pod("hosts", outdated, hosts_image)),
            hosts_pending,
        }
    }

    fn other_release(hosts: usize) -> KeeperClientError {
        KeeperClientError::OtherRelease {
            keeper: "a".repeat(64),
            plugin: "b".repeat(64),
            hosts,
        }
    }

    /// A keeper of another build while no pod is outdated and both name
    /// one image: the exit names a mutable image reference and the fix,
    /// with both builds; an outdated or pending pod is a release being
    /// applied, not this.
    #[test]
    fn another_build_with_no_outdated_pod_names_the_mutable_tag() {
        assert!(both_current(&state(false, Some(false), false)));
        assert!(!both_current(&state(true, Some(false), false)));
        assert!(!both_current(&state(false, Some(true), false)));
        assert!(!both_current(&state(false, Some(false), true)));
        assert!(!both_current(&state(false, None, false)));
        let message = another_build("n1", &other_release(2), &state(false, Some(false), false));
        assert!(
            message.starts_with(&format!(
                "node n1: this plugin's agentfs-csi (sha256 {}) is another build than the host \
                 keeper's (sha256 {}),",
                "b".repeat(12),
                "a".repeat(12)
            )),
            "{message}"
        );
        for part in [
            "name one image, agentfs:1",
            "a mutable tag such as latest",
            "The keeper runs 2 host(s), so the plugin does not replace it",
            "Pin the image by version or digest",
            "\"A plugin refuses its hosts pod\"",
        ] {
            assert!(message.contains(part), "{part}: {message}");
        }
    }

    /// Both pods current but naming two images (the plugin's DaemonSet
    /// changed before the hosts DaemonSet): the exit names the two images
    /// and a release applied to both, not a mutable tag; an image not read
    /// leaves the refusal as it is.
    ///
    /// Mutation: the images not compared → "a mutable tag" for two images.
    #[test]
    fn another_build_of_two_images_names_the_daemonsets() {
        let message = another_build(
            "n1",
            &other_release(1),
            &imaged(false, Some(false), false, "agentfs:2", "agentfs:1"),
        );
        assert!(!message.contains("mutable tag"), "{message}");
        for part in [
            "image agentfs:2",
            "image agentfs:1",
            "the two DaemonSets name different images",
            "Apply one release to both DaemonSets",
        ] {
            assert!(message.contains(part), "{part}: {message}");
        }
        let mut unread = state(false, Some(false), false);
        unread.plugin.image = None;
        assert_eq!(
            another_build("n1", &other_release(1), &unread),
            other_release(1).to_string()
        );
    }
}
