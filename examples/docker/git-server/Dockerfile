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
# with its writers' and producers' logins, agentfs's gate in front of each
# repository, its hooks judging each push, syncing the disk before it is
# answered and waking the ref watches (front, nginx-homes.conf,
# homes.gitconfig, fsck.gitconfig, hooks/). Both are the `agentfs` binary, copied from the
# agentfs image AGENTFS_IMAGE names, which every build must pass: the
# agentfs image of the same commit or release (image.yml builds both from
# one commit; compose.remote.yaml passes the image its agentfs runs). It
# has no default, so a build without it fails ("base name
# (${AGENTFS_IMAGE}) should not be blank") rather than pair the hook with
# another release's binary; the check skipped above is the lint for that
# missing default. Its git is built from source, the release git-release
# pins (then its tarball's sha256): Debian's lacks the incremental
# connectivity check and the geometric task homes.gitconfig has ask for a
# clean-up. An
# upgrade changes that file and takes fsck.gitconfig's list again. The build
# also fails when the binary does not run, or when this image's git is not
# the release fsck.gitconfig's list was taken from.
# It runs as root (dropping to www-data), or as any user with a read-only
# root filesystem and a writable /run/git-server (entrypoint.sh).

ARG AGENTFS_IMAGE
FROM ${AGENTFS_IMAGE} AS agentfs

FROM debian:trixie-slim@sha256:a29215f6a35e51e22adffa17f89e9d2ef06214e64a2bad10d765c46aea49f11f AS git
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl gcc libc6-dev make xz-utils zlib1g-dev \
 && rm -rf /var/lib/apt/lists/*
COPY git-release /tmp/git-release
# Without what a server never runs: no HTTP client, Perl, Python, Tcl or
# translations.
RUN set -eu; release=$(sed -n 1p /tmp/git-release); sum=$(sed -n 2p /tmp/git-release); \
    curl -fsSL --retry 5 -o /tmp/git.tar.xz "https://www.kernel.org/pub/software/scm/git/git-$release.tar.xz"; \
    echo "$sum  /tmp/git.tar.xz" | sha256sum -c -; \
    tar -xJf /tmp/git.tar.xz -C /tmp; \
    for target in all install; do \
      make -C "/tmp/git-$release" -j"$(nproc)" prefix=/usr gitexecdir=/usr/lib/git-core sysconfdir=/etc \
        CFLAGS="-O2" INSTALL_STRIP=-s NO_INSTALL_HARDLINKS=1 NO_RUST=1 NO_CURL=1 NO_EXPAT=1 NO_OPENSSL=1 \
        NO_GETTEXT=1 NO_TCLTK=1 NO_PERL=1 NO_PYTHON=1 DESTDIR=/out "$target" >/dev/null; \
    done

FROM debian:trixie-slim@sha256:a29215f6a35e51e22adffa17f89e9d2ef06214e64a2bad10d765c46aea49f11f
# libssl3t64: the agentfs binary links OpenSSL.
RUN apt-get update \
 && apt-get install -y --no-install-recommends nginx fcgiwrap openssl libssl3t64 inotify-tools zlib1g \
 && rm -rf /var/lib/apt/lists/*
COPY --from=git /out/usr/ /usr/
COPY --from=agentfs /usr/local/bin/agentfs /usr/local/bin/agentfs
COPY nginx.conf nginx-homes.conf serve-git.conf homes-git.conf homes.gitconfig fsck.gitconfig /etc/git-server/
COPY front /etc/git-server/
COPY hooks/pre-receive hooks/post-receive hooks/pre-auto-gc hooks/reference-transaction hooks/receive-report /etc/git-server/hooks/
RUN agentfs --version \
 && test "$(git --version)" = "git version $(sed -n '1s/^# git //p' /etc/git-server/fsck.gitconfig)"
COPY entrypoint.sh /usr/local/bin/git-server
EXPOSE 8080 8443
ENTRYPOINT ["/usr/local/bin/git-server"]
