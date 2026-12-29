# Sourced by the tests of a volume on a disk of its own, ci/e2e-csi-disk.sh and
# ci/e2e-csi-disk-faults.sh, after ci/lib.sh and ci/tree-git-test-lib.sh: the
# two-worker cluster, the test disk driver (ci/disk-driver), the pod that
# appends, fsyncs and then prints a line, and what is asked of them. Run with
# `diagnose` as its argument, such a test prints the cluster's state and ends.
# shellcheck shell=bash

KIND_CLUSTER=${KIND_CLUSTER:-agentfs-disk}
NODE_A=$KIND_CLUSTER-worker
NODE_B=$KIND_CLUSTER-worker2
DNS=agentfs-csi
DISKS=agentfs-disks
APPS=agentfs-csi-e2e-disk
IN_USE=agentfs.mcurcio.github.io/disk-in-use
SHARED=/var/lib/test-disks
VOLUMES=/var/lib/agentfs-csi/volumes
FAULTS=${FAULTS:-}
TOLERATIONS=${TOLERATIONS:-[]}

kd() { kubectl -n "$DNS" "$@"; }
kh() { kubectl -n "$DISKS" "$@"; }
ka() { kubectl -n "$APPS" "$@"; }
# The disks' directory, which every node has, on the one no test takes down.
shared() { docker exec "$KIND_CLUSTER-control-plane" sh -c "cd $SHARED && $1"; }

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
    docker exec "$node" sh -c 'grep -E "/dev/(loop|mapper)" /proc/1/mountinfo; journalctl -u kubelet --no-pager | grep -iE "disk|unmount" | tail -n 30'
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
  seen=$(shared 'cat violations 2>/dev/null; true') || fail "the test driver's violations could not be read"
  [ -z "$seen" ] || fail "a disk was in use twice: $seen"
  pass "no disk was ever in use twice"
}
calls() { shared "grep -c ' $1 ' events" || true; } # "<node> <call>"
called_since() { [ "$(calls "$1")" -gt "$2" ]; }
helper_on() { # node: its uid
  kh get pods -l agentfs.mcurcio.github.io/helper=true --field-selector "spec.nodeName=$1" \
    -o jsonpath='{.items[*].metadata.uid}'
}
# This and the next are false, too, when the question gets no answer.
no_helper_on() {
  local uids
  uids=$(helper_on "$1") && [ -z "$uids" ]
}
# A disk's filesystem is on its loop device or, with $FAULTS, on one over it.
nothing_mounted_on() {
  local mounts
  mounts=$(docker exec "$1" cat /proc/1/mountinfo) && ! grep -qE ' /dev/(loop|mapper/agentfs-test)' <<<"$mounts"
}
claim_event() { # reason: its message
  ka get events --field-selector "involvedObject.name=data,reason=$1" -o jsonpath='{.items[*].message}'
}
history_on() { # node: the volume's git directory, on its disk
  on "$1" sh -c 'for d in /var/lib/kubelet/pods/*/volumes/kubernetes.io~csi/*/mount; do
    find "$d" -maxdepth 4 -name history.git 2>/dev/null; done' | sed -n 1p
}
# git fsck on the volume's history on <node>, the pod there writing nothing
# meanwhile: each save may have packs rolled up and the old ones deleted, which
# fsck reads for longer than that.
history_is_sound() { # node
  local pod git last
  pod=$(running_pod_on "$1") || fail "no app pod runs on $1"
  git=$(history_on "$1")
  [ -n "$git" ] || fail "no history on the disk on $1"
  ka exec "$pod" -- touch /dev/shm/pause
  sleep 1
  last=$(ka exec "$pod" -- tail -n 1 /data/log)
  [ -n "$last" ] || fail "the pod on $1 has written nothing"
  history_has() {
    on "$1" git --git-dir "$2" show "root:files/$(tree_git_fanned log)" >"$W/recorded" && grep -qxF "$3" "$W/recorded"
  }
  until_ok 60 "the history on $1 has the pod's last line" history_has "$1" "$git" "$last"
  history_rests() {
    local before
    before=$(on "$1" ls "$2/objects/pack") || return 1
    sleep 3
    ! docker exec "$1" pgrep -f 'git .*(pack-objects|multi-pack-index|commit-graph)' &&
      [ "$before" = "$(on "$1" ls "$2/objects/pack")" ]
  }
  until_ok 60 "and nothing works on it" history_rests "$1" "$git"
  on "$1" git --git-dir "$git" fsck --full --strict >"$W/fsck" 2>&1 ||
    fail "git fsck: $(grep -v '^dangling' "$W/fsck" | sed -n '1,10p')"
  pass "git fsck passes on it"
  ka exec "$pod" -- rm /dev/shm/pause
}
# The driver gives every disk it attaches 4096 KiB.
small_read_ahead_on() { # node
  assert_eq 128 "$(on "$1" sh -c 'cat "/sys/dev/block/$(awk "/kubernetes.io~csi/ && / \/dev\/(loop|mapper\/agentfs-test)/ { print \$3; exit }" /proc/self/mountinfo)/queue/read_ahead_kb"')" \
    "the disk's read-ahead on $1 is 128 KiB"
  plugin_said "$1" "read-ahead is 128 KiB now, 4096 KiB before" || fail "the plugin did not say so"
}
drain() { kubectl drain "$1" --ignore-daemonsets --delete-emptydir-data --timeout=240s; }

# The driver's manifest, its sidecars the chart's own. With $FAULTS its nodes
# put a device a test can break under each disk's filesystem.
apply_disk_driver() {
  shared 'rm -f events violations pause-* storage-down'
  helm template agentfs-csi charts/agentfs-csi >"$W/chart.yaml"
  cp ci/disk-driver/driver.yaml "$W/driver.yaml"
  for sidecar in csi-provisioner csi-attacher csi-node-driver-registrar; do
    image=$(grep -oE "registry.k8s.io/sig-storage/$sidecar:[^\" ]+" "$W/chart.yaml" | sed -n 1p)
    [ -n "$image" ] || fail "the chart names no $sidecar"
    sed -i "s|registry.k8s.io/sig-storage/$sidecar:pinned|$image|" "$W/driver.yaml"
  done
  if [ -n "$FAULTS" ]; then sed -i 's/args: \[node, /&--faults, /' "$W/driver.yaml"; fi
  kubectl apply -f "$W/driver.yaml"
}
# The chart's values, one class of volumes on the test driver's disks, and its
# namespace.
agentfs_values() {
  cat >"$W/values.yaml" <<'EOF'
image: { repository: agentfs, tag: ci }
disks: { enabled: true }
storageClasses:
  - name: agentfs-disk
    parameters:
      baseStorageClass: test-disk
EOF
  kubectl apply -f deploy/csi/namespace.yaml
}
disk_driver_runs() {
  kubectl -n disk-driver rollout status deployment/controller --timeout=120s
  kubectl -n disk-driver rollout status daemonset/node --timeout=120s
}

# The namespace, the claim and the Deployment whose pod writes; $TOLERATIONS
# are the pod's, a YAML list.
apply_app() {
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
      tolerations: $TOLERATIONS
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
                [ ! -e /dev/shm/pause ] || { sleep 0.1; continue; }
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
}
