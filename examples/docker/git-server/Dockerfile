# syntax=docker/dockerfile:1
#
# A minimal git smart-HTTP server: nginx with basic auth in front of
# `git http-backend` through fcgiwrap, serving /srv/git/<repo>.git at
# http://<host>:8080/git/<repo>.git. The remote of the Docker examples
# (compose.remote.yaml, docs/docker.md) and of the CSI chart's `server:`
# values (docs/helm.md), published as ghcr.io/mcurcio/agentfs-git-server.
# A git remote, not a forge: no web UI. `serve-homes` is the CSI chart's
# home of remote-backed volumes: HTTPS only, one repository and one login
# per volume, an update hook keeping each repository to its volume's refs
# (nginx-homes.conf, homes.gitconfig, hooks/update).
# It runs as root (dropping to www-data), or as any user with a read-only
# root filesystem and a writable /run/git-server (entrypoint.sh).

FROM debian:trixie-slim@sha256:a29215f6a35e51e22adffa17f89e9d2ef06214e64a2bad10d765c46aea49f11f
RUN apt-get update \
 && apt-get install -y --no-install-recommends git nginx fcgiwrap openssl inotify-tools \
 && rm -rf /var/lib/apt/lists/*
COPY nginx.conf nginx-homes.conf homes.gitconfig /etc/git-server/
COPY hooks/update /etc/git-server/hooks/update
COPY entrypoint.sh /usr/local/bin/git-server
EXPOSE 8080 8443
ENTRYPOINT ["/usr/local/bin/git-server"]
