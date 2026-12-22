#!/usr/bin/env bash
# Installs the pinned kubeconform into <dir>/bin and the JSON schemas
# ci/helm-remote-chart.sh validates against (docs/helm.md, "How it is
# tested"), each download checked against its SHA-256:
#
# - the Kubernetes API's, of the kinds the remote chart renders, from
#   yannh/kubernetes-json-schema at a fixed commit, for ci/install-kind.sh's
#   Kubernetes version, as <dir>/schemas/kubernetes/<kind>-<group>-<version>.json;
# - the External Secrets Operator's CRDs, from ESO's pinned Helm chart
#   (eso_chart, ci/lib.sh), rendered with helm and converted by
#   ci/crd-jsonschema.py to <dir>/schemas/<group>/<kind>_<version>.json.
#
# Needs curl, helm and python3 with PyYAML. Linux amd64 only. Add
# <dir>/bin to PATH yourself.
#
# Usage: ci/install-kubeconform.sh <dir>

set -euo pipefail
. "$(dirname "$0")/lib.sh"

# kubeconform v0.8.0 (https://github.com/yannh/kubeconform/releases/tag/v0.8.0).
KUBECONFORM_VERSION=v0.8.0
KUBECONFORM_SHA256=9bc2bffbf71f261128533edaf912153948b7ff238f9a531ae6d34466ec287883
# The Kubernetes version: ci/install-kind.sh's kubectl and kind node. Its
# schemas at this commit of yannh/kubernetes-json-schema, each with its
# SHA-256: a new version there fails here until they are pinned again.
KUBERNETES_VERSION=$(sed -n 's/^KUBECTL_VERSION=//p' "$(dirname "$0")/install-kind.sh")
K8S_SCHEMAS_COMMIT=d1c4696e4196b30341bd6831f1eaead0585ce936
K8S_SCHEMAS=(
  secret-v1:de761ccb06bd1d2c641fb57397f61b68e7ff53a384f0817ce40e5ded8cee86f3
  role-rbac-v1:09e6af32ea82c8ed3ca322261d67de0a776ec79da15635a599e43e63afbec4af
  rolebinding-rbac-v1:005bd663d1ffdf7434209ea0808f9101a537f3d1bbba86c7dc97e062927b7fcf
  storageclass-storage-v1:9704bb88ec73ed37f8d565dbd2d2ee1e8ee61b5ec63c96a5a61926d6971ef3c9
)
# ESO's CRDs the agentfs-remote chart renders objects of:
# external-secrets.io/v1 ExternalSecret and
# generators.external-secrets.io/v1alpha1 GithubAccessToken.
ESO_CRDS=(externalsecret githubaccesstoken)

dir=${1:?install directory}
mkdir -p "$dir/bin" "$dir/schemas"
here=$(cd "$(dirname "$0")" && pwd)

tgz="$dir/kubeconform.tar.gz"
curl -fsSL --retry 4 --retry-all-errors -o "$tgz" \
  "https://github.com/yannh/kubeconform/releases/download/$KUBECONFORM_VERSION/kubeconform-linux-amd64.tar.gz"
echo "$KUBECONFORM_SHA256  $tgz" | sha256sum -c --quiet -
tar -xzf "$tgz" -C "$dir/bin" kubeconform
"$dir/bin/kubeconform" -v

[ -n "$KUBERNETES_VERSION" ] || fail "no KUBECTL_VERSION in ci/install-kind.sh"
mkdir -p "$dir/schemas/kubernetes"
for schema in "${K8S_SCHEMAS[@]}"; do
  download_pinned \
    "https://raw.githubusercontent.com/yannh/kubernetes-json-schema/$K8S_SCHEMAS_COMMIT/$KUBERNETES_VERSION-standalone-strict/${schema%%:*}.json" \
    "$dir/schemas/kubernetes/${schema%%:*}.json" "${schema#*:}"
done

chart=$(eso_chart "$dir")
for crd in "${ESO_CRDS[@]}"; do
  helm template eso "$chart" --show-only "templates/crds/$crd.yaml"
  echo "---"
done | python3 "$here/crd-jsonschema.py" "$dir/schemas"
