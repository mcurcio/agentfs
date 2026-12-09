# Runbook: the chart's git server as a home

The chart's git server (`server.enabled`, [helm](../helm.md#the-git-server))
keeps each remote-backed volume of a class with `homeRemote: agentfs-server`
in a repository of its own, `<install>/<volume>.git`, with a login of its own
in the Secret `agentfs-home-<pv>` ([csi](../csi.md#15-remote-backed-volumes)).
This page covers what an operator does by hand: reading what the server
holds, attaching or removing a kept volume, logins, the certificate, and
another install.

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
admin list local apps.      # those whose volume starts with `apps.`
```

Each line is `<install>/<volume>`, the volume's id, the login's generation,
and `born` (the repository holds refs) or `unborn`.

## Attaching a kept volume

Deleting a claim keeps its repository, login file and Secret. A claim made
again gets a new PV, so a new, empty volume. To give a claim the kept
history, bind it to a static PV that names the kept volume. Set, for the
kept volume and the claim to make:

```sh
PV=pvc-...                 # the old PV's name: its Secret is agentfs-home-$PV
PROFILE=...                # the class's profile
NS=... CLAIM=...           # the claim to make
```

Make sure no claim uses the volume: a volume has one PV
([csi](../csi.md#15-remote-backed-volumes), "One PV per volume"). Then read
the repository from the kept Secret's annotation, and the volume's id from
the server:

<!-- ci: kept-volume -->
```sh
REPO=$(kubectl -n agentfs-csi get secret "agentfs-home-$PV" \
  -o jsonpath='{.metadata.annotations.agentfs\.mcurcio\.github\.io/repository}')
INSTALL=${REPO%%/*} VOLUME=${REPO#*/} VOLUME=${VOLUME%.git}   # REPO is <install>/<id>.git
ID=$(admin list "$INSTALL" "$VOLUME" | awk -v r="$REPO" '$1 == r { sub(/^volumeId=/, "", $2); print $2 }')
echo "$REPO $ID"
```

Create the PV under the old PV's name (the Secret's name follows it), with
the five attributes and the Secret, and the claim bound to it. Its pod lays
the cache out from the server.

<!-- ci: attach -->
```sh
kubectl apply -f - <<EOF
apiVersion: v1
kind: PersistentVolume
metadata:
  name: $PV
spec:
  capacity: { storage: 1Gi }
  accessModes: [ReadWriteOncePod]
  persistentVolumeReclaimPolicy: Retain
  storageClassName: ""
  claimRef: { namespace: $NS, name: $CLAIM }
  csi:
    driver: agentfs.mcurcio.github.io
    volumeHandle: $PV.home-agentfs-server
    volumeAttributes:
      profile: $PROFILE
      volume: $VOLUME
      homeRemote: agentfs-server
      volumeId: $ID
      install: $INSTALL
    nodePublishSecretRef: { name: agentfs-home-$PV, namespace: agentfs-csi }
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: $CLAIM
  namespace: $NS
spec:
  storageClassName: ""
  volumeName: $PV
  accessModes: [ReadWriteOncePod]
  resources: { requests: { storage: 1Gi } }
EOF
```

A Secret whose username is not `<install>/<volume>` of the PV is refused at
NodePublish (`FailedPrecondition`, "another volume's Secret").

## Removing a kept volume

Once its history is no longer wanted, and no PV names it (with `PV`,
`INSTALL` and `VOLUME` as above):

```sh
kubectl -n agentfs-csi exec agentfs-git-server-0 -c admin -- \
  rm -rf "/srv/git/repos/$INSTALL/$VOLUME.git" "/srv/git/logins/$INSTALL/$VOLUME"
kubectl -n agentfs-csi delete secret "agentfs-home-$PV"
```

This deletes history: copy the repository elsewhere first if in doubt.

## Re-issuing or rotating a login

**Re-issue** (the Secret `agentfs-home-$PV` holds the volume's logins, and
the server does not: a deleted claim's, whose logins its DeleteVolume
revoked). The server keeps only each login's hash, so the Secret is the one
copy of the passwords, and no CSI call reads it. Give its two logins back
with the install login: a `POST /admin/v1/ensure` of the repository naming
the volume and its id, with the Secret's `username` and `producerUsername`
each paired with its password's hash. The server adds a hash it lacks and
refuses one that differs from a hash it holds (`LoginMismatch`). A lost
Secret cannot be re-issued, since no password is kept anywhere else: give the
volume new logins by rotating them (below).

`write_secret` (re)creates the Secret from a printed login:

<!-- ci: write-secret -->
```sh
write_secret() {
  kubectl -n agentfs-csi delete secret "agentfs-home-$PV" --ignore-not-found
  kubectl -n agentfs-csi create secret generic "agentfs-home-$PV" \
    --from-literal=username="$(sed -n 's/^username=//p' /tmp/login)" \
    --from-literal=password="$(sed -n 's/^password=//p' /tmp/login)"
  kubectl -n agentfs-csi annotate secret "agentfs-home-$PV" \
    "agentfs.mcurcio.github.io/repository=$REPO"
  rm -f /tmp/login
}
```

**Rotate** (the login leaked): the old login is refused at once, so rotate
only while no pod uses the volume. A repository that holds no root yet
(`unborn` in `admin list`) is refused: its CreateVolume may still be making
it with the login its Secret holds. Stop its workload and wait for its
leaving to settle (the old pod is gone), then:

<!-- ci: rotate -->
```sh
admin login "$REPO" --rotate >/tmp/login && write_secret
```

Start the workload again: NodePublish reads the new Secret.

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
