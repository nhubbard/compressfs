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
```

Use a fresh nonzero 16-byte UUID for each independent image. Formatting
takes a fixed image capacity in bytes, a 4096-byte multiple. Mutating
commands commit one transaction and flush it before success. Writes take
up to 2 MiB of input per command. New writes use raw extents. Explicit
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
| 32 | 8 | Image capacity, equal to device length |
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

## Native writable baseline

A read-write v2 mount supports overwrite, append, sparse extension, shrink,
and sync of existing files. Writes finish synchronously and may return a short
count at a chunk boundary. A commit writes raw copy-on-write data, the new
snapshot, and a checkpoint with flushes on both sides of checkpoint
publication. In-place metadata changes, file creation, directory operations
that change the namespace, writable-mount mmap, and online recompression
remain outside this baseline. The batch scheduler, page-cache dirty writeback,
and adaptive compression policy are planned separately.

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
covers cache invalidation, short boundary writes, concurrent append, truncate,
sync, remount, and ENOSPC. The separate power-cut test kills QEMU after guest
`fsync` without unmounting and retrieves the expected bytes through the host
image tool. That test exercises abrupt guest termination. The fault model
covers intermediate commit boundaries independently.
