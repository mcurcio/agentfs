# Runbook: a volume on a disk of its own

A class with `baseStorageClass` gives each volume a disk of its own, which
follows its pod between nodes
([csi.md](../csi.md#16-volumes-on-a-disk-of-their-own)). Everything the driver
keeps for the disks is in one namespace, `agentfs-disks` by default:

- the disk's claim, `agentfs-disk-<volume id>`;
- while a node has the disk, a *helper* pod on that node,
  `disk-<volume id>-<hash of the node's name>-0`, made by a StatefulSet. `-o
  wide` below shows the node. It keeps the disk mounted, and holds a finalizer, `agentfs.mcurcio.github.io/disk-in-use`,
  that comes off only once that node has let the disk go.

Find a volume's: its id is the `volumeHandle` of the workload's
PersistentVolume.

```sh
kubectl get pv "$(kubectl get pvc -n <namespace> <claim> -o jsonpath='{.spec.volumeName}')" \
  -o jsonpath='{.spec.csi.volumeHandle}{"\n"}'
kubectl get pvc,statefulset,pod -n agentfs-disks -l agentfs.mcurcio.github.io/volume=<volume id> -o wide
```

Never delete a helper or take its finalizer off to hurry a move. The
finalizer is what keeps two nodes from writing one disk, and a filesystem
written by two nodes at once is destroyed.

## A new claim's pod stays Pending

**It shows as** a pod that stays `Pending` with its claim, and a
`FailedScheduling` event on the pod. The class allows only nodes with the label
`topology.agentfs.mcurcio.github.io/disk`:

```sh
kubectl get nodes -L topology.agentfs.mcurcio.github.io/disk
```

- **No node has it:** no node's plugin can keep such volumes yet. Either every
  node is still on an older release, and a node switches once no pod on it uses
  an agentfs volume, or `disks.enabled` is off.
- **Some have it, and the pod may not run there:** its node selector, affinity,
  taints or resources keep it off those nodes. The event counts the nodes each
  reason rules out.

The pod starts by itself once a node fits.

## A node stopped answering

**It shows as** a pod that stays in `ContainerCreating` on its new node, and an
event `DiskNotFree` on its claim that names the old node.

The driver cannot tell a dead node from one that only lost its network and
still writes. So nothing moves until you say which it is. In this order:

1. **Power the node off**, or make sure that it is. A node that only looks dead
   may still be writing the disk.
2. **Say so:**

   ```sh
   kubectl taint nodes <node> node.kubernetes.io/out-of-service=nodeshutdown:NoExecute
   ```

   Kubernetes and the driver both read this taint as "this node is off". The
   disk moves and the pod starts, with everything the volume had made durable.
   The taint counts only while the node is not Ready: a node that answers is
   running, whatever its taints say.

   Do not delete the Node object to free a disk. The driver reads that as "this
   node is off" too, and it proves no more than the taint does.
3. **Before the node comes back**, take the taint off:

   ```sh
   kubectl taint nodes <node> node.kubernetes.io/out-of-service-
   ```

If the node is alive after all, do not taint it. Once it answers again, the
move goes on by itself.

## The disk stays in use

**It shows as** a drain that does not end, or a pod waiting for its disk, and an
event `DiskStillInUse` on the claim. The old node's kernel still has the disk's
filesystem open, or the closed view the pod had of the volume. The event names
the processes that have either mounted, and where, or a file of it open.

Usually this is another privileged container with a private copy of the
node's mounts, taken while the disk was mounted: a monitoring or backup agent
that mounts `/` or `/var/lib/kubelet` without `mountPropagation:
HostToContainer`. Restart that pod, and the drain goes on by itself. Then give
its mount `HostToContainer`, or it happens again.

If the event names no process, the kernel itself is still busy, most often
with writes to a storage server that does not answer. It ends when the storage
does. A reboot of the node also ends it.

## The disk is mounted again and again

**It shows as** the lines `its host did not end cleanly, so its disk is mounted
afresh` in the node plugin's log. A host that is killed, or that could not make
a write durable, may leave the kernel with data it dropped without telling
anyone. The driver never starts another host on such a mount.

The claim has an event `VolumeEndedBadly` for each such end. What a program had
fsynced is on the disk; what it wrote after its last fsync may not be.

Once is normal after a crash. When it repeats, read the lines before it: the
host's own, prefixed `[host <volume id>]`, say why it ends. With a storage
server that does not answer it repeats, more and more slowly, until the storage
is back, and the volume then opens by itself.

## The disk is blank

`a volume was made on its disk once, and the disk is blank`: the volume was
there and is not now, for example because the disk was made again under the
same name. The driver makes no empty volume in its place. Restore the disk from
the storage's own snapshot or backup. To begin again with an empty volume, make
a new claim.

## The disk's claim is gone

`its disk's claim agentfs-disk-<volume id> is gone`: someone deleted it from
`agentfs-disks`. The disk itself is kept, as its PersistentVolume is `Retain`.
[Bind it again](#use-a-kept-disk-again), from step 2.

## Disks of deleted claims

Deleting a workload's claim never deletes its disk: the volume lives there, and
no remote is sure to hold all of it. Each deleted claim leaves one disk. List them all, with the
claim each one served:

```sh
kubectl get pvc -n agentfs-disks -o custom-columns='DISK:.metadata.name,NAMESPACE:.metadata.annotations.agentfs\.mcurcio\.github\.io/claim-namespace,CLAIM:.metadata.annotations.agentfs\.mcurcio\.github\.io/claim-name,PV:.spec.volumeName'
```

### Delete a disk for good

Its history goes with it. Check that no PersistentVolume names the volume:

```sh
kubectl get pv -o json | jq -r '.items[] | select(.spec.csi.volumeHandle=="<volume id>") | .metadata.name'
```

When that prints nothing, let the storage delete the disk with its claim:

```sh
pv="$(kubectl get pvc -n agentfs-disks agentfs-disk-<volume id> -o jsonpath='{.spec.volumeName}')"
kubectl patch pv "$pv" -p '{"spec":{"persistentVolumeReclaimPolicy":"Delete"}}'
kubectl delete pvc -n agentfs-disks agentfs-disk-<volume id>
```

### Use a kept disk again

1. While the volume's old PersistentVolume still exists, save it: `kubectl get
   pv <pv> -o yaml`. A static PersistentVolume needs its `volumeHandle` and all
   of its `volumeAttributes` unchanged ([csi.md](../csi.md#5-parameters), "Static
   PVs"). When it is gone, the attributes can be written by hand: the volume's
   name and id are in the file `state/volume` on the disk.
2. If the disk's claim is gone too, make it again: a PersistentVolumeClaim
   `agentfs-disk-<volume id>` in `agentfs-disks`, with the label
   `agentfs.mcurcio.github.io/volume: <volume id>`, the annotation
   `agentfs.mcurcio.github.io/made: "true"`, and `volumeName` naming the disk's
   PersistentVolume. Take the old `claimRef` out of that PersistentVolume first.
3. Make the static PersistentVolume, with this node affinity:

   ```yaml
   nodeAffinity:
     required:
       nodeSelectorTerms:
         - matchExpressions:
             - key: topology.agentfs.mcurcio.github.io/disk
               operator: In
               values: ["true"]
   ```
4. Make a claim whose `volumeName` is that PersistentVolume, and start the
   pod.
