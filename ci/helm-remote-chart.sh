#!/usr/bin/env bash
# Checks charts/agentfs-remote's renders (docs/helm.md, "How it is tested"):
# every mode (the plain remote object, a namespace's remote, the GitHub App
# token through ESO, and charts/agentfs-csi's shared class) object by object
# (ci/helm-remote-chart.py), then every render validated with kubeconform
# against the Kubernetes API's schemas and the ESO CRDs of
# ci/install-kubeconform.sh, both pinned, strictly: an unknown or misspelt
# field fails, and so does a kind with no pinned schema. ESO runs in
# ci/e2e-csi-remotes.sh, not here.
#
# Needs helm, python3 with PyYAML and curl. Uses kubeconform from PATH when
# KUBECONFORM_DIR names an install of ci/install-kubeconform.sh; otherwise
# installs one into a temporary directory.
#
#   ci/helm-remote-chart.sh

set -euo pipefail
. "$(dirname "$0")/lib.sh"
cd "$(dirname "$0")/.."

work=$(mktemp -d)
on_exit 'rm -rf "$work"'

tools=${KUBECONFORM_DIR:-}
if [ -z "$tools" ]; then
  tools="$work/kubeconform"
  ci/install-kubeconform.sh "$tools" >/dev/null
fi

step "render checks"
python3 ci/helm-remote-chart.py "$work/renders"

step "schemas (the Kubernetes API's and ESO's CRDs, pinned)"
"$tools/bin/kubeconform" -strict -summary -output text \
  -schema-location "$tools/schemas/kubernetes/{{.ResourceKind}}{{.KindSuffix}}.json" \
  -schema-location "$tools/schemas/{{.Group}}/{{.ResourceKind}}_{{.ResourceAPIVersion}}.json" \
  "$work"/renders/*.yaml || fail "a render is refused by its schema"
pass "every render matches its schema"

step "helm-remote-chart passed"
