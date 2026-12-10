#!/usr/bin/env bash
# The switch at an idle node (docs/csi.md): a node switches to a new
# release only once none of its volumes is in use, by deleting its hosts pod
# and then its node plugin pod. In a kind cluster with the CI overlay of
# deploy/csi (ci/k8s-csi/driver), its image agentfs:ci the old release and
# the same image tagged agentfs:b the new one, a writer Deployment
# (strategy Recreate) holds one file of its claim open and appends a
# numbered line to it, with fsync, every 100 ms, logging `write <n>` for
# each line confirmed. Meanwhile the script
#
#   (1) checks the admission policy agentfs-node-switch: with the node
#       plugin's own token, a delete of this node's hosts pod is admitted
#       and one of a hosts pod on another node is refused (server dry runs);
#   (2) changes only a sidecar of the plugin's template: the plugin's pod,
#       outdated alone, deletes itself, the new one reconnects to the
#       running host, and the hosts pod stays;
#   (3) sets both DaemonSets to agentfs:b: the plugin logs that the node
#       waits for its holders, and both pods stay on the old release while
#       the writer runs;
#   (4) restarts the writer's Deployment: its old pod's end leaves nothing
#       on the node in use, the node switches, and the new writer's volume
#       is served by a host the agentfs:b hosts pod started.
#
# It passes when no writer saw an error, every line either writer confirmed
# is in the volume's history, both pods run agentfs:b at the end, and no
# event or log names ENOTCONN.
#
# Needs docker, kind and kubectl (ci/install-kind.sh), a kind cluster
# $KIND_CLUSTER (default agentfs-upgrade) with the image agentfs:ci loaded
# and in the runner's docker, and the git server from ci/git-http-server.sh
# started with GIT_SERVER_EXTRA_LISTEN set to the kind network's gateway
# (`ci/e2e-csi-upgrade.sh gateway`), its output in the environment, as for
# ci/e2e-csi.sh. The FUSE module must be loaded on the host.

. "$(dirname "$0")/lib.sh"
. "$(dirname "$0")/tree-git-test-lib.sh"

KIND_CLUSTER=${KIND_CLUSTER:-agentfs-upgrade}
NODE=$KIND_CLUSTER-control-plane
DNS=agentfs-csi
APPS=agentfs-csi-e2e-upgrade
BASE=/var/lib/agentfs-csi/volumes
PLUGIN_LABEL=app.kubernetes.io/name=agentfs-csi-node
HOSTS_LABEL=app.kubernetes.io/name=agentfs-csi-hosts
LOGS=${E2E_CSI_LOGS:-${RUNNER_TEMP:-/tmp}/agentfs-csi-upgrade-logs}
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
  kd get daemonsets,controllerrevisions -o wide
  ka describe pods
  ka get events --sort-by=.lastTimestamp | tail -n 60
  kd get events --sort-by=.lastTimestamp | tail -n 40
  for pod in $(kd get pods -o name); do
    for c in agentfs-csi agentfs-csi-hosts; do
      kd logs "$pod" -c "$c" --tail=200 2>/dev/null | sed "s|^|$pod/$c: |"
      kd logs "$pod" -c "$c" --previous --tail=100 2>/dev/null | sed "s|^|$pod/$c (previous): |"
    done
  done
  echo "---- saved logs"
  tail -n 100 "$LOGS"/*.log 2>/dev/null
  echo "---- node processes"
  docker exec "$NODE" sh -c "ps -eo pid,ppid,args | grep -E 'agentfs|tini' | grep -v grep"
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

# The pod with <label> not being deleted.
pod_of() { # label
  kd get pod -l "$1" -o go-template \
    --template '{{range .items}}{{if not .metadata.deletionTimestamp}}{{.metadata.name}}{{"\n"}}{{end}}{{end}}' |
    sed -n 1p
}
plugin_pod() { pod_of "$PLUGIN_LABEL"; }
hosts_pod() { pod_of "$HOSTS_LABEL"; }
uid_of() { kd get pod "$1" -o jsonpath='{.metadata.uid}'; }
image_of() { # pod container
  kd get pod "$1" -o jsonpath="{.spec.containers[?(@.name==\"$2\")].image}"
}
writer_pod() {
  ka get pod -l app=writer -o go-template \
    --template '{{range .items}}{{if not .metadata.deletionTimestamp}}{{.metadata.name}}{{"\n"}}{{end}}{{end}}' |
    sed -n 1p
}

# The pids of the processes on the node whose command line matches the
# glob <pattern>, one per line. (The node image has no pgrep.)
node_pids() { # pattern
  docker exec "$NODE" sh -c '
    for d in /proc/[0-9]*; do
      [ "${d#/proc/}" = $$ ] && continue
      c=$(tr "\\0" " " <"$d/cmdline" 2>/dev/null) || continue
      case "$c" in
        $1) echo "${d#/proc/}" ;;
      esac
    done' sh "$1"
}
host_pids() { node_pids "*--state $BASE/$HANDLE/state host *"; }
keeper_pids() { node_pids "agentfs-csi * hosts*"; }
parent_of() { docker exec "$NODE" sh -c "sed -n 's/^PPid:[[:space:]]*//p' /proc/$1/status"; }

# Waits until a pod with <label> other than <old> is Ready; prints it.
new_pod() { # label old
  local pod deadline=$((SECONDS + 300))
  until pod=$(pod_of "$1") && [ -n "$pod" ] && [ "$pod" != "$2" ]; do
    [ $SECONDS -lt $deadline ] || fail "no new pod with $1"
    sleep 1
  done
  kd wait --for=condition=Ready "pod/$pod" --timeout=300s >/dev/null || fail "$pod never became Ready"
  echo "$pod"
}

# Waits until the current plugin's log has a line with <text>.
plugin_logged() { # text what
  local deadline=$((SECONDS + 180))
  until kd logs "$(plugin_pod)" -c agentfs-csi 2>/dev/null | grep -F "$1" >/dev/null; do
    [ $SECONDS -lt $deadline ] || fail "$2: the plugin never logged '$1'"
    sleep 1
  done
}

# Streams the writer pod <pod>'s log to $LOGS/<pod>.log until it ends.
follow_writer() { # pod
  ka logs -f "$1" >"$LOGS/$1.log" 2>&1 &
}

# Every writer logged only confirmed lines.
writers_ok() { # what
  local log
  for log in "$LOGS"/writer-*.log; do
    if grep -v '^write [0-9]*$' "$log"; then
      fail "$1: a writer saw an error ($log)"
    fi
  done
  pass "$1: no writer saw an error"
}

hgit() { kd exec "$(hosts_pod)" -c agentfs-csi-hosts -- git --git-dir "$BASE/$HANDLE/state/history.git" "$@"; }
file_rev() { echo "root:files/$(tree_git_fanned "$1")"; }

step "git server and cluster"
rm -rf "$REMOTE"
git init -q --bare "$REMOTE"
others=$(grep -v "^agentfs:" "$GIT_SERVER_HTPASSWD" || true)
{ [ -n "$others" ] && echo "$others"; echo "agentfs:$(openssl passwd -apr1 ci-csi-password)"; } \
  >"$GIT_SERVER_HTPASSWD"
GW=$(gateway)
[ -n "$GW" ] || fail "no IPv4 gateway on the kind network"
# The new release: the same image under another tag (the plugin and the
# hosts pod are one release by their binary's hash, so they match).
docker tag agentfs:ci agentfs:b
kind load docker-image agentfs:b --name "$KIND_CLUSTER"

step "deploy the driver"
kubectl apply -f deploy/csi/namespace.yaml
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
runner_ca_secret "$DNS" agentfs-csi-credentials ci-origin-ca
kubectl apply -k ci/k8s-csi/driver
PLUGIN=$(new_pod "$PLUGIN_LABEL" "")
HOSTS=$(new_pod "$HOSTS_LABEL" "")
kd rollout status deployment/agentfs-csi-controller --timeout=300s >/dev/null ||
  fail "the controller never became Ready"
pass "the node plugin $PLUGIN, the hosts pod $HOSTS and the controller are Ready"

step "(1) the plugin's token deletes only its own node's agentfs pods"
# A hosts pod bound to a node that does not exist: never run, deleted below.
kubectl apply -f - <<EOF
apiVersion: v1
kind: Pod
metadata:
  name: hosts-elsewhere
  namespace: $DNS
  labels: { app.kubernetes.io/name: agentfs-csi-hosts }
spec:
  nodeName: agentfs-ci-elsewhere
  automountServiceAccountToken: false
  containers:
    - { name: pause, image: agentfs:ci, imagePullPolicy: IfNotPresent, command: [sleep, infinity] }
EOF
TOKEN=$(kd exec "$PLUGIN" -c agentfs-csi -- cat /var/run/secrets/kubernetes.io/serviceaccount/token)
SERVER=$(kubectl config view --minify -o jsonpath='{.clusters[0].cluster.server}')
as_plugin() {
  kubectl --kubeconfig=/dev/null --server="$SERVER" --insecure-skip-tls-verify \
    --token="$TOKEN" -n "$DNS" "$@"
}
# A policy just applied takes effect once the API server has loaded it:
# the refusal is waited for, as ci/e2e-csi.sh waits for it, before the
# admitted delete is checked.
refused=
deadline=$((SECONDS + 90))
while [ $SECONDS -lt $deadline ]; do
  if ! as_plugin delete pod hosts-elsewhere --dry-run=server >"$LOGS/refused.log" 2>&1; then
    refused=yes
    break
  fi
  sleep 3
done
[ -n "$refused" ] || fail "the plugin's token may delete another node's hosts pod"
assert_contains "$(cat "$LOGS/refused.log")" "agentfs-node-switch" \
  "a delete of another node's hosts pod is refused by agentfs-node-switch"
as_plugin delete pod "$HOSTS" --dry-run=server >"$LOGS/admitted.log" 2>&1 ||
  fail "the plugin's token may not delete its own node's hosts pod: $(cat "$LOGS/admitted.log")"
pass "a delete of this node's hosts pod is admitted (dry run)"
kd delete pod hosts-elsewhere --ignore-not-found --wait=false

step "a writer holding one file open"
kubectl apply -f ci/k8s-csi/apps/storageclass.yaml
kubectl apply -f - <<EOF
apiVersion: v1
kind: Namespace
metadata:
  name: $APPS
  labels:
    pod-security.kubernetes.io/enforce: restricted
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata: { name: kept, namespace: $APPS }
spec:
  storageClassName: agentfs-ci
  accessModes: [ReadWriteOnce]
  resources: { requests: { storage: 1Gi } }
---
# Fd 3 stays open on /data/lines.txt for the pod's life; each line (the
# pod's name and a number) is written through it and synced, and logged
# once confirmed. Any failure is logged and ends the container.
apiVersion: apps/v1
kind: Deployment
metadata: { name: writer, namespace: $APPS }
spec:
  replicas: 1
  strategy: { type: Recreate }
  selector: { matchLabels: { app: writer } }
  template:
    metadata: { labels: { app: writer } }
    spec:
      automountServiceAccountToken: false
      terminationGracePeriodSeconds: 5
      securityContext:
        runAsNonRoot: true
        runAsUser: 10000
        runAsGroup: 3000
        fsGroup: 3001
        fsGroupChangePolicy: OnRootMismatch
        seccompProfile: { type: RuntimeDefault }
      containers:
        - name: writer
          image: agentfs:ci
          imagePullPolicy: IfNotPresent
          command:
            - sh
            - -c
            - |
              trap 'exit 0' TERM
              umask 002
              exec 3>>/data/lines.txt || { echo "open failed"; exit 1; }
              n=0
              while :; do
                n=\$((n + 1))
                printf '%s %s\n' "\$HOSTNAME" "\$n" >&3 || { echo "write \$n failed"; exit 1; }
                sync -d /data/lines.txt || { echo "sync \$n failed"; exit 1; }
                echo "write \$n"
                sleep 0.1
              done
          securityContext:
            allowPrivilegeEscalation: false
            capabilities: { drop: [ALL] }
          volumeMounts:
            - { name: kept, mountPath: /data }
      volumes:
        - name: kept
          persistentVolumeClaim: { claimName: kept }
EOF
ka rollout status deployment/writer --timeout=300s >/dev/null || fail "the writer never became Ready"
WRITER1=$(writer_pod)
follow_writer "$WRITER1"
cp /dev/null "$LOGS/writer-names"
echo "$WRITER1" >>"$LOGS/writer-names"
PV=$(ka get pvc kept -o jsonpath='{.spec.volumeName}')
HANDLE=$(kubectl get pv "$PV" -o jsonpath='{.spec.csi.volumeHandle}')
[ -n "$HANDLE" ] || fail "the claim kept has no volume"
confirmed_any() { grep -q '^write ' "$LOGS/$WRITER1.log"; }
wait_for 60 confirmed_any || fail "the writer confirmed no line"
HOST=$(host_pids)
assert_eq 1 "$(printf '%s\n' "$HOST" | grep -c .)" "one host runs the volume (pid $HOST)"
OLD_KEEPER=$(parent_of "$HOST")
pass "the writer appends through its open file; host pid $HOST, keeper pid $OLD_KEEPER"

step "(2) a sidecar-only change rolls only the plugin's pod"
HOSTS_UID=$(uid_of "$HOSTS")
kd set env daemonset/agentfs-csi-node -c liveness-probe AGENTFS_CI_ROLL=1
OLD=$PLUGIN
PLUGIN=$(new_pod "$PLUGIN_LABEL" "$OLD")
plugin_logged "reconnected to the host of volume $HANDLE (generation " "(2)"
assert_eq "$HOSTS_UID" "$(uid_of "$(hosts_pod)")" "(2) the hosts pod stayed"
assert_eq "$HOST" "$(host_pids)" "(2) the volume's host kept its pid"
writers_ok "(2)"

step "(3) a new release applied: the node waits for its writer"
# The hosts pod's DaemonSet first, as `kubectl apply` orders them (by
# name): a plugin outdated alone would delete itself.
kd set image daemonset/agentfs-csi-hosts agentfs-csi-hosts=agentfs:b
kd set image daemonset/agentfs-csi-node agentfs-csi=agentfs:b
plugin_logged "the hosts pod is older than its DaemonSet: node $NODE switches" "(3)"
assert_eq "$HOSTS_UID" "$(uid_of "$(hosts_pod)")" "(3) the hosts pod stays while the writer runs"
assert_eq "$PLUGIN" "$(plugin_pod)" "(3) the plugin's pod stays while the writer runs"
assert_eq agentfs:ci "$(image_of "$PLUGIN" agentfs-csi)" "(3) the plugin runs the old release"
assert_eq "$HOST" "$(host_pids)" "(3) the volume's host kept its pid"
writers_ok "(3)"

step "(4) the writer restarted: the node switches"
ka rollout restart deployment/writer
NEW_HOSTS=$(new_pod "$HOSTS_LABEL" "$HOSTS")
NEW_PLUGIN=$(new_pod "$PLUGIN_LABEL" "$PLUGIN")
assert_eq agentfs:b "$(image_of "$NEW_HOSTS" agentfs-csi-hosts)" "(4) the hosts pod runs agentfs:b"
assert_eq agentfs:b "$(image_of "$NEW_PLUGIN" agentfs-csi)" "(4) the plugin runs agentfs:b"
ka rollout status deployment/writer --timeout=300s >/dev/null || fail "(4) the new writer never became Ready"
WRITER2=$(writer_pod)
[ "$WRITER2" != "$WRITER1" ] || fail "(4) the writer was not replaced"
echo "$WRITER2" >>"$LOGS/writer-names"
follow_writer "$WRITER2"
confirmed_new() { grep -q '^write ' "$LOGS/$WRITER2.log"; }
wait_for 120 confirmed_new || fail "(4) the new writer confirmed no line"
NEW_HOST=$(host_pids)
assert_eq 1 "$(printf '%s\n' "$NEW_HOST" | grep -c .)" "(4) one host runs the volume (pid $NEW_HOST)"
KEEPER=$(parent_of "$NEW_HOST")
[ "$KEEPER" != "$OLD_KEEPER" ] || fail "(4) the new host's parent is the old keeper"
assert_contains "$(docker exec "$NODE" sh -c "tr '\\0' ' ' </proc/$KEEPER/cmdline")" \
  "agentfs-csi" "(4) the new host was started by the new hosts pod's keeper (pid $KEEPER)"
one_keeper() { [ "$(keeper_pids)" = "$KEEPER" ]; }
wait_for 120 one_keeper || fail "(4) keepers other than $KEEPER run: $(keeper_pids | tr '\n' ' ')"
pass "(4) one keeper runs, the new hosts pod's"
writers_ok "(4)"

step "every confirmed line is in the volume's history"
ka delete deployment writer --wait=true --timeout=120s
ka wait --for=delete "pod/$WRITER2" --timeout=120s || true
wait # the log streams end with their pods
writers_ok "the end"
expected=$LOGS/expected.txt
cp /dev/null "$expected"
while read -r pod; do
  sed -n "s/^write \([0-9]*\)$/$pod \1/p" "$LOGS/$pod.log" >>"$expected"
done <"$LOGS/writer-names"
[ -s "$expected" ] || fail "no confirmed line"
in_history() {
  hgit show "$(file_rev lines.txt)" >"$LOGS/history.txt" 2>/dev/null &&
    [ -z "$(grep -vxF -f "$LOGS/history.txt" "$expected")" ]
}
wait_for 120 in_history ||
  fail "the history lacks confirmed lines: $(grep -vxF -f "$LOGS/history.txt" "$expected" | sed -n 1,5p)"
pass "all $(wc -l <"$expected") confirmed lines of both writers are in the history"

step "nothing reported ENOTCONN"
# The driver's two pods at the end, each its own container: the node
# plugin's and the hosts pod's.
plugin=$(plugin_pod)
hosts=$(hosts_pod)
if [ -z "$plugin" ] || [ -z "$hosts" ]; then
  fail "the driver's pods at the end: plugin '$plugin', hosts '$hosts'"
fi
{
  kd logs "$plugin" -c agentfs-csi
  kd logs "$hosts" -c agentfs-csi-hosts
} >"$LOGS/driver.log"
ka get events -o jsonpath='{range .items[*]}{.message}{"\n"}{end}' >"$LOGS/events.log"
assert_eq "" "$(grep -iE 'ENOTCONN|not connected' "$LOGS/events.log" "$LOGS/driver.log" "$LOGS"/writer-*.log || true)" \
  "no event, driver log or writer names ENOTCONN"
pass "the node switched to agentfs:b once its writer ended, and no writer saw an error"
