#!/usr/bin/env bash
# Checks charts/agentfs-remote's renders (docs/helm.md, "How it is tested"):
# every mode (the plain remote object, the GitHub App token through ESO,
# each with and without its StorageClass) object by object
# (ci/helm-remote-chart.py), then every render validated with kubeconform
# against the Kubernetes API's schemas and the ESO CRDs of
# ci/install-kubeconform.sh, strictly: an unknown or misspelt field fails.
# No ESO runs and no token is minted.
#
# Needs helm, python3 with PyYAML and curl. Uses kubeconform from PATH when
# KUBECONFORM_DIR names an install of ci/install-kubeconform.sh; otherwise
# installs one into a temporary directory.
#
#   ci/helm-remote-chart.sh

set -euo pipefail
. "$(dirname "$0")/lib.sh"
cd "$(dirname "$0")/.."

# The Kubernetes version whose API schemas the objects are checked against:
# ci/install-kind.sh's kubectl and kind node.
KUBERNETES_VERSION=1.37.0

work=$(mktemp -d)
on_exit 'rm -rf "$work"'

tools=${KUBECONFORM_DIR:-}
if [ -z "$tools" ]; then
  tools="$work/kubeconform"
  ci/install-kubeconform.sh "$tools" >/dev/null
fi

step "render checks"
python3 ci/helm-remote-chart.py "$work/renders"

step "schemas (Kubernetes $KUBERNETES_VERSION, ESO CRDs)"
"$tools/bin/kubeconform" -strict -summary -output text \
  -kubernetes-version "$KUBERNETES_VERSION" \
  -schema-location default \
  -schema-location "$tools/schemas/{{.Group}}/{{.ResourceKind}}_{{.ResourceAPIVersion}}.json" \
  "$work"/renders/*.yaml || fail "a render is refused by its schema"
pass "every render matches its schema"

step "helm-remote-chart passed"
