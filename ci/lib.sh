# Helpers for the end-to-end scripts in ci/. Source, don't run.
#
# AGENTFS_BIN names the binary under test (default: target/debug/agentfs).

set -euo pipefail

AGENTFS_BIN=${AGENTFS_BIN:-$PWD/target/debug/agentfs}

step() { printf '\n\033[1m== %s\033[0m\n' "$*"; }
fail() {
  printf '\033[31mFAIL:\033[0m %s\n' "$*" >&2
  # An annotation on the run, readable without the job's log.
  if [ -n "${GITHUB_ACTIONS:-}" ]; then
    printf '::error title=%s::%s\n' "$(basename "$0")" "$(printf '%s' "$*" | tr '\n' ' ' | cut -c1-900)"
  fi
  exit 1
}

pass() { printf '\033[32mok\033[0m   %s\n' "$*"; }

# on_exit COMMAND: runs COMMAND when this shell exits, and in no other. Under
# bash 5.2 a forked child (a `( ... ) &` subshell, or `cmd &` before it execs)
# that gets a fatal signal before it resets its traps runs the EXIT trap it
# inherited: a script's cleanup then runs twice
# at once, and the copy in the child unmounts or kills what the script still
# uses. The trap compares the exiting shell's $BASHPID with the one that
# registered it ($$ is the parent's inside a subshell), so a subshell may
# register its own. `case` keeps $?, so COMMAND still reads the exit status.
# Every ci/ script registers its EXIT cleanup here: agentfs-repo's tests
# (`ci_exit_traps_run_in_their_own_shell`) refuse a bare `trap ... EXIT`.
on_exit() { # command
  trap "case \$BASHPID in $BASHPID) $1 ;; esac" EXIT
}

# Device-mapper devices. Every ci/ script creates and removes one here,
# never by a bare `dmsetup create` or `dmsetup remove` (agentfs-repo's
# `ci_device_mapper_goes_through_lib` refuses one elsewhere). A remove of an
# open device fails with EBUSY, and a name left behind makes the next create
# of it fail with EBUSY too (the kernel's dm_hash_insert refuses a name in
# use): a cleanup that swallowed the first failed the next checkpoint
# instead (phase-1 run 48319663547, `create ioctl on agentfs-tree-ck-3771
# failed: Device or resource busy`). udev opens a dm device to probe it
# (lvm2's 13-dm-disk.rules: blkid and an inotify watch), and `dmsetup remove
# --retry` exists for that opener. So each step waits for udev's event queue,
# a remove retries while the device is busy, and a failure prints who holds
# the device and returns non-zero, never silently.

# Waits until udev has handled every queued event, so no rule's probe still
# holds a device open. A no-op where udev does not run.
udev_settle() {
  command -v udevadm >/dev/null || return 0
  udevadm settle --timeout=60 || echo "udevadm settle: udev's queue did not empty in 60 s" >&2
}

# dm_exists <name>: a device-mapper device of that name exists.
dm_exists() {
  local names
  names=$(dmsetup ls) || return 1
  case $'\n'"$names" in *$'\n'"$1"[[:space:]]*) return 0 ;; esac
  return 1
}

# dm_holders <name>: who holds the device <name> open, on stderr: its table,
# open count and dependents, the processes with it or a filesystem on it
# open, its mounts and udev's record of it.
dm_holders() {
  local dev majmin
  {
    echo "== device-mapper device $1"
    dmsetup info "$1" || true
    dmsetup table "$1" || true
    dmsetup ls --tree || true
    dev=$(readlink -f "/dev/mapper/$1") || dev=
    majmin=$(dmsetup info -c --noheadings -o major,minor --separator : "$1") || majmin=
    if [ -n "$dev" ] && [ -b "$dev" ]; then
      echo "-- holders: $(ls "/sys/class/block/${dev##*/}/holders" 2>&1)"
      echo "-- processes with $dev or a filesystem on it open:"
      fuser -v "$dev" || true
      fuser -vm "$dev" || true
      if command -v lsof >/dev/null; then lsof "$dev" || true; fi
      echo "-- udev:"
      udevadm info --query=all --name="$dev" || true
    fi
    if [ -n "$majmin" ]; then
      echo "-- mounts of $majmin:"
      awk -v d="$majmin" '$3 == d' /proc/self/mountinfo || true
    fi
  } >&2
}

# dm_create <name> <table>: creates the device <name> from <table>, once
# udev's queue is empty, and waits for udev's probe of it. Refuses a name
# that exists, naming its holders.
dm_create() {
  udev_settle
  if dm_exists "$1"; then
    echo "dm_create: $1 exists already" >&2
    dm_holders "$1"
    return 1
  fi
  if ! dmsetup create "$1" --table "$2"; then
    dm_holders "$1"
    return 1
  fi
  udev_settle
}

# dm_remove <name>: removes the device <name> if it exists, once udev's queue
# is empty, retrying while it is busy; on failure names its holders.
dm_remove() {
  dm_exists "$1" || return 0
  udev_settle
  if ! dmsetup remove --retry "$1"; then
    dm_holders "$1"
    return 1
  fi
}

# dm_remove_on_close <name>: the device <name> goes by itself once nothing has
# it open any more, at once if nothing has now.
dm_remove_on_close() { dmsetup remove --deferred "$1"; }

# dm_table <name> <table>: gives the device <name>, which may be in use,
# another table; what it had been asked and not answered is answered by it.
dm_table() {
  dm_suspend "$1" || return 1
  if ! dmsetup load "$1" --table "$2"; then
    dm_resume "$1"
    return 1
  fi
  dm_resume "$1"
}

# dm_suspend <name>: from now on the device <name> answers nothing.
# dm_resume <name>: it answers again. Neither waits for udev, which may be
# waiting for the device.
dm_suspend() { dmsetup suspend --noflush --nolockfs --noudevsync "$1"; }
dm_resume() { dmsetup resume --noudevsync "$1"; }

# Pinned downloads for the ci/install-*.sh scripts that cache what they
# verified (docs/development.md, "Runners, images and runbooks").
#
# have_sha256 <sha256> <file>: the file is there with that SHA-256.
have_sha256() {
  [ -f "$2" ] && echo "$1  $2" | sha256sum -c --status - 2>/dev/null
}

# download_pinned <url> <file> <sha256>: fails when the host refuses; exits
# when what it sent has another SHA-256. Nothing unchecked is left at <file>.
# Writes only to stderr, so a script's stdout stays its own.
download_pinned() {
  rm -f "$2.part"
  if ! curl -fsSL --retry 4 --retry-all-errors -o "$2.part" "$1" >&2; then
    rm -f "$2.part"
    return 1
  fi
  if ! echo "$3  $2.part" | sha256sum -c --quiet - >&2; then
    rm -f "$2.part"
    echo "$1: not the pinned SHA-256 $3" >&2
    exit 1
  fi
  chmod 0755 "$2.part"
  mv "$2.part" "$2"
}

# The External Secrets Operator 3.0.0, which charts/agentfs-remote's
# githubAppToken runs on (docs/helm.md "Remotes"): its Helm chart (the
# SHA-256 is charts.external-secrets.io's index's) and its image by digest.
# The one home of these pins: ci/install-kubeconform.sh reads the chart's
# CRDs, ci/e2e-csi-remotes.sh installs the chart.
ESO_CHART_VERSION=3.0.0
ESO_CHART_SHA256=94fd12937d82a2c26b809b1bf4b1d1425f89ee10d9e9ff420d45891f3cbed56a
ESO_IMAGE=ghcr.io/external-secrets/external-secrets
ESO_IMAGE_DIGEST=sha256:2400b8eb28f4e58ddfba772facbe46bb8cffd0dae3c8d66a75bfe8744d1c2069

# eso_chart <dir>: downloads ESO's pinned chart into <dir> (once) and
# prints its path.
eso_chart() {
  local chart="$1/external-secrets-$ESO_CHART_VERSION.tgz"
  [ -f "$chart" ] || download_pinned \
    "https://github.com/external-secrets/external-secrets/releases/download/helm-chart-$ESO_CHART_VERSION/external-secrets-$ESO_CHART_VERSION.tgz" \
    "$chart" "$ESO_CHART_SHA256"
  echo "$chart"
}

# In GitHub Actions, fails unless the runner's dockerd pulls Docker Hub
# through mirror.gcr.io (ci/docker-hub-mirror.sh): a script that pulls calls
# it first. A no-op elsewhere: the mirror is CI's setup, not a user's.
require_docker_hub_mirror() {
  [ -z "${GITHUB_ACTIONS:-}" ] || "$(dirname "${BASH_SOURCE[0]}")/docker-hub-mirror.sh" check
}

# Operator runbooks run as written: the fenced block after
# `<!-- ci: <name> -->` in docs/runbooks/<runbook>.
RUNBOOKS=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/docs/runbooks
runbook_block() { # runbook name
  awk -v m="<!-- ci: $2 -->" '
    { line = $0; sub(/^[ \t]+/, "", line) }
    !found && line == m { found = 1; next }
    found && line ~ /^```/ { if (inside) exit; inside = 1; next }
    inside { print }' "$RUNBOOKS/$1"
}

# Runs that block in this shell, as an operator would paste it.
run_block() { # runbook name
  local code
  code=$(runbook_block "$1" "$2")
  [ -n "$code" ] || fail "no block '$2' in $1"
  printf '\033[2m# %s: %s\n%s\033[0m\n' "$1" "$2" "$code"
  eval "$code"
}

assert_eq() { # expected actual message
  [ "$1" = "$2" ] || fail "$3: expected '$1', got '$2'"
  pass "$3"
}

assert_contains() { # haystack needle message
  case "$1" in *"$2"*) pass "$3" ;; *) fail "$3: '$2' not found in: $1" ;; esac
}

# Waits up to $1 seconds for the command in the remaining arguments to
# succeed.
wait_for() {
  local deadline=$((SECONDS + $1)); shift
  until "$@" >/dev/null 2>&1; do
    [ $SECONDS -lt $deadline ] || return 1
    sleep 0.5
  done
}

# The LFS host of ci/git-http-server.sh (GIT_SERVER_LFS=1, 127.0.0.1:8081)
# with nginx rules for chosen requests: one regex location for $1 (a path
# regex) with the directives $2 (`limit_rate 256k;`, or `return 503;`),
# authenticated and proxied
# like the host's own location. Print it into `lfs_faults`. A `return`
# there answers every method.
lfs_location() { # path-regex directives
  printf 'location ~ %s { %s auth_basic "lfs"; auth_basic_user_file %s; proxy_pass http://127.0.0.1:9001; }\n' \
    "$1" "$2" "$GIT_SERVER_DIR/htpasswd-lfs"
}

# Replaces the LFS host's fault rules with $1 (nginx locations; empty
# clears them), reloads nginx and waits until the new rules answer.
LFS_FAULTS_GENERATION=0
lfs_faults() { # locations
  : "${GIT_SERVER_LFS_FAULTS:?start ci/git-http-server.sh with GIT_SERVER_LFS=1}"
  LFS_FAULTS_GENERATION=$((LFS_FAULTS_GENERATION + 1))
  local generation="$$-$LFS_FAULTS_GENERATION"
  {
    printf '%s\n' "${1:-}"
    printf 'location = /__faults { return 200 "%s"; }\n' "$generation"
  } >"$GIT_SERVER_LFS_FAULTS"
  echo "LFS host fault rules: ${1:-none}" >&2
  nginx -p "$GIT_SERVER_DIR" -c "$GIT_SERVER_DIR/nginx.conf" -s reload
  local deadline=$((SECONDS + 20))
  until [ "$(curl -s http://127.0.0.1:8081/__faults)" = "$generation" ]; do
    [ $SECONDS -lt $deadline ] || fail "nginx did not load the LFS fault rules"
    sleep 0.2
  done
  # The new worker answers, but the old one may still accept connections
  # with the old rules until it exits: wait for it to (worker_processes 1).
  local master
  master=$(cat "$GIT_SERVER_DIR/nginx.pid")
  until [ "$(pgrep -P "$master" | wc -l)" -le 1 ]; do
    [ $SECONDS -lt $deadline ] || fail "nginx's old worker did not exit after the reload"
    sleep 0.1
  done
}

# A remote-backed volume's home (docs/remotes.md "Homes"): one trailer of a
# `line` commit, `Agentfs-Line-<field>` (Kind, State, Hold, Previous, From),
# read with the caller's `rgit` (git on the home's repository).
line_field() { # commit field
  rgit log -1 --format=%B "$1" | sed -n "s/^Agentfs-Line-$2: //p"
}

# The `take` commit that gave <hold> the line <ref> holds: the line's
# values walked back through each `Agentfs-Line-Previous`. Prints nothing
# when no take of that hold is on the line.
line_take_of() { # ref hold
  local at
  at=$(rgit rev-parse -q --verify "$1") || return 0
  while [ -n "$at" ]; do
    if [ "$(line_field "$at" Kind)" = take ] && [ "$(line_field "$at" Hold)" = "$2" ]; then
      echo "$at"
      return 0
    fi
    at=$(line_field "$at" Previous)
  done
}

# The phase of a remote-backed volume's cache on a kind node, from its
# record `<node-state>/caches/<id>/phase.json` (docs/csi.md): `laying_out`,
# `serving`, `leaving`, `settled`, `fenced` or `removing`; nothing when the
# node holds no cache of it.
cache_phase() { # node node-state id
  docker exec "$1" cat "$2/caches/$3/phase.json" 2>/dev/null | jq -r '.phase.kind' 2>/dev/null || true
}

# A field of a CSI PV's identity (its `identity` attribute, the claim's
# record in agentfs_contracts::identity's one JSON form), by jq path:
# `.volume.name`, `.volume.id`, `.home.kind`, `.home.remote`, `.home.path`.
pv_identity() { # pv jq-path
  kubectl get pv "$1" -o jsonpath='{.spec.csi.volumeAttributes.identity}' | jq -r "$2"
}

# Creates the Secret <name> in <namespace> holding the runner's git server's
# CA ($GIT_SERVER_DIR/tls/ca.crt, ci/git-http-server.sh) as <key>, before
# the kustomization that names the Secret applies its other keys: apply
# keeps a key it never managed. A remote's login goes over https:// only
# (docs/remotes.md), so every CI remote with a login names that CA.
runner_ca_secret() { # namespace name key
  : "${GIT_SERVER_DIR:?start ci/git-http-server.sh first}"
  kubectl -n "$1" create secret generic "$2" --from-file="$3=$GIT_SERVER_DIR/tls/ca.crt"
}

# Makes the fake GitHub API of ci/git-http-server.sh (GIT_SERVER_GITHUB_API=1)
# answer each installation token request with <token>, as GitHub does
# (201, `token` and `expires_at`), and returns once it does: nginx reloaded
# and asked.
github_api_token() { # token
  : "${GIT_SERVER_DIR:?start ci/git-http-server.sh first}"
  local said deadline=$((SECONDS + 30))
  printf "return 201 '{\"token\":\"%s\",\"expires_at\":\"2099-01-01T00:00:00Z\"}';\n" "$1" \
    >"$GIT_SERVER_DIR/github-token.conf"
  nginx -p "$GIT_SERVER_DIR" -c "$GIT_SERVER_DIR/nginx.conf" -s reload
  until said=$(curl -fsS --cacert "$GIT_SERVER_DIR/tls/ca.crt" -X POST -H "Authorization: Bearer a.b.c" \
    https://localhost:8443/api/app/installations/1/access_tokens 2>/dev/null) &&
    [ "$(jq -r .token <<<"$said")" = "$1" ]; do
    [ $SECONDS -lt $deadline ] || fail "the fake GitHub API does not answer the new token"
    sleep 0.5
  done
}

# Installs the remote <name> with charts/agentfs-remote (docs/helm.md
# "Remotes") as the release agentfs-remote-<name> in the driver's namespace
# ($DNS, default agentfs-csi), or upgrades it: its remote object at <url>,
# for claims of any namespace, with the runner's git server's CI-only login
# (ci/git-http-server.sh), and its grant. Further arguments go to helm
# (`--set-file files.agentfsCAInfo=...`, `-f <values>`), after these, so
# they win.
helm_remote() { # name url [helm args...]
  local name=$1 url=$2 values
  shift 2
  values=$(mktemp)
  cat >"$values" <<EOF
name: $name
config:
  url: $url
claimNamespaces: ["*"]
files:
  agentfsCredentials: |
    username=agentfs
    password=ci-csi-password
EOF
  helm upgrade --install "agentfs-remote-$name" charts/agentfs-remote \
    --namespace "${DNS:-agentfs-csi}" -f "$values" "$@"
  rm -f "$values"
}

# The agentfs-csi logs of <node>, in the driver's namespace ($DNS, default
# agentfs-csi): the node plugin's (the supervisor's lines), then the hosts
# pod's (the host keeper's lines and every host's, each `[host <volume>]`).
# A pod being deleted is skipped; a deleted pod's lines are gone.
agentfs_node_log() { # node
  local ns=${DNS:-agentfs-csi} name pod
  for name in agentfs-csi-node:agentfs-csi agentfs-csi-hosts:agentfs-csi-hosts; do
    pod=$(kubectl -n "$ns" get pod -l "app.kubernetes.io/name=${name%%:*}" \
      --field-selector "spec.nodeName=$1" -o go-template \
      --template '{{range .items}}{{if not .metadata.deletionTimestamp}}{{.metadata.name}}{{"\n"}}{{end}}{{end}}' |
      sed -n 1p)
    [ -z "$pod" ] || kubectl -n "$ns" logs "$pod" -c "${name#*:}" 2>/dev/null || true
  done
}
