#!/usr/bin/env bash
# The files bridge end to end on kind (f8.yml, docs/bridge.md): the CSI
# chart with its git server (charts/agentfs-csi/ci/server.yaml), a claim
# that takes live patches and its pod, charts/agentfs-bridge, and a fake
# GitHub on the runner (ci/fake-github.py) reached at the kind network's
# gateway over HTTPS. Each check runs busybox, pinned by its digest, in the
# chart's checks namespace.
#
# The cases, numbered as in docs/bridge.md ("Tests"):
#   (1)  a save in the pod is projected onto the files branch;
#   (2)  an approved request lands live: the pod reads it, the request
#        shows merged, the files branch holds the request's tree;
#   (3)  approvals by the author, the bridge's bot, an App and another
#        user are refused: nothing lands;
#   (9)  a file the check refuses fails its check, an oversized set is too
#        large to check, a symlink is checked;
#   (10) the canary finds the sandbox open once its NetworkPolicy is gone,
#        and closed again once it is back.
# Cases (4) to (8) and (11) run in the library's and the loop's tests
# (crates/agentfs-bridge, crates/agentfs-service/src/bridge/driver/tests.rs)
# and not yet here; docs/bridge.md says which.
#
# Needs: a kind cluster from ci/kind-cluster.sh on ci/kind/calico.yaml, its
# network plugin Calico (ci/kind-calico.sh), with agentfs:ci and
# agentfs-git-server:ci loaded, helm, kubectl, docker, git, jq, openssl and
# python3.
#
#   ci/e2e-bridge.sh            # ci/e2e-bridge.sh diagnose after a failure
set -euo pipefail
cd "$(dirname "$0")/.."
. ci/lib.sh

DNS=agentfs-csi
APPS=bridge-apps
BNS=bridge
CHECKS=bridge-checks
REPO=e2e/config
APP_SLUG=agentfs-e2e
APP_ID=501
BOT_ID=9001
AUTHOR=1
APPROVER=2
OTHER_USER=7
PORT=18444
WORK=${WORK:-$(mktemp -d)}
mkdir -p "$WORK"
CA=$WORK/ca.crt
TOKEN_FILE=$WORK/token
FAKE_PID=
export GIT_TERMINAL_PROMPT=0

kd() { kubectl -n "$DNS" "$@"; }
ka() { kubectl -n "$APPS" "$@"; }
kb() { kubectl -n "$BNS" "$@"; }

gateway() {
  docker network inspect kind -f '{{range .IPAM.Config}}{{.Gateway}} {{end}}' |
    tr ' ' '\n' | grep -E '^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$' | sed -n 1p
}

diagnose() {
  set +e
  step "diagnose"
  kubectl get pods -A -o wide
  ka get pvc,pods -o wide
  kb get pods -o wide
  kubectl -n "$CHECKS" get jobs,pods,configmaps,networkpolicies -o wide
  kubectl -n "$CHECKS" get events --sort-by=.lastTimestamp | tail -n 40
  kb logs deploy/bridge --tail=300
  kb describe pods
  for node in $(kubectl get nodes -o name); do agentfs_node_log "${node#node/}" | tail -n 100; done
  [ ! -f "$WORK/fake.log" ] || tail -n 100 "$WORK/fake.log"
  return 0
}

case "${1:-}" in
diagnose) diagnose; exit 0 ;;
"") ;;
*) echo "usage: $0 [diagnose]" >&2; exit 2 ;;
esac

cleanup() {
  [ -z "$FAKE_PID" ] || kill "$FAKE_PID" 2>/dev/null || true
}
on_exit cleanup

until_ok() { # seconds message command...
  local deadline=$((SECONDS + $1)) message=$2
  shift 2
  until "$@" >/dev/null 2>&1; do
    [ $SECONDS -lt $deadline ] || fail "$message"
    sleep 3
  done
  pass "$message"
}

GW=$(gateway)
[ -n "$GW" ] || fail "no kind network gateway"
FAKE=https://$GW:$PORT

# The fake's own calls go straight to it, never through a proxy.
fake() { # method control [json]
  curl -fsS --noproxy '*' --cacert "$CA" -X "$1" "$FAKE/_fake/$2" ${3:+--data "$3"}
}
fgit() { # git-args...
  git -c "http.sslCAInfo=$CA" -c user.name=e2e -c user.email=e2e@example.invalid \
    -c "http.extraHeader=Authorization: Basic $(printf 'x-access-token:%s' "$(cat "$TOKEN_FILE")" | base64 -w0)" "$@"
}

step "a fake GitHub at $FAKE"
openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj "/CN=fake-github CA" \
  -keyout "$WORK/ca.key" -out "$CA" 2>/dev/null
openssl req -newkey rsa:2048 -nodes -subj "/CN=$GW" -keyout "$WORK/fake.key" -out "$WORK/fake.csr" 2>/dev/null
openssl x509 -req -in "$WORK/fake.csr" -CA "$CA" -CAkey "$WORK/ca.key" -CAcreateserial -days 1 \
  -extfile <(printf 'subjectAltName=IP:%s\n' "$GW") -out "$WORK/fake.crt" 2>/dev/null
echo ci-bridge-token-1 >"$TOKEN_FILE"
python3 -I ci/fake-github.py --port "$PORT" --cert "$WORK/fake.crt" --key "$WORK/fake.key" \
  --repos "$WORK/repos" --token-file "$TOKEN_FILE" >"$WORK/fake.log" 2>&1 &
FAKE_PID=$!
until_ok 30 "the fake GitHub answers" fake GET answers
fake POST app "{\"slug\":\"$APP_SLUG\",\"id\":$APP_ID,\"bot\":$BOT_ID}" >/dev/null
fake POST repo "{\"repo\":\"$REPO\"}" >/dev/null

step "busybox, pinned by its digest, for the checks"
require_docker_hub_mirror
docker pull -q busybox:1.37.0 >/dev/null
DIGEST=$(docker inspect --format '{{index .RepoDigests 0}}' busybox:1.37.0)
case "$DIGEST" in *@sha256:*) ;; *) fail "no digest for busybox: $DIGEST" ;; esac
BUSYBOX=docker.io/library/busybox@${DIGEST##*@}
pass "busybox is $BUSYBOX"

step "the CSI chart with its git server, which admits the bridge's namespace"
kubectl apply -f deploy/csi/namespace.yaml
helm install agentfs-csi charts/agentfs-csi --namespace "$DNS" -f charts/agentfs-csi/ci/server.yaml \
  --set-json "server.networkPolicy.extraPeers=[{\"namespaceSelector\":{\"matchLabels\":{\"kubernetes.io/metadata.name\":\"$BNS\"}}}]" \
  --wait --timeout 5m

step "a claim that takes live patches, and its pod"
kubectl create namespace "$APPS"
ka apply -f - <<EOF
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: config
  annotations:
    agentfs.mcurcio.github.io/live-patches: "true"
    agentfs.mcurcio.github.io/exclude: "*.log"
spec:
  storageClassName: agentfs-server-home
  accessModes: [ReadWriteOncePod]
  resources: { requests: { storage: 1Gi } }
---
apiVersion: v1
kind: Pod
metadata:
  name: writer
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
        - { name: data, mountPath: /data }
  volumes:
    - name: data
      persistentVolumeClaim: { claimName: config }
EOF
ka wait --for=condition=Ready pod/writer --timeout=180s
PV=$(ka get pvc config -o jsonpath='{.spec.volumeName}')
VOLUME=$(pv_identity "$PV" .volume.name)
pass "claim config is PV $PV, volume $VOLUME"

step "the bridge"
kubectl create namespace "$BNS"
kb create secret generic bridge-token --from-file=token="$TOKEN_FILE"
kb create configmap fake-github-ca --from-file=ca.crt="$CA"
cat >"$WORK/bridge.yaml" <<EOF
image:
  repository: agentfs
  tag: ci
volume:
  name: "$VOLUME"
  pv: "$PV"
  claim: "$APPS/config"
forge:
  url: "$FAKE"
  repository: "$REPO"
  branch: files
  approver: "$APPROVER"
  app: "$APP_SLUG"
  token:
    secretName: bridge-token
  ca:
    configMapName: fake-github-ca
check:
  image: "$BUSYBOX"
  tarImage: "$BUSYBOX"
  timeout: 2m
  namespace: "$CHECKS"
  command:
    - sh
    - -c
    - |
      if grep -r BAD . >/dev/null 2>&1; then echo "refused: BAD found" >/dev/termination-log; exit 1; fi
      echo "checked $(find . | wc -l) names, links: $(find . -type l | wc -l)" >/dev/termination-log
EOF
helm install bridge charts/agentfs-bridge --namespace "$BNS" -f "$WORK/bridge.yaml" --wait --timeout 3m
bridge_log() { kb logs deploy/bridge --tail=-1; }
log_has() { bridge_log | grep -F -- "$1" >/dev/null; }
until_ok 180 "the bridge found its volume" log_has "agentfs-bridge: volume $VOLUME"
until_ok 180 "the canary found the check sandbox closed" log_has "the canary found the check sandbox closed"

# The files branch's tree at its tip, and one file's content in it.
files_tip() { fgit ls-remote "$FAKE/$REPO.git" refs/heads/files | awk '{print $1}'; }
files_show() { # path
  fgit -C "$WORK/clone" fetch -q origin +refs/heads/files:refs/remotes/origin/files &&
    git -C "$WORK/clone" show "origin/files:$1"
}
files_is() { [ "$(files_show "$1" 2>/dev/null)" = "$2" ]; }
pod_reads() { [ "$(ka exec writer -- cat "/data/$1" 2>/dev/null)" = "$2" ]; }
comments() { fake GET "comments?repo=$REPO&number=$1" | jq -r '.[].body'; }
comment_has() { comments "$1" | grep -F -- "$2" >/dev/null; }
run_of() { # sha name: its conclusion
  fake GET "runs?repo=$REPO&sha=$1" | jq -r --arg n "$2" '.[] | select(.name == $n) | .conclusion' | sed -n 1p
}
run_is() { [ "$(run_of "$1" "$2")" = "$3" ]; }
run_text() { fake GET "runs?repo=$REPO&sha=$1" | jq -r --arg n "$2" '.[] | select(.name == $n) | .output.text'; }
merged() { [ "$(fake GET "pull?repo=$REPO&number=$1" | jq -r .merged)" = true ]; }
is_open() { [ "$(fake GET "pull?repo=$REPO&number=$1" | jq -r .state)" = open ]; }
# A request: a branch off the files branch with `change` run in it, pushed
# and opened by the author. Prints its number and head.
request() { # branch change
  fgit -C "$WORK/clone" fetch -q origin +refs/heads/files:refs/remotes/origin/files
  git -C "$WORK/clone" checkout -q -B "$1" origin/files
  (cd "$WORK/clone" && eval "$2")
  git -C "$WORK/clone" add -A
  fgit -C "$WORK/clone" commit -qm "$1"
  fgit -C "$WORK/clone" push -q origin "HEAD:refs/heads/$1"
  fake POST pulls "{\"repo\":\"$REPO\",\"head\":\"$1\",\"base\":\"files\",\"author\":$AUTHOR}" |
    jq -r '"\(.number) \(.head)"'
}
review() { # number user [type] [via_app]
  fake POST reviews "{\"repo\":\"$REPO\",\"number\":$1,\"user\":$2,\"type\":\"${3:-User}\",\"via_app\":${4:-false}}" >/dev/null
}

step "(1) a save is projected"
ka exec writer -- sh -c 'echo v1 >/data/config.txt'
files_made() { [ -n "$(files_tip)" ]; }
until_ok 240 "the files branch holds the pod's save" files_made
fgit clone -q -b files "$FAKE/$REPO.git" "$WORK/clone"
until_ok 240 "the files branch shows config.txt as the pod wrote it" files_is config.txt v1

step "(2) an approved request lands live"
read -r N1 H1 < <(request change-1 'echo v2 >config.txt')
until_ok 240 "request $N1 is previewed" run_is "$H1" agentfs-bridge/preview neutral
until_ok 300 "request $N1's check passed" run_is "$H1" agentfs-bridge/check success
assert_contains "$(run_text "$H1" agentfs-bridge/check)" "checked" "the check's termination message is posted"
sleep 2 # the approval comes after the preview's started_at
review "$N1" "$APPROVER"
until_ok 300 "the pod reads the landed request" pod_reads config.txt v2
until_ok 240 "request $N1 shows merged" merged "$N1"
until_ok 120 "request $N1 is reported landed" comment_has "$N1" "Landed in the volume"
assert_eq "$(git -C "$WORK/clone" rev-parse "$H1:config.txt")" \
  "$(fgit -C "$WORK/clone" fetch -q origin +refs/heads/files:refs/remotes/origin/files &&
    git -C "$WORK/clone" rev-parse origin/files:config.txt)" \
  "the files branch holds the request's config.txt"

step "(3) approvals that do not count are refused"
read -r N2 H2 < <(request change-2 'echo v3 >config.txt')
until_ok 300 "request $N2's check passed" run_is "$H2" agentfs-bridge/check success
sleep 2
review "$N2" "$AUTHOR"
review "$N2" "$BOT_ID" Bot
review "$N2" "$APPROVER" User true
review "$N2" "$OTHER_USER"
# Two forge polls and their cycles.
sleep 150
pod_reads config.txt v2 || fail "a refused approval landed request $N2"
is_open "$N2" || fail "request $N2 is no longer open"
comment_has "$N2" "Landed" && fail "request $N2 is reported landed"
pass "the author's, the bot's, an App's and another user's approvals land nothing"
fake POST "pulls/$N2/close?repo=$REPO" >/dev/null

step "(9) what the check refuses, what is too large, and a symlink"
read -r N3 H3 < <(request bad 'echo BAD >bad.txt')
until_ok 300 "request $N3's check failed" run_is "$H3" agentfs-bridge/check failure
until_ok 120 "request $N3 is reported failed" comment_has "$N3" "The check failed"
read -r N4 H4 < <(request big 'head -c 2000000 /dev/urandom >big.bin')
until_ok 300 "request $N4 is too large to check" run_is "$H4" agentfs-bridge/check failure
until_ok 120 "request $N4 is reported too large" comment_has "$N4" "too large to check"
read -r N5 H5 < <(request link 'ln -s config.txt link.txt')
until_ok 300 "request $N5's check passed" run_is "$H5" agentfs-bridge/check success
assert_contains "$(run_text "$H5" agentfs-bridge/check)" "links: 1" "the symlink reached the check as a symlink"
fake POST "pulls/$N3/close?repo=$REPO" >/dev/null
fake POST "pulls/$N4/close?repo=$REPO" >/dev/null
fake POST "pulls/$N5/close?repo=$REPO" >/dev/null

step "(10) the canary"
kubectl -n "$CHECKS" get networkpolicy deny-all -o json |
  jq 'del(.metadata.uid, .metadata.resourceVersion, .metadata.creationTimestamp, .metadata.generation, .metadata.managedFields)' \
    >"$WORK/deny-all.json"
kubectl -n "$CHECKS" delete networkpolicy deny-all
until_ok 240 "without its NetworkPolicy the canary finds the sandbox open" log_has "ALARM CheckSandboxOpen"
closed_before=$(bridge_log | grep -cF "the canary found the check sandbox closed" || true)
kubectl apply -f "$WORK/deny-all.json"
closed_again() { [ "$(bridge_log | grep -cF "the canary found the check sandbox closed" || true)" -gt "$closed_before" ]; }
until_ok 240 "with it back the canary finds the sandbox closed" closed_again

pass "e2e-bridge"
