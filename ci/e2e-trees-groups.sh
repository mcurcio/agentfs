#!/usr/bin/env bash
# SQLite through a tree view, end to end on the built image (docs/trees.md,
# "Members and points"): `*.db* agentfs.commit=fsync agentfs.group=sqlite`,
# python3 writers committing numbered rows through the mount, each row logged
# outside it once its COMMIT returned (ci/trees-groups.py), and every point
# restored from history afterwards.
#
#   ci/e2e-trees-groups.sh            steps 1 to 6 below
#   ci/e2e-trees-groups.sh bars       the database groups' bars (performance.md)
#   ci/e2e-trees-groups.sh diagnose   the agentfs container's log and history
#
# 1. A volume on a fresh ext4 loop filesystem, its rules in
#    info/attributes, mirrored to a local bare remote and to the git server
#    of ci/git-http-server.sh, mounted from the image.
# 2. Three loads, each until the mount fails it: `delete` at FULL by two
#    processes taking turns, WAL at FULL with `wal_autocheckpoint=10`, and
#    a new database in WAL at OFF, whose group has no point yet. The agentfs
#    container is killed (`docker kill`) once the turns have logged a seeded
#    number of rows (AGENTFS_GROUPS_SEED). The bare remote is a path, so its
#    receive-pack runs in the container: a kill inside a push's ref update
#    leaves the ref's lock there, which agentfs never removes.
# 3. Mounted again over the stale mount: once history is at rest, its root
#    is the recovery's (`Point by agentfs`), before any writer resumes. The
#    loads resume for a number of rows each, and the figures run: a `delete`
#    load of 4 MiB transactions while tracked files are written, created,
#    renamed and unlinked in its directory and in another (p50 and p99, no
#    bar).
# 4. A clean stop. A lock the kill left is still there, and that run's log
#    names it in a `tree PushRefused` line; the runbook's step removes it
#    (docs/runbooks/stuck-pushes.md, "A stale ref lock"). Then a mount of the job's failpoints build
#    ($AGENTFS_FAILPOINTS_BIN over the image's binary) with
#    `tree.point_copy=kill@<n>`: a 4 MiB transaction's point is killed inside
#    its copy.
# 5. Mounted again from the image, the recovery's root read at rest, the
#    loads resumed, then a clean stop with its last push. A lock step 4's
#    kill left is removed as after step 2, and one more clean mount and stop
#    pushes the ref it refused.
# 6. Both remotes hold the volume's root (refs/agentfs/t/v0/root), and
#    ci/trees-groups.py checks the history the git server received: every
#    point restores, passes integrity_check and holds rows 1..k; every
#    logged FULL commit is a point's last row; each `delete` turn starts
#    after a point; each recovery holds every row logged before its kill;
#    the new OFF database's first point is its recovery; each point names
#    one writer. Its two probes must fail it: the database restored without
#    its -journal or -wal, and one point dropped per transaction. No agentfs
#    log holds `tree Unadopted`.
#
# `bars`: on a fresh ext4 loop filesystem, a volume for each run with the
# same rules and no remote, mounted from the image, and
# `ci/trees-groups.py bars` on one database in it: `delete` at FULL, then WAL at FULL against it
# (100 MiB of 4 KiB pages, 1,000 transactions; bars 1 to 6, each missed bar a
# warning), then the figures with no bar: `auto_vacuum=FULL` (100 MiB, 200
# transactions) and 1 GiB (100 transactions, no VACUUM: its rewrite does
# not fit the 4 GiB filesystem). Each run's JSON is left in
# $RUNNER_TEMP/trees-groups-bars.
#
# Needs the agentfs image as $AGENTFS_IMAGE (default agentfs:ci), a failpoints
# build of `agentfs` as $AGENTFS_FAILPOINTS_BIN (default
# target/debug/agentfs), the fuse module loaded, ci/git-http-server.sh
# started (its GIT_SERVER_* variables), a shared mount under $RUNNER_TEMP,
# python3 with sqlite3, and sudo.

. "$(dirname "$0")/lib.sh"
. "$(dirname "$0")/tree-git-test-lib.sh"

IMAGE=${AGENTFS_IMAGE:-agentfs:ci}
FAILPOINTS_BIN=$(realpath -m "${AGENTFS_FAILPOINTS_BIN:-target/debug/agentfs}")
PY=$(cd "$(dirname "$0")" && pwd)/trees-groups.py
NAME=agentfs-trees-groups
TMP=${RUNNER_TEMP:-/tmp}
MOUNT_DIR=$TMP/agentfs-trees-groups
VIEW=$MOUNT_DIR/root
DATA=$TMP/agentfs-trees-groups-fs
LOOP_IMG=$TMP/agentfs-trees-groups.img
RECEIPTS=$TMP/agentfs-trees-groups-receipts
STATE_GIT=$DATA/state/history.git

if [ "${1:-}" = diagnose ]; then
  docker logs "$NAME" 2>&1 | tail -n 100 || true
  sudo git --git-dir "$STATE_GIT" log --format='%h %s' root 2>&1 | sed -n 1,60p || true
  grep -F "$MOUNT_DIR" /proc/self/mountinfo || true
  exit 0
fi
MODE=${1:-tracer}
case "$#:$MODE" in
  0:tracer | 1:bars) ;;
  *) echo "usage: $0 [bars|diagnose]" >&2; exit 2 ;;
esac
if [ "$MODE" = tracer ]; then
  : "${GIT_SERVER_REPOS:?start ci/git-http-server.sh first}" "${GIT_SERVER_HTPASSWD:?}" "${GIT_HTTPS_BASE:?}" "${GIT_SERVER_DIR:?}"
  "$FAILPOINTS_BIN" --version | grep failpoints >/dev/null || fail "$FAILPOINTS_BIN is not a failpoints build"
  REMOTE=$GIT_SERVER_REPOS/groups.git
fi

SEED=${AGENTFS_GROUPS_SEED:-$((RANDOM * 32768 + RANDOM))}
echo "seed $SEED (AGENTFS_GROUPS_SEED=$SEED runs these moments again)"
KILL_ROWS=$((3 + SEED % 30))
COPY_HIT=$((1 + SEED % 3))
DBS=(--db turns=turns/turns.db:FULL --db wal=wal/wal.db:FULL --db off=off/off.db:OFF --db big=big/big.db:FULL)

cleanup() {
  docker rm -f "$NAME" >/dev/null 2>&1 || true
  # Every layer: a view stacked over a stale mount leaves two.
  while sudo umount -l "$VIEW" 2>/dev/null; do :; done
  sudo umount "$DATA" 2>/dev/null || sudo umount -l "$DATA" 2>/dev/null || true
  sudo rm -f "$LOOP_IMG"
}
on_exit cleanup
cleanup
mkdir -p "$VIEW" "$RECEIPTS" "$DATA"
sudo rm -f "$RECEIPTS"/*
sudo truncate -s 4G "$LOOP_IMG"
sudo mkfs.ext4 -q -F -E lazy_itable_init=0,lazy_journal_init=0 "$LOOP_IMG"
sudo mount -o loop "$LOOP_IMG" "$DATA"
assert_eq ext4 "$(findmnt -no FSTYPE -T "$DATA")" 'the state area is on ext4'

in_state() { # program args...
  docker run --rm -v "$DATA:/data" --entrypoint "$1" "$IMAGE" "${@:2}"
}
# The container's log, kept before it is removed: step 6 reads them all.
LOGS=0
keep_log() {
  if docker inspect "$NAME" >/dev/null 2>&1; then
    LOGS=$((LOGS + 1))
    docker logs "$NAME" >"$RECEIPTS/agentfs-$LOGS.out" 2>&1 || true
  fi
}
mounted() { docker logs "$NAME" 2>&1 | grep -F 'mounted volume t at /agentfs/root' >/dev/null; }
settled() { mounted || [ "$(docker inspect --format '{{.State.Running}}' "$NAME" 2>/dev/null)" != true ]; }
mount_view() { # [docker run options] -- [mount flags]
  local options=()
  while [ "$1" != -- ]; do options+=("$1"); shift; done
  shift
  keep_log
  docker rm -f "$NAME" >/dev/null 2>&1 || true
  # The host's network: the git server listens on its loopback. --init:
  # agentfs is not the namespace's init, which no signal of its own kills,
  # so a failpoint's SIGKILL ends it.
  docker run -d --name "$NAME" --init --network host \
    --device /dev/fuse --cap-add SYS_ADMIN --security-opt apparmor=unconfined \
    -v "$DATA:/data" "${options[@]}" \
    --mount "type=bind,src=$MOUNT_DIR,dst=/agentfs,bind-propagation=rshared" \
    "$IMAGE" --state /data/state mount /agentfs/root --volume t \
    --metrics-output /data/metrics.json --push-grace 120s "$@" >/dev/null
  wait_for 60 settled && mounted || { docker logs "$NAME" >&2; fail 'the tree view did not mount'; }
  pass 'the root is mounted'
}
# The root once history is built through every record: after a reopen, and
# before any writer resumes, the recovery's points are its newest.
at_rest_root() {
  sudo env "PATH=$PATH" bash -c '. "$1/tree-git-test-lib.sh" && tree_at_rest "$2"' _ "$(dirname "$0")" "$DATA/metrics.json" >&2 ||
    fail 'history did not come to rest'
  sudo git --git-dir "$STATE_GIT" rev-parse root
}
load() { # label phase [load args]
  sudo python3 "$PY" load --log "$RECEIPTS/$1.$2.log" --seed "$SEED-$2" "${@:3}"
}
turns() { load turns "$1" --db "$VIEW/turns/turns.db" --journal delete --sync FULL --writers 2 "${@:2}"; }
wal() { load wal "$1" --db "$VIEW/wal/wal.db" --journal wal --sync FULL --autocheckpoint 10 "${@:2}"; }
off() { load off "$1" --db "$VIEW/off/off.db" --journal wal --sync OFF "${@:2}"; }
big() { load big "$1" --db "$VIEW/big/big.db" --journal delete --sync FULL "${@:2}"; }
logged() { cat "$RECEIPTS"/*."$1".log 2>/dev/null | wc -l; }
# The seeded moment: every load of phase 1 has logged 3 rows, and the
# slowest, the turns, $KILL_ROWS.
kill_moment() {
  local label
  for label in turns wal off; do
    [ "$(cat "$RECEIPTS/$label.1.log" 2>/dev/null | wc -l)" -ge 3 ] || return 1
  done
  [ "$(cat "$RECEIPTS/turns.1.log" | wc -l)" -ge "$KILL_ROWS" ]
}
# The ref locks in the bare remote, relative to it. The bare remote is a
# path, so its receive-pack runs in the container: a kill inside a push's ref
# update leaves the ref's lock, which refuses that ref's every later push,
# and agentfs removes none (docs/runbooks/stuck-pushes.md, "A stale ref
# lock"). Read with the container gone, when nothing writes the remote.
bare_locks() {
  { sudo find "$DATA/remote.git/refs" -name '*.lock' -printf 'refs/%P\n'
    sudo find "$DATA/remote.git" -maxdepth 1 -name packed-refs.lock -printf '%P\n'; } | LC_ALL=C sort
}
# After the run that followed a kill has stopped: the locks the kill left
# ($1) are the remote's only ones, that run's log refuses each one's ref,
# and the runbook's step, as written, removes each; the next run's push
# then lands (step 6).
remove_killed_locks() { # the locks the kill left
  local log lock code
  [ -n "$1" ] || return 0
  assert_eq "$1" "$(bare_locks)" 'the bare remote holds the locks the kill left, and no other'
  log=$(docker logs "$NAME" 2>&1)
  code=$(runbook_block stuck-pushes.md stale-ref-lock)
  [ -n "$code" ] || fail 'no block stale-ref-lock in stuck-pushes.md'
  for lock in $1; do
    grep -F 'tree PushRefused: bare: ' <<<"$log" | grep -F "/$lock': File exists" >/dev/null ||
      fail "no tree PushRefused line of the bare remote names $lock: $(grep -F 'tree Push' <<<"$log")"
    pass "a tree PushRefused line names the stale $lock"
    printf '\033[2m# stuck-pushes.md: stale-ref-lock (REMOTE=%s LOCK=%s)\n%s\033[0m\n' "$DATA/remote.git" "$lock" "$code"
    sudo env "REMOTE=$DATA/remote.git" "LOCK=$lock" bash -euo pipefail -c "$code"
  done
  assert_eq '' "$(bare_locks)" "the runbook's step removed the stale locks"
}

if [ "$MODE" = bars ]; then
  BARS=$TMP/trees-groups-bars
  mkdir -p "$BARS"
  # Each run on a volume of its own, so its repack (bar 4) is its history's.
  bars() { # label [bars args]
    if docker inspect "$NAME" >/dev/null 2>&1; then docker stop -t 300 "$NAME" >/dev/null; fi
    sudo rm -rf "$DATA/state" "$DATA/metrics.json"
    in_state agentfs --state /data/state init --volume t >/dev/null
    in_state sh -c 'mkdir -p /data/state/history.git/info &&
      printf "*.db* agentfs.commit=fsync agentfs.group=sqlite\n" > /data/state/history.git/info/attributes'
    mount_view --
    sudo mkdir -p "$VIEW/bars"
    # pipefail (lib.sh): the status is the script's, not tee's.
    if ! sudo python3 "$PY" bars --db "$VIEW/bars/$1.db" --name "bars/$1.db" --git-dir "$STATE_GIT" \
      --metrics "$DATA/metrics.json" --output "$BARS/$1.json" --seed "$1" "${@:2}" | tee "$BARS/$1.out"; then
      fail "the $1 bars did not run, or a point differs from the view"
    fi
    # A missed bar is a warning, not a failure (performance.md).
    grep ' MISS$' "$BARS/$1.out" | sed 's/^/::warning::trees-groups bars ('"$1"'): /' || true
  }
  step 'bars: delete at FULL'
  bars delete --journal delete
  step 'bars: WAL at FULL, bar 2 against delete'
  bars wal --journal wal --against "$BARS/delete.json"
  step 'figures: auto_vacuum=FULL'
  bars vacuum --journal delete --auto-vacuum FULL --points 200 --figures-only
  step 'figures: 1 GiB'
  bars big --journal delete --size $((1024 * 1024 * 1024)) --points 100 --figures-only --no-vacuum
  docker stop -t 300 "$NAME" >/dev/null
  pass 'database groups bars'
  exit 0
fi

step '1. a volume with database groups, mirrored to two remotes'
in_state agentfs --state /data/state init --volume t >/dev/null
in_state sh -c 'mkdir -p /data/state/history.git/info &&
  printf "*.db* agentfs.commit=fsync agentfs.group=sqlite\n" > /data/state/history.git/info/attributes'
git init -q --bare "$REMOTE"
echo "agentfs:$(openssl passwd -apr1 ci-groups-password)" >"$GIT_SERVER_HTPASSWD"
in_state git init -q --bare /data/remote.git
# A login goes over https:// only (docs/remotes.md): the server's throwaway
# CA is handed to the remote as agentfsCAInfo.
sudo cp "$GIT_SERVER_DIR/tls/ca.crt" "$DATA/http-ca.crt"
in_state sh -c 'printf "username=agentfs\npassword=ci-groups-password\n" > /data/http-credentials &&
  chmod 0600 /data/http-credentials &&
  printf "[remote \"bare\"]\n\turl = /data/remote.git\n[remote \"http\"]\n\turl = %s/groups.git\n\tagentfsCredentials = /data/http-credentials\n\tagentfsCAInfo = /data/http-ca.crt\n" \
    "$1" > /data/operator.conf' _ "$GIT_HTTPS_BASE"
in_state agentfs --state /data/state init --volume t --include /data/operator.conf >/dev/null
mount_view --
sudo mkdir -p "$VIEW/turns" "$VIEW/wal" "$VIEW/off" "$VIEW/big" "$VIEW/other"

step "2. three loads, the agentfs container killed after $KILL_ROWS turns rows"
turns 1 2>"$RECEIPTS/turns.1.err" &
w1=$!
wal 1 2>"$RECEIPTS/wal.1.err" &
w2=$!
off 1 2>"$RECEIPTS/off.1.err" &
w3=$!
# A load ends only through a failed call, so one that ends before the kill
# never reaches the moment: said at once, with what each load said.
loads_running() { kill -0 "$w1" && kill -0 "$w2" && kill -0 "$w3"; }
moment_or_end() { kill_moment || ! loads_running; }
wait_for 300 moment_or_end || fail "the loads stalled at $(logged 1) rows: $(cat "$RECEIPTS"/*.1.err)"
loads_running 2>/dev/null || fail "a load ended before the kill, at $(logged 1) rows: $(cat "$RECEIPTS"/*.1.err)"
docker kill -s KILL "$NAME" >/dev/null
docker wait "$NAME" >/dev/null || true
locks1=$(bare_locks)
[ -z "$locks1" ] || echo "the kill left in the bare remote: $locks1"
for w in "$w1" "$w2" "$w3"; do
  tree_wait_exit "$w" 120 || fail "a writer did not end after the kill: $(cat "$RECEIPTS"/*.1.err)"
done
pass "the kill ended every load: $(logged 1) rows logged before it"

step '3. reopened: the recovery, the loads resumed, the figures'
mount_view -- --on-stale-mount recover
recovered1=$(at_rest_root)
turns 2 --rows 30
wal 2 --rows 30
off 2 --rows 30
pass "the loads resumed through the new mount"
sudo python3 "$PY" figures --db "$VIEW/big/big.db" --other "$VIEW/other" --log "$RECEIPTS/big.2.log" \
  --transactions 16 --blob 4194304 --seed "$SEED" || fail 'the figures did not run'

step "4. a kill inside a 4 MiB transaction's copy (tree.point_copy=kill@$COPY_HIT)"
docker stop -t 120 "$NAME" >/dev/null
remove_killed_locks "$locks1"
mount_view -v "$FAILPOINTS_BIN:/usr/local/bin/agentfs:ro" -e "AGENTFS_FAILPOINTS=tree.point_copy=kill@$COPY_HIT" --
big 3 --blob 4194304 2>"$RECEIPTS/big.3.err" &
w4=$!
timeout 300 docker wait "$NAME" >/dev/null || fail "the view was not killed in the copy: $(docker logs "$NAME" 2>&1 | tail -n 20)"
assert_contains "$(docker logs "$NAME" 2>&1)" 'agentfs failpoint tree.point_copy triggered (kill)' 'the view was killed inside the copy'
locks3=$(bare_locks)
[ -z "$locks3" ] || echo "the kill left in the bare remote: $locks3"
tree_wait_exit "$w4" 120 || fail "the writer did not end after the kill: $(cat "$RECEIPTS/big.3.err")"
assert_eq 0 "$(logged 3)" 'the killed transaction was never logged'

step '5. reopened from the image: the recovery, the loads resumed, a clean stop'
mount_view -- --on-stale-mount recover
recovered3=$(at_rest_root)
turns 4 --rows 10
wal 4 --rows 10
off 4 --rows 10
big 4 --rows 3
docker stop -t 300 "$NAME" >/dev/null
remove_killed_locks "$locks3"
if [ -n "$locks3" ]; then
  # The refused ref goes out at the next start.
  mount_view --
  docker stop -t 300 "$NAME" >/dev/null
fi
keep_log
pass 'a clean stop after the resumed loads'

step '6. pushed, and every point restored from what the git server received'
root=$(sudo git --git-dir "$STATE_GIT" rev-parse root)
served=$(git --git-dir "$REMOTE" rev-parse refs/agentfs/t/v0/root || true)
bare_root=$(sudo git --git-dir "$DATA/remote.git" rev-parse refs/agentfs/t/v0/root || true)
if [ "$served" != "$root" ] || [ "$bare_root" != "$root" ]; then
  # What each run's mirrors said: a refused ref, a failure, or a final push
  # that never ran; and the locks the remote holds.
  echo 'the push lines of each agentfs log:' >&2
  grep -H -e 'final push:' -e 'tree Push' "$RECEIPTS"/agentfs-*.out >&2 || true
  echo "the bare remote's locks: $(bare_locks)" >&2
fi
assert_eq "$root" "$served" 'the git server holds the root'
assert_eq "$root" "$bare_root" 'the bare remote holds the root'
check() { python3 "$PY" check --git-dir "$REMOTE" --rev refs/agentfs/t/v0/root --receipts "$RECEIPTS" "${DBS[@]}" \
  --recovered "1=$recovered1" --recovered "3=$recovered3" "$@"; }
check || fail 'a point did not restore, or a logged commit is not recorded'
for probe in alone drop; do
  if check --probe "$probe" >"$RECEIPTS/probe-$probe.out" 2>&1; then
    fail "the check passes with the probe $probe"
  fi
  pass "the probe $probe fails the check"
done
if grep -h 'tree Unadopted' "$RECEIPTS"/agentfs-*.out; then fail 'an agentfs log holds tree Unadopted'; fi
pass 'no agentfs log holds tree Unadopted'
pass 'database groups tracer'
