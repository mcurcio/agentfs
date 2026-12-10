#!/usr/bin/env bash
# End-to-end test of a remote-backed volume's node death (docs/csi.md
# "Remote-backed volumes", docs/runbooks/divergence.md "A dead node's
# tail") on a two-worker kind cluster, its home the runner's git server
# (ci/git-http-server.sh). The driver comes from charts/agentfs-csi in this
# tree with a `cihome` profile whose remote `origin` is that server. The
# node is "dead" the way Kubernetes' rule forbids: its kubelet is stopped
# while its containers, the pod and the node plugin, go on running and
# reaching the home. Each line is one assertion:
#
#   a. P1 on A writes a counter every second; A's kubelet stopped, it still
#      writes and A still pushes to the home's root;
#   b. P1 frozen and its pushes settled, A tainted out of service: P2 starts
#      on B, takes the line from P1 (the home's line is a stage held by P2,
#      whose take replaced P1's hold), lays its cache out from the home's line (its
#      VolumeStaged on the home's volume row), and its writes reach the root;
#   c. P1 thawed: A's cache is overtaken and fenced, and its pushes land
#      only as saves under its own hold (fenced/<P1's uid>/root holds A's
#      newer counter), never on the root or the line, and every save under
#      fenced/ is P1's;
#   d. A's kubelet started again: the old pod's unpublish saves A's tail
#      (fenced/<P1's uid>/rows/volume ends with VolumeReleased Keep), A's
#      cache is removed, and P2 still serves the root unchanged by A and
#      still holds the line.
#
# Needs docker, kind, kubectl, helm, a kind cluster $KIND_CLUSTER (default
# agentfs-node-death) made from ci/kind/two-workers.yaml with the image
# agentfs:ci loaded, FUSE on the host, and the git server from
# ci/git-http-server.sh with GIT_SERVER_EXTRA_LISTEN=$(this script gateway).
#
#   ci/e2e-csi-node-death.sh      # ci/e2e-csi-node-death.sh diagnose after a failure

. "$(dirname "$0")/lib.sh"
. "$(dirname "$0")/tree-git-test-lib.sh"

KIND_CLUSTER=${KIND_CLUSTER:-agentfs-node-death}
NODE_A=$KIND_CLUSTER-worker
NODE_B=$KIND_CLUSTER-worker2
DNS=agentfs-csi
APPS=agentfs-csi-e2e-node-death
DRIVER=agentfs.mcurcio.github.io
BASE=/var/lib/agentfs-csi/volumes
NODE_STATE=/var/lib/agentfs-csi/node
PLUGIN_LABEL=app.kubernetes.io/name=agentfs-csi-node
TAINT=node.kubernetes.io/out-of-service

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
  kubectl describe node "$NODE_A" | sed -n '/Taints/,/Conditions/p'
  kubectl get pods -A -o wide
  kubectl get volumeattachment -o wide
  kubectl -n agentfs-csi logs deployment/agentfs-csi-controller --all-containers --tail=200
  kubectl get pv -o yaml
  ka get pvc,pods -o wide
  ka describe pods
  ka get events --sort-by=.lastTimestamp | tail -n 60
  kd get events --sort-by=.lastTimestamp | tail -n 40
  for pod in $(kd get pods -o name); do
    kd logs "$pod" -c agentfs-csi --tail=300 2>/dev/null | sed "s|^|$pod: |"
    kd logs "$pod" -c agentfs-csi --previous --tail=60 2>/dev/null | sed "s|^|$pod (previous): |"
  done
  for node in "$NODE_A" "$NODE_B"; do
    echo "---- volumes on $node"
    docker exec "$node" sh -c "systemctl is-active kubelet; ls -la $BASE $BASE/*; ls /var/lib/agentfs-csi/node/published" 2>&1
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

: "${GIT_SERVER_REPOS:?start ci/git-http-server.sh first}" "${GIT_SERVER_HTPASSWD:?}" "${GIT_SERVER_DIR:?}"
REMOTE=$GIT_SERVER_REPOS/history.git
W=$(mktemp -d "${RUNNER_TEMP:-/tmp}/e2e-node-death.XXXXXX")
# Whatever happens, A's kubelet runs again for the diagnosis and clean-up.
# Each command is `|| true`: the trap runs under `set -e`, and by a passed
# run's end P1's ticker is gone, so its `kill -CONT` fails, which would
# turn the script's exit status 0 into 1.
on_exit "docker exec $NODE_A systemctl start kubelet >/dev/null 2>&1 || true; docker exec $NODE_A sh -c 'kill -CONT \$(cat /tmp/ticker.pid 2>/dev/null) 2>/dev/null' || true"

plugin_on() { # node
  kd get pod -l "$PLUGIN_LABEL" --field-selector "spec.nodeName=$1" -o go-template \
    --template '{{range .items}}{{if not .metadata.deletionTimestamp}}{{.metadata.name}}{{"\n"}}{{end}}{{end}}' |
    sed -n 1p
}
# The node plugin's log, read from the node's container runtime: `kubectl
# logs` goes through the kubelet, and A's is stopped through (a)-(c).
hosts_on() { # node
  kd get pod -l app.kubernetes.io/name=agentfs-csi-hosts --field-selector "spec.nodeName=$1" -o go-template \
    --template '{{range .items}}{{if not .metadata.deletionTimestamp}}{{.metadata.name}}{{"\n"}}{{end}}{{end}}' |
    sed -n 1p
}
# The node's agentfs-csi logs, the plugin's and the hosts pod's, read on the
# node (crictl), as agentfs_node_log reads them through the API.
plugin_log() { # node
  local each
  for each in "$(plugin_on "$1"):agentfs-csi" "$(hosts_on "$1"):agentfs-csi-hosts"; do
    docker exec "$1" sh -c 'crictl logs "$(crictl ps -q --name "^$2\$" \
      --label "io.kubernetes.pod.name=$1" | sed -n 1p)"' sh "${each%%:*}" "${each#*:}" 2>&1
  done
}
plugin_ready() { kd wait --for=condition=Ready "pod/$(plugin_on "$1")" --timeout=5s; }
in_pod() { ka exec "$1" -- sh -c "$2"; }
# git on the home, the runner's server.
rgit() { git --git-dir "$REMOTE" "$@"; }
# A file's content at a commit of the home (docs/trees.md).
file_at() { rgit show "$1:files/$(tree_git_fanned "$2")" 2>/dev/null; } # rev path
nodes_of() { # range: the Agentfs-Node of each commit, one per line
  rgit log --format='%(trailers:key=Agentfs-Node,valueonly,separator=)' "$@" | sed '/^$/d' | sort -u
}
app_pod() { # the app's pod not being deleted, and its node
  ka get pods -l app=death-app -o go-template \
    --template '{{range .items}}{{if not .metadata.deletionTimestamp}}{{.metadata.name}} {{.spec.nodeName}}{{"\n"}}{{end}}{{end}}' |
    sed -n 1p
}
app_ready_on() { # node
  local pod node
  read -r pod node <<<"$(app_pod)"
  [ "$node" = "$1" ] && ka wait --for=condition=Ready "pod/$pod" --timeout=5s
}
node_not_ready() {
  [ "$(kubectl get node "$NODE_A" -o jsonpath='{.status.conditions[?(@.type=="Ready")].status}')" != True ]
}
node_ready() {
  [ "$(kubectl get node "$NODE_A" -o jsonpath='{.status.conditions[?(@.type=="Ready")].status}')" = True ]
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
  - name: https
    port: 8443
    protocol: TCP
endpoints:
  - addresses: ["$GW"]
EOF
cat >"$W/cihome.config" <<'EOF'
# CI: the home of every volume of the agentfs-home-ci class, the runner's
# git server (git's receive-pack advertises atomic), over https: a home
# never sends a login over http:// (docs/remotes.md).
[remote "origin"]
	url = https://git-server.agentfs-csi.svc.cluster.local:8443/git/history.git
	agentfsCredentials = /etc/agentfs-csi/credentials/ci-origin
	agentfsCAInfo = /etc/agentfs-csi/credentials/ci-origin-ca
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
  --set-file credentials.stringData.ci-origin-ca="$GIT_SERVER_DIR/tls/ca.crt" \
  --set-file profiles.cihome.config="$W/cihome.config" \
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

step "(a) P1 on A writes; A's kubelet stopped, it writes and pushes on"
kubectl cordon "$NODE_B"
# Each pod's ticker writes its own counter, tick-<pod>; the test finds P1's
# in A's /proc, so it can freeze it while A's kubelet is down.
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
    matchLabels: { app: death-app }
  template:
    metadata:
      labels: { app: death-app }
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
          command:
            - sh
            - -c
            - |
              trap 'exit 0' TERM
              : agentfs-death-ticker
              i=0
              while :; do
                i=$((i + 1))
                printf '%s' "$i" > "/data/.tick-$HOSTNAME" && mv "/data/.tick-$HOSTNAME" "/data/tick-$HOSTNAME"
                sleep 1
              done
          securityContext:
            allowPrivilegeEscalation: false
            capabilities: { drop: [ALL] }
          volumeMounts:
            - { name: data, mountPath: /data, mountPropagation: HostToContainer }
      volumes:
        - name: data
          persistentVolumeClaim: { claimName: data }
EOF
until_ok 300 "P1 is Ready on A" app_ready_on "$NODE_A"
kubectl uncordon "$NODE_B"
read -r P1 _ <<<"$(app_pod)"
P1_UID=$(ka get pod "$P1" -o jsonpath='{.metadata.uid}')
PV=$(ka get pvc data -o jsonpath='{.spec.volumeName}')
[ -n "$PV" ] || fail "the claim is not bound"
assert_eq "$DRIVER" "$(kubectl get pv "$PV" -o jsonpath='{.spec.csi.driver}')" "the PV names the agentfs driver"
V=$(pv_identity "$PV" .volume.name)
# The CSI handle is the volume's id: the node's directory of the volume and
# its cache's name.
HANDLE=$(kubectl get pv "$PV" -o jsonpath='{.spec.csi.volumeHandle}')
assert_eq "$HANDLE origin" "$(pv_identity "$PV" .volume.id) $(pv_identity "$PV" .home.remote)" \
  "the PV's identity names its id, the handle, and its home"
docker exec "$NODE_A" test -f "$BASE/$HANDLE/csi.json" || fail "no claim record of the volume on A"
ID=$HANDLE
assert_eq serving "$(cache_phase "$NODE_A" "$NODE_STATE" "$ID")" "A holds the volume's cache, serving"
P=refs/agentfs/$V/v0
ROOT=$P/root
echo "volume $V ($PV), first pod $P1"
TICK=tick-$P1
tick_on_root() { [ "$(file_at "$ROOT" "$TICK")" -ge "$1" ] 2>/dev/null; } # at least
until_ok 120 "A pushes P1's counter to the home's root" tick_on_root 3
# The ticker's pid, from A's /proc (the node image need not have pgrep).
ticker=$(docker exec "$NODE_A" sh -c 'for p in /proc/[0-9]*; do
  tr "\0" " " <"$p/cmdline" 2>/dev/null | grep -- "agentfs-death-ticke[r]" >/dev/null && echo "${p#/proc/}"
done; exit 0' | sed -n 1p)
[ -n "$ticker" ] || fail "no ticker of P1 runs on A"
docker exec "$NODE_A" sh -c "echo $ticker >/tmp/ticker.pid"
docker exec "$NODE_A" systemctl stop kubelet
pass "A's kubelet is stopped; P1 and A's node plugin go on running"
until_ok 180 "A is NotReady" node_not_ready
before=$(file_at "$ROOT" "$TICK")
until_ok 60 "A still pushes P1's writes with its kubelet stopped" tick_on_root $((before + 3))

step "(b) P1 frozen, A out of service: P2 lays out on B and takes the line"
docker exec "$NODE_A" kill -STOP "$ticker"
# A pushes on each save: once P1 stops, the root stops moving.
settled_root() {
  local a b
  a=$(rgit rev-parse "$ROOT")
  sleep 10
  b=$(rgit rev-parse "$ROOT")
  [ "$a" = "$b" ]
}
until_ok 120 "A's last push settled on the home" settled_root
R_A=$(rgit rev-parse "$ROOT")
FROZEN=$(file_at "$ROOT" "$TICK")
echo "the root at A's death: $R_A (tick $FROZEN)"
kubectl taint node "$NODE_A" "$TAINT=nodeshutdown:NoExecute"
until_ok 300 "P2 is Ready on B" app_ready_on "$NODE_B"
read -r P2 _ <<<"$(app_pod)"
P2_UID=$(ka get pod "$P2" -o jsonpath='{.metadata.uid}')
assert_eq "stage $P2_UID held" \
  "$(line_field "$P/line" Kind) $(line_field "$P/line" Hold) $(line_field "$P/line" State)" \
  "the home's line is a stage held by P2"
TAKE_B=$(line_take_of "$P/line" "$P2_UID")
[ -n "$TAKE_B" ] || fail "the home's line holds no take of P2"
assert_eq "$P1_UID" "$(line_field "$TAKE_B" From)" "P2 took the line from P1, held: a forced move"
# A lay-out is at the line value its take landed, whose tips are what A
# last pushed.
plugin_log "$NODE_B" | grep -F "tree CacheLaidOut: $V: at $TAKE_B of the home origin" ||
  fail "B's host never laid the cache out at its take"
assert_eq "$R_A" "$(line_field "$TAKE_B" Tip | sed -n 's/^root //p')" "B's take carries the root A left"
pass "B laid its cache out at the root A left"
LINE=$(rgit rev-parse "$P/rows/volume")
assert_eq "VolumeStaged|$P2_UID" \
  "$(rgit log -1 --format='%s|%(trailers:key=Agentfs-Pod-Uid,valueonly,separator=)' "$LINE")" \
  "the home's volume row is P2's VolumeStaged: B holds the line ($LINE)"
assert_eq "$FROZEN" "$(in_pod "$P2" "cat /data/$TICK")" "P2 reads P1's counter as A last pushed it"
in_pod "$P2" 'printf b > /data/b.txt'
b_on_root() { [ "$(file_at "$ROOT" b.txt)" = b ]; }
until_ok 180 "P2's write reaches the home's root" b_on_root

step "(c) P1 thawed: A's pushes land only as saves under P1's hold"
docker exec "$NODE_A" kill -CONT "$ticker"
SAVE=$P/fenced/$P1_UID/root
tail_saved() { [ "$(file_at "$SAVE" "$TICK")" -gt $((FROZEN + 3)) ] 2>/dev/null; }
until_ok 180 "A's newer counter is saved at fenced/<P1's uid>/root" tail_saved
assert_eq "$NODE_A" "$(nodes_of "$ROOT..$SAVE")" "the save's own commits are all A's"
assert_eq "$NODE_B" "$(nodes_of "$R_A..$ROOT")" "the root since A's death carries only B's saves"
rgit merge-base --is-ancestor "$SAVE" "$ROOT" && fail "the root holds A's tail"
pass "the root never takes A's tail"
line_root() { rgit log -1 --format=%B "$P/line" | sed -n "s|^Agentfs-Line-Tip: root ||p"; }
assert_eq "$(rgit rev-parse "$ROOT")" "$(line_root)" "the home's line names the root B pushed"
plugin_log "$NODE_A" | grep -F "tree HomeOvertaken: $V: the home origin's line was written by pod $P2_UID" ||
  fail "A's host was never judged overtaken by P2"
assert_eq fenced "$(cache_phase "$NODE_A" "$NODE_STATE" "$ID")" "A's cache is fenced"
saves=$(rgit for-each-ref --format='%(refname)' "$P/fenced/")
echo "$saves"
[ -n "$saves" ] || fail "nothing saved under fenced/"
other=$(grep -v -- "^$P/fenced/$P1_UID/" <<<"$saves" || true)
assert_eq "" "$other" "every save under fenced/ is P1's"

step "(d) A restarted: its tail saved, its cache removed"
kubectl taint node "$NODE_A" "$TAINT-"
docker exec "$NODE_A" systemctl start kubelet
until_ok 180 "A is Ready again" node_ready
until_ok 120 "the node plugin on A is Ready" plugin_ready "$NODE_A"
left() { plugin_log "$NODE_A" | grep -F "volume $HANDLE left this node"; }
until_ok 420 "A's plugin removed the old pod's fenced cache" left
plugin_log "$NODE_A" | grep -F "tree PushFenced: origin: another start holds the volume's line" ||
  fail "A's plugin log has no PushFenced line"
pass "A's plugin log names the fence"
docker exec "$NODE_A" test ! -e "$BASE/$HANDLE" || fail "A still holds $BASE/$HANDLE"
docker exec "$NODE_A" test ! -e "$NODE_STATE/caches/$ID" || fail "A still holds its cache"
pass "A holds no directory and no cache of the volume"
# A stop's release keeps the volume: its subject is `VolumeReleased Keep`.
assert_eq "VolumeReleased Keep" "$(rgit log -1 --format=%s "$P/fenced/$P1_UID/rows/volume")" \
  "A's volume row ends with its VolumeReleased, saved under P1's hold"
assert_eq "$P2_UID held" "$(line_field "$P/line" Hold) $(line_field "$P/line" State)" \
  "the home's line still names P2, held"
assert_eq "$LINE" "$(rgit rev-parse "$P/rows/volume")" "the home's volume row is still B's"
assert_eq "$NODE_B" "$(nodes_of "$R_A..$ROOT")" "the root still carries only B's saves since A's death"
in_pod "$P2" 'printf c > /data/c.txt'
c_on_root() { [ "$(file_at "$ROOT" c.txt)" = c ]; }
until_ok 180 "P2 still pushes to the home's root" c_on_root

step "e2e-csi-node-death passed"
