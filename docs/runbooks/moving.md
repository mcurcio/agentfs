# Runbook: moving a CSI volume

The CSI driver runs tree volumes ([csi.md](../csi.md)). Each claim's
volume lives on the disk of the node that created it, for good, and the
driver never serves a volume an older driver made on the recording
engine. This runbook covers both moves an operator makes by hand:

- [moving a recording-format volume onto the tree engine](#moving-a-recording-format-volume-onto-the-tree-engine):
  a claim made before the driver ran tree volumes;
- [moving a tree volume to another node](#moving-a-tree-volume-to-another-node):
  not built for a node-homed volume; its files can be copied, and its history
  does not continue. A remote-backed volume moves by itself.

Throughout, `<base>` is the node plugin's `--base-path` (default
`/var/lib/agentfs-csi/volumes`) and `$NODE_POD` the node plugin pod on the
volume's node:

```sh
NODE_POD=$(kubectl -n agentfs-csi get pod -l app.kubernetes.io/name=agentfs-csi-node \
  --field-selector spec.nodeName=<node> -o name)
```

The PV names its node in `nodeAffinity` (`kubectl get pv <pv> -o yaml`).
Neither procedure is run in CI as written.

## Moving a recording-format volume onto the tree engine

**Symptoms.** After the driver's upgrade, a pod of an old claim waits in
`ContainerCreating` with a `FailedMount` event, or a deleted old claim's
PV stays `Released` with `VolumeFailedDelete` warning events, each
saying:

```text
volume <pv> is a recording-format volume (<base>/<pv>): this driver never serves or deletes it; archive it and remove the directory by hand (docs/runbooks/moving.md)
```

The plugin also names each such directory in its log at start
(`recording-format volume <pv> at <dir> is not served by this driver`).
kube-state-metrics' `kube_persistentvolume_status_phase{phase="Released"}`
can alert on the PVs left this way.

A recording-format directory holds `backing/` (the files the pods saw),
`state/` (its state area; the history is `state/git`, branch
`agentfs/<volume>`) and the old driver's `csi.json`. The volume name is
the PV's `spec.csi.volumeAttributes.volume`. Nothing in this procedure
needs the old driver; run it before or after the upgrade.

1. **Stop the old claim's pods**, so nothing writes the directory.

2. **Commit what the old volume's journal holds**, if anything. The
   recording commands still read a recording state area:

   ```sh
   kubectl -n agentfs-csi exec "$NODE_POD" -c agentfs-csi -- \
     agentfs --state <base>/<pv>/state --root <base>/<pv>/backing flush
   ```

3. **Archive the history**, whole, as a git bundle, and copy it off the
   node:

   ```sh
   kubectl -n agentfs-csi exec "$NODE_POD" -c agentfs-csi -- \
     git --git-dir <base>/<pv>/state/git bundle create /tmp/<pv>.bundle --all
   kubectl -n agentfs-csi cp "${NODE_POD#pod/}":/tmp/<pv>.bundle ./<pv>.bundle -c agentfs-csi
   ```

   Keep it wherever you keep history (a git server:
   `git clone <pv>.bundle`, then push it). Check it with
   `git bundle verify`.

4. **Archive the files** to carry into the new volume. The branch's tip
   holds every recorded file:

   ```sh
   kubectl -n agentfs-csi exec "$NODE_POD" -c agentfs-csi -- \
     git --git-dir <base>/<pv>/state/git archive --format=tar \
       -o /tmp/<pv>.tar agentfs/<volume>
   kubectl -n agentfs-csi cp "${NODE_POD#pod/}":/tmp/<pv>.tar ./<pv>.tar -c agentfs-csi
   ```

   Files history never recorded (ignored or oversize ones) are only in
   `<base>/<pv>/backing`; take them with
   `tar -C <base>/<pv>/backing -cf /tmp/<pv>-backing.tar .` instead if the
   workload needs them.

5. **Create a new claim on a tree class** (any class of the driver, now
   that it runs tree volumes), and a pod that mounts it. A helper pod on
   the same claim must be the only pod: one pod per claim.

6. **Unpack the archive through the new claim's mount**, from that pod,
   so every file is recorded in the new volume's history:

   ```sh
   kubectl -n <ns> cp ./<pv>.tar <pod>:/tmp/<pv>.tar
   kubectl -n <ns> exec <pod> -- tar -C <mount path> -xf /tmp/<pv>.tar
   ```

   Then delete the helper pod and point the workload at the new claim.

7. **Remove the old directory by hand** on the old node, once the bundle
   is safe:

   ```sh
   kubectl -n agentfs-csi exec "$NODE_POD" -c agentfs-csi -- rm -rf <base>/<pv>
   ```

8. **Delete the old claim**, if it is not deleted yet. The provisioner's
   next retry of DeleteVolume finds no volume and succeeds, and the PV
   goes.

What the move costs: the new volume's history starts at the unpacked
files (one save per file the pod wrote); the old history stays in the
bundle, not in the new volume. Ownership, modes beyond the executable
bit, timestamps and extended attributes are what `tar` and the pod's
user give them. Where the old volume pushed to a remote, its branch
`refs/heads/agentfs/<volume>` stays there untouched; the new claim's
volume, under a name of its own, pushes beside it under
`refs/agentfs/<new volume>/v0/` ([remotes](../remotes.md#the-layout-on-a-remote)),
and a remote object naming `agentfsRootBranch` is refused, so it never
meets the old branch ([upgrading-the-sidecar.md](upgrading-the-sidecar.md#the-old-branch-on-the-remote)).

## Moving a tree volume to another node

**A remote-backed volume moves with its pod.** On a class with
`homeRemote`, a plain `kubectl drain` or a deleted pod moves the volume, with
nothing cordoned: the old node's host releases the volume's line once the
home holds every recorded change, and only then does Kubernetes attach the volume to the new
node, which lays its cache out from the home
([csi](../csi.md#15-remote-backed-volumes)). Nothing here applies to it.

- **The new pod waits in `ContainerCreating`** with a `FailedAttachVolume`
  event (`Multi-Attach error for volume ...`, or `Waiting for detach for
  volume ...` once the old pod is gone) while the old node's cache is leaving. That is the move waiting for the home, not a fault:
  `kubectl get volumeattachment` shows the volume still attached to the old
  node until its pod is gone.
- **A drain that does not end** is a home that does not take the release:
  read the old node's cache phase and plugin log for `tree HomeUnreachable`,
  `tree HomeWriteUnresolved` and `tree HomeForksLive` lines
  ([stuck pushes](stuck-pushes.md#homes)). The new pod
  waits with it. Kubernetes never detaches a volume by force from a Ready
  node, so the wait has no deadline; but if the old node turns unready
  more than six minutes after its pod left, the volume is detached by force
  and the move becomes a forced one: the new pod lays out at what the home
  holds, and the old node's tail lands later only as saves under
  `fenced/<its pod uid>/` ([divergence](divergence.md#a-dead-nodes-tail)). Keep the
  node Ready until the drain ends, or run kube-controller-manager with
  `--disable-force-detach-on-timeout` ([csi](../csi.md#15-remote-backed-volumes)).
- **Reboot a node only after a drain.** Where the kubelet runs graceful
  node shutdown, a reboot without a drain terminates the pod and starts the
  move, but the leaving stops with the node. A node back within six minutes
  starts a host for the leaving cache and goes on; one down longer has the volume detached by
  force, a forced move as above (`AgentfsHomeFencedSaves` fires once the old
  node's tail lands under `fenced/`). A drain's leaving runs while the node
  is Ready, so `kubectl drain` first, then reboot.
- **No controller** (`agentfs-csi-controller` not Ready): no volume of the
  driver is attached, so every new pod of the driver's volumes waits in
  `ContainerCreating`; running pods go on. Read its `csi-attacher` log.

**A lay-out cut short** needs nothing: the cache's phase record says
`laying_out`, and the next host resumes from it: a take still pending is
judged by reading the line, a lay-out with no take landed settles, and an
earlier lay-out's state area is removed before the next one
([csi](../csi.md#15-remote-backed-volumes)). At plugin start every cache
whose record is not settled gets a host. A node that died and came back
saves its tail under `fenced/<its pod uid>/`
([divergence](divergence.md#a-dead-nodes-tail)).

### A remote-backed volume under a new claim

A claim deleted and created again under the same name gets a new PV, so a
new, empty volume; the old volume's history stays on its home under its
prefix, and no PV names it any more (DeleteVolume removes nothing from a
home). To bind the old volume to a claim again, write a static PV for it.
This procedure is not tested on kind.

1. Find the prefix on the home. The class's default `volumeName` is
   `<namespace>.<claim>.<pv>` (on the chart's git server, follow
   [home-server.md](home-server.md#attaching-a-kept-volume) instead):

   ```sh
   git ls-remote "$HOME_URL" 'refs/agentfs/<namespace>.<claim>.*/v0/root'
   ```

   The volume's name is the part between `refs/agentfs/` and `/v0/root`;
   its last part, `<pv>`, is the old PV's name.
2. Read the volume's id from its root:

   ```sh
   git --git-dir "$SCRATCH" fetch -q "$HOME_URL" "refs/agentfs/$VOL/v0/root"
   git --git-dir "$SCRATCH" log -1 --format='%(trailers:key=Agentfs-Volume-Id,valueonly)' FETCH_HEAD
   ```

3. Make sure no node serves it (`kubectl get volumeattachment` names no
   handle `<id>`), then create the PV, bound to the new claim, and
   the claim, which names the PV:

   ```yaml
   apiVersion: v1
   kind: PersistentVolume
   metadata:
     name: <pv>
   spec:
     capacity: { storage: 1Gi }
     accessModes: [ReadWriteOncePod]
     persistentVolumeReclaimPolicy: Delete
     storageClassName: ""
     claimRef: { namespace: <namespace>, name: <claim> }
     nodeAffinity:
       required:
         nodeSelectorTerms:
           - matchExpressions:
               - key: topology.agentfs.mcurcio.github.io/plugin
                 operator: In
                 values: ["true"]
     csi:
       driver: agentfs.mcurcio.github.io
       volumeHandle: <the id from step 2>
       volumeAttributes:
         mirrors: <the class's mirrors, sorted, comma-separated; "" for none>
         patchRemote: <the class's patchRemote: none, the home or a mirror>
         exclude: <the old claim's exclude annotation; "" for none>
         attributes: <the old claim's attributes annotation; "" for none>
         sqlite: "true"
         identity: '{"version":1,"volume":{"name":"<namespace>.<claim>.<pv>","id":"<the id from step 2>"},"home":{"kind":"remote","remote":"<remote>"},"serverMirror":null}'
   ---
   apiVersion: v1
   kind: PersistentVolumeClaim
   metadata: { namespace: <namespace>, name: <claim> }
   spec:
     accessModes: [ReadWriteOncePod]
     storageClassName: ""
     volumeName: <pv>
     resources: { requests: { storage: 1Gi } }
   ```

   All six keys are required, even empty; a rule text of several lines
   goes as a `|` block. An `exclude`, `attributes` or `sqlite` annotation on
   the new claim wins over the PV's value. The handle must be the
   identity's id, and the identity the record's one fixed form, fields in
   this order
   ([configuration](../configuration.md#the-csi-driver-agentfs-csi)).
   The first pod takes the line and lays the volume out with its whole
   history. Deleting this claim again removes nothing from the home.

### A node-homed volume

**A node-homed volume does not move.** It never leaves its node, and a class
with `startFrom` is refused (`startFrom is not built on tree volumes`).
Draining or losing the node leaves its pods `Pending`. To move to a
remote-backed class, copy the files into a claim of that class as below.

While the node is up, copy the files out through the volume's mount into
a new claim on the other node:

1. Stop the workload, then run one pod on the old claim (on the old node)
   and archive its mount:
   `kubectl -n <ns> exec <pod> -- tar -C <mount path> -cf /tmp/files.tar .`
   and `kubectl cp` it out.
2. Archive the history if you want it:
   `git --git-dir <base>/<pv>/state/history.git bundle create /tmp/<pv>.bundle --all`
   in the old node's plugin pod, as above.
3. Create a new claim whose first pod is scheduled on the other node, and
   unpack the files through its mount, as in step 6 above.
4. Delete the old claim: DeleteVolume keeps its directory on the old node
   (`csi.retained.json`). Remove `<base>/<pv>` there by hand once you no
   longer need it.

The new volume's history starts at the copied files; the old one's does
not continue. Give the new claim's volume its own name (the default
`volumeName` holds the PV name, so it does): it pushes under its own prefix
on its class's remotes, beside the old volume's refs, which stay there
([remotes](../remotes.md#the-layout-on-a-remote)). A volume on a node that
is lost for good keeps on its remotes what its last push reached: the
prefix's `root` and rows, read with plain git in any repository:
`git fetch <url> 'refs/agentfs/<volume>/v0/*:refs/agentfs/<volume>/v0/*'`,
then `git log refs/agentfs/<volume>/v0/root`.
Records after that push are lost with the disk, and so is all of a volume
whose class names no remote.

## Related

- [csi-recovery.md](csi-recovery.md): crashed hosts and node plugins on a
  node that is still up.
- [csi.md](../csi.md#11-where-volumes-live): where volumes live.
