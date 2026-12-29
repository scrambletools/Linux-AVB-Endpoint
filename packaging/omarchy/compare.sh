#!/usr/bin/env bash
set -euo pipefail

ours=${1:?usage: compare.sh RECIPE OMARCHY_PKGS}
theirs=${2:?usage: compare.sh RECIPE OMARCHY_PKGS}/pkgbuilds/avb-endpointd

if [ ! -d "$theirs" ]; then
    echo missing
    exit
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
for side in omarchy release; do
    case $side in
    omarchy) from=$theirs ;;
    release) from=$ours ;;
    esac
    cp -r "$from" "$work/$side"
    sed -i -E '/^(pkgver|pkgrel|sha256sums)=/d' "$work/$side/PKGBUILD"
done
if difference=$(cd "$work" && diff -ruN omarchy release); then
    echo same
else
    echo changed
    echo "$difference"
fi
