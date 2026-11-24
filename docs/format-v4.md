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
mapped 128 KiB chunks. The inode table still has 256 slots. A snapshot
continues to be rewritten in full on each commit. Larger metadata
banks increase the capacity ceiling while leaving metadata write
amplification as a scaling limit.

Use `mkcompressfs --v4 format IMAGE CAPACITY UUID [NAME ...]` for a new
image and the same `--v4` selector for subsequent offline commands.
The checker automatically recognizes v4 checkpoints. Growth preserves
the format and its reserved geometry.
