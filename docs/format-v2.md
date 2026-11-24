# CompressFS v2 offline format

The v2 image tool implements the transactional data model from the
[writable design](writable-design.md). The native module selects the same validated checkpoint as the offline
tool. It can mount v2 read-only or read-write. Edit disposable regular images while
unmounted. The advisory file lock coordinates instances of the tool. A
mounted loop device does not participate in that lock.

```sh
make tools
mkdir -p build
printf 'example payload\n' > build/v2-input
tool=target/release/mkcompressfs
"$tool" --v2 format build/example-v2.cfs 4194304 1234567890abcdef1234567890abcdef sample
"$tool" --v2 write build/example-v2.cfs sample 0 build/v2-input
"$tool" --v2 truncate build/example-v2.cfs sample 4096
"$tool" --v2 read build/example-v2.cfs sample 0 16
"$tool" --v2 recompress build/example-v2.cfs sample 0 10
"$tool" --v2 verify build/example-v2.cfs
```

Use a fresh nonzero 16-byte UUID for each independent image. Formatting
takes a fixed image capacity in bytes, a 4096-byte multiple. Mutating
commands commit one transaction and flush it before success. Writes take
up to 2 MiB from a regular file per command. The source must remain
stable until it has been read. New writes use raw extents. Explicit
recompression accepts levels 10 and 19 and replaces a payload when it
reduces allocated block count. The namespace contains up to 256 regular
files established at format time. Sparse holes allocate no data blocks.

## Checkpoints and metadata banks

All integers use little-endian encoding. Physical offsets and lengths are
in bytes. Checksums use the same IEEE CRC32 as v1.

| Offset | Size | Contents |
|---:|---:|---|
| 0 | 4096 | Checkpoint slot 0 |
| 4096 | 4096 | Checkpoint slot 1 |
| 8192 | 3 × 262144 | Three reserved metadata banks |
| 794624 | Remaining capacity | Data allocations aligned and rounded up to 4096 |

Each checkpoint uses a full-block CRC. Bytes 64 through 4091 are reserved
and zero. Fields are:

| Offset | Width | Contents |
|---:|---:|---|
| 0 | 8 | Magic `CFS2COW\0` |
| 8 | 4 | Version 2 |
| 12 | 4 | Checkpoint slot index, equal to sequence modulo 2 |
| 16 | 16 | Filesystem UUID bytes |
| 32 | 8 | Committed image capacity, at most the device length |
| 40 | 8 | Sequence, initially zero |
| 48 | 8 | Bank offset, `8192 + (sequence % 3) * 262144` |
| 56 | 4 | Metadata snapshot length |
| 60 | 4 | CRC32 of the snapshot |
| 4092 | 4 | CRC32 of the complete checkpoint with this field zero |

A bank contains one snapshot. Snapshot layout starts with two u32 counts
for files and extents, followed by 88-byte file records and 48-byte extent
records. Unused bytes beyond the encoded snapshot length are ignored.

The file record contains size at offset 0 (u64), mtime as Unix nanoseconds
at offset 8 (u64), name length at offset 16 (u8), seven reserved zero bytes,
and 64 bytes of name and zero padding at offset 24. Names follow the v1
raw-byte rules and are in strict byte order. File record index is the inode
key used in the extent table.

| Extent offset | Width | Contents |
|---:|---:|---|
| 0 | 4 | File record index |
| 4 | 4 | Logical 128 KiB chunk index |
| 8 | 8 | Physical payload offset |
| 16 | 8 | Sequence of the transaction that allocated this payload |
| 24 | 4 | Stored payload length |
| 28 | 4 | Decoded payload length |
| 32 | 4 | Codec, 0 raw or 1 Zstd |
| 36 | 4 | CRC32 over stored bytes |
| 40 | 4 | Visible prefix length |
| 44 | 4 | Reserved zero |

Extent keys are strictly ordered by file and then chunk. Up to 4096
extent records are allowed per snapshot. Missing keys read as zeroes.
Decoded and visible lengths are positive. The visible length is limited
by the decoded payload and file EOF. Bytes after the visible prefix read
as zeroes. This lets a partial shrink commit only metadata when the data
area is full. Raw payload length equals decoded length. Zstd uses a single
dictionary-free frame with a known decoded length and a window of at most
128 KiB.

On v2 through v4 mounts, `SEEK_DATA` and `SEEK_HOLE` report logical
extent boundaries. A visible prefix counts as data even when it contains
zero bytes. Unmapped chunks and clipped suffixes count as holes. EOF is
the implicit last hole, while seeks starting at or beyond EOF return
`ENXIO`. Sparse seeks use the staged snapshot when the same file has
pending writeback, matching the contents visible to ordinary reads.

Writable mounts support byte-range `FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE`.
A complete mapping is removed and a punched suffix is clipped. Punching a
prefix or an interior range rewrites the visible bytes with zeros in the
punched range. Sparse seeks may report those zero-filled bytes as data.
The changes publish together in a single checkpoint, and the file size
stays unchanged. A punch requiring a replacement payload can return
`ENOSPC` without publishing any mapping changes. The prior checkpoint
pins old physical blocks until another commit rotates it out. Other
fallocate modes return `EOPNOTSUPP`.

## Commit, recovery, and allocation

The allocator reconstructs occupied data ranges from the union of the two
validated roots. Within one root, allocations are disjoint. Two roots can
refer to the same immutable payload with different visible prefixes.
They must otherwise agree on payload identity, key, encoding, and
checksums. Valid roots must agree on the UUID and namespace and have
adjacent sequences.

A transaction stages new allocations and metadata in the third bank,
flushes them, then writes and flushes the alternate checkpoint. Replaced
payloads are retained while either checkpoint still references them.
The fixed banks reserve metadata capacity when the data region is full.
A checkpoint write or final flush error freezes further mutations on the
open handle until it is reopened through recovery. When recovery sees
only one valid root, it can resume from that root. Device read errors
during root selection are reported as I/O errors. A payload checksum
failure fails the affected read.

A read-only mount can use a structurally valid checkpoint when an I/O
error prevents reading the other slot or its metadata bank. The mounted
statistics report degraded redundancy. A writable mount returns the I/O
error so a transient device failure cannot silently roll back the volume
and start a new generation.

## Offline checking and checkpoint recovery

`fsck.compressfs -n SOURCE` checks v1 through v4 offline. For a regular image,
detach it from any loop device before checking it by filename. The
advisory lock on regular files coordinates with the image tools.
For a block device, including an unmounted loop device, the checker
takes an exclusive kernel block-device claim for the duration of the
check. It fails if the device is already mounted.

The exit status is 0 for a clean image, 4 for corruption or
degraded checkpoint redundancy, 8 for operational errors, or 16 for
invalid usage. Put `--` immediately before a source name beginning
with a dash, as in `fsck.compressfs -n -- -snapshot.cfs`.
The boot-time flags `-p` and `-a` perform the same read-only check
as `-n`. A damaged volume returns status 4 for operator-directed
recovery.
A valid checkpoint header can identify the format when the other
slot's header is damaged. If both slots have valid headers from
different format families, the kernel refuses the mount and the checker
reports corruption and refuses repair or salvage. This check also
recognizes intact headers that claim more space than the device exposes.
The mount probe
reuses the first signature and reads the alternate signature before
allocating a scratch page for full cross-format validation.
A fresh v2 image with a sequence-zero checkpoint and an
unused, zeroed second slot is clean. On payload damage, the read-only
check reports every affected file and visible range on v1. On checkpointed
images it reports each affected retained checkpoint, inode slot, and visible
logical byte range. It resolves the escaped path from that checkpoint's
namespace. It also identifies the newest checkpoint with a complete
payload set when one survives. A shared damaged allocation can appear under two paths if the
file or one of its parent directories was renamed. The scan continues
after a payload read returns `EIO` and returns status 8 if any such read
failed, including when checksum or codec failures are also found.

`fsck.compressfs --repair-copy OUTPUT SOURCE` verifies v2 through v4 storage
and publishes a new image under an unused name. It selects the newest
checkpoint whose metadata and all referenced payloads verify. If payload
corruption or a payload read returning `EIO` is confined to the newest
checkpoint, the tool copies the older
checkpoint and reports its sequence. Changes exclusive to the damaged
checkpoint are lost from the repaired copy. Both output roots initially
describe the selected state. A verified repair returns 1. The source stays
intact, including after a failed repair. If a device read returns
`EIO` for one checkpoint slot or metadata bank, copy recovery reports
the unreadable slot and can proceed from the other checkpoint once its
payloads verify. The read-only checker also examines the surviving
checkpoint and its payloads, reports its findings, and returns status 8
for the unreadable checkpoint. In-place repair stops at the read error.

If neither checkpoint has a complete set of readable payloads,
`fsck.compressfs --salvage-copy OUTPUT SOURCE` can use the newest
structurally valid checkpoint. It preserves the namespace and logical
file sizes and replaces corrupt or unreadable (`EIO`) extents with sparse holes. The command
reports each lost logical byte range with its quoted, escaped path
and zero-based inode slot. Unlinked inodes have only a slot identifier.
The checker publishes a verified copy under an unused name. A successful salvage
returns 1. Conflicting checkpoint metadata and other operational errors still
require separate recovery. `--repair-copy` preserves complete
payloads when a fully readable checkpoint is available.

`fsck.compressfs --repair-in-place SOURCE` restores checkpoint
redundancy directly on a detached regular image or unmounted block
device. It takes an exclusive advisory lock on regular files and
an exclusive device claim on block devices. Detach any loop device
backed by a regular image before repairing that image by path.
The checker verifies the selected root and payloads before writing,
publishes a metadata-only checkpoint to the alternate slot, then
reopens and verifies both roots. The selected root and its payloads
survive interrupted publication. Recovery from the older checkpoint
discards changes unique to the damaged checkpoint. Use `--repair-copy`
to preserve the source. In-place repair returns 1 after a verified
repair and 0 if the image is already clean.
An indexed in-place repair requires both checkpoint slots to be
readable. It also refuses to overwrite an intact checkpoint header
whose committed capacity exceeds the visible backing size. Restore
the original device geometry before attempting an in-place repair.
Fixed-layout volumes also reject a writable mount or offline mutation
when a valid checkpoint extends beyond the backing device. Read-only
inspection can still use the older checkpoint if it fits.

### Recover after a failed checkpoint flush

On a mount that has halted writes, capture the root space report with
`cfsstat MOUNT` and the I/O counters with `cfsstat --io MOUNT`.
`checkpoint_error` preserves the device errno and
`checkpoint_error_stage` identifies the publication step. Stage 4
failed before the new slot was written. Stage 6 failed after the slot
write, so either the old or the new checkpoint can survive.

Unmount the volume and check it with `fsck.compressfs -n SOURCE`.
Use `mkcompressfs --v4 inspect SOURCE`, with the matching format selector,
to see the recovered sequence. Inspect describes metadata, so use the
checker to verify payloads before resuming writes. If redundancy or
payloads are damaged, use the copy recovery commands above to preserve
the source. A subsequent writable mount starts from the recovered
checkpoint and can publish new updates.

`mkcompressfs --v2 verify IMAGE` opens an unmounted image read-only with
a shared advisory lock. It reports the selected sequence and the number
of valid roots, checks each unique referenced payload by CRC and codec,
and reports the image offset of a bad payload. Payloads reachable only
from an older retained root are included. A fresh or recovered image may
have one valid root. The verifier treats a valid surviving root as a
successful verification.

## Release older checkpoint allocations

Run `mkcompressfs --v4 reclaim DEVICE_OR_IMAGE` with the volume's format
selector after unmounting the device or detaching the image. This verifies
the retained checkpoints and payloads, then publishes the current snapshot
again if the older checkpoint holds exclusive allocations. The operation
requires no free payload blocks. Both recovery checkpoints then describe
the same file contents, so the superseded generation can no longer be used
for recovery. The command reads back both checkpoints before reporting
the released bytes. It skips publication if there are no allocations
to release.
If checkpoint redundancy is degraded, run `fsck.compressfs` and
restore redundancy before reclaiming space.

## Grow a detached volume

After enlarging the backing storage, run
`mkcompressfs --v4 grow DEVICE_OR_ENLARGED_IMAGE` with the appropriate
v2, v3, or v4 selector. Unmount the block device or detach all loop
devices before growing a regular image by path. The command verifies
the retained checkpoints and their payloads, then publishes a
metadata-only checkpoint using the aligned backing capacity. Until that
publication, the mount uses the old capacity. The tool reopens both
checkpoints and confirms the new geometry before reporting success.
Both checkpoints can
remain valid with different capacities. Readers validate each against
its own recorded limit and require capacity to be nondecreasing across
the retained pair. Existing payloads stay in place.
After an interrupted run, repeat the command with the same backing size.
If the larger checkpoint is already present, the tool verifies the
volume and exits successfully without publishing another checkpoint.

Use a kernel module and tools that support this operation before
enlarging the backing storage. Older builds required each checkpoint
capacity to equal the device length.

## Reclaim host space from a detached image

`mkcompressfs --v4 trim-image IMAGE` punches holes in data ranges free in
both retained checkpoints. Use the image’s version selector. The tool
preserves image length, metadata, and both checkpoints. It rejects
degraded checkpoint metadata. The host filesystem must support hole
punching. The output counts the free bytes covered by the operation,
including ranges that were already holes. Detach the image from any loop
device before running the command.

Use `mkcompressfs --v4 trim-device DEVICE --force` for an unmounted block
device with discard support. The command holds an exclusive block-device
claim and submits only ranges free in both checkpoints. Run `reclaim`
first to release space held solely by the older checkpoint. Discarded
bytes report the ranges accepted by the device. Readback contents and
physical space reclaimed depend on the device.

## Grow a detached image by copying

`mkcompressfs --v2 grow-copy IMAGE OUTPUT CAPACITY` creates a new
sparse image with a larger capacity in bytes, aligned to 4096.
Use `--v3` or `--v4` for a newer image. The copy preserves the source UUID, both
retained checkpoint sequences when present, and all payloads referenced
by those checkpoints. The tool checks the stored checksum while copying
each source payload and verifies the destination checkpoints and decoded
payloads before publishing the new image. It reopens the staged image
and requires the expected checkpoint count and newest sequence.
A degraded source requires repair first.
The source image and any existing destination are preserved. The
filesystem's inode and extent count limits still apply after growth.

## Native writable baseline

A v2 read-write mount can transition to read-only with a filesystem
remount. The VFS rejects the transition while a file is open for
writing. The filesystem stops recompression and drains staged writes
before allowing the transition. A failed commit returns `EIO`.
An originally writable mount can resume with a read-write remount if
the device still permits writes and no commit failure has halted the
mount. An initially read-only mount requires a fresh writable mount.
Mountinfo reports the configured `writeback`, `recompress`, and
`read_workspaces` options. An idempotent remount can replay them.

A read-write v2 mount supports overwrite, append, sparse extension, shrink,
and sync of existing files. A write can stage up to eight adjacent 128 KiB
chunks in one checkpoint. The maximum accepted length is 1 MiB less the
starting offset within the first chunk. Space exhaustion can shorten the
batch to the prefix that fits. If no chunk fits, the write returns `ENOSPC`.
A commit writes raw copy-on-write data, the new
snapshot, and a checkpoint with flushes on both sides of checkpoint
publication. In-place metadata changes, file creation, directory operations
that change the namespace remain outside v2. Foreground writes commit
synchronously by default.

Writable mounts support private mappings, including anonymous copy-on-write
pages, and shared read-only mappings through a read-only descriptor. The
kernel's read-only file mapping helper rejects shared mappings that could
write to the file. Buffered writes and hole punches invalidate affected
file-backed pages before publication. Shrinking also revokes private pages
wholly beyond the new EOF.

## Deferred writeback

Pass `writeback` when mounting v2 read-write to enable asynchronous
commits. Rust prepares the complete replacement payload, metadata, and
checkpoint, and reserves their space before reporting a successful write.
The mount accepts one pending batch at a time. A subsequent write waits
for publication to finish before reserving the slot. The worker is queued as
soon as the batch is accepted. `fsync`, `fdatasync`, `syncfs`, freeze, and
unmount drain it immediately. `O_SYNC`, `O_DSYNC`, and truncate use
synchronous commits.

A buffered write becomes visible to reads before its checkpoint is durable.
Reads populate the page cache from a bounded staging buffer while a job is
pending. The staged payloads cover at most eight chunks and the cache
holds clean pages. A writeback error is reported through the VFS error cursor,
freezes further mutation, and keeps the accepted bytes visible in RAM
until unmount. Recovery selects a durable checkpoint. This mode uses the
same wire format and reserves payload allocation before returning success.
Dirty-folio writeback, combining separate system calls into one checkpoint,
and writable mappings are outside this implementation. Background recompression yields while the slot is occupied.

## Online recompression

Pass `recompress=60` when mounting v2 read-write to enable the worker on
kernels built with Zstd compression support. Omit the option or use zero
to disable it. Positive values specify the cold interval in seconds, up to
86400. Buffered reads, writes, truncate operations, and mmap faults that
load a folio reset the file's idle timer. Reads through already mapped
pages run without a filesystem callback. Active buffered reads also
defer background selection and publication across the volume. The first Zstd level-10 pass waits for the shorter of five
seconds and the configured interval. Level 19 is eligible after the full
interval. Configuration is fixed for the lifetime of the superblock.

The worker handles up to eight candidates per run. It stops starting new
candidates after 20 ms, yields between attempts, and polls again after
100 ms if the batch limit or time budget was reached. A run with no
ready work or a contended snapshot lock backs off for one second.
The worker releases the snapshot lock while encoding and checks the
current extent identity, visible length, file
size, and cold eligibility before committing. It keeps a replacement only
if it saves allocated blocks. With more than one raw chunk free, it
reserves that much space for foreground allocation. At or below that
threshold it can still reclaim space, provided it leaves one data block
free. The replaced allocation stays pinned by the prior checkpoint
until the next publication. When a scan finds no ready candidate and
the latest checkpoint is still the worker's replacement, the worker
can publish an identical snapshot to release the remaining pins. This
metadata-only commit runs only when it releases blocks and there are
no foreground mutations or staged writes.
An encoding-only commit preserves file bytes, size, and modification time.
The worker drains before unmount. The cold policy uses one timer per file
and in-memory attempt history. If a kernel allocation fails during
candidate decoding, encoding, or preparation, the worker can retry after
its normal backoff. A reclaim checkpoint that could not allocate its
metadata is retried while the source checkpoint is still current.

## Test coverage

`cargo test` covers offline image operations across separate processes,
advisory locking, sparse writes, boundary overwrites, full-space shrink,
retention of both recovery roots, and Zstd recompression. The in-memory
device models volatile and stable bytes and injects failures before,
after, and during a torn operation at each commit boundary. A successful
commit must survive recovery. A failed transaction must recover a
complete old or new version of the data. The QEMU suite covers both
format versions. For v2 it checks raw and Zstd reads, sparse and
truncate-generated zeros, checkpoint fallback, checksum and UUID errors,
and conflicting physical allocations across checkpoints. The writable VM case
covers cache invalidation, cross-boundary writes, concurrent append, truncate,
sync, remount, and ENOSPC. The batch case verifies the accepted prefix on a
copy fault and on ENOSPC, and confirms eight chunks share one checkpoint. The online case verifies that hot reads postpone
compression, both Zstd passes save blocks, and decoded bytes and modification
times survive remount. The separate power-cut test kills QEMU after guest
`fsync` without unmounting and retrieves the expected bytes through the host
image tool, including an extent compressed by the guest kernel. The injected-error VM rejects a block write to the new checkpoint
and verifies that `fsync` fails, the frozen mount retains staged reads, and
the offline tool sees the previous checkpoint. The in-memory fault model
covers intermediate commit boundaries independently.
