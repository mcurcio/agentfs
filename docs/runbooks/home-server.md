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
INSTALL=${REPO%%/*} VOLUME=${REPO#*/}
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

**Re-issue** (the Secret was lost; the login is unchanged): print the login
and write the Secret again, with `PV` and `REPO` as above.

<!-- ci: reissue -->
```sh
admin login "$REPO" >/tmp/login && write_secret
```

where `write_secret` (re)creates the Secret from the printed lines:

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
only while no pod uses the volume. Stop its workload and wait for its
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

## Adding an install

Another cluster's agentfs install may keep its volumes on this server, under
its own install name. Its logins reach nothing of this install's.

1. On this server: `admin install add <name>` prints the new install's
   login. A taken name is refused.
2. Reach the server from the other cluster (the chart's Service is
   `ClusterIP`: expose it as your network allows) under a name in
   `server.tls.extraNames`.
3. In the other cluster's driver namespace, create the Secret
   `agentfs-git-server-install` with keys `username` (`<name>`) and
   `password`, and the ConfigMap `agentfs-git-server-ca` with key `ca.crt`,
   copied from this cluster's.
4. Install the chart there with `server.enabled=false` and
   `homeServer.url=https://<name the certificate holds>:<port>`, and a class
   with `homeRemote: agentfs-server`.

## Upgrading from a server with one shared repository

Earlier builds of the chart served one repository, `history.git`, with one
shared password. Nothing converts it. Before upgrading, delete every claim of
a class homed on the server (`homeRemote` naming the server) and remove the
server from every profile's remotes; after it, `agentfs-server` is the
driver's reserved name, refused as a profile's remote. The old repository
stays on the server's claim at `/srv/git/history.git` until removed by hand.
