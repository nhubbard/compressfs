#!/usr/bin/env bash
set -euo pipefail

[[ $# -eq 1 ]] || { printf 'Usage: %s NEW_KIT_DIRECTORY\n' "$0" >&2; exit 2; }
release=$(uname -r)
version=${release%-cachyos}
cache=/var/cache/pacman/pkg
kernel_pkg="$cache/linux-cachyos-$version-x86_64_v4.pkg.tar.zst"
headers_pkg="$cache/linux-cachyos-headers-$version-x86_64_v4.pkg.tar.zst"
[[ $release == *-cachyos && -r $kernel_pkg && -r $headers_pkg ]] || {
    printf 'Matching cached CachyOS packages are required for %s\n' "$release" >&2
    exit 1
}
mkdir -- "$1"
kit=$(realpath -e -- "$1")
cp --reflink=auto -- "$kernel_pkg" "$kit/kernel.pkg.tar.zst"
cp --reflink=auto -- "$headers_pkg" "$kit/headers.pkg.tar.zst"
install -m755 "$(dirname -- "$0")/install-host-kernel-repro-guest.sh" "$kit/install-guest.sh"
printf '%s\n' "$release" > "$kit/release"
for package in rust rust-src; do
    url=$(pacman -Sp "$package" 2>/dev/null | head -n 1)
    [[ $url == https://* ]] || { printf 'No package URL available for %s\n' "$package" >&2; exit 1; }
    curl -fL --retry 3 --silent --show-error -o "$kit/${url##*/}" -- "$url"
    printf 'Downloaded %s\n' "${url##*/}"
done
(cd -- "$kit" && sha256sum kernel.pkg.tar.zst headers.pkg.tar.zst release install-guest.sh rust-*.pkg.tar.zst > SHA256SUMS)
printf 'Kernel kit: %s\n' "$kit"
