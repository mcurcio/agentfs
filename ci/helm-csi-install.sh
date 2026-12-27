#!/usr/bin/env bash
# Installs the CSI driver from charts/agentfs-csi with chart-testing
# (`ct install`, its values in charts/agentfs-csi/ci/) into the kind
# cluster of the helm workflow's e2e job, for ci/e2e-csi.sh to test with
# CSI_INSTALL=chart (docs/helm.md). The release is kept
# (--skip-clean-up) so the e2e runs against it.
#
# Before the install, what the CI overlay ci/k8s-csi/driver adds to
# deploy/csi: the privileged namespace (deploy/csi/namespace.yaml), the
# runner's git server Service and the remote `origin` as a remote object,
# with the runner's CA (the remote is on https), and its grant: the Role
# and RoleBinding of deploy/csi/remote-origin.yaml, made out of band as
# an owner who keeps the login out of the chart's values does.
#
# Needs kubectl, helm and ct, and a kind cluster with agentfs:ci loaded.

set -euo pipefail
cd "$(dirname "$0")/.."
: "${GIT_SERVER_DIR:?start ci/git-http-server.sh first}"

NS=agentfs-csi
kubectl apply -f deploy/csi/namespace.yaml
kubectl apply -f ci/k8s-csi/driver/git-server.yaml
# The CI-only password of the throwaway git server (ci/e2e-csi.sh).
kubectl -n "$NS" create secret generic agentfs-remote-origin \
  --from-literal=config=$'[remote "origin"]\n\turl = https://git-server.agentfs-csi.svc.cluster.local:8443/git/history.git\n\tagentfsPushInterval = 0\n' \
  --from-literal=claimNamespaces='*' \
  --from-literal=agentfsCredentials=$'username=agentfs\npassword=ci-csi-password\n' \
  --from-file=agentfsCAInfo="$GIT_SERVER_DIR/tls/ca.crt" \
  --dry-run=client -o yaml | kubectl apply -f -
kubectl -n "$NS" create role agentfs-remote-origin --verb=get,list,watch \
  --resource=secrets --resource-name=agentfs-remote-origin \
  --dry-run=client -o yaml | kubectl apply -f -
kubectl -n "$NS" create rolebinding agentfs-remote-origin --role=agentfs-remote-origin \
  --serviceaccount="$NS:agentfs-csi-node" \
  --dry-run=client -o yaml | kubectl apply -f -

ct install --config ci/ct.yaml --charts charts/agentfs-csi --release-name agentfs-csi \
  --namespace "$NS" --skip-clean-up

helm list -n "$NS"
