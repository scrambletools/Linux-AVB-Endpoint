#!/usr/bin/env bash
set -euo pipefail

recipe=${1:?usage: srcinfo.sh RECIPE}

pacman -Syu --noconfirm --needed base-devel >&2
useradd -m builder
build=$(mktemp -d)
cp "$recipe/PKGBUILD" "$recipe/avb-endpointd.install" "$build/"
chown -R builder "$build"
cd "$build"
runuser -u builder -- makepkg --verifysource --nodeps >&2
runuser -u builder -- makepkg --printsrcinfo >"$recipe/.SRCINFO"
