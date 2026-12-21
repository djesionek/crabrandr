#!/usr/bin/env bash
# Usage: check-version.sh <tag>, from anywhere. Fails unless the tag is v<version> of the
# workspace, that version is a release (not 0.0.0) and the PKGBUILD has the same one.
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
tag=${1:?usage: check-version.sh <tag>}
version=$(sed -n '/^\[workspace\.package\]/,/^\[workspace\.[a-oq-z]/s/^version = "\(.*\)"$/\1/p' "$root/Cargo.toml")
pkgver=$(sed -n 's/^pkgver=//p' "$root/dist/aur/PKGBUILD")

fail() {
  echo "check-version: $*" >&2
  exit 1
}

[ -n "$version" ] || fail 'no version in [workspace.package] of Cargo.toml'
[ "$version" != 0.0.0 ] || fail 'version 0.0.0 is not a release'
[ "$tag" = "v$version" ] || fail "tag $tag does not match version $version"
[ "$pkgver" = "$version" ] || fail "PKGBUILD has pkgver=$pkgver, the workspace $version"
