//! The node plugin's supervisor against a fake launcher, whose hosts are
//! tokio tasks on the child end of a socket pair: each writes its hello,
//! answers every request by its id (a request the test holds, once the test
//! releases it), records it, and exits when the test says so (or at EOF,
//! when the test asked for that). A fake mounter keeps an in-memory mount
//! table. Time is paused, so the restart backoff runs at once.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use agentfs_contracts::audit::UnixNanos;
use agentfs_contracts::host::{
    Envelope, HOST_PROTOCOL, Refusal, RefusalKind, Reply, Request, TreeRef,
};
use agentfs_contracts::identity::{ClaimIdentity, IDENTITY_VERSION, claim_id};
use agentfs_contracts::name::{ClientLabel, ForkKey, Label, RemoteName, VolumeName};
use agentfs_contracts::phase::{Answer, Blocked, PhaseRecord, PhaseStamp, Writer};
use agentfs_contracts::pod::PodContext;
use agentfs_contracts::ports::StateArea as _;
use agentfs_contracts::tree::TreeId;
use agentfs_contracts::trees::{ForkSettings, Landing};
use agentfs_contracts::volume::{VolumeHome, VolumeId, VolumeIdentity};
use agentfs_csi::bound_claim::{ClaimName, FixedBoundClaim};
use agentfs_csi::claim::ClaimSettings;
use agentfs_csi::disk_objects::ClaimRef;
use agentfs_csi::error::Error;
use agentfs_csi::hosts::{Generation, HostSpec, Hosts, HostsError, HostsFuture, KeptHost};
use agentfs_csi::launcher::{
    Exit, HomeHost, Launcher, PluginIdentity, ProcessSpec, RecentLog, Spawned, home_host_spec,
    host_spec, push_line,
};
use agentfs_csi::layout::{Layout, target_key};
use agentfs_csi::mounter::{MountHolder, Mounter};
use agentfs_csi::node_disk::{DiskHere, MountUse, NodeDisks};
use agentfs_csi::node_switch::{
    Holder, NodePod, PodUid, RolloutState, SwitchEvent, SwitchState, SwitchStep,
};
use agentfs_csi::records::{
    self, CLAIM_RECORD_VERSION, ClaimKind, ClaimRecord, PUBLISHED_RECORD_VERSION, PublishedRecord,
    VolumeSettings,
};
use agentfs_csi::remotes::{FixedRemotes, SourceError};
use agentfs_csi::server_home::ServerConfig;
use agentfs_csi::supervisor::{Backoff, NodeConfig, Supervisor, ViewSpec};
use agentfs_engine::state_area::TreeStateArea;
use agentfs_fuse::MountState;
use agentfs_os::file_lock::{FileLock, Mode};
use agentfs_os::open_mark::{self, Mark};
use rustix::process::Signal;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::{Mutex as AsyncMutex, oneshot, watch};

/// The id the fake `agentfs init --home` prints.
const HOME_ID: &str = "0123abcd-0000-4000-8000-000000000001";

/// One fake host.
struct FakeHost {
    volume: String,
    generation: Generation,
    requests: Arc<Mutex<Vec<Request>>>,
    exit: Arc<watch::Sender<Option<Exit>>>,
    kill: Option<oneshot::Sender<()>>,
    /// Where `connect` hands it a connection.
    conns: tokio::sync::mpsc::UnboundedSender<tokio::net::UnixStream>,
}

#[derive(Default)]
struct World {
    hosts: Vec<FakeHost>,
    specs: Vec<ProcessSpec>,
    /// The last host's generation.
    generation: u64,
    /// The node's layout, which hosts' command lines are built with.
    layout: Option<Layout>,
    /// At `stop` a host exits with this code; `None`: when the test says.
    eof_exit: Option<i32>,
    /// What hosts answer a fork create or end with, instead of `forked`
    /// (fork 1) or `ended`.
    fork_refusal: Option<RefusalKind>,
    /// The version hosts' hellos name, instead of this protocol's.
    hello_v: Option<u32>,
    /// A target every host but the first refuses to open (`fork_taken`).
    refuse_reopen: Option<PathBuf>,
    /// The first host refuses `refuse_reopen` too.
    refuse_first: bool,
    /// How many of the next hosts exit 75 before their hello, as a host
    /// does while another process holds the volume's lease.
    busy_starts: usize,
    /// The next host exits with this code before its hello, as a host
    /// whose start fails does (69: its start waits for its home).
    start_exit: Option<i32>,
    /// What a host that exits before its hello logs.
    start_log: Vec<String>,
    /// What the next `publish` requests are answered, in order; then `ok`.
    publish: VecDeque<Answer>,
    /// What the next `unpublish` requests are answered, in order; then `ok`.
    unpublish: VecDeque<Answer>,
    /// `agentfs init` runs until the test ends it ([`Fake::end_inits`]).
    held_inits: bool,
    /// The exits of the inits that run.
    inits: Vec<watch::Sender<Option<Exit>>>,
    /// What the next opens at a target are refused with, in order, on any
    /// host; then they open.
    open_refusals: HashMap<PathBuf, VecDeque<RefusalKind>>,
}

#[derive(Clone)]
struct Fake {
    world: Arc<Mutex<World>>,
    /// Every event, in order: `spawn host v`, `open <target>`, `close
    /// <target>`, `reconcile`, `stop host v` (asked `stop`), `disconnected
    /// host v` (a connection ended).
    log: Arc<watch::Sender<Vec<String>>>,
    /// Requests (as `describe` names them) whose replies wait until the
    /// test releases them.
    held: Arc<watch::Sender<BTreeSet<String>>>,
}

impl Fake {
    fn new() -> Self {
        Self {
            world: Arc::new(Mutex::new(World {
                eof_exit: Some(0),
                ..World::default()
            })),
            log: Arc::new(watch::channel(Vec::new()).0),
            held: Arc::new(watch::channel(BTreeSet::new()).0),
        }
    }

    /// Replies to `request` (as `describe` names it) wait from now on.
    fn hold(&self, request: &str) {
        self.held.send_modify(|h| {
            h.insert(request.to_owned());
        });
    }

    /// Replies to `request` are written again, the held ones at once.
    fn release(&self, request: &str) {
        self.held.send_modify(|h| {
            h.remove(request);
        });
    }

    fn event(log: &watch::Sender<Vec<String>>, event: String) {
        log.send_modify(|l| l.push(event));
    }

    fn events(&self) -> Vec<String> {
        self.log.borrow().clone()
    }

    /// Waits for `needle` to have been logged `n` times: an event.
    async fn until(&self, needle: &str, n: usize) {
        let mut rx = self.log.subscribe();
        rx.wait_for(|l| l.iter().filter(|e| *e == needle).count() >= n)
            .await
            .unwrap();
    }

    fn hosts(&self) -> usize {
        self.world.lock().unwrap().hosts.len()
    }

    fn requests(&self, host: usize) -> Vec<Request> {
        self.world.lock().unwrap().hosts[host]
            .requests
            .lock()
            .unwrap()
            .clone()
    }

    /// Crashes host `i`: its stream closes and it exits SIGKILL.
    fn kill(&self, host: usize) {
        let kill = self.world.lock().unwrap().hosts[host].kill.take();
        kill.unwrap().send(()).unwrap();
    }

    /// Every running `agentfs init` exits 0.
    fn end_inits(&self) {
        for init in self.world.lock().unwrap().inits.drain(..) {
            init.send(Some(Exit::Code(0))).unwrap();
        }
    }

    fn exit(&self, host: usize, exit: Exit) {
        let tx = self.world.lock().unwrap().hosts[host].exit.clone();
        tx.send(Some(exit)).unwrap();
    }
}

fn arg_after(spec: &ProcessSpec, flag: &str) -> Option<String> {
    let i = spec.args.iter().position(|a| a == flag)?;
    Some(spec.args.get(i + 1)?.to_string_lossy().into_owned())
}

/// Every value of a repeated flag, in order.
fn arg_values(spec: &ProcessSpec, flag: &str) -> Vec<PathBuf> {
    spec.args
        .windows(2)
        .filter(|w| w[0] == flag)
        .map(|w| PathBuf::from(&w[1]))
        .collect()
}

fn describe(request: &Request) -> String {
    match request {
        Request::Open(view) => format!("open {}", view.at.display()),
        Request::Close { at } => format!("close {}", at.display()),
        Request::Reconcile => "reconcile".into(),
        Request::ForkCreate { key, .. } => format!("fork_create {}", key.as_str()),
        Request::ForkEnd { key } => format!("fork_end {}", key.as_str()),
        Request::Publish { .. } => "publish".into(),
        Request::Unpublish => "unpublish".into(),
        Request::Stop => "stop".into(),
    }
}

impl Launcher for Fake {
    /// `agentfs init`: the volume made.
    fn spawn(&self, spec: ProcessSpec) -> io::Result<Spawned> {
        let state = PathBuf::from(arg_after(&spec, "--state").unwrap());
        self.world.lock().unwrap().specs.push(spec.clone());
        let (exit_tx, exited) = watch::channel(None);
        match arg_after(&spec, "--open-mark") {
            Some(mark) => {
                assert!(Path::new(&mark).exists(), "a volume made behind no mark");
                TreeStateArea::at(&state)
                    .create(
                        &VolumeName::parse(&arg_after(&spec, "--volume").unwrap()).unwrap(),
                        Some(arg_after(&spec, "--volume-id").unwrap().parse().unwrap()),
                        None,
                        &PodContext::default(),
                    )
                    .unwrap();
            }
            None => fs::create_dir_all(state.join("history.git")).unwrap(),
        }
        Self::event(&self.log, spec.label.clone());
        let recent_log: RecentLog = Arc::default();
        if arg_after(&spec, "--home").is_some() {
            push_line(&recent_log, format!("home created {HOME_ID}"));
        }
        let mut world = self.world.lock().unwrap();
        if world.held_inits {
            world.inits.push(exit_tx);
        } else {
            exit_tx.send(Some(Exit::Code(0))).unwrap();
        }
        Ok(Spawned {
            pid: 1,
            exited,
            recent_log,
        })
    }

    fn signal(&self, _: u32, _: Signal) -> io::Result<()> {
        Ok(())
    }
}

impl Hosts for Fake {
    fn start(&self, spec: HostSpec) -> HostsFuture<'_, Result<KeptHost, HostsError>> {
        Box::pin(async move { Ok(self.start_host(spec)) })
    }

    fn connect(&self, host: &KeptHost) -> HostsFuture<'_, io::Result<tokio::net::UnixStream>> {
        let generation = host.generation;
        Box::pin(async move {
            let (ours, theirs) = tokio::net::UnixStream::pair()?;
            let conns = self
                .world
                .lock()
                .unwrap()
                .hosts
                .iter()
                .find(|h| h.generation == generation)
                .map(|h| h.conns.clone());
            // A host that has ended takes no connection: its peer is gone.
            if let Some(conns) = conns {
                let _ = conns.send(theirs);
            }
            Ok(ours)
        })
    }
}

impl Fake {
    /// Every fake host still running, as a keeper's hello lists them.
    fn running(&self) -> Vec<KeptHost> {
        self.world
            .lock()
            .unwrap()
            .hosts
            .iter()
            .filter(|h| h.exit.borrow().is_none())
            .map(|h| KeptHost {
                volume: h.volume.clone(),
                generation: h.generation,
                control: PathBuf::from(format!("/n/run/hosts/{}.sock", h.generation.0)),
                exited: h.exit.subscribe(),
                recent_log: Arc::default(),
            })
            .collect()
    }

    /// A fake host of `spec`: it takes one connection at a time, writes its
    /// hello (the views it serves) on each, answers each request by its id,
    /// and goes on at the end of a connection. `stop` is answered
    /// `stopping` and logged `stop host v`; then it exits with `eof_exit`'s
    /// code, or when the test says.
    fn start_host(&self, spec: HostSpec) -> KeptHost {
        let control = PathBuf::from("/n/run/hosts/x.sock");
        let layout = self.world.lock().unwrap().layout.clone().unwrap();
        let process = match &spec.home {
            None => host_spec(
                &layout,
                &spec.volume,
                spec.disk.as_deref(),
                &spec.name,
                &PluginIdentity::default(),
                &spec.dropped,
                control.clone(),
            ),
            Some(home) => home_host_spec(
                &layout,
                &spec.volume,
                &spec.name,
                &PluginIdentity::default(),
                home,
                &spec.dropped,
                control.clone(),
            ),
        };
        let volume = spec.volume.clone();
        let name = spec.name.as_str().to_owned();
        let id = arg_after(&process, "--volume-id")
            .unwrap_or_else(|| "01234567-89ab-4def-8123-456789abcdef".to_owned());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (kill, mut killed) = oneshot::channel();
        let (exit_tx, exited) = watch::channel(None);
        let exit_tx = Arc::new(exit_tx);
        let (conns, mut incoming) = tokio::sync::mpsc::unbounded_channel();
        let (generation, eof_exit, hello_v, refuse, busy, start_log) = {
            let mut world = self.world.lock().unwrap();
            world.specs.push(process);
            let busy = if world.busy_starts > 0 {
                Some(75)
            } else {
                world.start_exit.take()
            };
            world.busy_starts = world.busy_starts.saturating_sub(1);
            let refuse = if world.hosts.is_empty() && !world.refuse_first {
                None
            } else {
                world.refuse_reopen.clone()
            };
            world.generation += 1;
            let generation = Generation(world.generation);
            world.hosts.push(FakeHost {
                volume: volume.clone(),
                generation,
                requests: requests.clone(),
                exit: exit_tx.clone(),
                kill: Some(kill),
                conns,
            });
            (
                generation,
                world.eof_exit,
                world.hello_v.unwrap_or(HOST_PROTOCOL),
                refuse,
                busy,
                std::mem::take(&mut world.start_log),
            )
        };
        Self::event(&self.log, format!("spawn host {volume}"));
        let recent_log: RecentLog = Arc::default();
        let kept = KeptHost {
            volume: volume.clone(),
            generation,
            control,
            exited,
            recent_log: recent_log.clone(),
        };
        if let Some(code) = busy {
            // No hello: it takes no connection, and exits 75 (busy) or the
            // start's code.
            for line in start_log {
                push_line(&recent_log, line);
            }
            self.world.lock().unwrap().hosts.last_mut().unwrap().conns =
                tokio::sync::mpsc::unbounded_channel().0;
            exit_tx.send(Some(Exit::Code(code))).unwrap();
            return kept;
        }
        let log = self.log.clone();
        let world = self.world.clone();
        let held = self.held.clone();
        tokio::spawn(async move {
            let mut served: BTreeSet<PathBuf> = BTreeSet::new();
            let mut stopped = false;
            loop {
                let stream = tokio::select! {
                    _ = &mut killed => {
                        exit_tx.send(Some(Exit::Signal(9))).unwrap();
                        return;
                    }
                    stream = incoming.recv() => match stream {
                        Some(stream) => stream,
                        None => return,
                    },
                };
                let (read, write) = stream.into_split();
                let write = Arc::new(AsyncMutex::new(write));
                let views: Vec<serde_json::Value> = served
                    .iter()
                    .map(|at| {
                        serde_json::json!({
                            "at": at,
                            "tree": "root",
                            "label": format!("csi-{}", target_key(at)),
                            "read_only": false,
                        })
                    })
                    .collect();
                let hello = format!(
                    "{}\n",
                    serde_json::json!({"v": hello_v, "volume": name, "id": id, "views": views})
                );
                if write
                    .lock()
                    .await
                    .write_all(hello.as_bytes())
                    .await
                    .is_err()
                {
                    continue;
                }
                let mut lines = BufReader::new(read).lines();
                loop {
                    tokio::select! {
                        _ = &mut killed => {
                            // Held replies are never written: the stream ends.
                            let _ = write.lock().await.shutdown().await;
                            drop(lines);
                            exit_tx.send(Some(Exit::Signal(9))).unwrap();
                            return;
                        }
                        line = lines.next_line() => {
                            let Ok(Some(line)) = line else { break };
                            let Envelope { id, body: request } =
                                serde_json::from_str::<Envelope<Request>>(&line).unwrap();
                            if matches!(request, Request::Stop) {
                                if !stopped {
                                    Fake::event(&log, format!("stop host {volume}"));
                                    stopped = true;
                                }
                                let line = format!("{{\"id\":{id},\"body\":\"stopping\"}}\n");
                                let _ = write.lock().await.write_all(line.as_bytes()).await;
                                if let Some(code) = eof_exit {
                                    let _ = write.lock().await.shutdown().await;
                                    exit_tx.send(Some(Exit::Code(code))).unwrap();
                                    return;
                                }
                                continue;
                            }
                            Fake::event(&log, describe(&request));
                            let queued = match &request {
                                Request::Open(view) => world
                                    .lock()
                                    .unwrap()
                                    .open_refusals
                                    .get_mut(&view.at)
                                    .and_then(VecDeque::pop_front),
                                _ => None,
                            };
                            let reply = match &request {
                                Request::Open(_) if queued.is_some() => Reply::Refused(Refusal {
                                    kind: queued.unwrap(),
                                    message: format!("refused: {queued:?}"),
                                }),
                                Request::Open(view) if refuse.as_ref() == Some(&view.at) => {
                                    Reply::Refused(Refusal {
                                        kind: RefusalKind::ForkTaken,
                                        message: "refused: ForkTaken".into(),
                                    })
                                }
                                Request::Open(view) => {
                                    served.insert(view.at.clone());
                                    Reply::Opened {
                                        tree: agentfs_contracts::tree::TreeId::Root,
                                        stacked: false,
                                    }
                                }
                                Request::Close { at } => {
                                    served.remove(at);
                                    Reply::Closed
                                }
                                Request::Publish { .. } | Request::Unpublish => {
                                    let mut world = world.lock().unwrap();
                                    let queue = if matches!(request, Request::Publish { .. }) {
                                        &mut world.publish
                                    } else {
                                        &mut world.unpublish
                                    };
                                    Reply::Phase {
                                        record: None,
                                        answer: queue.pop_front().unwrap_or(Answer::Ok),
                                    }
                                }
                                Request::Reconcile => Reply::Reconciled { ended: 0 },
                                Request::ForkCreate { .. } | Request::ForkEnd { .. } => {
                                    let refusal = world.lock().unwrap().fork_refusal;
                                    match (refusal, &request) {
                                        (Some(kind), _) => Reply::Refused(Refusal {
                                            kind,
                                            message: format!("refused: {kind:?}"),
                                        }),
                                        (None, Request::ForkCreate { .. }) => Reply::Forked {
                                            tree: TreeId::Fork(1),
                                        },
                                        (None, _) => Reply::Ended,
                                    }
                                }
                                Request::Stop => unreachable!("answered above"),
                            };
                            let name = describe(&request);
                            requests.lock().unwrap().push(request);
                            let mut line =
                                serde_json::to_string(&Envelope { id, body: reply }).unwrap();
                            line.push('\n');
                            let is_held = held.borrow().contains(&name);
                            let mut free = held.subscribe();
                            let writer = write.clone();
                            let replied = async move {
                                let _ = free.wait_for(|h| !h.contains(&name)).await;
                                writer.lock().await.write_all(line.as_bytes()).await.is_ok()
                            };
                            if is_held {
                                tokio::spawn(replied);
                            } else if !replied.await {
                                break;
                            }
                        }
                    }
                }
                // The connection ended: the host goes on serving.
                Fake::event(&log, format!("disconnected host {volume}"));
            }
        });
        kept
    }
}

/// An in-memory mount table; every detach is counted.
#[derive(Default)]
struct Table {
    mounts: Mutex<HashMap<PathBuf, Vec<MountState>>>,
    detaches: Mutex<Vec<PathBuf>>,
}

impl Mounter for Table {
    fn detach(&self, path: &Path) -> io::Result<()> {
        self.detaches.lock().unwrap().push(path.to_path_buf());
        self.mounts.lock().unwrap().get_mut(path).and_then(Vec::pop);
        Ok(())
    }
    fn state(&self, path: &Path) -> io::Result<MountState> {
        Ok(self
            .mounts
            .lock()
            .unwrap()
            .get(path)
            .and_then(|s| s.last().cloned())
            .unwrap_or(MountState::NotMounted))
    }
    fn filesystem(&self, path: &Path) -> Option<String> {
        Some(format!("fs of {}", path.display()))
    }
    fn holders(&self, filesystem: &str) -> Vec<MountHolder> {
        vec![MountHolder {
            process: "backup (pid 7)".into(),
            mounted_at: Some(format!("/copy of {filesystem}").into()),
        }]
    }
}

struct Node {
    dir: tempfile::TempDir,
    layout: Layout,
    fake: Fake,
    table: Arc<Table>,
    sup: Arc<Supervisor>,
    /// The remote objects the node plugin reads: `server`'s, to begin with.
    remotes: Arc<FixedRemotes>,
    /// The claim each volume serves: `apps/data`, to begin with.
    claims: Arc<FixedBoundClaim>,
}

/// The remote object of `server` the tests' nodes start with.
const SERVER_CONFIG: &str = "[remote \"server\"]\n\turl = https://h.example/server.git\n";

/// The claim settings of the tests' volumes: `*.tmp` left out.
fn settings() -> VolumeSettings {
    VolumeSettings {
        mirrors: Vec::new(),
        patch_remote: None,
        claim: ClaimSettings {
            exclude: "*.tmp\n".into(),
            ..ClaimSettings::default()
        },
        server_mirror: None,
        live_patches: false,
    }
}

impl Node {
    fn new() -> Self {
        Self::with_server(false)
    }

    /// A node whose plugin reaches the chart's git server (`server`), its
    /// CA present.
    fn with_server(server: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout {
            base: dir.path().join("base"),
            node_state: dir.path().join("node"),
        };
        let remotes = Arc::new(FixedRemotes::default());
        remotes.set(
            "server",
            &[("config", SERVER_CONFIG), ("claimNamespaces", "*")],
        );
        let fake = Fake::new();
        fake.world.lock().unwrap().layout = Some(layout.clone());
        let table = Arc::new(Table::default());
        let mut config = NodeConfig::new("node-1", layout.clone());
        config.remotes = remotes.clone();
        let claims = Arc::new(FixedBoundClaim::new(
            ClaimName::parse("apps/data")
                .map(Some)
                .map_err(Error::Internal),
        ));
        config.claims = claims.clone();
        if server {
            let ca = dir.path().join("ca.pem");
            fs::write(&ca, "ca").unwrap();
            config.server = Some(ServerConfig {
                url: "https://git.example:8443".into(),
                ca,
            });
        }
        let sup = Supervisor::new(
            config,
            Arc::new(fake.clone()),
            Arc::new(fake.clone()),
            table.clone(),
        );
        Self {
            dir,
            layout,
            fake,
            table,
            sup,
            remotes,
            claims,
        }
    }

    /// A claim's volume `v`, as CreateVolume leaves it.
    fn volume(&self, v: &str) {
        fs::create_dir_all(self.layout.state(v).join("history.git")).unwrap();
        records::store_claim(
            &self.layout,
            v,
            &ClaimRecord {
                v: CLAIM_RECORD_VERSION,
                capacity_bytes: 0,
                claim: ClaimKind::Volume {
                    name: VolumeName::parse(&format!("n-{v}")).unwrap(),
                    settings: settings(),
                },
            },
        )
        .unwrap();
    }

    /// A remote-backed claim `v` of the volume [`HOME_ID`], as NodePublish
    /// records it.
    fn remote(&self, v: &str) {
        self.remote_with(v, HOME_ID);
    }

    /// A remote-backed claim `v` of the volume `id`.
    fn remote_with(&self, v: &str, id: &str) {
        self.remote_settings(v, id, settings());
    }

    /// A remote-backed claim `v` of the volume `id`, with `settings`.
    fn remote_settings(&self, v: &str, id: &str, settings: VolumeSettings) {
        records::store_claim(
            &self.layout,
            v,
            &ClaimRecord {
                v: CLAIM_RECORD_VERSION,
                capacity_bytes: 0,
                claim: ClaimKind::Remote {
                    name: VolumeName::parse(&format!("n-{v}")).unwrap(),
                    settings,
                    home: RemoteName::parse("server").unwrap(),
                    id: id.parse().unwrap(),
                    install: None,
                },
            },
        )
        .unwrap();
    }

    /// A new supervisor of this node, on the same keeper (the fake): the
    /// plugin restarted.
    fn restart(&self) -> Arc<Supervisor> {
        let mut config = NodeConfig::new("node-1", self.layout.clone());
        config.remotes = self.remotes.clone();
        config.claims = self.claims.clone();
        Supervisor::new(
            config,
            Arc::new(self.fake.clone()),
            Arc::new(self.fake.clone()),
            self.table.clone(),
        )
    }

    fn spec(&self, i: usize) -> ProcessSpec {
        self.fake.world.lock().unwrap().specs[i].clone()
    }

    /// A kubelet target that exists.
    fn target(&self, name: &str) -> PathBuf {
        let target = self.dir.path().join("pods").join(name).join("mount");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        target
    }

    fn view(&self, handle: &str, volume: &str, target: &Path) -> ViewSpec {
        ViewSpec {
            handle: handle.into(),
            volume: volume.into(),
            tree: TreeRef::Root,
            target: target.to_path_buf(),
            read_only: false,
            pod: PodContext {
                pod: Some(Label::parse("p-0").unwrap()),
                ..PodContext::default()
            },
        }
    }
}

fn open_at(request: &Request) -> Option<&Path> {
    match request {
        Request::Open(view) => Some(&view.at),
        _ => None,
    }
}

#[tokio::test(start_paused = true)]
async fn a_second_publish_of_a_claim_elsewhere_is_refused_and_opens_nothing() {
    let n = Node::new();
    n.volume("v");
    let (a, b) = (n.target("a"), n.target("b"));
    n.sup.publish(n.view("v", "v", &a)).await.unwrap();
    assert!(a.is_dir(), "the target directory is made");
    let err = n.sup.publish(n.view("v", "v", &b)).await.unwrap_err();
    assert_eq!(
        err,
        Error::FailedPrecondition(format!(
            "volume v is published at {} on this node: one pod per volume; several pods on one \
             volume are not built (docs/csi.md)",
            a.display()
        ))
    );
    let opens: Vec<_> = n
        .fake
        .requests(0)
        .iter()
        .filter_map(|r| open_at(r).map(Path::to_path_buf))
        .collect();
    assert_eq!(opens, vec![a.clone()], "no open for the second target");
    // The open carried the label of its target and the pod.
    let Request::Open(view) = &n.fake.requests(0)[1] else {
        panic!("{:?}", n.fake.requests(0));
    };
    assert_eq!(
        view.label,
        ClientLabel::parse(&format!("csi-{}", target_key(&a))).unwrap()
    );
    assert_eq!(view.pod.pod.as_ref().unwrap().as_str(), "p-0");
    let record = records::load_published(&n.layout).0;
    assert_eq!(record.len(), 1);
    assert_eq!(record[0].target, a);
}

/// One host serves every view of its volume; publishing the same target
/// again is idempotent, with another read-only flag ALREADY_EXISTS;
/// unpublishing the last view drops the client (the host sees EOF) and
/// waits for the host's exit.
#[tokio::test(start_paused = true)]
async fn one_host_per_volume_and_the_last_view_stops_it() {
    let n = Node::new();
    n.volume("v");
    {
        let mut world = n.fake.world.lock().unwrap();
        world.eof_exit = None;
    }
    let (a, b) = (n.target("a"), n.target("b"));
    n.sup.publish(n.view("v", "v", &a)).await.unwrap();
    // A second claim's view on the same volume (as a fork claim's is).
    n.sup.publish(n.view("w", "v", &b)).await.unwrap();
    n.sup.publish(n.view("v", "v", &a)).await.unwrap();
    let mut ro = n.view("v", "v", &a);
    ro.read_only = true;
    assert!(matches!(
        n.sup.publish(ro).await.unwrap_err(),
        Error::AlreadyExists(_)
    ));
    assert_eq!(n.fake.hosts(), 1, "{:?}", n.fake.events());
    assert_eq!(
        n.fake.events(),
        [
            "spawn host v".to_owned(),
            "reconcile".to_owned(),
            format!("open {}", a.display()),
            format!("open {}", b.display()),
        ]
    );
    // The profile's rules were installed at the host's start.
    assert_eq!(
        fs::read_to_string(n.layout.state("v").join("history.git/info/exclude")).unwrap(),
        "*.tmp\n"
    );
    assert_eq!(
        n.sup.in_use("v").await.map(|r| r.target),
        Some(a.clone()),
        "in use while a view is open"
    );
    assert!(matches!(
        n.sup.release("v").await.unwrap_err(),
        Error::FailedPrecondition(_)
    ));

    n.sup.unpublish("w", &b).await.unwrap();
    assert!(!b.exists(), "the target directory is removed");
    assert!(
        !n.fake.events().contains(&"stop host v".to_owned()),
        "a view remains: the host serves on"
    );
    let sup = n.sup.clone();
    let a2 = a.clone();
    let last = tokio::spawn(async move { sup.unpublish("v", &a2).await });
    n.fake.until("stop host v", 1).await;
    tokio::task::yield_now().await;
    assert!(!last.is_finished(), "unpublish waits for the host's exit");
    n.fake.exit(0, Exit::Code(0));
    last.await.unwrap().unwrap();
    assert!(!a.exists());
    assert_eq!(n.sup.in_use("v").await, None);
    assert!(records::load_published(&n.layout).0.is_empty());
    assert!(
        n.table.detaches.lock().unwrap().is_empty(),
        "the host closed both"
    );
}

/// A host that crashes is started again after the backoff, and opens
/// every recorded view again before it reconciles, in that order.
#[tokio::test(start_paused = true)]
async fn a_crashed_host_is_restarted_and_replays_its_views_then_reconciles() {
    let n = Node::new();
    n.volume("v");
    let (a, b) = (n.target("a"), n.target("b"));
    n.sup.publish(n.view("v", "v", &a)).await.unwrap();
    n.sup.publish(n.view("w", "v", &b)).await.unwrap();
    let crashed = tokio::time::Instant::now();
    n.fake.kill(0);
    n.fake.until("spawn host v", 2).await;
    assert!(
        crashed.elapsed() >= NodeConfig::new("x", n.layout.clone()).backoff.initial,
        "after the backoff"
    );
    // The restart holds the volume's lock from before its spawn until the
    // host has replayed and reconciled: the next call on the volume comes
    // after it.
    assert!(n.sup.in_use("v").await.is_some());
    let replayed: Vec<String> = n.fake.requests(1).iter().map(describe).collect();
    assert_eq!(
        replayed,
        [
            format!("open {}", a.display()),
            format!("open {}", b.display()),
            "reconcile".to_owned(),
        ]
    );
    // Each replayed view is the recorded one: same label, same pod.
    let Request::Open(first) = &n.fake.requests(1)[0] else {
        panic!()
    };
    let Request::Open(original) = &n.fake.requests(0)[1] else {
        panic!()
    };
    assert_eq!(first, original);
    // The restarted host serves: an unpublish closes through it.
    n.sup.unpublish("w", &b).await.unwrap();
    assert_eq!(
        n.fake.requests(1).last().map(describe),
        Some(format!("close {}", b.display()))
    );
}

/// With no host running, unpublish detaches the target itself.
#[tokio::test(start_paused = true)]
async fn unpublish_without_a_host_detaches_the_target() {
    let n = Node::new();
    let target = n.target("a");
    fs::create_dir_all(&target).unwrap();
    n.table.mounts.lock().unwrap().insert(
        target.clone(),
        vec![MountState::Stale {
            source: "agentfs:n-v".into(),
        }],
    );
    records::store_published(
        &n.layout,
        &PublishedRecord {
            v: PUBLISHED_RECORD_VERSION,
            handle: "v".into(),
            volume: "v".into(),
            tree: TreeRef::Root,
            target: target.clone(),
            read_only: false,
            pod: PodContext::default(),
            label: ClientLabel::parse("csi-x").unwrap(),
        },
    )
    .unwrap();
    n.sup.unpublish("v", &target).await.unwrap();
    assert_eq!(*n.table.detaches.lock().unwrap(), vec![target.clone()]);
    assert!(!target.exists());
    assert!(records::load_published(&n.layout).0.is_empty());
    assert_eq!(n.fake.hosts(), 0);
}

/// At plugin start a record whose target is gone is dropped; the volume's
/// host opens the rest again and reconciles.
#[tokio::test(start_paused = true)]
async fn reconcile_drops_a_record_whose_target_is_gone() {
    let n = Node::new();
    n.volume("v");
    let kept = n.target("kept");
    fs::create_dir_all(&kept).unwrap();
    let gone = n.dir.path().join("pods/gone/mount");
    for (handle, target) in [("v", &kept), ("w", &gone)] {
        records::store_published(
            &n.layout,
            &PublishedRecord {
                v: PUBLISHED_RECORD_VERSION,
                handle: handle.into(),
                volume: "v".into(),
                tree: TreeRef::Root,
                target: target.clone(),
                read_only: false,
                pod: PodContext::default(),
                label: ClientLabel::parse(&format!("csi-{}", target_key(target))).unwrap(),
            },
        )
        .unwrap();
    }
    // An older driver's node state is listed and left alone.
    fs::create_dir_all(n.layout.published_dir().join("old")).unwrap();
    let report = n.sup.reconcile(Vec::new()).await;
    assert_eq!(report.hosts, 1);
    assert_eq!(report.views, 1);
    assert_eq!(report.dropped, 1);
    assert_eq!(report.unreadable.len(), 1, "{:?}", report.unreadable);
    assert!(n.layout.published_dir().join("old").exists());
    let requests: Vec<String> = n.fake.requests(0).iter().map(describe).collect();
    assert_eq!(
        requests,
        [format!("open {}", kept.display()), "reconcile".to_owned()]
    );
    assert!(!n.layout.published("w").exists());
    assert!(n.layout.published("v").exists());
}

/// Release starts the volume's host with no view and stops it: Ok on its
/// exit 0, UNAVAILABLE on another.
#[tokio::test(start_paused = true)]
async fn release_starts_the_host_and_stops_it() {
    let n = Node::new();
    n.volume("v");
    n.sup.release("v").await.unwrap();
    assert_eq!(n.fake.hosts(), 1, "a host was started");
    assert_eq!(n.fake.world.lock().unwrap().hosts[0].volume, "v");
    assert_eq!(
        n.fake.events(),
        ["spawn host v", "reconcile", "stop host v"]
    );
    n.fake.world.lock().unwrap().eof_exit = Some(1);
    let err = n.sup.release("v").await.unwrap_err();
    assert!(matches!(err, Error::Unavailable(_)), "{err:?}");
    assert!(err.to_string().contains("exit code 1"), "{err}");
    // Nothing restarts it: no view needs it.
    assert_eq!(n.fake.hosts(), 2);
}

/// Ensure runs `agentfs init` for the claim and installs its rules: the
/// claim's exclude, and the SQLite lines when the claim has no attributes
/// of its own; a mirror that is not defined is FAILED_PRECONDITION.
#[tokio::test(start_paused = true)]
async fn ensure_runs_init_and_installs_the_rules() {
    let n = Node::new();
    let params = node_params("apps.data.pvc-1");
    n.sup.ensure("pvc-1", &params).await.unwrap();
    let spec = n.fake.world.lock().unwrap().specs[0].clone();
    assert_eq!(spec.label, "init pvc-1");
    assert_eq!(
        arg_after(&spec, "--volume").as_deref(),
        Some("apps.data.pvc-1")
    );
    assert_eq!(
        fs::read_to_string(n.layout.state("pvc-1").join("history.git/info/exclude")).unwrap(),
        "*.tmp\n"
    );
    assert_eq!(
        fs::read_to_string(n.layout.state("pvc-1").join("history.git/info/attributes")).unwrap(),
        agentfs_rules::SQLITE_GROUP_ATTRIBUTES,
        "the SQLite lines, the claim having none of its own"
    );
    assert_eq!(
        arg_values(&spec, "--include"),
        vec![n.layout.volume_settings("pvc-1")],
        "no remote: only volume.config"
    );
    assert_eq!(
        fs::read_to_string(n.layout.volume_settings("pvc-1")).unwrap(),
        "[agentfs]\n\tpatchRemote = none\n"
    );
    // A mirror and the patch remote: the create's init includes only
    // volume.config, and writes no copy of the remote (its object is read
    // by CreateVolume's check and by the volume's first start).
    let mirrored = agentfs_csi::params::VolumeParams {
        mirrors: vec![RemoteName::parse("server").unwrap()],
        patch_remote: Some(RemoteName::parse("server").unwrap()),
        ..params
    };
    n.sup.ensure("pvc-1", &mirrored).await.unwrap();
    let spec = n.fake.world.lock().unwrap().specs.last().unwrap().clone();
    assert_eq!(
        arg_values(&spec, "--include"),
        vec![n.layout.volume_settings("pvc-1")]
    );
    assert!(
        !n.layout.remote_copy("server").exists(),
        "a create writes no copy"
    );
    assert_eq!(
        fs::read_to_string(n.layout.volume_settings("pvc-1")).unwrap(),
        "[agentfs]\n\tpatchRemote = server\n"
    );
}

/// The settings of a node-homed volume named `name`, its id the claim id
/// of that name.
fn node_params(name: &str) -> agentfs_csi::params::VolumeParams {
    agentfs_csi::params::VolumeParams {
        base_class: None,
        live_patches: false,
        mirrors: Vec::new(),
        patch_remote: None,
        claim: ClaimSettings {
            exclude: "*.tmp\n".into(),
            ..ClaimSettings::default()
        },
        identity: ClaimIdentity {
            version: IDENTITY_VERSION,
            volume: VolumeIdentity {
                name: VolumeName::parse(name).unwrap(),
                id: claim_id(name),
            },
            home: VolumeHome::Node,
            server_mirror: None,
        },
        namespace_remote: None,
    }
}

fn key(text: &str) -> ForkKey {
    ForkKey::parse(text).unwrap()
}

fn automatic() -> ForkSettings {
    ForkSettings {
        landing: Landing::Automatic,
    }
}

/// A fork claim's CreateVolume with no host running: one is started for
/// the call, asked to create the fork under the claim's handle from the
/// right upstream, and stopped after it (EOF).
#[tokio::test(start_paused = true)]
async fn create_fork_starts_a_host_for_the_call_and_stops_it() {
    let n = Node::new();
    n.volume("v");
    let tree = n
        .sup
        .create_fork("v", TreeRef::Root, key("f"), automatic())
        .await
        .unwrap();
    assert_eq!(tree, TreeId::Fork(1));
    assert_eq!(
        n.fake.events(),
        ["spawn host v", "reconcile", "fork_create f", "stop host v"]
    );
    assert_eq!(
        n.fake.requests(0)[1],
        Request::ForkCreate {
            upstream: TreeRef::Root,
            key: key("f"),
            settings: automatic(),
        }
    );
    // A fork claim's fork as upstream goes as its key.
    n.sup
        .create_fork("v", TreeRef::Fork(key("f")), key("g"), automatic())
        .await
        .unwrap();
    assert_eq!(
        n.fake.requests(1)[1],
        Request::ForkCreate {
            upstream: TreeRef::Fork(key("f")),
            key: key("g"),
            settings: automatic(),
        }
    );
    // Refusals: an ended key is ALREADY_EXISTS, Trees' refusals
    // INVALID_ARGUMENT; the host is stopped after each.
    for (kind, code) in [
        (RefusalKind::KeyEnded, "AlreadyExists"),
        (RefusalKind::NestedNotBuilt, "InvalidArgument"),
        (RefusalKind::ApprovalNotBuilt, "InvalidArgument"),
        (RefusalKind::KeyUnknown, "FailedPrecondition"),
        (RefusalKind::Draining, "Unavailable"),
    ] {
        n.fake.world.lock().unwrap().fork_refusal = Some(kind);
        let err = n
            .sup
            .create_fork("v", TreeRef::Root, key("f"), automatic())
            .await
            .unwrap_err();
        assert!(format!("{err:?}").starts_with(code), "{kind:?}: {err:?}");
        assert_eq!(err.to_string(), format!("refused: {kind:?}"));
    }
    let hosts = n.fake.hosts();
    n.fake.until("stop host v", hosts).await;
}

/// With the volume's host running for a view, a fork create and end use
/// it and leave it running.
#[tokio::test(start_paused = true)]
async fn forks_on_a_running_host_reuse_it_and_leave_it_running() {
    let n = Node::new();
    n.volume("v");
    let a = n.target("a");
    n.sup.publish(n.view("v", "v", &a)).await.unwrap();
    n.sup
        .create_fork("v", TreeRef::Root, key("f"), automatic())
        .await
        .unwrap();
    n.sup.end_fork("v", key("f")).await.unwrap();
    assert_eq!(n.fake.hosts(), 1);
    assert_eq!(
        n.fake.events(),
        [
            "spawn host v".to_owned(),
            "reconcile".to_owned(),
            format!("open {}", a.display()),
            "fork_create f".to_owned(),
            "fork_end f".to_owned(),
        ]
    );
}

/// DeleteVolume of a fork claim is idempotent: a fork ended already, or
/// no fork under the key, is Ok; another refusal is not. Each call starts
/// the host when none runs and stops it after.
#[tokio::test(start_paused = true)]
async fn end_fork_maps_an_unknown_or_ended_key_to_ok() {
    let n = Node::new();
    n.volume("v");
    n.sup.end_fork("v", key("f")).await.unwrap();
    assert_eq!(
        n.fake.events(),
        ["spawn host v", "reconcile", "fork_end f", "stop host v"]
    );
    for kind in [RefusalKind::KeyUnknown, RefusalKind::KeyEnded] {
        n.fake.world.lock().unwrap().fork_refusal = Some(kind);
        n.sup.end_fork("v", key("f")).await.unwrap();
    }
    n.fake.world.lock().unwrap().fork_refusal = Some(RefusalKind::Stopped);
    assert!(matches!(
        n.sup.end_fork("v", key("f")).await.unwrap_err(),
        Error::Unavailable(_)
    ));
    assert_eq!(n.fake.hosts(), 4);
    n.fake.until("stop host v", 4).await;
}

/// A fork claim's view is on its source volume's host: it makes the
/// source in use, and is found as its own claim's.
#[tokio::test(start_paused = true)]
async fn a_fork_claims_view_puts_its_source_in_use() {
    let n = Node::new();
    n.volume("v");
    let b = n.target("b");
    let mut view = n.view("f", "v", &b);
    view.tree = TreeRef::Fork(key("f"));
    n.sup.publish(view).await.unwrap();
    assert_eq!(n.sup.in_use("v").await.map(|r| r.handle), Some("f".into()));
    assert_eq!(
        n.sup.claim_in_use("v", "f").await.map(|r| r.target),
        Some(b.clone())
    );
    assert_eq!(n.sup.claim_in_use("v", "v").await, None);
}

/// Under the paused clock, the runtime's idle point: every task has run
/// until it waits on something. Not a guess at a duration: time advances
/// only once nothing can run.
async fn settle() {
    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
}

fn spawn_unpublish(
    n: &Node,
    handle: &str,
    target: &Path,
) -> tokio::task::JoinHandle<Result<(), Error>> {
    let sup = n.sup.clone();
    let (handle, target) = (handle.to_owned(), target.to_path_buf());
    tokio::spawn(async move { sup.unpublish(&handle, &target).await })
}

fn spawn_publish(n: &Node, view: ViewSpec) -> tokio::task::JoinHandle<Result<(), Error>> {
    let sup = n.sup.clone();
    tokio::spawn(async move { sup.publish(view).await })
}

/// A close the host holds (a file held open in the view) stalls only its
/// own claim: a publish of another claim of the volume completes meanwhile,
/// and a second NodeUnpublish or NodePublish of the stalled claim is
/// ABORTED at once rather than queued. The close's end completes the
/// unpublish; the other claim's record keeps the host.
#[tokio::test(start_paused = true)]
async fn a_held_close_stalls_only_its_claim() {
    let n = Node::new();
    n.volume("v");
    let (a, b) = (n.target("a"), n.target("b"));
    n.sup.publish(n.view("a", "v", &a)).await.unwrap();
    let close_a = format!("close {}", a.display());
    n.fake.hold(&close_a);
    let unpublish = spawn_unpublish(&n, "a", &a);
    n.fake.until(&close_a, 1).await;
    for again in [
        n.sup.unpublish("a", &a).await,
        n.sup.publish(n.view("a", "v", &a)).await,
    ] {
        assert!(matches!(again, Err(Error::Aborted(_))), "{again:?}");
    }
    n.sup.publish(n.view("b", "v", &b)).await.unwrap();
    assert!(!unpublish.is_finished(), "a's close is still held");
    n.fake.release(&close_a);
    unpublish.await.unwrap().unwrap();
    assert!(!a.exists());
    assert_eq!(n.fake.hosts(), 1);
    assert!(
        !n.fake.events().contains(&"stop host v".to_owned()),
        "b's view keeps the host: {:?}",
        n.fake.events()
    );
    n.sup.unpublish("b", &b).await.unwrap();
    n.fake.until("stop host v", 1).await;
}

/// The last record's unpublish racing another claim's publish whose open
/// is in flight: the volume is not idle, so the host is not stopped, and
/// the publish's view ends on the running host with its record written.
#[tokio::test(start_paused = true)]
async fn a_publish_in_flight_keeps_its_host() {
    let n = Node::new();
    n.volume("v");
    let (a, b) = (n.target("a"), n.target("b"));
    n.sup.publish(n.view("a", "v", &a)).await.unwrap();
    let open_b = format!("open {}", b.display());
    n.fake.hold(&open_b);
    let publish = spawn_publish(&n, n.view("b", "v", &b));
    n.fake.until(&open_b, 1).await;
    n.sup.unpublish("a", &a).await.unwrap();
    assert!(
        !n.fake.events().contains(&"stop host v".to_owned()),
        "b's open in flight keeps the host: {:?}",
        n.fake.events()
    );
    n.fake.release(&open_b);
    publish.await.unwrap().unwrap();
    assert_eq!(n.fake.hosts(), 1);
    let records = records::load_published(&n.layout).0;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].target, b);
    assert!(!n.fake.events().contains(&"stop host v".to_owned()));
    n.sup.unpublish("b", &b).await.unwrap();
    n.fake.until("stop host v", 1).await;
}

/// A publish whose caller gives up while its open is with the host still
/// runs to the end: the record is written and the view stays open.
#[tokio::test(start_paused = true)]
async fn a_cancelled_publish_still_records_its_view() {
    let n = Node::new();
    n.volume("v");
    let a = n.target("a");
    let open_a = format!("open {}", a.display());
    n.fake.hold(&open_a);
    let publish = spawn_publish(&n, n.view("a", "v", &a));
    n.fake.until(&open_a, 1).await;
    publish.abort();
    assert!(publish.await.unwrap_err().is_cancelled());
    n.fake.release(&open_a);
    // The kubelet retries: ABORTED while the first publish runs, then Ok,
    // finding the record that publish wrote rather than opening again.
    let mut retries = 0;
    while let Err(e) = n.sup.publish(n.view("a", "v", &a)).await {
        assert!(matches!(e, Error::Aborted(_)), "{e:?}");
        retries += 1;
        assert!(retries < 1000, "the first publish never finished");
        settle().await;
    }
    let records = records::load_published(&n.layout).0;
    assert_eq!(records.len(), 1, "the record is written");
    assert_eq!(records[0].target, a);
    let events = n.fake.events();
    assert_eq!(
        events.iter().filter(|e| **e == open_a).count(),
        1,
        "one open: {events:?}"
    );
    assert!(!events.iter().any(|e| e.starts_with("close")), "{events:?}");
    assert!(!events.contains(&"stop host v".to_owned()));
}

/// The plugin shuts down while a spawned unpublish, whose caller gave up,
/// waits on a held close: the shutdown ends at once, stops no host and
/// ends its connection; the host goes on serving, and the record stays for
/// the next plugin.
///
/// Mutation: `shutdown` still asks `stop`.
#[tokio::test(start_paused = true)]
async fn a_plugin_shutdown_leaves_its_hosts_running() {
    let n = Node::new();
    n.volume("v");
    let a = n.target("a");
    n.sup.publish(n.view("a", "v", &a)).await.unwrap();
    let close_a = format!("close {}", a.display());
    n.fake.hold(&close_a);
    let unpublish = spawn_unpublish(&n, "a", &a);
    n.fake.until(&close_a, 1).await;
    unpublish.abort();
    assert!(unpublish.await.unwrap_err().is_cancelled());
    tokio::time::timeout(std::time::Duration::from_secs(60), n.sup.shutdown())
        .await
        .expect("the shutdown ends");
    n.fake.until("disconnected host v", 1).await;
    settle().await;
    assert!(
        !n.fake.events().contains(&"stop host v".to_owned()),
        "{:?}",
        n.fake.events()
    );
    assert_eq!(n.fake.running().len(), 1, "the host runs on");
    assert!(
        n.layout.published("a").exists(),
        "the view is left for the next plugin, its record kept"
    );
    assert!(n.table.detaches.lock().unwrap().is_empty());
}

/// A published record of claim `handle` on `volume` at `target`, as
/// NodePublish writes it.
fn record_at(n: &Node, handle: &str, volume: &str, target: &Path) {
    records::store_published(
        &n.layout,
        &PublishedRecord {
            v: PUBLISHED_RECORD_VERSION,
            handle: handle.into(),
            volume: volume.into(),
            tree: TreeRef::Root,
            target: target.to_path_buf(),
            read_only: false,
            pod: PodContext::default(),
            label: ClientLabel::parse(&format!("csi-{}", target_key(target))).unwrap(),
        },
    )
    .unwrap();
}

/// A restarted plugin reconnects to the running host: it opens only the
/// recorded view the host does not serve (one recorded while the plugin
/// was down), closes the view it serves that no record names (its
/// NodePublish never answered), and reconciles; nothing served is opened
/// again, and no host is started.
///
/// Mutations: adoption replays every record; the diff ignores served views.
#[tokio::test(start_paused = true)]
async fn a_reconnect_opens_only_the_missing_views_and_closes_the_unrecorded() {
    let n = Node::new();
    n.volume("v");
    let (a, b, c) = (n.target("a"), n.target("b"), n.target("c"));
    n.sup.publish(n.view("a", "v", &a)).await.unwrap();
    n.sup.publish(n.view("b", "v", &b)).await.unwrap();
    n.sup.shutdown().await;
    n.fake.until("disconnected host v", 1).await;
    // While no plugin ran: b's record went (its NodePublish never
    // answered), and c's came (one the host does not serve).
    records::remove_published(&n.layout, "b").unwrap();
    fs::create_dir_all(&c).unwrap();
    record_at(&n, "c", "v", &c);
    let before = n.fake.requests(0).len();
    let restarted = n.restart();
    let report = restarted.reconcile(n.fake.running()).await;
    assert_eq!(report.reconnected, 1);
    assert_eq!(report.hosts, 0, "no host was started");
    assert_eq!(n.fake.hosts(), 1);
    let after: Vec<String> = n.fake.requests(0)[before..].iter().map(describe).collect();
    assert_eq!(
        after,
        [
            format!("close {}", b.display()),
            format!("open {}", c.display()),
            "reconcile".to_owned(),
        ]
    );
    // The adopted host serves: an unpublish closes its view on it.
    restarted.unpublish("a", &a).await.unwrap();
    assert_eq!(
        describe(n.fake.requests(0).last().unwrap()),
        format!("close {}", a.display())
    );
}

/// A reconnect to a host with no record left stops it: the volume is idle.
#[tokio::test(start_paused = true)]
async fn a_reconnect_stops_an_idle_host() {
    let n = Node::new();
    n.volume("v");
    let a = n.target("a");
    n.sup.publish(n.view("a", "v", &a)).await.unwrap();
    n.sup.shutdown().await;
    records::remove_published(&n.layout, "a").unwrap();
    let restarted = n.restart();
    let report = restarted.reconcile(n.fake.running()).await;
    assert_eq!(report.reconnected, 1);
    n.fake.until("stop host v", 1).await;
    let after: Vec<String> = n.fake.requests(0).iter().map(describe).collect();
    assert!(
        after.contains(&format!("close {}", a.display())),
        "{after:?}"
    );
}

/// A host that exits while a publish's open is in flight, and whose
/// restart refuses that view (a fork's writer its reconcile ended): the
/// publish fails with the refusal and leaves no record, rather than giving
/// the pod OK for a view no host serves.
#[tokio::test(start_paused = true)]
async fn a_publish_the_restarted_host_refuses_fails_and_records_nothing() {
    let n = Node::new();
    n.volume("v");
    let (b, c) = (n.target("b"), n.target("c"));
    n.sup.publish(n.view("c", "v", &c)).await.unwrap();
    n.fake.world.lock().unwrap().refuse_reopen = Some(b.clone());
    let (open_b, open_c) = (
        format!("open {}", b.display()),
        format!("open {}", c.display()),
    );
    n.fake.hold(&open_b);
    let publish = spawn_publish(&n, n.view("b", "v", &b));
    n.fake.until(&open_b, 1).await;
    // The restart's replay is held at c's open, under the start lock, so
    // b's record waits for it.
    n.fake.hold(&open_c);
    n.fake.exit(0, Exit::Code(1));
    n.fake.until(&open_c, 2).await;
    n.fake.release(&open_b);
    settle().await;
    assert!(
        !publish.is_finished(),
        "the record waits for the start lock"
    );
    n.fake.release(&open_c);
    let result = publish.await.unwrap();
    assert!(
        matches!(result, Err(Error::FailedPrecondition(_))),
        "{result:?}"
    );
    let on_new: Vec<String> = n.fake.requests(1).iter().map(describe).collect();
    assert!(
        on_new.contains(&open_b),
        "b was opened on the new host: {on_new:?}"
    );
    let records = records::load_published(&n.layout).0;
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].handle, "c");
}

/// An unpublish racing a restarted host's replay: the replay holds the
/// start lock (an open the test holds) when the unpublish finds no host,
/// and has reopened the view by the time the unpublish gets the lock. The
/// unpublish then closes it on the new host, so no view is left open
/// without its record.
#[tokio::test(start_paused = true)]
async fn an_unpublish_racing_a_replay_closes_the_replayed_view() {
    let n = Node::new();
    n.volume("v");
    let (a, b) = (n.target("a"), n.target("b"));
    n.sup.publish(n.view("a", "v", &a)).await.unwrap();
    n.sup.publish(n.view("b", "v", &b)).await.unwrap();
    let open_b = format!("open {}", b.display());
    n.fake.hold(&open_b);
    n.fake.kill(0);
    // The restart's replay is held at b's open, under the start lock.
    n.fake.until(&open_b, 2).await;
    let unpublish = spawn_unpublish(&n, "a", &a);
    settle().await;
    assert!(!unpublish.is_finished(), "it waits for the start lock");
    n.fake.release(&open_b);
    unpublish.await.unwrap().unwrap();
    let on_new: Vec<String> = n.fake.requests(1).iter().map(describe).collect();
    assert!(
        on_new.contains(&format!("open {}", a.display())),
        "the replay reopened a: {on_new:?}"
    );
    assert_eq!(
        on_new.last(),
        Some(&format!("close {}", a.display())),
        "and the unpublish closed it there: {on_new:?}"
    );
    assert!(n.table.detaches.lock().unwrap().is_empty());
    let records = records::load_published(&n.layout).0;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].handle, "b");
    assert!(!a.exists());
}

/// A host that answers with another protocol's hello is refused with
/// FAILED_PRECONDITION naming both versions, and is not started again.
#[tokio::test(start_paused = true)]
async fn a_host_of_another_protocol_is_refused_and_not_retried() {
    let n = Node::new();
    n.volume("v");
    n.fake.world.lock().unwrap().hello_v = Some(HOST_PROTOCOL + 1);
    let a = n.target("a");
    let err = n.sup.publish(n.view("a", "v", &a)).await.unwrap_err();
    let Error::FailedPrecondition(message) = &err else {
        panic!("{err:?}");
    };
    assert!(
        message.contains(&format!("host protocol v{}", HOST_PROTOCOL + 1))
            && message.contains(&format!("this plugin v{HOST_PROTOCOL}")),
        "{message}"
    );
    assert_eq!(n.fake.hosts(), 1);
    // At plugin start, a record of the volume: one try, no restart.
    records::store_published(
        &n.layout,
        &PublishedRecord {
            v: PUBLISHED_RECORD_VERSION,
            handle: "a".into(),
            volume: "v".into(),
            tree: TreeRef::Root,
            target: a.clone(),
            read_only: false,
            pod: PodContext::default(),
            label: ClientLabel::parse("csi-x").unwrap(),
        },
    )
    .unwrap();
    fs::create_dir_all(&a).unwrap();
    let report = n.sup.reconcile(Vec::new()).await;
    assert_eq!(report.hosts, 0);
    tokio::time::sleep(std::time::Duration::from_secs(600)).await;
    assert_eq!(n.fake.hosts(), 2, "not tried again: {:?}", n.fake.events());
}

/// A start that exits 75 (another process holds the volume's lease) is
/// tried again once the lease is free, not after a timer: a crash's restart
/// and a reconcile's start alike.
#[tokio::test(start_paused = true)]
async fn a_busy_restart_waits_for_the_lease() {
    let max = Backoff::default().max;
    let n = Node::new();
    n.volume("v");
    let a = n.target("a");
    n.sup.publish(n.view("v", "v", &a)).await.unwrap();
    let lease = FileLock::try_take(&n.layout.state("v").join("actor.lock"), Mode::Exclusive)
        .unwrap()
        .expect("the test takes the lease");
    n.fake.world.lock().unwrap().busy_starts = 1;
    n.fake.kill(0);
    n.fake.until("spawn host v", 2).await;
    settle().await;
    tokio::time::advance(10 * max).await;
    settle().await;
    assert_eq!(
        n.fake.hosts(),
        2,
        "no timer starts it: {:?}",
        n.fake.events()
    );
    drop(lease);
    n.fake.until("spawn host v", 3).await;
    n.fake.until("reconcile", 2).await;
    let replayed: Vec<String> = n.fake.requests(2).iter().map(describe).collect();
    assert_eq!(
        replayed,
        [format!("open {}", a.display()), "reconcile".to_owned()]
    );
    n.sup.shutdown().await;

    // At plugin start, a recorded view whose host exits 75.
    let n = Node::new();
    n.volume("v");
    let a = n.target("a");
    fs::create_dir_all(&a).unwrap();
    records::store_published(
        &n.layout,
        &PublishedRecord {
            v: PUBLISHED_RECORD_VERSION,
            handle: "v".into(),
            volume: "v".into(),
            tree: TreeRef::Root,
            target: a.clone(),
            read_only: false,
            pod: PodContext::default(),
            label: ClientLabel::parse(&format!("csi-{}", target_key(&a))).unwrap(),
        },
    )
    .unwrap();
    let lease = FileLock::try_take(&n.layout.state("v").join("actor.lock"), Mode::Exclusive)
        .unwrap()
        .expect("the test takes the lease");
    n.fake.world.lock().unwrap().busy_starts = 1;
    let report = n.sup.reconcile(Vec::new()).await;
    assert_eq!(report.hosts, 0);
    settle().await;
    tokio::time::advance(10 * max).await;
    settle().await;
    assert_eq!(
        n.fake.hosts(),
        1,
        "no timer starts it: {:?}",
        n.fake.events()
    );
    drop(lease);
    n.fake.until("spawn host v", 2).await;
    n.fake.until("reconcile", 1).await;
    let replayed: Vec<String> = n.fake.requests(1).iter().map(describe).collect();
    assert_eq!(
        replayed,
        [format!("open {}", a.display()), "reconcile".to_owned()]
    );
    n.sup.shutdown().await;
}

/// The cache's phase record, as its host writes it, of the remote-backed
/// volume `id`: `phase` as JSON (`kind` and its fields).
fn write_phase(n: &Node, id: &str, phase: serde_json::Value) {
    let stamp = PhaseStamp {
        at: UnixNanos(1),
        node: Label::parse("node-1").unwrap(),
        pid: 1,
        by: Writer::Host,
    };
    let record = PhaseRecord {
        version: PhaseRecord::VERSION,
        volume: id.parse().unwrap(),
        phase: serde_json::from_value(phase).unwrap(),
        created: stamp.clone(),
        changed: stamp,
    };
    let dir = n.layout.node_state.join("caches").join(id);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("phase.json"), serde_json::to_vec(&record).unwrap()).unwrap();
    let read = agentfs_engine::cache::CacheDir::read_phase(&n.layout.node_state, record.volume);
    assert_eq!(
        read.unwrap(),
        Some(record),
        "the cache reads the record back"
    );
}

/// A `Serving` phase, its line value any commit's.
fn serving() -> serde_json::Value {
    serde_json::json!({
        "kind": "serving",
        "hold": "uid-1",
        "line": "0123456789abcdef0123456789abcdef01234567",
        "pending": null,
    })
}

fn published(n: &Node, handle: &str, target: &Path) {
    records::store_published(
        &n.layout,
        &PublishedRecord {
            v: PUBLISHED_RECORD_VERSION,
            handle: handle.into(),
            volume: handle.into(),
            tree: TreeRef::Root,
            target: target.to_path_buf(),
            read_only: false,
            pod: PodContext::default(),
            label: ClientLabel::parse(&format!("csi-{}", target_key(target))).unwrap(),
        },
    )
    .unwrap();
}

fn is_publish(request: &Request) -> bool {
    matches!(request, Request::Publish { .. })
}

/// A remote-backed volume's NodePublish: its host started with its home,
/// id, cache root and the profile's files (no rules installed by the
/// plugin, no pod named), then asked `publish` with the pod. While it
/// answers `unavailable` the CO is told UNAVAILABLE, naming the wait, and
/// no view is opened or recorded; once it answers `ok` the view is opened
/// at the target and recorded, on the same host.
#[tokio::test(start_paused = true)]
async fn a_remote_backed_publish_opens_once_its_host_serves() {
    let n = Node::new();
    n.remote("v");
    n.fake
        .world
        .lock()
        .unwrap()
        .publish
        .push_back(Answer::Unavailable(Some(Blocked::HomeUnreachable)));
    let a = n.target("a");
    let waits = n.sup.publish(n.view("v", "v", &a)).await;
    assert!(
        matches!(&waits, Err(Error::Unavailable(m)) if m.contains("its home cannot be reached")),
        "{waits:?}"
    );
    let spec = n.spec(0);
    assert_eq!(arg_after(&spec, "--home").as_deref(), Some("server"));
    assert_eq!(arg_after(&spec, "--volume-id").as_deref(), Some(HOME_ID));
    assert_eq!(
        arg_after(&spec, "--cache").map(PathBuf::from),
        Some(n.layout.node_state.clone())
    );
    assert_eq!(
        arg_after(&spec, "--exclude").map(PathBuf::from),
        Some(n.layout.rules_dir("v").join("exclude"))
    );
    assert_eq!(
        fs::read_to_string(n.layout.rules_dir("v").join("exclude")).unwrap(),
        "*.tmp\n"
    );
    assert_eq!(
        arg_after(&spec, "--attributes").map(PathBuf::from),
        Some(n.layout.rules_dir("v").join("attributes"))
    );
    assert_eq!(
        arg_values(&spec, "--include"),
        vec![
            n.layout.remote_config("server"),
            n.layout.volume_settings("v")
        ],
        "the home's node-state copy, then volume.config"
    );
    assert!(arg_after(&spec, "--staged-for").is_none());
    assert!(
        !n.layout.state("v").exists(),
        "no rules installed by the plugin"
    );
    assert!(records::load_published(&n.layout).0.is_empty());
    assert!(!n.fake.requests(0).iter().any(|r| open_at(r).is_some()));
    n.sup.publish(n.view("v", "v", &a)).await.unwrap();
    assert_eq!(n.fake.hosts(), 1, "the host was kept");
    let requests = n.fake.requests(0);
    let publishes: Vec<_> = requests
        .iter()
        .filter_map(|r| match r {
            Request::Publish { pod } => Some(pod.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(publishes, vec![n.view("v", "v", &a).pod; 2]);
    assert_eq!(
        requests.iter().filter_map(open_at).collect::<Vec<_>>(),
        vec![a.as_path()]
    );
    assert_eq!(records::load_published(&n.layout).0.len(), 1);
}

/// A server mirror (`serverMirror: "true"`) is defined at each host start
/// as the remote `agentfs-server`, first, once NodePublish has brought its
/// login; before, the host starts without it.
///
/// Mutation: drop the server mirror's includes from `prepare`.
#[tokio::test(start_paused = true)]
async fn a_server_mirror_is_included_once_its_login_is_here() {
    let repo = format!("east/{HOME_ID}.git");
    let mirrored = VolumeSettings {
        server_mirror: Some(repo.clone()),
        ..settings()
    };
    for with_login in [false, true] {
        let n = Node::with_server(true);
        n.remote_settings("v", HOME_ID, mirrored.clone());
        if with_login {
            fs::create_dir_all(n.layout.logins_dir()).unwrap();
            fs::write(n.layout.login("v"), "login").unwrap();
        }
        n.fake
            .world
            .lock()
            .unwrap()
            .publish
            .push_back(Answer::Unavailable(Some(Blocked::HomeUnreachable)));
        let a = n.target("a");
        let _ = n.sup.publish(n.view("v", "v", &a)).await;
        let spec = n.spec(0);
        let mut want = vec![
            n.layout.remote_config("server"),
            n.layout.volume_settings("v"),
        ];
        if with_login {
            want.insert(0, n.layout.home_settings("v"));
            let defined = fs::read_to_string(n.layout.home_settings("v")).unwrap();
            assert!(
                defined.starts_with("[remote \"agentfs-server\"]")
                    && defined.contains(&format!("/git/{repo}")),
                "{defined}"
            );
        }
        assert_eq!(arg_values(&spec, "--include"), want, "login: {with_login}");
    }
}

/// What a home host answers an `unpublish` is what NodeUnpublish answers:
/// `aborted` is ABORTED, `unavailable` UNAVAILABLE, `ok` OK with the view's
/// record and target removed, and with them the settled claim's own files.
/// The host closes the view itself: the plugin asks no close.
///
/// Mutation: map `Aborted` to OK.
#[tokio::test(start_paused = true)]
async fn unpublish_answer_maps() {
    let n = Node::new();
    n.remote("v");
    let a = n.target("a");
    n.sup.publish(n.view("v", "v", &a)).await.unwrap();
    n.fake.world.lock().unwrap().unpublish.extend([
        Answer::Aborted(Some(Blocked::Building)),
        Answer::Unavailable(None),
        Answer::Ok,
    ]);
    let aborted = n.sup.unpublish("v", &a).await;
    assert!(
        matches!(&aborted, Err(Error::Aborted(m)) if m.contains("its journal is being built")),
        "{aborted:?}"
    );
    assert_eq!(records::load_published(&n.layout).0.len(), 1);
    assert!(a.exists());
    let unavailable = n.sup.unpublish("v", &a).await;
    assert!(
        matches!(unavailable, Err(Error::Unavailable(_))),
        "{unavailable:?}"
    );
    n.sup.unpublish("v", &a).await.unwrap();
    assert!(records::load_published(&n.layout).0.is_empty());
    assert!(!a.exists(), "the target goes");
    assert!(
        !n.layout.volume_dir("v").exists(),
        "the settled claim's record goes"
    );
    let requests = n.fake.requests(0);
    assert_eq!(
        requests
            .iter()
            .filter(|r| matches!(r, Request::Unpublish))
            .count(),
        3
    );
    assert!(!requests.iter().any(|r| matches!(r, Request::Close { .. })));
}

/// NodeUnpublish of a remote-backed claim with no host running reads its
/// cache's phase record: settled answers OK, with no host; `Serving` starts
/// a host, which settles it, and answers ABORTED with the record kept.
///
/// Mutation: answer OK with no host.
#[tokio::test(start_paused = true)]
async fn unpublish_without_a_host_reads_the_record() {
    let n = Node::new();
    n.remote("v");
    let a = n.target("a");
    fs::create_dir_all(&a).unwrap();
    published(&n, "v", &a);
    write_phase(
        &n,
        HOME_ID,
        serde_json::json!({"kind": "settled", "line": null}),
    );
    n.sup.unpublish("v", &a).await.unwrap();
    assert_eq!(n.fake.hosts(), 0, "no host for a settled cache");
    assert!(records::load_published(&n.layout).0.is_empty());
    assert!(!a.exists());

    let n = Node::new();
    n.remote("v");
    fs::create_dir_all(&a).unwrap();
    published(&n, "v", &a);
    write_phase(&n, HOME_ID, serving());
    let aborted = n.sup.unpublish("v", &a).await;
    assert!(matches!(aborted, Err(Error::Aborted(_))), "{aborted:?}");
    assert_eq!(n.fake.hosts(), 1, "a host is started to settle it");
    assert_eq!(records::load_published(&n.layout).0.len(), 1);
    assert!(n.layout.csi_json("v").exists());
}

/// A plugin restart's replay of a remote-backed view opens it again on its
/// new host, and never asks `publish`: only NodePublish grants a take.
///
/// Mutation: send `Publish` on a plugin restart's replay.
#[tokio::test(start_paused = true)]
async fn replay_never_publishes() {
    let n = Node::new();
    n.remote("v");
    let a = n.target("a");
    fs::create_dir_all(&a).unwrap();
    published(&n, "v", &a);
    write_phase(&n, HOME_ID, serving());
    let report = n.sup.reconcile(Vec::new()).await;
    assert_eq!(report.hosts, 1);
    n.fake.until("reconcile", 1).await;
    let requests = n.fake.requests(0);
    assert_eq!(
        requests.iter().filter_map(open_at).collect::<Vec<_>>(),
        vec![a.as_path()]
    );
    assert!(!requests.iter().any(is_publish), "{requests:?}");
}

/// The plugin's shutdown ends its connection to a home host and never asks
/// `unpublish` or `stop`: the line stays held, and the host runs on.
///
/// Mutation: send `Unpublish` at the shutdown.
#[tokio::test(start_paused = true)]
async fn plugin_restart_keeps_line() {
    let n = Node::new();
    n.remote("v");
    let a = n.target("a");
    n.sup.publish(n.view("v", "v", &a)).await.unwrap();
    n.sup.shutdown().await;
    n.fake.until("disconnected host v", 1).await;
    assert!(!n.fake.events().contains(&"stop host v".to_owned()));
    let requests = n.fake.requests(0);
    assert!(
        !requests.iter().any(|r| matches!(r, Request::Unpublish)),
        "{requests:?}"
    );
    assert_eq!(records::load_published(&n.layout).0.len(), 1);
}

/// A home host that exits while its cache is not settled is started again
/// on the backoff, its view replayed with no `publish`; one that exits once
/// its cache has settled is not.
#[tokio::test(start_paused = true)]
async fn a_home_host_restarts_until_its_cache_settles() {
    let n = Node::new();
    n.remote("v");
    let a = n.target("a");
    n.sup.publish(n.view("v", "v", &a)).await.unwrap();
    write_phase(&n, HOME_ID, serving());
    n.fake.kill(0);
    n.fake.until("spawn host v", 2).await;
    // Each host's first calls end with a reconcile.
    n.fake.until("reconcile", 2).await;
    assert!(!n.fake.requests(1).iter().any(is_publish));
    assert_eq!(
        n.fake
            .requests(1)
            .iter()
            .filter_map(open_at)
            .collect::<Vec<_>>(),
        vec![a.as_path()]
    );
    write_phase(&n, HOME_ID, serde_json::json!({"kind": "removing"}));
    n.fake.exit(1, Exit::Code(0));
    for _ in 0..10 {
        settle().await;
    }
    assert_eq!(
        n.fake.hosts(),
        2,
        "a settled cache's host is not started again"
    );
    assert!(
        n.layout.csi_json("v").exists(),
        "the claim stays while its view's record does"
    );
}

/// At plugin start each remote-backed cache whose phase record is not
/// settled gets a host, with no record naming it (the claim's handle is
/// its volume's id, the cache's name); a remote-backed claim whose cache
/// settled and that no record names is forgotten.
#[tokio::test(start_paused = true)]
async fn reconcile_starts_a_host_per_unsettled_cache() {
    let n = Node::new();
    n.remote_with(HOME_ID, HOME_ID);
    write_phase(
        &n,
        HOME_ID,
        serde_json::json!({"kind": "fenced", "hold": "uid-1", "view_open": false, "saved": false}),
    );
    let settled = "0123abcd-0000-4000-8000-000000000002";
    n.remote_with(settled, settled);
    let report = n.sup.reconcile(Vec::new()).await;
    assert_eq!((report.caches, report.hosts), (1, 1), "{report:?}");
    assert_eq!(n.spec(0).label, format!("host {HOME_ID}"));
    assert!(n.layout.csi_json(HOME_ID).exists());
    assert!(
        !n.layout.volume_dir(settled).exists(),
        "a settled claim is forgotten"
    );
}

/// A remote-backed host that exits before it served, at any code: the CO
/// (the pod's events) is told why in a few words, and never the host's log,
/// which can name the home's URL.
#[tokio::test(start_paused = true)]
async fn a_remote_backed_hosts_log_never_reaches_the_co() {
    let url = "https://user@git.example.com/acme/home.git";
    for code in [1, 2, 3] {
        let n = Node::new();
        n.remote("v");
        {
            let mut world = n.fake.world.lock().unwrap();
            world.start_exit = Some(code);
            world.start_log = vec![format!(
                "tree HomeUnfit: server: fetching {url}: fatal: something went wrong"
            )];
        }
        let a = n.target("a");
        let published = n.sup.publish(n.view("v", "v", &a)).await;
        let Err(error) = published else {
            panic!("exit {code}: published");
        };
        let message = format!("{error:?}");
        assert!(
            !message.contains("example.com") && !message.contains("HomeUnfit"),
            "exit {code}: {message}"
        );
        assert!(
            message.contains("node plugin's log"),
            "exit {code}: {message}"
        );
    }
}

/// CreateVolume of a remote-backed class runs `agentfs init --home` in a
/// scratch state area, answers the id it prints, and leaves nothing on the
/// node.
#[tokio::test(start_paused = true)]
async fn create_on_home_answers_the_homes_id_and_leaves_nothing() {
    let n = Node::new();
    let params = node_params("n-v");
    let home = RemoteName::parse("server").unwrap();
    let start = n.sup.hold_start("v").await;
    let id = n
        .sup
        .create_on_home(&start, &params, &home, None)
        .await
        .unwrap();
    assert_eq!(id, HOME_ID.parse::<VolumeId>().unwrap());
    let spec = n.spec(0);
    assert_eq!(arg_after(&spec, "--home").as_deref(), Some("server"));
    let state = PathBuf::from(arg_after(&spec, "--state").unwrap());
    assert!(
        state.starts_with(&n.layout.node_state),
        "{}",
        state.display()
    );
    assert!(!state.exists(), "the scratch state area is removed");
    assert!(!n.layout.volume_dir("v").exists());
}

/// A create on a home that fails before its `agentfs init` (here: the
/// chart's git server named, and this plugin reaches none) leaves no
/// scratch area, nor one an earlier call left: the remotes' copies in it
/// hold credentials.
///
/// Mutation: drop `ScratchArea`'s `Drop` → `creating/v` is left.
#[tokio::test(start_paused = true)]
async fn a_create_on_home_that_fails_early_leaves_no_scratch_area() {
    let n = Node::new();
    let scratch = n.layout.creating_dir().join("v");
    fs::create_dir_all(scratch.join("remotes/server")).unwrap();
    fs::write(
        scratch.join("remotes/server/agentfsCredentials"),
        "password=x\n",
    )
    .unwrap();
    let params = node_params("n-v");
    let home = RemoteName::parse("server").unwrap();
    let id: VolumeId = HOME_ID.parse().unwrap();
    let repo = agentfs_contracts::identity::ServerPath::of(
        agentfs_contracts::identity::InstallId::parse("install").unwrap(),
        id,
    );
    let login =
        agentfs_csi::server_home::Login::generate(agentfs_contracts::identity::LoginUser::first(
            id,
            agentfs_contracts::identity::LoginKind::Writer,
        ))
        .unwrap();
    let start = n.sup.hold_start("v").await;
    let e = n
        .sup
        .create_on_home(&start, &params, &home, Some((&repo, &login)))
        .await
        .unwrap_err();
    assert!(
        matches!(&e, Error::FailedPrecondition(m) if m.contains("reaches none")),
        "{e:?}"
    );
    assert!(!scratch.exists(), "{}", scratch.display());
}

/// A create on a home whose task is dropped while its `agentfs init` runs
/// (the plugin stopping: its runtime ends) removes its scratch area, and
/// the next plugin's start sweeps whatever a killed one left under
/// `creating/` and `checking/`.
///
/// Mutation: drop `ScratchArea`'s `Drop` → the area outlives the runtime;
/// drop the sweep from `reconcile` → the planted areas stay.
#[test]
fn a_stopped_create_leaves_no_scratch_area_and_a_start_sweeps_them() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    let (n, scratch) = runtime.block_on(async {
        let n = Node::new();
        n.fake.world.lock().unwrap().held_inits = true;
        let params = node_params("n-v");
        let home = RemoteName::parse("server").unwrap();
        let start = n.sup.hold_start("v").await;
        let create = n.sup.create_on_home(&start, &params, &home, None);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), create)
                .await
                .is_err(),
            "the init still runs"
        );
        let scratch = n.layout.creating_dir().join("v");
        assert!(scratch.exists(), "the init runs in its scratch area");
        (n, scratch)
    });
    drop(runtime);
    assert!(!scratch.exists(), "{}", scratch.display());

    let left = n.layout.creating_dir().join("w/remotes/server");
    fs::create_dir_all(&left).unwrap();
    fs::write(left.join("agentfsCredentials"), "password=x\n").unwrap();
    fs::create_dir_all(n.layout.checking_dir()).unwrap();
    fs::write(n.layout.checking_dir().join("server.0011223344556677"), "x").unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        n.restart().reconcile(Vec::new()).await;
    });
    assert!(!n.layout.creating_dir().exists());
    assert!(!n.layout.checking_dir().exists());
}

/// One CSI call that asks its volume's host one request.
#[derive(Debug, Clone, Copy)]
enum Call {
    Publish,
    Unpublish,
    ForkCreate,
    ForkEnd,
    /// A remote-backed claim's NodePublish (`publish`, then `open`).
    HomePublish,
    /// A remote-backed claim's NodeUnpublish (`unpublish`).
    HomeUnpublish,
}

impl Call {
    fn home(self) -> bool {
        matches!(self, Call::HomePublish | Call::HomeUnpublish)
    }

    /// The host request it asks, as `describe` names it, for the view at
    /// `at`.
    fn asks(self, at: &Path) -> String {
        match self {
            Call::Publish => format!("open {}", at.display()),
            Call::Unpublish => format!("close {}", at.display()),
            Call::ForkCreate => "fork_create f".to_owned(),
            Call::ForkEnd => "fork_end f".to_owned(),
            Call::HomePublish => "publish".to_owned(),
            Call::HomeUnpublish => "unpublish".to_owned(),
        }
    }

    async fn run(self, sup: &Arc<Supervisor>, view: &ViewSpec) -> Result<(), Error> {
        match self {
            Call::Publish | Call::HomePublish => sup.publish(view.clone()).await,
            Call::Unpublish | Call::HomeUnpublish => {
                sup.unpublish(&view.handle, &view.target).await
            }
            Call::ForkCreate => sup
                .create_fork(&view.volume, TreeRef::Root, key("f"), automatic())
                .await
                .map(drop),
            Call::ForkEnd => sup.end_fork(&view.volume, key("f")).await,
        }
    }
}

/// Every host request a CSI call asks (open, close, fork create, fork end,
/// publish, unpublish), its reply lost with a plugin that stopped while
/// the host carried it out: the kubelet's retry on the restarted plugin,
/// reconnected to the same host, answers OK as the first would have, and
/// so does the retry after it, with the node's records as that answer
/// leaves them.
///
/// Mutation: NodeUnpublish of a target no record names (its close done
/// already) refused → red.
#[tokio::test(start_paused = true)]
async fn every_call_repeated_after_a_dropped_connection_answers_as_the_first() {
    for call in [
        Call::Publish,
        Call::Unpublish,
        Call::ForkCreate,
        Call::ForkEnd,
        Call::HomePublish,
        Call::HomeUnpublish,
    ] {
        let n = Node::new();
        if call.home() {
            n.remote("v");
            write_phase(&n, HOME_ID, serving());
        } else {
            n.volume("v");
        }
        let a = n.target("a");
        let view = n.view("v", "v", &a);
        match call {
            Call::Unpublish | Call::HomeUnpublish => n.sup.publish(view.clone()).await.unwrap(),
            Call::ForkEnd => Call::ForkCreate.run(&n.sup, &view).await.unwrap(),
            _ => {}
        }
        let asked = call.asks(&a);
        n.fake.hold(&asked);
        let first = {
            let (sup, view) = (n.sup.clone(), view.clone());
            tokio::spawn(async move { call.run(&sup, &view).await })
        };
        n.fake.until(&asked, 1).await;
        n.sup.shutdown().await;
        let lost = first.await.unwrap();
        assert!(lost.is_err(), "{call:?}: its reply was lost: {lost:?}");
        n.fake.release(&asked);
        let restarted = n.restart();
        restarted.reconcile(n.fake.running()).await;
        for retry in 1..=2 {
            let again = call.run(&restarted, &view).await;
            assert!(again.is_ok(), "{call:?}, retry {retry}: {again:?}");
        }
        let records = records::load_published(&n.layout).0;
        match call {
            Call::Publish | Call::HomePublish => {
                assert_eq!(records.len(), 1, "{call:?}");
                assert_eq!(records[0].target, a, "{call:?}");
            }
            Call::Unpublish | Call::HomeUnpublish => {
                assert!(records.is_empty(), "{call:?}: {records:?}");
                assert!(!a.exists(), "{call:?}: the target goes");
            }
            Call::ForkCreate | Call::ForkEnd => assert!(records.is_empty(), "{call:?}"),
        }
    }
}

/// A plugin restart's reconnect to a remote-backed host opens the recorded
/// view the host does not serve and asks no `publish`: only the kubelet's
/// NodePublish takes the line. The host is not started again.
///
/// Mutation: adoption replays through `open_remote` → red.
#[tokio::test(start_paused = true)]
async fn a_remote_backed_hosts_adoption_asks_no_publish() {
    let n = Node::new();
    n.remote("v");
    write_phase(&n, HOME_ID, serving());
    let a = n.target("a");
    fs::create_dir_all(&a).unwrap();
    published(&n, "v", &a);
    // The keeper's host of the volume, serving no view (as after the
    // previous plugin's open of it was lost).
    n.fake.start_host(HostSpec {
        volume: "v".into(),
        name: VolumeName::parse("n-v").unwrap(),
        home: Some(HomeHost {
            home: RemoteName::parse("server").unwrap(),
            id: HOME_ID.parse().unwrap(),
            includes: Vec::new(),
            exclude: None,
            attributes: None,
        }),
        disk: None,
        dropped: Vec::new(),
    });
    let report = n.sup.reconcile(n.fake.running()).await;
    assert_eq!((report.reconnected, report.hosts), (1, 0), "{report:?}");
    n.fake.until("reconcile", 1).await;
    assert_eq!(n.fake.hosts(), 1, "no host was started");
    let asked: Vec<String> = n.fake.requests(0).iter().map(describe).collect();
    assert_eq!(
        asked,
        [format!("open {}", a.display()), "reconcile".to_owned()]
    );
}

/// The node's two pods: the plugin's current, the hosts pod `outdated`.
fn hosts_outdated(outdated: bool) -> SwitchEvent {
    let pod = |name: &str, outdated| NodePod {
        name: name.into(),
        uid: PodUid(format!("uid-{name}")),
        outdated,
        image: None,
    };
    SwitchEvent::Rollout(RolloutState {
        plugin: pod("plugin", false),
        hosts: Some(pod("hosts", outdated)),
        hosts_pending: false,
    })
}

/// An outdated hosts pod with a host running: starts are admitted while
/// the host runs; once the last view's unpublish stops it, the node
/// switches (both deletes named, once), and a start after is refused
/// `UNAVAILABLE` and starts no host; a failed delete admits it again.
///
/// Mutations: the host's hold released at its start rather than its exit;
/// no admit before a host's start → red.
#[tokio::test(start_paused = true)]
async fn the_node_switches_once_its_last_host_ends() {
    let n = Node::new();
    n.volume("v");
    n.volume("w");
    let mut steps = n.sup.switch_steps();
    let (a, b, c) = (n.target("a"), n.target("b"), n.target("c"));
    n.sup.publish(n.view("v", "v", &a)).await.unwrap();
    n.sup.on_switch(hosts_outdated(true));
    assert!(
        matches!(n.sup.switch_state(), SwitchState::Waiting { holders }
            if holders == BTreeSet::from([Holder::Host("v".into())])),
        "{:?}",
        n.sup.switch_state()
    );
    // Waiting admits: a second volume's host starts, and ends.
    n.sup.publish(n.view("w", "w", &b)).await.unwrap();
    n.sup.unpublish("w", &b).await.unwrap();
    settle().await;
    assert!(steps.try_recv().is_err(), "a host still runs");
    n.sup.unpublish("v", &a).await.unwrap();
    settle().await;
    assert!(
        matches!(
            steps.try_recv(),
            Ok(SwitchStep::DeleteBoth { hosts, plugin })
                if hosts.name == "hosts" && plugin.name == "plugin"
        ),
        "{:?}",
        n.sup.switch_state()
    );
    assert!(steps.try_recv().is_err(), "named once");
    assert_eq!(n.sup.switch_state(), SwitchState::Switching);
    let hosts = n.fake.hosts();
    let refused = n.sup.publish(n.view("v", "v", &c)).await.unwrap_err();
    assert!(
        matches!(&refused, Error::Unavailable(m) if m.contains("node node-1 is switching")),
        "{refused:?}"
    );
    assert_eq!(n.fake.hosts(), hosts, "no host started while switching");
    assert!(!n.layout.published("v").exists());
    let ensured = n
        .sup
        .ensure("pvc-1", &node_params("apps.data.pvc-1"))
        .await
        .unwrap_err();
    assert!(matches!(ensured, Error::Unavailable(_)), "{ensured:?}");
    // The delete failed: starts are admitted again.
    n.sup.on_switch(SwitchEvent::DeleteFailed);
    n.sup.publish(n.view("v", "v", &c)).await.unwrap();
    assert_eq!(n.fake.hosts(), hosts + 1);
}

/// The hosts a restarted plugin reconnects to hold the node from its
/// first rollout state: an outdated hosts pod waits for them.
///
/// Mutation: the running hosts not held at the reconcile → red.
#[tokio::test(start_paused = true)]
async fn a_reconnected_host_holds_the_node() {
    let n = Node::new();
    n.volume("v");
    let a = n.target("a");
    n.sup.publish(n.view("a", "v", &a)).await.unwrap();
    n.sup.shutdown().await;
    let restarted = n.restart();
    let mut steps = restarted.switch_steps();
    restarted.reconcile(n.fake.running()).await;
    restarted.on_switch(hosts_outdated(true));
    assert!(
        matches!(restarted.switch_state(), SwitchState::Waiting { .. }),
        "{:?}",
        restarted.switch_state()
    );
    assert!(steps.try_recv().is_err());
    restarted.unpublish("a", &a).await.unwrap();
    settle().await;
    assert!(matches!(
        steps.try_recv(),
        Ok(SwitchStep::DeleteBoth { .. })
    ));
}

/// The holders of the node while it waits, or `None` in another state.
fn holders(n: &Node) -> Option<BTreeSet<Holder>> {
    match n.sup.switch_state() {
        SwitchState::Waiting { holders } => Some(holders),
        _ => None,
    }
}

/// A CreateVolume on a home whose call is cancelled (the provisioner's
/// timeout) while its `agentfs init` runs: the init holds the node until
/// it exits, then the node switches; the scratch area is removed by the
/// work the call left running.
///
/// Mutation: the create awaited in the caller's future, not run as a task
/// of its own (`detached`) → the init's hold is dropped with the cancelled
/// call, or never released when released after its await. The hold's own
/// release on drop is `a_dropped_hold_releases_once`'s.
#[tokio::test(start_paused = true)]
async fn a_cancelled_create_releases_the_node() {
    let n = Node::new();
    n.fake.world.lock().unwrap().held_inits = true;
    let mut steps = n.sup.switch_steps();
    let params = node_params("n-v");
    let home = RemoteName::parse("server").unwrap();
    {
        let start = n.sup.hold_start("v").await;
        let create = n.sup.create_on_home(&start, &params, &home, None);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), create)
                .await
                .is_err(),
            "the init still runs"
        );
    }
    n.sup.on_switch(hosts_outdated(true));
    assert_eq!(
        holders(&n),
        Some(BTreeSet::from([Holder::Child("init v".into())])),
        "the running init holds the node"
    );
    let scratch = PathBuf::from(arg_after(&n.spec(0), "--state").unwrap());
    n.fake.end_inits();
    settle().await;
    assert!(
        matches!(steps.try_recv(), Ok(SwitchStep::DeleteBoth { .. })),
        "{:?}",
        n.sup.switch_state()
    );
    assert!(!scratch.exists(), "{}", scratch.display());
    // The start lock was free once the init's work ended.
    drop(n.sup.hold_start("v").await);
}

/// An ensure (NodePublish of a static PV, CreateVolume) cancelled while
/// its `agentfs init` runs finishes anyway: its rules are installed, and
/// the node is released at the init's exit.
#[tokio::test(start_paused = true)]
async fn a_cancelled_ensure_releases_the_node() {
    let n = Node::new();
    n.fake.world.lock().unwrap().held_inits = true;
    let mut steps = n.sup.switch_steps();
    let params = node_params("apps.data.pvc-1");
    let ensure = n.sup.ensure("pvc-1", &params);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(10), ensure)
            .await
            .is_err()
    );
    n.sup.on_switch(hosts_outdated(true));
    assert_eq!(
        holders(&n),
        Some(BTreeSet::from([Holder::Child("init pvc-1".into())]))
    );
    n.fake.end_inits();
    settle().await;
    assert!(
        matches!(steps.try_recv(), Ok(SwitchStep::DeleteBoth { .. })),
        "{:?}",
        n.sup.switch_state()
    );
    assert!(
        n.layout
            .state("pvc-1")
            .join("history.git/info/exclude")
            .exists(),
        "the work the call left ran to its end"
    );
}

/// How many times `<request> <path>` was asked of host `host`.
fn asked(n: &Node, host: usize, what: &str) -> usize {
    n.fake
        .requests(host)
        .iter()
        .filter(|r| describe(r) == what)
        .count()
}

/// A restarted host refuses a replayed open for a reason that can pass (a
/// mount that failed): the record is kept, the host is not stopped, and
/// the open is tried again after the backoff and served.
///
/// Mutation: the replay removes the record of a refused view → the host is
/// stopped as idle and the view is never opened again.
#[tokio::test(start_paused = true)]
async fn a_transiently_refused_replay_keeps_the_record_and_retries() {
    let n = Node::new();
    n.volume("v");
    let a = n.target("a");
    n.sup.publish(n.view("v", "v", &a)).await.unwrap();
    let open_a = format!("open {}", a.display());
    n.fake
        .world
        .lock()
        .unwrap()
        .open_refusals
        .insert(a.clone(), VecDeque::from([RefusalKind::MountFailed]));
    n.fake.kill(0);
    n.fake.until(&open_a, 2).await;
    // Each step waits for the start lock, which a retry holds while it
    // opens: the host's replies travel a socket, which the paused clock
    // does not wait for.
    for _ in 0..30 {
        n.sup.in_use("v").await;
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    n.sup.in_use("v").await;
    assert_eq!(asked(&n, 1, &open_a), 2, "refused, then served");
    assert!(
        !n.fake.events().contains(&"stop host v".to_owned()),
        "{:?}",
        n.fake.events()
    );
    let records = records::load_published(&n.layout).0;
    assert_eq!(records.len(), 1, "{records:?}");
    // Served: the unpublish closes it on the host, which then stops.
    n.sup.unpublish("v", &a).await.unwrap();
    assert_eq!(
        n.fake.requests(1).last().map(describe),
        Some(format!("close {}", a.display()))
    );
    n.fake.until("stop host v", 1).await;
}

/// A replayed open refused for a reason asking again does not change (the
/// fork's key ended) is not retried; its record, its host and the node's
/// hold stay until the kubelet's NodeUnpublish, which detaches the stale
/// layer left at the target and stops the host.
///
/// Mutation: the replay removes the record of a refused view → the host is
/// stopped and the node released while the pod still runs.
#[tokio::test(start_paused = true)]
async fn a_finally_refused_replay_keeps_the_record_until_unpublish() {
    let n = Node::new();
    n.volume("v");
    let mut steps = n.sup.switch_steps();
    let a = n.target("a");
    n.sup.publish(n.view("v", "v", &a)).await.unwrap();
    let open_a = format!("open {}", a.display());
    n.fake
        .world
        .lock()
        .unwrap()
        .open_refusals
        .insert(a.clone(), VecDeque::from([RefusalKind::KeyEnded]));
    n.fake.kill(0);
    n.fake.until(&open_a, 2).await;
    for _ in 0..60 {
        assert!(n.sup.in_use("v").await.is_some());
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    assert!(n.sup.in_use("v").await.is_some());
    assert_eq!(asked(&n, 1, &open_a), 1, "not retried");
    assert!(!n.fake.events().contains(&"stop host v".to_owned()));
    assert_eq!(records::load_published(&n.layout).0.len(), 1);
    n.sup.on_switch(hosts_outdated(true));
    assert_eq!(
        holders(&n),
        Some(BTreeSet::from([Holder::Host("v".into())])),
        "the host of the pod's view holds the node"
    );
    // The crashed host's mount is left at the target.
    n.table.mounts.lock().unwrap().insert(
        a.clone(),
        vec![MountState::Stale {
            source: "agentfs:n-v".into(),
        }],
    );
    n.sup.unpublish("v", &a).await.unwrap();
    assert_eq!(*n.table.detaches.lock().unwrap(), vec![a.clone()]);
    assert!(!a.exists());
    assert!(records::load_published(&n.layout).0.is_empty());
    n.fake.until("stop host v", 1).await;
    settle().await;
    assert!(matches!(
        steps.try_recv(),
        Ok(SwitchStep::DeleteBoth { .. })
    ));
}

/// A retry of a refused replayed open ends when its host is replaced: the
/// new host replays the record itself, and the old retry opens nothing on
/// it.
///
/// Mutation: the retry does not compare the host's generation → the view
/// is opened twice on the new host.
#[tokio::test(start_paused = true)]
async fn a_replay_retry_stops_when_the_host_is_replaced() {
    let n = Node::new();
    n.volume("v");
    let a = n.target("a");
    n.sup.publish(n.view("v", "v", &a)).await.unwrap();
    let open_a = format!("open {}", a.display());
    n.fake
        .world
        .lock()
        .unwrap()
        .open_refusals
        .insert(a.clone(), VecDeque::from([RefusalKind::MountFailed; 3]));
    n.fake.kill(0);
    // The replay's open and two retries (after 1 s and 2 s) are refused;
    // the next retry is due 4 s later.
    n.fake.until(&open_a, 4).await;
    settle().await;
    n.fake.kill(1);
    n.fake.until(&open_a, 5).await;
    for _ in 0..30 {
        assert!(n.sup.in_use("v").await.is_some());
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    assert!(n.sup.in_use("v").await.is_some());
    assert_eq!(asked(&n, 1, &open_a), 3);
    assert_eq!(asked(&n, 2, &open_a), 1, "{:?}", n.fake.events());
    assert_eq!(records::load_published(&n.layout).0.len(), 1);
}

/// A retry of a refused replayed open falls due while a NodeUnpublish of
/// that view has asked its close (a no-op: the host does not serve it) and
/// not yet removed its record: the retry leaves the claim alone, so the
/// host never serves the view at a target the unpublish then detaches and
/// deletes. Another view keeps the host running, as it would keep the
/// stale view.
///
/// Mutation: the retry opens without taking the claim's lock → the view
/// is opened again after its close, on a host that outlives the unpublish.
#[tokio::test(start_paused = true)]
async fn a_replay_retry_never_reopens_a_view_being_unpublished() {
    let n = Node::new();
    n.volume("v");
    let (a, b) = (n.target("a"), n.target("b"));
    n.sup.publish(n.view("a", "v", &a)).await.unwrap();
    n.sup.publish(n.view("b", "v", &b)).await.unwrap();
    let (open_a, close_a) = (
        format!("open {}", a.display()),
        format!("close {}", a.display()),
    );
    n.fake
        .world
        .lock()
        .unwrap()
        .open_refusals
        .insert(a.clone(), VecDeque::from([RefusalKind::MountFailed]));
    n.fake.kill(0);
    n.fake.until(&open_a, 2).await;
    n.fake.hold(&close_a);
    let unpublish = spawn_unpublish(&n, "a", &a);
    n.fake.until(&close_a, 1).await;
    // The retry falls due (after 1 s) while the close's answer is held.
    for _ in 0..5 {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        settle().await;
    }
    assert!(!unpublish.is_finished(), "its close is still held");
    n.fake.release(&close_a);
    unpublish.await.unwrap().unwrap();
    // Further rounds find no record of a.
    for _ in 0..30 {
        n.sup.in_use("v").await;
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    assert_eq!(
        asked(&n, 1, &open_a),
        1,
        "only the replay's refused open: {:?}",
        n.fake.events()
    );
    assert!(!a.exists());
    let records = records::load_published(&n.layout).0;
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].handle, "b");
    assert!(!n.fake.events().contains(&"stop host v".to_owned()));
}

/// A node volume mirroring `server`, as CreateVolume leaves it.
fn mirrored_volume(n: &Node, v: &str) {
    fs::create_dir_all(n.layout.state(v).join("history.git")).unwrap();
    records::store_claim(
        &n.layout,
        v,
        &ClaimRecord {
            v: CLAIM_RECORD_VERSION,
            capacity_bytes: 0,
            claim: ClaimKind::Volume {
                name: VolumeName::parse(&format!("n-{v}")).unwrap(),
                settings: VolumeSettings {
                    mirrors: vec![RemoteName::parse("server").unwrap()],
                    ..settings()
                },
            },
        },
    )
    .unwrap();
}

/// Polls `done` while time is paused (each sleep lets the watch task run),
/// for at most a minute of paused time.
async fn eventually(what: &str, done: impl Fn() -> bool) {
    for _ in 0..600 {
        if done() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("{what}: not after a minute");
}

/// A host's start reads each remote it uses and writes its node-state
/// copy before the host starts: the copy's files (0600, the directory
/// 0700), then its config, which the host's includes name.
///
/// Mutation: start the host before the refresh → no copy at the spawn.
#[tokio::test(start_paused = true)]
async fn a_start_writes_the_remote_copy_before_the_host() {
    use std::os::unix::fs::PermissionsExt as _;
    let n = Node::new();
    n.remotes.set(
        "server",
        &[
            ("config", SERVER_CONFIG),
            ("claimNamespaces", "apps"),
            ("agentfsCredentials", "username=u\npassword=one\n"),
        ],
    );
    mirrored_volume(&n, "v");
    let a = n.target("a");
    n.sup.publish(n.view("v", "v", &a)).await.unwrap();
    let copy = n.layout.remote_copy("server");
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&copy), 0o700);
    assert_eq!(mode(&copy.join("config")), 0o600);
    assert_eq!(mode(&copy.join("agentfsCredentials")), 0o600);
    let config = fs::read_to_string(copy.join("config")).unwrap();
    assert!(
        config.contains(&format!(
            "agentfsCredentials = \"{}\"",
            copy.join("agentfsCredentials").display()
        )),
        "{config}"
    );
    let includes = agentfs_engine::operator_settings::OperatorSettings::read(&n.layout.state("v"))
        .unwrap()
        .includes()
        .to_vec();
    assert!(includes.contains(&copy.join("config")), "{includes:?}");
}

/// The includes installed into node volume `v`'s state area.
fn includes_of(n: &Node, v: &str) -> Vec<PathBuf> {
    agentfs_engine::operator_settings::OperatorSettings::read(&n.layout.state(v))
        .unwrap()
        .includes()
        .to_vec()
}

/// While a host uses a remote, its object is watched: a rotated
/// credential replaces the copy's file in place (the host re-reads it at
/// its next push), and a deleted object removes the copy. A 403 at another
/// volume's start keeps the copy, so a passing 403 never wipes live
/// credentials, and that volume starts on it.
///
/// Mutation: remove the copy on a 403 → the copy is gone after the start.
#[tokio::test(start_paused = true)]
async fn a_watch_carries_a_rotation_and_a_delete_and_a_403_keeps_the_copy() {
    let n = Node::new();
    let object = |password: &str| {
        vec![
            ("config".to_owned(), SERVER_CONFIG.to_owned()),
            ("claimNamespaces".to_owned(), "*".to_owned()),
            (
                "agentfsCredentials".to_owned(),
                format!("username=u\npassword={password}\n"),
            ),
        ]
    };
    let set = |password: &str| {
        let data = object(password);
        let pairs: Vec<(&str, &str)> = data.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        n.remotes.set("server", &pairs);
    };
    set("one");
    mirrored_volume(&n, "v");
    let a = n.target("a");
    n.sup.publish(n.view("v", "v", &a)).await.unwrap();
    let credentials = n.layout.remote_copy("server").join("agentfsCredentials");
    let read = || fs::read_to_string(&credentials).unwrap_or_default();
    assert!(read().contains("password=one"));
    set("two");
    eventually("the rotated credential reaches the copy", || {
        read().contains("password=two")
    })
    .await;

    // A 403 at a start: the start goes on, on the copy, which is kept.
    n.remotes
        .fail("server", SourceError::NotGranted("forbidden".into()));
    mirrored_volume(&n, "w");
    let b = n.target("b");
    n.sup.publish(n.view("w", "w", &b)).await.unwrap();
    assert!(read().contains("password=two"), "a 403 keeps the copy");
    assert!(includes_of(&n, "w").contains(&n.layout.remote_config("server")));

    // Deleted: the watch removes the copy.
    set("two");
    n.remotes.delete("server");
    eventually("the deleted object's copy is removed", || {
        !n.layout.remote_copy("server").exists()
    })
    .await;
}

/// A mirror refused at a host's start never refuses it: the volume
/// records whatever the mirror's object says. The API unreached, a 403 or
/// a refused object start on the node's copy, kept as it was; a deleted
/// object (404) removes the copy, and the host starts without the mirror,
/// as it does for any refusal on a node holding no copy, told so by a
/// `--dropped-remote` naming the refusal's kind (its alarm,
/// `agentfs.remote.dropped`); a host on a copy is told of none.
///
/// Mutation: refuse the start on a mirror's refusal (the release before)
/// → the publishes fail. Mutation: leave out `--dropped-remote` → no
/// dropped remote is named.
#[tokio::test(start_paused = true)]
async fn a_mirror_refused_at_a_start_never_stops_recording() {
    let n = Node::new();
    mirrored_volume(&n, "v");
    let a = n.target("a");
    n.sup.publish(n.view("v", "v", &a)).await.unwrap();
    let copy = n.layout.remote_config("server");
    let written = fs::read_to_string(&copy).unwrap();

    // With the copy: the API unreached, a 403, a refused object.
    let refusals = [
        ("w", Some(SourceError::Unreached("no answer".into()))),
        ("x", Some(SourceError::NotGranted("forbidden".into()))),
        ("y", None),
    ];
    for (v, error) in refusals {
        match error {
            Some(error) => n.remotes.fail("server", error),
            None => n.remotes.set(
                "server",
                &[
                    (
                        "config",
                        "[remote \"server\"]\n\turl = https://h.example/s.git\n\tagentfsRootBranch = main\n",
                    ),
                    ("claimNamespaces", "*"),
                ],
            ),
        }
        mirrored_volume(&n, v);
        let target = n.target(&format!("t-{v}"));
        n.sup.publish(n.view(v, v, &target)).await.unwrap();
        assert!(includes_of(&n, v).contains(&copy), "{v}: on the copy");
        assert!(dropped_of(&n).is_empty(), "{v}: no mirror dropped");
        assert_eq!(
            fs::read_to_string(&copy).unwrap(),
            written,
            "{v}: the copy kept"
        );
    }

    // Deleted: the copy is removed and the host starts without the mirror.
    n.remotes.delete("server");
    mirrored_volume(&n, "z");
    let target = n.target("t-z");
    n.sup.publish(n.view("z", "z", &target)).await.unwrap();
    assert!(!n.layout.remote_copy("server").exists());
    assert_eq!(includes_of(&n, "z"), vec![n.layout.volume_settings("z")]);
    assert_eq!(dropped_of(&n), ["server=missing"]);

    // No copy and a 403, or the API unreached: started without it too.
    for (v, error, kind) in [
        (
            "p",
            SourceError::NotGranted("forbidden".into()),
            "not-granted",
        ),
        ("q", SourceError::Unreached("no answer".into()), "unreached"),
    ] {
        n.remotes.fail("server", error);
        mirrored_volume(&n, v);
        let target = n.target(&format!("t-{v}"));
        n.sup.publish(n.view(v, v, &target)).await.unwrap();
        assert_eq!(includes_of(&n, v), vec![n.layout.volume_settings(v)]);
        assert_eq!(dropped_of(&n), [format!("server={kind}")]);
    }

    // Fixed: the next start includes the mirror again.
    n.remotes.set(
        "server",
        &[("config", SERVER_CONFIG), ("claimNamespaces", "*")],
    );
    mirrored_volume(&n, "r");
    let target = n.target("t-r");
    n.sup.publish(n.view("r", "r", &target)).await.unwrap();
    assert!(includes_of(&n, "r").contains(&copy));
    assert!(dropped_of(&n).is_empty());
}

/// A start judges each remote by the namespace of the pod it serves, as
/// CreateVolume judged the claim's, so a static or rebound PV naming a
/// remote reaches it only from a namespace its `claimNamespaces` admits,
/// and narrowing them revokes it at the volume's next start: a mirror that
/// does not admit the pod's namespace is left out (`claim-namespace`,
/// its alarm), though the node holds its copy; a home refuses the start
/// (`PERMISSION_DENIED`) and no host runs. A pod of an admitted namespace
/// starts with both.
///
/// Mutation: judge no namespace at a start → the mirror is included and
/// the home's host starts.
#[tokio::test(start_paused = true)]
async fn a_start_judges_its_remotes_by_the_pods_namespace() {
    let n = Node::new();
    let in_ns = |handle: &str, target: &Path, namespace: &str| {
        let mut view = n.view(handle, handle, target);
        view.pod.namespace = Some(Label::parse(namespace).unwrap());
        view
    };
    let admitting = |namespaces: &str| {
        n.remotes.set(
            "server",
            &[("config", SERVER_CONFIG), ("claimNamespaces", namespaces)],
        );
    };
    admitting("apps");
    // A mirror: admitted, then narrowed away; the copy stays on the node.
    mirrored_volume(&n, "v");
    let a = n.target("a");
    n.sup.publish(in_ns("v", &a, "apps")).await.unwrap();
    assert!(includes_of(&n, "v").contains(&n.layout.remote_config("server")));
    assert!(dropped_of(&n).is_empty());
    n.sup.unpublish("v", &a).await.unwrap();
    admitting("team-a");
    n.sup.publish(in_ns("v", &a, "apps")).await.unwrap();
    assert!(n.layout.remote_config("server").is_file(), "the copy kept");
    assert_eq!(includes_of(&n, "v"), vec![n.layout.volume_settings("v")]);
    assert_eq!(dropped_of(&n), ["server=claim-namespace"]);
    n.sup.unpublish("v", &a).await.unwrap();

    // A home: refused, though the node holds its copy.
    n.remote("w");
    let b = n.target("b");
    let specs = n.fake.world.lock().unwrap().specs.len();
    let e = n.sup.publish(in_ns("w", &b, "apps")).await.unwrap_err();
    assert!(
        matches!(&e, Error::PermissionDenied(m)
            if m.contains("claim namespace apps may not use remote server")
                && m.contains("claim-namespace")),
        "{e:?}"
    );
    assert_eq!(n.fake.world.lock().unwrap().specs.len(), specs, "no host");
    admitting("apps,team-a");
    n.sup.publish(in_ns("w", &b, "apps")).await.unwrap();
    assert_eq!(n.fake.world.lock().unwrap().specs.len(), specs + 1);
}

/// The `--dropped-remote` values of the last host started.
fn dropped_of(n: &Node) -> Vec<String> {
    let spec = n.fake.world.lock().unwrap().specs.last().unwrap().clone();
    arg_values(&spec, "--dropped-remote")
        .iter()
        .map(|v| v.display().to_string())
        .collect()
}

/// A remote-backed volume cannot record without its home: a home refused
/// at a start with no copy on the node refuses the start, naming the
/// refusal, and no host is started. With a copy, a 403 or the API
/// unreached start on it.
///
/// Mutation: start without the home's copy → a host is spawned.
#[tokio::test(start_paused = true)]
async fn a_home_refused_without_a_copy_refuses_the_start() {
    let n = Node::new();
    n.remote("v");
    n.remotes.delete("server");
    let a = n.target("a");
    let e = n.sup.publish(n.view("v", "v", &a)).await.unwrap_err();
    assert!(
        matches!(&e, Error::FailedPrecondition(m)
            if m.contains("missing") && m.contains("agentfs-remote-server")),
        "{e:?}"
    );
    assert!(n.fake.world.lock().unwrap().specs.is_empty(), "no host");

    n.remotes
        .fail("server", SourceError::Unreached("no answer".into()));
    let e = n.sup.publish(n.view("v", "v", &a)).await.unwrap_err();
    assert!(
        matches!(&e, Error::Unavailable(m) if m.contains("was not read")),
        "{e:?}"
    );
    assert!(n.fake.world.lock().unwrap().specs.is_empty(), "no host");

    // With a copy written once, a 403 starts on it.
    n.remotes.set(
        "server",
        &[("config", SERVER_CONFIG), ("claimNamespaces", "*")],
    );
    n.sup.publish(n.view("v", "v", &a)).await.unwrap();
    n.remotes
        .fail("server", SourceError::NotGranted("forbidden".into()));
    n.remote_with("w", "6f1b3c1e-0d4e-4c55-9d43-3a8a2f0c6a11");
    let b = n.target("b");
    n.sup.publish(n.view("w", "w", &b)).await.unwrap();
    let spec = n.fake.world.lock().unwrap().specs.last().unwrap().clone();
    assert_eq!(
        arg_values(&spec, "--include"),
        vec![
            n.layout.remote_config("server"),
            n.layout.volume_settings("w")
        ]
    );
}

/// The volume id fake hosts' hellos name.
const DISK_ID: &str = "01234567-89ab-4def-8123-456789abcdef";

/// A volume's own disk, as the cluster and the kubelet show it: a directory
/// with a mark, mounted anew at each [`NodeDisks::fresh_mount`].
#[derive(Debug)]
struct FakeDisk {
    dir: PathBuf,
    state: Mutex<DiskSeen>,
}

#[derive(Debug, Default)]
struct DiskSeen {
    /// How many mounts there have been.
    mounts: u32,
    made: bool,
    /// Classes asked for a disk.
    classes: Vec<String>,
    mark: Option<Mark>,
    /// What the claim was told.
    told: Vec<String>,
}

impl FakeDisk {
    fn new(dir: PathBuf) -> Arc<Self> {
        fs::create_dir_all(&dir).unwrap();
        let mark = open_mark::make(&dir.join("agentfs.open")).unwrap();
        Arc::new(Self {
            dir,
            state: Mutex::new(DiskSeen {
                mounts: 1,
                mark: Some(mark),
                ..DiskSeen::default()
            }),
        })
    }

    fn mounts(&self) -> u32 {
        self.state.lock().unwrap().mounts
    }
}

#[tonic::async_trait]
impl NodeDisks for FakeDisk {
    async fn make(&self, _: &str, class: &str, _: u64, _: Option<&ClaimRef>) -> Result<(), Error> {
        self.state.lock().unwrap().classes.push(class.into());
        Ok(())
    }
    async fn here(&self, _: &str) -> Result<DiskHere, Error> {
        let state = self.state.lock().unwrap();
        Ok(DiskHere {
            dir: self.dir.clone(),
            mount: MountUse {
                helper: format!("helper-{}", state.mounts),
                boot: "boot".into(),
            },
            made: state.made,
        })
    }
    async fn mark_made(&self, _: &str) -> Result<(), Error> {
        self.state.lock().unwrap().made = true;
        Ok(())
    }
    async fn fresh_mount(&self, _: &str, spent: &MountUse) -> Result<(), Error> {
        let mut state = self.state.lock().unwrap();
        assert_eq!(spent.helper, format!("helper-{}", state.mounts));
        state.mounts += 1;
        Ok(())
    }
    async fn tell(&self, _: &str, _: &str, message: &str) {
        self.state.lock().unwrap().told.push(message.into());
    }
}

/// A node whose claim [`DISK_ID`] is on a disk of its own.
fn disk_node() -> (Node, Arc<FakeDisk>, Arc<Supervisor>) {
    disk_node_with(settings())
}

fn disk_node_with(settings: VolumeSettings) -> (Node, Arc<FakeDisk>, Arc<Supervisor>) {
    let n = Node::new();
    let (disk, sup) = disk_volume_on(&n, settings);
    (n, disk, sup)
}

/// The volume [`DISK_ID`] on a disk of its own, of `n`.
fn disk_volume_on(n: &Node, settings: VolumeSettings) -> (Arc<FakeDisk>, Arc<Supervisor>) {
    let disk = FakeDisk::new(n.dir.path().join("disk"));
    let sup = disk_supervisor(n, &disk);
    records::store_claim(
        &n.layout,
        DISK_ID,
        &ClaimRecord {
            v: CLAIM_RECORD_VERSION,
            capacity_bytes: 0,
            claim: ClaimKind::Disk {
                name: VolumeName::parse("n-v").unwrap(),
                settings,
                id: DISK_ID.parse().unwrap(),
                opened: None,
            },
        },
    )
    .unwrap();
    (disk, sup)
}

fn disk_supervisor(n: &Node, disk: &Arc<FakeDisk>) -> Arc<Supervisor> {
    let mut config = NodeConfig::new("node-1", n.layout.clone());
    config.disks = disk.clone();
    config.remotes = n.remotes.clone();
    config.claims = n.claims.clone();
    Supervisor::new(
        config,
        Arc::new(n.fake.clone()),
        Arc::new(n.fake.clone()),
        n.table.clone(),
    )
}

/// The mount the claim record says was left open.
fn opened(n: &Node) -> Option<String> {
    let record = records::load_claim(&n.layout, DISK_ID).unwrap().unwrap();
    let ClaimKind::Disk { opened, .. } = record.claim else {
        panic!("{record:?}");
    };
    opened.map(|mount| mount.helper)
}

/// A closed view another container still has mounted keeps the disk: the claim
/// is told who has it, once, and the unpublish ends when they let go.
#[tokio::test(start_paused = true)]
async fn a_claim_is_told_who_keeps_its_closed_view() {
    let (n, disk, sup) = disk_node();
    let a = n.target("a");
    sup.publish(n.view(DISK_ID, DISK_ID, &a)).await.unwrap();
    let close = format!("close {}", a.display());
    n.fake.hold(&close);
    let unpublish = {
        let (sup, a) = (sup.clone(), a.clone());
        tokio::spawn(async move { sup.unpublish(DISK_ID, &a).await })
    };
    n.fake.until(&close, 1).await;
    assert!(disk.state.lock().unwrap().told.is_empty());
    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
    let told = disk.state.lock().unwrap().told.clone();
    let [told] = told.as_slice() else {
        panic!("{told:?}");
    };
    let copy = format!(
        "backup (pid 7) has it mounted at /copy of fs of {}",
        a.display()
    );
    assert!(told.contains(&copy), "{told}");
    assert!(!unpublish.is_finished());
    n.fake.release(&close);
    unpublish.await.unwrap().unwrap();
}

/// The first publish makes the volume on its disk, once; a later one finds
/// it, on the same mount when the last host ended cleanly.
///
/// Mutation: never clear the record at a clean end.
#[tokio::test(start_paused = true)]
async fn a_volume_is_made_on_its_disk_once_and_served_from_it() {
    let (n, disk, sup) = disk_node();
    let a = n.target("a");
    sup.publish(n.view(DISK_ID, DISK_ID, &a)).await.unwrap();
    assert_eq!(opened(&n).as_deref(), Some("helper-1"));
    assert!(disk.state.lock().unwrap().made);
    let state = disk.dir.join("state");
    for i in [0, 1] {
        let spec = n.spec(i);
        assert_eq!(PathBuf::from(arg_after(&spec, "--state").unwrap()), state);
        assert_eq!(
            PathBuf::from(arg_after(&spec, "--open-mark").unwrap()),
            disk.dir.join("agentfs.open")
        );
    }
    assert!(!n.layout.state(DISK_ID).exists(), "nothing on the node");
    sup.unpublish(DISK_ID, &a).await.unwrap();
    assert_eq!(opened(&n), None);

    sup.publish(n.view(DISK_ID, DISK_ID, &a)).await.unwrap();
    let inits = n
        .fake
        .events()
        .iter()
        .filter(|e| e.starts_with("init"))
        .count();
    assert_eq!((inits, disk.mounts()), (1, 1));
}

/// A remote's object gives one claim's volume a files branch at its next
/// start, and no other's: judged by the claim its PersistentVolume is bound
/// to. While the claim is not read, the claim that had it keeps it and no
/// other gets it; while the object is not read, what it last gave holds, for
/// that claim alone. One that cannot be given costs no mirror.
///
/// Mutations: give it to every claim; drop it when the claim is not read;
/// keep it then whoever had it; keep it unasked when the object is not read.
#[tokio::test(start_paused = true)]
async fn a_files_branch_goes_to_the_claim_it_names() {
    const BRANCH: &str = "[remote \"server\"]\n\tagentfsFilesBranch = main\n\t\
                          agentfsFilesFolder = config\n";
    let n = Node::new();
    mirrored_volume(&n, "v");
    let gives = |claim: &str, branch: &str| {
        n.remotes.set(
            "server",
            &[
                ("config", SERVER_CONFIG),
                ("claimNamespaces", "*"),
                ("filesBranch", branch),
                ("filesBranchClaim", claim),
            ],
        );
    };
    let named = |claim: &str| gives(claim, BRANCH);
    let unread = || Err(Error::Unavailable("no API".into()));
    let bound = |claim: &str| Ok(Some(ClaimName::parse(claim).unwrap()));
    let start = async || {
        let target = n.target("a");
        n.sup.publish(n.view("v", "v", &target)).await.unwrap();
        let remotes =
            agentfs_engine::operator_settings::OperatorSettings::read(&n.layout.state("v"))
                .unwrap()
                .remotes();
        n.sup.unpublish("v", &target).await.unwrap();
        assert!(remotes.left_out.is_empty(), "{:?}", remotes.left_out);
        let [spec] = remotes.mirrored.as_slice() else {
            panic!("{:?}", remotes.mirrored);
        };
        spec.branch.as_ref().map(|b| b.branch.as_str().to_owned())
    };
    named("apps/other");
    assert_eq!(start().await, None);
    named("apps/data");
    assert_eq!(start().await.as_deref(), Some("main"));
    n.claims.set(unread());
    assert_eq!(start().await.as_deref(), Some("main"));
    named("apps/new");
    assert_eq!(start().await, None, "it is another claim's now");
    named("apps/data");
    assert_eq!(start().await, None, "this volume had none");

    n.claims.set(bound("apps/data"));
    assert_eq!(start().await.as_deref(), Some("main"));
    n.remotes
        .fail("server", SourceError::Unreached("no API".into()));
    assert_eq!(start().await.as_deref(), Some("main"));
    n.claims.set(unread());
    assert_eq!(start().await.as_deref(), Some("main"));
    n.claims.set(bound("apps/rebound"));
    assert_eq!(start().await, None, "the volume is another claim's now");

    n.claims.set(bound("apps/data"));
    gives("apps/data", &BRANCH.replace("= config", "= /config"));
    assert_eq!(start().await, None, "and its mirror is there");
    n.claims.set(Ok(None));
    named("apps/data");
    assert_eq!(start().await, None);
}

/// Two remotes that each give the claim a files branch: the first has it,
/// and the second goes on as the history's mirror.
///
/// The first left out of a start, the volume has none then: it would else
/// follow another's branch, and find the first's folder taken later.
///
/// Mutations: include both → the engine leaves the second mirror out;
/// choose among the remotes the start keeps.
#[tokio::test(start_paused = true)]
async fn a_second_files_branch_costs_no_mirror() {
    let n = Node::new();
    for remote in ["alpha", "beta"] {
        n.remotes.set(
            remote,
            &[
                (
                    "config",
                    &format!("[remote \"{remote}\"]\n\turl = https://h.example/{remote}.git\n"),
                ),
                ("claimNamespaces", "*"),
                (
                    "filesBranch",
                    &format!(
                        "[remote \"{remote}\"]\n\tagentfsFilesBranch = main\n\t\
                         agentfsFilesFolder = config\n"
                    ),
                ),
                ("filesBranchClaim", "apps/data"),
            ],
        );
    }
    let mirrors = ["alpha", "beta"].map(|r| RemoteName::parse(r).unwrap());
    let (disk, sup) = disk_volume_on(
        &n,
        VolumeSettings {
            mirrors: mirrors.to_vec(),
            ..settings()
        },
    );
    sup.publish(n.view(DISK_ID, DISK_ID, &n.target("a")))
        .await
        .unwrap();
    let remotes =
        agentfs_engine::operator_settings::OperatorSettings::read(&disk.dir.join("state"))
            .unwrap()
            .remotes();
    assert!(remotes.left_out.is_empty(), "{:?}", remotes.left_out);
    let branches = |remotes: agentfs_engine::operator_settings::Remotes| {
        remotes
            .mirrored
            .iter()
            .map(|spec| spec.branch.is_some())
            .collect::<Vec<bool>>()
    };
    assert_eq!(branches(remotes), [true, false]);

    sup.unpublish(DISK_ID, &n.target("a")).await.unwrap();
    n.remotes.delete("alpha");
    sup.publish(n.view(DISK_ID, DISK_ID, &n.target("a")))
        .await
        .unwrap();
    let remotes =
        agentfs_engine::operator_settings::OperatorSettings::read(&disk.dir.join("state"))
            .unwrap()
            .remotes();
    assert_eq!(branches(remotes), [false], "beta mirrors, alone");
}

/// A volume on a disk of its own takes mirrors, one of them its patch remote.
/// Its host is told to keep their logins on the node, and the disk holds the
/// paths of the settings, never a login.
///
/// Mutation: prepare it as a node's volume, with no `agentfs.loginDir`.
#[tokio::test(start_paused = true)]
async fn a_disks_mirrors_leave_no_login_on_it() {
    use std::os::unix::fs::PermissionsExt as _;
    let mirror = RemoteName::parse("server").unwrap();
    let (n, disk, sup) = disk_node_with(VolumeSettings {
        mirrors: vec![mirror.clone()],
        patch_remote: Some(mirror),
        ..settings()
    });
    n.remotes.set(
        "server",
        &[
            ("config", SERVER_CONFIG),
            ("claimNamespaces", "apps"),
            ("agentfsCredentials", "username=u\npassword=one\n"),
        ],
    );
    sup.publish(n.view(DISK_ID, DISK_ID, &n.target("a")))
        .await
        .unwrap();
    let logins = n.layout.disk_logins(DISK_ID);
    let mode = fs::metadata(&logins).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    let remotes =
        agentfs_engine::operator_settings::OperatorSettings::read(&disk.dir.join("state"))
            .unwrap()
            .remotes();
    assert!(remotes.left_out.is_empty(), "{:?}", remotes.left_out);
    let [spec] = remotes.mirrored.as_slice() else {
        panic!("{:?}", remotes.mirrored);
    };
    assert_eq!(spec.files.copies, Some(logins));
    let credentials = spec.files.credentials.clone().unwrap();
    assert!(!credentials.starts_with(&disk.dir), "{credentials:?}");
    let on_disk = std::process::Command::new("grep")
        .args(["-r", "password"])
        .arg(&disk.dir)
        .output()
        .unwrap();
    assert_eq!(on_disk.status.code(), Some(1), "{on_disk:?}");
}

/// A killed host's mount is not used again: the disk is mounted afresh,
/// then the view opens again by itself.
///
/// Mutation: start a host on a spent mount.
#[tokio::test(start_paused = true)]
async fn a_killed_hosts_disk_is_mounted_afresh() {
    let (n, disk, sup) = disk_node();
    let a = n.target("a");
    sup.publish(n.view(DISK_ID, DISK_ID, &a)).await.unwrap();
    n.fake.kill(0);
    n.fake.until(&format!("open {}", a.display()), 2).await;
    assert_eq!(disk.mounts(), 2);
    assert_eq!(n.fake.hosts(), 2, "no host on the spent mount");
}

/// So it is for a host nobody saw end: the plugin was gone meanwhile.
#[tokio::test(start_paused = true)]
async fn a_host_that_ended_unseen_spent_its_mount() {
    let (n, disk, sup) = disk_node();
    let a = n.target("a");
    sup.publish(n.view(DISK_ID, DISK_ID, &a)).await.unwrap();
    sup.shutdown().await;
    n.fake.exit(0, Exit::Code(0));
    let sup = disk_supervisor(&n, &disk);
    sup.reconcile(Vec::new()).await;
    n.fake.until(&format!("open {}", a.display()), 2).await;
    assert_eq!(disk.mounts(), 2);
}

/// A host that never opened the volume, another process holding it, spends
/// nothing.
#[tokio::test(start_paused = true)]
async fn a_busy_volume_does_not_spend_its_mount() {
    let (n, disk, sup) = disk_node();
    n.fake.world.lock().unwrap().busy_starts = 1;
    let a = n.target("a");
    let view = n.view(DISK_ID, DISK_ID, &a);
    let err = sup.publish(view.clone()).await.unwrap_err();
    assert!(matches!(err, Error::Unavailable(_)), "{err:?}");
    assert_eq!(opened(&n), None);
    sup.publish(view).await.unwrap();
    assert_eq!(disk.mounts(), 1);
}

/// A disk that answers an error to whoever opens it is mounted afresh, though
/// no host ran when it broke.
///
/// Mutation: answer the error and record nothing.
#[tokio::test(start_paused = true)]
async fn a_disk_that_broke_while_idle_is_mounted_afresh() {
    let (n, disk, sup) = disk_node();
    let mark = disk.dir.join("agentfs.open");
    fs::remove_file(&mark).unwrap();
    // Opening it for writing is an error, though it is there.
    fs::create_dir(&mark).unwrap();
    let view = n.view(DISK_ID, DISK_ID, &n.target("a"));
    let err = sup.publish(view.clone()).await.unwrap_err();
    assert!(matches!(err, Error::Unavailable(_)), "{err:?}");
    assert_eq!(opened(&n).as_deref(), Some("helper-1"));
    let err = sup.publish(view.clone()).await.unwrap_err();
    assert!(err.to_string().contains("mounted afresh"), "{err:?}");
    assert_eq!(disk.mounts(), 2);
    fs::remove_dir(&mark).unwrap();
    let _mark = open_mark::make(&mark).unwrap();
    sup.publish(view).await.unwrap();
}

/// A host asked to stop because its pod left, whose last writes failed: the
/// disk may leave all the same, and the claim is told.
///
/// Mutation: drop the exit of a planned stop.
#[tokio::test(start_paused = true)]
async fn a_claim_is_told_of_a_stop_that_failed() {
    let (n, disk, sup) = disk_node();
    let a = n.target("a");
    n.fake.world.lock().unwrap().eof_exit = Some(1);
    sup.publish(n.view(DISK_ID, DISK_ID, &a)).await.unwrap();
    sup.unpublish(DISK_ID, &a).await.unwrap();
    assert_eq!(
        opened(&n).as_deref(),
        Some("helper-1"),
        "its mount is spent"
    );
    tokio::task::yield_now().await;
    let told = disk.state.lock().unwrap().told.join("; ");
    assert!(told.contains("ended badly"), "{told}");
}

/// A volume was made on the disk and the disk is blank: it is lost, and no
/// empty one takes its place.
///
/// Mutation: make a volume on any blank disk.
#[tokio::test(start_paused = true)]
async fn a_blank_disk_that_held_a_volume_is_a_lost_volume() {
    let (n, disk, sup) = disk_node();
    disk.state.lock().unwrap().made = true;
    let view = n.view(DISK_ID, DISK_ID, &n.target("a"));
    let err = sup.publish(view).await.unwrap_err();
    assert!(
        matches!(&err, Error::FailedPrecondition(m) if m.contains("the disk is blank")),
        "{err:?}"
    );
    assert_eq!(n.fake.events(), Vec::<String>::new());
}

/// A disk on its way out, its mark withdrawn, is not written.
///
/// Mutation: ignore the open mark.
#[tokio::test(start_paused = true)]
async fn a_disk_without_its_mark_is_not_opened() {
    let (n, disk, sup) = disk_node();
    let mark = disk.state.lock().unwrap().mark.take().unwrap();
    mark.withdraw().unwrap();
    let view = n.view(DISK_ID, DISK_ID, &n.target("a"));
    let err = sup.publish(view).await.unwrap_err();
    assert!(matches!(err, Error::Unavailable(_)), "{err:?}");
    assert_eq!(n.fake.events(), Vec::<String>::new());
    assert!(!disk.dir.join("state").exists());
}

/// CreateVolume of a class with `baseStorageClass` claims a disk from it
/// and writes nothing on the node; NodePublish of the PV it answers serves
/// the volume from that disk, wherever the pod lands.
#[tokio::test(start_paused = true)]
async fn a_disk_volumes_pv_names_no_node() {
    use agentfs_csi::controller::ControllerService;
    use agentfs_csi::csi::v1::controller_server::Controller as _;
    use agentfs_csi::csi::v1::node_server::Node as _;
    use agentfs_csi::csi::v1::volume_capability::access_mode::Mode;
    use agentfs_csi::csi::v1::volume_capability::{AccessMode, AccessType, MountVolume};
    use agentfs_csi::csi::v1::{
        CapacityRange, CreateVolumeRequest, NodeGetInfoRequest, VolumeCapability,
    };
    use agentfs_csi::identity::DISK_TOPOLOGY_KEY;
    use agentfs_csi::node::NodeService;
    use tonic::Request as Rpc;

    let (n, disk, sup) = disk_node();
    let controller = ControllerService::new(n.layout.clone(), "node-1".into(), sup.clone());
    let mut asked = CreateVolumeRequest {
        name: "pvc-1".into(),
        volume_capabilities: vec![VolumeCapability {
            access_mode: Some(AccessMode {
                mode: Mode::SingleNodeWriter as i32,
            }),
            access_type: Some(AccessType::Mount(MountVolume::default())),
        }],
        parameters: [("baseStorageClass".to_owned(), "fast".to_owned())].into(),
        ..CreateVolumeRequest::default()
    };
    // A disk has a size.
    let err = controller
        .create_volume(Rpc::new(asked.clone()))
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::InvalidArgument, "{err:?}");
    asked.capacity_range = Some(CapacityRange {
        required_bytes: 1 << 30,
        limit_bytes: 0,
    });
    let made = controller
        .create_volume(Rpc::new(asked))
        .await
        .unwrap()
        .into_inner()
        .volume
        .unwrap();
    assert_eq!(disk.state.lock().unwrap().classes, ["fast"]);
    assert!(!n.layout.volume_dir(&made.volume_id).exists());
    let topology = &made.accessible_topology[0].segments;
    assert_eq!(topology.len(), 1);
    assert_eq!(topology[DISK_TOPOLOGY_KEY], "true");

    let node = NodeService::new(sup);
    let info = node
        .node_get_info(Rpc::new(NodeGetInfoRequest {}))
        .await
        .unwrap()
        .into_inner();
    let here = info.accessible_topology.unwrap().segments;
    assert_eq!(here[DISK_TOPOLOGY_KEY], "true");
}

/// NodePublish as the kubelet asks it, over the fake hosts: when an edited
/// claim's rules reach a volume (docs/csi.md, "Changing what a volume
/// records").
mod edited_rules {
    use std::collections::HashMap;

    use agentfs_csi::csi::v1::node_server::Node as _;
    use agentfs_csi::csi::v1::volume_capability::{
        AccessMode, AccessType, MountVolume, access_mode::Mode,
    };
    use agentfs_csi::csi::v1::{NodePublishVolumeRequest, VolumeCapability};
    use agentfs_csi::node::NodeService;
    use agentfs_csi::params::VolumeParams;

    use super::*;

    /// The PV of a claim with no annotations, of a class with `class`.
    fn pv(class: &[(&str, &str)]) -> VolumeParams {
        let class = class
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        VolumeParams::from_create("pv", &class, None, ClaimSettings::default()).unwrap()
    }

    async fn publish(
        n: &Node,
        handle: &str,
        context: HashMap<String, String>,
        target: &Path,
    ) -> Result<(), String> {
        let request = NodePublishVolumeRequest {
            volume_id: handle.into(),
            target_path: target.to_str().unwrap().into(),
            volume_context: context,
            volume_capability: Some(VolumeCapability {
                access_mode: Some(AccessMode {
                    mode: Mode::SingleNodeWriter as i32,
                }),
                access_type: Some(AccessType::Mount(MountVolume::default())),
            }),
            ..Default::default()
        };
        NodeService::new(n.sup.clone())
            .node_publish_volume(tonic::Request::new(request))
            .await
            .map(drop)
            .map_err(|e| e.message().to_owned())
    }

    /// The claim's `exclude` edited to `value`.
    fn exclude(n: &Node, value: &str) {
        let key = agentfs_csi::claim::EXCLUDE_ANNOTATION.to_owned();
        n.claims.annotate(Ok([(key, value.to_owned())].into()));
    }

    fn recorded(n: &Node, handle: &str) -> String {
        records::load_claim(&n.layout, handle)
            .unwrap()
            .unwrap()
            .claim
            .settings()
            .unwrap()
            .claim
            .exclude
            .clone()
    }

    fn store(n: &Node, handle: &str, claim: ClaimKind) {
        let record = ClaimRecord {
            v: CLAIM_RECORD_VERSION,
            capacity_bytes: 0,
            claim,
        };
        records::store_claim(&n.layout, handle, &record).unwrap();
    }

    /// A remote-backed volume's first start answers UNAVAILABLE until its
    /// cache is laid out: an edit made meanwhile never holds that pod back.
    #[tokio::test(start_paused = true)]
    async fn an_edit_never_holds_back_a_pod_that_waits() {
        let n = Node::new();
        let pv = pv(&[("homeRemote", "server")]);
        let waits = Answer::Unavailable(Some(Blocked::HomeUnreachable));
        n.fake.world.lock().unwrap().publish.push_back(waits);
        let target = n.target("a");
        publish(&n, &pv.handle(), pv.to_context(), &target)
            .await
            .unwrap_err();
        assert!(n.sup.serves(&pv.handle()));
        let id = pv.handle();
        write_phase(
            &n,
            &id,
            serde_json::json!({"kind": "laying_out", "pod": "pod-a", "line": null, "pending": null}),
        );
        exclude(&n, "secret/\n");
        publish(&n, &pv.handle(), pv.to_context(), &target)
            .await
            .unwrap();
        assert_eq!(
            recorded(&n, &pv.handle()),
            "",
            "the rules it is laid out by"
        );
    }

    /// One whose host still leaves for an earlier pod is waited for, and the
    /// start after it takes the edit.
    #[tokio::test(start_paused = true)]
    async fn an_edit_waits_for_the_host_that_leaves() {
        let n = Node::new();
        let pv = pv(&[("homeRemote", "server")]);
        let waits = Answer::Unavailable(Some(Blocked::HomeUnreachable));
        n.fake.world.lock().unwrap().publish.push_back(waits);
        let target = n.target("a");
        publish(&n, &pv.handle(), pv.to_context(), &target)
            .await
            .unwrap_err();
        let line = "0123456789012345678901234567890123456789";
        write_phase(
            &n,
            &pv.handle(),
            serde_json::json!({
                "kind": "leaving", "hold": "pod-a", "line": line, "pending": null, "blocked": null
            }),
        );
        exclude(&n, "secret/\n");
        let refused = publish(&n, &pv.handle(), pv.to_context(), &target)
            .await
            .unwrap_err();
        assert!(refused.contains("is served on this node"), "{refused}");
    }

    /// Whichever pod starts first, a fork's or its source's, the source
    /// opens by the rules its claim has now.
    #[tokio::test(start_paused = true)]
    async fn a_forks_pod_first_takes_its_sources_edit() {
        let n = Node::new();
        let pv = pv(&[]);
        let source = pv.handle();
        n.volume(&source);
        let name = pv.name().clone();
        let settings = pv.settings();
        store(&n, &source, ClaimKind::Volume { name, settings });
        let of = source.clone();
        store(&n, "fork-pv", ClaimKind::Fork { source: of });

        n.claims.annotate(Err(Error::Unavailable("down".into())));
        let refused = publish(&n, "fork-pv", HashMap::new(), &n.target("f"))
            .await
            .unwrap_err();
        assert!(refused.contains("what its claim records"), "{refused}");

        exclude(&n, "secret/\n");
        publish(&n, "fork-pv", HashMap::new(), &n.target("f"))
            .await
            .unwrap();
        assert_eq!(recorded(&n, &source), "secret/\n");
        let installed = n.layout.rules_dir(&source).join("exclude");
        assert_eq!(fs::read_to_string(installed).unwrap(), "secret/\n");
    }

    /// A volume in use is published again whatever its claim says, or
    /// whether it can be read at all.
    #[tokio::test(start_paused = true)]
    async fn an_unread_claim_never_stops_a_volume_in_use() {
        let n = Node::new();
        let pv = pv(&[("homeRemote", "server")]);
        let target = n.target("a");
        publish(&n, &pv.handle(), pv.to_context(), &target)
            .await
            .unwrap();
        n.claims.annotate(Err(Error::Unavailable("down".into())));
        publish(&n, &pv.handle(), pv.to_context(), &target)
            .await
            .unwrap();
    }
}
