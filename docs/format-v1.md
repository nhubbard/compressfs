# CompressFS on-disk format v1

All multibyte integers are unsigned and little-endian. Byte offsets start at
the beginning of the block device. The declared image length is a multiple of
4096 and must fit on the device. A larger device may have unused space after the
declared image.

```text
64-byte header | entry table | extent table | padding | Zstd frames | padding
                                                  ^                  ^
                                           4096-byte boundary   end aligned
```

The image tool writes zero padding. Padding is ignored by readers. All reserved
fields and unused name bytes must be zero. CRC32 uses the IEEE polynomial,
with reflected polynomial `0xedb88320` and conventional all-ones initialization
and final XOR. The CRCs detect accidental corruption. They provide no
authentication against an image producer.

## Header

| Byte offset | Bytes | Field |
|---:|---:|---|
| 0 | 8 | Magic `43 46 53 5a 53 54 44 00` (`CFSZSTD\0`) |
| 8 | 4 | Format version, 1 |
| 12 | 4 | Logical chunk size, 131072 |
| 16 | 4 | Compression algorithm, 1 for Zstd |
| 20 | 4 | Number of root entries, at most 4096 |
| 24 | 4 | Total number of extents, at most 65536 |
| 28 | 8 | Declared image length in bytes |
| 36 | 4 | Metadata length, exactly `64 + entries * 88 + extents * 24` |
| 40 | 4 | CRC32 of both tables, bytes `[64, metadata_length)` |
| 44 | 16 | Reserved |
| 60 | 4 | CRC32 of header bytes `[0, 60)` |

## Root entry records

The root inode is implicit and has inode number 1. Entry index `i` denotes
inode number `i + 2`. Entries must appear in strictly increasing raw-byte
name order. Names are 1–63 bytes and exclude NUL, slash, `.` and `..`.
They need not be UTF-8. Directory entries describe empty directories.

| Record offset | Bytes | Field |
|---:|---:|---|
| 0 | 1 | Kind, 1 for regular file or 2 for directory |
| 1 | 1 | Name length |
| 2 | 6 | Reserved |
| 8 | 8 | Logical size, zero for directories |
| 16 | 4 | Index of the first extent, or the current extent cursor for an empty entry |
| 20 | 4 | Number of extents, exactly `ceil(logical_size / 131072)` |
| 24 | 64 | Name bytes followed by zero padding |

The driver synthesizes uid and gid 0, Unix-epoch timestamps, file mode 0444,
and directory mode 0555. Regular file `st_blocks` is the per-file compressed
byte count rounded up to 512-byte units. Files can share a physical sector
at a frame boundary, so summing this field can overcount sector usage.

## Extent records

The extent table begins immediately after the root entry records. Each
entry consumes the next contiguous run of extent records in logical order.
Every extent belongs to exactly one entry. For file offset `x`, the extent
index is `first_extent + floor(x / 131072)` and the decoded byte offset is
`x % 131072`.

| Record offset | Bytes | Field |
|---:|---:|---|
| 0 | 8 | Device byte offset |
| 8 | 4 | Stored byte length, 1–132096 |
| 12 | 4 | Decoded byte length, 1–131072 |
| 16 | 4 | CRC32 of the stored frame bytes |
| 20 | 4 | Reserved |

Frames are packed consecutively with no per-extent alignment. The first
begins at the metadata length rounded up to 4096. The last ends at the
declared image length after rounding up to 4096. Without extents, the
declared image length is the aligned metadata length. Each stored extent is
one ordinary Zstd frame with no external dictionary, an explicit content size
equal to the decoded length, and a window at most 128 KiB. The final chunk
of a file may be partial. Any other chunk must decode to 128 KiB.

Mount validates table checksums, names, counts, logical sizes, and the
canonical physical layout before exposing the root. Payload CRCs, frame
structure, and decoded length are checked on a page-cache miss that needs
the corresponding extent. A device or payload read failure results in
`EIO`. Invalid header or table content yields `EUCLEAN` at mount, and a
device that cannot supply a 4096-byte filesystem block yields `EINVAL`.
