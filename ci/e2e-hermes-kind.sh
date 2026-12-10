#!/usr/bin/env bash
# End-to-end tests of upstream Hermes (NousResearch/hermes-agent, design) on agentfs in a kind cluster, one configuration per run, with the
# checks of the Compose suite (ci/hermes/lib.sh): Hermes' root start-up
# on the mount (1), a skill Hermes writes with its own tool recorded (2),
# everything in Hermes' home recorded (logs, session files, .env and
# auth.json), a database's -shm never, and its SQLite databases recorded whole, each restored from history passing integrity_check (3),
# and a tool
# container's edit through Hermes' terminal tool recorded (5). The model is
# the scripted stand-in (ci/hermes/model); tool containers run on a
# docker-in-docker sidecar in Hermes' pod.
#
#   sidecar   the pod of docs/deployment.md (ci/hermes/k8s/sidecar) on the
#             tree engine: Hermes and dind with the mount at /opt/data
#             through subPath and the liveness probe; first Hermes on the
#             plain volume (ci/hermes/k8s/before), then the migration Job
#             of §10 as written there (the import records Hermes' files
#             with their owners, .env among them, and adopts each database
#             whole; its logs are recorded too, and so is a nested
#             repository), then
#             1, 2, 5 and 3; the remote (mirrored, `alarms`) logged
#             as not built and the patch source not (4); then a clean exit of only the
#             sidecar under
#             running Hermes: it drains and waits for the kubelet's subPath
#             binds, the pod turns NotReady, it is killed as the kubelet
#             kills it at its grace, the restarted sidecar logs the not
#             built lines again, and Hermes' liveness probe restarts it
#             onto the new mount, where it records again.
#   fence     the read-only fence alternative of §10 (ci/hermes/k8s/fence)
#             on the tree engine: the emptyDir read-only at /agentfs and
#             HERMES_HOME=/agentfs/workspace, on a fresh volume; 1, 2, 5,
#             3, the not built lines (4), and again after a pod restart.
#   csi       Hermes and dind in one pod on an agentfs claim of the CSI
#             driver (ci/hermes/k8s/csi-driver, ci/hermes/k8s/csi), on the
#             tree engine: the volume's `agentfs host` in the node plugin;
#             1, 2, 5 and 3; the remote (mirrored, `alarms`) logged
#             as not built and the patch source not (4); then a restart onto a new
#             host: Hermes scaled to zero, its database files in the
#             volume are those of its group's last point in history,
#             which passes integrity_check; scaled back, the plugin starts
#             a new host, which logs the not built lines again, Hermes
#             reads the SOUL.md it had, and a new skill is recorded.
#   csi-home  Hermes on a server-homed claim (ci/hermes/k8s/csi-home): the
#             CSI chart with its git server on (server.enabled) as the
#             volume's home (docs/csi.md "Remote-backed volumes"), on the
#             two workers A and B of ci/kind/two-workers.yaml; 1, then a
#             chat loop writing Hermes' session store (state.db) the whole
#             time, the live writer, through, in order:
#             1. a drain of A with the home down: A's NodeUnpublish answers
#                ABORTED (the kubelet's log) and the drain waits until the
#                home is back and A's release lands; the pod starts on B,
#                whose take follows A's release at A's last point, where
#                state.db passes integrity_check and holds every turn
#                Hermes answered before the drain;
#             2. B's node plugin restarted (its pod deleted): the volume's
#                host in B's hosts pod runs on (the same pid), the new
#                plugin reconnects to it (its reconnect line, one view
#                served) and opens no view again, Hermes' pod keeps
#                answering through it with no `Errno 107` (ENOTCONN) in its
#                log, and the plugin sends no Publish and no Unpublish (no
#                `published` or `unpublished` line, no new take, no
#                VolumeStaged or VolumeReleased on the home); a new turn
#                reaches the home;
#             2b. B's hosts pod deleted: the cut and its recovery. The old
#                host ends with it, the plugin exits on the keeper's loss,
#                a new host resumes the cache under the same take and the
#                restarted plugin opens Hermes' view again over its stale
#                mount; Hermes' container, restarted in place, answers
#                from the live view and a new turn reaches the home;
#             3. a forced detach: B stopped (`docker stop`) and tainted
#                node.kubernetes.io/out-of-service; the pod starts on A,
#                whose take replaces B's pod's hold at the root the home
#                held when B stopped (fenced/<B's pod>/line saved), and
#                Hermes answers from it; B started again, its cache is
#                fenced, saves its tail under fenced/<B's pod>/ and is
#                removed, and B's host exported agentfs.home.fenced_saves
#                above zero, so AgentfsHomeFencedSaves would fire.
#
#   ci/e2e-hermes-kind.sh <sidecar|fence|csi|csi-home>
#   ci/e2e-hermes-kind.sh diagnose <mode>     after a failure
#
# Needs docker, kind and kubectl (ci/install-kind.sh), a kind cluster
# $KIND_CLUSTER (default agentfs-hermes) with the image agentfs:ci loaded.
# The Hermes settings' remote (deploy/examples/hermes/config) is mirrored,
# and its pushes fail, logged on stderr: no git server answers it here.
# csi-home needs helm and python3, the cluster made from
# ci/kind/two-workers.yaml, and the image agentfs-git-server:ci loaded too.
# The FUSE module must be loaded.

. "$(dirname "$0")/lib.sh"
. "$(dirname "$0")/hermes/lib.sh"

KIND_CLUSTER=${KIND_CLUSTER:-agentfs-hermes}
NODE=$KIND_CLUSTER-control-plane
K8S=ci/hermes/k8s
LOGS=${E2E_HERMES_LOGS:-${RUNNER_TEMP:-/tmp}/agentfs-hermes-kind-logs}
mkdir -p "$LOGS"

render() { kubectl kustomize --load-restrictor LoadRestrictionsNone "$1"; }
apply_dir() { render "$1" | kubectl apply -f -; }

MODE=${1:-}
case "$MODE" in
diagnose) MODE=${2:?diagnose <mode>} ;;
sidecar | fence | csi | csi-home) ;;
*) echo "usage: $0 <sidecar|fence|csi|csi-home> | diagnose <mode>" >&2; exit 2 ;;
esac

case "$MODE" in
csi)
  NS=hermes-csi
  APP=app.kubernetes.io/name=hermes
  DNS=agentfs-csi
  BASE=/var/lib/agentfs-csi/volumes
  PLUGIN_LABEL=app.kubernetes.io/name=agentfs-csi-node
  HERMES_DIR=/opt/data
  ;;
csi-home)
  NS=hermes-csi-home
  APP=app.kubernetes.io/name=hermes
  DNS=agentfs-csi
  NODE_STATE=/var/lib/agentfs-csi/node
  PLUGIN_LABEL=app.kubernetes.io/name=agentfs-csi-node
  HERMES_DIR=/opt/data
  NODE_A=$KIND_CLUSTER-worker
  NODE_B=$KIND_CLUSTER-worker2
  SERVER=agentfs-git-server
  TAINT=node.kubernetes.io/out-of-service
  # The live writer's answered turns, `<pod> <nonce>` each.
  TURNS=$LOGS/turns.log
  ;;
*)
  NS=agentfs-e2e
  APP=app.kubernetes.io/name=agentfs-example
  HERMES_DIR=/opt/data
  [ "$MODE" = fence ] && HERMES_DIR=/agentfs/workspace
  ;;
esac

k() { kubectl -n "$NS" "$@"; }
kd() { kubectl -n "$DNS" "$@"; }
plugin_pod() {
  kd get pod -l "$PLUGIN_LABEL" -o go-template \
    --template '{{range .items}}{{if not .metadata.deletionTimestamp}}{{.metadata.name}}{{"\n"}}{{end}}{{end}}' |
    sed -n 1p
}
in_plugin() { kd exec "$(plugin_pod)" -c agentfs-csi -- "$@"; }

# The hooks of ci/hermes/lib.sh. POD is the pod under test.
hermes_exec() { k exec "$POD" -c hermes -- "$@"; }
hermes_logs() { k logs "$POD" -c hermes; }
dind_exec() { k exec "$POD" -c dind -- "$@"; }
model_exec() { k exec deploy/model -- "$@"; }
if [ "$MODE" = csi ]; then
  # The volume's state area on the node, and the node's agentfs logs: the
  # plugin's previous container's, if any, then the plugin's and the hosts
  # pod's, which carries its hosts' output (each line `[host <handle>] ...`).
  # A volume's directory is its CSI handle, the volume id, never its PV name.
  history() { in_plugin git --git-dir "$BASE/$HANDLE/state/history.git" "$@"; }
  agentfs_logs() {
    local pod
    pod=$(plugin_pod)
    kd logs "$pod" -c agentfs-csi --previous 2>/dev/null || true
    agentfs_node_log "$(kd get pod "$pod" -o jsonpath='{.spec.nodeName}')"
  }
elif [ "$MODE" = csi-home ]; then
  # The node plugin on <node> that is not being deleted, and its log.
  plugin_on() { # node
    kd get pod -l "$PLUGIN_LABEL" --field-selector "spec.nodeName=$1" -o go-template \
      --template '{{range .items}}{{if not .metadata.deletionTimestamp}}{{.metadata.name}}{{"\n"}}{{end}}{{end}}' |
      sed -n 1p
  }
  plugin_log() { agentfs_node_log "$1"; } # node: the plugin's and the hosts pod's logs
  # The history of the volume's cache on the node serving it, $SERVING
  # (docs/csi.md: a remote-backed volume's cache is caches/<id>).
  history() {
    kd exec "$(plugin_on "$SERVING")" -c agentfs-csi -- \
      git --git-dir "$NODE_STATE/caches/$HANDLE/state/history.git" "$@"
  }
  agentfs_logs() { plugin_log "$SERVING"; }
  # git on the volume's home: its repository on the chart's git server,
  # <install>/<id>.git ($REPO, the identity's home path).
  rgit() { kd exec "$SERVER-0" -c git-server -- git -c safe.directory='*' --git-dir "/srv/git/repos/$REPO" "$@"; }
else
  history() { k exec "$POD" -c agentfs -- git --git-dir /data/state/history.git "$@"; }
  # The sidecar's previous boot in this pod, if any, then this one.
  agentfs_logs() {
    k logs "$POD" -c agentfs --previous 2>/dev/null || true
    k logs "$POD" -c agentfs
  }
fi

if [ "${1:-}" = diagnose ]; then
  set +e
  step "diagnose ($MODE)"
  kubectl get nodes -o wide
  kubectl get pods -A -o wide
  k get pvc,pods,jobs -o wide
  k describe pods
  k get events --sort-by=.lastTimestamp | tail -n 80
  for pod in $(k get pods -o name); do
    for c in agentfs-init agentfs hermes-config dind hermes model migrate; do
      k logs "$pod" -c "$c" --tail=120 2>/dev/null | sed "s|^|$pod/$c: |"
      k logs "$pod" -c "$c" --previous --tail=60 2>/dev/null | sed "s|^|$pod/$c (previous): |"
    done
  done
  if [ "$MODE" = csi ] || [ "$MODE" = csi-home ]; then
    kd describe pods
    for pod in $(kd get pods -o name); do
      for c in agentfs-csi agentfs-csi-hosts setup git-server admin; do
        kd logs "$pod" -c "$c" --tail=200 2>/dev/null | sed "s|^|$pod/$c: |"
        kd logs "$pod" -c "$c" --previous --tail=60 2>/dev/null | sed "s|^|$pod/$c (previous): |"
      done
    done
  fi
  POD=$(k get pod -l "$APP" -o jsonpath='{.items[0].metadata.name}' 2>/dev/null)
  if [ "$MODE" = csi ] || [ "$MODE" = csi-home ]; then
    PV=$(k get pvc hermes -o jsonpath='{.spec.volumeName}' 2>/dev/null)
    [ -z "$PV" ] || HANDLE=$(k get pv "$PV" -o jsonpath='{.spec.csi.volumeHandle}' 2>/dev/null)
  fi
  if [ "$MODE" = csi-home ]; then
    [ -z "$POD" ] || SERVING=$(k get pod "$POD" -o jsonpath='{.spec.nodeName}' 2>/dev/null)
    kubectl get volumeattachment -o wide
    kubectl describe node "$NODE_A" "$NODE_B" | grep -E '^(Name|Taints|Unschedulable):'
    for node in "$NODE_A" "$NODE_B"; do
      echo "---- $node: caches, their phases, the kubelet's agentfs lines"
      docker exec "$node" sh -c "ls -la $NODE_STATE/caches; cat $NODE_STATE/caches/*/phase.json" 2>&1
      docker exec "$node" journalctl -u kubelet --no-pager 2>/dev/null | grep -F agentfs | tail -n 40
    done
    if [ -n "$PV" ]; then
      REPO=$(pv_identity "$PV" .home.path 2>/dev/null)
      step "diagnose: the home's refs ($REPO)"
      rgit for-each-ref
    fi
    step "diagnose: the live writer's last turns"
    tail -n 20 "$TURNS"
    step "diagnose: agentfs.home.fenced_saves at the OTLP sink"
    k exec deploy/otlp-sink -- python3 -c "import urllib.request; print(urllib.request.urlopen('http://127.0.0.1:4318/points?name=agentfs.home.fenced_saves').read().decode())"
  fi
  if [ -n "$POD" ]; then
    step "diagnose: the volume's history"
    history log --stat -5 root
  fi
  if [ -n "$POD" ]; then
    step "diagnose: Hermes' own logs"
    in_hermes "grep -E ' $HERMES_DIR ' /proc/self/mountinfo; ls -la $HERMES_DIR; tail -n 60 $HERMES_DIR/logs/agent.log $HERMES_DIR/logs/errors.log"
    step "diagnose: tool containers"
    dind_exec docker ps -a
  fi
  step "diagnose: model requests (last message of each)"
  model_requests | python3 -c '
import json, sys
for r in json.load(sys.stdin):
    m = (r["body"].get("messages") or [{}])[-1]
    print(r["path"], m.get("role"), str(m.get("content"))[:300])'
  echo "---- saved logs"
  tail -n 80 "$LOGS"/*.log 2>/dev/null
  echo "---- node mounts"
  docker exec "$NODE" sh -c "grep -E 'agentfs|fuse' /proc/self/mountinfo"
  echo "---- node processes"
  docker exec "$NODE" sh -c "ps -eo pid,args | grep -E 'agentfs|tini' | grep -v grep"
  exit 0
fi

# The pod of <label> that is not being deleted.
current_pod() { # label
  k get pod -l "$1" -o go-template \
    --template '{{range .items}}{{if not .metadata.deletionTimestamp}}{{.metadata.name}}{{"\n"}}{{end}}{{end}}' |
    sed -n 1p
}
# Waits for a pod of <label> (default: the one under test) to be Ready;
# sets POD.
wait_ready() { # [label]
  local deadline=$((SECONDS + 600)) label=${1:-$APP}
  POD=""
  until [ -n "$POD" ]; do
    [ $SECONDS -lt $deadline ] || fail "no pod of $label appeared"
    sleep 1
    POD=$(current_pod "$label")
  done
  k wait --for=condition=Ready "pod/$POD" --timeout=600s >/dev/null ||
    fail "pod $POD never became Ready"
  pass "pod $POD is Ready"
}
# Waits until no pod of <label> is left.
wait_gone() { # label
  local deadline=$((SECONDS + 180))
  while [ -n "$(k get pod -l "$1" -o name)" ]; do
    [ $SECONDS -lt $deadline ] || fail "the pods of $1 were not deleted"
    sleep 1
  done
}
restarts() { # init|containers name
  k get pod "$POD" -o jsonpath="{.status.${1}Statuses[?(@.name==\"$2\")].restartCount}"
}
# The sidecar's pid on the node.
sidecar_pid() {
  local cid
  cid=$(k get pod "$POD" -o jsonpath='{.status.initContainerStatuses[?(@.name=="agentfs")].containerID}')
  docker exec "$NODE" crictl inspect --output go-template --template '{{.info.pid}}' "${cid#*://}"
}

pins_agree() {
  local digests digest
  mapfile -t digests < <(grep -E '^ *image: \$\{(HERMES|DIND)_IMAGE' ci/hermes/compose.yaml | grep -oE 'sha256:[0-9a-f]{64}')
  [ "${#digests[@]}" = 2 ] || fail "ci/hermes/compose.yaml should pin Hermes and dind: ${digests[*]}"
  for digest in "${digests[@]}"; do
    grep -q "digest: $digest" "$K8S/common/kustomization.yaml" ||
      fail "ci/hermes/compose.yaml pins $digest, $K8S/common does not"
  done
  pass "the kind scenarios pin the images the Compose suite does"
}

# With no host serving the CSI volume: database <db>'s files in the
# volume's untracked area on the node are the members of its group at
# history's root, its last point, which passes integrity_check.
database_at_its_last_point() { # db
  local db=$1 dir area member said deadline=$((SECONDS + 120))
  dir=$(mktemp -d)
  area=$BASE/$HANDLE/state/untracked/root
  # The host's stop drains, so its last point is built once the pod is
  # gone; the loop only absorbs the unpublish's end.
  until said=$(group_differs "$db" "$dir" "$area") && [ -z "$said" ]; do
    [ $SECONDS -lt $deadline ] || fail "the volume's $db is not its last point in history: ${said:-no point}"
    sleep 2
  done
  pass "the volume's $db and its journals are its group's last point in history"
  assert_eq ok "$(sqlite_integrity "$dir/$db")" "$db at its last point passes integrity_check"
  rm -rf "$dir"
}
# Prints each member of <db>'s group whose bytes in <area> differ from the
# root's point restored into <dir>; fails if the root holds no point of it.
group_differs() { # db dir area
  local member want got
  tree_git_restore_group history root "$1" "$2" || return 1
  for member in "$1" "$1-wal" "$1-journal"; do
    want=absent got=absent
    [ ! -s "$2/$member" ] || want=$(sha256sum <"$2/$member" | cut -d' ' -f1)
    if in_plugin test -s "$3/$member"; then
      got=$(in_plugin sha256sum "$3/$member" | cut -d' ' -f1)
    fi
    [ "$want" = "$got" ] || echo "$member: history $want, volume $got"
  done
}

# csi-home's helpers; its steps set $V, $HANDLE, $ROOT and the pods.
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
pod_node() { k get pod "$1" -o jsonpath='{.spec.nodeName}'; }
pod_uid() { k get pod "$1" -o jsonpath='{.metadata.uid}'; }
plugin_ready() { kd wait --for=condition=Ready "pod/$(plugin_on "$1")" --timeout=5s; }
node_ready() { [ "$(kubectl get node "$1" -o jsonpath='{.status.conditions[?(@.type=="Ready")].status}')" = True ]; }
node_not_ready() { ! node_ready "$1"; }
# A pod of Hermes on <node> that is none of <old...>.
replaced_on() { # node old...
  local node=$1 pod old
  shift
  pod=$(current_pod "$APP")
  if [ -z "$pod" ] || [ "$(pod_node "$pod")" != "$node" ]; then
    return 1
  fi
  for old in "$@"; do
    [ "$pod" != "$old" ] || return 1
  done
}
# The home's line is a stage held by the pod <uid>.
line_staged_by() { # uid
  [ "$(line_field "$LINE" Kind) $(line_field "$LINE" Hold) $(line_field "$LINE" State)" = "stage $1 held" ]
}
# The root a line value carries: its `Agentfs-Line-Tip: root <commit>`.
line_root() { line_field "$1" Tip | sed -n 's/^root //p'; } # line commit
# The volume's host on <node> laid its cache out at the line value <take>.
laid_out() { plugin_log "$1" | grep -F "tree CacheLaidOut: $V: at $2" >/dev/null; } # node take

# One user turn to Hermes in <pod>, with <nonce>: Hermes' reply. Bounded:
# a pod on a stopped node never answers.
chat_turn() { # pod nonce
  timeout 150 kubectl -n "$NS" exec "$1" -c hermes -- curl -sS --max-time 120 \
    http://127.0.0.1:8642/v1/chat/completions \
    -H "Authorization: Bearer $HERMES_API_KEY" -H 'Content-Type: application/json' \
    -d "{\"model\": \"hermes-agent\", \"messages\": [{\"role\": \"user\", \"content\": \"agentfs-scenario:hello $2\"}]}" 2>/dev/null
}
# The live writer: a turn about every second, each a new session in
# Hermes' session store, to whichever pod of Hermes is not being deleted.
# Each answered turn is appended to $TURNS as `<pod> <nonce>`; a turn no
# pod answers (none serves, or its node is down) is only skipped. Ends
# once $LOGS/chat.stop exists.
chat_loop() {
  local n=0 pod nonce out
  while [ ! -e "$LOGS/chat.stop" ]; do
    n=$((n + 1))
    nonce=live-$n-$(date +%s%N)
    pod=$(current_pod "$APP" 2>/dev/null) || pod=
    if [ -n "$pod" ] && out=$(chat_turn "$pod" "$nonce") && [[ $out == *"agentfs-scenario hello: done"* ]]; then
      echo "$pod $nonce" >>"$TURNS"
    fi
    sleep 1
  done
}
answered_by() { awk -v pod="$1" '$1 == pod { print $2 }' "$TURNS"; } # pod
# Whether <pod> answered at least <n> turns after line <after> of $TURNS.
answered_since() { # pod after n
  [ "$(tail -n +"$(($2 + 1))" "$TURNS" | awk -v pod="$1" '$1 == pod' | wc -l)" -ge "$3" ]
}

# Restores Hermes' state.db, its database group, at commit <rev> of the
# home into <dir>.
home_db() { tree_git_restore_group rgit "$1" state.db "$2"; } # rev dir
# Prints each nonce in <file> that no row of the session store restored
# in <dir> holds: every table is read whole, whatever this version of
# Hermes names them.
turns_missing() { # dir file
  python3 - "$1/state.db" "$2" <<'PY'
import sqlite3, sys

db = sqlite3.connect(sys.argv[1])
rows = []
for (name,) in db.execute("select name from sqlite_master where type = 'table'").fetchall():
    try:
        quoted = '"' + name.replace('"', '""') + '"'
        rows.extend(" ".join(map(str, row)) for row in db.execute("select * from " + quoted))
    except sqlite3.Error:
        pass
text = "\n".join(rows)
for nonce in open(sys.argv[2]).read().split():
    if nonce not in text:
        print(nonce)
PY
}
# Whether the session store at commit <rev> of the home holds every turn
# <nonce...>.
db_holds() { # rev nonce...
  local rev=$1 dir
  shift
  dir=$(mktemp -d "$W/db.XXXXXX")
  home_db "$rev" "$dir" || return 1
  printf '%s\n' "$@" >"$dir.want"
  [ -z "$(turns_missing "$dir" "$dir.want")" ]
}
root_holds() { db_holds "$(rgit rev-parse "$ROOT")" "$@"; } # nonce...
# agentfs.home.fenced_saves above zero, as a host of the volume exported
# it to the OTLP sink: the count AgentfsHomeFencedSaves fires at.
fenced_counted() {
  k exec deploy/otlp-sink -- python3 -c \
    "import urllib.request; print(urllib.request.urlopen('http://127.0.0.1:4318/points?name=agentfs.home.fenced_saves').read().decode())" |
    jq -e --arg v "$V" --arg h "$HANDLE" \
      '[.[] | select(.value > 0) | select(any((.resource + .attributes)[]; . == $v or . == $h))] | length > 0' >/dev/null
}

server_gone() { [ -z "$(kd get pod "$SERVER-0" -o name 2>/dev/null)" ]; }
# A's kubelet logged a NodeUnpublish of the volume answered ABORTED: the
# kubelet logs each failed call with its gRPC code.
aborted() {
  docker exec "$NODE_A" journalctl -u kubelet --no-pager |
    grep -F "code = Aborted desc = volume $HANDLE does not leave this node yet" >/dev/null
}
# A's plugin answered a NodeUnpublish of the volume OK.
unpublished() { plugin_log "$NODE_A" | grep -F "unpublished volume $HANDLE " >/dev/null; }
# A node plugin on B other than $OLD_PLUGIN is Ready.
new_plugin() {
  local pod
  pod=$(plugin_on "$NODE_B")
  [ -n "$pod" ] && [ "$pod" != "$OLD_PLUGIN" ] && kd wait --for=condition=Ready "pod/$pod" --timeout=5s
}
# B's plugin opened the view of Hermes' pod on B again (its target is the
# kubelet's, under the pod's directory).
reopened() { plugin_log "$NODE_B" | grep -F "opened the view at /var/lib/kubelet/pods/$P2_UID/" >/dev/null; }
# B's plugin's current container logged its reconnect to the volume's
# running host, serving Hermes' one view.
reconnected() {
  kd logs "$(plugin_on "$NODE_B")" -c agentfs-csi 2>/dev/null |
    grep -E "reconnected to the host of volume $HANDLE \(generation [0-9]+\): 1 view\(s\) served" >/dev/null
}
# B's plugin's previous container exited on the host keeper's loss.
keeper_lost() {
  kd logs "$(plugin_on "$NODE_B")" -c agentfs-csi --previous 2>/dev/null |
    grep -F "the host keeper is gone: every host with it; exiting to open the views again" >/dev/null
}
# The hosts pod on <node> that is not being deleted.
hosts_on() { # node
  kd get pod -l app.kubernetes.io/name=agentfs-csi-hosts --field-selector "spec.nodeName=$1" -o go-template \
    --template '{{range .items}}{{if not .metadata.deletionTimestamp}}{{.metadata.name}}{{"\n"}}{{end}}{{end}}' |
    sed -n 1p
}
# A hosts pod on B other than $OLD_HOSTS is Ready.
new_hosts() {
  local pod
  pod=$(hosts_on "$NODE_B")
  [ -n "$pod" ] && [ "$pod" != "$OLD_HOSTS" ] && kd wait --for=condition=Ready "pod/$pod" --timeout=5s
}
# The pids of the volume's hosts on <node>, one per line: each `agentfs
# host --volume-id <id>` process. (The node image has no pgrep.)
home_host_pids() { # node
  docker exec "$1" sh -c '
    for d in /proc/[0-9]*; do
      [ "${d#/proc/}" = $$ ] && continue
      c=$(tr "\\0" " " <"$d/cmdline" 2>/dev/null) || continue
      case "$c" in
        *" host "*"--volume-id $1 --cache "*) echo "${d#/proc/}" ;;
      esac
    done' sh "$HANDLE"
}
# The lines of Hermes' container log in <pod> naming ENOTCONN, the error a
# process meets on a file of a cut view.
enotconn() { k logs "$1" -c hermes 2>/dev/null | grep -F "Errno 107" || true; } # pod
# Hermes' container's restarts in its pod on B.
hermes_restarts() { k get pod "$P2" -o jsonpath='{.status.containerStatuses[?(@.name=="hermes")].restartCount}'; }
hermes_restarted() { [ "$(hermes_restarts)" -ge 1 ]; }
# B's plugin removed its cache of the volume.
left() { plugin_log "$NODE_B" | grep -F "volume $HANDLE left this node" >/dev/null; }
# Whatever happens, the live writer stops and B runs again, for the
# diagnosis and the clean-up. Each command is `|| true`: the trap runs
# under `set -e`.
csi_home_cleanup() {
  touch "$LOGS/chat.stop" || true
  [ -z "${CHAT:-}" ] || kill "$CHAT" 2>/dev/null || true
  docker start "$NODE_B" >/dev/null 2>&1 || true
}

step "cluster"
pins_agree
kubectl get nodes -o wide

if [ "$MODE" = csi-home ]; then
  W=$(mktemp -d "${RUNNER_TEMP:-/tmp}/e2e-hermes-home.XXXXXX")
  CHAT=
  rm -f "$LOGS/chat.stop"
  on_exit csi_home_cleanup

  step "the CSI driver, its git server the home of the class agentfs-hermes-home"
  for node in "$NODE_A" "$NODE_B"; do
    kubectl get node "$node" >/dev/null || fail "no node $node (ci/kind/two-workers.yaml)"
  done
  kubectl apply -f deploy/csi/namespace.yaml
  helm install agentfs-csi charts/agentfs-csi --namespace "$DNS" -f "$K8S/csi-home/values.yaml" \
    --set-file profiles.hermes.config="$K8S/csi-home/hermes.config" \
    --set-file profiles.hermes.exclude=deploy/examples/hermes/exclude \
    --set-file profiles.hermes.attributes=deploy/examples/hermes/attributes \
    --wait --timeout 5m
  kd rollout status "statefulset/$SERVER" --timeout=180s
  for node in "$NODE_A" "$NODE_B"; do
    until_ok 180 "the node plugin on $node is Ready" plugin_ready "$node"
  done
  assert_eq "$NODE" "$(kd get pod "$SERVER-0" -o jsonpath='{.spec.nodeName}')" \
    "the chart's git server runs on the control plane, which no step drains or stops"

  step "Hermes and docker-in-docker in one pod on a server-homed claim, on A"
  # B cordoned while the first pod is scheduled: it starts on A.
  kubectl cordon "$NODE_B"
  render "$K8S/csi-home" >"$LOGS/csi-home.yaml"
  apply_dir "$K8S/csi-home"
  k rollout status deployment/model --timeout=600s
  k rollout status deployment/otlp-sink --timeout=600s
  wait_ready
  kubectl uncordon "$NODE_B"
  P1=$POD
  assert_eq "$NODE_A" "$(pod_node "$P1")" "Hermes' pod runs on A"
  P1_UID=$(pod_uid "$P1")
  PV=$(k get pvc hermes -o jsonpath='{.spec.volumeName}')
  [ -n "$PV" ] || fail "the claim is not bound"
  HANDLE=$(kubectl get pv "$PV" -o jsonpath='{.spec.csi.volumeHandle}')
  assert_eq "server $HANDLE" "$(pv_identity "$PV" .home.kind) $(pv_identity "$PV" .volume.id)" \
    "the PV's identity: its home the chart's git server, its id the handle"
  V=$(pv_identity "$PV" .volume.name)
  REPO=$(pv_identity "$PV" .home.path)
  P=refs/agentfs/$V/v0
  ROOT=$P/root
  LINE=$P/line
  ROW=$P/rows/volume
  echo "volume $V ($PV, handle $HANDLE), home $REPO, first pod $P1"
  SERVING=$NODE_A
  assert_eq serving "$(cache_phase "$NODE_A" "$NODE_STATE" "$HANDLE")" "A holds the volume's cache, serving"
  hermes_check_startup

  step "the live writer: a chat loop writing Hermes' session store the whole time"
  : >"$TURNS"
  chat_loop &
  CHAT=$!
  until_ok 300 "Hermes on A answers the live writer's turns" answered_since "$P1" 0 3
  FIRST=$(answered_by "$P1" | sed -n 1p)
  until_ok 180 "the home's root holds a live turn in Hermes' session store (state.db)" root_holds "$FIRST"

  step "1. a drain of A with the home down: NodeUnpublish answers ABORTED until the release lands"
  BEFORE=$(answered_by "$P1")
  printf '%s\n' "$BEFORE" >"$W/before-drain"
  echo "turns Hermes answered on A before the drain: $(wc -l <"$W/before-drain")"
  # The home down (R1): A can neither land its stage nor release its line
  # until it serves again.
  kd scale "statefulset/$SERVER" --replicas=0
  until_ok 180 "the home is down: the chart's git server is scaled to zero" server_gone
  kubectl drain "$NODE_A" --ignore-daemonsets --delete-emptydir-data --timeout=900s >"$LOGS/drain.log" 2>&1 &
  DRAIN=$!
  until_ok 300 "Hermes' replacement is scheduled on B while A's leaving waits" replaced_on "$NODE_B" "$P1"
  until_ok 300 "A's NodeUnpublish answers ABORTED while the home is down (the kubelet's log)" aborted
  kill -0 "$DRAIN" 2>/dev/null || fail "the drain ended while the home was down: $(cat "$LOGS/drain.log")"
  pass "the drain waits while the home is down"
  # One pending at a time: a cache whose stage is still pending stays
  # serving, else it is leaving, its pending the release (docs/csi.md).
  held=$(docker exec "$NODE_A" cat "$NODE_STATE/caches/$HANDLE/phase.json" |
    jq -r '.phase.kind + (if .phase.kind == "serving" and .phase.pending != null then " pending" else "" end)')
  case "$held" in
  "serving pending" | leaving) pass "A's cache holds the volume ($held) while the home is down" ;;
  *) fail "A's cache is neither serving with a write pending nor leaving: $held" ;;
  esac
  assert_eq "" "$(plugin_log "$NODE_A" | grep -F "unpublished volume $HANDLE " || true)" \
    "A has not unpublished the volume"
  assert_eq Pending "$(k get pod "$(current_pod "$APP")" -o jsonpath='{.status.phase}')" \
    "Hermes' replacement has not started"
  assert_eq "" "$(plugin_log "$NODE_B" | grep -F "[host $HANDLE]" || true)" "B has started no host of the volume"
  kd scale "statefulset/$SERVER" --replicas=1
  kd rollout status "statefulset/$SERVER" --timeout=300s
  wait "$DRAIN" || fail "the drain failed: $(cat "$LOGS/drain.log")"
  pass "the drain ended once the home was back"
  until_ok 60 "A's NodeUnpublish answered OK once the release landed" unpublished
  # A takes the pod in step 3.
  kubectl uncordon "$NODE_A"

  wait_ready
  P2=$POD
  assert_eq "$NODE_B" "$(pod_node "$P2")" "Hermes' pod runs on B"
  P2_UID=$(pod_uid "$P2")
  SERVING=$NODE_B
  TAKE_B=$(line_take_of "$LINE" "$P2_UID")
  [ -n "$TAKE_B" ] || fail "the home's line holds no take of Hermes' pod on B"
  assert_eq "" "$(line_field "$TAKE_B" From)" "B's take replaced no hold: a planned move"
  RELEASE_A=$(line_field "$TAKE_B" Previous)
  assert_eq "release $P1_UID" "$(line_field "$RELEASE_A" Kind) $(line_field "$RELEASE_A" Hold)" \
    "B took the line after A's pod released it"
  LAST_A=$(line_root "$RELEASE_A")
  [ -n "$LAST_A" ] || fail "A's release ($RELEASE_A) names no root"
  assert_eq "$LAST_A" "$(line_root "$TAKE_B")" "B's take is at the root A released: A's last point"
  until_ok 60 "B laid its cache out at its take" laid_out "$NODE_B" "$TAKE_B"
  home_db "$LAST_A" "$W/last-a" || fail "A's last point holds no state.db"
  assert_eq ok "$(sqlite_integrity "$W/last-a/state.db")" "state.db at A's last point passes integrity_check"
  assert_eq "" "$(turns_missing "$W/last-a" "$W/before-drain")" \
    "every turn Hermes answered on A before the drain is in it"
  assert_eq serving "$(cache_phase "$NODE_B" "$NODE_STATE" "$HANDLE")" "B's cache is serving"
  until_ok 300 "Hermes on B answers the live writer" answered_since "$P2" 0 1

  step "2. B's node plugin restarted under the live writer: it reconnects to the running host"
  OLD_PLUGIN=$(plugin_on "$NODE_B")
  HOST_B=$(home_host_pids "$NODE_B")
  assert_eq 1 "$(printf '%s\n' "$HOST_B" | grep -c .)" "one host of the volume runs on B"
  ROW_BEFORE=$(rgit rev-parse "$ROW")
  kd delete pod "$OLD_PLUGIN" --wait=true --timeout=180s
  until_ok 300 "a new node plugin runs on B" new_plugin
  until_ok 180 "the new plugin reconnected to the volume's running host, serving Hermes' view" reconnected
  if reopened; then
    fail "the new plugin opened Hermes' view again: it reopened rather than reconnected"
  fi
  pass "the new plugin opened no view again"
  assert_eq "$HOST_B" "$(home_host_pids "$NODE_B")" "the volume's host kept its pid through the plugin's restart"
  AFTER=$(wc -l <"$TURNS")
  assert_eq "$P2" "$(current_pod "$APP")" "Hermes' pod is the one it was"
  k wait --for=condition=Ready "pod/$P2" --timeout=300s >/dev/null || fail "Hermes' pod is not Ready after the restart"
  until_ok 300 "Hermes keeps answering the live writer after the restart" answered_since "$P2" "$AFTER" 3
  POD=$P2
  NONCE=$(hermes_ask hello)
  until_ok 180 "a new turn is recorded: the home's root holds it in Hermes' session store" root_holds "$NONCE"
  assert_eq "" "$(enotconn "$P2")" "Hermes met no Errno 107 (ENOTCONN): its open files outlived the plugin"
  assert_eq 0 "$(hermes_restarts)" "Hermes' container was never restarted"
  logs=$(plugin_log "$NODE_B")
  if grep -E "^(un)?published volume $HANDLE " <<<"$logs"; then
    fail "the new plugin published or unpublished the volume"
  fi
  pass "the new plugin logged no publish and no unpublish of the volume"
  assert_eq "$TAKE_B" "$(line_take_of "$LINE" "$P2_UID")" "the line's take is still B's: the restart took nothing"
  assert_eq "$P2_UID held" "$(line_field "$LINE" Hold) $(line_field "$LINE" State)" \
    "the line stays held by Hermes' pod"
  assert_eq "" "$(rgit log --format=%s "$ROW_BEFORE..$ROW" | grep -E '^Volume(Staged|Released)' || true)" \
    "the home's volume row gained no VolumeStaged and no VolumeReleased: no Publish, no Unpublish"

  step "2b. B's hosts pod deleted: Hermes' view is cut, opened again over its stale mount, and recovers"
  OLD_HOSTS=$(hosts_on "$NODE_B")
  [ -n "$OLD_HOSTS" ] || fail "no hosts pod runs on B"
  kd delete pod "$OLD_HOSTS" --wait=true --timeout=180s
  if [ -n "$(home_host_pids "$NODE_B" | grep -Fx "$HOST_B" || true)" ]; then
    fail "the old keeper's host of the volume (pid $HOST_B) outlived its hosts pod"
  fi
  pass "the volume's host ended with its hosts pod"
  until_ok 300 "B's plugin exited on the host keeper's loss" keeper_lost
  until_ok 300 "a new hosts pod runs on B" new_hosts
  until_ok 300 "B's restarted plugin opened Hermes' view again, over its stale mount" reopened
  HOST_B2=$(home_host_pids "$NODE_B")
  assert_eq 1 "$(printf '%s\n' "$HOST_B2" | grep -c .)" "one new host of the volume runs on B"
  [ "$HOST_B2" != "$HOST_B" ] || fail "the volume's host on B kept its pid through its hosts pod's deletion"
  pass "a new host of the volume runs on B (pid $HOST_B2)"
  assert_eq serving "$(cache_phase "$NODE_B" "$NODE_STATE" "$HANDLE")" "B's cache resumed serving"
  assert_eq "$TAKE_B" "$(line_take_of "$LINE" "$P2_UID")" "the line's take is still B's: the new host took nothing"
  assert_eq "$P2_UID held" "$(line_field "$LINE" Hold) $(line_field "$LINE" State)" \
    "the line stays held by Hermes' pod"
  # Hermes' open files went with the old host; its container, restarted
  # in place (unless it already exited on its own), opens them again on
  # the live view (HostToContainer).
  if ! hermes_restarted; then
    cid=$(docker exec "$NODE_B" crictl ps -q --name '^hermes$' --label "io.kubernetes.pod.uid=$P2_UID")
    [ -n "$cid" ] || fail "no running hermes container of $P2 on B"
    docker exec "$NODE_B" crictl stop "$cid" >/dev/null
  fi
  until_ok 120 "Hermes' container was restarted in place" hermes_restarted
  k wait --for=condition=Ready "pod/$P2" --timeout=300s >/dev/null || fail "Hermes' pod is not Ready after its container's restart"
  assert_eq "$P2" "$(current_pod "$APP")" "Hermes' pod is still the one on B"
  AFTER=$(wc -l <"$TURNS")
  until_ok 300 "Hermes answers the live writer again" answered_since "$P2" "$AFTER" 3
  NONCE=$(hermes_ask hello)
  until_ok 180 "a new turn is recorded through the reopened view: the home's root holds it" root_holds "$NONCE"

  step "3. a forced detach: B stopped under the live writer, tainted out of service"
  soul=$(in_hermes "cat $HERMES_DIR/SOUL.md")
  docker stop "$NODE_B"
  pass "B is stopped"
  # Nothing moves the home's root while B is down: B's pod holds the line.
  R_STOP=$(rgit rev-parse "$ROOT")
  until_ok 300 "B is NotReady" node_not_ready "$NODE_B"
  kubectl taint node "$NODE_B" "$TAINT=nodeshutdown:NoExecute"
  until_ok 600 "Hermes' replacement is scheduled on A" replaced_on "$NODE_A" "$P1" "$P2"
  wait_ready
  P3=$POD
  assert_eq "$NODE_A" "$(pod_node "$P3")" "Hermes' pod runs on A"
  P3_UID=$(pod_uid "$P3")
  SERVING=$NODE_A
  until_ok 120 "the home's line is a stage held by Hermes' pod on A" line_staged_by "$P3_UID"
  TAKE_A=$(line_take_of "$LINE" "$P3_UID")
  [ -n "$TAKE_A" ] || fail "the home's line holds no take of Hermes' pod on A"
  assert_eq "$P2_UID" "$(line_field "$TAKE_A" From)" "A took the line from B's pod: a forced take"
  rgit rev-parse -q --verify "$P/fenced/$P2_UID/line" >/dev/null ||
    fail "the take saved no fenced/<B's pod>/line"
  pass "the take saved B's pod's last line value at fenced/<its pod>/line"
  assert_eq "$R_STOP" "$(line_root "$TAKE_A")" "A's take is at the root the home held when B stopped"
  until_ok 60 "A laid its cache out at its take" laid_out "$NODE_A" "$TAKE_A"
  home_db "$R_STOP" "$W/stop" || fail "the root B left holds no state.db"
  assert_eq ok "$(sqlite_integrity "$W/stop/state.db")" "state.db at the root B left passes integrity_check"
  printf '%s\n' "$NONCE" >"$W/step-2"
  assert_eq "" "$(turns_missing "$W/stop" "$W/step-2")" "it holds the turn recorded in step 2b"
  assert_eq "$soul" "$(in_hermes "cat $HERMES_DIR/SOUL.md")" "Hermes on A reads the SOUL.md it had"
  NONCE=$(hermes_ask hello)
  until_ok 180 "Hermes on A serves and records: the home's root holds its turn" root_holds "$NONCE"

  step "3. B started again: its cache is fenced, saves its tail under fenced/ and is removed"
  docker start "$NODE_B"
  until_ok 300 "B is Ready again" node_ready "$NODE_B"
  kubectl taint node "$NODE_B" "$TAINT-"
  until_ok 300 "the node plugin on B is Ready" plugin_ready "$NODE_B"
  until_ok 600 "B's plugin removed the cache of Hermes' old pod" left
  plugin_log "$NODE_B" | grep -F "tree PushFenced: " ||
    fail "B's plugin log has no PushFenced line: its cache was never fenced"
  pass "B's cache was fenced: what it held and the line lacks went only under fenced/"
  docker exec "$NODE_B" test ! -e "$NODE_STATE/caches/$HANDLE" || fail "B still holds its cache of the volume"
  pass "B holds no cache of the volume"
  # A stop's release keeps the volume: its subject is `VolumeReleased Keep`.
  assert_eq "VolumeReleased Keep" "$(rgit log -1 --format=%s "$P/fenced/$P2_UID/rows/volume")" \
    "B's tail, its volume row's release, is saved under fenced/<B's pod>/"
  assert_eq "$P3_UID held" "$(line_field "$LINE" Hold) $(line_field "$LINE" State)" \
    "the home's line still names Hermes' pod on A"
  until_ok 120 "B's host exported agentfs.home.fenced_saves above zero: AgentfsHomeFencedSaves would fire" \
    fenced_counted

  touch "$LOGS/chat.stop"
  wait "$CHAT" || true
  CHAT=
  echo "the live writer's answered turns: $(wc -l <"$TURNS") ($(answered_by "$P1" | wc -l) on A, \
$(answered_by "$P2" | wc -l) on B, $(answered_by "$P3" | wc -l) on A again)"
  step "e2e-hermes-kind csi-home passed"
  exit 0
fi

if [ "$MODE" = csi ]; then
  step "the CSI driver with a hermes profile (deploy/examples/hermes settings and rules)"
  kubectl apply -f deploy/csi/namespace.yaml
  apply_dir "$K8S/csi-driver"
  deadline=$((SECONDS + 300))
  until [ -n "$(plugin_pod)" ]; do
    [ $SECONDS -lt $deadline ] || fail "no node plugin pod appeared"
    sleep 1
  done
  kd wait --for=condition=Ready pod -l "$PLUGIN_LABEL" --timeout=300s >/dev/null ||
    fail "the node plugin never became Ready"
  pass "the node plugin is Ready"

  step "Hermes and docker-in-docker in one pod on an agentfs claim"
  apply_dir "$K8S/csi"
  wait_ready
  PV=$(k get pvc hermes -o jsonpath='{.spec.volumeName}')
  [ -n "$PV" ] || fail "the claim is not bound"
  HANDLE=$(k get pv "$PV" -o jsonpath='{.spec.csi.volumeHandle}')
  [ -n "$HANDLE" ] || fail "the volume $PV has no handle"
  echo "volume $PV, handle $HANDLE, history $BASE/$HANDLE/state/history.git"
  hermes_check_startup
else
  step "deploy ci/hermes/k8s/$MODE"
  render "$K8S/$MODE" >"$LOGS/$MODE.yaml"
  grep -q 'name: agentfs-example' "$LOGS/$MODE.yaml" || fail "the overlay renders no Deployment"
  kubectl apply -f ci/k8s/namespace.yaml
  apply_dir "$K8S/$MODE"
  k rollout status deployment/model --timeout=600s
fi

if [ "$MODE" = sidecar ]; then
  step "2a. Hermes before agentfs: its files at the root of the volume"
  apply_dir "$K8S/before"
  wait_ready app.kubernetes.io/name=hermes-before
  hermes_ask before-skill >/dev/null
  BEFORE_SKILL=$(scenario_field before-skill 'a["operations"][0]["content"]')
  # A nested repository: a skill cloned with git. Tree volumes record it
  # as written, its .git kept whole (docs/trees.md).
  in_hermes "d=$HERMES_DIR/skills/agentfs-cloned && mkdir -p \$d && cd \$d && git init -q &&
    printf 'cloned\n' > SKILL.md && chown -R 10000:10000 \$d"
  KEPT_EXISTING=(.env state.db response_store.db logs/agent.log skills/agentfs-cloned/SKILL.md skills/agentfs-cloned/.git/HEAD)
  for path in SOUL.md config.yaml skills/agentfs-before/SKILL.md "${KEPT_EXISTING[@]}"; do
    in_hermes "test -e $HERMES_DIR/$path" || fail "Hermes left no $path before agentfs"
  done
  pass "Hermes' files are at the root of the volume"
  k scale deployment/hermes-before --replicas=0
  wait_gone app.kubernetes.io/name=hermes-before
  pass "Hermes is scaled to zero"

  step "2a. the one-time migration Job of docs/deployment.md, as written"
  CONFIG=$(k get deployment agentfs-example -o jsonpath='{.spec.template.spec.volumes[?(@.name=="config")].configMap.name}')
  script=$(runbook_block ../deployment.md hermes-migration)
  [ -n "$script" ] || fail "no hermes-migration block in docs/deployment.md"
  k create configmap hermes-migration --from-literal=migrate.sh="$script"
  # As §10 says: the agentfs image, privileged (FUSE), as root, with the
  # Hermes ConfigMap at /etc/agentfs.
  k apply -f - <<EOF
apiVersion: batch/v1
kind: Job
metadata:
  name: hermes-migration
spec:
  backoffLimit: 0
  template:
    spec:
      restartPolicy: Never
      automountServiceAccountToken: false
      containers:
        - name: migrate
          image: agentfs:ci
          command: [sh, /migration/migrate.sh]
          securityContext: { privileged: true, runAsUser: 0, runAsGroup: 0 }
          volumeMounts:
            - { name: data, mountPath: /data }
            - { name: config, mountPath: /etc/agentfs, readOnly: true }
            - { name: migration, mountPath: /migration, readOnly: true }
      volumes:
        - { name: data, persistentVolumeClaim: { claimName: agentfs-data } }
        - { name: config, configMap: { name: $CONFIG } }
        - { name: migration, configMap: { name: hermes-migration } }
EOF
  if ! k wait --for=condition=complete job/hermes-migration --timeout=300s; then
    k logs job/hermes-migration || true
    fail "the migration Job did not complete"
  fi
  k logs job/hermes-migration >"$LOGS/migration.log" 2>&1
  migration=$(cat "$LOGS/migration.log")
  grep -vE '^tree ' "$LOGS/migration.log" || true
  assert_contains "$migration" "hermes " "init created the volume"
  assert_contains "$migration" "mounted volume hermes at /mnt/hermes" "the Job mounted the volume and copied through it"
  assert_contains "$migration" "not built: remote.origin.url (alarms): " "the Job's mount logged the remote it mirrors"

  step "the Hermes pod of docs/deployment.md"
  k scale deployment/agentfs-example --replicas=1
  wait_ready
  assert_contains "$(k logs "$POD" -c agentfs-init)" " found" "agentfs-init found the migrated volume"
  step "2a. the import recorded Hermes' files with their owners"
  wait_content history skills/agentfs-before/SKILL.md "$BEFORE_SKILL"
  assert_written_by 10000 skills/agentfs-before/SKILL.md "the skill Hermes wrote before agentfs is recorded as its user's"
  for path in SOUL.md config.yaml .env; do
    history cat-file -e "$(file_rev "$path")" || fail "the history lacks $path"
  done
  pass "the history has SOUL.md, config.yaml and .env"
  wait_recorded history logs/agent.log
  # The nested repository is recorded: its working tree, and its .git
  # under its paths' keys.
  wait_recorded history skills/agentfs-cloned/SKILL.md
  wait_recorded history skills/agentfs-cloned/.git/HEAD
  never_recorded history "$NEVER_RECORDED" "a -shm of the existing data"
  for path in state.db response_store.db; do
    recorded_database history "$path"
  done
  for path in "${KEPT_EXISTING[@]}"; do
    in_hermes "test -e $HERMES_DIR/$path" || fail "$path did not reach the volume"
  done
  pass "the existing files are in the volume: ${KEPT_EXISTING[*]}"
  hermes_check_startup
elif [ "$MODE" = fence ]; then
  wait_ready
  hermes_check_startup
  # The image's entrypoint sets HOME=/opt/data whatever HERMES_HOME is.
  echo "the image's /opt/data: $(in_hermes 'ls -A /opt/data 2>&1' | tr '\n' ' ')"
  for path in config.yaml SOUL.md .env state.db skills; do
    if in_hermes "test -e /opt/data/$path"; then fail "Hermes wrote $path to /opt/data, not its home"; fi
  done
  pass "Hermes keeps its home on the mount, none of it in /opt/data"
fi

step "2. a skill Hermes creates with its own skill tool is recorded"
hermes_check_skill create-skill
hermes_check_tool_edit
hermes_check_recorded

step "4. the remote is logged as not built at boot, the patch source is not"
hermes_check_not_built 1

if [ "$MODE" = sidecar ]; then
  step "a clean exit of only the sidecar under running Hermes"
  sidecar_restarts=$(restarts initContainer agentfs)
  hermes_restarts=$(restarts container hermes)
  pid=$(sidecar_pid)
  [ -n "$pid" ] || fail "no pid for the sidecar"
  docker exec "$NODE" kill -TERM "$pid"
  # The drain unmounts the view, so the readiness probe fails; the
  # kubelet's subPath binds for Hermes and dind still hold the mount, so
  # the process waits for them (docs/deployment.md §7).
  k wait --for=condition=Ready=false "pod/$POD" --timeout=120s >/dev/null ||
    fail "the pod never turned NotReady after the sidecar's stop"
  pass "the sidecar drained and unmounted: the pod is NotReady"
  docker exec "$NODE" kill -0 "$pid" || fail "the sidecar exited while Hermes' subPath binds held the mount"
  assert_eq "$sidecar_restarts" "$(restarts initContainer agentfs)" "the sidecar is still running, held by the subPath binds"
  # As the kubelet does at the end of its grace.
  docker exec "$NODE" kill -KILL "$pid"
  deadline=$((SECONDS + 300))
  until [ "$(restarts initContainer agentfs)" -gt "$sidecar_restarts" ]; do
    [ $SECONDS -lt $deadline ] || fail "the kubelet never restarted the sidecar"
    sleep 1
  done
  pass "SIGKILL ended it, and the kubelet restarted the sidecar"
  # Hermes' subPath is the dead mount until its liveness probe restarts it.
  deadline=$((SECONDS + 300))
  until [ "$(restarts container hermes)" -gt "$hermes_restarts" ]; do
    [ $SECONDS -lt $deadline ] || fail "Hermes' liveness probe never restarted it onto the new mount"
    sleep 2
  done
  k wait --for=condition=Ready "pod/$POD" --timeout=600s >/dev/null || fail "the pod never became Ready again"
  pass "Hermes' liveness probe restarted it onto the new mount, and the pod is Ready"
  k logs "$POD" -c agentfs >"$LOGS/sidecar-restarted.log" 2>&1
  grep -E '^(mounted|stacked|not built)' "$LOGS/sidecar-restarted.log" || true
  assert_contains "$(cat "$LOGS/sidecar-restarted.log")" "mounted volume hermes at /agentfs/workspace" "the restarted sidecar mounted the volume"
  hermes_check_not_built 2
  step "Hermes records through the new mount"
  hermes_check_skill recovered-skill
else
  step "a pod restart: not built is logged again, and Hermes' files stay"
  soul=$(in_hermes "cat $HERMES_DIR/SOUL.md")
  OLD=$POD
  if [ "$MODE" = csi ]; then
    # Scaled to zero, no host serves the volume: what it holds stays put
    # until the new host's start.
    k scale deployment/hermes --replicas=0
    wait_gone "$APP"
    database_at_its_last_point state.db
    k scale deployment/hermes --replicas=1
  else
    k delete pod "$POD" --wait --timeout=180s
  fi
  wait_ready
  [ "$POD" != "$OLD" ] || fail "the pod was not replaced"
  if [ "$MODE" = csi ]; then
    # The hosts pod's log holds every boot of the volume's host: the old
    # pod's went with it, and the new pod's view is a new host's.
    hermes_check_not_built 2
  else
    # A new pod's agentfs container has booted once.
    hermes_check_not_built 1
  fi
  assert_eq "$soul" "$(in_hermes "cat $HERMES_DIR/SOUL.md")" "Hermes reads the SOUL.md it had"
  hermes_check_skill recovered-skill
fi

step "e2e-hermes-kind $MODE passed"
