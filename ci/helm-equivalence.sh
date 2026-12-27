#!/usr/bin/env bash
# Checks that the charts render what deploy/ holds (docs/helm.md):
# charts/agentfs-csi with charts/agentfs-remote's remote `origin` against
# deploy/csi and the StorageClasses of deploy/csi/example, the sidecar library through
# deploy/examples/helm-sidecar against deploy/sidecar, and the CSI chart's
# alerts option against deploy/alerts/prometheusrule.yaml. Object by object,
# field by field (ci/helm-equivalence.py says what is ignored).
#
# Needs helm, kubectl (for kustomize) and python3 with PyYAML.
#
#   ci/helm-equivalence.sh

set -euo pipefail
. "$(dirname "$0")/lib.sh"
cd "$(dirname "$0")/.."

out=$(mktemp -d)
on_exit 'rm -rf "$out"'

echo "== charts/agentfs-csi + charts/agentfs-remote (origin) = deploy/csi + deploy/csi/example StorageClasses"
{
  kubectl kustomize deploy/csi
  echo "---"
  cat deploy/csi/example/storageclass.yaml
  echo "---"
  cat deploy/csi/example/fork-storageclass.yaml
  echo "---"
  cat deploy/csi/example/home-storageclass.yaml
  echo "---"
  cat deploy/csi/example/disk-storageclass.yaml
} >"$out/csi-kustomize.yaml"
{
  helm template agentfs-csi charts/agentfs-csi --namespace agentfs-csi \
    -f ci/helm/deploy-csi-values.yaml
  echo "---"
  helm template agentfs-remote-origin charts/agentfs-remote --namespace agentfs-csi \
    -f ci/helm/remote-origin-values.yaml
} >"$out/csi-helm.yaml"
csi=0
python3 ci/helm-equivalence.py "$out/csi-kustomize.yaml" "$out/csi-helm.yaml" \
  --namespace agentfs-csi || csi=$?

echo "== deploy/examples/helm-sidecar (charts/agentfs-sidecar) = deploy/sidecar"
helm dependency update deploy/examples/helm-sidecar >/dev/null
kubectl kustomize deploy/sidecar >"$out/sidecar-kustomize.yaml"
helm template agentfs-example deploy/examples/helm-sidecar >"$out/sidecar-helm.yaml"
sidecar=0
python3 ci/helm-equivalence.py "$out/sidecar-kustomize.yaml" "$out/sidecar-helm.yaml" \
  --unhash agentfs-config || sidecar=$?

echo "== charts/agentfs-csi alerts.enabled = deploy/alerts/prometheusrule.yaml"
helm template agentfs-csi charts/agentfs-csi --namespace agentfs-csi \
  --set alerts.enabled=true --show-only templates/alerts.yaml >"$out/alerts-helm.yaml"
alerts=0
python3 ci/helm-equivalence.py deploy/alerts/prometheusrule.yaml "$out/alerts-helm.yaml" \
  --object-namespace agentfs-csi || alerts=$?

[ "$csi" = 0 ] && [ "$sidecar" = 0 ] && [ "$alerts" = 0 ]
