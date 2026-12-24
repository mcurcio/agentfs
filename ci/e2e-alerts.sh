#!/usr/bin/env bash
# The example alert rules (deploy/alerts, docs/deployment.md "Alerts")
# against the real binary: a tree mount exports its metrics over OTLP
# straight into a real Prometheus (its OTLP receiver, default translation)
# that has deploy/alerts/agentfs.rules.yml loaded. Checks that
#
# - every metric the rules name exists in Prometheus under that name, but
#   those listed in NOT_CAUSED (below, each with its reason);
# - a promoted resource attribute (agentfs.volume) becomes a label;
# - AgentfsNotBuilt goes pending or firing for a volume whose operator
#   settings name a remote (capability alarms: its pushes run, its
#   failures are only logged);
# - a remote-backed volume's host whose home refuses its release exports
#   agentfs_home_unsettled_age_seconds, labelled with its home, above zero
#   (AgentfsHomeUnsettled's metric; its 15 minutes are promtool's to test),
#   says where it stands (agentfs_host_phase_age_seconds,
#   agentfs_host_step_age_seconds) and exports its volume's history lag,
#   and, started as the CSI driver starts a host whose mirror it could not
#   read (--dropped-remote), agentfs_remote_dropped naming that mirror;
#   once the home takes the release, the cache is kept, settled, until
#   `agentfs evict` (the node plugin's, once no PersistentVolume names the
#   volume) removes it.
#
# Needs PROMETHEUS (the prometheus binary, ci/install-prometheus.sh), curl,
# jq, python3, git, /dev/fuse and fusermount3. Runs as any user: the mount
# is --no-allow-other.

. "$(dirname "$0")/lib.sh"

: "${PROMETHEUS:?path of the prometheus binary}"
RULES=$PWD/deploy/alerts/agentfs.rules.yml
PROM=http://127.0.0.1:9090
# Named by the rules, not caused here. The recording engine's metrics: only
# the CSI driver runs that engine, and promtool's unit tests
# (deploy/alerts/agentfs.rules.test.yml) check their rules. And
# agentfs_telemetry_export_failures_total: a tree mount exports metrics only,
# so the one export that could fail is the one that would carry the count.
# And the files bridge's gauges: agentfs-bridge runs only in a cluster
# beside a forge, and promtool's unit tests check their rules.
RECORDING="agentfs_record_failures_total agentfs_commit_failures_total agentfs_journal_backlog
agentfs_repack_failures_total agentfs_reconcile_failures_total agentfs_front_service_failures_total
agentfs_push_oldest_unpushed_age_seconds agentfs_push_diverged agentfs_remote_misconfigured
agentfs_patch_blocked"
BRIDGE="agentfs_bridge_oldest_approved_seconds agentfs_bridge_projection_lag_seconds
agentfs_bridge_moved_in_a_row agentfs_bridge_volume_unreadable agentfs_bridge_forge_unreachable
agentfs_bridge_forge_skew_seconds agentfs_bridge_files_branch_diverged agentfs_bridge_canary"
NOT_CAUSED=$(echo $RECORDING $BRIDGE agentfs_telemetry_export_failures_total)
for name in $NOT_CAUSED; do
  grep -w "$name" "$RULES" >/dev/null || fail "NOT_CAUSED names $name, which no rule names"
done

PROM_DIR=$(mktemp -d)
cat >"$PROM_DIR/prometheus.yml" <<EOF
global:
  evaluation_interval: 1s
rule_files: ["$RULES"]
otlp:
  promote_resource_attributes: [agentfs.volume]
EOF
PROM_LOG=$PROM_DIR/prometheus.log
"$PROMETHEUS" --config.file="$PROM_DIR/prometheus.yml" --storage.tsdb.path="$PROM_DIR/data" \
  --web.listen-address=127.0.0.1:9090 --web.enable-otlp-receiver >"$PROM_LOG" 2>&1 &
PROM_PID=$!
on_exit 'kill "$PROM_PID" 2>/dev/null || true'
wait_for 60 curl -fs "$PROM/-/ready" || { cat "$PROM_LOG"; fail "prometheus never became ready"; }
pass "prometheus is ready with the rules loaded"

# Only metrics have an endpoint, so only metrics are exported.
export OTEL_EXPORTER_OTLP_METRICS_ENDPOINT=$PROM/api/v1/otlp/v1/metrics
export OTEL_METRIC_EXPORT_INTERVAL=500
export OTEL_SERVICE_NAME=agentfs

query() { # promql: prints the result vector as JSON
  curl -fsS "$PROM/api/v1/query" --data-urlencode "query=$1" | jq -c '.data.result'
}
has_series() { [ "$(query "$1" | jq length)" -gt 0 ]; }
alert_active() { # alertname: pending or firing
  curl -fsS "$PROM/api/v1/alerts" |
    jq -e --arg name "$1" '[.data.alerts[] | select(.labels.alertname == $name)] | length > 0' >/dev/null
}

WORK=$(mktemp -d)
STATE=$WORK/state
# A local path that does not exist: mirrored on every build, each push
# fails and is logged.
printf '[remote "origin"]\n\turl = %s/absent.git\n' "$WORK" >"$WORK/settings"
"$AGENTFS_BIN" --state "$STATE" init --volume alerts --include "$WORK/settings" >/dev/null
mkdir "$WORK/mnt"

step "a tree mount whose settings name a remote"
MOUNT_LOG=$WORK/mount.log
"$AGENTFS_BIN" --state "$STATE" mount "$WORK/mnt" --no-allow-other >"$MOUNT_LOG" 2>&1 &
MOUNT=$!
on_exit 'kill "$MOUNT" "$PROM_PID" 2>/dev/null || true'
wait_for 30 grep '^mounted volume alerts' "$MOUNT_LOG" || { cat "$MOUNT_LOG"; fail "the mount never served"; }
assert_contains "$(cat "$MOUNT_LOG")" "not built: remote.origin.url (alarms): " "the mount logs the remote as mirrored, its failures only logged"

step "a remote-backed volume whose home refuses its pushes"
# Made on a local home, then hosted by `agentfs host --home` (as the CSI
# driver's host keeper starts it: its standard input a listening Unix
# socket, its control socket, which the test connects to)
# from a cache under --cache. The plugin's `publish` is sent until the host
# serves; then a pre-receive hook refuses every push, and `unpublish` is
# sent, as a planned move does: the host's release of the line is refused,
# so its cache stays `leaving` and the host keeps exporting its metrics.
HOME_GIT=$WORK/home.git
git init -q --bare "$HOME_GIT"
printf '[remote "home"]\n\turl = %s\n' "$HOME_GIT" >"$WORK/home.conf"
made=$("$AGENTFS_BIN" --state "$WORK/made" init --volume homed --include "$WORK/home.conf" --home home)
HOME_ID=$(awk '$1 == "home" && $2 == "created" { print $3 }' <<<"$made")
[ -n "$HOME_ID" ] || fail "init --home printed no id: $made"
rm -rf "$WORK/made"
# The home refuses every push once the host serves: the hook is closed
# after the host's publish is answered `ok`.
CLOSED=$WORK/home-closed
printf '#!/bin/sh\n[ -e "%s" ] || exit 0\necho "refused for the alerts test" >&2\nexit 1\n' "$CLOSED" \
  >"$HOME_GIT/hooks/pre-receive"
chmod +x "$HOME_GIT/hooks/pre-receive"
HOST_LOG=$WORK/host.log
HOST_PID_FILE=$WORK/host.pid
PHASE=$WORK/node/caches/$HOME_ID/phase.json
# --state is not read by a home host.
python3 - "$HOST_PID_FILE" "$CLOSED" "$WORK/host.sock" "$AGENTFS_BIN" --state "$WORK/unused" host --launcher csi --volume homed \
  --home home --volume-id "$HOME_ID" --cache "$WORK/node" --include "$WORK/home.conf" --node node-a \
  --dropped-remote backup=missing \
  2>"$HOST_LOG" <<'PY' &
import json, socket, subprocess, sys, time
listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
listener.bind(sys.argv[3])
listener.listen()
host = subprocess.Popen(sys.argv[4:], stdin=listener, stdout=subprocess.DEVNULL)
listener.close()
ours = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
ours.connect(sys.argv[3])
with open(sys.argv[1], "w") as f:
    f.write(str(host.pid))
reader = ours.makefile("rb")
reader.readline()  # the hello, before anything is laid out
asked = 0
def ask(body):
    # One request, and its reply; None once the host has ended.
    global asked
    asked += 1
    try:
        ours.sendall((json.dumps({"id": asked, "body": body}) + "\n").encode())
    except BrokenPipeError:
        return None
    while True:
        line = reader.readline()
        if not line:
            return None
        reply = json.loads(line)
        if reply.get("id") == asked:
            return reply["body"]
pod = {"namespace": "alerts", "pod": "p", "pod_uid": "uid-1", "node": "node-a"}
# The kubelet's NodePublish, asked again until the host serves.
while True:
    reply = ask({"op": "publish", "pod": pod})
    if reply is None:
        sys.exit("the host ended before it served")
    if reply.get("phase", {}).get("answer") == "ok":
        break
    time.sleep(0.2)
open(sys.argv[2], "w").close()  # the home refuses from here
# The kubelet's NodeUnpublish, asked again until it is answered `ok`, or
# the host ends once its cache is settled.
while True:
    reply = ask({"op": "unpublish"})
    if reply is None or reply.get("phase", {}).get("answer") == "ok":
        break
    time.sleep(1)
# The end of a connection is no stop: the host is asked to stop.
ask({"op": "stop"})
while reader.readline():
    pass
sys.exit(host.wait())
PY
HOLDER=$!
on_exit 'kill "$(cat "$HOST_PID_FILE" 2>/dev/null)" "$HOLDER" "$MOUNT" "$PROM_PID" 2>/dev/null || true'
leaving() { jq -e '.phase.kind == "leaving"' "$PHASE" >/dev/null 2>&1; }
wait_for 60 leaving || { cat "$HOST_LOG"; cat "$PHASE"; fail "the cache never began leaving"; }
pass "the unpublished cache is leaving: the refusing home does not take its release"
wait_for 60 has_series 'agentfs_home_unsettled_age_seconds{agentfs_volume="homed",remote="home"} > 0' || {
  query 'agentfs_home_unsettled_age_seconds'
  cat "$HOST_LOG"
  fail "agentfs_home_unsettled_age_seconds did not rise for the refused home"
}
pass "agentfs_home_unsettled_age_seconds rises while the home lacks the volume's changes"

# Between two attempts no step is awaited, so the step's point comes and goes:
# any at all within the window will do.
for stands in \
  'agentfs_host_phase_age_seconds{agentfs_volume="homed",phase="leaving"} > 0' \
  'last_over_time(agentfs_host_step_age_seconds{agentfs_volume="homed"}[5m])' \
  'agentfs_history_unbuilt_age_seconds{agentfs_volume="homed"}' \
  'agentfs_stage_runs_total{agentfs_volume="homed",stage="journal_append"} > 0' \
  'agentfs_process_resident_memory_bytes{agentfs_volume="homed"} > 0'; do
  wait_for 30 has_series "$stands" || {
    query '{__name__=~"agentfs_.*",agentfs_volume="homed"}' | jq -c '.[] | [.metric, .value[1]]'
    fail "no series: $stands"
  }
done
pass "the leaving host exports its phase, its step, history's lag, its stages and its memory"

wait_for 30 has_series 'agentfs_remote_dropped{agentfs_volume="homed",remote="backup",reason="missing"} == 1' || {
  query 'agentfs_remote_dropped'
  fail "agentfs_remote_dropped does not name the mirror the host was started without"
}
pass "agentfs_remote_dropped names the volume, the mirror and its reason"

step "every metric the rules name is in Prometheus"
# agentfs_volume is a label (the promoted agentfs.volume), checked below.
NAMES=$(grep -o 'agentfs_[a-z_]*' "$RULES" | grep -v -x agentfs_volume | sort -u)
[ -n "$NAMES" ] || fail "no metric names found in $RULES"
for name in $NAMES; do
  case " $NOT_CAUSED " in
    *" $name "*) echo "skip $name (not caused here: see NOT_CAUSED)"; continue ;;
  esac
  wait_for 30 has_series "$name" || {
    echo "agentfs series in Prometheus:"
    query 'count by (__name__) ({__name__=~"agentfs_.*"})' | jq -r '.[].metric.__name__'
    fail "metric $name is not in Prometheus"
  }
  pass "metric $name"
done

step "a promoted resource attribute is a label"
wait_for 30 has_series 'agentfs_not_built{agentfs_volume="alerts",capability="alarms",job="agentfs"}' ||
  fail "no series labelled agentfs_volume and job: $(query agentfs_not_built)"
pass "agentfs.volume became agentfs_volume; service.name became job"

step "AgentfsNotBuilt is active"
wait_for 30 alert_active AgentfsNotBuilt || {
  curl -fsS "$PROM/api/v1/alerts" | jq -c '.data.alerts[].labels'
  fail "AgentfsNotBuilt did not fire"
}
pass "AgentfsNotBuilt"

kill -TERM "$MOUNT"
wait "$MOUNT" || { cat "$MOUNT_LOG"; fail "the mount did not exit cleanly"; }
# The home takes pushes again: the host's retry of its release lands, the
# cache settles and is kept on the node, and the host ends cleanly. Only
# `agentfs evict`, which the node plugin runs once no PersistentVolume names
# the volume, removes it.
rm "$HOME_GIT/hooks/pre-receive"
wait_for 150 sh -c "! kill -0 $HOLDER 2>/dev/null" || { cat "$HOST_LOG"; fail "the host did not end once its home took the pushes"; }
wait "$HOLDER" || { cat "$HOST_LOG"; fail "the host did not end cleanly once its home took the pushes"; }
assert_eq settled "$(jq -r '.phase.kind' "$PHASE")" "the released cache is kept on the node, settled"
evicted=$("$AGENTFS_BIN" evict --cache "$WORK/node" --volume-id "$HOME_ID" --node node-a) ||
  fail "agentfs evict did not remove the settled cache: $evicted"
assert_eq "evicted $HOME_ID" "$evicted" "agentfs evict removes the settled cache"
[ ! -e "$WORK/node/caches/$HOME_ID" ] || fail "the evicted cache is still on the node"
on_exit 'kill "$PROM_PID" 2>/dev/null || true'
pass "the mount drained"
