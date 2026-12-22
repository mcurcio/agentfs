#!/usr/bin/env bash
# The upgrade from main's driver, which had named profiles
# (docs/runbooks/upgrading-the-csi-driver.md, "From a release with named
# profiles"). In a one-node kind cluster, main's deploy/csi and CI overlay
# (ci/k8s-csi/driver) from the last commit of main with named profiles
# (FROM_MAIN, fixed: every later commit has none, so a merge base would stop
# being that release once this path merged), with main's image of that
# commit (ghcr.io/mcurcio/agentfs:<commit>, built from the commit when it
# cannot be pulled), a claim on main's class agentfs-ci (`profile: ci`) and
# a pod that writes before.txt. Then the upgrade as the runbook says: the
# pod stopped, this tree's overlay applied, and the idle node switching by
# itself. It passes when
#
#   (1) the node runs this tree's plugin and hosts pod, and a pod on the
#       old claim is refused with an event naming the deleted `profile`
#       (the attach step's);
#   (2) after the runbook's rebind (the PV retained and deleted with its
#       claim, the class replaced by this tree's, a static PV of the same
#       handle and node with the six keys, the claim made again on it), a
#       new pod on the claim reads before.txt and writes after.txt;
#   (3) the volume's claim record on the node is version 2, its settings
#       the static PV's;
#   (4) the volume's history holds both writes.
#
# Needs docker, kind, kubectl and git with FROM_MAIN fetched, a kind
# cluster $KIND_CLUSTER (default agentfs-from-main) with the image
# agentfs:ci loaded, and the git server from ci/git-http-server.sh started
# with GIT_SERVER_EXTRA_LISTEN set to the kind network's gateway
# (`ci/e2e-csi-upgrade-from-main.sh gateway`), its output in the
# environment. The FUSE module must be loaded on the host.

. "$(dirname "$0")/lib.sh"
. "$(dirname "$0")/tree-git-test-lib.sh"

KIND_CLUSTER=${KIND_CLUSTER:-agentfs-from-main}
NODE=$KIND_CLUSTER-control-plane
DNS=agentfs-csi
APPS=agentfs-csi-e2e-from-main
BASE=/var/lib/agentfs-csi/volumes
DRIVER=agentfs.mcurcio.github.io
PLUGIN_LABEL=app.kubernetes.io/name=agentfs-csi-node
HOSTS_LABEL=app.kubernetes.io/name=agentfs-csi-hosts
LOGS=${E2E_CSI_LOGS:-${RUNNER_TEMP:-/tmp}/agentfs-csi-from-main-logs}
mkdir -p "$LOGS"

kd() { kubectl -n "$DNS" "$@"; }
ka() { kubectl -n "$APPS" "$@"; }

gateway() {
  docker network inspect kind -f '{{range .IPAM.Config}}{{.Gateway}} {{end}}' |
    tr ' ' '\n' | grep -E '^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$' | sed -n 1p
}

diagnose() {
  set +e
  step "diagnose"
  kubectl get pods -A -o wide
  kubectl get csidriver,volumeattachment,pv -o wide
  kubectl get volumeattachment -o yaml | tail -n 60
  echo "---- volume attachments by PV, each node's volumesInUse, each PV's finalizers"
  kubectl get volumeattachment -o jsonpath='{range .items[*]}{.metadata.name} pv={.spec.source.persistentVolumeName} node={.spec.nodeName} attached={.status.attached}{"\n"}{end}'
  kubectl get nodes -o jsonpath='{range .items[*]}{.metadata.name}: {.status.volumesInUse}{"\n"}{end}'
  kubectl get pv -o jsonpath='{range .items[*]}{.metadata.name}: {.metadata.finalizers} deletion={.metadata.deletionTimestamp}{"\n"}{end}'
  kd get daemonsets,deployments -o wide
  ka describe pods
  ka get events --sort-by=.lastTimestamp | tail -n 60
  kd get events --sort-by=.lastTimestamp | tail -n 40
  for pod in $(kd get pods -o name); do
    for c in agentfs-csi agentfs-csi-hosts csi-attacher csi-provisioner; do
      kd logs "$pod" -c "$c" --tail=200 2>/dev/null | sed "s|^|$pod/$c: |"
      kd logs "$pod" -c "$c" --previous --tail=100 2>/dev/null | sed "s|^|$pod/$c (previous): |"
    done
  done
  echo "---- saved logs"
  tail -n 100 "$LOGS"/*.log 2>/dev/null
  return 0
}

case "${1:-}" in
gateway) gateway; exit 0 ;;
diagnose) diagnose; exit 0 ;;
"") ;;
*) echo "usage: $0 [gateway|diagnose]" >&2; exit 2 ;;
esac

: "${GIT_SERVER_REPOS:?start ci/git-http-server.sh first}" "${GIT_SERVER_HTPASSWD:?}" "${GIT_SERVER_DIR:?}"
REMOTE=$GIT_SERVER_REPOS/history.git
WORK=$(mktemp -d)
on_exit 'rm -rf "$WORK"'

# The pod with <label> not being deleted.
pod_of() { # label
  kd get pod -l "$1" -o go-template \
    --template '{{range .items}}{{if not .metadata.deletionTimestamp}}{{.metadata.name}}{{"\n"}}{{end}}{{end}}' |
    sed -n 1p
}
hosts_pod() { pod_of "$HOSTS_LABEL"; }
# Waits until a pod with <label> exists and is Ready; prints its name.
ready_pod() { # label
  local pod deadline=$((SECONDS + 300))
  until pod=$(pod_of "$1") && [ -n "$pod" ]; do
    [ $SECONDS -lt $deadline ] || fail "no pod with $1"
    sleep 2
  done
  kd wait --for=condition=Ready "pod/$pod" --timeout=300s >/dev/null || fail "$pod ($1) never became Ready"
  echo "$pod"
}
hgit() { kd exec "$(hosts_pod)" -c agentfs-csi-hosts -- git --git-dir "$BASE/$HANDLE/state/history.git" "$@"; }
file_rev() { echo "root:files/$(tree_git_fanned "$1")"; }
plugin_image() { kd get pod "$(pod_of "$PLUGIN_LABEL")" -o jsonpath='{.spec.containers[?(@.name=="agentfs-csi")].image}' 2>/dev/null; }
hosts_image() { kd get pod "$(pod_of "$HOSTS_LABEL")" -o jsonpath='{.spec.containers[?(@.name=="agentfs-csi-hosts")].image}' 2>/dev/null; }

step "main's commit and image"
# The release with named profiles this path upgrades from.
FROM_MAIN=ba1a4fe3de2dbc90597da37447283d5953b99202
MAIN=$(git rev-parse --verify "$FROM_MAIN^{commit}") || fail "no commit $FROM_MAIN: fetch the full history"
echo "main: $(git log -1 --format='%h %s' "$MAIN")"
git archive "$MAIN" deploy/csi ci/k8s-csi | tar -x -C "$WORK"
[ -d "$WORK/deploy/csi/profiles" ] ||
  fail "main's deploy/csi at $MAIN has no profiles: this is not the release with named profiles"
if docker pull -q "ghcr.io/mcurcio/agentfs:$MAIN"; then
  docker tag "ghcr.io/mcurcio/agentfs:$MAIN" agentfs:main
  pass "main's image ghcr.io/mcurcio/agentfs:$MAIN pulled"
else
  echo "ghcr.io/mcurcio/agentfs:$MAIN cannot be pulled: building it from $MAIN"
  git worktree add --detach "$WORK/src" "$MAIN"
  docker build -q -t agentfs:main "$WORK/src" >/dev/null
  git worktree remove --force "$WORK/src"
  pass "main's image built from $MAIN"
fi
kind load docker-image agentfs:main --name "$KIND_CLUSTER"
# main's CI overlay, its image main's (the overlay names agentfs:ci).
mkdir -p "$WORK/main-driver"
cat >"$WORK/main-driver/kustomization.yaml" <<EOF
apiVersion: kustomize.config.k8s.io/v1beta1
kind: Kustomization
resources:
  - ../ci/k8s-csi/driver
images:
  - name: agentfs
    newTag: main
EOF

step "git server"
rm -rf "$REMOTE"
git init -q --bare "$REMOTE"
others=$(grep -v "^agentfs:" "$GIT_SERVER_HTPASSWD" || true)
{ [ -n "$others" ] && echo "$others"; echo "agentfs:$(openssl passwd -apr1 ci-csi-password)"; } \
  >"$GIT_SERVER_HTPASSWD"
GW=$(gateway)
[ -n "$GW" ] || fail "no IPv4 gateway on the kind network"

step "main's driver, a claim and a pod writing to it"
kubectl apply -f "$WORK/deploy/csi/namespace.yaml"
# Both releases' remote `origin` on the runner's git server, over https.
kubectl apply -f - <<EOF
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata:
  name: git-server-runner
  namespace: $DNS
  labels:
    kubernetes.io/service-name: git-server
    endpointslice.kubernetes.io/managed-by: ci.agentfs
addressType: IPv4
ports:
  - name: http
    port: 8080
    protocol: TCP
  - name: https
    port: 8443
    protocol: TCP
endpoints:
  - addresses: ["$GW"]
EOF
# main's driver reads `origin` from its credentials Secret; this tree's from
# its remote object (applied with this tree's overlay below).
runner_ca_secret "$DNS" agentfs-csi-credentials ci-origin-ca
kubectl apply -k "$WORK/main-driver"
# Both DaemonSets are OnDelete, which `kubectl rollout status` refuses.
OLD_PLUGIN=$(ready_pod "$PLUGIN_LABEL")
ready_pod "$HOSTS_LABEL" >/dev/null
assert_eq agentfs:main "$(plugin_image)" "main's node plugin $OLD_PLUGIN runs main's image"
kubectl apply -f "$WORK/ci/k8s-csi/apps/storageclass.yaml"
assert_eq ci "$(kubectl get storageclass agentfs-ci -o jsonpath='{.parameters.profile}')" \
  "main's class agentfs-ci names the profile ci"
kubectl apply -f - <<EOF
apiVersion: v1
kind: Namespace
metadata:
  name: $APPS
  labels:
    pod-security.kubernetes.io/enforce: restricted
EOF
# The claim `old` on the class agentfs-ci; `volumeName` binds it to a static PV.
claim_old() { # [volumeName]
  ka apply -f - <<EOF
apiVersion: v1
kind: PersistentVolumeClaim
metadata: { name: old }
spec:
  storageClassName: agentfs-ci
  accessModes: [ReadWriteOnce]
  resources: { requests: { storage: 1Gi } }
${1:+  volumeName: $1}
EOF
}
# A pod on the claim: <script> after the volume is mounted at /data.
pod_on_old() { # name script
  ka apply -f - <<EOF
apiVersion: v1
kind: Pod
metadata: { name: $1 }
spec:
  automountServiceAccountToken: false
  terminationGracePeriodSeconds: 5
  securityContext:
    runAsNonRoot: true
    runAsUser: 10000
    runAsGroup: 10000
    fsGroup: 10000
    fsGroupChangePolicy: OnRootMismatch
    seccompProfile: { type: RuntimeDefault }
  containers:
    - name: c
      image: agentfs:ci
      imagePullPolicy: IfNotPresent
      command:
        - sh
        - -c
        - |
$(sed 's/^/          /' <<<"$2")
      securityContext:
        allowPrivilegeEscalation: false
        capabilities: { drop: [ALL] }
      volumeMounts:
        - { name: data, mountPath: /data }
  volumes:
    - name: data
      persistentVolumeClaim: { claimName: old }
EOF
}
claim_old
pod_on_old before "trap 'exit 0' TERM
printf 'from main' >/data/before.txt && sync /data/before.txt
while :; do sleep 1; done"
ka wait --for=condition=Ready pod/before --timeout=300s >/dev/null || fail "the pod before never became Ready"
PV=$(ka get pvc old -o jsonpath='{.spec.volumeName}')
HANDLE=$(kubectl get pv "$PV" -o jsonpath='{.spec.csi.volumeHandle}')
[ -n "$HANDLE" ] || fail "the claim old has no volume"
kubectl get pv "$PV" -o jsonpath='{.spec.csi.volumeAttributes}' >"$LOGS/main-context.json"
grep -q '"profile":"ci"' "$LOGS/main-context.json" ||
  fail "main's PV names no profile: this is not main's context ($(cat "$LOGS/main-context.json"))"
IDENTITY=$(kubectl get pv "$PV" -o jsonpath='{.spec.csi.volumeAttributes.identity}')
[ -n "$IDENTITY" ] || fail "main's PV carries no identity"
NODE_KEY=$(kubectl get pv "$PV" -o jsonpath='{.spec.nodeAffinity.required.nodeSelectorTerms[0].matchExpressions[0].key}')
NODE_VALUE=$(kubectl get pv "$PV" -o jsonpath='{.spec.nodeAffinity.required.nodeSelectorTerms[0].matchExpressions[0].values[0]}')
[ -n "$NODE_KEY" ] && [ -n "$NODE_VALUE" ] || fail "main's PV is pinned to no node"
wait_for 120 sh -c "kubectl -n $DNS exec $(hosts_pod) -c agentfs-csi-hosts -- git --git-dir $BASE/$HANDLE/state/history.git rev-parse -q --verify root >/dev/null" ||
  fail "main's volume $HANDLE has no root"
pass "main's volume $HANDLE (context $(cat "$LOGS/main-context.json")) holds before.txt"

step "the upgrade, as the runbook says"
# Step 1: stop the claim's pod, so the node is idle and switches by itself.
ka delete pod before --wait=true --timeout=180s
# The remote `origin` as a remote object (docs/runbooks/upgrading-the-csi-driver.md,
# "To remote objects"); the old ConfigMap and Secret are deleted once the
# node has switched.
runner_ca_secret "$DNS" agentfs-remote-origin agentfsCAInfo
kubectl apply -k ci/k8s-csi/driver
# main's plugin sees the new hosts template, finds nothing holds its node,
# and deletes the hosts pod and then its own.
on_new_release() { [ "$(plugin_image)" = agentfs:ci ] && [ "$(hosts_image)" = agentfs:ci ]; }
wait_for 300 on_new_release ||
  fail "the node never switched to this tree's release (plugin $(plugin_image), hosts $(hosts_image))"
ready_pod "$PLUGIN_LABEL" >/dev/null
ready_pod "$HOSTS_LABEL" >/dev/null
pass "the idle node switched to this tree's plugin and hosts pod"
kd delete configmap agentfs-csi-remotes --ignore-not-found
kd delete secret agentfs-csi-credentials --ignore-not-found

step "(1) a pod on the old claim is refused, naming the profile"
pod_on_old refused "while :; do sleep 1; done"
# The attach step reads the context first: its FailedAttachVolume names it.
named_profile() {
  ka get events --field-selector "involvedObject.name=refused" \
    -o jsonpath='{range .items[*]}{.reason}: {.message}{"\n"}{end}' | grep -F 'the volume attribute `profile` is deleted'
}
wait_for 180 named_profile || fail "no event on the pod refused names the deleted profile: $(ka describe pod refused | tail -n 20)"
pass "a pod on main's PV is refused: the volume attribute \`profile\` is deleted"
# The refused attach leaves a VolumeAttachment (attached: false) that the
# attach/detach controller holds while it takes the volume for mounted on
# the node. It lets go only when the node's status.volumesInUse changes:
# delete the pod before the kubelet has reported the volume in use, and no
# change comes until the node's next full status report (about 5 minutes),
# so the PV stays Terminating behind the attachment. Wait for the report,
# delete the pod, then wait for the attachment to go.
REFUSED_NODE=$(ka get pod refused -o jsonpath='{.spec.nodeName}')
IN_USE="kubernetes.io/csi/$DRIVER^$HANDLE"
in_use() {
  kubectl get node "$REFUSED_NODE" -o jsonpath='{range .status.volumesInUse[*]}{@}{"\n"}{end}' | grep -Fx "$IN_USE"
}
wait_for 120 in_use || fail "node $REFUSED_NODE never reported $IN_USE in its volumesInUse"
pass "node $REFUSED_NODE reports the refused pod's volume in use"
ka delete pod refused --wait=true --timeout=180s
attachment_of_pv() {
  kubectl get volumeattachment -o jsonpath='{range .items[*]}{.spec.source.persistentVolumeName}{"\n"}{end}' | grep -Fx "$PV"
}
no_attachment() { ! attachment_of_pv; }
wait_for 180 no_attachment || fail "a VolumeAttachment still names $PV: $(kubectl get volumeattachment -o wide)"
pass "no VolumeAttachment names $PV once the refused pod is gone"

step "(2) the rebind, as the runbook says; a new pod on the claim"
# Keep the volume: the PV retained, then the claim and the PV deleted (no
# DeleteVolume runs for a retained PV).
kubectl patch pv "$PV" -p '{"spec":{"persistentVolumeReclaimPolicy":"Retain"}}'
ka delete pvc old --wait=true --timeout=120s
kubectl delete pv "$PV" --wait=true --timeout=120s
# The class's parameters are immutable: main's replaced by this tree's.
kubectl delete storageclass agentfs-ci
kubectl apply -f ci/k8s-csi/apps/storageclass.yaml
# The static PV: the same handle and node, the six keys (the class's
# mirror, no patch remote, the profile's rule files as the claim's, SQLite
# groups on).
kubectl apply -f - <<EOF
apiVersion: v1
kind: PersistentVolume
metadata:
  name: $PV-rebound
spec:
  capacity: { storage: 1Gi }
  accessModes: [ReadWriteOnce]
  persistentVolumeReclaimPolicy: Retain
  storageClassName: agentfs-ci
  claimRef: { namespace: $APPS, name: old }
  nodeAffinity:
    required:
      nodeSelectorTerms:
        - matchExpressions:
            - { key: $NODE_KEY, operator: In, values: [$NODE_VALUE] }
  csi:
    driver: $DRIVER
    volumeHandle: $HANDLE
    volumeAttributes:
      identity: '$IDENTITY'
      mirrors: origin
      patchRemote: none
      exclude: |
        *.log
      attributes: |
        secrets/** -agentfs
      sqlite: "true"
EOF
claim_old "$PV-rebound"
pod_on_old after "trap 'exit 0' TERM
printf 'after the upgrade' >/data/after.txt && sync /data/after.txt
while :; do sleep 1; done"
ka wait --for=condition=Ready pod/after --timeout=300s >/dev/null || fail "the pod after on the rebound claim never became Ready"
assert_eq "from main" "$(ka exec after -- cat /data/before.txt)" "the new pod reads main's before.txt"
assert_eq "after the upgrade" "$(ka exec after -- cat /data/after.txt)" "and its own after.txt"

step "(3) the claim record is version 2"
record=$(kd exec "$(hosts_pod)" -c agentfs-csi-hosts -- cat "$BASE/$HANDLE/csi.json")
echo "$record"
assert_eq 2 "$(jq -r .v <<<"$record")" "the volume's claim record was written again at version 2"
assert_eq "origin none" "$(jq -r '"\(.claim.settings.mirrors | join(",")) \(.claim.settings.patch_remote // "none")"' <<<"$record")" \
  "with the static PV's mirror and no patch remote"

step "(4) the history holds both writes"
in_history() { # file content
  [ "$(hgit show "$(file_rev "$1")" 2>/dev/null)" = "$2" ]
}
wait_for 120 in_history before.txt "from main" || fail "the history lacks main's before.txt"
wait_for 120 in_history after.txt "after the upgrade" || fail "the history lacks after.txt"
pass "the volume's history holds before.txt and after.txt"

ka delete pod after --wait=true --timeout=120s
pass "main's volume is served by the new release after the runbook's rebind"
