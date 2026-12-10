# Runbook: upgrading the CSI driver

Rolling a new release of the agentfs CSI driver ([csi.md](../csi.md),
[`deploy/csi`](../../deploy/csi), [the chart](../helm.md)) onto a cluster,
and what to do when a node does not take it. Each node runs two agentfs pods
of one image: the node plugin (`agentfs-csi-node`) and the hosts pod
(`agentfs-csi-hosts`), whose host keeper parents every volume's
`agentfs host`. A host's FUSE sessions cannot be handed to another process,
so a node switches to a new release only once none of its volumes is in use
([csi.md](../csi.md#9-operations), "Upgrading"). The sidecar is upgraded
differently ([upgrading-the-sidecar.md](upgrading-the-sidecar.md)).

```sh
plugin_pod() { kubectl -n agentfs-csi get pod -l app.kubernetes.io/name=agentfs-csi-node \
  --field-selector spec.nodeName="$1" -o name; }
hosts_pod() { kubectl -n agentfs-csi get pod -l app.kubernetes.io/name=agentfs-csi-hosts \
  --field-selector spec.nodeName="$1" -o name; }
plugin_log() { kubectl -n agentfs-csi logs "$(plugin_pod "$1")" -c agentfs-csi; }
```

## Before

1. **Pick the release by version**: a release's chart, whose images default
   to its version, `ghcr.io/mcurcio/agentfs:X.Y.Z`; with `deploy/csi`, that
   tag, or a main preview's commit tag; never `latest`. A digest
   (`image.digest`) is optional and pins the content as well. `deploy/csi`
   names the repository's version, which has no image until it is
   released: from `main`, pin a commit's image
   (`kustomize edit set image ghcr.io/mcurcio/agentfs=ghcr.io/mcurcio/agentfs:<40-char sha>`). The plugin
   and the hosts pod must run the same image: the plugin drives only a
   keeper whose `agentfs-csi` binary has its own SHA-256, so a re-tagged
   image is the same release and a rebuilt one is not.
2. **Know which nodes are busy.** A node switches only once no pod on it
   uses an agentfs volume. Each host's `agentfs.host.open_files` and
   `agentfs.host.quiet` ([telemetry](../telemetry.md)) show how often its
   volume has nothing open.

## Upgrade

1. **Apply the release**: from `deploy/csi`, pin the new image
   (`kustomize edit set image ghcr.io/mcurcio/agentfs=ghcr.io/mcurcio/agentfs:<version or 40-char sha>`;
   `kustomize edit` changes the kustomization of the directory it runs in)
   and `kubectl apply -k .`, or `helm upgrade` with the new chart. A
   checkout of `main` names a version no image has until it is released
   ([csi.md](../csi.md#4-install)), so a bare `kubectl apply -k deploy/csi`
   from it leaves every replaced pod in `ImagePullBackOff`. Both
   DaemonSets are `updateStrategy: OnDelete`, so no pod is replaced by a
   controller. Change the hosts DaemonSet no later than the plugin's: both
   commands apply `agentfs-csi-hosts` before `agentfs-csi-node`. With
   `kubectl set image`, set `daemonset/agentfs-csi-hosts` first; a plugin
   rolled alone onto a new release meets a keeper it refuses
   ([below](#a-plugin-refuses-its-hosts-pod)).
2. **Watch each node.** Its plugin logs one of:
   - `the hosts pod is older than its DaemonSet: node <node> switches to the
     new release once nothing holds it; held by the host of volume <v>, ...`:
     the node waits for the volumes it names.
   - `nothing holds node <node>: it switches to the new release, ...`, then
     `deleting the hosts pod <pod> for the node's switch` and `deleting this
     plugin's pod <pod> ...`: the node switches. Starts on the node answer
     `UNAVAILABLE` for those seconds, and the kubelet retries them.
3. **Let busy nodes switch.** Drain each node that still waits
   (`kubectl drain <node> --ignore-daemonsets`), or restart the workloads
   that use its volumes, then uncordon it. A node-homed volume's pod waits
   `Pending` for its node while it is drained
   ([csi.md](../csi.md#12-limitations)); a remote-backed volume's pod moves
   ([csi.md](../csi.md#15-remote-backed-volumes)).
4. **Check.** Every agentfs pod runs the new image:

   ```sh
   kubectl -n agentfs-csi get pod -o custom-columns=NAME:.metadata.name,NODE:.spec.nodeName,IMAGE:.spec.containers[0].image
   ```

   A new plugin logs `connected to the host keeper: <n> host(s) running`
   and `reconciled: ...`; the new keeper `host keeper serving <n> host(s)
   on <socket>`.

A change only to the plugin's pod (one of its sidecars, its own flags) needs
none of this: the plugin, outdated alone, deletes its own pod once the
hosts DaemonSet's controller has taken its newest template (so a release
applied to both DaemonSets is never taken for a plugin-only change), and the
new one reconnects to the running hosts. Every open file stays open.

**Never delete a node's plugin pod by hand during an upgrade.** A new plugin
of a new release meets the old keeper; with hosts running it refuses them
([below](#a-plugin-refuses-its-hosts-pod)). Deleting a plugin pod outside an
upgrade is safe: the new plugin reconnects.

## A node that does not switch

- **It waits for its holders.** The plugin's `held by` line names each
  volume whose host runs, or each `agentfs init` running. Stop the pods of
  those volumes, or drain the node.
- **The plugin cannot watch its pods.** Its log at start says `this node
  does not switch to a new release by itself: <why>` (no token, the Role
  `agentfs-csi-node-switch` missing), or `the watch of this node's agentfs
  pods stopped: <why>; it starts again in <delay>`. A delete refused names
  the admission policy `agentfs-node-switch` (`<pod> was not deleted: ...`).
  Fix the RBAC or the policy from `deploy/csi`, or switch the node by hand:
  drain it, delete its hosts pod, then its plugin pod, and uncordon it.

## A plugin refuses its hosts pod

**Symptoms.** A node plugin pod restarts again and again, logging `the host
keeper on this node runs release <r>, this plugin <r>: the node plugin and
the hosts pod run one release; ...`. The node's open files are untouched,
but no new mount on the node starts.

**Cause.** The plugin pod was replaced with a new release while the old
keeper still runs hosts: deleted by hand, or the plugin's DaemonSet changed
before the hosts DaemonSet. A keeper with no host is switched at once and
never shows this.

**One image, two builds.** When the log says instead `node <n>: this
plugin's agentfs-csi (sha256 <12 hex>) is another build than the host
keeper's (sha256 <12 hex>), yet both pods run their DaemonSets' current
templates and name one image, <image>: it was re-pushed or re-resolved (a
mutable tag such as latest)`, no release was applied: both DaemonSets name
a moving tag, and a container restart pulled a newer build. Pin the image
by version or digest in both DaemonSets (the hosts DaemonSet first), then
let the node switch: stop the node's agentfs workloads (or drain it),
delete its hosts pod, then its plugin pod, and uncordon it. Recovery 2
below does the same.

**Two images.** When it says `... (sha256 <12 hex>, image <a>) is another
build than the host keeper's (sha256 <12 hex>, image <b>): the two
DaemonSets name different images`, one DaemonSet was changed without the
other. Apply one release to both, hosts first; the node then switches as
in [Upgrade](#upgrade).

**Recovery**, either:

1. Bring the plugin back to the hosts pod's release: set the plugin
   DaemonSet's image back, delete the refusing pod, and apply the release
   again, hosts first.
2. Or switch the node by hand once its workloads can stop: drain the node,
   delete its hosts pod (this cuts every mount on the node that is still in
   use), and uncordon it. The new keeper is of the plugin's release, and
   the plugin opens every recorded view again.

## From a release without the hosts pod

A release before the hosts pod has one DaemonSet, whose plugin parents its
hosts itself and has no switch. It also has no attach step: its CSIDriver
says `attachRequired: false`, which is immutable, so delete the CSIDriver
before applying the new release ([csi.md](../csi.md#3-requirements)):

```sh
# Pin an image that exists first (Upgrade, step 1): a pod replaced with an
# image that cannot be pulled leaves its node with no driver.
(cd deploy/csi &&
  kustomize edit set image ghcr.io/mcurcio/agentfs=ghcr.io/mcurcio/agentfs:<version or 40-char sha>)
kubectl delete csidriver agentfs.mcurcio.github.io
kubectl apply -k deploy/csi    # or helm upgrade
```

Applying the new release creates the hosts DaemonSet, whose pods start on
every node at once and run no host; the old plugin pods keep their hosts.
The old release's volumes keep their old volume context, which the new
driver reads as volumes on their nodes: their pods attach and mount on
those nodes. Roll each node once by hand:

```sh
sel=app.kubernetes.io/name=agentfs-csi-node
for node in <nodes>; do
  kubectl drain "$node" --ignore-daemonsets   # or stop the node's agentfs workloads
  old=$(kubectl -n agentfs-csi get pod -l "$sel" \
    --field-selector spec.nodeName="$node" -o name)
  kubectl -n agentfs-csi delete "$old"
  # The replacement must exist before waiting on it: a wait that matches
  # no pod, or the old one, returns at once.
  until new=$(kubectl -n agentfs-csi get pod -l "$sel" \
      --field-selector spec.nodeName="$node" -o name) &&
    [ -n "$new" ] && [ "$new" != "$old" ]; do sleep 2; done
  kubectl -n agentfs-csi wait "$new" --for=condition=Ready --timeout=5m
  kubectl uncordon "$node"
done
```

Both releases label the plugin pod `app.kubernetes.io/name=agentfs-csi-node`.

Deleting an old plugin pod stops its hosts, as that release always did, so
drain the node or stop its agentfs workloads first. A pod still using one
of its volumes keeps a dead mount: its reads fail with `ENOTCONN` (`Transport
endpoint is not connected`) until the pod is deleted or restarted. The new
plugin opens the view again at the kubelet's target, but a container
without `mountPropagation: HostToContainer` on that volume never sees the
new mount. Later releases switch by themselves. CI runs this path from
main's driver on one node (`ci/e2e-csi-upgrade-from-main.sh`): the volume
attaches, a new pod reads what the old one wrote, and the history holds
both writes; the pod left running across the upgrade saw `ENOTCONN` on
every read until it was deleted.

## Related

- [csi-recovery.md](csi-recovery.md): a crashed host, a deleted hosts pod,
  a pod that will not mount.
- [csi.md](../csi.md#8-recovery): what each pod's loss does to the node's
  mounts.
