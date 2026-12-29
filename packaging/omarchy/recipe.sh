#!/usr/bin/env bash
# Writes avb-endpointd's recipe for Omarchy's package repository, from the
# PKGBUILD in packaging/arch, as OUT/pkgbuilds/avb-endpointd:
#
#   packaging/omarchy/recipe.sh SHA256 OUT
#
# SHA256 is that of GitHub's source archive of the release's tag. Omarchy
# builds for x86_64 and aarch64 only, and takes no source without its
# checksum.
set -euo pipefail

sum=${1:?usage: recipe.sh SHA256 OUT}
out=${2:?usage: recipe.sh SHA256 OUT}/pkgbuilds/avb-endpointd
here=$(cd "$(dirname "$0")" && pwd)
arch=$here/../arch/avb-endpointd

if ! [[ $sum =~ ^[0-9a-f]{64}$ ]]; then
    echo "recipe.sh: not a SHA-256 checksum: $sum" >&2
    exit 2
fi

mkdir -p "$out/.omarchy"
sed -e "s/^arch=.*/arch=('x86_64' 'aarch64')/" \
    -e "s/^sha256sums=('SKIP')\$/sha256sums=('$sum')/" \
    "$arch/PKGBUILD" >"$out/PKGBUILD"
# A PKGBUILD laid out another way would pass through unchanged.
grep -qxF "arch=('x86_64' 'aarch64')" "$out/PKGBUILD"
grep -qxF "sha256sums=('$sum')" "$out/PKGBUILD"
cp "$arch/avb-endpointd.install" "$out/"
cp "$here/package.json" "$out/.omarchy/"
echo "$out"
