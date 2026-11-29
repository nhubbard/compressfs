#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-only
set -eu

tracefs=/sys/kernel/tracing
if [ "$(id -u)" -ne 0 ] || [ ! -w "$tracefs/kprobe_events" ] ||
   [ ! -d /sys/module/compressfs ]; then
    echo "Run as root with CompressFS loaded and tracefs mounted at $tracefs." >&2
    exit 2
fi

group=compressfs_import_$$
instance=$tracefs/instances/$group
mkdir "$instance"
events=
reader=
cleanup() {
    if [ -n "$reader" ]; then
        kill "$reader" 2>/dev/null || true
        wait "$reader" 2>/dev/null || true
    fi
    printf '0\n' > "$instance/tracing_on"
    rmdir "$instance"
    for event in $events; do
        printf '%s\n' "-:$group/$event" >> "$tracefs/kprobe_events"
    done
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
printf '0\n' > "$instance/tracing_on"

for symbol in cfs_paged_update cfs_indexed_parallel_worker cfs_write_packed \
    cfs_write_segments cfs_publish_indexed_update cfs_recompress_work
do
    printf 'p:%s/%s_enter compressfs:%s\n' "$group" "$symbol" "$symbol" >> "$tracefs/kprobe_events"
    events="$events ${symbol}_enter"
    printf 'r256:%s/%s_exit compressfs:%s\n' "$group" "$symbol" "$symbol" >> "$tracefs/kprobe_events"
    events="$events ${symbol}_exit"
done
printf '1\n' > "$instance/events/$group/enable"
printf '1\n' > "$instance/tracing_on"
echo "CompressFS import trace ready. Stop with Ctrl-C." >&2
cat "$instance/trace_pipe" &
reader=$!
wait "$reader"
