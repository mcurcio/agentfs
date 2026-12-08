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
| Settings | a ConfigMap in the workload's namespace | profiles chosen by StorageClass, in the driver's namespace only |
| Crash recovery | the sidecar's restart | automatic: the plugin restarts a crashed volume host |
| Moving a pod | not built | a remote-backed volume's pod moves under a plain drain: Kubernetes attaches the volume to the new node only once the old node has unpublished it, which waits until the home holds every recorded change (§15) |

Both run the same engine, the tree views. The image is the same
(`ghcr.io/mcurcio/agentfs`): it ships `agentfs`, `agentfs-csi` and `tini`.
The driver's name is `agentfs.mcurcio.github.io`.

**Pushes.** Each volume's host mirrors the remotes its profile names
([remotes](remotes.md#tree-volumes)): the history stays in the volume's state
area on its node and reaches each remote in the background.

**What is not built yet**, and says so: alarms for those pushes, patch
approvals and LFS. A profile's remotes, push settings and patch settings are
accepted, and each volume host logs what it does not build at every start as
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
 node DaemonSet (every node)
 ┌──────────────────────────────────────────────────────────────────────┐
 │ csi-provisioner (--node-deployment)  node-driver-registrar            │
 │ livenessprobe                                                         │
 │ tini ── agentfs-csi              Identity, Controller and Node services│
 │          ├─ agentfs init          (per CreateVolume, then exits)       │
 │          └─ agentfs host          (per volume in use on the node)      │
 │               └─ one view per published pod, at the kubelet's target   │
 └──────────────────────────────────────────────────────────────────────┘
```

There is no stage step. **Every node plugin** serves all three CSI services,
beside its own csi-provisioner in `--node-deployment` mode:

- **csi-provisioner** provisions the claims whose pods the scheduler put on its
  node (`WaitForFirstConsumer`), and deletes the PVs of its node's volumes. It
  is the only container with an API token.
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
  csi-attacher answers it with ControllerPublish, which does no work (§7).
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
- **The volume host.** For each volume in use on its node, the plugin runs one
  child process:

  ```sh
  agentfs --state <base>/<pv>/state host --launcher csi --volume <name> \
    --namespace <plugin namespace> --pod <plugin pod> --node <node>
  ```

  It is the volume's view host ([trees](trees.md#serving-views-on-request)).
  The plugin drives it over the child's standard input, one end of a Unix
  socket pair whose other end only the plugin holds (the control protocol is
  in [library/filesystem](library/filesystem.md#the-view-host-command)). It
  opens and closes views and creates and ends keyed forks on request. When the
  plugin closes its end, the host drains and exits 0 once Volume releases the
  volume, so a host never outlives its plugin.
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

A crashed host does not take the plugin down: one child per volume follows
the FUSE CSI drivers' practice, and the plugin restarts it (§8). `tini` reaps
what the children leave: the plugin shares the host's pid namespace
(`hostPID: true`), so `tini` is not PID 1 and runs as a subreaper (`-s`). The
hosts need that namespace: FUSE reports a caller in a pod's own pid namespace
as pid 0, and its supplementary groups (the pod's `fsGroup`) are then unknown.

**On disk.** Under `--base-path` (default `/var/lib/agentfs-csi/volumes`, a
hostPath on each node), one directory per claim, named after the PV:

```
<base>/<pv>/
  state/              the tree state area; its history is state/history.git
  csi.json            the claim record (CreateVolume, or a static PV)
  csi.retained.json   the record once DeleteVolume kept the volume
<base>/<fork-pv>/
  csi.json            a fork claim: its fork lives in its source's volume
<base>/<pv>.home-<remote>/
  state/              a remote-backed volume's cache, laid out from its home (§15)
  csi.json            its claim record (kind remote)
```

Under `--node-state` (default `/var/lib/agentfs-csi/node`, a hostPath that
survives plugin restarts), one record per published claim, from which a
restarted plugin opens every view again:

```
<nodeState>/published/<pv>.json   target, tree, read-only flag, pod context, label
```

The profiles are read from `--profiles-dir` (default
`/etc/agentfs-csi/profiles`). Every flag is in
[configuration](configuration.md#the-csi-driver-agentfs-csi).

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
- **Upgrading from a driver without the attach step.** The CSIDriver's
  `attachRequired` is immutable: delete the CSIDriver object
  (`kubectl delete csidriver agentfs.mcurcio.github.io`) before
  `kubectl apply -k deploy/csi` or `helm upgrade`. Volumes in use stay
  mounted, and Kubernetes attaches them on their nodes once the controller
  runs: that is Kubernetes' behaviour for a driver that starts to attach,
  not tested here (no CI job upgrades a driver in place).

## 4. Install

```sh
# 1. Edit the profiles (deploy/csi/profiles).
kubectl apply -f deploy/csi/namespace.yaml
# 2. Install the driver.
kubectl apply -k deploy/csi
# 3. A workload: a StorageClass, a claim and one pod.
kubectl apply -k deploy/csi/example
```

With Helm instead: `charts/agentfs-csi`, published at
`oci://ghcr.io/mcurcio/charts/agentfs-csi` ([helm.md](helm.md)).

`deploy/csi` installs only the driver; `deploy/csi/example` is a workload. Pin
the agentfs image to a commit tag or digest in production (the
kustomization's `images`).

**Profiles.** A profile is a set of files in the `agentfs-csi-profiles`
ConfigMap, mounted into the driver's pods at `/etc/agentfs-csi/profiles`:

| File | Becomes | Required |
|---|---|---|
| `<profile>.config` | the volume's operator settings: `agentfs init --include` makes it an include of `<state>/config` ([trees](trees.md#operator-settings)) | yes |
| `<profile>.exclude` | the volume's `state/history.git/info/exclude` ([trees](trees.md#rules-and-the-untracked-area)) | no |
| `<profile>.attributes` | the volume's `state/history.git/info/attributes` | no |

A fragment must not set `agentfs.volume` or `agentfs.branch`. The ConfigMap has
no hash suffix, so edits reach the running pods without restarts: a host reads
the included config at each start, and installs the rule files again each time
it starts. Each `[remote "<name>"]` the profile names is mirrored: the
volume's host pushes the volume's history there under
`refs/agentfs/<volume>/v0/`, and as `refs/heads/<agentfsRootBranch>` where
set ([remotes](remotes.md#tree-volumes)). Every claim of a class shares its
profile, so a published branch in a shared profile is the first claim's;
the others report it as diverged and keep their prefix. A setting that tree
volumes do not build yet (push intervals and limits, patch approvals, LFS)
is logged as not built at each start, and the volume serves anyway. Each
start runs the volume's patch queue before it serves ([patches](patches.md)).

**Credentials.** The `agentfs-csi-credentials` Secret is mounted into the node
plugin at `/etc/agentfs-csi/credentials` (mode 0400), for a profile's
`agentfsCredentials` and SSH keys, which each volume's host reads for its
pushes. A pod's view never holds them: a host refuses to open a view at a
target that is, or holds, a mirrored remote's credential file.

**The chart's git server.** With `server.enabled=true`, the chart runs a
minimal git server in its namespace, over HTTPS, the home of the
remote-backed volumes of every class with `homeRemote: agentfs-server`
([helm.md](helm.md#the-git-server), §15). Each volume has a repository and a
login of its own there. `homeServer.url` names another install's server
instead. A profile does not name the server: `agentfs-server` is the
driver's reserved remote name, refused as a profile's remote or patch remote.

## 5. Parameters

A StorageClass's `parameters`:

| Parameter | Meaning | Default |
|---|---|---|
| `profile` | required: the profile (`<profile>.config` must exist); a DNS label | |
| `volumeName` | the agentfs volume name (the views' mount source, the volume in every commit's trailers), a template over `{pvcNamespace}`, `{pvcName}` and `{pvName}` that must contain `{pvName}` | `{pvcNamespace}.{pvcName}.{pvName}` (the provisioner runs with `--extra-create-metadata`), else the PV name |
| `onDelete` | `retain` only: DeleteVolume keeps the volume's directory. `delete` is refused: `onDelete: delete is not built on tree volumes: a deleted claim's volume is kept, because no remote is sure to hold all of its history` | `retain` |
| `fork` | `"true"` makes a fork class (§14) | `"false"` |
| `homeRemote` | a remote of the profile, the volume's home: a remote-backed class (§15); `agentfs-server` is the chart's git server (§15, "The chart's git server") | none: a node-homed volume |

A class with `homeRemote: agentfs-server` also carries four secret
parameters, which the chart adds and an admission policy requires exactly:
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
ignored; any other key is refused (`InvalidArgument`), `branch` included. The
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
whose `csi.volumeHandle` is the directory's name, with node affinity to that
node, and whose `volumeAttributes` hold:

| Attribute | Meaning | Default |
|---|---|---|
| `profile` | required, as above | |
| `volumeName` | the agentfs volume name, literally (not a template); `volume` is the same key (it is what CreateVolume returns) | the volume handle |
| `onDelete` | as above | `retain` |
| `homeRemote`, `volumeId` | a remote-backed volume's home and id, both or neither (CreateVolume returns them, §15) | none |

Any other key, except the CO's own (`csi.storage.k8s.io/…`,
`storage.kubernetes.io/…`), is refused (`InvalidArgument`), so a typo fails
rather than naming the volume after its handle. NodePublish adopts the volume
(writes `csi.json`) only when a tree volume of that name exists in the
directory on that node (another name: `AlreadyExists`); it never creates one.
Copy `name` from the volume's `csi.retained.json`.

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
    volumeHandle: pvc-0b6f...      # the directory under that node's base path
    volumeAttributes:
      profile: example
      volumeName: research.notes.pvc-0b6f...   # csi.retained.json's claim.name
```

## 6. Using a volume

See `deploy/csi/example/deployment.yaml` and `pvc.yaml`.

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
| CreateVolume | Validates the parameters and capabilities; runs `agentfs --state <base>/<pv>/state init --volume <name> --include <profiles>/<profile>.config` (Volume's ensure: it creates the tree volume or finds it under the same name), installs `<profile>.exclude` and `.attributes` as `state/history.git/info/{exclude,attributes}`, writes `csi.json`, and answers this node's topology. Idempotent for the same name, capacity and parameters. A fork class with a `dataSource` claim makes a fork claim (§14). A remote-backed class (`homeRemote`, §15): runs `agentfs init --home <remote>` in a scratch state area it removes after, so the volume is made (or a prefix its own id made, adopted) on the home and the node keeps nothing; answers the handle `<pv>.home-<remote>`, the context `homeRemote` and `volumeId`, and the plugin's topology (`topology.agentfs.mcurcio.github.io/plugin = "true"`) | `InvalidArgument` (bad parameters: a `volumeName` without `{pvName}`, an unknown key, `onDelete: delete`, `startFrom`, `workloadMounts`; a multi-node access mode, block volumes, mount flags; a content source on an ordinary class, a snapshot; a fork class whose source is remote-backed: `forks of remote-backed volumes are not built`; a remote-backed class whose profile's home sets `agentfsRootBranch`), `FailedPrecondition` (a remote-backed claim other than ReadWriteOncePod; a home that is unreachable, over SSH or does not advertise `atomic`; a prefix on the home whose root names another volume id; the message gives the reason in words, and the node plugin's log has `agentfs init`'s own lines), `ResourceExhausted` (the accessibility requirements exclude this node), `AlreadyExists` (same name, other capacity or parameters; a recording-format volume in the directory) |
| DeleteVolume | A remote-backed volume (§15), known by its handle on every node where no claim record says otherwise (a node's own record of a node-homed volume or fork claim under that handle wins): removes nothing on any node and logs `kept volume <id> on <remote>: ...`. A root claim: starts the volume's host with no view and stops it, so Volume drains the volume to Released; then renames `csi.json` to `csi.retained.json` and logs `kept volume <pv> at <dir>: ...`. The directory and its history stay on the node: deleting a tree volume is not built, because no remote is sure to hold all of its history. A fork claim: ends its fork by key (§14). An unknown volume is a success | `FailedPrecondition` while any claim of the volume is published on this node (`volume <pv> is in use on this node (published at <target>); nothing deleted`), and for a recording-format volume (below) |
| ControllerPublish | The attach step (`attachRequired: true`), answered by the controller Deployment (`agentfs-csi --controller-only`, beside csi-attacher). No work and no publish context: a remote-backed volume is attached to any node, a node-homed volume or fork claim to the node its PV names. A node plugin (csi-sanity calls it there) attaches a volume on its own disk only to itself. Kubernetes attaches a ReadWriteOnce or ReadWriteOncePod volume to one node at a time | `InvalidArgument` (no volume id, node id or capability; a multi-node mode), `NotFound` (a volume no context names; on a node plugin, a volume it holds asked for another node, or one it does not hold asked for itself) |
| ControllerUnpublish | Always done: attaching did nothing. Kubernetes calls it only once the old node's kubelet has unpublished the volume, or when it detaches by force: at once from a node tainted out of service, or from a node that is not Ready once six minutes have passed since the detach was asked for; never from a Ready node that carries no such taint (§15) | `InvalidArgument` (no volume id) |
| NodeStage, NodeUnstage | Not offered (`Unimplemented`): the plugin does not advertise `STAGE_UNSTAGE_VOLUME`, and NodePublish opens the view | |
| NodePublish | Resolves the claim (its `csi.json`, or a static PV over a kept volume), starts the volume's host if none runs, asks it to open a view of the claim's tree at the target with the pod's context (read-only for a read-only mount), and records it in `<nodeState>/published/<pv>.json`. A remote-backed claim: writes its `csi.json` (kind `remote`) and starts the host with `--home <remote> --staged-for <namespace>/<pod>/<uid>`, which serves its cache or lays one out from the home first (§15) | `Unavailable` (a remote-backed host that waits: `tree StartWaits`, exit 69, for an unreachable home, a missing or foreign prefix, a root saved as diverged, or a start whose `VolumeStaged` another start fenced; the kubelet retries; the message names the reason, and the host's lines, which name the home's URL, stay in the node plugin's log), `FailedPrecondition` (a remote-backed context, `homeRemote`, over a handle this node holds as a node-homed volume or fork claim, or over a volume directory no record names; a second PV of a remote-backed volume, another handle with the same `volumeId`, while this node holds the first), `Aborted` (a remote-backed cache still leaving this node), `FailedPrecondition` (another pod has the claim: `several pods on one volume are not built`; a recording-format volume), `AlreadyExists` (the target is published with another read-only flag; a static PV naming another volume than the directory's), `NotFound` (no volume in the directory on this node: the pod waits), `InvalidArgument` (an inline ephemeral volume; a multi-node access mode), `Aborted` (another publish or unpublish of the claim is still running on this node), `FailedPrecondition` (the volume's host speaks another host protocol version; the restarted host refused a view opened on the host before it) |
| NodeUnpublish | Asks the host to close the view (or detaches the target when no host runs), removes the record and the target directory, and stops the host once the volume is idle (no view recorded and no open in flight). Unknown targets are a success. A remote-backed claim leaves the node: the record is marked `leaving`, the host drains and pushes until the home holds every recorded change, and only after its exit 0 are the volume directory and the record removed; until then each call answers `Aborted`, and the next one after answers OK (§15) | `Aborted` (another publish or unpublish of the claim is still running on this node, such as a close that waits for a held file; a remote-backed claim whose leaving has not settled on its home) |
| ValidateVolumeCapabilities | Confirms single-node mount capabilities; a multi-node mode is not confirmed, with the same message | `NotFound` for an unknown volume |
| NodeGetInfo | The node id and its topology: `topology.agentfs.mcurcio.github.io/node = <node>` and `topology.agentfs.mcurcio.github.io/plugin = "true"`, which the kubelet puts on the node as labels | |
| NodeGetCapabilities, Probe, GetPluginInfo, GetPluginCapabilities | as the spec says; the plugin offers the Controller service and volume accessibility constraints | |

Snapshots, expansion, volume stats and listing are not offered; clones only
into a fork class (§14). No CSI call pushes, fetches or lands patches itself: the
volume's host pushes on its own, and a remote-backed volume's host fetches
its home at a lay-out and settles on it at a leaving ([remotes](remotes.md#tree-volumes)), and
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
  uses any more is ended. Containers with `mountPropagation: HostToContainer`
  see the new mount at once; others after a container restart. The crashed
  host's git children share the volume's lease until each dies of its
  parent-death signal, so the new host may exit 75 (busy): the plugin then
  waits for the lease to be free, not a timer, and starts it again. A restart
  that cannot start otherwise (a full disk, PID pressure) is tried again with
  the same backoff while the volume has records.
- **The node plugin restarts** (an upgrade, a crash): its hosts' control
  channels close, whether it stopped on SIGTERM or died. A host with no view
  open drains and exits 0. A host with views open ends its git children, so
  the volume's lease is free when it exits, and exits with status 3, leaving
  each view's mount stale and its client attached, as a crash does:
  the pods' mounts answer `ENOTCONN` meanwhile, and a fork claim keeps its one
  writer. Every change a view took is already in the volume's journal. The new
  plugin reconciles from `<nodeState>/published/`: records whose target the
  kubelet removed are dropped, and every other volume gets a host that replays
  its views, stacked over the stale mounts, as for a crashed host; one that
  exits 75 is started again once the volume's lease is free. Because this interrupts the node's mounts, the
  DaemonSet uses `updateStrategy: OnDelete`: roll it node by node
  ([runbook](runbooks/csi-recovery.md)).
- **The node reboots**: the kubelet publishes the volumes of the pods it
  restarts; the records left from before the reboot are reconciled. A
  remote-backed volume (§15) whose node reboots without a drain is
  different where the kubelet runs graceful node shutdown: the shutdown
  terminates the pod, which starts the volume's planned move, and its
  leaving stops with the node, so the volume stays attached there. A node
  back within six minutes resumes the leaving and the move goes on; one down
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
`<base>/<pv>/state/history.git`; the root's branch is `root`, a fork's
`fork/<n>` ([trees](trees.md#what-a-commit-holds)):

```sh
kubectl -n agentfs-csi exec "$NODE_POD" -c agentfs-csi -- \
  git --git-dir /var/lib/agentfs-csi/volumes/<pv>/state/history.git log root
```

**The host process.** Each volume in use has one `agentfs ... host` process in
the plugin's container:

```sh
kubectl -n agentfs-csi exec "$NODE_POD" -c agentfs-csi -- pgrep -af ' host --launcher csi'
kubectl -n agentfs-csi exec "$NODE_POD" -c agentfs-csi -- agentfs probe <target>
```

A view at a kubelet target has the mount source `agentfs:<volume>` (`findmnt`
on the node).

**Logs.** `kubectl logs` of the node plugin's `agentfs-csi` container holds the
plugin's own lines and every child's, prefixed with `[host <pv>]` or
`[init <pv>]`: `published volume <pv> at <target>`, `unpublished volume ...`,
`[host <pv>] exited: ...; restarting in 1s`, `kept volume ...`, and at each host
start one `not built: <key> (<capability>): ...` line per setting not built.
The provisioner's container, `csi-provisioner`, logs each CreateVolume and
DeleteVolume answer.

**Telemetry.** The plugin passes its `OTEL_*` variables on to every host,
which exports its metrics, the `agentfs.not_built` gauge per volume among
them ([telemetry](telemetry.md)); the alert `AgentfsNotBuilt` fires on it.
`deploy/csi` sets `OTEL_SDK_DISABLED=true`: point the variables at your
collector to turn it on. The plugin itself exports nothing.

**Kept volumes.** A deleted root claim's directory stays on its node with
`csi.retained.json` beside its state. Mount it again through a static PV
(§5), or, once its history is archived (a `git bundle` of
`state/history.git`), remove `<base>/<pv>` by hand.

**Upgrading the node plugin.** A node plugin's restart stops that node's hosts
(their FUSE sessions cannot be handed to another process), so the DaemonSet is
`updateStrategy: OnDelete`: upgrade node by node, stopping the node's agentfs
pods first ([runbook](runbooks/csi-recovery.md#upgrading-the-node-plugin)).
A node plugin of a release before remote-backed volumes reports no
`topology.agentfs.mcurcio.github.io/plugin` key, so its node has no such
label and no remote-backed volume's pod is scheduled there: delete every node
plugin pod after the upgrade, before creating remote-backed volumes.

## 10. Security

**RBAC inventory** (`deploy/csi/rbac.yaml`). Nothing reads pods or
snapshots through the API, and Secrets only as below for the chart's git
server.

| Subject | Role | Resources | Verbs | Why |
|---|---|---|---|---|
| `agentfs-csi-node` (csi-provisioner in each node plugin pod) | ClusterRole `agentfs-csi-provisioner` | persistentvolumes | get, list, watch, create, patch, delete | create PVs for claims, delete them after DeleteVolume |
| | | persistentvolumeclaims | get, list, watch, update | watch claims, set annotations and finalizers |
| | | storageclasses | get, list, watch | read the parameters |
| | | events | list, watch, create, update, patch | report provisioning |
| | | csinodes, nodes | get, list, watch | `WaitForFirstConsumer` and per-node topology |
| | | volumeattachments | get, list, watch | wait for a volume's attachments to go before deleting it |
| `agentfs-csi-attacher` (csi-attacher in the controller Deployment) | ClusterRole `agentfs-csi-attacher` | volumeattachments | get, list, watch, patch | mark this driver's VolumeAttachments attached or detached |
| | | volumeattachments/status | patch | the same, on their status |
| | | persistentvolumes | get, list, watch, patch | keep a finalizer on each attached volume's PV |
| | | csinodes | get, list, watch | the node's CSI node id |
| | Role `agentfs-csi-attacher` (driver namespace) | leases | get, watch, list, delete, update, create | leader election |
| | | events | create, patch | report the leader election |

With the chart's git server as a home (`homeServer`), the node plugin's
`agentfs-csi` also gets Role `agentfs-csi-home` in the driver namespace:
`create` on secrets, to write each new volume's login, and `get` on the one
Secret `agentfs-git-server-install`. The server's own account has Role
`agentfs-git-server`: `create`, `get` and `update` on its CA ConfigMap and
install Secret, used only by its `setup` init container.

The node plugin pod sets `automountServiceAccountToken: false` and mounts a
projected token only into csi-provisioner, and into `agentfs-csi` when
`homeServer` is set; the controller pod does the same for csi-attacher.
Otherwise no `agentfs-csi` container holds a token. The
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
| create, change or delete a PV | the PV (before and after) is this driver's (`spec.csi.driver`), the token is bound to a pod on a node (`authentication.kubernetes.io/node-name`, Kubernetes 1.30 and later), and either its node affinity pins it with `topology.agentfs.mcurcio.github.io/node In [<node>]`, where `<node>` is that node, or it is a remote-backed volume's PV, which no node holds |
| (a remote-backed volume's PV) | its handle is `<pv>.home-<homeRemote>` with a non-empty `<pv>`, its attributes carry a non-empty `homeRemote` and a `volumeId` that is a UUID, and it has no node affinity or one whose every term is only `topology.agentfs.mcurcio.github.io/plugin In [true]` (no `matchFields`). The policy does not tie `<pv>` to the PV's own name |
| update a claim | its `volume.kubernetes.io/storage-provisioner` (or the beta) annotation names this driver |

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

**The chart's git server as a home.** "History is never rewritten" rests on
each agentfs host's own checks on a home: every value it pushes must be on
the line's history (the fast-forward judge), and every push is leased at
what the host last read. The server adds its own, for anyone who holds a
login:

| Who | Holds | Can |
|---|---|---|
| a volume's host | the volume's login, from `agentfs-home-<pv>`, in a file under the node state (0600) while the volume is on the node; removed with its cache once it leaves | fetch and push its one repository, `<install>/<volume>.git` |
| the node plugin | the install login, read from `agentfs-git-server-install` at each CreateVolume and never stored | create a repository of its install, and take the login of one that holds no root yet; never fetch or push |
| the server's `setup` | the pod's token | create or update the CA ConfigMap and the install Secret, nothing else (admission policy `agentfs-git-server-writes`) |
| the server's `admin` | the admin key, which derives every login | answer the install login on a unix socket |

Each repository's update hook takes only refs under its volume's prefix,
refuses `inbox/*` and every deletion (git's `receive.denyDeletes` guards only
`refs/heads/`), and moves every ref only forward but `holder` and `line`,
which move as their writers lease them (the rules of
[remotes](remotes.md#the-layout-on-a-remote)). A volume's login reaches no other repository: a
leaked login exposes one volume. A born repository's login never crosses the
network: the install login gets it only while the repository holds no root.
Logins are HMAC-SHA256 of the repository's name, the volume's id and a
generation under the admin key, so a recreated repository or a rotated
login gets a new one; an install login is rotated the same way
([home-server.md](runbooks/home-server.md#rotating-an-install-login)). A
chart's setup takes only the install it added itself, never one that
`install add` made for another cluster. The nodes check the server's certificate against the
CA ConfigMap; the server does not answer plain HTTP. Admission policies hold
what RBAC cannot scope: `agentfs-home-class` (a class on the server names
the two logins exactly), `agentfs-home-secrets` (the node plugin creates only
an Opaque `agentfs-home-<pv>` naming its repository), and the PV rule in
`agentfs-provisioner` (such a PV's `nodePublishSecretRef` is
`agentfs-home-<pv>` of its own name). A NetworkPolicy,
`server.networkPolicy` (on by default), admits connections to the server's
pod only from the chart's node plugin pods, the only pods that reach it,
on its HTTPS port. It holds only where the cluster's CNI enforces
NetworkPolicy (Calico, Cilium and kind's kindnet among others; on
one that does not, the logins are the only boundary). Another cluster or
install that keeps its volumes on this server reaches it only once its
nodes or pods are added as `server.networkPolicy.extraPeers`
([home-server.md](runbooks/home-server.md#adding-an-install)). Keep the
driver's namespace to cluster administrators, since its Secrets hold every
login.

**Pod Security inventory.**

| Namespace | Pod | Level | Why |
|---|---|---|---|
| `agentfs-csi` (enforce `privileged`, warn and audit `baseline`) | node plugin `agentfs-csi` | privileged, root, `hostPID` | FUSE `mount(2)`, the workloads' real pids so views know their callers' supplementary groups, `Bidirectional` propagation into `/var/lib/kubelet`, stacking a view over a stale mount (`CAP_SYS_ADMIN`), hostPath volumes, giving new files to their callers (`CAP_CHOWN`, `CAP_FOWNER`) |
| | csi-provisioner, node-driver-registrar, livenessprobe | root, no capabilities, read-only root filesystem | reach the root-owned 0660 CSI socket |
| | controller `agentfs-csi --controller-only`, csi-attacher, livenessprobe | non-root (65532), no capabilities, read-only root filesystem, `RuntimeDefault` seccomp | they share a socket in an `emptyDir` and need nothing of the node |
| workloads (e.g. `agentfs-example`, enforce `restricted`) | anything | restricted | they only mount a claim |

**The control channel.** A host takes requests only on its standard input,
one end of a socket pair the plugin made when it started the host. It has no
socket path, so nothing else on the node, and nothing in a pod, can reach it.
A pod sees only its view: no state area, history, journal or credential is
reachable through the mount.

**Who can change what.**

- Operators (who can edit the `agentfs-csi` namespace and StorageClasses)
  choose profiles, rules and credentials.
- Pod authors choose only a StorageClass and their pods' names: they see no
  state area, no credentials and no settings, and cannot read or rewrite
  history.
- Anyone who can create pods with a hostPath, or exec into the node plugin,
  can read every volume's history and credentials on that node: keep the
  `agentfs-csi` namespace to cluster administrators.

**Restricting who uses a class.** A StorageClass is cluster-wide. Limit a
namespace with a ResourceQuota on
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
  volume lives on its home and follows its pod (§15). Copying a volume's files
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
  pushes (failures are stderr lines), push intervals and limits, patch
  approvals (`agentfs.patchAccept` other than `cleanMerge`) and LFS.
- Kept volumes use disk until an operator removes them by hand.
- Draining a node leaves the pods of its node-homed volumes `Pending` until
  its plugin returns; a remote-backed volume's pod moves (§15).
  A fork claim's pod needs affinity to its source's pod (§14).
- No capacity enforcement, snapshots or expansion.
- Not built: a volume whose state lives on a disk attached where its pod
  lands. A volume moves only through its home (§15). The attach step attaches
  nothing: it only orders a volume's nodes.
- A volume whose clients another launcher attached (an operator's
  `agentfs mount` of the volume that crashed, launcher `cli`) cannot be
  released by the driver: its host's drain ends only launcher `csi`'s
  clients. DeleteVolume, and a NodeUnpublish that stops the volume's last
  view, wait on that host until the CO's deadline; the host logs
  `tree DrainBlocked` with the clients it waits for
  ([runbook](runbooks/csi-recovery.md#a-host-never-exits)).
- Restarting the node plugin interrupts that node's mounts until it has opened
  them again (seconds); containers without `HostToContainer` propagation need a
  restart to see the new mount.
- No inline ephemeral volumes: a pod author would choose the parameters.
- Recording-format volumes made by an older driver are never served
  ([moving](runbooks/moving.md)).
- With `classAdmission.enabled` off, a class with `Retain` never calls
  DeleteVolume: its PVs stay `Released` for ever and fork claims never end.

## 13. How it is tested

- **Unit and integration tests** (`cargo nextest run -p agentfs-csi`): parameters
  (static PV attributes and every refusal), layout, records, the host client
  and the supervisor with a fake launcher and mounter (one pod per claim,
  restarts with backoff and views replayed, reconcile after a plugin restart).
- **The real binary** (`crates/agentfs-cli/tests/csi_trees.rs`): the Controller and
  Node services over a gRPC socket with real `agentfs init` and `agentfs host`
  children. Without root: CreateVolume makes a tree volume with the templated
  name, its profile included and its rules installed; DeleteVolume drains it
  through a host and keeps it; a recording-format volume is refused. With root
  and FUSE (run by `ci/fuse-tests.sh`): NodePublish mounts a view at the target,
  a write is committed with the pod's trailers, a second pod is refused, a
  killed host comes back with the view live, NodeUnpublish leaves nothing
  behind.
- **csi-sanity** (`ci/csi-sanity.sh`, the `csi-sanity` job of the ci workflow):
  csi-test against `agentfs-csi` with real `agentfs init` and `agentfs host`
  children and FUSE views, then no agentfs mount, published record or host left
  behind, every deleted volume kept, and each host's `not built:` line.
- **kind** (`ci/e2e-csi.sh`, the `e2e-csi` job of the image workflow, and
  against the chart in the helm workflow): the controller Ready, each of
  its pods' livenessprobe answering and its disruption budget, the
  CSIDriver requiring attachment, the RBAC inventory with `kubectl
  auth can-i` (the node plugin's and the attacher's accounts) and no token in
  either `agentfs-csi` container, the writer's volume attached to its node, the node's topology
  label and the PV's node affinity, the class and provisioner admission
  policies, a restricted writer whose `/data` is a view (source
  `agentfs:<volume>`) of its volume's one host, its files in the history with
  its pod's trailers, the profile's remote logged `(alarms)` and the git
  server given the volume's prefix root at its root commit and no other
  ref, a second pod refused, `kill -9` of the host and deletion
  of the node plugin pod each recovered with a new write recorded, the refusals
  of inline volumes, `ReadWriteMany`, `onDelete: delete` and `startFrom`, and
  teardown: no view and no host left, the PV deleted and the directory kept
  with its history.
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
  server: the volume's remote logged `(alarms)` and the volume's prefix root
  on the server, while the server itself takes a push; a remote-backed
  claim homed on the server, whose pod's write the server holds after the
  pod's leaving); `ci/e2e-csi-fork-of-fork.sh`
  (a fork claim of a fork claim refused with `forks of forks are not built`,
  while the first fork keeps landing in its source); `ci/e2e-csi-home.sh` (a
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
- **Remote-backed volumes, below kind:** the supervisor's tests (a `leaving`
  unpublish answered `Aborted` until a host exits 0, a host that stops short
  started again with `--leaving`, a plugin restart resuming a leaving or
  letting a view whose target is gone leave, exit 69 answered `UNAVAILABLE`,
  the create in a scratch state area, a cache no record names leaving at
  plugin start, a leaving cut short mid-removal finished); the gRPC tests (any mode but
  ReadWriteOncePod refused, the id in the context and the plugin's
  topology, a home that publishes a branch refused, a fork of a
  remote-backed claim refused, a claim record winning over a remote-backed
  handle or context, a second PV of one volume refused on its node; a
  refused replay leaving without holding the plugin's other calls); the
  service's settling stop against a home that refuses pushes, and one whose
  root was moved under the holder, a stop that ends unsettled refused
  (a failpoint), a live writer yielding to a take and its fenced saves
  counted, a refused fenced save keeping the cache, a crashed cache's
  leaving pushing its tail before the next pod lays out, a cache laid out
  and never staged laid out again, a lay-out that failed laid out again
  without a second take, a take another start overtook before its stage
  serving and saving nothing, a fenced tail or a stage never served
  reaching no mirror, a start served only once its stage lands, a stop settled
  only once released, a leaving restarted after its release writing
  nothing, a stop refused while a fork lives, a fork row left on the home
  counted, a restore, a revert and a patch reaching before a move, and a
  lagging mirror catching up after a move over a local path and smart HTTP
  (`crates/agentfs-service/tests/mirrors.rs`); the start's decisions and
  the home's judge (`agentfs-volume`'s `start` and `agentfs-replication`'s
  `home` unit tests); `agentfs host --home` against a local bare
  home (`crates/agentfs-cli/tests/launcher_host.rs`: created then adopted, a
  cache laid out on one node and another, a killed host serving its cache
  staged once, an empty home waiting with nothing written, a stop and a
  leaving with a live fork exiting non-zero); the atomic push
  against a real bare repository (`agentfs-transport`'s `home` tests: a stale
  expected value on any ref refuses the whole push, a take or a line push at
  a stale lease lands nothing, a line push after another take lands
  nothing, a home without `atomic`, the line fetched with its whole history
  and only what it names); the CO's words for each wait, read from the
  host's own line (`supervisor`'s unit tests).
- **Hermes** (`ci/e2e-hermes-kind.sh csi`, the hermes workflow): upstream
  Hermes on a claim of the driver with a `hermes` profile, its remote logged as
  mirrored and its patch source built, and a pod restart onto a new host that reads what
  Hermes wrote.
- **NFS**: the unit tests of `agentfs_os::shared_fs` check that a base path
  on a network filesystem is recognised from the mount table and refused,
  naming the type.
- **Not tested**: a base path on a real NFS export, Talos and other hardened
  node images, node reboots, the node plugin upgrade procedure, the moving
  runbook as written, and homes on GitHub, GitLab or Gitea.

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
  class refuses `profile`, `volumeName`, `onDelete`, `startFrom`, `branch` and
  `workloadMounts`: a fork claim has its source's volume and settings.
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
volume's history lives on that remote of its profile, its **home**, and a
node holds only a **cache**, a state area laid out from the home wherever the
pod lands. The PV names no node, only the plugin's topology key
(`topology.agentfs.mcurcio.github.io/plugin`), so the pod may be scheduled
on any node running agentfs, and a drain moves it. `deploy/csi/example/home-storageclass.yaml` is an example.

```
   pod P1                                    pod P2, after a drain
     │ view                                    │ view
 ┌───▼──────────── node A ┐            ┌───────▼──────────── node B ┐
 │ host, cache staged for │            │ host: no cache, so lay out │
 │ P1; pushes to the home │            │ at the home's line, stage  │
 └──────┬─────────────────┘            └──────▲─────────────┬───────┘
 1 drain: push, release the    3 take, fetch  │             │ 4 VolumeStaged
   line; 2 cache gone            the line     │             ▼   lands: serve
 ┌──────────────────────────────────────────────────────────────────┐
 │ HOME: any git remote whose receive-pack advertises `atomic`      │
 │ refs/agentfs/<volume>/v0/{holder, line, root, rows/*, ...}, notes│
 └──────────────────────────────────────────────────────────────────┘
```

**The home.** Any remote whose `git receive-pack` advertises `atomic`, which
git does unless `receive.advertiseAtomic` is false; the chart's git server
qualifies (below). SSH homes are refused. Two refs coordinate the nodes: `holder` names the
pod that holds the volume's line, and `line` is the line itself. Each push
of the holder is one atomic push of the carried refs that changed and a new
`line`, leased at the line it last landed ([remotes](remotes.md#homes)); the
profile's other remotes stay mirrors.

**The chart's git server.** A class with `homeRemote: agentfs-server` homes
each volume in a repository of its own, `<install>/<volume>.git`, on the
server `homeServer` names (the chart's own by default), with a login of its
own ([helm](helm.md#the-git-server)). Its PV name must hold a UUID, which
csi-provisioner's names (`pvc-<uid>`) do; another is refused
(`InvalidArgument`), since the name decides the volume's id. CreateVolume:

1. reads the install login from `agentfs-git-server-install`, whose username
   is the install's name;
2. asks the server to ensure the repository (`/admin/v1/ensure`, over HTTPS
   with the install login): a new one is made empty, with the volume's id,
   and its login answered;
3. writes the login into the Secret `agentfs-home-<pv>`, before any push;
4. runs `agentfs init --home agentfs-server` with that login, as for any
   home.

A retry finds the repository still unborn (no root) and gets the same
login. A repository already born (holding its root) is adopted only if its
root names the same id, with nothing written. One whose id is another
volume's is refused (`FailedPrecondition`), as are a wrong or old install
login and a path of another install. An unreachable server, or a fault on
its side (HTTP 500), is `Unavailable`, and retried. A volume name over 245
bytes is `InvalidArgument`: the server's file names hold it. At NodePublish the
kubelet hands the driver the volume's Secret: the driver refuses one whose
username is not `<install>/<volume>` of the PV's context, stores it under
the node state (0600), and names it, with the server's URL and CA, in a
settings file each host of the volume includes before the profile. That
file sets `agentfs.patchRemote = none`: no producer holds a volume's login,
so a volume homed on the server takes patches only if its profile names
another remote as the patch remote. Both files go with the volume's cache
once it leaves the node, so a node the volume left holds no login to its
repository.

Deleting a claim keeps the repository, its login file on the server and its
Secret.
**A recreated claim** gets a new PV, so a new volume: it never reaches the
old history by itself. To attach a kept volume, follow
[home-server.md](runbooks/home-server.md#attaching-a-kept-volume). Two
installs may share one server: each names its repositories under its own
install, and one's login reaches nothing of the other's.

**Create.** CreateVolume runs `agentfs init --home <remote>` in a scratch
state area under the node state, which it removes after: the volume's Root
commit and rows reach the home in one atomic push, every ref expected
absent, the volume's id a name-based UUID (version 5) of the handle
(`--volume-id`). The node keeps nothing. A retry on any node computes the
same id, finds the prefix and adopts it, once the home shows it still
advertises `atomic`; a prefix whose root names another id is another
volume's, and the create is refused (`FailedPrecondition`).
It answers the volume's id in the context (`volumeId`, beside `homeRemote`)
and the plugin's topology, so the scheduler puts the pod only on a node
whose kubelet has the plugin's label: one where the plugin has registered.
Nothing here removes that label when the plugin leaves a node (untested
whether the kubelet does): remove it by hand from a node that no longer runs
the plugin. The PV's handle, its CSI volume id, is
`<pv>.home-<remote>`: every node knows a remote-backed volume from it alone,
which DeleteVolume and a fork class's source carry. Only ReadWriteOncePod is
accepted; an unreachable home, an SSH home and one that does not advertise
`atomic` are `FailedPrecondition`. A fork class of a remote-backed source is
refused on every node, `InvalidArgument` (`forks of remote-backed volumes
are not built`): a fork claim pins its pod to its source's node, and a live
fork view would hold the source's planned stop. A static PV of a
remote-backed volume must take a handle of the same form, so that every
node knows it, and the admission policy admits no other from a node.

**One PV per volume.** Give each remote-backed volume one PV. Two PVs with
one `volumeId` would be two claims on one cache. A node refuses a second
handle of a volume whose first it holds (NodePublish, `FailedPrecondition`),
but the driver reads no PVs, so two PVs used on two nodes are not seen.

**A published branch belongs to one volume.** Every volume of a class
shares its home, so a profile whose home remote sets `agentfsRootBranch`
would have every volume push that one branch. CreateVolume refuses such a
class (`InvalidArgument`); name a published branch on a mirror of a single
volume's profile instead.

**Start.** NodePublish writes the claim's `csi.json` (kind `remote`, with the
home and id) and starts the host with `--home`, staged for the pod
(`--staged-for <namespace>/<pod>/<uid>`), with the profile's rule files,
which are installed into a cache already on the node at every start, so a
changed profile reaches it. The host then:

| The node's cache | The home | The host |
|---|---|---|
| staged for this pod's uid | not asked | serves the cache: a host crash or a plugin restart. Its stage push landed before it first served |
| none | the prefix carries the id, and `holder` names another pod, released or held, or none | takes the line for the pod (`holder` written leased at the value read; `tree LineTaken: <volume>: the home <remote>'s holder names pod <uid> ...`), then lays out as the next row |
| none | `holder` names this pod, held | fetches `line` by name with its full history, lays the cache out at its root with every counter past the highest that history carries, records `VolumeStaged` for the pod and pushes it, leased at the line it fetched, and serves only once that push lands (`tree CacheLaidOut: <volume>: at <root> of the home <remote>; its stage is on the line`) |
| staged for another pod | not asked | waits (`tree StartWaits: OtherHoldsCache`): the plugin lets that pod's cache leave first |
| any | unreachable, redirected, no line, or another volume's | waits: exits 69 with nothing written (`tree StartWaits: <why>`), NodePublish answers `Unavailable` naming the reason (a redirect: set the home remote's URL to the one it redirects to), and the kubelet retries |

Through the driver, a node's cache for an older pod leaves before a new pod
is served there: a rebooted node's kubelet unpublishes the old pod, whose
leaving releases the line on the home and removes the cache, and a
restarted plugin lets a cache no record names leave the same way; the new
pod then takes the line and lays out. A leaving (`--leaving`) starts as its
cache's own hold, the pod uid of its last `VolumeStaged`, and resumes the
cache as it was left, recording no stage of its own: a leaving whose
release had landed finds it and writes nothing.

A start serves only once its stage push lands (the owner, 2026-12-08: "Q1.
Wait"). If the push does not land (the home refused it, or the old holder's
last push moved the line after this start fetched it), the cache, never
served, is removed and the start waits (`tree StageNotLanded`, then `tree
StartWaits`); the kubelet's retry finds `holder` still its own and lays out
again without taking it again. A take that loses its lease (another take, or
a release) reads the home again, at most four times, then waits (`tree
StartRaced`, `StartWaits: Raced`). A stage leased at the line it laid out
from never takes in what another writer put on the line after it: a line
moved past it, by any ref, ends the stage as a moved line, and the next
start lays out again. A stage another start's take overtook saves nothing
under `fenced/`: its cache was never served.

A lay-out writes `<state>.laying-out` (durably) before it starts and removes
it once the stage push landed. A start that finds it removes the cache,
which holds nothing the home lacks, and starts as with none (`tree
CacheNeverStaged`). The lay-out syncs every directory it writes before the
stage push. Every lay-out records its own `VolumeStaged`, even over a row
staged for a pod that died. The history is whole (the owner, 2026-12-08:
"Q2. Full history"): every lay-out fetches it, and a restore, a revert or a
patch on an older base reaches commits made before the move. Database groups
are laid out whole at their last recorded point.

**A planned move.** NodeUnpublish closes the view, keeps the published record
marked `leaving` and answers `Aborted`. Its host drains the volume, then
pushes until the home's line holds every recorded change, `VolumeReleased`
included, and `holder` names its pod released, with no deadline, and exits
0; then the volume directory and then
the record are removed (`volume <pv> left this node: ...`), and the next
NodeUnpublish answers OK. Until then the old pod stays `Terminating`, and a
drain ends only once the home holds everything.

The new pod waits for the same moment at the attach step (§2, §7).
Kubernetes attaches a ReadWriteOncePod volume to one node at a time, and
detaches it from the old node only once that node's kubelet no longer
reports it in use, which is after NodeUnpublish answered OK. The scheduler
may place the new pod on another node earlier (it stops counting a pod
whose phase is `Succeeded` or `Failed`, which the kubelet sets before it
unpublishes the pod's volumes), but there the pod stays
`ContainerCreating` with a `FailedAttachVolume` event, and its node starts
no host, until the old node's leaving has settled. Its start then lays out
at the old pod's last change. A plain `kubectl drain`, a deleted pod or a
rollout of a `Recreate` Deployment is enough: nothing is cordoned. The
fences stay for the detaches Kubernetes forces (a node's death, or a planned
move held until its node turned unready, below): a start whose stage push
does not land removes its cache and waits (`tree StageNotLanded`), and a
push of a pod `holder` no longer names lands only as saves under
`fenced/<its hold>/` (`tree PushFenced`).
A host that stops short is started again
with `--leaving` after a backoff, and a restarted plugin resumes every
`leaving` record the same way. A recorded view the restarted host refuses
to open again leaves the same way, never dropped, and a volume whose last
view closed leaves on its own task, so neither holds the plugin's other
calls while its home settles. The record is marked `leaving` before the
target is removed, and a restarted plugin that finds a remote-backed view
whose target is gone lets it leave the same way, never drops it: a cache
is removed only once its host exits 0, and a host whose stop ended without
the home settled exits non-zero. The volume directory goes before the record,
its state area renamed `state.settled` first, so a crash mid-removal leaves
no cache a host could serve. A restarted plugin that finds a remote-backed
cache no record names (an open that failed after its lay-out) lets it leave
the same way, answering a publish of it `Aborted` until it is gone
(`reconciled: ... N orphan cache(s) leaving`); a remote-backed volume
directory with no cache is removed.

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
takes the line from the dead pod (`holder` names it, held: a forced move)
and lays its cache out at the last change the line holds. Whatever the dead
node recorded after its last push is not on that line. If the node comes
back with its host still running, every push it makes saves only what the
line lacks, under `fenced/<hold>/`, and never moves the line, the root or
the published branch, nor reaches a mirror (`tree PushFenced` in its plugin
log). When its kubelet unpublishes the old pod, the leaving saves the tail
the same way and removes the cache. The profile's other mirrors are sent
only values the home's line held ([remotes](remotes.md#homes)), so none
holds a tail the line lacks; a mirror that only lagged catches up from the
new cache, which holds the whole history. Read and
recover the saves with [runbooks/divergence.md](runbooks/divergence.md#a-dead-nodes-tail).
The driver does not hold a dead node's volume for an operator: the tail is
lost to the line either way, so the claim moves once Kubernetes frees it
(the owner, 2026-12-08, in [OWNER-GUIDANCE.md](../OWNER-GUIDANCE.md)).

**Deleting a claim** removes nothing: the volume stays on its home, under
its prefix (on the chart's git server, its repository, login and Secret
stay too: [home-server.md](runbooks/home-server.md#removing-a-kept-volume)). Every node's provisioner may call DeleteVolume for a PV whose
node affinity names only the plugin's key, which every plugin node carries,
and every node answers OK, logs `kept volume <id> on
<remote>: ...` and removes nothing; only a node where the claim is still
published refuses it (`FailedPrecondition`). A cache no published record
names is left to the plugin's next start, which settles it. Remove a prefix from the home by hand when its
history is no longer wanted. The admission policy admits this driver's PVs
whose handle is `<pv>.home-<homeRemote>` and that carry a `volumeId`, with
no node affinity but the plugin's key, so any node's provisioner may create
or delete them; their history is on the home (§10).

**Alarms.** Each host of a remote-backed volume exports its home's
figures ([telemetry](telemetry.md#metrics)), flushed at its exit, so a
leaving's figures reach the collector too:

| Metric | Alert | Means |
|---|---|---|
| `agentfs.home.unsettled_age` | `AgentfsHomeUnsettled`, past 15 minutes | the home's line has not held every recorded change, a fenced writer included: [stuck-pushes.md](runbooks/stuck-pushes.md#homes), including forcing a stuck leaving to end |
| `agentfs.home.fenced_saves` | `AgentfsHomeFencedSaves`, at its first count | a forced move: this host's changes reached the home only under `fenced/<hold>/`, not on the line: [divergence.md](runbooks/divergence.md#a-dead-nodes-tail) |
| `agentfs.home.stops_refused{reason}` | `AgentfsHomeStopRefused`, at its first count | a planned stop was refused and the cache kept: `forks_live`, a fork not dropped ([stuck-pushes.md](runbooks/stuck-pushes.md#a-fork-that-keeps-a-stop-from-settling)); `unsettled`, the stop ended without the home settled |
| `agentfs.home.forks_left` | `AgentfsHomeForksLeft` | the lay-out left forks' rows on the home: their unlanded changes are not in the cache ([stuck-pushes.md](runbooks/stuck-pushes.md#a-fork-that-keeps-a-stop-from-settling)) |

The node plugin itself exports no metrics: a leaving that keeps failing
alarms through its hosts' figures, each run's flushed at its exit.

**Where the home runs.** A home that is down holds every drain of its
volumes: the drain waits until it serves again, or until an operator forces
the leaving to end and accepts the loss
([stuck-pushes.md](runbooks/stuck-pushes.md#force-a-stuck-leaving-to-end-and-accept-the-loss)).
The chart's git server, as a home, needs network storage: never node-local
and never an agentfs volume, so that a drain of its node reschedules it and
the stops waiting on it settle once it serves again. A volume's patch
inbox is fetched again from its patch remote at each start: name the home
as the patch remote, so the queue follows the volume, except on the chart's
git server, which queues no patches (above): name another remote there.

**Costs.** The home's push runs the `git` program and the mirrors' run
libgit2: libgit2 never asks for the `atomic` capability
([architecture](architecture.md#technology-choices)). A start fetches the
volume's whole history, every lay-out, a pod replaced on the same node
included, since the plugin removes the cache after each stop; it is not
measured. Each push writes one `line` commit, about 45 bytes for each
carried ref, unreachable after the next push, and a release one `holder`
commit; both stay loose in the cache's `replication/<home>.git` until the
cache is removed (nothing collects them: one file per push).

**Not tested:** homes on GitHub, GitLab or Gitea (their `atomic` is
documented, not run); the no-op DeleteVolume called by every node's
provisioner (read in external-provisioner's source; on kind the one
provisioner that answers is tested). A node's death is tested on kind with
the node's kubelet stopped and its containers running, not with a powered
off node.

