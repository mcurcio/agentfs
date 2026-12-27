# Runbook: recovering CSI volumes

What to do when an agentfs CSI volume misbehaves: a crashed volume host, a
restarted node plugin, a lost hosts pod, a node reboot, a pod that will not
mount, a claim that will not delete. The driver recovers crashes by itself;
this runbook is for checking that it did and for the cases it cannot handle.
Rolling a new release is in [its own runbook](upgrading-the-csi-driver.md). Library:
[kubernetes](../library/kubernetes.md); operator guide:
[csi.md](../csi.md#8-recovery).

Throughout, `$NODE_POD` is the node plugin pod on the node running the
workload, `$HOSTS_POD` that node's hosts pod, and `$PV` the volume's
PersistentVolume name:

```sh
NODE=$(kubectl -n <ns> get pod <pod> -o jsonpath='{.spec.nodeName}')
NODE_POD=$(kubectl -n agentfs-csi get pod -l app.kubernetes.io/name=agentfs-csi-node \
  --field-selector spec.nodeName=$NODE -o name)
HOSTS_POD=$(kubectl -n agentfs-csi get pod -l app.kubernetes.io/name=agentfs-csi-hosts \
  --field-selector spec.nodeName=$NODE -o name)
PV=$(kubectl -n <ns> get pvc <claim> -o jsonpath='{.spec.volumeName}')
plugin_log() { kubectl -n agentfs-csi logs $NODE_POD -c agentfs-csi "$@"; }
hosts_log() { kubectl -n agentfs-csi logs $HOSTS_POD -c agentfs-csi-hosts "$@"; }
in_plugin() { kubectl -n agentfs-csi exec $NODE_POD -c agentfs-csi -- "$@"; }
in_hosts() { kubectl -n agentfs-csi exec $HOSTS_POD -c agentfs-csi-hosts -- "$@"; }
```

## The host per volume

Each volume in use on a node has one `agentfs host` process in that node's
hosts pod, a child of its host keeper: the volume's view host. Every pod's
mount of the volume is a view it serves at the kubelet's target, and a fork
claim's pod is served by its source volume's host. The node plugin decides
every start and stop, and drives each host over its control socket under
`<nodeState>/run/hosts/`.

```sh
in_hosts pgrep -af ' host --launcher csi'
hosts_log | grep "\[host $PV\]"
```

A host logs its settings that are not built (`not built: <key>
(<capability>): ...`) at each start; that is expected, not a fault.

## A crashed host

**Symptoms.** File calls in the volume's pods fail with "Transport
endpoint is not connected" (`ENOTCONN`) for a few seconds.

The plugin starts the host again with backoff (1 s, doubling to
`--backoff-max`, back to 1 s after a minute of uptime). The new host opens
every published view of the volume again, stacked over the dead mount at
each kubelet target, rebinding each view's client so a fork keeps its one
writer, then reconciles.

1. Check the plugin's log: `[host <pv>] exited: <exit>; restarting in 1s`, then
   `published volume <pv> at <target>, over a stale mount`. The crashed
   host's git children hold the volume's lease until each dies, so the
   restart may exit 75 first: the log says `starting the host of volume <pv>
   again: volume <pv> is busy: another process holds its state area; trying
   again once its state area's lease is free`, and the plugin starts it as
   soon as the lease is free. A wait that does not end means another process
   on the node holds the volume.
2. A container without `mountPropagation: HostToContainer` keeps seeing
   the dead mount: restart that container (or its pod).
3. Repeated restarts with growing delays mean the host fails at start: its
   last lines, prefixed `[host <pv>]` in `hosts_log` and quoted in the
   plugin's error, say why (a full disk, a refused setting). Fix the cause;
   the next attempt picks it up.

To test the recovery, kill a host: `in_hosts pkill -9 -f "volumes/$PV/state
host"`.

## A restarted node plugin

A node plugin's restart (a crash, an out-of-memory kill, a `kubectl
delete`, its liveness probe) stops no host, and no pod's open file is
touched. The new plugin waits for the node lock, connects to the host
keeper and reconnects to every running host. Check its log:

```sh
plugin_log | grep -E 'connected to the host keeper|reconnected to the host|reconciled:'
```

`reconnected to the host of volume <pv> (generation <g>): <n> view(s)
served` for each host, then `reconciled: <n> host(s) reconnected, ...`.
While no plugin runs, new mounts on the node wait (`FailedAttachVolume` or
`FailedMount` events naming the driver) and start once it is back.

- **The plugin restarts again and again**, logging `the host keeper on
  this node runs release <r>, this plugin <r>`: the two pods are of
  different releases; or `this plugin's agentfs-csi (sha256 ...) is another
  build than the host keeper's ...`: one moving image tag resolved to two
  builds, or the two DaemonSets name different images ([upgrade
  runbook](upgrading-the-csi-driver.md#a-plugin-refuses-its-hosts-pod)).
- **It waits at start, logging nothing:** another
  plugin process holds the node lock (`<nodeState>/run/supervisor.lock`),
  or no keeper has bound `<nodeState>/run/keeper.sock`. Check that the
  node's hosts pod runs: `kubectl -n agentfs-csi get $HOSTS_POD`.

## A view not served after a restart

**Symptoms.** After a crashed host, a lost hosts pod or a plugin restart,
one pod's file calls keep failing with `ENOTCONN` while the volume's other
views work. `kubectl describe pod` shows nothing new: the kubelet does not
publish a mounted volume again.

**Cause.** The new host refused to open that view again. Its record is
kept, so the host and the node's hold stay until the kubelet's
NodeUnpublish. Find the plugin's lines:

```sh
plugin_log | grep -E 'is not served again|cannot be served again|is served again'
```

- `volume <v>: the view of <pv> at <target> (pod <ns>/<pod>) is not served
  again: <kind>: <message>; its record is kept and the open is tried again
  in <delay>`: a refusal that can pass (`MountFailed`, `Stale`, `Draining`,
  `Stopped`, `NotServing`, `Occupied`). The plugin tries again, the delay
  doubling to `--backoff-max`, and logs `... is served again after <n>
  attempt(s)` once it opens. Fix what `<message>` names (a full disk stops
  a host: [recording failures](recording-failures.md)); the next attempt
  picks it up. A container without `mountPropagation: HostToContainer`
  then needs a restart to see the new mount.
- `... cannot be served again: <kind>: <message>; its record is kept until
  the kubelet's NodeUnpublish: delete the pod to publish it afresh`: a
  refusal asking again does not change (`ForkTaken`, `KeyUnknown`,
  `KeyEnded`, `NestedNotBuilt`, `ApprovalNotBuilt`, `NotHome`), or an
  answer the plugin did not expect. It is not retried.

**Recovery.** Delete the pod (or let its controller replace it). The
kubelet's NodeUnpublish removes the record, detaches the agentfs mounts
left at the target and stops the host once the volume is idle; the new pod is
published afresh. Every change the view took before the restart is
already in the volume's journal.

## A lost hosts pod

**Symptoms.** File calls in every agentfs volume's pods on one node fail
with `ENOTCONN` for some seconds; the plugin's log says `the host keeper is
gone: every host with it; exiting to open the views again`, and the plugin
pod restarts once.

**Cause.** The hosts pod was deleted, evicted or killed, or its keeper died.
Every host ended with it: one with views open left them stale, its journal
holding every change it took.

The plugin's next start waits for the new keeper and gives every volume
with records a new host, which stacks its views over the stale mounts, as
for a crashed host. Check the plugin's log for `reconciled: ... <n> host(s)
started, <m> view(s) opened again` and each `published volume <pv> at
<target>, over a stale mount`. Containers without `HostToContainer` need a
restart. The cut lasts the plugin's restart backoff (at least 10 s) plus the
hosts' starts. Never delete a hosts pod whose node is in use: a new release
switches a node by itself once it is idle
([upgrade runbook](upgrading-the-csi-driver.md)).

## A node reboot

The kubelet publishes the volumes of the pods it restarts, and the
plugin's records from before the reboot are reconciled: those whose target
is gone are dropped (`reconciled: ... N record(s) dropped`).

## A pod that will not mount

**Symptoms.** A pod waits in `ContainerCreating` with a `FailedMount`
event:

- `several pods on one volume are not built`: another pod has the claim.
  Stop it first; use `ReadWriteOncePod` and `strategy: Recreate`
  ([csi.md](../csi.md#6-using-a-volume)).
- `has had its writer`: a fork claim serves one pod for that pod's life.
  Delete the fork claim and make a new one ([csi.md](../csi.md#14-forks)).
- `is a recording-format volume`: a volume an older driver made, never
  served: [moving.md](moving.md).
- `no volume <pv> on node <node> under <base>; the pod waits`: the
  directory is gone from the node's disk (a wiped disk). The volume is
  lost; make a new claim.
- `the host of volume <pv> refused to start` or `exited before it served`,
  with its last lines: fix what they name (a full disk, a remote
  definition refused at boot).
- `the host of volume <pv> speaks host protocol v<n>, this plugin v<m>`:
  the node plugin's image and its `agentfs` binary are of different
  releases. Deploy one image for both; the plugin never starts that host
  again until it is replaced.
- `node <node> is switching to its new release` (`UNAVAILABLE`): the node's
  switch is under way; the kubelet's retry succeeds once both pods are
  replaced ([upgrade runbook](upgrading-the-csi-driver.md)).
- A claim's NodeUnpublish times out (`DeadlineExceeded`), and its retries,
  and the next NodePublish of the same claim, answer `operation pending`
  (`ABORTED`): the host answers a `close` only once the closed view's files
  are released ([host protocol](../library/filesystem.md#the-view-host-command)).
  A process on the node, outside the pod, still holds a file of that view,
  or a container has a private copy of the node's mounts, taken while the
  view was open. After ten seconds the plugin log names it: `its view at
  <target> is still in use: <process> (pid <n>) has it mounted at <path>`.
  Restart that container, and give its mount `mountPropagation:
  HostToContainer`. Only requests about the same mount point, client or fork wait; other
  claims of the volume publish and unpublish as usual. Once
  the holder lets go, the call completes.

## A claim that will not delete

**Symptoms.** A deleted claim's PV stays `Released`, with
`VolumeFailedDelete` events (or lines in the csi-provisioner's log):

- `volume <pv> is in use on this node (published at <target>); nothing
  deleted`: a pod of the volume, or of one of its fork claims, still runs.
  Stop it; the provisioner retries.
- `is a recording-format volume`: archive it and remove its directory by
  hand ([moving.md](moving.md)); the next retry succeeds.
- `the host of volume <pv> did not release it`: the drain failed; its
  lines say why.
- The call never answers (`DeadlineExceeded` in the provisioner's log) and
  the plugin log shows `tree DrainBlocked`: see the next section.

A deleted root claim's volume is kept, never removed: the plugin logs
`kept volume <pv> at <dir>: ...`, and the directory stays with
`csi.retained.json`. Mount it again with a static PV
([csi.md](../csi.md#5-parameters)), or remove `<base>/<pv>` by hand once
its history is archived (`git --git-dir <base>/<pv>/state/history.git
bundle create <file> --all`).

## A host never exits

**Symptoms.** DeleteVolume, or a NodeUnpublish that closes a volume's last
view, never answers; later calls on the volume answer `volume <pv> is busy:
another process holds its state area`. The plugin log has
`[host <pv>] tree DrainBlocked: the release waits for client(s) of another
launcher to end: <label>#<n>@<launcher>/<tree>, ...`.

**Cause.** A host drains by ending launcher `csi`'s clients. A client another
launcher attached and never ended (an operator's `agentfs mount` of the
volume that was killed, launcher `cli`) holds the release, and only its own
launcher ends it.

**Recovery.**

1. Stop the blocked host (it has no view open):
   `in_hosts pkill -9 -f "volumes/$PV/state host"`.
2. For launcher `cli`, run a mount of the volume that ends at once; its drain
   ends `cli`'s clients:

   ```sh
   in_plugin sh -c 'mkdir -p /tmp/end && agentfs --state <base>/<pv>/state mount /tmp/end -- true'
   ```

   For another launcher, run `agentfs host --launcher <launcher>` on the
   volume from that launcher and close its input.
3. The provisioner retries DeleteVolume (or the kubelet NodeUnpublish), and
   the new host releases.

## Related

- [upgrading-the-csi-driver.md](upgrading-the-csi-driver.md): rolling a
  new release onto the nodes.
- [moving.md](moving.md): recording-format volumes, and copying a volume
  to another node.
- [recording-failures.md](recording-failures.md): writes failing with
  `EIO` or `ENOSPC`.
