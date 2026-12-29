#!/usr/bin/env bash
# `helm upgrade` from the commit before to this tree, on a real Kubernetes
# API (docs/helm.md "Upgrades"): no release may need an object deleted by
# hand first. Kubernetes refuses a change of an immutable field (a
# StorageClass's parameters, a CSIDriver's attachRequired, a StatefulSet's
# volumeClaimTemplates), and only its API server knows them all. Main's chain
# has no gap: a push is checked against the last commit main passed this
# workflow at, so a commit after a red one cannot hide its break.
#
# It passes when
#
#   (1) charts/agentfs-csi and charts/agentfs-remote of the commit before
#       install, and upgrade to this tree's under the same values;
#   (2) every StorageClass, CSIDriver, StatefulSet and claim from before is
#       still there, the same object (its UID), not one made again;
#   (3) an upgrade that does change a class's parameters is refused, so (1)
#       would see one;
#   (4) the way to change one, as docs/runbooks/remote-objects.md
#       "Changing the shared class" writes it: a class of a new name, the old
#       one kept, the same object;
#   (5) with the git server kept on its release (docs/helm.md "Keeping the
#       git server on its release"), an upgrade to another release of the
#       driver changes nothing of the server's pod.
#
# The values are the older commit's (ci/helm/upgrade-csi-values.yaml,
# remote-origin-values.yaml), as an operator's are, unchanged across the
# upgrade. This tree's stand in where that commit has none, and for the upgrade alone when
# this tree's chart refuses the older ones. They set nothing that feeds an
# immutable field unless the chart needs it, so a changed default shows.
#
# The commit before is the merge base with the first of $UPGRADE_FROM
# (commits, default origin/main) that is not HEAD itself, else HEAD's parent.
#
# Needs helm, kubectl, git with that commit fetched, and an empty kind
# cluster. No pod has to run, so it needs no image.

cd "$(dirname "$0")/.."
. ci/lib.sh

NS=agentfs-csi
WORK=$(mktemp -d)
on_exit 'rm -rf "$WORK"'

# The objects an upgrade must keep, one `kind/name uid` a line.
kept() {
  local uid='{range .items[*]}{.kind}/{.metadata.name} {.metadata.uid}{"\n"}{end}'
  kubectl get storageclass,csidriver -o jsonpath="$uid"
  kubectl -n "$NS" get statefulset,persistentvolumeclaim -o jsonpath="$uid"
}
claim_made() { [ -n "$(kubectl -n "$NS" get persistentvolumeclaim -o name)" ]; }

# The values file <file> for the older chart: that commit's, else this tree's.
old_values() { # file
  if [ -f "$WORK/old/ci/helm/$1" ]; then echo "$WORK/old/ci/helm/$1"; else echo "ci/helm/$1"; fi
}
# The one for this tree's chart: the older one, unless the chart refuses it.
new_values() { # chart file
  local old
  old=$(old_values "$2")
  if helm template check "charts/$1" -n "$NS" -f "$old" >/dev/null 2>"$WORK/render.log"; then
    echo "$old"
  else
    echo "$1 refuses the older $2, so the upgrade takes this tree's: $(cat "$WORK/render.log")" >&2
    echo "ci/helm/$2"
  fi
}
commit_before() {
  local head commit base
  head=$(git rev-parse HEAD)
  for commit in ${UPGRADE_FROM:-origin/main}; do
    base=$(git merge-base HEAD "$commit") || continue
    [ "$base" = "$head" ] || { echo "$base"; return; }
  done
  git rev-parse --verify --quiet 'HEAD^1'
}

step "the commit before"
FROM=$(commit_before) || fail "no commit before HEAD: fetch the full history"
echo "from $(git log -1 --format='%h %s' "$FROM")"
echo "to   $(git log -1 --format='%h %s' HEAD)"
mkdir "$WORK/old"
git archive "$FROM" charts deploy ci/helm | tar -x -C "$WORK/old"
CSI_VALUES=$(new_values agentfs-csi upgrade-csi-values.yaml)
REMOTE_VALUES=$(new_values agentfs-remote remote-origin-values.yaml)

step "(1) install the older charts, then upgrade them to this tree's"
kubectl apply -f "$WORK/old/deploy/csi/namespace.yaml"
helm install agentfs-csi "$WORK/old/charts/agentfs-csi" -n "$NS" \
  -f "$(old_values upgrade-csi-values.yaml)" >/dev/null
helm install agentfs-remote-origin "$WORK/old/charts/agentfs-remote" -n "$NS" \
  -f "$(old_values remote-origin-values.yaml)" >/dev/null
wait_for 60 claim_made || fail "the git server's StatefulSet made no claim"
kept | sort >"$WORK/before"
cat "$WORK/before"
kubectl apply -f deploy/csi/namespace.yaml
upgrade() { # release chart values [helm args...]
  local release=$1 chart=$2 values=$3
  shift 3
  helm upgrade "$release" "charts/$chart" -n "$NS" -f "$values" "$@" >/dev/null 2>"$WORK/upgrade.log"
}
RULE='a changed setting of a class needs a class of a new name, never an object deleted by hand (docs/helm.md "Upgrades")'
upgrade agentfs-csi agentfs-csi "$CSI_VALUES" ||
  fail "the CSI chart does not upgrade: $(cat "$WORK/upgrade.log"); $RULE"
upgrade agentfs-remote-origin agentfs-remote "$REMOTE_VALUES" ||
  fail "the remote chart does not upgrade: $(cat "$WORK/upgrade.log"); $RULE"
pass "(1) both charts upgraded with nothing deleted"

step "(2) the same objects"
kept | sort >"$WORK/after"
gone=$(comm -23 "$WORK/before" "$WORK/after")
[ -z "$gone" ] || fail "removed or made again by the upgrade: $gone; $RULE"
pass "(2) all $(wc -l <"$WORK/before") are the ones from before"

step "(3) a changed class parameter is refused"
if upgrade agentfs-csi agentfs-csi "$CSI_VALUES" --set remoteClass.patchRemote=mirror; then
  fail "a changed StorageClass parameter upgraded: this check would miss one"
fi
assert_contains "$(cat "$WORK/upgrade.log")" '"agentfs-remote" is invalid: parameters' "the API server's refusal"
pass "(3) the API server refuses it"

step "(4) the setting changed under a new class name, the old class kept"
old_class() { grep '^StorageClass/agentfs-remote ' "$1"; }
old=$(old_class "$WORK/before") || fail "the older charts made no class agentfs-remote"
runbook_block remote-objects.md change-shared-class >"$WORK/renamed.yaml"
upgrade agentfs-csi agentfs-csi "$CSI_VALUES" -f "$WORK/renamed.yaml" ||
  fail "the runbook's values do not upgrade: $(cat "$WORK/upgrade.log")"
kept >"$WORK/renamed"
assert_eq "$old" "$(old_class "$WORK/renamed" || true)" "the old class is the same object"
assert_eq '{pvcNamespace}' \
  "$(kubectl get storageclass agentfs-remote-mirror -o jsonpath='{.parameters.patchRemote}')" \
  "the new class has the new setting"

step "(5) a release of the driver leaves the kept git server's pod alone"
server_pod() { # generation, the one observed, the pod's revision
  kubectl -n "$NS" get statefulset agentfs-git-server \
    -o jsonpath='{.metadata.generation} {.status.observedGeneration} {.status.updateRevision}'
}
settled() {
  local wanted observed _
  read -r wanted observed _ < <(server_pod)
  [ -n "$wanted" ] && [ "$wanted" = "$observed" ]
}
driver_images() { kubectl -n "$NS" get daemonset agentfs-csi-node -o jsonpath='{.spec.template.spec.containers[*].image}'; }
release() { # driver tag, helm args...
  local tag=$1
  shift
  upgrade agentfs-csi agentfs-csi "$CSI_VALUES" --set image.tag="$tag" "$@" ||
    fail "the driver does not upgrade to $tag: $(cat "$WORK/upgrade.log")"
  wait_for 60 settled || fail "the git server's StatefulSet was not observed"
}
revision() { server_pod | cut -d' ' -f3; }
digest() { echo "sha256:$(printf "$1%.0s" {1..64})"; }
OLD=$(digest a) SERVER=$(digest b) NEW=$(digest c)
KEPT=(--set server.image.tag=1.0.0 --set server.image.digest="$SERVER"
  --set server.agentfsImage.tag=1.0.0 --set server.agentfsImage.digest="$OLD")
# A server that follows the driver, then kept where it is as the driver moves.
release 1.0.0 --set image.digest="$OLD" --set server.image.tag=1.0.0 --set server.image.digest="$SERVER"
before=$(revision)
release 1.1.0 --set image.digest="$NEW" "${KEPT[@]}"
assert_contains "$(driver_images)" ":1.1.0@$NEW" "the driver moved"
assert_eq "$before" "$(revision)" "the kept server's pod is unchanged"
release 1.1.0 --set image.digest="$NEW"
[ "$before" != "$(revision)" ] || fail "(5) a server that is not kept did not follow the driver"
pass "(5) the server's pod changes only with its own release"
