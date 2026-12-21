#!/usr/bin/env bash
# Checks that charts/agentfs-csi refuses to render the remotes the driver
# refuses (docs/helm.md, "How it is tested"; docs/runbooks/remote-objects.md),
# each naming why, and renders the ones it accepts: a claimNamespaces of `*`
# beside other names, a file key or agentfsSshAgent in `config` in any
# letter case, agentfsRootBranch in any case, and the reserved name.
#
# Needs helm.
#
#   ci/helm-refusals.sh

set -euo pipefail
. "$(dirname "$0")/lib.sh"
cd "$(dirname "$0")/.."

work=$(mktemp -d)
on_exit 'rm -rf "$work"'

render() { # values-json
  printf '%s' "$1" >"$work/values.json"
  helm template agentfs-csi charts/agentfs-csi --namespace agentfs-csi \
    -f "$work/values.json" >"$work/out" 2>&1
}

refused() { # what values-json text
  if render "$2"; then
    fail "$1: rendered"
  fi
  grep -F -- "$3" "$work/out" >/dev/null || fail "$1: refused, but not naming '$3': $(cat "$work/out")"
  pass "$1"
}

accepted() { # what values-json
  render "$2" || fail "$1: refused: $(cat "$work/out")"
  pass "$1"
}

remote() { # config-json namespaces-json [name]
  printf '{"remotes":{"%s":{"config":%s,"claimNamespaces":%s}}}' "${3:-origin}" "$1" "$2"
}
URL='"url":"https://git.example.com/a.git"'

step "claimNamespaces"
accepted "claimNamespaces [*]" "$(remote "{$URL}" '["*"]')"
accepted "claimNamespaces [a, b]" "$(remote "{$URL}" '["team-a","team-b"]')"
refused "claimNamespaces [*, a]" "$(remote "{$URL}" '["*","team-a"]')" "claimNamespaces"
refused "claimNamespaces [a, *]" "$(remote "{$URL}" '["team-a","*"]')" "claimNamespaces"
refused "claimNamespaces []" "$(remote "{$URL}" '[]')" "claimNamespaces"

step "file keys in config, in any letter case"
for key in agentfsCredentials agentfscredentials AGENTFSCAINFO agentfsSSHKey \
  agentfsSshKeyPassphrase AgentfsKnownHosts agentfsLFSCredentials; do
  refused "config.$key" "$(remote "{$URL,\"$key\":\"/etc/x\"}" '["*"]')" "a path is not a remote object's"
done
refused "config.agentfsCredentials names its files key" \
  "$(remote "{$URL,\"AGENTFSCREDENTIALS\":\"/etc/x\"}" '["*"]')" "remotes.origin.files.agentfsCredentials"
for key in agentfsSshAgent AGENTFSSSHAGENT; do
  refused "config.$key" "$(remote "{$URL,\"$key\":\"/run/agent.sock\"}" '["*"]')" "no SSH agent socket"
done
for key in agentfsRootBranch AGENTFSROOTBRANCH; do
  refused "config.$key" "$(remote "{$URL,\"$key\":\"main\"}" '["*"]')" "never published"
done

step "names"
refused "the reserved name agentfs-server" "$(remote "{$URL}" '["*"]' agentfs-server)" "agentfs-server"

step "helm-refusals passed"
