# syntax=docker/dockerfile:1
# check=skip=InvalidDefaultArgInFrom
#
# A minimal git smart-HTTP server: nginx with basic auth in front of
# `git http-backend` through fcgiwrap, serving /srv/git/<repo>.git at
# http://<host>:8080/git/<repo>.git. The remote of the Docker examples
# (compose.remote.yaml, docs/docker.md) and of the CSI chart's `server:`
# values (docs/helm.md), published as ghcr.io/mcurcio/agentfs-git-server.
# A git remote, not a forge: no web UI. `serve-homes` is the CSI chart's
# home of remote-backed volumes: HTTPS only, one repository per volume
# with its writers' and producers' logins, agentfs's pre-receive hook
# judging each push and its post-receive hook waking the ref watches
# (nginx-homes.conf, homes.gitconfig, fsck.gitconfig, hooks/). The hooks
# are the `agentfs` binary, copied from the
# agentfs image AGENTFS_IMAGE names, which every build must pass: the
# agentfs image of the same commit or release (image.yml builds both from
# one commit; compose.remote.yaml passes the image its agentfs runs). It
# has no default, so a build without it fails ("base name
# (${AGENTFS_IMAGE}) should not be blank") rather than pair the hook with
# another release's binary; the check skipped above is the lint for that
# missing default. The build also fails when the binary does not run, or
# when this image's git is not the release fsck.gitconfig's list was taken
# from.
# It runs as root (dropping to www-data), or as any user with a read-only
# root filesystem and a writable /run/git-server (entrypoint.sh).

ARG AGENTFS_IMAGE
FROM ${AGENTFS_IMAGE} AS agentfs

FROM debian:trixie-slim@sha256:a29215f6a35e51e22adffa17f89e9d2ef06214e64a2bad10d765c46aea49f11f
# libssl3t64: the agentfs binary links OpenSSL.
RUN apt-get update \
 && apt-get install -y --no-install-recommends git nginx fcgiwrap openssl libssl3t64 inotify-tools \
 && rm -rf /var/lib/apt/lists/*
COPY --from=agentfs /usr/local/bin/agentfs /usr/local/bin/agentfs
COPY nginx.conf nginx-homes.conf homes.gitconfig fsck.gitconfig /etc/git-server/
COPY hooks/pre-receive hooks/post-receive /etc/git-server/hooks/
RUN agentfs --version \
 && test "$(git --version)" = "git version $(sed -n '1s/^# git //p' /etc/git-server/fsck.gitconfig)"
COPY entrypoint.sh /usr/local/bin/git-server
EXPOSE 8080 8443
ENTRYPOINT ["/usr/local/bin/git-server"]
