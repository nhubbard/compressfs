# CompressFS v3 namespace

V3 uses the [v2 checkpoint, metadata-bank, extent, and payload layouts](format-v2.md).
The checkpoint version field at byte offset 8 is 3. Both retained
checkpoints must have the same version. Format v3 explicitly when
creating an image. There is no in-place conversion from v2.

File records are in inode-key order. A new record is appended, and
its zero-based record index is its permanent extent key. VFS inode
numbers are this index plus two. Names are unique byte strings and
may appear in any lexical order. Readdir follows inode-key order.
Recovery accepts a larger namespace in the newer checkpoint when
the older namespace is an exact prefix of names in the same order.
The shared extent validator continues to check payload ownership and
overlaps across both roots.

```sh
tool=target/release/mkcompressfs
"$tool" --v3 format build/example-v3.cfs 2097152 f384df0ea30e48a584d13a47c6234aa0 z
"$tool" --v3 create build/example-v3.cfs a
"$tool" --v3 verify build/example-v3.cfs
```

The offline tools can append empty files to a detached image. V3
mounts support reading and writing those files. Creation on a live
mount, unlink, rename, and nested directories still require VFS and
on-disk work. V3 currently uses the same fixed ownership and mode
policy as v2 and retains its 256-file and 4096-extent limits.
