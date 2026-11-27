#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
set -euo pipefail

if (( EUID != 0 )) || (( $# != 1 )) || [[ ! -b "$1" ]]; then
    printf 'Usage: sudo %s BLOCK_DEVICE\n' "$0" >&2
    exit 2
fi

tracefs=/sys/kernel/tracing
if [[ ! -d "$tracefs/instances" ]]; then
    printf 'Mount tracefs at %s before starting the capture.\n' "$tracefs" >&2
    exit 1
fi

device=$(basename -- "$(readlink -e -- "$1")")
read -r partition_number < "/sys/class/block/$device/dev"
disk_number=$partition_number
if [[ -f "/sys/class/block/$device/partition" ]]; then
    parent=$(dirname -- "$(readlink -e "/sys/class/block/$device")")
    read -r disk_number < "$parent/dev"
fi

# The block tracepoints use the kernel's dev_t encoding.
encode_device() {
    local major minor
    IFS=: read -r major minor <<< "$1"
    printf '%u' "$(( (major << 20) | minor ))"
}
partition_id=$(encode_device "$partition_number")
disk_id=$(encode_device "$disk_number")

instance="$tracefs/instances/compressfs-mount-$$"
mkdir -- "$instance"
trap 'rmdir -- "$instance"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

printf '0\n' > "$instance/tracing_on"
for syscall in fsopen fsconfig fsmount move_mount mount; do
    for direction in enter exit; do
        event="$instance/events/syscalls/sys_${direction}_$syscall"
        if [[ -f "$event/enable" ]]; then
            printf '1\n' > "$event/enable"
        fi
    done
done
for name in block_bio_queue block_bio_complete block_rq_issue block_rq_complete; do
    event="$instance/events/block/$name"
    if [[ -f "$event/enable" ]]; then
        printf 'dev == %s || dev == %s\n' "$partition_id" "$disk_id" > "$event/filter"
        printf '1\n' > "$event/enable"
    fi
done

printf '1\n' > "$instance/tracing_on"
printf 'Trace ready for %s. Run the mount in another terminal. Stop with Ctrl-C.\n' "$device" >&2
cat -- "$instance/trace_pipe"
