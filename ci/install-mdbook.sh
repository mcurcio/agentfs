#!/usr/bin/env bash
# Installs pinned mdBook into <dir>/bin for docs.yml's book job. Linux
# x86_64 only. The job keeps the release tarball, <dir>/release, in the
# Actions cache under --cache-key (docs/development.md, "Runners, images and
# runbooks").
#
# Usage:
#   ci/install-mdbook.sh <dir>             install
#   ci/install-mdbook.sh --cache-key       the cache key: the pins below
#   ci/install-mdbook.sh --verified <dir>  exits 0 when <dir>/release holds
#                                          the release tarball, by SHA-256,
#                                          and nothing else
#
# A tarball already in <dir>/release, restored from the cache, is kept when
# its SHA-256 is the pinned one; otherwise it is downloaded and checked, and
# a bad checksum fails. When the release download fails (GitHub answered
# 618 in jobs 142307364879 and 142337454420), mdBook is built at the same
# version with `cargo install --locked` from crates.io, which checks every
# crate against the checksum in the crates.io index and mdBook's published
# Cargo.lock instead of the release's SHA-256; that binary is not the
# release's, so the book job does not cache it, and the build takes minutes
# where the download takes seconds. MDBOOK_URL overrides the release URL, to
# try the fallback: docs.yml's book-fallback job does.
#
# Add <dir>/bin to PATH yourself.

set -euo pipefail
. "$(dirname "$0")/lib.sh"

# mdBook v0.5.4 (https://github.com/rust-lang/mdBook/releases/tag/v0.5.4);
# the SHA-256 of its x86_64 Linux tarball, from the release's asset digests.
MDBOOK_VERSION=v0.5.4
MDBOOK_TARBALL=mdbook-$MDBOOK_VERSION-x86_64-unknown-linux-gnu.tar.gz
MDBOOK_SHA256=3f28de05dafca9d0f2eab99c662116b0e37b89b1d96a08f8f430b9eeae958cd7

MDBOOK_URL=${MDBOOK_URL:-https://github.com/rust-lang/mdBook/releases/download/$MDBOOK_VERSION/$MDBOOK_TARBALL}

# build_mdbook <dir>: mdBook at MDBOOK_VERSION from crates.io into <dir>/bin,
# built outside this repository so its rust-toolchain.toml does not apply.
build_mdbook() {
  command -v cargo >/dev/null || { echo "no cargo to build mdBook with" >&2; exit 1; }
  echo "building mdbook $MDBOOK_VERSION with $(cargo --version) from crates.io" >&2
  (cd "$1" && cargo install mdbook --version "${MDBOOK_VERSION#v}" --locked \
    --root "$1" --no-track >&2)
  local reported
  reported=$("$1/bin/mdbook" --version)
  case " $reported " in
    *" $MDBOOK_VERSION "*) ;;
    *) echo "built mdbook reports '$reported', not $MDBOOK_VERSION" >&2; exit 1 ;;
  esac
}

case "${1:-}" in
  --cache-key)
    echo "mdbook-x86_64-linux-$MDBOOK_VERSION-$MDBOOK_SHA256"
    exit 0
    ;;
  --verified)
    dir=${2:?install directory}
    have_sha256 "$MDBOOK_SHA256" "$dir/release/$MDBOOK_TARBALL" &&
      [ "$(ls -A "$dir/release")" = "$MDBOOK_TARBALL" ]
    exit
    ;;
esac

dir=${1:?install directory}
dir=$(mkdir -p "$dir" && cd "$dir" && pwd)
mkdir -p "$dir/bin" "$dir/release"
tarball=$dir/release/$MDBOOK_TARBALL

if have_sha256 "$MDBOOK_SHA256" "$tarball" ||
  download_pinned "$MDBOOK_URL" "$tarball" "$MDBOOK_SHA256"; then
  tar -xzf "$tarball" -C "$dir/bin" mdbook
else
  echo "$MDBOOK_URL refused; building mdBook from crates.io instead" >&2
  [ -z "${GITHUB_ACTIONS:-}" ] ||
    echo "::warning title=install-mdbook.sh::the mdBook release download was refused; mdBook was built from crates.io" >&2
  build_mdbook "$dir"
fi
"$dir/bin/mdbook" --version >&2
