#!/usr/bin/env bash
# End-to-end test of a remote-backed volume (docs/csi.md "Remote-backed
# volumes") on a two-worker kind cluster: its home is the runner's git
# server (ci/git-http-server.sh), and its one pod moves from worker A to
# worker B through a drain. The driver comes from charts/agentfs-csi in
# this tree with a `cihome` profile whose remote `origin` is that server and
# whose SQLite databases are database groups. Each line is one assertion:
#
#   a. CreateVolume makes the volume on its home: the PV names the driver,
#      carries the volume's id and pins no node; the server holds the
#      volume's prefix; the pod on A sees an agentfs mount;
#   b. the pod on A writes files and a SQLite database; a drain of A waits
#      until the home holds every recorded change: once the pod is gone,
#      the server's root has every file and A holds no directory of the
#      volume;
#   c. the pod's replacement on B reads the files, and the database passes
#      integrity_check; its save reaches the server on one line whose
#      saves carry both nodes (Agentfs-Node), with nothing diverged;
#   d. the host on B killed with SIGKILL is started again on B's cache: the
#      pod still reads and writes, the cache is not laid out again, and the
#      home's volume row names one VolumeStaged for the pod.
#
# Needs docker, kind, kubectl, helm, a kind cluster $KIND_CLUSTER (default
# agentfs-home) made from ci/kind/two-workers.yaml with the image agentfs:ci
# loaded, FUSE on the host, python3, and the git server from
# ci/git-http-server.sh with GIT_SERVER_EXTRA_LISTEN=$(this script gateway).
#
#   ci/e2e-csi-home.sh            # ci/e2e-csi-home.sh diagnose after a failure

. "$(dirname "$0")/lib.sh"
. "$(dirname "$0")/tree-git-test-lib.sh"

KIND_CLUSTER=${KIND_CLUSTER:-agentfs-home}
NODE_A=$KIND_CLUSTER-worker
NODE_B=$KIND_CLUSTER-worker2
DNS=agentfs-csi
APPS=agentfs-csi-e2e-home
DRIVER=agentfs.mcurcio.github.io
BASE=/var/lib/agentfs-csi/volumes
PLUGIN_LABEL=app.kubernetes.io/name=agentfs-csi-node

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
  kubectl get pv,storageclass -o wide
  kubectl get pv -o yaml
  ka get pvc,pods -o wide
  ka describe pvc
  ka describe pods
  ka get events --sort-by=.lastTimestamp | tail -n 60
  kd get events --sort-by=.lastTimestamp | tail -n 40
  for pod in $(kd get pods -o name); do
    for c in agentfs-csi csi-provisioner; do
      kd logs "$pod" -c "$c" --tail=300 2>/dev/null | sed "s|^|$pod/$c: |"
      kd logs "$pod" -c "$c" --previous --tail=60 2>/dev/null | sed "s|^|$pod/$c (previous): |"
    done
  done
  for node in "$NODE_A" "$NODE_B"; do
    echo "---- volumes on $node"
    docker exec "$node" sh -c "ls -la $BASE $BASE/*; cat $BASE/*/csi*.json; ls /var/lib/agentfs-csi/node/published" 2>&1
  done
  echo "---- git server"
  git --git-dir "${GIT_SERVER_REPOS:-/nonexistent}/history.git" for-each-ref 2>/dev/null
  tail -n 60 "${GIT_SERVER_DIR:-/nonexistent}"/logs/*.log 2>/dev/null
  return 0
}

case "${1:-}" in
gateway) gateway; exit 0 ;;
diagnose) diagnose; exit 0 ;;
"") ;;
*) echo "usage: $0 [gateway|diagnose]" >&2; exit 2 ;;
esac

: "${GIT_SERVER_REPOS:?start ci/git-http-server.sh first}" "${GIT_SERVER_HTPASSWD:?}"
REMOTE=$GIT_SERVER_REPOS/history.git
W=$(mktemp -d "${RUNNER_TEMP:-/tmp}/e2e-home.XXXXXX")

plugin_on() { # node
  kd get pod -l "$PLUGIN_LABEL" --field-selector "spec.nodeName=$1" -o go-template \
    --template '{{range .items}}{{if not .metadata.deletionTimestamp}}{{.metadata.name}}{{"\n"}}{{end}}{{end}}' |
    sed -n 1p
}
plugin_log() { kd logs "$(plugin_on "$1")" -c agentfs-csi 2>/dev/null; }
plugin_ready() { kd wait --for=condition=Ready "pod/$(plugin_on "$1")" --timeout=5s; }
in_pod() { ka exec "$1" -- sh -c "$2"; }
# git on the home, the runner's server.
rgit() { git --git-dir "$REMOTE" "$@"; }
# Where <path>'s bytes are in a tree commit (docs/trees.md).
file_rev() { echo "$ROOT:files/$(tree_git_fanned "$1")"; }
home_file_is() { [ "$(rgit show "$(file_rev "$1")" 2>/dev/null)" = "$2" ]; } # path content
app_pod() { # the app's pod not being deleted, and its node
  ka get pods -l app=home-app -o go-template \
    --template '{{range .items}}{{if not .metadata.deletionTimestamp}}{{.metadata.name}} {{.spec.nodeName}}{{"\n"}}{{end}}{{end}}' |
    sed -n 1p
}
app_ready_on() { # node
  local pod node
  read -r pod node <<<"$(app_pod)"
  [ "$node" = "$1" ] && ka wait --for=condition=Ready "pod/$pod" --timeout=5s
}

# Waits up to <seconds> for <command...> to succeed.
until_ok() { # seconds message command...
  local deadline=$((SECONDS + $1)) message=$2
  shift 2
  until "$@" >/dev/null 2>&1; do
    [ $SECONDS -lt $deadline ] || fail "$message"
    sleep 2
  done
  pass "$message"
}

step "git server, cluster and driver"
rm -rf "$REMOTE"
git init -q --bare "$REMOTE"
{ echo "agentfs:$(openssl passwd -apr1 ci-csi-password)"; } >"$GIT_SERVER_HTPASSWD"
GW=$(gateway)
[ -n "$GW" ] || fail "no IPv4 gateway on the kind network"
for node in "$NODE_A" "$NODE_B"; do
  kubectl get node "$node" >/dev/null || fail "no node $node (ci/kind/two-workers.yaml)"
done
kubectl apply -f deploy/csi/namespace.yaml
kubectl apply -f ci/k8s-csi/driver/git-server.yaml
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
endpoints:
  - addresses: ["$GW"]
EOF
cat >"$W/cihome.config" <<'EOF'
# CI: the home of every volume of the agentfs-home-ci class, the runner's
# git server (git's receive-pack advertises atomic).
[remote "origin"]
	url = http://git-server.agentfs-csi.svc.cluster.local:8080/git/history.git
	agentfsCredentials = /etc/agentfs-csi/credentials/ci-origin
EOF
cat >"$W/values.yaml" <<'EOF'
image:
  repository: agentfs
  tag: ci
credentials:
  stringData:
    ci-origin: |
      username=agentfs
      password=ci-csi-password
storageClasses:
  - name: agentfs-home-ci
    parameters:
      profile: cihome
      homeRemote: origin
EOF
helm install agentfs-csi charts/agentfs-csi --namespace "$DNS" \
  -f "$W/values.yaml" \
  --set-file profiles.cihome.config="$W/cihome.config" \
  --set-file profiles.cihome.attributes=ci/k8s-csi/forks/driver/profiles/cifork.attributes \
  --wait --timeout 5m
for node in "$NODE_A" "$NODE_B"; do
  until_ok 180 "the node plugin on $node is Ready" plugin_ready "$node"
done
kubectl apply -f - <<EOF
apiVersion: v1
kind: Namespace
metadata:
  name: $APPS
  labels:
    pod-security.kubernetes.io/enforce: restricted
EOF

step "(a) CreateVolume makes the volume on its home; its PV pins no node"
# The first pod on A: B is cordoned while it is scheduled.
kubectl cordon "$NODE_B"
ka apply -f - <<'EOF'
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: data
spec:
  storageClassName: agentfs-home-ci
  accessModes: [ReadWriteOncePod]
  resources: { requests: { storage: 1Gi } }
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: app
spec:
  replicas: 1
  strategy: { type: Recreate }
  selector:
    matchLabels: { app: home-app }
  template:
    metadata:
      labels: { app: home-app }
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
        - name: app
          image: agentfs:ci
          imagePullPolicy: Never
          command: [sh, -c, "trap 'exit 0' TERM; while :; do sleep 1; done"]
          securityContext:
            allowPrivilegeEscalation: false
            capabilities: { drop: [ALL] }
          volumeMounts:
            - { name: data, mountPath: /data, mountPropagation: HostToContainer }
      volumes:
        - name: data
          persistentVolumeClaim: { claimName: data }
EOF
until_ok 300 "the app's pod is Ready on A" app_ready_on "$NODE_A"
kubectl uncordon "$NODE_B"
read -r P1 _ <<<"$(app_pod)"
PV=$(ka get pvc data -o jsonpath='{.spec.volumeName}')
[ -n "$PV" ] || fail "the claim is not bound"
assert_eq "$DRIVER" "$(kubectl get pv "$PV" -o jsonpath='{.spec.csi.driver}')" "the PV names the agentfs driver"
assert_eq "" "$(kubectl get pv "$PV" -o jsonpath='{.spec.nodeAffinity}')" "the PV pins no node"
assert_eq origin "$(kubectl get pv "$PV" -o jsonpath='{.spec.csi.volumeAttributes.homeRemote}')" "the PV names its home"
ID=$(kubectl get pv "$PV" -o jsonpath='{.spec.csi.volumeAttributes.volumeId}')
[ -n "$ID" ] || fail "the PV carries no volumeId"
V=$(kubectl get pv "$PV" -o jsonpath='{.spec.csi.volumeAttributes.volume}')
echo "volume $V ($PV), id $ID, first pod $P1"
ROOT=refs/agentfs/$V/v0/root
rgit rev-parse -q --verify "$ROOT" >/dev/null || fail "the home holds no $ROOT"
pass "the home holds the volume's prefix"
mount_line=$(in_pod "$P1" 'awk '\''$2 == "/data" { print $1, $3 }'\'' /proc/mounts')
assert_contains "$mount_line" agentfs "the pod sees an agentfs mount at /data ($mount_line)"
docker exec "$NODE_A" test -f "$BASE/$PV/csi.json" || fail "no cache of the volume on A"
pass "A holds the volume's cache"

step "(b) a drain of A waits until the home holds every recorded change"
python3 - "$W/g.db" <<'PY'
import sqlite3, sys
db = sqlite3.connect(sys.argv[1])
db.execute("create table t (n integer primary key, v text)")
with db:
    db.executemany("insert into t (v) values (?)", [("row %d " % i * 20,) for i in range(400)])
db.close()
PY
GDB_SUM=$(sha256sum <"$W/g.db" | cut -d' ' -f1)
ka exec -i "$P1" -- sh -c 'cat > /data/g.db' <"$W/g.db"
in_pod "$P1" 'mkdir -p /data/notes && printf one > /data/notes/a.txt && printf two > /data/b.txt'
# No wait for a push: the drain itself waits.
kubectl drain "$NODE_A" --ignore-daemonsets --delete-emptydir-data \
  --pod-selector=app=home-app --timeout=600s
home_file_is notes/a.txt one || fail "the first pod is gone, and the home's root has no notes/a.txt"
home_file_is b.txt two || fail "the first pod is gone, and the home's root has no b.txt"
pass "once the first pod is gone, the home's root has every file it wrote"
docker exec "$NODE_A" test ! -e "$BASE/$PV" || fail "A still holds $BASE/$PV"
pass "A holds no directory of the volume"
plugin_log "$NODE_A" | grep -F "volume $PV left this node" ||
  fail "A's plugin never logged that the volume left"

step "(c) the pod on B reads it all; its save reaches the home on one line"
until_ok 300 "the app's pod is Ready on B" app_ready_on "$NODE_B"
read -r P2 _ <<<"$(app_pod)"
assert_eq one "$(in_pod "$P2" 'cat /data/notes/a.txt')" "the pod on B reads notes/a.txt"
assert_eq two "$(in_pod "$P2" 'cat /data/b.txt')" "the pod on B reads b.txt"
ka exec "$P2" -- cat /data/g.db >"$W/g-b.db"
assert_eq "$GDB_SUM" "$(sha256sum <"$W/g-b.db" | cut -d' ' -f1)" "the pod on B reads g.db as A's pod wrote it"
assert_eq ok "$(sqlite_integrity "$W/g-b.db")" "g.db on B passes integrity_check"
plugin_log "$NODE_B" | grep -F "tree CacheLaidOut: $V: at " || fail "B's host never laid the cache out"
pass "B's host laid the cache out from the home"
in_pod "$P2" 'printf three > /data/c.txt'
until_ok 180 "the home's root has c.txt from B" home_file_is c.txt three
nodes=$(rgit log --format='%(trailers:key=Agentfs-Node,valueonly,separator=)' "$ROOT" | sort -u)
echo "nodes on the home's root: $(tr '\n' ' ' <<<"$nodes")"
grep -qx "$NODE_A" <<<"$nodes" || fail "no save on the home's root carries Agentfs-Node: $NODE_A"
grep -qx "$NODE_B" <<<"$nodes" || fail "no save on the home's root carries Agentfs-Node: $NODE_B"
pass "the home's root is one line whose saves carry both nodes"
diverged=$(rgit for-each-ref --format='%(refname)' "refs/agentfs/$V/v0/diverged/")
assert_eq "" "$diverged" "nothing diverged on the home"

step "(d) B's host killed: started again on its cache, staged once"
P2_UID=$(ka get pod "$P2" -o jsonpath='{.metadata.uid}')
staged() {
  rgit log --format='%s|%(trailers:key=Agentfs-Pod-Uid,valueonly,separator=)' \
    "refs/agentfs/$V/v0/rows/volume" | grep -c -x "VolumeStaged|$P2_UID"
}
assert_eq 1 "$(staged)" "the home's volume row names one VolumeStaged for the pod on B"
# The host's pid on B, from /proc (the node image need not have pgrep).
host_pid=$(docker exec "$NODE_B" sh -c 'for p in /proc/[0-9]*; do
  tr "\0" " " <"$p/cmdline" 2>/dev/null | grep -- "--state $1 host " >/dev/null && echo "${p#/proc/}"
done; exit 0' sh "$BASE/$PV/state" | sed -n 1p)
[ -n "$host_pid" ] || fail "no host of the volume runs on B"
docker exec "$NODE_B" kill -9 "$host_pid"
restarted() { plugin_log "$NODE_B" | grep -F "[host $PV] exited: killed by SIGKILL"; }
until_ok 60 "B's plugin saw its host killed" restarted
until_ok 120 "the pod on B reads notes/a.txt through the restarted host" \
  eval "[ \"\$(in_pod $P2 'cat /data/notes/a.txt')\" = one ]"
in_pod "$P2" 'printf four > /data/d.txt'
until_ok 180 "the home's root has d.txt from the restarted host" home_file_is d.txt four
assert_eq 1 "$(plugin_log "$NODE_B" | grep -c -F "tree CacheLaidOut: $V: at ")" \
  "the restarted host served B's cache: not laid out again"
assert_eq 1 "$(staged)" "the home's volume row still names one VolumeStaged for the pod"

step "e2e-csi-home passed"
