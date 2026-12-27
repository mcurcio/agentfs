#!/usr/bin/env bash
# The nested-repository tracer (docs/trees.md, "Nested repositories"), on
# Linux CI only (FUSE). A tree volume mirrors its history to a bare file://
# remote; in its view, first a loop of one-length rewrites of a file in
# `git init s`, each needing a new mtime at once and `git diff` to see it
# (docs/trees.md, "Times"); then `git init r` and a loop of `git commit` (a file
# changed each time, one `git gc` mid-loop) run while the volume pushes.
# Once the remote holds the loop past its gc, after several pushes, the
# mount process is killed (-9) and never reopened. From the remote's
# history alone, the last pushed commit and several mid-loop commits are
# each laid out into a fresh directory by the block of
# docs/runbooks/nested-repositories.md, run as written: on each,
# `git fsck --full` is clean and `git log` is a prefix of the loop's
# commits, at least as long as the loop had reached when that commit was
# recorded.
set -euo pipefail
. "$(dirname "$0")/tree-git-test-lib.sh"
bin=${AGENTFS_BIN:-$PWD/target/debug/agentfs}
COMMITS=${NESTED_COMMITS:-40}
GC_AT=${NESTED_GC_AT:-20}
STAT_WRITES=${NESTED_STAT_WRITES:-200}
VOLUME=nested
work=$(realpath "$(mktemp -d)")
remote=$work/remote.git
view=$work/view
ref=refs/agentfs/$VOLUME/v0/root
pid=
loop=
cleanup() {
  status=$?
  if mountpoint -q "$view"; then fusermount3 -uz "$view" || true; fi
  [ -z "$loop" ] || kill "$loop" 2>/dev/null || true
  [ -z "$pid" ] || tree_stop "$pid"
  if [ "$status" != 0 ]; then cat "$work"/*.log 2>/dev/null || true; fi
  rm -rf "$work"
}
on_exit cleanup

step "a tree volume mirrored to a bare file:// remote"
git init -q --bare "$remote"
printf '[remote "origin"]\n\turl = file://%s\n\tagentfsPushInterval = 0\n' "$remote" >"$work/settings"
"$bin" --state "$work/state" init --volume "$VOLUME" --include "$work/settings" >/dev/null
mkdir "$view"
"$bin" --state "$work/state" mount "$view" --no-allow-other >>"$work/mount.log" 2>&1 &
pid=$!
wait_for 20 mountpoint -q "$view" || fail "the view did not mount"
pass "mounted"

step "$STAT_WRITES rewrites of one file at one length, each seen by stat and git"
# Each `echo` (an O_TRUNC open, a write, a close) moves the file's mtime at
# its own calls, before it returns, never later at its save: a stat right
# after shows a new mtime, and git's stat check sees the change.
(
  export GIT_AUTHOR_NAME=ci GIT_AUTHOR_EMAIL=ci@example.com
  export GIT_COMMITTER_NAME=ci GIT_COMMITTER_EMAIL=ci@example.com
  git init -q "$view/s"
  printf '%04d\n' 0 >"$view/s/f"
  git -C "$view/s" add f
  git -C "$view/s" commit -q -m c0
  was=$(stat -c '%y' "$view/s/f")
  for n in $(seq 1 "$STAT_WRITES"); do
    printf '%04d\n' "$n" >"$view/s/f"
    now=$(stat -c '%y' "$view/s/f")
    [ "$now" != "$was" ] || fail "write $n: the mtime stayed $now"
    status=0
    git -C "$view/s" diff --quiet || status=$?
    [ "$status" = 1 ] || fail "write $n: git diff --quiet exited $status (mtime $now, file $(cat "$view/s/f"))"
    git -C "$view/s" add f
    was=$now
  done
)
pass "$STAT_WRITES writes, each with a new mtime and a change git saw"

step "git init and $COMMITS commits in the view, git gc after commit $GC_AT"
# `progress` (a tracked file beside the repository) holds n once commit n
# has returned: a history commit holding it was recorded after all of
# commit n's calls. Each commit's id goes to $work/loop, outside the view.
(
  export GIT_AUTHOR_NAME=ci GIT_AUTHOR_EMAIL=ci@example.com
  export GIT_COMMITTER_NAME=ci GIT_COMMITTER_EMAIL=ci@example.com
  git init -q "$view/r"
  for n in $(seq 1 "$COMMITS"); do
    echo "$n" >"$view/r/file"
    git -C "$view/r" add file
    if ! git -C "$view/r" commit -q -m "c$n"; then
      # Why the loop ended (the kill ends it too): the file as read, its
      # index entry and stat, and HEAD's blob, against what was written.
      echo "loop: commit $n failed; file $(cat "$view/r/file" 2>&1)," \
        "want $(echo "$n" | git hash-object --stdin)," \
        "index $(git -C "$view/r" ls-files -s --debug file 2>&1 | tr '\n' ' ')," \
        "HEAD $(git -C "$view/r" rev-parse HEAD:file 2>&1)," \
        "stat $(stat -c '%s %y %z %i' "$view/r/file" 2>&1)"
      exit 0
    fi
    # Only a resolved id is written down: on the killed mount `rev-parse`
    # fails, and without --verify it prints its argument, `HEAD`, first.
    id=$(git -C "$view/r" rev-parse --verify -q HEAD) || exit 0
    echo "$id" >>"$work/loop"
    [ "$n" != "$GC_AT" ] || git -C "$view/r" gc -q
    echo "$n" >"$view/progress"
  done
) >>"$work/loop.log" 2>&1 &
loop=$!

# The commit n a remote commit's `progress` holds: 0 before the first, and
# while `echo` has truncated it and not yet written (a lower bound still).
progress_at() { # commit
  local n
  n=$(tree_git_file "$remote" "$1" progress 2>/dev/null) || n=
  echo "${n:-0}"
}

step "the remote takes several pushes past the gc"
want=$((GC_AT + 5))
pushes=0
last=
deadline=$((SECONDS + 300))
while :; do
  tip=$(git --git-dir "$remote" rev-parse -q --verify "$ref" || true)
  if [ -n "$tip" ] && [ "$tip" != "$last" ]; then
    pushes=$((pushes + 1))
    last=$tip
    if [ "$pushes" -ge 3 ] && [ "$(progress_at "$tip")" -ge "$want" ]; then break; fi
  fi
  [ $SECONDS -lt $deadline ] || fail "the remote reached no commit past $want in 300 s ($pushes pushes seen; progress $(progress_at "${tip:-HEAD}"))"
  kill -0 "$pid" 2>/dev/null || fail "the mount exited"
  kill -0 "$loop" 2>/dev/null || [ "$(wc -l <"$work/loop")" -ge "$want" ] ||
    fail "the commit loop ended at commit $(wc -l <"$work/loop") before commit $want ($(grep '^loop:' "$work/loop.log" || echo 'no failed commit logged'))"
  sleep 0.2
done
pass "$pushes pushes seen; the remote holds commit $(progress_at "$last")"

step "kill -9 the mount, no reopen"
tree_kill_mount "$pid" "$work/mount.log" "$work/state" "$view"
pid=
# The loop fails on the dead mount, or had already ended.
wait "$loop" 2>/dev/null || true
loop=
tip=$(git --git-dir "$remote" rev-parse "$ref")
loop_ids=$(wc -l <"$work/loop")
pass "killed at loop commit $loop_ids; the remote's root is $tip"

step "lay out the last pushed commit and the mid-loop commits, each with the runbook's block"
# The mid-loop commits: from the first that holds `progress`, six spread
# over the rest, and the tip.
first=$(git --git-dir "$remote" log --reverse --format=%H "$tip" -- "$(tree_git_entry "$remote" "$tip" progress)" | sed -n 1p)
[ -n "$first" ] || fail "no remote commit holds progress"
mapfile -t after < <(git --git-dir "$remote" rev-list --reverse --ancestry-path "$first^..$tip")
total=${#after[@]}
[ "$total" -ge 4 ] || fail "only $total remote commits after the first loop commit"
picks=()
for i in 0 1 2 3 4 5; do picks+=("${after[$((i * (total - 1) / 6))]}"); done
picks+=("$tip")
# The runbook's block reads H, COMMIT and OUT.
# shellcheck disable=SC2034
H=$remote
for COMMIT in "${picks[@]}"; do
  OUT=$(mktemp -d "$work/out.XXXXXX")
  run_block nested-repositories.md lay-out >/dev/null
  # An empty progress (recorded between echo's truncate and its write)
  # reads as the loop's floor, 0.
  at=$(cat "$OUT/progress")
  at=${at:-0}
  git -C "$OUT/r" fsck --full >"$work/fsck.log" 2>&1 || { cat "$work/fsck.log"; fail "git fsck --full at $COMMIT (loop commit $at)"; }
  # Commit messages are c1, c2, ... in order; ids are checked against the
  # loop's own where the loop wrote them down before the kill.
  mapfile -t subjects < <(git -C "$OUT/r" log --reverse --format=%s)
  mapfile -t ids < <(git -C "$OUT/r" log --reverse --format=%H)
  [ "${#subjects[@]}" -ge "$at" ] || fail "at $COMMIT the repository has ${#subjects[@]} commits, the loop had made $at"
  for i in "${!subjects[@]}"; do
    [ "${subjects[$i]}" = "c$((i + 1))" ] || fail "at $COMMIT commit $((i + 1)) is '${subjects[$i]}'"
    if [ "$i" -lt "$loop_ids" ]; then
      [ "${ids[$i]}" = "$(sed -n "$((i + 1))p" "$work/loop")" ] || fail "at $COMMIT commit $((i + 1)) is ${ids[$i]}, the loop made $(sed -n "$((i + 1))p" "$work/loop")"
    fi
  done
  pass "$COMMIT: fsck clean, ${#subjects[@]} commits, a prefix of the loop's (loop commit $at)"
  last_out=$OUT
done
# Past the gc, the repository's objects are in a pack: git gc's files
# crossed as keyed entries too.
compgen -G "$last_out/r/.git/objects/pack/pack-*.pack" >/dev/null || fail "the last pushed commit holds no pack after git gc"
pass "the last pushed commit holds git gc's pack"
pass 'nested-repository tracer'
