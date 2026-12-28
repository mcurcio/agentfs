#!/usr/bin/env bash
# End-to-end test of the CSI driver (docs/csi.md) on the tree engine in a
# kind cluster: deploys ci/k8s-csi/driver (the CI overlay of deploy/csi)
# and ci/k8s-csi/apps, and checks, from real pods:
#
#   (a) deploy/csi passes server-side validation;
#   (b) the driver registers on the node with its topology (its node's
#       key and the plugin's);
#   (c) the RBAC inventory holds (`kubectl auth can-i`: the node plugin's
#       account is csi-provisioner's and the node plugin's eviction
#       watch's, which holds its token and lists and watches PVs;
#       csi-attacher's is the controller's, and its token reaches the
#       controller's agentfs-csi only where disks are installed; the node plugin's account reads its
#       namespace's pods, DaemonSets and ControllerRevisions and deletes
#       pods there, for the switch at an idle node, and reads or writes no
#       pod elsewhere), the class admission policy refuses a class with reclaim
#       policy Retain, the switch policy refuses that account's delete of
#       a pod not the driver's own, and the provisioner policy refuses that account
#       another driver's PV, this driver's without a token naming the
#       PV's node, and, with a token bound to the node plugin's pod, a PV
#       that claims to be remote-backed without an identity whose home is
#       a remote and whose id is its handle (every claim below is
#       provisioned and deleted through it, with the real token);
#   (d) one restricted writer (uid 10000, primary group 3000, fsGroup 3001)
#       on a RWO claim, its PV pinned to the node by the driver's topology;
#       one `agentfs host` runs the volume, and the writer's /data is a view
#       of it (source agentfs:<volume>) at the kubelet's target;
#   (e) the writer's files, created through its fsGroup, are in the
#       volume's history (`<base>/<id>/state/history.git`, ref root), with
#       Agentfs-Pod and Agentfs-Namespace trailers naming the pod;
#   (e2) the claim's annotations are in its PV's context, its `*.log` is
#       not recorded, and the agentfs-claim-settings policy admits an edit
#       and an addition of what it records, and refuses a removal, a sqlite
#       that is no switch, and an added live-patches or unknown annotation;
#   (f) the class's mirror (HTTPS with credentials) is mirrored: logged
#       `(alarms)` at the host's boot, and the runner's git server gets the
#       volume's prefix root (refs/agentfs/<volume>/v0/root) at the
#       volume's root commit, and no ref outside the prefix;
#   (g) a second pod on the claim gets a FailedMount event: several pods on
#       one volume are not built;
#   (h) kill -9 of the volume's host: the plugin starts a new one, the
#       writer's mount comes back live (HostToContainer), and a new write
#       is recorded;
#   (i) deleting the node plugin pod: the new one reconnects to the
#       running host (the same pid, no new boot of it, its reconnect line
#       logged), and a new write is recorded;
#   (i2) deleting the hosts pod: the old host goes with its keeper, the
#       plugin exits on the keeper's loss, the new keeper boots a new host,
#       the writer's mount comes back live, and a new write is recorded;
#   (j) an inline (ephemeral) volume and a ReadWriteMany claim are refused,
#       and claims of classes with onDelete: delete, startFrom, a profile
#       or an undefined mirror, and a claim with a rule tree volumes do not
#       build, stay Pending, each with a ProvisioningFailed event naming the
#       refusal;
#   (k) deleting the writer leaves no view of the volume on the node and no
#       host; deleting the claim deletes the PV and keeps the volume's
#       directory (csi.retained.json) and its history; the git server's
#       prefix root is the kept history's last root commit.
#
# Needs docker, kind and kubectl (ci/install-kind.sh), a kind cluster
# $KIND_CLUSTER (default agentfs-csi) with the image agentfs:ci loaded,
# and the git server from ci/git-http-server.sh started with
# GIT_SERVER_EXTRA_LISTEN set to the kind network's gateway
# (`ci/e2e-csi.sh gateway`), its output in the environment. Locally:
#
#   docker build -t agentfs:ci .
#   kind create cluster --name agentfs-csi --config ci/kind/cluster.yaml --image "$KIND_NODE_IMAGE"
#   kind load docker-image agentfs:ci --name agentfs-csi
#   eval "$(GIT_SERVER_EXTRA_LISTEN=$(ci/e2e-csi.sh gateway) ci/git-http-server.sh start /tmp/gs | sed 's/^/export /')"
#   ci/e2e-csi.sh            # ci/e2e-csi.sh diagnose after a failure
#
# CSI_INSTALL=chart tests a driver installed beforehand from
# charts/agentfs-csi (ci/helm-csi-install.sh, the helm workflow's e2e
# job) instead of deploying ci/k8s-csi/driver; every check is the same.
#
# The FUSE module must be loaded on the host (modprobe fuse).

. "$(dirname "$0")/lib.sh"
. "$(dirname "$0")/tree-git-test-lib.sh"

KIND_CLUSTER=${KIND_CLUSTER:-agentfs-csi}
NODE=$KIND_CLUSTER-control-plane
DNS=agentfs-csi
APPS=agentfs-csi-e2e-apps
DRIVER=agentfs.mcurcio.github.io
BASE=/var/lib/agentfs-csi/volumes
PLUGIN_LABEL=app.kubernetes.io/name=agentfs-csi-node
LOGS=${E2E_CSI_LOGS:-${RUNNER_TEMP:-/tmp}/agentfs-csi-kind-logs}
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
  kubectl get nodes -o wide
  kubectl get pods -A -o wide
  kubectl get volumeattachment -o wide
  kubectl -n agentfs-csi logs deployment/agentfs-csi-controller --all-containers --tail=200
  kubectl get csidriver,csinode,pv -o wide
  ka get pvc,pods -o wide
  ka describe pods
  ka describe pvc
  kd describe pods
  ka get events --sort-by=.lastTimestamp | tail -n 60
  kd get events --sort-by=.lastTimestamp | tail -n 40
  for pod in $(kd get pods -o name); do
    for c in agentfs-csi agentfs-csi-hosts csi-provisioner node-driver-registrar; do
      kd logs "$pod" -c "$c" --tail=200 2>/dev/null | sed "s|^|$pod/$c: |"
      kd logs "$pod" -c "$c" --previous --tail=100 2>/dev/null | sed "s|^|$pod/$c (previous): |"
    done
  done
  echo "---- saved logs"
  tail -n 100 "$LOGS"/*.log 2>/dev/null
  echo "---- node mounts"
  docker exec "$NODE" sh -c "grep -E 'agentfs|fuse|kubernetes.io~csi' /proc/self/mountinfo"
  echo "---- node processes"
  docker exec "$NODE" sh -c "ps -eo pid,args | grep -E 'agentfs|tini' | grep -v grep"
  echo "---- volumes on the node"
  docker exec "$NODE" sh -c "ls -la $BASE $BASE/* 2>&1"
  echo "---- git server"
  tail -n 40 "${GIT_SERVER_DIR:-/nonexistent}"/logs/*.log 2>/dev/null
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

set_password() { # user password
  local others
  others=$(grep -v "^$1:" "$GIT_SERVER_HTPASSWD" || true)
  { [ -n "$others" ] && echo "$others"; echo "$1:$(openssl passwd -apr1 "$2")"; } \
    >"$GIT_SERVER_HTPASSWD"
}

plugin_pod() {
  kd get pod -l "$PLUGIN_LABEL" -o go-template \
    --template '{{range .items}}{{if not .metadata.deletionTimestamp}}{{.metadata.name}}{{"\n"}}{{end}}{{end}}' |
    sed -n 1p
}
in_plugin() { kd exec "$(plugin_pod)" -c agentfs-csi -- "$@"; }
# The node's agentfs-csi logs: the plugin's and the hosts pod's.
plugin_log() { agentfs_node_log "$NODE"; }

# git on the volume's history, in the node plugin.
hgit() { in_plugin git --git-dir "$BASE/$HANDLE/state/history.git" "$@"; }
# Where <path>'s bytes are in a tree commit (docs/trees.md).
file_rev() { echo "root:files/$(tree_git_fanned "$1")"; }

# History is built behind the calls: waits until the root's history has
# <path> with <content>.
wait_history() { # path content [seconds]
  local deadline=$((SECONDS + ${3:-90}))
  until [ "$(hgit show "$(file_rev "$1")" 2>/dev/null)" = "$2" ]; do
    [ $SECONDS -lt $deadline ] || fail "the volume's history never had $1 = '$2'"
    sleep 1
  done
  pass "the history has $1"
}
# The message of the newest root commit that recorded <path>.
history_message() { hgit log -1 --format=%B root -- "files/$(tree_git_fanned "$1")"; }
# The uid the history records <path> with (lines/ metadata).
history_uid() {
  hgit show "root:lines/$(tree_git_fanned "$1")" | grep -o '"uid":[0-9]*' | cut -d: -f2
}

# Runs a shell command in a pod of the apps namespace.
in_pod() { ka exec "$1" -- sh -c "$2"; }

# Waits until the writer reads a.txt, which only a live view of the volume
# shows: its mount is back.
wait_live() { # seconds
  local deadline=$((SECONDS + $1))
  until [ "$(in_pod writer 'cat /data/a.txt' 2>/dev/null)" = a ]; do
    [ $SECONDS -lt $deadline ] || fail "the writer's view never came back within $1 s"
    sleep 1
  done
  pass "the writer's view is live"
}

# Waits for an event on <object> whose message contains <text>.
wait_event() { # object-name reason text seconds
  local deadline=$((SECONDS + $4)) events
  until events=$(ka get events --field-selector "involvedObject.name=$1,reason=$2" \
    -o jsonpath='{range .items[*]}{.message}{"\n"}{end}' 2>/dev/null) &&
    grep -qi -- "$3" <<<"$events"; do
    [ $SECONDS -lt $deadline ] || fail "no $2 event on $1 naming '$3' (got: $events)"
    sleep 2
  done
  pass "$1: $2 names '$3'"
}

# The pids and command lines of the processes on the node whose command
# line matches the glob <pattern>, one per line. (The node image has no
# pgrep.)
node_procs() { # pattern
  docker exec "$NODE" sh -c '
    for d in /proc/[0-9]*; do
      [ "${d#/proc/}" = $$ ] && continue
      c=$(tr "\\0" " " <"$d/cmdline" 2>/dev/null) || continue
      case "$c" in
        $1) echo "${d#/proc/} $c" ;;
      esac
    done' sh "$1"
}

# SIGKILLs every process on the node whose command line matches the glob
# <pattern>; fails if there is none.
node_kill() { # pattern
  docker exec "$NODE" sh -c '
    found=1
    for d in /proc/[0-9]*; do
      [ "${d#/proc/}" = $$ ] && continue
      c=$(tr "\\0" " " <"$d/cmdline" 2>/dev/null) || continue
      case "$c" in
        $1) echo "kill -9 ${d#/proc/}: $c"; kill -9 "${d#/proc/}" && found=0 ;;
      esac
    done
    exit $found' sh "$1"
}

# The volume's host: `agentfs --state <base>/<pv>/state host ...`.
host_pattern() { echo "*--state $BASE/$HANDLE/state host *"; }
host_pids() { node_procs "$(host_pattern)" | cut -d' ' -f1; }
# Waits until exactly one host of the volume runs, other than pid <old>;
# sets HOST_PID.
wait_host() { # [old-pid] [seconds]
  local deadline=$((SECONDS + ${2:-120})) pids
  while :; do
    pids=$(host_pids)
    if [ "$(printf '%s' "$pids" | grep -c .)" = 1 ] && [ "$pids" != "${1:-}" ]; then
      HOST_PID=$pids
      break
    fi
    [ $SECONDS -lt $deadline ] || fail "no single new host of $PV (old: ${1:-none}; now: $(node_procs "$(host_pattern)"))"
    sleep 1
  done
  pass "one host of $PV runs (pid $HOST_PID)"
}

# How many times the plugin's log has the host's line for the class's
# mirrored remote: once per boot of the host under this plugin.
not_built_lines() {
  plugin_log | grep -cF "[host $HANDLE] not built: remote.origin.url (alarms): " || true
}

# The node's mounts whose source is the volume's view (agentfs:<volume>).
view_mounts() { docker exec "$NODE" grep -F " agentfs:$VOLUME" /proc/self/mountinfo || true; }

# `yes` or `no` for the service account <sa> of the driver's namespace.
can_i() { # sa verb resource [namespace]
  kubectl auth can-i "$2" "$3" --as "system:serviceaccount:$DNS:$1" -n "${4:-$DNS}" 2>/dev/null || true
}

step "git server and cluster"
rm -rf "$REMOTE"
git init -q --bare "$REMOTE"
set_password agentfs ci-csi-password
GW=$(gateway)
[ -n "$GW" ] || fail "no IPv4 gateway on the kind network"
kubectl get nodes -o wide
NODE_NAME=$(kubectl get nodes -o jsonpath='{.items[0].metadata.name}')

step "(a) deploy/csi passes server-side validation"
kubectl apply -f deploy/csi/namespace.yaml
# A server-side dry run makes no namespace, and refuses what is put in a
# missing one.
kubectl create namespace agentfs-disks
kubectl apply --dry-run=server -k deploy/csi >/dev/null
pass "kubectl apply --dry-run=server -k deploy/csi"

step "(b) deploy the driver"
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
case "${CSI_INSTALL:-kustomize}" in
kustomize)
  runner_ca_secret "$DNS" agentfs-remote-origin agentfsCAInfo
  kubectl apply -k ci/k8s-csi/driver
  ;;
chart) helm status agentfs-csi -n "$DNS" >/dev/null || fail "no agentfs-csi release (ci/helm-csi-install.sh)" ;;
*) fail "CSI_INSTALL is kustomize or chart, not $CSI_INSTALL" ;;
esac
deadline=$((SECONDS + 300))
until [ -n "$(plugin_pod)" ]; do
  [ $SECONDS -lt $deadline ] || fail "no node plugin pod appeared"
  sleep 1
done
kd wait --for=condition=Ready pod -l "$PLUGIN_LABEL" --timeout=300s >/dev/null ||
  fail "the node plugin never became Ready"
pass "the node plugin is Ready"
kd rollout status deployment/agentfs-csi-controller --timeout=300s >/dev/null ||
  fail "the controller (csi-attacher) never became Ready"
pass "the controller is Ready"
# Each controller pod's livenessprobe answers from the CSI Probe call on
# the controller's socket (the API server's proxy reaches the pod's port).
for pod in $(kd get pod -l app.kubernetes.io/name=agentfs-csi-controller \
  -o jsonpath='{.items[*].metadata.name}'); do
  assert_eq ok "$(kubectl get --raw "/api/v1/namespaces/$DNS/pods/$pod:9808/proxy/healthz")" \
    "controller pod $pod's livenessprobe answers"
done
assert_eq 1 "$(kd get pdb agentfs-csi-controller -o jsonpath='{.spec.maxUnavailable}')" \
  "the controller's disruption budget lets a drain evict one pod at a time"
assert_eq true "$(kubectl get csidriver "$DRIVER" -o jsonpath='{.spec.attachRequired}')" \
  "the CSIDriver requires the attach step"
deadline=$((SECONDS + 120))
until kubectl get csinode "$NODE_NAME" -o jsonpath='{.spec.drivers[*].name}' | grep -w "$DRIVER" >/dev/null; do
  [ $SECONDS -lt $deadline ] || fail "the CSINode of $NODE_NAME never listed $DRIVER"
  sleep 1
done
pass "CSINode $NODE_NAME lists $DRIVER"
assert_eq "$NODE_NAME" "$(kubectl get csinode "$NODE_NAME" -o jsonpath="{.spec.drivers[?(@.name==\"$DRIVER\")].nodeID}")" \
  "the node id is the node's name"
TOPOLOGY=topology.agentfs.mcurcio.github.io/node
PLUGIN_TOPOLOGY=topology.agentfs.mcurcio.github.io/plugin
DISK_TOPOLOGY=topology.agentfs.mcurcio.github.io/disk
# A node says it takes volumes on disks of their own where they are installed.
EXPECTED="$TOPOLOGY $PLUGIN_TOPOLOGY"
if kubectl get role -n agentfs-disks agentfs-csi-disks-node >/dev/null 2>&1; then
  EXPECTED="$DISK_TOPOLOGY $EXPECTED"
fi
assert_eq "$EXPECTED" \
  "$(kubectl get csinode "$NODE_NAME" -o jsonpath="{.spec.drivers[?(@.name==\"$DRIVER\")].topologyKeys[*]}" | tr ' ' '\n' | sort | xargs)" \
  "the driver's topology keys: the node's, the plugin's and, with disks, the disks'"
deadline=$((SECONDS + 60))
until [ "$(kubectl get node "$NODE_NAME" -o go-template="{{index .metadata.labels \"$TOPOLOGY\"}}")" = "$NODE_NAME" ]; do
  [ $SECONDS -lt $deadline ] || fail "the node never got the label $TOPOLOGY=$NODE_NAME"
  sleep 1
done
pass "the node is labelled $TOPOLOGY=$NODE_NAME"
assert_eq true "$(kubectl get node "$NODE_NAME" -o go-template="{{index .metadata.labels \"$PLUGIN_TOPOLOGY\"}}")" \
  "the node is labelled $PLUGIN_TOPOLOGY=true, which a remote-backed PV selects"

step "(c) the RBAC inventory"
for check in "get secrets" "list secrets" "create pods" "patch volumeattachments.storage.k8s.io" "update leases.coordination.k8s.io"; do
  # shellcheck disable=SC2086
  assert_eq no "$(can_i agentfs-csi-node $check)" "the node plugin's account cannot $check"
  # shellcheck disable=SC2086
  assert_eq no "$(can_i agentfs-csi-node $check $APPS)" "the node plugin's account cannot $check in $APPS"
done
# The remote `origin`'s grant: its one remote object, by name (docs/csi.md
# "Remotes and credentials").
for check in "get secrets/agentfs-remote-origin" "watch secrets/agentfs-remote-origin"; do
  # shellcheck disable=SC2086
  assert_eq yes "$(can_i agentfs-csi-node $check)" "the node plugin's account can $check, by its grant"
done
assert_eq no "$(can_i agentfs-csi-node get secrets/agentfs-remote-other)" \
  "the node plugin's account cannot read a remote object no grant names"
# The switch at an idle node (Role agentfs-csi-node-switch): the plugin
# reads its namespace's pods and DaemonSets and deletes pods there, which
# the switch policy, checked below, narrows to its own node's two pods.
for check in "get pods" "list pods" "watch pods" "delete pods" \
  "get daemonsets.apps" "list daemonsets.apps" "watch daemonsets.apps" \
  "get controllerrevisions.apps" "list controllerrevisions.apps" "watch controllerrevisions.apps"; do
  # shellcheck disable=SC2086
  assert_eq yes "$(can_i agentfs-csi-node $check)" "the node plugin's account can $check in $DNS, for the switch"
done
for check in "update pods" "patch pods" "update daemonsets.apps" "patch daemonsets.apps" \
  "create daemonsets.apps" "delete daemonsets.apps"; do
  # shellcheck disable=SC2086
  assert_eq no "$(can_i agentfs-csi-node $check)" "the node plugin's account cannot $check"
done
for ns in "$APPS" default kube-system; do
  for check in "get pods" "list pods" "delete pods"; do
    # shellcheck disable=SC2086
    assert_eq no "$(can_i agentfs-csi-node $check "$ns")" "the node plugin's account cannot $check in $ns"
  done
done
for check in "get pods" "list pods" "delete pods"; do
  # shellcheck disable=SC2086
  assert_eq no "$(kubectl auth can-i $check --all-namespaces --as "system:serviceaccount:$DNS:agentfs-csi-node" 2>/dev/null || true)" \
    "the node plugin's account cannot $check cluster-wide"
done
assert_eq yes "$(can_i agentfs-csi-node create persistentvolumes)" "csi-provisioner (the node plugin's account) creates PVs"
assert_eq yes "$(can_i agentfs-csi-node list nodes)" "and reads the nodes' topology"
assert_eq yes "$(can_i agentfs-csi-node list persistentvolumes)" "the eviction watch lists PVs"
assert_eq yes "$(can_i agentfs-csi-node watch persistentvolumes)" "and watches them"
assert_eq yes "$(can_i agentfs-csi-node list volumeattachments.storage.k8s.io)" \
  "and reads VolumeAttachments, to delete no attached volume"
for check in "get secrets" "create pods" "list pods" "delete pods" "delete persistentvolumes" "create persistentvolumes" "update persistentvolumeclaims"; do
  # shellcheck disable=SC2086
  assert_eq no "$(can_i agentfs-csi-attacher $check)" "csi-attacher's account cannot $check"
done
assert_eq yes "$(can_i agentfs-csi-attacher patch volumeattachments.storage.k8s.io)" \
  "csi-attacher's account marks VolumeAttachments"
assert_eq yes "$(can_i agentfs-csi-attacher update leases.coordination.k8s.io)" \
  "csi-attacher's account holds its leader lease"
# The controller asks the API server only for volumes on disks of their own,
# which deploy/csi installs and the chart leaves out by default.
if [ "${CSI_INSTALL:-kustomize}" = chart ]; then
  kd exec deployment/agentfs-csi-controller -c agentfs-csi -- \
    test ! -e /var/run/secrets/kubernetes.io/serviceaccount/token ||
    fail "the controller's agentfs-csi container holds an API token"
  pass "without disks, the controller's agentfs-csi container holds no API token"
else
  kd exec deployment/agentfs-csi-controller -c agentfs-csi -- \
    test -s /var/run/secrets/kubernetes.io/serviceaccount/token ||
    fail "the controller's agentfs-csi holds no API token: it can make no helper"
  pass "the controller's agentfs-csi container holds its token, for the helpers"
  for check in "create statefulsets.apps" "delete statefulsets.apps" "update pods"; do
    # shellcheck disable=SC2086
    assert_eq yes "$(can_i agentfs-csi-attacher $check agentfs-disks)" "the controller's account can $check in agentfs-disks"
    # shellcheck disable=SC2086
    assert_eq no "$(can_i agentfs-csi-attacher $check)" "and cannot in $DNS"
  done
fi
in_plugin test -s /var/run/secrets/kubernetes.io/serviceaccount/token ||
  fail "the node plugin's agentfs-csi holds no API token: its eviction watch cannot list PVs"
pass "the node plugin's agentfs-csi holds its token, for the eviction watch"
denied=
deadline=$((SECONDS + 90))
while [ $SECONDS -lt $deadline ]; do
  if out=$(kubectl apply -f - 2>&1 <<EOF
apiVersion: storage.k8s.io/v1
kind: StorageClass
metadata:
  name: agentfs-ci-retain
provisioner: $DRIVER
parameters: { mirrors: origin }
reclaimPolicy: Retain
EOF
  ); then
    kubectl delete storageclass agentfs-ci-retain --ignore-not-found >/dev/null
    sleep 3
    continue
  fi
  denied=$out
  break
done
[ -n "$denied" ] || fail "a class with reclaimPolicy Retain was admitted"
assert_contains "$denied" "agentfs-class" "a class with reclaimPolicy Retain is denied by the class policy"
# RBAC lets the node plugin's account delete any PV; the provisioner
# policy narrows it to this driver's PVs on the token's own node. As that
# account (impersonated: no node in the token), a server-side dry run.
pv_as_node() { # driver
  kubectl create --dry-run=server --as "system:serviceaccount:$DNS:agentfs-csi-node" -f - 2>&1 <<EOF
apiVersion: v1
kind: PersistentVolume
metadata:
  name: agentfs-ci-foreign
spec:
  capacity: { storage: 1Gi }
  accessModes: [ReadWriteOnce]
  persistentVolumeReclaimPolicy: Retain
  storageClassName: ""
  nodeAffinity:
    required:
      nodeSelectorTerms:
        - matchExpressions:
            - { key: $TOPOLOGY, operator: In, values: [$NODE_NAME] }
  csi: { driver: $1, volumeHandle: agentfs-ci-foreign }
EOF
}
denied=
deadline=$((SECONDS + 90))
while [ $SECONDS -lt $deadline ]; do
  if ! out=$(pv_as_node other.example.com); then
    denied=$out
    break
  fi
  sleep 3
done
[ -n "$denied" ] || fail "the node plugin's account may create another driver's PV"
assert_contains "$denied" "agentfs-provisioner" "another driver's PV is denied to the node plugin's account"
assert_contains "$denied" "PVs of the agentfs driver" "named as another driver's"
out=$(pv_as_node "$DRIVER") && fail "a PV created with a token naming no node was admitted: $out"
assert_contains "$out" "pinned to its own node" "this driver's PV needs a token bound to a pod on its node"
# A remote-backed PV pins no node, so the policy checks that it is one: an
# identity (agentfs_contracts::identity's one JSON form) whose home is a
# remote or the git server and whose id is the handle. As the node
# plugin's account with a token bound to its pod (one that names the
# node), a server-side dry run.
PLUGIN_POD=$(plugin_pod)
NODE_TOKEN=$(kd create token agentfs-csi-node --duration 10m --bound-object-kind Pod \
  --bound-object-name "$PLUGIN_POD" --bound-object-uid "$(kd get pod "$PLUGIN_POD" -o jsonpath='{.metadata.uid}')")
NODE_KUBECONFIG=$(mktemp)
kubectl config view --raw --minify -o go-template='apiVersion: v1
kind: Config
clusters:
- name: c
  cluster:
    server: {{(index .clusters 0).cluster.server}}
    certificate-authority-data: {{index (index .clusters 0).cluster "certificate-authority-data"}}
users:
- name: u
  user: {}
contexts:
- name: c
  context: { cluster: c, user: u }
current-context: c
' >"$NODE_KUBECONFIG"
remote_pv_as_node() { # handle identity [affinity key, which must be "true"] [Secret the PV names]
  local affinity='' secret=''
  [ -z "${4:-}" ] || secret="    nodePublishSecretRef: { name: $4, namespace: $DNS }"
  [ -z "${3:-}" ] || affinity="  nodeAffinity:
    required:
      nodeSelectorTerms:
        - matchExpressions:
            - { key: $3, operator: In, values: [\"true\"] }"
  kubectl --kubeconfig "$NODE_KUBECONFIG" --token "$NODE_TOKEN" create --dry-run=server -f - 2>&1 <<EOF
apiVersion: v1
kind: PersistentVolume
metadata:
  name: agentfs-ci-remote
spec:
  capacity: { storage: 1Gi }
  accessModes: [ReadWriteOncePod]
  persistentVolumeReclaimPolicy: Delete
  storageClassName: ""
$affinity
  csi:
    driver: $DRIVER
    volumeHandle: "$1"
    volumeAttributes:
      identity: '$2'
$secret
EOF
}
identity() { # id home-json
  printf '{"version":1,"volume":{"name":"ci.remote.pv-x","id":"%s"},"home":%s,"serverMirror":null}' "$1" "$2"
}
ID=0123abcd-0000-4000-8000-000000000001
OTHER=0123abcd-0000-4000-8000-000000000002
ORIGIN='{"kind":"remote","remote":"origin"}'
out=$(remote_pv_as_node "$ID" "$(identity "$ID" "$ORIGIN")") ||
  fail "a remote-backed PV was denied to the node plugin's token: $out"
pass "a remote-backed PV (its identity's id the handle) is admitted with the node plugin's token"
out=$(remote_pv_as_node "$ID" "$(identity "$ID" "$ORIGIN")" "$PLUGIN_TOPOLOGY") ||
  fail "a remote-backed PV that selects $PLUGIN_TOPOLOGY was denied: $out"
pass "a remote-backed PV that selects $PLUGIN_TOPOLOGY is admitted"
for bad in "$ID|$(identity "$ID" '{"kind":"node"}')|a node-homed identity" \
  "$ID|$(identity "$OTHER" "$ORIGIN")|an identity of another id" \
  "pv-x|$(identity pv-x "$ORIGIN")|a handle that is no UUID" \
  "$ID|$(identity "$ID" "$ORIGIN" | sed 's/"version":1/"version":2/')|an identity of another version"; do
  IFS='|' read -r handle claim what <<<"$bad"
  out=$(remote_pv_as_node "$handle" "$claim") &&
    fail "$what was admitted as a remote-backed PV: $out"
  assert_contains "$out" "agentfs-provisioner" "$what is denied as a remote-backed PV"
done
# Whatever its identity says, a PV the node plugin's account writes names
# no Secret but its own login, so no kubelet fetches another volume's.
out=$(remote_pv_as_node "$ID" "$(identity "$ID" "$ORIGIN")" "" agentfs-home-pv-victim) &&
  fail "a remote-backed PV naming another volume's login Secret was admitted: $out"
assert_contains "$out" "no Secret on a PV but the PV's own" "a PV naming another volume's login is denied"
# RBAC lets that account delete any pod of the driver's namespace; the
# switch policy narrows it to its own node's agentfs-csi-node and
# agentfs-csi-hosts pods. With the plugin pod's bound token (one that names
# its node), a delete of the controller's pod, on any node, is refused (a
# server-side dry run; ci/e2e-csi-upgrade.sh checks another node's hosts pod
# and the admitted delete of its own).
CONTROLLER_POD=$(kd get pod -l app.kubernetes.io/name=agentfs-csi-controller -o jsonpath='{.items[0].metadata.name}')
[ -n "$CONTROLLER_POD" ] || fail "no controller pod"
denied=
deadline=$((SECONDS + 90))
while [ $SECONDS -lt $deadline ]; do
  if ! out=$(kubectl --kubeconfig "$NODE_KUBECONFIG" --token "$NODE_TOKEN" -n "$DNS" \
    delete pod "$CONTROLLER_POD" --dry-run=server 2>&1); then
    denied=$out
    break
  fi
  sleep 3
done
[ -n "$denied" ] || fail "the node plugin's token may delete the controller's pod"
assert_contains "$denied" "agentfs-node-switch" "a delete of a pod not the driver's own two is refused by agentfs-node-switch"
rm -f "$NODE_KUBECONFIG"

step "(d) one restricted writer on a claim"
kubectl apply -k ci/k8s-csi/apps
ka wait --for=condition=Ready pod/writer --timeout=300s >/dev/null ||
  fail "the writer never became Ready"
pass "the writer is Ready (admitted under restricted)"
PV=$(ka get pvc shared -o jsonpath='{.spec.volumeName}')
[ -n "$PV" ] || fail "the claim is not bound"
# The volume's id, its CSI handle, names its directory.
HANDLE=$(kubectl get pv "$PV" -o jsonpath='{.spec.csi.volumeHandle}')
[ -n "$HANDLE" ] || fail "the PV $PV has no handle"
WRITER_UID=$(ka get pod writer -o jsonpath='{.metadata.uid}')
assert_eq "$TOPOLOGY $NODE_NAME" \
  "$(kubectl get pv "$PV" -o jsonpath='{.spec.nodeAffinity.required.nodeSelectorTerms[0].matchExpressions[0].key} {.spec.nodeAffinity.required.nodeSelectorTerms[0].matchExpressions[0].values[0]}')" \
  "the PV is pinned to the node that holds its volume"
assert_eq "true $NODE_NAME" \
  "$(kubectl get volumeattachment -o jsonpath="{range .items[?(@.spec.source.persistentVolumeName==\"$PV\")]}{.status.attached} {.spec.nodeName}{end}")" \
  "the volume is attached to its node (a VolumeAttachment, the attach step)"
created=$(plugin_log | grep -F "created volume $HANDLE for claim $PV on node $NODE_NAME (agentfs volume " || true)
[ -n "$created" ] || fail "the plugin never logged: created volume $HANDLE for claim $PV on node $NODE_NAME"
VOLUME=$(sed -n 's/.*(agentfs volume \([^)]*\)).*/\1/p' <<<"$created" | sed -n 1p)
[ -n "$VOLUME" ] || fail "no agentfs volume in: $created"
pass "created volume $PV (agentfs volume $VOLUME)"
echo "volume $PV ($VOLUME), writer $WRITER_UID"
docker exec "$NODE" test -f "$BASE/$HANDLE/csi.json" || fail "no $BASE/$HANDLE/csi.json on the node"
docker exec "$NODE" test -d "$BASE/$HANDLE/state/history.git" || fail "no $BASE/$HANDLE/state/history.git on the node"
pass "the volume is at $BASE/$HANDLE (csi.json, state/history.git)"
wait_host
assert_contains "$(node_procs "$(host_pattern)")" "host --launcher csi --volume $VOLUME" \
  "the host runs under launcher csi, guarded by the volume's name"
mounts=$(view_mounts)
echo "$mounts"
assert_contains "$mounts" "kubernetes.io~csi/$PV/mount" "the view is mounted at the kubelet's target"
assert_contains "$mounts" "fuse.agentfs agentfs:$VOLUME " "the view is an agentfs FUSE mount of $VOLUME"

step "(e) the writer's files are in the volume's history, naming the pod"
assert_eq 3001 "$(in_pod writer 'stat -c %g /data')" "the kubelet gave the volume's root the fsGroup"
# Not the writer's own directory, nor its primary group: the creates go
# through the supplementary fsGroup.
[ "$(in_pod writer 'stat -c %u /data')" != 10000 ] || fail "the volume's root is the writer's own"
in_pod writer 'umask 002 && printf a > /data/a.txt && mkdir /data/notes && printf b > /data/notes/b.txt'
assert_eq "10000 3001" "$(in_pod writer 'stat -c "%u %g" /data/a.txt')" "a.txt is uid 10000, fsGroup 3001"
assert_eq 3001 "$(in_pod writer 'stat -c %g /data/notes/b.txt')" "notes/b.txt carries the fsGroup"
wait_history a.txt a
wait_history notes/b.txt b
assert_eq 10000 "$(history_uid a.txt)" "the history records a.txt as uid 10000's"
msg=$(history_message a.txt)
echo "$msg"
assert_contains "$msg" "Agentfs-Pod: writer" "pod trailer"
assert_contains "$msg" "Agentfs-Namespace: $APPS" "namespace trailer"
assert_contains "$msg" "Agentfs-Pod-Uid: $WRITER_UID" "pod uid trailer"
assert_contains "$msg" "Agentfs-Volume: $VOLUME" "volume trailer"
if plugin_log | grep "process id is 0" >/dev/null; then
  fail "the host could not see a pod's process (hostPID): $(plugin_log | grep 'process id is 0')"
fi
pass "the host saw its callers' groups"

step "(e2) the claim's settings are in its PV, and what it records may change"
assert_eq '*.log
|secrets/** -agentfs
|true|origin' \
  "$(kubectl get pv "$PV" -o go-template='{{index .spec.csi.volumeAttributes "exclude"}}|{{index .spec.csi.volumeAttributes "attributes"}}|{{index .spec.csi.volumeAttributes "sqlite"}}|{{index .spec.csi.volumeAttributes "mirrors"}}')" \
  "the PV's context holds the claim's annotations and the class's mirror"
in_pod writer 'printf skipped > /data/skipped.log && printf kept > /data/kept-beside-log.txt'
wait_history kept-beside-log.txt kept
if hgit cat-file -e "$(file_rev skipped.log)" 2>/dev/null; then
  fail "skipped.log is in the history: the claim's exclude was not installed"
fi
pass "the claim's *.log is not recorded"
# Judged by the API server and never written (ci/e2e-csi-home.sh changes a
# claim's rules for good and restarts its pod).
for patch in \
  '{"metadata":{"annotations":{"agentfs.mcurcio.github.io/exclude":"tmp/\n"}}}|an edit of exclude' \
  '{"metadata":{"annotations":{"agentfs.mcurcio.github.io/attributes":""}}}|an emptied attributes' \
  '{"metadata":{"annotations":{"agentfs.mcurcio.github.io/sqlite":"false"}}}|an added sqlite'; do
  IFS='|' read -r body what <<<"$patch"
  out=$(ka patch pvc shared --dry-run=server --type merge -p "$body" 2>&1) ||
    fail "$what was refused: $out"
  pass "$what is admitted"
done
for patch in \
  '{"metadata":{"annotations":{"agentfs.mcurcio.github.io/attributes":null}}}|a removed attributes|cannot be removed' \
  '{"metadata":{"annotations":{"agentfs.mcurcio.github.io/sqlite":"no"}}}|a sqlite that is no switch|is "true" or "false"' \
  '{"metadata":{"annotations":{"agentfs.mcurcio.github.io/live-patches":"true"}}}|an added live-patches|may change after it is made' \
  '{"metadata":{"annotations":{"agentfs.mcurcio.github.io/remote":"x"}}}|an unknown annotation|may change after it is made'; do
  IFS='|' read -r body what why <<<"$patch"
  out=$(ka patch pvc shared --dry-run=server --type merge -p "$body" 2>&1) &&
    fail "$what was admitted: $out"
  assert_contains "$(tr -s '[:space:]' ' ' <<<"$out")" "$why" "$what is refused"
done
ka annotate pvc shared example.com/note=free >/dev/null ||
  fail "an annotation outside agentfs.mcurcio.github.io/ was refused"
pass "an annotation outside agentfs.mcurcio.github.io/ is admitted"

step "(f) the class's mirror is mirrored"
BOOTS=$(not_built_lines)
[ "$BOOTS" -ge 1 ] || fail "the host never logged: not built: remote.origin.url (alarms)"
pass "the host's boot logged: not built: remote.origin.url (alarms)"
PREFIX_ROOT=refs/agentfs/$VOLUME/v0/root
# Pushes run behind the saves: wait until the server's prefix root is the
# volume's root commit.
deadline=$((SECONDS + 120))
until want=$(hgit rev-parse root) && [ "$(git --git-dir "$REMOTE" rev-parse --verify --quiet "$PREFIX_ROOT" 2>/dev/null)" = "$want" ]; do
  [ $SECONDS -lt $deadline ] || fail "the runner's git server never held $PREFIX_ROOT at $(hgit rev-parse root): $(git ls-remote "$REMOTE"); $(plugin_log | grep -F "[host $HANDLE] tree Push" || true)"
  sleep 1
done
pass "the runner's git server holds $PREFIX_ROOT at the volume's root"
if git ls-remote --refs "$REMOTE" | cut -f2 | grep -v -e "^refs/agentfs/$VOLUME/v0/" -e "^refs/notes/agentfs/$VOLUME/v0/"; then
  fail "the runner's git server holds a ref outside the volume's prefix"
fi
pass "every ref on the runner's git server is under the volume's prefix"

step "(g) a second pod on the claim is refused"
kubectl apply -f ci/k8s-csi/apps/second.yaml
wait_event second FailedMount "several pods on one volume are not built" 180
in_pod writer 'printf during > /data/during-second.txt'
wait_history during-second.txt during
ka delete pod second --wait --timeout=120s
assert_eq 1 "$(printf '%s\n' "$(host_pids)" | grep -c .)" "one host still runs the volume"

step "(h) kill -9 the volume's host: a new one serves the writer, live"
OLD_HOST=$HOST_PID
node_kill "$(host_pattern)" || fail "no host of $PV to kill"
pass "killed the host (pid $OLD_HOST)"
wait_host "$OLD_HOST"
deadline=$((SECONDS + 120))
until [ "$(not_built_lines)" -gt "$BOOTS" ]; do
  [ $SECONDS -lt $deadline ] || fail "the new host never booted (one not-built line)"
  sleep 1
done
pass "the new host booted (its not-built line logged again)"
wait_live 120
in_pod writer 'printf after > /data/after-host-crash.txt' || fail "the writer could not write after the host's restart"
wait_history after-host-crash.txt after
assert_eq 10000 "$(history_uid after-host-crash.txt)" "the write after the crash is recorded as the writer's"

step "(i) restart the node plugin: it reconnects to the running host"
OLD_PLUGIN=$(plugin_pod)
LINES=$(not_built_lines)
kd delete pod "$OLD_PLUGIN" --wait --timeout=120s
deadline=$((SECONDS + 300))
until NEW_PLUGIN=$(plugin_pod) && [ -n "$NEW_PLUGIN" ] && [ "$NEW_PLUGIN" != "$OLD_PLUGIN" ]; do
  [ $SECONDS -lt $deadline ] || fail "the node plugin was not recreated"
  sleep 1
done
kd wait --for=condition=Ready "pod/$NEW_PLUGIN" --timeout=300s >/dev/null ||
  fail "the new node plugin never became Ready"
pass "new node plugin $NEW_PLUGIN"
reconnected() {
  kd logs "$NEW_PLUGIN" -c agentfs-csi 2>/dev/null |
    grep -F "reconnected to the host of volume $HANDLE (generation "
}
wait_for 120 reconnected || fail "the new plugin never logged its reconnect to the host of $HANDLE"
pass "$(reconnected)"
assert_eq "$HOST_PID" "$(host_pids)" "the host that served the old plugin serves the new one"
wait_live 60
in_pod writer 'printf again > /data/after-plugin-restart.txt' || fail "the writer could not write after the plugin's restart"
wait_history after-plugin-restart.txt again
assert_eq "$LINES" "$(not_built_lines)" "the host did not boot again (no new not-built line)"

step "(i2) delete the hosts pod: the plugin exits, a new keeper boots a new host"
hosts_pod() {
  kd get pod -l app.kubernetes.io/name=agentfs-csi-hosts -o go-template \
    --template '{{range .items}}{{if not .metadata.deletionTimestamp}}{{.metadata.name}}{{"\n"}}{{end}}{{end}}' |
    sed -n 1p
}
OLD_HOSTS=$(hosts_pod)
OLD_HOST=$HOST_PID
kd logs -f "$OLD_HOSTS" -c agentfs-csi-hosts >"$LOGS/old-hosts.log" 2>&1 &
FOLLOWER=$!
kd delete pod "$OLD_HOSTS" --wait --timeout=120s
for _ in $(seq 30); do kill -0 "$FOLLOWER" 2>/dev/null || break; sleep 1; done
kill "$FOLLOWER" 2>/dev/null || true
if docker exec "$NODE" kill -0 "$OLD_HOST" 2>/dev/null; then
  fail "the old keeper's host (pid $OLD_HOST) outlived it"
fi
pass "the old keeper's host exited with it"
gone() {
  kd logs "$NEW_PLUGIN" -c agentfs-csi --previous 2>/dev/null |
    grep -F "the host keeper is gone: every host with it; exiting to open the views again"
}
wait_for 120 gone || fail "the plugin never logged the keeper's loss and exited"
pass "the plugin exited on the keeper's loss"
deadline=$((SECONDS + 300))
until NEW_HOSTS=$(hosts_pod) && [ -n "$NEW_HOSTS" ] && [ "$NEW_HOSTS" != "$OLD_HOSTS" ]; do
  [ $SECONDS -lt $deadline ] || fail "the hosts pod was not recreated"
  sleep 1
done
kd wait --for=condition=Ready "pod/$NEW_HOSTS" --timeout=300s >/dev/null ||
  fail "the new hosts pod never became Ready"
pass "new hosts pod $NEW_HOSTS"
wait_host "$OLD_HOST" 300
wait_live 180
in_pod writer 'printf anew > /data/after-hosts-restart.txt' || fail "the writer could not write after the hosts pod's restart"
wait_history after-hosts-restart.txt anew
[ "$(not_built_lines)" -ge 1 ] || fail "the new keeper's host never logged its not-built line"
pass "the new keeper's host logged its not-built line"

step "(j) refused: inline volumes, ReadWriteMany, onDelete: delete, startFrom, profiles, undefined mirrors, bad rules"
kubectl apply -k ci/k8s-csi/negative
wait_event inline FailedMount Ephemeral 180
wait_event rwx ProvisioningFailed multi-node 180
wait_event ondelete-delete ProvisioningFailed "onDelete: delete is not built on tree volumes" 180
wait_event start-from ProvisioningFailed "startFrom is not built on tree volumes" 180
wait_event profile ProvisioningFailed "the StorageClass parameter \`profile\` is deleted" 180
# No object and no grant: the node plugin may not read it, so it cannot
# tell a missing object from an ungranted one (docs/runbooks/remote-objects.md).
wait_event undefined-mirror ProvisioningFailed "agentfs-remote-nowhere" 180
wait_event undefined-mirror ProvisioningFailed "(not-granted, docs/runbooks/remote-objects.md)" 10
wait_event bad-attributes ProvisioningFailed "agentfs.mcurcio.github.io/attributes: info/attributes line 1" 180
for claim in ondelete-delete start-from profile undefined-mirror bad-attributes; do
  assert_eq Pending "$(ka get pvc "$claim" -o jsonpath='{.status.phase}')" "the claim $claim stays Pending"
done
kubectl delete -k ci/k8s-csi/negative --wait --timeout=120s

step "(k) teardown: the writer goes, then the claim; the volume is kept"
in_pod writer 'printf final > /data/final.txt'
ka delete pod writer --wait --timeout=180s
deadline=$((SECONDS + 180))
while [ -n "$(view_mounts)" ]; do
  [ $SECONDS -lt $deadline ] || fail "views of $VOLUME are left on the node: $(view_mounts)"
  sleep 1
done
pass "no agentfs:$VOLUME mount left on the node"
deadline=$((SECONDS + 120))
while [ -n "$(host_pids)" ]; do
  [ $SECONDS -lt $deadline ] || fail "the host of $PV still runs: $(node_procs "$(host_pattern)")"
  sleep 1
done
pass "no host of $PV runs"
assert_eq final "$(hgit show "$(file_rev final.txt)")" "the final write is in the volume's history"
ka delete pvc shared --wait --timeout=180s
deadline=$((SECONDS + 180))
while kubectl get pv "$PV" >/dev/null 2>&1; do
  [ $SECONDS -lt $deadline ] || fail "the PV $PV was never deleted"
  sleep 1
done
pass "DeleteVolume succeeded: the PV $PV is gone"
docker exec "$NODE" test -f "$BASE/$HANDLE/csi.retained.json" ||
  fail "$BASE/$HANDLE/csi.retained.json is missing: the volume was not kept"
if docker exec "$NODE" test -e "$BASE/$HANDLE/csi.json"; then
  fail "$BASE/$HANDLE/csi.json is still there: the volume is not marked kept"
fi
pass "the volume's directory is kept ($BASE/$HANDLE/csi.retained.json)"
assert_eq final "$(hgit show "$(file_rev final.txt)")" "the kept history has the final write"
assert_contains "$(plugin_log)" "kept volume $HANDLE at " "the plugin logged the kept volume"
assert_eq "$(hgit rev-parse root)" "$(git --git-dir "$REMOTE" rev-parse "$PREFIX_ROOT")" \
  "the runner's git server's prefix root is the kept history's last root commit"

step "e2e-csi passed"
