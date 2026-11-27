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
signature notes in the [operator guide](usage.md#mount-a-partition).
The formatter checks logical sector compatibility and zeroed checkpoint
slots under an exclusive device claim. Confirm the partition identity
and intended contents separately before formatting.
The emulated NVMe partition test uses the same attribute-enabled format
and checks that a binary extended attribute survives a read-only remount
on both 512-byte and 4 KiB logical sectors.

## Initial format

If the dedicated partition is blank, run these commands with device
access after confirming its identity and that it is unmounted. This
creates an indexed volume with extended attribute support. An existing
CompressFS test volume can start at the durability checks if its root
has no `qualification` directory.

```sh
target/release/mkfs-compressfs --check "$DEVICE" &&
    target/release/mkfs-compressfs --force --attribute-format "$DEVICE"
```

If the preflight reports nonzero checkpoint slots, confirm that the
unmounted partition is disposable before using the explicit overwrite flag.
The formatter clears both slots under the same device claim it uses to
create the new filesystem.

```sh
target/release/mkfs-compressfs --force --overwrite --attribute-format "$DEVICE"
```

## Durability and accounting

Run the checks below with device access and mount privileges. Use a fresh
results directory for each run.

```sh
(
set -eu
test -b "$DEVICE"
DEVICE=$(realpath -e -- "$DEVICE")
test "$(lsblk --noheadings --nodeps --output TYPE -- "$DEVICE")" = part
device_number=$(lsblk --raw --noheadings --nodeps --output MAJ:MIN -- "$DEVICE")
partition_stat="/sys/dev/block/$device_number/stat"
test -r "$partition_stat"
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

{
    git rev-parse HEAD
    git status --porcelain
    release=$(uname -r)
    printf '%s\n' "$release"
    module=$(modinfo -k "$release" -n compressfs)
    sha256sum -- "$module"
    vermagic=$(modinfo -F vermagic "$module")
    printf '%s\n' "$vermagic"
    if [ "${vermagic%% *}" != "$release" ]; then
        printf 'Module vermagic does not match running kernel %s\n' "$release" >&2
        exit 1
    fi
    signer=$(modinfo -F signer "$module")
    printf 'Module signer: %s\n' "${signer:-unsigned}"
    printf '%s\n' 'write mount: pair_readahead' 'verify mount: ro,verify_allocations,pair_readahead' 'workload arguments: 4 32 4 24'
    parent=$(lsblk --noheadings --nodeps --output PKNAME -- "$DEVICE")
    test -n "$parent"
    lsblk --json --nodeps --output PATH,MODEL,SERIAL,REV,TRAN -- "/dev/$parent"
    lsblk --json --output NAME,PATH,TYPE,MAJ:MIN,PKNAME,PARTUUID,LOG-SEC,PHY-SEC,SIZE,MODEL,SERIAL,REV,TRAN -- "$(realpath -e -- "$DEVICE")"
} > "$results_path/environment.log" 2>&1
RESULTS=$results_path

TMPDIR="$RESULTS" rustc --edition=2021 -O tests/partition-workload.rs -o "$RESULTS/partition-workload"
target/release/fsck-compressfs -n "$DEVICE" > "$RESULTS/fsck-before-write.log" 2>&1
mount -t compressfs -o pair_readahead "$DEVICE" "$mount_path"
mounted=1
test ! -e "$mount_path/qualification"
test ! -L "$mount_path/qualification"
target/release/cfsstat --record "$RESULTS/history.sqlite" "$mount_path"
cat "$partition_stat" > "$RESULTS/write-block-before.stat"
"$RESULTS/partition-workload" write "$mount_path/qualification" 4 32 4 24 > "$RESULTS/write.json"
cat "$partition_stat" > "$RESULTS/write-block-after.stat"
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
cat "$partition_stat" > "$RESULTS/verify-block-before.stat"
"$RESULTS/partition-workload" verify "$mount_path/qualification" 4 32 4 24 > "$RESULTS/verify.json"
cat "$partition_stat" > "$RESULTS/verify-block-after.stat"
target/release/cfsstat --record "$RESULTS/history.sqlite" "$mount_path"
target/release/cfsstat --delta "$RESULTS/history.sqlite" 4 5 > "$RESULTS/verify-io.json"
python3 - "$RESULTS" <<'PYTHON'
import json
import sys
from pathlib import Path

results = Path(sys.argv[1])

def block_stat(phase, when):
    fields = (results / f"{phase}-block-{when}.stat").read_text().split()
    if len(fields) < 11:
        raise SystemExit(f"{phase}: incomplete partition block statistics")
    return list(map(int, fields))

for phase in ("write", "verify"):
    before, after = block_stat(phase, "before"), block_stat(phase, "after")
    block = {}
    for direction, index in (("read", 0), ("write", 4)):
        requests, merges, sectors = (
            after[field] - before[field] for field in range(index, index + 3)
        )
        if min(requests, merges, sectors) < 0:
            raise SystemExit(f"{phase}: partition block counters went backwards")
        block[f"{direction}_requests"] = requests
        block[f"{direction}_merges"] = merges
        block[f"{direction}_bytes"] = sectors * 512
    (results / f"{phase}-block.json").write_text(json.dumps(block) + "\n")
    workload = json.loads((results / f"{phase}.json").read_text())
    metrics = json.loads((results / f"{phase}-io.json").read_text())["io_delta"]
    for counter, field in (
        ("read_iter_bytes", "logical_read_bytes"),
        ("indexed_write_committed_bytes", "logical_written_bytes"),
    ):
        actual = int(metrics[counter])
        expected = workload[field]
        if actual != expected:
            raise SystemExit(f"{phase}: {counter}={actual}, expected {expected}")
    if phase == "verify" and int(metrics["write_bytes"]) != 0:
        raise SystemExit("verify: read-only verification issued backing writes")
    if phase == "verify" and (block["write_requests"] or block["write_bytes"]):
        raise SystemExit("verify: block layer recorded writes to the read-only partition")
PYTHON
target/release/cfsstat --history "$RESULTS/history.sqlite" > "$RESULTS/history.jsonl"
umount "$mount_path"
mounted=0
target/release/fsck-compressfs -n "$DEVICE" > "$RESULTS/fsck-after-remount.log" 2>&1
)
```

The workload leaves about 384 MiB of logical file data. It syncs file
contents and directories and compares each byte against a deterministic
reference after remount. It also checks entry types and directory counts
to detect missing or unexpected names, including leftover staging files.
The space check compares the last mounted
sample with the offline sample for the same volume UUID and checkpoint
sequence. It checks allocation, retention, and free-space counters.
The two I/O delta files cover the write and post-remount verification
phases independently. The run checks that both deltas reconcile with the
workload counts and that read-only verification issued no backing writes.
Divide `backing_per_user_bps.indexed_write` from
the write delta by 10,000 to report write amplification as a ratio.
The `*-block.json` reports capture completed partition requests, merges, and
transferred bytes during the workload commands. Linux reports these sector
counters in 512-byte units on both 512-byte and 4 KiB devices. The read-only
pass checks for zero completed partition writes. Compare block bytes with
the filesystem counters to see the effects of buffer-cache hits, alignment,
and readahead. The partition counters include other I/O to the test
partition and do not measure controller-internal traffic.
[Linux block statistics](https://docs.kernel.org/block/stat.html)

Each fsck writes a separate log, and
any failure stops the qualification. The environment log captures the
installed module path, SHA-256, vermagic, signer, and partition details.
A kernel release mismatch stops the run before mounting. The log also
includes controller identifying fields from the parent device.
Record the loaded module build if it
differs from the installed one. Retain any kernel I/O errors
or warnings from the test interval.

## Discard qualification

Run this after the durability checks on the same disposable partition.
Use a controller and namespace with discard enabled. This phase uses a
separate SQLite database so the sample IDs start at one. It verifies the
workload again after discard and runs offline fsck. It also compares
completed partition discard bytes in `trim-block.json` with filesystem
discard bytes in `trim-io.json`. Request counts may differ because the
block layer can split or merge discard ranges.

```sh
(
set -eu
mount_path=$(realpath -e -- "$MOUNT")
results_path=$(realpath -e -- "$RESULTS")
test ! -e "$results_path/trim.sqlite"
device_number=$(lsblk --raw --noheadings --nodeps --output MAJ:MIN -- "$DEVICE")
partition_stat="/sys/dev/block/$device_number/stat"
test -r "$partition_stat"
mount -t compressfs -o verify_allocations "$DEVICE" "$mount_path"
trap 'umount "$mount_path"' EXIT
target/release/cfsstat --record "$results_path/trim.sqlite" "$mount_path"
cat "$partition_stat" > "$results_path/trim-block-before.stat"
fstrim --verbose "$mount_path" > "$results_path/fstrim.log"
cat "$partition_stat" > "$results_path/trim-block-after.stat"
target/release/cfsstat --record "$results_path/trim.sqlite" "$mount_path"
target/release/cfsstat --delta "$results_path/trim.sqlite" 1 2 > "$results_path/trim-io.json"
python3 - "$results_path" <<'PYTHON'
import json
import sys
from pathlib import Path

results = Path(sys.argv[1])
delta = json.loads((results / "trim-io.json").read_text())
metrics = delta["io_delta"]
count = int(metrics["discard_calls"])
if count == 0 or int(metrics["discard_bytes"]) == 0:
    raise SystemExit("discard: no free space was discarded")
if int(metrics["discard_errors"]) or int(metrics["write_bytes"]):
    raise SystemExit("discard: operation failed or issued filesystem writes")
if int(delta["mean_operation_ns"]["discard"]) != int(metrics["discard_ns"]) // count:
    raise SystemExit("discard: reported mean does not match the counters")

def read_stat(when):
    fields = (results / f"trim-block-{when}.stat").read_text().split()
    if len(fields) < 14:
        raise SystemExit("discard: incomplete partition block statistics")
    return list(map(int, fields))

before, after = read_stat("before"), read_stat("after")
block = {
    "write_requests": after[4] - before[4],
    "write_bytes": (after[6] - before[6]) * 512,
    "discard_requests": after[11] - before[11],
    "discard_bytes": (after[13] - before[13]) * 512,
}
(results / "trim-block.json").write_text(json.dumps(block) + "\n")
if block["write_requests"] or block["write_bytes"]:
    raise SystemExit("discard: partition write counters changed during fstrim")
if block["discard_requests"] <= 0 or block["discard_bytes"] != int(metrics["discard_bytes"]):
    raise SystemExit("discard: partition block statistics disagree with filesystem discard bytes")
PYTHON
umount "$mount_path"
trap - EXIT
target/release/fsck-compressfs -n "$DEVICE" > "$results_path/fsck-after-trim.log" 2>&1
mount -t compressfs -o ro,verify_allocations "$DEVICE" "$mount_path"
trap 'umount "$mount_path"' EXIT
"$results_path/partition-workload" verify "$mount_path/qualification" 4 32 4 24 > "$results_path/verify-after-trim.json"
)
```

## Performance comparison

Reuse the verified files for the paired and unpaired read comparison.
Unmount between passes and mount the same volume read-only with
`verify_allocations`, changing only `pair_readahead` to
`no_pair_readahead` for the unpaired pass. Run the same
`partition-workload verify` command against the existing scratch
directory after each mount. Repeat in reverse order and record device
cache conditions for each pass. Collect
`cfsstat --io` before and after each timed phase. Pairing affects read
submission, so compare post-remount verification separately from the
write phase, which includes immediate read-back and sync calls.
The workload reports `logical_read_bytes` and `logical_written_bytes`
for each phase, including the overwrites and immediate read-backs in the
write phase. Divide the relevant byte count by `elapsed_seconds` for
end-to-end workload throughput. Compare the logical byte counts with
backing I/O deltas to distinguish filesystem traffic from application work.

Repeat using an equivalently sized disposable ext4 or XFS partition on
the same model of NVMe controller. Use the same workload executable,
logical sector size, worker count, and remount cadence. Report elapsed
time and operation counts with the JSON read, write, and sync latency
summaries. Keep runs with different device cache settings or background
load separate. Where block traces are available, compare request count,
bytes per request, and hardware queue distribution alongside application
latency.
