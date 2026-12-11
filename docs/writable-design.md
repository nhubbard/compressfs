# Phase 5 · Writable CompressFS design

The [offline v2 image engine and wire format](format-v2.md) implement
checkpoint recovery, extent allocation, and synchronous transactional image
operations. The native v2 module now supports synchronous writes and
truncate, opt-in asynchronous commits of up to eight chunks, and opt-in
background recompression. The asynchronous path stages one batch from a
single write and keeps clean page-cache folios. Dirty-folio writeback,
batching across system calls, and scheduling budgets remain future work.

The first writable milestone is buffered append and overwrite of existing
regular files on disposable v2 images, with sparse extension, shrink, and
durable file size. The initial namespace comes from mkfs and stays fixed.
Directory mutations and shared writable mmap follow in separate milestones.
Direct I/O, DAX, deduplication, and in-place conversion from v1 are outside
this design. A v1 image keeps its read-only mount path.

## Format and state

- Use a distinct v2 format with two fixed, disjoint, 4 KiB checkpoint slots
  outside the allocator's usable region. Each slot records its slot ID,
  filesystem UUID, geometry, version and feature bits, commit sequence, and
  the location, length, and checksum of its metadata snapshot. Checksum the
  complete slot with its checksum field cleared. Use monotonically
  increasing 64-bit commit sequences and refuse mutations before wraparound.
- Start with one bounded copy-on-write metadata snapshot per transaction.
  It contains the immutable root directory, inode sizes and timestamps, a
  sparse index keyed by inode and 128 KiB logical chunk, and allocation
  state. A missing chunk is a hole. An extent records its physical range,
  stored and logical lengths, codec, checksum, and persistent extent ID.
  Use raw and single-frame Zstd codecs. Validate all references and reject
  overlapping allocations. Align allocations to filesystem blocks and
  account for padding in reservations and space statistics. Move to
  copy-on-write metadata trees only when snapshot cost warrants it.
- Track in-memory dirty epochs separately from durable extent IDs. A dirty
  epoch identifies a buffered mutation of a chunk. An extent ID identifies
  a particular committed encoding. Key decoded buffers by inode, chunk,
  and extent ID. Each in-flight reader or compressor retains its mapping
  reference until it stops using the physical location.
- Track free, allocated, and retired ranges. During a transaction reserve
  new payload and metadata space before I/O. A range referenced by either
  retained checkpoint or by an in-flight operation stays out of the
  allocator. The snapshot must carry enough information to reconstruct
  that exclusion after a crash. Initially, reclaim a retired range only
  in a later transaction, after checkpoint rotation and reader release.
  Reserve permanent space for the two checkpoint slots and a separate
  commit reserve sized for the worst-case metadata snapshot.

## Shared writable mappings

Indexed writes currently invalidate clean cached folios before
publishing replacement extents. A shared read mapping can fault the
new bytes back in after a buffered write. Shared write permission stays
disabled, including upgrades through `mprotect`.

Shared writable mappings need a different source of truth for each
dirty chunk. The page cache must serve both mapped and syscall reads
until the dirty data is committed. Use the VFS page-fault freeze guard
and mapping invalidation lock to coordinate `page_mkwrite` with
truncate and hole punch. Reserve space for a worst-case chunk and its
copy-on-write metadata before granting write permission. The fault
path needs to recheck that the folio still belongs to the inode and
lies within EOF after locking it.

Writeback must write-protect dirty mappings before copying their
bytes, using the kernel folio dirty/writeback helpers. Merge dirty
folios with the committed chunk while respecting EOF. Drop folio locks
before waiting for checkpoint publication and keep a reference to
the writeback snapshot until the new root is installed. A store that
redirties the folio during I/O belongs to a later writeback epoch.
Clear writeback state only for the completed snapshot and report
errors through the mapping's writeback error sequence.

Buffered writes, truncate, and punch must drain or merge overlapping
dirty epochs before invalidating folios. Never wait for a folio while
holding the checkpoint lock when its writeback needs that lock.
`fsync` and `msync(MS_SYNC)` must wait for the checkpoint covering
their dirty range. Freeze and remount read-only must stop new dirtying
before draining outstanding epochs. Check the folio writeback and
fault callbacks on both supported kernel lines before enabling shared
write permissions. Qualify crossing a chunk boundary, concurrent
mapped and buffered access, truncate, punch, ENOSPC, and abrupt
shutdown after a successful sync.

## Persistent extended attributes and ACLs

Indexed volumes currently expose generated accounting attributes. For
persistent attributes, add an index rooted in the checkpoint and keyed
by inode number and full attribute name. Store small values in the
leaf and place larger values in separately checksummed blocks. Record
the exact value length and validate every node, block range, and name
before reading or allocating. Apply the Linux xattr name and value size
limits at the VFS boundary and at decode time. Keep accounting names
reserved and synthesize their values as before.

The leaf codec uses `CFSXAT01` and the directory leaf's checksummed
slot framing. Rows are strictly ordered by inode number and raw name.
A row contains a 64-bit inode, a 64-bit value offset, a 32-bit value
length, a 32-bit value checksum, a 16-bit name length, and two reserved
zero bytes, all little-endian. The name follows the prefix. An offset
of zero means the value follows the name inline and the value checksum
field is zero. The leaf checksum covers inline bytes. Inline values
range from zero to 1,024 bytes. Larger values use a separate aligned
allocation up to 65,536 bytes. Their checksum covers the exact value
length, and allocation claims cover the block-rounded range.
Read-only fsck verifies attribute-capable checkpoint pairs, including
inode ownership, checksums, and allocation conflicts across retained
checkpoints. Repair can rebuild a damaged peer in place or publish a
verified copy with the surviving attribute allocations.
`mkcompressfs --indexed verify-checkpoint` verifies the selected
generation, including its attribute data. Offline inspection and
`cfsstat` include attribute metadata in space totals. Offline trim
verifies both retained generations before discarding free ranges.
Offline grow and reclaim preserve the current attribute root when
publishing a successor checkpoint. Offline ownership changes also
preserve the attribute root. Apply permission-bit changes to an inode
with an access ACL on a mounted volume so chmod updates the ACL too.
Offline recompression reserves only blocks free in both generations,
including their attribute pages and external values in the allocation map.
Offline file reads, directory listings, and per-file accounting also
validate the selected generation's attribute tree.
The indexed
formatter's experimental `--attribute-format` option creates two
attribute-capable checkpoints. It imports `user.*` attributes, visible
`trusted.*` attributes, and POSIX access and default ACLs once per inode.
When mounted writable, default ACLs are inherited as part of the
checkpoint that creates a file or directory.
Salvage copies preserve inline values and
relocate verified external values. They report and omit damaged
external values. Attribute-capable volumes mount
with mandatory allocation verification, including read-only mounts.
Mount checks the attribute index and external values in each retained
generation. On those mounts,
`getxattr` and `listxattr` expose persistent `user.*` attributes on
regular files and directories alongside the accounting names. Writable
mounts also support setting, replacing, and removing `user.*` attributes.
Persistent `trusted.*` attributes use the same storage and honor VFS
permission checks. Listing hides their names without `CAP_SYS_ADMIN`.
Each mutation rebuilds the index and publishes its root with the
inode's ctime. Unchanged external values retain their existing blocks.
The kernel batches rebuilt attribute and inode pages before the
checkpoint preflush. The 4 KiB-sector NVMe probe checks that an inline
mutation submits one metadata write window and one checkpoint window.
Directory creation batches inherited ACLs with the inode and directory
pages. Directory removal and orphan reaping batch attribute retirement
with their other metadata changes.
Extent path edits and namespace operations can reuse verified attribute
claims when the root stays unchanged. A compact owner list checks that
each attribute still belongs to an inode of the same type and that any
access ACL still agrees with the inode mode.
The I/O report exposes `indexed_attribute_validation_pages` and
`indexed_attribute_claim_reuses` to measure this path. The VM probe
checks that a payload edit, hard link, rename, and unlink advance the
reuse count without adding attribute validation reads.
File writes preserve the attribute tree, and inode retirement removes
its attribute records in the same checkpoint. The kernel refuses
volumes with unsupported persistent attribute namespaces, including
`security.*`. Offline inspection and recovery can still verify and
copy the stored values. Supporting LSM labels requires publishing the
labels from `security_inode_init_security` in the same transaction
that creates the inode and its directory entry.

`make vm-indexed-attributes` exercises normal mutations and injects an
I/O error at each checkpoint flush. It checks the live value, ctime,
and write-frozen state after the error. Offline fsck and a fresh guest
verify the recovered volume. A preflush error preserves the original
generation. After a final-flush error either whole generation can
survive, with matching attribute bytes and ctime.
The normal mutation probe records mounted and offline SQLite samples of
the same generation and compares them with `cfsstat --check-space`
while the older slot still references a replaced external value.
Use the guest-compatible `GUEST_FSCK_RUNTIME` from the full VM
workflow when the host's SQLite runtime requires a newer CPU than
the guest exposes.
The same target also kills QEMU immediately after a successful xattr
replacement and fsync, with the filesystem still mounted. Offline
fsck and a fresh guest require the new external value and its ctime
to be present.

The attribute-capable header keeps the extended indexed magic and
stores `CFSATTR1` at byte 72 followed by a little-endian 64-bit root at
byte 80. A zero root denotes an empty attribute index. Remaining
reserved bytes stay zero, and the checkpoint checksum covers the tag
and root. A nonzero root must be aligned, in bounds, and distinct from
the inode, directory, and extent roots. The existing indexed loader
rejects either intact slot with nonzero
unknown fields, even if the peer would otherwise mount. That behavior
must hold for both older modules and older offline tools.
`mkcompressfs --indexed convert-copy SOURCE OUTPUT --attribute-format`
verifies the source and publishes both slots in the new representation
with empty attribute roots. It preserves both source generations when
present. A freshly formatted source with only its initial checkpoint
gets a second slot referencing the same roots. Fault tests
must also present the old reader with one new slot and one old slot.

Attribute updates need the same copy-on-write publication and flush
ordering as inode changes. Publish the new attribute root and the
inode's ctime together. Claim variable-length value blocks as well as
index pages in both retained roots. Transaction validation now includes
these claims in the same allocation map used for extents and namespace
metadata. Keep attributes attached to the
inode across rename, hard links, and unlink with a live descriptor.
Release their claims when the orphan is finally removed. Extend
fsck, space inspection, trim, repair, and salvage to check attribute
ownership and preserve all values they can verify. A failed set or
remove must leave the previous root and record readable.

Implement Linux namespace permissions and create/replace semantics
through VFS xattr handlers. POSIX ACLs build on that storage but
require an atomic update of the stored ACL and the inode mode. Default
ACL inheritance must publish the child's access ACL and mode with the
new directory entry. Validate ACL encoding and use the kernel ACL
permission and caching helpers. Exercise file creation, chmod,
ownership changes, and restart with an ACL, including failure before
checkpoint publication. Add archive and recursive-copy tests once
attributes are persistent so those paths verify actual round trips.

Offline verification checks the Linux POSIX ACL version, entry order,
permission bits, and inode type. Access ACLs must agree with the inode's
permission bits, including the group-class mask. With kernel POSIX ACL
support enabled, read-only mounts enforce access ACLs through Linux VFS
and expose stored ACLs through its ACL interface. Writable mounts enforce
the same rules and use Linux's inheritance helper before allocating the
new inode. Access and default ACL edits use the VFS ACL handlers.
An access ACL edit publishes the ACL, the effective inode mode, and
ctime together. For inodes with an access ACL, chmod stages the ACL
mask and inode mode in the same checkpoint.
`make vm-indexed-acl-recovery` injects both flush failures during
chmod and separately kills QEMU after successful chmod and fsync.
Offline fsck and a fresh guest verify that the ACL mask, inode mode,
and ctime come from the same recovered generation.
`make vm-indexed-attribute-tools` uses GNU `cp -a` and tar with ACL
and xattr preservation enabled. It verifies both copies after remount,
including hard-link identity, file bytes, a binary user xattr, access
ACLs, and directory default ACLs. It also recompresses a raw extent
under a live attribute tree, verifies that the attribute root is
preserved, and compares file bytes from both retained generations.
It accepts the same
`GUEST_PARTITION_TOOLS` and `GUEST_FSCK_RUNTIME` settings as the
partition workflow.
`make vm-nvme-indexed-attribute-tools-4kn` runs the same workflow
on emulated 4 KiB-sector NVMe namespaces, including the corrupted
attribute fixture. It also formats a blank namespace with
`mkfs.compressfs --force --attribute-format`. The near-full fixture can
stage a replacement value but lacks space for its metadata, so the
write returns ENOSPC. After remount the original value is intact and a
smaller retry can reuse the space. It is part of
`make check-nvme-qualification`.
The qualification also runs `make vm-nvme-indexed-attribute-powercut-4kn`,
which abruptly stops the guest after syncing an xattr replacement or
ACL-aware chmod on a 4 KiB-sector NVMe namespace. A fresh guest and
offline fsck verify the committed generation.

## Buffered writes and writeback

### Preallocation and zero range

Indexed hole punching removes allocations and preserves file size.
`fallocate` preallocation and `FALLOC_FL_ZERO_RANGE` need durable
reservations for future data. A hole or a compressed zero frame alone
cannot provide the raw data space a later incompressible write needs.

Represent unwritten logical ranges explicitly and include their reserved
physical blocks in the allocation claims of every checkpoint that
references them. Reads return zero without reading those blocks. Offline
fsck validates reservation ownership, alignment, bounds, and size, and
includes the ranges when checking overlap with metadata, payloads, and
the other retained root. Gate the representation with an incompatible
format change so older tools cannot reclaim those blocks.

The allocator must also guarantee enough temporary space for a
copy-on-write replacement and its metadata. Reserve raw chunk capacity
and metadata credits before accepting the operation, including partially
covered chunks. A write can consume an unwritten reservation only if
publishing the data keeps both retained roots readable. After a crash,
an older root that describes the range as unwritten must still return
zeros even if bytes reached its reserved blocks. Test the allocator's
ownership rules for both checkpoint generations before sharing physical
storage across those two record types.

`ZERO_RANGE` needs to preserve untouched bytes at both edges. Without
`KEEP_SIZE`, it extends EOF to the requested end when needed. With
`KEEP_SIZE`, it can reserve beyond EOF without exposing the reserved
bytes. Clear affected cached folios under the mapping invalidation lock
and publish new mappings, reservations, and size in one checkpoint.
Test writes from an incompressible source after filling the rest of the
volume, repeated reservation and release, and power cuts before and
after the checkpoint slot write. Verify remount behavior, file size,
and free-space accounting against offline fsck.

### Dirty folios

Reads and writes share the inode page cache. Before admitting modified
bytes, reserve worst-case raw data allocation and metadata credits. Partial
writes initialize untouched bytes from an uptodate folio, the committed
chunk, or zeroes for holes and bytes beyond EOF. A successful buffered
write updates the visible size and dirties the copied range. Short copies
consume only the credits for accepted bytes and preserve the previous bytes
outside that range. Throttle producers through normal dirty-page accounting
and bound the writeback queue, outstanding bios, and workspace memory.

Start with base-size folios. Use VFS locked-folio and writeback transitions
with filesystem-owned compressed-chunk assembly. Evaluate iomap for
ordinary buffered helpers. A generic block mapping cannot directly
describe a packed compressed chunk. A staged writeback job pins the
committed mapping, starts writeback on its selected dirty folios, and copies
the selected bytes into a stable chunk snapshot. Clean portions come from
the pinned committed extent or zeroes. Revalidate the chunk epoch after
collecting the snapshot. Hold no folio lock over compression, bios, or a
durability flush. Use preallocated bounded staging buffers and reclaim-safe
allocation for writeback progress. Complete any folio writeback reference
exactly once, including on retry and cancellation. [Linux iomap operations](https://docs.kernel.org/filesystems/iomap/operations.html)

Use the inode mutation lock to serialize foreground buffered writes,
size changes, and the initial `fsync` implementation. Workers do not take
that lock, so foreground operations can wait for them. A separate state
lock protects per-chunk epochs and mapping references. The mount commit
mutex serializes checkpoint publication. If both internal locks are
needed, take the commit mutex before the chunk state lock, and release
the state lock before I/O. The commit path never waits for folio locks,
and a folio-locked path never waits for a commit. Verify the concrete
VFS lock order with lockdep before enabling writes.

A newer write can modify a folio after the worker snapshots it. The
worker can publish the captured bytes only in commit order, with at
most one publishing writeback job per chunk and no publication after a
size-changing operation has invalidated the job. Newer bytes remain
dirty, and their reservation survives the older completion. Truncate
takes the inode mutation lock, drains old chunk jobs, and uses VFS
invalidation for removed folios. A shrink commits the shortened size,
removed mappings, and any zeroed partial tail together. This prevents
old bytes from reappearing if the file is extended again. Reads of a
partial stored chunk extended by an explicit hole synthesize zeroes
beyond the extent's decoded length, up to the new EOF.

## Commit and recovery

1. Serialize publication and choose the slot that does not hold the
   current checkpoint. Stage raw or compressed payloads into new
   allocations. A completed device write alone does not establish
   durability.
2. Write the new metadata snapshot and wait for payload and metadata
   I/O completion. Submit a checkpoint write with `REQ_PREFLUSH | REQ_FUA`
   so earlier completed writes reach durable storage before the checkpoint
   and checkpoint completion establishes its durability. A completed
   explicit device flush before the checkpoint and another after it is an
   equivalent sequence when required by the chosen I/O API. Keep all
   referenced old storage allocated during this interval. [Linux block write cache control](https://docs.kernel.org/block/writeback_cache_control.html)
3. On successful checkpoint completion, publish the durable sequence
   and mapping to in-memory consumers. Retain replacements and old
   allocations according to the two-root and reader-reference rules.
   Complete writeback and release or transfer reservations.
4. On recovery, check both slots and validate the newest checkpoint's
   complete metadata snapshot and allocation state. Fall back to the
   older checkpoint if the newest checkpoint or metadata is torn or
   invalid. Reject the mount if neither validates. Validate payload
   checksums on read and report `EIO` on payload corruption. The
   allocator treats abandoned writes as unreferenced and honors
   live ranges from both retained checkpoints.

Payload or metadata I/O failure before checkpoint submission leaves the
current checkpoint authoritative. Record the I/O error and release
unreferenced allocations after completion. A checkpoint write or flush
failure can leave its durability uncertain. Fail the transaction, stop
further publication and allocation reuse on that mount, and require
recovery to select the authoritative checkpoint. A later operation
must never infer that an errored commit definitely reached disk or
definitely failed to reach disk.

## Persistence and space semantics

The initial `fsync` serializes foreground mutations of the inode, captures
the current write epoch, and waits for relevant dirty folios and required
metadata to appear in a durable checkpoint. Bound each transaction by
the available staging memory. An intermediate checkpoint may publish
a smaller durable size than the current in-memory size. Publish an
extending size only through a prefix that accounts for accepted
writes as committed data and genuine gaps as holes. A full-inode flush is
acceptable initially. `fdatasync` includes size and other metadata required
to retrieve the committed bytes. Reading a durable file after a crash
must yield the successful sync's bytes or a later committed version.
`O_SYNC` and `O_DSYNC` route through the same durability path before reporting
success. For future directory mutations, sync the directory for durable
namespace changes. In particular, syncing a new file alone will not be
specified as persisting its name.

Use `mapping_set_error` for writeback errors and VFS per-file error
tracking when reporting them through sync. The exact CachyOS headers
expose `file_write_and_wait_range` and `file_check_and_advance_wb_err`.
Review which helper consumes the file's error cursor before wiring them
together. Checkpoint failures must reach any sync waiter whose work
depended on that commit. [Linux VFS writeback error tracking](https://docs.kernel.org/filesystems/vfs.html)

Return a short write or `ENOSPC` before accepting an unreservable range.
Reserve the raw worst case even for compressible data. Keep metadata
headroom and enough space for checkpoint rotation so cleanup can make
progress when ordinary allocation is exhausted. Background recompression
uses surplus space only and yields immediately when foreground
reservations need it.

## Cold recompression

Initially commit raw extents and verify crash recovery. Then allow fast
compression on writeback, using raw when compression fails to save
allocated blocks. Add a bounded, low-priority queue to try Zstd level 10
on stable raw extents, and experiment with level 19 after a configurable
cold interval. Use 60 seconds as the first experiment. Record access at
the inode or file-operation level where feasible. A folio miss alone
is an incomplete signal because cached reads can keep data hot.

Queue at most one candidate per extent ID. Apply per-mount CPU,
space, and queue-depth budgets and skip small projected savings measured
in allocated blocks. A worker pins the old extent, verifies its checksum,
and encodes the same logical bytes. Immediately before adding the new
mapping to a commit, revalidate the old extent ID, clean epoch, file
size, and eligibility. Discard stale candidates. Publish an eligible
replacement through the ordinary checkpoint path. Existing page-cache
folios remain valid for this encoding-only change. Cancel and drain
workers at unmount. Track queue latency, bytes saved, skipped jobs,
compression CPU time, and foreground read tail latency.

## Implementation and acceptance order

| Milestone | Required evidence |
|---|---|
| v2 parser and offline image tools | Round-trip metadata, holes, raw extents, and checkpoint selection. Reject bad bounds, same-sequence conflicts, and overlapping allocations. Keep the v1 suite passing. |
| Userspace commit model | Simulate dropped, reordered, and torn writes at each payload, metadata, flush, and checkpoint boundary. Recover the old or new consistent snapshot and prove that no allocated range is reachable from a retained root after being reused. |
| VM buffered writes with raw extents | Byte comparisons for partial overwrites, sparse extension, truncate and re-extend, concurrent readers, short copies, and writeback under pressure. Exercise lockdep, I/O errors, forced ENOSPC, flush failure, and remount after injected power loss. |
| Durable sync and reclamation | After a successful sync, power-cut the guest and verify persisted data and size. Before sync, allow an earlier complete checkpoint. Rotate both slots repeatedly and verify that old extents are reclaimed only when safe. |
| Compression workers | Race hot writes, truncate, suspend or cancel of queued work, and cold replacement. Inject allocation and I/O failures, compare bytes after recovery, and measure CPU and storage savings under bounded load. |

Power-loss testing needs a disposable backend that can discard volatile
writes or model flush completion. A graceful reboot or a QEMU exit
alone does not establish those semantics. Use VM-only fixtures and a
fault-injection backend before exposing any v2 write mount outside the
test environment.

## Scaling beyond the v4 snapshot

A volume with 700 GB of fully mapped data needs at least 5,340,577
128 KiB chunks. Separate file tails can raise the count. At 48 bytes
per extent, the extent rows alone occupy about 244 MiB per generation.
Raising the v4 limit would retain several such buffers and physical
indexes per mount and keep validation proportional to the volume on
each write. The 256 inode slots and the persisted 16-bit parent keys
also constrain namespace scaling independently of the extent count.

A successor format should keep the two fixed checkpoint slots and
replace each flat snapshot with roots of checksummed, 4 KiB metadata
trees. Start with an extent tree keyed by inode and logical chunk and
separate inode and directory indexes. Use 64-bit inode keys for both
inodes and parents. As a lower bound, packing 84 v4-sized extent rows
in each 4 KiB leaf with a 64-byte node header would take 63,579 leaves.
Wider keys and partially filled leaves increase that count. Internal nodes
would route lookups without loading every leaf on mount. Publish
complete root pointers and the sequence in each checkpoint slot.
The metadata cache and recompression scan should use bounded memory
independent of the formatted extent capacity.

An update should reserve data and metadata blocks, write the payload
and changed tree paths, flush, publish the alternate checkpoint, then
flush again before reporting a durable result. Maintain an on-disk
physical allocation index as part of the same commit so normal
allocation avoids walking logical extents. Defer reuse of retired
data and metadata blocks until neither retained root can reach them.
On abort, only unpublished reservations can be released immediately.
An ambiguous slot write or flush freezes mutation until reopen.
Reserve enough metadata space to complete deletion and checkpoint
rotation when the allocator can no longer accept new payloads.

Before adding writable mounts, implement a userspace reader and
checker for the new roots. Validate node identity, checksum, bounds,
level, key ordering, and parent key ranges. Detect repeated references
and cycles during a full walk, and reconcile live data and metadata
with the allocation index across both roots. Use a separate output
image for migration and compare the source and destination namespace,
logical bytes, holes, and retained generations before publication.

The acceptance workload should include a sparse-backed fixture with
over 5.34 million mapped chunks and more than 256 inode slots. Verify
bounded mount memory, random reads in distant leaves, and a small
overwrite whose metadata writes scale with tree height. Inject
failures before and after each checkpoint flush and verify both
recovery and space reuse. The current v4 limit test remains the
regression gate for the existing format.

### Experimental extent nodes

The userspace extent lookup prototype reads 4 KiB little-endian nodes
through a caller-supplied block reader. Each node starts with the
eight-byte magic `CFSEXT01`, its byte offset at byte 8, a level byte
at 16, and a 32-bit row count at 20. Rows start at byte 64. Unused
bytes are zero. The last four bytes hold the IEEE CRC-32 of the
preceding bytes.

Each row starts with the 64-bit inode key and 32-bit logical chunk.
A branch row adds four zero bytes and a 64-bit child offset. Its key
is the child's first key. A 48-byte leaf row adds the 64-bit payload
offset, 64-bit generation, and five 32-bit fields for stored length,
logical length, visible length, codec, and payload CRC. The lookup
checks every row on the selected path and uses one page of scratch.
The offline walker checks every subtree, rejects repeated metadata
addresses, and streams extents in key order. Its allocation check
rejects overlaps between tree nodes and block-rounded payloads within
one extent root. Across retained roots it allows shared metadata pages
and matching immutable payloads, including clipped visible prefixes.
A complete checker must also reconcile the inode and physical allocation indexes.

The userspace builder consumes extent records in key order and writes
leaves and parent pages to a reserved metadata range as each fills.
It retains at most one pending batch of child references per level.
It refuses payloads overlapping that reservation. The caller
must withhold checkpoint publication until the complete image has
been written and verified.

The prototype locates an extent root through either of two 4 KiB
checkpoint slots at offsets 0 and 4096. The checkpoint uses magic
`CFSPG001`, a 16-byte UUID at byte 8, and 64-bit little-endian
capacity, sequence, and extent root fields at bytes 24, 32, and 40.
The optional inline inode records its 64-bit size at byte 48, name
length at byte 56, and raw name at byte 57. At byte 128, an optional
64-bit value records payload allocation bytes plus one. Zero means
the allocation total is unavailable. A reported allocation is zero
bytes exactly when the extent tree is empty. For a nonempty tree, the
reported payload allocation must leave room for at least its root page.
At byte 136, sequence zero can
record the extent metadata page count plus one. Zero means that summary
is unavailable. Byte 144 is zero for a linked inode or absent inode.
Bit 0 marks an orphan in a nonzero generation with an inode record.
The orphan retains its extent tree for verification and allocation
tracking and has no directory entry. Other flags and the remaining
unused bytes through 4091 are zero. The last four bytes hold the IEEE
CRC-32 of the preceding bytes. The sequence modulo two selects
the slot, and zero denotes an empty extent tree. Allocations start
at byte 8192. The experimental inline inode represents key 1. Multiple inodes
require separate inode and directory indexes.

The inode index leaf codec is implemented separately from the inline
checkpoint format. A `CFSINO01` page stores its own block address and
up to 84 fixed-width records sorted by 64-bit inode number. Records
hold size, allocated bytes, owner, group, link count, and type and
permissions. Inode 1 is reserved for the root directory. A regular
inode with zero links can retain data while open. The codec checks
addresses, record bounds, ordering, reserved bytes, and page CRC.
A `CFSINO02` leaf holds up to 63 records of 64 bytes. It adds signed
little-endian nanosecond atime, mtime, and ctime at row offsets 40, 48,
and 56. Legacy rows read back as epoch timestamps. The current
module and checker read both leaf types, including mixed trees.
Earlier builds cannot read timestamp-bearing leaves and may select
an older checkpoint. Use matching updated tools and module after
a timestamp update.
The `CFSDIR01` directory leaf codec stores a 16-bit slot offset
for each record, followed by packed records ordered by parent inode
number and raw filename bytes. Each record carries a parent, target
inode, and name of up to 255 bytes. The codec validates the contiguous
slot layout, unique keys, legal name components, and page CRC.
The indexed layout uses checkpoint magic `CFSPG002` by default.
Formatting with `--extended-format` selects `CFSPG003`, which also
supports importing symbolic links. A link uses mode `0120777` and
one raw extent at logical chunk zero. The extent holds 1 to 4095
bytes, with no embedded NUL, and its stored, logical, and visible
lengths equal the inode size. The target CRC uses the ordinary extent
checksum and the allocation occupies one 4 KiB block. Both
retained checkpoints must use the same magic, and checkpoint
publication and repair preserve it.
Each checkpoint stores the UUID and capacity and sequence at the
same offsets as the inline format. Bytes 40, 48, and 56 hold the
inode, directory, and extent root addresses. Byte 64 starts the
64-bit next inode number, which cannot decrease between retained
generations. A zero root denotes an empty directory or extent index.
The inode index always contains the root directory. A checkpoint CRC
covers all three pointers, so fallback selects the complete older
generation. The offline checker walks branched inode and directory
indexes and a full extent tree. Namespace branches use `CFSIDX01`,
their block address, index kind, level, and ordered lower-bound keys.
Each child must start at its advertised key and end before the next
child's key. Traversal is bounded to eight branch levels. The checker
checks directory reachability, link counts, inode allocation totals,
overlap across the retained roots, and payload integrity. The kernel
mounts branched namespaces with nested VFS lookup and
directory iteration. It loads the namespace into compact sorted
in-memory tables and checks directory ancestry and link counts before
exposing it. Mount memory scales with the number of inodes, directory
entries, and bytes in names.
File reads traverse the existing paged extent tree and use the shared
folio and Zstd path. `SEEK_DATA` and `SEEK_HOLE` traverse that tree
within the requested inode's logical size. Indexed files expose FIEMAP
records for visible extents. A Zstd record carries `FIEMAP_EXTENT_ENCODED`.
The kernel stages at most 1024 records per call before releasing its
snapshot lock and copying results to userspace. Count-only requests
count the whole requested range. On allocation-verified mounts,
`statx` advertises `STATX_ATTR_COMPRESSED` for regular files and sets it
when at least one current extent stores Zstd data. A resumed query starts at the chunk
containing its requested offset and skips earlier extent leaves. Indexed mounts opened
writable verify allocations automatically and currently support permission
changes and synchronous buffered writes to existing regular files.
Each write commits up to one logical chunk, with partial overwrites
and sparse extension. The new payload and both replacement tree paths
become visible together after checkpoint publication. Truncate prunes
only the target inode's extent range, clips the boundary extent, and
preserves holes when growing. Indexed `FALLOC_FL_PUNCH_HOLE |
FALLOC_FL_KEEP_SIZE` removes complete logical chunks and rewrites
partial boundary chunks with the punched bytes zeroed. The extent
and inode changes publish together without changing file size. Sparse
seek reports holes for removed extents. A punch covering the visible
suffix of a boundary chunk clips the extent without writing a new
payload. Sparse seek reports the hole starting at that clipped offset.
If the range covers every visible byte of a short extent, hole punching
removes that extent entirely. Interior zeroed bytes remain inside the
mapped extent. Truncate and punch recount the affected inode using
its key range. Checkpoint publication still verifies the staged
namespace and allocation layout.
Indexed mounts support regular-file
creation and `mkdir` under existing directories. Creation stores a
fresh inode number and publishes both namespace roots together.
Namespace updates preserve prior inode and directory leaf key boundaries
and reuse leaves whose records are unchanged. Inserting a directory
entry or retiring an inode can update its leaf without moving records
in later leaves.
The staged namespace still goes through full verification before
checkpoint publication.
Indexed rename supports moving files and directories to vacant names
and exchanging existing entries. It preserves inode identity and
updates directory link counts across parents. Unlink preserves a
zero-link inode while open descriptors use it. Eviction lets a
worker retire its inode and extents. The worker searches the verified
list of zero-link inodes by inode number. A writable mount retries
retirement after a crash. Orphan retirement releases the snapshot lock
while publishing its checkpoint so unrelated readers can proceed. A
read-only remount drains the in-flight retirement and stops the worker
from starting another. If there is insufficient space to write a
recovery checkpoint, the orphan stays hidden and allocated.
`rmdir` removes only empty directories. Regular files support hard
links across directories. Their extent allocations stay attached to
one inode until its link count drops to zero. Rename over an existing
regular file uses the same zero-link lifecycle. Directory replacement
requires an empty target. Offline `mkcompressfs --indexed recompress
SOURCE INODE CHUNK LEVEL` takes an exclusive claim and copies a mapped
chunk to a new Zstd extent at level 10 or 19 when the result saves at
least one allocation block. It replaces both the extent and inode paths
in one checkpoint, preserving the logical bytes, timestamps, and older
generation. It verifies both generations' metadata and reads back the
modified chunk before publication. Full payload checks remain available
through `fsck.compressfs -n`. Use `mkcompressfs --indexed read-chunk
SOURCE INODE CHUNK` to write the verified visible bytes of one mapped
chunk to stdout. Add `--previous` to select the older checkpoint
explicitly when both headers are readable. This permits extraction
when the current payload is damaged and the older generation has a
separate intact copy. Unmapped chunks return an error.
`mkcompressfs --indexed ls SOURCE [PARENT_INODE]` lists children of
inode 1 by default. Each line contains an inode number, a tab, and
the escaped filename bytes. Hard-link names report the same inode.
Use
`mkcompressfs --indexed read SOURCE INODE OFFSET LENGTH` to extract a
file range through sparse holes and short extents. It zero-fills holes,
stops at EOF, and accepts the same `--previous` option. If a later
chunk fails verification, stdout can contain the verified prefix.

Indexed data writes, resize, hole punch, attribute updates, and namespace
changes prepare and verify replacement roots under the snapshot lock. Once the
update owns the publication slot, readers of unrelated inodes can continue to
use the current roots while the checkpoint is flushed and written. The
writer reacquires the lock before installing the replacement roots or
recording a publication failure. The VFS directory locks still serialize
lookups and mutations of the affected directories. Attribute updates
that fit the existing inode record layout validate only the replacement
inode tree and reuse verified extent claims. The allocator locates the
old inode pages in the verified map and copies unchanged claims in runs,
including directory pages.

A writable indexed mount can opt into the cold-data worker with
`recompress=SECONDS`. With free space for a contiguous raw payload and
both metadata paths, hot writes can defer encoding. Otherwise they use
inline compression. The I/O report counts durably deferred chunks and
their logical bytes as `indexed_raw_deferrals` and
`indexed_raw_deferred_bytes`. The `cfsstat` SQLite recorder captures these
counters with the other mount metrics. Verified indexed path edits
update candidate offsets from their replaced and newly written extents
when orphan membership stays the same. Changes to orphan membership walk only
the changed inodes' extent ranges and apply those candidate offsets to the
verified prior list.
The worker copies the decoded candidate under the
snapshot lock and encodes it outside the lock. Before replacing it, the
worker checks the inode, extent generation, and access age again. Once
it reserves the publication slot, it releases the snapshot lock during
checkpoint I/O. Foreground readers can use the prior extent until the
worker installs the verified replacement.
It publishes only when compression saves at least one allocation block,
preserving timestamps and logical contents. The VM regression starts
with a multiblock level-10 Zstd frame, checks that reads defer the
level-19 pass, then verifies the smaller allocation and original
bytes after remount. Indexed access tracking uses
a bounded hash table. Collisions postpone compression of the affected
inodes. A separate bounded cache groups recent encoding attempts by inode,
chunk, and extent generation. Multiple entries per bucket prevent nearby
files from routinely evicting each other's attempt history.
Indexed recompression normally retains the previous generation.
When free space falls to two raw chunks or less, the idle worker can
publish the current roots again to release payload blocks pinned by
its preceding recompression. Reclaim derives the new free ranges
from the verified current allocation map and skips namespace rereads.
It skips reclaim if another transaction has advanced the checkpoint.
The worker reserves the checkpoint slot during reclaim I/O, and installs
the new free ranges only after publication succeeds. Readers can keep
using the current roots throughout that I/O.
Writable mounts and read-only mounts with `verify_allocations` check
ownership across both retained checkpoints and reconcile per-inode
allocation totals.
Verified mounts report the resulting free space through `statfs`.
File data is checked when read or during a full offline check.
Indexed volume and file reports are readable through
`system.compressfs.stats` and the existing `cfsstat` SQLite recorder.
A verified mount reports mapped and stored bytes and codec counts
per file, plus free and retained-only space at the root. Indexed
`retained_only_bytes` includes blocks held solely by the older
checkpoint. The mounted and offline reports also break that total out
as `retained_metadata_bytes` and `retained_payload_bytes`. A degraded
indexed volume with a readable checkpoint can be verified and mounted
read-only. A checkpoint header that returns an I/O error counts as
unreadable. If the newest header or metadata tree is unreadable, the
read-only mount can use the older checkpoint. With allocation verification,
an unreadable older tree also degrades the mount while retaining
the newest readable generation. Reports omit free-space and retained-space
totals until checkpoint redundancy is repaired. Offline indexed
`inspect` and `read-chunk` can also use the surviving checkpoint
when a header read returns an I/O error or exactly one metadata tree
passes verification. A cross-checkpoint allocation conflict with two
individually valid trees still fails inspection.

`mkcompressfs --indexed format IMAGE CAPACITY UUID SOURCE_DIRECTORY`
builds an offline-testable indexed image from a directory tree.
It preserves sparse files and hard links within the imported tree and
compresses independently stored chunks.
The formatter verifies the unpublished image with the same indexed
checker used by fsck. It packs inode and directory records across
leaves and builds as many branch levels as needed within the
format's depth limit.

For a damaged indexed volume, `fsck.compressfs --repair-copy OUTPUT SOURCE`
verifies the newest checkpoint independently
and falls back to the older checkpoint if its trees or payloads are damaged.
It copies only reachable metadata and stored payload bytes. It verifies
the destination before writing two checkpoints and publishing the new
image. The source stays unmodified. Indexed `fsck.compressfs --repair-in-place`
takes an exclusive writable claim and publishes a replacement in the other
checkpoint slot. The verified checkpoint and all extent data stay in place.
When the latest header is readable, recovery preserves its inode-number
high-water mark even if its trees are damaged.

`mkcompressfs --indexed format-device DEVICE --force UUID SOURCE_DIRECTORY`
uses the same formatter on an exclusively claimed, unmounted block
device. It requires both checkpoint slots to be zero, verifies the
staged trees and payloads, and flushes before publishing the first
checkpoint. It can overwrite bytes beyond the checkpoint slots.
`mkcompressfs --indexed grow SOURCE` adopts an aligned increase in
the backing image or unmounted device's size. It verifies both roots,
flushes before and after publishing the alternate slot, and verifies
the resulting pair. The older generation retains its original capacity.
`mkcompressfs --indexed reclaim SOURCE` verifies both generations and
publishes the current roots over the older slot with ordered flushes.
It releases only allocations pinned exclusively by that older slot.
The unchanged current roots need a single verification pass.
The operation skips publication when there are no such allocations.
Use trim separately to discard the resulting free ranges.
`mkcompressfs --indexed trim-image IMAGE` and
`mkcompressfs --indexed trim-device DEVICE --force` punch or discard
verified free ranges within the committed capacity. Both retain every
namespace, extent, and payload allocation reachable from either
checkpoint. Device trim holds an exclusive block-device claim. On a writable
indexed mount, `FITRIM` uses the same verified free-space map. Checkpoint
publication waits for each discard batch to complete, and reads can
continue during the batch.
`mkcompressfs --indexed chmod SOURCE INODE MODE` updates octal
permissions on a detached volume. `mkcompressfs --indexed chown SOURCE
INODE UID GID` sets numeric ownership on that volume, including on
symbolic links. Both preserve existing timestamps and skip publication
when the requested attributes already match. An update copies only the
inode leaf and its ancestors into blocks free under both checkpoints, verifies the
proposed roots, and publishes the new inode root with ordered flushes.
Mounted permission and ownership changes use the same path-copy
logic and update the live inode after the final flush. Indexed
inodes store numeric owners and groups and the nine basic mode bits.
Regular files can also store the sticky bit, which Linux ignores on files.
Directory inodes can store both sticky and setgid. The Linux
VFS enforces sticky-directory unlink and rename rules and initializes
new children with the group of a setgid directory. New subdirectories
also inherit setgid. Update the module and offline tools before enabling
either bit on an existing indexed volume.
Mounted permission, ownership, and explicit timestamp changes persist ctime.
Indexed atime and mtime accept the full signed 64-bit nanosecond range
around the Unix epoch. Explicit times outside that range return
`EOVERFLOW` before a checkpoint is staged.
Reapplying the same permissions or ownership skips the checkpoint.
They copy only the inode leaf and its ancestors when the new rows fit
on the existing leaf. For a legacy leaf that is too full to expand in
place, they repack the inode index. Directory entries and file extents
remain attached to the same inode numbers. Creation initializes atime,
mtime, and ctime in the transaction that publishes the new inode and
name. Create, link, rename, unlink, and rmdir update the affected parent
directories' mtime and ctime in the namespace checkpoint. Link, rename,
and unlink also update the affected inode's ctime. Writes and truncates
persist mtime and ctime with the inode and extent changes. Automatic
atime persistence on reads is pending.

Header selection accepts an older readable slot when its alternate
has invalid metadata. An I/O error is returned to the caller because
an unreadable slot could hold a newer generation. Two valid headers
must agree on the UUID, carry consecutive sequences, and have
nondecreasing capacity. The extent allocation checker uses each
root's own recorded capacity.

`fsck.compressfs -n` recognizes experimental paged checkpoint records.
It checks both retained extent roots and verifies each unique payload's
CRC and Zstd frame where applicable. It exits with status 4 for a
degraded checkpoint set or invalid data. This check covers the extent
index and its payloads. If both headers are readable and the retained
pair fails validation, the checker reports the newest checkpoint that
passes an independent check, including payload verification.

`fsck.compressfs --repair-copy OUTPUT SOURCE` selects the newest
checkpoint whose tree and payloads verify. It copies the reachable
blocks to a new sparse image with two checkpoints and verifies the copy
before publication. It returns status 1 when a copy is published.
Copy repair can use either surviving slot after an I/O error in the
alternate slot. It reports which slot was unreadable. Ordinary checks
and reads still return the I/O error.
`make vm-paged-checkpoint-read-fault` injects a slot read error on a
disposable virtio device, checks the CLI exit statuses, and mounts the
recovered copy through a guest loop device.

`mkcompressfs --paged format IMAGE CAPACITY UUID [SOURCE]` creates a new
experimental image. With a source, it streams chunks into the extent
tree under inode key 1 and keeps Zstd when it saves a
4 KiB allocation. It verifies the resulting checkpoint, tree, and
payloads before publishing the image. The inode stores the source
basename and logical size. The checker verifies that its extent rows
reference inode key 1 and fit in that size. Both the kernel and offline
tools reject a nonempty extent root without an inode of nonzero size.
Formatter readback checks its reserved metadata range and contiguous
payload order with one page of scratch per tree level and fixed
payload buffers. General fsck uses an allocation index to check
images with arbitrary physical placement and retained generations.
The formatter uses `SEEK_DATA` and `SEEK_HOLE` to omit whole source
chunks in holes. It reads and stores partial chunks that contain data.
Filesystems without sparse seek support use a dense scan.
The QEMU regression mounts a 20 KiB image containing a 20 GiB logical
file with two mapped chunks. The guest checks both the far-offset data
and sparse seek across the intervening hole.

`mkcompressfs --paged format-device DEVICE --force UUID [SOURCE]`
initializes an unmounted block device at its full capacity. It claims
the device exclusively and requires both checkpoint pages at its start
to contain zeros. It can overwrite bytes beyond those pages when
populating the optional source file. It verifies the staged tree and
payloads before publishing the initial checkpoint.

`mkcompressfs --paged read-chunk IMAGE INODE CHUNK` writes the visible
prefix of a mapped chunk to stdout after checking its payload checksum.
An unmapped chunk returns an error. For images with an inline inode,
`mkcompressfs --paged read IMAGE NAME OFFSET LENGTH` streams a byte range
to stdout, stops at the recorded file size, and zero-fills unmapped
chunks and invisible tails.

The native module can mount this experimental format read-only and
expose its inline inode at the root. It reads tree pages on demand
through the block cache and uses the regular folio and Zstd paths.
It reports the recorded file size and payload allocation in VFS stat.
Offline fsck reconciles that total with each retained extent tree.
With a blank alternate slot, `statfs` reports free blocks from the
sequence-zero summary while reporting zero blocks available for writes.
Later or degraded checkpoint sets need offline inspection for free
space. Mount checks the checkpoint headers and the selected extent
root page. When the root is a leaf, mount also checks each extent
against the inode size and reconciles any recorded payload and
metadata allocation totals directly from that page. If the root is
invalid and an older valid header survives, mount checks and can use
the older root page. A block I/O error reading either retained root
fails the mount. Explicit copy repair can still recover a readable,
independently verified checkpoint. Offline fsck validates the entire
extent tree and checks the recorded metadata page count.
The mount retains the decoded checkpoint in memory. Inode lookup and
reads reuse it for the lifetime of the read-only mount. Extent nodes
are still checked when read.
Paged mounts support `SEEK_DATA` and `SEEK_HOLE`. The search uses
extent keys to skip unmapped chunks and checks visible lengths for
partial chunks. Finding the end of a dense run can visit multiple leaves.

`mkcompressfs --paged grow SOURCE` adopts the length of an already
enlarged, detached regular image or unmounted block device. It verifies
the retained checkpoints, flushes the backing storage, and publishes the
new capacity in the alternate slot. The preceding checkpoint retains its
original capacity.
The paged `inspect` command and mounted root accounting report the
backing size and `growable_bytes`. Unaligned backing sizes and degraded
checkpoint sets report zero growable bytes.

`mkcompressfs --paged trim-image IMAGE` verifies the checkpoint pair
of a detached regular image and punches holes in ranges unused by
either tree. It preserves the image length and both checkpoints.
Reclaim can release older-checkpoint blocks before a subsequent trim.
`mkcompressfs --paged trim-device DEVICE --force` checks the same
allocations on an exclusively claimed, unmounted block device and
issues block discard for free ranges.

`mkcompressfs --paged reclaim SOURCE` verifies both retained generations
and rotates the older checkpoint if it owns blocks absent from the
current tree. The current file and extent root remain intact. The command
reports reusable filesystem bytes, including obsolete tree pages.
Both commands hold an exclusive claim while operating on a block device.

`mkcompressfs --paged remove SOURCE NAME` removes the inline file from
a detached volume. The previous checkpoint retains the file and its
allocations until checkpoint rotation. Mounted unlink publishes an
orphan checkpoint and leaves open file descriptors usable. The single
inline inode remains occupied until eviction and orphan retirement,
so creation can return ENOSPC in that interval.
Read-only mounts hide a checkpointed orphan. Verified writable mounts
retire it before exposing the root directory. Offline `reclaim` can
perform the same operation. Retirement publishes an empty checkpoint
and a later rotation can release the
retained blocks. Older readers treat an orphan checkpoint as invalid
and may select its prior generation.

`mkcompressfs --paged grow-copy IMAGE OUTPUT CAPACITY` creates a larger
detached image without modifying the source. It copies the reachable
metadata and verified payloads from both retained checkpoints, keeps
their sequence numbers, and expands their capacity. It publishes the
output only after reopening and verifying the complete copy.

`mkcompressfs --paged inspect IMAGE` walks the retained extent trees
and reports the volume UUID, compression totals for the current
inode, bytes held only by the older checkpoint, and unique metadata
and payload allocations across both checkpoints. When both checkpoints
can be accounted for, it also reports the free range count and largest
free range. The offline and mounted reports use the same definitions
for mapped, stored, and allocated payload bytes.
The mounted volume exposes the same UUID through `FS_IOC_GETFSUUID`.
Mounted paged images expose their known logical and allocated totals
in `system.compressfs.stats`, with format value 5. The report includes
the checkpoint sequence, volume UUID, and mount ID, so `cfsstat --record`
can save it alongside the I/O counters. The root report sets
`checkpoint_degraded` when a slot or either retained root page fails
validation. It reports the retained root count and any error and stage
that froze publication. Verified mounts distinguish known free bytes
from space available to a writable, healthy mount. `statfs` reports
two inode slots, including the root, and one free slot before creation. A fresh image with a blank alternate slot
reports zero. Fields that require a full
extent walk are omitted by default on read-only mounts. Writable paged
mounts and read-only paged mounts with `verify_allocations` walk both
retained trees before exposing the mount. This walk
rejects degraded checkpoints, overlapping claims, and inconsistent
inode block or metadata page totals. It reports free blocks through
`statfs` after counting shared allocations once. The root accounting
report also includes `free_data_bytes`, `free_data_ranges`, and
`largest_free_data_range_bytes` for these verified mounts. File and
root reports include mapped and stored bytes and both codec counts.
The root also reports payload blocks retained only by the older
checkpoint. `cfsstat --record` captures these counters in SQLite.
The scan holds one
record per reference in a virtually contiguous buffer. Total claimed
bytes in each tree cannot exceed its volume capacity. The scan sorts
the claims to detect allocation conflicts. Reads and offline fsck
check payload CRCs.

The shared Rust extent update primitive inserts or replaces a key by
writing a new leaf and its ancestors, while both versions share
unchanged branches. It uses two caller-provided scratch pages, optional
ancestor pages, and a bounded stack of references without heap allocation. The offline writer
currently calls this primitive. It verifies the replacement generation and
requires reserved metadata pages disjoint from the new payload.
The caller must reserve those blocks against both retained roots,
write the replacement payload, and publish the resulting root in
a durable checkpoint. Deletion and checkpoint publication are
outside this primitive.

`mkcompressfs --paged overwrite-chunk IMAGE NAME CHUNK SOURCE` replaces
one mapped chunk in a detached regular image. The source must match its
visible length. The command checks allocations across both retained
roots and reserves a contiguous range for the payload, then one free
block per metadata page. Tree pages can occupy different gaps. The
shared reservation planner returns a complete plan before any writes
and needs no heap allocation of its own.
It keeps Zstd when it saves a
4 KiB allocation. It syncs both
before publishing the alternate checkpoint,
then syncs and checks the result. The shared publication routine
distinguishes failures before the slot write from failures that leave
the slot outcome uncertain. A live writer must resolve an uncertain
slot before reusing blocks referenced by either possible checkpoint set. It refuses degraded images or images
without a free run large enough for the payload or enough free metadata
blocks. This offline allocator builds
an in-memory map. The shared extent walker takes one caller-provided
page per level so it can feed an ownership map without putting wire
pages on the kernel stack. The visitor remains responsible for detecting
repeated references and conflicting allocations.

A writable paged mount accepts writes within
mapped chunks and into holes. A full leaf splits and any full parent
splits in turn. The reservation includes all split pages and a new
branch root when needed. It can
create the first extent of an existing empty file and extend file size
across unmapped gaps. Partial writes decode the old chunk, preserve bytes
outside the patched range, and zero-fill any gap between the old
visible end and the write. A write spanning chunks may return a short
count at the first boundary.
The writer holds the inode, mapping invalidation, and snapshot locks
while reserving space and publishing. Each writable mount lazily
allocates and reuses its encoder workspace and packed output buffer.
The I/O report counts workspace bytes across the foreground encoder
and the cold-data worker, and counts allocations when either workspace
grows. With the worker active, foreground writes store chunks raw when
a contiguous reservation fits and leaves enough free blocks to cover
a raw chunk and one metadata page. Otherwise they try level 10 inline and keep it
when it saves a block. One-block chunks skip encoding. The I/O
counters `paged_raw_deferrals` and `paged_raw_deferred_bytes` count
durable writes that skipped foreground compression by policy. It updates the in-memory checkpoint after
the final flush, and freezes further writes if slot durability is
uncertain. Writable mounts cache free ranges from the verified
checkpoint pair and retain the current tree's sorted allocation claims.
An overwrite or insertion updates those claims from the replaced path,
the new metadata pages, and the payload change, without walking the
proposed tree. The initial descent supplies both the old extent and
the required page count. Native writes cache the leaf and its ancestors
in a lazily allocated per-mount scratch buffer, so each path page is
read once. The writer stages modified pages in the same reusable
workspace and submits payload and metadata in one block-I/O batch
before the first flush. Offline updates can use less scratch and
reread ancestors. Shrinking truncate submits its relocated metadata
pages in one batch, then scans the proposed tree when it changes the
root. Sparse growth reuses the claims without reading
tree pages. The cache changes only after the final flush. Truncate prunes mappings past EOF and clips the
boundary extent's visible length. Growing by truncate changes the inode
size and leaves the added space sparse. Both operations publish through
the same checkpoint protocol as writes. An empty volume can create one
regular file. The format uses fixed root ownership and mode `0644` on
writable mounts, so create rejects ownership or permission requests
that it cannot preserve. Creation and renaming within the root
directory publish metadata-only checkpoints.
Its inode and extent root stay stable, which preserves open file
descriptors. On a writable paged mount, `recompress=SECONDS` enables
the cold-data worker. It tries level 10 for raw extents and level 19
for older compressed extents that occupy more than one block.
Compression runs outside the snapshot lock. Publication checks that
the candidate is still unchanged and cold, and reserves both data
and metadata while leaving foreground space. The guest verifies that
demand reads defer level-19 recompression and that the resulting
smaller frame survives fsck and remount. If a recompression
checkpoint leaves at most two free blocks and the older checkpoint
still owns payload, the idle worker can rotate that older checkpoint
to release the retained blocks. The attempt cache has
4096 slots and can retry candidates after collisions. Additional
namespace operations, background writeback, and a persistent
allocation index remain pending for the paged format.
Writable paged mounts support `FITRIM` using the cached free ranges.
Each discard batch pins the checkpoint slot until submission completes,
so a writer cannot allocate a range while discard is in flight.
`vm-nvme-paged-fitrim` tests both retained roots, bounded discard
batches, and writes to reclaimed space on an emulated NVMe namespace.
It requires observed overlap between discard and synchronized
overwrites, compares the full final payload, and checks both retained
generations with offline fsck.

The `vm-paged-flush-fault` and `vm-nvme-paged-flush-fault` targets
inject failures at both flushes on disposable QEMU virtio and NVMe
disks. The NVMe fault guest disables command retries so the one-shot
failure reaches the filesystem. Both NVMe guests check that at least
two blk-mq queues are available. It checks that the live mount keeps the
previous generation visible, and that only an uncertain final flush
blocks subsequent writes. After abruptly stopping each guest, the
runner checks the detached image with fsck and mounts the recovered
generation in a new guest. The guest then remounts writable, publishes
another checkpoint, and unmounts so the runner can compare the bytes
and verify the new checkpoint pair offline.

`vm-nvme-paged-powercut` stops QEMU immediately after a raw paged
write has synced. The host verifies the raw generation with fsck and
a full byte comparison. A fresh NVMe guest mounts that generation,
compresses it when cold, and leaves a verified compressed successor.

`vm-paged-batch-fault` fails the initial payload and metadata batch.
It verifies that publication stops before either flush, leaving the
previous checkpoint mountable and writable after restart.
`vm-paged-truncate-batch-fault` fails the relocated extent leaf write
during a shrinking truncate and checks that the old file size and
bytes survive, that fsck accepts the image, and that writes resume
after a fresh mount.

`vm-nvme-paged-unlink-powercut` stops the guest with a synced,
unlinked inode still open. It verifies the orphan payload offline,
then checks that the name stays absent and the inode slot can be reused
after writable mount recovery.
`vm-nvme-indexed-unlink-powercut` exercises the same lifecycle on
the multi-inode format. It verifies the orphan's bytes offline, then
checks that recovery preserves the neighboring file and assigns a
fresh inode number to the replacement file.

`vm-paged-slot-fault` injects an error writing the alternate slot
and checks that the mount reports stage 5. A failed final flush reports
stage 6. The first flush can fail before the slot is touched, leaving
the previous publication healthy.

`vm-paged-namespace-fault` fails the final flush during create and
rename. The live mount keeps its previous namespace and freezes
further publication. The runner verifies the detached image with
fsck, then boots to check the complete old or new namespace.

`mkcompressfs --paged recompress IMAGE NAME CHUNK LEVEL` decodes a
mapped chunk and tries Zstd level 10 or 19. It publishes a replacement
only when the new frame uses fewer 4 KiB blocks. It preserves the
visible bytes and drops any hidden suffix left by truncate. The older
checkpoint keeps its original payload until another publication
releases it. The VM checks that both the new compressed extent
and the older raw extent expose the same file bytes, including a
zero-filled range where the raw allocation held a hidden suffix.

The guest regression mounts a multileaf image after an offline
overwrite and checks both its new data and its unchanged leaf. It
then mounts a copy with a damaged newest checkpoint and checks the
older data.
Inspect reports free
bytes only with a complete checkpoint set. Inspect checks metadata
and allocation ownership. Fsck also reads and verifies the payloads.
