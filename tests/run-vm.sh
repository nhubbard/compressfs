#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
set -euo pipefail
cd "$(dirname "$0")/.."

: "${KERNEL_IMAGE:?set KERNEL_IMAGE to a bzImage or vmlinuz matching the module}"
: "${LOOP_MODULE:?set LOOP_MODULE to the matching loop.ko (or loop.ko.zst/xz/gz)}"
qemu=${QEMU:-qemu-system-x86_64}
cc=${GUEST_CC:-cc}
log=${VM_LOG:-build/vm.log}
module=${MODULE:-kernel/compressfs.ko}
mkfs=${MKFS:-target/release/mkcompressfs}
mkdir -p "$(dirname "$log")" build
work=$(mktemp -d "$PWD/build/vm.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
mkdir -p "$work/root/"{dev,mnt,fixtures}
"$cc" -static -O2 -Wall -Wextra -Werror tests/guest.c -o "$work/root/init"
cp "$module" "$work/root/compressfs.ko"
case "$LOOP_MODULE" in
  *.zst) zstd -qdc -- "$LOOP_MODULE" > "$work/root/loop.ko" ;;
  *.xz) xz -dc -- "$LOOP_MODULE" > "$work/root/loop.ko" ;;
  *.gz) gzip -dc -- "$LOOP_MODULE" > "$work/root/loop.ko" ;;
  *) cp "$LOOP_MODULE" "$work/root/loop.ko" ;;
esac
python3 tests/fixtures.py "$work/root/fixtures" "$mkfs"
(
  cd "$work/root"
  find . -print0 | cpio --null --quiet -o -H newc | gzip > "$work/initramfs.gz"
)
# The VM receives only this disposable initramfs. It has no network or host drives.
timeout "${VM_TIMEOUT:-180}" "$qemu" \
  -machine "${QEMU_MACHINE:-q35}" -accel "${QEMU_ACCEL:-tcg}" -cpu "${QEMU_CPU:-max}" \
  -m 768M -smp 2 -display none -serial stdio -monitor none -nic none -no-reboot \
  -kernel "$KERNEL_IMAGE" -initrd "$work/initramfs.gz" \
  -append "console=ttyS0 rdinit=/init panic=-1 ${VM_CMDLINE:-}" 2>&1 | tee "$log"
rg -q '^COMPRESSFS_VM_PASS[[:space:]]*$' "$log"
if rg -n 'COMPRESSFS_VM_FAIL|BUG:|Oops:|WARNING:.*(compressfs|cfs_)|Kernel panic' "$log"; then
  exit 1
fi
