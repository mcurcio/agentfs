#!/usr/bin/env bash
# Installs Debian packages on a CI runner from the Ubuntu archive alone:
# `apt-get update` and `apt-get install` read only the runner's Ubuntu
# sources (/etc/apt/sources.list.d/ubuntu.sources), never the third-party
# sources its image preinstalls, which CI does not use (packages.microsoft.com
# answered 403 and failed `apt-get update` in run 45862721274). When that
# file holds no source apt can read (in run 48145751880 `apt-get update`
# read none and fetched nothing), it falls back to the Ubuntu archive
# written here, in a file of its own. It prints the sources file it uses,
# and fails when `apt-get update` fetched no package index. Every apt-get in
# the workflows and ci/ goes through here (agentfs-repo's
# `ci_installs_outside_tools_through_their_homes`; docs/development.md,
# "Runners, images and runbooks").
#
# Usage: ci/apt-install.sh <package>...
# Sourced, it defines its functions and runs nothing; `apt` (the apt-get
# command, `sudo apt-get` when run) may be set after sourcing.
set -euo pipefail
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

runner_sources=/etc/apt/sources.list.d/ubuntu.sources
# The keyring the runner image's Ubuntu sources name.
archive_keyring=/usr/share/keyrings/ubuntu-archive-keyring.gpg
apt=(sudo apt-get)

# The apt-get options that read the sources file $1 and nothing else.
only() { printf '%s\n' -o "Dir::Etc::sourcelist=$1" -o Dir::Etc::sourceparts=-; }

# How many package indexes the sources file $1 names, by apt's own parser.
indexes_named() {
  local opts
  mapfile -t opts < <(only "$1")
  "${apt[@]}" "${opts[@]}" indextargets --no-release-info \
    --format '$(URI)' 'Identifier: Packages' | grep -c . || true
}

# Writes the Ubuntu archive's sources, deb822, to the new file $1 (its name
# must end in .sources for apt to read it as deb822).
write_archive_sources() {
  local codename
  codename=$(. /etc/os-release && echo "${VERSION_CODENAME:?}")
  cat >"$1" <<EOF
Types: deb
URIs: http://archive.ubuntu.com/ubuntu/
Suites: $codename $codename-updates
Components: main universe
Signed-By: $archive_keyring

Types: deb
URIs: http://security.ubuntu.com/ubuntu/
Suites: $codename-security
Components: main universe
Signed-By: $archive_keyring
EOF
}

# Prints the sources file to read: the runner's when it names a package
# index, otherwise a fallback written under the directory $1.
choose_sources() {
  if [ -f "$runner_sources" ] && [ "$(indexes_named "$runner_sources")" -gt 0 ]; then
    echo "$runner_sources"
    return
  fi
  local fallback
  fallback=$(mktemp -p "$1" apt-install.XXXXXX.sources)
  write_archive_sources "$fallback"
  chmod 0644 "$fallback"
  echo "$fallback"
}

# How many package indexes of the sources file $1 apt holds after an update.
indexes_fetched() {
  local opts file count=0
  mapfile -t opts < <(only "$1")
  while read -r file; do
    [ -n "$file" ] && [ -e "$file" ] && count=$((count + 1))
  done < <("${apt[@]}" "${opts[@]}" indextargets \
    --format '$(FILENAME)' 'Identifier: Packages')
  echo "$count"
}

main() {
  [ "$#" -gt 0 ] || { echo "usage: ci/apt-install.sh <package>..." >&2; exit 2; }
  local sources opts
  apt_tmp=$(mktemp -d)
  on_exit 'rm -rf "$apt_tmp"'
  chmod 0755 "$apt_tmp"
  sources=$(choose_sources "$apt_tmp")
  if [ "$sources" = "$runner_sources" ]; then
    echo "apt-install: reading $sources" >&2
  else
    echo "::warning::apt-install: $runner_sources names no package index; reading the Ubuntu archive from $sources" >&2
    echo "--- $runner_sources:" >&2
    cat "$runner_sources" >&2 2>/dev/null || echo "(missing)" >&2
  fi
  echo "--- $sources:" >&2
  cat "$sources" >&2
  mapfile -t opts < <(only "$sources")
  "${apt[@]}" "${opts[@]}" update
  if [ "$(indexes_fetched "$sources")" -eq 0 ]; then
    fail "apt-get update fetched no package index from $sources"
  fi
  "${apt[@]}" "${opts[@]}" install -y "$@"
}

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
  main "$@"
fi
