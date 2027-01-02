#!/usr/bin/env bash
# A power cut on the chart's git server's disk (docs/csi.md §10, "The chart's
# git server as a home"): the server's two images as the chart runs them, on a
# file system in a file. The file is copied at the very moment the server has
# named a save, which is what the disk would hold after a cut there, and the
# copy must hold the save with every object it needs:
#
#   a. after a push is answered "ok";
#   b. after a ref list names it, asked for while the push runs;
#   c. after the ref watch names it, asked for while the push runs.
#
# Run as the control (`CONTROL=1`), the server has no syncing hook and no
# front: a and b must then lose saves, or the test would prove nothing.
#
#   sudo SERVER_IMAGE=agentfs-git-server:ci AGENTFS_IMAGE=agentfs:ci \
#     ci/e2e-server-power-cut.sh ext4|xfs
#
# Needs root (a loop device and mounts), docker, git and curl.

source "$(dirname "$0")/lib.sh"
source "$(dirname "$0")/homes-server.sh"

FS=${1:?usage: e2e-server-power-cut.sh ext4|xfs}
SERVER_IMAGE=${SERVER_IMAGE:-agentfs-git-server:ci}
AGENTFS_IMAGE=${AGENTFS_IMAGE:-agentfs:ci}
CUTS=${CUTS:-12}
CONTROL=${CONTROL:-0}
PORT=18443
W=$(mktemp -d)
NAME=power-cut-$$
cleanup() {
  docker rm -f "$NAME-server" "$NAME-admin" >/dev/null 2>&1 || true
  if mountpoint -q "$W/after"; then umount "$W/after"; fi
  if mountpoint -q "$W/srv"; then umount "$W/srv"; fi
  rm -rf "$W"
}
on_exit cleanup

step "the server on $FS, control=$CONTROL"
mkdir -p "$W/srv" "$W/after" "$W/tls" "$W/run/admin"
truncate -s 400M "$W/disk"
"mkfs.$FS" -q "$W/disk"
mount -o loop "$W/disk" "$W/srv"
bare=()
if [ "$CONTROL" = 1 ]; then
  mkdir "$W/hooks"
  cp examples/docker/git-server/hooks/pre-receive examples/docker/git-server/hooks/post-receive "$W/hooks/"
  printf '#!/bin/sh\nexec /usr/lib/git-core/git-http-backend\n' >"$W/front"
  chmod -R a+rX "$W/hooks" && chmod 755 "$W/front"
  bare=(-v "$W/hooks:/etc/git-server/hooks:ro" -v "$W/front:/etc/git-server/front:ro")
fi
start_homes_server "${bare[@]}"
WATCH=https://localhost:$PORT/watch/git/east/$ID.git
REF=refs/agentfs/probe/v0/root
git init -q -b root "$W/work"
work() { git -C "$W/work" -c user.name=ci -c user.email=ci@example.invalid "$@"; }
save() { # makes one commit; its id in $want
  local dir=$W/work/$((RANDOM % 20))/$((RANDOM % 20))
  mkdir -p "$dir"
  head -c 2000 /dev/urandom >"$dir/$RANDOM$RANDOM"
  work add -A
  work commit -q -m save
  want=$(work rev-parse HEAD)
}
push() { work push -q "$URL" "HEAD:$REF"; }
cut() { cp --sparse=always "$W/disk" "$W/cut"; }
options=loop
[ "$FS" != xfs ] || options=loop,nouuid # the disk it is a copy of is mounted
judge() { # counts in $lost
  local got repo=$W/after/repos/east/$ID.git
  mount -o "$options" "$W/cut" "$W/after" || fail "the disk does not mount after the cut"
  got=$(git --git-dir "$repo" rev-parse -q --verify "$REF" || true)
  if [ "$got" != "$want" ] || ! git --git-dir "$repo" fsck --connectivity-only >/dev/null 2>&1; then
    lost=$((lost + 1))
  fi
  umount "$W/after"
}
list() { git ls-remote "$URL" "$REF"; }
watch() { ask -u "$USER_NAME:pw" "$WATCH"; }

save
push
lost_named=0
for named in push list watch; do
  step "a cut once a $named has named the save, $CUTS times"
  lost=0
  for _ in $(seq "$CUTS"); do
    save
    if [ "$named" = push ]; then
      push
      cut
    else
      push &
      pushing=$!
      seen=false
      for _ in $(seq 600); do
        case $("$named" || true) in *"$want"*) seen=true && break ;; esac
      done
      cut
      wait "$pushing" || fail "a push failed"
      $seen || fail "no $named named the save"
    fi
    judge
  done
  if [ "$CONTROL" = 1 ]; then
    echo "$named: $lost of $CUTS saves lost"
    # The admin service, the watch's, is no part of the control.
    [ "$named" = watch ] || lost_named=$((lost_named + lost))
  else
    [ "$lost" = 0 ] || fail "$lost of $CUTS saves a $named had named were lost by a power cut"
    pass "all $CUTS saves a $named had named were on the disk, whole"
  fi
done
if [ "$CONTROL" = 1 ]; then
  [ "$lost_named" -gt 0 ] || fail "a server that syncs nothing lost no save: the cut proves nothing here"
  pass "without the syncs the same cuts lose saves"
fi
