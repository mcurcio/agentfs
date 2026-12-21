#!/usr/bin/env bash
# Checks what the agentfs binary and the library crate `agentfs` link.
# The binary, per feature set: the default build is pure Rust apart from
# libgit2 (no OpenSSL, no ring, no aws-lc); `otlp-tls` adds ring and rustls
# only; `ssh` adds russh with ring and never OpenSSL or libssh2; only `https`
# brings OpenSSL. The library: no recording engine, no FUSE, no
# OpenTelemetry SDK or exporter, no TLS and no libssh2, and no crate of the
# workspace with a test build's feature (test-util, failpoints, oracle)
# turned on.
# The landing rules (agentfs-referee) and the storage forms (agentfs-forms):
# each built alone, so agentfs-lines' I/O half (its `io` feature) is off and
# a call into it does not compile; and what each links holds no git, no
# operating-system binding, no OpenTelemetry and never that feature.
# The transport (agentfs-transport): it links no git2, libgit2-sys, russh or
# tokio, and builds alone, so agentfs-git without its `libgit2` feature
# builds; the recording engine's libgit2 and SSH transports are
# agentfs-core's own (`remote`).
# The recording engine is refused here, not by the ranks: its rank is the
# tree engine's, until M9 deletes it (docs/development.md, "Build settings").
# The ranks refuse the FUSE layer.
set -euo pipefail

packages() { # cargo-tree-args...
  cargo tree --locked -p agentfs-cli -e normal --prefix none --format '{p}' "$@" |
    awk '{print $1}' | sort -u
}

library() {
  cargo tree --locked -p agentfs -e normal --prefix none --format '{p}' | awk '{print $1}' | sort -u
}

fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }

check() { # label forbidden-regex required-regex cargo-tree-args...
  local label=$1 forbidden=$2 required=$3
  shift 3
  local all
  all=$(packages "$@")
  local found
  found=$(grep -Ex "$forbidden" <<<"$all" || true)
  [ -z "$found" ] || fail "$label links $(echo "$found" | tr '\n' ' ')"
  if [ -n "$required" ]; then
    grep -Eqx "$required" <<<"$all" || fail "$label lacks $required"
  fi
  echo "ok   $label"
}

NO_TLS='ring|rustls|russh|aws-lc-rs|aws-lc-sys|openssl|openssl-sys|native-tls'
check "default build" "$NO_TLS" ""
check "otlp-tls" 'aws-lc-rs|aws-lc-sys|openssl|openssl-sys|native-tls' 'ring' --features otlp-tls
check "otlp-tls" 'aws-lc-rs|aws-lc-sys|openssl|openssl-sys|native-tls' 'rustls' --features otlp-tls
check "ssh" 'aws-lc-rs|aws-lc-sys|openssl|openssl-sys|native-tls|libssh2-sys' 'russh' --features ssh
check "ssh" 'aws-lc-rs|aws-lc-sys|openssl|openssl-sys|native-tls|libssh2-sys' 'ring' --features ssh
check "image features" 'aws-lc-rs|aws-lc-sys' 'ring' --features https,ssh,otlp-tls

all=$(library)
found=$(grep -Ex "agentfs-core|fuser|opentelemetry_sdk|opentelemetry-otlp|$NO_TLS|libssh2-sys" <<<"$all" || true)
[ -z "$found" ] || fail "library links $(echo "$found" | tr '\n' ' ')"
echo "ok   library"

features=$(cargo tree --locked -p agentfs -e normal,features --prefix none --format '{p}')
found=$(grep -E '^agentfs-[a-z-]+ feature "(test-util|failpoints|oracle)"' <<<"$features" | sort -u || true)
[ -z "$found" ] || fail "library turns on $(echo "$found" | tr '\n' ' ')"
echo "ok   library features"

cargo check --locked --quiet -p agentfs-referee --lib || fail "referee alone does not build"
echo "ok   referee alone"
cargo check --locked --quiet -p agentfs-forms --lib || fail "forms alone does not build"
echo "ok   forms alone"

pure_links() { # label cargo-tree-output
  local found
  found=$(grep -E '^(git2|libgit2-sys|libc|rustix|opentelemetry[a-z_-]*) |^agentfs-lines feature "io"' <<<"$2" |
    sed 's/ (\*)$//' | sort -u || true)
  [ -z "$found" ] || fail "$1 links $(echo "$found" | tr '\n' ' ')"
  echo "ok   $1"
}
pure_links referee "$(cargo tree --locked -p agentfs-referee -e normal,features --prefix none --format '{p}')"
pure_links forms "$(cargo tree --locked -p agentfs-forms -e normal,features --prefix none --format '{p}')"

found=$(cargo tree --locked -p agentfs-transport -e normal --prefix none --format '{p}' |
  awk '{print $1}' | grep -Ex 'git2|libgit2-sys|russh|tokio' | sort -u || true)
[ -z "$found" ] || fail "transport links $(echo "$found" | tr '\n' ' ')"
echo "ok   transport"
cargo check --locked --quiet -p agentfs-transport --lib || fail "transport alone does not build"
echo "ok   transport alone"
