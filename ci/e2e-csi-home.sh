#!/usr/bin/env bash
# End-to-end test of a remote-backed volume (docs/csi.md "Remote-backed
# volumes") on a two-worker kind cluster: its home is the runner's git
# server (ci/git-http-server.sh), and its one pod moves from worker A to
# worker B through a drain. The driver comes from charts/agentfs-csi in
# this tree with two remotes on that server: `origin`, the class's home,
# and `mirror`, the class's one mirror. The claim sets its own rules by
# annotation: `*.log` is not recorded; its SQLite databases are database
# groups (the default). Each line is one assertion:
#
#   a. CreateVolume makes the volume on its home: the PV names the driver,
#      carries the volume's id and pins no node (it selects the plugin's
#      topology key), and its handle is the id of its identity, whose
#      home is origin; the server holds the volume's prefix; the pod on A
#      sees an agentfs mount; the PV's context holds the claim's
#      annotation and the class's mirror; the claim's rules are edited (a
#      new exclude line, and `-agentfs` on cache.bin, already recorded),
#      and the running pod's volume goes on recording by the old ones;
#      The mirror's object gives the claim a files branch
#      (docs/branches.md): it shows the pod's file, and a merge there is live
#      in the running pod;
#   b. the pod on A writes files, a log and a SQLite database; a plain drain of A
#      (every pod on it evicted, a controller pod there included, which the
#      controller's disruption budget allows one at a time) waits until the
#      home holds every recorded change. The home is cut
#      off from the cluster first (its EndpointSlice deleted): while A
#      cannot push, the drain waits, A's cache is serving with its stage
#      pending or leaving (whichever the timing gives), the replacement pod
#      is scheduled on B and waits on the attach step (a FailedAttachVolume
#      event: the volume is still attached to A), and neither the home's
#      line nor its volume row holds a release. Once the home is back, the
#      kubelet's next unpublish moves A's cache to leaving, its release
#      lands and the drain ends; the
#      server's root has every file but the log, the database as a group
#      point, and so does the mirror's root; A holds no directory of the volume,
#      and A keeps its cache, settled (docs/csi.md "Remote-backed
#      volumes", a planned move);
#   c. the pod's replacement on B reads the files, not the log (untracked,
#      it was never on the home), and the database passes integrity_check;
#      B's start took the claim's edited rules: cache.bin left the home's
#      root and reads as before, and a new *.tmp is not recorded; the volume is attached to B alone (a
#      VolumeAttachment: none exists without the attach step); B's start
#      came after A's last push: its VolumeStaged descends from A's
#      VolumeReleased on the home's volume row, the home's line is a stage
#      held by B's pod, whose take followed A's pod's release, B's cache is
#      serving by its phase record and holds the whole history (no shallow
#      file); its save
#      reaches the server on one line whose saves carry both nodes
#      (Agentfs-Node), with nothing diverged or fenced;
#      A commit put on the files branch while the home was cut off is live in
#      the pod on B, whose own save reaches the branch;
#   d. the host on B killed with SIGKILL is started again on B's cache: the
#      pod still reads and writes, the cache is not laid out again, the
#      home's line still names B's pod and its volume row one VolumeStaged
#      for the pod; then the claim's rules are edited again and the pod is
#      deleted while A is cordoned: the new pod on B is served the cache kept
#      there, by the new rules;
#   e. a fork claim of the volume, provisioned on A, which holds only its
#      settled cache, is refused: forks of remote-backed volumes are not
#      built;
#   f. the claim deleted: once its pod has left, the PV goes, no node holds
#      a directory of the volume, a plugin logs that it kept the volume on
#      its home, each node's eviction watch evicts its settled cache (none
#      is left on either node), and the server still holds the volume's
#      prefix.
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
NODE_STATE=/var/lib/agentfs-csi/node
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
  kubectl get volumeattachment -o wide
  kubectl -n agentfs-csi logs deployment/agentfs-csi-controller --all-containers --tail=200
  kubectl get pv,storageclass -o wide
  kubectl get pv -o yaml
  ka get pvc,pods -o wide
  ka describe pvc
  ka describe pods
  ka get events --sort-by=.lastTimestamp | tail -n 60
  kd get events --sort-by=.lastTimestamp | tail -n 40
  for pod in $(kd get pods -o name); do
    for c in agentfs-csi agentfs-csi-hosts csi-provisioner; do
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

: "${GIT_SERVER_REPOS:?start ci/git-http-server.sh first}" "${GIT_SERVER_HTPASSWD:?}" "${GIT_SERVER_DIR:?}"
REMOTE=$GIT_SERVER_REPOS/history.git
MIRROR=$GIT_SERVER_REPOS/mirror.git
W=$(mktemp -d "${RUNNER_TEMP:-/tmp}/e2e-home.XXXXXX")

plugin_on() { # node
  kd get pod -l "$PLUGIN_LABEL" --field-selector "spec.nodeName=$1" -o go-template \
    --template '{{range .items}}{{if not .metadata.deletionTimestamp}}{{.metadata.name}}{{"\n"}}{{end}}{{end}}' |
    sed -n 1p
}
# The node's agentfs-csi logs: the plugin's and the hosts pod's.
plugin_log() { agentfs_node_log "$1"; } # node
plugin_ready() { kd wait --for=condition=Ready "pod/$(plugin_on "$1")" --timeout=5s; }
in_pod() { ka exec "$1" -- sh -c "$2"; }
# git on the home, the runner's server.
rgit() { git --git-dir "$REMOTE" "$@"; }
# git on the class's mirror, on the same server.
mgit() { git --git-dir "$MIRROR" "$@"; }
# The claim's files branch: `main` of the mirror, folder `config`.
CLONE=$W/person
person() { git -C "$CLONE" -c user.name=person -c user.email=person@example.com "$@"; }
branch_shows() { [ "$(mgit show "main:config/$1" 2>/dev/null)" = "$2" ]; } # path content
pod_reads() { [ "$(in_pod "$1" "cat /data/$2")" = "$3" ]; } # pod path content
# One commit by someone else, `sed <script>` on the branch's app.conf, made
# again on the newest tip when a publish came first.
person_edits() { # script message
  local try
  for try in 1 2 3 4 5; do
    person fetch -q "$MIRROR" main && person checkout -q -B main FETCH_HEAD
    sed -i "$1" "$CLONE/config/app.conf"
    person commit -qam "$2"
    person push -q "$MIRROR" main && return 0
    echo "push $try of '$2' came second; again"
  done
  fail "could not push '$2' to the files branch"
}
# Where <path>'s bytes are in a tree commit (docs/trees.md).
file_rev() { echo "$ROOT:files/$(tree_git_fanned "$1")"; }
home_file_is() { [ "$(rgit show "$(file_rev "$1")" 2>/dev/null)" = "$2" ]; } # path content
mirror_file_is() { [ "$(mgit show "$(file_rev "$1")" 2>/dev/null)" = "$2" ]; } # path content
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

# The home's address in the cluster: the runner's git server, through the
# kind network's gateway. Deleting it cuts the home off.
home_endpoints() {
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
}

step "git server, cluster and driver"
rm -rf "$REMOTE" "$MIRROR"
git init -q --bare "$REMOTE"
git init -q --bare "$MIRROR"
{ echo "agentfs:$(openssl passwd -apr1 ci-csi-password)"; } >"$GIT_SERVER_HTPASSWD"
GW=$(gateway)
[ -n "$GW" ] || fail "no IPv4 gateway on the kind network"
for node in "$NODE_A" "$NODE_B"; do
  kubectl get node "$node" >/dev/null || fail "no node $node (ci/kind/two-workers.yaml)"
done
kubectl apply -f deploy/csi/namespace.yaml
kubectl apply -f ci/k8s-csi/driver/git-server.yaml
home_endpoints
# The remote `origin`: the home of every volume of the agentfs-home-ci
# class, the runner's git server (git's receive-pack advertises atomic),
# over https: a home never sends a login over http:// (docs/remotes.md).
# The remote `mirror`: the class's mirror, another repository there. Each
# remote's object and grant are charts/agentfs-remote's.
# The mirror shows the claim `data` on its branch main; its interval is 0,
# so a save is published as soon as the home holds it.
git init -q -b main "$CLONE"
echo 'The app and its settings' >"$CLONE/README.md"
person add README.md
person commit -qm 'Start the repository'
person push -q "$MIRROR" main
helm_home_remote() { # name repository [helm args...]
  local name=$1 repo=$2
  shift 2
  helm_remote "$name" "https://git-server.agentfs-csi.svc.cluster.local:8443/git/$repo.git" \
    --set-file files.agentfsCAInfo="$GIT_SERVER_DIR/tls/ca.crt" "$@"
}
helm_home_remote origin history
helm_home_remote mirror mirror --set-string config.agentfsPushInterval=0 \
  --set "filesBranch.claim=$APPS/data" --set filesBranch.branch=main \
  --set filesBranch.folder=config --set filesBranch.check=5s
cat >"$W/values.yaml" <<'EOF'
image:
  repository: agentfs
  tag: ci
storageClasses:
  - name: agentfs-home-ci
    parameters:
      homeRemote: origin
      mirrors: mirror
  - name: agentfs-home-fork-ci
    parameters:
      fork: "true"
EOF
helm install agentfs-csi charts/agentfs-csi --namespace "$DNS" \
  -f "$W/values.yaml" \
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
  annotations:
    agentfs.mcurcio.github.io/exclude: |
      *.log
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
P1_UID=$(ka get pod "$P1" -o jsonpath='{.metadata.uid}')
PV=$(ka get pvc data -o jsonpath='{.spec.volumeName}')
[ -n "$PV" ] || fail "the claim is not bound"
assert_eq "$DRIVER" "$(kubectl get pv "$PV" -o jsonpath='{.spec.csi.driver}')" "the PV names the agentfs driver"
assert_eq "topology.agentfs.mcurcio.github.io/plugin In true" \
  "$(kubectl get pv "$PV" -o jsonpath='{range .spec.nodeAffinity.required.nodeSelectorTerms[*].matchExpressions[*]}{.key} {.operator} {.values[*]}{"\n"}{end}')" \
  "the PV pins no node: it selects any node running the plugin"
assert_eq "remote origin" "$(pv_identity "$PV" .home.kind) $(pv_identity "$PV" .home.remote)" \
  "the PV's identity names its home"
ID=$(pv_identity "$PV" .volume.id)
if [ -z "$ID" ] || [ "$ID" = null ]; then fail "the PV's identity carries no id"; fi
V=$(pv_identity "$PV" .volume.name)
# The CSI handle is the volume's id: every node knows the volume by it.
HANDLE=$(kubectl get pv "$PV" -o jsonpath='{.spec.csi.volumeHandle}')
assert_eq "$ID" "$HANDLE" "the PV's handle is its identity's id"
echo "volume $V ($PV, handle $HANDLE), id $ID, first pod $P1"
ROOT=refs/agentfs/$V/v0/root
rgit rev-parse -q --verify "$ROOT" >/dev/null || fail "the home holds no $ROOT"
pass "the home holds the volume's prefix"
mount_line=$(in_pod "$P1" 'awk '\''$2 == "/data" { print $1, $3 }'\'' /proc/mounts')
assert_contains "$mount_line" agentfs "the pod sees an agentfs mount at /data ($mount_line)"
docker exec "$NODE_A" test -f "$BASE/$HANDLE/csi.json" || fail "no claim record of the volume on A"
assert_eq serving "$(cache_phase "$NODE_A" "$NODE_STATE" "$ID")" "A holds the volume's cache, serving"
assert_eq '*.log
|mirror|origin' \
  "$(kubectl get pv "$PV" -o go-template='{{index .spec.csi.volumeAttributes "exclude"}}|{{index .spec.csi.volumeAttributes "mirrors"}}|{{index .spec.csi.volumeAttributes "patchRemote"}}')" \
  "the PV's context holds the claim's exclude, the class's mirror and its patch remote (the home)"
in_pod "$P1" 'printf cached > /data/cache.bin'
until_ok 180 "the home's root has cache.bin" home_file_is cache.bin cached
ka patch pvc data --type merge -p '{"metadata":{"annotations":{"agentfs.mcurcio.github.io/exclude":"*.log\n*.tmp\n","agentfs.mcurcio.github.io/attributes":"cache.bin -agentfs\n"}}}' ||
  fail "an edit of what the claim records was refused"
in_pod "$P1" 'printf early > /data/before.tmp'
until_ok 180 "the running pod's volume still records by the rules it started with" \
  home_file_is before.tmp early
in_pod "$P1" 'printf "size = 1\n\n\n\ncolor = red\n" >/data/app.conf'
until_ok 180 "the files branch shows the pod's file" branch_shows app.conf $'size = 1\n\n\n\ncolor = red'
person_edits 's/^size = 1$/size = 2/' 'Use the larger size'
until_ok 60 "a commit on the branch is live in the running pod" \
  pod_reads "$P1" app.conf $'size = 2\n\n\n\ncolor = red'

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
in_pod "$P1" 'mkdir -p /data/notes && printf one > /data/notes/a.txt && printf skipped > /data/app.log && printf two > /data/b.txt'
# The home cut off: A cannot land its stage or release its line until it is back.
kd delete endpointslice git-server-runner
# A plain drain of the whole node, nothing cordoned but A: no wait for a
# push, the drain itself waits. It evicts every pod on A, a controller pod
# (csi-attacher) there included: the other replica, on B by the
# controller's anti-affinity, holds or takes the attacher's lease.
CONTROLLER_LABEL=app.kubernetes.io/name=agentfs-csi-controller
controllers_on() { # node
  kd get pod -l "$CONTROLLER_LABEL" --field-selector "spec.nodeName=$1" -o name | wc -l
}
echo "controller pods on A before the drain: $(controllers_on "$NODE_A")"
kubectl drain "$NODE_A" --ignore-daemonsets --delete-emptydir-data \
  --timeout=600s >"$W/drain.log" 2>&1 &
DRAIN=$!
# The first pod's phase turns terminal before its volume leaves A: the
# scheduler then puts its replacement on B, whose attach waits for A.
new_pod_on_b() {
  local pod node
  read -r pod node <<<"$(app_pod)"
  [ "$node" = "$NODE_B" ] && [ "$pod" != "$P1" ]
}
until_ok 180 "the replacement pod is scheduled on B while A's leaving waits" new_pod_on_b
read -r P2 _ <<<"$(app_pod)"
multi_attach() {
  ka get events --field-selector "involvedObject.name=$P2,reason=FailedAttachVolume" \
    -o jsonpath='{range .items[*]}{.message}{"\n"}{end}' | grep -E "Multi-Attach error|already exclusively attached"
}
until_ok 120 "the replacement waits on the attach step: the volume is still attached to A" multi_attach
sleep 20
kill -0 "$DRAIN" 2>/dev/null || fail "the drain ended while the home was cut off: $(cat "$W/drain.log")"
pass "the drain still waits while the home cannot take A's last push"
# The drain's Unpublish answers ABORTED while the home is cut off: a cache
# whose stage is still pending stays serving (one pending at a time: a
# leaving cache's pending is its release), else it is leaving
# (docs/csi.md). Which one depends on whether the stage landed before the
# cut; either way the line is not released.
held=$(docker exec "$NODE_A" cat "$NODE_STATE/caches/$ID/phase.json" |
  jq -r '.phase.kind + (if .phase.kind == "serving" and .phase.pending != null then " pending" else "" end)')
case "$held" in
"serving pending" | leaving) pass "A's cache holds the volume ($held) while the home is cut off" ;;
*) fail "A's cache is neither serving with a write pending nor leaving: $held" ;;
esac
LINE=refs/agentfs/$V/v0/line
[ "$(line_field "$LINE" Kind)" != release ] || fail "the home's line is released while it is cut off"
pass "the home's line is not released"
person_edits 's/^color = red$/color = blue/' 'Use blue'
assert_eq Pending "$(ka get pod "$P2" -o jsonpath='{.status.phase}')" "the replacement has not started"
assert_eq "" "$(plugin_log "$NODE_B" | grep -F "[host $HANDLE]" || true)" \
  "B has started no host of the volume"
case "$(rgit log -1 --format=%s "refs/agentfs/$V/v0/rows/volume")" in
VolumeReleased*) fail "the home's volume row holds a release while it is cut off" ;;
esac
pass "the home's volume row holds no release yet"
home_endpoints
wait "$DRAIN" || fail "the drain failed: $(cat "$W/drain.log")"
pass "the drain ended once the home was back"
assert_eq 0 "$(controllers_on "$NODE_A")" "the drain left no controller pod on A"
home_file_is notes/a.txt one || fail "the first pod is gone, and the home's root has no notes/a.txt"
home_file_is b.txt two || fail "the first pod is gone, and the home's root has no b.txt"
pass "once the first pod is gone, the home's root has every file it wrote"
if rgit cat-file -e "$(file_rev app.log)" 2>/dev/null; then
  fail "the home's root has app.log: the claim's exclude was not installed"
fi
pass "the home's root has no app.log (the claim's *.log is not recorded)"
tree_git_restore_group rgit "$ROOT" g.db "$W/home-g" || fail "g.db is no group point on the home's root"
assert_eq ok "$(sqlite_integrity "$W/home-g/g.db")" "g.db is a group point on the home's root, sound"
until_ok 180 "the mirror's root has b.txt" mirror_file_is b.txt two
tree_git_restore_group mgit "$ROOT" g.db "$W/mirror-g" || fail "g.db is no group point on the mirror's root"
assert_eq ok "$(sqlite_integrity "$W/mirror-g/g.db")" "g.db is a group point on the mirror's root, sound"
if mgit cat-file -e "$(file_rev app.log)" 2>/dev/null; then
  fail "the mirror's root has app.log"
fi
pass "the mirror's root has no app.log"
docker exec "$NODE_A" test ! -e "$BASE/$HANDLE" || fail "A still holds $BASE/$HANDLE"
pass "A holds no directory of the volume"
assert_eq settled "$(cache_phase "$NODE_A" "$NODE_STATE" "$ID")" \
  "A keeps the volume's cache, settled, while its PV exists"
plugin_log "$NODE_A" | grep -F "tree CacheKept: $V: " || fail "A's host never logged that it kept the cache"
plugin_log "$NODE_A" | grep -F "volume $HANDLE left this node" ||
  fail "A's plugin never logged that the volume left"

step "(c) the pod on B reads it all; its save reaches the home on one line"
until_ok 300 "the app's pod is Ready on B" app_ready_on "$NODE_B"
assert_eq "$P2" "$(app_pod | cut -d' ' -f1)" "the pod on B is the replacement that waited"
attached=$(kubectl get volumeattachment -o jsonpath="{range .items[?(@.spec.source.persistentVolumeName==\"$PV\")]}{.spec.nodeName}={.status.attached}{' '}{end}")
assert_eq "$NODE_B=true" "$(xargs <<<"$attached")" \
  "the volume is attached to B alone (no VolumeAttachment exists without the attach step)"
P2_UID=$(ka get pod "$P2" -o jsonpath='{.metadata.uid}')
ROW=refs/agentfs/$V/v0/rows/volume
# awk reads all of git log's output: an early exit would end git with SIGPIPE.
RELEASED=$(rgit log --format='%H %s' "$ROW" | awk '!found && $2 == "VolumeReleased" { print $1; found = 1 }')
[ -n "$RELEASED" ] || fail "the home's volume row holds no VolumeReleased of A"
STAGED_B=$(rgit log --format='%H|%s|%(trailers:key=Agentfs-Pod-Uid,valueonly,separator=)' "$ROW" |
  awk -F'|' -v uid="$P2_UID" '!found && $2 == "VolumeStaged" && $3 == uid { print $1; found = 1 }')
[ -n "$STAGED_B" ] || fail "the home's volume row holds no VolumeStaged of the pod on B"
rgit merge-base --is-ancestor "$RELEASED" "$STAGED_B" ||
  fail "B's VolumeStaged ($STAGED_B) does not descend from A's VolumeReleased ($RELEASED)"
pass "B's start came after A's last push: its VolumeStaged descends from A's VolumeReleased"
assert_eq "stage $P2_UID held" \
  "$(line_field "$LINE" Kind) $(line_field "$LINE" Hold) $(line_field "$LINE" State)" \
  "the home's line is a stage held by the pod on B"
TAKE_B=$(line_take_of "$LINE" "$P2_UID")
[ -n "$TAKE_B" ] || fail "the home's line holds no take of the pod on B"
BEFORE_B=$(line_field "$TAKE_B" Previous)
assert_eq "release $P1_UID" "$(line_field "$BEFORE_B" Kind) $(line_field "$BEFORE_B" Hold)" \
  "B took the line after A's pod released it"
assert_eq "" "$(line_field "$TAKE_B" From)" "B's take replaced no hold: a planned move"
assert_eq serving "$(cache_phase "$NODE_B" "$NODE_STATE" "$ID")" "B's cache is serving"
docker exec "$NODE_B" test ! -e "$NODE_STATE/caches/$ID/state/history.git/shallow" ||
  fail "B's cache is shallow"
pass "B's cache holds the volume's whole history"
assert_eq one "$(in_pod "$P2" 'cat /data/notes/a.txt')" "the pod on B reads notes/a.txt"
assert_eq two "$(in_pod "$P2" 'cat /data/b.txt')" "the pod on B reads b.txt"
in_pod "$P2" 'test ! -e /data/app.log' ||
  fail "the pod on B sees app.log: an untracked file is never on the home"
pass "app.log is absent on B: untracked, it was never on the home (docs/csi.md)"
ka exec "$P2" -- cat /data/g.db >"$W/g-b.db"
assert_eq "$GDB_SUM" "$(sha256sum <"$W/g-b.db" | cut -d' ' -f1)" "the pod on B reads g.db as A's pod wrote it"
assert_eq ok "$(sqlite_integrity "$W/g-b.db")" "g.db on B passes integrity_check"
plugin_log "$NODE_B" | grep -F "tree CacheLaidOut: $V: at " || fail "B's host never laid the cache out"
pass "B's host laid the cache out from the home"
assert_eq cached "$(in_pod "$P2" 'cat /data/cache.bin')" "the pod on B reads cache.bin, now left out"
assert_eq early "$(in_pod "$P2" 'cat /data/before.tmp')" "the pod on B reads before.tmp: exclude judges new names only"
in_pod "$P2" 'printf late > /data/after.tmp'
in_pod "$P2" 'printf three > /data/c.txt'
until_ok 180 "the home's root has c.txt from B" home_file_is c.txt three
home_file_is before.tmp early || fail "before.tmp left the home's root: an exclude line judges new names only"
for left_out in cache.bin after.tmp; do
  if rgit cat-file -e "$(file_rev "$left_out")" 2>/dev/null; then
    fail "the home's root has $left_out: B's start did not take the claim's edited rules"
  fi
done
pass "B's start took the claim's edited rules: cache.bin left the home's root, and after.tmp was never on it"
plugin_log "$NODE_B" | grep -F "path=cache.bin: marked -agentfs" ||
  fail "B's host never said that cache.bin left history"
until_ok 60 "the commit made while the home was cut off is live on B" \
  pod_reads "$P2" app.conf $'size = 2\n\n\n\ncolor = blue'
until_ok 180 "B's save reaches the files branch" branch_shows c.txt three
branch_shows app.conf $'size = 2\n\n\n\ncolor = blue' || fail "the files branch lost someone's commit"
assert_eq 'The app and its settings' "$(mgit show main:README.md)" "the branch's other files are as they were"
nodes=$(rgit log --format='%(trailers:key=Agentfs-Node,valueonly,separator=)' "$ROOT" | sort -u)
echo "nodes on the home's root: $(tr '\n' ' ' <<<"$nodes")"
grep -qx "$NODE_A" <<<"$nodes" || fail "no save on the home's root carries Agentfs-Node: $NODE_A"
grep -qx "$NODE_B" <<<"$nodes" || fail "no save on the home's root carries Agentfs-Node: $NODE_B"
pass "the home's root is one line whose saves carry both nodes"
diverged=$(rgit for-each-ref --format='%(refname)' "refs/agentfs/$V/v0/diverged/" "refs/agentfs/$V/v0/fenced/")
assert_eq "" "$diverged" "nothing diverged or fenced on the home"

step "(d) B's host killed: started again on its cache, staged once"
staged() {
  rgit log --format='%s|%(trailers:key=Agentfs-Pod-Uid,valueonly,separator=)' \
    "refs/agentfs/$V/v0/rows/volume" | grep -c -x "VolumeStaged|$P2_UID"
}
assert_eq 1 "$(staged)" "the home's volume row names one VolumeStaged for the pod on B"
# The host's pid on B, from /proc (the node image need not have pgrep).
host_pid=$(docker exec "$NODE_B" sh -c 'for p in /proc/[0-9]*; do
  tr "\0" " " <"$p/cmdline" 2>/dev/null | grep -- " host .*--volume-id $1 " >/dev/null && echo "${p#/proc/}"
done; exit 0' sh "$ID" | sed -n 1p)
[ -n "$host_pid" ] || fail "no host of the volume runs on B"
docker exec "$NODE_B" kill -9 "$host_pid"
restarted() { plugin_log "$NODE_B" | grep -F "[host $HANDLE] exited: killed by SIGKILL"; }
until_ok 60 "B's plugin saw its host killed" restarted
until_ok 120 "the pod on B reads notes/a.txt through the restarted host" \
  eval "[ \"\$(in_pod $P2 'cat /data/notes/a.txt')\" = one ]"
in_pod "$P2" 'printf four > /data/d.txt'
until_ok 180 "the home's root has d.txt from the restarted host" home_file_is d.txt four
assert_eq 1 "$(plugin_log "$NODE_B" | grep -c -F "tree CacheLaidOut: $V: at ")" \
  "the restarted host served B's cache: not laid out again"
assert_eq 1 "$(staged)" "the home's volume row still names one VolumeStaged for the pod"
assert_eq "$P2_UID held" "$(line_field "$LINE" Hold) $(line_field "$LINE" State)" \
  "the home's line still names the pod on B: the restart took nothing"

step "(d2) the pod restarted on B takes the rules edited since, on the cache kept there"
in_pod "$P2" 'printf five > /data/old.bak'
until_ok 180 "the home's root has old.bak" home_file_is old.bak five
ka patch pvc data --type merge -p '{"metadata":{"annotations":{"agentfs.mcurcio.github.io/attributes":"cache.bin -agentfs\n*.bak -agentfs\n"}}}' ||
  fail "a second edit of what the claim records was refused"
ka delete pod "$P2" --wait=true --timeout=300s
until_ok 300 "the app's pod is Ready on B again" app_ready_on "$NODE_B"
read -r P3 _ <<<"$(app_pod)"
[ "$P3" != "$P2" ] || fail "the pod on B was not replaced"
plugin_log "$NODE_B" | grep -F "tree CacheReopened: $V: " ||
  fail "B's host did not reopen the cache kept on B"
assert_eq five "$(in_pod "$P3" 'cat /data/old.bak')" "the new pod reads old.bak, now left out"
in_pod "$P3" 'printf six > /data/new.bak && printf six > /data/e.txt'
until_ok 180 "the home's root has e.txt from the new pod" home_file_is e.txt six
for left_out in old.bak new.bak; do
  if rgit cat-file -e "$(file_rev "$left_out")" 2>/dev/null; then
    fail "the home's root has $left_out: the restart on B kept the old rules"
  fi
done
pass "a restart on the same node took the edited rules: old.bak left the home's root, new.bak was never on it"

step "(e) a fork claim of the volume is refused on a node that holds nothing of it"
# A was drained in (b): it takes the fork claim's pod, and B, which holds
# the cache, takes nothing new.
kubectl uncordon "$NODE_A"
kubectl cordon "$NODE_B"
ka apply -f - <<'EOF'
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: fork
spec:
  storageClassName: agentfs-home-fork-ci
  dataSource: { kind: PersistentVolumeClaim, name: data }
  accessModes: [ReadWriteOncePod]
  resources: { requests: { storage: 1Gi } }
---
apiVersion: v1
kind: Pod
metadata:
  name: fork-user
spec:
  automountServiceAccountToken: false
  terminationGracePeriodSeconds: 1
  securityContext:
    runAsNonRoot: true
    runAsUser: 10000
    seccompProfile: { type: RuntimeDefault }
  containers:
    - name: app
      image: agentfs:ci
      imagePullPolicy: Never
      command: [sh, -c, "sleep 3600"]
      securityContext:
        allowPrivilegeEscalation: false
        capabilities: { drop: [ALL] }
      volumeMounts:
        - { name: fork, mountPath: /fork }
  volumes:
    - name: fork
      persistentVolumeClaim: { claimName: fork }
EOF
fork_refused() {
  ka get events --field-selector involvedObject.name=fork,reason=ProvisioningFailed \
    -o jsonpath='{range .items[*]}{.message}{"\n"}{end}' |
    grep -F "forks of remote-backed volumes are not built"
}
until_ok 180 "the fork claim is refused: forks of remote-backed volumes are not built" fork_refused
assert_eq "$NODE_A" "$(ka get pvc fork -o jsonpath='{.metadata.annotations.volume\.kubernetes\.io/selected-node}')" \
  "the fork claim was provisioned on A, which holds nothing of the volume"
docker exec "$NODE_A" test ! -e "$BASE/$HANDLE" || fail "A holds $BASE/$HANDLE"
assert_eq settled "$(cache_phase "$NODE_A" "$NODE_STATE" "$ID")" "A holds only the volume's settled cache"
assert_eq Pending "$(ka get pvc fork -o jsonpath='{.status.phase}')" "the fork claim stays Pending"
ka delete pod fork-user --wait=true --timeout=60s
ka delete pvc fork --wait=true --timeout=60s
kubectl uncordon "$NODE_B"

step "(f) the claim deleted: the volume stays on its home"
ka delete deployment app --wait=true --timeout=60s
gone() { [ -z "$(ka get pods -l app=home-app -o name)" ]; }
until_ok 300 "the app's pod has left (its home holds every recorded change)" gone
ka delete pvc data --wait=true --timeout=120s
pv_gone() { ! kubectl get pv "$PV" >/dev/null 2>&1; }
until_ok 180 "the PV is deleted (DeleteVolume answered OK)" pv_gone
# The volume left its node with its pod, taking its claim record: the node
# that takes the delete holds none, and says it removed nothing. Its home's
# refs and the nodes' directories, checked below, are the proof it is kept.
kept() {
  for node in "$NODE_A" "$NODE_B"; do plugin_log "$node"; done |
    grep -F "volume $HANDLE: no claim record on this node; nothing removed (a remote-backed volume stays on its home, under its prefix,"
}
until_ok 30 "a node plugin answered the delete, removing nothing" kept
for node in "$NODE_A" "$NODE_B"; do
  docker exec "$node" test ! -e "$BASE/$HANDLE" || fail "$node still holds $BASE/$HANDLE"
done
pass "no node holds a directory of the volume"
# Each node plugin watches the PVs: once none names the volume, its settled
# cache is evicted (`agentfs evict`), the record last.
no_cache() { # node
  ! docker exec "$1" test -e "$NODE_STATE/caches/$ID"
}
for node in "$NODE_A" "$NODE_B"; do
  until_ok 120 "$node's eviction watch evicts its cache of the volume" no_cache "$node"
done
evicted() { for node in "$NODE_A" "$NODE_B"; do plugin_log "$node"; done | grep -cF "volume $ID is gone: its cache on this node is evicted"; }
assert_eq 2 "$(evicted)" "both nodes' plugins logged the eviction of their cache"
pass "no node holds a cache of the volume"
rgit rev-parse -q --verify "$ROOT" >/dev/null || fail "the home lost $ROOT"
rgit rev-parse -q --verify "refs/agentfs/$V/v0/rows/volume" >/dev/null ||
  fail "the home lost the volume row"
home_file_is d.txt four || fail "the home's root lost d.txt"
pass "the server still holds the volume's prefix, its last file included"

step "e2e-csi-home passed"
