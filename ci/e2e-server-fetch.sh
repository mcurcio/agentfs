#!/usr/bin/env bash
# A fetch the chart's git server prepares for longer than its client waits in
# silence (docs/helm.md, "server"), as the fetch of a volume's long history is.
# The server's git is given a hook that packs only after PREPARES seconds:
#
#   a. the client, whose stall limit is half that, still gets its fetch: git's
#      word that it is at work reaches it;
#   b. once a client is gone, its fetch ends instead of running on beside the
#      next try.
#
#   sudo SERVER_IMAGE=agentfs-git-server:ci AGENTFS_IMAGE=agentfs:ci \
#     ci/e2e-server-fetch.sh
#
# Needs root (the server's files belong to its users), docker, git and curl.

source "$(dirname "$0")/lib.sh"
source "$(dirname "$0")/homes-server.sh"

SERVER_IMAGE=${SERVER_IMAGE:-agentfs-git-server:ci}
AGENTFS_IMAGE=${AGENTFS_IMAGE:-agentfs:ci}
PREPARES=${PREPARES:-40}
PORT=18444
W=$(mktemp -d)
NAME=server-fetch-$$
cleanup() {
  docker rm -f "$NAME-server" "$NAME-admin" >/dev/null 2>&1 || true
  rm -rf "$W"
}
on_exit cleanup

step "the server, its git packing $PREPARES s after it is asked"
mkdir -p "$W/srv" "$W/tls" "$W/run/admin"
cat >"$W/slow-pack" <<EOF
#!/bin/sh
echo >/srv/git/packing
sleep $PREPARES
exec "\$@"
EOF
chmod 755 "$W/slow-pack"
{
  cat examples/docker/git-server/homes.gitconfig
  printf '[uploadpack]\n\tpackObjectsHook = /slow-pack\n'
} >"$W/homes.gitconfig"
chmod 644 "$W/homes.gitconfig"
start_homes_server -v "$W/slow-pack:/slow-pack:ro" \
  -v "$W/homes.gitconfig:/etc/git-server/homes.gitconfig:ro"
REF=refs/agentfs/probe/v0/root
git init -q -b root "$W/work"
git -C "$W/work" -c user.name=ci -c user.email=ci@example.invalid commit -q --allow-empty -m save
git -C "$W/work" push -q "$URL" "HEAD:$REF"
fetch() { # <repository>, then a command to run git under
  local to=$1
  shift
  git init -q --bare "$to"
  "$@" git -c http.lowSpeedLimit=1 -c "http.lowSpeedTime=$((PREPARES / 2))" -C "$to" \
    fetch --quiet --no-tags "$URL" "$REF:$REF"
}
packing() { docker top "$NAME-server" -eo pid,args | grep -E 'upload-pack|slow-pack' || true; }

step "a client that hangs up after $((PREPARES / 2)) silent seconds gets it"
fetch "$W/whole" || fail "the fetch was cut off"
[ "$(git -C "$W/whole" rev-parse "$REF")" = "$(git -C "$W/work" rev-parse HEAD)" ] || fail "the fetch brought another save"

step "a fetch whose client is gone ends"
rm "$W/srv/packing"
# git and the helper that holds its connection, both killed.
fetch "$W/killed" timeout -s KILL $((PREPARES / 5)) && fail "the second fetch ended by itself"
[ -e "$W/srv/packing" ] || fail "the second fetch never packed"
for _ in $(seq $((PREPARES / 2))); do [ -n "$(packing)" ] || break; sleep 1; done
left=$(packing)
[ -z "$left" ] || fail "it runs on with nobody to read it: $left"
