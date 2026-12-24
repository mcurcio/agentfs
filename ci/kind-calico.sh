#!/usr/bin/env bash
# Installs Calico, pinned, as the network plugin of a kind cluster made by
# ci/kind-cluster.sh from a config with disableDefaultCNI (ci/kind/calico.yaml),
# and waits for the node and cluster DNS to be ready. Calico drops a pod's
# packets until its policy is in place, so a deny-all NetworkPolicy holds
# from a pod's first packet, to other pods and to the node alike; kindnet
# admits a new pod's first packets for a second or so.
#
# The manifest is Calico's own calico.yaml, checked against its SHA-256, with
# each image pinned to its digest, its pool set to the config's podSubnet
# and IP-in-IP off (one node). Its images are on quay.io, not Docker Hub.
#
# Usage: ci/kind-calico.sh CLUSTER POD_SUBNET
#   e.g. ci/kind-calico.sh agentfs-bridge 10.244.0.0/16

set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
. "$here/lib.sh"

cluster=${1:?cluster name}
subnet=${2:?pod subnet, e.g. 10.244.0.0/16}
context=kind-$cluster

# Calico v3.33.1 (https://github.com/projectcalico/calico/releases/tag/v3.33.1).
CALICO_VERSION=v3.33.1
CALICO_MANIFEST_SHA256=3368e62807b949438842e31f46c9b6df741731b4c755d0a622dd062b2cb20495
CALICO_IMAGES=(
  calico:sha256:fc7c26a079896ada2bea3b0bd7732430e0b095a9af726ed2150fe0894d748d4b
  third-party-cni-plugins:sha256:3e1f07559df83c36cc3ff6db7d288e8893893ea9517434d5d9cf1e326737b6f3
  node:sha256:1820b229f4aa6192bd2fc73930fcebd724387e6b8ff944c45061e81529bbd337
)

work=$(mktemp -d)
on_exit "rm -rf '$work'"
download_pinned \
  "https://raw.githubusercontent.com/projectcalico/calico/$CALICO_VERSION/manifests/calico.yaml" \
  "$work/calico.yaml" "$CALICO_MANIFEST_SHA256" ||
  fail "could not download Calico's manifest"

pins=()
for image in "${CALICO_IMAGES[@]}"; do
  name=${image%%:*}
  pins+=(-e "s|image: quay.io/calico/$name:$CALICO_VERSION\$|image: quay.io/calico/$name:$CALICO_VERSION@${image#*:}|")
done
sed "${pins[@]}" \
  -e 's|^\( *\)# - name: CALICO_IPV4POOL_CIDR$|\1- name: CALICO_IPV4POOL_CIDR|' \
  -e "s|^\\( *\\)#   value: \"192.168.0.0/16\"\$|\\1  value: \"$subnet\"|" \
  "$work/calico.yaml" >"$work/pinned.yaml"
# Single node: no tunnel between nodes.
python3 - "$work/pinned.yaml" <<'PY'
import re, sys
path = sys.argv[1]
text = open(path).read()
text, n = re.subn(r'(- name: CALICO_IPV4POOL_IPIP\n\s+value: )"Always"', r'\1"Never"', text)
assert n == 1, "CALICO_IPV4POOL_IPIP not found once"
open(path, "w").write(text)
PY
unpinned=$(grep -E '^ *image: ' "$work/pinned.yaml" | grep -v '@sha256:' || true)
[ -z "$unpinned" ] || fail "Calico images without a digest: $unpinned"
grep -qF "value: \"$subnet\"" "$work/pinned.yaml" || fail "Calico's pool is not $subnet"

kubectl --context "$context" apply --server-side -f "$work/pinned.yaml" >/dev/null
if ! kubectl --context "$context" -n kube-system rollout status daemonset/calico-node --timeout 240s ||
  ! kubectl --context "$context" -n kube-system rollout status deployment/calico-kube-controllers --timeout 120s ||
  ! kubectl --context "$context" wait --for=condition=Ready node --all --timeout 120s ||
  ! kubectl --context "$context" -n kube-system rollout status deployment/coredns --timeout 120s; then
  kubectl --context "$context" -n kube-system get pods -o wide || true
  kubectl --context "$context" -n kube-system logs daemonset/calico-node --all-containers --tail 80 || true
  fail "Calico did not come up"
fi
echo "Calico $CALICO_VERSION is the network plugin of $cluster"
