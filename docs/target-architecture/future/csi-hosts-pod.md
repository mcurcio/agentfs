# Keeping open files through a CSI plugin restart: the hosts pod

This page proposes moving every volume's `agentfs host` out of the CSI node plugin's pod into a second pod
per node, the **hosts pod**, whose one process, the **host keeper**, starts and parents the hosts. A
restart of the node plugin (a crash, an out-of-memory kill, a `kubectl delete`, a sidecar's update) then
leaves every host running, and every file a pod holds open through one keeps working. The restarted plugin
reconnects to the running hosts; nothing is replayed and no view is stacked over a dead mount. A node
switches to a new agentfs release only once none of its volumes is in use, by deleting both of its agentfs
pods. The pages that describe what is built today are [csi](../../csi.md) and
[library/filesystem](../../library/filesystem.md#the-view-host-command); this page is deleted by the slice
that lands its last part.

## What the owner said

All of these are general guidance, not absolute requirements (OWNER-GUIDANCE.md, 2026-12-09):

- Must a pod keep its open files through a restart of the node plugin, by keeping each volume's FUSE process
  alive outside the plugin? "1. Ideally, yes".
- One hosts pod per node, or one per volume? "2. One per node is fine".
- On upgrades: "Can we treat this like any of the other lock acquisition operations? [...] do an online
  transition between filesystems at the moment all files are closed?" After the review failed a live
  hand-over of one volume, asked whether the plugin should keep working with the previous release's hosts
  so each volume can switch on its own: "Q3. no". So a node switches to a new release once none of its
  volumes is in use, and the plugin and the hosts are always one release.

Everything else on this page is a design choice and says so.

## The shape

```
 kubelet ──CSI calls──▶ ┌──────────────────────────────────────────────┐
                        │ NODE PLUGIN pod  agentfs-csi-node (restarts)  │
                        │  agentfs-csi: CSI services, API token         │
                        │  SUPERVISOR: the node records, the node lock  │
                        └───────┬─────────────────────┬────────────────┘
              start a host      │                     │ open, close, stop, ...
              a host exited     ▼ run/keeper.sock      ▼ run/hosts/<generation>.sock
                        ┌──────────────────────────────────────────────┐
                        │ HOSTS pod  agentfs-csi-hosts (rarely restarts)│
                        │  tini ── agentfs-csi hosts: the HOST KEEPER   │
                        │            ├── agentfs host (volume A) ◀─FUSE─▶ pods' open files
                        │            └── agentfs host (volume B) ◀─FUSE─▶ pods' open files
                        └──────────────────────────────────────────────┘
```

A pod's reads and writes go kernel, host, journal. The plugin is never on that path, so its restart is
invisible to them. This is the pattern container runtimes use to survive a restart of their daemon:
containerd's runtime shims, CRI-O's conmon and Docker's live restore each parent a container by a small
long-lived process, and the restarted daemon reconnects to it by a known socket. Here the keeper is the
shim, the hosts are the containers and the supervisor is the daemon. The long-lived side is the smallest
process: the keeper holds no node record, no API token and no CSI concept.

| Process | Pod | Owns |
|---|---|---|
| `agentfs-csi` (CSI services, eviction watch, supervisor) | node plugin | the node records (`published/`, `logins/`, `homes/`, claim records), the start locks, the restart backoff, the node lock `run/supervisor.lock` |
| `agentfs-csi hosts` (the host keeper) | hosts pod | the hosts' processes, `run/keeper.lock`, `run/keeper.sock`, the generation counter |
| `agentfs host` | hosts pod, child of the keeper | its FUSE sessions, the volume's lease, journal and tree actor, its control socket `run/hosts/<generation>.sock` |

Three rules hold the design together (design choices):

1. **A host's life ends only with a stop the supervisor asks for, its own crash, or its hosts pod.** No
   plugin exit stops a host.
2. **One supervisor per node.** Only the holder of the node lock talks to the keeper or to a host, and the
   keeper and each host serve one connection at a time.
3. **Every request to a host or the keeper is safe to repeat.** A request lost with a dead plugin is asked
   again by the next one. The records say what should be open; the hosts say what is.

## The host protocol, v4

The view host command keeps its line protocol (`agentfs_contracts::host`): JSON objects, one per line, ids
chosen by the client, replies in any order. Version 4 changes the transport and three messages:

- **The control socket.** The host's standard input is a **listening** Unix stream socket, bound by its
  starter before the host is spawned and handed over (socket activation, as systemd's `Accept=no`). A
  connect made before the host accepts queues until it does, so the starter's reply is the readiness and
  nothing waits on a timer. Any other standard input is refused with exit 2.
- **Connections.** The host accepts one connection at a time and the next only once the current one has
  ended. Each connection opens with a `Hello` that lists the views the host serves now.
- **The end of a connection is not a stop.** At EOF, a read error or a failed write, the host keeps
  serving. Requests of that connection still waiting or closing are carried out, and their replies are
  dropped. Ids are unique within a connection; a reply goes only to the connection that asked.
- **Stop is a request.** `stop` is answered `stopping`, then the host does what EOF did in v3: with no view
  open it drains and exits 0 once Volume has released the volume; with views open it ends its git
  children and exits 3, each view's mount left stale for the next host to stack over. SIGTERM and SIGINT
  do the same. A `stop` repeated on a later connection is answered `stopping` again; any other request of a
  stopping host is refused `draining`.

Exit statuses are unchanged: 0 released, 1 refused at boot or a stopped actor, 2 a malformed line or no
control socket, 3 stopped with views open, 75 another process holds the volume.

```text
{"v":4,"volume":"vol-a","id":"01234567-89ab-4def-8123-456789abcdef","views":[{"at":"/var/lib/kubelet/pods/u1/volumes/kubernetes.io~csi/pv-1/mount","tree":"root","label":"csi-0123456789abcdef","read_only":false}]}
{"id":7,"body":{"op":"stop"}}
{"id":7,"body":"stopping"}
```

Every request was already safe to repeat but for `publish` and `unpublish`: an `open` of a view the host
serves at that target, with the same tree, label and access, answers `opened` (`stacked: false`); a `close`
of a target it does not serve answers `closed`; `fork_create` of an open key answers its fork; `fork_end`
of an ended or unknown key is Ok to the supervisor. Slice S3 makes a remote-backed host's `publish` and
`unpublish` safe to repeat.

## The host keeper

`agentfs-csi hosts` runs under `tini -s` as the hosts pod's one process, privileged, with `hostPID` (FUSE
must see the workloads' pids) and no API token. It reads the plugin's own flags: `--base-path`,
`--node-state`, `--profiles-dir`, `--agentfs-bin`, and `NODE_NAME`, `AGENTFS_CSI_POD` and
`AGENTFS_CSI_NAMESPACE` for the hosts' `--node`, `--pod` and `--namespace`. Its hosts inherit its `OTEL_*`
variables.

**Its paths**, all under `<nodeState>/run/` (mode 0700, root's; never under a mount, so no workload can
reach them):

| Path | What |
|---|---|
| `run/keeper.lock` | one keeper per node: taken at start, waited for while an older keeper lives |
| `run/keeper.sock` | the keeper's socket: bound under a temporary name and renamed into place once it listens, so the name appearing is the readiness |
| `run/hosts/<generation>.sock` | each host's control socket; the directory is cleared at keeper start, under its lock |
| `run/supervisor.lock` | the node lock (below) |

**Its records** are in memory only: the running hosts, each with its volume, generation, socket and pid.
The hosts themselves are the truth, so nothing is written to disk and nothing can disagree with them. An
exit while no supervisor is connected is not kept: the next hello does not list the host, and that is how
the next supervisor learns of it.

**Its protocol** (`agentfs_csi::keeper_protocol`), one JSON object per line, one connection at a time:

```text
{"release":"5e0c…","hosts":[{"volume":"0123…","generation":7,"control":"/var/lib/agentfs-csi/node/run/hosts/7.sock"}]}
{"id":1,"body":{"op":"start","volume":"0123…","name":"apps.data.pvc-1","home":null}}
{"reply":{"id":1,"body":{"started":{"volume":"0123…","generation":8,"control":"/var/lib/agentfs-csi/node/run/hosts/8.sock"}}}}
{"exited":{"volume":"0123…","generation":7,"exit":{"signal":9},"recent":["…"]}}
```

- The hello names the keeper's **release** (the SHA-256 of its `agentfs-csi` binary) and every running
  host. A supervisor refuses a keeper of another release.
- `start` takes a typed spec (the handle, the volume name, a remote-backed volume's home settings), never
  a command line: the keeper builds the command from it with its own paths. A start of a volume whose host
  runs answers that host. Refusals: `bad_handle`, `spawn`, `stopping`.
- `exited` carries the host's generation, its status and its last twenty lines, which the supervisor
  gives the CO when a start failed before its hello.
- There is no stop request: the supervisor stops a host with the host's own `stop`. The keeper signals
  hosts only at its own SIGTERM.

**On SIGTERM** (its pod deleted) the keeper starts nothing more, sends SIGTERM to every host and exits 0
once every host has exited. Each host also gets SIGTERM should the keeper die first
(`PR_SET_PDEATHSIG`): a host never outlives its hosts pod.

## The node lock and one supervisor

The node plugin takes `run/supervisor.lock` (an exclusive `flock` through `agentfs_os::file_lock`) before
it reads a node record or connects to the keeper, and holds it for its life; the kernel releases it when
the process dies. Two plugin pods that overlap on a node (a delete and its replacement) therefore never
both drive hosts: the second waits. The plugin's CSI socket is bound only after the lock, so the kubelet's
calls meanwhile fail and are retried.

## A plugin start

1. Take the node lock.
2. Wait for `run/keeper.sock` by an inotify event on `run/`, connect, read the hello. A keeper of another
   release: exit 1, naming the fix (below).
3. For each running host: connect to its socket and read its hello (its served views). Open each recorded
   view the host does not serve, if its target is still there; close each view the host serves that no
   record names (its NodePublish never answered, so the kubelet publishes it again if it still wants it);
   then `reconcile`. Log `reconnected to the host of volume <v> (generation <g>): <n> view(s) served`.
4. For each volume with records and no host, and each unsettled remote-backed cache: start a host and
   replay its views, as today. This is the path after a hosts pod was deleted: the views are stacked over
   the stale mounts.
5. Bind the CSI socket and serve.

**The keeper is a required dependency.** When the keeper's connection ends, every host has ended with it.
The plugin exits 1 (`the host keeper is gone`), and its next start (step 2) waits for the next keeper and
replays every view, stacked over the stale mounts. One path recovers every case, as crash-only software
does. A plugin stopped by SIGTERM stops no host: it ends its connections and exits.

## Releases and the switch at an idle node

The plugin and the hosts run one image. Both DaemonSets keep `updateStrategy: OnDelete`, so no controller
replaces either pod on its own. Applying a new release marks a node's pods **outdated**: older than their
DaemonSet's newest ControllerRevision.

The supervisor holds one judge of its node's release (`agentfs_csi::node_switch::NodeSwitch`), fed by the
API watch the plugin already holds (`agentfs_csi::rollout`):

| State | When | What happens |
|---|---|---|
| current | both pods match their DaemonSets, or no state yet | nothing |
| plugin outdated | only the plugin pod is outdated | the plugin deletes its own pod at once; the new plugin reconnects to the running hosts, cutting nothing |
| waiting | the hosts pod is outdated, and a host or a plugin child runs | starts are admitted as usual; the holders are logged |
| switching | the hosts pod is outdated, and nothing holds the node | no start is admitted (`UNAVAILABLE`, the kubelet retries); the plugin deletes the hosts pod, then its own pod, each with a uid precondition |

A node whose workloads never all stop stays on its release; draining it, or restarting its workloads, lets
it switch. A delete that fails returns the judge to admitting starts, and the next event judges again.
The keeper's loss right after the hosts pod's delete is expected while switching: the plugin does not exit
on it.

A plugin that meets a keeper of another release at its start (an operator deleted only the plugin pod
after a new release was applied) drives none of its hosts. Before the switch is built, it exits 1 naming
the fix: delete the node's hosts pod, which cuts that node's open files. Once the switch is built, a
keeper with no host is switched at once (nothing is open), and one with hosts is refused as before.

## The DaemonSets

| | `agentfs-csi-node` (node plugin) | `agentfs-csi-hosts` (hosts pod) |
|---|---|---|
| Containers | `agentfs-csi`, csi-provisioner, node-driver-registrar, livenessprobe | `agentfs-csi-hosts` only: `tini -s -- agentfs-csi hosts` |
| Update strategy | `OnDelete` | `OnDelete` |
| Priority | `system-node-critical` | `system-node-critical` |
| `hostPID` | yes (unchanged) | yes: FUSE reports callers by their pid in the host's namespace |
| Privileged | yes (unchanged) | yes: FUSE mounts and their propagation |
| Kubelet directory | `Bidirectional` (it makes and removes targets, and detaches) | `Bidirectional` (the views are mounted there) |
| Other mounts | as today | base path, node state, profiles, credentials, `/dev/fuse` |
| API token | projected into `agentfs-csi` and csi-provisioner | none: its own service account, `automountServiceAccountToken: false`, no RBAC |
| Liveness probe | livenessprobe on the CSI socket | none: restarting the keeper would cut every host |
| Grace period | 30 s: it stops no host | 60 s: its hosts drain or leave their views stale |
| Resources | as today | none set: a limit's out-of-memory kill would take every host of the node at once |

## RBAC and admission for the switch

The switch adds one Role in the driver's namespace for the node plugin's account (`agentfs-csi-node`),
bound by a RoleBinding:

```yaml
rules:
  - apiGroups: [apps]
    resources: [daemonsets, controllerrevisions]
    verbs: [get, list, watch]
  - apiGroups: [""]
    resources: [pods]
    verbs: [get, list, watch, delete]
```

RBAC cannot scope a delete to a node, so a ValidatingAdmissionPolicy (`agentfs-node-switch`, beside the
driver's other policies) admits a pod's DELETE by that account only when the pod is in the driver's
namespace, carries `app.kubernetes.io/name` `agentfs-csi-node` or `agentfs-csi-hosts`, and its
`spec.nodeName` is the node the request's pod-bound token names
(`authentication.kubernetes.io/node-name`, as `agentfs-provisioner` reads it). A compromised node plugin
can then delete only its own node's two agentfs pods.

## Failure modes

| Event | Pods' open files | Recovery |
|---|---|---|
| Plugin deleted, killed, out of memory, liveness restart | unaffected | the next plugin reconnects |
| Plugin dies inside a NodePublish or NodeUnpublish | unaffected | the host finishes the request and drops its reply; the kubelet's retry is answered by the same request repeated |
| A pod lands while the plugin is down | its NodePublish fails | the kubelet retries until the plugin is back |
| Two plugin pods overlap | unaffected | the second waits on the node lock |
| One host crashes | that volume's are cut, as today | the keeper reports the exit; the supervisor starts the host again with its views stacked |
| The hosts pod deleted, or its keeper killed | every view on the node is cut | the plugin exits, starts again, waits for the next keeper and replays every view stacked |
| Two hosts pods overlap | unaffected | the new keeper waits on its lock and starts nothing meanwhile |
| Plugin and keeper of different releases | unaffected | the plugin exits naming the fix; that node's new mounts wait |
| Node reboot | as today | as today |

## Costs and what this gives up

- One more always-on privileged pod per node.
- An upgrade still replaces each node's hosts, but only at a moment nothing on the node is in use; a busy
  node needs a drain to switch.
- A host crash still cuts its volume's open files, and the hosts pod's loss cuts the node's.
- Hosts' output moves to the hosts pod's log; the plugin's log keeps its own lines.
- The plugin now reads its own binary once at start (its release), about a tenth of a second.
- Not built: handing a live FUSE session to a new host (an upgrade with files open), and per-volume
  switching across releases (the owner's "Q3. no").

## Slices

Six slices, in this order. Each is green on its own; the reason for the order follows the table.

| Slice | What it delivers | Packages |
|---|---|---|
| S1 | Host protocol v4 and the hosts port: a host survives its connection's end; the plugin still parents its hosts | agentfs-contracts, agentfs-os, agentfs-cli, agentfs-csi |
| S2 (tracer) | The hosts pod: the keeper, the node lock, the reconnect at a plugin start, both DaemonSets, the chart, the CI job | agentfs-csi, deploy, charts, ci |
| S3 | Every volume kind: remote-backed `publish` and `unpublish` safe to repeat, forks and remote-backed views in the reconnect; Hermes' plugin restart green | agentfs-service, agentfs-cli, agentfs-csi, ci |
| S4 | The switch at an idle node, with its RBAC and admission policy | agentfs-csi, deploy, charts, ci |
| S5 | The quiet-host figures: open files per host, and how often a host has none | agentfs-fuse, agentfs-cli |
| S6 | Docs: this page's behaviour moved into the human and library pages, and this page deleted | docs |

Why this order:

- **Package depth first.** The host protocol (agentfs-contracts) and the host command (agentfs-cli) are
  what agentfs-csi imports, so S1 finishes them before the keeper is built on them. S1 also cuts the
  supervisor's port to its hosts, so S2 swaps the implementation behind a port the tests already fake.
- **The tracer is S2.** It is the thinnest path through the riskiest seam: one node-homed volume, one pod
  holding a file open, through a plugin delete, a `kill -9` and a roll. It cannot be smaller: once a
  keeper exists the plugin can no longer parent hosts (no dual path), so the DaemonSets, the chart and every
  CI script that reads hosts' lines change with it. The chart is in S2, not with the docs, because
  `helm.yml` checks that the chart renders `deploy/` and installs it for `ci/e2e-csi.sh`.
- **S3 before S4.** Both change the supervisor; S3 finishes the reconnect for every kind before the
  switch counts what holds a node.
- **S5 is disjoint** from S3 and S4 (agentfs-fuse and the host command's telemetry) and can run beside
  either.

### S1: host protocol v4 and the hosts port

**Behaviour.** `agentfs host` serves a listening control socket, one connection at a time, each opened by
a hello listing its views; a connection's end leaves it serving; `stop` stops it. The node plugin starts
its hosts through `SpawnedHosts`, each a child that gets SIGTERM when the plugin ends, and stops them with
`stop`, so every outcome on a cluster is as today. The interface commit holds `agentfs_csi::hosts` and the
two `Listener` methods; S1 writes their bodies.

**Frozen page.**

```rust
// agentfs-contracts, host.rs
pub const HOST_PROTOCOL: u32 = 4;

pub struct Hello {
    pub v: u32,
    pub volume: VolumeName,
    pub id: VolumeId,
    /// The views served now; none before a remote-backed host serves.
    /// Absent in an older host's hello, which is refused by its `v`.
    #[serde(default)]
    pub views: Vec<ServedView>,
}

#[serde(deny_unknown_fields)]
pub struct ServedView {
    pub at: PathBuf,
    pub tree: TreeId,
    pub label: ClientLabel,
    pub read_only: bool,
}

pub enum Request { /* v3's variants, */ Stop }     // {"op":"stop"}; names no resource
pub enum Reply { /* v3's variants, */ Stopping }   // "stopping"

// agentfs-os, listening_socket.rs
impl Listener {
    /// Consumed without a shutdown: the child goes on listening.
    pub fn hand_over(self) -> io::Result<OwnedFd>;
    /// `InvalidInput` unless `fd` is a listening Unix stream socket.
    pub fn from_inherited(fd: OwnedFd) -> io::Result<Listener>;
}

// agentfs-cli, launcher/host.rs
/// The standard input, when it is a listening Unix stream socket: taken off
/// fd 0 by a close-on-exec copy.
pub(super) fn control_listener() -> Option<Listener>;
/// One thread: accepts a connection, sends `Connected`, its lines, then
/// `Disconnected` at its end, and only then accepts the next.
pub(super) fn serve_connections(listener: Listener, sender: mpsc::Sender<Trigger<Line>>) -> Result<()>;
pub(super) enum Line {
    Connected { conn: u64, stream: UnixStream },
    Request { conn: u64, request: Envelope<Request> },
    /// The last line of its connection read: a stop, exit 2, as in v3.
    Malformed { conn: u64, error: String },
    Disconnected { conn: u64 },
}
impl HostDriver {
    /// Writes the hello on each `Connected`; replies only to the
    /// connection that asked; a failed write ends that connection only.
    pub(super) fn new(home: bool, volume: VolumeName, id: VolumeId) -> Self;
}

// agentfs-csi, launcher.rs
pub struct ProcessSpec {
    pub label: String,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    /// A control socket to bind (a stale socket there removed first) and
    /// hand to the child as its standard input; none: `/dev/null`.
    pub control: Option<PathBuf>,
}
pub struct Spawned {                      // `control` removed
    pub pid: u32,
    pub exited: watch::Receiver<Option<Exit>>,
    pub recent_log: RecentLog,
}
// AgentfsLauncher: every child is spawned from one thread that lives as long
// as the launcher, with PR_SET_PDEATHSIG = SIGTERM.
pub fn host_spec(layout: &Layout, volume: &str, name: &VolumeName,
                 plugin: &PluginIdentity, control: PathBuf) -> ProcessSpec;
pub fn home_host_spec(layout: &Layout, volume: &str, name: &VolumeName,
                      plugin: &PluginIdentity, home: &HomeHost, control: PathBuf) -> ProcessSpec;

// agentfs-csi, hosts.rs (in the interface commit)
pub struct Generation(pub u64);
pub struct HostSpec { pub volume: String, pub name: VolumeName, pub home: Option<HomeHost> }
pub struct KeptHost {
    pub volume: String,
    pub generation: Generation,
    pub control: PathBuf,
    pub exited: watch::Receiver<Option<Exit>>,
    pub recent_log: RecentLog,
}
pub enum HostsError { BadHandle(LayoutError), Spawn(io::Error), Refused(String), KeeperGone }
pub type HostsFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub trait Hosts: Send + Sync + 'static {
    fn start(&self, spec: HostSpec) -> HostsFuture<'_, Result<KeptHost, HostsError>>;
    fn connect(&self, host: &KeptHost) -> HostsFuture<'_, io::Result<UnixStream>>;
}
pub struct SpawnedHosts { /* launcher, layout, identity, running hosts */ }
impl SpawnedHosts {
    pub fn new(launcher: Arc<dyn Launcher>, layout: Layout, identity: PluginIdentity) -> io::Result<Self>;
    pub fn running(&self) -> Vec<KeptHost>;
}
impl Hosts for SpawnedHosts { /* start: idempotent by volume; connect: by path */ }

// agentfs-csi, layout.rs (in the interface commit)
impl Layout {
    pub fn run_dir(&self) -> PathBuf;                          // <node_state>/run, 0700
    pub fn host_socket(&self, generation: Generation) -> PathBuf; // run/hosts/<g>.sock
}

// agentfs-csi, host_client.rs
impl HostClient {
    pub async fn start(stream: UnixStream) -> Result<(Self, Hello), StartError>; // unchanged
    /// `stop`, answered `stopping`; the exit arrives on the host's watch.
    pub async fn stop(&self) -> Result<(), HostGone>;
    /// Ends this connection; the host goes on serving.
    pub fn close(&self);
}

// agentfs-csi, supervisor.rs
impl Supervisor {
    pub fn new(config: NodeConfig, launcher: Arc<dyn Launcher>, hosts: Arc<dyn Hosts>,
               mounter: Arc<dyn Mounter>) -> Arc<Self>;
    /// Each host asked `stop`, its exit awaited (in S1, today's outcome).
    pub async fn shutdown(&self);
}
```

Invariants: a host's exit is sent on `KeptHost::exited` only after it has left `SpawnedHosts`' running
hosts; every site that stopped a host by closing its channel asks `stop`; `launcher` stays the plugin's for
`agentfs init`.

**Owned files.** `crates/agentfs-contracts/src/host.rs`; `crates/agentfs-os/src/listening_socket.rs`;
`crates/agentfs-cli/src/launcher/host.rs`, `crates/agentfs-cli/src/launcher/home.rs`; agentfs-cli's
`tests/launcher_host.rs`, `tests/csi_trees.rs`, `tests/cli/cli_telemetry.rs`,
`tests/cli/launcher_mirror.rs`; `crates/agentfs-csi/src/hosts.rs`, `crates/agentfs-csi/src/launcher.rs`,
`crates/agentfs-csi/src/layout.rs`, `crates/agentfs-csi/src/host_client.rs`,
`crates/agentfs-csi/src/supervisor.rs`, `crates/agentfs-csi/src/main.rs`; agentfs-csi's
`tests/supervisor.rs` (its fake implements `Hosts`; each fake host takes connections) and `tests/grpc.rs`.

**Tests, with the mutation each must catch.**

| Test | Mutation that turns it red |
|---|---|
| `launcher_host.rs`: a dropped connection leaves the host serving; a new connection's hello lists the open view and the file reads | the reader thread sends a stop at EOF, as in v3 |
| `launcher_host.rs`: a reply for an ended connection is dropped (a close held by an open file on connection A; A ends; B reuses id 1 and gets only its own reply) | replies written to the current connection whatever asked |
| `launcher_host.rs`: `stop` is answered `stopping`, then exit 0 with no view, exit 3 with one | `stop` answered without stopping |
| `launcher_host.rs`: a standard input that is a connected socket exits 2 | `control_listener` accepts any stream socket |
| `listening_socket.rs`: a handed-over listener keeps taking connects after the parent's copy is dropped | `hand_over` stops the socket before returning |
| `hosts.rs`: a start after an exit starts a new host (real `sh` children, as `launcher.rs`' tests) | the exit sent before the host leaves the running hosts |
| `supervisor.rs`: a host is stopped by `stop` once its volume is idle (the fake host ignores EOF) | `Supervisor::stop` closes the channel instead |
| `contracts host.rs`: v4's hello, `stop` and `stopping` lines pinned; a v3 hello without views reads and is refused by version | `views` without `serde(default)` |

**Done when** the agentfs-contracts, agentfs-os, agentfs-cli and agentfs-csi tests pass and CI's `ci.yml`
and `image.yml` are green: on a cluster nothing has changed yet.

### S2 (tracer): the hosts pod and the reconnect

**Behaviour.** `agentfs-csi hosts` is the host keeper; the node plugin takes the node lock, connects to
the keeper, reconnects to its running hosts at start, stops no host on SIGTERM, and exits when the keeper
is lost. `deploy/csi` and the chart run both DaemonSets. The interface commit holds
`agentfs_csi::keeper`, `keeper_protocol`, `keeper_client`, `hosts::take_run_lock` and the lock and socket
paths; S2 writes their bodies.

**Frozen page.**

```rust
// agentfs-csi, keeper_protocol.rs (in the interface commit; wire as above)
pub struct Release(pub String);
impl Release { pub fn of_this_binary() -> io::Result<Release>; }
pub struct KeeperHello { pub release: Release, #[serde(default)] pub hosts: Vec<RunningHost> }
pub struct RunningHost { pub volume: String, pub generation: Generation, pub control: PathBuf }
pub enum KeeperRequest { Start(HostSpec) }                  // {"op":"start",...}
pub enum KeeperReply { Started(RunningHost), Refused(KeeperRefusal) }
pub struct KeeperRefusal { pub kind: KeeperRefusalKind, pub message: String }
pub enum KeeperRefusalKind { BadHandle, Spawn, Stopping }
pub struct HostExited { pub volume: String, pub generation: Generation, pub exit: Exit, pub recent: Vec<String> }
pub enum FromKeeper { Reply(Envelope<KeeperReply>), Exited(HostExited) }

// agentfs-csi, keeper.rs (in the interface commit)
pub struct KeeperConfig { pub layout: Layout, pub identity: PluginIdentity, pub launcher: Arc<dyn Launcher> }
pub enum KeeperError { Io { what: String, source: io::Error } }
pub async fn serve(config: KeeperConfig, shutdown: impl Future<Output = ()> + Send)
    -> Result<(), KeeperError>;
impl SpawnedHosts { pub async fn terminate_all(&self); }

// agentfs-csi, keeper_client.rs (in the interface commit)
pub enum KeeperClientError {
    Io { what: String, source: io::Error },
    OtherRelease { keeper: String, plugin: String },
    Malformed(String),
}
impl KeeperClient {
    pub async fn connect(layout: &Layout, release: &Release)
        -> Result<(KeeperClient, Vec<KeptHost>), KeeperClientError>;
    pub fn lost(&self) -> impl Future<Output = ()> + Send + 'static;
}
impl Hosts for KeeperClient { /* start: a request; connect: by path */ }

// agentfs-csi, hosts.rs and layout.rs (in the interface commit)
pub async fn take_run_lock(path: &Path) -> io::Result<FileLock>;
impl Layout {
    pub fn supervisor_lock(&self) -> PathBuf;   // run/supervisor.lock
    pub fn keeper_lock(&self) -> PathBuf;       // run/keeper.lock
    pub fn keeper_socket(&self) -> PathBuf;     // run/keeper.sock
}

// agentfs-csi, supervisor.rs
pub struct ReconcileReport { /* today's fields, */ pub reconnected: usize }
impl Supervisor {
    /// `running`: the keeper's hosts, adopted first (connect, hello, open
    /// the recorded views they do not serve, close the served views no
    /// record names, reconcile), then today's reconcile for the rest.
    pub async fn reconcile(self: &Arc<Self>, running: Vec<KeptHost>) -> ReconcileReport;
    /// Stops no host: ends each control connection.
    pub async fn shutdown(&self);
}

// agentfs-csi, main.rs
enum Command { ServerSetup(SetupArgs), ServerAdmin(AdminArgs), /// The host keeper.
               Hosts }
```

Log lines the CI greps, exact: `reconnected to the host of volume <handle> (generation <g>): <n> view(s)
served` (supervisor); `the host keeper is gone: every host with it; exiting to open the views again`
(main); `host keeper serving <n> host(s) on <socket>` (keeper).

**Owned files.** `crates/agentfs-csi/src/keeper.rs`, `crates/agentfs-csi/src/keeper_protocol.rs`,
`crates/agentfs-csi/src/keeper_client.rs`, `crates/agentfs-csi/src/hosts.rs`,
`crates/agentfs-csi/src/layout.rs`, `crates/agentfs-csi/src/supervisor.rs`,
`crates/agentfs-csi/src/main.rs`; agentfs-csi's `tests/supervisor.rs`, `tests/grpc.rs` and a new
`tests/keeper.rs`; `deploy/csi/node.yaml`, a new `deploy/csi/hosts.yaml`, `deploy/csi/rbac.yaml` (the
hosts pod's service account), `deploy/csi/kustomization.yaml`; `charts/agentfs-csi/templates/node.yaml`, a
new `charts/agentfs-csi/templates/hosts.yaml`, `charts/agentfs-csi/templates/rbac.yaml`,
`charts/agentfs-csi/values.yaml` and its README; `ci/lib.sh` (one `agentfs_node_log <node>` that reads both
pods' `agentfs-csi` containers), the `plugin_log` of `ci/e2e-csi.sh`, `ci/e2e-csi-home.sh`,
`ci/e2e-csi-forks.sh`, `ci/e2e-hermes-kind.sh`, `ci/e2e-csi-node-death.sh` and `ci/e2e-chart-server.sh`;
`ci/csi-sanity.sh` (a keeper beside the driver); a new `ci/e2e-csi-plugin-restart.sh`;
`.github/workflows/image.yml` (its job).

**CI.** `ci/e2e-csi.sh` step (i) becomes "the plugin's restart keeps the host": the same host pid, no new
not-built line, the reconnect line, and a write that lands. A new step after it deletes the hosts pod and
keeps today's assertions of step (i): the old host gone, a new one booted, the mount live again, a new
write recorded. The new `ci/e2e-csi-plugin-restart.sh`, its own job in `image.yml`: a writer pod holds one
file open and appends a numbered line with fsync every 100 ms, logging each line `write` confirmed; the
script then (1) deletes the plugin pod, (2) kills `agentfs-csi` with `kill -9` from the kind node,
(3) tags the CI image `agentfs:ci-b`, loads it, sets it on the plugin DaemonSet and deletes the plugin pod,
(4) patches the plugin DaemonSet's node selector to no node, starts a second pod on a second claim, waits
for its event naming the driver (`FailedAttachVolume`, as the CSIDriver says `attachRequired: true`, or
`FailedMount` if the volume attached before the node's registration went), and removes the selector. It passes when the writer never saw an error, every
confirmed line is in the volume's history, the second pod runs, the host's pid never changed, the plugin
logged one reconnect line per restart, and no `opened the view at` line.

**Tests, with the mutation each must catch.**

| Test | Mutation that turns it red |
|---|---|
| `tests/supervisor.rs`: a reconnect opens only the recorded views the host does not serve | adoption replays every record |
| `tests/supervisor.rs`: a reconnect closes a served view no record names | the diff ignores served views |
| `tests/supervisor.rs`: a plugin shutdown leaves its hosts running (no `stop` asked) | `shutdown` still asks `stop` |
| `tests/keeper.rs`: a second connection is served only after the first ends | the keeper accepts every connection at once |
| `tests/keeper.rs`: the hello lists a host started on an earlier connection | the hello lists none |
| `tests/keeper.rs`: a host's exit arrives as `exited` with its generation and last lines | the event omits `recent` or the generation |
| `tests/keeper.rs`: a keeper of another release is refused (`OtherRelease`) | the release check skipped |
| `tests/keeper.rs`: a second `take_run_lock` waits until the first is dropped | the lock taken with `try_take` and ignored |
| `tests/keeper.rs`: `lost` resolves once the keeper ends | `lost` never resolves |
| `keeper_protocol.rs`: every line above pinned, an unknown op refused, another release's hello read | `deny_unknown_fields` dropped from a request |
| `ci/e2e-csi-plugin-restart.sh` | the plugin's shutdown stops its hosts: the host's pid changes and the writer sees `ENOTCONN` |
| `ci/e2e-csi.sh` hosts pod step | the plugin does not exit on the keeper's loss: no view comes back |

**Done when** CI is green on `ci.yml`, `image.yml` (with the new job), `helm.yml`, `f8.yml` and
`alerts.yml`. `hermes.yml`'s csi-home job stays red at its plugin restart step, as before this milestone;
S3 turns it green.

### S3: every volume kind

**Behaviour.** A remote-backed host's `publish` repeated for the pod it already took for answers what it
answered first and grants nothing new; an `unpublish` repeated after `ok` answers `ok`. The reconnect
covers remote-backed views (held until the cache serves, never `publish`) and fork views. Hermes' plugin
restart (csi-home step 2) checks the reconnect instead of a reopen.

**Frozen page.**

```rust
// agentfs-service, home_host.rs: signatures unchanged; the invariant is new.
impl HomeHost {
    /// Repeated with the uid it already took for: the answer it gave
    /// first, nothing granted again, no lay-out begun again.
    pub fn publish(&mut self, pod: PodContext) -> Result<HomeTurn, ServiceError>;
    /// Repeated after `ok`: `ok` again.
    pub fn unpublish(&mut self) -> Result<HomeTurn, ServiceError>;
}
// agentfs-csi, supervisor.rs: no new signature. Adoption of a remote-backed
// host runs as `replay_remote` does, over the views the host does not serve.
```

The phase table that answers a repeated `Published` lives in the Volume domain; S3 adds the rows there if
they are missing, with the domain's own tests.

**Owned files.** `crates/agentfs-service/src/home_host.rs` and its tests; the Volume domain's phase table
and its tests if a row is missing; `crates/agentfs-cli/src/launcher/home.rs`;
`crates/agentfs-csi/src/supervisor.rs`, agentfs-csi's `tests/supervisor.rs`; `ci/e2e-hermes-kind.sh`
(csi-home step 2: the reconnect line, no reopen, no `Errno 107` in Hermes' log, and its existing checks of
no publish, no unpublish, the line's take unchanged, no `VolumeStaged` or `VolumeReleased`).

**Tests.** `home_host.rs`: `publish` twice for one uid, one grant and one lay-out (mutation: the grant
minted on every publish). `tests/supervisor.rs`: every host request repeated after a dropped connection
(open, close, fork create, fork end, publish, unpublish) answers as the first did (mutation: `close` of an
unknown target refused). `tests/supervisor.rs`: a remote-backed host's adoption asks no `publish`
(mutation: adoption replays through `open_remote`).

**Done when** `hermes.yml` is green, with every job of S2's list.

### S4: the switch at an idle node

**Behaviour.** As [Releases and the switch](#releases-and-the-switch-at-an-idle-node). The interface
commit holds `agentfs_csi::node_switch` and `agentfs_csi::rollout`; S4 writes their bodies, the RBAC and
the admission policy.

**Frozen page.**

```rust
// agentfs-csi, node_switch.rs (in the interface commit)
pub struct PodUid(pub String);
pub struct NodePod { pub name: String, pub uid: PodUid, pub outdated: bool }
pub struct RolloutState { pub plugin: NodePod, pub hosts: Option<NodePod> }
pub enum Holder { Host(String), Child(String) }
pub enum SwitchState { Current, PluginOutdated, Waiting { holders: BTreeSet<Holder> }, Switching }
pub enum SwitchEvent { Rollout(RolloutState), Held(Holder), Released(Holder), DeleteFailed }
pub enum SwitchStep { DeletePlugin(NodePod), DeleteBoth { hosts: NodePod, plugin: NodePod } }
pub struct Switching { pub node: String }       // the error a refused start is
impl NodeSwitch {
    pub fn new(holders: BTreeSet<Holder>) -> NodeSwitch;
    pub fn on(&mut self, event: SwitchEvent) -> Option<SwitchStep>;
    pub fn state(&self) -> &SwitchState;
    pub fn admit(&mut self, holder: Holder, node: &str) -> Result<(), Switching>;
}

// agentfs-csi, rollout.rs (in the interface commit)
pub const PLUGIN_DAEMONSET: &str = "agentfs-csi-node";
pub const HOSTS_DAEMONSET: &str = "agentfs-csi-hosts";
pub enum RolloutError { Unavailable(String), Forbidden(String) }
impl NodeRollout {
    pub fn new(kube: Kube, namespace: impl Into<String>, node: impl Into<String>,
               plugin_pod: impl Into<String>) -> NodeRollout;
    pub async fn watch(&self, states: mpsc::Sender<RolloutState>) -> Result<(), RolloutError>;
    pub async fn delete(&self, pod: &NodePod) -> Result<(), RolloutError>;
}
pub fn outdated(pod: &Value, revisions: &[Value]) -> bool;

// agentfs-csi, kube.rs
impl Kube {
    /// DELETE with `preconditions.uid`; 404 and 409 are `Gone`.
    pub async fn delete(&self, path: &str, uid: &str) -> Result<Deleted, KubeError>;
}
pub enum Deleted { Deleted, Gone }
```

The supervisor asks `NodeSwitch::admit` under `using` before every start: NodePublish's host,
DeleteVolume's drain, a remote-backed publish, a fork's first view, CreateVolume's `agentfs init`.
A start refused answers `UNAVAILABLE` with `Switching`'s words. In `Switching`, the keeper's loss does
not end the plugin. At start, a keeper of another release with no host is switched at once.

**Owned files.** `crates/agentfs-csi/src/node_switch.rs`, `crates/agentfs-csi/src/rollout.rs`,
`crates/agentfs-csi/src/kube.rs`, `crates/agentfs-csi/src/supervisor.rs`,
`crates/agentfs-csi/src/main.rs`, agentfs-csi's `tests/supervisor.rs`; `deploy/csi/rbac.yaml`, a new
`deploy/csi/node-switch-admission.yaml`, `deploy/csi/kustomization.yaml`; the chart's `rbac.yaml` and a
new `node-switch-admission.yaml` template; a new `ci/e2e-csi-upgrade.sh` and its job in `image.yml`.

**Tests.** `node_switch.rs`: every event order over the four states (mutation: `Switching` entered while a
host starts); a failed delete admits starts again (mutation: `DeleteFailed` ignored); a plugin outdated
alone steps `DeletePlugin` and never `DeleteBoth` (mutation: swapped). `rollout.rs`: `outdated` on a pod
and three revisions (mutation: the first revision taken, not the highest). `ci/e2e-csi-upgrade.sh`: the
CI image loaded as `:a` and `:b`; a Recreate writer holds a file open and appends; both DaemonSets set to
`:b`; both pods stay on `:a` and the writer sees no error; a sidecar-only change of the plugin's template
rolls only the plugin pod, the writer unharmed; after the writer's rollout restart both pods run `:b`, the
new writer's host was started by the `:b` keeper, every confirmed line is in history, and no `ENOTCONN`
anywhere. The admission policy: a delete of another node's hosts pod with the plugin's token is refused.

**Done when** `image.yml`, `helm.yml` and `hermes.yml` are green.

### S5: the quiet-host figures

**Behaviour.** Each host exports how many files are open across all its views, and how many times that
fell to zero: the measure of how often a node could switch.

**Frozen page.**

```rust
// agentfs-fuse, tree_view.rs
/// Files open across every view of one host: counted at each OPEN that
/// returns a handle and each RELEASE of one.
#[derive(Debug, Default)]
pub struct OpenFiles { /* open: AtomicI64, quiet: AtomicU64 */ }
impl OpenFiles {
    pub fn open(&self);
    pub fn release(&self);            // counts a quiet moment when it reaches 0
    pub fn now(&self) -> i64;
    pub fn quiet(&self) -> u64;
}
// The view host takes an `Arc<OpenFiles>` shared by every view it opens.
// agentfs-cli, the host command: two instruments on the binary's meter
//   agentfs.host.open_files   gauge, files open now
//   agentfs.host.quiet        counter, times the open files fell to 0
```

**Owned files.** `crates/agentfs-fuse/src/tree_view.rs`; `crates/agentfs-cli/src/launcher/mod.rs` (where
the host registers its gauges); `docs/telemetry.md` (the two instruments).

**Tests.** Two views of one host, a file opened in each: the gauge reads 2, then 0 after both releases,
and quiet counted once (mutation: the counter per view).

### S6: docs

`docs/csi.md` (architecture, the volume host, on disk, recovery, operations, the upgrade, security,
limitations, how it is tested), `docs/deployment.md`, `docs/runbooks/csi-recovery.md` (upgrading the node
plugin: apply the release, then drain or restart each node's workloads; never delete the plugin pod alone
during an upgrade), `docs/library/filesystem.md` (the view host command, protocol v4),
`docs/configuration.md` (`agentfs-csi hosts` and the flags it reads), `docs/telemetry.md` if S5 left it,
`docs/helm.md`, and this page deleted from `docs/target-architecture/README.md`, `docs/SUMMARY.md` and
`docs/README.md`. Gates: `cargo nextest run -p agentfs-repo`, and the configuration reference tests.

## New terms

| Term | Meaning | Why needed | Existing term it could be |
|---|---|---|---|
| hosts pod (`agentfs-csi-hosts`) | the per-node pod that parents every volume's host | gives hosts a life apart from the plugin's | split out of "node plugin" |
| host keeper | the hosts pod's one process: starts hosts on the supervisor's request, reports their exits | the small long-lived parent (containerd's shim) | the "parent" of the host command, which until now was also its client |
| node lock | `run/supervisor.lock`, held by the one supervisor of a node | one controller per node | none |
| generation | a number its starter gives each start of a host | a late exit is never taken for a newer host | the supervisor's own generation, which it replaces in the keeper |
| release | the SHA-256 of the running `agentfs-csi` binary | "one release" checked without a build step | the image tag, which a re-tag changes without changing the code |
| outdated (pod) | a pod older than its DaemonSet's newest revision | the switch's trigger | Kubernetes' own sense |
| switch | replacing a node's two agentfs pods with the new release | names the step | "roll" in the runbook |
| idle node | no host and no plugin child running on the node | the switch's moment | csi.md's "idle", from one volume to the node |
