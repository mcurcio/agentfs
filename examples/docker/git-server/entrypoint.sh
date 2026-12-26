#!/usr/bin/env bash
# The git server's entrypoint (Dockerfile):
#
#   git-server init    create the bare repository /srv/git/$GIT_REPO.git
#                      (default history) if it is missing, and exit
#   git-server serve   serve /srv/git with basic auth: over HTTPS on 8443
#                      when $GIT_SERVER_TLS_DIR is set (its tls.crt and
#                      tls.key), else over HTTP on 8080
#   git-server         both (the Docker examples)
#   git-server tls     make a throwaway CA and a certificate signed by it
#                      for the names in $GIT_SERVER_TLS_NAMES (default
#                      git-server), unless they exist, and exit:
#                      tls.crt and tls.key in $GIT_SERVER_TLS_DIR, the
#                      CA's ca.crt in $GIT_SERVER_CA_DIR (default the
#                      same). The CA's key is discarded: it signs nothing
#                      else (the Docker example with a remote)
#   git-server serve-homes
#                      the CSI chart's server: /srv/git/repos over HTTPS on
#                      8443, two login files per repository under
#                      /srv/git/logins (its writers' and its producers'),
#                      the admin service's socket at
#                      /run/git-server/admin/admin.sock (nginx-homes.conf).
#                      A producer's push is bounded by
#                      $GIT_SERVER_PRODUCER_MAX_BYTES (default 64 MiB).
#                      Each repository is checked at every start and
#                      served once it is whole (agentfs server-gate).
#                      The certificate's directory is $GIT_SERVER_TLS_DIR
#                      (default /srv/git/tls, the setup's); with
#                      GIT_SERVER_TLS_WATCH=true nginx reloads when the
#                      mounted Secret there changes. Never as root.
#
# Users of `serve`: $GIT_SERVER_HTPASSWD names an htpasswd file, which nginx
# reads at each request, so a mounted Secret's changes take effect.
# Without it, the agentfs credentials file /run/secrets/origin
# (`username=` and `password=` lines, the file agentfs pushes with) is
# hashed into one at start (the Docker examples).
#
# Both servers run $GIT_SERVER_CGI_WORKERS (default 16) git processes at
# most at once, one per request (fcgiwrap -c): one long push or fetch does
# not hold up the others. nginx and fcgiwrap are this script's children:
# when either exits, the other is stopped and the script exits with the
# code of the first, so a container restarts rather than answer 502.
#
# Started as root, it gives /srv/git to www-data and runs fcgiwrap and
# nginx's workers as www-data. Started as any other user (the chart: uid
# 33, www-data, with a read-only root filesystem), it runs everything as
# that user and needs /srv/git and /run/git-server writable.
set -euo pipefail

repo=/srv/git/${GIT_REPO:-history}.git
run=/run/git-server
root=false
[ "$(id -u)" != 0 ] || root=true

die() {
  echo "git-server: $*" >&2
  exit 1
}

init() {
  [ -d "$repo" ] || git init -q --bare "$repo"
  git --git-dir "$repo" config http.receivepack true
  # git's default (`committed,-loose-object`) does not fsync loose objects,
  # which is how a push of fewer than transfer.unpackLimit objects
  # arrives, while it does fsync the ref update: an unclean shutdown could
  # leave a branch naming objects that are gone, after agentfs saw the
  # branch and deleted its own copy (docs/csi.md §7). Set at every init,
  # so an existing repository gets it too.
  git --git-dir "$repo" config core.fsync committed
  # GIT_SERVER_DENY_DELETES=true refuses a branch's deletion over the
  # network. git applies receive.denyDeletes to refs/heads/ only: a
  # volume's refs under refs/agentfs/ stay deletable (serve-homes refuses
  # those in agentfs's pre-receive hook).
  git --git-dir "$repo" config receive.denyDeletes "${GIT_SERVER_DENY_DELETES:-false}"
  if $root; then chown -R www-data:www-data /srv/git; fi
  echo "git-server: $repo is ready"
}

users() {
  if [ -n "${GIT_SERVER_HTPASSWD:-}" ]; then
    [ -s "$GIT_SERVER_HTPASSWD" ] || die "$GIT_SERVER_HTPASSWD (GIT_SERVER_HTPASSWD) is missing or empty"
    ln -sfn "$GIT_SERVER_HTPASSWD" "$run/htpasswd"
    echo "git-server: users from $GIT_SERVER_HTPASSWD"
    return
  fi
  credentials=/run/secrets/origin
  user=$(sed -n 's/^username=//p' "$credentials")
  password=$(sed -n 's/^password=//p' "$credentials")
  [ -n "$user" ] && [ -n "$password" ] ||
    die "$credentials needs username= and password= lines (or set GIT_SERVER_HTPASSWD)"
  printf '%s:%s\n' "$user" "$(openssl passwd -apr1 "$password")" >"$run/htpasswd"
  echo "git-server: user $user from $credentials"
}

tls() {
  dir=${GIT_SERVER_TLS_DIR:?set GIT_SERVER_TLS_DIR}
  ca=${GIT_SERVER_CA_DIR:-$dir}
  names=${GIT_SERVER_TLS_NAMES:-git-server}
  if [ -s "$dir/tls.crt" ] && [ -s "$dir/tls.key" ] && [ -s "$ca/ca.crt" ]; then
    echo "git-server: $dir/tls.crt and $ca/ca.crt exist"
    return
  fi
  mkdir -p "$dir" "$ca"
  tmp=$(mktemp -d)
  # shellcheck disable=SC2086 # one DNS name per word
  san=$(printf 'DNS:%s,' $names)
  openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -subj "/CN=git-server example CA" \
    -keyout "$tmp/ca.key" -out "$tmp/ca.crt" 2>/dev/null
  openssl req -newkey rsa:2048 -nodes -subj "/CN=${names%% *}" \
    -keyout "$tmp/tls.key" -out "$tmp/tls.csr" 2>/dev/null
  printf 'subjectAltName=%s\n' "${san%,}" >"$tmp/san.ext"
  openssl x509 -req -in "$tmp/tls.csr" -CA "$tmp/ca.crt" -CAkey "$tmp/ca.key" \
    -CAcreateserial -days 825 -extfile "$tmp/san.ext" -out "$tmp/tls.crt" 2>/dev/null
  install -m 600 "$tmp/tls.key" "$dir/tls.key"
  install -m 644 "$tmp/tls.crt" "$dir/tls.crt"
  install -m 644 "$tmp/ca.crt" "$ca/ca.crt"
  rm -rf "$tmp"
  echo "git-server: a certificate for $names in $dir, its CA in $ca/ca.crt"
}

# Where `serve` listens (nginx.conf includes it): HTTPS with
# $GIT_SERVER_TLS_DIR's certificate, else HTTP.
listen() {
  if [ -n "${GIT_SERVER_TLS_DIR:-}" ]; then
    tls=$GIT_SERVER_TLS_DIR
    [ -s "$tls/tls.crt" ] && [ -s "$tls/tls.key" ] ||
      die "$tls (GIT_SERVER_TLS_DIR) holds no tls.crt and tls.key (git-server tls makes them)"
    ln -sfn "$tls" "$run/tls"
    cat >"$run/listen.conf" <<'CONF'
listen 8443 ssl;
ssl_certificate /run/git-server/tls/tls.crt;
ssl_certificate_key /run/git-server/tls/tls.key;
ssl_protocols TLSv1.2 TLSv1.3;
CONF
    echo "git-server: HTTPS on 8443 with $tls/tls.crt"
  else
    echo 'listen 8080;' >"$run/listen.conf"
    echo "git-server: HTTP on 8080"
  fi
}

serve() {
  if $root; then
    install -d -o www-data -g www-data "$run"
  else
    mkdir -p "$run" || die "$run must be writable"
  fi
  users
  listen
  workers=''
  if $root; then workers='user www-data;'; fi
  start_fcgiwrap
  echo "git-server: serving /srv/git as uid $(id -u)"
  supervise /etc/git-server/nginx.conf "daemon off; $workers"
}

# Starts fcgiwrap with $GIT_SERVER_CGI_WORKERS processes (as www-data when
# root) and waits for its socket; its pid in $fcgiwrap.
start_fcgiwrap() {
  # As PID 1 a TERM with no handler is ignored: one during the start (the
  # socket wait) stops what has started; supervise replaces the trap.
  fcgiwrap=
  trap '[ -z "$fcgiwrap" ] || stop_fcgiwrap; echo "git-server: stopped"; exit 0' TERM INT
  cgi=${GIT_SERVER_CGI_WORKERS:-16}
  case "$cgi" in
  '' | *[!0-9]* | 0) die "GIT_SERVER_CGI_WORKERS must be a number of processes above 0, not $cgi" ;;
  esac
  rm -f "$run/fcgiwrap.sock"
  # A process group of its own (setsid execs in place: a background job
  # leads no group), so its preforked processes are stopped with it.
  if $root; then
    setsid setpriv --reuid=www-data --regid=www-data --init-groups \
      fcgiwrap -c "$cgi" -s "unix:$run/fcgiwrap.sock" &
  else
    setsid fcgiwrap -c "$cgi" -s "unix:$run/fcgiwrap.sock" &
  fi
  fcgiwrap=$!
  i=0
  until [ -S "$run/fcgiwrap.sock" ]; do
    i=$((i + 1))
    if ! kill -0 "$fcgiwrap" 2>/dev/null || [ $i -gt 100 ]; then die "fcgiwrap did not start"; fi
    sleep 0.1
  done
  echo "git-server: fcgiwrap runs $cgi git processes at most at once"
}

# Runs nginx with <config> and <directives> in the foreground beside
# fcgiwrap, and exits when either does: the other is stopped first, at
# once, and the exit code is the first's. A TERM or INT lets nginx finish its
# requests, then stops fcgiwrap, and exits 0.
supervise() { # config directives
  nginx -e stderr -c "$1" -g "$2" &
  nginx=$!
  stopping=false
  trap 'stopping=true; kill -QUIT "$nginx" 2>/dev/null || true' TERM INT
  code=0
  first=
  wait -n -p first "$nginx" "$fcgiwrap" || code=$?
  if $stopping; then
    wait "$nginx" 2>/dev/null || true
    stop_fcgiwrap
    echo "git-server: stopped"
    exit 0
  fi
  if [ "$first" = "$fcgiwrap" ]; then
    echo "git-server: fcgiwrap exited ($code); stopping nginx so the container restarts" >&2
    # TERM, not QUIT: no git request can be answered any more, and QUIT would
    # keep the server down until the last held ref watch ends, a minute or
    # more. Their clients ask again.
    kill -TERM "$nginx" 2>/dev/null || true
    wait "$nginx" 2>/dev/null || true
  else
    echo "git-server: nginx exited ($code); stopping fcgiwrap so the container restarts" >&2
  fi
  stop_fcgiwrap
  [ "$code" != 0 ] || code=1
  exit "$code"
}

# Stops fcgiwrap's process group: it, its preforked processes and their
# git processes. KILL: a preforked process waiting for a request ignores
# TERM until the next one (libfcgi), and nginx, stopped first, sends none.
stop_fcgiwrap() {
  kill -KILL -- "-$fcgiwrap" 2>/dev/null || true
  wait "$fcgiwrap" 2>/dev/null || true
}

# Removes what the last stop cut short left in the repositories' objects,
# before any git process of this container runs (the admin container beside
# it writes no objects): a clean-up's lock, which would turn every later
# clean-up away without a word, and a cut push's quarantine. Nothing else
# removes them; a cut clean-up's packs go at the next one
# (hooks/pre-auto-gc). One that will not go costs disk or clean-ups, not
# data, so the server starts all the same.
clear_leftovers() {
  for objects in /srv/git/repos/*/*.git/objects; do
    for left in "$objects"/maintenance.lock "$objects"/tmp_objdir-*; do
      [ -e "$left" ] || continue
      if rm -rf -- "$left"; then
        echo "git-server: removed $left, left by an interrupted push or clean-up"
      else
        echo "git-server: cannot remove $left, left by an interrupted push or clean-up" >&2
      fi
    done
  done
}

# Checks every repository and opens each whole one, beside the server: a
# repository closed answers 503 (`agentfs server-gate`). It ends once all are
# open.
start_gate() {
  (
    until agentfs server-gate open-all; do
      echo "git-server: the repositories' check stopped; starting it again" >&2
      sleep 5
    done
  ) &
}

serve_homes() {
  ! $root || die "serve-homes runs as the server's own user, never root (the chart runs it as uid 33)"
  mkdir -p "$run" || die "$run must be writable"
  tls=${GIT_SERVER_TLS_DIR:-/srv/git/tls}
  [ -s "$tls/tls.crt" ] && [ -s "$tls/tls.key" ] ||
    die "$tls holds no tls.crt and tls.key (the setup makes them, or mount a Secret there)"
  ln -sfn "$tls" "$run/tls"
  # A producer's push is bounded, a writer's is not (nginx-homes.conf).
  max=${GIT_SERVER_PRODUCER_MAX_BYTES:-67108864}
  case "$max" in
  '' | *[!0-9]*) die "GIT_SERVER_PRODUCER_MAX_BYTES must be a number of bytes, not $max" ;;
  esac
  cat >"$run/producer.conf" <<CONF
client_max_body_size $max;
fastcgi_param GIT_CONFIG_COUNT 1;
fastcgi_param GIT_CONFIG_KEY_0 receive.maxInputSize;
fastcgi_param GIT_CONFIG_VALUE_0 $max;
CONF
  clear_leftovers
  # What an earlier start found whole says nothing of what a kill left: every
  # repository is closed until its check passes. The admin directory is the
  # pod's: a disk that lost a write stays closed until a new pod.
  rm -rf "$run/gate"
  mkdir -p "$run/gate" "$run/admin"
  start_fcgiwrap
  start_gate
  if [ "${GIT_SERVER_TLS_WATCH:-false}" = true ]; then
    # A mounted Secret changes by swapping its ..data link: one event.
    inotifywait -q -m -e moved_to -e create "$tls" | while read -r _; do
      echo "git-server: $tls changed: reloading the certificate"
      nginx -e stderr -c /etc/git-server/nginx-homes.conf -s reload || true
    done &
  fi
  echo "git-server: serving /srv/git/repos over HTTPS as uid $(id -u)"
  supervise /etc/git-server/nginx-homes.conf "daemon off;"
}

case "${1:-}" in
init) init ;;
serve) serve ;;
serve-homes) serve_homes ;;
tls) tls ;;
"") init && serve ;;
*) die "usage: git-server [init|serve|serve-homes|tls]" ;;
esac
