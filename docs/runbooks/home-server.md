# Runbook: the chart's git server as a home

The chart's git server (`server.enabled`, [helm](../helm.md#the-git-server))
keeps each remote-backed volume of a class with `homeRemote: agentfs-server`
in a repository of its own, `<install>/<id>.git`, `<id>` the volume's id,
with two logins of its own, each in a Secret of its own in the driver's
namespace: the writer's in `agentfs-home-<pv>`, the producer's in
`agentfs-producer-<pv>` ([csi](../csi.md#15-remote-backed-volumes)). A class
with `serverMirror: "true"` gets the same for each claim's mirror. This page
covers what an operator does by hand: reading what the server holds,
attaching or removing a kept volume, logins, saves left under `fenced/` and
`diverged/`, the disk, the server down or its claim lost, the certificate,
and another install.

Every server command runs in the server pod's `admin` container:

<!-- ci: admin -->
```sh
admin() { kubectl -n agentfs-csi exec agentfs-git-server-0 -c admin -- agentfs-csi server-admin "$@"; }
```

A command that prints a login prints `username=` and `password=` lines.
Do not paste them into a ticket or a log.

## What the server holds

```sh
admin list local            # every repository of install `local`
```

Each line is `<install>/<id>.git`, then `volume=<name>`, `role=home` (a
volume's home) or `role=plain` (a server mirror), and `logins=` with the
users the server holds, `<id>-writer.<n>` and `<id>-producer.<n>`. A
repository whose logins were revoked (its claim deleted) lists none.

## Attaching a kept volume

Deleting a claim keeps its repository and Secrets and revokes its logins on
the server. A claim made again gets a new PV, so a new, empty volume. To
give a claim the kept history, give the kept Secrets' logins back to the
server, then bind the claim to a static PV that names the kept volume. Set,
for the kept volume and the claim to make:

```sh
PV=pvc-...                 # the old PV's name: its Secrets are agentfs-home-$PV and agentfs-producer-$PV
MIRRORS=                   # the class's mirrors, sorted, comma-separated (empty for none)
PATCH_REMOTE=agentfs-server  # the class's patchRemote (its default here: the home)
EXCLUDE= ATTRIBUTES=       # the old claim's exclude and attributes annotations (empty for none)
NS=... CLAIM=...           # the claim to make
```

A rule text of several lines does not survive a double-quoted YAML value:
write `exclude: |` (or `attributes: |`) with its lines indented under it in
the PV below instead.

Make sure no claim uses the volume: a volume has one PV
([csi](../csi.md#15-remote-backed-volumes), "One PV per volume"). Read the
repository from the kept Secret's annotation; the volume's id is its name:

<!-- ci: kept-volume -->
```sh
REPO=$(kubectl -n agentfs-csi get secret "agentfs-home-$PV" \
  -o jsonpath='{.metadata.annotations.agentfs\.mcurcio\.github\.io/repository}')
INSTALL=${REPO%%/*} ID=${REPO#*/} ID=${ID%.git}   # REPO is <install>/<id>.git
NAME=$(admin list "$INSTALL" | awk -v r="$REPO" '$1 == r { sub(/^volume=/, "", $2); print $2 }')
echo "$REPO $ID $NAME"
```

**Give the logins back.** The server keeps only each login's hash, so the
Secrets are the one copy of the passwords, and no CSI call reads them. Send the
server, with the install login (the Secret `agentfs-git-server-install`), an
ensure of the repository naming the volume, its id and the two Secrets'
users, each with its password's hash: nginx's `{SSHA}`, SHA-1 of the
password and an 8-byte salt, then the salt, the salt the first 8 bytes of
SHA-256 of `agentfs login salt` and the password. From a pod the server's
NetworkPolicy admits (or a port-forward), with its CA in `ca.crt`:

<!-- ci: give-back -->
```sh
secret() { kubectl -n agentfs-csi get secret "$1" -o jsonpath="{.data.$2}" | base64 -d; }
ssha() { python3 -c 'import base64, hashlib, sys
p = sys.argv[1].encode(); salt = hashlib.sha256(b"agentfs login salt" + p).digest()[:8]
print("{SSHA}" + base64.b64encode(hashlib.sha1(p + salt).digest() + salt).decode())' "$1"; }
S=agentfs-home-$PV P=agentfs-producer-$PV
curl -sS --cacert ca.crt \
  -u "$(secret agentfs-git-server-install username):$(secret agentfs-git-server-install password)" \
  -H 'content-type: application/json' --data "{\"install\":\"$INSTALL\",\"path\":\"$REPO\",\
\"role\":\"home\",\"volume\":\"$NAME\",\"volumeId\":\"$ID\",\"logins\":[\
{\"user\":\"$(secret "$S" username)\",\"hash\":\"$(ssha "$(secret "$S" password)")\"},\
{\"user\":\"$(secret "$P" username)\",\"hash\":\"$(ssha "$(secret "$P" password)")\"}]}" \
  https://agentfs-git-server.agentfs-csi.svc:8443/admin/v1/ensure
```

The server answers 200 and adds each hash it lacks; it refuses one that
differs from a hash it holds (409, `LoginMismatch`), and any login while
the repository's logins are committed (409, `Committed`): the claim's
deletion revoked and uncommitted them, so a kept volume takes its logins
back. Then commit them, so the install login adds none beside them, with
the same `logins`:

```sh
curl -sS --cacert ca.crt \
  -u "$(secret agentfs-git-server-install username):$(secret agentfs-git-server-install password)" \
  -H 'content-type: application/json' --data "{\"install\":\"$INSTALL\",\"path\":\"$REPO\",\"logins\":[\
{\"user\":\"$(secret "$S" username)\",\"hash\":\"$(ssha "$(secret "$S" password)")\"},\
{\"user\":\"$(secret "$P" username)\",\"hash\":\"$(ssha "$(secret "$P" password)")\"}]}" \
  https://agentfs-git-server.agentfs-csi.svc:8443/admin/v1/commit
```

It answers 200 (`committed`), having removed every other login of the
repository. A volume of a release before the producer Secret that has
not been through the upgrade's steps keeps its producer login in
`agentfs-home-$PV` (`producerUsername` and `producerPassword`): make its
producer Secret first
([upgrading](upgrading-the-csi-driver.md#to-the-producer-secret)).
A lost Secret cannot be
given back, since no password is kept anywhere else: give the volume new
logins by rotating them (below), with `rotate begin` for each kind.

**Bind the claim.** Create the PV with the kept volume's handle and
identity, naming the kept Secret, and the claim bound to it. Its pod lays
the cache out from the server.

<!-- ci: attach -->
```sh
IDENTITY="{\"version\":1,\"volume\":{\"name\":\"$NAME\",\"id\":\"$ID\"},\"home\":{\"kind\":\"server\",\"install\":\"$INSTALL\",\"path\":\"$REPO\",\"role\":\"home\"},\"serverMirror\":null}"
kubectl apply -f - <<EOF
apiVersion: v1
kind: PersistentVolume
metadata:
  name: $PV-again
spec:
  capacity: { storage: 1Gi }
  accessModes: [ReadWriteOncePod]
  persistentVolumeReclaimPolicy: Retain
  storageClassName: ""
  claimRef: { namespace: $NS, name: $CLAIM }
  csi:
    driver: agentfs.mcurcio.github.io
    volumeHandle: $ID
    volumeAttributes:
      mirrors: "$MIRRORS"
      patchRemote: $PATCH_REMOTE
      exclude: "$EXCLUDE"
      attributes: "$ATTRIBUTES"
      sqlite: "true"
      identity: '$IDENTITY'
    nodePublishSecretRef: { name: agentfs-home-$PV, namespace: agentfs-csi }
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: $CLAIM
  namespace: $NS
spec:
  storageClassName: ""
  volumeName: $PV-again
  accessModes: [ReadWriteOncePod]
  resources: { requests: { storage: 1Gi } }
EOF
```

The identity must be the record's one fixed form, fields in this order
([configuration](../configuration.md#the-csi-driver-agentfs-csi)). A Secret
whose `username` is not the writer of the identity's id is refused at
NodePublish (`FailedPrecondition`, "another volume's Secret").

## Removing a kept volume

Once its history is no longer wanted, and no PV names it (with `PV`,
`INSTALL` and `ID` as above):

```sh
kubectl -n agentfs-csi exec agentfs-git-server-0 -c admin -- \
  rm -rf "/srv/git/repos/$INSTALL/$ID.git" \
    "/srv/git/logins/$INSTALL/$ID.writer" "/srv/git/logins/$INSTALL/$ID.producer"
kubectl -n agentfs-csi delete secret "agentfs-home-$PV" "agentfs-producer-$PV"
```

This deletes history: copy the repository elsewhere first if in doubt.

## Rotating a volume's login

A rotation adds the next generation of one login, writer or producer, beside
the older ones, which keep working until it finishes, so a pod that serves
the volume is never cut off. With `REPO` as above:

<!-- ci: rotate -->
```sh
admin rotate begin --repository "$REPO" --kind writer >/tmp/login
kubectl -n agentfs-csi patch secret "agentfs-home-$PV" --type merge -p "{\"stringData\":{\
\"username\":\"$(sed -n 's/^username=//p' /tmp/login)\",\
\"password\":\"$(sed -n 's/^password=//p' /tmp/login)\"}}"
rm -f /tmp/login
```

For the producer's login use `--kind producer` and the producer's Secret,
`agentfs-producer-$PV`, with the same keys `username` and `password`; a
producer that reads that Secret takes the new login at its next read. On a
volume of a release before the producer Secret, first remove the old keys
`producerUsername` and `producerPassword` from `agentfs-home-$PV`
([upgrading](upgrading-the-csi-driver.md#to-the-producer-secret), step 4):
the rotation removes the login they name, so left there they name a login
the server no longer holds. A writer's new login reaches a pod only at its next NodePublish:
restart the volume's workload (a planned move, as for any restart). Then
finish:

```sh
admin rotate finish --repository "$REPO" --kind writer
```

It prints the users it removed and the one it kept. On a home it removes the
older writer logins only once the home needs none of them: the line is
released, or its last move was made by the new generation (the server's
reflog names the login of each update), and no `fenced/*` save is left
(below). Until then it removes nothing and exits 75: run it again once the
restarted pod serves. A producer's older logins are removed at once, as are
a server mirror's.

Never run `rotate finish --kind producer` without a `rotate begin --kind
producer` before it whose login you wrote to `agentfs-producer-$PV`.
`finish` keeps only the newest producer login, and the Secret can name an
older one (a create's leftover, below, or the upgrade's race): the
Secret's login would be removed, and no producer could push until the
next rotation.

## A create's leftover logins

`admin list` can show a volume's repository holding more logins of a kind
than its Secrets name (`<id>-writer.1` and `<id>-writer.2`, say). Each
attempt of a CreateVolume adds its own generation of logins, and the
attempt that made the Secrets removes the others when it commits them
([csi](../csi.md#15-remote-backed-volumes)). A create that stopped
between the Secrets and its commit leaves them (its node plugin stopped,
the Secret's create answered with no reply, or the commit failed on one of
two repositories): logins whose passwords no one holds, since a failed
attempt never wrote them anywhere. A create that found the producer
Secret an earlier attempt made keeps every producer login, its own among
them, so the producer Secret may name an older generation than the newest
held. The Secrets' own logins work. To remove the others, read which
generation each Secret names, then rotate that kind as above: the new
login goes into the Secret, and `rotate finish` keeps only it.

```sh
kubectl -n agentfs-csi get secret "agentfs-home-$PV" -o jsonpath='{.data.username}' | base64 -d
kubectl -n agentfs-csi get secret "agentfs-producer-$PV" -o jsonpath='{.data.username}' | base64 -d
```

**A create refused with "logins committed ... their Secret is gone".** The
repository's logins were committed by a create whose Secret
`agentfs-home-<pv>` was then deleted by hand, while the claim was still
being made. No password is kept anywhere else. Revoke the repository's
logins, which uncommits them, with the install login, as for giving logins
back (above); csi-provisioner's next attempt makes new ones:

```sh
curl -sS --cacert ca.crt \
  -u "$(secret agentfs-git-server-install username):$(secret agentfs-git-server-install password)" \
  -H 'content-type: application/json' --data "{\"install\":\"$INSTALL\",\"path\":\"$REPO\"}" \
  https://agentfs-git-server.agentfs-csi.svc:8443/admin/v1/revoke
```

## Resolving saves

A volume's prefix on its home may hold saves: `fenced/<hold>/*`, what a pod
recorded after another pod took the line (a forced move), and
`diverged/<ref>/<found>`, a value another writer's change kept off a ref.
Read and recover them with [divergence.md](divergence.md#a-dead-nodes-tail).
Once one is recovered or not wanted, delete it:

```sh
admin resolve --repository "$REPO" --ref "refs/agentfs/$NAME/v0/fenced/<hold>/root"
```

It prints the ref's value and records who resolved it and when in the
repository's config. Only a `fenced/`, `diverged/` or `steps/` ref under the
volume's prefix is resolved; any other is refused.

`steps/<hold>/history` and `steps/<hold>/files` are left by a pod whose push
was larger than the remote's `agentfsMaxPushSize`
([remotes](../remotes.md#a-remotes-largest-push)). They hold nothing the
volume's own refs lack once that push has landed, so there is nothing to keep
first. Resolving a running pod's is safe too: at most it sends those parts
again.

## The server's disk

`AgentfsGitServerDiskLow` fires when the server's claim
(`repos-agentfs-git-server-0`) has had under a tenth of its space free for
10 minutes. A volume's writer has no bound on a push, so a workload that
writes much fills it; while it is full, every server-homed write fails and
every planned move of its volumes waits
([stuck-pushes](stuck-pushes.md#homes)). Find the largest repositories:

```sh
kubectl -n agentfs-csi exec agentfs-git-server-0 -c admin -- du -s /srv/git/repos/local/* | sort -n | tail
```

The server cleans a repository by itself, after a push that finds about
10,000 loose objects or packs of similar sizes
(`examples/docker/git-server/homes.gitconfig`): it packs the loose objects
and merges the small packs, so that each pack holds at least twice the
objects of the next smaller. A large pack, of 512 MiB or a million objects
or more, is never merged again, so a clean-up costs what was pushed since the
last such pack, however large the repository. It never drops an unreachable object. A repository's own
`maintenance.*` settings decide when a clean-up is due, and
`maintenance.auto=false` stops its clean-ups; its `gc.auto` changes nothing.

Each clean-up is two lines in the `git-server` container's log:

```text
agentfs: <repository>: clean-up started: <n> packs of <b> bytes and <l> loose objects into one, <k> packs left alone
agentfs: <repository>: clean-up ended after <s> s: wrote <b> bytes
```

A start with no end was cut short, by a restart or for want of memory. The
next clean-up does the work again, and nothing is lost: the packs and
loose objects it merged go only once the disk holds the new pack. A
clean-up that says `clean-up failed: <why>` leaves them too.

A clean-up then adds the new commits to the repository's commit-graph, git's
index of its commits, a few dozen bytes each (`objects/info/commit-graphs`).
Without it, a fetch from a node that has part of the history reads every
newer commit itself before it sends anything: on a repository larger than
the memory for file caches, for so long that the node gives up and asks
again. git works without one, so a repository that has none yet only answers
slowly: its next push that asks for a clean-up writes it, even when there is
nothing to pack. A damaged one is removed at the server's start or the next
clean-up (`removed a damaged commit-graph`), and that clean-up writes it
again. `the commit-graph was not written: <why>` is tried again at the next.

A push of fewer than 500 objects is stored loose until then; a larger one is
a pack from the start, and git keeps the deltas its sender chose. While that
limit was git's own 100, two files saved together could each time leave one
file's version record stored as a delta of the other's, about its whole
compressed size. To see whether a repository holds many, look for versions of
one `lines/` path whose `%(deltabase)` in `git cat-file --batch-check` is an
object of another path; a version not packed yet has none. They stay so, and
cost only disk: grow the claim for them. Do not rewrite the repository by hand
while it takes pushes: a clean-up that starts meanwhile removes the rewrite's
unfinished pack.

The other cost of the limit: a push of 100 to 499 objects that holds many
versions of a large file keeps each whole until the next clean-up.

A clean-up writes the merged pack before it removes the old ones, so it
needs their size free, with a twentieth of the disk to spare. Without that
room it is skipped, and the `git-server` container logs

```text
agentfs: <repository>: clean-up skipped: it needs <n> bytes free and <m> are
```

at each push that asks again. Pushes still land, but the disk now fills
faster: grow the claim (below), and the next push cleans up. What a stop cut
short is removed too, one log line each: a clean-up's lock and a push's
files at the next start, a clean-up's unfinished packs at the next clean-up
(`left by an interrupted`). A merged pack whose index alone was gone stays as a
file git does not read (`garbage` below). A repository whose loose objects stay above
10,000 (`count`), or whose packs (`packs`) pass a few dozen, while it takes
pushes is not being cleaned. Large packs don't count:

```sh
kubectl -n agentfs-csi exec agentfs-git-server-0 -c git-server -- sh -c \
  'for r in /srv/git/repos/local/*.git; do echo "$r"; git -c safe.directory="*" -C "$r" count-objects -v; done'
```

Grow the claim where its StorageClass allows expansion, or remove kept
volumes no longer wanted (above). A producer's push is bounded by
`server.producerMaxBytes`.

## A damaged repository

At each start of its container the server checks every repository, the
smallest first, and opens each one it finds whole. Until then a repository
answers `503`, which its volume takes for a home it cannot reach: its pod
keeps reading and writing, and its changes wait in the node's cache. The
`git-server` container logs one line for each:

| Line | Means |
|---|---|
| `agentfs: <install>/<id>.git is whole and open: ...` | it is served |
| `agentfs: repository not checked: <install>/<id>.git: <why>` | the check could not run (an unreadable disk, a git that was killed). It is tried again by itself, after 5 s and at most every 5 minutes |
| `agentfs: repository damaged: <install>/<id>.git: <why>; it stays closed ...` | an object or a ref its history needs is gone or unreadable. It stays closed until someone acts; the line is repeated every 5 minutes |
| `agentfs: <install>/<id>.git: the loose object <id> does not read as its name says; it was moved to agentfs-damaged/<id>` | the file was no use to git, and would have stood for the object if a push sent it again. The next line says whether a ref needs it |
| `agentfs: git server closed: <why>` | [the disk lost a write](#a-closed-server) |

The check of a repository takes memory with its number of objects, beside
the pushes the server answers: about 0.8 GB for three million. Under a limit
too small for it, Kubernetes kills the whole container, not the check alone,
and each restart closes every repository again: `kubectl describe pod` says
`OOMKilled` over and over. Raise `server.resources`.

The server exports no metric of its own, and neither the chart nor the
[example rules](../telemetry.md) alert on its log. Add an alert to your log
store: every `repository damaged` and `git server closed` line is urgent. The
volume's own `AgentfsHomeUnsettled` fires 15 minutes later, but only for a
volume that is running and has something to send.

A damaged repository is never repaired by itself, because every way out
loses or replaces something. Keep the node caches of its volume
(`/var/lib/agentfs-csi/node/caches/<id>`) and a copy of the repository
first. Then, in the order to try:

1. **Bring back what is missing**, from the storage's snapshot or backup of
   the claim, or from the cache of the last node that served the volume: it
   holds the history up to its last write there. git keeps an object it
   has under the same name, damaged or not, so first move a pack the damage
   line names, with its `.idx`, out of the repository (a bad loose object is
   out of the way already, in its `agentfs-damaged/`). Then copy the cache's objects in, which changes no
   ref:

   ```sh
   # on a machine with the cache's history.git
   git --git-dir history.git pack-objects --all --stdout </dev/null >cache.pack
   kubectl -n agentfs-csi exec -i agentfs-git-server-0 -c git-server -- \
     git --git-dir /srv/git/repos/<install>/<id>.git unpack-objects -q <cache.pack
   ```

2. **Restore the whole repository** from a snapshot, one taken after the
   volume's running pod started. The volume then goes on from the older value
   and sends again what its cache holds
   ([a home that lost writes](stuck-pushes.md#a-home-that-lost-writes)). An
   older snapshot names another pod as the holder: the running pod is
   [fenced](divergence.md), its changes are saved under `fenced/`, and the
   next pod starts from the snapshot. Then take the changes over by hand, as
   that runbook says.

Then check it. Exit 0 opens it, and its volume goes on by itself; exit 1
prints what is still damaged:

```sh
kubectl -n agentfs-csi exec agentfs-git-server-0 -c git-server -- agentfs server-gate check <install>/<id>
```

A bad object no ref needs closes nothing.

### A closed server

`agentfs: git server closed: <why>` means the server's disk could not be
synced. The kernel reports a lost write once, so no later answer can be
trusted: every push is refused, every other git request answered `503`, and
no volume's repository made, until the pod is replaced. Nothing a volume was told is
saved is lost by it: each keeps in its cache what was not confirmed. Find why
the disk failed (`kubectl describe pod`, the node's kernel log, the storage),
then start a new pod. Its checks read the disk, not what memory kept of it:

```sh
kubectl -n agentfs-csi delete pod agentfs-git-server-0
```

A restart of the container alone does not open it.

## The server down or its claim lost

The server runs one replica, with no standby: while it is down, every
volume homed on it waits for it
([csi](../csi.md#15-remote-backed-volumes), "Where the home runs").

**What waits.** A pod already serving keeps reading and writing, and its node
records every change in the volume's cache. Each write to the home fails and
is tried again 15 s later (`tree HomeUnreachable`, `tree HomeRetry` in the
node plugin's log), and `AgentfsHomeUnsettled` fires after 15 minutes. A pod
that leaves its node stays `Terminating` until the home takes its release, so
a drain of that node waits; a pod that starts waits in `ContainerCreating`
(NodePublish `UNAVAILABLE`); CreateVolume answers `Unavailable` and the
provisioner tries again. All of it goes on by itself once the server serves
again ([stuck-pushes](stuck-pushes.md#homes)). Keep a node whose cache is
leaving Ready meanwhile: a node unready for six minutes is detached by force,
and its tail lands later only as saves under `fenced/`
([stuck-pushes](stuck-pushes.md#the-phase-record)).

**Bring it back.** Find why the pod does not serve:

```sh
kubectl -n agentfs-csi get pod agentfs-git-server-0 -o wide
kubectl -n agentfs-csi describe pod agentfs-git-server-0     # events: scheduling, attach, mount
kubectl -n agentfs-csi get pvc repos-agentfs-git-server-0
kubectl -n agentfs-csi logs agentfs-git-server-0 -c setup
kubectl -n agentfs-csi logs agentfs-git-server-0 -c git-server
```

- **Its node is lost.** A StatefulSet starts no new pod while the old one
  may still run. Once the node is known to be down for good, taint it
  `node.kubernetes.io/out-of-service=nodeshutdown:NoExecute`, or delete
  the Node object: Kubernetes then removes the pod, detaches its claim and
  starts it on another node. On node-local storage the claim cannot
  follow, and the volumes wait until the node returns (which is why the
  server needs network storage, [helm](../helm.md#the-git-server)).
- **A restarting server.** The container exits when fcgiwrap or nginx
  does, and the kubelet restarts it: `kubectl describe pod` shows its
  `Restart Count` and `Last State: Terminated`, and the previous log says
  which child ended (`git-server: fcgiwrap exited (<code>); stopping nginx
  so the container restarts`):

  ```sh
  kubectl -n agentfs-csi logs agentfs-git-server-0 -c git-server --previous
  ```

  Readiness and liveness ask `GET /healthz`, which nginx answers itself, so
  a busy pool never unreadies the only replica; they do not see fcgiwrap.
  A server that is Ready while every git request hangs or fails (`502` or
  `504` in its log) has fcgiwrap alive but stuck, or its socket gone:
  delete the pod.
  An out-of-memory kill points at too many git processes for
  `server.resources`: lower `server.cgiWorkers` or raise the limit.
- **Slow under load.** The server runs `server.cgiWorkers` git requests at
  once (16 by default), of every volume together; more wait for a free
  one, and nginx waits up to an hour for each. Raise `server.cgiWorkers`,
  with `server.resources` for one git process per running request.
- **A push cut short** by the stop leaves a ref lock; each start's check
  removes every one before the repository opens. One left while the pod runs is
  [A stale ref lock on a home](stuck-pushes.md#a-stale-ref-lock-on-a-home).

**The claim lost.** The claim `repos-agentfs-git-server-0` holds every
repository the server serves, with the hashes of the volumes' logins and
the reflogs. If it is lost, restore it from your storage's backup or
snapshot under the same name before the pod starts: the server keeps
nothing elsewhere, and `helm uninstall` keeps the claim but does not
back it up. A volume's whole history up to its last landed write is then
on the home again; what pods wrote after the copy was taken is only in
their nodes' caches. Each node keeps the caches of the volumes it served,
`/var/lib/agentfs-csi/node/caches/<id>/state/history.git`, each with the
volume's whole history up to its last write there: never remove them
while a home is being restored. agentfs has no procedure that rebuilds a
home from a cache: read what a cache holds and a home lacks with git, as
in [Force a stuck leaving to end, and accept the
loss](stuck-pushes.md#force-a-stuck-leaving-to-end-and-accept-the-loss),
step 5.

## Rotating the certificate

The nodes read the CA file at each call, and the kubelet updates a mounted
ConfigMap within about a minute. There is no overlap: between the server's
new certificate and the nodes' new CA, pushes fail and are retried
([stuck-pushes](stuck-pushes.md#homes)).

- **The default certificate** is made again when its names change
  (`server.tls.extraNames`), at the server pod's next start. To make a new
  one under the same names, remove its record of the names and restart the
  pod:

  ```sh
  kubectl -n agentfs-csi exec agentfs-git-server-0 -c admin -- rm /srv/git/tls/names
  kubectl -n agentfs-csi delete pod agentfs-git-server-0
  ```

  Its setup publishes the new CA in `agentfs-git-server-ca`. Other
  clusters using this server need it copied (below).
- **`server.tls.existingSecret` or cert-manager**: replace the Secret's
  `tls.crt` and `tls.key` (cert-manager renews it); nginx reloads them. If
  the issuing CA changes, update `ca.crt` in `homeServer.caConfigMap` first.
  A server switched to one of these from the default certificate keeps the
  default's CA in `agentfs-git-server-ca`, which the setup made and nothing
  removes: write the new CA there (or name another ConfigMap in
  `homeServer.caConfigMap`) before the switch.

## Adding an install

Another cluster's agentfs install may keep its volumes on this server, under
its own install name. Its logins reach nothing of this install's.

1. On this server: `admin install add <name>` prints the new install's
   login. A taken name is refused, and so is a chart whose own
   `server.install` later names it: its setup never takes over an install
   `install add` made.
2. Reach the server from the other cluster (the chart's Service is
   `ClusterIP`: expose it as your network allows) under a name in
   `server.tls.extraNames`, and admit the other cluster's traffic here in
   `server.networkPolicy.extraPeers`: an `ipBlock` of the addresses its
   connections arrive from at the server's pod (after any NAT of the way
   you exposed it), or a `namespaceSelector` and `podSelector` of what
   forwards them.
3. In the other cluster's driver namespace, create the Secret
   `agentfs-git-server-install` with keys `username` (`<name>`) and
   `password`, and the ConfigMap `agentfs-git-server-ca` with key `ca.crt`,
   copied from this cluster's.
4. Install the chart there with `server.enabled=false` and
   `homeServer.url=https://<name the certificate holds>:<port>`, and a class
   with `homeRemote: agentfs-server`.

## Rotating an install login

When an install login leaks (every node plugin of its cluster can read
`agentfs-git-server-install`), move it to a new one: the old one is refused
at once. Volumes' logins are not changed.

```sh
admin install rotate <name> >/tmp/login
```

- **This chart's own install** (`server.install`): restart the server pod,
  whose setup publishes the new login in `agentfs-git-server-install`, and
  remove the printed copy:

  ```sh
  rm -f /tmp/login
  kubectl -n agentfs-csi delete pod agentfs-git-server-0
  ```

- **Another cluster's install**: write the printed `username` and `password`
  into that cluster's Secret `agentfs-git-server-install`, then remove
  `/tmp/login`.

Until the new login reaches the Secret, CreateVolume on that cluster is
refused (`FailedPrecondition`, "refused the install login") and retried.
