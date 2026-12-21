#!/usr/bin/env bash
# A seed patch's landing on the CSI driver, measured where it runs: the
# host keeper's container, which holds every volume's `agentfs host` of the
# node and their `git` children, under a 1 GiB memory limit
# (docs/performance.md, "Landing a patch"; docs/patches.md, "Landing a
# patch"). One kind node, the chart from this tree with its git server
# (charts/agentfs-csi/ci/server.yaml) as the home of two volumes on the
# class agentfs-server-home: `seed`, whose patches land, and `idle`, a
# second host beside it that serves throughout. Each line is one assertion:
#
#   a. the hosts container's cgroup holds the 1 GiB limit;
#   b. a producer's patch of $SEED_FILES new files (400 directories of 300
#      files of about 40 bytes each), pushed to the volume's inbox with its
#      producer login, lands when the pod starts again: the pod reads every
#      file and the last one's bytes, and the home's root holds it. The
#      hosts container's `anon` is sampled every 50 ms
#      (trees-figures.py --sample-cgroup) from the pod's start until the
#      home holds the landing, so the take's build and push are inside;
#   c. a re-seed of 1% of them ($RESEED_FILES files edited) lands the same
#      way, sampled the same way;
#   d. the kernel's own judge: no out-of-memory kill in the container
#      (memory.events) and no restart of it; the re-seed's sampled peak
#      under its bar (BAR_RESEED_MIB). The seed's peak is printed against
#      its own figure (BAR_SEED_MIB) and only warned about: it is mostly the
#      tree's resident state, so it gates nothing the landing alone holds.
#
# The figures go to $RUNNER_TEMP/seed-memory.json and the step summary.
# The bars come from measured runs, stated in docs/performance.md: the
# release before streamed landings (workflow_dispatch with image_ref) and
# the release with them.
#
# Needs docker, kind, kubectl, helm, curl, git, jq, python3 and sudo (the
# cgroup is read on the runner, as root), a kind cluster $KIND_CLUSTER
# (default agentfs-seed) made from ci/kind/cluster.yaml with the images
# agentfs:ci and agentfs-git-server:ci loaded, and FUSE on the host.
# Locally:
#
#   docker build -t agentfs:ci . && docker build -t agentfs-git-server:ci --build-arg AGENTFS_IMAGE=agentfs:ci examples/docker/git-server
#   kind create cluster --name agentfs-seed --config ci/kind/cluster.yaml --image "$KIND_NODE_IMAGE"
#   kind load docker-image agentfs:ci agentfs-git-server:ci --name agentfs-seed
#   ci/e2e-csi-seed-memory.sh        # ci/e2e-csi-seed-memory.sh diagnose after a failure

. "$(dirname "$0")/lib.sh"
. "$(dirname "$0")/tree-git-test-lib.sh"

DNS=agentfs-csi
APPS=agentfs-csi-e2e-seed
CHART=charts/agentfs-csi
VALUES=$CHART/ci/server.yaml
PLUGIN_LABEL=app.kubernetes.io/name=agentfs-csi-node
HOSTS_LABEL=app.kubernetes.io/name=agentfs-csi-hosts
SERVER=agentfs-git-server
HOST=$SERVER.$DNS.svc
INSTALL=local
PORT=18443
CLASS=agentfs-server-home
SEED_FILES=${SEED_FILES:-120000}
RESEED_FILES=$((SEED_FILES / 100))
# The bars, in MiB of the hosts container's sampled anon peak, from
# measured runs (docs/performance.md, "Landing a patch"): the re-seed's,
# which gates, is its figure with streamed landings (397 MiB) times 1.25,
# rounded up to 32 MiB; the seed's, a warning only, is its figure (830 MiB)
# with 8% above it, under the release before (940 MiB). The seed's peak is
# mostly the tree's resident state.
BAR_SEED_MIB=${BAR_SEED_MIB:-896}
BAR_RESEED_MIB=${BAR_RESEED_MIB:-512}
LIMIT=1073741824
WORK=$(mktemp -d)
CA=$WORK/ca.crt
FIGURES=${RUNNER_TEMP:-/tmp}/seed-memory.json
PF=
SAMPLER=
export GIT_TERMINAL_PROMPT=0

kd() { kubectl -n "$DNS" "$@"; }
ka() { kubectl -n "$APPS" "$@"; }

diagnose() {
  set +e
  step "diagnose"
  kubectl get nodes -o wide
  kubectl get pods -A -o wide
  ka get pvc,pods -o wide
  ka describe pods
  ka get events --sort-by=.lastTimestamp | tail -n 40
  kd get events --sort-by=.lastTimestamp | tail -n 40
  for pod in $(kd get pods -o name); do
    for c in agentfs-csi agentfs-csi-hosts git-server admin; do
      kd logs "$pod" -c "$c" --tail=200 2>/dev/null | sed "s|^|$pod/$c: |"
      kd logs "$pod" -c "$c" --previous --tail=100 2>/dev/null | sed "s|^|$pod/$c (previous): |"
    done
  done
  return 0
}

case "${1:-}" in
diagnose) diagnose; exit 0 ;;
"") ;;
*) echo "usage: $0 [diagnose]" >&2; exit 2 ;;
esac

cleanup() {
  [ -z "$PF" ] || kill "$PF" 2>/dev/null || true
  [ -z "$SAMPLER" ] || sudo kill "$SAMPLER" 2>/dev/null || true
  rm -rf "$WORK"
}
on_exit cleanup

until_ok() { # seconds message command...
  local deadline=$((SECONDS + $1)) message=$2
  shift 2
  until "$@" >/dev/null 2>&1; do
    [ $SECONDS -lt $deadline ] || fail "$message"
    sleep 2
  done
  pass "$message"
}

plugin() { kd get pod -l "$PLUGIN_LABEL" -o jsonpath='{.items[0].metadata.name}'; }
plugin_log() { agentfs_node_log "$(kd get pod "$(plugin)" -o jsonpath='{.spec.nodeName}')"; }
secret_field() { kd get secret "$1" -o jsonpath="{.data.$2}" | base64 -d; } # secret key
# git over the port-forward, by the Service's name, trusting the CA.
g() { # login git-args...
  local login=$1
  shift
  git -c "http.sslCAInfo=$CA" -c "http.curloptResolve=$HOST:$PORT:127.0.0.1" \
    -c "http.extraHeader=Authorization: Basic $(printf %s "$login" | base64 -w0)" "$@"
}
repo_url() { echo "https://$HOST:$PORT/git/$1.git"; }
inbox_url() { echo "https://$HOST:$PORT/inbox/$1.git"; }
port_forward() {
  [ -z "$PF" ] || kill "$PF" 2>/dev/null || true
  kd port-forward "svc/$SERVER" "$PORT:8443" >"$WORK/port-forward.log" 2>&1 &
  PF=$!
  until_ok 60 "kubectl port-forward reaches the Service over TLS" \
    curl -sS --cacert "$CA" --resolve "$HOST:$PORT:127.0.0.1" -o /dev/null "https://$HOST:$PORT/"
}
claim() { # claim
  ka apply -f - <<EOF
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: $1
spec:
  storageClassName: $CLASS
  accessModes: [ReadWriteOncePod]
  resources: { requests: { storage: 1Gi } }
EOF
}
pod_apply() { # claim
  ka apply -f - <<EOF
apiVersion: v1
kind: Pod
metadata:
  name: $1-writer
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
    - name: writer
      image: agentfs:ci
      imagePullPolicy: IfNotPresent
      command: [sh, -c, "trap 'exit 0' TERM; while :; do sleep 1; done"]
      securityContext:
        allowPrivilegeEscalation: false
        capabilities: { drop: [ALL] }
      volumeMounts:
        - { name: data, mountPath: /data, mountPropagation: HostToContainer }
  volumes:
    - name: data
      persistentVolumeClaim: { claimName: $1 }
EOF
}
pod_ready() { # claim
  ka wait --for=condition=Ready "pod/$1-writer" --timeout=900s >/dev/null ||
    fail "the pod on claim $1 never became Ready"
}
lefts() { # handle
  local said
  said=$(plugin_log 2>/dev/null)
  grep -cF "volume $1 left this node" <<<"$said" || true
}
left_since() { [ "$(lefts "$1")" -gt "$2" ]; } # handle count
# Deletes the pod on <claim> and waits for its volume's leaving to settle.
leave() { # claim handle
  local before
  before=$(lefts "$2")
  ka delete pod "$1-writer" --wait=true
  until_ok 300 "the plugin logs: volume $2 left this node" left_since "$2" "$before"
}
# <path>'s bytes on the home's root, read with the writer's login.
home_file() { # path
  rm -rf "$WORK/read.git"
  git init -q --bare "$WORK/read.git"
  g "$WRITER" --git-dir "$WORK/read.git" fetch -q "$(repo_url "$REPO")" "refs/agentfs/$VOL/v0/root:refs/read" || return 1
  git --git-dir "$WORK/read.git" show "refs/read:files/$(tree_git_fanned "$1")"
}
home_holds() { [ "$(home_file "$1" 2>/dev/null)" = "$2" ]; } # path bytes
# Seed file <i>'s path and bytes, as the patches below write them.
seed_path() { printf 'seed/d%03d/f%06d' $(($1 / 300)) "$1"; } # i
seed_bytes() { printf 'seed file %06d of the landing figure\n' "$1"; } # i
# Patch <n>: a producer's commit on the inbox's root writing every
# <every>th seed file (its bytes `edited ...` when <every> is over 1), built
# with git fast-import and pushed with the volume's producer login.
patch() { # n every what
  local n=$1 every=$2 what=$3
  PG=$WORK/producer.git
  rm -rf "$PG"
  git init -q --bare "$PG"
  g "$PRODUCER" --git-dir "$PG" fetch -q "$(inbox_url "$REPO")" "refs/agentfs/$VOL/v0/root:refs/root" ||
    fail "the producer login does not read the inbox's repository"
  python3 - "$SEED_FILES" "$every" "$what" "$(git --git-dir "$PG" rev-parse refs/root)" <<'PY' |
import hashlib, sys
files, every, what, base = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3], sys.argv[4]
out = sys.stdout.buffer
message = what.encode()
out.write(b"commit refs/heads/patch\ncommitter producer <producer@example.invalid> 1700000000 +0000\n")
out.write(b"data %d\n%s\nfrom %s\n" % (len(message), message, base.encode()))
for i in range(0, files, every):
    path = b"seed/d%03d/f%06d" % (i // 300, i)
    hex = hashlib.sha1(b"blob %d\0" % len(path) + path).hexdigest().encode()
    data = b"seed file %06d of the landing figure\n" % i
    if every > 1:
        data = b"edited " + data
    out.write(b"M 100644 inline files/%s/%s/%s\ndata %d\n%s\n" % (hex[:2], hex[2:4], path, len(data), data))
out.write(b"done\n")
PY
    git --git-dir "$PG" fast-import --quiet --done || fail "the $what was not built"
  g "$PRODUCER" --git-dir "$PG" push -q "$(inbox_url "$REPO")" \
    "refs/heads/patch:refs/agentfs/$VOL/v0/inbox/$(printf %010d "$n")" ||
    fail "the $what was refused"
  pass "the $what is queued in the inbox as patch $n"
}
# The hosts container's cgroup on the runner, found by its container id.
hosts_cgroup() {
  local pod id
  pod=$(kd get pod -l "$HOSTS_LABEL" -o jsonpath='{.items[0].metadata.name}')
  id=$(kd get pod "$pod" -o jsonpath='{.status.containerStatuses[?(@.name=="agentfs-csi-hosts")].containerID}')
  id=${id#*://}
  [ -n "$id" ] || return 1
  sudo find /sys/fs/cgroup -maxdepth 14 -type d -name "*$id*" -print -quit
}
hosts_restarts() {
  kd get pod -l "$HOSTS_LABEL" \
    -o jsonpath='{.items[0].status.containerStatuses[?(@.name=="agentfs-csi-hosts")].restartCount}'
}
sample_start() { # name
  sudo rm -f "$WORK/$1.stop" "$WORK/$1.json"
  sudo python3 "$(dirname "$0")/trees-figures.py" --sample-cgroup "$CGROUP" \
    --stop-file "$WORK/$1.stop" --peak-output "$WORK/$1.json" &
  SAMPLER=$!
}
# Stops the sampler and sets SAMPLED to its figures. Run in this shell, not
# a command substitution: only this shell can wait for the sampler.
sample_stop() { # name
  sudo touch "$WORK/$1.stop"
  wait "$SAMPLER" || fail "the $1 landing's memory was not sampled"
  SAMPLER=
  SAMPLED=$(sudo cat "$WORK/$1.json")
}
mib_of() { jq -r '(.peak_anon_kib / 1024 * 10 | round) / 10' <<<"$1"; } # sample json
# A landing: the pod on `seed` started, its patch landed before it serves,
# sampled until the home holds <path> as <bytes>. Sets LANDED (the sample)
# and LANDED_S (from the pod's start to the home holding the landing).
land() { # name path bytes
  local started=$SECONDS
  sample_start "$1"
  pod_apply seed
  pod_ready seed
  local ready_s=$((SECONDS - started))
  until_ok 900 "the home's root holds the $1 landing" home_holds "$2" "$3"
  LANDED_S=$((SECONDS - started))
  sample_stop "$1"
  LANDED=$SAMPLED
  echo "$1: pod Ready after ${ready_s}s, the home holds it after ${LANDED_S}s: $LANDED"
}

step "(a) install, the hosts container's limit"
kubectl apply -f deploy/csi/namespace.yaml
helm install agentfs-csi "$CHART" --namespace "$DNS" -f "$VALUES" --wait --timeout 5m \
  --set server.producerMaxBytes=268435456 \
  --set hosts.resources.limits.memory=1Gi
kd rollout status "statefulset/$SERVER" --timeout=180s
kd wait --for=condition=Ready pod -l "$PLUGIN_LABEL" --timeout=180s
kd wait --for=condition=Ready pod -l "$HOSTS_LABEL" --timeout=180s
kd get configmap agentfs-git-server-ca -o jsonpath='{.data.ca\.crt}' >"$CA"
port_forward
CGROUP=$(hosts_cgroup) || true
[ -n "$CGROUP" ] || fail "the hosts container's cgroup was not found under /sys/fs/cgroup"
echo "the hosts container's cgroup: $CGROUP"
assert_eq "$LIMIT" "$(sudo cat "$CGROUP/memory.max")" "the hosts container's cgroup holds the 1 GiB limit"
RESTARTS=$(hosts_restarts)
kubectl apply -f - <<EOF
apiVersion: v1
kind: Namespace
metadata:
  name: $APPS
  labels:
    pod-security.kubernetes.io/enforce: restricted
EOF
for c in seed idle; do claim "$c"; pod_apply "$c"; done
for c in seed idle; do pod_ready "$c"; done
pass "two volumes serve: seed, and idle, a second host beside it"
PV=$(ka get pvc seed -o jsonpath='{.spec.volumeName}')
VOL=$(pv_identity "$PV" .volume.name)
ID=$(kubectl get pv "$PV" -o jsonpath='{.spec.csi.volumeHandle}')
REPO=$INSTALL/$ID
WRITER="$(secret_field "agentfs-home-$PV" username):$(secret_field "agentfs-home-$PV" password)"
PRODUCER="$(secret_field "agentfs-home-$PV" producerUsername):$(secret_field "agentfs-home-$PV" producerPassword)"
leave seed "$ID"

step "(b) a seed of $SEED_FILES files"
patch 1 1 "seed patch"
last=$((SEED_FILES - 1))
land seed "$(seed_path "$last")" "$(seed_bytes "$last")"
SEED=$LANDED
SEED_S=$LANDED_S
assert_eq "$SEED_FILES" "$(ka exec seed-writer -- sh -c 'find /data/seed -type f | wc -l')" \
  "the pod reads all $SEED_FILES files"
assert_eq "$(seed_bytes "$last")" "$(ka exec seed-writer -- cat "/data/$(seed_path "$last")")" \
  "and the last one's bytes"
leave seed "$ID"

step "(c) a re-seed of $RESEED_FILES files"
patch 2 100 "re-seed patch"
edited=$((SEED_FILES - 100))
land re-seed "$(seed_path "$edited")" "edited $(seed_bytes "$edited")"
RESEED=$LANDED
RESEED_S=$LANDED_S
assert_eq "edited $(seed_bytes "$edited")" "$(ka exec seed-writer -- cat "/data/$(seed_path "$edited")")" \
  "the pod reads an edited file"
assert_eq "$(seed_bytes 1)" "$(ka exec seed-writer -- cat "/data/$(seed_path 1)")" \
  "and an unedited one"

step "(d) the kernel's judge and the bars"
seed_mib=$(mib_of "$SEED")
reseed_mib=$(mib_of "$RESEED")
jq -n --argjson seed "$SEED" --argjson reseed "$RESEED" \
  --arg files "$SEED_FILES" --arg reseed_files "$RESEED_FILES" \
  --arg seed_s "$SEED_S" --arg reseed_s "$RESEED_S" \
  --arg bar_seed "$BAR_SEED_MIB" --arg bar_reseed "$BAR_RESEED_MIB" \
  --arg peak "$(sudo cat "$CGROUP/memory.peak" 2>/dev/null || echo null)" \
  --arg image "$(docker image inspect --format '{{.Id}}' agentfs:ci 2>/dev/null || true)" \
  '{image: $image, limit_mib: 1024,
    seed: ($seed + {files: ($files | tonumber), seconds: ($seed_s | tonumber), bar_mib: ($bar_seed | tonumber)}),
    reseed: ($reseed + {files: ($reseed_files | tonumber), seconds: ($reseed_s | tonumber), bar_mib: ($bar_reseed | tonumber)}),
    memory_peak_bytes: ($peak | tonumber? // null)}' >"$FIGURES"
cat "$FIGURES"
if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
  {
    echo "### A seed's landing in the hosts container (1 GiB limit)"
    echo
    echo "| Landing | Files | Seconds | Sampled anon peak | Bar |"
    echo "|---|---|---|---|---|"
    echo "| seed | $SEED_FILES | $SEED_S | $seed_mib MiB | $BAR_SEED_MIB MiB (warns) |"
    echo "| re-seed | $RESEED_FILES | $RESEED_S | $reseed_mib MiB | $BAR_RESEED_MIB MiB |"
    echo
    echo "Image \`$(jq -r .image "$FIGURES")\`; memory.peak (page cache included) $(jq -r .memory_peak_bytes "$FIGURES") bytes."
  } >>"$GITHUB_STEP_SUMMARY"
fi
assert_eq 0 "$(jq -r .oom_kill <<<"$SEED")" "no out-of-memory kill in the hosts container through the seed"
assert_eq 0 "$(jq -r .oom_kill <<<"$RESEED")" "nor through the re-seed"
assert_eq "$RESTARTS" "$(hosts_restarts)" "the hosts container never restarted"
# The seed's figure warns, never fails: its peak is mostly the tree's
# resident state.
if python3 -c 'import sys; sys.exit(0 if float(sys.argv[1]) < float(sys.argv[2]) else 1)' "$seed_mib" "$BAR_SEED_MIB"; then
  echo "seed: sampled peak $seed_mib MiB, under its figure $BAR_SEED_MIB MiB (a warning only)"
else
  echo "::warning title=seed landing::the seed's sampled peak, $seed_mib MiB, is not under its figure, $BAR_SEED_MIB MiB (a warning only)"
fi
python3 -c 'import sys; sys.exit(0 if float(sys.argv[1]) < float(sys.argv[2]) else 1)' "$reseed_mib" "$BAR_RESEED_MIB" ||
  fail "the re-seed's sampled peak, $reseed_mib MiB, is not under its bar, $BAR_RESEED_MIB MiB"
pass "the re-seed's sampled peak, $reseed_mib MiB, is under its bar, $BAR_RESEED_MIB MiB"
pass "a seed's landing on the CSI driver"
