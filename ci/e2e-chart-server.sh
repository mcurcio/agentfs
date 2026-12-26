#!/usr/bin/env bash
# End-to-end test of the CSI chart's git server as a home (server.enabled,
# docs/helm.md "The git server", docs/csi.md "Remote-backed volumes") on a
# one-node kind cluster: the chart from this tree with
# charts/agentfs-csi/ci/server.yaml, its server on the cluster's default
# StorageClass with its default certificate, and the class
# agentfs-server-home (homeRemote: agentfs-server). Each volume has a
# repository and random logins of its own, over HTTPS. Each line is one
# assertion:
#
#   a. rendering: no node plugin container mounts a key-bearing object (no
#      Secret volume for the server's logins); the server's token reaches
#      its setup alone; nothing is made by lookup (two renders are equal);
#      the server's probes are GET /healthz and server.cgiWorkers reaches
#      it;
#      the TLS sources (existingSecret, cert-manager) render; the class
#      carries its four secret parameters;
#   b. TLS: plain HTTP is refused, the system's CAs refuse the certificate,
#      the CA in ConfigMap agentfs-git-server-ca verifies it;
#   c. a claim gets a repository <install>/<id>.git (<id> its identity's id,
#      the PV's handle) and a Secret agentfs-home-<pv> whose writer login
#      <id>-writer.1, alone in it, reaches it, and a Secret
#      agentfs-producer-<pv> holding the producer login <id>-producer.1
#      alone; the login file on the node is 0600; the pod's write reaches
#      the server after its leaving;
#   c2. a server mirror (serverMirror: "true", class agentfs-server-mirror):
#      a node-homed claim's pod's write reaches its plain repository
#      <install>/<id>.git with the writer login of its Secret;
#   c3. the shared class (remoteClass, agentfs-remote): a claim of $APPS
#      is homed on the server and mirrored to $APPS's remote (a release of
#      charts/agentfs-remote named after the namespace, no claimNamespaces:
#      its object admits $APPS alone), and the pod's write reaches that
#      remote's repository on the runner's git server; a claim of $OTHER,
#      which has no remote, is refused (`no-namespace-remote`, naming the
#      remote chart to install) and stays Pending, and nothing
#      reaches $APPS's repository from it; once $OTHER's remote is
#      installed, the claim binds and writes to its own repository alone;
#   d. two claims: volume 1's login is refused on volume 2's repository;
#   e. the install login: refused by git on a repository; the admin's
#      ensure answers an existing repository 200 with no login, refuses a
#      login it holds with another hash (409) and a volumeId that is not
#      the path's (400), and is forbidden under another install;
#   f. the hook (agentfs server-hook pre-receive): a root moved without
#      `line`, a deletion, a writer's inbox ref and refs outside the
#      volume's prefix are refused, and the root is unchanged;
#   g. a move: a new pod on the claim reads the old pod's write (the
#      host's leased line updates are accepted); the volume's login and
#      settings leave the node with it, and its cache stays there, settled;
#   h. a deleted claim: DeleteVolume revokes its logins (refused at once)
#      and keeps its repository and Secret, and the plugin's eviction
#      watch removes the volume's settled cache; ensure with the two
#      Secrets' hashes gives them back, a commit (/admin/v1/commit through nginx)
#      keeps the install login from adding another, and a static PV of the same identity
#      attaches the kept volume to a new claim whose pod reads the write;
#   i. a new default certificate is published and a new claim is made
#      with it; ref locks planted in a repository are gone after the
#      server's restart, and its log names each; a repository that lost
#      its objects stays closed while the others serve, its log line says
#      so, and a repair and `agentfs server-gate check` open it; a server
#      whose disk lost a write names no ref and takes no push;
#   j. admission: a class without its secret parameters is refused (the
#      shared class, its parameters from charts/agentfs-common, was
#      admitted at the install), and the node plugin's account may create
#      no Secret but a volume's login Secret naming its repository;
#   k. a second install (`install add`): its login creates only under its
#      own name, with the hash of a login made here, and that login
#      reaches nothing of the first's; `install rotate` refuses its old
#      login and serves the new one;
#   l. a writer's login rotated: `rotate finish` exits 75 while the pod
#      serves with generation 1, and finishes once the restarted pod
#      serves with generation 2 from the Secret, generation 1 then
#      refused; many blobs, more than server.producerMaxBytes together,
#      land in one stage of the writer's; a producer's patch, pushed to
#      /inbox with the login of agentfs-producer-<pv> alone (no writer
#      login in it), lands with the restarted pod's stage, and the producer
#      may not write the root; a volume of an older release (its producer
#      login in agentfs-home-<pv>, no agentfs-producer-<pv>) gets no
#      producer Secret at its publish, and the upgrade runbook's commands,
#      run as written, give it one with the same login, remove the old
#      keys, and check the login is held, naming it once a producer
#      rotation finished without it; the runbook's rotation fixes that;
#   m. the NetworkPolicy: on by default, admitting the node plugin alone
#      (every step above runs through it); a pod outside the
#      chart cannot connect to the server until it is one of
#      server.networkPolicy.extraPeers. kindnet, kind's CNI, enforces it.
#   n. a claim made while the server is down binds once it is back;
#   o. concurrency: while one push is held in its pre-receive hook past
#      60 s, another volume's ls-remote is answered, and the held push
#      gets its hook's answer, not nginx's timeout (its repository sends
#      no keepalive meanwhile, so nginx reads nothing for 70 s);
#   p. supervision: fcgiwrap killed, the container restarts (its log names
#      fcgiwrap), removes what a cut clean-up and push left in a repository, the pod
#      is Ready again and a writer's login reads its repository;
#   q. live patches (docs/patches.md "Live patches"): a claim annotated
#      live-patches: "true" has its repository give its producers the live
#      right; the writer's ref watch answers the list with its tag, waits
#      on that tag and answers 304, and refuses another volume's writer; a
#      live patch on the root its producer reads lands while the pod runs,
#      writing an untracked log and reading its config: the same pod, no
#      restart, reads the new config and writes on, and the server's root
#      holds it; a second live patch on the same parent is
#      held moved, naming the head it found, and changes nothing; a volume
#      whose claim did not ask refuses a live patch, naming the right; the
#      annotation cannot be removed.
#
# Needs docker, kind, kubectl, helm, curl, git, jq and openssl, a kind
# cluster $KIND_CLUSTER (default agentfs-server) made from
# ci/kind/cluster.yaml with the images agentfs:ci and agentfs-git-server:ci
# loaded, FUSE on the host, and the git server from ci/git-http-server.sh
# with GIT_SERVER_EXTRA_LISTEN=$(this script gateway). Locally:
#
#   docker build -t agentfs:ci . && docker build -t agentfs-git-server:ci --build-arg AGENTFS_IMAGE=agentfs:ci examples/docker/git-server
#   kind create cluster --name agentfs-server --config ci/kind/cluster.yaml --image "$KIND_NODE_IMAGE"
#   kind load docker-image agentfs:ci agentfs-git-server:ci --name agentfs-server
#   eval "$(GIT_SERVER_EXTRA_LISTEN=$(ci/e2e-chart-server.sh gateway) ci/git-http-server.sh start /tmp/git-server | sed 's/^/export /')"
#   ci/e2e-chart-server.sh        # ci/e2e-chart-server.sh diagnose after a failure

. "$(dirname "$0")/lib.sh"
. "$(dirname "$0")/tree-git-test-lib.sh"

DNS=agentfs-csi
APPS=agentfs-csi-e2e-server
# A namespace that has no remote of its own until (c3) installs one.
OTHER=agentfs-csi-e2e-server-other
# The runner's git server, as the node plugins reach it (ci/git-http-server.sh).
RUNNER_URL=https://git-server.agentfs-csi.svc.cluster.local:8443/git
CHART=charts/agentfs-csi
VALUES=$CHART/ci/server.yaml
PLUGIN_LABEL=app.kubernetes.io/name=agentfs-csi-node
NODE_STATE=/var/lib/agentfs-csi/node
SERVER=agentfs-git-server
HOST=$SERVER.$DNS.svc
INSTALL=local
PORT=18443
WORK=$(mktemp -d)
CA=$WORK/ca.crt
PF=
# A refused login fails git at once instead of prompting.
export GIT_TERMINAL_PROMPT=0

kd() { kubectl -n "$DNS" "$@"; }
# In $APPS, or in $IN when it is set (`IN=$OTHER claim ...`).
ka() { kubectl -n "${IN:-$APPS}" "$@"; }

gateway() {
  docker network inspect kind -f '{{range .IPAM.Config}}{{.Gateway}} {{end}}' |
    tr ' ' '\n' | grep -E '^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$' | sed -n 1p
}

diagnose() {
  set +e
  step "diagnose"
  kubectl get nodes -o wide
  kubectl get pods -A -o wide
  kubectl get pv,storageclass -o wide
  kd get statefulset,pvc,secret,configmap -o wide
  ka get pvc,pods -o wide
  kubectl -n "$OTHER" get pvc,pods,events -o wide
  ka describe pvc
  ka describe pods
  kd describe pod "$SERVER-0"
  ka get events --sort-by=.lastTimestamp | tail -n 40
  kd get events --sort-by=.lastTimestamp | tail -n 40
  for pod in $(kd get pods -o name); do
    for c in agentfs-csi agentfs-csi-hosts csi-provisioner setup git-server admin; do
      kd logs "$pod" -c "$c" --tail=200 2>/dev/null | sed "s|^|$pod/$c: |"
      kd logs "$pod" -c "$c" --previous --tail=100 2>/dev/null | sed "s|^|$pod/$c (previous): |"
    done
  done
  return 0
}

case "${1:-}" in
gateway) gateway; exit 0 ;;
diagnose) diagnose; exit 0 ;;
"") ;;
*) echo "usage: $0 [gateway|diagnose]" >&2; exit 2 ;;
esac

: "${GIT_SERVER_REPOS:?start ci/git-http-server.sh first}" "${GIT_SERVER_HTPASSWD:?}" "${GIT_SERVER_DIR:?}"

cleanup() {
  [ -z "$PF" ] || kill "$PF" 2>/dev/null || true
  rm -rf "$WORK"
}
on_exit cleanup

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
# Fails unless <command...> fails.
refused() { # message command...
  local message=$1
  shift
  if "$@" >"$WORK/refused.log" 2>&1; then
    fail "$message: it was accepted"
  fi
  pass "$message"
}

plugin() { kd get pod -l "$PLUGIN_LABEL" -o jsonpath='{.items[0].metadata.name}'; }
# The plugin's node's agentfs-csi logs: the plugin's and the hosts pod's.
plugin_log() { agentfs_node_log "$(kd get pod "$(plugin)" -o jsonpath='{.spec.nodeName}')"; }
render() { helm template agentfs-csi "$CHART" --namespace "$DNS" -f "$VALUES" "$@"; }

# A login: `<user>:<password>`, from a Secret's username and password.
secret_login() { # secret
  local user pass
  user=$(kd get secret "$1" -o jsonpath='{.data.username}' | base64 -d)
  pass=$(kd get secret "$1" -o jsonpath='{.data.password}' | base64 -d)
  printf '%s:%s' "$user" "$pass"
}
# A Secret's keys, sorted, on one line.
secret_keys() { # secret
  kd get secret "$1" -o json | jq -r '.data | keys | sort | join(" ")'
}
# git over the port-forward, by the Service's name, trusting the CA.
g() { # login git-args...
  local login=$1
  shift
  git -c "http.sslCAInfo=$CA" -c "http.curloptResolve=$HOST:$PORT:127.0.0.1" \
    -c "http.extraHeader=Authorization: Basic $(printf %s "$login" | base64 -w0)" "$@"
}
repo_url() { echo "https://$HOST:$PORT/git/$1.git"; } # <install>/<id>
inbox_url() { echo "https://$HOST:$PORT/inbox/$1.git"; } # <install>/<id>
# A ref's value on the server, read with <login>.
remote_ref() { # login repo ref
  local said
  said=$(g "$1" ls-remote "$(repo_url "$2")" "$3") || return 1
  awk '{print $1}' <<<"$said"
}
# A login's hash as the server holds it (server_home's LoginHash): {SSHA},
# salt = SHA-256("agentfs login salt" + password)[..8].
ssha() { # password
  python3 -c 'import base64, hashlib, sys
p = sys.argv[1].encode()
salt = hashlib.sha256(b"agentfs login salt" + p).digest()[:8]
print("{SSHA}" + base64.b64encode(hashlib.sha1(p + salt).digest() + salt).decode())' "$1"
}
# The `logins` of an ensure request: each `<user>:<password>` as its hash.
logins_json() { # login...
  local login out="" sep=""
  for login in "$@"; do
    out="$out$sep{\"user\":\"${login%%:*}\",\"hash\":\"$(ssha "${login#*:}")\"}"
    sep=,
  done
  echo "[$out]"
}
# POST /admin/v1/ensure with <login>: prints `<status> <body>`.
ensure() { # login install path volume volumeId [logins-json]
  local status
  status=$(curl -sS --cacert "$CA" --resolve "$HOST:$PORT:127.0.0.1" -u "$1" \
    -o "$WORK/ensure.json" -w '%{http_code}' -H 'content-type: application/json' \
    --data "{\"install\":\"$2\",\"path\":\"$3\",\"role\":\"home\",\"volume\":\"$4\",\"volumeId\":\"$5\",\"logins\":${6:-[]}}" \
    "https://$HOST:$PORT/admin/v1/ensure")
  echo "$status $(cat "$WORK/ensure.json")"
}
# POST /admin/v1/commit with <login>: prints `<status> <body>`.
commit() { # login install path logins-json
  local status
  status=$(curl -sS --cacert "$CA" --resolve "$HOST:$PORT:127.0.0.1" -u "$1" \
    -o "$WORK/commit.json" -w '%{http_code}' -H 'content-type: application/json' \
    --data "{\"install\":\"$2\",\"path\":\"$3\",\"logins\":$4}" \
    "https://$HOST:$PORT/admin/v1/commit")
  echo "$status $(cat "$WORK/commit.json")"
}
port_forward() {
  [ -z "$PF" ] || kill "$PF" 2>/dev/null || true
  kd port-forward "svc/$SERVER" "$PORT:8443" >"$WORK/port-forward.log" 2>&1 &
  PF=$!
  until_ok 60 "kubectl port-forward reaches the Service over TLS" \
    curl -sS --cacert "$CA" --resolve "$HOST:$PORT:127.0.0.1" -o /dev/null "https://$HOST:$PORT/"
}
fetch_ca() { kd get configmap agentfs-git-server-ca -o jsonpath='{.data.ca\.crt}' >"$CA"; }

# Whether <namespace>/<claim> has a ProvisioningFailed event naming <text>.
provisioning_failed() { # namespace claim text
  local said # captured first: grep closing a pipe would fail it (pipefail)
  said=$(kubectl -n "$1" get events --field-selector "involvedObject.name=$2,reason=ProvisioningFailed" \
    -o jsonpath='{range .items[*]}{.message}{"\n"}{end}') || return 1
  grep -qF -- "$3" <<<"$said"
}

# A claim on <class> and a pod `<claim>-writer` using it.
claim_and_pod() { # claim class
  claim "$1" "$2"
  pod "$1"
}
claim() { # claim class
  ka apply -f - <<EOF
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: $1
spec:
  storageClassName: $2
  accessModes: [ReadWriteOncePod]
  resources: { requests: { storage: 1Gi } }
EOF
}
pod() { # claim
  pod_apply "$1"
  pod_ready "$1"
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
  ka wait --for=condition=Ready "pod/$1-writer" --timeout=300s >/dev/null ||
    fail "the pod on claim $1 never became Ready"
}
# Deletes the pod on <claim> and waits for its volume's leaving to settle.
leave() { # claim handle
  local before
  before=$(lefts "$2")
  ka delete pod "$1-writer" --wait=true
  until_ok 180 "the plugin logs: volume $2 left this node" left_since "$2" "$before"
}
# How many times the plugin logged <pv>'s volume leaving this node.
lefts() { # handle
  local said # captured first: grep closing a pipe would fail it (pipefail)
  said=$(plugin_log 2>/dev/null)
  grep -cF "volume $1 left this node" <<<"$said" || true
}
left_since() { [ "$(lefts "$1")" -gt "$2" ]; } # handle count
# <path>'s content at <ref> of <repo> on the server, read with <login>.
server_file() { # login repo ref path
  rm -rf "$WORK/read.git"
  git init -q --bare "$WORK/read.git"
  g "$1" --git-dir "$WORK/read.git" fetch -q "$(repo_url "$2")" "$3:refs/read" || return 1
  git --git-dir "$WORK/read.git" show "refs/read:files/$(tree_git_fanned "$4")"
}
# The phase of <id>'s cache on the plugin's node (as lib.sh's cache_phase,
# through the plugin pod); nothing when the node holds no cache of it.
server_cache_phase() { # id
  kd exec "$(plugin)" -c agentfs-csi -- cat "$NODE_STATE/caches/$1/phase.json" 2>/dev/null |
    jq -r '.phase.kind' 2>/dev/null || true
}
pv_of() { ka get pvc "$1" -o jsonpath='{.spec.volumeName}'; }
handle_of() { kubectl get pv "$1" -o jsonpath='{.spec.csi.volumeHandle}'; } # pv

step "(a) rendering"
helm lint --strict "$CHART" -f "$VALUES"
off=$(helm template agentfs-csi "$CHART" --namespace "$DNS")
if grep -q "name: $SERVER$" <<<"$off"; then
  fail "with server.enabled false the chart renders a server object"
fi
pass "the server is off by default: no server object"
grep -q -- "--server-url" <<<"$off" && fail "with no server the node plugin is given --server-url"
pass "with no server the node plugin is given no server"
[ "$(render)" = "$(render)" ] || fail "two renders differ: the chart makes something at render time"
pass "two renders are equal: nothing is made by lookup"
rendered=$(render)
secrets=$(grep -A2 "^kind: Secret$" <<<"$rendered" | grep "name:" || true)
if grep -qE "name: agentfs-(git-server|home)" <<<"$secrets"; then
  fail "the chart renders a login Secret: the logins are made at run time"
fi
pass "the chart renders no login Secret"
node=$(render --show-only templates/node.yaml)
for secret in agentfs-git-server-install agentfs-home; do
  if grep -q "secretName: $secret" <<<"$node" || grep -q "name: $secret" <<<"$node"; then
    fail "the node plugin mounts Secret $secret"
  fi
done
pass "the node plugin mounts no login: it reads the install login per call, the kubelet hands it each volume's"
grep -q -- "--server-url=https://$HOST:8443" <<<"$node" || fail "the node plugin is not given the server's HTTPS URL"
pass "the node plugin is given --server-url=https://$HOST:8443"
server=$(render --show-only templates/server.yaml)
grep -q "automountServiceAccountToken: false" <<<"$server" || fail "the server pod automounts its token"
assert_eq 1 "$(grep -c "name: api-token, mountPath:" <<<"$server")" "the server's token is mounted into one container"
token_in=$(awk '/^        - name: /{c=$3} /name: api-token, mountPath:/{print c}' <<<"$server")
assert_eq setup "$token_in" "that container is the setup"
assert_eq 2 "$(grep -c 'httpGet: { path: /healthz, port: https, scheme: HTTPS }' <<<"$server")" \
  "the server's readiness and liveness probes are GET /healthz over HTTPS"
grep -q "tcpSocket" <<<"$server" && fail "the server keeps a TCP probe, which sees nginx alone"
pass "and no TCP probe"
workers=$(render --show-only templates/server.yaml --set server.cgiWorkers=5)
grep -A1 "name: GIT_SERVER_CGI_WORKERS" <<<"$workers" | grep 'value: "5"' >/dev/null ||
  fail "server.cgiWorkers does not reach the server's GIT_SERVER_CGI_WORKERS"
pass "server.cgiWorkers reaches the server's GIT_SERVER_CGI_WORKERS"
grep -q -- "--tls=generated" <<<"$server" || fail "the default certificate is not the setup's"
pass "by default the setup makes the certificate"
ext=$(render --show-only templates/server.yaml --set server.tls.existingSecret=mine)
grep -q -- "--tls=external" <<<"$ext" || fail "with server.tls.existingSecret the setup still makes a certificate"
grep -q "secretName: mine" <<<"$ext" || fail "with server.tls.existingSecret the server does not mount it"
pass "server.tls.existingSecret: the server serves that Secret"
cm=$(render --show-only templates/server.yaml --set server.tls.certManager.issuerRef.name=ca \
  --set server.tls.certManager.issuerRef.kind=Issuer --set 'server.tls.extraNames[0]=git.example.test')
grep -q "^kind: Certificate$" <<<"$cm" || fail "server.tls.certManager renders no Certificate"
grep -q "git.example.test" <<<"$cm" || fail "the Certificate lacks server.tls.extraNames"
grep -q "secretName: agentfs-git-server-tls" <<<"$cm" || fail "the Certificate's Secret is not the server's"
pass "server.tls.certManager: a Certificate for the Service's names and extraNames (rendered only)"
classes=$(render --show-only templates/storageclasses.yaml)
for p in "csi.storage.k8s.io/provisioner-secret-name: agentfs-git-server-install" \
  "csi.storage.k8s.io/node-publish-secret-name: agentfs-home-\${pv.name}"; do
  grep -qF "$p" <<<"$classes" || fail "the class agentfs-server-home lacks $p"
done
pass "the class agentfs-server-home carries the install login and each volume's"

policy=$(render --show-only templates/server.yaml | awk '/^kind: NetworkPolicy$/,/^---$/')
assert_eq "agentfs-csi-node agentfs-csi-hosts" \
  "$(sed -n 's/^ *app.kubernetes.io\/name: //p' <<<"$policy" | grep -v "^$SERVER$" | xargs)" \
  "the server's NetworkPolicy admits the node plugin and the hosts pod alone"
grep -q "port: 8443 }" <<<"$policy" || fail "the server's NetworkPolicy does not name the server's port"
pass "on the server's port"
no_policy=$(render --show-only templates/server.yaml --set server.networkPolicy.enabled=false)
if grep -q "^kind: NetworkPolicy$" <<<"$no_policy"; then
  fail "server.networkPolicy.enabled=false still renders the NetworkPolicy"
fi
pass "server.networkPolicy.enabled=false renders none"
extra=$(render --show-only templates/server.yaml --set-json 'server.networkPolicy.extraPeers=[{"ipBlock":{"cidr":"192.0.2.0/24"}}]')
grep -q "cidr: 192.0.2.0/24" <<<"$extra" || fail "server.networkPolicy.extraPeers are not admitted"
pass "server.networkPolicy.extraPeers are admitted"

step "(b) install, and TLS"
kubectl apply -f deploy/csi/namespace.yaml
helm install agentfs-csi "$CHART" --namespace "$DNS" -f "$VALUES" --wait --timeout 5m
kd rollout status "statefulset/$SERVER" --timeout=180s
kd wait --for=condition=Ready pod -l "$PLUGIN_LABEL" --timeout=180s
notes=$(helm get notes agentfs-csi --namespace "$DNS")
assert_contains "$notes" "https://$HOST:8443/git/$INSTALL/<volume>.git" "the notes name the repositories' URL"
fetch_ca
grep -q "BEGIN CERTIFICATE" "$CA" || fail "ConfigMap agentfs-git-server-ca holds no certificate"
pass "the setup published the CA"
INSTALL_LOGIN=$(secret_login agentfs-git-server-install)
assert_eq "$INSTALL" "${INSTALL_LOGIN%%:*}" "the setup published the install login, user $INSTALL"
port_forward
refused "plain HTTP is refused" git ls-remote "http://127.0.0.1:$PORT/git/$INSTALL/x.git"
refused "the system's CAs refuse the certificate" \
  git -c http.sslCAInfo=/etc/ssl/certs/ca-certificates.crt -c "http.curloptResolve=$HOST:$PORT:127.0.0.1" \
  ls-remote "$(repo_url "$INSTALL/x")"
grep -qi "certificate" "$WORK/refused.log" || fail "the refusal is not the certificate's: $(cat "$WORK/refused.log")"
pass "and the refusal names the certificate"
kubectl apply -f - <<EOF
apiVersion: v1
kind: Namespace
metadata:
  name: $APPS
  labels:
    pod-security.kubernetes.io/enforce: restricted
EOF

step "(c) a claim gets a repository and a login of its own"
claim_and_pod one agentfs-server-home
PV1=$(pv_of one)
VOL1=$(pv_identity "$PV1" .volume.name)
ID1=$(handle_of "$PV1")
REPO1=$INSTALL/$ID1
echo "volume $PV1: $REPO1 ($VOL1)"
assert_eq "$ID1 server $REPO1.git" \
  "$(pv_identity "$PV1" .volume.id) $(pv_identity "$PV1" .home.kind) $(pv_identity "$PV1" .home.path)" \
  "the PV's identity: its id the handle, its home the repository <install>/<id>.git"
# Kept for (h), which attaches the volume again by it.
IDENTITY1=$(kubectl get pv "$PV1" -o jsonpath='{.spec.csi.volumeAttributes.identity}')
assert_eq "agentfs-home-$PV1" "$(kubectl get pv "$PV1" -o jsonpath='{.spec.csi.nodePublishSecretRef.name}')" \
  "the PV names its own login, agentfs-home-<pv>"
LOGIN1=$(secret_login "agentfs-home-$PV1")
assert_eq "$ID1-writer.1" "${LOGIN1%%:*}" "Secret agentfs-home-$PV1 holds the volume's writer login"
assert_eq "$REPO1.git" "$(kd get secret "agentfs-home-$PV1" -o jsonpath='{.metadata.annotations.agentfs\.mcurcio\.github\.io/repository}')" \
  "and names its repository"
assert_eq "password username" "$(secret_keys "agentfs-home-$PV1")" "and holds the writer login alone"
PRODUCER1=$(secret_login "agentfs-producer-$PV1")
assert_eq "$ID1-producer.1" "${PRODUCER1%%:*}" "Secret agentfs-producer-$PV1 holds the volume's producer login"
assert_eq "password username" "$(secret_keys "agentfs-producer-$PV1")" "and it alone: no writer login"
assert_eq "$REPO1.git" "$(kd get secret "agentfs-producer-$PV1" -o jsonpath='{.metadata.annotations.agentfs\.mcurcio\.github\.io/repository}')" \
  "and names its repository"
kd exec "$SERVER-0" -c admin -- test -d "/srv/git/repos/$REPO1.git" || fail "the server has no repository $REPO1.git"
pass "the server has the repository $REPO1.git"
assert_eq 600 "$(kd exec "$(plugin)" -c agentfs-csi -- stat -c %a "$NODE_STATE/logins/$ID1")" \
  "the node keeps the volume's login under its node state, 0600"
[ -n "$(remote_ref "$LOGIN1" "$REPO1" "refs/agentfs/$VOL1/v0/root")" ] || fail "the login does not read $REPO1's root"
pass "the volume's login reads its repository's root"
refs=$(g "$LOGIN1" ls-remote --refs "$(repo_url "$REPO1")" | cut -f2)
if grep -v -E "^refs/(notes/)?agentfs/$VOL1/v0/" <<<"$refs"; then
  fail "the repository holds a ref outside the volume's prefix"
fi
pass "every ref of the repository is under the volume's prefix"
ka exec one-writer -- sh -c 'printf homed > /data/homed.txt'
leave one "$ID1"
assert_eq homed "$(server_file "$LOGIN1" "$REPO1" "refs/agentfs/$VOL1/v0/root" homed.txt)" \
  "the server holds the pod's write after its leaving"
assert_eq settled "$(server_cache_phase "$ID1")" "the volume left the node, its cache kept there, settled"

step "(c2) a server mirror: a node-homed volume reaches its repository"
claim_and_pod mirrored agentfs-server-mirror
PVM=$(pv_of mirrored)
VOLM=$(pv_identity "$PVM" .volume.name)
REPOM=$INSTALL/$(pv_identity "$PVM" .volume.id)
assert_eq node "$(pv_identity "$PVM" .home.kind)" "the mirrored volume is homed on its node"
LOGINM=$(secret_login "agentfs-home-$PVM")
kd exec "$SERVER-0" -c admin -- test -d "/srv/git/repos/$REPOM.git" || fail "the server has no repository $REPOM.git"
pass "the server has the mirror's repository $REPOM.git"
ka exec mirrored-writer -- sh -c 'printf mirrored > /data/mirrored.txt'
mirrored_on_server() {
  [ "$(server_file "$LOGINM" "$REPOM" "refs/agentfs/$VOLM/v0/root" mirrored.txt 2>/dev/null)" = mirrored ]
}
until_ok 180 "the server mirror holds the pod's write" mirrored_on_server
ka delete pod mirrored-writer --wait=true

step "(c3) the shared class: each namespace's claims reach its own remote alone"
# The runner's git server, reached by name through the kind network's
# gateway, with the login every namespace's remote here uses.
kubectl apply -f ci/k8s-csi/driver/git-server.yaml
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
  - name: https
    port: 8443
    protocol: TCP
endpoints:
  - addresses: ["$(gateway)"]
EOF
echo "agentfs:$(openssl passwd -apr1 ci-csi-password)" >"$GIT_SERVER_HTPASSWD"
for repo in "$APPS" "$OTHER"; do
  rm -rf "${GIT_SERVER_REPOS:?}/$repo.git"
  git init -q --bare "$GIT_SERVER_REPOS/$repo.git"
done
# <namespace>'s remote: charts/agentfs-remote named after it, with no
# claimNamespaces, its repository <namespace>.git on the runner's server.
namespace_remote() { # namespace
  helm_remote "$1" "$RUNNER_URL/$1.git" --set-json 'claimNamespaces=[]' \
    --set-file files.agentfsCAInfo="$GIT_SERVER_DIR/tls/ca.crt" >/dev/null
}
# Whether <namespace>'s repository on the runner's git server holds a
# volume's root whose <path> is <content> (docs/trees.md, "What a commit
# holds").
runner_has() { # namespace path content
  local git=(git --git-dir "$GIT_SERVER_REPOS/$1.git") ref
  ref=$("${git[@]}" for-each-ref --format='%(refname)' refs/agentfs/ | grep '/v0/root$' | sed -n 1p)
  [ -n "$ref" ] && [ "$("${git[@]}" show "$ref:files/$(tree_git_fanned "$2")" 2>/dev/null)" = "$3" ]
}
# Fails when <namespace>'s repository holds a ref outside <volume>'s prefix.
only_volume() { # namespace volume message
  if git --git-dir "$GIT_SERVER_REPOS/$1.git" for-each-ref --format='%(refname)' refs/agentfs/ |
    grep -v "^refs/agentfs/$2/"; then
    fail "$3: it holds another volume's refs"
  fi
  pass "$3"
}
namespace_remote "$APPS"
assert_eq "$APPS" "$(kd get secret "agentfs-remote-$APPS" -o jsonpath='{.data.claimNamespaces}' | base64 -d)" \
  "the remote of $APPS, with no claimNamespaces, admits $APPS alone"
kubectl apply -f - <<EOF
apiVersion: v1
kind: Namespace
metadata:
  name: $OTHER
  labels:
    pod-security.kubernetes.io/enforce: restricted
EOF
claim_and_pod shared agentfs-remote
PVS=$(pv_of shared)
VOLS=$(pv_identity "$PVS" .volume.name)
assert_eq server "$(pv_identity "$PVS" .home.kind)" "the shared class's claim is homed on the server"
assert_eq "$APPS" "$(kubectl get pv "$PVS" -o jsonpath='{.spec.csi.volumeAttributes.mirrors}')" \
  "its PV names the remote of its namespace, resolved at CreateVolume"
ka exec shared-writer -- sh -c 'printf shared > /data/shared.txt'
until_ok 180 "the runner's git server holds the write in $APPS.git, the remote of the claim's namespace" \
  runner_has "$APPS" shared.txt shared
IN=$OTHER claim elsewhere agentfs-remote
IN=$OTHER pod_apply elsewhere
until_ok 180 "a claim of $OTHER, which has no remote, is refused, told to install its namespace's remote" \
  provisioning_failed "$OTHER" elsewhere "install charts/agentfs-remote with name: $OTHER in the driver's namespace (no-namespace-remote, docs/runbooks/remote-objects.md)"
assert_eq Pending "$(IN=$OTHER ka get pvc elsewhere -o jsonpath='{.status.phase}')" "and stays Pending"
only_volume "$APPS" "$VOLS" "$APPS.git holds only its own claim's volume"
namespace_remote "$OTHER"
IN=$OTHER ka wait --for=condition=Ready pod/elsewhere-writer --timeout=300s >/dev/null ||
  fail "the claim of $OTHER never bound once its namespace's remote was installed"
pass "once $OTHER's remote is installed, its claim binds"
VOLO=$(pv_identity "$(IN=$OTHER pv_of elsewhere)" .volume.name)
IN=$OTHER ka exec elsewhere-writer -- sh -c 'printf elsewhere > /data/elsewhere.txt'
until_ok 180 "the runner's git server holds $OTHER's write in $OTHER.git" runner_has "$OTHER" elsewhere.txt elsewhere
only_volume "$OTHER" "$VOLO" "$OTHER.git holds only $OTHER's volume"
only_volume "$APPS" "$VOLS" "and nothing of $OTHER's volume reaches $APPS.git"
IN=$OTHER ka delete pod elsewhere-writer --wait=true
ka delete pod shared-writer --wait=true

step "(d) two claims: one volume's login reaches only its repository"
claim_and_pod two agentfs-server-home
PV2=$(pv_of two)
VOL2=$(pv_identity "$PV2" .volume.name)
ID2=$(handle_of "$PV2")
REPO2=$INSTALL/$ID2
LOGIN2=$(secret_login "agentfs-home-$PV2")
[ "$LOGIN1" != "$LOGIN2" ] || fail "two volumes have one login"
[ -n "$(remote_ref "$LOGIN2" "$REPO2" "refs/agentfs/$VOL2/v0/root")" ] || fail "volume 2's login does not read its root"
pass "volume 2's login reads its own repository"
refused "volume 1's login is refused on volume 2's repository" g "$LOGIN1" ls-remote "$(repo_url "$REPO2")"
refused "volume 2's login is refused on volume 1's repository" g "$LOGIN2" ls-remote "$(repo_url "$REPO1")"

step "(e) the install login"
refused "the install login is refused by git on a repository" g "$INSTALL_LOGIN" ls-remote "$(repo_url "$REPO1")"
said=$(ensure "$INSTALL_LOGIN" "$INSTALL" "$REPO1.git" "$VOL1" "$ID1")
assert_eq 200 "${said%% *}" "ensure of an existing repository answers 200"
grep -q "password" <<<"$said" && fail "ensure answered a password: $said"
pass "and no login crosses the network"
said=$(ensure "$INSTALL_LOGIN" "$INSTALL" "$REPO1.git" "$VOL1" "$ID1" "$(logins_json "$ID1-writer.1:not-its-password")")
assert_eq 409 "${said%% *}" "ensure of a login the server holds with another hash is refused"
LOGIN1=$(secret_login "agentfs-home-$PV1")
[ -n "$(remote_ref "$LOGIN1" "$REPO1" "refs/agentfs/$VOL1/v0/root")" ] || fail "the refused ensure changed the volume's login"
pass "and the login it holds still reads the repository"
said=$(ensure "$INSTALL_LOGIN" "$INSTALL" "$REPO1.git" "$VOL1" 00000000-0000-4000-8000-000000000000)
assert_eq 400 "${said%% *}" "ensure with a volumeId that is not the path's is refused"
said=$(ensure "$INSTALL_LOGIN" other-install "other-install/$ID1.git" "$VOL1" "$ID1")
assert_eq 403 "${said%% *}" "ensure under another install is forbidden"
said=$(ensure "x${INSTALL_LOGIN#?}" "$INSTALL" "$REPO1.git" "$VOL1" "$ID1")
assert_eq 401 "${said%% *}" "ensure with another user is unauthorized"

step "(f) the hook takes only the volume's own prefix, forward"
ROOT1=$(remote_ref "$LOGIN1" "$REPO1" "refs/agentfs/$VOL1/v0/root")
git init -q "$WORK/stray"
git -C "$WORK/stray" -c user.name=ci -c user.email=ci@example.invalid commit -q --allow-empty -m stray
push1() { g "$LOGIN1" -C "$WORK/stray" push "$(repo_url "$REPO1")" "$@"; }
refused "a non-fast-forward root is refused" push1 "+HEAD:refs/agentfs/$VOL1/v0/root"
refused "a deletion is refused" push1 ":refs/agentfs/$VOL1/v0/line"
refused "an inbox ref is refused" push1 "HEAD:refs/agentfs/$VOL1/v0/inbox/0000000001"
refused "another volume's prefix is refused" push1 "HEAD:refs/agentfs/$VOL2/v0/root"
grep -q "agentfs: push refused:" "$WORK/refused.log" || fail "the refusal is not the hook's: $(cat "$WORK/refused.log")"
assert_eq "$ROOT1" "$(remote_ref "$LOGIN1" "$REPO1" "refs/agentfs/$VOL1/v0/root")" "the root is unchanged"

step "(g) a move: a new pod reads the old pod's write"
pod one
assert_eq homed "$(ka exec one-writer -- cat /data/homed.txt)" "the new pod reads homed.txt"
ka exec one-writer -- sh -c 'printf moved > /data/moved.txt'
leave one "$ID1"
assert_eq moved "$(server_file "$LOGIN1" "$REPO1" "refs/agentfs/$VOL1/v0/root" moved.txt)" \
  "the server holds the new pod's write: its leased line updates landed"
kd exec "$(plugin)" -c agentfs-csi -- test ! -e "$NODE_STATE/logins/$ID1" ||
  fail "the volume left the node, and its login stayed there"
kd exec "$(plugin)" -c agentfs-csi -- test ! -e "$NODE_STATE/homes/$ID1.config" ||
  fail "the volume left the node, and its settings stayed there"
pass "a volume that left the node took its login and settings with it"

step "(h) a deleted claim: its logins revoked, its repository kept and attached again"
ka delete pvc one --wait=true
until_ok 120 "the PV $PV1 is gone" sh -c "! kubectl get pv $PV1"
# No PersistentVolume names the volume: the plugin's eviction watch removes
# its settled cache (`agentfs evict`), before the static PV below names it
# again.
no_cache1() { kd exec "$(plugin)" -c agentfs-csi -- test ! -e "$NODE_STATE/caches/$ID1"; }
until_ok 120 "the plugin's eviction watch evicts the deleted volume's settled cache" no_cache1
kept_line() { plugin_log | grep -F "kept volume $ID1 on agentfs-server: repository $REPO1.git kept, its logins revoked"; }
until_ok 30 "the plugin logs the volume kept on agentfs-server, its logins revoked" kept_line
kd get secret "agentfs-home-$PV1" >/dev/null || fail "the claim's deletion removed its Secret"
kd get secret "agentfs-producer-$PV1" >/dev/null || fail "the claim's deletion removed its producer Secret"
kd exec "$SERVER-0" -c admin -- test -d "/srv/git/repos/$REPO1.git" || fail "the claim's deletion removed its repository"
pass "the deleted claim's repository and Secrets are kept"
refused "the deleted claim's login is revoked" g "$LOGIN1" ls-remote "$(repo_url "$REPO1")"
refused "and its producer login" g "$PRODUCER1" ls-remote "$(inbox_url "$REPO1")"
# The kept volume attached again: its Secrets' logins given back to the
# server (ensure with their hashes), then a static PV of the same identity.
PRODUCER1=$(secret_login "agentfs-producer-$PV1")
said=$(ensure "$INSTALL_LOGIN" "$INSTALL" "$REPO1.git" "$VOL1" "$ID1" "$(logins_json "$LOGIN1" "$PRODUCER1")")
assert_eq 200 "${said%% *}" "ensure with the kept Secret's hashes gives its logins back"
[ -n "$(remote_ref "$LOGIN1" "$REPO1" "refs/agentfs/$VOL1/v0/root")" ] || fail "the given-back login does not read the repository"
pass "the given-back login reads the repository"
said=$(commit "$INSTALL_LOGIN" "$INSTALL" "$REPO1.git" "$(logins_json "$LOGIN1" "$PRODUCER1")")
assert_eq 200 "${said%% *}" "commit of the given-back logins answers 200"
said=$(ensure "$INSTALL_LOGIN" "$INSTALL" "$REPO1.git" "$VOL1" "$ID1" "$(logins_json "$ID1-writer.9:another-password")")
assert_eq 409 "${said%% *}" "and the install login adds no login beside committed ones"
kubectl apply -f - <<EOF
apiVersion: v1
kind: PersistentVolume
metadata:
  name: $PV1-again
spec:
  capacity: { storage: 1Gi }
  accessModes: [ReadWriteOncePod]
  persistentVolumeReclaimPolicy: Retain
  storageClassName: agentfs-server-home
  claimRef: { namespace: $APPS, name: again }
  csi:
    driver: agentfs.mcurcio.github.io
    volumeHandle: $ID1
    volumeAttributes:
      # The six keys a static PV carries (docs/csi.md "Static PVs"): the
      # identity, the class's remotes (no mirror; patches from the home)
      # and the default claim settings.
      identity: '$IDENTITY1'
      mirrors: ""
      patchRemote: agentfs-server
      exclude: ""
      attributes: ""
      sqlite: "true"
    nodePublishSecretRef: { name: agentfs-home-$PV1, namespace: $DNS }
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: again
  namespace: $APPS
spec:
  storageClassName: agentfs-server-home
  volumeName: $PV1-again
  accessModes: [ReadWriteOncePod]
  resources: { requests: { storage: 1Gi } }
EOF
pod again
assert_eq moved "$(ka exec again-writer -- cat /data/moved.txt)" "the attached claim's pod reads the kept history"
leave again "$ID1"

step "(i) a new default certificate"
# A new default certificate: its names' record removed, the pod restarted.
OLD_CA=$(cat "$CA")
kd exec "$SERVER-0" -c admin -- rm /srv/git/tls/names
# Ref locks a push cut short by a stop would leave: the restart's
# check removes them before the repository opens.
LOCKS="/srv/git/repos/$REPO2.git/refs/agentfs/$VOL2/v0/root.lock /srv/git/repos/$REPO2.git/packed-refs.lock"
kd exec "$SERVER-0" -c admin -- sh -c "touch $LOCKS"
# Damage in the mirror's repository, whose pod is gone: its objects away.
MIRROR_GIT=/srv/git/repos/$REPOM.git
kd exec "$SERVER-0" -c admin -- sh -c "mv $MIRROR_GIT/objects $MIRROR_GIT/objects.away && mkdir -m 2775 $MIRROR_GIT/objects"
kd delete pod "$SERVER-0" --wait=true
kd wait --for=condition=Ready "pod/$SERVER-0" --timeout=180s >/dev/null || fail "the server never came back"
server_says() { kd logs "$SERVER-0" -c git-server | grep -F "$1" >/dev/null; }
until_ok 60 "volume 2's repository is found whole and open" server_says "agentfs: $REPO2.git is whole and open"
kd exec "$SERVER-0" -c admin -- sh -c "for l in $LOCKS; do test ! -e \$l || exit 1; done" ||
  fail "a planted ref lock outlived the server's restart"
for lock in $LOCKS; do
  server_says "agentfs: $REPO2.git: removed $lock" || fail "the check did not name $lock"
done
pass "the check removed and named each planted ref lock"
fetch_ca
[ "$(cat "$CA")" != "$OLD_CA" ] || fail "the setup did not publish a new CA"
pass "the setup made a new certificate and published its CA"
port_forward
until_ok 60 "the mirror's repository, its objects gone, is found damaged" \
  server_says "agentfs: repository damaged: $REPOM.git: "
refused "a damaged repository answers nobody" g "$LOGINM" ls-remote "$(repo_url "$REPOM")"
grep -q 503 "$WORK/refused.log" || fail "the refusal is not a 503: $(cat "$WORK/refused.log")"
g "$LOGIN2" ls-remote "$(repo_url "$REPO2")" >/dev/null || fail "volume 2's repository does not serve beside the damaged one"
pass "volume 2's repository serves beside it"
gate_check() { kd exec "$SERVER-0" -c git-server -- agentfs server-gate check "$REPOM"; }
refused "a check by hand leaves it closed" gate_check
kd exec "$SERVER-0" -c admin -- sh -c "rmdir $MIRROR_GIT/objects && mv $MIRROR_GIT/objects.away $MIRROR_GIT/objects"
gate_check || fail "the repaired repository did not open"
g "$LOGINM" ls-remote "$(repo_url "$REPOM")" >/dev/null || fail "the repaired repository does not serve"
pass "repaired and checked by hand, it serves again"
# What the first failed sync of the disk leaves, in either container.
CLOSED=/run/git-server/admin/closed
kd exec "$SERVER-0" -c admin -- sh -c "echo planted >$CLOSED"
refused "a server whose disk lost a write answers nobody" g "$LOGIN2" ls-remote "$(repo_url "$REPO2")"
grep -q 503 "$WORK/refused.log" || fail "the refusal is not a 503: $(cat "$WORK/refused.log")"
kd exec "$SERVER-0" -c git-server -- rm "$CLOSED"
g "$LOGIN2" ls-remote "$(repo_url "$REPO2")" >/dev/null || fail "volume 2's repository does not serve once the server is open"
claim_and_pod three agentfs-server-home
pass "a claim is made and served once the nodes read the new CA"
PV3=$(pv_of three)
ka delete pod three-writer --wait=true

step "(j) admission"
refused "a class on the server without its secret parameters is refused" kubectl apply -f - <<EOF
apiVersion: storage.k8s.io/v1
kind: StorageClass
metadata:
  name: agentfs-server-bare
provisioner: agentfs.mcurcio.github.io
reclaimPolicy: Delete
volumeBindingMode: WaitForFirstConsumer
parameters:
  homeRemote: agentfs-server
EOF
grep -q "must name the install login" "$WORK/refused.log" || fail "the refusal is not the class policy's: $(cat "$WORK/refused.log")"
assert_eq agentfs-server "$(kubectl get storageclass agentfs-remote -o jsonpath='{.parameters.homeRemote}')" \
  "the shared class on the server, made by the install, was admitted through the same policy"
AS_NODE=(--as "system:serviceaccount:$DNS:agentfs-csi-node")
assert_eq no "$(kd auth can-i get secrets "${AS_NODE[@]}" || true)" \
  "the node plugin's account may not read a Secret: a create never reads a volume's login back"
refused "the node plugin's account may not create another Secret" \
  kd create secret generic not-a-home --from-literal=a=b "${AS_NODE[@]}"
refused "nor a home's Secret that names no repository" \
  kd create secret generic agentfs-home-pvc-x --from-literal=username=a --from-literal=password=b "${AS_NODE[@]}"
refused "nor a producer's Secret that names no repository" \
  kd create secret generic agentfs-producer-pvc-x --from-literal=username=a --from-literal=password=b "${AS_NODE[@]}"

step "(k) a second install"
EAST=$(kd exec "$SERVER-0" -c admin -- agentfs-csi server-admin install add east)
EAST_LOGIN="$(sed -n 's/^username=//p' <<<"$EAST"):$(sed -n 's/^password=//p' <<<"$EAST")"
assert_eq east "${EAST_LOGIN%%:*}" "install add prints the install's login"
refused "a taken install name is refused" kd exec "$SERVER-0" -c admin -- agentfs-csi server-admin install add east
PROBE=6f1c2a3b-4d5e-4f60-8172-839405162738
EAST_VOL="$PROBE-writer.1:$(head -c 32 /dev/urandom | base64 -w0 | tr '+/' '-_' | tr -d =)"
said=$(ensure "$EAST_LOGIN" east "east/$PROBE.git" probe "$PROBE" "$(logins_json "$EAST_VOL")")
assert_eq 201 "${said%% *}" "the second install creates a repository under its own name, with a login's hash"
said=$(ensure "$EAST_LOGIN" "$INSTALL" "$REPO2.git" "$VOL2" "$ID2")
assert_eq 403 "${said%% *}" "the second install's login is forbidden under the first"
refused "its volume's login is refused on the first install's repository" \
  g "$EAST_VOL" ls-remote "$(repo_url "$REPO2")"
g "$EAST_VOL" ls-remote "$(repo_url "east/$PROBE")" >/dev/null || fail "east/$PROBE's login does not reach its repository"
pass "east/$PROBE's login reaches its own repository"
ROT=$(kd exec "$SERVER-0" -c admin -- agentfs-csi server-admin install rotate east)
ROT_LOGIN="$(sed -n 's/^username=//p' <<<"$ROT"):$(sed -n 's/^password=//p' <<<"$ROT")"
said=$(ensure "$EAST_LOGIN" east "east/$PROBE.git" probe "$PROBE")
assert_eq 401 "${said%% *}" "a rotated install login refuses the old one"
said=$(ensure "$ROT_LOGIN" east "east/$PROBE.git" probe "$PROBE")
assert_eq 200 "${said%% *}" "and serves the new one"

step "(l) a rotation, a stage of many blobs, and a producer's patch"
# Generation 2 of volume 2's writer begins while its pod serves with 1.
ROTATED=$(kd exec "$SERVER-0" -c admin -- agentfs-csi server-admin rotate begin --repository "$REPO2.git" --kind writer)
NEW2="$(sed -n 's/^username=//p' <<<"$ROTATED"):$(sed -n 's/^password=//p' <<<"$ROTATED")"
assert_eq "$ID2-writer.2" "${NEW2%%:*}" "rotate begin prints generation 2's login"
finish2() { kd exec "$SERVER-0" -c admin -- agentfs-csi server-admin rotate finish --repository "$REPO2.git" --kind writer; }
status=0
finish2 || status=$?
assert_eq 75 "$status" "rotate finish is pending while the pod serves with generation 1"
# The operator's step: the new login in the Secret, for the next pod.
kd patch secret "agentfs-home-$PV2" --type merge \
  -p "{\"stringData\":{\"username\":\"${NEW2%%:*}\",\"password\":\"${NEW2#*:}\"}}"
# Many blobs, each under server.producerMaxBytes (1 MiB here) and 8 MiB
# together, written at once: the writer's location has no body bound.
ka exec two-writer -- sh -c 'mkdir /data/blobs && for i in $(seq 64); do head -c 131072 /dev/urandom >/data/blobs/$i.bin; done'
leave two "$ID2"
rm -rf "$WORK/read.git"
git init -q --bare "$WORK/read.git"
g "$NEW2" --git-dir "$WORK/read.git" fetch -q "$(repo_url "$REPO2")" "refs/agentfs/$VOL2/v0/root:refs/read" ||
  fail "generation 2's login does not read the repository"
blobs=$(git --git-dir "$WORK/read.git" ls-tree -r --name-only refs/read files)
assert_eq 64 "$(grep -c '/blobs/[0-9]*\.bin$' <<<"$blobs" || true)" "the server holds all 64 blobs"
# A producer's patch, built with plain git on the root and pushed to the
# inbox with the volume's producer login, read from its producer Secret
# alone: what an integrator granted `get` on that one Secret holds.
assert_eq "password username" "$(secret_keys "agentfs-producer-$PV2")" "the producer Secret holds no writer login"
PRODUCER2=$(secret_login "agentfs-producer-$PV2")
assert_eq "$ID2-producer.1" "${PRODUCER2%%:*}" "its login is volume 2's producer"
refused "the producer login is refused on the writers' location" g "$PRODUCER2" ls-remote "$(repo_url "$REPO2")"
PG="$WORK/producer.git"
rm -rf "$PG"
git init -q --bare "$PG"
g "$PRODUCER2" --git-dir "$PG" fetch -q "$(inbox_url "$REPO2")" "refs/agentfs/$VOL2/v0/root:refs/root" ||
  fail "the producer login does not read the inbox's repository"
blob=$(printf patched | git --git-dir "$PG" hash-object -w --stdin)
export GIT_INDEX_FILE="$WORK/producer.index"
git --git-dir "$PG" read-tree refs/root
git --git-dir "$PG" update-index --add --cacheinfo "100644,$blob,files/$(tree_git_fanned patched.txt)"
tree=$(git --git-dir "$PG" write-tree)
unset GIT_INDEX_FILE
patch=$(git --git-dir "$PG" -c user.name=producer -c user.email=producer@example.invalid \
  commit-tree "$tree" -p refs/root -m "a producer's patch")
refused "a producer may not write the root" \
  g "$PRODUCER2" --git-dir "$PG" push "$(inbox_url "$REPO2")" "$patch:refs/agentfs/$VOL2/v0/root"
g "$PRODUCER2" --git-dir "$PG" push -q "$(inbox_url "$REPO2")" "$patch:refs/agentfs/$VOL2/v0/inbox/0000000001" ||
  fail "the producer's patch was refused"
pass "the producer's patch is queued in the inbox"
# Volume 2 laid out as a release before the producer Secret left it (the
# upgrade's case, docs/runbooks/upgrading-the-csi-driver.md): its producer
# login beside the writer's in agentfs-home-<pv>, and no producer Secret.
# The driver moves nothing: the runbook's steps do, run here as written.
kd patch secret "agentfs-home-$PV2" --type merge \
  -p "{\"stringData\":{\"producerUsername\":\"${PRODUCER2%%:*}\",\"producerPassword\":\"${PRODUCER2#*:}\"}}"
kd delete secret "agentfs-producer-$PV2"
# The restarted pod: generation 2 from the Secret, the patch landed by
# its lay-out, before its view opens.
pod two
assert_eq patched "$(ka exec two-writer -- cat /data/patched.txt)" "the restarted pod reads the producer's patch"
refused "a publish makes no producer Secret: only the runbook does" kd get secret "agentfs-producer-$PV2"
run_block upgrading-the-csi-driver.md producer-secrets
assert_eq "$PRODUCER2" "$(secret_login "agentfs-producer-$PV2")" "the runbook's loop makes the producer Secret with the login the older Secret held"
assert_eq "password username" "$(secret_keys "agentfs-producer-$PV2")" "and it alone"
assert_eq "$REPO2.git" "$(kd get secret "agentfs-producer-$PV2" -o jsonpath='{.metadata.annotations.agentfs\.mcurcio\.github\.io/repository}')" \
  "annotated with its repository"
g "$PRODUCER2" ls-remote "$(inbox_url "$REPO2")" >/dev/null || fail "the upgraded producer Secret's login does not reach the inbox"
pass "the upgraded producer Secret's login reaches the inbox"
run_block upgrading-the-csi-driver.md producer-secrets
pass "the loop runs again, passing over the volume it gave a producer Secret"
run_block upgrading-the-csi-driver.md producer-old-keys
assert_eq "password username" "$(secret_keys "agentfs-home-$PV2")" "the runbook removes the old keys from the writer's Secret"
run_block home-server.md admin
# The check's block, run here with its output read.
checked=$(eval "$(runbook_block upgrading-the-csi-driver.md producer-check)")
assert_eq "" "$(grep -F "agentfs-producer-$PV2" <<<"$checked" || true)" "the check passes volume 2's producer Secret"
# The accepted race's outcome, made by hand: the server no longer holds
# the login the producer Secret names. A rotation finished without its
# login written to the Secret does just that (never do it: runbook).
kd exec "$SERVER-0" -c admin -- agentfs-csi server-admin rotate begin --repository "$REPO2.git" --kind producer >/dev/null
kd exec "$SERVER-0" -c admin -- agentfs-csi server-admin rotate finish --repository "$REPO2.git" --kind producer >/dev/null
checked=$(eval "$(runbook_block upgrading-the-csi-driver.md producer-check)")
assert_contains "$checked" "agentfs-producer-$PV2: ${PRODUCER2%%:*} is not held on $REPO2.git: rotate it" \
  "the check names the producer Secret whose login the server lost"
# The remedy, as the runbook says: begin, the new login into the Secret,
# then finish.
ROTATEDP=$(kd exec "$SERVER-0" -c admin -- agentfs-csi server-admin rotate begin --repository "$REPO2.git" --kind producer)
kd patch secret "agentfs-producer-$PV2" --type merge -p "{\"stringData\":{\
\"username\":\"$(sed -n 's/^username=//p' <<<"$ROTATEDP")\",\
\"password\":\"$(sed -n 's/^password=//p' <<<"$ROTATEDP")\"}}"
kd exec "$SERVER-0" -c admin -- agentfs-csi server-admin rotate finish --repository "$REPO2.git" --kind producer >/dev/null
PRODUCER2=$(secret_login "agentfs-producer-$PV2")
assert_eq "$ID2-producer.3" "${PRODUCER2%%:*}" "the rotation's login is in the producer Secret"
checked=$(eval "$(runbook_block upgrading-the-csi-driver.md producer-check)")
assert_eq "" "$(grep -F "agentfs-producer-$PV2" <<<"$checked" || true)" "and the check passes it again"
g "$PRODUCER2" ls-remote "$(inbox_url "$REPO2")" >/dev/null || fail "the rotated producer login does not reach the inbox"
pass "the rotated producer login reaches the inbox"
assert_eq 64 "$(ka exec two-writer -- ls /data/blobs | wc -l)" "and the 64 blobs"
until_ok 60 "rotate finish completes once the restarted pod moved the line" finish2
refused "generation 1's login is removed" g "$LOGIN2" ls-remote "$(repo_url "$REPO2")"
LOGIN2=$NEW2
[ -n "$(remote_ref "$LOGIN2" "$REPO2" "refs/agentfs/$VOL2/v0/root")" ] || fail "generation 2's login does not read the root"
pass "generation 2 serves the volume"

step "(m) the NetworkPolicy"
ka apply -f - <<EOF
apiVersion: v1
kind: Pod
metadata:
  name: probe
spec:
  automountServiceAccountToken: false
  terminationGracePeriodSeconds: 5
  securityContext:
    runAsNonRoot: true
    runAsUser: 10000
    runAsGroup: 10000
    seccompProfile: { type: RuntimeDefault }
  containers:
    - name: probe
      image: agentfs:ci
      imagePullPolicy: IfNotPresent
      command: [sh, -c, "trap 'exit 0' TERM; while :; do sleep 1; done"]
      securityContext:
        allowPrivilegeEscalation: false
        capabilities: { drop: [ALL] }
EOF
ka wait --for=condition=Ready pod/probe --timeout=120s >/dev/null || fail "the probe pod never became Ready"
# A TCP connection from the probe pod to the server's Service.
reach() { ka exec probe -- timeout 5 bash -c "echo >/dev/tcp/$HOST/8443"; }
refused "a pod outside the chart cannot connect to the server" reach
peers="[{\"namespaceSelector\":{\"matchLabels\":{\"kubernetes.io/metadata.name\":\"$APPS\"}}}]"
helm upgrade agentfs-csi "$CHART" --namespace "$DNS" -f "$VALUES" --wait --timeout 5m \
  --set-json "server.networkPolicy.extraPeers=$peers"
until_ok 60 "its namespace one of server.networkPolicy.extraPeers, the pod connects" reach

step "(n) a claim made while the server is down binds once it is back"
# Its creates fail before the Secret, the create's last write, and each
# retry makes new logins; none is ever read back.
kd scale "statefulset/$SERVER" --replicas=0
kd wait --for=delete "pod/$SERVER-0" --timeout=120s
claim down agentfs-server-home
pod_apply down
failed_down() {
  ka get events --field-selector involvedObject.name=down,reason=ProvisioningFailed -o name | grep . >/dev/null
}
until_ok 180 "the claim's create fails while the server is down" failed_down
assert_eq Pending "$(ka get pvc down -o jsonpath='{.status.phase}')" "the claim stays Pending while the server is down"
kd scale "statefulset/$SERVER" --replicas=1
kd rollout status "statefulset/$SERVER" --timeout=180s
bound_down() { [ "$(ka get pvc down -o jsonpath='{.status.phase}')" = Bound ]; }
until_ok 300 "the claim binds once the server is back" bound_down
PV4=$(pv_of down)
LOGIN4=$(secret_login "agentfs-home-$PV4")
assert_eq "$(handle_of "$PV4")-writer.1" "${LOGIN4%%:*}" "its Secret holds the volume's writer login"
pod_ready down
pass "the pod on the claim made while the server was down is Ready"

step "(o) one held push does not hold up another volume"
port_forward
# east/$PROBE (k) is a throwaway: its own pre-receive, which holds a push
# 70 s, past nginx's 60 s default, and refuses it, replaces agentfs's (a
# repository's core.hooksPath overrides the server's). receive.keepAlive 0:
# git otherwise sends a keepalive every 5 s while the hook runs, which
# keeps nginx's read timeout from ever firing.
PROBE_GIT=/srv/git/repos/east/$PROBE.git
HELD=/run/git-server/held-push
kd exec "$SERVER-0" -c admin -- sh -c "mkdir -p $PROBE_GIT/held-hooks &&
  printf '#!/bin/sh\ntouch $HELD\nsleep 70\necho held by the test hook >&2\nexit 1\n' >$PROBE_GIT/held-hooks/pre-receive &&
  chmod 755 $PROBE_GIT/held-hooks/pre-receive &&
  git --git-dir $PROBE_GIT config core.hooksPath $PROBE_GIT/held-hooks &&
  git --git-dir $PROBE_GIT config receive.keepAlive 0"
g "$EAST_VOL" -C "$WORK/stray" push "$(repo_url "east/$PROBE")" "HEAD:refs/agentfs/probe/v0/root" \
  >"$WORK/held.log" 2>&1 &
held=$!
held_started() { kd exec "$SERVER-0" -c git-server -- test -e "$HELD"; }
until_ok 60 "the push to east/$PROBE is held in its hook" held_started
g "$LOGIN2" ls-remote "$(repo_url "$REPO2")" >/dev/null || fail "volume 2's ls-remote failed while a push was held"
kill -0 "$held" 2>/dev/null ||
  fail "volume 2's ls-remote was answered only once the held push ended: the server runs one git request at a time"
pass "volume 2's ls-remote is answered while east/$PROBE's push is held"
status=0
wait "$held" || status=$?
[ "$status" != 0 ] || fail "the held push was accepted"
grep -q "held by the test hook" "$WORK/held.log" ||
  fail "the held push did not get its hook's answer: $(cat "$WORK/held.log")"
pass "the held push gets its hook's answer"
kd exec "$SERVER-0" -c admin -- sh -c "git --git-dir $PROBE_GIT config --unset core.hooksPath &&
  git --git-dir $PROBE_GIT config --unset receive.keepAlive && rm -r $PROBE_GIT/held-hooks"
kd exec "$SERVER-0" -c git-server -- rm -f "$HELD"

step "(p) a dead fcgiwrap restarts the server"
restarts() { kd get pod "$SERVER-0" -o jsonpath='{.status.containerStatuses[?(@.name=="git-server")].restartCount}'; }
before=$(restarts)
# What a clean-up and a push killed part way leave; the lock would stop every
# later clean-up.
LEFT="/srv/git/repos/$REPO2.git/objects/maintenance.lock /srv/git/repos/$REPO2.git/objects/tmp_objdir-incoming-cut"
kd exec "$SERVER-0" -c git-server -- touch $LEFT
# Every fcgiwrap process (the image has no pkill). The container exits with
# fcgiwrap and may take this exec down with it, so its status is not read:
# the restart below proves the kill.
kd exec "$SERVER-0" -c git-server -- sh -c \
  'for p in /proc/[0-9]*; do [ "$(cat $p/comm 2>/dev/null)" = fcgiwrap ] && kill -KILL ${p#/proc/}; done; true' ||
  true
restarted() { [ "$(restarts)" -gt "$before" ]; }
until_ok 60 "the git-server container restarts once fcgiwrap is gone" restarted
assert_contains "$(kd logs "$SERVER-0" -c git-server --previous)" \
  "git-server: fcgiwrap exited" "its previous log names fcgiwrap"
kd wait --for=condition=Ready "pod/$SERVER-0" --timeout=120s >/dev/null || fail "the server never became Ready again"
pass "the server is Ready again"
for left in $LEFT; do
  kd exec "$SERVER-0" -c git-server -- test ! -e "$left" || fail "the restart left $left"
done
pass "the restart removed a cut clean-up's lock and a cut push's quarantine"
port_forward
reads2() { [ -n "$(remote_ref "$LOGIN2" "$REPO2" "refs/agentfs/$VOL2/v0/root")" ]; }
until_ok 60 "volume 2's login reads its repository after the restart, once checked" reads2

step "(q) live patches"
# A claim that asks for live patches. Its pod appends to a log its claim
# leaves untracked, so the root's head stays where a producer read it, and
# reads its config, all the while.
ka apply -f - <<EOF
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: live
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
  name: live-writer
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
      command:
        - sh
        - -c
        - |
          trap 'exit 0' TERM
          while :; do
            date +%s.%N >>/data/work.log
            cat /data/config.txt >/dev/null 2>&1 || true
            sleep 0.2
          done
      securityContext:
        allowPrivilegeEscalation: false
        capabilities: { drop: [ALL] }
      volumeMounts:
        - { name: data, mountPath: /data, mountPropagation: HostToContainer }
  volumes:
    - name: data
      persistentVolumeClaim: { claimName: live }
EOF
pod_ready live
PV5=$(pv_of live)
VOL5=$(pv_identity "$PV5" .volume.name)
ID5=$(handle_of "$PV5")
REPO5=$INSTALL/$ID5
LOGIN5=$(secret_login "agentfs-home-$PV5")
PRODUCER5=$(secret_login "agentfs-producer-$PV5")
assert_eq true "$(kd exec "$SERVER-0" -c admin -- git --git-dir "/srv/git/repos/$REPO5.git" config --get agentfs.livePatches)" \
  "the claim's repository gives its producers the live right"
LIVE_UID=$(ka get pod live-writer -o jsonpath='{.metadata.uid}')
ka exec live-writer -- sh -c 'echo v1 >/data/config.txt'
config_on_server() { [ "$(server_file "$LOGIN5" "$REPO5" "refs/agentfs/$VOL5/v0/root" config.txt)" = "$1" ]; }
until_ok 120 "the pod's config reaches the server's root" config_on_server v1
# The watch, as the host holds it: a writer's GET answers the ref list
# with its tag, and the same tag again waits.
watch_url="https://$HOST:$PORT/watch/git/$REPO5.git"
etag=$(curl -sS --cacert "$CA" --resolve "$HOST:$PORT:127.0.0.1" -u "$LOGIN5" -D - -o "$WORK/watch.txt" "$watch_url" |
  tr -d '\r' | sed -n 's/^[Ee][Tt][Aa][Gg]: //p')
[ -n "$etag" ] || fail "the writer's watch answers no ETag"
grep -q " refs/agentfs/$VOL5/v0/root$" "$WORK/watch.txt" || fail "the watch's list lacks the root"
pass "the writer's watch answers the ref list with its tag"
status=$(curl -sS --cacert "$CA" --resolve "$HOST:$PORT:127.0.0.1" -u "$LOGIN5" -o /dev/null -w '%{http_code}' \
  -H "If-None-Match: $etag" -H 'Prefer: wait=1' "$watch_url")
assert_eq 304 "$status" "the same tag waits, then answers 304"
status=$(curl -sS --cacert "$CA" --resolve "$HOST:$PORT:127.0.0.1" -u "$LOGIN2" -o /dev/null -w '%{http_code}' "$watch_url")
assert_eq 401 "$status" "another volume's writer may not watch it"
# A live patch on the root the producer reads, and a second on the same
# parent, which finds the root moved by the first.
PG="$WORK/live-producer.git"
rm -rf "$PG"
git init -q --bare "$PG"
g "$PRODUCER5" --git-dir "$PG" fetch -q "$(inbox_url "$REPO5")" "refs/agentfs/$VOL5/v0/root:refs/root" ||
  fail "the producer login does not read the inbox's repository"
live_patch() { # content message
  local blob tree
  blob=$(printf '%s\n' "$1" | git --git-dir "$PG" hash-object -w --stdin)
  GIT_INDEX_FILE="$WORK/live.index" git --git-dir "$PG" read-tree refs/root
  GIT_INDEX_FILE="$WORK/live.index" git --git-dir "$PG" update-index --add \
    --cacheinfo "100644,$blob,files/$(tree_git_fanned config.txt)"
  tree=$(GIT_INDEX_FILE="$WORK/live.index" git --git-dir "$PG" write-tree)
  git --git-dir "$PG" -c user.name=producer -c user.email=producer@example.invalid \
    commit-tree "$tree" -p refs/root -m "$2" -m "Agentfs-Land: live"
}
first=$(live_patch v2 "config v2")
stale=$(live_patch v3 "config v3, on a parent the first patch moves")
g "$PRODUCER5" --git-dir "$PG" push -q "$(inbox_url "$REPO5")" "$first:refs/agentfs/$VOL5/v0/inbox/0000000001" ||
  fail "the live patch was refused"
pass "the live patch is queued in the inbox"
reads() { [ "$(ka exec live-writer -- cat /data/config.txt)" = "$1" ]; }
until_ok 120 "the pod reads the live patch's config while it runs" reads v2
assert_eq "$LIVE_UID" "$(ka get pod live-writer -o jsonpath='{.metadata.uid}')" "the same pod"
assert_eq 0 "$(ka get pod live-writer -o jsonpath='{.status.containerStatuses[0].restartCount}')" "with no restart"
log_lines() { ka exec live-writer -- sh -c 'wc -l </data/work.log'; }
lines=$(log_lines)
writes_on() { [ "$(log_lines)" -gt "$lines" ]; }
until_ok 30 "and the pod writes on" writes_on
# The root's new head is the patch's Apply, made on the patch's fork.
until_ok 120 "the root on the server holds the live patch's config" config_on_server v2
landed=$(remote_ref "$LOGIN5" "$REPO5" "refs/agentfs/$VOL5/v0/root")
g "$PRODUCER5" --git-dir "$PG" push -q "$(inbox_url "$REPO5")" "$stale:refs/agentfs/$VOL5/v0/inbox/0000000002" ||
  fail "the second live patch was refused"
moved() {
  local said # captured first: grep closing a pipe would fail it (pipefail)
  said=$(plugin_log 2>/dev/null)
  grep -qF "patch 0000000002 held (moved): the root's head was $landed" <<<"$said"
}
until_ok 120 "the stale live patch is held moved, naming the head it found" moved
assert_eq v2 "$(ka exec live-writer -- cat /data/config.txt)" "and changes nothing"
# A volume whose claim did not ask: its producer may not push a live patch.
PG2="$WORK/producer.git"
g "$PRODUCER2" --git-dir "$PG2" fetch -q "$(inbox_url "$REPO2")" "+refs/agentfs/$VOL2/v0/root:refs/root" ||
  fail "volume 2's producer login does not read its root"
blob=$(printf live | git --git-dir "$PG2" hash-object -w --stdin)
GIT_INDEX_FILE="$WORK/producer2.index" git --git-dir "$PG2" read-tree refs/root
GIT_INDEX_FILE="$WORK/producer2.index" git --git-dir "$PG2" update-index --add \
  --cacheinfo "100644,$blob,files/$(tree_git_fanned live.txt)"
tree=$(GIT_INDEX_FILE="$WORK/producer2.index" git --git-dir "$PG2" write-tree)
unasked=$(git --git-dir "$PG2" -c user.name=producer -c user.email=producer@example.invalid \
  commit-tree "$tree" -p refs/root -m "a live patch" -m "Agentfs-Land: live")
refused "a volume whose claim did not ask refuses a live patch" \
  g "$PRODUCER2" --git-dir "$PG2" push "$(inbox_url "$REPO2")" "$unasked:refs/agentfs/$VOL2/v0/inbox/0000000002"
grep -qF "live: this login may not ask for live landing" "$WORK/refused.log" ||
  fail "the refusal does not name the live right: $(cat "$WORK/refused.log")"
pass "naming the live right"
refused "a claim cannot take its live-patches annotation away" \
  ka annotate pvc live agentfs.mcurcio.github.io/live-patches-

step "clean up"
ka delete pod probe two-writer down-writer live-writer --wait=true
ka delete pvc two again three down shared live --wait=true
kubectl -n "$OTHER" delete pvc elsewhere --wait=true
kubectl delete pv "$PV1-again" --wait=true
echo "kept: $PV2 $PV3 $PV4 $PV5 on the server"
pass "the chart's git server as a home works"
