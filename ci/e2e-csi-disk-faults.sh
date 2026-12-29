#!/usr/bin/env bash
# What a volume on a disk of its own does when its storage or its node fails
# (docs/csi.md "Volumes on a disk of their own", docs/runbooks/disk-volumes.md),
# with no remote, on the cluster and the test disk driver of ci/e2e-csi-disk.sh.
# The driver puts a device-mapper device under each node's filesystem, so the
# storage can stop answering one node. The pod appends a line, fsyncs it and
# only then prints it: a printed line must never be missing again. Each letter
# is a step:
#
#   a. the pod runs on worker A;
#   b. the storage hangs for 40 s, then answers: the same pod writes on, its
#      disk mounted as it was;
#   c. the storage fails every read and write, and no disk can be mounted, for
#      60 s: the volume's host exits by itself and an event says so. Once the
#      storage answers, the same pod writes on from the disk mounted afresh;
#   d. A's kubelet is stopped while its pod goes on writing, and someone deletes
#      the pod by force. Six minutes later Kubernetes detaches the pod's volume
#      by force, and an event on the claim names A and the taint. The disk
#      under it stays A's then, and for longer than another six minutes, after
#      which Kubernetes would detach that by force too;
#   e. A loses its power: nothing its kernel still held reaches the disk, and
#      the node is killed. Tainted out of service, it gives the disk up: the
#      pod runs on B with every printed line, A's last ones among them, and
#      git fsck passes on the history;
#   f. the taint is taken off and A started again: it has no disk mounted, and
#      a drain of B brings the pod back to it;
#   throughout, no disk is ever in use twice.
#
# Not here: a node whose whole network is cut: A's plugin still reaches the API
# server in d. And a storage server that loses its own power while a node goes on
# writing. What it had acknowledged and not yet flushed is then gone, and the
# node's kernel does not know.
#
# Needs what ci/e2e-csi-disk.sh needs, and sudo and dmsetup on the machine the
# cluster's nodes run on.
#
#   ci/e2e-csi-disk-faults.sh     # ci/e2e-csi-disk-faults.sh diagnose after a failure

FAULTS=1
TOLERATIONS='[{ operator: Exists, effect: NoExecute, tolerationSeconds: 5 }]'

. "$(dirname "$0")/lib.sh"
. "$(dirname "$0")/tree-git-test-lib.sh"
. "$(dirname "$0")/disk-test-lib.sh"

HANGS=40
FAILS=60
# Kubernetes detaches a silent node's volume by force after 360 s.
FORCED=360
TAINT=node.kubernetes.io/out-of-service

lines() { wc -l <"$W/printed.$POD"; }
writes_on() { [ "$(lines)" -gt $((printed + 5)) ]; }
# The device under the disk's filesystem on <node>, and its size.
device_on() { echo "agentfs-test-$1-$DISK_PV"; }
as_root() { sudo bash -c '. ci/lib.sh; "$@"' lib.sh "$@"; }
storage_answers() { as_root dm_resume "$(device_on "$1")"; } # node
storage_hangs() { as_root dm_suspend "$(device_on "$1")"; }
storage_fails() { as_root dm_table "$(device_on "$1")" "0 $SECTORS error"; }
ready() { # node True|False|Unknown
  [ "$(kubectl get node "$1" -o jsonpath='{.status.conditions[?(@.type=="Ready")].status}')" = "$2" ]
}
not_ready() { ! ready "$1" True; }
# What the first pod printed, from A's own disk: complete lines only.
printed_on_a() {
  local log=$W/pod-log
  rm -rf "$log"
  docker cp "$NODE_A:/var/log/pods/${APPS}_${POD}_$POD_UID/app" "$log" >/dev/null
  cat "$log"/*.log | sed -n 's/^[^ ]* stdout F //p' >"$W/printed.$POD"
}
step "the test driver, and agentfs with disks of their own"
apply_disk_driver
agentfs_values
helm install agentfs-csi charts/agentfs-csi --namespace "$DNS" -f "$W/values.yaml" --wait --timeout 4m
disk_driver_runs

step "(a) a pod on $NODE_A, its volume on a disk"
kubectl cordon "$NODE_B"
apply_app
until_ok 180 "the pod runs on $NODE_A" running_pod_on "$NODE_A"
kubectl uncordon "$NODE_B"
POD=$(running_pod_on "$NODE_A")
POD_UID=$(ka get pod "$POD" -o jsonpath='{.metadata.uid}')
follow "$NODE_A"
printed=0
until_ok 30 "it writes" writes_on
PV=$(ka get pvc data -o jsonpath='{.spec.volumeName}')
ID=$(kubectl get pv "$PV" -o jsonpath='{.spec.csi.volumeHandle}')
DISK_PV=$(kh get pvc "agentfs-disk-$ID" -o jsonpath='{.spec.volumeName}')
SECTORS=$(sudo dmsetup table "$(device_on "$NODE_A")" | awk '{ print $2 }')
[ -n "$SECTORS" ] || fail "no device a test can break is under the disk"
STAGED=$(calls "$NODE_A stage")

step "(b) the storage hangs for $HANGS s"
# A device left hanging would hold whoever cleans up.
on_exit 'kill "${JOBS[@]}" 2>/dev/null || true; storage_answers "$NODE_A" 2>/dev/null || true'
storage_hangs "$NODE_A"
sleep 5
printed=$(lines)
sleep $((HANGS - 5))
assert_eq "$printed" "$(lines)" "no line is called durable meanwhile"
storage_answers "$NODE_A"
until_ok 60 "the same pod writes on" writes_on
assert_eq "$POD" "$(running_pod_on "$NODE_A")" "it was never replaced"
assert_eq "$STAGED" "$(calls "$NODE_A stage")" "its disk was never mounted afresh"
nothing_lost "$NODE_A"

step "(c) the storage fails for $FAILS s"
shared 'touch storage-down'
storage_fails "$NODE_A"
ended_badly() { claim_event VolumeEndedBadly | grep .; }
until_ok "$FAILS" "the host exits by itself, and an event on the claim says so" ended_badly
sleep "$FAILS"
printed=$(lines)
STAGED=$(calls "$NODE_A stage")
shared 'rm storage-down'
until_ok 300 "the storage back, the same pod writes on" writes_on
[ "$(calls "$NODE_A stage")" -gt "$STAGED" ] || fail "its disk was not mounted afresh"
assert_eq "$POD" "$(running_pod_on "$NODE_A")" "it was never replaced"
nothing_lost "$NODE_A"
history_is_sound "$NODE_A"
no_violation

step "(d) $NODE_A is cut off and goes on writing"
docker exec "$NODE_A" systemctl stop kubelet
kill "${JOBS[@]}" 2>/dev/null || true # its output is read on the node from here on
until_ok 180 "$NODE_A is not Ready" not_ready "$NODE_A"
ka delete pod "$POD" --force --grace-period=0
names_a() { claim_event DiskNotFree | grep -F "$NODE_A" | grep -F "$TAINT"; }
until_ok $((FORCED + 120)) "an event on the claim names $NODE_A and the taint" names_a
hold_on_a() {
  kh get pods -l agentfs.mcurcio.github.io/helper=true --field-selector "spec.nodeName=$NODE_A" \
    -o jsonpath='{.items[*].metadata.finalizers}' | grep -F "$IN_USE" >/dev/null
}
told=$SECONDS
while [ $((SECONDS - told)) -lt $((FORCED + 40)) ]; do
  hold_on_a || fail "$NODE_A's helper no longer says that the disk is in use"
  no_helper_on "$NODE_B" || fail "$NODE_B has a helper"
  [ "$(calls "detach-from-$NODE_A")" = 0 ] || fail "the disk was detached from $NODE_A"
  [ "$(calls "$NODE_B stage")" = 0 ] || fail "$NODE_B was given the disk"
  sleep 20
done
pass "for $((SECONDS - told)) s more the disk stays $NODE_A's"
printed_on_a
printed=$(lines)
sleep 5
printed_on_a
writes_on || fail "the pod on $NODE_A no longer writes: it was not a node cut off"
pass "$NODE_A's pod still writes"
no_violation

step "(e) $NODE_A loses its power"
loops_of_disk() { sudo losetup --noheadings --output NAME -j "/var/tmp/agentfs-test-disks/$DISK_PV.img"; }
[ -n "$(loops_of_disk)" ] || fail "no kernel has the disk before the power goes"
storage_fails "$NODE_A"
docker kill "$NODE_A"
printed_on_a
echo "its pod's last line: $(tail -n 1 "$W/printed.$POD")"
no_disk_held() {
  local held
  held=$(loops_of_disk) && [ -z "$held" ]
}
until_ok 60 "$NODE_A's kernel has let everything go" no_disk_held
assert_eq 0 "$(calls "$NODE_B stage")" "$NODE_B still waits"
kubectl taint node "$NODE_A" "$TAINT=nodeshutdown:NoExecute"
until_ok 300 "the pod runs on $NODE_B" running_pod_on "$NODE_B"
nothing_lost "$NODE_B"
follow "$NODE_B"
history_is_sound "$NODE_B"
no_violation

step "(f) $NODE_A comes back"
kubectl taint node "$NODE_A" "$TAINT-"
docker start "$NODE_A"
until_ok 180 "$NODE_A is Ready" ready "$NODE_A" True
until_ok 180 "the node plugin runs there again" on "$NODE_A" true
nothing_mounted_on "$NODE_A" || fail "$NODE_A has a disk mounted"
no_helper_on "$NODE_A" || fail "$NODE_A has a helper"
drain "$NODE_B" >"$W/drain" 2>&1 || fail "the drain failed: $(tail -n 5 "$W/drain")"
until_ok 180 "a drain of $NODE_B brings the pod back" running_pod_on "$NODE_A"
follow "$NODE_A"
nothing_lost "$NODE_A"
no_violation

step "e2e-csi-disk-faults passed"
