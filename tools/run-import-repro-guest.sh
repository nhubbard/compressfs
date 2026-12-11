#!/usr/bin/env bash
set -euo pipefail

die() { printf '%s\n' "$*" >&2; exit 1; }

[[ $# -eq 0 || ( $# -eq 1 && $1 == --overwrite-cfs-target ) ]] ||
    die "Usage: $0 [--overwrite-cfs-target] (optional CFS_READERS, CFS_JOBS, CFS_BUFFER_MIB)"
source=/root/grh-verification/test
target=/mnt/compressfs
importer=/root/compressfs/target/release/compressfs-import

if [[ $# -eq 1 ]]; then
    [[ $EUID -eq 0 ]] || die 'Run the replay as guest root.'
    prepare=$(dirname -- "${BASH_SOURCE[0]}")/prepare-import-repro-guest.sh
    exec 9>/run/cfs-import-replay.lock
    flock -n 9 || die 'A replay is already running.'
    ! mountpoint -q "$target" || die "Unmount $target before replaying the packed baseline."
    bash "$prepare" build
    printf 'Build complete; waiting up to %s seconds for the source mount.\n' "${CFS_SOURCE_TIMEOUT:-1800}"
    deadline=$((SECONDS + ${CFS_SOURCE_TIMEOUT:-1800}))
    until mountpoint -q "$source"; do
        (( SECONDS < deadline )) || die 'Zstdio-Fuse did not mount the source. Check the zstdio window.'
        sleep 1
    done
    printf 'Source mounted; restoring the packed baseline.\n'
    [[ -x $importer ]] || die 'The build did not produce compressfs-import.'
    bash "$prepare" --overwrite-cfs-target
fi

mountpoint -q "$source" || die 'Wait for Zstdio-Fuse to mount the source.'
[[ $(findmnt -n -o FSTYPE --mountpoint "$target") == compressfs ]] ||
    die 'Mount the prepared CompressFS target first.'
[[ -d $target/lean-test ]] || die "The imported baseline must contain $target/lean-test."
[[ -x $importer ]] || die 'Build the CompressFS tools first.'

logs=/var/log/cfs-repro
mkdir -p "$logs" /run/cfs-logs
if mountpoint -q /run/cfs-logs ||
    mount -t 9p -o rw,trans=virtio,version=9p2000.L cfs-logs /run/cfs-logs 2>/dev/null; then
    logs=/run/cfs-logs
fi
if [[ $logs == /run/cfs-logs ]]; then
    cp /root/compressfs/kernel/compressfs.ko "$logs/compressfs.ko"
    cat /sys/module/compressfs/sections/.text > "$logs/compressfs.text-address"
fi
capture=$(mktemp -d "$logs/import.XXXXXXXX")
printf 'Import logs: %s\n' "$capture"

printf -v command '%q ' "$importer" --pre-scan --skip-existing \
    --readers "${CFS_READERS:-64}" --jobs "${CFS_JOBS:-64}" --buffer-mib "${CFS_BUFFER_MIB:-32768}" \
    "$source" "$target/lean-test"
if SHELL=/bin/bash script --quiet --return --flush --command "$command" "$capture/import.log"; then
    status=0
else
    status=$?
fi
printf '%s\n' "$status" > "$capture/exit-status"
journalctl -k -b --no-pager > "$capture/kernel.log" || printf 'Could not export the kernel journal.\n' >&2
printf 'Importer exit status: %s. Logs: %s\n' "$status" "$capture"
exit "$status"
