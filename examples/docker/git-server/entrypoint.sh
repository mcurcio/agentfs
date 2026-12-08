#!/bin/sh
# The git server's entrypoint (Dockerfile):
#
#   git-server init    create the bare repository /srv/git/$GIT_REPO.git
#                      (default history) if it is missing, and exit
#   git-server serve   serve /srv/git with basic auth
#   git-server         both (the Docker examples)
#   git-server serve-homes
#                      the CSI chart's server: /srv/git/repos over HTTPS on
#                      8443, one login file per repository under
#                      /srv/git/logins, the admin service's socket at
#                      /run/git-server/admin/admin.sock (nginx-homes.conf).
#                      The certificate's directory is $GIT_SERVER_TLS_DIR
#                      (default /srv/git/tls, the setup's); with
#                      GIT_SERVER_TLS_WATCH=true nginx reloads when the
#                      mounted Secret there changes. Never as root.
#
# Users: $GIT_SERVER_HTPASSWD names an htpasswd file, which nginx reads as
# it changes (the CSI chart mounts its Secret's `htpasswd` key there).
# Without it, the agentfs credentials file /run/secrets/origin
# (`username=` and `password=` lines, the file agentfs pushes with) is
# hashed into one at start (the Docker examples).
#
# Started as root, it gives /srv/git to www-data and runs fcgiwrap and
# nginx's workers as www-data. Started as any other user (the chart: uid
# 33, www-data, with a read-only root filesystem), it runs everything as
# that user and needs /srv/git and /run/git-server writable.
set -eu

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
  # GIT_SERVER_DENY_DELETES=true refuses every ref deletion over the
  # network: the CSI chart sets it, so a remote-backed volume's refs on its
  # home (its line, its fenced saves) are deleted only on the server
  # (docs/runbooks/divergence.md).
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

serve() {
  if $root; then
    install -d -o www-data -g www-data "$run"
  else
    mkdir -p "$run" || die "$run must be writable"
  fi
  users
  if $root; then
    setpriv --reuid=www-data --regid=www-data --init-groups \
      fcgiwrap -s "unix:$run/fcgiwrap.sock" &
    workers='user www-data;'
  else
    fcgiwrap -s "unix:$run/fcgiwrap.sock" &
    workers=''
  fi
  i=0
  until [ -S "$run/fcgiwrap.sock" ]; do
    i=$((i + 1))
    [ $i -le 100 ] || die "fcgiwrap did not start"
    sleep 0.1
  done
  echo "git-server: serving /srv/git as uid $(id -u)"
  exec nginx -e stderr -c /etc/git-server/nginx.conf -g "daemon off; $workers"
}

serve_homes() {
  ! $root || die "serve-homes runs as the server's own user, never root (the chart runs it as uid 33)"
  mkdir -p "$run" || die "$run must be writable"
  tls=${GIT_SERVER_TLS_DIR:-/srv/git/tls}
  [ -s "$tls/tls.crt" ] && [ -s "$tls/tls.key" ] ||
    die "$tls holds no tls.crt and tls.key (the setup makes them, or mount a Secret there)"
  ln -sfn "$tls" "$run/tls"
  fcgiwrap -s "unix:$run/fcgiwrap.sock" &
  i=0
  until [ -S "$run/fcgiwrap.sock" ]; do
    i=$((i + 1))
    [ $i -le 100 ] || die "fcgiwrap did not start"
    sleep 0.1
  done
  if [ "${GIT_SERVER_TLS_WATCH:-false}" = true ]; then
    # A mounted Secret changes by swapping its ..data link: one event.
    inotifywait -q -m -e moved_to -e create "$tls" | while read -r _; do
      echo "git-server: $tls changed: reloading the certificate"
      nginx -e stderr -c /etc/git-server/nginx-homes.conf -s reload || true
    done &
  fi
  echo "git-server: serving /srv/git/repos over HTTPS as uid $(id -u)"
  exec nginx -e stderr -c /etc/git-server/nginx-homes.conf -g "daemon off;"
}

case "${1:-}" in
init) init ;;
serve) serve ;;
serve-homes) serve_homes ;;
"") init && serve ;;
*) die "usage: git-server [init|serve|serve-homes]" ;;
esac
