#!/usr/bin/env bash
# Installs the pinned kubeconform into <dir>/bin and the External Secrets
# Operator's CRDs, as kubeconform's JSON schemas, into <dir>/schemas, each
# download checked against its SHA-256: the one home of both pins, for
# ci/helm-remote-chart.sh (docs/helm.md, "How it is tested").
#
# The ESO CRDs come from ESO's Helm chart of the pinned release
# (charts.external-secrets.io; the digest is its index's), rendered with
# helm and converted by ci/crd-jsonschema.py to
# <dir>/schemas/<group>/<kind>_<version>.json.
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
# The External Secrets Operator 3.0.0's Helm chart, whose CRDs give
# external-secrets.io/v1 ExternalSecret and
# generators.external-secrets.io/v1alpha1 GithubAccessToken.
ESO_CHART_VERSION=3.0.0
ESO_CHART_SHA256=94fd12937d82a2c26b809b1bf4b1d1425f89ee10d9e9ff420d45891f3cbed56a
# The CRDs the agentfs-remote chart renders objects of.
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

chart="$dir/external-secrets-$ESO_CHART_VERSION.tgz"
curl -fsSL --retry 4 --retry-all-errors -o "$chart" \
  "https://github.com/external-secrets/external-secrets/releases/download/helm-chart-$ESO_CHART_VERSION/external-secrets-$ESO_CHART_VERSION.tgz"
echo "$ESO_CHART_SHA256  $chart" | sha256sum -c --quiet -
for crd in "${ESO_CRDS[@]}"; do
  helm template eso "$chart" --show-only "templates/crds/$crd.yaml"
  echo "---"
done | python3 "$here/crd-jsonschema.py" "$dir/schemas"
