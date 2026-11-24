# CompressFS v4 checkpoint geometry

V4 retains the [v3 namespace](format-v3.md) and
[v2 transaction protocol](format-v2.md#commit-recovery-and-allocation).
It stores version 4 in the checkpoint version field. Within a volume,
the two checkpoints must agree on the format version.

| Region | Offset in bytes | Size |
| --- | ---: | ---: |
| Checkpoint slot 0 | 0 | 4096 |
| Checkpoint slot 1 | 4096 | 4096 |
| Metadata banks | 8192 | 3 × 8 MiB |
| Aligned data allocations | 25174016 | Remaining volume capacity |

The checkpoint selects bank `8192 + (sequence % 3) * 8388608`.
Offsets into the reserved prefix are invalid for payloads. The extent
limit is 131072 per checkpoint, which covers up to 16 GiB of fully
mapped 128 KiB chunks. The inode table still has 256 slots.

The kernel builds and validates a full snapshot for every commit. Once
an older bank rotates out of the retained checkpoint pair, the mount
can compare the next snapshot against that bank's cached contents.
It writes changed blocks, including any final block whose padding
is unknown, before the metadata flush. After mount it writes the
first target bank in full because its contents are unknown. Insertion
can still shift large parts of the snapshot and require rewriting them.

Use `mkcompressfs --v4 format IMAGE CAPACITY UUID [NAME ...]` for a new
image and the same `--v4` selector for subsequent offline commands.
The checker automatically recognizes v4 checkpoints. Growth preserves
the format and its reserved geometry.

To migrate a detached v2 or v3 image, run
`mkcompressfs --v3 upgrade-v4 IMAGE OUTPUT`, using `--v2` for a v2
source. The tool creates a new sparse image and increases its total
length by the size of the additional reserved metadata area. Usable
data capacity, the UUID, inode keys, and retained checkpoint sequences
are preserved. Payloads are relocated by the same offset in both
checkpoints, including payloads shared by both roots. The tool verifies
the source and the completed copy before publishing it.
