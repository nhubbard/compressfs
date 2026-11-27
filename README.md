# CompressFS

CompressFS is a native Linux filesystem prototype. It registers the
`compressfs` VFS type and reads independent Zstandard frames from a block
device. Normal file reads, positioned reads, and read-only mappings see the
uncompressed bytes through the Linux page cache.

The module has been built and tested against CachyOS `7.3.5-2-cachyos` on
x86-64. Format v1 supports a single root directory containing regular files and
empty directories. Its 8 GiB logical image limit is for the prototype.
Formats v2 through v4 support writable mounts. V3 and v4 add nested
directories and native namespace changes. V4 holds up to 131,072 extents
and 256 inode slots, enough for 16 GiB of fully mapped 128 KiB chunks
across the volume. Sparse files can have larger logical sizes.
[V4 capacity and checkpoint geometry](docs/format-v4.md)

The extent limit applies to mapped bytes before compression. The
original 700 GB Lean workload therefore exceeds the capacity of one
v4 volume even if the compressed payloads fit on the backing device.

CompressFS uses the same Linux block interface for loop devices, whole
devices, and partitions. The indexed format supports a multi-file
writable namespace with nested directories. It supports file creation,
buffered writes, truncate, rename with replacement, hard links, unlink,
mkdir, rmdir, and chmod. Indexed directories support sticky and setgid
modes, which require updated kernel and offline tools. Namespace updates
share unchanged inode leaves, directory leaves, and directory branches
across checkpoints. Directory leaf boundaries are preserved so an
insertion near the beginning can reuse the leaves that follow it.
Indexed mounts support `O_TMPFILE` and publication with
`linkat(AT_EMPTY_PATH)`. An unnamed file uses the orphan lifecycle until
it is linked or its last open reference is dropped.
`make vm-nvme-indexed-tmpfile-powercut` checks recovery after an abrupt
stop with a synced unnamed file still open.
The 4 KiB-sector namespace power-cut target,
`make vm-nvme-indexed-namespace-powercut-4kn`, also verifies recovery
after unlink and symlink publication. It runs as part of
`make check-nvme-qualification`.
Writable indexed mounts can opt into cold compression
with `recompress=60`.

## Mount a partition

Use `make install` to install the management tools and the module built
for `KDIR`. Use `install-tools` or `install-module` to install one
component. For package staging, run `make install DESTDIR=/path/to/stage`.
The module uses Kbuild's installation rules and
lands under `lib/modules/<kernel-release>/updates/compressfs`. Staging
skips dependency indexing so the package can be installed alongside the
target kernel's other modules. The installation leaves loading to the
administrator. On the target system, refresh module dependencies with
`depmod -a` if the package manager hasn't done so. A mount naming
`compressfs` can then request the module through the `fs-compressfs`
alias. You can also load it ahead of time with `modprobe compressfs`.
If the target kernel enforces module signatures, use a module signed
with a key it trusts. Kbuild can finish installing an external module
after a signing failure, for example when distribution headers omit the
private key. Check the staged module with `modinfo -F signer MODULE`
before deploying to a kernel that enforces signatures.
Run `make check-install KDIR=...` to check a disposable staged install
under `build/`. It verifies the module's alias and release, checks that
`depmod` and `modprobe` resolve the alias in the staged tree, and exercises
the staged formatter, checker, and accounting collector on an image.
It reports the signer or unsigned status. Set `REQUIRE_MODULE_SIGNATURE=1`
for staged packages that require a signature. The check verifies the
presence of a signature. The target kernel determines whether it trusts
the signing key.

The indexed format is ready for writable experiments on disposable
partitions. The same filesystem driver mounts loop devices and direct
partitions through the kernel block layer. An image file and a loop device
are optional.

Use regular files and directories for these experiments. Indexed volumes
created with `--attribute-format` support `user.*`, `trusted.*`, and
POSIX ACLs. For an empty partition, pass `--force --attribute-format`
to `mkfs.compressfs`. The VM suite verifies that recursive copies and archives
preserve file data, hard links, user attributes, and ACLs. Persistent
security labels and shared writable mappings are pending. Keep the
original data on a mature filesystem while evaluating
CompressFS. Physical-drive qualification and validation at the scale of
the Lean workload are still pending. [Physical NVMe qualification runbook](docs/nvme-qualification.md)

To replace the contents of an unmounted disposable device, add
`--overwrite` to `mkfs.compressfs --force`. The formatter holds an exclusive
writable block-device claim while clearing both checkpoint slots and
creating the new volume. This destroys the old filesystem's initial
metadata. Data and signatures elsewhere on the device may remain.

For an integrity workload on an already mounted disposable volume, point
the following commands at a fresh scratch directory. Run the verification
after unmounting and remounting the volume. Use the same worker, slot, and
round settings in both commands.

```sh
mkdir -p build
rustc --edition=2021 -O tests/partition-workload.rs -o build/partition-workload
build/partition-workload write /mnt/compressfs/qualification
build/partition-workload verify /mnt/compressfs/qualification
```

The workload mixes deterministic compressible and high-entropy data,
randomly overwrites ranges across chunk boundaries, and syncs each round.
It leaves the files available for verification and reports elapsed time,
logical bytes, and separate latency summaries for data reads, data
writes, file syncs, and directory syncs as JSON. The p50 and p99 fields
are upper bounds from fixed-size histograms. Each summary also includes
an exact maximum and the sample count. Run it on an equivalently
configured baseline filesystem for comparison. Defaults retain about 16 MiB. Increase
the optional positional arguments `WORKERS SLOTS ROUNDS FILES_PER_WORKER`
to exercise larger volumes or longer runs. With multiple files per
worker, each worker uses its own directory, syncs a staging file, then
publishes it by rename and syncs the directory. For the disposable NVMe
guest, run
`VM_PARTITION_WORKLOAD=1 make vm-nvme-indexed-mkfs` or use the
`vm-nvme-indexed-mkfs-4kn` target for 4 KiB logical sectors. Both
guest runs use the default workload plus 96 separately published
artifacts on a 64 MiB partition. The guest runs offline fsck before
read-only verification. The host then compares the full MiB on each
side of the partition and checks the extracted partition with fsck.
Set `VM_PARTITION_NAMESPACE=1` alongside `VM_PARTITION_WORKLOAD=1`
to publish and verify another 1,024 empty files across four directories.
For a standalone namespace run, set `SLOTS` to zero.

The formatter accepts `--extended-format` for new indexed volumes.
This selects checkpoint magic `CFSPG003` and requires updated kernel
and offline tools. Formatting imports symbolic links, and writable
mounts support creating them with `ln -s`.
On an unmounted volume, `mkcompressfs --indexed readlink SOURCE INODE`
prints the exact target bytes without a trailing newline. Pass
`--previous` to read from the previous checkpoint.
To convert a healthy original indexed volume, unmount it and run
`mkcompressfs --indexed convert-copy SOURCE OUTPUT`. The checker
verifies the new image before publication. The volume UUID and
checkpoint history are preserved in the copy.

The QEMU `make vm-nvme-indexed-format` test formats an actual NVMe
partition with `--preserve-mtime` and verifies imported file and
directory modification times. It also expands the guest partition
mapping and verifies the available growth. It runs
`mkcompressfs --indexed grow` offline before exercising the expanded
filesystem.
Use `make vm-nvme-indexed-format-4kn` to run the partition suite on an
emulated 4 KiB logical-sector namespace. `make check-full` runs both
logical sector sizes.
It reads compressed data, writes and syncs
a new file, renames it,
changes its permissions, remounts, and checks it offline. The runner also
checks the partition table and a guard after the partition. It then
damages the newest inode root in an extracted copy, repairs from the
preceding checkpoint, and boots the guest again to verify the recovered
file and permissions on the NVMe partition. The guest also repairs the
damaged checkpoint directly on the unmounted partition and verifies
that the checker refuses in-place repair once it is mounted. A freeze
and thaw test checks that a pending rename waits until the writable
partition thaws and can then be synced. The same mount cycles through
read-only and writable modes while an existing reader stays open. This
requires a mount that was initially writable. The guest
runs `cp`, `mv`, `rm`, `tar`, `install`, `ln`, `chmod`, and `touch`.
It checks that `install -m` preserves the data and sets the requested
mode, and that mode and timestamp changes through a hard link affect
the shared inode.
It verifies an open destination stays
readable and writable after replacement by `mv` and checks the extracted file's data,
ownership, and modification time after remount and after both repair
paths. It also checks that sparse `cp` and cross-filesystem `mv` preserve
a file whose logical size exceeds the partition capacity, including after
remount and both repair paths. Indexed volumes
written with timestamps require an updated module
and offline tools.
The suite also checks `copy_file_range` over a compression chunk
boundary, including a cached destination, and `sendfile` to another
filesystem. A deterministic I/O model compares file size, EOF, and
shared read mappings with an in-memory reference after 96 writes,
truncates, and hole punches, including four remounts. Four concurrent
append writers mix `O_APPEND` and `RWF_APPEND` across a chunk boundary.
The same test checks that `RWF_NOAPPEND` honors a positional offset on an
`O_APPEND` descriptor and verifies the result after remount.
The suite checks every record before and after remount. It also verifies
that OFD byte-range locks and flock follow an inode across hard link,
rename, and unlink, and release when the owning descriptor closes. A synthetic
build-artifact test repeatedly writes and syncs
a multi-chunk temporary file, renames it over the published artifact,
and syncs the directory. Open readers verify every byte of the replaced
generation, and a remount verifies every byte of the final generation.
The probe reports logical bytes written and filesystem backing write
bytes and windows. Indexed writes continue
across chunk boundaries within one syscall. Each chunk has its own
checkpoint, so a later error can return
the already committed prefix as a short write.
`make vm-nvme-indexed-write-enospc` verifies that behavior on a full
volume, including the file offset, failed retry, remount, and offline fsck.
Mounted `chmod` updates the inode change time even when the mode
already matches. The offline `mkcompressfs --indexed chmod` maintenance
command edits permissions while preserving the recorded timestamps and
skips checkpoint publication when the permissions already match.
Use `mkcompressfs --indexed stat SOURCE INODE` to inspect the stored
inode type and permissions as an octal mode, numeric ownership, link
count, size, allocated bytes, and nanosecond timestamps. Add
`--previous` to audit the same inode in the retained checkpoint.
`mkcompressfs --indexed ls SOURCE [PARENT_INODE] --previous` lists the
names in that checkpoint. Omit the parent inode to list its root.
Use `mkcompressfs --indexed verify-checkpoint SOURCE [--previous]` to
verify the selected checkpoint's metadata and payloads. Use
`fsck.compressfs -n SOURCE` for the full check, including allocation
conflicts between checkpoints or recovery from a damaged slot.

The partition test uses `modinfo`, `depmod`, and a guest-compatible
`modprobe` to exercise automatic module loading. It requires guest
tracefs block events to verify that readahead merges adjacent payload
reads. It stages the file tools
from the host by default. Set
`GUEST_PARTITION_TOOLS` to a directory containing guest-compatible
binaries when the host tools require CPU features unavailable in QEMU.
If using `GUEST_FSCK_RUNTIME`, include guest-compatible builds of the
tools' shared libraries there too. For example, GNU `install -m` calls
into libacl, which can use unsupported instructions when copied from a
host built for a newer CPU.

To exercise a real Lean compiler on the disposable partition, set
`VM_LEAN_TOOLCHAIN` to a Lean 4.33.1 toolchain directory and run
`make vm-nvme-indexed-format` with `VM_MEMORY_MIB=1536`. Use a
guest-compatible `GUEST_FSCK_RUNTIME` containing the system libraries
used by Lean and the partition tools. The runner stages Lean's own shared
libraries directly from the toolchain. The guest
adds 512 declarations to `tests/lean/Fixture.lean` inside the guest
fixture, then compiles it into `.olean`, `.ilean`, and C files on
CompressFS. The probe compares all three outputs byte for byte with a
separate compile into guest RAM before and after remount. It also checks
that the `.olean` spans compression chunks and occupies fewer disk
blocks than its logical size.
A second module imports the object to check two theorems. The probe
reports compile time, output allocation, and backing writes from two
SQLite samples. It repeats the import after remount and both offline
repair modes. Both repair boots also compare the three output checksums
against the original RAM reference. The probe uses the two checked-in
modules and the disposable VM image.
Set `VM_LEAN_BUILDS` to repeat compilation over the same output paths.
The accounting delta covers the full series and the output sizes describe
the final artifacts. Increase `VM_TIMEOUT` for longer runs.

A three-build run on emulated 4 KiB-sector NVMe produced 676,724 logical
output bytes occupying 90,112 allocated bytes. The module recorded
892,928 backing write bytes across the three builds. The outputs passed
the guest RAM comparison and the remount and repair checks. This
fixture covers two modules and runs independently of the full proof.
On CachyOS 6.18 LTS, the same three-build fixture passed on both emulated
sector sizes, including RAM-reference comparison, remount, and both
repair modes. Both runs reported the same output and allocation sizes.
A rerun with the paired extent reuse in `f0a5603` on CachyOS 7.3.5
confirmed those output and allocation sizes on a 4 KiB-sector guest and
recorded 835,584 backing write bytes across three builds. The outputs
passed the RAM comparison, remount and both repair modes.

For the larger compiler probe, set the same toolchain and runtime paths
and run:

```sh
VM_PARTITION_WORKLOAD=1 VM_LEAN_BUILDS=3 VM_MEMORY_MIB=1536 VM_TIMEOUT=600 make vm-nvme-indexed-mkfs-4kn
```

Use `vm-nvme-indexed-mkfs` for 512-byte sectors. This variant uses the
64 MiB guarded partition and adds 4,096 declarations to the fixture.
It compiles with the earlier mixed and artifact workloads still on disk,
captures the SQLite backing-write delta, and checks all outputs against
the guest RAM reference before and after remount. It also checks the
consumer import on both mounts.
In the CachyOS 7.3.5 rerun, the three expanded builds produced
5,315,789 logical output bytes in 561,152 allocated bytes and recorded
4,370,432 backing write bytes. The RAM comparison and post-remount
import both passed on emulated 4 KiB-sector NVMe.

To format and mount a disposable partition, set
`DEVICE` to an unmounted, dedicated test partition with zeroed checkpoint
slots, `SOURCE` to an existing input directory (empty is fine), and
`MOUNT` to an existing empty mountpoint. Formatting overwrites data on
the selected partition. Run the commands with the necessary privileges.

```sh
target/release/mkcompressfs --indexed format-device "$DEVICE" --force \
  "$(tr -d '-' </proc/sys/kernel/random/uuid)" "$SOURCE"
mount -t compressfs "$DEVICE" "$MOUNT"
umount "$MOUNT"
target/release/fsck-compressfs -n "$DEVICE"
```

### Import from a libzstdio mount

Run `make tools` or `make install-tools` to build `compressfs-import`.
Pass the libzstdio FUSE mount (or a directory within it) and an existing
directory on a writable indexed CompressFS mount. The importer copies
the source directory's contents into the destination.

```sh
target/release/compressfs-import --readers 16 --jobs 2 --buffer-mib 8192 \
  /path/to/zstdio-mount /path/to/compressfs-mount
```

Readers decode ahead through the FUSE mount and queue complete files in
RAM. The default decoded-data budget is 1024 MiB. The queue also has an
8,192-entry limit. Files larger than the budget stream one write batch
at a time. The FUSE daemon, kernel page cache, and streaming buffers use
memory in addition to the read-ahead budget. Destination writers match
the kernel module's indexed write batch, which defaults to 1 MiB. The tool reports
end-to-end logical MiB/s after syncing the destination filesystem.

Use a quiescent source and a destination dedicated to the import. The
tool preserves child directory and file modes and timestamps, and copies
symbolic links with their timestamps. It copies each regular path
independently and uses the destination's ownership and attribute
defaults. Existing destination names cause an error and completed
entries from the current run remain in place.

Use `--skip-existing` to resume into a tree populated by an earlier
import or rsync. The importer descends into existing directories and
skips occupied file and symlink paths before reading their source
contents. It reports the skipped count. A skip checks path existence,
so a partial file already present at its final name is skipped as well.

Add `--pre-scan` to inventory the source and check for existing paths
before creating or writing anything. It prints the number of remaining
paths and logical bytes. During copying, the terminal shows the
percentage, logical bytes remaining, and an ETA based on average
progress since the scan completed. The estimate can shift with the file
mix, and directory metadata and the final sync take additional time.
The inventory holds paths in RAM separately from the decoded-data
budget.

The importer prints each path as it starts writing it. On a terminal,
the status bar stays below the filenames. It shows processed and
discovered paths, the skipped count, and separate logical read and
write rates. The bar shows activity while discovery is ongoing and
completion once the total is known. Use `--quiet` for the final summary
alone.

The indexed write batch is a load-time module parameter. For example,
`modprobe compressfs indexed_write_batch_chunks=32` sets a 4 MiB batch
when the module loads. The parameter accepts 1–64 chunks of 128 KiB
(128 KiB–8 MiB) and defaults to eight chunks. Read the active value from
`/sys/module/compressfs/parameters/indexed_write_batch_chunks`. To change
it on an already loaded module, unmount its volumes and reload the
module. For subsequent loads, the same option can be set in a
`modprobe.d` configuration file.

The indexed validation level is also set at module load. Both levels
reuse the mounted directory walk while the directory root stays unchanged.
The default is `indexed_safety_level=3`.
`indexed_safety_level=2` validates only the changed inode path for
ordinary attribute changes and regular writes that preserve the inode
tree's shape. It reads back new inode pages and checks both retained
checkpoints' allocation claims. A write installs its verified inode and
accounting changes after the checkpoint flush, reusing the existing
mount's unchanged namespace. Namespace updates at level 2 can reuse
decoded leaves from the verified predecessor when their physical address
and key bounds match. New pages still get read and checked, and link and
allocation validation still runs. Level 3 walks every leaf of a changed
tree. Mount and fsck verification walk the on-disk trees. Writable
mount verification, fsck, and checkpoint flush ordering apply at both
levels. The module currently accepts levels 2 and 3. Use
`VM_INDEXED_SAFETY_LEVEL=2 make vm-test` to exercise level 2 in QEMU.

Read-ahead overlaps FUSE decoding with destination I/O. Indexed writes
and namespace updates still serialize checkpoint publication, so the
rate depends on checkpoint latency, file sizes, and source decode speed
as well as drive bandwidth.

Writable paged and indexed mounts automatically verify allocation ownership.
Use `-o ro,verify_allocations` to request the same allocation walk on a
read-only mount.

Run `mkfs.compressfs --check "$DEVICE"` to verify the exclusive device
claim, device write policy, blank checkpoint slots, and capacity without
writing to the device.
The check needs the same access as formatting and releases its claim on
exit. Formatting checks eligibility again.

For an empty extended-format volume, install the tools and run
`mkfs.compressfs --force "$DEVICE"`. The helper generates a random
UUID and requires an unmounted block device with zeroed checkpoint slots.
Use `mkfs.compressfs --force --uuid UUID "$DEVICE"` to supply a nonzero
UUID in hyphenated or 32-digit hexadecimal form.
`mkfs -t compressfs --force "$DEVICE"` dispatches to the same helper.
`make vm-nvme-indexed-mkfs` tests formatting on emulated NVMe,
including refusal to reformat a mounted or already initialized volume.
The guest also verifies that a namespace marked read-only can be checked
with fsck and mounted read-only, while writable mounting and in-place
repair are refused.
Use `make vm-nvme-indexed-mkfs-4kn` for the same test with 4 KiB logical
sectors. `make check-full` runs both.

An `/etc/fstab` entry can identify a partition by its partition-table
ID. Obtain it with `lsblk -no PARTUUID "$DEVICE"`, create the mountpoint,
and substitute the ID and mountpoint in this example.

```fstab
PARTUUID=53c0f501-01 /srv/compressfs compressfs defaults 0 2
```

The last field includes the volume in util-linux `fsck -A`, which
dispatches to the installed `fsck.compressfs` helper. Boot-time dispatch
depends on the init system.
Use the explicit filesystem type and the partition ID with stock
util-linux. The tested libblkid (2.42.4) has no CompressFS superblock
probe for resolving the filesystem's own `UUID=` or detecting its type.
The NVMe partition suite uses the same fstab entry for an offline
`fsck -A` and `mount -T`, with both the default writable mode and an
explicit read-only override. It checks the mounted device,
its compressed contents, and refusal of the offline check while mounted.

## Build an image

Install a userspace Rust toolchain, Cargo, and the libzstd and SQLite development files.
The Makefile defaults build and test scratch files to `build/scratch`.
VMs use a separate disposable workspace under `build/` that the runner
removes after each run. The VM runner also honors `CARGO_TARGET_DIR`
when it stages the userspace tools.
Inputs must be regular files and should stay stable while the image is built.
The builder checks each input's identity, size, and modification and
change timestamps before and after reading it. The indexed formatter also
checks source directories for changes before publishing and requires the
image destination to be outside the source tree. Pass `--preserve-mtime`
after the source directory to retain file and directory modification
times when formatting an indexed image or block device. The default
initializes timestamps to the Unix epoch.

```sh
make tools
mkdir -p build
printf 'hello from CompressFS\n' > build/example.txt
target/release/mkcompressfs build/example.cfs \
  --file example.txt build/example.txt --dir empty-dir
make test
```

The tool sorts entries by raw name bytes and uses Zstd level 10. Run it with the
same libzstd version and inputs for byte-identical output. The destination must
be new. The tool stages the image in a private directory beside the destination
and publishes it atomically using Linux `renameat2(RENAME_NOREPLACE)`. An
abrupt process kill can leave the private staging directory.

For direct block-device provisioning, run
`mkcompressfs --v4 format-device DEVICE --force UUID [NAME ...]`.
It uses the device's full capacity, takes an exclusive claim, and requires
both checkpoint slots to be zeroed. Use a dedicated, unmounted device. `UUID` is a nonzero 32-digit
hexadecimal value. The v2 and v3 selectors also support `format-device`.
For v2 through v4, both image and device formatting read back the
initial checkpoint and confirm the alternate slot is empty before
reporting success.

Use `mkcompressfs --indexed inspect DEVICE_OR_IMAGE` to report checkpoint,
namespace, compression, and free-space totals for an unmounted indexed
volume. Append `--require-healthy` to make inspection fail if the
checkpoint set is degraded. Inspection checks metadata. Use
`fsck.compressfs -n` to verify payloads.
If the indexed checkpoint set fails verification and a complete
checkpoint survives, the checker reports the sequence that repair can
use. A verified survivor after checkpoint-slot I/O failure also returns
status 4 and identifies the unreadable slot. Both repair modes
read back and verify the resulting checkpoint pair and payloads before
reporting success. Copy repair completes this check before making the
output image visible.

Use `mkcompressfs --v4 inspect DEVICE_OR_IMAGE` on a detached volume to
read its UUID, checkpoint sequence, committed and backing sizes, and
compression accounting. Free and retained-only bytes are reported when
the checkpoint set is complete. The `free_data_ranges` and
`largest_free_data_range_bytes` fields describe contiguous free space
after excluding allocations pinned by either checkpoint. The `checkpoint_degraded` field
is 1 for a degraded set and 0 for a valid pair or a fresh volume with
an empty alternate slot.
For indexed volumes, `mkcompressfs --indexed inspect DEVICE_OR_IMAGE`
reports `indexed_format=classic` or `indexed_format=extended`. Extended
volumes support symbolic links. Mounted root reports and offline volume
samples record the same distinction as `indexed_extended` (0 or 1).
The `growable_bytes` field matches the mounted report and is zero when
the backing size is unaligned or already fully incorporated. Degraded
paged and indexed volumes report zero until checkpoint repair.
The `raw_extents` and `zstd_extents` fields count extents in the
selected checkpoint.
Use `extent_limit` and `free_extent_slots` to check whether the
committed extent table can grow. A volume can exhaust its extent table
while still having free payload blocks.
The command checks metadata. Use `fsck.compressfs -n` to verify payloads.

After enlarging the backing storage, use `mkcompressfs --v4 grow DEVICE`
while unmounted to publish the added capacity. Use the image's version
selector. [Offline growth and compatibility](docs/format-v2.md#grow-a-detached-volume)

`mkcompressfs --indexed reclaim DEVICE` and `mkcompressfs --v4 reclaim DEVICE`
release allocations held solely by the
older checkpoint while the volume is unmounted. Use `trim-image IMAGE` on
a detached regular image to punch holes in its free data ranges, or
`trim-device DEVICE --force` to discard free ranges on an unmounted
block device. On supported writable mounts, including indexed volumes on a
discard-capable device, `fstrim MOUNT` discards free ranges while readers
continue.
[Offline reclaim](docs/format-v2.md#release-older-checkpoint-allocations) ·
[Trim detached images](docs/format-v2.md#reclaim-host-space-from-a-detached-image)

The [offline checkpointed image tool](docs/format-v2.md) supports
transactional raw writes, truncate, recovery, verification, and manual Zstd
recompression.
It requires userspace Rust 1.89 or newer for file locking. Each write on
a checkpointed mount can commit up to eight chunks together. Synchronous
commits are the default. A writable mount can opt into deferred commits with
`writeback` or background compression with
`recompress=60`. On an existing writable mount with recompression enabled,
`mount -o remount,recompress=120 MOUNT` changes the cold delay.
On a writable mount, a positive delay enables or resumes the worker and
`recompress=0` pauses it. Edit images with the
offline tool while unmounted.

An originally writable mount can switch to read-only and resume writes
with a later read-write remount. The read-only transition drains pending
writeback and suspends maintenance. A mount opened read-only needs a
fresh mount to acquire writable device access.

If deferred checkpoint publication fails, sync calls report an I/O
error and the mount stops accepting writes. Unmount discards the
uncommitted overlay and logs the checkpoint error and stage. The next
mount selects a checkpoint from the device.

## Build the module and run the VM tests

Point Kbuild at the prepared build tree for the guest kernel. Use the same
`rustc` build that produced its Rust metadata and the LLVM toolchain appropriate
for that kernel. The guest also needs initramfs support, a serial console,
devtmpfs, loop support as a module, in-kernel Zstd decompression, and permission
to load the test module. The runner uses QEMU, a C compiler with a static
x86-64 userspace runtime compatible with the guest CPU, Python 3.9+, cpio, gzip,
ripgrep, and the decompressor for the supplied loop module.

```sh
make module KDIR=/path/to/matching/build KERNEL_RUSTC=/path/to/rustc

KERNEL_IMAGE=/path/to/vmlinuz \
LOOP_MODULE=/path/to/loop.ko.zst \
make check KDIR=/path/to/matching/build KERNEL_RUSTC=/path/to/rustc
```

`make check` runs the Rust tests and the `vm-test` target. The VM target
builds the module and image tool, generates disposable images, boots QEMU
with a temporary initramfs, and loads and mounts inside that guest. It defaults to software
emulation and removes its staging directory under `build/` when it exits.
`build/vm.log` records the result. Override `QEMU` or `GUEST_CC` with an
executable path if your environment needs a wrapper. Use `VM_LOG` to choose a log
path. A successful run reports `COMPRESSFS_VM_PASS`. The runner fails if QEMU
exits with an error, times out, or shuts down without that marker.

The optional `make vm-powercut` target uses the same kernel and toolchain
settings and requires built-in virtio PCI and block drivers. The guest
writes, recompresses, and syncs a disposable v2 image. The runner kills QEMU
before unmount, then verifies the recovered bytes with the offline tool.
The `make vm-writeback-fault` target uses QEMU blkdebug to inject a checkpoint
write error. It verifies guest error reporting and opens the durable image
with the offline tool. See `build/vm-powercut.log`,
`build/vm-writeback-fault.log`, and [native v2 write behavior](docs/format-v2.md).

`make vm-flush-fault` fails the flush before the checkpoint write and
verifies that the previous checkpoint remains active on disk.
`make vm-final-flush-fault` fails the flush after the checkpoint write.
Both verify that `syncfs`, `fsync`, and filesystem freeze report `EIO`
and that the running mount stops publishing checkpoints. After a final flush error, offline recovery can find either
complete checkpoint depending on what reached storage. QEMU process
termination leaves the host page cache intact.
`make vm-sync-final-flush-fault` exercises an `O_SYNC` write on a writeback mount and checks
that the failed operation leaves the old size, bytes, and file offset
visible on the running mount.

The optional `make vm-io-trace` target needs built-in virtio block and guest
tracefs block events. It uses `block_rq_issue` to count requests for one
cold 128 KiB extent. `make vm-read-fault` injects a block read error inside
that extent and checks that the next extent remains readable. Both use
disposable guest image files. Set `GUEST_FSCK=1` to verify salvage of
readable data after the injected payload error.
`make vm-checkpoint-read-fault` fails the newest metadata-bank read and
verifies that a read-only mount can still recover data from the older
checkpoint. Set `GUEST_FSCK=1` to also verify copy-only recovery from
the faulted device with the guest checker.

The optional `make vm-write-io-trace` target counts requests for a raw
256 KiB write across two chunks and checks the flushes around checkpoint
publication.
`make vm-payload-write-fault` injects a write error inside the batched
payload and verifies offline recovery of the preceding checkpoint.
`make vm-punch-fault` fails checkpoint publication during a cross-chunk
hole punch. It checks that guest reads and sparse seeks still see the old
mappings, then stops the guest and verifies the original file and image
offline. `make vm-reclaim-fault` fails the metadata-bank write during
recompression reclamation. It checks that the mounted volume retains the
previous checkpoint and its allocation pins, then verifies both durable
checkpoints and the original file after an abrupt guest stop.
`make vm-orphan-recovery-fault` fails the checkpoint write when a writable
mount tries to finish orphan cleanup. It checks that mount returns `EIO`,
a read-only mount keeps the old allocation pinned, and both checkpoints
still verify offline.

The optional `make vm-nvme` target runs read, write, abrupt-exit, and
failure probes for both checkpoint flushes against a QEMU NVMe namespace
backed by a disposable image. The final-flush probe covers deferred and
`O_SYNC` writes. The suite also runs the deferred final-flush case with
a v4 checkpoint containing 4,097 extents. After a flush fault, a fresh guest mounts the image
and verifies the checkpoint and file contents selected offline, then
appends and syncs new data to verify that writes can resume. The target
requires a guest with tracefs block events and an NVMe PCI driver.
For a modular guest, set `NVME_MODULES` to colon-separated paths to
matching modules in dependency order. For the tested CachyOS guest
the order is `nvme-auth`, `nvme-keyring`, `nvme-core`, then `nvme`.
The runner accepts compressed module files. A guest with built-in
NVMe needs no `NVME_MODULES` setting.
`make vm-nvme-concurrent` uses the same setup to compare one reader with four
readers sampling separate Zstd chunks. It verifies the contents and prints
elapsed time, p50 and p99 read latency, device bytes read, Zstd decode time,
and lock wait totals. After warming the serial pass, it samples the same
resident pages with ordinary buffered reads and `RWF_NOWAIT`, and checks
that neither pass submits backing reads.
`make vm-nvme-concurrent-rw` runs the same read workload on a writable
checkpointed image, then repeats the four-reader pass with two writers on
separate files. It tests synchronous writes and deferred writes with `fsync`,
then remounts the image to verify both files.
Set `VM_CONCURRENT_RW_FORMAT=indexed` to run the mixed synchronous pass
on the indexed format. The runner also verifies both retained checkpoints
offline after the guest exits.
Set `VM_READ_WORKSPACES=1` (or another supported count) on either
concurrency target to measure a specific workspace count. Each pass
reports the count observed on the mount.
Set `VM_VCPUS=4` to run the four-reader probe on four guest CPUs. The
runner defaults to two vCPUs and NVMe modes require at least two.
Run `make vm-nvme-wide` to sample
larger Zstd extents. Each cold pass verifies at least 16 MiB of
backing reads for 1 MiB returned to the readers. The wide probe requires
tracefs block request issue and completion events and the NVMe command
setup event. It reconciles traced sectors with device statistics,
verifies that concurrent reads overlap, and reports read commands per
NVMe submission queue. This target defaults to four guest CPUs and
compares sequential reads with folio order limits 0, 1, and 2, with
paired readahead enabled and disabled. The guest
clears its backing-device cache before each sequential pass.
When the guest allocates large folios in the order-two comparison,
the probe checks that every paired pass issues fewer requests than
the unpaired passes.
Set `VM_NVME_CACHE=none` on a read-only NVMe concurrency probe to
bypass the host page cache for QEMU's backing image. The default is
`writeback`.

`make vm-nvme-trim` runs offline discard on an emulated NVMe namespace.
It verifies that mounted devices are refused, both checkpoints survive,
and QEMU releases allocation in the disposable backing file. It also
needs guest-compatible userspace tools and a backing filesystem that
supports hole punching. `make vm-nvme-fitrim` verifies the same backing
space recovery through the mounted filesystem’s `FITRIM` ioctl. It also
measures `write` plus `fsync` without and then with concurrent discard,
and verifies the final write after remount. Both passes report median
and maximum latency. `make vm-nvme-fitrim-4kn` runs the fixed-table
and paged variants on 4 KiB logical sectors. Both are in `make check-full`.
The indexed partition suites also race FITRIM against synced overwrites,
check both checkpoints offline, and verify the final bytes after remount.
`make vm-nvme-indexed-trim-fault` injects a discard failure on each
logical sector size, then verifies that a new write can publish and
survive remount. Both runs are part of `make check-full`. [QEMU block fault options](https://raw.githubusercontent.com/qemu/qemu/master/qapi/block-core.json)

Run `make vm-nvme-indexed-scale` for the separate 700 GB logical
compression test. It needs about 21 GiB of workspace storage and a
2 GiB guest by default. [Scale test details](docs/roadmap.md)

Run `make check-nvme-qualification` for the guarded partition workload
with 1,024 additional files on both logical sector sizes, the indexed
`syncfs`, freeze, and synchronized FIEMAP abrupt-stop cases, sustained overwrites near full
capacity on both sector sizes, and the 700 GB compressed fixture.
Use QEMU 11.1 or later for the injected flush-delay cases. The partition
portion also accepts the optional Lean toolchain settings above.
Set `VM_LOG_PREFIX` to keep the guest logs under a common prefix.

Run `make check-full` with the same kernel settings to run the complete
guest regression matrix. It includes the block-device tools, injected
read and write failures, abrupt shutdown recovery, and virtio and NVMe
I/O probes. It runs mixed readers and writers on both v2 and indexed
NVMe volumes and injects flush failures into indexed overwrites.
It also mounts a v4 checkpoint at the 131,072-extent limit
and verifies reads, extent-table exhaustion, and an overwrite that
persists across remount. It needs GNU Make 4.4 or later and guest support for loop,
virtio block, NVMe, and block and NVMe tracepoints. It enables the guest fsck
checks on the read-fault images and uses separate logs under `build/`.
Supply the guest's `LOOP_MODULE` and, if NVMe is modular, `NVME_MODULES`.
If you set `GUEST_FSCK_RUNTIME`, include the runtime for the partition
tools too. The runner stages every resolved shared library from that
directory, including dependencies of `mount`, `fsck`, and `modprobe`.
The paged NVMe tests cover direct formatting, recovery of a synced write
after an abrupt stop, cold recompression, online and offline discard,
offline reclaim, and growth followed by a verified remount.
The indexed NVMe format tests exercise cold recompression across
read-only and read-write remounts. They verify that maintenance pauses
while read-only and resumes afterward without changing file contents
or inode timestamps.
`make vm-nvme-indexed-powercut` checks the indexed cold-write lifecycle.
It cuts power after an `O_DSYNC` write returns, before any separate
sync or close, then checks the raw checkpoint and later recompression.
Both the indexed and paged raw-write power-cut tests accept
`VM_NVME_LOGICAL_SECTOR=4096`.
It abruptly stops QEMU after a raw write is synced, checks the bytes
offline, then boots a fresh guest to recompress the recovered chunk.
The runner compares the full chunk again and checks both checkpoints.
`make vm-nvme-indexed-punch-powercut` stops the guest after syncing an
unaligned hole punch. It verifies both checkpoints offline and compares
each generation with its expected bytes.
`make vm-nvme-indexed-punch-flush-fault` injects errors before and
after the checkpoint slot write, checks the old live view, then
verifies the durable generation offline.
`make vm-nvme-indexed-write-flush-fault` repeats those checks for an
ordinary indexed overwrite at both logical sector sizes. A first-flush
failure leaves the committed generation healthy. After a final-flush
failure the guest checks file and directory fsync, syncfs, freeze,
and rejection of both data writes and namespace changes.
A fresh guest mounts each recovered image and compares the selected
checkpoint and every file byte against the offline result. It then
mounts writable, syncs a new generation, and checks it offline again.
`make vm-indexed-checkpoint-read-fault` injects an I/O failure into each
checkpoint header in turn. It verifies the degraded read-only mount,
then mounts an offline repair copy and checks the restored checkpoint
pair, file contents, and permissions.

The mount option `read_workspaces=N` sets the decode workspace count.
Use a power of two from 1 to 32. The default is 4 and a fresh mount is
required to change it. Each workspace allocates about 257 KiB of
scratch space on first use and allocates its Zstd workspace only
when it needs to decode a compressed frame.

`max_folio_order=N` caps page-cache folio size at `2^N` base pages.
The default is 2. Use 0 to compare against base-page-only caching.
The option requires a fresh mount and is reported by `cfsstat --io`.
Use `pair_readahead` on paged or indexed mounts to group physically
adjacent backing extents on writable and read-only volumes. Remount
with `pair_readahead` or `no_pair_readahead` to change the policy
without dropping the page cache. Mountinfo reports the selected policy. Formats v1
through v4 support the option on read-only mounts. Standard VFS
readahead is enabled by default. Each readahead window can submit one
pair, including after an earlier hole or nonadjacent extent.

## Compression accounting

On verified paged and indexed mounts, `FS_IOC_FSGETXATTR` reports the
number of mapped file extents in `fsx_nextents`. Both raw and compressed
extents count, and holes do not. `FIEMAP` reports logical mappings on
all format families and marks compressed extents as encoded. Fixed-table
mounts report pending ranges with unknown physical addresses until
publication. `FIEMAP_FLAG_SYNC` drains deferred writes before reporting
physical mappings and returns an error if publication failed.
Full-file count-only requests on verified mounts use the cached totals
without reading extent-tree pages.

Run `cfsstat /path/to/mount` for volume totals or
`cfsstat /path/to/mount/file` for one file. The tool is built by
`make tools` and installed by `make install-tools`. Applications can
read the same versioned report from the `system.compressfs.stats`
extended attribute. Reports describe the committed image, so they
remain available after remount. [Accounting fields](docs/architecture.md#compression-accounting)

Run `cfsstat --summary PATH` for JSON with payload and allocation
savings. Both compare against mapped bytes, so sparse holes count
toward neither figure. Allocation savings include payload block
rounding and exclude filesystem metadata. Savings can be negative
when stored or allocated bytes exceed visible mapped bytes. A hundred
basis points equal one percentage point. Rates are omitted when no
bytes are mapped. New SQLite samples include these calculations when
the module supplies the necessary counters.

Run `cfsstat --io /path/to/mount` for mount-lifetime I/O and compression
counters. [Counter definitions](docs/architecture.md#mount-lifetime-performance-counters)
Both attributes are discoverable through `listxattr(2)` at the mount
root. Regular files list their compression accounting attribute.
Volume and file accounting reports share the I/O report's mount ID,
so applications can correlate the reports without collecting I/O counters.
For an unmounted indexed volume, run
`mkcompressfs --indexed inspect-file SOURCE INODE` with the inode number
from `stat -c %i` or the mounted accounting report. The command verifies
the checkpoint layout and reports the file's logical, mapped, stored,
and allocated bytes, along with its raw and Zstd extent counts. Add
`--previous` to inspect those totals in the retained generation. Use
`fsck.compressfs -n SOURCE` to verify payload contents.

Run `cfsstat --record history.sqlite /path/to/mount` to persist both
reports in SQLite. Use `cfsstat --record-series history.sqlite MOUNT-ROOT
COUNT INTERVAL-MS` for a finite series. The first sample is immediate,
and the interval starts after each saved sample. The collector opens the
mount for each capture and releases its descriptor before saving the
sample. A series requires a module that reports the mount identifier.
If the path is unmounted or refers to a different mount at the next
capture, that capture fails and the earlier rows remain available. Use
`cfsstat --record-file history.sqlite PATH` to save a regular file’s
compression accounting. File samples carry
`file_path_hex` and an empty `io` object in the history export.
`cfsstat --record-inventory history.sqlite MOUNT-ROOT` records linked
regular files on a mounted indexed volume in one transaction. It keeps
one observed path per inode, skips symlinks and nested mounts, and
requires procfs to reopen verified descriptors. If the checkpoint
changes during collection, it returns a retryable error before writing
any rows.
Use `cfsstat --record-offline-file history.sqlite SOURCE INODE` to
append a file sample from an unmounted indexed volume to the same
database. Add `--previous` to record the retained generation. Offline
samples carry `source_path_hex`, an `offline` marker,
and the checkpoint sequence and inode number. Use
`cfsstat --record-offline-volume history.sqlite SOURCE` to capture
volume totals from an unmounted indexed filesystem. Offline samples
include compression savings from metadata and an empty I/O report.
Use `cfsstat --check-space DATABASE MOUNTED-ID OFFLINE-ID` to verify
that two healthy indexed volume samples describe the same checkpoint
and agree on allocations, retained space, and free space. The totals
must also reconcile with the filesystem capacity.
The mounted sample can come from a writable or an allocation-verified
read-only mount, and either sample can be recorded first.
`cfsstat --record-offline-inventory history.sqlite SOURCE` verifies the
indexed layout once and records one sample per linked regular inode in
a single SQLite transaction. Hard links share a sample. The inventory
includes empty files and uses the same volume UUID, checkpoint sequence,
and capture time for every row. Live and offline samples from
checkpointed formats also report whether the selected checkpoint set
is degraded. The mounted indexed volume report includes
`checkpoint_fallback_error`, the positive errno for a rejected peer
checkpoint, or zero when no fallback was needed. Publication
errors are tracked separately in `checkpoint_error`.
The userspace build of `cfsstat` links against SQLite.
Volume recording checks that the allocation and I/O reports refer to
the same committed checkpoint. It retries up to eight times when
publication races collection. I/O counters continue to change within
a checkpoint as requests complete.
Collectors sharing a database wait up to five seconds for SQLite locks
before returning an error.
Run `cfsstat --history history.sqlite` after unmount to export samples as
newline-delimited JSON in insertion order. The output preserves mount path
bytes in `mount_path_hex`. To resume an export, pass
`--after-id ID` after the database path, using the last exported row's
`id` for that database.
Add `--limit COUNT` to export at most that many rows per invocation.
Add `--volume UUID` to export volume samples for one checkpointed
filesystem across remounts and mount paths, including offline volume
samples. Both UUID filters accept
hyphenated and 32-digit hexadecimal forms.
Add `--file UUID:INODE` to select live and offline samples for one
indexed file regardless of the recorded path. Use the volume UUID from
`mkcompressfs --indexed inspect SOURCE` and the decimal
inode number from the file accounting report. Treat cloned volumes
with the same UUID as one identity when using this filter.
The next sample recorded in an older database creates the history
indexes in the same transaction. Read-only exports also work before
those indexes exist.
The export uses decimal strings for timestamps and
counters to retain their full precision. New samples
from checkpointed volumes include the persistent volume UUID as the two
decimal strings `volume_uuid_hi` and `volume_uuid_lo` in `space_json`. Use both
to identify a volume across mount paths. Compute counter deltas only
between samples that share both `mount_id_hi` and `mount_id_lo` in
`io_json`.

`cfsstat --delta DATABASE FROM-ID TO-ID` compares two volume samples
from the same mount and emits their I/O and compression counter
increments as decimal strings in JSON. It also reports signed changes
in logical, mapped, stored, and allocated bytes, with retained and orphan
allocations reported separately. Available space is also tracked in
`space_delta` when both samples carry those fields. It skips workspace sizes and
other non-counters, and rejects samples from different mounts or an
interval in which a counter decreased. It also rejects pairs recorded out
of capture order or with a decreasing checkpoint sequence. When both samples provide the
necessary counters, `backing_per_user_bps` reports the ratio of backing
bytes to returned read bytes or committed indexed write bytes.
A value of 10,000 is one backing byte per user byte. Ratios are omitted
when the user-byte increment is zero.
`mean_operation_ns` divides the cumulative time increase by the operation
count increase for timed stages such as backing read windows, discard,
encode, decode, and checkpoint validation. Fields require both counters and a
nonzero operation count.

## Offline filesystem checks

`mkcompressfs --indexed read SOURCE INODE OFFSET LENGTH` streams an
unmounted file range to standard output. A failed read can leave a
partial stream. Check the exit status before using redirected output.
Payload errors identify the checkpoint sequence, inode, chunk, and
physical byte offset. Use `--output FILE` to preserve holes in a new
sparse file. The tool syncs and publishes the destination only after
the range succeeds, and refuses to replace an existing path. Combine
it with `--previous` to recover from the older checkpoint.
Paged volumes support the same sparse output with
`mkcompressfs --paged read SOURCE NAME OFFSET LENGTH --output FILE`.
On paged volumes, both `read` and `read-chunk` accept `--previous`.
If a paged checkpoint slot or the requested range's extent metadata is
unreadable or invalid, the default offline read can use the surviving
checkpoint and reports its sequence on stderr. Range reads check metadata
before streaming any data and fail on payload errors. On paged and
indexed volumes, `read-chunk` can recover from a damaged payload by
verifying that chunk in the older checkpoint before writing it to
standard output.
`--previous` requires a separately readable older checkpoint.

`make tools` builds `target/release/fsck-compressfs`. The
`make install-tools` target installs it as `fsck.compressfs` and
supports staging with `DESTDIR`. Run the checker on a detached regular
image or an unmounted block device. Use `-n` for a read-only check, or
`--repair-copy OUTPUT SOURCE`
to restore redundancy from a verified surviving checkpoint on v2 through v4,
paged, or indexed volumes.
When `-n` verifies a surviving paged checkpoint after a slot read error,
it reports the surviving sequence and unreadable slot and returns status 8.
`--repair-in-place SOURCE` rebuilds redundancy directly on an unmounted
block device or detached image. It supports v2 through v4, paged, and
indexed volumes. Paged in-place repair requires both checkpoint slots
to be readable and refuses a checksum-valid checkpoint whose recorded
capacity exceeds the backing device. Copy repair can use a surviving
checkpoint when its peer returns a read error. When retained
generations conflict over block ownership, in-place repair preserves the
source. Copy repair can recover the newest fully verified generation to
a separate image when the checkpoint headers agree on the volume.

On indexed volumes, allocation verification checks checkpoint metadata
and block ownership. File payloads are checked when read. An unreadable
index can force a read-only mount to select the older checkpoint, and a
writable mount rejects that fallback. An unreadable payload can instead
return `EIO` from file reads while the active checkpoint remains selected.
Unmount and run `fsck.compressfs -n` to verify both retained generations
and identify a surviving sequence. Repair from the older checkpoint can
discard changes made since that sequence.

If verified replacement data is already available, a full-extent
overwrite can replace the unreadable payload. A hole punch covering
the extent can discard it and preserve the file size. Partial updates
that need to preserve unreadable bytes return `EIO`. The older checkpoint
can still reference the damaged extent after a successful update.
Offline repair can restore redundancy from the new verified generation.
Use a separate destination with copy repair when preserving the source
matters. The `vm-indexed-checkpoint-read-fault` target tests all of
these paths on disposable devices.

`--salvage-copy OUTPUT SOURCE` can preserve readable data and replace
damaged regular-file extents with holes in a new image. On paged and
indexed volumes, it selects a structurally readable checkpoint and
preserves regular-file sizes and names. A damaged symbolic link is removed along
with every name that refers to its inode. The checker verifies both
output checkpoints before publishing the copy. The source is read-only.
Unrecoverable namespace corruption still requires separate recovery.
`make vm-nvme-indexed-salvage` damages a regular-file chunk and a
symbolic link, verifies the copy, and mounts it on an emulated NVMe
device. The guest also runs fsck against the damaged NVMe source,
checks that a mounted source is refused, and forces the detached-source
copy to run out of space. It checks that the destination directory is
empty after failure, expands it, and mounts the successful retry on a
loop device. The runner checks the source
checksum after salvage. The probe checks the removed aliases, preserved symlink, and zero-filled
hole, then writes through the preserved link and verifies the bytes
after remount and offline fsck. Use `make vm-nvme-indexed-salvage-4kn`
for the 4 KiB logical-sector case. Both targets require the matching
`LOOP_MODULE` and run under `make check-full`.
[Recovery behavior and exit statuses](docs/format-v2.md#offline-checking-and-checkpoint-recovery)

The system checker can dispatch through `fsck -t compressfs -a -f SOURCE`
after installation. Automatic and preen checks (`-a` and `-p`) verify
the volume read-only. Force (`-f`) is accepted because every check
already verifies the payloads. Force can be bundled with a check mode,
for example `-af`. Repair is an explicit operation.

`make vm-fsck-block` exercises formatting, mounting, writing, offline
checking and repair inside a disposable guest. It also checks that the
formatter and checker refuse mounted devices. The guest must support
the userspace tools and their libraries. Set `GUEST_FSCK_RUNTIME` to a directory
with compatible copies of the ELF interpreter and libraries when the
host libraries require CPU features unavailable in the guest.

[V1 on-disk format](docs/format-v1.md) · [V3 namespace](docs/format-v3.md) · [V4 geometry](docs/format-v4.md) · [Architecture and verified environment](docs/architecture.md) · [Writable design](docs/writable-design.md) · [I/O roadmap](docs/roadmap.md) · [GPL-2.0-only](LICENSE)
