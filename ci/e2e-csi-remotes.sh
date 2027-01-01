#!/usr/bin/env bash
# End-to-end test of remote objects on the CSI driver (docs/csi.md
# "Remotes and credentials", docs/runbooks/remote-objects.md) in a one-node
# kind cluster: each remote a Secret `agentfs-remote-<remote>` in the
# driver's namespace, which the node plugin reads by name only when a class
# names the remote, as far as a Role and RoleBinding of its own (the grant)
# let it. Each remote the test adds is a release of charts/agentfs-remote
# (docs/helm.md "Remotes"), which renders both. It deploys
# ci/k8s-csi/forks/driver (the e2e-csi overlay, its provisioner retrying
# within 20 seconds) and checks, in order:
#
#   1. a remote added after the install serves a new claim: the chart
#      installed, a class mirroring it, a claim's pod writes, and the
#      runner's git server holds the write; the node's copy of the remote
#      is 0700, its files 0600;
#   2. a rotated credential reaches the next push: the server's password
#      changed, a write's push is refused (`auth`), the chart upgraded with
#      the new credential, and the write's push lands, with no restart;
#   3. a removed mirror never stops recording: its object deleted, the
#      node's copy goes, the running pod keeps writing and its push to the
#      mirror fails (a new `PushFailed: late:` line); a new pod on the claim
#      still mounts, its host started without the mirror (the plugin's line
#      names `missing`), and writes; once the chart's upgrade makes the
#      object again, the next host start pushes what was recorded meanwhile;
#   4. a reserved or invalid remote name is refused at CreateVolume:
#      `agentfs-server`, and a name no Secret can carry (`Bad_Name`);
#   5. a claim from a namespace the remote's claimNamespaces leave out is
#      refused at CreateVolume (`claim-namespace`);
#   6. a remote whose grant is missing (deleted after the chart made it) is
#      refused at CreateVolume (`not-granted`), and its claim binds once the
#      chart's upgrade makes the grant again;
#   7. a remote switched to a GitHub App token: the External Secrets
#      Operator (ESO 3.0.0, its pinned chart and image) installed with the
#      runner's CA, a fake GitHub API on the runner's git server minting the
#      git login's password; the release `app` installed as a plain Secret
#      serves a claim, then `helm upgrade` with githubAppToken.enabled makes
#      ESO the Secret's writer (its owner the ExternalSecret, its token
#      asked of the API with a JWT signed by a throwaway RSA key), and the
#      next write reaches the repository;
#   8. a rotated App token reaches the next push: the API's token and the
#      login changed together, ESO's next refresh writes it, and a write
#      lands, with no restart;
#   9. an uninstalled remote leaves no copy in use: the claim's pod gone,
#      `helm uninstall` (ESO's Secret garbage-collected, the grant kept), a
#      new pod's host start reads the deletion (404), removes the copy and
#      leaves the mirror out as `missing`, never `not-granted` on the stale
#      copy; the kept grant is then deleted by hand;
#  10. one claim's files branch (docs/branches.md): of two claims mirrored
#      to one remote, the one its object names has its live files on the
#      branch as plain files, and a merge commit there goes live in its
#      running pod; the other claim's files never reach the branch, nor a
#      file the branch's patterns leave out, which is recorded. The
#      branch taken from the object, the claim's next pod records and
#      mirrors as before and publishes nothing more.
#
# Needs kind, kubectl, helm, jq, the image agentfs:ci loaded into the
# cluster $KIND_CLUSTER (default agentfs-remotes), the git server from
# ci/git-http-server.sh with GIT_SERVER_EXTRA_LISTEN=$(this script gateway)
# and GIT_SERVER_GITHUB_API=1, and the internet (ESO's chart and image).
#
#   ci/e2e-csi-remotes.sh            # ci/e2e-csi-remotes.sh diagnose after a failure

. "$(dirname "$0")/lib.sh"
. "$(dirname "$0")/tree-git-test-lib.sh"

KIND_CLUSTER=${KIND_CLUSTER:-agentfs-remotes}
NODE=$KIND_CLUSTER-control-plane
DNS=agentfs-csi
APPS=agentfs-csi-e2e-remotes
OTHER=agentfs-csi-e2e-remotes-other
DRIVER=agentfs.mcurcio.github.io
COPIES=/var/lib/agentfs-csi/node/remotes
PLUGIN_LABEL=app.kubernetes.io/name=agentfs-csi-node
URL=https://git-server.agentfs-csi.svc.cluster.local:8443/git
# The runner's git server's fake GitHub API, as ESO's generator reaches it.
API=https://git-server.agentfs-csi.svc.cluster.local:8443/api
ESO_NS=external-secrets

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
  kubectl get pv,storageclass -o wide
  kubectl get pvc -A -o wide
  kd get secrets,roles,rolebindings
  helm list -n "$DNS"
  kd get externalsecrets,githubaccesstokens -o wide
  kd describe externalsecret agentfs-remote-app
  kubectl -n "$ESO_NS" get pods -o wide
  kubectl -n "$ESO_NS" logs deploy/external-secrets --tail=60
  for ns in "$APPS" "$OTHER"; do
    kubectl -n "$ns" get events --sort-by=.lastTimestamp | tail -n 40
  done
  kd get events --sort-by=.lastTimestamp | tail -n 40
  agentfs_node_log "$NODE" | tail -n 200
  echo "---- remote copies on the node"
  docker exec "$NODE" sh -c "ls -laR $COPIES"
  echo "---- git server"
  for repo in late.git ungranted.git app.git shown.git; do
    git --git-dir "${GIT_SERVER_REPOS:-/nonexistent}/$repo" for-each-ref 2>/dev/null
  done
  tail -n 40 "${GIT_SERVER_DIR:-/nonexistent}"/logs/*.log 2>/dev/null
  return 0
}

case "${1:-}" in
gateway) gateway; exit 0 ;;
diagnose) diagnose; exit 0 ;;
"") ;;
*) echo "usage: $0 [gateway|diagnose]" >&2; exit 2 ;;
esac

: "${GIT_SERVER_REPOS:?start ci/git-http-server.sh first}" "${GIT_SERVER_HTPASSWD:?}" "${GIT_SERVER_DIR:?}"
W=$(mktemp -d "${RUNNER_TEMP:-/tmp}/e2e-remotes.XXXXXX")
on_exit 'rm -rf "$W"'

plugin_pod() {
  kd get pod -l "$PLUGIN_LABEL" -o go-template \
    --template '{{range .items}}{{if not .metadata.deletionTimestamp}}{{.metadata.name}}{{"\n"}}{{end}}{{end}}' |
    sed -n 1p
}
in_plugin() { kd exec "$(plugin_pod)" -c agentfs-csi -- "$@"; }
in_pod() { ka exec "$1" -- sh -c "$2"; }
has_plugin_pod() { [ -n "$(plugin_pod)" ]; }
csinode_lists_driver() {
  local drivers
  drivers=$(kubectl get csinode "$1" -o jsonpath='{.spec.drivers[*].name}')
  grep -qw "$DRIVER" <<<"$drivers"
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

# Waits for an event in <namespace> on <object> whose message contains <text>.
wait_event() { # namespace object-name reason text seconds
  local deadline=$((SECONDS + $5)) events
  until events=$(kubectl -n "$1" get events --field-selector "involvedObject.name=$2,reason=$3" \
    -o jsonpath='{range .items[*]}{.message}{"\n"}{end}' 2>/dev/null) &&
    grep -qF -- "$4" <<<"$events"; do
    [ $SECONDS -lt $deadline ] || fail "no $3 event on $1/$2 naming '$4' (got: $events)"
    sleep 2
  done
  pass "$1/$2: $3 names '$4'"
}

# The users of the runner's git server: agentfs (the overlay's `origin`),
# late with <password>, and x-access-token, a GitHub App token's login,
# with $APP_TOKEN.
APP_TOKEN=none-yet
server_logins() { # late's password
  {
    echo "agentfs:$(openssl passwd -apr1 ci-csi-password)"
    echo "late:$(openssl passwd -apr1 "$1")"
    echo "x-access-token:$(openssl passwd -apr1 "$APP_TOKEN")"
  } >"$GIT_SERVER_HTPASSWD"
}

# The remote <remote>, charts/agentfs-remote's release installed or
# upgraded (helm_remote): its object, with its repository <remote>.git on
# the runner's git server, the login late with <password> and claims of
# <namespaces>, and its grant. A Secret or grant deleted since is made
# again.
remote_chart() { # remote password namespaces
  printf 'username=late\npassword=%s\n' "$2" >"$W/$1-credentials"
  helm_remote "$1" "$URL/$1.git" \
    --set "claimNamespaces={$3}" \
    --set-file files.agentfsCredentials="$W/$1-credentials" \
    --set-file files.agentfsCAInfo="$GIT_SERVER_DIR/tls/ca.crt"
}

# A class <name> mirroring <remote>.
mirror_class() { # name remote
  kubectl apply -f - <<EOF
apiVersion: storage.k8s.io/v1
kind: StorageClass
metadata:
  name: $1
provisioner: $DRIVER
parameters:
  mirrors: $2
  onDelete: retain
reclaimPolicy: Delete
volumeBindingMode: WaitForFirstConsumer
allowVolumeExpansion: false
EOF
}

# A claim <name> of <class> in <namespace>.
claim() { # namespace name class
  kubectl apply -f - <<EOF
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: $2
  namespace: $1
spec:
  storageClassName: $3
  accessModes: [ReadWriteOnce]
  resources:
    requests:
      storage: 1Gi
EOF
}

# A pod <name> in <namespace> on the claim <claim>, its volume at /data.
pod_on() { # namespace name claim
  kubectl apply -f - <<EOF
apiVersion: v1
kind: Pod
metadata:
  name: $2
  namespace: $1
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
    - name: work
      image: agentfs:ci
      imagePullPolicy: Never
      command: [sh, -c, "trap 'exit 0' TERM; while :; do sleep 1; done"]
      securityContext:
        allowPrivilegeEscalation: false
        capabilities: { drop: [ALL] }
      volumeMounts:
        - { name: data, mountPath: /data }
  volumes:
    - name: data
      persistentVolumeClaim: { claimName: $3 }
EOF
}

# Whether <repo> on the runner's git server holds a volume's root whose
# <path> is <content> (docs/trees.md, "What a commit holds").
remote_has() { # repo path content
  local git=(git --git-dir "$GIT_SERVER_REPOS/$1") ref
  ref=$("${git[@]}" for-each-ref --format='%(refname)' refs/agentfs/ | grep '/v0/root$' | sed -n 1p)
  [ -n "$ref" ] && [ "$("${git[@]}" show "$ref:files/$(tree_git_fanned "$2")" 2>/dev/null)" = "$3" ]
}
push_refused() { agentfs_node_log "$NODE" | grep -F "PushFailed: late: auth" >/dev/null; }
# The release `app` (docs/helm.md "Remotes"): its remote object at app.git
# for claims of $APPS, with the runner's CA, and either the login
# x-access-token with $APP_TOKEN as a file (plain) or, with `app`, the
# GitHub App token minted by ESO from the fake API, refreshed every 20s.
app_release() { # plain|app
  local values="$W/app-values.yaml"
  cat >"$values" <<EOF
name: app
config:
  url: $URL/app.git
claimNamespaces: [$APPS]
EOF
  if [ "$1" = app ]; then
    cat >>"$values" <<EOF
githubAppToken:
  enabled: true
  appID: "12345"
  installID: "67890"
  url: $API
  privateKey:
    secretName: agentfs-ci-app-key
    key: private-key.pem
  refreshInterval: 20s
EOF
    set -- --set-file files.agentfsCAInfo="$GIT_SERVER_DIR/tls/ca.crt"
  else
    printf 'username=x-access-token\npassword=%s\n' "$APP_TOKEN" >"$W/app-credentials"
    set -- --set-file files.agentfsCAInfo="$GIT_SERVER_DIR/tls/ca.crt" \
      --set-file files.agentfsCredentials="$W/app-credentials"
  fi
  helm upgrade --install agentfs-remote-app charts/agentfs-remote --namespace "$DNS" -f "$values" "$@"
}
# How many installation tokens the fake GitHub API has minted.
tokens_minted() { grep -c '"POST /api/app/installations/67890/access_tokens HTTP/1.1" 201' "$GIT_SERVER_ACCESS_LOG" || true; }
tokens_minted_since() { [ "$(tokens_minted)" -gt "$1" ]; }
copy_holds_token() { in_plugin cat "$COPIES/app/agentfsCredentials" | grep -xF "password=$1" >/dev/null; }
secret_owned_by_eso() {
  [ "$(kd get secret agentfs-remote-app -o jsonpath='{.metadata.ownerReferences[0].kind}')" = ExternalSecret ]
}
# How many PushFailed lines of late the node's logs hold.
push_failures() { agentfs_node_log "$NODE" | grep -cF "PushFailed: late:" || true; }
push_failed_since() { [ "$(push_failures)" -gt "$1" ]; }
left_out_missing() { # [remote]
  agentfs_node_log "$NODE" | grep -F "remote ${1:-late} (a mirror) at this start" | grep -F "(missing," >/dev/null
}
copy_gone() { ! in_plugin test -e "$COPIES/${1:-late}"; }
# A host started without the mirror late is told so, and exports
# agentfs.remote.dropped for it (docs/runbooks/remote-objects.md). Read
# from the node's /proc: the node image has no pgrep.
host_drops() { # remote=kind
  docker exec "$NODE" sh -c '
    for d in /proc/[0-9]*; do
      [ "${d#/proc/}" = $$ ] && continue
      c=$(tr "\\0" " " <"$d/cmdline" 2>/dev/null) || continue
      case "$c" in
        *" host --launcher csi "*"--dropped-remote $0 "*) exit 0 ;;
      esac
    done
    exit 1' "$1"
}
host_drops_late() { host_drops late=missing; }
# The file <path> of the files branch, on the runner's git server.
branch_file() { git --git-dir "$GIT_SERVER_REPOS/shown.git" show "main:config/$1" 2>/dev/null; }
branch_shows() { [ "$(branch_file "$1")" = "$2" ]; } # path content
# Whether some volume's root on shown.git holds <path>.
any_root_holds() { # path
  local git=(git --git-dir "$GIT_SERVER_REPOS/shown.git") ref
  for ref in $("${git[@]}" for-each-ref --format='%(refname)' refs/agentfs/ | grep '/v0/root$'); do
    "${git[@]}" cat-file -e "$ref:files/$(tree_git_fanned "$1")" 2>/dev/null && return 0
  done
  return 1
}
# Whether the node plugin said that the branch is the claim shown's, and a
# volume's own claim is <claim>.
not_given() { # claim
  agentfs_node_log "$NODE" |
    grep -F "it is claim $APPS/shown's, and this volume's is $APPS/$1" >/dev/null
}
# How many volumes on the node include a files branch.
branches_given() { in_plugin sh -c 'ls /var/lib/agentfs-csi/volumes/*/files-branch/*.config 2>/dev/null | wc -l'; }
pod_reads() { [ "$(in_pod "$1" "cat /data/$2")" = "$3" ]; } # pod path content
pod_ready() { [ "$(ka get pod "$1" -o jsonpath='{.status.conditions[?(@.type=="Ready")].status}')" = True ]; }

for namespace in "$APPS" "$OTHER"; do
  kubectl apply -f - <<EOF
apiVersion: v1
kind: Namespace
metadata:
  name: $namespace
  labels:
    pod-security.kubernetes.io/enforce: restricted
EOF
done

step "git server and driver"
for repo in history.git late.git ungranted.git app.git shown.git; do
  rm -rf "${GIT_SERVER_REPOS:?}/$repo"
  git init -q --bare "$GIT_SERVER_REPOS/$repo"
done
server_logins late-one
GW=$(gateway)
[ -n "$GW" ] || fail "no IPv4 gateway on the kind network"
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
runner_ca_secret "$DNS" agentfs-remote-origin agentfsCAInfo
kubectl apply -k ci/k8s-csi/forks/driver
until_ok 300 "a node plugin pod exists" has_plugin_pod
kd wait --for=condition=Ready pod -l "$PLUGIN_LABEL" --timeout=300s >/dev/null ||
  fail "the node plugin never became Ready"
NODE_NAME=$(kubectl get nodes -o jsonpath='{.items[0].metadata.name}')
until_ok 120 "the CSINode lists $DRIVER" csinode_lists_driver "$NODE_NAME"
PLUGIN=$(plugin_pod)

step "(1) a remote added after the install serves a new claim"
remote_chart late late-one "$APPS"
mirror_class agentfs-late late
claim "$APPS" late agentfs-late
pod_on "$APPS" late late
ka wait --for=condition=Ready pod/late --timeout=300s >/dev/null || fail "the pod late never became Ready"
in_pod late 'printf one >/data/first.txt'
until_ok 180 "the runner's git server holds first.txt in late.git" remote_has late.git first.txt one
assert_eq 700 "$(in_plugin stat -c %a "$COPIES/late")" "the node's copy of late is 0700"
for file in config agentfsCredentials agentfsCAInfo; do
  assert_eq 600 "$(in_plugin stat -c %a "$COPIES/late/$file")" "its $file is 0600"
done
assert_eq "$PLUGIN" "$(plugin_pod)" "the node plugin did not restart"

step "(2) a rotated credential reaches the next push"
server_logins late-two
in_pod late 'printf two >/data/second.txt'
until_ok 180 "the push of second.txt is refused with the old credential (auth)" push_refused
remote_chart late late-two "$APPS"
until_ok 300 "the runner's git server holds second.txt, pushed with the new credential" \
  remote_has late.git second.txt two
assert_eq "$PLUGIN" "$(plugin_pod)" "the node plugin did not restart"

step "(3) a removed mirror never stops recording"
FAILED_BEFORE=$(push_failures)
# The object alone deleted (a 404: the copy goes), its grant kept.
kd delete secret agentfs-remote-late
until_ok 120 "the node's copy of late is removed" copy_gone
in_pod late 'printf three >/data/third.txt'
until_ok 180 "the push of third.txt to late fails: a new PushFailed line" \
  push_failed_since "$FAILED_BEFORE"
assert_eq three "$(in_pod late 'cat /data/third.txt')" "the pod late keeps writing"
ka delete pod late --wait=true --timeout=180s
pod_on "$APPS" late late
ka wait --for=condition=Ready pod/late --timeout=300s >/dev/null ||
  fail "the pod late never became Ready: a removed mirror refused its host's start"
pass "a host restart on the claim still mounts"
until_ok 60 "the plugin's line names the mirror left out (missing)" left_out_missing
until_ok 60 "its host is started with --dropped-remote late=missing, its alarm" host_drops_late
in_pod late 'printf four >/data/fourth.txt'
assert_eq three "$(in_pod late 'cat /data/third.txt')" "and reads third.txt"
remote_chart late late-two "$APPS"
ka delete pod late --wait=true --timeout=180s
pod_on "$APPS" late late
ka wait --for=condition=Ready pod/late --timeout=300s >/dev/null ||
  fail "the pod late never became Ready once the object was made again"
host_drops_late && fail "the host started after the object was made again still drops late"
pass "the host started after the object was made again includes late"
until_ok 300 "the runner's git server holds third.txt, recorded while the mirror was gone" \
  remote_has late.git third.txt three
until_ok 120 "and fourth.txt, written on a host started without the mirror" \
  remote_has late.git fourth.txt four
assert_eq two "$(in_pod late 'cat /data/second.txt')" "and reads second.txt"

step "(4) a reserved or invalid remote name is refused"
mirror_class agentfs-reserved agentfs-server
mirror_class agentfs-invalid Bad_Name
claim "$APPS" reserved agentfs-reserved
pod_on "$APPS" reserved reserved
claim "$APPS" invalid agentfs-invalid
pod_on "$APPS" invalid invalid
wait_event "$APPS" reserved ProvisioningFailed "agentfs-server is the chart's git server" 180
wait_event "$APPS" invalid ProvisioningFailed "(not-an-object-name, docs/runbooks/remote-objects.md)" 180
assert_eq Pending "$(ka get pvc reserved -o jsonpath='{.status.phase}')" "the claim reserved stays Pending"
assert_eq Pending "$(ka get pvc invalid -o jsonpath='{.status.phase}')" "the claim invalid stays Pending"
ka delete pod reserved invalid --wait=false

step "(5) a claim from a namespace the remote does not admit is refused"
claim "$OTHER" elsewhere agentfs-late
pod_on "$OTHER" elsewhere elsewhere
wait_event "$OTHER" elsewhere ProvisioningFailed "(claim-namespace, docs/runbooks/remote-objects.md)" 180
assert_eq Pending "$(kubectl -n "$OTHER" get pvc elsewhere -o jsonpath='{.status.phase}')" \
  "the claim elsewhere stays Pending"
kubectl -n "$OTHER" delete pod elsewhere --wait=false

step "(6) a remote without its grant is refused, and serves once the chart grants it again"
remote_chart ungranted late-two "$APPS"
kd delete role,rolebinding agentfs-remote-ungranted
mirror_class agentfs-ungranted ungranted
claim "$APPS" ungranted agentfs-ungranted
pod_on "$APPS" ungranted ungranted
wait_event "$APPS" ungranted ProvisioningFailed "(not-granted, docs/runbooks/remote-objects.md)" 180
remote_chart ungranted late-two "$APPS"
ka wait --for=condition=Ready pod/ungranted --timeout=300s >/dev/null ||
  fail "the pod ungranted never became Ready once its remote was granted"
pass "the claim ungranted binds once its grant is made"
in_pod ungranted 'printf granted >/data/granted.txt'
until_ok 180 "the runner's git server holds granted.txt in ungranted.git" \
  remote_has ungranted.git granted.txt granted

step "(7) a remote switched to a GitHub App token"
APP_TOKEN=app-plain
server_logins late-two
kubectl create namespace "$ESO_NS"
kubectl -n "$ESO_NS" create configmap runner-ca --from-file=ca.crt="$GIT_SERVER_DIR/tls/ca.crt"
# ESO trusts the runner's CA alone (SSL_CERT_FILE): its generator's one
# HTTPS peer is the fake API. No webhook: nothing here needs it.
helm install external-secrets "$(eso_chart "$W")" --namespace "$ESO_NS" --wait --timeout 5m \
  --set image.repository="$ESO_IMAGE" --set image.tag="v$ESO_CHART_VERSION@$ESO_IMAGE_DIGEST" \
  --set webhook.create=false --set certController.create=false \
  --set-json 'extraEnv=[{"name":"SSL_CERT_FILE","value":"/etc/runner-ca/ca.crt"}]' \
  --set-json 'extraVolumes=[{"name":"runner-ca","configMap":{"name":"runner-ca"}}]' \
  --set-json 'extraVolumeMounts=[{"name":"runner-ca","mountPath":"/etc/runner-ca","readOnly":true}]' ||
  fail "ESO did not install"
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out "$W/app-key.pem" 2>/dev/null
kd create secret generic agentfs-ci-app-key --from-file=private-key.pem="$W/app-key.pem"
app_release plain
mirror_class agentfs-app app
claim "$APPS" app agentfs-app
pod_on "$APPS" app app
ka wait --for=condition=Ready pod/app --timeout=300s >/dev/null || fail "the pod app never became Ready"
in_pod app 'printf plain >/data/plain.txt'
until_ok 180 "app.git holds plain.txt, pushed with the plain Secret's login" remote_has app.git plain.txt plain
# The App's token, which the login now takes instead of the plain one.
MINTED=$(tokens_minted)
APP_TOKEN=app-token-one
server_logins late-two
github_api_token "$APP_TOKEN"
app_release app
kd wait --for=condition=Ready externalsecret/agentfs-remote-app --timeout=120s >/dev/null ||
  fail "the ExternalSecret agentfs-remote-app never became Ready"
until_ok 60 "the remote object's writer is ESO: its owner the ExternalSecret" secret_owned_by_eso
tokens_minted_since "$MINTED" || fail "the fake GitHub API minted no token"
pass "ESO asked the fake GitHub API for the token, with a JWT"
until_ok 120 "the node's copy holds the minted token" copy_holds_token "$APP_TOKEN"
in_pod app 'printf minted >/data/minted.txt'
until_ok 180 "app.git holds minted.txt, pushed with the App token" remote_has app.git minted.txt minted
assert_eq "$PLUGIN" "$(plugin_pod)" "the node plugin did not restart"

step "(8) a rotated App token reaches the next push"
MINTED=$(tokens_minted)
APP_TOKEN=app-token-two
server_logins late-two
github_api_token "$APP_TOKEN"
until_ok 120 "ESO mints again within its refresh interval" tokens_minted_since "$MINTED"
until_ok 120 "the node's copy holds the rotated token" copy_holds_token "$APP_TOKEN"
in_pod app 'printf rotated >/data/rotated.txt'
until_ok 180 "app.git holds rotated.txt, pushed with the rotated token" remote_has app.git rotated.txt rotated
assert_eq "$PLUGIN" "$(plugin_pod)" "the node plugin did not restart"

step "(9) an uninstalled remote leaves no copy in use"
ka delete pod app --wait=true --timeout=180s
helm uninstall agentfs-remote-app --namespace "$DNS" --wait --timeout 2m
kd wait --for=delete secret/agentfs-remote-app --timeout=120s >/dev/null ||
  fail "the remote object outlived its ExternalSecret"
pass "ESO's Secret is garbage-collected with its ExternalSecret"
kd get role,rolebinding agentfs-remote-app >/dev/null || fail "the uninstall deleted the grant"
pass "the grant is kept (helm.sh/resource-policy: keep)"
pod_on "$APPS" app app
ka wait --for=condition=Ready pod/app --timeout=300s >/dev/null ||
  fail "the pod app never became Ready once its mirror was uninstalled"
until_ok 60 "the plugin's line names the mirror app left out (missing), not refused on a stale copy" \
  left_out_missing app
until_ok 60 "its host is started with --dropped-remote app=missing" host_drops app=missing
until_ok 60 "the node's copy of app is removed" copy_gone app
in_pod app 'printf after >/data/after.txt'
assert_eq after "$(in_pod app 'cat /data/after.txt')" "the volume records without the mirror"
kd delete role,rolebinding agentfs-remote-app
pass "the kept grant is deleted by hand, as the runbook says"

step "(10) one claim's files branch"
SHOWN=$GIT_SERVER_REPOS/shown.git
CLONE=$W/shown
person() { git -C "$CLONE" -c user.name=person -c user.email=person@example.com "$@"; }
git init -q -b main "$CLONE"
echo 'The app and its settings' >"$CLONE/README.md"
person add README.md
person commit -qm 'Start the repository'
person push -q "$SHOWN" main
shown_remote() { # [helm args...]
  # Synced after every save: the waits below are for the remote's branch.
  helm_remote shown "$URL/shown.git" --set-file files.agentfsCAInfo="$GIT_SERVER_DIR/tls/ca.crt" \
    --set-string config.agentfsPushInterval=0 "$@"
}
shown_remote --set "filesBranch.claim=$APPS/shown" --set filesBranch.branch=main \
  --set filesBranch.folder=config --set filesBranch.check=5s \
  --set-json 'filesBranch.patterns=["*","!*.log"]'
mirror_class agentfs-shown shown
for name in shown beside; do
  claim "$APPS" "$name" agentfs-shown
  pod_on "$APPS" "$name" "$name"
done
ka wait --for=condition=Ready pod/shown pod/beside --timeout=300s >/dev/null ||
  fail "the pods shown and beside never became Ready"
until_ok 30 "the plugin gives the claim beside no branch" not_given beside
assert_eq 1 "$(branches_given)" "one volume on the node has the branch"
in_pod beside 'printf beside >/data/beside.txt'
in_pod shown 'printf noise >/data/app.log'
in_pod shown 'printf "size = 1\n\n\n\ncolor = red\n" >/data/app.conf'
until_ok 180 "the branch shows the claim's file" branch_shows app.conf $'size = 1\n\n\n\ncolor = red'
until_ok 180 "the remote holds the other claim's history" any_root_holds beside.txt
person fetch -q "$SHOWN" main
person checkout -q -b change FETCH_HEAD
sed -i 's/^size = 1$/size = 2/' "$CLONE/config/app.conf"
person commit -qam 'Use the larger size'
person checkout -q -B main FETCH_HEAD
person merge -q --no-ff -m 'Merge the larger size' change
person push -q "$SHOWN" main
until_ok 60 "the merged change is live in the running pod" pod_reads shown app.conf $'size = 2\n\n\n\ncolor = red'
in_pod shown 'printf saved >/data/after-merge.txt'
until_ok 60 "a save after the merge reaches the branch" branch_shows after-merge.txt saved
assert_eq 'The app and its settings' "$(git --git-dir "$SHOWN" show main:README.md)" \
  "the branch's other files are as they were"
if branch_file beside.txt >/dev/null; then fail "the other claim's file is on the branch"; fi
pass "the other claim's files are not on the branch"
any_root_holds app.log || fail "the file the patterns leave out is not recorded"
if branch_file app.log >/dev/null; then fail "a file the patterns leave out is on the branch"; fi
pass "a file the branch's patterns leave out is recorded, and not on the branch"
ka delete pod shown --wait=true --timeout=180s
shown_remote --set filesBranch.claim=
pod_on "$APPS" shown shown
ka wait --for=condition=Ready pod/shown --timeout=300s >/dev/null || fail "the pod shown never became Ready again"
assert_eq 0 "$(branches_given)" "no volume on the node has the branch"
pod_reads shown app.conf $'size = 2\n\n\n\ncolor = red' || fail "the merged change is lost"
in_pod shown 'printf unshown >/data/unshown.txt'
until_ok 180 "the remote holds the claim's next save" any_root_holds unshown.txt
sleep 6 # More than one check of a branch still followed.
if branch_file unshown.txt >/dev/null; then fail "a save reached a branch the object no longer gives"; fi
pass "without the branch in its object, the claim's next pod publishes nothing there"

step "e2e-csi-remotes passed"
