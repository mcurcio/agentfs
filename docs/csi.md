# The agentfs CSI driver

`agentfs-csi` gives Kubernetes workloads agentfs volumes as ordinary
PersistentVolumeClaims: a pod mounts a claim, and every change it makes is
recorded as git history by a process it cannot see or configure. Every volume
is a tree volume ([trees](trees.md)) on the disk of one node, or, on a
remote-backed class, on a git remote that any node lays it out from (§15). The code's API is
in [library/kubernetes](library/kubernetes.md); this page is the operator's
guide and reference.

- [1. What it is](#1-what-it-is)
- [2. Architecture](#2-architecture)
- [3. Requirements](#3-requirements)
- [4. Install](#4-install)
- [5. Parameters](#5-parameters)
- [6. Using a volume](#6-using-a-volume)
- [7. What each CSI call does](#7-what-each-csi-call-does)
- [8. Recovery](#8-recovery)
- [9. Operations](#9-operations)
- [10. Security](#10-security)
- [11. Where volumes live](#11-where-volumes-live)
- [12. Limitations](#12-limitations)
- [13. How it is tested](#13-how-it-is-tested)
- [14. Forks](#14-forks)
- [15. Remote-backed volumes](#15-remote-backed-volumes)

## 1. What it is

There are two ways to run agentfs on Kubernetes:

| | Sidecar ([deployment.md](deployment.md)) | CSI driver (this page) |
|---|---|---|
| Who runs agentfs | a privileged native sidecar in every workload pod | the driver's node plugin, in its own namespace |
| Workload pods | privileged (`Bidirectional` propagation); their namespace must allow `privileged` | unprivileged; their namespace can enforce `restricted` |
| Pods per volume | one | one per claim; a fork claim gives a second pod its own fork of the volume (§14) |
| Where the files live | the pod's volume | a tree volume on the disk of the node that created the claim, for good; a remote-backed volume on its home, a git remote, and a cache on the pod's node (§15) |
| Settings | a ConfigMap in the workload's namespace | where history goes on the StorageClass, from the remote objects (§4); what is recorded on the claim, in three annotations read at each pod's start (§4, §5) |
| Crash recovery | the sidecar's restart | automatic: the plugin starts a crashed volume host again; a restart of the node plugin keeps every open file (§8) |
| Moving a pod | not built | a remote-backed volume's pod moves under a plain drain: Kubernetes attaches the volume to the new node only once the old node has unpublished it, which waits until the home holds every recorded change (§15) |

Both run the same engine, the tree views. The image is the same
(`ghcr.io/mcurcio/agentfs`): it ships `agentfs`, `agentfs-csi` and `tini`.
The driver's name is `agentfs.mcurcio.github.io`.

**Pushes.** Each volume's host mirrors the remotes its class names
([remotes](remotes.md#tree-volumes)): the history stays in the volume's state
area on its node and reaches each remote in the background.

**What is not built yet**, and says so: alarms for those pushes, patch
approvals and LFS. A remote object's settings are accepted, and each
volume host logs what it does not build at every start as
`not built: <key> (<capability>): ...` and counts them in the
`agentfs.not_built` gauge (§9). Deleting a volume, several pods on one
volume, moving a node-homed volume (`startFrom`) and forks of forks are
refused with an error that says they are not built (§5, §7, §14). A
remote-backed volume moves with its pod (§15).

## 2. Architecture

```
 controller Deployment (two pods, unprivileged, one attacher acting)
 ┌──────────────────────────────────────────────────────────────────────┐
 │ csi-attacher (leader election)   agentfs-csi --controller-only        │
 │ livenessprobe                    Identity and the attach step         │
 └──────────────────────────────────────────────────────────────────────┘
 node plugin DaemonSet agentfs-csi-node (every node)
 ┌──────────────────────────────────────────────────────────────────────┐
 │ csi-provisioner (--node-deployment)  node-driver-registrar            │
 │ livenessprobe                                                         │
 │ tini ── agentfs-csi              Identity, Controller and Node services│
 │          │                       the supervisor: node records, node lock│
 │          └─ agentfs init          (per CreateVolume, then exits)       │
 └──────────┬───────────────────────────────┬───────────────────────────┘
            │ start a host; a host exited    │ open, close, stop, ...
            ▼ <nodeState>/run/keeper.sock    ▼ <nodeState>/run/hosts/<g>.sock
 hosts DaemonSet agentfs-csi-hosts (every node)
 ┌──────────────────────────────────────────────────────────────────────┐
 │ tini ── agentfs-csi hosts         the host keeper                     │
 │          └─ agentfs host          (per volume in use on the node)      │
 │               └─ one view per published pod, at the kubelet's target   │
 └──────────────────────────────────────────────────────────────────────┘
```

A pod's reads and writes go from the kernel to its volume's host. The node
plugin is never on that path, so it can restart (a crash, an out-of-memory
kill, a `kubectl delete`, a sidecar's update) while every host runs on and
every file a pod holds open keeps working. This is how container runtimes
survive a restart of their daemon: containerd's shims, CRI-O's conmon and
Docker's live restore each parent a container by a small long-lived process,
and the restarted daemon reconnects to it. The host keeper is that process.

There is no stage step. **Every node plugin** serves all three CSI services,
beside its own csi-provisioner in `--node-deployment` mode:

- **csi-provisioner** provisions the claims whose pods the scheduler put on its
  node (`WaitForFirstConsumer`), and deletes the PVs of its node's volumes. It
  and `agentfs-csi` hold the node plugin's API token; `agentfs-csi` uses it to
  list and watch PVs (its eviction watch of settled caches, and the claim of a
  volume whose remote gives a claim a [files branch](branches.md)).
- **CreateVolume** runs `agentfs init` for the claim's volume under this
  node's base path, and answers this node's topology
  (`topology.agentfs.mcurcio.github.io/node`): the PV's node affinity keeps
  every later pod of the claim on this node. A remote-backed volume's PV
  selects the plugin's key instead (`topology.agentfs.mcurcio.github.io/plugin
  = "true"`, which NodeGetInfo reports on every node and the kubelet labels
  only where the plugin registered): any node running agentfs (§15).
- **The attach step.** The CSIDriver says `attachRequired: true`, so
  Kubernetes attaches every volume to its pod's node (a VolumeAttachment)
  before the kubelet calls NodePublish, and the controller Deployment's
  csi-attacher answers it with ControllerPublish, which does no work but for
  a volume on a disk of its own (§7, §16).
  A ReadWriteOnce or ReadWriteOncePod volume is attached to one node at a
  time, and detached from the old node only once that node's kubelet has
  unpublished it: this orders a remote-backed volume's planned move (§15).
  The controller holds no volume and no privilege; while no controller
  runs, no new pod of the driver's volumes starts, and running ones go on.
  So it runs two replicas with priority `system-cluster-critical`, which
  prefer different nodes, and one csi-attacher acts at a time (leader
  election). Its disruption budget (`maxUnavailable: 1`) lets a drain evict
  one replica at a time, so a drain of the leader's node hands the lease to
  the other replica rather than leaving no attacher until a new pod starts.
  The budget holds a drain while the other replica is not Ready, however
  long that is: in a cluster where only one node can run the controller,
  the evicted replica's replacement never becomes Ready, so evict it by
  hand (`kubectl delete pod`) or set `controller.replicas: 1`. livenessprobe restarts an
  `agentfs-csi` that stops answering the CSI Probe call on its socket.
- **The volume host.** For each volume in use on its node, one process runs
  in the node's hosts pod:

  ```sh
  agentfs --state <base>/<id>/state host --launcher csi --volume <name> \
    --namespace <plugin namespace> --pod <hosts pod> --node <node>
  ```

  It is the volume's view host ([trees](trees.md#serving-views-on-request)).
  The plugin decides every start and asks the host keeper for it; the keeper
  binds the host's control socket, `<nodeState>/run/hosts/<generation>.sock`,
  and hands it to the host as its standard input. The plugin drives the host
  over that socket (the control protocol is in
  [library/filesystem](library/filesystem.md#the-view-host-command)): it opens
  and closes views and creates and ends keyed forks on request. The end of the
  plugin's connection is not a stop: the host serves on, and the next plugin
  connects again. The plugin stops a host with the protocol's `stop` once its
  volume is idle; the host then drains and exits 0 once Volume releases the
  volume.
- **The host keeper**, `agentfs-csi hosts`, is the hosts pod's one process.
  It starts each host on the plugin's request, parents it and reports its
  exit, with the host's last lines. It holds no node record, no API token and
  no CSI concept, so it rarely needs to change. It serves one plugin
  connection at a time on `<nodeState>/run/keeper.sock`. On SIGTERM (its pod
  deleted) it starts nothing more, sends SIGTERM to every host and exits once
  every host has exited; each host also gets SIGTERM should the keeper die
  first, so no host outlives its hosts pod. Each host leads a session of its
  own, and its exit is reported only once every process of that session has
  ended: the `git` programs of a host that was killed are killed too, so none
  still writes the volume's state when its next host starts. The keeper waits
  for them at most 10 seconds, then logs what is left and reports the exit: a
  killed process stays longer only in a call its disk does not answer.
- **The node lock.** The plugin takes `<nodeState>/run/supervisor.lock` before
  it reads a record or connects to the keeper, and holds it for its life. A
  second plugin pod on the node (a delete and its replacement overlapping)
  waits for it, with its CSI socket not yet bound, so only one plugin drives
  the node's hosts. The keeper has its own lock, `run/keeper.lock`, so two
  hosts pods that overlap never both start hosts.
- **One release.** The plugin and the hosts pod run one image. The keeper
  names its release, the SHA-256 of its `agentfs-csi` binary, when the plugin
  connects, and the plugin drives only a keeper of its own release: a
  re-tagged image is the same release, a rebuilt one is not (§9, "Upgrading").
- **NodePublish** opens a view of the claim's tree (a FUSE mount, source
  `agentfs:<volume>`) directly at the kubelet's target path. The view is a
  client of its tree with the publishing pod's context and the label
  `csi-<target hash>` (16 hex digits of the target path's SHA-256), so every
  save it makes carries `Agentfs-Pod`, `Agentfs-Namespace`, `Agentfs-Pod-Uid`
  and `Agentfs-Node` trailers. **NodeUnpublish** closes the view, and a host
  with no views left stops.
- **DeleteVolume** of a root claim starts the volume's host with no view and
  stops it: the host's exit 0 is Volume's verdict that the volume is released.
  The directory is then kept (§7).

A crashed host takes neither pod down: one process per volume follows the
FUSE CSI drivers' practice, and the plugin starts it again (§8). In both pods
`tini` reaps what the children leave: each pod shares the node's pid namespace
(`hostPID: true`), so `tini` is not PID 1 and runs as a subreaper (`-s`). The
hosts need that namespace: FUSE reports a caller in a pod's own pid namespace
as pid 0, and its supplementary groups (the pod's `fsGroup`) are then unknown.

**On disk.** Under `--base-path` (default `/var/lib/agentfs-csi/volumes`, a
hostPath on each node), one directory per claim, named by the volume's id
(the version 5 UUID of its PV name, which is also its CSI handle), or a
fork claim's by its PV name:

```
<base>/<id>/
  state/              the tree state area; its history is state/history.git
  csi.json            the claim record (CreateVolume, or a static PV), with the volume's settings
  csi.retained.json   the record once DeleteVolume kept the volume
  volume.config       the volume's own settings (its patch remote), an include of state/config
  rules/              its claim's rules (exclude, attributes), installed at each host start
<base>/<fork-pv>/
  csi.json            a fork claim: its fork lives in its source's volume
<base>/<id>/
  csi.json            a remote-backed claim's record (kind remote), with the volume's settings
  volume.config       the volume's own settings and rules/, written at each host start
```

Under `--node-state` (default `/var/lib/agentfs-csi/node`, a hostPath that
survives the pods' restarts), one record per published claim, from which a
plugin opens every view a host does not serve, the remote-backed volumes'
caches (§15), and the two pods' locks and sockets:

```
<nodeState>/run/                      root's, mode 0700; never under a mount
<nodeState>/run/supervisor.lock       the node lock, held by the one node plugin
<nodeState>/run/keeper.lock           one host keeper per node
<nodeState>/run/keeper.sock           the keeper's socket, renamed into place once it listens
<nodeState>/run/hosts/<g>.sock        each host's control socket, by its generation
<nodeState>/published/<handle>.json   target, tree, read-only flag, pod context, label
<nodeState>/caches/<id>/              a remote-backed volume's cache: phase.json, state/, remotes/
<nodeState>/locks/<id>                its lock: one host or one eviction at a time
<nodeState>/logins/<id>               a volume's writer login on the chart's git server (0600)
<nodeState>/homes/<id>.config         the settings naming that server as a remote
<nodeState>/remotes/<remote>/         a remote object's copy (0700): config and each file (0600)
<nodeState>/checking/, creating/      scratch copies while a config is checked or a home volume made: removed on every exit of the call, and swept at the plugin's start
```

Every flag is in [configuration](configuration.md#the-csi-driver-agentfs-csi).

## 3. Requirements

- **FUSE** on every node (`/dev/fuse`; `modprobe fuse`).
- **The base path on each node's own disk**: any local directory, ideally a
  disk of its own (§11). A network filesystem is refused at start.
- **One node per volume, for good.** Every multi-node access mode
  (`ReadWriteMany`, `ReadOnlyMany`) is refused.
- **A privileged namespace for the driver** (`agentfs-csi`, Pod Security
  `privileged`). Workloads need no privilege.
- The CSI sidecars from `registry.k8s.io/sig-storage`, pinned by digest in
  `deploy/csi/kustomization.yaml`: csi-provisioner, csi-node-driver-registrar,
  livenessprobe (in the node plugin and the controller) and csi-attacher.
- **The controller's priority class**, `system-cluster-critical`, usable in
  the driver's namespace: Kubernetes allows it outside `kube-system` unless
  a ResourceQuota limits it there. Set the chart's
  `controller.priorityClassName` (or edit `deploy/csi/controller.yaml`) where
  it is not.
- **Upgrading from a driver with named profiles.** Its PVs carry the
  volume attribute `profile`, which this driver refuses, naming it: rebind
  each such volume to a static PV with the six keys
  ([runbook](runbooks/upgrading-the-csi-driver.md#from-a-release-with-named-profiles)).
  CI upgrades a volume from main's driver this way
  (`ci/e2e-csi-upgrade-from-main.sh`).

## 4. Install

```sh
# 1. Edit the remote object and its grant (deploy/csi/remote-origin.yaml).
kubectl apply -f deploy/csi/namespace.yaml
# 2. Install the driver, its image pinned first (below).
(cd deploy/csi &&
  kustomize edit set image ghcr.io/mcurcio/agentfs=ghcr.io/mcurcio/agentfs:<version or 40-char sha>)
kubectl apply -k deploy/csi
# 3. A workload: a StorageClass, an annotated claim and one pod.
kubectl apply -k deploy/csi/example
```

With Helm instead: `charts/agentfs-csi`, published at
`oci://ghcr.io/mcurcio/charts/agentfs-csi` ([helm.md](helm.md)).

`deploy/csi` installs only the driver; `deploy/csi/example` is a workload.
It includes what volumes on disks of their own need (§16): the namespace
`agentfs-disks`, for the disks' claims and the pods that keep them mounted, and
the driver's rights there. The chart installs that only with
`disks.enabled: true`.
`deploy/csi` names the agentfs image by the repository's version (`0.1.0`,
the chart's `version`), never a moving tag: the node plugin and the hosts
pod must run one build (§9), and a container restart pulls a moving tag
again, which can bring another build. No image of a version exists until
it is released: from `main`, pin a commit's image first, as step 2 does
(`kustomize edit` changes the kustomization of the directory it runs in),
or a digest, which pins the content too; unpinned, every pod stays in
`ImagePullBackOff`. A published chart
pins its version by default ([helm.md](helm.md#7-publishing)). A repository
test keeps `latest` out of `deploy/csi` and the chart.

**Remotes and credentials.** Each remote is a *remote object*: the Secret
`agentfs-remote-<remote>` in the driver's namespace, with these data keys:

| Key | Holds |
|---|---|
| `config` | the remote's one `[remote "<remote>"]` section: `url` and the other remote keys of [configuration](configuration.md), with no file key |
| `claimNamespaces` | required: the namespaces whose claims may use the remote, comma-separated, or `*` for any |
| `filesBranchClaim`, `filesBranch` | optional, both or neither: one claim's files branch (below) |
| `agentfsCredentials`, `agentfsCAInfo`, `agentfsSshKey`, `agentfsSshKeyPassphrase`, `agentfsKnownHosts`, `agentfsLfsCredentials` | optional: each file's contents; the driver names the file in the remote's section itself |

```yaml
apiVersion: v1
kind: Secret
metadata: { name: agentfs-remote-origin, namespace: agentfs-csi }
stringData:
  config: |
    [remote "origin"]
    	url = https://git.example.com/acme/agent-history.git
  claimNamespaces: team-a,team-b
  agentfsCredentials: |
    username=agentfs
    password=<token>
```

To take a key out of an object made this way, delete it from the Secret's
`data`: applying the manifest without it leaves what `stringData` wrote.

A remote object on its own makes no volume push anywhere: a class names
the remote, as its home (`homeRemote`) or one of its mirrors (`mirrors`,
§5). The node plugin reads an object by its name only, for a remote a
class names, and only as far as the remote's *grant* lets it: a Role in
the driver's namespace allowing `get`, `list` and `watch` on that one
Secret (`resourceNames`), bound to the node plugin's account
`agentfs-csi-node`. No rule of the driver's own grants Secrets (§10). The
remote's owner, whoever administers the driver's namespace (§10), makes
the object and its grant, out of band or with the
chart `charts/agentfs-remote`, installed once per remote, which renders
both and can have the External Secrets Operator mint a GitHub App's token
into the object ([helm.md](helm.md#remotes)); the example is
`deploy/csi/remote-origin.yaml`.

**One class for every namespace.** A class may name, in `mirrors` and
`patchRemote`, `{pvcNamespace}`: the remote named after the claim's
namespace, the object `agentfs-remote-<namespace>`. One such class serves
every namespace that has a remote of its own, and a workload adds nothing
cluster-wide: its remote, named after its namespace, is all it brings. The
CSI chart's shared class (`remoteClass`, [helm.md](helm.md#3-values)) is
one, homed on the chart's git server. CreateVolume resolves the name from
the claim's namespace (the provisioner's `--extra-create-metadata`;
without it the class is refused, `INVALID_ARGUMENT`) and writes the name
itself into the PV's volume context, so every later call, the node's copy,
its watch and each host start read a named remote, as for any class. The
resolved remote is then judged as any other, and its `claimNamespaces`
must admit the claim's namespace, which the remote chart's default,
`claimNamespaces` left empty, does for that namespace alone. A namespace
with no remote of its own is refused `no-namespace-remote`, which tells the
claim's author to install the namespace's remote. A namespace named `none`
or `agentfs-server` has no remote of its own: those names are reserved
(`none` is `patchRemote`'s value for no patch remote), and its claims on
such a class are refused, `INVALID_ARGUMENT`. Such a class names no remote
but the claim's own namespace's, and every PV, a static one included, is
judged again by its pod's namespace at each host start (below), so a claim
of one namespace reaches another namespace's remote only when that
remote's `claimNamespaces` admit it.

Never give `*` (any namespace) to a remote whose name is, or could become,
a namespace's name: that namespace's claims on the shared class would
reach it. And a remote named after no namespace yet, installed with the
remote chart's default (`claimNamespaces` left empty), admits the
namespace of its name: a namespace of that name created later has its
claims mirrored there. Name the admitted namespaces when a remote is not
meant for the namespace of its name.

**Who decides each namespace's remote.** The shared class names no remote:
whoever can write Secrets, Roles and RoleBindings in the driver's
namespace decides every namespace's remote, by installing a remote object
and its grant under the namespace's name. Keep that namespace with the
operator (§10). An admission policy that limits who may create
`agentfs-remote-*` Secrets there is an option the driver does not ship.

CreateVolume reads each remote the class names afresh and refuses the
claim, with a `ProvisioningFailed` event, when the remote cannot serve it:
its name is `agentfs-server` (reserved for the chart's git server) or
`none` (`patchRemote`'s value for no patch remote), no Secret can carry
it, its object is missing, its grant is missing, its
config is not one section of its own, sets a file key as a path or
`agentfsRootBranch` or `agentfsFilesBranch` (a remote is shared by every
volume that names it: a files branch has keys of its own, below), it holds
an unknown data key, or the claim's
namespace is not in its `claimNamespaces` (`PERMISSION_DENIED`; the
namespace comes from the provisioner's `--extra-create-metadata`, without
which such a claim is refused). Each refusal names its kind and the
[runbook](runbooks/remote-objects.md), which says what fixes it.

`claimNamespaces` is judged again at each start of a volume's host, by the
namespace of each pod it serves (the CSIDriver's `podInfoOnMount` gives
NodePublish the pod's namespace): a static PV (§5, "Static PVs"), which
never goes through CreateVolume, or a PV rebound to a claim of another
namespace, reaches a remote only from a namespace it admits, and
narrowing a remote's `claimNamespaces` takes effect at each volume's next
host start. A mirror or patch remote that does not admit the pod's
namespace is left out of the start, whatever copy the node holds, with the
alarm of a dropped mirror (`--dropped-remote <r>=claim-namespace`, below):
the volume keeps recording. A home that does not admit it refuses the
start (`PERMISSION_DENIED`), since nothing could be recorded without
pushing there; the pod stays in `ContainerCreating`. A host already
running keeps the remotes it started with until its next start; a
NodePublish that joins a host started for no pod judges its namespace
then, and is refused (the host stopped once idle, so the kubelet's retry
starts one without the mirror) when a remote leaves it out. A start whose
pods carry no namespace (`podInfoOnMount` off), or whose remote's object
cannot be read (it starts on the node's copy), judges nothing.

Before a volume's host starts, the node plugin reads each remote it uses
and writes the node's *copy* of it, `<nodeState>/remotes/<remote>/`: each
file, then `config` naming them, every one written whole and renamed into
place (directory 0700, files 0600), so a host never reads a config naming
a file not yet there. The host includes the copy's `config`. While a host
uses a remote, the node plugin watches its object and rewrites the copy
at each change: a rotated credential reaches the next push with no
restart. A deleted object (the API's 404) removes the copy; a refused read
(403), a refused object or an unreachable API keeps the copy as it is, and
the watch reads the object again on a backoff.

**A claim's files branch.** A [files branch](branches.md) shows one volume,
and a remote serves many, so the remote's object names the one claim it is
for. Two data keys, both or neither: `filesBranchClaim`, `<namespace>/<claim>`,
and `filesBranch`, a `[remote "<remote>"]` section of `agentfsFilesBranch`,
`agentfsFilesFolder`, `agentfsFilesCheck`, `agentfsFilesPattern` and
`agentfsGithubEnvironment` alone (the
chart's `filesBranch` values). At each start of a volume's host the node plugin finds the volume's
claim from its Bound PersistentVolume, and only the named claim's volume
includes the section, from `<base>/<volume>/files-branch/<remote>.config`; the
node's copy of the remote, which every volume reads, does not hold it.

- It is given, changed or taken away at the volume's next host start: restart
  the workload's pod. An existing claim can be given one.
- **To give the branch to another claim, stop the first claim's pod before the
  second's starts.** A running host follows the branch until it stops. The
  second volume finds the folder taken and waits
  ([when it stops](branches.md#when-it-stops)); emptying the folder while the
  first still follows it deletes the first's live files.
- The remote must be the volume's home or one of its mirrors. On a volume with
  a `homeRemote` the branch is sent only what the home holds, and follows the
  volume to its next node ([remote-backed
  volumes](branches.md#on-a-remote-backed-volume)). A fork claim has none: its
  views are served by its source's host.
- A volume has one: when a second of its remotes gives its claim one, the
  first is kept, in the class's order, and the plugin's log says so. The second
  remote is mirrored all the same. A start without the first remote has no
  files branch.
- A mistake in it costs the branch alone: the remote still serves every volume,
  this one included, and the plugin's log says what is wrong, or that the
  branch is another claim's ([runbook](runbooks/remote-objects.md#a-files-branch-that-does-not-start)).
- When the object is refused or not read, what it last gave on this node holds;
  when the volume's claim is not read (the API is not reached), the claim that
  had the branch at this node's last start keeps it, and no other gets it.

A host start is refused only when the volume could not record: its home
has no usable copy. A mirror, or the patch remote, never stops a volume
recording. What a start does with each remote whose object is refused or
not read:

| The remote's object at the start | The volume's home (`homeRemote`) | A mirror, or the patch remote |
|---|---|---|
| read and accepted | the copy written, the start goes on | the same |
| `missing` (deleted: the copy is removed) | refused, `FailedPrecondition` naming `missing` | the host starts without the remote |
| `not-granted` (403), or a refused object (`bad-definition` and the other kinds of the [runbook](runbooks/remote-objects.md)) | the host starts on the node's copy; with none, refused naming the kind | the host starts on the node's copy; with none, without the remote |
| the API not reached | the host starts on the node's copy; with none, `Unavailable` | the host starts on the node's copy; with none, without the remote |
| read, and its `claimNamespaces` leave out the namespace of a pod the host serves (`claim-namespace`) | refused, `PermissionDenied`, whatever copy the node holds | the host starts without the remote, whatever copy the node holds |

A start that goes on despite a refusal logs it in the node plugin's log,
naming the volume, the remote, its role and the refusal's kind:
`volume <v>: remote <r> (a mirror) at this start: <refusal>; ...`. A host
on a copy whose credential no longer works raises `PushFailed` at each
push ([stuck pushes](runbooks/stuck-pushes.md)). A host started without a
mirror is told which, with the refusal's kind (`agentfs host
--dropped-remote <r>=<kind>`, the kind `unreached` for an API not reached),
and exports the gauge `agentfs.remote.dropped` for its life, labelled with
the volume, the remote and the kind; the example alert
`AgentfsRemoteDropped` fires on it ([telemetry](telemetry.md)). Such a
host pushes nothing to the mirror, and one started without its patch
remote logs `PatchBlocked` and runs no patch. A running host picks the
mirror up only at its next start: once the object is fixed, the volume's
next host start (its next pod) writes the copy, pushes what was recorded
meanwhile, and no longer exports the gauge. A volume being created
(CreateVolume) records nothing yet, so it is refused for any of these.

Each named remote is
mirrored: the volume's host pushes its history there under
`refs/agentfs/<volume>/v0/` ([remotes](remotes.md#tree-volumes)). A
setting that tree volumes do not build yet (push limits,
patch approvals, LFS) is logged as not built at each start, and the volume
serves anyway. Each start runs the volume's patch queue from its patch
remote (`patchRemote`, §5) before it serves ([patches](patches.md)).

A pod's view never holds a credential: a host refuses to open a view at a
target that is, or holds, a mirrored remote's file. Outside a cluster (no
service account token), the driver reads no remote object, and a class
naming a remote is refused.

**Claim settings.** What a volume records is its claim's, in three
annotations. CreateVolume checks them and writes them into the PV's volume
context, and each pod's start reads the claim again, so an edit takes
effect at the pod's next start ("Changing what a volume records", below):

| Annotation | Meaning | Default |
|---|---|---|
| `agentfs.mcurcio.github.io/exclude` | the volume's `info/exclude`: paths never recorded when new, in gitignore syntax ([trees](trees.md#rules-and-the-untracked-area)) | empty: every new path is recorded |
| `agentfs.mcurcio.github.io/attributes` | the claim's own `info/attributes` lines (`-agentfs`, `binary`, `agentfs.commit`, `agentfs.group`, ...; [recording](recording.md)) | empty |
| `agentfs.mcurcio.github.io/sqlite` | `"true"`: the driver writes the six SQLite lines (`*.db`, `*.sqlite`, `*.sqlite3` and each one's `-*` files as database groups, [trees](trees.md#members-and-points)) ahead of the claim's own lines; `"false"`: it writes `-agentfs` lines for those names instead, so the volume's databases are not recorded | `"true"` |

A fourth annotation records nothing:
`agentfs.mcurcio.github.io/live-patches: "true"` lets the volume's
producers push live patches, which land while its pod runs
([patches](patches.md#live-patches)). CreateVolume writes it into the
volume's repositories on the chart's git server, whose `pre-receive`
refuses a live patch from a volume without it, and into the volume's
context (`livePatches`), from which the node writes
`agentfs.livePatches = true` into the volume's `volume.config`: the host
lands a live patch only then, and holds one `not_live` otherwise. A class
without the chart's git server refuses the annotation. Unlike the other three, it
is read once, and cannot be added, changed or removed once the claim exists.

```yaml
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: workspace
  annotations:
    agentfs.mcurcio.github.io/exclude: |
      *.log
      tmp/
    agentfs.mcurcio.github.io/attributes: |
      secrets/** -agentfs
spec:
  storageClassName: agentfs
  accessModes: [ReadWriteOncePod]
  resources: { requests: { storage: 1Gi } }
```

A claim with no annotations records everything, its SQLite files as
database groups. git's rule that a later line wins, attribute by attribute,
applies to the composed file: `x.db -agentfs` in the claim's attributes
keeps that one database out. A rule tree volumes do not build, an unknown
annotation under the prefix or a `sqlite` other than `"true"` or `"false"`
is `InvalidArgument`, with a `ProvisioningFailed` event naming the
annotation and the line. The six keys of the volume context hold at most
4096 bytes, the CSI spec's limit, so longer rule texts are refused. A fork
claim records with its source's rules: one with any of these annotations
is refused.

CreateVolume reads a claim only when the external-provisioner runs with
`--extra-create-metadata`, as the shipped manifests and chart set it;
without it, it logs a line and writes the defaults into the context. The
pod's start reads the claim either way.

**Changing what a volume records.** Edit or add the claim's `exclude`,
`attributes` or `sqlite` annotation, then restart its pod:

```sh
kubectl -n <namespace> edit pvc <claim>
kubectl -n <namespace> delete pod <pod>
```

NodePublish reads the claim before it starts the volume's host, and each
annotation there wins over the PV's value of the same name; the PV itself
is never rewritten. The plugin logs `volume <handle>: its claim's rules
changed; this start takes them`, and a remote-backed volume's host `tree
RulesChanged` where the cache kept on its node opens by other rules than
before. Until then the running pod's volume goes
on by the rules it started with, a restart of its host after a crash
included: the node keeps them in the volume's claim record. What the new
rules do to files that exist ([trees](trees.md#rules-and-the-untracked-area)):

| The edit | Files already in history | Files already left out |
|---|---|---|
| a new `exclude` line | stay recorded: `exclude` judges new names only | |
| a new `-agentfs` line, or `sqlite: "false"` | leave history at that start and stay in place, readable as before; their earlier saves stay in history | |
| a line removed, or `sqlite: "true"` again | | stay left out, each said as `tree Unadopted` at every start: move one out of the mount and back in to record it |

A file that leaves history is from then on kept as any untracked file is:
on its node only (below).

- **A bad edit stops the next start, never the running pod.** A rule text
  that does not read is refused as at CreateVolume, with a `FailedMount`
  event naming the annotation and its line: the pod waits until the claim is
  corrected. So does a claim the node plugin cannot read
  (`UNAVAILABLE`). Neither falls back to the old rules, which could record
  what the edit meant to keep out.
- **A volume another claim holds in use keeps its rules.** A fork claim's pod
  uses its source's volume: while one runs, the source's restarted pod gets
  the volume by the rules it is served with, and the plugin logs that. Stop
  the forks' pods too; then whichever pod starts first, a fork's or the
  source's, the volume opens by the source claim's rules.
- **An edit while a pod waits for its volume** (a remote-backed one's first
  lay-out, or its home out of reach) does not reach that start: it goes on by
  the rules it began with, and the plugin logs that. Restart the pod once
  more.
- **A static PV** ([moving](runbooks/moving.md#a-remote-backed-volume-under-a-new-claim))
  works the same way: its attributes hold wherever its claim has no
  annotation.

The `agentfs-claim-settings` admission policy
(`deploy/csi/claim-admission.yaml`, chart value `claimAdmission.enabled`)
admits those edits and refuses the rest once the claim exists: a removal of
any `agentfs.mcurcio.github.io/` annotation, since the PV would then speak
again with what the claim said at its creation (an empty text, or `sqlite:
"true"`, says the default); an edit or addition of `live-patches` or of a
key the driver does not know; a `sqlite` that is no switch; and any of them
added to a claim with a `dataSource`. Other annotations stay free.

**Untracked files are on the node only.** A path the claim excludes, marks
`-agentfs`, or a database with `sqlite: "false"`, is kept in the volume's
untracked area on the node that serves it, never in its history. For a
remote-backed volume (§15) that means it is not on the home: it is absent
once the pod moves to another node.

**The chart's git server.** With `server.enabled=true`, the chart runs a
minimal git server in its namespace, over HTTPS, the home of the
remote-backed volumes of every class with `homeRemote: agentfs-server`
([helm.md](helm.md#the-git-server), §15). Each volume has a repository and a
login of its own there. `homeServer.url` names another install's server
instead. No remote object names the server: `agentfs-server` is the
driver's reserved remote name, refused as a remote object's name and as a
mirror.

## 5. Parameters

A StorageClass's `parameters` say where each volume's history goes, from
the remote objects (§4). A claim never does.

| Parameter | Meaning | Default |
|---|---|---|
| `volumeName` | the agentfs volume name (the views' mount source, the volume in every commit's trailers), a template over `{pvcNamespace}`, `{pvcName}` and `{pvName}` that must contain `{pvName}` | `{pvcNamespace}.{pvcName}.{pvName}` (the provisioner runs with `--extra-create-metadata`), else the PV name |
| `onDelete` | `retain` only: DeleteVolume keeps the volume's directory. `delete` is refused: `onDelete: delete is not built on tree volumes: a deleted claim's volume is kept, because no remote is sure to hold all of its history` | `retain` |
| `fork` | `"true"` makes a fork class (§14) | `"false"` |
| `homeRemote` | a remote (its remote object, §4), the volume's home: a remote-backed class (§15); `agentfs-server` is the chart's git server (§15, "The chart's git server") | none: a node-homed volume |
| `mirrors` | a comma-separated list of remotes (their remote objects, §4), each a mirror of every volume of the class; not the home, not `agentfs-server`, none twice; `{pvcNamespace}` is the remote named after the claim's namespace (§4, "One class for every namespace") | none |
| `patchRemote` | the remote the volume's patch queue is read from ([patches](patches.md)): the home or one of the mirrors (`agentfs-server` when it is the home or with `serverMirror: "true"`; `{pvcNamespace}` when it is a mirror), or `none` | the home; `none` for a node-homed volume |
| `serverMirror` | `"true"`: a plain repository for each claim on the chart's git server, beside a home that is not the server (§15, "A mirror on the server") | `"false"` |

A class with `homeRemote: agentfs-server` or `serverMirror: "true"` also
carries four secret parameters, which the chart adds and an admission policy requires exactly:
`csi.storage.k8s.io/provisioner-secret-name: agentfs-git-server-install`
(the install login, for CreateVolume and DeleteVolume),
`csi.storage.k8s.io/node-publish-secret-name: agentfs-home-${pv.name}` (the
volume's own login, for NodePublish), each with its `-namespace` the
driver's. csi-provisioner takes them out before the driver sees the
parameters.

Refused as not built, each with `InvalidArgument` naming it:

- `startFrom`: `startFrom is not built on tree volumes: a volume starts empty;
  moving a node-homed volume between nodes is not built
  (docs/runbooks/moving.md); a remote-backed class (homeRemote) makes volumes
  that move with their pod (docs/csi.md, Remote-backed volumes)`;
- `workloadMounts`: `workloadMounts is not built on tree volumes: tree volumes
  record nested repositories as written, without the workload's mount points`.

Keys under `csi.storage.k8s.io/` are the provisioner's and are otherwise
ignored; any other key is refused (`InvalidArgument`), `branch` included.
`profile` is refused naming it: named profiles are deleted, and a class
names its remotes while its claims set what is recorded. The
requested size is recorded, not enforced. Every class of the driver must have
**`reclaimPolicy: Delete`**, so that DeleteVolume always runs. The
`agentfs-class` admission policy (`deploy/csi/class-admission.yaml`, chart
value `classAdmission.enabled`) refuses any other.

The name must contain `{pvName}`, which the provisioner never reuses, so every
claim is a volume of its own: a claim deleted and created again is a new
volume, and the old one stays kept on its node (a remote-backed one on its
home: [moving](runbooks/moving.md#a-remote-backed-volume-under-a-new-claim)
binds it to a new claim).

**Static PVs.** A kept volume on a node can be mounted again through a PV
whose `csi.volumeHandle` is the volume's id (the directory's name), with node
affinity to that node, and whose `volumeAttributes` hold the six keys
CreateVolume writes, every one, an empty one included:

| Attribute | Meaning |
|---|---|
| `identity` | the claim's identity record, JSON in its one fixed form ([configuration](configuration.md#the-csi-driver-agentfs-csi)): the volume's name and id, and its home (`{"kind":"node"}` here). Its id must be the handle |
| `mirrors` | the remotes it mirrors, comma-separated, by name (never `{pvcNamespace}`); empty for none |
| `patchRemote` | its patch remote, or `none` |
| `exclude`, `attributes` | its rules, as the claim annotations; empty for none |
| `sqlite` | `"true"` or `"false"`, as the claim annotation |

A missing key is refused naming it (`InvalidArgument`), so a forgotten
`attributes` never starts recording what it kept out; so is any other key,
except the CO's own (`csi.storage.k8s.io/…`, `storage.kubernetes.io/…`),
an identity of another version or whose id is not the handle, a rule tree
volumes do not build, and `profile`. A remote it names that this install
does not define is `FailedPrecondition` at NodePublish. NodePublish adopts
the volume (writes `csi.json` with these settings) only when a tree volume
of the identity's name and id exists in the directory on that node
(another: `AlreadyExists`); it never creates one. Copy the name from the
volume's `csi.retained.json`.

```yaml
apiVersion: v1
kind: PersistentVolume
metadata:
  name: research-notes
spec:
  capacity: { storage: 1Gi }
  accessModes: [ReadWriteOncePod]
  persistentVolumeReclaimPolicy: Retain
  storageClassName: ""
  nodeAffinity:
    required:
      nodeSelectorTerms:
        - matchExpressions:
            - key: topology.agentfs.mcurcio.github.io/node
              operator: In
              values: [<the node that holds it>]
  csi:
    driver: agentfs.mcurcio.github.io
    volumeHandle: 3f1c...          # the volume's id: the directory under that node's base path
    volumeAttributes:
      identity: '{"version":1,"volume":{"name":"research.notes.pvc-0b6f...","id":"3f1c..."},"home":{"kind":"node"},"serverMirror":null}'
      mirrors: origin
      patchRemote: none
      exclude: |
        *.log
      attributes: ""
      sqlite: "true"
```

## 6. Using a volume

See `deploy/csi/example/deployment.yaml` and `pvc.yaml`, whose annotations
set the claim's rules (§4, "Claim settings").

- **One pod per claim.** A claim's view serves one pod. A second pod's
  NodePublish of the same claim is refused (`FailedPrecondition`, a
  `FailedMount` event: `volume <pv> is published at <target> on this node: one
  pod per volume; several pods on one volume are not built`). Use
  **`ReadWriteOncePod`**, so the scheduler itself keeps a second pod off the
  claim, and a Deployment **`strategy: Recreate`**: a RollingUpdate starts the
  new pod before the old one stops, and on a `ReadWriteOnce` claim it stalls on
  that refusal. To give another pod the same files, use a fork claim (§14).
- **Access modes.** `ReadWriteOncePod` (`SINGLE_NODE_SINGLE_WRITER`) or
  `ReadWriteOnce` (`SINGLE_NODE_WRITER`, `SINGLE_NODE_MULTI_WRITER`); a
  read-only mount of either is `SINGLE_NODE_READER_ONLY`, and its view is
  read-only. Every multi-node mode is refused: the claim stays Pending with a
  `ProvisioningFailed` event that says `multi-node access modes are not
  supported`.
- **One node.** With `WaitForFirstConsumer` (the default), the first pod is
  scheduled first, and its node creates the volume. The PV's node affinity
  then pins every later pod of the claim to that node: draining it leaves the
  pods `Pending` until its plugin returns. A node-homed volume does not move
  ([moving](runbooks/moving.md)); a remote-backed one follows its pod (§15).
- **fsGroup.** The CSIDriver's `fsGroupPolicy: File` lets the kubelet apply the
  pod's `fsGroup` through the mount. Use `fsGroupChangePolicy:
  OnRootMismatch`, so the walk happens once, not at every pod start (each chown
  is a recorded change). A view gives each new entry its caller's uid and gid,
  and a set-group-ID directory's group.
- **mountPropagation: HostToContainer.** Set it on the volume mount. When a
  host crashes, its restart stacks a new view over the dead one at the
  kubelet's target; with `HostToContainer` the container sees the new mount at
  once, without it only after the container restarts (§8). It needs no
  privilege and is allowed under `restricted`.
- **Identity.** `podInfoOnMount` gives each view its pod's name, namespace and
  uid, and every save carries them as trailers, with the node
  ([trees](trees.md#volume-identity-and-trailers)).

## 7. What each CSI call does

| Call | Does | Fails with |
|---|---|---|
| CreateVolume | Validates the parameters and capabilities; reads the claim once (its name and namespace from `--extra-create-metadata`; a claim that is gone, or whose uid the PV name does not end in, is `FailedPrecondition`) and checks its annotations (§4); reads the class's remote objects afresh and checks each, the claim's namespace against its `claimNamespaces` (§4); writes `volume.config` and the composed `rules/`; runs `agentfs --state <base>/<id>/state init --volume <name> --volume-id <id> --include <base>/<id>/volume.config` (the remotes' copies are written at the host's first start), the id the version 5 UUID of the PV name (Volume's ensure: it creates the tree volume or finds it under the same name), installs the rules as `state/history.git/info/{exclude,attributes}`, writes `csi.json` with the volume's settings, and answers the handle `<id>`, the six keys of the context (`identity`, `mirrors`, `patchRemote`, `exclude`, `attributes`, `sqlite`), and this node's topology. Idempotent for the same name, capacity and parameters. A fork class with a `dataSource` claim makes a fork claim (§14). A remote-backed class (`homeRemote`, §15): runs `agentfs init --home <remote> --volume-id <id>` in a scratch state area, with the remotes' copies in scratch beside it, both removed on every exit of the call (an error, a cancel, the plugin stopping) and, after a killed plugin, at the next plugin's start, so the volume is made (or a prefix its own id made, adopted) on the home and the node keeps nothing; answers the handle `<id>`, the identity naming the home, and the plugin's topology (`topology.agentfs.mcurcio.github.io/plugin = "true"`). On the chart's git server, or with `serverMirror`, it first makes the volume's repositories and logins there (§15). A volume on a disk of its own (§16): makes the disk's claim for this node, waits until it is bound, checks that such a disk can be used, and answers the disk topology; nothing is written to it before the first publish | `InvalidArgument` (bad parameters: a `volumeName` without `{pvName}`, an unknown key, `onDelete: delete`, `startFrom`, `workloadMounts`; a multi-node access mode, block volumes, mount flags; a content source on an ordinary class, a snapshot; a fork class whose source is remote-backed: `forks of remote-backed volumes are not built`; a class naming `profile`; a claim annotation tree volumes do not build, unknown or over the context's 4096 bytes; a fork claim with annotations), `PermissionDenied` (a claim namespace the remote's `claimNamespaces` leave out), `FailedPrecondition` (a remote refusal of §4, its kind and the [runbook](runbooks/remote-objects.md) named; a claim gone or made again; a remote-backed claim other than ReadWriteOncePod; a home that is unreachable or does not advertise `atomic`; a prefix on the home whose root names another volume id; on the chart's git server, a repository of another volume id, a refused install login, logins committed whose Secret is gone; the message gives the reason in words, and the node plugin's log has `agentfs init`'s own lines), `ResourceExhausted` (the accessibility requirements exclude this node), `AlreadyExists` (same name, other capacity or parameters; a recording-format volume in the directory), `Unavailable` (the chart's git server not answering, retried with new logins; the Kubernetes API not answering the claim's read) |
| DeleteVolume | A remote-backed volume (§15), its handle the volume's id: removes nothing on any node. A node holding its claim record (its `csi.json`, kind `remote`) logs `kept volume <id> on <remote>: ...`; one with no claim record (the volume left every node with its pod, taking its record) answers OK and logs `volume <id>: no claim record on this node; nothing removed (a remote-backed volume stays on its home, under its prefix, and one on a disk of its own on that disk)`. On the chart's git server the volume's logins are revoked there, and the node logs `kept volume <id> on agentfs-server: repository <install>/<id>.git kept, its logins revoked` (or `no repository <install>/<id>.git`). A root claim: starts the volume's host with no view and stops it, so Volume drains the volume to Released; then renames `csi.json` to `csi.retained.json` and logs `kept volume <pv> at <dir>: ...`. The directory and its history stay on the node: deleting a tree volume is not built, because no remote is sure to hold all of its history. A fork claim: ends its fork by key (§14). An unknown volume is a success. A volume on a disk of its own: keeps the disk and its claim (§16) | `FailedPrecondition` while any claim of the volume is published on this node (`volume <pv> is in use on this node (published at <target>); nothing deleted`), and for a recording-format volume (below) |
| ControllerPublish | The attach step (`attachRequired: true`), answered by the controller Deployment (`agentfs-csi --controller-only`, beside csi-attacher). No work and no publish context: a remote-backed volume is attached to any node, a node-homed volume or fork claim to the node its PV names, and so is a volume whose context a release before identity records wrote (§3). A node plugin (csi-sanity calls it there) attaches a volume on its own disk only to itself. Kubernetes attaches a ReadWriteOnce or ReadWriteOncePod volume to one node at a time. A volume on a disk of its own (§16): the disk's PV is set to `Retain`, the helper of any other node is ended and waited for, and this node's is made; `Unavailable` while the old node has the disk, asked again | `InvalidArgument` (no volume id, node id or capability; a multi-node mode), `NotFound` (a volume no context names; on a node plugin, a volume it holds asked for another node, or one it does not hold asked for itself) |
| ControllerUnpublish | Done at once, as attaching did nothing, but for a volume on a disk of its own (below). Kubernetes calls it only once the old node's kubelet has unpublished the volume, or when it detaches by force: at once from a node tainted out of service, or from a node that is not Ready once six minutes have passed since the detach was asked for; never from a Ready node that carries no such taint (§15). For a volume on a disk of its own: ends the node's helper and waits until its disk is free, for at most 50 s a call | `InvalidArgument` (no volume id) |
| NodeStage, NodeUnstage | Not offered (`Unimplemented`): the plugin does not advertise `STAGE_UNSTAGE_VOLUME`, and NodePublish opens the view | |
| NodePublish | Resolves the claim (its `csi.json`, or a static PV over a kept volume), starts the volume's host if none runs, asks it to open a view of the claim's tree at the target with the pod's context (read-only for a read-only mount), and records it in `<nodeState>/published/<handle>.json`. A remote-backed claim: on the chart's git server (home or mirror), stores the volume's writer login from the Secret the kubelet hands it; writes its `csi.json` (kind `remote`), starts the host with `--home <remote> --volume-id <id> --cache <nodeState>` and sends it `publish` with the pod, which takes the line and lays the cache out from the home before the view is opened (§15). A volume on a disk of its own (§16): finds where its disk is mounted, makes the volume there at its first publish, and starts the host on it; `Unavailable` until the disk is there | `Unavailable` (a remote-backed cache not serving yet: being laid out, or its home unreachable, redirecting or holding another volume's line; the kubelet retries; the message names the wait from the cache's phase, and the host's lines, which name the home's URL, stay in the node plugin's log), `FailedPrecondition` (an identity naming a home over a handle this node holds as a node-homed volume or fork claim, or over a volume directory no record names; on the chart's git server, no Secret, or a Secret whose username is not the writer of the claim's volume id), `FailedPrecondition` (another pod has the claim: `several pods on one volume are not built`; a recording-format volume), `AlreadyExists` (the target is published with another read-only flag; a static PV naming another volume than the directory's), `NotFound` (no volume in the directory on this node: the pod waits), `InvalidArgument` (an inline ephemeral volume; a multi-node access mode), `Aborted` (another publish or unpublish of the claim is still running on this node), `FailedPrecondition` (the volume's host speaks another host protocol version; the restarted host refused a view opened on the host before it), `PermissionDenied` (the volume's home does not admit the pod's namespace, §4), `Unavailable` (a host started for no pod mirrors to a remote the pod's namespace may not use: it stops once idle, §4) |
| NodeUnpublish | Asks the host to close the view, then detaches every agentfs mount left at the target (stale layers of crashed hosts, or a view the host no longer serves), removes the record and the target directory, and stops the host once the volume is idle (no view recorded and no open in flight). Unknown targets are a success. A remote-backed claim's host is sent `unpublish`: it closes the view and releases the line once the home holds every recorded change; until then each call answers `Aborted`, and once the cache has settled the record, the target and the claim's files are removed and the call answers OK (§15). With no host running, the cache's phase record answers | `Aborted` (another publish or unpublish of the claim is still running on this node, such as a close that waits for a held file; a remote-backed cache not settled on its home), `Unavailable` (a remote-backed host that cannot answer yet) |
| ValidateVolumeCapabilities | Confirms single-node mount capabilities; a multi-node mode is not confirmed, with the same message | `NotFound` for an unknown volume |
| NodeGetInfo | The node id and its topology: `topology.agentfs.mcurcio.github.io/node = <node>` and `topology.agentfs.mcurcio.github.io/plugin = "true"`, with `topology.agentfs.mcurcio.github.io/disk = "true"` where volumes may have disks of their own (§16), which the kubelet puts on the node as labels | |
| NodeGetCapabilities, Probe, GetPluginInfo, GetPluginCapabilities | as the spec says; the plugin offers the Controller service and volume accessibility constraints | |

Snapshots, expansion, volume stats and listing are not offered; clones only
into a fork class (§14). No CSI call pushes, fetches or lands patches itself: the
volume's host pushes on its own, and a remote-backed volume's host fetches
its home at a publish and releases its line at an unpublish ([remotes](remotes.md#homes)), and
there is no release scan and no patch landing.

**Recording-format volumes are never served.** A directory under the base path
whose state area is the recording engine's format (a volume made by an older
driver) is found by that format. NodePublish and DeleteVolume answer
`FailedPrecondition`:

```text
volume <pv> is a recording-format volume (<base>/<pv>): this driver never serves or deletes it; archive it and remove the directory by hand (docs/runbooks/moving.md)
```

and the plugin logs each such directory at start. Its pods wait in
`ContainerCreating`; its PV stays `Released` with `VolumeFailedDelete` warning
events, and kube-state-metrics' `kube_persistentvolume_status_phase` can alert
on a PV left `Released`. Once the operator has archived the directory and
removed it by hand ([moving](runbooks/moving.md)), the provisioner's next retry
of DeleteVolume succeeds.

## 8. Recovery

- **A host crashes** (`kill -9`, a bug): its pods' mounts answer `ENOTCONN`.
  The plugin starts it again with backoff (1 s, doubling to `--backoff-max`,
  30 s by default). The new host replays every published view of the volume
  whose target is still there: it stacks each view over the stale mount at the
  kubelet's target (the dead mount cannot be unmounted under a running
  container), and rebinds each view's client (same launcher, tree, label and
  access), so a fork keeps its one writer. It then reconciles: what no view
  uses any more is ended. A view's record is the kubelet's wish, which only
  NodeUnpublish ends (or a target the kubelet removed): a replayed open the
  host refuses keeps its record, its host and the node's hold. A refusal
  that can pass (a mount that failed, a stale layer, a drain, a stop, a
  cache not serving yet, a place another view holds) is tried again, 1 s
  after the first and doubling to `--backoff-max`, until it opens, the
  kubelet unpublishes it, or the host is replaced (the new host replays
  itself). The plugin logs `volume <v>: the view of <pv> at <target> (pod
  <ns>/<pod>) is not served again: <kind>: <message>; its record is kept
  and the open is tried again in <delay>` at each try, and `... is served
  again after <n> attempt(s)` at the end. Any other refusal is logged once,
  `... cannot be served again: ...; its record is kept until the kubelet's
  NodeUnpublish`, and not retried: the pod sees `ENOTCONN` until it is
  deleted ([runbook](runbooks/csi-recovery.md#a-view-not-served-after-a-restart)).
  A plugin's reconnect opens the views a running host does not serve the
  same way. Containers with `mountPropagation: HostToContainer`
  see the new mount at once; others after a container restart. The crashed
  host's git children share the volume's lease until each dies of its
  parent-death signal, so the new host may exit 75 (busy): the plugin then
  waits for the lease to be free, not a timer, and starts it again. A restart
  that cannot start otherwise (a full disk, PID pressure) is tried again with
  the same backoff while the volume has records.
- **The node plugin restarts** (a crash, an out-of-memory kill, a
  `kubectl delete`, its liveness probe, a change of its own pod's template):
  no host stops, and no pod's open file is touched. A plugin stopped by
  SIGTERM ends its connections and stops no host. The new plugin takes the
  node lock, waits for the keeper's socket (an inotify event, not a timer),
  and reconnects to every running host: it reads the views each host serves,
  opens each recorded view a host does not serve whose target is still there,
  closes each view a host serves that no record names (its NodePublish never
  answered, so the kubelet publishes it again if it still wants it), and
  reconciles. It logs `reconnected to the host of volume <handle> (generation
  <g>): <n> view(s) served` for each, then `reconciled: <n> host(s)
  reconnected, ...`. A remote-backed host is never sent `publish` again: its
  views are held until its cache serves, as at its start. Only then is the
  CSI socket bound; until it is, the kubelet's calls fail and are retried, so
  a pod that lands while no plugin runs waits (`FailedAttachVolume` or
  `FailedMount`) and starts once the plugin is back. A plugin that dies
  inside a NodePublish or NodeUnpublish leaves the host to finish the request;
  the kubelet's retry is the same request asked again, which every host
  answers as it answered the first ([host
  protocol](library/filesystem.md#the-view-host-command)).
- **The hosts pod is deleted, or its keeper dies**: every host on the node
  ends with it. A host with no view open drains and exits 0; one with views
  open ends its git children, so the volume's lease is free, and exits 3,
  leaving each view's mount stale and its client attached, as a crash does.
  The node's mounts answer `ENOTCONN` meanwhile, and a fork claim keeps its
  one writer; every change a view took is already in the volume's journal.
  The plugin sees its keeper connection end, logs `the host keeper is gone:
  every host with it; exiting to open the views again` and exits 1. Its next
  start waits for the next keeper and gives every volume with records a new
  host that replays its views, stacked over the stale mounts, as for a crashed
  host; one that exits 75 is started again once the volume's lease is free.
  The kubelet's restart backoff, at least 10 s, adds to that cut. A
  remote-backed volume's host whose record says serving serves them at
  once, whatever its home (§15): a home that is down does not keep them
  answering `ENOTCONN`. Two hosts pods that overlap on a node cut nothing:
  the new keeper waits on its lock and starts nothing meanwhile.
- **The plugin and the keeper are of different builds while both pods run
  their DaemonSets' current templates**: the image they name resolved to two
  builds (a moving tag pulled again at a restart). The plugin exits 1,
  logging `node <n>: this plugin's agentfs-csi (sha256 <12 hex>) is another
  build than the host keeper's (sha256 <12 hex>), yet both pods run their
  DaemonSets' current templates and name one image, <image>: ...`. Pin the
  image by version or digest (§4;
  [runbook](runbooks/upgrading-the-csi-driver.md#a-plugin-refuses-its-hosts-pod)).
  When the two pods name different images (one DaemonSet changed without
  the other), the exit names both images instead: apply one release to
  both DaemonSets.
- **The plugin and the keeper are of different releases** (an operator
  deleted only the plugin pod after a new release was applied): a keeper
  with no host is switched at once, since nothing on the node is in use (§9,
  "Upgrading"). A keeper with hosts is refused: the plugin drives none of
  them and exits 1, naming the fix (`the host keeper on this node runs
  release <r>, this plugin <r>: ...`). The pods' open files are untouched,
  and the node's new mounts wait
  ([runbook](runbooks/upgrading-the-csi-driver.md#a-plugin-refuses-its-hosts-pod)).
- **The node reboots**: the kubelet publishes the volumes of the pods it
  restarts; the records left from before the reboot are reconciled. A
  remote-backed volume (§15) whose node reboots without a drain is
  different where the kubelet runs graceful node shutdown: the shutdown
  terminates the pod, which starts the volume's planned move, and its
  leaving stops with the node, so the volume stays attached there. A node
  back within six minutes starts a host for the leaving cache and the move
  goes on; one down
  longer has the volume detached by force, a forced move (§15, "How long a
  planned move may wait"). Drain a node before rebooting it.
- **The node is lost**: a node-homed volume stays on its disk and its pods
  cannot run elsewhere. Moving a node-homed volume is not built: copy what
  you need out of a mount while you can ([moving](runbooks/moving.md)). A
  remote-backed volume's pod moves once the node is tainted
  `node.kubernetes.io/out-of-service`, and starts from what its home holds
  (§15, "A node's death").
- **A volume's directory is gone** (a wiped disk): NodePublish answers
  `NotFound`, and the pod waits, its events naming the node.

What a crash loses is what the tree engine says
([trees](trees.md#recording-and-durability)): every call that returned was
recorded in the journal first.

## 9. Operations

**Finding a volume.** `kubectl get pv <pv> -o yaml` names its node in
`nodeAffinity`, and its agentfs volume name in `spec.csi.volumeAttributes`.
Run commands in that node's plugin pod:

```sh
NODE_POD=$(kubectl -n agentfs-csi get pod -l app.kubernetes.io/name=agentfs-csi-node \
  --field-selector spec.nodeName=<node> -o name)
```

**The history.** `git` is in the image. The volume's history is
`<base>/<id>/state/history.git`; the root's branch is `root`, a fork's
`fork/<n>` ([trees](trees.md#what-a-commit-holds)):

```sh
kubectl -n agentfs-csi exec "$NODE_POD" -c agentfs-csi -- \
  git --git-dir /var/lib/agentfs-csi/volumes/<id>/state/history.git log root
```

**The host process.** Each volume in use has one `agentfs ... host` process in
the node's hosts pod, a child of the host keeper:

```sh
HOSTS_POD=$(kubectl -n agentfs-csi get pod -l app.kubernetes.io/name=agentfs-csi-hosts \
  --field-selector spec.nodeName=<node> -o name)
kubectl -n agentfs-csi exec "$HOSTS_POD" -c agentfs-csi-hosts -- pgrep -af ' host --launcher csi'
kubectl -n agentfs-csi exec "$NODE_POD" -c agentfs-csi -- agentfs probe <target>
```

A view at a kubelet target has the mount source `agentfs:<volume>` (`findmnt`
on the node).

**Logs.** `kubectl logs` of the node plugin's `agentfs-csi` container holds the
plugin's own lines and its `agentfs init` children's, prefixed `[init <pv>]`:
`published volume <pv> at <target>`, `unpublished volume ...`,
`[host <pv>] exited: ...; restarting in 1s`, `kept volume ...`, `reconnected
to the host of volume ...`, and what the node's switch does. The hosts pod's
`agentfs-csi-hosts` container holds the keeper's lines (`host keeper serving
<n> host(s) on <socket>`) and every host's, prefixed `[host <pv>]`, among them
one `not built: <key> (<capability>): ...` line per setting not built at each
host start. The provisioner's container, `csi-provisioner`, logs each
CreateVolume and DeleteVolume answer.

**Telemetry.** The hosts pod passes its `OTEL_*` variables on to every host,
which exports its metrics, the `agentfs.not_built` gauge per volume among
them, `agentfs.remote.dropped` for each mirror its start left out (§4,
"Remotes and credentials"), and `agentfs.host.open_files` and
`agentfs.host.quiet`, which show how often a node could switch to a new
release ([telemetry](telemetry.md)); the alerts `AgentfsNotBuilt` and
`AgentfsRemoteDropped` fire on the first two. `deploy/csi` sets
`OTEL_SDK_DISABLED=true` in both pods: point the variables at your collector
to turn it on. The plugin and the keeper export nothing themselves.

**Kept volumes.** A deleted root claim's directory stays on its node with
`csi.retained.json` beside its state. Mount it again through a static PV
(§5), or, once its history is archived (a `git bundle` of
`state/history.git`), remove `<base>/<id>` by hand.

**Upgrading.** A host's FUSE sessions cannot be handed to another process,
so a node runs one release at a time and switches to a new one only once
none of its volumes is in use. Both DaemonSets are `updateStrategy:
OnDelete`, so no controller replaces either pod by itself; applying a new
release (`kubectl apply -k deploy/csi`, `helm upgrade`) makes a node's pods
**outdated**: older than their DaemonSet's newest revision. Each node plugin
watches its node's two agentfs pods and their DaemonSets, and judges:

| State | When | What happens |
|---|---|---|
| current | both pods match their DaemonSets, or only the plugin pod is outdated while the hosts DaemonSet's controller has not yet taken its newest template (its `metadata.generation` above its `status.observedGeneration`) | nothing: a release applied to both DaemonSets may show the plugin's new revision first, and the next change judges again |
| plugin outdated | only the plugin pod is outdated (a change of its sidecars or its own flags), and the hosts DaemonSet's newest template is taken | the plugin deletes its own pod at once; the new plugin reconnects to the running hosts, cutting nothing |
| waiting | the hosts pod is outdated, and a host or an `agentfs init` runs on the node | starts are admitted as usual; the plugin logs what holds the node |
| switching | the hosts pod is outdated, and nothing holds the node | no start is admitted (`UNAVAILABLE`, which the kubelet and the provisioner retry); the plugin deletes the hosts pod, then its own pod, each with a uid precondition |

A start holds the node from its admission until it ends: a host until it
exits, an `agentfs init` until the child exits. A CSI call that changes the
node (CreateVolume, DeleteVolume, NodePublish, NodeUnpublish, and a fork's
create and end) runs to its end on the plugin even when its caller gives up
(a provisioner's timeout, a kubelet's deadline), and its hold ends with that
work; the caller's retry finds the work done. A node whose workloads never
all stop stays on its release: drain it, or
restart its workloads, to let it switch. A delete that fails returns the node
to admitting starts, and the next change judges again. Each host's
`agentfs.host.quiet` counts the moments its volume had no file open, which
shows how often a node could switch. The procedure, and what to do when a
node does not switch, are in the
[upgrade runbook](runbooks/upgrading-the-csi-driver.md). A node plugin of a release before remote-backed volumes reports no
`topology.agentfs.mcurcio.github.io/plugin` key, so its node has no such
label and no remote-backed volume's pod is scheduled there: delete every node
plugin pod after the upgrade, before creating remote-backed volumes.

## 10. Security

**RBAC inventory** (`deploy/csi/rbac.yaml`). Pods are read by the node
plugin's switch and, for volumes on disks of their own, by both sides of a
disk's move. Nothing reads snapshots through the API, and Secrets only
through each remote's own grant and as below for the chart's git server.

| Subject | Role | Resources | Verbs | Why |
|---|---|---|---|---|
| `agentfs-csi-node` (csi-provisioner in each node plugin pod) | ClusterRole `agentfs-csi-provisioner` | persistentvolumes | get, list, watch, create, patch, delete | create PVs for claims, delete them after DeleteVolume |
| | | persistentvolumeclaims | get, list, watch, update | watch claims, set annotations and finalizers |
| | | storageclasses | get, list, watch | read the parameters |
| | | events | list, watch, create, update, patch | report provisioning |
| | | csinodes, nodes | get, list, watch | `WaitForFirstConsumer` and per-node topology |
| | | volumeattachments | get, list, watch | wait for a volume's attachments to go before deleting it |
| `agentfs-csi-node` (`agentfs-csi` in each node plugin pod) | Role `agentfs-csi-node-switch` (driver namespace) | daemonsets, controllerrevisions | get, list, watch | tell whether its node's two agentfs pods are outdated |
| | | pods | get, list, watch, delete | watch its node's two agentfs pods, and delete them for the node's switch (§9) |
| `agentfs-csi-node` (`agentfs-csi`) | Role `agentfs-remote-<remote>` (driver namespace), one per remote, its owner's | secrets, `resourceNames: [agentfs-remote-<remote>]` | get, list, watch | read that one remote object by name (list and watch with the field selector `metadata.name`), §4 |
| `agentfs-csi-hosts` (the hosts pod) | none | | | its pod mounts no token |
| `agentfs-csi-attacher` (csi-attacher in the controller Deployment) | ClusterRole `agentfs-csi-attacher` | volumeattachments | get, list, watch, patch | mark this driver's VolumeAttachments attached or detached |
| | | volumeattachments/status | patch | the same, on their status |
| | | persistentvolumes | get, list, watch, patch | keep a finalizer on each attached volume's PV |
| | | csinodes | get, list, watch | the node's CSI node id |
| | Role `agentfs-csi-attacher` (driver namespace) | leases | get, watch, list, delete, update, create | leader election |
| | | events | create, patch | report the leader election |
| `agentfs-csi-attacher` (`agentfs-csi` in the controller Deployment), for disks of their own (§16) | Role `agentfs-csi-disks-controller` (`agentfs-disks`) | statefulsets | get, list, watch, create, delete | make and end helpers |
| | | pods | get, list, watch, update | see helpers, and take the finalizer off one whose node is confirmed off |
| | | persistentvolumeclaims | get | the disk's claim |
| | ClusterRole of the same name | nodes; persistentvolumes; events | get; get, update; get, create, update | whether a node is off; set a disk's PV to `Retain`; say on a claim what its volume waits for |
| | Role of the same name (driver namespace) | pods | get | its own pod, whose image the helpers run |
| `agentfs-csi-node` (`agentfs-csi`), for disks of their own | Role `agentfs-csi-disks-node` (`agentfs-disks`) | persistentvolumeclaims | get, list, watch, create, update, delete | make a disk's claim, mark it, withdraw one no disk could be made for |
| | | pods | get, list, watch, update, delete | let its own node's helpers go, or have one replaced for a fresh mount |
| | ClusterRole of the same name | csidrivers; events | get; get, create, update | whether the base class's driver attaches; what keeps a disk in use |

With the chart's git server as a home (`homeServer`), the node plugin's
`agentfs-csi` also gets Role `agentfs-csi-home` in the driver namespace:
`create` on secrets, to write each new volume's two login Secrets, and
`get` on the one Secret `agentfs-git-server-install`. It never reads a
volume's Secret:
CreateVolume asks whether one exists with a dry-run create
(`dryRun=All`, the Secret's name and annotations without its data), which
needs only `create`. The server's own account has Role
`agentfs-git-server`: `create`, `get` and `update` on its CA ConfigMap and
install Secret, used only by its `setup` init container.

The node plugin pod sets `automountServiceAccountToken: false` and mounts a
projected token only into csi-provisioner and `agentfs-csi`, whose eviction
watch lists and watches this driver's PVs and evicts a node's settled cache of
a remote-backed volume once no PV names it, and whose switch watches and
deletes its node's two agentfs pods. RBAC cannot scope a delete to a node, so
the admission policy `agentfs-node-switch`
(`deploy/csi/node-switch-admission.yaml`) admits a pod's delete by the node
plugin's account only for a pod in the driver's namespace labelled
`app.kubernetes.io/name` `agentfs-csi-node` or `agentfs-csi-hosts`, on the node
the request's pod-bound token names (`authentication.kubernetes.io/node-name`):
a compromised node plugin can delete only its own node's two agentfs pods.
In the disks' namespace it admits a delete, or a change of nothing but
metadata, of a helper on that node only: a helper of another node, whose disk
may still be written, is out of a node's reach.
The hosts pod holds no token at all: its keeper and hosts reach no API,
and read each remote from the node's copy (§4). A compromised node plugin
can read every remote object its grants name, as every node needs them. That gives `agentfs-csi` nothing
it could not already reach: its mount of the kubelet's directory holds
csi-provisioner's projected token. The controller pod mounts a token
only into csi-attacher and, where volumes may have disks of their own (§16),
into its `agentfs-csi`. The
attacher's account is not the node plugin's: it patches PVs of every node,
which the admission policy below refuses the node plugin's account. RBAC
lets it patch PVs of any driver but never create or delete one; the
attacher patches only its own finalizer on this driver's PVs. Keep the
controller's namespace, the driver's, to cluster administrators. RBAC cannot scope PVs by driver or node: the ClusterRole alone would
let a compromised node create, patch or delete **any** PV in the cluster,
other drivers' included. The admission policy `agentfs-provisioner`
(`deploy/csi/provisioner-admission.yaml`, always installed) narrows it. For
requests from the node plugin's account:

| Request | Admitted only when |
|---|---|
| create, change or delete a PV | the PV (before and after) is this driver's (`spec.csi.driver`), the token is bound to a pod on a node (`authentication.kubernetes.io/node-name`, Kubernetes 1.30 and later), and either its node affinity pins it with `topology.agentfs.mcurcio.github.io/node In [<node>]`, where `<node>` is that node, or it is a remote-backed volume's PV, which no node holds, or that of a volume on a disk of its own |
| (a remote-backed volume's PV) | its handle is a UUID, its `identity` attribute is the record's fixed form with that id and a home of kind `remote` or `server` (read by matching its text, never parsed), and it has no node affinity or one whose every term is only `topology.agentfs.mcurcio.github.io/plugin In [true]` (no `matchFields`). The policy does not tie the id to the PV's own name |
| (a PV of a volume on a disk of its own) | its `identity` is the record's fixed form with the handle as its id and home kind `disk`, and its node affinity is only `topology.agentfs.mcurcio.github.io/disk In [true]` |
| (a PV on the chart's git server, its home or its mirror) | its `nodePublishSecretRef` is `agentfs-home-<pv>` of its own name, in the driver's namespace |
| (every PV) | it names no Secret but that one: no `nodePublishSecretRef` other than `agentfs-home-<pv>` of its own name in the driver's namespace, and no controller-publish, node-stage, node-expand or controller-expand Secret, whatever its `identity` says, so the kubelet never fetches another volume's login for it |
| update a claim | its `volume.kubernetes.io/storage-provisioner` (or the beta) annotation names this driver |
| make, change or delete a claim in the disks' namespace | made: named `agentfs-disk-…`, for the token's own node, naming no PV and no data source; changed: its spec stays, and the mark that a volume was made on its disk; deleted: it has no such mark |

What is left: a compromised node can still create and delete this driver's PVs
on its own node (whose volumes it holds anyway) and change this driver's claims
anywhere. Remote-backed volumes' PVs are cluster-wide for every node's
provisioner, because every node's provisioner creates and deletes them: a
compromised node can create, change or delete **any** remote-backed PV in the
cluster, so it can delete one (its volume stays on its home, but the claim
no longer reaches it), rebind one to another claim (`claimRef`), remove its finalizers,
or create a PV for any home volume id it can name. The policy keeps that to
PVs shaped as remote-backed, so it reaches no node-homed volume or fork
claim: a node's own records win over a remote-backed handle or context
(§15). Keep the node plugin's namespace to cluster administrators.

Where volumes may have disks of their own (`disks.enabled`), more is left:

- A disk volume's PV is no node's either, so a compromised node can create,
  change or delete any of them, as it can a remote-backed one. The disk stays.
- It can edit the metadata of any disk's claim, and delete one no volume was
  made on. It cannot delete one that holds a volume, change what a claim asks
  for, or make one that names an existing disk.
- The controller's account makes pods in the disks' namespace, so whoever holds
  its token can run one there with any volume's disk mounted, though never a
  privileged one. So can anyone else who may make pods there: keep that
  namespace, which holds nothing else, to cluster administrators.
- The event `DiskStillInUse` names the processes that keep a disk, to whoever
  reads the claim's events: without them nobody could tell what to stop.

**The chart's git server as a home.** "History is never rewritten" rests on
each agentfs host's own checks on a home: every write moves `line`, leased at
the value the host last landed, so a writer that no longer holds the line
lands nothing ([remotes](remotes.md#homes)). The server adds its own, for
anyone who holds a login:

| Who | Holds | Can |
|---|---|---|
| a volume's host | the volume's writer login, from `agentfs-home-<pv>`, in a file under the node state (0600) while the volume is on the node | fetch and push its one repository, `/git/<install>/<id>.git`, as the repository's role admits |
| a patch producer | the volume's producer login, from its own Secret `agentfs-producer-<pv>`, which holds no writer login (never written on a node) | push only `inbox/<n>` of the volume, through `/inbox/<install>/<id>.git`, bounded by `server.producerMaxBytes`; the hook refuses every other ref. It can also fetch the whole repository, every ref included: the server does not filter what a producer's fetch lists |
| the node plugin | the install login, read from `agentfs-git-server-install` at each CreateVolume and DeleteVolume and never stored | ensure a repository of its install with the hashes of new logins (beside the logins it holds until a create commits them, never after), commit a repository's logins, and revoke them. It fetches and pushes nothing itself, but adding a login to a volume not yet committed, or revoking a volume's logins and ensuring its own, gives it that volume's writer login: it is as strong as every writer login of its install, and every node's plugin account can read it |
| the server's `setup` | the pod's token | create or update the CA ConfigMap and the install Secret, nothing else (admission policy `agentfs-git-server-writes`) |
| the server's `admin` | the logins' hashes, never a password | answer `ensure`, `commit` and `revoke` on a unix socket |

The server names a ref only once it is on disk. A push is answered "ok"
after its objects, and then the refs it moved, were synced (its
`reference-transaction` and `receive-report` hooks); a ref list, a fetch's, a
push's or a [ref watch](remotes.md#ref-watch)'s, is given after a sync too,
so no volume drops its copy of what a power cut on the server would take. The
kernel reports a failed write to one sync only, so the first sync that fails
closes the server until a new pod: every push is refused, every other git
request answered `503`, and no ref watch answered or repository made. At each
start of its container the server serves a repository once it has checked that
everything its refs reach is there and reads as it should; one it finds
damaged stays closed until someone acts, the others serve
([home-server.md](runbooks/home-server.md#a-damaged-repository)). A closed
server or repository is to a volume a home it cannot reach. A ref watch does
not wait for the check: it says only that a ref moved, and what the volume
then fetches or pushes does.

Every push runs the repository's `pre-receive` hook, `agentfs server-hook
pre-receive`, which judges the push whole by the login nginx passed and the
repository's role, and refuses a push with no login, a login of another
volume, and every deletion (git's `receive.denyDeletes` guards only
`refs/heads/`):

| Repository role, login | Admitted |
|---|---|
| home, writer | a changed tip only in a push that moves `line` to a value whose previous value is the old `line` and whose tips name it; collisions created only; `fenced/<hold>/*`, `diverged/*` and the published branch created or moved forward; `steps/<writer>/*` created or moved anywhere |
| plain (a server mirror), writer | the prefix's refs and the published branch, created or moved forward; `steps/<writer>/*` anywhere |
| either, producer | only `inbox/<n>`, judged by the patch queue's one judge (the one `serve-git` uses), with the verdicts read at the home's `line` |

Pushed objects are checked by git's fsck with every message id ignored but
`hasDotgit`, so a tree history's own names (a `lines/` leaf of a
`.gitattributes`) land while `.git` stays refused; the list names the git
release it was taken from, and a test fails when the image's git differs.
A volume's logins reach no other repository: a leaked login exposes one
volume. Logins are random 256-bit tokens, a writer and a producer per
volume, each a user `<id>-<kind>.<generation>`; the server keeps only their
hashes, so the Secrets are the one copy of a password, and no login crosses
the network after its create. The install login is random too, made once by
the server's setup. Rotation adds the next generation beside the old one
([home-server.md](runbooks/home-server.md#rotating-a-volumes-login)); an
install login is rotated at once
([home-server.md](runbooks/home-server.md#rotating-an-install-login)). A
chart's setup takes only the install it added itself, never one that
`install add` made for another cluster. The nodes check the server's
certificate against the CA ConfigMap; the server does not answer plain HTTP.
Admission policies hold what RBAC cannot scope: `agentfs-home-class` (a
class on the server names the two logins exactly), `agentfs-home-secrets`
(the node plugin creates only an Opaque `agentfs-home-<pv>` or
`agentfs-producer-<pv>` annotated with its repository), and the PV rules in `agentfs-provisioner` (above). The node
plugin cannot `get` those Secrets (its only reads are the remote objects
its grants name): CreateVolume learns whether a volume's writer Secret
exists by a dry-run create, never by reading it. CreateVolume is its only
Secret write, and it never changes or deletes one: the producer login an
older release kept in `agentfs-home-<pv>` stays there until an operator
removes it
([upgrading](runbooks/upgrading-the-csi-driver.md#to-the-producer-secret)). A NetworkPolicy,
`server.networkPolicy` (on by default), admits connections to the server's
pod only from the chart's node plugin and hosts pods on its HTTPS port. It holds only
where the cluster's CNI enforces NetworkPolicy (Calico, Cilium and kind's
kindnet among others; on one that does not, the logins are the only
boundary). A patch producer outside the driver's pods reaches
the server only once it is added as `server.networkPolicy.extraPeers`, and
so does another cluster or install that keeps its volumes on this server
([home-server.md](runbooks/home-server.md#adding-an-install)). Keep the
driver's namespace to cluster administrators, since its Secrets hold every
login. So each remote's release of `charts/agentfs-remote` is installed by
whoever administers that namespace, for example the cluster's
infrastructure code on a workload's behalf, never by the workload's owner:
installing one needs rights over every Secret there (a Secret `create`
cannot be limited by name, Helm's release records are Secrets there, and
ESO reads the App's key there), which read every remote's credential
([helm.md](helm.md#remotes)).

**Pod Security inventory.**

| Namespace | Pod | Level | Why |
|---|---|---|---|
| `agentfs-csi` (enforce `privileged`, warn and audit `baseline`) | hosts pod `agentfs-csi-hosts` | privileged, root, `hostPID`, no token | FUSE `mount(2)`, the workloads' real pids so views know their callers' supplementary groups, `Bidirectional` propagation into `/var/lib/kubelet`, stacking a view over a stale mount (`CAP_SYS_ADMIN`), hostPath volumes, giving new files to their callers (`CAP_CHOWN`, `CAP_FOWNER`) |
| | node plugin `agentfs-csi` | privileged, root, `hostPID` | `Bidirectional` propagation into `/var/lib/kubelet` (it makes and removes targets, and detaches views no host serves), hostPath volumes, `agentfs init` |
| | csi-provisioner, node-driver-registrar, livenessprobe | root, no capabilities, read-only root filesystem | reach the root-owned 0660 CSI socket |
| | controller `agentfs-csi --controller-only`, csi-attacher, livenessprobe | non-root (65532), no capabilities, read-only root filesystem, `RuntimeDefault` seccomp | they share a socket in an `emptyDir` and need nothing of the node |
| `agentfs-disks` (enforce `baseline`) | a helper per volume in use on a disk of its own (§16) | root, no capabilities, no token, read-only root filesystem, `RuntimeDefault` seccomp | it mounts the disk as any pod does. The namespace refuses privileged pods, so the controller's right to make pods there is not root on a node |
| workloads (e.g. `agentfs-example`, enforce `restricted`) | anything | restricted | they only mount a claim |

**The control channels.** A host takes requests only on its control socket,
`<nodeState>/run/hosts/<generation>.sock`, a listener its keeper bound and
handed to it as its standard input; the keeper takes requests only on
`<nodeState>/run/keeper.sock`. Both are under `<nodeState>/run/`, a directory
of root's with mode 0700 that is never under a mount, so only root on the
node (the two agentfs pods among it) can reach them, and nothing in a
workload's pod. No peer credential is checked beyond that.
A pod sees only its view: no state area, history, journal or credential is
reachable through the mount.

**Who can change what.**

- Operators (who can edit the `agentfs-csi` namespace and StorageClasses)
  choose in each class where its volumes' history goes: its home, mirrors
  and patch remote.
- A remote's owner (who can write its Secret `agentfs-remote-<remote>`
  and its grant in that namespace, so an administrator of the namespace,
  who can read every remote's Secret) chooses its url, its credentials and
  which namespaces' claims may use it (`claimNamespaces`, §4). The driver
  reads no Secret its owner did not grant. Through a class naming
  `{pvcNamespace}`, such as the CSI chart's shared class, the same rights
  decide every namespace's remote: whoever writes `agentfs-remote-<ns>`
  and its grant chooses where namespace `<ns>`'s history goes. Keep the
  driver's namespace with the operator; an admission policy on the
  `agentfs-remote-*` Secrets there is an option, not shipped.
- Claim authors choose a class and what its volume records: the three
  `agentfs.mcurcio.github.io/` annotations (§4), which they may change
  later, from the pod's next start. An edit can stop a file being recorded
  from then on; it never changes the history already made. Nothing in a claim names a remote, a
  credential or a setting of git's: an annotation is a rule text or a switch, never parsed
  for includes.
- Pod authors choose only a claim and their pods' names: they see no state
  area, no credentials and no settings, and cannot read or rewrite history.
- Anyone who can create pods with a hostPath, or exec into the node plugin,
  can read every volume's history and credentials on that node: keep the
  `agentfs-csi` namespace to cluster administrators.

**Restricting who uses a class.** A StorageClass is cluster-wide. A
remote's `claimNamespaces` limit which namespaces' claims reach it, at
CreateVolume and, by the pod's namespace, at each host start, a static
PV's included (§4);
a class with no remote, or a namespace to keep off a class altogether, is
limited with a ResourceQuota on
`<class>.storageclass.storage.k8s.io/persistentvolumeclaims` (for example `0`
where agentfs volumes are not allowed).

## 11. Where volumes live

Each node keeps its volumes under its own `--base-path`, on its own disk.

- **Any local directory.** The chart's `basePath.path` is a hostPath on every
  node. Prefer a disk of its own: sizes are not enforced, and a full disk makes
  the kubelet evict every pod on the node.
- **No network filesystem.** `agentfs-csi` refuses a base path on NFS (any
  version), SMB, CephFS, GlusterFS, Lustre, GPFS or AFS before it serves
  anything, naming the filesystem type.
- **A node-homed volume never moves.** Moving it to another node is not
  built, and a claim on a class with `startFrom` is refused. A remote-backed
  volume lives on its home and follows its pod (§15), and a volume on a disk
  of its own moves with that disk (§16). Copying a volume's files
  into a new claim on another node is a manual procedure, and the history does
  not continue ([moving](runbooks/moving.md)).

## 12. Limitations

- One node per node-homed volume, for good; every multi-node access mode is
  refused. Remote-backed volumes have the limits of §15.
- One pod per claim. A second pod on the same claim is refused (`several pods
  on one volume are not built`); a fork claim serves one pod for that pod's
  life (§14). A RollingUpdate on a `ReadWriteOnce` claim stalls on the refusal:
  use `ReadWriteOncePod` and `strategy: Recreate`.
- Not built, and refused: deleting a volume (`onDelete: delete`), `startFrom`,
  `workloadMounts`, unlinked forks, landing approvals and forks of forks.
- Not built, logged and gauged as not built at each host start: alarms for
  pushes (failures are stderr lines), push limits, patch
  approvals (`agentfs.patchAccept` other than `cleanMerge`) and LFS.
- Kept volumes use disk until an operator removes them by hand.
- Draining a node leaves the pods of its node-homed volumes `Pending` until
  its plugin returns; the pod of a remote-backed volume (§15), or of one on
  a disk of its own (§16), moves.
  A fork claim's pod needs affinity to its source's pod (§14).
- No capacity enforcement, snapshots or expansion.
- A volume moves only through its home (§15) or with a disk of its own
  (§16). For any other volume the attach step only orders its nodes.
- A volume whose clients another launcher attached (an operator's
  `agentfs mount` of the volume that crashed, launcher `cli`) cannot be
  released by the driver: its host's drain ends only launcher `csi`'s
  clients. DeleteVolume, and a NodeUnpublish that stops the volume's last
  view, wait on that host until the CO's deadline; the host logs
  `tree DrainBlocked` with the clients it waits for
  ([runbook](runbooks/csi-recovery.md#a-host-never-exits)).
- A node plugin's restart cuts nothing, but a host's crash cuts its volume's
  mounts, and the hosts pod's loss cuts every mount on its node, until new
  hosts have opened them again (seconds, plus the plugin's restart backoff
  after the hosts pod's loss); containers without `HostToContainer`
  propagation need a restart to see the new mount.
- A new release reaches a node only once none of its volumes is in use: a
  busy node keeps its release until it is drained or its workloads restart
  (§9). Handing a live FUSE session to a new host, and running hosts of
  another release than the plugin, are not built.
- One more always-on privileged pod per node, the hosts pod, with no resource
  limit by default. The chart's `hosts.resources` sets one for every host of
  the node together: it keeps a runaway host from starving the node, and its
  out-of-memory kill stops every host of the node at once.
- No inline ephemeral volumes: a pod author would choose the parameters.
- Recording-format volumes made by an older driver are never served
  ([moving](runbooks/moving.md)).
- With `classAdmission.enabled` off, a class with `Retain` never calls
  DeleteVolume: its PVs stay `Released` for ever and fork claims never end.

## 13. How it is tested

- **Unit and integration tests** (`cargo nextest run -p agentfs-csi`): parameters
  (static PV attributes and every refusal), layout, records, the host client
  and the supervisor with fake hosts and mounter (one pod per claim,
  restarts with backoff and views replayed, a plugin's reconnect opening only
  the views a host does not serve and closing the ones no record names, a
  shutdown that stops no host, every host request repeated after a dropped
  connection answered as the first); the host keeper with real children
  (`tests/keeper.rs`: one connection at a time, its hello listing hosts started
  earlier, exits reported with their generation and last lines, a keeper of
  another release refused, a plugin that waits for its keeper and learns its
  loss); the node's switch over every order of its events (`node_switch`);
  remote objects (`remotes`: names, `claimNamespaces`, data keys, every
  config refusal, a copy laid out and replaced with its modes, a 404 and a
  403 from the API), the remote refusals at CreateVolume (`tests/grpc.rs`),
  and a host start writing the copy first, a watch carrying a rotation and
  a delete, a 403 keeping the copy, a mirror refused at a start never
  refusing it, a home with no copy refusing it, and CreateVolume's scratch
  area removed after an early error and a stopped task and swept at a
  plugin's start (`tests/supervisor.rs`).
- **The real binary** (`crates/agentfs-cli/tests/csi_trees.rs`): the Controller and
  Node services over a gRPC socket with real `agentfs init` and `agentfs host`
  children. Without root: CreateVolume makes a tree volume with the templated
  name, its claim's settings in its context and its rules
  installed (the SQLite lines first); a static PV of a release with named
  profiles rebinds its volume (with FUSE); DeleteVolume drains it
  through a host and keeps it; a recording-format volume is refused. With root
  and FUSE (run by `ci/fuse-tests.sh`): NodePublish mounts a view at the target,
  a write is committed with the pod's trailers, a second pod is refused, a
  killed host comes back with the view live, NodeUnpublish leaves nothing
  behind.
- **csi-sanity** (`ci/csi-sanity.sh`, the `csi-sanity` job of the ci workflow):
  csi-test against `agentfs-csi` with real `agentfs init` and `agentfs host`
  children and FUSE views, then no agentfs mount, published record or host left
  behind, and every deleted volume kept. Its class names no remote:
  outside a cluster the driver reads no remote object.
- **kind** (`ci/e2e-csi.sh`, the `e2e-csi` job of the image workflow, and
  against the chart in the helm workflow): the controller Ready, each of
  its pods' livenessprobe answering and its disruption budget, the
  CSIDriver requiring attachment, the RBAC inventory with `kubectl
  auth can-i` (the node plugin's and the attacher's accounts), the node
  plugin's `agentfs-csi` holding its token and the controller's none, the writer's volume attached to its node, the node's topology
  label and the PV's node affinity, the class and provisioner admission
  policies, a restricted writer whose `/data` is a view (source
  `agentfs:<volume>`) of its volume's one host, its files in the history with
  its pod's trailers, the claim's annotations in its PV's context, its
  `*.log` not recorded, an edit, addition or removal of the annotations
  refused, the class's mirror logged `(alarms)` and the git
  server given the volume's prefix root at its root commit and no other
  ref, a second pod refused, `kill -9` of the host recovered with a new write
  recorded, a deletion of the node plugin pod that keeps the host (the same
  pid, the reconnect line, a write that lands), a deletion of the hosts pod
  recovered with a new host and a new write recorded, the refusals
  of inline volumes, `ReadWriteMany`, `onDelete: delete` and `startFrom`, and
  teardown: no view and no host left, the PV deleted and the directory kept
  with its history.
- **Plugin restarts on kind** (`ci/e2e-csi-plugin-restart.sh`, its own job
  of the image workflow): a writer holds one file open and appends a numbered
  line with fsync every 100 ms through a deletion of the plugin pod, a `kill
  -9` of `agentfs-csi`, a roll of the plugin onto a re-tagged image, and a
  second pod that lands while no plugin runs on the node. It passes when the
  writer saw no error, every line it confirmed is in the volume's history,
  the second pod runs, the host kept its pid, each new plugin logged one
  reconnect line and none opened a view again.
- **The switch on kind** (`ci/e2e-csi-upgrade.sh`, its own job of the image
  workflow): the admission policy admitting a delete of the node's own hosts
  pod with the plugin's token and refusing one on another node; a change of
  the plugin's sidecar alone rolling only the plugin pod; both DaemonSets set
  to a new image while a writer appends, both pods staying on the old release
  meanwhile; the writer's restart letting the node switch, its new host
  started by the new keeper. It passes when no writer saw an error, every
  confirmed line is in history, and no event or log names `ENOTCONN`.
- **Fork claims on kind** (`ci/e2e-csi-forks.sh`, the `e2e-csi-forks` job of
  the image workflow): a fork claim of a source claim in use, served in the
  source's volume (its own directory holds only `csi.json`); the fork pod's
  write landing in the source with the fork pod's trailer, seen by the source's
  pod; a SQLite database the fork pod writes landing whole (a database
  group: the source's pod reads the fork's bytes, and the database restored
  from the source's history passes `integrity_check`); the class admission
  policy; `link: unlinked` and `landing: approval`
  refused; the git server holding the source volume's prefix root at its
  root commit; deleting the fork claim ending the fork while the source keeps
  its files.
- **The f8 workflow, on kind:** `ci/e2e-csi-move.sh` (two workers: a volume
  recorded on its node only, a `startFrom` class refused, the deleted claim's
  directory kept with its history); `ci/e2e-chart-server.sh` (the chart's git
  server as a home: a repository and random logins per claim, one volume's
  login refused on another's repository, the hook refusing a root moved
  without `line`, a deletion and a writer's inbox ref, a move whose cache
  stays settled on the old node, a deleted claim's logins revoked and its
  cache evicted, the kept volume attached again through a static PV, stale
  ref locks cleared at the server's restart, a damaged repository kept
  closed until it is repaired and a server whose disk lost a write closed to
  all, a writer's rotation finishing
  only once the restarted pod serves with the new generation, a producer's
  patch landing through `/inbox`, many blobs past the producer's bound in
  one writer's stage, the shared class mirroring a claim to its namespace's
  remote and refusing a namespace with no remote until one is installed,
  each namespace's volume kept out of the other's repository, and the
  NetworkPolicy); `ci/e2e-csi-fork-of-fork.sh`
  (a fork claim of a fork claim refused with `forks of forks are not built`,
  while the first fork keeps landing in its source); `ci/e2e-csi-disk.sh`
  (a volume on a disk of its own, once with no remote and once with two that
  accept every connection and never answer, on two workers and the test
  driver `ci/disk-driver`, which records any disk two filesystems use at
  once: a pod that appends and fsyncs until it is killed loses no line over
  two drains and its host's SIGKILL; a drain with the kubelet restarted
  between its two unmounts leaves nothing mounted; the disk stays with its
  node while another container has the pod's view, or a file of the disk,
  open, and an event names it; with the silent remotes, a host killed while it
  waits for one leaves no call behind, the drain after it takes at most two
  minutes, and no login is on the disk or stays on the node it left; the
  policies' refusals; a deleted claim's disk kept);
  `ci/e2e-csi-disk-faults.sh` (the same pod and driver, no remote: storage that
  hangs for 40 seconds, then storage that fails for a minute, with the pod
  writing on from the same mount or from a fresh one; a node whose
  kubelet is stopped while its pod writes and is deleted by force, the disk
  staying its own for longer than Kubernetes waits before it detaches one; that node without power, its unwritten pages lost, the pod on the other
  node with every fsynced line once it is tainted out of service; the node
  back. A node with its whole network cut, and storage that loses its own power under a node that goes on writing, are
  not tested); `ci/e2e-csi-remotes.sh`
  (remote objects, each a release of `charts/agentfs-remote`: one added
  after the install serving a new claim, its copy 0700 with 0600 files; a
  credential rotated by the chart's upgrade reaching the next push after a
  push refused with the old one, with no restart; a removed mirror
  never stopping recording: its copy removed, the running pod writing on
  with a new `PushFailed` line, a new pod on the claim mounting on a host
  started without the mirror (the plugin's line naming `missing`), and
  what was recorded meanwhile pushed once the chart makes the object again; `agentfs-server` and `Bad_Name` refused; a claim from a
  namespace outside `claimNamespaces` refused; a remote whose grant was
  deleted refused, `not-granted`, and its claim bound once the chart makes
  the grant again; then, on a running External Secrets Operator, a plain
  release upgraded to the chart's GitHub App token serving the next write,
  a token rotated at a fake GitHub API reaching the next push with no
  restart, and an uninstall that keeps the grant, so a new host start reads
  the remote gone, removes the node's copy and leaves the mirror out as
  `missing`; and one claim's files branch: of two claims on one remote, the
  named one's files on the branch, a merge there live in its running pod, and
  no more published by its next pod once the object gives no branch);
  `ci/e2e-csi-home.sh` (a
  remote-backed volume whose home is the runner's git server: its PV with no
  node affinity, files and a SQLite database written on one worker, a plain
  `kubectl drain` of the whole worker (every pod on it evicted, a controller
  pod there included) with nothing else cordoned and the home cut off: the drain
  waits, the replacement is scheduled on the other worker and waits on the
  attach step (a `FailedAttachVolume` event) with no host started there, the home's
  volume row holds no release; the home back: the drain ends once the home
  holds everything and the worker's directory is gone, the volume attached
  to the other worker alone, the new pod's `VolumeStaged` descending from
  the old pod's `VolumeReleased` with no fenced start, the pod on the other
  worker reading the files and the database passing `integrity_check`, the
  home's root one line whose saves carry both nodes,
  the claim's files branch on the class's mirror: a commit there live in the
  running pod, one made while the home was cut off live in the pod on the
  other worker, and that pod's save shown,
  the host killed and its cache served again, staged once, a fork claim of
  it refused on the worker that holds nothing of it, and the claim deleted:
  its PV gone, no worker holding its directory, its prefix still on the
  server). The drained worker holds a controller pod when the scheduler
  spread the two replicas there, which their anti-affinity prefers but does
  not force; `ci/e2e-csi-node-death.sh` (a remote-backed volume's node death:
  one worker's kubelet stopped while its pod writes, the node tainted
  `out-of-service`, the pod laid out and served on the other worker, the
  stopped worker's pushes landing only as saves under `fenced/<its pod
  uid>/`, and that worker back: its tail saved, its cache removed). The node-death
  job stops and starts the worker's kubelet; it never restarts that worker's
  node plugin or its host, and never powers the worker off: a host started
  again over a dead node's cache is tested only below kind.
- **The attach step, below kind:** `attach`'s unit tests and the gRPC tests
  (`controller_publish_attaches_a_volume_to_its_nodes`, the controller-only
  server), and csi-sanity's ControllerPublish cases and volume lifecycle.
  That Kubernetes holds a second node until the first has unpublished is
  read in its attach-detach controller's source (the multi-attach check and
  the wait for the node's `volumesInUse`) and shown on kind by
  `ci/e2e-csi-home.sh`.
- **Remote-backed volumes, below kind:** the supervisor's tests
  (`crates/agentfs-csi/tests/supervisor.rs`: NodePublish opening the view
  once the host serves, NodeUnpublish's answers mapped from the host's,
  with no host the phase record answering, a host restarted until its
  cache settles, a host per unsettled cache at plugin start, the replay
  never sending `publish` and the shutdown never sending `unpublish`); the
  gRPC tests (any mode but ReadWriteOncePod refused, the id in the context
  and the plugin's topology, every handle the volume's id, a retried create
  keeping its id, a home that publishes a branch refused, a fork
  of a remote-backed claim refused, a claim record winning over a
  remote-backed context, another volume's Secret refused at NodePublish);
  the create on the chart's git server (`controller`'s unit tests: a
  finished create not redone, a retry after a failed `init` making new
  logins, the Secret the last write, a server mirror a plain repository,
  and two creates of one claim on two nodes against the real admin service
  leaving the server holding the Secret's logins and only them);
  the server's hook through the real `agentfs` (`crates/agentfs-cli/tests/server_hook.rs`)
  and its admission by role (`agentfs-replication`'s and `agentfs-patches`'
  `admit` tests); the eviction watch (`evict`'s unit tests); the host of a cache in the service
  (`crates/agentfs-service/tests/home_host.rs`: one volume from publish to
  removal, a stale writer refused under a paused push and fenced, a lost
  reply judged landed, a restart resuming its pending write, a fenced
  unpublish waiting for its save, a publish while leaving waiting, the
  followers seeing only landed values, a live fork holding the release, a
  home that was away asked soon and one that refuses on the schedule); the phase machine over every pair
  (`agentfs-volume`'s `phase` tests); `agentfs host --home` against a local
  bare home (`crates/agentfs-cli/tests/launcher_host.rs`: from publish to
  removal, end of input never releasing the line, an `open` waiting until
  the cache serves, a node-homed host refusing `publish`); the plugin and
  the real host on a local bare home, as root with FUSE
  (`crates/agentfs-cli/tests/csi_trees.rs`, run by `ci/fuse-tests.sh`:
  NodePublish `UNAVAILABLE` then OK with a live view, a write reaching the
  home, NodeUnpublish `ABORTED` then OK, the line released, nothing of the
  claim left on the node and its cache kept, settled); Rule L on real
  git (`agentfs-replication`'s `lease` tests and `agentfs-transport`'s home
  tests, on `agentfs-test-home`); the home protocol's model
  (`agentfs-model`'s `home`); and the model's traces replayed on real
  hosts of a cache against a real home, each push held at a front so a
  lost reply is a real one, the real side agreeing with the model after
  every step (`agentfs-conformance`'s `home`: every regression seed and
  the model's scenarios; `crates/agentfs-model/VERIFYING.md`, "The home
  traces replayed on the service").
- **Hermes** (`ci/e2e-hermes-kind.sh csi`, the hermes workflow): upstream
  Hermes on a claim of the driver whose annotations are Hermes' rules, its
  class's mirror logged as mirrored and its patch remote built, and a pod restart onto a new host that reads what
  Hermes wrote.
- **NFS**: the unit tests of `agentfs_os::shared_fs` check that a base path
  on a network filesystem is recognised from the mount table and refused,
  naming the type.
- **A home on GitHub**: run by hand on kind against a private repository, not
  in CI (§15, "A home on GitHub").
- **Not tested**: a base path on a real NFS export, Talos and other hardened
  node images, node reboots, an upgrade from a release before the hosts pod
  or with named profiles across several nodes,
  the moving runbook as written, and homes on GitLab or Gitea.

## 14. Forks

A **fork claim** gives a second pod its own fork of a volume, whose saves land
in the source automatically ([trees](trees.md#forks-keys-end-and-the-drop)).
It is a claim whose `dataSource` is the source's claim, on a **fork class**: a
StorageClass with `fork: "true"` and reclaim policy `Delete`
([example](../deploy/csi/example/fork-storageclass.yaml)).

```yaml
apiVersion: v1
kind: PersistentVolumeClaim
metadata: { name: tool-call, namespace: agents }
spec:
  storageClassName: agentfs-fork
  dataSource: { kind: PersistentVolumeClaim, name: workspace }
  accessModes: [ReadWriteOncePod]
  resources: { requests: { storage: 1Gi } }
```

- **Parameters.** `fork: "true"`, and `landing`: `automatic` (the default) or
  `approval`, which Trees refuses (`landing approvals are not built`). `link:
  unlinked` and `remotes` are refused (`unlinked forks are not built`). A fork
  class refuses `volumeName`, `onDelete`, `startFrom`, `branch`,
  `workloadMounts`, `homeRemote`, `mirrors`, `patchRemote` and
  `serverMirror`, and `profile` naming it: a fork claim has its source's
  volume and settings. A fork claim with `agentfs.mcurcio.github.io/`
  annotations is refused (`a fork claim records with its source's rules`).
- **Create, on the source's node.** CreateVolume makes an in-volume fork of the
  source's root, owned by Trees under the fork claim's PV name as its key, at
  that point in time. The fork claim's own directory holds only `csi.json`.
  The source must be on the node the fork claim's pod is scheduled to: give
  that pod affinity to its source's pod. Its untracked area starts as a copy of
  the source's ([trees](trees.md#rules-and-the-untracked-area)). Kubernetes'
  documentation says a clone's source claim must not be in use; the
  external-provisioner this driver pins checks only that it is bound, not being
  deleted and of the same driver, and the kind job clones a claim a running pod
  writes to.
- **Served beside its source.** The source volume's host serves the fork's
  view, beside the source's pod, in one process. Each save of the fork pod
  carries that pod's trailers and lands in the source automatically, so the
  source's pod sees it.
- **One pod, for that pod's life.** The fork pod's view is the fork's one
  writer. A restarted host rebinds it, so a host crash or a node plugin
  restart keeps it (§8). Once that
  writer detaches (its pod ended), a new pod of the same fork claim is refused:
  the fork `has had its writer`.
- **Delete.** Deleting the fork claim (a pod-scoped ephemeral claim goes with
  its pod) calls DeleteVolume, which ends the fork by key; it drops once its
  last save has landed. Its directory goes with it.
- **Forks of forks** are refused: a fork claim whose `dataSource` is another
  fork claim gets `forks of forks are not built`.
- **Admission.** The class admission policy (`deploy/csi/class-admission.yaml`)
  refuses any StorageClass of this driver, a fork class too, whose reclaim
  policy is not `Delete`: with `Retain`, deleting a claim would never call
  DeleteVolume, and the fork would never end.

## 15. Remote-backed volumes

A class with `homeRemote: <remote>` makes **remote-backed volumes**: the
volume's history lives on that remote, its **home**, and a
node holds only a **cache**, a state area laid out from the home wherever the
pod lands. The PV names no node, only the plugin's topology key
(`topology.agentfs.mcurcio.github.io/plugin`), so the pod may be scheduled
on any node running agentfs, and a drain moves it. `deploy/csi/example/home-storageclass.yaml` is an example.

```
   pod P1                                    pod P2, after a drain
     │ view                                    │ view
 ┌───▼──────────── node A ┐            ┌───────▼──────────── node B ┐
 │ host, cache serving    │            │ host: Publish takes the    │
 │ P1; stages its records │            │ line, lays the cache out,  │
 └──────┬─────────────────┘            └──────▲─────────────┬───────┘
 1 Unpublish: release the     3 take, fetch   │             │ 4 stage lands:
   line; 2 cache kept, settled  its tips      │             ▼   serve
 ┌──────────────────────────────────────────────────────────────────┐
 │ HOME: any git remote whose receive-pack advertises `atomic`      │
 │ refs/agentfs/<volume>/v0/{line, root, rows/*, ...}, notes        │
 └──────────────────────────────────────────────────────────────────┘
```

**The home.** Any remote whose `git receive-pack` advertises `atomic`, which
git does unless `receive.advertiseAtomic` is false, over HTTPS, SSH or a
path; the chart's git server qualifies (below). One ref coordinates the nodes:
`line`, which every write to the home moves, leased, naming the pod that
holds it and the volume's tips. Each write is one atomic push of the carried
refs that changed and a new `line`, run by the `git` program
([remotes](remotes.md#homes)); the class's `mirrors` stay mirrors,
fed only what the line holds.

**Untracked files stay behind.** The home holds only history. A path the
claim excludes, marks `-agentfs`, or a database with `sqlite: "false"` (§4)
is in the untracked area of the node that served the pod: after a drain or
any move, the new node's cache does not have it.

**The chart's git server.** A class with `homeRemote: agentfs-server` homes
each volume in a repository of its own, `<install>/<id>.git`, on the
server `homeServer` names (the chart's own by default), with logins of its
own ([helm](helm.md#the-git-server)). The repository's role is `home`: its
`pre-receive` hook admits a writer's tip only with the `line` that names it
(§10). CreateVolume:

1. takes the volume's start lock on this node, held to the last step;
2. asks whether the Secret `agentfs-home-<pv>` exists, with a dry-run
   create; one that exists is a create that finished: it seals the
   repository's logins (`/admin/v1/commit` naming none, below) and answers
   OK, with nothing made;
3. makes the volume's two logins, random: a writer, `<id>-writer.<n>`, and a
   producer, `<id>-producer.<n>`, of generation 1;
4. asks the server, over HTTPS with the install login csi-provisioner hands
   it from `agentfs-git-server-install`, to ensure the repository with the
   new logins' hashes (`/admin/v1/ensure`): a new one is made empty, naming
   the volume's id and its role in its config, and the hashes are added
   beside any logins it holds. A generation the server holds with another
   hash (another attempt's, `LoginMismatch`) is passed over: the create
   makes new logins of the next generation and asks again;
5. runs `agentfs init --home agentfs-server --volume-id <id>` with the
   writer login, as for any home;
6. creates the Secret `agentfs-producer-<pv>` with the producer login
   (`username` and `password`), annotated with its repository. One that
   exists is an earlier attempt's, whose producer login the server holds:
   it is kept;
7. creates the Secret `agentfs-home-<pv>` with the writer login alone
   (`username` and `password`), annotated with its repository: the
   create's last write to the Kubernetes API;
8. commits the Secrets' logins on the server (`/admin/v1/commit`): both,
   when step 6 made the producer Secret; otherwise the writer's alone, with
   `keep: ["producer"]`. The server removes every other login, but every
   login of a kind the commit keeps, and from then on adds none
   (`Committed`, 409) until a revoke. A seal (a commit naming none) also
   stops the adds, but removes nothing, so this commit removes the others
   even when another create's seal came first.

A server of a release before `keep` refuses a commit that carries it
(400, so the create fails and is retried) rather than removing the
producer Secret's login: upgrade the server first
([upgrading](runbooks/upgrading-the-csi-driver.md#to-the-producer-secret)).
Two creates can split the Secrets, one making the producer's and the
other the writer's: the writer's maker finds the producer Secret made, so
its commit keeps every producer login, the other create's among them, and
the other create finds the writer's Secret and seals. Its own producer
login, which no Secret holds, is left on the server like any leftover
below.

The server, not a lock, keeps the Secrets and the server in step, and no
Secret is read. The start lock is the node's own, so two node plugins can
run one claim's create at once (a claim rescheduled while a cancelled
create still runs). Until a commit the server only adds, so whichever
create's Secret the Kubernetes API makes (it creates a name once), the
server holds its logins; that create's commit removes the others. A create
whose Secret another create made first answers OK and seals, as does one
whose ensure finds the logins committed while the Secret exists. A retry
after a failure before the Secret (a server not ready, a failed `init`, a
crash) starts again at step 2 with new logins, of the next generation; the
failed attempt's are removed at the commit. A create that stops between
the Secret and its commit leaves them: a crash, a Secret create the API
applied whose answer was lost, or a commit that failed on one of a
volume's two repositories (a server home and a server mirror). The retry
finds the Secret and seals, removing nothing. They are logins whose passwords no one holds, listed by `admin
list`, and a rotation removes them
([home-server.md](runbooks/home-server.md#a-creates-leftover-logins)). A
repository whose id is another volume's is refused (`FailedPrecondition`),
as are a wrong or old install login, a path of another install, and logins
committed whose Secret is gone. An unreachable server, or a fault on its
side (HTTP 500), is `Unavailable`, and retried. At NodePublish the kubelet hands
the driver the volume's writer Secret: the driver refuses one whose `username` is
not the writer of the claim's volume id, stores the writer login under the
node state (0600), and names it, with the server's URL and CA, in a
settings file each host of the volume includes before its own settings. The
producer login is never written on a node, and NodePublish writes no
Secret: CreateVolume is the driver's only Secret write. A volume a release
before the producer Secret made keeps its producer login in
`agentfs-home-<pv>` (`producerUsername` and `producerPassword`) until an
operator gives it `agentfs-producer-<pv>` and removes the old keys, by the
upgrade runbook's commands
([upgrading](runbooks/upgrading-the-csi-driver.md#to-the-producer-secret)). Both files go with the claim's
record once its cache leaves the node.

**Patches on the server.** A class that names no `patchRemote` takes the
home as its volumes' patch remote ([configuration](configuration.md#tree-volumes-the-operator-settings-file),
`agentfs.patchRemote`): the patch queue reads `inbox/*` from the home while
it lays the cache out, and its verdicts move with the stage. A producer
pushes a patch with the producer login from the volume's producer Secret,
`agentfs-producer-<pv>` in the driver's namespace, to
`https://<server>/inbox/<install>/<id>.git`, the inbox's own location: a
push there may only add `inbox/<n>`, judged as `serve-git` judges one
([patches](patches.md)), and is bounded by `server.producerMaxBytes`. A claim is seeded from data that already exists the same way: a Job
that mounts the data runs `agentfs patch submit --dir` against that inbox
with the producer login and the claim's rules, and the volume's next start
lands it as one change ([a patch from a directory](patches.md#a-patch-from-a-directory));
`server.producerMaxBytes` must hold the seed's packed size. A producer's
account is given its one volume's login with a Role in the driver's
namespace granting `get` on `agentfs-producer-<pv>` by `resourceNames`
(and on the CA ConfigMap `agentfs-git-server-ca`): it reads no writer
login, since the writer's is only in `agentfs-home-<pv>`. A Secret cannot
be limited by key in Kubernetes, which is why the two logins are two
Secrets.

**A mirror on the server.** A class with `serverMirror: "true"` (and a home
that is not the server: a node or a defined remote) gives each claim a
plain repository on the server, `<install>/<id>.git`, made by CreateVolume
as above with logins of its own and nothing in it. NodePublish stores the
volume's writer login from its Secret, and each start of the volume's host
then defines the repository as the remote `agentfs-server`, a mirror with
no published branch, fed like any mirror
([remotes](remotes.md#tree-volumes)). A start before the login is on the
node (CreateVolume's `agentfs init`, or DeleteVolume's release of a claim
never published there) runs without it and logs `its server mirror ... is
not fed by this start`. `patchRemote: agentfs-server` reads the volume's
patches from it. Its hook admits the prefix's refs created or moved
forward. The class carries the same four secret parameters (§5).

Deleting a claim revokes its logins on the server, which uncommits them,
and keeps the repository and its two Secrets.
**A recreated claim** gets a new PV, so a new volume: it never reaches the
old history by itself. To attach a kept volume, follow
[home-server.md](runbooks/home-server.md#attaching-a-kept-volume). Two
installs may share one server: each names its repositories under its own
install, and one's login reaches nothing of the other's.

**Create.** CreateVolume runs `agentfs init --home <remote>` in a scratch
state area under the node state, which it removes after: the volume's tips
and its first `line` reach the home in one atomic push, every ref expected
absent, the volume's id the version 5 UUID of the PV name (`--volume-id`).
The node keeps nothing. A retry on any node computes the
same id, finds the prefix and adopts it; a prefix whose line names another
id is another volume's, and the create is refused (`FailedPrecondition`).
It answers the volume's identity in the context (its name, its id and its
home, [configuration](configuration.md#the-csi-driver-agentfs-csi)), which
every node call reads through one parser, and the plugin's topology, so the scheduler puts the pod only on a node
whose kubelet has the plugin's label: one where the plugin has registered.
Nothing here removes that label when the plugin leaves a node (untested
whether the kubelet does): remove it by hand from a node that no longer runs
the plugin. The PV's handle, its CSI volume id, is
the volume's id, as for every volume; its identity says it is remote-backed.
Only ReadWriteOncePod is
accepted; an unreachable home and one that does not advertise
`atomic` are `FailedPrecondition`. A fork class of a remote-backed source is
refused on every node, `InvalidArgument` (`forks of remote-backed volumes
are not built`): a fork claim pins its pod to its source's node, and a live
fork view would hold the source's planned stop. A static PV of a
remote-backed volume carries the same handle and identity, and the
admission policy admits no other shape from a node.

**One PV per volume.** Give each remote-backed volume one PV. Two PVs of
one volume carry one handle and are two claims on one cache. The driver
does not refuse the second PV: the node plugin watches PVs only to evict
settled caches. Where the two pods land decides what follows; `line` never
has two movers:

- **On one node**, both share one cache and one host. The second pod's
  NodePublish is refused while the first's view is published (`volume <id>
  is published at <target> on this node: one pod per volume`,
  `FailedPrecondition`), so it waits in `ContainerCreating` until the first
  pod is gone and its cache has left; it then takes the line as the next
  pod of the volume, with every change of the first.
- **On two nodes**, each PV is attached on its own, so the second pod takes
  the line from the first, whose writes then land only as saves under
  `fenced/<its hold>/`.

**A published branch belongs to one volume.** Every volume of a class
shares its home and its mirrors, so a remote object that set
`agentfsRootBranch` would have every volume push that one branch. A
remote object naming it is refused (`bad-definition`, and the chart
refuses to render one). A [files branch](branches.md) belongs to one volume
too, so the object names its claim (§4, "A claim's files branch").

**The cache and its phase.** A node's cache of the volume is under the
node state: `<nodeState>/caches/<id>/` holds its phase record,
`phase.json`, its state area, `state/`, and a kept repository per remote,
`remotes/<name>.git`, which holds only line commits and borrows the state
area's objects; `<nodeState>/locks/<id>` is its
lock, so one host or one eviction at a time holds it. The record's one writer is that host,
and the Volume domain's phase machine judges every step:

| Phase | Means | NodeUnpublish answers |
|---|---|---|
| `laying_out` | the line taken for the pod (or being taken), the cache being laid out | `ABORTED` once a take has landed or is pending, else OK |
| `serving` | the cache's stage landed on the line; the view is served | `ABORTED` until `settled` |
| `leaving` | unpublished with no write pending (an Unpublish while a take or stage is pending answers `ABORTED` and the cache stays where it is): the views closed, the release not landed yet | `ABORTED` until `settled` |
| `fenced` | another pod took the line; what the line lacks is saved under `fenced/<hold>/` | `ABORTED` until the view is closed and every recorded change saved |
| `settled` | the cache holds nothing the home lacks; kept on the node until its volume is gone | OK |
| `removing`, or no record | the cache is going, or gone | OK |

**Publish.** NodePublish writes the claim's `csi.json` (kind `remote`, with
the home and id), starts the volume's host if none runs (`agentfs host
--home <remote> --volume-id <id> --cache <nodeState>`, with the claim's
rule files), and sends it `publish` with the pod. The host takes the line
for the pod's uid, fetches the take's tips with their full history, lays the
cache out, records `VolumeStaged` for the pod, runs the patch queue, and
serves once that stage lands on the line (the owner, 2026-12-08: "Q1.
Wait"). Until then NodePublish answers `UNAVAILABLE`, naming the wait (`its
host takes its line and lays its cache out from its home`), and the
kubelet's retry finds it serving; then the view is opened at the target.
The host prints `tree HomePublished`, `tree HomeLanded: <volume>: the home
<remote>'s line is take at <value>`, `tree CacheLaidOut: <volume>: at
<value> of the home <remote>` and `tree HomeLanded: ... stage at <value>`
on the way. An unreachable home, a redirect or another volume's line keeps
it waiting, retried (`tree HomeUnreachable`, `tree HomeRetry`, `tree
HomeRefused`). Every lay-out records its own `VolumeStaged`, even over a
row staged for a pod that died. The history is whole (the owner,
2026-12-08: "Q2. Full history"): every lay-out fetches it, and a restore, a
revert or a patch on an older base reaches commits made before the move.
Database groups are laid out whole at their last recorded point.

**The kept cache.** A cache that settles is kept on its node, its record
`settled` at the line it released (`tree CacheKept`). A later Publish on that
node reopens it when the home's line is still the one it settled at: the
state area is staged as it is and nothing is fetched (`tree
CacheReopened`). When the line moved on (the volume served elsewhere since),
the cache is laid out again over its kept history, so the fetch brings only
the difference. A cache that settled before its lay-out finished has no
state area to reopen and is removed (`tree CacheNotKept`). Each node plugin
lists this driver's PersistentVolumes, then watches them from the list's
resource version, and runs `agentfs evict` for each settled cache whose
volume no PersistentVolume names (`volume <id> is gone: its cache on this
node is evicted`); a cache a host still holds is evicted once its host ends.
The plugin's ClusterRole lists and watches `persistentvolumes`, and the plugin
needs its pod's token, which the chart and `deploy/csi` mount.

**A planned move.** NodeUnpublish sends the host `unpublish`. The host
closes the view, waits until every record is built, and writes the release:
the line `released` with every recorded change, `VolumeReleased` included,
in one push, with no deadline. Until it lands NodeUnpublish answers
`ABORTED` (`volume <handle> does not leave this node yet: it is leaving
this node: ...`); then the cache settles and is kept (`tree CacheKept`), the
host exits 0, the target and the record go, and once the cache has settled the
claim's `csi.json`, login and settings go too (`volume <handle> left this
node: ...`). The next NodeUnpublish answers OK. Until then the old pod
stays `Terminating`, and a drain ends only once the home holds everything.
Each NodeUnpublish also asks a home that failed again at once, and so does
each NodePublish of a pod that waits for its cache to be laid out. The kubelet
repeats either at most about two minutes apart, so a home that refused, and
would else wait up to 15 minutes, is asked that soon after it is mended; one
that was only away is asked every 15 s
([remotes](remotes.md#how-often-a-remote-is-synced)). The pod then leaves at a
later call, two or three in all.

The new pod waits for the same moment at the attach step (§2, §7).
Kubernetes attaches a ReadWriteOncePod volume to one node at a time, and
detaches it from the old node only once that node's kubelet no longer
reports it in use, which is after NodeUnpublish answered OK. The scheduler
may place the new pod on another node earlier (it stops counting a pod
whose phase is `Succeeded` or `Failed`, which the kubelet sets before it
unpublishes the pod's volumes), but there the pod stays
`ContainerCreating` with a `FailedAttachVolume` event, and its node starts
no host, until the old node's cache has settled. Its publish then lays out
at the old pod's last change. A plain `kubectl drain`, a deleted pod or a
rollout of a `Recreate` Deployment is enough: nothing is cordoned. The
fences stay for the detaches Kubernetes forces (a node's death, or a planned
move held until its node turned unready, below): a write of a pod the line
no longer names lands only as saves under `fenced/<its hold>/` (`tree
PushFenced`).

**Restarts.** A home host that exits with its record not settled is started
again on the plugin's backoff, and resumes from the record: a pending write
is judged by reading the line, a `laying_out` cache with no take landed
settles, and nothing is taken from disk alone. A `serving` cache serves its
views at once, since its record proves its stage landed, and confirms its
line meanwhile, retried until the home answers: a home that is down holds
no view, and a line another pod took meanwhile fences the cache, which
keeps recording under `fenced/<its hold>/`. An Unpublish meanwhile closes
the views at once; the release waits for the confirm's answer. With no host running,
NodeUnpublish reads the record: settled (or no record) answers OK, anything
else starts a host and answers `ABORTED`. At plugin start every running
host is reconnected to, and every cache whose record is not settled and
has no host gets one; the reconnect and the replay open the recorded views
a host does not serve and never send `publish`, and the plugin's shutdown
ends its connections and never sends `unpublish`, so none of them takes or
releases a line. A host stopped with views open (its hosts pod's end)
leaves its record and its line for the next host. A
remote-backed claim's published record whose target is gone is kept for
the kubelet's NodeUnpublish, never dropped: its cache may hold what its
home lacks.

**How long a planned move may wait.** The attach-detach controller never
detaches a volume by force from a node that is Ready and not tainted out of
service, so a planned move waits for the home however long it takes. It forces a detach only at once
from a node tainted `node.kubernetes.io/out-of-service`, or from a node that
is not Ready once six minutes (its `maxWaitForUnmountDuration`) have passed
since the detach was asked for, which is when the old pod left, not when
the node turned unready. So a planned move held past six minutes (a home
that does not take the pushes) becomes a forced move if the old node turns
unready while it waits: the new node takes the line and lays out at what
the home holds, and the old node's tail lands later only as saves under
`fenced/<hold>/`
([divergence](runbooks/divergence.md#a-dead-nodes-tail)). A reboot without
a drain is such a move where the kubelet runs graceful node shutdown: the
shutdown terminates the pod, the leaving stops with the node, and a node
down past six minutes has the volume detached by force (§8). So drain a
node before any reboot: a drain's leaving runs while the node is Ready,
and the drain ends only once the home holds everything. A cluster that
wants the order kept whatever happens runs kube-controller-manager with
`--disable-force-detach-on-timeout`; then only the out-of-service taint
forces a detach. Every forced move that leaves a tail is alarmed once the
tail is pushed (`AgentfsHomeFencedSaves`, below).

**A node's death.** Kubernetes frees the claim of a node that is gone:
taint it `node.kubernetes.io/out-of-service=nodeshutdown:NoExecute` once it
is shut down, which deletes its pods and detaches their volumes at once. A
pod force-deleted without the taint waits for the attach-detach controller
to detach the volume by force, once the node is not Ready and six minutes
have passed since the detach was asked for (the pod left). The new pod
takes the line from the dead pod (the take's `Agentfs-Line-From` names it:
a forced move, and the dead pod's last line value is saved under
`fenced/<its hold>/line`) and lays its cache out at the last change the
line holds. Whatever the dead node recorded after its last push is not on
that line. If the node comes back with its host still running, its next
write is judged overtaken (`tree HomeOvertaken`) and its cache is fenced:
every record it makes is saved only as what the line lacks, under
`fenced/<hold>/`, and never moves the line, the root or the published
branch, nor reaches a mirror (`tree PushFenced` in its plugin log). When
its kubelet unpublishes the old pod, the host closes the view, saves the
tail the same way and removes the cache (`tree CacheRemoved`). The class's mirrors are sent
only values the home's line held ([remotes](remotes.md#homes)), so none
holds a tail the line lacks; a mirror that only lagged catches up from the
new cache, which holds the whole history. Read and
recover the saves with [runbooks/divergence.md](runbooks/divergence.md#a-dead-nodes-tail).
The driver does not hold a dead node's volume for an operator: the tail is
lost to the line either way, so the claim moves once Kubernetes frees it
(the owner, 2026-12-08, in [OWNER-GUIDANCE.md](../OWNER-GUIDANCE.md)).

**Deleting a claim** removes nothing on the home: the volume stays there,
under its prefix (on the chart's git server its repository and Secret stay
too, and its logins are revoked:
[home-server.md](runbooks/home-server.md#removing-a-kept-volume)). Each
node's settled cache of it is evicted once its PV is gone (above). Every node's provisioner may call DeleteVolume for a PV whose
node affinity names only the plugin's key, which every plugin node carries,
and every node answers OK and removes nothing. A node holding the claim's
record logs `kept volume <id> on <remote>: ...`; one with none (the volume
left its last node with its pod, taking the record) logs `volume <id>: no
claim record on this node; nothing removed (a remote-backed volume stays on
its home, under its prefix)`, and an operator finds the volume's home from
its class's `homeRemote` or the create's log line. Only a node where the
claim is still published refuses it (`FailedPrecondition`). A cache no published record
names is left to the plugin's next start, which settles it. Remove a prefix from the home by hand when its
history is no longer wanted. The admission policy admits this driver's PVs
whose handle is a UUID and whose identity names a remote or server home
with that id, with no node affinity but the plugin's key, so any node's provisioner may create
or delete them; their history is on the home (§10).

**Alarms.** Each host of a remote-backed volume exports its home's
figures ([telemetry](telemetry.md#metrics)):

| Metric | Alert | Means |
|---|---|---|
| `agentfs.home.unsettled_age` | `AgentfsHomeUnsettled`, past 15 minutes | the home's line has not held every recorded change, a fenced writer included: [stuck-pushes.md](runbooks/stuck-pushes.md#homes), including forcing a stuck leaving to end |
| `agentfs.home.fenced_saves` | `AgentfsHomeFencedSaves`, at its first count | a forced move: this host's changes reached the home only under `fenced/<hold>/`, not on the line: [divergence.md](runbooks/divergence.md#a-dead-nodes-tail) |
| `agentfs.home.stops_refused{reason}` | `AgentfsHomeStopRefused`, at its first count | a leaving cache could not release its line yet, the cache kept: `forks_live`, a fork not dropped ([stuck-pushes.md](runbooks/stuck-pushes.md#a-fork-that-keeps-a-stop-from-settling)); `home_unreachable`; `refused`, the home refused the write |
| `agentfs.home.forks_left` | `AgentfsHomeForksLeft` | the lay-out left forks' rows on the home: their unlanded changes are not in the cache ([stuck-pushes.md](runbooks/stuck-pushes.md#a-fork-that-keeps-a-stop-from-settling)) |
| `agentfs.home.ref_locked` | `AgentfsHomeRefLocked`, at its first count | a ref lock a killed push left on the home refuses every write ([stuck-pushes.md](runbooks/stuck-pushes.md#a-stale-ref-lock-on-a-home)) |
| `agentfs.home.writes_lost` | `AgentfsHomeLostWrites`, at its first count | the home lost writes it had taken; this volume sends them again ([stuck-pushes.md](runbooks/stuck-pushes.md#a-home-that-lost-writes)) |

Beside them, `agentfs.host.phase_age{phase,blocked}` and
`agentfs.host.step_age{step}` say where the host stands and what it waits
for ([telemetry](telemetry.md#a-hosts-phase-and-step)); a step's age that
keeps growing is a hung host.

The node plugin itself exports no metrics: a leaving that keeps failing
alarms through its host's figures.

**Where the home runs.** A home that is down holds every drain of its
volumes: the drain waits until it serves again, or until an operator forces
the leaving to end and accepts the loss
([stuck-pushes.md](runbooks/stuck-pushes.md#force-a-stuck-leaving-to-end-and-accept-the-loss)).
The chart's git server, as a home, needs network storage: never node-local
and never an agentfs volume, so that a drain of its node reschedules it and
the stops waiting on it settle once it serves again. A volume's patch
inbox is fetched again from its patch remote at each start: name the home
as the patch remote, so the queue follows the volume (on the chart's git
server it is the default, above).

**Costs.** Every remote call runs the `git` program, a child process each
([architecture](architecture.md#technology-choices)). A first publish on a
node fetches the volume's whole history; a return to a node that kept the
cache fetches only the difference, or nothing. A kept cache holds the
node's disk until its volume's PV is gone. Each write records its line value
durably in the phase record before it is
sent, and writes one `line` commit, about 45 bytes for each carried ref,
kept in the cache's `remotes/<home>.git` until the cache is removed. The
chart's git server bounds no writer's push: a runaway workload can fill
its disk, which `AgentfsGitServerDiskLow` alarms.

**A home on GitHub.** Run by hand, not in CI: two kind nodes and one private
repository, over HTTPS with a token. A volume was created there; a save a
second for a minute was on GitHub within seconds, as was a save after the
host was killed; with GitHub cut off the pod went on writing and its drain
waited; 0.9 GB written meanwhile then went in steps (`agentfsMaxPushSize`
at `500m`), and a pod on the other node read every file and a SQLite
database back from GitHub. The drain ended 8 minutes after GitHub was
reachable again; what it spent them on was not measured. Not run: several
volumes on one repository, days of saves, and a files branch on a GitHub
home.

**Not tested:** homes on GitLab or Gitea (their `atomic` is
documented, not run); an SSH home on kind (the transport's tests push to
one through OpenSSH); the no-op DeleteVolume called by every node's
provisioner (read in external-provisioner's source; on kind the one
provisioner that answers is tested). A node's death is tested on kind with
the node's kubelet stopped and its containers running, not with a powered
off node.

## 16. Volumes on a disk of their own

A class with `baseStorageClass: <class>` gives each volume a **disk of its
own**, made by that other class: an iSCSI volume, a cloud's block storage. The
volume lives on that disk, needs no remote, and follows its pod: Kubernetes attaches the disk to whichever node the pod lands on.
`deploy/csi/example/disk-storageclass.yaml` is an example.

```
 namespace agentfs-disks             the pod's node
 ┌───────────────────────┐           ┌─────────────────────────────────────┐
 │ claim agentfs-disk-<id>│──disk────▶│ helper pod: keeps the disk mounted, │
 │ (your storage class)  │           │ and its open mark there             │
 └───────────────────────┘           │ host: holds the mark, serves the    │
   the controller makes and          │ volume from the disk to the pod     │
   ends the helper                   └─────────────────────────────────────┘
```

**What it asks of the storage class.** A CSI driver that makes disks and
attaches each to one node at a time (`attachRequired`), a filesystem on a
block device, and disks any node can use. Anything else is refused when the
claim is made or at the first start ([configuration](configuration.md)).
A network filesystem is one of those: nothing could tell when a node has let it
go.

**Where a new claim's first pod may start.** The scheduler picks that pod's node
before the volume exists. The class's `allowedTopologies` keep it to nodes with
the label `topology.agentfs.mcurcio.github.io/disk`, which a node gets from a
plugin that can keep such volumes. A node that has only run releases from before
them has no such label and would refuse the claim, so no pod is placed there. The
kubelet never takes the label off: a node put back on such a release keeps it,
and its claims are refused until you remove the label. The chart writes the rule
into every class with `baseStorageClass`; a class you write yourself needs it too
(the example has it).

**The disk's read-ahead** is lowered to 128 KiB, Linux's own default, each time a
host starts, before it opens a file of the disk; the node plugin says so in its
log. Many iSCSI and other network disks ask for megabytes. A host reads its history
in many small pieces all over the disk, so each piece would cost a read of that
size, most of it dropped again before it is used: with 4 MiB, opening a volume of
70,000 files under a 2 GiB memory limit read 720 GB for a history of 4.3 GB, and
with 128 KiB 20 GB ([performance](performance.md#opening-a-volume-on-a-network-disk)).
What it costs: one long read of a large file may be slower on a disk that answers
late, which was not measured. A disk with less keeps it. A rescan of the disk or a
multipath reload may raise it again until the next start. A partition and a btrfs
filesystem keep their own, and so does the node's disk, under node-homed volumes and
caches. A setting that fails is said in the log, and the disk is used as it is.

**When a pod moves.** The old pod's host records what is left and exits. The
controller ends the old node's helper, which waits for the last host, with no
time limit. The kubelet unmounts the disk. The node plugin then asks its kernel
whether anything still uses the device, and only when nothing does takes the
helper's finalizer off, after which the disk may go to the next node. The new
host opens the volume where the old one left it. No remote is asked
anything. A drain takes as long as that does, and leaves the helper alone until
the volume's pod is gone (a PodDisruptionBudget refuses its eviction, and the
drain asks again).

**When a node dies** the volume waits. Nothing in the cluster can tell a dead
node from one that is cut off and still writing, so the disk moves only once
someone says that the node is off, by the `out-of-service` taint, which
counts only while the node is not Ready. An event on the claim says so and names the command
([disk volumes](runbooks/disk-volumes.md#a-node-stopped-answering)).

**When a host dies** its disk is mounted afresh before the next one starts. A
kernel that failed to write a page reports it once, and a host that was killed
may never have heard. The same holds for a host whose last writes failed as it
stopped: it exits 1, and the event `VolumeEndedBadly` on the claim says so.
What an fsync confirmed is there; the rest is read from
the disk again, never from the old mount's memory. A host whose recording
fails, for example because the storage stopped answering, exits by itself, and
the volume comes back when the storage does.

**When the storage stops,** so does the pod's volume: the disk is the only
copy a running pod works on. Compare a remote-backed volume (§15), which goes on
from its cache and waits only to move.

**Remotes** are copies. The class's `mirrors` get the volume's history as any
volume's do (§6), and one of them may be its `patchRemote`. None of them holds
the volume: a start waits at most 30 seconds for the patch remote, then runs
the patches it has and fetches again while it serves
([patches](patches.md)), a stop gives the last push 5
seconds and ends what a remote has not answered, and a move asks no remote.
What a remote missed goes to it from the next node. The remotes' logins stay on
the node that has the disk, in `<base>/<id>/logins`
([`agentfs.loginDir`](configuration.md)), and are removed when the disk leaves
it: a disk handed on, copied or kept holds no login.

**A deleted claim's disk is always kept.** Its PersistentVolume is set to
`Retain` before anything is written to it, and DeleteVolume removes nothing.
Each deleted claim leaves one disk, for you to use again or delete. It counts
against the disks' namespace and the storage, not against the namespace of the
claim, whose quota no longer sees it
([disk volumes](runbooks/disk-volumes.md#disks-of-deleted-claims)).

**Not built:** the chart's git server as such a volume's remote
(`serverMirror`), a last push when its claim is deleted, fork claims of such a volume, disks that only some nodes can
use (a zone's), growing the disk, and moving an existing volume onto one.
Recording is not known to survive a power cut on btrfs; use ext4 or XFS.
