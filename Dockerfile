# syntax=docker/dockerfile:1
#
# The agentfs image: the `agentfs` binary built with the `https` and `ssh`
# features, the `agentfs-csi` CSI driver and the `agentfs-bridge` files
# bridge (docs/bridge.md), on Debian trixie with fuse3,
# git, tini, mergiraf and the CA certificates. It runs as root, deliberately: the
# sidecar must be root and privileged to mount FUSE with
# Bidirectional propagation (docs/deployment.md "Security
# trade-offs"). The CSI node plugin runs it as `tini -- agentfs-csi`, root
# and privileged in the driver's namespace only (docs/csi.md).
#
#   docker build -t agentfs .
#
# Base images are pinned by digest. The Rust image is the release
# rust-toolchain.toml pins, which a test checks; change them together
# (docs/development.md, "The Rust toolchain").

ARG RUST_IMAGE=rust:1.100-trixie@sha256:e19840879045c951c905d0eaa9887f3439c62000e429963371b376bac8d38c31
ARG RUNTIME_IMAGE=debian:trixie-slim@sha256:a29215f6a35e51e22adffa17f89e9d2ef06214e64a2bad10d765c46aea49f11f

FROM ${RUST_IMAGE} AS build
RUN apt-get update \
 && apt-get install -y --no-install-recommends libssl-dev pkg-config \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src

# Dependencies first, against stub crates, so a source change does not
# rebuild libgit2, OpenSSL bindings, russh, ring and OpenTelemetry.
COPY Cargo.toml Cargo.lock ./
COPY vendor/fuser vendor/fuser
COPY crates/agentfs-align/Cargo.toml crates/agentfs-align/
COPY crates/agentfs-lines/Cargo.toml crates/agentfs-lines/
COPY crates/agentfs-failpoints/Cargo.toml crates/agentfs-failpoints/
COPY crates/agentfs-os/Cargo.toml crates/agentfs-os/
COPY crates/agentfs-git/Cargo.toml crates/agentfs-git/
COPY crates/agentfs-kube/Cargo.toml crates/agentfs-kube/
COPY crates/agentfs-rules/Cargo.toml crates/agentfs-rules/
COPY crates/agentfs-referee/Cargo.toml crates/agentfs-referee/
COPY crates/agentfs-forms/Cargo.toml crates/agentfs-forms/
COPY crates/agentfs-contracts/Cargo.toml crates/agentfs-contracts/
COPY crates/agentfs-volume/Cargo.toml crates/agentfs-volume/
COPY crates/agentfs-clients/Cargo.toml crates/agentfs-clients/
COPY crates/agentfs-trees/Cargo.toml crates/agentfs-trees/
COPY crates/agentfs-patches/Cargo.toml crates/agentfs-patches/
COPY crates/agentfs-bridge/Cargo.toml crates/agentfs-bridge/
COPY crates/agentfs-replication/Cargo.toml crates/agentfs-replication/
COPY crates/agentfs-transport/Cargo.toml crates/agentfs-transport/
COPY crates/agentfs-engine/Cargo.toml crates/agentfs-engine/
COPY crates/agentfs-service/Cargo.toml crates/agentfs-service/
COPY crates/agentfs/Cargo.toml crates/agentfs/
COPY crates/agentfs-fuse/Cargo.toml crates/agentfs-fuse/
COPY crates/agentfs-cli/Cargo.toml crates/agentfs-cli/
# The build scripts and the protos they compile (tonic, prost, protox) are
# dependencies too: the core's history service and the CSI spec.
COPY crates/agentfs-core/Cargo.toml crates/agentfs-core/build.rs crates/agentfs-core/
COPY crates/agentfs-core/proto crates/agentfs-core/proto
COPY crates/agentfs-csi/Cargo.toml crates/agentfs-csi/build.rs crates/agentfs-csi/
COPY crates/agentfs-csi/proto crates/agentfs-csi/proto
COPY crates/agentfs-bridge-kube/Cargo.toml crates/agentfs-bridge-kube/
# A workspace member the image does not build still needs its manifest.
COPY crates/agentfs-model/Cargo.toml crates/agentfs-model/
COPY crates/agentfs-conformance/Cargo.toml crates/agentfs-conformance/
COPY crates/agentfs-test-metrics/Cargo.toml crates/agentfs-test-metrics/
COPY crates/agentfs-test-home/Cargo.toml crates/agentfs-test-home/
COPY crates/agentfs-repo/Cargo.toml crates/agentfs-repo/
# Every target a manifest declares must exist, so the record_step bench
# gets a stub too.
RUN mkdir -p crates/agentfs-align/src crates/agentfs-lines/src crates/agentfs-failpoints/src crates/agentfs-os/src crates/agentfs-git/src crates/agentfs-kube/src crates/agentfs-rules/src crates/agentfs-referee/src crates/agentfs-forms/src crates/agentfs-contracts/src crates/agentfs-volume/src crates/agentfs-clients/src crates/agentfs-trees/src crates/agentfs-patches/src crates/agentfs-bridge/src crates/agentfs-replication/src crates/agentfs-transport/src crates/agentfs-engine/src crates/agentfs-service/src crates/agentfs/src crates/agentfs-core/src crates/agentfs-core/benches crates/agentfs-fuse/src crates/agentfs-cli/src crates/agentfs-csi/src crates/agentfs-bridge-kube/src crates/agentfs-model/src crates/agentfs-conformance/src crates/agentfs-test-metrics/src crates/agentfs-test-home/src crates/agentfs-repo/src \
 && echo "fn main() {}" > crates/agentfs-core/benches/record_step.rs \
 && touch crates/agentfs-align/src/lib.rs crates/agentfs-lines/src/lib.rs crates/agentfs-failpoints/src/lib.rs crates/agentfs-os/src/lib.rs crates/agentfs-git/src/lib.rs crates/agentfs-kube/src/lib.rs crates/agentfs-rules/src/lib.rs crates/agentfs-referee/src/lib.rs crates/agentfs-forms/src/lib.rs crates/agentfs-contracts/src/lib.rs crates/agentfs-volume/src/lib.rs crates/agentfs-clients/src/lib.rs crates/agentfs-trees/src/lib.rs crates/agentfs-patches/src/lib.rs crates/agentfs-bridge/src/lib.rs crates/agentfs-replication/src/lib.rs crates/agentfs-transport/src/lib.rs crates/agentfs-engine/src/lib.rs crates/agentfs-service/src/lib.rs crates/agentfs/src/lib.rs crates/agentfs-core/src/lib.rs crates/agentfs-fuse/src/lib.rs crates/agentfs-csi/src/lib.rs crates/agentfs-bridge-kube/src/lib.rs crates/agentfs-model/src/lib.rs crates/agentfs-conformance/src/lib.rs crates/agentfs-test-metrics/src/lib.rs crates/agentfs-test-home/src/lib.rs crates/agentfs-repo/src/lib.rs \
 && echo 'fn main() { std::process::exit(1) }' > crates/agentfs-cli/src/main.rs \
 && echo 'fn main() { std::process::exit(1) }' > crates/agentfs-csi/src/main.rs \
 && echo 'fn main() { std::process::exit(1) }' > crates/agentfs-bridge-kube/src/main.rs \
 && cargo build --release --locked -p agentfs-cli -p agentfs-csi -p agentfs-bridge-kube --features agentfs-cli/https,agentfs-cli/ssh,agentfs-cli/otlp-tls

COPY crates crates
# COPY keeps the sources' old mtimes, older than the stub artifacts: touch
# them so cargo rebuilds the workspace crates instead of shipping the stub.
RUN find crates -name '*.rs' -exec touch {} + \
 && cargo build --release --locked -p agentfs-cli -p agentfs-csi -p agentfs-bridge-kube --features agentfs-cli/https,agentfs-cli/ssh,agentfs-cli/otlp-tls \
 && install -m 0755 target/release/agentfs target/release/agentfs-csi target/release/agentfs-bridge /usr/local/bin/

# mergiraf, a syntax-aware git merge driver an operator may name in a
# volume's `$GIT_DIR/info/attributes`: its own
# program, run by `git merge-tree` as `merge.<name>.driver`, never linked
# (GPL-3.0-only). A pinned release's static (musl) binary and the licence
# of its tag, both checked by sha256.
FROM ${RUST_IMAGE} AS mergiraf
ARG TARGETARCH
RUN set -eu; version=0.20.0; \
    case "${TARGETARCH:-amd64}" in \
      amd64) arch=x86_64 sum=fc77469be936b02ab9021b984a3aebc9250a21ae3d264f2ef2198eb8b31b2a7b ;; \
      arm64) arch=aarch64 sum=0f153dfa85a799c0d05ee7a21834d049b3595e367ed411a56f007bdb5de8c19d ;; \
      *) echo "no mergiraf release for ${TARGETARCH}" >&2; exit 1 ;; \
    esac; \
    base=https://codeberg.org/mergiraf/mergiraf; \
    curl -fsSL -o /tmp/mergiraf.tar.gz "$base/releases/download/v$version/mergiraf_$arch-unknown-linux-musl.tar.gz"; \
    echo "$sum  /tmp/mergiraf.tar.gz" | sha256sum -c -; \
    mkdir -p /out/bin /out/doc; \
    tar -xzf /tmp/mergiraf.tar.gz -C /out/bin mergiraf; \
    curl -fsSL -o /out/doc/LICENSE.txt "$base/raw/tag/v$version/LICENSE.txt"; \
    echo "e57f1c320b8cf8798a7d2ff83a6f9e06a33a03585f6e065fea97f1d86db84052  /out/doc/LICENSE.txt" | sha256sum -c -; \
    printf 'mergiraf %s, GPL-3.0-only (LICENSE.txt).\nSource: %s/src/tag/v%s\n' "$version" "$base" "$version" >/out/doc/SOURCE

FROM ${RUNTIME_IMAGE}
# fuse3: fusermount3 and /etc/fuse.conf (a non-root daemon); libssl3t64:
# the `https` and `ssh` transports link OpenSSL; ca-certificates: the TLS
# trust store; git: the daemon repacks the history with it,
# and operators follow the runbooks (git log, show) with kubectl exec;
# openssh-client: ssh, which git runs for a tree volume's SSH remotes;
# tini: PID 1 of the CSI node plugin, reaping the orphans its children
# leave; mergiraf: see its stage above.
RUN apt-get update \
 && apt-get install -y --no-install-recommends fuse3 libssl3t64 ca-certificates git openssh-client tini \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/agentfs /usr/local/bin/agentfs-csi /usr/local/bin/agentfs-bridge /usr/local/bin/
COPY --from=mergiraf /out/bin/mergiraf /usr/local/bin/
COPY --from=mergiraf /out/doc/ /usr/share/doc/mergiraf/
# Fails the build if Debian's git is not the release CI runs: line identity depends
# on it (MODEL.md, finding 42). An upgrade changes ci/git-release in the same commit.
COPY ci/git-release /usr/share/agentfs/git-release
RUN test "$(git --version)" = "git version $(sed -n 1p /usr/share/agentfs/git-release)"
# Fails the build if a shared library is missing, or a stub (which exits
# 1) was shipped.
RUN agentfs --version && agentfs probe --help >/dev/null \
 && agentfs-csi --version && agentfs-bridge --version && tini --version && mergiraf --version

LABEL org.opencontainers.image.source="https://github.com/mcurcio/agentfs" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0" \
      org.opencontainers.image.title="agentfs" \
      org.opencontainers.image.description="Records every change an agent makes to a directory, in git history the agent cannot see"

# Root on purpose: the sidecar mounts FUSE (mount(2), /dev/fuse, kernel
# passthrough: CAP_SYS_ADMIN in the initial user namespace) with
# Bidirectional propagation, which Kubernetes allows only in privileged
# containers; it gives new files to their creators (CAP_CHOWN, CAP_FOWNER);
# and libgit2's ownership check wants every process touching the state
# area to be its owner. Workload containers do not use this image.
USER 0
ENTRYPOINT ["/usr/local/bin/agentfs"]
CMD ["--help"]
