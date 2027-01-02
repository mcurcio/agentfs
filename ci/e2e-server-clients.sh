#!/usr/bin/env bash
# The chart's git server with slow and dead clients (docs/helm.md, "server").
# Its git packs a fetch only after PREPARES seconds, and judges a push as
# slowly:
#
#   a. a client that hangs up after half that at under a byte a second, as
#      agentfs's do after minutes, still gets its fetch: git's word that it is
#      packing reaches it;
#   b. once a fetch's client is gone, git stops instead of packing on beside
#      the client's next try;
#   c. a push whose client is gone still lands whole, its post-receive hook
#      (which wakes the ref watches) included.
#
#   sudo SERVER_IMAGE=agentfs-git-server:ci AGENTFS_IMAGE=agentfs:ci \
#     ci/e2e-server-clients.sh
#
# Needs root (the server's files belong to its users), docker, git and curl.

source "$(dirname "$0")/lib.sh"
source "$(dirname "$0")/homes-server.sh"

SERVER_IMAGE=${SERVER_IMAGE:-agentfs-git-server:ci}
AGENTFS_IMAGE=${AGENTFS_IMAGE:-agentfs:ci}
PREPARES=${PREPARES:-40}
GONE=$((PREPARES / 5))
PORT=18444
W=$(mktemp -d)
NAME=server-clients-$$
cleanup() {
  docker rm -f "$NAME-server" "$NAME-admin" >/dev/null 2>&1 || true
  rm -rf "$W"
}
on_exit cleanup
soon() { # <command>...: true within PREPARES/2 seconds
  for _ in $(seq $((PREPARES / 2))); do "$@" && return; sleep 1; done
  return 1
}

step "the server, its git packing and judging $PREPARES s after it is asked"
mkdir -p "$W/srv" "$W/tls" "$W/run/admin"
# The image's hooks, each with a line before its own; they write where a test
# can read.
HOOKS=examples/docker/git-server/hooks
{
  printf '#!/bin/sh\n[ ! -e /srv/git/slow ] || { : >/srv/git/judging; sleep %s; }\n' "$PREPARES"
  cat "$HOOKS/pre-receive"
} >"$W/pre-receive"
{
  printf '#!/bin/sh\n[ ! -e /srv/git/slow ] || : >/srv/git/told\n'
  cat "$HOOKS/post-receive"
} >"$W/post-receive"
cat >"$W/slow-pack" <<EOF
#!/bin/sh
: >/srv/git/packing
sleep $PREPARES
exec "\$@"
EOF
chmod 755 "$W/pre-receive" "$W/post-receive" "$W/slow-pack"
{
  cat examples/docker/git-server/homes.gitconfig
  printf '[uploadpack]\n\tpackObjectsHook = /slow-pack\n'
} >"$W/homes.gitconfig"
chmod 644 "$W/homes.gitconfig"
start_homes_server -v "$W/slow-pack:/slow-pack:ro" \
  -v "$W/homes.gitconfig:/etc/git-server/homes.gitconfig:ro" \
  -v "$W/pre-receive:/etc/git-server/hooks/pre-receive:ro" \
  -v "$W/post-receive:/etc/git-server/hooks/post-receive:ro"
REF=refs/agentfs/probe/v0/root
git init -q -b root "$W/work"
save() { git -C "$W/work" -c user.name=ci -c user.email=ci@example.invalid commit -q --allow-empty -m "$1"; }
save one
git -C "$W/work" push -q "$URL" "HEAD:$REF"
fetch() { # <repository>, then a command to run git under
  local to=$1
  shift
  git init -q --bare "$to"
  "$@" git -c http.lowSpeedLimit=1 -c "http.lowSpeedTime=$((PREPARES / 2))" -C "$to" \
    fetch --quiet --no-tags "$URL" "$REF:$REF"
}
packing() { docker top "$NAME-server" -eo pid,args | grep -E '[u]pload-pack|[s]low-pack'; }
idle() { ! packing >/dev/null; }

step "a client that hangs up after $((PREPARES / 2)) silent seconds gets its fetch"
fetch "$W/whole" || fail "the fetch was cut off"
[ "$(git -C "$W/whole" rev-parse "$REF")" = "$(git -C "$W/work" rev-parse HEAD)" ] || fail "the fetch brought another save"

step "a fetch whose client is gone ends"
rm "$W/srv/packing"
# git and the helper that holds its connection, both killed.
fetch "$W/killed" timeout -s KILL "$GONE" && fail "the second fetch ended by itself"
[ -e "$W/srv/packing" ] || fail "the second fetch never packed"
soon idle || fail "it packs on with nobody to read it: $(packing)"

step "a push whose client is gone lands, and its watches are told"
: >"$W/srv/slow"
save two
timeout -s KILL "$GONE" git -C "$W/work" push -q "$URL" "HEAD:$REF" && fail "the push ended by itself"
[ -e "$W/srv/judging" ] || fail "the push never reached its hook"
[ ! -e "$W/srv/told" ] || fail "the push had ended before its client was gone"
sleep "$PREPARES"
soon test -e "$W/srv/told" || fail "its post-receive hook never ran"
[ "$(git ls-remote "$URL" "$REF" | cut -f1)" = "$(git -C "$W/work" rev-parse HEAD)" ] || fail "the push did not land"
