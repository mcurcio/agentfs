# The Kubernetes adapter: `agentfs-csi`, `agentfs-kube` and `agentfs-bridge-kube`

`agentfs-csi` is a CSI driver. It lets a cluster hand an agentfs volume to a
pod the way it hands out any other volume: a StorageClass, a claim, a mount.
It is the third integration layer. It adds no recording of its own: every
volume is a tree volume ([trees](../trees.md)), and the driver runs the
`agentfs` binary of the [filesystem layer](filesystem.md) for it, `agentfs
init` to make a volume and one `agentfs host` per volume in use, driven over
the host's control protocol ([the view host
command](filesystem.md#the-view-host-command)). The hosts are children of a
second process per node, the host keeper, so they outlive the node plugin's
restarts.

Use this page when you build on the driver as a library, test against fakes of
its process and mount operations, or need to know exactly what each CSI call
does. Operators install and configure the driver with [CSI](../csi.md) and the
[Helm chart](../helm.md). A pod that wants the filesystem without the driver
can run the privileged sidecar of [deployment](../deployment.md) instead; that
needs no code from this layer.

## What the driver offers

The crate `agentfs-csi` is a library and a binary of the same name. The binary
is the node plugin. One runs on every node, in a DaemonSet, beside
csi-provisioner in `--node-deployment` mode, node-driver-registrar and
livenessprobe. As `agentfs-csi hosts` the same binary is the host keeper, the
one process of a second DaemonSet's pod on every node, the hosts pod
([the host keeper](#the-host-keeper)). With `--controller-only` the same binary runs in the controller
Deployment beside external-attacher and serves only Identity and the attach
step ([`attach`](#the-attach-step)). The node plugin serves all three CSI
services (Identity, Controller and
Node) on one Unix socket, with the CSI v1.13 protocol.

Each claim is a tree volume on the disk of the node that made it, for good,
served to one pod; a fork claim is a fork inside its source's volume; a
remote-backed claim (`homeRemote`) is a volume on a git remote, its home, with
a cache on the node its pod lands on ([CSI](../csi.md#15-remote-backed-volumes)).
Every multi-node access mode is refused.

- There is no stage step. The
  driver advertises `VOLUME_ACCESSIBILITY_CONSTRAINTS`. NodeGetInfo and
  CreateVolume answer the node's topology,
  `topology.agentfs.mcurcio.github.io/node = <node>`, so the PV's node affinity
  keeps every pod of the claim on that node. Use `WaitForFirstConsumer` so the
  scheduler picks the node first. NodeGetInfo also answers
  `topology.agentfs.mcurcio.github.io/plugin = "true"`, and a remote-backed
  volume's CreateVolume answers only that, so its PV names no node but
  selects any node where the plugin registered.
- `CSIDriver.attachRequired` is `true`, and the Controller service advertises
  `PUBLISH_UNPUBLISH_VOLUME`: Kubernetes attaches each volume to one node at a
  time ([the attach step](#the-attach-step)). NodeStage and NodeUnstage answer
  `UNIMPLEMENTED`; the node does not advertise `STAGE_UNSTAGE_VOLUME`.
- The driver name is `agentfs.mcurcio.github.io` (`agentfs_csi::DRIVER_NAME`).
- It supports persistent volumes only (`volumeLifecycleModes: [Persistent]`).
  Inline ephemeral volumes are refused (`node::EPHEMERAL_REFUSED`), since their
  parameters would be the pod author's.
- It supports mount volumes with a single-node access mode
  (`SINGLE_NODE_WRITER`, `SINGLE_NODE_SINGLE_WRITER`,
  `SINGLE_NODE_MULTI_WRITER`, `SINGLE_NODE_READER_ONLY`), with no mount flags.
  A block volume, a mount flag or a multi-node mode (`volume::MULTI_NODE`) is
  `INVALID_ARGUMENT`.
- It advertises `CLONE_VOLUME` and clones only into a fork class. Any other
  content source, and every snapshot, is `INVALID_ARGUMENT`.

| Module | Offers |
|---|---|
| `csi` | The vendored CSI v1.13 protocol, generated at build time |
| `identity` | `IdentityService` and the topology key |
| `controller` | `ControllerService`: CreateVolume and DeleteVolume on this node; the recording-format refusal; `ClaimReader` and `LiveClaims`, the claim's one read (`with_claims`) |
| `attach` | `publish` and `unpublish`, the attach step that both Controller services answer with; `AttachService`, the controller Deployment's Controller service; `Held`, the volumes a node plugin sees |
| `node` | `NodeService`: validates a call, resolves the claim (adopting a static PV over a kept volume) and hands it to the supervisor |
| `supervisor` | `Supervisor`: `agentfs init` per volume made, one `agentfs host` per volume in use through the `Hosts` port, views opened at the kubelet's targets, one pod per claim, restarts with backoff, the reconnect to running hosts and the reconcile at start, release, the node's switch admitting each start |
| `host_client` | `HostClient`: the plugin's end of one connection to a host's control socket, an actor owning the stream |
| `hosts` | `Hosts`, the supervisor's port to the node's hosts (start one or find it running; connect to its control socket), `KeptHost` and `Generation`; `SpawnedHosts`, its implementation over a `Launcher`, which the keeper runs; `take_run_lock`, the node's two locks |
| `keeper` | `serve`: the host keeper, `agentfs-csi hosts` |
| `keeper_protocol` | The keeper's wire: `KeeperHello` (its `Release` and running hosts), `KeeperRequest::Start`, `KeeperReply`, `HostExited` |
| `keeper_client` | `KeeperClient`: the plugin's end of the keeper's socket, the plugin's `Hosts`; `lost`, which resolves when the keeper's connection ends |
| `node_switch` | `NodeSwitch`: the pure judge of the node's switch to a new release, its states, events and steps |
| `rollout` | `NodeRollout`: the watch of the node's two agentfs pods, their DaemonSets and revisions (`outdated`, and the hosts DaemonSet's template `pending`), and each pod's delete with a uid precondition |
| `launcher` | `Launcher` and `AgentfsLauncher`: spawns `agentfs init` and `agentfs host` (`init_spec`, `host_spec`, `home_host_spec`) from one long-lived thread with a parent-death signal, a host's standard input its control socket, a listener bound for it |
| `mounter` | `Mounter` and `KernelMounter`: what is mounted at a target, and lazy detaches of views no host serves |
| `params` | StorageClass and PV parameters (`VolumeParams`), the refusals' texts, the pod context of a publish |
| `layout` | `Layout`: where the driver keeps things; `target_key`, the view's label |
| `records` | `ClaimRecord` (`csi.json`) and `PublishedRecord` (`<nodeState>/published/<pv>.json`), written whole |
| `volume` | Capability checks |
| `claim` | `ClaimSettings`: a claim's three annotations checked and turned into its rule files; `check_size`, the context's 4096-byte limit |
| `remotes` | `RemoteObject` and `RemoteRefusal`: a remote object parsed and checked, `claimNamespaces` judged; `lay_out`, the node's copy written files first, `config` last; `RemoteSource`, the objects read by name (`LiveRemotes` through the API, `NoRemotes` outside a cluster, `FixedRemotes` in tests) |
| `server` | The CSI endpoint on a Unix socket, with graceful shutdown: `serve` (the node plugin) and `serve_attach` (the controller Deployment, no Node service) |
| `error` | `Error`, mapped onto gRPC status codes |
| `evict` | `EvictWatch`: lists this driver's PersistentVolumes, watches them from the list's resource version, and runs `agentfs evict` for each settled cache whose volume no PV names (`gone`) |
| `kube` | `Kube`: the pod's own Kubernetes API client (list, watch, a Secret's create and its dry run, the install login's and the remote objects' reads, a delete with a uid precondition) |
| `server_home` | The chart's git server on the driver's side: every name on the server, the volumes' random logins (`Login`, `VolumeLogins`, `LoginHash`), the admin's `ensure` and `revoke` requests and their answers, and the settings a host includes (`home_settings`) |
| `server_admin` | `agentfs-csi server-admin`: `Admin`, which makes repositories and holds their logins' hashes (`ensure`, `revoke`), rotates a login by generation (`rotate_begin`, `rotate_finish`), resolves a save (`resolve`), and serves the admin socket |
| `server_setup` | `agentfs-csi server-setup`: the server pod's init step (the install login, the default certificate, stale ref locks cleared, the CA ConfigMap and install Secret published) |

## How a CSI call maps onto agentfs

| CSI call | What happens |
|---|---|
| CreateVolume (`homeRemote`) | `Supervisor::create_on_home` runs `agentfs init --home <remote> --volume-id <id>` in a scratch state area under `<nodeState>/creating/`, reads its `home created <id>` or `home adopted <id>` line, and removes the scratch area (a `ScratchArea`, removed when dropped, so on every exit; `Supervisor::reconcile` sweeps `creating/` and `checking/` at the plugin's start). The answer's CSI volume id is the volume's id, `identity::claim_id(<pv>)`, as for every volume; its context is the identity naming the home, and its topology the plugin's (`controller::plugin_topology`). A definition that sets `agentfsRootBranch` is refused first. ReadWriteOncePod only. On the chart's git server, or with `serverMirror`, `controller::create_on_server` runs first, under the volume's start lock: a dry-run create of the Secret `agentfs-home-<pv>` (one that exists is a finished create), new `VolumeLogins`, `revoke` then `ensure` of each repository with the logins' hashes (`ServerOps`), the `init` with the writer login, then the Secret, the create's last write |
| CreateVolume | Inspects `<base>/<id>/state` first (a recording-format state area is `ALREADY_EXISTS`, naming the moving runbook). Then `ControllerService` reads the claim (`ClaimReader`: the PV name must end in its uid) and checks its annotations (`ClaimSettings`) and the class's remote objects, read afresh (`RemoteObject`: each refusal, and the claim's namespace against `claimNamespaces`); `Supervisor::ensure` writes `volume.config` and the rule files under `rules/`, runs `agentfs --state <base>/<id>/state init --volume <name> --volume-id <id> --include <base>/<id>/volume.config` (Volume's ensure; the remotes' copies are included from the host's first start) and installs the rule files, and `csi.json` is written with the settings. The request's topology must include this node (`RESOURCE_EXHAUSTED` otherwise). A fork class makes a fork claim ([CSI](../csi.md#14-forks)) |
| ControllerPublish | `attach::publish`: no work and no publish context, only a verdict. A remote-backed volume (a context whose identity names a home, read by the identity's one parser, or this node's claim record of one) is attached to any node. A node plugin (`Held`) attaches a node-homed volume or a fork claim it holds (a directory under its base path) to its own node only, and answers `NOT_FOUND` for another node, or for its own node when it does not hold the volume. The controller Deployment holds nothing: it attaches a volume whose context names an agentfs volume to the node asked, which the PV's node affinity chose. A volume no context names is `NOT_FOUND` |
| ControllerUnpublish | `attach::unpublish`: always OK once a volume id is given |
| NodePublish | Resolves the claim to a volume and a tree (`TreeRef::Root`, or `TreeRef::Fork(key)` for a fork claim). `Supervisor::publish` refuses a claim published at another target, starts the volume's host if none runs, sends `open` with the target, the label `csi-<target_key>`, the read-only flag and the pod's context, and writes the published record. A claim on the chart's git server (home or mirror) first has its writer login stored from the Secret the kubelet hands it (`Supervisor::store_login`; another volume's is `FAILED_PRECONDITION`). A remote-backed claim's host (`--home --volume-id <id> --cache <nodeState>`) is sent `publish` with the pod first: `ok` opens the view as above, `unavailable` answers `UNAVAILABLE` naming the wait, and the kubelet asks again |
| NodeUnpublish | `Supervisor::unpublish` sends `close`, removes the record and the target directory, and stops the host after its last view. A remote-backed claim's host is sent `unpublish`: `ok` is OK (the record and target removed, then the claim's `csi.json`, login and settings once its cache has settled), `aborted` is `ABORTED` and `unavailable` `UNAVAILABLE`, each naming the wait; the host closes the view itself and exits once its cache has settled, kept on the node. With no host running, the cache's phase record (`<nodeState>/caches/<id>/phase.json`) answers: settled or absent is OK, anything else starts a host and answers `ABORTED`. A home host that exits with its record not settled is started again on the backoff, and at plugin start every cache whose record is not settled gets a host; neither the replay nor the shutdown ever sends `publish` or `unpublish` |
| DeleteVolume | The handle is the volume's id alone, and DeleteVolume carries no context. A remote-backed volume (its `csi.json` of kind `remote`), on any node: nothing removed, `kept volume <id> on <remote>` logged, OK; `FAILED_PRECONDITION` only while it is published on the node. A handle no claim record on the node names (a remote-backed volume that left every node, or an unknown volume): nothing removed, `volume <id>: no claim record on this node; nothing removed (...)` logged, OK, unless a view of it is still published here. With the install login (a class on the chart's git server), `controller::revoke_on_server` then revokes the logins of `<install>/<id>.git` and logs `kept volume <id> on agentfs-server: repository <path> kept, its logins revoked` (or `no repository <path>`). A root claim: `FAILED_PRECONDITION` while the volume is published on the node; else `Supervisor::release` starts a host with no view and stops it (exit 0 is Volume's release), and `csi.json` is renamed `csi.retained.json`. A fork claim: `fork_end` by key on its source's host |

The driver spawns the `agentfs` binary for each volume rather than
linking FUSE into the gRPC server. A crashed host cannot take the server down,
and the boot, telemetry and drain are the binary's own. The node plugin's
process tree is `tini`, then `agentfs-csi`, then its `agentfs init` children;
the hosts pod's is `tini`, then `agentfs-csi hosts`, then each volume's `agentfs
host`. Children's output goes to their parent's stderr line by line, prefixed
`[host <pv>]` or `[init <pv>]`; the last lines are kept for error messages,
and the keeper sends a host's last twenty with its exit. Inherited
`AGENTFS_*` variables are removed from a child's environment; `OTEL_*` ones
pass through.

`podInfoOnMount` gives NodePublish the pod's name, namespace and uid
(`params::pod_context`), with the node's name; the host's view writes as a
client with that context, so each save carries its pod's trailers.

## The attach step

`CSIDriver.attachRequired: true` makes Kubernetes' attach-detach controller
create a VolumeAttachment for each volume and node before the kubelet calls
NodePublish, and external-attacher in the controller Deployment answers it
with ControllerPublish. For a ReadWriteOnce or ReadWriteOncePod volume, the
attach-detach controller attaches no second node while the first still holds
it (a `FailedAttachVolume` event on the new pod), and detaches the first only once
that node's kubelet stops reporting the volume in use, which is after
NodeUnpublish answered OK. A remote-backed volume's NodeUnpublish answers OK
only once the home holds every recorded change, so the new node's NodePublish
lays out from a home that holds it all. The attach-detach controller
detaches by force only at once from a node tainted
`node.kubernetes.io/out-of-service`, or from a node that is not Ready once
six minutes have passed since the detach was asked for (the old pod left);
a Ready node is never detached by force, so a planned move waits for the
home however long it takes, unless its node turns unready after those six
minutes. kube-controller-manager's `--disable-force-detach-on-timeout`
turns the second case off ([csi](../csi.md#15-remote-backed-volumes)).

`attach::publish(held, request)` is a pure verdict over the request and, for
a node plugin, its base path; neither call does any work. Because it is
answered by whichever pod holds the attacher's lease, ControllerPublish never
needs the volume's node.

## Error mapping

`error::Error` has one variant per gRPC code, and `From<Error> for
tonic::Status` maps them: `InvalidArgument`, `NotFound`, `AlreadyExists`,
`FailedPrecondition`, `Aborted`, `Unavailable`, `ResourceExhausted` and
`Internal`. A message says what to do about it. `Unavailable` means "not ready
yet": the container orchestrator retries. A host's refusal maps by its kind:
`fork_taken`, `key_unknown`, `key_ended` and `stale` to `FAILED_PRECONDITION`,
`occupied` to `ALREADY_EXISTS`, `mount_failed` and `not_home` to `INTERNAL`, `draining`,
`stopped` and `not_serving` to `UNAVAILABLE`, `nested_not_built` and `approval_not_built` to
`INVALID_ARGUMENT`, each with the host's message. A start refused while the
node switches to a new release is `UNAVAILABLE`, naming the switch. No call does network work,
except through its children: a remote-backed CreateVolume's `agentfs init
--home` pushes to the home, and a remote-backed volume's host reads and
writes its home's `line` on the plugin's `publish` and `unpublish`.

## Parameters

A StorageClass is parsed by `params::VolumeParams::from_create(pv_name,
&parameters, install)`; a static PV's volume attributes, and the context
CreateVolume returns (`to_context`: `identity`, `mirrors`, `patchRemote`, `exclude`, `attributes` and `sqlite`, nothing else),
by `from_context`, which reads the identity through
`agentfs_contracts::identity::parse`, the one parser, and refuses an
identity whose id is not the handle:

| Key | Meaning |
|---|---|
| `profile` | Refused (`ParamError::ProfileDeleted`), naming it |
| `volumeName` | A template over the claim's namespace and name and the PV name. The default is `{pvcNamespace}.{pvcName}.{pvName}`. It must contain `{pvName}`, so a re-made claim is a new volume |
| `onDelete` | `retain` only; `delete` is `ON_DELETE_NOT_BUILT` |
| `fork` | `"true"`: a fork class (`is_fork_class`) |
| `homeRemote` | A remote (its remote object): a remote-backed class; `agentfs-server`, the chart's git server (`VolumeHome::Server`) |
| `mirrors` | Remote definitions the volume also pushes to, comma-separated |
| `patchRemote` | `none`, the home or a mirror; default the home, else `none` |
| `serverMirror` | `"true"`: a plain repository on the chart's git server beside any other home (`ClaimIdentity::server_mirror`) |
| `identity` | The claim's identity record, JSON in one fixed form (`ClaimIdentity::to_context`) |
| `exclude`, `attributes`, `sqlite` | The context's only: the claim's annotations, frozen (`ClaimSettings`); a static PV carries all six keys |

`startFrom` (`START_FROM_NOT_BUILT`) and `workloadMounts`
(`WORKLOAD_MOUNTS_NOT_BUILT`) are refused as not built; `link` and `remotes`
are a fork class's. An unknown key is refused, `branch` included. Keys under
`csi.storage.k8s.io/` feed the template and are otherwise ignored. A fork
class takes `fork` and `landing` only ([CSI](../csi.md#14-forks)).

## The supervisor

`Supervisor::new(NodeConfig, Arc<dyn Launcher>, Arc<dyn Hosts>, Arc<dyn
Mounter>)` drives every host on the node. It starts hosts and opens control
connections only through the `Hosts` port: in the node plugin that is
`KeeperClient`, so the hosts are the keeper's children and survive the
plugin; tests pass a fake. The `Launcher` runs only `agentfs init`. Three
locks order its calls, each named for what it orders:

- **A claim's lock** is held by its publish or unpublish, from the one-pod
  check to the record's write. A second NodePublish or NodeUnpublish of a
  claim whose call still runs is answered `ABORTED` at once (the CSI
  specification's "operation pending for volume"), and the kubelet retries;
  calls of other claims go on. Each call runs as a task of its own to the end,
  so a kubelet that gives up drops only its wait.
- **A volume's start lock** orders its host's start and stop, the replay,
  every write of the volume's records and every detach of its targets. It is
  held across a host's reply only while a host starts (replay and reconcile,
  on a host no other call sees yet), while it stops, and for a fork's create
  or end. An open or close of a running host's view is never under it, so one
  close that waits on a held file stalls only its own claim.
- **`using`**, a short lock never held across a wait on a host, holds each
  volume's claims whose open is in flight. A volume is idle when none is and
  it has no published record; deciding that and taking the host out of
  service are one step under it, so a publish never gets a host being
  stopped.

- **Ensure** runs `agentfs init` and installs the claim's rule files
  (`agentfs_engine::operator_settings::install_rules`) into
  `state/history.git/info/`. It refuses while the volume is served, since its
  settings change only while it is not.
- **Starting a host** is first admitted by the node's switch (`UNAVAILABLE`
  while the node switches), reads each remote object the volume names and
  writes the node's copy of it (`refresh_remotes`: a deleted object removes
  the copy, a refused read or object and an unreachable API keep it, each
  remote not read kept as `Refreshed` with its kind; `start_copies`, the one
  rule of what the start does with them: a refusal stops the start only
  for a remote-backed volume's home with no copy, `FAILED_PRECONDITION`,
  or `UNAVAILABLE` when the API is not reached; otherwise the host starts
  on the copy or, for a mirror with none, without it, the mirror named as
  dropped with its kind; the start includes the home's copy and each
  mirror's the node holds, and logs each refusal), then watches each while a host uses it
  (`watch_remote`, the copy rewritten at each change, removed at a delete),
  installs the rule files again, asks `Hosts::start`
  for the volume's host (`HostSpec`: the handle, the volume's name, a
  remote-backed volume's home, and the mirrors dropped, which the host is
  started with as `--dropped-remote` and exports as
  `agentfs.remote.dropped`), connects to its control socket, reads its
  `Hello` (checking the volume's name and the protocol version: another
  version is `FAILED_PRECONDITION` and never tried again), then opens every
  recorded view of the volume whose target is
  still there, stacked over a stale mount a crashed host left, and sends
  `reconcile`. Only then do other calls see the host. A recorded view whose
  target is gone is dropped, unless its claim is remote-backed: then it is
  marked `leaving` and leaves as a planned stop does.
- **Publish** allows one pod per claim: a claim published at another target is
  `FAILED_PRECONDITION` (`several pods on one volume are not built`), at the
  same target with another read-only flag `ALREADY_EXISTS`, at the same target
  with the same flag a success.
- **Stopping a host** calls `HostClient::stop`, answered `stopping`; the
  exit arrives on the host's `KeptHost::exited`. With no view open (every
  stop the supervisor asks for) the host drains and exits 0 once Volume
  releases the volume ([the view host
  command](filesystem.md#the-view-host-command)). `HostClient::close` only
  ends the connection: the host serves on.
- **A host that exits unasked** is started again after `next_backoff` (1 s,
  doubling to `Backoff::max`, back to 1 s after a minute of uptime) while
  records of the volume remain, with every view replayed: no event says a
  crashed host would start now, and the backoff throttles a crash loop. A
  start that exits 75 (another process holds the volume's lease, such as a
  killed host's git children until they die) is tried again
  once `TreeStateArea::wait_for_lease` returns, on a thread of its own and
  outside the volume's start lock, so an unpublish never waits on another
  process ([library/engine](engine.md)). A start that fails otherwise is tried
  again with backoff, and one of another protocol version never. These
  delays are its only timers, beside one bound: `AgentfsLauncher` waits up to 1 s per output pipe for a child's last
  lines before it reports the exit, because a grandchild may hold the pipes
  open; lines later than that miss the exit's error text.
- **Release** starts the volume's host with no view and stops it; its exit 0
  is Volume's release verdict.
- **Reconcile**, at plugin start (`reconcile(running)`), first removes the
  scratch areas a killed plugin left under `creating/` and `checking/`
  (`sweep_scratch`), then adopts the
  hosts the keeper reports running: for each it connects, reads the hello's
  served views, opens each recorded view the host does not serve whose
  target is still there, closes each served view no record names, and sends
  `reconcile` (`ReconcileReport::reconnected`). A remote-backed host is
  adopted as its replay runs, never sent `publish`. Then it drops the
  published records whose target is gone, starts a host per volume that
  still has views and no host, gives every unsettled cache a host, and logs
  each recording-format volume under the base path, which it never serves.
- **Shutdown** stops no host: it ends each control connection.
- **The node's switch.** The supervisor holds one `NodeSwitch`, fed the
  `RolloutState`s of `NodeRollout`'s watch (`on_switch`), each host's start
  and exit, and each `agentfs init`; `switch_steps` hands the caller each
  delete it names, which `main` carries out. Every start asks
  `NodeSwitch::admit` under `using`.

`HostClient::start(stream)` reads the `Hello` and answers
`StartError::Version { host, plugin }` for another protocol version (the
stream closed) or `StartError::Gone`; `call(request)` sends one request and
awaits its reply; `stop()` asks the host to stop; `close()` ends the
connection. Two tasks own the stream ([the host
protocol](filesystem.md#the-view-host-command)): a writer gives each call
an id (from 1, never used again) and writes its request in an envelope, and a
reader hands each reply to the call its id names, in whatever order the host
answers. Calls do not wait for each other. A caller whose wait the kubelet's
deadline cancels drops only its own wait: its id stays pending until its
reply arrives, and that reply is discarded. A reply with an id no call has is
a broken protocol: every waiter gets `HostGone` and the stream closes.

## The host keeper

`keeper::serve(KeeperConfig, shutdown)` is `agentfs-csi hosts`, the hosts
pod's one process. It reads the plugin's own flags (`--base-path`,
`--node-state`, `--agentfs-bin`, `--node-id`, `--pod`,
`--namespace`) and starts hosts through `SpawnedHosts` with them; it holds
no API token, no node record and no CSI concept. At start it takes
`run/keeper.lock` (waiting while an older keeper of the node lives), clears
the dead hosts' sockets under `run/hosts/`, and binds `run/keeper.sock`
under a temporary name, renamed into place once it listens, so the name
appearing is its readiness. It keeps its running hosts in memory only: the
hosts are the truth.

Its protocol (`keeper_protocol`) is one JSON object per line, one
connection at a time, the next taken only once the current one has ended:

```text
{"release":"5e0c…","hosts":[{"volume":"0123…","generation":7,"control":"/var/lib/agentfs-csi/node/run/hosts/7.sock"}]}
{"id":1,"body":{"op":"start","volume":"0123…","name":"apps.data.pvc-1","home":null}}
{"reply":{"id":1,"body":{"started":{"volume":"0123…","generation":8,"control":"/var/lib/agentfs-csi/node/run/hosts/8.sock"}}}}
{"exited":{"volume":"0123…","generation":7,"exit":{"signal":9},"recent":["…"]}}
```

- The hello names the keeper's `Release` (`Release::of_this_binary`, the
  SHA-256 of its `agentfs-csi` binary) and every running host.
  `KeeperClient::connect` refuses a keeper of another release
  (`KeeperClientError::OtherRelease`, with how many hosts it runs).
- `start` takes a typed `HostSpec`, never a command line: the keeper builds
  the command with its own paths (`launcher::host_spec`, `home_host_spec`).
  A start of a volume whose host runs answers that host. Refusals:
  `bad_handle`, `spawn`, `stopping`.
- Each start gets the next **generation**, which names its control socket,
  so a late exit is never taken for a newer host. `exited` carries the
  generation, the exit and the host's last lines. An exit while no plugin
  is connected is not kept: the next hello does not list the host.
- There is no stop request: the supervisor stops a host with the host's own
  `stop`. On SIGTERM the keeper starts nothing more, sends SIGTERM to every
  host and returns once every host has exited (`SpawnedHosts::terminate_all`).

`KeeperClient::connect(layout, release)` waits for the socket by an inotify
event on `run/`, never by polling, and returns the client with the running
hosts as `KeptHost`s. `lost()` resolves when the keeper's connection ends:
every host has ended with it, and the plugin exits so that its next start
opens every view again (crash-only). The plugin takes the node lock,
`hosts::take_run_lock(layout.supervisor_lock())`, before it connects.

## Where things live

```text
<base>/                         --base-path: this node's own disk, never a network filesystem
  <pv>/                         a claim's directory (the PV name), 0700
    state/                      the tree state area (history in state/history.git)
    volume.config               the volume's own settings (agentfs.patchRemote)
    rules/exclude, rules/attributes   the claim's rule files, installed into state/history.git/info/
    csi.json                    the claim record (CreateVolume, or a static PV), version 2
    csi.retained.json           the record once DeleteVolume kept the volume
  <fork-pv>/csi.json            a fork claim: its fork lives in its source's volume
<node-state>/published/<pv>.json   the claim's published view
<node-state>/run/                  root's, 0700: supervisor.lock, keeper.lock, keeper.sock, hosts/<generation>.sock
<node-state>/remotes/<remote>/     the node's copy of a remote object, 0700: config and its files, 0600
<node-state>/creating/, checking/  CreateVolume's scratch copies, removed after each call and swept at the plugin's start
```

Records are JSON written whole (a temporary file renamed over it, mode 0600).
A field this driver does not know fails the load, so a record of another build
is refused, never half-read.

## Recovery

A crashed host is started again with its views replayed and its clients
rebound (same launcher `csi`, tree, label and access), so a fork keeps its one
writer. A restarted plugin reconnects to the running hosts and opens only the
recorded views they do not serve; after the hosts pod's loss it does the same
as for a crashed host, for every volume, from `<node-state>/published/`. The
procedures are in [CSI](../csi.md#8-recovery), the [CSI recovery
runbook](../runbooks/csi-recovery.md) and the [upgrade
runbook](../runbooks/upgrading-the-csi-driver.md).

## The Kubernetes client (`agentfs-kube`)

`agentfs-kube` is the layer's Kubernetes API client, with no agentfs
object in it, at rank `leaf`: the driver and the files bridge both use it.
`Kube::in_cluster()` reads the pod's service-account token and CA at every
request, so a rotated token is picked up with no restart. Each call is one
request on a path: `create`, `get` (a 404 is `None`), `list`, `watch` and
`watch_for` (from a resource version, for a number of seconds; an empty
version first lists what exists as `Added` events, so a watch needs only the
`watch` verb), `replace`, `delete` with a uid precondition, `apply`, and
`create_secret`; `secret_bytes` and `data_of` read a Secret's data.
`https::https_request` is its one HTTPS request (hyper's HTTP/1 client over
rustls, a CA file read at each request, a timeout), which the driver's git
server client uses too; `Unreached` is a request known never to have left.

## The files bridge (`agentfs-bridge-kube`)

`agentfs-bridge-kube` is the files bridge in a cluster
([files bridge](../bridge.md)): the binary `agentfs-bridge run --config
FILE --state DIR` runs the service's loop
([service](service.md#the-files-bridges-loop)) on its adapters, each a
module:

| Module | Adapter |
|---|---|
| `config` | The settings file, read with `git config --list -z`: every key of [configuration](../configuration.md#the-files-bridge-agentfs-bridge) checked, an unknown key refused |
| `github` | `GitHub`, the `Forge` port and `ForgeObjects`: REST over `ureq` with ETags and the token read from its file at every request; the App's id and bot read at start (`discover`); Check Runs created completed (`external_id` the preview's key or the check's input), comments, the files branch fetched and pushed with `git --force-with-lease` |
| `validator` | `JobValidator`, the `Validator` port: each check a Job and its input ConfigMap in the checks namespace, polled to its end, its verdict the check container's termination message; the canary (`canary_if_due`), run when the namespace's NetworkPolicies or ResourceQuotas change, and no check while the sandbox is not closed |
| `volume` | The volume as the cluster names it: its PersistentVolume checked (`from_pv`), the producer login and the server's CA written into the state directory, `VolumeBridge` opened and the ref watch bound (`open`) |
| `metrics` | The `agentfs.bridge.*` instruments ([telemetry](../telemetry.md#the-files-bridge)) and the loop's `Signals` |

The binary retries the volume and the forge every 30 s until both answer,
then loops: the canary when due, a cycle, and the volume's ref watch until
the next 60-second poll of the forge.

## What this layer does not do

- It records nothing itself: the hosts it runs do.
- It pushes nothing itself, lands no patches and runs no release scan: each
  volume's host pushes to its class's home and mirrors ([remotes](../remotes.md#tree-volumes))
  and runs its patch queue at each start ([patches](../patches.md)), and
  logs the settings it does not build as not built.
- It does not delete a volume: DeleteVolume keeps the directory.
- It serves one pod per claim, and never a volume on two nodes.
- It never serves a recording-format volume.
- It exports no telemetry of its own; its hosts do, through the `OTEL_*`
  variables it passes on.
