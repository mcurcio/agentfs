#!/usr/bin/env bash
# The chart's git server as the chart runs it (`serve-homes` beside the admin
# service, as uids 33 and 65532), on docker, with one repository and one
# writer's login. Sourced after lib.sh by the scripts that test its image;
# they set $W (a work directory that holds `srv`, `tls` and `run/admin`),
# $NAME, $PORT, $SERVER_IMAGE and $AGENTFS_IMAGE.

admin() { # docker's arguments, then server-admin's after --
  local docker=()
  while [ "$1" != -- ]; do docker+=("$1") && shift; done
  shift
  docker run --user 65532:33 --entrypoint agentfs-csi -v "$W/srv:/srv/git" \
    -v "$W/run/admin:/run/git-server/admin" "${docker[@]}" "$AGENTFS_IMAGE" \
    server-admin --root /srv/git "$@"
}
ask() { curl -sS --cacert "$W/tls/ca.crt" "$@"; }

# Starts it, with docker's <arguments> for the server, and makes the
# repository: sets $ID, $USER_NAME and $URL.
start_homes_server() {
  local login said hash
  # As the chart's fsGroup leaves the claim and the pod's emptyDirs.
  chown -R 0:33 "$W/srv" "$W/run"
  chmod 2777 "$W/srv" "$W/run" "$W/run/admin"
  docker run --rm -v "$W/tls:/tls" -e GIT_SERVER_TLS_DIR=/tls -e GIT_SERVER_TLS_NAMES=localhost \
    "$SERVER_IMAGE" tls
  chmod 755 "$W/tls"
  chmod 644 "$W"/tls/*
  login=$(admin --rm -- install add east)
  admin -d --name "$NAME-admin" -- serve --socket /run/git-server/admin/admin.sock >/dev/null
  chmod 755 "$W"
  docker run -d --name "$NAME-server" --user 33:33 --read-only -p "$PORT:8443" \
    -e GIT_SERVER_TLS_DIR=/etc/git-server/tls -v "$W/tls:/etc/git-server/tls:ro" \
    -v "$W/srv:/srv/git" -v "$W/run:/run/git-server" "$@" "$SERVER_IMAGE" serve-homes >/dev/null
  for _ in $(seq 60); do
    if ask -o /dev/null "https://localhost:$PORT/healthz" 2>/dev/null; then break; fi
    sleep 0.5
  done
  ask -o /dev/null "https://localhost:$PORT/healthz" || fail "the server never answered: $(docker logs "$NAME-server" 2>&1 | tail -n 20)"

  ID=6f1c2a3b-4d5e-4f60-8172-839405162738
  USER_NAME=$ID-writer.1
  hash=$(python3 -c 'import base64, hashlib
p = b"pw"; salt = hashlib.sha256(b"agentfs login salt" + p).digest()[:8]
print("{SSHA}" + base64.b64encode(hashlib.sha1(p + salt).digest() + salt).decode())')
  said=$(ask -u "$(sed -n 's/^username=//p' <<<"$login"):$(sed -n 's/^password=//p' <<<"$login")" \
    -H 'content-type: application/json' "https://localhost:$PORT/admin/v1/ensure" --data \
    "{\"install\":\"east\",\"path\":\"east/$ID.git\",\"role\":\"plain\",\"volume\":\"probe\",\"volumeId\":\"$ID\",\"logins\":[{\"user\":\"$USER_NAME\",\"hash\":\"$hash\"}]}")
  case $said in *created*) ;; *) fail "the repository was not made: $said" ;; esac

  export GIT_SSL_CAINFO="$W/tls/ca.crt" GIT_CONFIG_GLOBAL=/dev/null GIT_TERMINAL_PROMPT=0
  URL=https://$USER_NAME:pw@localhost:$PORT/git/east/$ID.git
}
