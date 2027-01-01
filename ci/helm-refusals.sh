#!/usr/bin/env bash
# Checks that charts/agentfs-remote refuses to render a remote the driver
# refuses (docs/helm.md, "How it is tested"; docs/runbooks/remote-objects.md),
# and values that would make a broken one, each naming why, and renders the
# ones it accepts: a claimNamespaces of `*` beside other names, a file key or
# agentfsSshAgent in `config` in any letter case, agentfsRootBranch in any
# case, the reserved name and a name no Secret can carry; with the GitHub App
# token, a credential file beside it (two writers of one key), an App
# without its ids or key, null permissions (every permission the App has)
# and a refresh interval of 0 or of an hour or more (a token's life); an
# empty claimNamespaces admitting the namespace named `name`, refused when
# the name is no namespace's. And that charts/agentfs-csi's shared class
# (remoteClass) is refused without a git server, under a name a class of
# storageClasses has, with a volumeName lacking {pvName} or an unknown
# patchRemote, and its disks in the driver's own namespace.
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
  helm template agentfs-remote charts/agentfs-remote --namespace agentfs-csi \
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

# A remote's values: <config>, <namespaces>, [name], [more top-level keys].
remote() { # config-json namespaces-json [name] [extra-json-members]
  printf '{"name":"%s","config":%s,"claimNamespaces":%s%s}' "${3:-origin}" "$1" "$2" "${4:+,$4}"
}
URL='"url":"https://git.example.com/a.git"'
APP='"enabled":true,"appID":"1","installID":"2","privateKey":{"secretName":"app-key","key":"key.pem"}'

step "claimNamespaces"
accepted "claimNamespaces [*]" "$(remote "{$URL}" '["*"]')"
accepted "claimNamespaces [a, b]" "$(remote "{$URL}" '["team-a","team-b"]')"
refused "claimNamespaces [*, a]" "$(remote "{$URL}" '["*","team-a"]')" "claimNamespaces"
refused "claimNamespaces [a, *]" "$(remote "{$URL}" '["team-a","*"]')" "claimNamespaces"
accepted "claimNamespaces [] admits the namespace named name" "$(remote "{$URL}" '[]' team-a)"
grep -Fx "  claimNamespaces: $(printf team-a | base64)" "$work/out" >/dev/null ||
  fail "claimNamespaces []: the object does not admit team-a alone: $(cat "$work/out")"
refused "claimNamespaces [] beside a name that is no namespace's" \
  "$(remote "{$URL}" '[]' team-a.history)" "no namespace's name"
refused "no url" "$(remote '{"proxy":"http://p:3128"}' '["*"]')" "url"

step "file keys in config, in any letter case"
for key in agentfsCredentials agentfscredentials AGENTFSCAINFO agentfsSSHKey \
  agentfsSshKeyPassphrase AgentfsKnownHosts agentfsLFSCredentials; do
  refused "config.$key" "$(remote "{$URL,\"$key\":\"/etc/x\"}" '["*"]')" "a path is not a remote object's"
done
refused "config.agentfsCredentials names its files key" \
  "$(remote "{$URL,\"AGENTFSCREDENTIALS\":\"/etc/x\"}" '["*"]')" "files.agentfsCredentials"
for key in agentfsSshAgent AGENTFSSSHAGENT; do
  refused "config.$key" "$(remote "{$URL,\"$key\":\"/run/agent.sock\"}" '["*"]')" "no SSH agent socket"
done
for key in agentfsRootBranch AGENTFSROOTBRANCH; do
  refused "config.$key" "$(remote "{$URL,\"$key\":\"main\"}" '["*"]')" "never published"
done
refused "an unknown file key" "$(remote "{$URL}" '["*"]' origin '"files":{"agentfsSshAgent":"x"}')" "agentfsSshAgent"

step "a claim's files branch"
branch() { # filesBranch-json-members
  remote "{$URL}" '["*"]' origin "\"filesBranch\":{$1}"
}
accepted "a files branch" "$(branch '"claim":"team-a/data","branch":"main","folder":"config"')"
refused "a files branch without its claim" "$(branch '"branch":"main","folder":"config"')" "filesBranch"
refused "a claim without its namespace" "$(branch '"claim":"data","branch":"main","folder":"config"')" "claim"
refused "no folder" "$(branch '"claim":"team-a/data","branch":"main"')" "folder"
for check in soon 500ms 0s; do
  refused "a check of $check" \
    "$(branch "\"claim\":\"team-a/data\",\"branch\":\"main\",\"folder\":\"config\",\"check\":\"$check\"")" "check"
done
patterns() { # patterns-json
  branch "\"claim\":\"team-a/data\",\"branch\":\"main\",\"folder\":\"config\",\"patterns\":$1"
}
accepted "patterns" "$(patterns '["*","!logs/","\\!odd"]')"
for list in '["!logs/"]' '[""]' '["# x"]' '["*","!"]' '["a\nb"]' '["/"]' '["*","!//"]'; do
  refused "the patterns $list" "$(patterns "$list")" "patterns"
done
environment() { # environment-json
  branch "\"claim\":\"team-a/data\",\"branch\":\"main\",\"folder\":\"config\",\"githubEnvironment\":$1"
}
accepted "a GitHub environment" "$(environment '"live site"')"
for name in '" "' '"a\nb"'; do
  refused "the GitHub environment $name" "$(environment "$name")" "githubEnvironment"
done
for name in refs/heads/main 'a b' -main agentfs/x agentfs-retry/x; do
  refused "a branch named '$name'" \
    "$(branch "\"claim\":\"team-a/data\",\"branch\":\"$name\",\"folder\":\"config\"")" "branch"
done
refused "a folder from the root" "$(branch '"claim":"team-a/data","branch":"main","folder":"/config"')" "folder"
accepted "a branch and a folder with slashes" \
  "$(branch '"claim":"team-a/data","branch":"live/config","folder":"apps/data","check":"5m"')"
for key in agentfsFilesBranch AGENTFSFILESFOLDER agentfsfilescheck agentfsFilesPattern agentfsGithubEnvironment; do
  refused "config.$key" "$(remote "{$URL,\"$key\":\"main\"}" '["*"]')" "give it as filesBranch"
done

step "names"
refused "the reserved name agentfs-server" "$(remote "{$URL}" '["*"]' agentfs-server)" "agentfs-server"
refused "the reserved name none" "$(remote "{$URL}" '[]' none)" "no patch remote"
refused "a name no Secret can carry" "$(remote "{$URL}" '["*"]' Bad_Name)" "name"
refused "no name" "{\"config\":{$URL},\"claimNamespaces\":[\"*\"]}" "name"

step "the GitHub App token"
accepted "an App token" "$(remote "{$URL}" '["*"]' origin "\"githubAppToken\":{$APP}")"
refused "a credential file beside the App token" \
  "$(remote "{$URL}" '["*"]' origin "\"githubAppToken\":{$APP},\"files\":{\"agentfsCredentials\":\"x\"}")" \
  "agentfsCredentials"
refused "an App token without its App id" \
  "$(remote "{$URL}" '["*"]' origin '"githubAppToken":{"enabled":true,"installID":"2","privateKey":{"secretName":"k","key":"k"}}')" \
  "appID"
refused "an App token without its key" \
  "$(remote "{$URL}" '["*"]' origin '"githubAppToken":{"enabled":true,"appID":"1","installID":"2"}')" \
  "privateKey"
refused "an App id that is no number" \
  "$(remote "{$URL}" '["*"]' origin '"githubAppToken":{"enabled":true,"appID":"my-app","installID":"2","privateKey":{"secretName":"k","key":"k"}}')" \
  "appID"
refused "a refresh interval that is no duration" \
  "$(remote "{$URL}" '["*"]' origin "\"githubAppToken\":{$APP,\"refreshInterval\":\"half an hour\"}")" \
  "refreshInterval"
for interval in 1s 90s 30m 59m59s 3599s; do
  accepted "a refresh interval of $interval" \
    "$(remote "{$URL}" '["*"]' origin "\"githubAppToken\":{$APP,\"refreshInterval\":\"$interval\"}")"
done
for interval in 0s 0m -1m 60m 3600s 1h 1h30m 59m60s ""; do
  refused "a refresh interval of '$interval': not more than 0 and under an hour" \
    "$(remote "{$URL}" '["*"]' origin "\"githubAppToken\":{$APP,\"refreshInterval\":\"$interval\"}")" \
    "refreshInterval"
done
accepted "empty permissions (contents write)" \
  "$(remote "{$URL}" '["*"]' origin "\"githubAppToken\":{$APP,\"permissions\":{}}")"
refused "null permissions: every permission the App has" \
  "$(remote "{$URL}" '["*"]' origin "\"githubAppToken\":{$APP,\"permissions\":null}")" \
  "permissions"

step "the CSI chart's shared class (remoteClass)"
csi() { # what values-json text|-
  printf '%s' "$2" >"$work/csi.json"
  if helm template agentfs-csi charts/agentfs-csi --namespace agentfs-csi -f "$work/csi.json" \
    >"$work/out" 2>&1; then
    [ "$3" = - ] || fail "$1: rendered"
  else
    [ "$3" != - ] || fail "$1: refused: $(cat "$work/out")"
    grep -F -- "$3" "$work/out" >/dev/null || fail "$1: refused, but not naming '$3': $(cat "$work/out")"
  fi
  pass "$1"
}
SERVER='"server":{"enabled":true}'
csi "the shared class on the chart's server" "{$SERVER,\"remoteClass\":{\"enabled\":true}}" -
csi "the shared class on another install's server" \
  '{"homeServer":{"url":"https://git.example.com:8443"},"remoteClass":{"enabled":true}}' -
csi "the shared class without a git server" '{"remoteClass":{"enabled":true}}' "server.enabled"
csi "the shared class under a name of storageClasses" \
  "{$SERVER,\"storageClasses\":[{\"name\":\"agentfs-remote\"}],\"remoteClass\":{\"enabled\":true}}" \
  "remoteClass.name"
csi "a volumeName without {pvName}" \
  "{$SERVER,\"remoteClass\":{\"enabled\":true,\"volumeName\":\"{pvcName}\"}}" "volumeName"
csi "an unknown patchRemote" \
  "{$SERVER,\"remoteClass\":{\"enabled\":true,\"patchRemote\":\"origin\"}}" "patchRemote"

step "the CSI chart's disks"
csi "disks in a namespace of their own" '{"disks":{"enabled":true}}' -
csi "disks in the driver's namespace" \
  '{"disks":{"enabled":true,"namespace":"agentfs-csi"}}' "disks.namespace"
csi "a class of disk volumes" \
  '{"disks":{"enabled":true},"storageClasses":[{"name":"d","parameters":{"baseStorageClass":"iscsi"}}]}' -
csi "a class of disk volumes with disks off" \
  '{"storageClasses":[{"name":"d","parameters":{"baseStorageClass":"iscsi"}}]}' "disks.enabled"

step "the git server's own release"
csi "the git server kept on a release" \
  '{"server":{"enabled":true,"image":{"tag":"1.0.0"},"agentfsImage":{"tag":"1.0.0"}}}' -
csi "its agentfs image on another release than its own" \
  '{"server":{"enabled":true,"agentfsImage":{"tag":"1.0.0"}}}' "server.image.tag"
csi "its own image on another release than the driver's" \
  '{"server":{"enabled":true,"image":{"tag":"1.0.0"}}}' "server.agentfsImage.tag"
csi "a digest with no tag" \
  '{"server":{"enabled":true,"agentfsImage":{"digest":"sha256:'"$(printf 'a%.0s' {1..64})"'"}}}' \
  "server.agentfsImage.tag"

step "helm-refusals passed"
