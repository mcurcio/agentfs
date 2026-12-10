#!/usr/bin/env bash
# The node plugin's restarts keep every open file (docs/csi.md): in a kind
# cluster with the CI overlay of deploy/csi (ci/k8s-csi/driver), a writer
# pod holds one file of its claim open and appends a numbered line to it,
# with fsync, every 100 ms, logging `write <n>` for each line confirmed.
# Meanwhile the script
#
#   (1) deletes the node plugin pod;
#   (2) kills `agentfs-csi` (the plugin, not the host keeper) with kill -9
#       from the kind node: its container restarts;
#   (3) tags the CI image agentfs:ci-b, loads it, sets it on the plugin's
#       DaemonSet and deletes the plugin pod: a new tag, the same release;
#   (4) takes the plugin off the node (a node selector no node has), starts
#       a second pod on a second claim, waits for its event naming the
#       driver (no driver on the node), and puts the plugin back. The
#       CSIDriver says attachRequired: true, so the event is the
#       attach-detach controller's FailedAttachVolume (the CSINode lacks
#       the driver); a FailedMount naming the driver is the kubelet's, if
#       the volume attached before the node's registration went.
#
# It passes when the writer never saw an error, every line it confirmed is
# in the volume's history, the second pod runs, the volume's host (in the
# hosts pod) kept its pid throughout, each new plugin logged one reconnect
# line for the volume, and no plugin opened a view again (`opened the view
# at`).
#
# Needs docker, kind and kubectl (ci/install-kind.sh), a kind cluster
# $KIND_CLUSTER (default agentfs-restart) with the image agentfs:ci
# loaded, and the git server from ci/git-http-server.sh started with
# GIT_SERVER_EXTRA_LISTEN set to the kind network's gateway
# (`ci/e2e-csi-plugin-restart.sh gateway`), its output in the environment,
# as for ci/e2e-csi.sh. The FUSE module must be loaded on the host.

. "$(dirname "$0")/lib.sh"
. "$(dirname "$0")/tree-git-test-lib.sh"

KIND_CLUSTER=${KIND_CLUSTER:-agentfs-restart}
NODE=$KIND_CLUSTER-control-plane
DNS=agentfs-csi
APPS=agentfs-csi-e2e-restart
BASE=/var/lib/agentfs-csi/volumes
PLUGIN_LABEL=app.kubernetes.io/name=agentfs-csi-node
HOSTS_LABEL=app.kubernetes.io/name=agentfs-csi-hosts
LOGS=${E2E_CSI_LOGS:-${RUNNER_TEMP:-/tmp}/agentfs-csi-restart-logs}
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
  kubectl get pv,volumeattachment -o wide
  ka describe pods
  ka get events --sort-by=.lastTimestamp | tail -n 60
  kd get events --sort-by=.lastTimestamp | tail -n 40
  for pod in $(kd get pods -o name); do
    for c in agentfs-csi agentfs-csi-hosts csi-provisioner; do
      kd logs "$pod" -c "$c" --tail=200 2>/dev/null | sed "s|^|$pod/$c: |"
      kd logs "$pod" -c "$c" --previous --tail=100 2>/dev/null | sed "s|^|$pod/$c (previous): |"
    done
  done
  ka logs writer --tail=40
  echo "---- saved logs"
  tail -n 100 "$LOGS"/*.log 2>/dev/null
  echo "---- node processes"
  docker exec "$NODE" sh -c "ps -eo pid,args | grep -E 'agentfs|tini' | grep -v grep"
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

# The newest pod with <label> not being deleted.
pod_of() { # label
  kd get pod -l "$1" -o go-template \
    --template '{{range .items}}{{if not .metadata.deletionTimestamp}}{{.metadata.name}}{{"\n"}}{{end}}{{end}}' |
    sed -n 1p
}
plugin_pod() { pod_of "$PLUGIN_LABEL"; }
hosts_pod() { pod_of "$HOSTS_LABEL"; }
in_hosts() { kd exec "$(hosts_pod)" -c agentfs-csi-hosts -- "$@"; }
in_pod() { ka exec "$1" -- sh -c "$2"; }

# git on the volume's history, in the hosts pod (which runs throughout).
hgit() { in_hosts git --git-dir "$BASE/$HANDLE/state/history.git" "$@"; }
file_rev() { echo "root:files/$(tree_git_fanned "$1")"; }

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

# Waits until a plugin pod other than <old> is Ready; sets PLUGIN.
new_plugin() { # old
  local deadline=$((SECONDS + 300))
  until PLUGIN=$(plugin_pod) && [ -n "$PLUGIN" ] && [ "$PLUGIN" != "$1" ]; do
    [ $SECONDS -lt $deadline ] || fail "no new node plugin pod"
    sleep 1
  done
  kd wait --for=condition=Ready "pod/$PLUGIN" --timeout=300s >/dev/null ||
    fail "the node plugin $PLUGIN never became Ready"
}

# The plugin's current container's log, once it logged its reconnect, saved
# as $LOGS/plugin-<n>.log: exactly one reconnect line for the volume, and no
# view opened again.
RESTARTS=0
check_reconnect() { # what
  local log deadline=$((SECONDS + 120))
  RESTARTS=$((RESTARTS + 1))
  log=$LOGS/plugin-$RESTARTS.log
  until kd logs "$PLUGIN" -c agentfs-csi >"$log" 2>/dev/null &&
    grep -qF "reconnected to the host of volume $HANDLE (generation " "$log"; do
    [ $SECONDS -lt $deadline ] || fail "$1: the plugin never logged its reconnect to the host of $HANDLE"
    sleep 1
  done
  assert_eq 1 "$(grep -cF "reconnected to the host of volume $HANDLE (generation " "$log")" \
    "$1: one reconnect line"
  assert_eq "" "$(grep -F "opened the view at" "$log" || true)" "$1: no view opened again"
  assert_eq "$HOST" "$(host_pids)" "$1: the volume's host kept its pid"
  writer_ok "$1"
}

# The writer still runs, never restarted, and logged no failure.
writer_ok() { # what
  assert_eq "Running 0" "$(ka get pod writer -o jsonpath='{.status.phase} {.status.containerStatuses[0].restartCount}')" \
    "$1: the writer runs, never restarted"
  if ka logs writer | grep -v '^write [0-9]*$'; then
    fail "$1: the writer saw an error"
  fi
}

step "git server and cluster"
rm -rf "$REMOTE"
git init -q --bare "$REMOTE"
others=$(grep -v "^agentfs:" "$GIT_SERVER_HTPASSWD" || true)
{ [ -n "$others" ] && echo "$others"; echo "agentfs:$(openssl passwd -apr1 ci-csi-password)"; } \
  >"$GIT_SERVER_HTPASSWD"
GW=$(gateway)
[ -n "$GW" ] || fail "no IPv4 gateway on the kind network"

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
new_plugin ""
kd wait --for=condition=Ready pod -l "$HOSTS_LABEL" --timeout=300s >/dev/null ||
  fail "the hosts pod never became Ready"
kd rollout status deployment/agentfs-csi-controller --timeout=300s >/dev/null ||
  fail "the controller never became Ready"
pass "the node plugin, the hosts pod and the controller are Ready"

step "a writer holding one file open, and a second claim"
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
apiVersion: v1
kind: PersistentVolumeClaim
metadata: { name: second, namespace: $APPS }
spec:
  storageClassName: agentfs-ci
  accessModes: [ReadWriteOnce]
  resources: { requests: { storage: 1Gi } }
---
# Fd 3 stays open on /data/lines.txt for the pod's life; each line is
# written through it and synced (fdatasync), and logged once confirmed. Any
# failure is logged and ends the pod (restartPolicy Never).
apiVersion: v1
kind: Pod
metadata: { name: writer, namespace: $APPS }
spec:
  restartPolicy: Never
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
            printf '%s\n' "\$n" >&3 || { echo "write \$n failed"; exit 1; }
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
---
# Binds the second claim (WaitForFirstConsumer) while the plugin is on the
# node, then is deleted: step (4)'s pod mounts the bound claim.
apiVersion: v1
kind: Pod
metadata: { name: binder, namespace: $APPS }
spec:
  automountServiceAccountToken: false
  terminationGracePeriodSeconds: 1
  securityContext:
    runAsNonRoot: true
    runAsUser: 10000
    seccompProfile: { type: RuntimeDefault }
  containers:
    - name: binder
      image: agentfs:ci
      imagePullPolicy: IfNotPresent
      command: [sleep, infinity]
      securityContext:
        allowPrivilegeEscalation: false
        capabilities: { drop: [ALL] }
      volumeMounts:
        - { name: second, mountPath: /data }
  volumes:
    - name: second
      persistentVolumeClaim: { claimName: second }
EOF
ka wait --for=condition=Ready pod/writer pod/binder --timeout=300s >/dev/null ||
  fail "the writer or the binder never became Ready"
ka delete pod binder --wait --timeout=120s
PV=$(ka get pvc kept -o jsonpath='{.spec.volumeName}')
HANDLE=$(kubectl get pv "$PV" -o jsonpath='{.spec.csi.volumeHandle}')
[ -n "$HANDLE" ] || fail "the claim kept has no volume"
writer_confirmed() { ka logs writer | grep '^write ' >/dev/null; }
wait_for 60 writer_confirmed || fail "the writer confirmed no line"
HOST=$(host_pids)
assert_eq 1 "$(printf '%s\n' "$HOST" | grep -c .)" "one host runs the volume (pid $HOST)"
pass "the writer appends through its open file; host pid $HOST"

step "(1) delete the node plugin pod"
OLD=$PLUGIN
kd delete pod "$OLD" --wait --timeout=120s
new_plugin "$OLD"
check_reconnect "(1) a new plugin pod"

step "(2) kill -9 agentfs-csi in the plugin's container"
restarts() { kd get pod "$PLUGIN" -o jsonpath='{.status.containerStatuses[?(@.name=="agentfs-csi")].restartCount}'; }
BEFORE=$(restarts)
# The plugin is the agentfs-csi with a CSI endpoint; the keeper has none.
for pid in $(node_pids "agentfs-csi --endpoint=*"); do
  docker exec "$NODE" kill -9 "$pid"
done
restarted() { [ "$(restarts)" -gt "$BEFORE" ]; }
wait_for 120 restarted || fail "the plugin's container never restarted"
kd wait --for=condition=Ready "pod/$PLUGIN" --timeout=300s >/dev/null ||
  fail "the restarted plugin never became Ready"
check_reconnect "(2) the plugin's container restarted"

step "(3) a new image tag on the plugin, the same release"
docker tag agentfs:ci agentfs:ci-b
kind load docker-image agentfs:ci-b --name "$KIND_CLUSTER"
kd set image daemonset/agentfs-csi-node agentfs-csi=agentfs:ci-b
OLD=$PLUGIN
# The plugin's pod, now older than its DaemonSet, may delete itself first
# (the switch at an idle node, its plugin outdated alone).
kd delete pod "$OLD" --ignore-not-found --wait --timeout=120s
new_plugin "$OLD"
assert_eq agentfs:ci-b "$(kd get pod "$PLUGIN" -o jsonpath='{.spec.containers[?(@.name=="agentfs-csi")].image}')" \
  "the new plugin runs agentfs:ci-b"
check_reconnect "(3) the plugin on agentfs:ci-b"

step "(4) no plugin on the node while a second pod starts"
kd patch daemonset agentfs-csi-node --type merge \
  -p '{"spec":{"template":{"spec":{"nodeSelector":{"agentfs.ci/no-node":"none"}}}}}'
OLD=$PLUGIN
kd delete pod "$OLD" --ignore-not-found --wait --timeout=120s
kubectl apply -f - <<EOF
apiVersion: v1
kind: Pod
metadata: { name: second, namespace: $APPS }
spec:
  automountServiceAccountToken: false
  terminationGracePeriodSeconds: 1
  securityContext:
    runAsNonRoot: true
    runAsUser: 10000
    seccompProfile: { type: RuntimeDefault }
  containers:
    - name: second
      image: agentfs:ci
      imagePullPolicy: IfNotPresent
      command: [sleep, infinity]
      securityContext:
        allowPrivilegeEscalation: false
        capabilities: { drop: [ALL] }
      volumeMounts:
        - { name: second, mountPath: /data }
  volumes:
    - name: second
      persistentVolumeClaim: { claimName: second }
EOF
# The second pod's event naming the driver, from whichever step met no
# plugin. Attach: the attach-detach controller creates the pod's
# VolumeAttachment; csi-attacher finds no driver in the node's CSINode and
# writes the error into its status; the controller's Attach returns on
# that status, or after csiTimeout (2 min) with no verdict, and records
# FailedAttachVolume on the pod. Mount: only if the volume attached first;
# the kubelet records FailedMount (driver not registered). The kubelet
# records no FailedMount for a volume that never attaches: its wait for
# attach and mount times out, and it skips the event for a timeout
# (kubelet.go, `!wait.Interrupted(err)`). So 150 s: csiTimeout and slack.
DRIVER=$(kubectl get pv "$(ka get pvc second -o jsonpath='{.spec.volumeName}')" -o jsonpath='{.spec.csi.driver}')
[ -n "$DRIVER" ] || fail "the claim second has no CSI volume"
no_plugin_events() {
  ka get events --field-selector involvedObject.name=second \
    -o jsonpath='{range .items[*]}{.reason}{": "}{.message}{"\n"}{end}' |
    grep -E '^(FailedAttachVolume|FailedMount): ' | grep -F "$DRIVER"
}
wait_for 150 no_plugin_events ||
  fail "the second pod got no FailedAttachVolume or FailedMount event naming $DRIVER while no plugin ran"
pass "the second pod could not start while no plugin ran: $(no_plugin_events | sed -n 1p)"
assert_eq "" "$(ka get pod second -o jsonpath='{.status.containerStatuses[0].state.running}')" \
  "(4) the second pod did not run without a plugin"
assert_eq "$HOST" "$(host_pids)" "(4) the volume's host ran on without a plugin"
writer_ok "(4) no plugin"
kd patch daemonset agentfs-csi-node --type json \
  -p '[{"op":"remove","path":"/spec/template/spec/nodeSelector"}]'
new_plugin "$OLD"
check_reconnect "(4) the plugin back on the node"
# Nothing tells the three retrying steps that the driver is back: each
# retries on its own exponential backoff, which grew while no plugin ran.
# csi-attacher retries the VolumeAttachment (it does not watch CSINodes)
# after at most --retry-interval-max (5 min); the attach-detach controller
# retries Attach, and the kubelet its check of the node's attached
# volumes, after at most maxDurationBeforeRetry (2 min 2 s) each. So 600 s:
# those three, one after another, and a minute to mount and start.
ka wait --for=condition=Ready pod/second --timeout=600s >/dev/null ||
  fail "the second pod never ran once the plugin was back"
pass "the second pod runs"

step "every confirmed line is in the volume's history"
writer_ok "the end"
# Before the writer goes: its claim is the volume's only publish, so
# NodeUnpublish stops the host once the pod is deleted (docs/csi.md).
assert_eq "$HOST" "$(host_pids)" "the volume's host kept its pid through every restart"
ka logs writer >"$LOGS/writer.log"
LAST=$(sed -n 's/^write //p' "$LOGS/writer.log" | tail -n 1)
[ -n "$LAST" ] || fail "no confirmed line"
ka delete pod writer --wait --timeout=60s
confirmed() { [ "$(hgit show "$(file_rev lines.txt)" 2>/dev/null | sed -n "1,${LAST}p")" = "$(seq 1 "$LAST")" ]; }
wait_for 120 confirmed || fail "the history lacks some of lines 1..$LAST: $(hgit show "$(file_rev lines.txt)" | tail -n 3)"
pass "lines 1..$LAST, each confirmed, are in the history"
