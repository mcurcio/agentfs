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

## To the producer Secret

A release before the producer Secret kept both of a volume's logins on the
chart's git server in one Secret, `agentfs-home-<pv>`: the writer's as
`username` and `password`, the producer's as `producerUsername` and
`producerPassword`. This release keeps the producer's in its own Secret,
`agentfs-producer-<pv>` (`username` and `password`), so a producer's account
can be granted the producer login without the writer's
([csi.md](../csi.md#15-remote-backed-volumes), "Patches on the server").
Volumes, their repositories, their logins and their PVs are untouched: no
login changes and nothing is rebound.

It is a breaking change with manual steps. The driver creates Secrets only
at CreateVolume, and never reads, changes or removes one, so it does not
move an existing volume's producer login. The steps below do, from an
operator's shell with `kubectl` on the driver's namespace.

1. **Server first.** A create of this release can send the server one
   commit an older release never sent: a create that finds the producer
   Secret an earlier attempt made commits its writer alone and asks the
   server to keep every producer login (`keep`). A server of this release
   honours it. A server of the older release refuses it (400: the create
   answers `FAILED_PRECONDITION` and csi-provisioner retries), so it never
   reads it as a commit that removes the producer Secret's login. Apply the
   release as [above](#upgrade): the git server's StatefulSet restarts on
   the new image at once, while a node plugin switches only once nothing
   holds its node. Wait until the server's `admin` container runs the new
   image before you drain or restart anything to let nodes switch
   (Upgrade, step 3):

   ```sh
   kubectl -n agentfs-csi rollout status statefulset/agentfs-git-server
   kubectl -n agentfs-csi get pod agentfs-git-server-0 -o jsonpath='{.spec.containers[?(@.name=="admin")].image}'
   ```

2. **Give every volume its producer Secret.** Once the server runs this
   release, run this loop. It goes over every PV of the driver, takes `<pv>`
   from the login Secret the PV names (`nodePublishSecretRef`, the kept
   PV's name for a kept volume bound again), and creates
   `agentfs-producer-<pv>` with the producer login its `agentfs-home-<pv>`
   holds, as CreateVolume makes it for a new volume: annotated with its
   repository and labelled as the driver's. A PV whose home Secret holds no
   producer login, or whose producer Secret exists, is passed over, so the
   loop can run again. A kept volume with no PV keeps its Secret: run the
   loop's body with `S=agentfs-home-<pv>`.

<!-- ci: producer-secrets -->
```sh
home_secrets() { kubectl get pv -o jsonpath='{range .items[?(@.spec.csi.driver=="agentfs.mcurcio.github.io")]}{.spec.csi.nodePublishSecretRef.name}{"\n"}{end}' |
  grep '^agentfs-home-' | sort -u; }
field() { kubectl -n agentfs-csi get secret "$1" -o jsonpath="{.data.$2}" 2>/dev/null | base64 -d || true; }
for S in $(home_secrets); do
  PV=${S#agentfs-home-}
  user=$(field "$S" producerUsername) password=$(field "$S" producerPassword)
  [ -n "$user" ] && [ -n "$password" ] || continue
  kubectl -n agentfs-csi get secret "agentfs-producer-$PV" >/dev/null 2>&1 && continue
  repo=$(kubectl -n agentfs-csi get secret "$S" -o jsonpath='{.metadata.annotations.agentfs\.mcurcio\.github\.io/repository}')
  kubectl -n agentfs-csi create -f - <<EOF
apiVersion: v1
kind: Secret
type: Opaque
metadata:
  name: agentfs-producer-$PV
  annotations:
    agentfs.mcurcio.github.io/repository: "$repo"
  labels:
    app.kubernetes.io/managed-by: agentfs-csi
stringData:
  username: "$user"
  password: "$password"
EOF
done
unset user password
```

3. **Point each producer at the new Secret.** A producer that read
   `producerUsername` and `producerPassword` from `agentfs-home-<pv>` reads
   `username` and `password` from `agentfs-producer-<pv>`; narrow its
   account's Role to `get` on that Secret by `resourceNames`.

4. **Then take the producer login out of each writer's Secret.** Once no
   producer reads the old keys, remove them from every home Secret that has
   its producer Secret. Only this step removes them: the driver never
   changes a Secret. Until then they are harmless (whoever reads
   `agentfs-home-<pv>` holds the writer login already), but remove them
   before any producer rotation of the volume
   ([home-server.md](home-server.md#rotating-a-volumes-login)), or they
   keep naming a login the rotation removes.

<!-- ci: producer-old-keys -->
```sh
for S in $(home_secrets); do
  PV=${S#agentfs-home-}
  [ -n "$(field "$S" producerUsername)" ] || continue
  kubectl -n agentfs-csi get secret "agentfs-producer-$PV" >/dev/null 2>&1 || continue
  kubectl -n agentfs-csi patch secret "$S" --type json -p \
    '[{"op":"remove","path":"/data/producerUsername"},{"op":"remove","path":"/data/producerPassword"}]'
done
```

5. **Check that every producer Secret's login is held**, once every node
   runs this release (Upgrade, step 4). With `admin` as in
   [home-server.md](home-server.md):

<!-- ci: producer-check -->
```sh
for S in $(home_secrets); do
  P=agentfs-producer-${S#agentfs-home-}
  user=$(field "$P" username)
  [ -n "$user" ] || { echo "$P: missing"; continue; }
  repo=$(kubectl -n agentfs-csi get secret "$P" -o jsonpath='{.metadata.annotations.agentfs\.mcurcio\.github\.io/repository}')
  logins=$(admin list "${repo%%/*}" | awk -F'\t' -v r="$repo" '$1 == r { sub(/^logins=/, "", $4); print $4 }')
  case ",$logins," in *",$user,"*) ;; *) echo "$P: $user is not held on $repo: rotate it" ;; esac
done
```

   It prints nothing when every producer Secret's login is held. A line
   names a volume whose producer Secret holds a login the server no longer
   has. That is the one race this upgrade accepts: two creates of one claim
   at once on two nodes (a claim rescheduled while a cancelled create still
   runs) while one node still runs the older release. The new release's
   create makes `agentfs-producer-<pv>` first; the older create makes
   `agentfs-home-<pv>`, with its own producer login under the old keys, and
   its commit names both its logins, so the server removes every other
   login of both kinds, the producer Secret's among them. For each volume
   named, remove the old keys (step 4), then rotate its producer login
   ([home-server.md](home-server.md#rotating-a-volumes-login)): `rotate
   begin --kind producer`, the new login into `agentfs-producer-<pv>`, then
   `rotate finish`. Never run `rotate finish --kind producer` without that
   `begin` first, its login written to the Secret: `finish` keeps only the
   newest producer login, and the Secret may name an older one.

CI runs steps 2, 4 and 5 as written (`ci/e2e-chart-server.sh`, step l): a
volume laid out as the older release left it (its producer login in
`agentfs-home-<pv>`, no producer Secret) gets `agentfs-producer-<pv>` with
the same login, which reaches the volume's inbox; its old keys are removed;
the check prints nothing; and once the producer Secret names a login the
server does not hold, the check names it.

## To remote objects

A release before remote objects kept every remote in the ConfigMap
`agentfs-csi-remotes` (the CSI chart's `remotes`, one file per remote, read
through the flag `--remotes-dir`) and their files in a Secret mounted
into the driver's pods: the chart's own `agentfs-csi-credentials`
(`credentials.stringData`), or your `credentials.existingSecret`, which
the chart then did not render. This release has none of them: each remote
is a remote object, the Secret `agentfs-remote-<remote>` with its grant
([csi.md](../csi.md#4-install), "Remotes and credentials"). A node plugin
of this release refuses a start only for a remote-backed volume's home
(`homeRemote`) with no object and no copy on the node (`missing`,
[remote objects](remote-objects.md)); a mirror or patch remote with no
object is dropped from the start: the volume records without it, and the
host raises `AgentfsRemoteDropped`
([remote objects](remote-objects.md#a-mirror-dropped-at-a-start)) until a
start after its object is made. Volumes, their directories and their PVs
are untouched: nothing is rebound.

1. **Make each remote's object and grant before the upgrade.** For each
   file of the ConfigMap, a Secret `agentfs-remote-<remote>` holding:
   `config`, the file's `[remote "<remote>"]` section with every file key
   (`agentfsCredentials`, `agentfsCAInfo`, `agentfsSshKey`,
   `agentfsSshKeyPassphrase`, `agentfsKnownHosts`, `agentfsLfsCredentials`)
   removed; under each removed key's name, the contents of the file it
   named (its key in `agentfs-csi-credentials`, or your
   `credentials.existingSecret`); and `claimNamespaces`, the
   namespaces whose claims use the remote (`*` for any). An
   `agentfsSshAgent` key has no remote-object form: use `agentfsSshKey`.
   Then its grant, a Role and RoleBinding as in
   [`deploy/csi/remote-origin.yaml`](../../deploy/csi/remote-origin.yaml).
   With Helm, install [`charts/agentfs-remote`](../helm.md#remotes) once
   per remote instead (`name`, `config`, `claimNamespaces`, `files`): it
   renders both.
2. **Keep the old objects for the nodes that have not switched.** Each
   node switches only once its volumes are idle (both DaemonSets are
   `OnDelete`), and until then its node plugin and hosts pod are the
   earlier release's, reading the ConfigMap and the Secret through their
   mounts. The chart no longer renders them, so `helm upgrade` would
   delete the ones Helm owns; keep them with Helm's own annotation first:

   ```sh
   kubectl -n agentfs-csi annotate configmap agentfs-csi-remotes helm.sh/resource-policy=keep
   kubectl -n agentfs-csi annotate secret agentfs-csi-credentials helm.sh/resource-policy=keep
   ```

   Annotate the Secret only when Helm owns it, the chart's own
   `agentfs-csi-credentials`: your `credentials.existingSecret` was never
   the chart's, so `helm upgrade` leaves it as it is.
   `kubectl apply -k deploy/csi` deletes nothing, so with the manifests
   they stay as they are. Deleted early, a node that has not switched
   keeps the files its kubelet last wrote, but a credential changed after
   that never reaches its pushes, and a pod of it started again (a node
   reboot) cannot mount the missing objects and stays in
   `ContainerCreating` until its two agentfs pods are deleted, which
   switches the node.
3. **Upgrade** (above). Each node switches once its volumes are idle; a
   volume's next host start reads its remotes' objects and writes the
   node's copies. Until every node has switched:
   - a credential rotated in a remote object reaches only the switched
     nodes: rotate it in `agentfs-csi-credentials`, or your
     `credentials.existingSecret`, too;
   - a claim provisioned on a node that has not switched goes through the
     earlier release's CreateVolume, which reads the ConfigMap and has no
     namespace check: `claimNamespaces` holds only for claims a switched
     node provisions.
4. **Check** that no start is refused or dropped a mirror: `kubectl get
   events -A --field-selector reason=FailedMount` names no remote refusal,
   `AgentfsRemoteDropped` does not fire, and the node plugins' logs have
   no `at this start:` line ([remote objects](remote-objects.md)).
5. **Delete the old objects** once every node runs this release (every
   node plugin and hosts pod on the new image:
   `kubectl -n agentfs-csi get pods -l 'app.kubernetes.io/name in
   (agentfs-csi-node,agentfs-csi-hosts)' -o wide` and their images):
   `kubectl -n agentfs-csi delete configmap agentfs-csi-remotes` and
   `kubectl -n agentfs-csi delete secret agentfs-csi-credentials` (or your
   `credentials.existingSecret`).

CI upgrades main's driver of the release with named profiles this way,
its remote `origin` made as an object before the switch
(`ci/e2e-csi-upgrade-from-main.sh`).

## From a release with named profiles

A release with named profiles kept each class's remotes and rules in the
ConfigMap `agentfs-csi-profiles`, named by the class's `profile`. This
release has no profiles: each remote is a remote object (To remote
objects, above), a class names where history
goes (`homeRemote`, `mirrors`, `patchRemote`) and a claim's annotations
say what is recorded ([csi.md](../csi.md#4-install)). A PV whose
volume context carries `profile` is refused, naming it (`the volume
attribute `profile` is deleted`), by the attach step and by NodePublish,
so its pods stay in `ContainerCreating` until the volume is rebound. The
volume's directory and history on its node are untouched.

First upgrade the driver itself (Upgrade, above), with each profile's
remote sections moved into remote objects, one per remote, as To remote
objects (above) says. A remote object with `agentfsRootBranch` is
refused. Then rebind each volume:

1. **Stop the claim's pods.**
2. **Keep the PV and read what the rebind needs.** A dynamically made PV
   is `Delete`; make it `Retain` so deleting the claim runs no
   DeleteVolume:

   ```sh
   kubectl patch pv <pv> -p '{"spec":{"persistentVolumeReclaimPolicy":"Retain"}}'
   kubectl get pv <pv> -o jsonpath='{.spec.csi.volumeHandle} {.spec.csi.volumeAttributes.identity}'
   kubectl get pv <pv> -o jsonpath='{.spec.nodeAffinity}'
   ```

3. **Delete the claim and the PV.** `kubectl -n <ns> delete pvc <claim>`,
   then `kubectl delete pv <pv>`. With `Retain`, the volume stays on its
   node (or on its home). First check that no VolumeAttachment names the
   PV: a PV deleted while one does stays `Terminating` behind it.

   ```sh
   kubectl get volumeattachment -o jsonpath='{range .items[*]}{.metadata.name} {.spec.source.persistentVolumeName} attached={.status.attached}{"\n"}{end}' | grep <pv>
   ```

   A pod refused on the old PV leaves one with `attached: false`. The
   attach/detach controller removes it once the node's `volumesInUse`
   stops naming the volume; when the refused pod was gone before the
   kubelet reported the volume in use, that waits for the node's next
   full status report, within about 5 minutes. Wait for it, or delete the
   attachment (`kubectl delete volumeattachment <name>`): it attached
   nothing.
4. **Replace the class.** A StorageClass's parameters are immutable:
   delete it and create it again without `profile`, naming the profile's
   remotes as `mirrors` (or `homeRemote`) and its patch remote as
   `patchRemote`. A profile that set no `agentfs.patchRemote` and mirrored
   exactly one remote read its patches from that remote; name it as
   `patchRemote`, since a node-homed class defaults to `none` and its
   patches would stop being fetched with no error. `none` only when the
   profile read patches from no remote.
5. **Bind a static PV to the volume.** The same handle, identity and node
   affinity as the old PV, and all six keys of the context: the class's
   `mirrors` and `patchRemote`, the profile's `.exclude` and `.attributes`
   files as `exclude` and `attributes` (without the SQLite lines, which
   `sqlite: "true"` adds), every key present even when empty
   ([configuration](../configuration.md#the-csi-driver-agentfs-csi)):

   ```yaml
   apiVersion: v1
   kind: PersistentVolume
   metadata: { name: <pv>-rebound }
   spec:
     capacity: { storage: 1Gi }
     accessModes: [ReadWriteOnce]
     persistentVolumeReclaimPolicy: Retain
     storageClassName: <class>
     claimRef: { namespace: <ns>, name: <claim> }
     nodeAffinity: <the old PV's>
     csi:
       driver: agentfs.mcurcio.github.io
       volumeHandle: <the old handle>
       volumeAttributes:
         identity: '<the old identity>'
         mirrors: origin
         patchRemote: none
         exclude: |
           *.log
         attributes: ""
         sqlite: "true"
   ```

6. **Claim it again** with `volumeName: <pv>-rebound` and the same name,
   class and access mode. Put the same rule texts in the claim's
   `agentfs.mcurcio.github.io/` annotations, so the claim shows what its
   volume records; the PV's context is what the driver reads.
7. **Start the pods.** NodePublish rewrites the volume's claim record
   (`csi.json`) with the static PV's settings, and its host installs the
   new rule files. Delete the ConfigMap `agentfs-csi-profiles` once every
   volume is rebound.

**A fork claim needs no rebind.** Its claim record and its PV's context
(`source`) are the same in both releases, so its pod publishes once its
source volume is rebound, and deleting it ends its fork as before. Rebind
the source first: its host serves the fork.

**Deleting an old claim instead.** DeleteVolume reads an old claim record's
kind and not its profile. A node-homed volume is kept as always
(`csi.json` renamed `csi.retained.json`), but without the host start that
pushes it last: it logs `kept volume <pv> at <dir> without a last push`.
Its history stays in its state area; to push it, bind a static PV with
the six keys to it as above (its `csi.json` is gone, so the node adopts
it), start a pod, then delete that claim. A remote-backed volume stays on
its home, nothing removed, as before.

A remote-backed volume rebinds the same way, its PV naming the plugin's
topology key instead of a node and, on the chart's git server, its Secret
(`nodePublishSecretRef`), as in
[home-server.md](home-server.md#attaching-a-kept-volume). CI runs this path
from the last release with named profiles on one node
(`ci/e2e-csi-upgrade-from-main.sh`): the idle node switches by itself, a
pod on the old PV is refused naming `profile` and its attachment is gone
before the PV is deleted, and after the rebind a new
pod reads what the old one wrote, the claim record is version 2 and the
history holds both writes.

## Related

- [csi-recovery.md](csi-recovery.md): a crashed host, a deleted hosts pod,
  a pod that will not mount.
- [csi.md](../csi.md#8-recovery): what each pod's loss does to the node's
  mounts.
