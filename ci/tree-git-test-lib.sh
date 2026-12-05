#!/usr/bin/env bash
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
# Read published tree contents by the commit's format marker, including legacy roots.

# A file's place in a commit or checkout, <aa>/<bb>/<name>: aa and bb are hex
# digits 1-2 and 3-4 of `git hash-object --stdin` of the name (docs/trees.md).
tree_git_fanned() {
  local hex
  hex=$(printf %s "$1" | git hash-object --stdin) || return 1
  printf '%s/%s/%s\n' "${hex:0:2}" "${hex:2:2}" "$1"
}

# A directory's record in a tree commit: dirs/<aa>/<bb>/<key>, key the path's
# whole blob id (docs/trees.md, "What a commit holds").
tree_git_dir_record() {
  local hex
  hex=$(printf %s "$1" | git hash-object --stdin) || return 1
  printf 'dirs/%s/%s/%s\n' "${hex:0:2}" "${hex:2:2}" "$hex"
}

# A path's keyed place in a tree commit, <aa>/<bb>/<key>: where a file whose
# path git refuses (a nested repository's own files) keeps its entries under
# keyed-files/ and keyed-lines/ (docs/trees.md, "What a commit holds").
tree_git_keyed() {
  local hex
  hex=$(printf %s "$1" | git hash-object --stdin) || return 1
  printf '%s/%s/%s\n' "${hex:0:2}" "${hex:2:2}" "$hex"
}

# Whether <commit>'s message says one of the envelope formats (envelope-2,
# -3 where its tree holds a member, -4 where it holds a keyed entry): each
# keeps a file's bytes at the same places. ci/tree_git_read.py is the Python
# twin of this reader.
tree_git_is_envelope() { # gitdir commit
  local message
  # Captured first: grep -q closing a pipe would fail it (pipefail).
  message=$(git --git-dir="$1" show -s --format=%B "$2") || return 2
  grep -Eqx 'Agentfs-Format: envelope-[0-9]+' <<<"$message"
}

# Where <commit> keeps the file <path>'s bytes: files/<aa>/<bb>/<path>, or
# keyed-files/<aa>/<bb>/<key> when its leaf is keyed (a path is held one way
# only); the path itself in a legacy root. Fails when an envelope commit holds
# no leaf for the path.
tree_git_entry() { # gitdir commit path
  local gitdir=$1 commit=$2 path=$3 status=0
  tree_git_is_envelope "$gitdir" "$commit" || status=$?
  case $status in
  0) ;;
  1) printf '%s\n' "$path" && return 0 ;;
  *) return 1 ;;
  esac
  if git --git-dir="$gitdir" cat-file -e "$commit:keyed-lines/$(tree_git_keyed "$path")" 2>/dev/null; then
    printf 'keyed-files/%s\n' "$(tree_git_keyed "$path")"
  else
    git --git-dir="$gitdir" cat-file -e "$commit:lines/$(tree_git_fanned "$path")" || return 1
    printf 'files/%s\n' "$(tree_git_fanned "$path")"
  fi
}

tree_git_file() {
  local gitdir=$1 commit=$2 entry
  entry=$(tree_git_entry "$gitdir" "$commit" "$3") || return 1
  git --git-dir="$gitdir" show "$commit:$entry"
}

# Writes the members of database <db>'s group at <rev> of git function $1
# (a function that runs git on a tree volume's history) into directory
# <dir>: the database and its -wal, -journal and -mj* files,
# each its pieces in index order (docs/runbooks/recovery-and-undo.md,
# "Restoring a database on a tree volume"). A member with no bytes has no
# pieces and is left out. Fails if <db> is not a member at <rev>.
tree_git_restore_group() { # git-fn rev db dir
  local git=$1 rev=$2 db=$3 dir=$4 member leaf
  # Captured first: grep -q closing a pipe would fail it (pipefail).
  leaf=$("$git" show "$rev:lines/$(tree_git_fanned "$db")" 2>/dev/null) || return 1
  grep -q '"pieces"' <<<"$leaf" || return 1
  rm -rf "$dir" && mkdir -p "$dir" || return 1
  # Every member with bytes has its first piece, 00/00/00/00.
  for member in $("$git" ls-tree -r --name-only "$rev" pieces/ |
    sed -nE 's#^pieces/[0-9a-f]{2}/[0-9a-f]{2}/(.*)/00/00/00/00$#\1#p'); do
    case "$member" in
    "$db" | "$db-wal" | "$db-journal" | "$db-mj"*) ;;
    *) continue ;;
    esac
    "$git" archive "$rev" "pieces/$(tree_git_fanned "$member")" | tar -xO >"$dir/${member##*/}" || return 1
  done
  [ -s "$dir/${db##*/}" ]
}

# SQLite's integrity_check of the database file <path>: "ok" when sound.
sqlite_integrity() { # path
  python3 -c 'import sqlite3, sys; print(sqlite3.connect(sys.argv[1]).execute("PRAGMA integrity_check").fetchone()[0])' "$1"
}

tree_git_no_duplicate_opens() {
  local duplicates
  duplicates=$(git --git-dir="$1" log root --format='%(trailers:key=Agentfs-Open,valueonly)' | sed '/^$/d' | sort | uniq -d) || return 1
  [ -z "$duplicates" ] || { echo "duplicate Agentfs-Open: $duplicates" >&2; return 1; }
}

# The tip of the root's Clients chain in Git (refs/agentfs/clients/root); empty
# before its first event is built.
tree_git_root_clients() {
  git --git-dir="$1" rev-parse -q --verify refs/agentfs/clients/root 2>/dev/null || true
}

# Waits until a mount's attach (or rebind) of the root's client is built: the
# root's Clients chain in Git has moved past `before`, its tip before the mount.
# A mount of the root alone records that one step, one batch for the builder,
# before it serves, so a failpoint counted past the mount's own hits then meets
# the next client call's.
tree_git_wait_root_attached() {
  local gitdir=$1 before=$2
  for _ in $(seq 1 300); do
    [ "$(tree_git_root_clients "$gitdir")" = "$before" ] || return 0
    sleep .1
  done
  echo 'the mount did not attach its root client' >&2; return 1
}

# tree_at_rest METRICS: waits until the mount writing METRICS (its
# `--metrics-output`) is at rest: a metrics file written after this call began
# shows history built through every record and no pointer left at a step. Each
# built event that leaves a pointer at a built step makes the mount append one
# switch record, which costs one journal fsync and one builder batch; at rest,
# no built event is left to append anything, so a failpoint counted from here
# meets only the client's calls.
tree_at_rest() {
  python3 - "$1" <<'PY'
import json, sys, time
def read():
    try:
        with open(sys.argv[1]) as f: return json.load(f)
    except (OSError, ValueError): return {}
# A file numbered two past the one seen now was written after this began.
floor = read().get('seq', 0) + 2
limit = time.monotonic() + 60
while time.monotonic() < limit:
    m = read()
    h = m.get('history', {})
    if m.get('seq', 0) >= floor and h['built_through'] >= h['appended'] and h['pointers_at_steps'] == 0:
        sys.exit(0)
    time.sleep(.05)
sys.exit(f'the mount did not come to rest: {read().get("history")}')
PY
}

# tree_wait_exit PID [SECONDS]: waits for PID, a child of this shell, to exit
# and returns its status. A process that never exits (a drain that never
# releases) is a failure, not a hang: past the bound (default 120 s) it is
# killed with SIGKILL, said on stderr, and this returns 124. The wait is on
# the exit itself (`wait PID`, which also answers for a child that exited and
# was reaped already); the bound only ends a hang, from its own process.
# Never `wait -n` here: bash forgets a job that ended before the call ("no
# such job") and waits out the bound, the 120 s stall after a `kill -KILL`.
tree_wait_exit() {
  local pid=$1 bound=${2:-120} timer status=0
  (
    trap 'kill "$s" 2>/dev/null; exit 0' TERM
    sleep "$bound" &
    s=$!
    wait "$s"
    echo "process $pid did not exit within ${bound}s: killed with SIGKILL" >&2
    kill -KILL "$pid" 2>/dev/null
  ) &
  timer=$!
  wait "$pid" || status=$?
  if kill "$timer" 2>/dev/null; then
    wait "$timer" 2>/dev/null || true
    return "$status"
  fi
  wait "$timer" 2>/dev/null || true
  return 124
}

# tree_kill_mount PID LOG STATE MOUNTPOINT...: kills PID, an agentfs mount
# of the state area STATE and a child of this shell, with SIGKILL, as a crash
# does, then tree_killed. Before the kill it fails loudly, printing LOG and
# /proc/self/mounts, unless PID is alive (not a zombie) and every MOUNTPOINT is
# still mounted: a mount that ended by itself is a product bug to find, not a
# step to skip.
tree_kill_mount() {
  [ $# -ge 4 ] || { echo 'usage: tree_kill_mount PID LOG STATE MOUNTPOINT...' >&2; return 2; }
  local pid=$1 log=$2 stat m
  shift 2
  stat=$(ps -o stat= -p "$pid" 2>/dev/null || true)
  if [ -z "$stat" ] || [[ $stat == Z* ]]; then
    echo "agentfs $pid ended before its kill (state '$stat')" >&2
    cat "$log" /proc/self/mounts >&2
    return 1
  fi
  for m in "${@:2}"; do
    if ! mountpoint -q "$m"; then
      echo "$m was no longer mounted before agentfs $pid's kill" >&2
      cat "$log" /proc/self/mounts >&2
      return 1
    fi
  done
  kill -KILL "$pid"
  tree_killed "$pid" "$log" "$@"
}

# tree_killed PID LOG STATE [MOUNTPOINT...]: returns once an agentfs killed
# with SIGKILL is over, by tree_kill_mount or by its own failpoint (`=kill`):
# PID, a child of this shell, exited with the kill's status (137), its
# MOUNTPOINTs are unmounted (tree_unmount_dead) and the lease of its state area
# STATE is free (tree_lease_free). Else it fails loudly, printing LOG: an exit
# that takes the bound, or any other status, is a failure. The one way a
# script ends a kill: a restart before the lease is free exits 75, and
# crates/agentfs-repo's ci checks keep 137 and the lease out of every other
# ci script.
tree_killed() {
  [ $# -ge 3 ] || { echo 'usage: tree_killed PID LOG STATE [MOUNTPOINT...]' >&2; return 2; }
  local pid=$1 log=$2 state=$3 status=0
  shift 3
  tree_wait_exit "$pid" 60 || status=$?
  if [ "$status" != 137 ]; then
    echo "agentfs $pid exited with status $status, not SIGKILL's 137" >&2
    cat "$log" >&2
    return 1
  fi
  tree_unmount_dead "$@" || return 1
  tree_lease_free "$state"
}

# tree_lease_free STATE: returns once no process holds the lease of the state
# area STATE, its actor.lock. Taking it, blocking, is the event that every
# holder is gone: a killed agentfs's git children hold it until their
# parent-death signal ends them, which an uninterruptible fsync delays
# (docs/library/engine.md; TreeStateArea::wait_for_lease is the library's same
# wait, which the CSI driver's supervisor makes). The bound (120 s) only ends a
# hang: past it this fails, naming every process that holds the lease.
tree_lease_free() {
  local lock fd pid seen=' ' status=0
  lock=$(realpath "$1")/actor.lock || return 1
  flock -E 124 -w 120 "$lock" true || status=$?
  [ "$status" != 0 ] || return 0
  if [ "$status" != 124 ]; then
    echo "flock of $lock failed with status $status" >&2
    return 1
  fi
  echo "the lease $lock is still held after 120s, by:" >&2
  for fd in /proc/[0-9]*/fd/*; do
    [ "$(readlink "$fd" 2>/dev/null)" = "$lock" ] || continue
    pid=${fd#/proc/}; pid=${pid%%/*}
    [[ $seen == *" $pid "* ]] && continue
    seen+="$pid "
    echo "  pid $pid ($(cat "/proc/$pid/comm" 2>/dev/null)), state $(awk '{print $3}' "/proc/$pid/stat" 2>/dev/null)" >&2
  done
  return 1
}

# tree_unmount_dead MOUNTPOINT...: after a mount's agentfs died, unmounts each
# MOUNTPOINT (a canonical path: a dead mount cannot be resolved). A daemon's
# death leaves its mount (docs/trees.md), so one /proc/self/mounts no longer
# lists is a failure, said with the mount table: something unmounted it. (The
# script's own cleanup run in a child shell was one such thing, before every
# EXIT trap went through on_exit in ci/lib.sh.)
tree_unmount_dead() {
  local m
  for m in "$@"; do
    if ! awk -v m="$m" '$2 == m { found = 1 } END { exit !found }' /proc/self/mounts; then
      echo "$m's mount entry was gone after its agentfs died" >&2
      cat /proc/self/mounts >&2
      return 1
    fi
    fusermount3 -uz "$m"
  done
}

# tree_stop PID: SIGTERM, then tree_wait_exit with a short bound: a cleanup
# trap never hangs on a mount whose drain does not finish, and says so on
# stderr when the bound ran out.
tree_stop() {
  kill "$1" 2>/dev/null || true
  tree_wait_exit "$1" 30 || true
}
