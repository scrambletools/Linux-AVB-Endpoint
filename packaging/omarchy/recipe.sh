#!/usr/bin/env bash
set -euo pipefail

usage="usage: recipe.sh SOURCE SHA256 OUT"
source=${1:?$usage}
sum=${2:?$usage}
out=${3:?$usage}/pkgbuilds/avb-endpointd
here=$(cd "$(dirname "$0")" && pwd)
arch=$source/packaging/arch/avb-endpointd

if ! [[ $sum =~ ^[0-9a-f]{64}$ ]]; then
    echo "recipe.sh: not a SHA-256 checksum: $sum" >&2
    exit 2
fi

mkdir -p "$out/.omarchy"
sed -e "s/^arch=.*/arch=('x86_64' 'aarch64')/" \
    -e "s/^sha256sums=('SKIP')\$/sha256sums=('$sum')/" \
    "$arch/PKGBUILD" >"$out/PKGBUILD"
grep -qxF "arch=('x86_64' 'aarch64')" "$out/PKGBUILD"
grep -qxF "sha256sums=('$sum')" "$out/PKGBUILD"
cp "$arch/avb-endpointd.install" "$out/"
cp "$here/package.json" "$out/.omarchy/"
echo "$out"
