# CompressFS v3 namespace

V3 uses the [v2 checkpoint, metadata-bank, extent, and payload layouts](format-v2.md).
The checkpoint version field at byte offset 8 is 3. Both retained
checkpoints must have the same version. Format v3 explicitly when
creating an image. There is no in-place conversion from v2.

Records are in inode-key order. A record's zero-based index is its
extent key for that inode's lifetime. VFS inode numbers are this index
plus two. Byte 17 is three for a directory. Bytes 18–19 contain a
little-endian parent key, with zero denoting the implicit root and
other values denoting a directory record index plus one. Directories
have no payload or extents. The validator checks parent types and
cycles. Names are unique within each directory and may appear in any
lexical order. Readdir follows inode-key order for immediate children.
Recovery requires the newer checkpoint to retain at least as many
inode keys as the older one. Names can differ at the same key after
rename. Earlier development builds that required identical names in
both checkpoints cannot mount every image containing a rename.
The shared extent validator continues to check payload ownership and
overlaps across both roots.

Bit 31 of the snapshot extent-count word selects 100-byte file
records. The low 31 bits contain the extent count. The first 88 bytes
of each file record retain the original v3 layout. Offsets 88 and 92
store the UID and GID as little-endian u32 values. Offset 96 stores
permission and special mode bits as a little-endian u16. The final
two bytes are reserved and zero. Original 88-byte v3 records remain
readable and default to UID 0, GID 0, and mode 0644. Creation converts
an original snapshot to the extended representation in one checkpoint.

Bit 30 is valid together with bit 31 and selects 108-byte records.
The u64 at offset 100 holds Unix ctime in nanoseconds. For the
earlier record widths the reader derives ctime from mtime. Writes and
truncation update ctime. Background recompression preserves it.

Bit 29 together with bits 30 and 31 selects 116-byte records. The u64
at offset 108 holds Unix atime in nanoseconds. Earlier records default
to an atime of zero. Regular-file attribute updates publish this record
width. Explicit atime and mtime updates may use `UTIME_NOW` and
`UTIME_OMIT`. Explicit times must fit nonnegative signed 64-bit
nanoseconds. Ordinary reads do not change atime.

```sh
tool=target/release/mkcompressfs
"$tool" --v3 format build/example-v3.cfs 2097152 f384df0ea30e48a584d13a47c6234aa0 z
"$tool" --v3 create build/example-v3.cfs a
"$tool" --v3 verify build/example-v3.cfs
```

The offline tools can append empty files to a detached image. On a
writable v3 mount, the root directory is owned by root with mode 0755
and supports directory and regular-file creation. Use `--v3 mkdir IMAGE
PATH` and `--v3 create IMAGE PATH` to populate a detached image. The
kernel writes and flushes the
checkpoint before instantiating the directory entry. Newly created
files retain the mode and owner assigned at creation. A root-directory
fsync also drains queued writes. The `vm-create-fault` probe verifies
recovery after a failed checkpoint write.

A v3 file or directory can be renamed within or across directories.
Moving a directory moves its subtree, and replacing a directory
requires an empty destination. The rename commits before the VFS
moves the directory entry. Existing descriptors keep the original
inode. The detached image tool provides `--v3 rename IMAGE OLD NEW`
for an unused destination. A bare new name stays in the original
parent. A path containing a slash is relative to the image root. The
`vm-rename-fault` probe checks that a failed checkpoint write leaves
the old name intact.

A pair of existing names can be swapped with `RENAME_EXCHANGE`.
Both name changes are written in the same checkpoint. Inode numbers,
ownership, and payloads stay with their original files. The detached
image tool provides `--v3 exchange IMAGE FIRST SECOND`.

Writable v3 regular files support `chmod` and `chown`. The changes
commit before the in-memory attributes are updated. Writes invoke the
VFS privilege-removal checks before changing file contents.

The detached image tool supports `--v3 remove IMAGE NAME`. It writes a
retired inode record with byte 17 set to one and every other byte zero,
and drops that inode's extents from the new checkpoint. Recovery
continues to validate and pin payloads reachable from the older root
until it rotates out. Readdir skips retired records while keeping their
directory cookies. Creation appends a fresh key while the table has
room. When the table is full, creation can reuse a retired key after
the previous inode has been evicted. Recovery accepts a retired key
becoming live only as a new empty file. An orphan with an open descriptor
cannot be reused.

Live unlink, `rmdir`, and replacement rename commit an orphan
record. Byte 17 is two for a regular file and four for a directory.
The name and parent are cleared, and the record retains its attributes
and any payloads. An open file descriptor can continue using the original
key. Replacement rename orphans the destination in the same checkpoint
that moves the source name. `rmdir` rejects a directory with children.

Final inode eviction queues retirement on a background worker. Open
orphans retain their payloads and count toward volume storage accounting.
If the older checkpoint still references retired orphan data, cleanup
publishes the retired state again before making those data blocks
reusable. This also works when there is no free data space. A writable
mount resumes interrupted retirement or checkpoint rotation. A
read-only mount leaves both checkpoints untouched. The snapshot is
limited to 256 inode slots and 4096 extents. Writable `statfs` counts
retired slots as available. Earlier development builds must
be upgraded before using images with directories, orphan records, or
reused records.
