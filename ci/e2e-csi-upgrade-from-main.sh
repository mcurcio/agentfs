#!/usr/bin/env bash
# The upgrade from main's driver (docs/runbooks/upgrading-the-csi-driver.md,
# "From a release without the hosts pod"; docs/csi.md "Upgrading from a
# driver without the attach step"). In a one-node kind cluster, main's
# deploy/csi and CI overlay (ci/k8s-csi/driver) from the last commit of main
# without the hosts pod (FROM_MAIN, fixed: every later commit has one, so a
# merge base would stop being that release once this path merged), with
# main's image of that commit
# (ghcr.io/mcurcio/agentfs:<commit>, built from the commit when it cannot
# be pulled), a claim on main's class agentfs-ci and a pod `across` that
# writes and syncs before.txt and then reads it once a second. Then the
# upgrade as the runbook says: the CSIDriver deleted (its attachRequired
# changes), this tree's overlay applied, and the node's old plugin pod
# deleted and its replacement waited for. It passes when
#
#   (1) the VolumeAttachment of main's PV is attached (main's volume
#       context reads as a volume on its node);
#   (2) the pod `across`, running through the upgrade, is deleted, and a
#       new pod on the old claim reads before.txt and writes after.txt;
#   (3) no FailedAttachVolume event names the claim's pods;
#   (4) the volume's history holds both writes.
#
# What `across` saw while the plugin was replaced (its reads failing, and
# whether they came back before it was deleted) is printed and written to
# the step summary: the runbook states it, the test does not gate on it.
#
# Needs docker, kind, kubectl and git with FROM_MAIN fetched, a kind
# cluster $KIND_CLUSTER (default agentfs-from-main) with the image
# agentfs:ci loaded, and the git server from ci/git-http-server.sh started
# with GIT_SERVER_EXTRA_LISTEN set to the kind network's gateway
# (`ci/e2e-csi-upgrade-from-main.sh gateway`), its output in the
# environment. The FUSE module must be loaded on the host.

. "$(dirname "$0")/lib.sh"
. "$(dirname "$0")/tree-git-test-lib.sh"

KIND_CLUSTER=${KIND_CLUSTER:-agentfs-from-main}
NODE=$KIND_CLUSTER-control-plane
DNS=agentfs-csi
APPS=agentfs-csi-e2e-from-main
BASE=/var/lib/agentfs-csi/volumes
DRIVER=agentfs.mcurcio.github.io
PLUGIN_LABEL=app.kubernetes.io/name=agentfs-csi-node
HOSTS_LABEL=app.kubernetes.io/name=agentfs-csi-hosts
LOGS=${E2E_CSI_LOGS:-${RUNNER_TEMP:-/tmp}/agentfs-csi-from-main-logs}
mkdir -p "$LOGS"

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
  kubectl get csidriver,volumeattachment,pv -o wide
  kubectl get volumeattachment -o yaml | tail -n 60
  kd get daemonsets,deployments -o wide
  ka describe pods
  ka get events --sort-by=.lastTimestamp | tail -n 60
  kd get events --sort-by=.lastTimestamp | tail -n 40
  for pod in $(kd get pods -o name); do
    for c in agentfs-csi agentfs-csi-hosts csi-attacher csi-provisioner; do
      kd logs "$pod" -c "$c" --tail=200 2>/dev/null | sed "s|^|$pod/$c: |"
      kd logs "$pod" -c "$c" --previous --tail=100 2>/dev/null | sed "s|^|$pod/$c (previous): |"
    done
  done
  echo "---- saved logs"
  tail -n 100 "$LOGS"/*.log 2>/dev/null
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
WORK=$(mktemp -d)
on_exit 'rm -rf "$WORK"'

# The pod with <label> not being deleted.
pod_of() { # label
  kd get pod -l "$1" -o go-template \
    --template '{{range .items}}{{if not .metadata.deletionTimestamp}}{{.metadata.name}}{{"\n"}}{{end}}{{end}}' |
    sed -n 1p
}
hosts_pod() { pod_of "$HOSTS_LABEL"; }
# Waits until a pod with <label> exists and is Ready; prints its name.
ready_pod() { # label
  local pod deadline=$((SECONDS + 300))
  until pod=$(pod_of "$1") && [ -n "$pod" ]; do
    [ $SECONDS -lt $deadline ] || fail "no pod with $1"
    sleep 2
  done
  kd wait --for=condition=Ready "pod/$pod" --timeout=300s >/dev/null || fail "$pod ($1) never became Ready"
  echo "$pod"
}
hgit() { kd exec "$(hosts_pod)" -c agentfs-csi-hosts -- git --git-dir "$BASE/$HANDLE/state/history.git" "$@"; }
file_rev() { echo "root:files/$(tree_git_fanned "$1")"; }
summary() { # line
  echo "$1"
  [ -z "${GITHUB_STEP_SUMMARY:-}" ] || echo "$1" >>"$GITHUB_STEP_SUMMARY"
}

step "main's commit and image"
# The release without the hosts pod this path upgrades from.
FROM_MAIN=b797cf308466f3d6d2d02ede2fccec30f0072fce
MAIN=$(git rev-parse --verify "$FROM_MAIN^{commit}") || fail "no commit $FROM_MAIN: fetch the full history"
echo "main: $(git log -1 --format='%h %s' "$MAIN")"
git archive "$MAIN" deploy/csi ci/k8s-csi | tar -x -C "$WORK"
[ ! -e "$WORK/deploy/csi/hosts.yaml" ] ||
  fail "main's deploy/csi at $MAIN has a hosts pod: this upgrade path is ci/e2e-csi-upgrade.sh's"
if docker pull -q "ghcr.io/mcurcio/agentfs:$MAIN"; then
  docker tag "ghcr.io/mcurcio/agentfs:$MAIN" agentfs:main
  pass "main's image ghcr.io/mcurcio/agentfs:$MAIN pulled"
else
  echo "ghcr.io/mcurcio/agentfs:$MAIN cannot be pulled: building it from $MAIN"
  git worktree add --detach "$WORK/src" "$MAIN"
  docker build -q -t agentfs:main "$WORK/src" >/dev/null
  git worktree remove --force "$WORK/src"
  pass "main's image built from $MAIN"
fi
kind load docker-image agentfs:main --name "$KIND_CLUSTER"
# main's CI overlay, its image main's (the overlay names agentfs:ci).
mkdir -p "$WORK/main-driver"
cat >"$WORK/main-driver/kustomization.yaml" <<EOF
apiVersion: kustomize.config.k8s.io/v1beta1
kind: Kustomization
resources:
  - ../ci/k8s-csi/driver
images:
  - name: agentfs
    newTag: main
EOF

step "git server"
rm -rf "$REMOTE"
git init -q --bare "$REMOTE"
others=$(grep -v "^agentfs:" "$GIT_SERVER_HTPASSWD" || true)
{ [ -n "$others" ] && echo "$others"; echo "agentfs:$(openssl passwd -apr1 ci-csi-password)"; } \
  >"$GIT_SERVER_HTPASSWD"
GW=$(gateway)
[ -n "$GW" ] || fail "no IPv4 gateway on the kind network"

step "main's driver, a claim and a pod writing to it"
kubectl apply -f "$WORK/deploy/csi/namespace.yaml"
# Both releases' remote: main's profile over http, this tree's over https.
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
runner_ca_secret "$DNS" agentfs-csi-credentials ci-origin-ca
kubectl apply -k "$WORK/main-driver"
# Both DaemonSets are OnDelete, which `kubectl rollout status` refuses.
OLD_PLUGIN=$(ready_pod "$PLUGIN_LABEL")
assert_eq agentfs:main "$(kd get pod "$OLD_PLUGIN" -o jsonpath='{.spec.containers[?(@.name=="agentfs-csi")].image}')" \
  "main's node plugin $OLD_PLUGIN runs main's image"
assert_eq false "$(kubectl get csidriver "$DRIVER" -o jsonpath='{.spec.attachRequired}')" \
  "main's CSIDriver has no attach step"
kubectl apply -f "$WORK/ci/k8s-csi/apps/storageclass.yaml"
kubectl apply -f - <<EOF
apiVersion: v1
kind: Namespace
metadata:
  name: $APPS
  labels:
    pod-security.kubernetes.io/enforce: restricted
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata: { name: old, namespace: $APPS }
spec:
  storageClassName: agentfs-ci
  accessModes: [ReadWriteOnce]
  resources: { requests: { storage: 1Gi } }
EOF
# A pod on the claim: <script> after the volume is mounted at /data.
pod_on_old() { # name script
  ka apply -f - <<EOF
apiVersion: v1
kind: Pod
metadata: { name: $1 }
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
    - name: c
      image: agentfs:ci
      imagePullPolicy: IfNotPresent
      command:
        - sh
        - -c
        - |
$(sed 's/^/          /' <<<"$2")
      securityContext:
        allowPrivilegeEscalation: false
        capabilities: { drop: [ALL] }
      volumeMounts:
        - { name: data, mountPath: /data }
  volumes:
    - name: data
      persistentVolumeClaim: { claimName: old }
EOF
  ka wait --for=condition=Ready "pod/$1" --timeout=300s >/dev/null || fail "the pod $1 on claim old never became Ready"
}
# Writes before.txt, syncs it, then reads it once a second: `read ok`, or
# `read failed: <error>` with the error the read saw.
pod_on_old across "trap 'exit 0' TERM
printf 'from main' >/data/before.txt && sync /data/before.txt && echo written || echo 'write failed'
while :; do
  if out=\$(cat /data/before.txt 2>&1); then echo 'read ok'; else echo \"read failed: \$out\"; fi
  sleep 1
done"
ka logs -f across >"$LOGS/across.log" 2>&1 &
seen_write() { grep -qx written "$LOGS/across.log"; }
wait_for 60 seen_write || fail "the pod across never wrote before.txt: $(cat "$LOGS/across.log")"
PV=$(ka get pvc old -o jsonpath='{.spec.volumeName}')
HANDLE=$(kubectl get pv "$PV" -o jsonpath='{.spec.csi.volumeHandle}')
[ -n "$HANDLE" ] || fail "the claim old has no volume"
kubectl get pv "$PV" -o jsonpath='{.spec.csi.volumeAttributes}' >"$LOGS/main-context.json"
pass "main's volume $HANDLE (context $(cat "$LOGS/main-context.json")) holds before.txt"
if grep -q '"identity"' "$LOGS/main-context.json"; then
  fail "main's PV carries an identity: this is not main's context"
fi

step "the upgrade, as the runbook says"
# The CSIDriver's attachRequired is immutable: deleted before the apply.
kubectl delete csidriver "$DRIVER"
kubectl apply -k ci/k8s-csi/driver
assert_eq true "$(kubectl get csidriver "$DRIVER" -o jsonpath='{.spec.attachRequired}')" \
  "the new CSIDriver has the attach step"
kd rollout status deployment/agentfs-csi-controller --timeout=300s >/dev/null ||
  fail "the controller never became Ready"
pass "the controller (csi-attacher, agentfs-csi --controller-only) is Ready"
# The runbook's per-node loop on the one node; the node is not drained, so
# that `across` runs through the plugin's replacement.
old=$(kd get pod -l "$PLUGIN_LABEL" --field-selector spec.nodeName="$NODE" -o name)
assert_eq "pod/$OLD_PLUGIN" "$old" "the old plugin pod is still main's"
kd delete "$old"
until new=$(kd get pod -l "$PLUGIN_LABEL" --field-selector spec.nodeName="$NODE" -o name) &&
  [ -n "$new" ] && [ "$new" != "$old" ]; do sleep 2; done
kd wait "$new" --for=condition=Ready --timeout=5m >/dev/null || fail "the new plugin pod $new never became Ready"
assert_eq agentfs:ci "$(kd get "$new" -o jsonpath='{.spec.containers[?(@.name=="agentfs-csi")].image}')" \
  "the new plugin pod $new runs this tree's image"
ready_pod "$HOSTS_LABEL" >/dev/null

step "(1) main's PV is attached"
va_attached() {
  local said # captured first: grep closing a pipe would fail it (pipefail)
  said=$(kubectl get volumeattachment -o jsonpath="{range .items[?(@.spec.source.persistentVolumeName==\"$PV\")]}{.status.attached}{\"\\n\"}{end}")
  grep -qx true <<<"$said"
}
wait_for 180 va_attached || fail "the VolumeAttachment of main's PV $PV is not attached: $(kubectl get volumeattachment -o wide)"
pass "the VolumeAttachment of main's PV $PV is attached"

step "what the pod across saw"
# Its reads for 30 s after the new plugin is Ready: the runbook says they
# fail (ENOTCONN) until the new plugin has opened its view again.
sleep 30
failed=$(grep -c '^read failed' "$LOGS/across.log" || true)
last=$(grep '^read ' "$LOGS/across.log" | tail -n 1)
first_error=$(grep -m1 '^read failed' "$LOGS/across.log" || true)
summary "A pod running through the upgrade from main: $failed failed read(s) (first: ${first_error:-none}); its last read: $last"

step "(2) a new pod on the old claim"
ka delete pod across --wait=true --timeout=180s || fail "the pod across could not be deleted (its NodeUnpublish)"
pod_on_old after "trap 'exit 0' TERM
printf 'after the upgrade' >/data/after.txt && sync /data/after.txt
while :; do sleep 1; done"
assert_eq "from main" "$(ka exec after -- cat /data/before.txt)" "the new pod reads main's before.txt"
assert_eq "after the upgrade" "$(ka exec after -- cat /data/after.txt)" "and its own after.txt"

step "(3) no FailedAttachVolume"
assert_eq "" "$(ka get events --field-selector reason=FailedAttachVolume -o jsonpath='{range .items[*]}{.involvedObject.name}: {.message}{"\n"}{end}')" \
  "no pod on the claim had a FailedAttachVolume event"

step "(4) the history holds both writes"
in_history() { # file content
  [ "$(hgit show "$(file_rev "$1")" 2>/dev/null)" = "$2" ]
}
wait_for 120 in_history before.txt "from main" || fail "the history lacks main's before.txt"
wait_for 120 in_history after.txt "after the upgrade" || fail "the history lacks after.txt"
pass "the volume's history holds before.txt and after.txt"

ka delete pod after --wait=true --timeout=120s
pass "main's volume is served by the new release after the runbook's upgrade"
