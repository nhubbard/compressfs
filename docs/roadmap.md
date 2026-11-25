# Writable operation and I/O roadmap

The [Phase 5 writable design](writable-design.md) specifies the proposed
v2 format, buffered writeback, copy-on-write checkpoints, recovery,
sync semantics, and adaptive compression. It also defines the gates
for introducing each writable feature.

## Symbolic links on indexed volumes

Use the inode's on-disk type for lookup and directory entry reporting. A
symbolic link can use one ordinary checksummed extent at logical offset
zero. Bound its uncompressed size to one page minus the terminating
NUL. Store the target bytes without the terminator, and add the
terminator in memory for VFS path resolution. Validate the target as
nonempty and reject embedded NULs. Treat its bytes as opaque to preserve
relative paths, dangling targets, and non-UTF-8 names.

Link creation publishes one checkpoint for the payload, extent tree,
inode tree, and directory entry. Rename, unlink, hard-link, and
orphan cleanup account for the target extent. The builder reads targets
with readlink, and fsck validates their extent shape and bytes.
The `vm-nvme-indexed-symlink-powercut` test leaves only two free blocks,
enough to stage the target and its extent index but too few to publish
the namespace. Repeated attempts return ENOSPC without changing the
checkpoint or consuming free space. A second fixture verifies the link
and its referent after QEMU stops immediately after directory fsync.
The same target injects an NVMe flush failure before and after the
checkpoint slot write, then stops QEMU. Before the slot write, recovery
must select the old generation. After the slot write, either generation
can survive, and fsck and a fresh mount verify the selected namespace.

Before enabling links, define the compatibility transition for both
checkpoint slots. Current readers reject a checksum-valid indexed
header with nonzero reserved bytes. Earlier offline tools could treat
that header as damaged and repair from a recognized peer. A rollout
must account for older tools at every intermediate state, including
after interrupted conversion.

The formatter's `--extended-format` option selects `CFSPG003` for newly
created volumes. The module and offline tools preserve that magic in
every populated slot. Links can be created and resolved on mounted
extended volumes. For existing classic indexed volumes,
`mkcompressfs --indexed convert-copy SOURCE OUTPUT` checks both
retained checkpoints and copies their allocations to a separate
image. It writes the extended magic in each populated slot and
verifies the result before publishing it. An in-place
transition that leaves one slot readable by older repair tools requires
a separate recovery design.

## Offline namespace validation

The shared indexed inode validator reserves `0xffffffff` in both
ownership fields. Linux uses this value for an invalid UID or GID.
Formatting, mount validation, and offline verification all reject an
inode leaf containing it, even when the leaf checksum matches.

The indexed checker remembers which directories already have a path to
the root. It follows each unverified parent chain to a known ancestor
before marking the chain verified. This bounds the number of parent
lookups by the directory count, even when inode order is the reverse of
directory depth. A disconnected chain still fails validation, including
when all its inodes have consistent link counts.

When extent claims conflict, the offline checker reports both physical
byte ranges and their checkpoint sequences. It identifies each owner
as an extent-tree node or by inode number and chunk. Payload validation
also reports the checkpoint and logical chunk for malformed link
targets and references whose extent does not fit its inode.

## NVMe and multiqueue I/O

Set `VM_CMDLINE=compressfs_clean_fsync=1` with
`make vm-nvme-indexed-concurrent-rw` to time a clean-file fsync after
each sampled read in the mixed pass. The reader and writer inodes are
separate. Two QEMU runs per build in old/new/new/old order compared
`98d59ad` with `588eca7`. Clean fsync p99 fell from 7.7–9.2 ms to
11–30 µs. At least 254 of 256 fsync calls overlapped writer syscalls in
each run. Median latency was 3–5 µs across both builds. These timings
cover an emulated workload.

Use `VM_CMDLINE=compressfs_clean_dir_fsync=1` to time fsync on the root
directory instead. The same sequence comparing `e2f7e41` and `17d566d`
recorded directory fsync p99 of 8.7–15 ms before and 60–104 µs after.
At least 255 of 256 calls overlapped a writer in each run. All runs
passed remount and offline fsck.

Run `make vm-nvme-indexed-sync-lifecycle` with QEMU 11.1 or later to
test delayed-flush syncfs, freeze, and synchronized FIEMAP on both logical sector sizes.
The guest reads an unrelated inode while the publication slot is held,
then verifies that each operation waits for the new checkpoint. FIEMAP
with `FIEMAP_FLAG_SYNC` waits for writes to the requested inode.
The runner cuts power and verifies the recovered data in each case.

Run `make vm-nvme-indexed-mixed-truncate` to run the mixed reader probe
with two writers alternating sparse extension and shrink on separate
files. It verifies 64 checkpoint advances, the final sizes and
contents after remount, and the resulting image with offline fsck.
Compare snapshot wait, read-call overlap, and p99 with equivalent
runs of the same workload on another module build. The sparse files
avoid data encoding in the writer. This probe is part of `make check-full`.

Two QEMU runs per module compared commit `1537608` with `0591c24`
in old/new/new/old order. Each mixed pass read 256 pages and 1 MiB from
the emulated device. Cumulative reader wait for the snapshot lock fell
from 564–711 ms to 121–309 ms. Per-read p99 was 14–41 ms before the
change and 12–13 ms after it. The number of read syscalls that overlapped
a writer rose from 144–145 to 250–256. All four runs passed remount and
offline fsck. Total reader elapsed time varied between runs, and these
measurements cover sparse truncation on emulated NVMe.

Run `VM_INDEXED_SUSTAINED_MIB=256 VM_TIMEOUT=300 make vm-nvme-indexed-concurrent-rw`
to select a fully mapped write workload in place of the mixed-reader probe. The
guest grows a file to the requested size, overwrites it in a second pass,
and calls fsync after every MiB in each pass. Set
`VM_INDEXED_SUSTAINED_PASSES` to run additional overwrite passes. After each pass it mounts
read-only and compares every byte with a pattern that identifies the
pass and logical sector. It also checks the file size and mapped bytes.
The host runs fsck and streams the whole file from each retained
checkpoint through the offline reader. The previous generation must
still contain the preceding pass's data in the final MiB, while the
current generation contains the final pass's data throughout. The volume grows
with the requested size, which can be set from 1 to 4096 MiB.
This measures indexed commit costs on QEMU with a fixed sync cadence
and deterministic data. Set `VM_INDEXED_SUSTAINED_PRESSURE=1` to use
deterministic incompressible chunks and a device only 8 MiB larger
than the writer file. The guest checks that the file occupies its full
logical size on disk and that fewer than 8 MiB remain allocatable after
each pass. Repeated overwrites must leave the same amount of space
allocatable as the first overwrite. The offline reader still compares
both generations. A
1 GiB QEMU run passed growth, overwrite, remount, and verification of
sequences 2047 and 2048. The overwrite left 4,354,048 bytes allocatable
on a 1,032 MiB emulated NVMe device. Set
`VM_NVME_LOGICAL_SECTOR=4096` to run either the sustained or mixed
indexed workload on a 4 KiB logical-sector namespace. On commit
`3c16341`, a 4 KiB-sector pressure run with `VM_INDEXED_SUSTAINED_PASSES=3`
grew and then overwrote 1 GiB twice. Both overwrite passes left
4,354,048 bytes allocatable and transferred 1,212,153,856 backing bytes
per 1,073,741,824 committed user bytes. The guest verified every pass
after remount. Offline fsck and full-file comparisons verified
sequences 3071 and 3072. Growth took 55 seconds and the two overwrite
passes took 60 and 45 seconds under QEMU.
The qualification target `make vm-nvme-indexed-space-pressure` uses a
256 MiB file and three passes on each sector size. In one QEMU run each
overwrite left 4,980,736 bytes allocatable and transferred 294,649,856
backing bytes for 268,435,456 logical bytes. Both retained generations
passed offline byte-for-byte verification on both sector sizes.
The original 256 MiB QEMU run published 2,048 checkpoints per pass.
For claim-buffer reuse, four QEMU runs compared `896faa4` and
`fcd5707` in baseline, reuse, reuse, baseline order. Each used a 64 MiB
incompressible file, 4 KiB logical sectors, and an fsync per MiB. The
reuse build avoided a fresh claim-map allocation in 63 of 64 overwrite
commits in each run. Overwrite elapsed times were 2.43, 3.88, 2.46, and
2.06 seconds, respectively. This sample establishes fewer allocations
and shows no elapsed-time improvement for this fixture. Offline byte
comparisons passed for both retained checkpoints in all four runs.

The indexed writer now stages up to eight chunks and publishes 256
checkpoints per pass on the same workload. Each edit updates private
inode and extent paths. The batch validates the combined changes once
before publishing. The write buffer can hold a full batch after an
unaligned first batch. A VM test writes from offset one through the
2 MiB boundary and requires exactly two checkpoints and intact data
after remount.
The partition suite checks a faulting `writev` that first crosses a
chunk boundary. It verifies the exact byte count, file position,
`EFAULT` with zero progress, and durable prefix after remount. The
separate `vm-nvme-indexed-write-enospc` fixture leaves enough space for
only the first chunk and verifies its committed prefix and retry behavior.
With `VM_INDEXED_ENOSPC_COLD=1`, it starts with 99 free blocks and
writes two full chunks. A correct batch defers the first chunk and
compresses the second inline to preserve the raw-allocation reserve.
The probe checks deferral accounting and both chunks after remount.
The full regression matrix runs both fixtures on 4 KiB logical sectors
with `make vm-nvme-indexed-write-enospc-4kn`.
Draft allocations exclude ranges owned by either published checkpoint
and the current private root. The writer can publish a shorter staged
prefix if a later edit fails. The indexed NVMe flush-fault suite writes
across a chunk boundary and verifies that recovery sees the entire
old or new range. A slot or final-flush failure retains the existing
uncertain-publication handling.

The `vm-nvme-indexed-wide` probe mounts an indexed volume with 131,073
extents by default, appends one more, and grows an existing extent. In
sparse mode it also overwrites an interior extent and checks that the
mapped byte and extent counts stay constant. The probe verifies the
updated data after remount and checks both checkpoints offline.
Set `VM_INDEXED_WIDE_BATCH=1` to append eight chunks with one checkpoint,
then compare every byte after remount. The probe also checks
`SEEK_DATA` and `SEEK_HOLE` across the sparse gap before the batch.
Set `VM_NVME_LOGICAL_SECTOR=4096` for the 4 KiB logical-sector case.
Both the million-extent and 700 GB permuted fixtures passed sparse seek,
remount, and offline fsck on emulated 4 KiB-sector NVMe. In the 700 GB
run the writable mount took 22 seconds, and the 1 MiB batch took
445 ms, including 409 ms for validation and 8 ms for checkpoint I/O.
On a permuted fixture with
1,048,577 extents and 1 GiB of QEMU guest RAM, the batch and fsync took
2,915 ms. Eight validations consumed 2,870 ms, and checkpoint I/O
consumed 5 ms. The writer now stages edits using a small reservation
list backed by the published free ranges. It keeps the latest complete
private root available until the next edit succeeds, then releases its
superseded private paths. The final validation folds all extent edits
against the published predecessor, including when it publishes a short
prefix. On the same million-extent workload, one run recorded 478 ms
overall and 447 ms in the single validation. The byte comparison and
offline fsck passed. Wall time varied across runs. The same probe
creates and renames a directory with the extent root unchanged and
checks the renamed directory after remount. The active writable snapshot
keeps its inode and directory page claims in physical order. Read-only
mounts and older retained roots verify the same claims without building
the page lists used for updates. During a small edit, validation locates
those pages in the old allocation map
and copies the unchanged extent runs between them. This avoids scanning
all claims below a namespace page that was allocated late on the device.
Two baseline and two updated runs on the million-extent 4 KiB fixture
took 171–685 ms and 156 ms for mkdir and rename. On the 700 GB fixture,
the updated run took 1,612 ms versus 833 ms in the baseline run. The
1 MiB batch took 445 ms in both 700 GB runs. These samples leave a
repeatable wall-time improvement unverified.
The attribute-only path also copies unchanged claim runs. In two baseline
and two updated runs of the million-extent 4 KiB fixture, chmod validation
took 93–103 ms before and 71–88 ms after. All four runs verified the mode
after remount and passed offline fsck.
Reusing runs of verified
extent claims reduced mkdir plus rename from 313 ms to 224 ms in
one QEMU comparison on the million-extent fixture.
Use `VM_INDEXED_WIDE_EXTENTS` to increase the number of mapped
chunks. For example, 1048577 extents exercise writes beyond 128 GiB.
With 1,048,577 permuted sparse extents and a 1 GiB QEMU guest, the
mount took 2.23 s and an extent insertion with fsync took 292 ms.
Staged validation accounted for 174 ms and checkpoint I/O for 99 ms.
Full-file FIEMAP counted the mappings without reading the extent tree.
The remount and offline verification passed after further mutations.
To exercise the 700 GB logical address range, run
`VM_INDEXED_WIDE_EXTENTS=5340577 VM_MEMORY_MIB=2048 VM_TIMEOUT=300 make vm-nvme-indexed-wide`.
This uses one visible byte per mapped chunk and measures the cost of
validating millions of extents. With `VM_INDEXED_WIDE_BATCH=1` and
`VM_INDEXED_WIDE_LAYOUT=permuted`, the 2 GiB QEMU guest mounted
5,340,577 extents in 17.1 s. The full 1 MiB append took 454 ms,
including 410 ms for its single validation, and mkdir plus rename
took 820 ms. The remount verified the appended bytes and renamed
directory, and offline fsck verified both retained checkpoints.
The same probe passed with 1,536 MiB guest RAM. Mount took 17.6 s,
the full batch took 475 ms, and mkdir plus rename took 887 ms.
The workload exercises the 700 GB address range with sparse chunks. In a QEMU run, mount took 31.2 s and an
append with fsync took 2.37 s, of which 2.28 s was staged validation.
At `16e3083`, the same scale probe passed with 2 GiB guest RAM. Mount
took 12.86 s and insertion with fsync took 3.02 s. Validation took
2.91 s, including 620 ms for claim reservation, 814 ms for staging,
and 1.47 s for the retained merge. Checkpoint I/O took 78 ms.
Remount and offline verification passed after the final mutations.
With the retained merge traversing slices directly, another run with
the same fixture took 983 ms for insertion with fsync, including
113 ms for the retained merge. Claim staging also varied from 814 ms
to 59 ms between the two runs, so this comparison does not isolate the
effect of the merge change.
An old/new/new/old comparison at 1,048,577 permuted extents measured
retained merge times of 28, 22, 20, and 267 ms. Full validation took
111, 114, 127, and 583 ms. All four runs used six backing read windows
and passed remount and offline verification. The final old-module run
was an outlier, and the other three show a smaller merge-stage
difference without an improvement in full validation time.
The append used seven backing read windows.
In a separate run at the same scale, validation took 3.41 s, including
411 ms to merge the retained allocation claims and rebuild free-space
ranges. The other validation work includes staging the new claim set.
In one QEMU run at that size, mount took 6.68 s and an extent insertion
with fsync took 448 ms. Staged validation accounted for 419 ms, and
the insertion still used six backing read windows.
Merging and comparing claims by reference reduces intermediate copies.
At 1,048,577 extents, a baseline run spent 332 ms in staged validation
and a run with borrowed claims spent 360 ms. Earlier runs at this size
varied up to 419 ms. These QEMU timings leave the latency effect uncertain.
Extent edits now stage runs of unchanged allocation claims in batches.
When the recompression candidate list can be reused, staging copies the
whole run without per-claim accounting. In one million-extent run,
validation took 199 ms and the retained merge took 48 ms. The staged
map still passes the same overlap and free-space validation before
checkpoint publication. A subsequent 5,340,577-extent run measured
2.51 s of validation, including 319 ms for the retained merge, with
seven backing read windows.
Extent updates now locate replaced allocations in the sorted prior map
before copying the unchanged runs. A later million-extent run spent
165 ms in validation and used six backing read windows.
Extent edits bound the scan for old namespace claims by the highest
verified inode or directory page. They copy extent runs beyond that
offset without inspecting each claim's type. The retained-checkpoint
merge still checks overlaps across the full allocation map. In three
successive million-extent permuted probes, staged validation took 154 ms
with the reference module, 153 ms with the change, and 173 ms with the
reference module again. The 5,340,577-extent probe passed but took
2.23 s in staged validation. These runs do not establish a speedup.
Allocation sorting keeps a constant stack footprint. It skips already
ordered input and moves each child once when sifting a claim through the
heap. Indexed mounts collect payload and metadata claims separately.
When payloads arrive in physical order, only the metadata list needs
sorting. The lists are merged before checking for overlaps. At 5,340,577
extents, one QEMU run mounted in 13.25 s, compared with 41.98 s in the
preceding run that sorted the combined list.
Set `VM_INDEXED_WIDE_LAYOUT=permuted` to exercise the sort when logical
and physical payload order differ. This works with both payload modes.
Large out-of-order payload sets sort compact offset and source-index
pairs and then permute the claims in place. The optional pairs use a
nonblocking allocation. If it fails, the sort operates directly on
the claims with constant extra space.
When each block number and source index fits in 32 bits, one 64-bit
record holds both. This halves sort scratch on x86-64, saving about
41 MiB for the 5.34-million-extent fixture. Larger block numbers or
indexes still use full-width pairs.
One 1 GiB run was killed during remount with the blocking reservation.
The repeat with the nonblocking reservation completed the probe and
offline check. The probe now reports the compact and fallback counts on
both mounts. One instrumented 1 GiB run used compact sorting on all
three maps, including both retained checkpoints during remount.
A million-extent permuted run mounted in 3.48 s with the compact sort,
compared with 5.29 s in an earlier run.
With 5,340,577 permuted extents and a 2 GiB QEMU guest, one run mounted
in 21.17 s. The synced append took 953 ms, including 922 ms of
validation, and issued seven backing read windows. The remount and
offline check passed. A repeat with the interior overwrite check
passed at the same extent count. Its initial mount took 30.25 s and
its synced append took 1.54 s. These timings cover sparse logical data
over an emulated NVMe namespace.
The sparse fixture has one visible byte in each mapped 128 KiB chunk.
Set `VM_INDEXED_WIDE_PAYLOAD=compressed` to use full RLE chunks. In that
mode, a 32 MiB sequential read reports successful Rust decodes and
decoder time separately from block I/O and the file read itself.
It exercises tree depth and extent count with a logical file size above
16 GiB. In one emulated run the verified mount took 956 ms. Insertion
and fsync took 957 ms, of which 943 ms was staged checkpoint validation
and 4 ms was checkpoint I/O. The indexed writer now updates the
verified allocation claims from the copied extent path for writes,
recompression, and symlink creation. It still checks the claims
against the staged inode records and verifies that both retained
generations agree on allocation ownership. Mount and offline fsck do
full walks. The wide insertion used six backing read windows in a
subsequent run, with 492 ms in staged validation. In-memory claim
verification still scales with the allocation count. Merging the small
set of extent changes directly into the new namespace claims removes a
full temporary copy of the allocation map. In a follow-up run,
insertion and fsync took 289 ms, including 270 ms of staged validation
and 8 ms of checkpoint I/O, with six backing read windows.
At 5,340,577 permuted extents, one instrumented append spent 1.46 s in
validation. Reserving the staged claim map took 1.17 s, filling it took
122 ms, and reconciling the retained allocations took 176 ms. The cost
in this QEMU run points first to reducing the map's allocation size or
sharing unchanged storage across commits.
The in-memory claim now stores its physical offset once and derives
the end from the stored length. Flattening the extent key and fields
also removes the optional record's padding and tag. On x86-64 this
reduces a claim from 88 to 56 bytes, or about 163 MiB for 5.34 million
records. The on-disk extent encoding is unchanged. In a follow-up run
at the same extent count, reservation took 438 ms, staging took 82 ms,
and the retained merge took 215 ms. The synced append took 839 ms in
total. These are individual QEMU measurements. A 1 GiB guest mounted
the fixture and synced the append, but the guest killed its test process
under memory pressure later in the probe. The 1.5 and 2 GiB guests
completed all mutations and the remount, and both images passed offline
verification.
Metadata claims have no payload codec, so the in-memory record now
uses the same word for the codec or the metadata node kind. This
reduces the record from 56 to 48 bytes and saves about 82 MiB across
the two verified maps in the 5.34-million-extent remount.
When an indexed checkpoint reports at least 4 GiB of inode allocations,
verified mount counts the claims from the decoded tree before
allocating that checkpoint's map. The inode total
only selects the path. The tree count is bounded by the device geometry,
and the subsequent walk checks the same ownership and allocation totals
as before. This trades an extra extent-tree walk for avoiding a large
temporary vector and spare capacity while a peer's map is resident or
the first write stages a new map.
The counting walk uses each validated leaf's row count directly, so
it does not expand every extent a second time just to count it.
The full walk checks every extent when opening its leaf and reuses
that validation when it reads the record fields for the caller.
With this change, the same 1 GiB guest completed the 5,340,577-extent
permuted probe, including all synced mutations and the verified remount.
Offline fsck verified both retained checkpoints.
An 896 MiB guest initially mounted but ran out of memory before syncing
its first append. After exact sizing was extended to the initial
single-checkpoint mount, the same guest completed the probe and offline
verification. It used compact sorting on all three maps.
At 768 MiB, the guest synced its mutations but ran out of memory during
remount with 56-byte claims, even after packing the sort scratch. With
48-byte claims, a repeat at 768 MiB completed the remount and offline
check. This run used packed sorting on all three maps.
Single-extent edits also carry forward verified per-inode totals and
apply the replacement's accounting delta. Edits confined to one-block
extents can retain the recompression candidate list when the orphan
set stays the same. The wide fixture verifies both insertion and a
replacement that extends an existing extent's visible length. Timings
varied between QEMU runs, and allocation ownership still requires
an in-memory scan.

When a commit reuses verified claims, it now reserves the next map
using the preceding map length, staged namespace page count, and
maximum number of new extent claims. Attribute-only commits use the
same approach for their copied inode pages. This avoids repeated map
growth during the scan. One wide-fixture run measured 54 ms for
insertion and fsync, including 43 ms of validation and 2 ms of
checkpoint I/O, with six backing read windows.

Run `VM_INDEXED_WIDE_PAYLOAD=compressed make vm-nvme-indexed-wide` to
map all 16 GiB with independently checksummed Zstd frames. It uses
about 1 GiB of disposable workspace storage to hold both the classic
fixture and its converted copy. The guest checks a
cross-chunk read at 8 GiB, appends and syncs data past 16 GiB, then
overwrites part of the last compressed chunk. It creates a symlink
on the converted volume, then opens it after remount to check the
written bytes and allocation totals. Offline fsck verifies the frames
before and after the guest run. The fixture uses repeated bytes to
exercise the format at scale with a predictable oracle.

`make vm-nvme-indexed-scale` builds an extended-format image directly,
with 5,340,577 fully mapped 128 KiB Zstd chunks covering 700,000,108,544
logical bytes. The fixture needs about 21 GiB of disposable workspace
storage. The default guest has 2 GiB RAM and uses 4 KiB NVMe logical
sectors. Preflight and post-run fsck check the payloads. The VM checks
FIEMAP coverage, reads a cross-chunk marker and a sequential sample,
then appends and overwrites data and verifies the results after remount.
The repeated-byte fixture exercises the address range, validation, and
metadata scaling. Its compression ratio and single large file differ
from the Lean artifact workload. Indexed fsck validates the namespace and
allocation map before checking the unique payloads in physical offset order.
This makes the payload pass sequential on this fixture even though its
extent-tree keys resolve to permuted offsets.
For adjacent initialized payloads, indexed fsck groups reads into
windows of at most 1 MiB. It skips padding, free space, and metadata
during the payload pass. If a batched read fails with a device read
error or short read, fsck retries each extent to identify the affected
checkpoint, inode, and byte offset.
A regular-file benchmark with 2,048 contiguous raw chunks compared
individual reads with 256 KiB, 512 KiB, and 1 MiB windows. Over six
alternating warm-cache runs per variant, median wall times were
112, 111, 113, and 114 ms respectively. After advising cache eviction for
the image before each pass, the medians were 141, 187, 148, and 146 ms.
The 1 MiB window used 111 ms median CPU time in that run, compared with
120 ms for individual reads. These measurements establish no wall-time
gain on the regular-file fixture. The test environment denied ptrace,
so the benchmark did not collect syscall counts. The batching regression
checks read counts and verifies recovery of an exact failed extent.

The shared portable IEEE CRC32 routine processes 16-byte blocks and
uses the existing eight-byte fold for the remainder when applicable.
In six alternating microbenchmark passes on this host, the median per
call fell from 1.42 to 1.10 microseconds for 4,092 bytes and from 45.62 to
35.32 microseconds for 128 KiB. At 13 bytes it was 3.68 and 3.84
nanoseconds respectively. These figures measure the Rust checksum
routine. The kernel payload read path also has access to Linux's CRC
implementation. A complete checker comparison on the 2,048-raw-chunk
image, with the same 1 MiB read window in both builds, measured median
warm-cache wall time of 113 ms at `dcacb69` and 93 ms at `2c7fbb8`.
After advising cache eviction before each pass, median CPU time was 127
and 110 ms respectively, with wall times of 390 and 382 ms. Both builds
verified every payload on each of six alternating passes per condition.

A CachyOS 7.3.5 rerun at `f0a5603` verified 5,340,577 payloads before
boot and 5,340,587 after the guest edits. The remount validated both
retained roots. The guest also counted all initial mappings through
FIEMAP and handled dense sparse-seek queries without reading extent
nodes. The fixture was removed after the successful check.

The wide and scale VM targets record host fsck wall time before boot and
after the guest remount. A separate warm-cache comparison on the same
permuted 131,073-extent synthetic image measured median wall time of
152 ms at `ef532ab` and 77 ms at `210f24d`. Median user CPU time fell
from 97 ms to 22 ms. Each checker ran four measured passes in alternating
order after a warm-up, and each verified all payloads. All synthetic
payloads in the input are simple Zstd frames, so the result measures
the verification fast path for that frame mix.

The filesystem is a client of the Linux block layer. Backing reads
submit up to 64 adjacent 4 KiB buffer heads. Aligned write windows can
submit up to 64 blocks spanning multiple payloads.
The VM trace targets observe the requests issued by the block layer. Evaluate changes
using a disposable image and controlled storage rather than production paths.
[Linux blk-mq documentation](https://docs.kernel.org/block/blk-mq.html)

The `vm-nvme` probe ran on CachyOS Linux 7.3.5-2 with a QEMU PCI NVMe
namespace exposing two hardware queues. The same 128 KiB raw-extent
probes measured 32 requests before read batching (`5c929f3`) and 32
before write batching (`2c57c8d`). With cross-chunk submission enabled,
the NVMe probe issues one request for two adjacent 128 KiB chunks.
The write trace checks flush ordering around the
checkpoint. A separate run stopped QEMU after fsync and verified the
recompressed data and both checkpoints offline. These measurements
cover request formation on an emulated controller. Physical NVMe
throughput, latency, and concurrent queue utilization remain to be measured.

The indexed partition probe traces a cold read across a compressed
chunk and its adjacent raw tail. With default readahead, the two
4 KiB payload blocks used two requests. With `pair_readahead`, they
used one 16-sector NVMe request. The test flushes the guest partition's
block cache before each fresh mount and verifies the returned bytes
across the logical chunk boundary in both runs. Writable indexed mounts
wait for the paired backing reads while the shared snapshot lock
still protects those allocations from reuse. The guest checks that an
overwrite invalidates the prefetched file data.

Indexed mounts expose `indexed_validation_calls` and
`indexed_validation_ns` for staged namespace and allocation verification.
`checkpoint_io_calls` and `checkpoint_io_ns` time the ordered checkpoint
publication separately. The baseline guest records both timings for a
permission change on a 251-inode indexed volume. One QEMU run measured
6.37 ms of validation and 2.60 ms of checkpoint I/O on the loop-backed
fixture. After inode-only changes began reusing verified directory and
extent allocation claims, a run of the same fixture measured 0.98 ms
of validation and 0.56 ms of checkpoint I/O. These are individual
guest measurements. Validation still walks the staged inode tree and
rebuilds the merged allocation ranges. It sorts only the staged inode
page claims and merges them with the existing ordered claims. An edit
that expands a legacy inode leaf still uses full checkpoint validation.

An earlier direct NVMe partition run created 192 files, synced the
directory, deleted them out of key order, and synced again. The guest
measured 392 ms for creation and 734 ms for deletion before directory
page reuse. The current workload uses 240 maximum-length names to
exercise two levels of directory branches. Its final creation writes
at most 28 KiB of metadata by reusing unchanged inode and directory leaves
and a directory branch. Branch reuse requires matching the level and
every child pointer and key against the current checkpoint. The test
changes the mode of a file on a reused inode leaf before the final create
and checks that the mode survives remount. Inode branches still get
repacked. When the extent root and capacity stay the same, staged namespace
validation reuses its verified allocation claims instead of reading the
extent tree again. It sorts only the staged namespace claims, then merges
them with the cached extent claims in physical order. It checks the
cached allocation totals and greatest visible extent end once per inode.
A changed orphan set rebuilds recompression eligibility by looking up
the owners of multi-block extents. Both paths
check allocation overlaps. The workflow continues through
unmount, offline verification, and checkpoint recovery
on the same partition.

On a writable indexed mount, the recompression scan keeps one in-memory
physical offset per linked extent that occupies more than a block.
An indexed write keeps its foreground activity registered across every
chunk in the syscall. The worker sees a continuous foreground operation
while the writer releases and reacquires the checkpoint lock. It checks
for active writers before trying the mount or snapshot locks, and
checks again after taking the snapshot lock. Short and failed writes
release the activity count.
Set `VM_CMDLINE=compressfs_indexed_write_latency=1` when running
`make vm-nvme-indexed-format` to measure foreground latency. The guest
overwrites the same 4 KiB file range 4,096 times per pass, first with
recompression paused and then with a queued cold extent. It checks the
written bytes and reports p50, p95, p99, busy attempts, foreground deferrals, and
level-10 commits observed during each pass. These are QEMU timings,
and the cold extent must eventually recompress for the probe to pass.
In one run, p95 and p99 were 3.75 ms and 7.29 ms with the worker paused,
and 4.81 ms and 8.26 ms with it enabled. Seven worker attempts deferred
to foreground activity. The cold extent committed after the timed
writes, so this run measures worker wakeups and deferrals during the
workload.

Use `VM_CMDLINE=compressfs_indexed_write_latency=paced` to add a
2 ms pause between writes in both passes. The pause is outside each
per-write timing. This variant requires a background level-10 commit
before the enabled pass ends, so an idle worker cannot produce a
passing comparison.
One paced QEMU run recorded p95 and p99 of 2.56 ms and 8.30 ms with
the worker paused, and 2.18 ms and 4.57 ms with it enabled. The enabled
pass recorded eight foreground deferrals and one level-10 commit.
This single comparison gives no reliable estimate of latency impact.
Read-only mounts and validation of older checkpoints skip that allocation.
Namespace commits reuse the candidate list when both the extent root and
the set of orphan inode numbers stay the same. Its bounded scan advances
through those candidates, skipping metadata, one-block extents, and
orphans. Publication still checks that the candidate's generation and
size match the live checkpoint.

Indexed writes and recompression submit the replacement extent pages
and payload together with the inode path when it can be copied without
repacking the inode tree. The NVMe partition test checks that overwriting a short
chunk takes at most two write windows, one for the staged pages and
payload and one for the checkpoint slot. Namespace transactions stage
their copied pages in batches of up to eight. The long-name churn
test verifies that its final create stages metadata in one window
before publishing the checkpoint slot in a separate window.
Foreground indexed encoding allocates its output workspace on the first
compression attempt and reuses it across checkpoints. Indexed mutations and background recompression share retained
tree-walk scratch under the checkpoint write lock.

The `vm-nvme-concurrent` probe measures 256 cold file-cache pages on two
QEMU vCPUs. Each page comes from a different 128 KiB Zstd chunk, with
readahead disabled. With the original mount-wide lock, a single reader took 32.3 ms with no
mount-lock contention. Four readers took 43.7 ms with 91 contended
acquisitions and 38.2 ms of cumulative lock wait. The two passes use
disjoint file offsets. The fixture compresses repeated bytes, so packed
payloads can share backing blocks and hit the block-device cache.
The timings establish a baseline for mount-lock contention under
emulation. With four workspaces on initially read-only mounts, one run
took 30.5 ms with a single reader and 34.1 ms with four readers. The
four readers recorded 39 contended acquisitions and 23.1 ms of
cumulative wait.

A QEMU run with the current workspace mapping compared explicit counts
using the same read-only fixture, two vCPUs, and four readers.

| Decode workspaces | Elapsed | p99 | Lock contentions | Cumulative lock wait |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 16.59 ms | 2.25 ms | 107 | 16.44 ms |
| 4 | 13.22 ms | 1.51 ms | 26 | 4.34 ms |
| 8 | 14.90 ms | 1.64 ms | 19 | 8.91 ms |

Each run read 12 KiB from the emulated device. Four workspaces gave the
lowest elapsed time and p99 in this sample. The default stays at four.
Repeat the sweep on physical NVMe with representative chunk sizes and
reader counts before using these results to size production mounts.

Demand reads can use another initialized workspace when their preferred
slot is busy. In an old/new/new/old QEMU comparison on the wide fixture
with four vCPUs and four workspaces, the new passes used alternate
workspaces 154 and 146 times and recorded no lock wait. The old passes
recorded 59 and 126 ms of cumulative lock wait. All passes read the
same device bytes and verified the same pages. Elapsed times were
82, 70, 486, and 118 ms, so this comparison establishes a reduction in
workspace waiting while leaving end-to-end latency uncertain.

With four vCPUs, the guest enumerated four blk-mq hardware queues.
Four readers finished in 16.50 ms with four workspaces and 16.18 ms
with eight workspaces. The respective p99 latencies were 2.08 ms and
1.67 ms, with 84 and 30 lock contentions. Both runs still read 12 KiB
from the emulated device, so this fixture primarily exercises decode
and locking under concurrent reads. Queue enumeration confirms the
guest configuration. It leaves concurrent queue utilization unmeasured.

The optional wide fixture embeds 64 KiB of deterministic high-entropy
data per 128 KiB chunk and preserves the sampled page contents. Each
four-reader run fetched 16,801,792 bytes from the emulated device.
On four vCPUs, one run at four workspaces took 241.4 ms with a p99 of
19.29 ms. A run at eight workspaces took 130.0 ms with a p99 of 6.49 ms.
These single-run TCG results show how extent size can change the
workspace tradeoff. A separate traced run on the same fixture recorded
zero overlapping issues in the serial passes. With four readers, 141
of 256 requests at four workspaces and 153 of 256 at eight were issued
before earlier reads drained. Peak bytes in flight were 256 KiB and
272 KiB, respectively. The trace measures overlap across the namespace.
On a subsequent traced run at eight workspaces, all 256 serial read
commands used one NVMe submission queue. The four-reader pass used
all four queues, with 64 read commands on each. These counts measure
command distribution. Per-queue overlap and physical NVMe performance
remain unmeasured.

Switching payload checksums to Linux's IEEE CRC-32 routine preserved
read and write compatibility with the userspace tools in the full VM
matrix. In one traced wide-fixture comparison, cumulative four-reader
CRC time was 20.44 ms before and 18.69 ms after. This sample does not
establish a throughput gain on physical hardware.

On a writable checkpointed v2 image, `vm-nvme-concurrent-rw` measured
38.7 ms with one reader and 39.2 ms with four readers. The four readers
recorded 103 contended acquisitions and 36.6 ms of cumulative wait.
This probe runs without concurrent writes. The v2 fixture uses aligned
allocations, while the v1 fixture packs compressed payloads.

Ordinary indexed writes reserve the publisher slot and release the
snapshot lock after staging data and validating the detached checkpoint.
Readers can use the old roots while the publisher flushes, writes the
slot, and flushes again. The in-memory roots change under the exclusive
lock only after successful publication. Payload writes and staged
validation still hold the exclusive lock. A four-workspace mixed QEMU
run verified 64 publications, remount data, and both checkpoints
offline. It recorded 59 publisher-slot waits and 101 snapshot read
contentions. These counts describe this guest run.

The probes now time individual `pread` calls and sample device sectors
read between workload start and finish. Each pass returns 1 MiB to
applications. The counters exclude mount-time reads. One run produced
the following measurements with two emulated NVMe hardware queues.

| Mount | Readers | Elapsed (ms) | p50 (µs) | p99 (µs) | Device bytes read |
| --- | ---: | ---: | ---: | ---: | ---: |
| v1 read-only | 1 | 28.2 | 49.7 | 653 | 12,288 |
| v1 read-only | 4 | 23.0 | 47.1 | 2,935 | 12,288 |
| v2 writable | 1 | 95.0 | 257 | 1,530 | 1,048,576 |
| v2 writable | 4 | 54.0 | 581 | 2,446 | 1,048,576 |

Four readers finished sooner in this sample, while p99 latency rose on
both fixtures. The v1 numbers reflect packed frames and block-cache
reuse. The v2 fixture fetched one aligned 4 KiB block per 4 KiB read.

The writable probe runs four readers alongside two writers, each
publishing 32 overwrites of a separate file. It drops the detached
guest device's block cache before each pass and uses the same offsets
in both four-reader passes. It reports how many read syscalls intersect
a writer's syscall interval, including fsync for deferred writeback.
The probe verifies the checkpoint count and final writes after remount.
In one earlier QEMU run, the four-reader pass took 35.4 ms with 1.50 ms p99.
With the writer active, it took 94.6 ms with 3.45 ms p99. Cumulative
read-lock wait rose from 25.9 ms to 263.3 ms, with the same device
read volume and nearly the same time spent decoding.

With separate snapshot-lock counters enabled, a subsequent mixed pass
recorded 333 ms of snapshot-lock wait out of 363 ms of total read-lock
wait (92%). The four-reader pass without a writer recorded no
snapshot-lock wait. These results point to checkpoint serialization as
the main contributor to lock wait in the mixed guest workload.

Deferred writeback, synchronous file updates, cold recompression, and
namespace and attribute updates, and orphan cleanup release the snapshot
lock during checkpoint I/O. Other publishers wait
or defer while retained checkpoint roots remain pinned. Preparation and
installation still take the exclusive lock.

The mixed NVMe probe now uses two writers for 64 checkpoint updates in
each pass and verifies both files after remount. In one QEMU run after
the synchronous change, the four readers recorded 115 ms of cumulative
snapshot-lock wait with synchronous writes and 89 ms with deferred
writes followed by `fsync`. These samples use a different workload
from the earlier single-writer measurements.

One mixed run with immediate writeback scheduling recorded 64 deferred
worker starts and 8.0 ms of cumulative queue time. Its callers spent
149.5 ms across 121 drains, which can include callers waiting on the
same checkpoint. The preflush and final flush accumulated 22.4 ms
and 18.1 ms, respectively.

The regular VM suite also prints preparation and checkpoint I/O times
for an append and a short overwrite on a 4,098-extent v4 table. The
append uses a bank with unknown contents. The overwrite follows bank
rotation and can use dirty-block publication. This fixture checks the
work done by each phase under emulation. The two operations have
different allocation and metadata costs.

The v4 extent-limit probe also times preparation for a one-byte
overwrite on a 131,072-extent checkpoint. Six QEMU TCG runs compared
the allocator before and after it began skipping the occupied physical
prefix. Baseline samples were 108, 607, and 95 ms. Samples with the
change were 112, 124, and 113 ms. All six runs passed remount and
offline verification. The timer includes extent-table validation and
snapshot construction. These samples do not establish an improvement
in total preparation time.

With a separate placement timer, two runs starting the first-fit scan
at the beginning of the data area spent 1.70 and 1.91 ms finding space.
Two runs starting at the recorded first gap spent 0.15 and 0.14 ms.
All four runs used the same kernel instrumentation and verified both
checkpoints offline. The placement improvement is specific to the
fixture's occupied prefix. Total preparation still took 87–130 ms.

Reusing an extent slot can insert a new allocation out of physical
order. When only one row is displaced, validation now rotates that row
into its sorted position. It uses iterative heapsort for general
disorder. In the v4 limit probe, two slot-reuse preparation samples took
159 and 526 ms with heapsort and 69 and 75 ms with the fast path. All
four guest runs verified the reopened data and both checkpoints.

Checkpoint preparation now computes one metadata checksum using the
kernel CRC-32 routine and validates the same buffer's table and ranges.
Mount and offline verification still check the stored checksum.
Two QEMU overwrite samples took about 181–183 ms with the single
checksum pass and 94–100 ms with the prior code. An earlier run with
one pass took 66 ms. The probe times full preparation and does not
isolate checksum cost.

- The current VFS readahead groups locked folios by logical chunk and
  decodes each requested span once with a synchronous demand fallback.
  Measure cold-cache misses and contention before adding asynchronous
  submission or coalescing requests across callbacks. Mounts allow up to
  order-two folios, capped at one logical chunk. The VFS chooses the
  actual folio size. The guest suite exercises cache invalidation after
  synchronous and deferred overwrites, truncate, and hole punch.
  The wide NVMe probe compares order limits 0, 2, 2, and 0 on the
  same 16 MiB sequential read, dropping the guest backing cache each
  time. One QEMU run fetched 8,396,800 bytes and decoded 128 frames
  per pass. The order-two passes filled 1,022 large folios and took
  226 and 213 ms. The base-page passes took 389 and 237 ms.
  The elapsed times include emulation and host-cache effects.
  A follow-up run timed the read stages separately. All four passes
  used 128 backing windows. Cumulative backing-window time was
  82–91 ms, payload CRC time was 10–12 ms, and decode time was
  24–27 ms. The final base-page pass and the two order-two passes
  finished within about 16 ms of each other. These runs leave a
  folio-size throughput advantage unverified.
  After adding paired backing readahead for packed v1 images, a guest
  run recorded 64 pair submissions for the 128 sequential frames in
  each pass. Synchronous backing-window time was 21–47 ms. That counter
  excludes initial speculative submission time, so compare elapsed
  time and block traces when evaluating the full cost.
  With the folio cap held at order two, one guest run took 134 and
  178 ms with paired submission enabled and 127 and 132 ms with it
  disabled. All passes fetched 8,396,800 bytes. This sample shows no
  repeatable advantage for paired submission on this emulated fixture.
  Switching speculative submission to the buffer cache's batch helper
  preserved merged requests and demand fallback after an injected error.
  In the follow-up order-two comparison, paired passes took 139–142 ms
  and unpaired passes took 126–127 ms, with identical device traffic.
  In a later comparison using QEMU `cache=none`, order-two paired passes
  took 169–203 ms and unpaired passes took 271–291 ms. With QEMU's
  default writeback cache in the same comparison, both modes took
  134–140 ms. All passes fetched the same guest device bytes.
  The result supports keeping pairing configurable for different
  backing latency. Physical NVMe performance remains unmeasured.
  The probe now runs both paired-first and unpaired-first order-two
  sequences. A balanced run with `cache=none` took 140–157 ms paired
  and 139–160 ms unpaired, with identical device traffic. That run
  did not reproduce the earlier separation. With writeback caching,
  the paired range was 214–280 ms and the unpaired range was 223–565 ms.
  Block tracing with `cache=none` measured 66 requests for each
  order-two paired pass and 128 for each unpaired pass, with the same
  device bytes. The largest request grew from 68 KiB to 132 KiB.
  Both order-zero paired passes still issued 128 requests despite
  recording 64 pair attempts. The trace reconciles commands and sectors
  with the device counters for each pass.
  A follow-up added paired and unpaired controls at order zero. Both
  order-zero settings and unpaired order two issued 128 requests per
  pass. Paired order two repeatedly issued 66 requests. The pairing
  effect on request count depended on the folio setting in this fixture.
  Both order-one controls also issued 128 requests per pass, with or
  without pairing, while filling 2,044 large folios. In this fixture,
  coalescing across compressed chunks was observed at order two.
  On CachyOS 6.18 LTS, the same wide fixture issued 128 requests with
  pairing on and off. The regression checks that pairing adds no
  requests and logs both counts. The indexed partition trace separately
  requires that two adjacent payload reads merge into one request.
  On the 4 KiB indexed fixture, pairing also reduces the filesystem's
  read windows from four to three. The two chunks share a metadata lookup,
  and both extent records are reused when the folios are filled. The
  second record is checked against the active checkpoint before reuse.
- Evaluate direct multi-page bios and bounded in-flight chunks against the
  existing plugged read batches. Preserve buffer-cache coherence and use
  multiple bios for parallelism when the underlying queue can use them. Keep sleeping decode
  work out of bio completion context. Measure physical read amplification,
  decode cycles, queue occupancy, and tail latency.
- Measure snapshot-lock contention on writable mounts. Evaluate pinning
  individual extents or immutable snapshots if commits stall cold reads. Evaluate
  CPU affinity, NUMA locality, workqueue scheduling, and memory pressure
  before choosing per-CPU workspace counts. Track chunk-cache eviction,
  reader contention, and redundant decompressions.
- For writable images, allocate related compressed extents together when it
  helps coalescing. Measure the cost of alignment and fragmentation against
  physical throughput and write amplification. Keep durability ordering
  correct when completions arrive out of order.
- Instrument `block:block_bio_queue`, `block:block_rq_issue`,
  `block:block_rq_complete`, filemap and writeback tracepoints, workqueue
  events, and filesystem-specific decode latency and cache-hit events.
  Compare sequential and random reads, warm and cold caches, scaling with
  readers, physical bytes per logical byte, time spent in Zstd, and p50/p99
  latency. Use fio or a synthetic `pread` harness before replaying a
  captured Lean workload. Record compression and storage settings alongside
  baseline results.
