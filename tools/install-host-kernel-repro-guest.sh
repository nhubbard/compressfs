#!/usr/bin/env bash
set -euo pipefail

[[ $EUID -eq 0 && $# -eq 0 ]] || { printf 'Run as guest root with no arguments.\n' >&2; exit 2; }
kit=$(dirname -- "$(realpath -e -- "${BASH_SOURCE[0]}")")
(cd -- "$kit" && sha256sum -c SHA256SUMS)
release=$(<"$kit/release")
[[ $release == *-cachyos ]] || exit 1
bsdtar -tf "$kit/kernel.pkg.tar.zst" "usr/lib/modules/$release/vmlinuz" >/dev/null
bsdtar -tf "$kit/headers.pkg.tar.zst" "usr/lib/modules/$release/build/.config" >/dev/null
bsdtar -xf "$kit/kernel.pkg.tar.zst" -C / "usr/lib/modules/$release"
bsdtar -xf "$kit/headers.pkg.tar.zst" -C / "usr/lib/modules/$release"
rust_packages=("$kit"/rust-*.pkg.tar.zst)
pacman -U --noconfirm --needed "${rust_packages[@]}"
rustc -vV
depmod "$release"
test -r "/usr/lib/modules/$release/vmlinuz"
test -r "/usr/lib/modules/$release/build/.config"
rustc -vV > /var/lib/cfs-repro/rustc.txt
pacman -Q > /var/lib/cfs-repro/packages.txt
printf 'Installed %s modules and headers. Shut down and boot its vmlinuz from the host.\n' "$release"
