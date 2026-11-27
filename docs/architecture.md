# CompressFS architecture

## Exact build environment

The running kernel reported `7.3.5-2-cachyos` (x86-64). Its installed
`/lib/modules/$(uname -r)/build` was absent. Installed build trees for
`7.3.6-1-cachyos` and `6.18.65-1-cachyos-lts` were available. The package
cache held both signed `7.3.5-2` archives, so the matching kernel image,
headers, and loop module were extracted into the workspace. The headers
include `Module.symvers`, a BTF-bearing `vmlinux`, and generated Rust
metadata and proc macros. The packages omit the C and Rust implementation
sources used to generate that metadata. Relevant source files were checked
against the matching CachyOS tag. [CachyOS kernel source](https://github.com/CachyOS/linux/tree/cachyos-7.3.5-2)

| Item | Observed |
|---|---|
| Kernel config | `CONFIG_MODULES=y`, `CONFIG_MODULE_UNLOAD=y`, `CONFIG_RUST=y`, `CONFIG_BLOCK=y`, `CONFIG_BLK_DEV_LOOP=m`, `CONFIG_ZSTD_DECOMPRESS=y` |
| Module ABI | `CONFIG_MODVERSIONS` disabled, signature enforcement disabled for the guest, Clang ThinLTO enabled |
| Compiler | Kernel metadata requires Arch Rust 1.100.0 (`0ef1bc386`), LLVM and Clang 23.1.5, bindgen 0.73.2 |
| Local default Rust | 1.97.0-nightly, LLVM 22.1.4. Used for the userspace tool and tests |
| Guest | Matching CachyOS image, QEMU 11.1.3 under TCG, two virtual CPUs, 768 MiB, portable static musl init |
| Host privileges | No host module loading, loop setup, mounting, system installs, or boot changes |

The module at `ee2e79a` also builds against the installed
`7.3.6-1-cachyos` headers with the same Rust and Clang toolchain. The
matching kernel and NVMe drivers passed the two partition qualification
workloads under QEMU with 512-byte and 4 KiB logical sectors.
The rerun with the module at `88f8fb5` passed both workloads and the
staged installation and alias checks. The staged package was unsigned.
With the attribute changes through `ea09e84`, the installed 7.3.6
kernel passed the 4 KiB-sector NVMe attribute tools suite and both
attribute power-cut probes. The staged installation check also passed
with an attribute-capable image, both checkpoint generations, and an
offline SQLite sample. The module remained unsigned because the
distribution headers did not include the signing key.

The VM runner checks input readability and compares a recognizable x86
bzImage release with module vermagic before generating fixtures.
A mismatched release aborts even for a test that would otherwise create
the 21 GiB scale image. QEMU still validates images whose release the
host utilities cannot identify.

The build selects a compatibility path for 6.18 headers. It adapts the
block plug and directory headers, `ilookup5_nowait`, mmap descriptor
flags, and the VFS `create` callback. Rust uses checked errno conversion
for errno constants absent from the 6.18 API, including `ENODATA`
for missing xattrs. The C build checks those
numeric values against the target headers.

For `6.18.65-1-cachyos-lts`, pass `LLVM=` to `make module` and use the
matching GCC 16.2.1 and Arch Rust 1.100.0 toolchain. For its NVMe guest,
stage `hkdf.ko` in `NVME_MODULES` before `nvme-auth.ko`. Incremental
insertion into the batch reservations removed an objtool fall-through
warning observed with the earlier Rust sort specialization.
The integrated build passed the loop and block-device smoke suite and
indexed NVMe partition qualification on both 512-byte and 4 KiB sectors.
At `3ccf5c7`, all nine NVMe qualification scenarios passed on LTS,
including delayed sync and freeze recovery, near-full overwrites, and
the 700 GB logical compressed fixture. Offline fsck verified both
retained checkpoints after the scale run.
The rerun at `117c20d` passed `vm-nvme-indexed-format-4kn` and all
six `vm-nvme-indexed-sync-lifecycle` cases. The 4 KiB readahead trace
confirmed three read windows with pairing and four without it. The
lifecycle cases recovered committed data after abrupt shutdown
following `syncfs`, freeze, and synchronized FIEMAP on both sector sizes.
At `6630e0b`, the expanded LTS `check-nvme-qualification` completed
with 17 guest pass markers. This includes the 4 KiB unlink, unnamed file,
and symlink power-cut probes. Each sector size completed three 256 MiB
write passes with a 1 MiB fsync cadence, and offline reads verified all
256 MiB from each retained checkpoint. The 700 GB logical fixture
passed remount and post-run fsck verified 5,340,587 unique payloads in
9.582 seconds on the host fixture.
The full LTS regression matrix also passed after correcting the wide
readahead test to allow equal command counts across its paired and
unpaired passes. The indexed partition test still requires coalescing
of adjacent payload reads.
The attribute suite also passed on LTS with 4 KiB-sector emulated NVMe,
including formatting, GNU copy and archive metadata preservation,
SQLite accounting, and offline fsck. The ACL recovery target passed both
injected flush failures and an abrupt stop after chmod and fsync.
The 6.18 ACL serializer uses a caller-allocated buffer. The newer kernel
API allocates the buffer itself.

The matching signed Arch compiler and signed QEMU packages were unpacked
locally. `/dev/kvm` was absent, so the VM used TCG. The host's static C
runtime emitted AVX-512 instructions in guest userspace and faulted at boot
under TCG. The standalone init linked against the generic Arch musl package
worked. Compiler, guest kernel, and VM dependencies used here are under
ignored `build/deps/`. [Rust for Linux build guidance](https://docs.kernel.org/rust/quick-start.html)

The strict staged install check passed on 7.3.5 with a disposable RSA
key and certificate in a workspace copy of the matching headers. Kbuild
signed and compressed the module, and the check reported the expected
signer. The unsigned package failed strict mode. These checks cover
package contents. Key enrollment and module loading are deployment steps.

For this machine, the local workspace command is:

```sh
deps="$PWD/build/deps"
release="$deps/kernel/usr/lib/modules/7.3.5-2-cachyos"
KERNEL_IMAGE="$release/vmlinuz" LOOP_MODULE="$deps/kernel/loop.ko" \
QEMU="$deps/qemu/qemu" GUEST_CC="$deps/guest/cc" \
make check KDIR="$release/build" KERNEL_RUSTC="$deps/tools/rustc"
```

With the matching NVMe modules and generic guest libraries already
extracted into the workspace, the complete local regression matrix is:

```sh
deps="$PWD/build/deps"
release="$deps/kernel/usr/lib/modules/7.3.5-2-cachyos"
nvme="$deps/nvme"
mkdir -p build/scratch
TMPDIR="$PWD/build/scratch" \
KERNEL_IMAGE="$release/vmlinuz" LOOP_MODULE="$deps/kernel/loop.ko" \
QEMU="$deps/qemu/qemu" GUEST_CC="$deps/guest/cc" \
GUEST_FSCK_RUNTIME="$deps/partition-runtime" \
GUEST_PARTITION_TOOLS="$deps/partition-tools/usr/bin" \
NVME_MODULES="$nvme/common/nvme-auth.ko.zst:$nvme/common/nvme-keyring.ko.zst:$nvme/host/nvme-core.ko.zst:$nvme/host/nvme.ko.zst" \
make check-full KDIR="$release/build" KERNEL_RUSTC="$deps/tools/rustc"
```

The CachyOS 7.3.5 run based on `c143fab` completed successfully with
75 guest pass markers. It included the writable and read-only splice
changes, paired readahead, and SQLite discard timing. The later
checkpoint compatibility changes were separately checked with the
block-device suite and the 4 KiB namespace power-cut target.

The complete matrix and the NVMe attribute qualification use the
partition runtime and guest-compatible tools. The attribute suite
stages GNU `cp` and tar alongside the SQLite collector.

```sh
deps="$PWD/build/deps"
release=/usr/lib/modules/6.18.65-1-cachyos-lts
nvme="$release/kernel/drivers/nvme"
hkdf=$(find "$release/kernel" -name 'hkdf.ko.zst' -print -quit)
test -f "$hkdf" && mkdir -p "$PWD/build/scratch" && \
TMPDIR="$PWD/build/scratch" KERNEL_IMAGE="$release/vmlinuz" \
QEMU="$deps/qemu/qemu" GUEST_CC="$deps/guest/cc" \
GUEST_FSCK_RUNTIME="$deps/partition-runtime" \
GUEST_PARTITION_TOOLS="$deps/partition-tools/usr/bin" \
NVME_MODULES="$hkdf:$nvme/common/nvme-keyring.ko.zst:$nvme/common/nvme-auth.ko.zst:$nvme/host/nvme-core.ko.zst:$nvme/host/nvme.ko.zst" \
VM_LOG_PREFIX=build/lts-nvme-qualification \
make LLVM= check-nvme-qualification KDIR="$release/build" KERNEL_RUSTC="$deps/tools/rustc"
```

To recover the kernel files from the local cache, extract the
`linux-cachyos-headers-7.3.5-2-x86_64_v4.pkg.tar.zst` archive and the
`usr/lib/modules/7.3.5-2-cachyos/vmlinuz` and
`usr/lib/modules/7.3.5-2-cachyos/kernel/drivers/block/loop.ko.zst` members
of the same-release kernel package. `tests/run-vm.sh` accepts the compressed
loop module directly. For an extracted Arch compiler, wrap `usr/bin/rustc`
with its extracted `usr/lib` on `LD_LIBRARY_PATH`. A baseline static compiler
such as a generic `musl-gcc` can serve as `GUEST_CC` on other hosts.

## Available interfaces

The source and generated metadata for this kernel establish the boundary
between Rust filesystem policy and C integration.

| Area | Exact build evidence | Integration used |
|---|---|---|
| Module lifetime | Kbuild `.rs` rule and Rust `kernel::Module` | Rust `module!` owns registration and unload |
| Mount and inode | `kernel::fs` exposes `File`, `LocalFile`, and `Kiocb`. Generated metadata has raw `file_system_type` and registration symbols. C headers and exports provide `get_tree_bdev`, `kill_block_super`, `iget_locked`, and VFS operation tables | C provides typed callbacks, constructs VFS objects, and calls Rust for metadata |
| Page cache | C `include/linux/fs.h`, `pagemap.h`, and `highmem.h` provide `address_space_operations::read_folio`, folio operations, and page copy helpers. Available Rust APIs have no filesystem-facing locked-folio callback contract | C completes folios, Rust resolves and decodes their backing chunk |
| Block I/O | `kernel::block::mq` exposes driver-side requests, tag sets, and disk registration. Generated metadata includes raw `submit_bio`. `sb_bread` is an inline buffer-head helper over exported functions | C uses buffer heads and batches up to 64 aligned backing blocks per submission |
| Zstd | The local `include/linux/zstd.h` and `Module.symvers` expose kernel Zstd operations. The kernel crate has no slice-based Zstd wrapper here | CompressFS validates frame envelopes in Rust and calls the kernel codec through a small C adapter |

The May 2024 VFS RFC demonstrated Rust ext2, tarfs, and PuzzleFS drivers,
including an interface for block-device-backed filesystems. Those examples
show where mount, inode, and cache wrappers could live. The exact CachyOS
Rust filesystem module exposes the interfaces listed above. PuzzleFS is a
container-image filesystem with a different metadata and storage model.
[The VFS RFC and prototypes](https://lkml.iu.edu/2405.1/06041.html) · [PuzzleFS source](https://github.com/project-machine/puzzlefs)

## Mount and read path

1. The Rust module registers the filesystem via C. VFS opens the source block
   device through `get_tree_bdev`. V1 requires a read-only mount. V2
   keeps the initial backing device access mode for the lifetime of its
   superblock. A mount opened writable can pause in read-only mode and
   resume writes after a clean transition.
2. The shim reads a fixed header, Rust verifies it and bounds the metadata
   allocation, and the complete immutable metadata is read and validated
   before root creation. The maximum allocation for metadata is 1,933,376
   bytes. Rust provides byte-ordered lookup, inode numbers, compressed block
   counts, and the index-based directory iterator.
3. Generic file reads and mappings use the Linux page cache. VFS supplies
   locked folios to `readahead` and uses `read_folio` for demand fallback.
   Rust maps a logical span of at most one chunk and verifies its stored
   checksum. The block adapter reads from the mounted device, including
   a file-backed loop device.
4. Rust invokes the bounded Zstd adapter on a miss in the selected workspace’s
   decoded chunk cache. Its mutex protects the scratch buffers and cache until
   C has copied the requested bytes into the folio. C zeroes the EOF tail,
   marks successful folios uptodate, and unlocks on either outcome.
5. Unmount shuts down VFS inodes and mappings through `kill_block_super`
   before freeing metadata, workspace, and scratch. The exact C implementation
   also runs the kill callback after a failed superblock fill.

The 128 KiB logical chunk decodes up to 32 4 KiB pages with a single frame
decode and keeps the scratch allocation and random-read amplification bounded.
By default each mount reserves four read workspace slots and selects one by inode number
and logical chunk index. Folding higher chunk bits into the index spreads
a four-chunk stride across the four workspaces. Each workspace has a mutex and caches one decoded
chunk. Scratch buffers are allocated the first time a slot is used.
The Zstd workspace is allocated only when a valid compressed frame
needs the kernel decoder. Raw extents and simple Zstd frames use no
Zstd workspace. A failed initialization
releases partial allocations and lets the next read retry. Different
workspaces can decode at the same time. Initially read-only
mounts have immutable metadata. On mounts opened writable, the reader
acquires the workspace mutex and initializes the slot before taking the
shared snapshot lock. It holds both locks through the folio copy, pinning
metadata, referenced blocks, and any pending write payload. The
cache keys decoded data by physical offset and immutable extent ID. Raw
extents are read and checksum-verified directly in the decoded buffer,
so they need no scratch-to-scratch copy. Metadata
commits and visible-prefix changes can reuse a cached allocation. A reused
physical offset receives a new extent ID.
A failed backing read or decode invalidates the decoded cache even
when the prior extent's generation was zero.
Writers prepare and install snapshots under the exclusive lock and use
separate scratch buffers. Namespace lookup and enumeration, sparse seeks,
file and filesystem statistics acquire the snapshot lock in shared mode.
Indexed file and directory fsync use the inode lock and check the
mapping error and mount-wide error latch. Data writes and namespace
changes publish synchronously under their respective inode locks.
Readahead holds the selected lock for one logical chunk at a time, resolves
the span once, and copies into each requested folio in order. It uses the
pending write overlay when applicable. A failed prefetch leaves its folio
non-uptodate for demand retry. If a snapshot or decode workspace is busy,
readahead leaves the folio for demand read and increments
`readahead_lock_skips`. Block I/O and decoding are synchronous in
this callback. This is a correctness baseline for later I/O batching. [VFS folio contracts](https://docs.kernel.org/filesystems/vfs.html)

With `pair_readahead`, a request that crosses a chunk boundary can
submit a physically adjacent pair under a block plug. Writable paged
and indexed mounts wait for the backing buffers while the snapshot
still protects their extents from reuse. On checkpointed volumes,
both logical chunks must have extents and their allocated ranges
must be adjacent. `readahead_pairs` counts pairs that staged at least
one buffer batch. `readahead_pair_bytes` sums the portion of each
candidate range covered by staged batches, including checkpointed
alignment gaps and any bytes already cached. Use block tracepoints to
measure actual device requests.
`readahead_pair_ns` measures time spent preparing and submitting the
block reads after extent lookup. The normal read path still checks
each payload CRC and decodes each compressed frame independently.

On read-only and writable mounts, the VFS can allocate aligned folios up
to four base pages, capped by the compression chunk size. The
`large_read_folios` counter counts successful fills above the base page
size. Overwrites and hole punches invalidate overlapping folios under
the mapping's invalidate lock. Truncate invalidates the mapping.
The immutable mount option `max_folio_order` accepts 0 through 2 and
sets the upper bound requested from the VFS. It is a configuration
gauge in the I/O report. Actual fills depend on VFS allocation.

The shared wire-format CRC-32 implementation uses eight lookup tables
to process eight bytes per iteration. It preserves the IEEE polynomial
and the existing on-disk checksums. The kernel module uses the shared
Rust implementation for metadata and calls the exported Linux
`crc32_le` routine for data payloads. This lets the kernel select its
architecture-specific implementation. The Rust wrapper borrows a
byte slice and applies the format's initial seed and final complement.
Userspace uses the shared Rust implementation for both paths.

Buffered `RWF_NOWAIT` reads serve resident pages and return `EAGAIN`
when no data can be returned without I/O or waiting for the inode lock.
A cache miss in this mode does not initiate readahead.

## Backing block I/O submission

The C adapter pins up to 64 buffer heads for a byte range, submits missing
blocks with `bh_read_batch()` under a block plug, and waits for each
completion before copying. Short first and last blocks use only the
requested bytes. A full packed frame, including Zstd framing overhead
and an unaligned start, fits within one window. Failed batches return `EIO` after releasing every pinned
buffer. Reads retain the block device's buffer cache, including coherence
with copy-on-write writes. Submission is batched and consumption remains
synchronous. [Linux buffer-head implementation](https://github.com/torvalds/linux/blob/master/fs/buffer.c)

The `vm-io-trace` target measures block requests with
`block:block_rq_issue` on a disposable virtio drive. The tested guest
issued one 128 KiB request for a cold raw extent. The previous module
(`5c929f3`) issued 32 requests of 4 KiB each in the same probe. These counts
describe requests in the QEMU guest. The companion `vm-read-fault` target
injects a real block read error into the batched request
and verifies that a different extent remains readable.
[Linux blk-mq](https://docs.kernel.org/block/blk-mq.html)

Aligned writes stage up to 64 buffer heads in the same cache. One plugged
window can submit blocks from several payloads without copying the payload
buffers into a combined allocation. All completions are checked before
returning to Rust. Payload and metadata writes complete before
the first device flush. The checkpoint write follows that flush, and a
second device flush makes checkpoint publication durable.

The `vm-write-io-trace` probe observed one 256 KiB payload write request
on QEMU virtio and NVMe. Commit `6db74c9` issued two 128 KiB requests
for the same write on QEMU NVMe. The trace checks the flush on each side of the
checkpoint write. `vm-payload-write-fault` injects an error within the
merged request, checks that the guest reports the writeback error, then
cuts VM power and verifies the previous checkpoint offline.

## Compression accounting

Indexed volume reports include `inodes` and `orphan_inodes`, matching
the offline inspector. The inode total includes the root and unlinked
inodes awaiting retirement. An unlinked file remains in both counts
until its inode is reclaimed after the final reference closes. With
allocation verification, `orphan_allocated_bytes` reports the payload
blocks charged to those inodes in the current checkpoint. Allocations
held solely by an older checkpoint count separately under
`retained_only_bytes`. The offline inspector verifies and reports the
orphan allocation total, and `cfsstat --record` captures it on verified
mounts.

Verified indexed reports with a complete checkpoint set also break out
`metadata_allocated_bytes` for the current namespace and extent trees and
`checkpoint_slot_bytes` for the two reserved slots. Adding these fields
to `allocated_bytes`, `retained_only_bytes`, and `free_data_bytes`
reconciles the committed filesystem capacity. Volumes mounted writable
also report `recompress_candidates`, the number of linked extents that
occupy more than one block. The count includes warm extents and is
independent of whether the worker is enabled. The offline indexed
inspector reports the same count for the selected checkpoint.
Verified paged mounts expose the same metadata and checkpoint-slot
fields. Their historical `retained_only_bytes` field counts payloads
only. Use `retained_metadata_bytes` and `retained_payload_bytes` to
reconcile capacity on either format.
The offline paged inspector exposes the same metadata and slot fields.
Its historical `retained_payload_bytes` counts the union of payloads in
both checkpoints. Use `retained_only_bytes` for older-only payloads in
that report.

The root directory exposes a volume report through
`system.compressfs.stats`. A regular file exposes its own extent counts and byte totals. One query
walks the validated metadata under the shared snapshot lock. It does no payload I/O and reads a single committed generation.
The report is UTF-8 text with one decimal `key=value` field per line.

| Field | Meaning |
| --- | --- |
| `version`, `format` | Report version (currently 1) and on-disk format (1 through 4). |
| `sequence` | Committed checkpoint sequence, or zero for v1. |
| `logical_bytes` | Sum of logical file sizes, including holes. |
| `mapped_bytes` | Bytes covered by visible extent prefixes. Subtract from logical bytes to count holes. |
| `stored_bytes` | Bytes of current raw and Zstd payloads, including invisible suffixes still present after clipping. |
| `allocated_bytes` | v2 payload allocation rounded per extent to 4 KiB. v1 frames are packed, so this field equals stored bytes and excludes final image padding. |
| `raw_extents`, `zstd_extents` | Current extent counts by encoding. |
| `pending` | One if staged writeback affects the reported object. Ordinary reads may see those staged bytes before this report counts them. |
| `frozen` | One if a commit error has halted v2 write operations on the mount. |
| `filesystem_bytes` | Root only. Committed volume capacity, or the v1 image length. |
| `backing_device_bytes` | Root only. Device capacity sampled when the report is read. |
| `growable_bytes` | Root only. Extra space available to an offline grow when a checkpointed volume's device is larger and aligned to 4 KiB. Zero for v1 and for degraded paged or indexed checkpoint sets. |
| `volume_uuid_hi`, `volume_uuid_lo` | Checkpointed volume root and regular files. The first and last eight UUID bytes as unsigned big-endian integers. The same UUID is available as 16 bytes through `FS_IOC_GETFSUUID`. |
| `inode_number` | Regular file only. The VFS inode number. A retired inode slot can be reused. |
| `mount_id_hi`, `mount_id_lo` | Mount identity in both volume and regular-file space reports. These match the volume I/O report for the same mounted superblock. |
| `checkpoint_roots` | Checkpointed volume root only. Number of structurally valid checkpoints currently retained. |
| `checkpoint_degraded` | Checkpointed volume root only. One if mounting fell back to a single checkpoint. A fresh sequence-zero volume with a blank alternate slot reports zero. The first successful publication restores redundancy. |
| `retained_only_bytes` | Checkpointed volume root only. Allocations reachable exclusively from the older checkpoint. |
| `pending_reserved_bytes` | Checkpointed volume root only. Data space reserved by accepted writeback, including pending data after a commit failure. |
| `checkpoint_error` | Checkpointed volume root only. Positive errno for the failure that froze publication. Zero on a healthy mount. |
| `checkpoint_error_stage` | Checkpointed volume root only. Zero on a healthy mount. Stages 1 through 7 are validation, payload write, metadata write, first flush, checkpoint slot write, final flush, and in-memory installation. |
| `allocatable_data_bytes` | Checkpointed volume root only. Free data bytes available to the writable mount. A read-only, transitioning, or frozen mount reports zero. |
| `extent_limit` | Checkpointed volume root only. Maximum extent records for the volume format. |
| `free_extent_slots` | Checkpointed volume root only. Unused extent records in the selected committed checkpoint. A pending write can consume slots when it publishes. |
| `free_data_bytes` | Checkpointed volume root only. Bytes free of current allocations, retained allocations, and pending reservations. On a degraded mount this describes the readable checkpoint set. |
| `free_data_ranges`, `largest_free_data_range_bytes` | Checkpointed volume root with a complete checkpoint set. Count and largest size of contiguous gaps between committed allocations, including both retained roots. Pending reservations may occupy some of these gaps. |

Compare stored bytes with mapped bytes to separate hole savings from
payload size. Current payload totals exclude metadata and payloads reachable exclusively
from the older checkpoint. Accounting survives remount because
it comes from checkpoint metadata. The first volume report for a
checkpoint scans its metadata. Subsequent reads reuse the committed
totals and sample pending reservations and mount state again.

## Checkpoint allocation indexes

The writable mount keeps a validated, physically sorted extent index for
each retained checkpoint. A new snapshot builds its index during
validation. Successful publication rotates the indexes with the metadata
after the final device flush. Failed publication leaves the in-memory
indexes in place and freezes mutation.
If a commit preserves the extent table byte for byte, it copies the
current physical index after revalidating the extent rows against the
candidate inode metadata. This avoids sorting the same allocations again.

Mount and checkpoint preparation record the first free byte, free block
count, and free-range totals in one pass over the retained indexes.
Committed space reports reuse that summary. Allocation can then seek
past a fully occupied prefix in both indexes before starting first-fit.
The writer scans both
sorted indexes once for consecutive full-chunk
reservations in a batch. A shorter final allocation can backfill an
earlier gap, so it uses a fresh first-fit scan that includes reservations
already staged in the batch. The write path avoids sorting retained
checkpoints and copying their extent tables into batch scratch. The
format still builds a full metadata snapshot per commit. File writes
and recompression locate changed extent rows by key and copy unchanged
rows in contiguous spans. Truncate and hole punch also copy unrelated
files’ extent rows in spans. V4 can skip
unchanged blocks when publishing to a bank with known contents.

## Mount-lifetime performance counters

`cfsstat --io MOUNT` reads the root's `system.compressfs.io_stats`
attribute. The fields `mount_id_hi` and `mount_id_lo` form a random
128-bit identifier for the lifetime of the superblock. A bind mount
or remount of the same superblock shares the identifier. A new
superblock gets a new identifier and fresh counters. Values in the
performance counters are unsigned counts or cumulative nanoseconds. Each
field is sampled independently, so a report taken during concurrent
operations can contain values from slightly different instants.
The `sequence` field identifies the committed checkpoint during the
counter read. It is zero on the original read-only format. The SQLite
collector matches it against the allocation report before recording
a volume sample.

- `read_windows` and `write_windows` count backing buffer-cache windows
  attempted, including failures. `read_bytes` and `write_bytes` sum
  successfully transferred bytes for those windows, including metadata.
  `read_buffer_hits` and `read_buffer_misses` count 4 KiB backing
  buffers observed up to date or missing before submission. A fully
  cached window skips the block plug. A miss can share an in-flight read
  with another caller, so use device statistics or block traces for
  physical I/O counts.
- `read_workspace_fallbacks` counts demand reads that acquire an idle,
  already-initialized decoder workspace while their preferred one is busy.
  Readahead retains its preferred-workspace placement.
- `read_iter_bytes` counts bytes delivered by file reads, including
  resident and NOWAIT reads and bytes queued to a pipe by splice.
  The counter uses per-CPU updates and sums them when reporting.
  Memory-mapped page faults contribute to backing traffic. Compare
  delivered bytes with backing or device bytes over a controlled workload
  interval.
- `indexed_write_commits` and `indexed_write_committed_bytes` count
  successful indexed user-data checkpoint publications and the bytes
  accepted by them. Short writes count only their committed prefix.
  Namespace updates, recompression, and failed publications contribute
  neither counter. Compare the byte counter with `write_bytes` across a
  workload interval to measure transferred backing bytes per committed
  user byte. The backing counter also includes metadata and completed
  backing writes from a later-failed publication.
- `read_ns`, `write_ns`, and `flush_ns` sum elapsed operation time.
  `flush_calls` counts filesystem block flush attempts. The three
  `*_errors` counters count failed windows or flushes.
  `preflush_ns` and `final_flush_ns` split flush time between the
  barrier before checkpoint publication and the barrier after it.
  `preflush_errors` and `final_flush_errors` attribute failures to
  the same two stages.
- `writeback_starts` and `writeback_queue_ns` count deferred checkpoint
  starts and sum elapsed time from acceptance to the worker starting
  publication. `writeback_drains` and `writeback_drain_ns` count and
  time flushes of pending or running writeback work. Multiple callers
  can wait for the same publication, so drain time is cumulative caller
  time.
  `writeback_fsync_skips` counts regular-file sync calls that see an
  unrelated pending checkpoint and can return without draining it.
  `writeback_fsync_wait_ns` sums regular-file sync wait time for the
  associated checkpoint to publish or fail. The worker wakes those
  callers once the outcome is visible under the snapshot lock.
  `checkpoint_slot_waits` and `checkpoint_slot_wait_ns` count and time
  waits for an active checkpoint publisher to finish. A caller can wait
  more than once when several publishers compete for the slot.
  Synchronous commits, deferred commits, and online discard advance a
  shared generation when they release the slot. Waiters recheck the
  slot even if a new publisher has already acquired it.
  A file update that sees an occupied slot waits before taking the
  mapping invalidate lock, leaving mapping faults free to proceed
  during that wait. It checks the slot again after cache invalidation.
- `file_prepare_calls` and `file_prepare_ns` cover checkpoint preparation
  for writes, truncates, and hole punches. Timing starts after acquiring
  the snapshot lock and includes old payload reads required by the change.
  `write_allocation_calls` and `write_allocation_ns` count and time physical
  placement attempts for ordinary writes, including scan setup and failures
  to find a free range. They exclude payload reads and snapshot construction.
  `checkpoint_io_calls` and `checkpoint_io_ns` cover the device I/O phase
  for all synchronous and deferred publications, including failed attempts.
- `indexed_retained_merge_ns` is the part of `indexed_validation_ns` spent
  reconciling staged claims with the retained checkpoint and rebuilding
  the free-space ranges. It covers indexed write and attribute publication.
  At indexed safety level 2, incremental transactions can merge just
  their added claims with the already-verified predecessor map.
  `indexed_retained_delta_merges` counts successful uses of that path.
  A visibility-only replacement keeps the payload allocation shared
  after checking that all storage fields match the predecessor.
  The allocator can also cache the free ranges of the current root.
  It removes new blocks from that map to find space free in both
  retained roots, then adds predecessor-only blocks to derive the
  successor's single-root map. This map is installed after publication
  and is separate from the ranges available for immediate allocation.
  Mount verification and transactions without a complete claim delta
  use the full check.
- `indexed_claim_buffer_reuses` counts staged claim maps built in a
  recycled allocation. Each writable indexed mount keeps at most one
  spare map. The load-time parameter `indexed_claim_cache_mib` sets its
  limit (0–256 MiB, default 8). The old map becomes eligible only after
  the successor checkpoint is durable.
- Each writable indexed mount can retain one spare inode table up to
  128 MiB. The table is recycled after its replacement checkpoint is
  durable, and the next namespace validation can reuse its allocation.
- `indexed_directory_page_reads` counts directory tree page read attempts
  during indexed checkpoint validation, including the mount walk. Cached
  directory reuse adds zero. Use the backing read counters to measure
  actual I/O. At indexed safety level 2, `indexed_inode_leaf_reuses` and
  `indexed_directory_leaf_reuses` count the previously verified leaves
  whose decoded records were reused during checkpoint preparation.
  The directory walk tries the next cached leaf first and checks its key
  and address before reusing it.
- At both indexed safety levels, an unchanged directory root reuses the
  mounted directory walk. Inode-only edits retain link accounting when
  inode identities and types match and removed inodes have no links.
  Appending inodes or retiring an unlinked suffix can reuse the matching
  inode prefix directly.
  At safety level 2, a temporary inode that fits the rightmost leaf can
  be validated against that path and appended to the mounted table after
  its checkpoint is durable.
  An unlinked final inode with at most one mapped extent can be retired
  from the same path if the leaf remains populated and attributes stay
  unchanged. Any removed payload is pinned by the retained checkpoint.
  Publication supplies an eviction scheduling hint for an eligible
  one-extent orphan. The worker checks eligibility again under the
  snapshot lock.
- Validation of a changed namespace can scan the inode tree on one
  worker while the caller decodes the directory tree. The scans own
  separate scratch buffers and finish before link and allocation checks.
  This path is used at both safety levels on multicore systems for large
  indexed namespaces. Level 2 can reuse verified leaves in both scans.
  When the directory is unchanged and the extent tree requires a full
  scan, extent claim collection can overlap the inode walk instead.
  Extent ownership and allocation checks run after the scans join.
  `indexed_parallel_scans` counts both kinds of overlap.
- Namespace edits pass only changed directory records to the packer.
  It merges those edits into the affected leaves and reuses the remaining
  leaf addresses. An inode-only edit keeps the existing directory root.
  Hard links, temporary-file creation, rename, unlink, rmdir, and orphan
  retirement copy only the affected inode paths when the edited records
  fit their existing leaves. Removing the last record in a leaf drops
  that leaf and any ancestor that loses its last child.
- At safety level 2, shrinking within the last mapped chunk can update
  the inode and extent paths while retaining the stored payload and its
  checksum. The new extent visibility is checked before publication.
  Resizing a sparse tail without changing mapped bytes checks the inode
  path and reuses the verified extent and directory roots.
  If the inode has exactly one mapped extent and the new EOF removes
  it, validation checks the changed paths and keeps the old payload
  reserved for the retained checkpoint.
- `indexed_claim_reserve_ns` measures reservation of the staged claim map
  when namespace validation reuses a verified snapshot, including the
  attribute-only fast path.
  `indexed_claim_stage_ns` measures construction of that map for a
  write, recompression, or namespace edit that reuses verified extent
  claims. It includes any recompression candidate scan. Both counters
  are separate parts of `indexed_validation_ns`.
- Indexed preparation measures creation of edited namespace rows in
  `indexed_prepare_namespace_edit_ns`, then packing and metadata staging
  in `indexed_prepare_namespace_pack_ns`. Within validation, separate timers
  cover the inode walk (`indexed_prepare_inode_walk_ns`), directory walk
  or rebinding (`indexed_prepare_directory_walk_ns`), directory-link and
  orphan checks (`indexed_prepare_link_check_ns`), namespace-claim sorting
  (`indexed_prepare_claim_sort_ns`), and payload-accounting updates
  (`indexed_prepare_extent_accounting_ns`). The read and write timers
  also include I/O done inside these phases. Use differences between two
  samples from the same mount, and avoid adding the I/O totals to phase
  totals as though they were disjoint.
- `indexed_sort_compact` counts large disordered claim maps sorted using
  compact scratch records. `indexed_sort_packed` counts the subset that
  fit both their block number and source index in a single 64-bit record.
  `indexed_sort_fallback` counts maps that used
  the constant-space sort when that scratch allocation failed.
- `read_workspace_inits` counts reader slots initialized since mount.
- `decode_workspace_inits` counts Zstd workspace allocations, including
  work on the writer and background recompression paths.
- `read_lock_contentions` counts contended acquisitions of the workspace
  mutex and, on mounts opened writable, the shared snapshot lock.
  Readers acquire the workspace first so a wait for scratch does not
  hold the checkpoint lock. Readahead tries both locks without waiting.
  `read_lock_wait_ns` sums the wait time for those acquisitions. Warm
  page-cache reads bypass these callbacks.
  `snapshot_read_contentions` and `snapshot_read_wait_ns` count the subset
  spent acquiring the shared snapshot lock. The remainder comes from
  decode workspace contention.
- `chunk_cache_hits` and `chunk_cache_misses` count lookups in the
  mount's decoded-chunk workspaces. They include reads, writes that
  preserve old bytes, and recompression. Page-cache hits and sparse
  reads that need no backing extent do not consult that buffer.
- `payload_crc_calls`, `payload_crc_bytes`, `payload_crc_ns`, and
  `payload_crc_errors` cover payload checks on chunk-cache misses after a
  successful backing read. They include raw and compressed extents loaded
  by readers, partial writes, and recompression.
- `decode_attempts`, `decode_input_bytes`, `decode_ns`, and
  `decode_errors` count Zstd decoder calls, their compressed input bytes,
  time spent in the decoder, and decoder failures. Raw copies and failures
  detected before the decoder, such as payload CRC mismatches, are excluded.
- `decode_simple_successes` and `decode_simple_ns` count successful Rust
  raw/RLE frame decodes and their total decoder time, including checksum
  verification when applicable.
- `encode_workspace_bytes` is the retained encoder workspace size.
  `encode_workspace_allocs` counts successful initial allocations and
  growth. Comparing it with encoding attempts shows how often the
  worker reused the workspace.
- `encode_simple_successes` and `encode_simple_ns` count successfully
  encoded Rust literal/RLE frames and their encoder time, including foreground
  writes and background recompression. Publication has separate counters.
- `encode_attempts`, `encode_input_bytes`, and `encode_ns` cover
  background Zstd encoding, including attempts that produce no committed
  replacement. `level10_commits` and `level19_commits` count published
  replacements by level. `recompress_reclaims` counts metadata-only
  checkpoint publications that release allocations after recompression.
- `recompress_pick_ns` measures scans and candidate loading under the shared
  snapshot lock. `recompress_publish_ns` measures publication attempts for
  replacement extents, including device I/O and reacquiring the lock.
  `recompress_saved_bytes` counts the reduction in allocated payload bytes
  for successful replacements. Previous checkpoints can still pin the old
  allocations until reclamation.
- `recompress_busy` counts worker attempts deferred by a blocked write
  gate, snapshot contention, staged writes, foreground reads or mutation, or renewed
  file activity before publication. Demand folio fills register foreground
  activity even when a mapped read fault bypasses the read iterator. `recompress_no_space` counts attempts
  blocked by the free-space reserve or a failed extent allocation.
  `recompress_errors` counts operational failures while selecting, encoding,
  or publishing candidates, including metadata-only reclamation.

Counters start at each mount and include the mount's own metadata reads.
They reset on unmount. `cfsstat --record DATABASE MOUNT` reads both reports
through one opened mount directory and inserts a sample in a single
userspace SQLite transaction. It records the Unix timestamp in
nanoseconds and the path as supplied, in raw bytes. Use a consistent
mount path when collecting a history. The two reports are sampled
sequentially, so readers should allow for activity between them.

The schema stores count values as decimal JSON strings to preserve the
unsigned 64-bit range. For example, this query displays the sampled
logical size and cumulative backing writes.

```sql
SELECT captured_ns,
       json_extract(space_json, '$.logical_bytes') AS logical_bytes,
       json_extract(io_json, '$.write_bytes') AS write_bytes
FROM compressfs_samples_v1
ORDER BY captured_ns, id;
```

## Zstd linkage and codec boundary

`compressfs.ko` is a relocatable kernel object. Kbuild's modpost checks
its imports against kernel exports described in `Module.symvers`. The
module loader resolves the relocations against the running kernel and
loaded module exports. For this build, `CONFIG_ZSTD_DECOMPRESS=y` and
`CONFIG_ZSTD_COMPRESS=y`, so the Zstd calls resolve to built-in kernel
code. The image utility is an independent userspace executable with a
dynamic dependency on `libzstd.so.1`. A kernel module uses kernel
allocators and exported interfaces. It cannot load a userspace shared
library through the process dynamic loader.
[Linux external module build and symbol rules](https://docs.kernel.org/kbuild/modules.html)

```sh
readelf -d kernel/compressfs.ko
nm -u kernel/compressfs.ko | rg ' zstd_'
readelf -d target/release/mkcompressfs | rg NEEDED
```

Both binaries use `format/zstd.rs` to check the frame header, block
envelope, dictionary ID, content size, window limit, and exact frame
length. The parser uses safe Rust. For frames containing only raw and
run-length-encoded blocks, Rust validates the total output
length before decoding directly into the chunk buffer. When available,
Linux's XXH64 function verifies the optional content checksum over the
initialized output. Linux's Zstd decoder handles entropy-coded blocks
and checksums on builds without kernel XXH64.
The offline checker uses the same Rust block decoder for checksum-free
literal and RLE frames when it needs decoded bytes. Verification checks the
compressed extent CRC and the frame structure. For checksum-free literal
and RLE frames, those checks prove the decoded length without expanding
the data. It uses libzstd for entropy coding or a frame content checksum. The kernel's
`kernel/zstd.rs` wrapper owns a reusable decoder workspace and exposes
bounded Rust slice operations. `kernel/zstd_glue.c` calls Linux's
Zstd API with a workspace borrowed from Rust. Rust encodes uniform
chunks and chunks with long runs and small literal patches without
scratch allocation. In a mixed chunk it represents runs of at least
32 bytes as RLE blocks and groups shorter runs into literal blocks.
The simple frame must save bytes and fit in one 4 KiB allocation block.
Other chunks use the Linux encoder. The background worker owns one encoder
workspace, allocates it on the first encode that needs it, grows it
when the level or input requires more space, and reuses it until unmount.
The kernel codec's requirement is capped at 32 MiB. Allocation
failure defers the candidate for retry.
The online encoder stays conditional on kernel Zstd compression support.
[Zstandard frame specification](https://www.rfc-editor.org/rfc/rfc8878.html)

A Rust codec is a possible replacement behind this interface. Evaluation
should start outside the kernel with differential vectors and fuzzing
against the reference implementation, then compare memory, latency,
throughput, and compression ratio at levels 10 and 19 in the guest. A
kernel candidate needs fallible workspace management and a build that
respects kernel code-generation and execution constraints. Retaining the
kernel codec keeps that work independent of filesystem durability and
recovery. The module still contains audited unsafe boundaries for VFS
ownership, block I/O, allocation, and the codec calls.

## Unsafe boundaries

- `recompress_foreground_deferrals` counts the subset of busy attempts
  where the scheduler observed foreground I/O before selection, encoding,
  or publication.
- FFI callbacks get live kernel-owned pointers with explicit lengths. Only
  initialized, immutable bytes become Rust shared slices. The snapshot remains live
  while the mount mutex is held. Directory iteration copies the name to
  a local buffer before dropping the mutex. Header, mount info, and entry result slots have exclusive writers.
- `repr(C)` bridge structures use fixed-width fields and native `size_t`
  where indicated. Rust returns the scratch capacities and chunk size from
  the validated format as part of the mount result. The C adapter rejects
  mounts when `PAGE_SIZE` does not divide that chunk size. The mapping uses
  base-size folios.
- The scratch buffers are disjoint and owned by the mounted filesystem. A
  successful block read initializes the stored slice. A verified frame and a
  successful decode initialize the requested output range. Rust returns a
  bounded pointer for immediate copy while the mount mutex is held. Failed
  reads clear the decoded-cache tag before doing I/O.
- The C shim relies on VFS inode and folio lifetimes, releases every buffer
  head, and invokes `folio_unlock` exactly once per callback. VFS pins the
  module while mounted. The image generator passes disjoint live buffers to
  libzstd and checks the result before consuming the output.
- Backing images must stay immutable during the mount. Block and folio caches
  can retain previously checked bytes. CRC32 is for integrity against
  accidental corruption.

## Native v2 reader

The offline tool and kernel compile the same no-std parser from
`format/v2.rs`. The native mount validates both checkpoint candidates,
sorts bounded extent summaries by physical offset for collision checks,
and chooses the newest consistent root. An invalid root can fall back to
its valid peer. Conflicting UUIDs, namespaces, generations, or overlapping
retained allocations fail mount. The Rust driver keeps the selected
immutable metadata and releases temporary validation allocations before
publishing the root.

The VFS page-cache path looks up sparse v2 extent keys, verifies raw or
compressed payload CRCs, and only exposes the extent's visible prefix.
Missing extents and clipped tails are zero-filled. V1 requires a read-only mount. V2 supports the experimental write path below.

## Native v2 synchronous writes

The kernel admits writes to existing files and commits up to eight affected
128 KiB chunks in one checkpoint per write call. Partial overwrites preserve the old visible bytes and initialize holes
to zero. New payloads are raw, and truncate changes only metadata. Each
commit protects allocations from both retained checkpoints. Rust publishes a
new in-memory snapshot only after the final block-device flush has succeeded.
A failed submission or flush freezes further mutations until recovery.

Writable mounts use the page cache for reads. An inode write lock excludes
read entry points during cache invalidation and publication. The mapping
invalidation lock also excludes explicit prefetch requests issued outside
the read path. An overwrite invalidates the affected pages only. A write that replaces
an entire visible extent skips the old payload read. Partial overwrites
copy only the old bytes that remain visible after the write. Hole punching
copies only retained edge bytes into zeroed replacement buffers. A
metadata-only punch allocates no payload vector storage. The snapshot
lock protects metadata and commit ordering. The C shim submits
whole blocks and asks the block layer to flush before and after the
checkpoint write. Writes return after durable completion, so `fsync`
waits for in-progress work and reports any recorded error. Writable mounts
support private mappings and read-only shared mappings through both
`O_RDONLY` and `O_RDWR` descriptors. CompressFS rejects writable shared
mappings and clears the shared mapping's write permission ceiling so
`mprotect` cannot make it writable. The filesystem uses the kernel's
`copy_splice_read` helper for splice and sendfile reads. The helper calls
the normal read iterator and queues independent pipe pages, so writes
can invalidate the filesystem page cache while previously queued bytes
remain available. Pipe-to-file splice uses `iter_file_splice_write` to
route writes through the normal checkpointed iterator. The pipe advances
by the accepted byte count. The VFS also uses this splice path for
`copy_file_range` within the same volume. It copies file data into new
allocations.
[Linux splice implementation](https://github.com/torvalds/linux/blob/master/fs/splice.c)

## Checkpoint publication

Synchronous writes, truncation, and hole punching prepare a private update
under the exclusive snapshot lock. During device I/O, a mount-wide
checkpoint gate pins the retained roots and serializes other publishers.
Readers of unrelated files can continue using the committed snapshot.
The modified inode stays locked against reads and cache fills until both
device flushes complete and the new snapshot is installed. An I/O failure
freezes further commits and leaves the current in-memory snapshot intact.
Cold recompression and its follow-up reclamation use the same gate.
They replace physical allocations while preserving logical bytes, so
resident folios stay valid. Publication subtracts the replaced extent's
allocation savings from the cached inode under the snapshot lock.
Inodes instantiated later take their
block count from the newly committed table. Create, rename, unlink, and inode attribute
updates also use the gate. VFS directory and inode locks protect the
affected objects until the durable snapshot and in-memory state agree.
Last-close orphan cleanup and writable mount recovery use the same gate.
When the previous root still pins a retired orphan’s blocks, cleanup
prepares a second checkpoint under the exclusive lock before any other
publisher can reuse the retired inode slot. The VFS rejects a regular
read-only remount while an unlinked inode is still open. Orphan cleanup
resumes after a successful writable remount.

## Mounted discard

`FITRIM` on a directory of a writable checkpointed volume requires
`CAP_SYS_ADMIN` and a discard-capable device. It drains deferred
writeback and checks both retained allocation indexes for each batch.
Readers can continue during discard. The checkpoint gate prevents a
selected range from being allocated until its batch completes. Publishers
can run between batches. Each batch uses the latest committed indexes. The ioctl intersects the requested byte range
with whole filesystem blocks and uses the device discard granularity
as a lower bound for the minimum length. Frozen or degraded checkpoint state
prevents trimming. The block adapter submits at most 64 MiB at a time
and checks for a fatal signal between submissions. The minimum length
applies to the whole free gap within the requested range.
`cfsstat --io` reports discard call
counts, completed bytes, elapsed nanoseconds, and failed submissions.

## Bounded asynchronous v2 commits

The writeback worker keeps the installed job and both retained roots
pinned while writing payloads, metadata, and the checkpoint. Other
publishers drain or defer behind the pending job. Readers can use the
committed data or the staged overlay during device I/O. The worker
takes the snapshot lock exclusively to install the durable replacement
or record an I/O failure.

On a `writeback` mount, Rust stages and validates up to eight block-padded
payloads, a complete snapshot, and an encoded checkpoint before handing a single owned
transaction to C. The snapshot lock protects that slot, the immutable overlay,
and the retained disk snapshots. The VFS inode write lock covers folio
invalidation and publication of the staged file size. The allocator excludes
both durable roots and each earlier allocation in the batch. Pending reads populate
clean folios from the overlay. A worker takes the filesystem's internal
write guard and commits without the inode lock or user memory. Until the
worker publishes a new root, competing writers drain the slot and
recompression skips it.

The worker pins the affected inode while a pending overlay exists. On a
commit error it records the mapping error and retains the overlay until
unmount. `sync_fs` checks checkpoint state under a shared snapshot lock
and sleeps outside the lock while a publication is pending. The
`checkpoint_slot_busy` I/O field exposes this state, including discard
reservations. SQLite saves it in samples and excludes it from counter deltas. It drains
pending work before the filesystem freeze reaches
the internal-writer barrier. Unmount drains and disables work before
tearing down VFS state or releasing the block device. Synchronous flags
and truncate use the same prepared transaction and commit in the caller.
[Linux superblock write guards](https://github.com/torvalds/linux/blob/master/include/linux/fs/super.h)

## Online recompression

The optional recompression worker uses a dedicated unbound, freezable
workqueue for each enabled mount. It polls once a second while idle. It
scans at most 256 extent records per invocation and stages at most one
candidate. In-memory file activity covers page-cache hits. The worker
loads and verifies a candidate using its own decode workspace under the
shared snapshot lock. Foreground reads can fill folios during this step.
The worker encodes directly from its decoded buffer after releasing the
snapshot lock, with no live disk mapping borrowed.
It re-enters the filesystem write section before publication and uses a
try-lock plus the foreground-writer count to give foreground work priority.
Rust rechecks the candidate's extent ID and visible length, file size, and
cold status before using the same checkpoint protocol as a foreground
write. It discards candidates that save no allocated block. The indexed
picker skips inode lookups for warm extents and
those whose selected level is already recorded. The indexed worker's
4,096-entry attempt cache uses four slots per bucket. Collisions can
evict records and cause later encode retries on unchanged extents.
If foreground I/O blocks a picker during a scan, it stops
and retries from the same candidate on a later poll. The
`recompress_scan_yields` counter counts these interruptions separately
from deferrals before the scan starts.
Before starting a candidate, including the first in a batch, the worker
yields if the scheduler requests rescheduling. The `recompress_cpu_yields` counter records these early
exits. `recompress_budget_yields` counts early exits after reaching
the 20 ms elapsed-time budget. `recompress_batch_yields` counts runs
that reach the eight-candidate limit. `recompress_runs` counts completed
workqueue callbacks, and `recompress_run_ns` sums their elapsed time,
including I/O. These counters are included in the SQLite I/O report.
A read-only remount drains and suspends the queue. A successful
writable remount resumes it if recompression was enabled. Unmount
destroys the queue before block-device teardown. [Linux workqueues](https://docs.kernel.org/core-api/workqueue.html)

## Upstream Rust API candidates

1. Filesystem type registration and typed mount-context, superblock and
   teardown callbacks that encode module and metadata lifetimes.
2. An inode construction guard for `I_NEW`, dentry lookup and directory
   emission adapters, generic read-only file ops, and statfs integration.
3. A locked folio guard that encodes initialized ranges, uptodate state,
   unlock-on-error, and the ownership transfer needed for async readahead.
4. Filesystem-facing block-device references, bounded block/sector I/O, and
   owned bio construction, submission, and completion. Driver-side blk-mq
   request types serve a different part of the stack.
5. Workspace-backed Zstd frame inspection and decoding with lifetime-bounded
   slices and checked kernel error conversion.
6. Writable filesystem building blocks for dirty/writeback folios, mapping
   invalidation, errseq reporting, and durable block commits.

## Verified scope

Kbuild compiled, ran modpost, linked, and generated module BTF for the matching
CachyOS kernel. The guest loaded and unloaded both modules. Tests verified
deterministic images, directory entries and metadata, empty files and roots,
five valid mount cycles, CRC32 and byte equality, repeated concurrent and
chunk-boundary reads, and private read-only mmap with a zero-filled EOF tail. Bad magic, bad metadata
CRC, invalid offsets and sizes with repaired checksums, and truncated devices
failed mount. Corrupt payload CRCs and invalid or truncated Zstd frames with
repaired metadata checksums failed reads with `EIO`, including on retry.
Intact chunks were still readable on the same mount. Mount and remount
write access was rejected. The multi-file fixture verified distinct VFS
inodes and concurrent reads across different extent ranges. The module
remained pinned during a mount and unloaded after the final unmount. `make test` also exercises the shared Rust parser
and image writer in userspace.

The current image format is limited to 8 GiB of logical chunks, a flat
namespace, and one algorithm. The exact kernel build above is the compatibility
target. Writable behavior, workload-scale performance, crash recovery, and
real-device performance are pending.
