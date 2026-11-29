#!/usr/bin/env bash
set -euo pipefail

die() { printf '%s\n' "$*" >&2; exit 1; }

[[ $# -eq 2 && $2 == --overwrite-cfs-target ]] ||
    die "Usage: $0 RAW_PARTITION_BACKUP --overwrite-cfs-target"

target=/dev/disk/by-id/virtio-cfs-target
image=$1
[[ -b $target ]] || die 'The cfs-target virtual disk is missing.'
[[ $(lsblk -dnro SERIAL -- "$target") == cfs-target ]] || die 'Unexpected target serial.'
[[ $(blockdev --getro "$target") == 0 ]] || die 'The target is read-only.'
mounts=$(lsblk -nro MOUNTPOINTS -- "$target")
[[ -z $mounts ]] || die 'The target is mounted or in use as swap.'
[[ -f $image && -r $image ]] || die 'Expected a readable raw partition image.'
[[ $(stat -Lc %s -- "$image") == "$(blockdev --getsize64 "$target")" ]] ||
    die 'The backup length must equal the target partition size.'

dd if="$image" of="$target" bs=16M conv=fsync status=progress
