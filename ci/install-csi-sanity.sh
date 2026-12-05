#!/usr/bin/env bash
# Installs the pinned csi-sanity (kubernetes-csi/csi-test) into <dir>/bin for
# ci/csi-sanity.sh, the one home of its version. csi-test publishes no
# release binary, so it is built with `go install` through Go's module proxy,
# which checks every module against Go's checksum database (sum.golang.org).
# The csi-sanity job of ci.yml keeps the built binary in the Actions cache
# under --cache-key, so it builds, and reaches those hosts, only on a miss
# (docs/development.md, "Runners, images and runbooks").
#
# Usage:
#   ci/install-csi-sanity.sh <dir>             install
#   ci/install-csi-sanity.sh --cache-key       the cache key: the pin below
#   ci/install-csi-sanity.sh --verified <dir>  exits 0 when <dir>/bin/csi-sanity
#                                              is the pinned version's build
#
# A binary already in <dir>/bin, restored from the cache, is kept when Go's
# build information names the pinned module version; otherwise it is built.
# Add <dir>/bin to PATH yourself, or pass CSI_SANITY to ci/csi-sanity.sh.

set -euo pipefail
. "$(dirname "$0")/lib.sh"

# csi-test v5.6.0, built against the CSI spec vendored in
# crates/agentfs-csi/proto (its README).
CSI_TEST_MODULE=github.com/kubernetes-csi/csi-test/v5
CSI_SANITY_VERSION=v5.6.0

# verified <dir>: <dir>/bin/csi-sanity is csi-sanity at the pinned version.
verified() {
  local info
  [ -x "$1/bin/csi-sanity" ] || return 1
  info=$(go version -m "$1/bin/csi-sanity" 2>/dev/null) || return 1
  grep -Eq "^[[:space:]]+path[[:space:]]+$CSI_TEST_MODULE/cmd/csi-sanity\$" <<<"$info" &&
    grep -Eq "^[[:space:]]+mod[[:space:]]+$CSI_TEST_MODULE[[:space:]]+$CSI_SANITY_VERSION([[:space:]]|\$)" <<<"$info"
}

case "${1:-}" in
  --cache-key)
    echo "csi-sanity-linux-amd64-$CSI_SANITY_VERSION"
    exit 0
    ;;
  --verified)
    verified "${2:?install directory}"
    exit
    ;;
esac

dir=${1:?install directory}
mkdir -p "$dir/bin"
if verified "$dir"; then
  echo "csi-sanity $CSI_SANITY_VERSION restored" >&2
  exit 0
fi
echo "building csi-sanity $CSI_SANITY_VERSION with $(go version) from proxy.golang.org" >&2
rm -f "$dir/bin/csi-sanity"
GOBIN=$(realpath "$dir/bin") GOPROXY=https://proxy.golang.org GOSUMDB=sum.golang.org \
  GONOSUMDB= GOPRIVATE= GOINSECURE= GOFLAGS= \
  go install "$CSI_TEST_MODULE/cmd/csi-sanity@$CSI_SANITY_VERSION"
verified "$dir" || { echo "the build is not csi-sanity $CSI_SANITY_VERSION" >&2; exit 1; }
