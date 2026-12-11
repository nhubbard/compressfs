#!/usr/bin/env bash
set -euo pipefail

die() { printf '%s\n' "$*" >&2; exit 1; }

[[ $EUID -eq 0 && $# -eq 1 ]] || die "Usage as guest root: $0 build|--overwrite-cfs-target"

project=/root/compressfs
target=/dev/disk/by-id/virtio-cfs-target
target_mount=/mnt/compressfs
image=/var/lib/cfs-repro/compressfs-packed.cfs
[[ -r $project/Makefile ]] || die 'Start the guest session to copy in the current CompressFS tree.'

if [[ $1 == build ]]; then
    make -C "$project" -j "${BUILD_JOBS:-$(nproc)}" module KCFLAGS=-g KRUSTFLAGS=-Cdebuginfo=2 CONFIG_DEBUG_INFO_BTF_MODULES=
    make -C "$project" tools 'CARGO=cargo --offline --locked'
    exit
fi

[[ $1 == --overwrite-cfs-target ]] || die "Usage: $0 build|--overwrite-cfs-target"
[[ -b $target && $(lsblk -dnro SERIAL -- "$target") == cfs-target ]] ||
    die 'The designated cfs-target disk is missing.'
[[ $(blockdev --getro "$target") == 0 ]] || die 'The target is read-only.'
[[ $(blockdev --getss "$target") == 512 && $(blockdev --getpbsz "$target") == 512 ]] ||
    die 'Writable packed CompressFS requires 512-byte logical and physical sectors.'
[[ -z $(lsblk -nro MOUNTPOINTS -- "$target") ]] || die 'The target is mounted or in use as swap.'
[[ -r $image ]] || die 'The packed baseline is missing.'
[[ -r $project/kernel/compressfs.ko && -x $project/target/release/mkcompressfs ]] ||
    die "Run $0 build first."
[[ $(modinfo -F vermagic "$project/kernel/compressfs.ko" | cut -d' ' -f1) == "$(uname -r)" ]] ||
    die 'The built module does not match the running kernel.'
mkdir -p "$target_mount"
mountpoint -q "$target_mount" && die "$target_mount is already mounted."
if [[ -d /sys/module/compressfs ]]; then
    rmmod compressfs
fi
read -r -a module_parameters <<< "${CFS_MODULE_PARAMS:-}"
insmod "$project/kernel/compressfs.ko" "${module_parameters[@]}"
"$project/target/release/mkcompressfs" --indexed install-packed "$image" "$target" --force
mount -t compressfs -o "${CFS_MOUNT_OPTIONS:-rw,recompress=60}" "$target" "$target_mount"
printf 'Target mounted at %s. Run run-import-repro-guest in the import window.\n' "$target_mount"
