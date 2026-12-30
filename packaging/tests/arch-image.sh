#!/usr/bin/env bash
# Prints the Docker image of Arch for ARCH, imported first where Arch has none:
#   packaging/tests/arch-image.sh x86_64|aarch64|riscv64
set -euo pipefail

arch=${1:?usage: arch-image.sh ARCH}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

fetch() {
    curl -sSfL --retry 5 --retry-all-errors -o "$1" "$2"
}

case $arch in
x86_64)
    echo archlinux:latest
    exit
    ;;
aarch64)
    platform=linux/arm64
    signer=68B3537F39A313B3E574D06777193F152BDBE6A6
    url=http://os.archlinuxarm.org/os/ArchLinuxARM-aarch64-latest.tar.gz
    fetch "$work/key" "https://keyserver.ubuntu.com/pks/lookup?op=get&options=mr&search=0x$signer"
    fetch "$work/root" "$url"
    fetch "$work/root.sig" "$url.sig"
    mkdir -m 700 "$work/gnupg"
    gpg --homedir "$work/gnupg" --batch --quiet --import "$work/key" >&2
    gpg --homedir "$work/gnupg" --batch --status-fd 1 --verify "$work/root.sig" "$work/root" |
        grep "^\[GNUPG:\] VALIDSIG .*$signer\$" >&2
    ;;
riscv64)
    platform=linux/riscv64
    sum=a2045c8b62232db2f60d8e4db610dbb5d9e12856dab0ba08634ad3d7cb7ad498
    fetch "$work/root" https://riscv.mirror.pkgbuild.com/images/archriscv-2026-08-27.tar.zst
    echo "$sum  $work/root" | sha256sum --check --quiet >&2
    ;;
*)
    echo "arch-image.sh: no Arch for $arch" >&2
    exit 2
    ;;
esac

docker import --platform "$platform" "$work/root" "arch-$arch-root" >&2
# Docker refuses the Landlock that pacman's sandbox needs.
docker build --platform "$platform" --tag "arch-$arch" - >&2 <<END
FROM arch-$arch-root
RUN sed -i -e 's/^CheckSpace/#&/' -e '/^\[options\]/a DisableSandbox' /etc/pacman.conf \\
    && pacman-key --init && pacman-key --populate && pacman -Syu --noconfirm
END
echo "arch-$arch"
