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

## Durability and accounting

Run the checks below with device access and mount privileges. Use a fresh
results directory for each run.

```sh
set -e
rustc --edition=2021 -O tests/partition-workload.rs -o "$RESULTS/partition-workload"
target/release/mkfs-compressfs --check "$DEVICE"
target/release/mkfs-compressfs --force "$DEVICE"
mount -t compressfs -o pair_readahead "$DEVICE" "$MOUNT"
target/release/cfsstat --record "$RESULTS/history.sqlite" "$MOUNT"
"$RESULTS/partition-workload" write "$MOUNT/qualification" 4 32 4 24 > "$RESULTS/write.json"
target/release/cfsstat --record "$RESULTS/history.sqlite" "$MOUNT"
umount "$MOUNT"
target/release/fsck-compressfs -n "$DEVICE"
target/release/cfsstat --record-offline-volume "$RESULTS/history.sqlite" "$DEVICE"
target/release/cfsstat --check-space "$RESULTS/history.sqlite" 2 3
target/release/cfsstat --history "$RESULTS/history.sqlite" > "$RESULTS/history.jsonl"
mount -t compressfs -o ro,verify_allocations,pair_readahead "$DEVICE" "$MOUNT"
"$RESULTS/partition-workload" verify "$MOUNT/qualification" 4 32 4 24 > "$RESULTS/verify.json"
umount "$MOUNT"
target/release/fsck-compressfs -n "$DEVICE"
```

The workload leaves about 384 MiB of logical file data. It syncs file
contents and directories and compares each byte against a deterministic
reference after remount. The space check compares the last mounted
sample with the offline sample for the same volume UUID and checkpoint
sequence. It checks allocation, retention, and free-space counters.
Check the two fsck exit statuses and retain any kernel I/O errors or
warnings from the test interval.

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
