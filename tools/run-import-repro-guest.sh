#!/usr/bin/env bash
set -euo pipefail

die() { printf '%s\n' "$*" >&2; exit 1; }

[[ $# -eq 0 ]] || die "Usage: $0 (optional CFS_READERS, CFS_JOBS, CFS_BUFFER_MIB)"
source=/root/grh-verification/test
target=/mnt/compressfs
importer=/root/compressfs/target/release/compressfs-import

mountpoint -q "$source" || die 'Wait for Zstdio-Fuse to mount the source.'
[[ $(findmnt -n -o FSTYPE --mountpoint "$target") == compressfs ]] ||
    die 'Mount the prepared CompressFS target first.'
[[ -d $target/lean-test ]] || die "The imported baseline must contain $target/lean-test."
[[ -x $importer ]] || die 'Build the CompressFS tools first.'

exec "$importer" --pre-scan --skip-existing \
    --readers "${CFS_READERS:-64}" --jobs "${CFS_JOBS:-64}" --buffer-mib "${CFS_BUFFER_MIB:-32768}" \
    "$source" "$target/lean-test"
