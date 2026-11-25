# Physical NVMe qualification

Run `make check-full` and `make check-nvme-qualification` with the
kernel build under test. Record the CompressFS commit, running kernel
release, module vermagic, NVMe namespace and partition identities,
logical sector size, controller model and firmware, mount options,
and workload arguments with the results. Check the intended partition
against the actual partition table before formatting. Keep the work
directory and SQLite database outside the test mount so they remain
available during offline checks.

Use a dedicated, unmounted partition. Creating a partition, formatting
it, and loading the module require the machine operator's authorization.
The commands below assume the operator has already created the partition,
selected its persistent device path as `DEVICE`, made an empty mountpoint
`MOUNT`, and selected a writable results directory `RESULTS`.
Use the module built for the running kernel. See the installation and
signature notes in the [README](../README.md#mount-a-partition).
The formatter checks logical sector compatibility and zeroed checkpoint
slots under an exclusive device claim. Confirm the partition identity
and intended contents separately before formatting.

## Durability and accounting

Run the checks below with device access and mount privileges. Use a fresh
results directory for each run.

```sh
(
set -eu
test -b "$DEVICE"
test "$(lsblk --noheadings --nodeps --output TYPE -- "$DEVICE")" = part
test -d "$MOUNT"
test -d "$RESULTS"
mount_path=$(realpath -e -- "$MOUNT")
results_path=$(realpath -e -- "$RESULTS")
case "$results_path/" in
    "$mount_path/"*) printf '%s\n' 'Results must be outside the test mount.' >&2; exit 1 ;;
esac
test -z "$(find "$mount_path" -mindepth 1 -maxdepth 1 -print -quit)"
test -z "$(find "$results_path" -mindepth 1 -maxdepth 1 -print -quit)"
if mountpoint -q -- "$mount_path"; then
    printf '%s\n' 'Test mountpoint is already in use.' >&2
    exit 1
fi
mounted=0
trap 'if [ "$mounted" = 1 ]; then umount "$mount_path"; fi' EXIT

rustc --edition=2021 -O tests/partition-workload.rs -o "$RESULTS/partition-workload"
target/release/mkfs-compressfs --check "$DEVICE"
target/release/mkfs-compressfs --force "$DEVICE"
mount -t compressfs -o pair_readahead "$DEVICE" "$mount_path"
mounted=1
target/release/cfsstat --record "$RESULTS/history.sqlite" "$mount_path"
"$RESULTS/partition-workload" write "$mount_path/qualification" 4 32 4 24 > "$RESULTS/write.json"
target/release/cfsstat --record "$RESULTS/history.sqlite" "$mount_path"
target/release/cfsstat --delta "$RESULTS/history.sqlite" 1 2 > "$RESULTS/write-io.json"
umount "$mount_path"
mounted=0
target/release/fsck-compressfs -n "$DEVICE" > "$RESULTS/fsck-before-remount.log" 2>&1
target/release/cfsstat --record-offline-volume "$RESULTS/history.sqlite" "$DEVICE"
target/release/cfsstat --check-space "$RESULTS/history.sqlite" 2 3
mount -t compressfs -o ro,verify_allocations,pair_readahead "$DEVICE" "$mount_path"
mounted=1
target/release/cfsstat --record "$RESULTS/history.sqlite" "$mount_path"
target/release/cfsstat --check-space "$RESULTS/history.sqlite" 4 3
"$RESULTS/partition-workload" verify "$mount_path/qualification" 4 32 4 24 > "$RESULTS/verify.json"
target/release/cfsstat --record "$RESULTS/history.sqlite" "$mount_path"
target/release/cfsstat --delta "$RESULTS/history.sqlite" 4 5 > "$RESULTS/verify-io.json"
target/release/cfsstat --history "$RESULTS/history.sqlite" > "$RESULTS/history.jsonl"
umount "$mount_path"
mounted=0
target/release/fsck-compressfs -n "$DEVICE" > "$RESULTS/fsck-after-remount.log" 2>&1
)
```

The workload leaves about 384 MiB of logical file data. It syncs file
contents and directories and compares each byte against a deterministic
reference after remount. The space check compares the last mounted
sample with the offline sample for the same volume UUID and checkpoint
sequence. It checks allocation, retention, and free-space counters.
The two I/O delta files cover the write and post-remount verification
phases independently. Divide `backing_per_user_bps.indexed_write` from
the write delta by 10,000 to report write amplification as a ratio.
Each fsck writes a separate log, and
either failure stops the qualification. Retain any kernel I/O errors
or warnings from the test interval.

## Performance comparison

Run the same workload twice with the NVMe and mount conditions recorded.
For the second CompressFS pass, use `no_pair_readahead`, a fresh scratch
directory, and the same write and verification arguments. Collect
`cfsstat --io` before and after each timed phase. Pairing affects read
submission, so compare post-remount verification separately from the
write phase, which includes immediate read-back and sync calls.

Repeat using an equivalently sized disposable ext4 or XFS partition on
the same model of NVMe controller. Use the same workload executable,
logical sector size, worker count, and remount cadence. Report elapsed
time and operation counts with the JSON read, write, and sync latency
summaries. Keep runs with different device cache settings or background
load separate. Where block traces are available, compare request count,
bytes per request, and hardware queue distribution alongside application
latency.
