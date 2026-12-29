#!/usr/bin/env bash
# End-to-end test of a volume on a disk of its own (docs/csi.md "Volumes on a
# disk of their own"), with no remote anywhere or, with SILENT_REMOTES=1, two
# that accept every connection and never answer, on a kind cluster with two
# workers. The disks come from the test driver ci/disk-driver, which attaches a
# disk to any node it is asked to, as many iSCSI drivers do, and writes a
# violation whenever a disk is staged while a filesystem anywhere still has it.
# A Deployment's one pod appends a line, fsyncs it and only then prints it, ten
# times a second, until it is killed: a printed line must never be missing
# again. The chart is an older release's first, upgraded to this one, whose
# class rule an existing class must take in place. Each letter is a step:
#
#   a. the pod runs on worker A with its volume on a disk: the PV pins no node,
#      the disk's own PV is Retain and its claim marked made; the disk came
#      with a read-ahead of 4 MiB and has the kernel's 128 KiB;
#   b. `kubectl drain` of A exits 0 and the pod runs on B with every printed
#      line. A's kubelet is restarted between its two unmounts of the disk;
#      nothing stays mounted there. git fsck passes on the history on B, which
#      gains the lines A's pod wrote;
#   c. two agents on B have private copies of the node's mounts, one of the
#      pod's view and the disk, one of the disk alone with a file of it open. B is drained: the disk
#      stays B's, an event on the claim names the first agent's process and,
#      once it is gone, the second's. With both gone the drain ends and the
#      pod runs on A;
#   d. the volume's host is killed by SIGKILL: the disk is mounted afresh, a
#      new host serves the same pod, and it writes on;
#      With silent remotes that host is killed too, while it waits for its
#      patch remote: none of its git calls stays, the disk is mounted afresh
#      once more, and a drain of A ends inside its limit with the pod on B.
#      No login is ever on the disk, and none stays on A;
#   e. the node plugin and the controller are refused what the admission
#      policies and roles leave out: another node's helper, a made disk's
#      claim, a privileged pod;
#   f. the claim is deleted: the disk, its claim and its history are kept, and
#      no node has the disk;
#   g. a new claim's pod prefers a node without the label of a plugin that can
#      make disks, as a node on an older release is: it runs on the other one;
#   throughout, no violation, and one helper pod for each move.
#
# Needs docker, kind, kubectl, helm and FUSE, and a kind cluster $KIND_CLUSTER
# (default agentfs-disk) made from ci/kind/two-workers-disks.yaml with the
# images agentfs:ci and disk-driver:ci (ci/disk-driver/Dockerfile) loaded.
#
#   ci/e2e-csi-disk.sh            # ci/e2e-csi-disk.sh diagnose after a failure
#   SILENT_REMOTES=1 ci/e2e-csi-disk.sh

. "$(dirname "$0")/lib.sh"
. "$(dirname "$0")/tree-git-test-lib.sh"

KIND_CLUSTER=${KIND_CLUSTER:-agentfs-disk}
NODE_A=$KIND_CLUSTER-worker
NODE_B=$KIND_CLUSTER-worker2
DNS=agentfs-csi
DISKS=agentfs-disks
APPS=agentfs-csi-e2e-disk
IN_USE=agentfs.mcurcio.github.io/disk-in-use
SHARED=/var/lib/test-disks
VOLUMES=/var/lib/agentfs-csi/volumes
SILENT_REMOTES=${SILENT_REMOTES:-}
SILENT_LOGIN=never-on-the-disk
# How long a drain may take, its remotes silent or not, once nothing but the
# volume's own host has the disk; and how long until the pod runs after it.
MOVE_LIMIT=120

kd() { kubectl -n "$DNS" "$@"; }
kh() { kubectl -n "$DISKS" "$@"; }
ka() { kubectl -n "$APPS" "$@"; }
# The disks' directory, as every node has it.
shared() { docker exec "$NODE_A" sh -c "cd $SHARED && $1"; }

diagnose() {
  set +e
  step "diagnose"
  kubectl get nodes -o wide
  kubectl get pods -A -o wide
  kubectl get pv,pvc,volumeattachment -A -o wide
  kh get statefulset,pod -o yaml
  ka describe pvc,pods
  kh describe pvc,pods
  kubectl get events -A --sort-by=.lastTimestamp | tail -n 80
  shared 'ls -la; echo "-- violations"; cat violations; echo "-- events"; tail -n 80 events'
  kd logs deployment/agentfs-csi-controller --all-pods --all-containers --prefix --tail=150
  for pod in $(kd get pods -l app.kubernetes.io/name=agentfs-csi-node -o name) \
    $(kd get pods -l app.kubernetes.io/name=agentfs-csi-hosts -o name); do
    kd logs "$pod" --all-containers --prefix --tail=200
  done
  kubectl -n disk-driver logs -l app=disk-driver-node --all-containers --prefix --tail=60
  for node in "$NODE_A" "$NODE_B"; do
    echo "---- $node"
    docker exec "$node" sh -c 'grep /dev/loop /proc/1/mountinfo; journalctl -u kubelet --no-pager | grep -iE "disk|unmount" | tail -n 30'
  done
  return 0
}

case "${1:-}" in
diagnose) diagnose; exit 0 ;;
"") ;;
*) echo "usage: $0 [diagnose]" >&2; exit 2 ;;
esac

W=$(mktemp -d "${RUNNER_TEMP:-/tmp}/e2e-disk.XXXXXX")
JOBS=()
on_exit 'kill "${JOBS[@]}" 2>/dev/null || true'

# Waits up to <seconds> for <command...> to succeed.
until_ok() { # seconds message command...
  local deadline=$((SECONDS + $1)) message=$2
  shift 2
  until "$@" >/dev/null 2>&1; do
    [ $SECONDS -lt $deadline ] || fail "not within the time: $message"
    sleep 0.5
  done
  pass "$message"
}

plugin_on() { # node
  kd get pod -l app.kubernetes.io/name=agentfs-csi-node --field-selector "spec.nodeName=$1" \
    -o jsonpath='{.items[0].metadata.name}'
}
on() { # node command...
  local node=$1
  shift
  kd exec "$(plugin_on "$node")" -c agentfs-csi -- "$@"
}
plugin_said() { kd logs "$(plugin_on "$1")" -c agentfs-csi | grep -F "$2" >/dev/null; } # node text
running_pod_on() { # node: the app's Ready pod there
  local pod
  pod=$(ka get pods -l app=app --field-selector "spec.nodeName=$1" -o go-template --template \
    '{{range $pod := .items}}{{if not .metadata.deletionTimestamp}}{{range .status.conditions}}{{if and (eq .type "Ready") (eq .status "True")}}{{$pod.metadata.name}}{{end}}{{end}}{{end}}{{end}}')
  [ -n "$pod" ] && echo "$pod"
}
# Follows the app pod's output on <node> into a file of its own.
follow() { # node
  local pod
  pod=$(running_pod_on "$1") || fail "no app pod runs on $1"
  ka logs -f "$pod" >"$W/printed.$pod" 2>/dev/null &
  JOBS+=($!)
}
# Every line any pod printed is in the volume's log, read by the pod on <node>.
nothing_lost() { # node
  local pod printed
  pod=$(running_pod_on "$1") || fail "no app pod runs on $1"
  sort -u "$W"/printed.* >"$W/printed"
  ka exec "$pod" -- cat /data/log | sort -u >"$W/log"
  printed=$(wc -l <"$W/printed")
  [ "$printed" -gt 0 ] || fail "no line was ever printed"
  comm -23 "$W/printed" "$W/log" >"$W/lost"
  [ ! -s "$W/lost" ] || fail "fsynced lines are missing on $1: $(head -n 3 "$W/lost")"
  pass "all $printed fsynced lines are there on $1"
}
no_violation() {
  local seen
  seen=$(shared 'cat violations 2>/dev/null' || true)
  [ -z "$seen" ] || fail "a disk was in use twice: $seen"
  pass "no disk was ever in use twice"
}
calls() { shared "grep -c ' $1 ' events" || true; } # "<node> <call>"
called_since() { [ "$(calls "$1")" -gt "$2" ]; }
helper_on() { # node: its uid
  kh get pods -l agentfs.mcurcio.github.io/helper=true --field-selector "spec.nodeName=$1" \
    -o jsonpath='{.items[*].metadata.uid}'
}
no_helper_on() { [ -z "$(helper_on "$1")" ]; }
nothing_mounted_on() { ! docker exec "$1" grep -q ' /dev/loop' /proc/1/mountinfo; }
claim_event() { # reason: its message
  ka get events --field-selector "involvedObject.name=data,reason=$1" -o jsonpath='{.items[*].message}'
}
history_on() { # node: the volume's git directory, on its disk
  on "$1" sh -c 'for d in /var/lib/kubelet/pods/*/volumes/kubernetes.io~csi/*/mount; do
    find "$d" -maxdepth 4 -name history.git 2>/dev/null; done' | sed -n 1p
}
# The driver gives every disk it attaches 4096 KiB.
small_read_ahead_on() { # node
  assert_eq 128 "$(on "$1" sh -c 'cat "/sys/dev/block/$(awk "/kubernetes.io~csi/ && / \/dev\/loop/ { print \$3; exit }" /proc/self/mountinfo)/queue/read_ahead_kb"')" \
    "the disk's read-ahead on $1 is 128 KiB"
  plugin_said "$1" "read-ahead is 128 KiB now, 4096 KiB before" || fail "the plugin did not say so"
}
drain() { kubectl drain "$1" --ignore-daemonsets --delete-emptydir-data --timeout=240s; }

step "the test driver, and agentfs with disks of their own"
shared 'rm -f events violations pause-*'
helm template agentfs-csi charts/agentfs-csi >"$W/chart.yaml"
cp ci/disk-driver/driver.yaml "$W/driver.yaml"
for sidecar in csi-provisioner csi-attacher csi-node-driver-registrar; do
  image=$(grep -oE "registry.k8s.io/sig-storage/$sidecar:[^\" ]+" "$W/chart.yaml" | sed -n 1p)
  [ -n "$image" ] || fail "the chart names no $sidecar"
  sed -i "s|registry.k8s.io/sig-storage/$sidecar:pinned|$image|" "$W/driver.yaml"
done
kubectl apply -f "$W/driver.yaml"
cat >"$W/values.yaml" <<'EOF'
image: { repository: agentfs, tag: ci }
disks: { enabled: true }
storageClasses:
  - name: agentfs-disk
    parameters:
      baseStorageClass: test-disk
EOF
kubectl apply -f deploy/csi/namespace.yaml
if [ -n "$SILENT_REMOTES" ]; then
  cat >>"$W/values.yaml" <<'EOF'
      mirrors: silent-a,silent-b
      patchRemote: silent-a
EOF
  GW=$(docker network inspect kind -f '{{range .IPAM.Config}}{{.Gateway}} {{end}}' |
    tr ' ' '\n' | grep -E '^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$' | sed -n 1p)
  [ -n "$GW" ] || fail "no IPv4 gateway on the kind network"
  # Accepts, reads nothing, answers nothing, and keeps every connection.
  python3 -c '
import socket, sys
server = socket.create_server((sys.argv[1], 0), backlog=128)
print(server.getsockname()[1], flush=True)
kept = []
while True:
    kept.append(server.accept())
    print("asked", flush=True)
' "$GW" >"$W/silent" &
  JOBS+=($!)
  until_ok 10 "the silent remotes listen" test -s "$W/silent"
  SILENT=$GW:$(sed -n 1p "$W/silent")
  for remote in silent-a silent-b; do
    helm install "agentfs-remote-$remote" charts/agentfs-remote --namespace "$DNS" \
      --set name="$remote" --set "config.url=https://$SILENT/$remote.git" \
      --set "claimNamespaces={$APPS}" \
      --set-string "files.agentfsCredentials=$SILENT_LOGIN"
  done
fi
# The chart of a release whose class held no allowedTopologies, then this
# one over it: the class an install already has takes the rule in place.
OLD_CHART=8871286d644dee4230a380b2386cd2a8ce923f30
git cat-file -e "$OLD_CHART^{commit}" 2>/dev/null || git fetch --quiet --depth 1 origin "$OLD_CHART"
mkdir "$W/old"
# Charts link to files under deploy/.
git archive "$OLD_CHART" charts deploy | tar -x -C "$W/old"
helm install agentfs-csi "$W/old/charts/agentfs-csi" --namespace "$DNS" -f "$W/values.yaml" --wait --timeout 4m
class() { kubectl get storageclass agentfs-disk -o jsonpath="{$1}"; }
CLASS_UID=$(class .metadata.uid)
assert_eq "" "$(class .allowedTopologies)" "the older chart's class allows any node"
helm upgrade agentfs-csi charts/agentfs-csi --namespace "$DNS" -f "$W/values.yaml" --wait --timeout 4m
assert_eq "topology.agentfs.mcurcio.github.io/disk=true" \
  "$(class '.allowedTopologies[*].matchLabelExpressions[*].key')=$(class '.allowedTopologies[*].matchLabelExpressions[*].values[*]')" \
  "the upgrade adds the rule to it"
assert_eq "$CLASS_UID" "$(class .metadata.uid)" "it is the same class, not deleted and made again"
kubectl -n disk-driver rollout status deployment/controller --timeout=120s
kubectl -n disk-driver rollout status daemonset/node --timeout=120s

# Every helper pod there ever was, by node and uid.
kh get pods -l agentfs.mcurcio.github.io/helper=true --watch \
  -o jsonpath='{.spec.nodeName}{" "}{.metadata.uid}{"\n"}' >"$W/helpers" 2>/dev/null &
JOBS+=($!)

step "(a) a pod on $NODE_A, its volume on a disk"
kubectl cordon "$NODE_B"
kubectl apply -f - <<EOF
apiVersion: v1
kind: Namespace
metadata:
  name: $APPS
  labels: { pod-security.kubernetes.io/enforce: restricted }
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata: { name: data, namespace: $APPS }
spec:
  storageClassName: agentfs-disk
  accessModes: [ReadWriteOncePod]
  resources: { requests: { storage: 256Mi } }
---
apiVersion: apps/v1
kind: Deployment
metadata: { name: app, namespace: $APPS }
spec:
  strategy: { type: Recreate }
  selector: { matchLabels: { app: app } }
  template:
    metadata: { labels: { app: app } }
    spec:
      automountServiceAccountToken: false
      # It writes until it is killed.
      terminationGracePeriodSeconds: 3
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
          imagePullPolicy: IfNotPresent
          command:
            - sh
            - -c
            - |
              n=0
              while :; do
                n=\$((n + 1))
                line="\$HOSTNAME \$n"
                { echo "\$line" >>/data/log && sync /data/log; } 2>/dev/null && echo "\$line"
                sleep 0.1
              done
          securityContext:
            allowPrivilegeEscalation: false
            capabilities: { drop: [ALL] }
          volumeMounts:
            - { name: data, mountPath: /data, mountPropagation: HostToContainer }
      volumes:
        - { name: data, persistentVolumeClaim: { claimName: data } }
EOF
until_ok 180 "the pod runs on $NODE_A" running_pod_on "$NODE_A"
follow "$NODE_A"
printed_some() { [ "$(cat "$W"/printed.* | wc -l)" -gt 10 ]; }
until_ok 30 "it writes" printed_some
PV=$(ka get pvc data -o jsonpath='{.spec.volumeName}')
ID=$(kubectl get pv "$PV" -o jsonpath='{.spec.csi.volumeHandle}')
DISK_CLAIM=agentfs-disk-$ID
DISK_PV=$(kh get pvc "$DISK_CLAIM" -o jsonpath='{.spec.volumeName}')
assert_eq '["topology.agentfs.mcurcio.github.io/disk"]' \
  "$(kubectl get pv "$PV" -o jsonpath='{.spec.nodeAffinity.required.nodeSelectorTerms[*].matchExpressions[*].key}' | sed 's/.*/["&"]/')" \
  "the PV pins no node"
assert_eq Retain "$(kubectl get pv "$DISK_PV" -o jsonpath='{.spec.persistentVolumeReclaimPolicy}')" \
  "the disk outlives its claim"
assert_eq true "$(kh get pvc "$DISK_CLAIM" -o jsonpath='{.metadata.annotations.agentfs\.mcurcio\.github\.io/made}')" \
  "the disk's claim says that a volume was made on it"
small_read_ahead_on "$NODE_A"
nothing_lost "$NODE_A"
if [ -n "$SILENT_REMOTES" ]; then
  [ "$(grep -c asked "$W/silent")" -gt 0 ] || fail "no silent remote was ever asked"
  pass "the pod started and writes, its remotes asked and silent"
fi

step "(b) $NODE_A is drained, its kubelet restarted between the two unmounts"
FIRST_POD=$(running_pod_on "$NODE_A")
kubectl uncordon "$NODE_B"
shared 'touch pause-unstage'
drain "$NODE_A" >"$W/drain" 2>&1 &
DRAIN=$!
JOBS+=($DRAIN)
until_ok 120 "$NODE_A unmounts the disk's second mount" called_since "$NODE_A unstage" 0
kill -0 $DRAIN 2>/dev/null || fail "the drain ended with the disk still mounted: $(cat "$W/drain")"
[ -n "$(helper_on "$NODE_A")" ] || fail "$NODE_A's helper left before the disk was unmounted"
docker exec "$NODE_A" systemctl restart kubelet
shared 'rm pause-unstage'
until_ok 120 "the kubelet forgot the disk's second mount, and $NODE_A's plugin unmounts it" plugin_said "$NODE_A" "which the kubelet had forgotten"
wait $DRAIN || fail "the drain failed: $(tail -n 5 "$W/drain")"
pass "the drain exits 0"
no_helper_on "$NODE_A" || fail "$NODE_A's helper is still there"
nothing_mounted_on "$NODE_A" || fail "a disk is still mounted on $NODE_A"
pass "$NODE_A has let the disk go"
until_ok 120 "the pod runs on $NODE_B" running_pod_on "$NODE_B"
follow "$NODE_B"
nothing_lost "$NODE_B"
GIT=$(history_on "$NODE_B")
[ -n "$GIT" ] || fail "no history on the disk on $NODE_B"
on "$NODE_B" git --git-dir "$GIT" fsck --full --strict >"$W/fsck" 2>&1 || fail "git fsck: $(tail -n 5 "$W/fsck")"
pass "git fsck passes on the history on $NODE_B"
LAST=$(sed -n '$p' "$W/printed.$FIRST_POD")
recorded() {
  on "$NODE_B" git --git-dir "$GIT" show "root:files/$(tree_git_fanned log)" >"$W/recorded" && grep -qx "$LAST" "$W/recorded"
}
until_ok 60 "the history on $NODE_B has the last line $NODE_A's pod wrote" recorded
no_violation
kubectl uncordon "$NODE_A"

step "(c) agents' private copies of the mounts keep the disk on $NODE_B"
agent() { # name command host-directory
  kubectl apply -f - <<EOF
apiVersion: apps/v1
kind: DaemonSet
metadata: { name: $1, namespace: disk-driver }
spec:
  selector: { matchLabels: { app: $1 } }
  template:
    metadata: { labels: { app: $1 } }
    spec:
      nodeSelector: { kubernetes.io/hostname: $NODE_B }
      terminationGracePeriodSeconds: 0
      containers:
        - name: agent
          image: agentfs:ci
          command: $2
          volumeMounts: [{ name: copy, mountPath: /copy }]
      volumes:
        - { name: copy, hostPath: { path: $3, type: Directory } }
EOF
  kubectl -n disk-driver rollout status "daemonset/$1" --timeout=60s
}
agent copies-all '[sleep, infinity]' /var/lib/kubelet
# The kernel takes a mount out of every table once its directory is removed, as
# the kubelet does: an open file still holds the disk.
agent reads-disk '[sh, -c, "exec tail -f /copy/disk.test.agentfs/*/globalmount/agentfs.open"]' \
  /var/lib/kubelet/plugins/kubernetes.io/csi
drain "$NODE_B" >"$W/drain" 2>&1 &
DRAIN=$!
JOBS+=($DRAIN)
names() { claim_event DiskStillInUse | grep "$1 (pid "; }
still_there() {
  kill -0 $DRAIN 2>/dev/null || fail "the drain ended with the disk still in use: $(cat "$W/drain")"
  [ -n "$(helper_on "$NODE_B")" ] || fail "$NODE_B's helper left while its disk was in use"
  pass "$NODE_B still has the disk"
}
until_ok 60 "an event on the claim names the agent that has the view" names sleep
still_there
kubectl -n disk-driver delete daemonset copies-all --wait
until_ok 90 "an event on the claim names the agent that has the disk" names tail
still_there
assert_eq 0 "$(shared "tail -n 5 events | grep -c '$NODE_A stage '" || true)" "$NODE_A is not given the disk"
kubectl -n disk-driver delete daemonset reads-disk --wait
wait $DRAIN || fail "the drain failed: $(tail -n 5 "$W/drain")"
pass "both agents gone, the drain exits 0"
until_ok 120 "the pod runs on $NODE_A" running_pod_on "$NODE_A"
follow "$NODE_A"
nothing_lost "$NODE_A"
no_violation
kubectl uncordon "$NODE_B"

step "(d) the volume's host is killed"
POD=$(running_pod_on "$NODE_A")
STAGED=$(calls "$NODE_A stage")
UNSTAGED=$(calls "$NODE_A unstage")
docker exec "$NODE_A" pkill -KILL -f 'agentfs .*host' || fail "no host runs on $NODE_A"
until_ok 120 "the disk is unmounted" called_since "$NODE_A unstage" "$UNSTAGED"
until_ok 60 "and mounted afresh" called_since "$NODE_A stage" "$STAGED"
printed=$(wc -l <"$W/printed.$POD")
writes_on() { [ "$(wc -l <"$W/printed.$POD")" -gt $((printed + 5)) ]; }
until_ok 90 "the same pod writes on" writes_on
assert_eq "$POD" "$(running_pod_on "$NODE_A")" "and was never replaced"
small_read_ahead_on "$NODE_A"
nothing_lost "$NODE_A"
no_violation

AT=$NODE_A
AWAY=$NODE_B
MOUNTS=4 # A, B, A and, after the host was killed, A again.
if [ -n "$SILENT_REMOTES" ]; then
  step "(d) killed again while it waits for a silent remote, then drained"
  # The calls to the silent remotes on A, by process id.
  asking() { docker exec "$NODE_A" pgrep -f "remote-http.*$SILENT"; }
  left() { docker exec "$NODE_A" sh -c "for p in $1; do [ ! -d /proc/\$p ] || exit 1; done"; }
  kill_host() { docker exec "$NODE_A" pkill -KILL -f 'agentfs .*host'; }
  history_seen() { [ -n "$(history_on "$NODE_A")" ]; }
  fresh() { called_since "$NODE_A stage" "$STAGED"; }
  # A start asks its patch remote first and serves only then: the host of a
  # fresh mount is killed at its first call.
  STAGED=$(calls "$NODE_A stage")
  kill_host || fail "no host runs on $NODE_A"
  until_ok 120 "the disk is mounted afresh" fresh
  until_ok 60 "its new host asks a silent remote" asking
  CALLS=$(asking | tr '\n' ' ')
  printed=$(wc -l <"$W/printed.$POD")
  STAGED=$(calls "$NODE_A stage")
  kill_host || fail "no host runs on $NODE_A"
  assert_eq "$printed" "$(wc -l <"$W/printed.$POD")" "it was killed before it served"
  [ -n "$CALLS" ] || fail "its call to the silent remote was not seen"
  # Well inside the 30 s after which git gives such a connection up itself.
  until_ok 5 "none of its calls outlives it" left "$CALLS"
  until_ok 120 "the disk is mounted afresh once more" fresh
  until_ok 90 "the disk is in the pod again" history_seen
  disk=$(dirname "$(dirname "$(history_on "$NODE_A")")")
  if on "$NODE_A" grep -rlF "$SILENT_LOGIN" "$disk"; then fail "a login is on the disk"; fi
  on "$NODE_A" sh -c "grep -rlF '$SILENT_LOGIN' $VOLUMES/$ID/logins" >/dev/null ||
    fail "no login copy is on $NODE_A"
  pass "the login is on the node, never on the disk"
  began=$SECONDS
  drain "$NODE_A" >"$W/drain" 2>&1 || fail "the drain failed: $(tail -n 5 "$W/drain")"
  took=$((SECONDS - began))
  [ $took -le $MOVE_LIMIT ] || fail "the drain took $took s"
  pass "the drain exits 0 after $took s"
  until_ok $MOVE_LIMIT "the pod runs on $NODE_B" running_pod_on "$NODE_B"
  follow "$NODE_B"
  nothing_lost "$NODE_B"
  on "$NODE_A" test ! -e "$VOLUMES/$ID" || fail "$NODE_A keeps the volume's logins"
  pass "$NODE_A keeps no login of the volume"
  no_violation
  kubectl uncordon "$NODE_A"
  AT=$NODE_B
  AWAY=$NODE_A
  MOUNTS=7 # And A twice more, then B.
fi

step "(e) what the driver's own accounts are refused"
kubectl config view --raw --minify >"$W/kubeconfig"
as_user() { # user node pod: a kubeconfig that acts as that account's pod
  python3 - "$W/kubeconfig" "$@" <<'EOF'
import json, subprocess, sys
source, user, node = sys.argv[1:]
config = json.loads(subprocess.check_output(
    ["kubectl", "--kubeconfig", source, "config", "view", "--raw", "-o", "json"]))
config["users"][0]["user"].update({
    "as": f"system:serviceaccount:agentfs-csi:{user}",
    "as-groups": ["system:serviceaccounts", "system:serviceaccounts:agentfs-csi", "system:authenticated"],
    "as-user-extra": {"authentication.kubernetes.io/node-name": [node]},
})
print(json.dumps(config))
EOF
}
as_user agentfs-csi-node "$AT" >"$W/own"
as_user agentfs-csi-node "$AWAY" >"$W/other"
as_user agentfs-csi-attacher "$AWAY" >"$W/controller"
refused() { # message words command...
  local message=$1 words=$2 said
  shift 2
  if said=$("$@" 2>&1); then fail "allowed: $message"; fi
  grep -qi -- "$words" <<<"$said" || fail "$message: refused in other words: $said"
  pass "refused: $message"
}
HELPER=$(kh get pods -l agentfs.mcurcio.github.io/helper=true -o jsonpath='{.items[0].metadata.name}')
POLICY='ValidatingAdmissionPolicy'
refused "another node's plugin deletes the helper" "$POLICY" \
  kubectl --kubeconfig "$W/other" -n "$DISKS" delete pod "$HELPER" --dry-run=server
kh get pod "$HELPER" -o json |
  python3 -c "import json,sys; pod=json.load(sys.stdin); pod['metadata']['finalizers'].remove('$IN_USE'); print(json.dumps(pod))" >"$W/lifted.json"
refused "another node's plugin says that the disk is free" "$POLICY" \
  kubectl --kubeconfig "$W/other" replace -f "$W/lifted.json" --dry-run=server
kubectl --kubeconfig "$W/own" replace -f "$W/lifted.json" --dry-run=server >/dev/null ||
  fail "the disk's own node cannot say that it is free"
pass "the disk's own node may"
refused "a plugin deletes a made disk's claim" "$POLICY" \
  kubectl --kubeconfig "$W/own" -n "$DISKS" delete pvc "$DISK_CLAIM" --dry-run=server
refused "the controller makes a pod" 'cannot create resource "pods"' \
  kubectl --kubeconfig "$W/controller" -n "$DISKS" run root --image=agentfs:ci --dry-run=server
refused "anyone makes a privileged pod beside the helpers" 'violates PodSecurity' \
  kh run root --image=agentfs:ci --privileged --dry-run=server

step "(f) the claim is deleted: the disk is kept"
ka delete deployment app --wait --timeout=120s
ka delete pvc data --wait --timeout=120s
pv_gone() { ! kubectl get pv "$PV"; }
until_ok 120 "the volume's PV is gone" pv_gone
until_ok 120 "no node has the disk" no_helper_on "$AT"
assert_eq Bound "$(kh get pvc "$DISK_CLAIM" -o jsonpath='{.status.phase}')" "the disk's claim is kept"
shared "test -s $DISK_PV.img" || fail "the disk is gone"
assert_eq 0 "$(shared "grep -c ' delete ' events" || true)" "nothing asked for the disk's deletion"
nothing_mounted_on "$AT" || fail "a disk is still mounted on $AT"
no_violation

sort -u "$W/helpers" | grep -v '^ ' >"$W/helpers.each" || true
assert_eq "$MOUNTS" "$(wc -l <"$W/helpers.each")" "one helper pod for each time the disk was mounted"

step "(g) a new claim's first pod keeps off a node that cannot make its disk"
# $AWAY looks like a node on a release from before such volumes: no label. The
# pod prefers it, so only the class's allowedTopologies keep it away.
kubectl uncordon "$NODE_A"
kubectl uncordon "$NODE_B"
kubectl label node "$AWAY" topology.agentfs.mcurcio.github.io/disk-
kubectl apply -f - <<EOF
apiVersion: v1
kind: PersistentVolumeClaim
metadata: { name: second, namespace: $APPS }
spec:
  storageClassName: agentfs-disk
  accessModes: [ReadWriteOncePod]
  resources: { requests: { storage: 256Mi } }
---
apiVersion: v1
kind: Pod
metadata: { name: second, namespace: $APPS, labels: { app: app } }
spec:
  automountServiceAccountToken: false
  terminationGracePeriodSeconds: 1
  affinity:
    nodeAffinity:
      preferredDuringSchedulingIgnoredDuringExecution:
        - weight: 100
          preference:
            matchExpressions:
              - { key: kubernetes.io/hostname, operator: In, values: ["$AWAY"] }
  securityContext:
    runAsNonRoot: true
    runAsUser: 10000
    seccompProfile: { type: RuntimeDefault }
  containers:
    - name: app
      image: agentfs:ci
      imagePullPolicy: IfNotPresent
      command: [sleep, infinity]
      securityContext:
        allowPrivilegeEscalation: false
        capabilities: { drop: [ALL] }
      volumeMounts:
        - { name: data, mountPath: /data, mountPropagation: HostToContainer }
  volumes:
    - { name: data, persistentVolumeClaim: { claimName: second } }
EOF
second_ready() { ka wait pod/second --for=condition=Ready --timeout=1s; }
until_ok 180 "the pod runs" second_ready
assert_eq "$AT" "$(ka get pod second -o jsonpath='{.spec.nodeName}')" \
  "on the node that can make its disk, not the one it prefers"
no_violation

step "e2e-csi-disk passed"
