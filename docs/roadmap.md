# Writable operation and I/O roadmap

## Buffered writes and crash consistency

Use a new format version with a sparse logical extent index, mutable inode
records, and a recoverable free-space map. Keep the 128 KiB logical chunk
initially so the read path retains the same mapping. Add a raw extent type and
per-extent encoding flags. Benchmark small and random writes before choosing
a format that requires rewriting a full compressed chunk for every dirty
subrange.

1. **Page-cache ownership.** Buffered writes and any eventual mmap write faults
   use the inode page cache as the source of dirty bytes. On partial writes
   into an existing chunk, preserve untouched bytes from an earlier committed
   generation. Use an inode range or chunk lock and an extent generation to
   order writeback, truncate, holes, and background replacement. Invalidate
   cached decoded chunks when their generation changes.
2. **Writeback staging.** Reserve data and metadata space before admitting
   dirty ranges where feasible. Capture a stable chunk snapshot for each
   writeback job. Newer writes redirty the folios or advance the generation
   so the older writeback cannot publish stale data over them. Use bounded
   worker queues and start with raw or quickly compressed extents. Implement
   reclaim-safe allocation and mempools before enabling background writeback.
3. **Copy-on-write commit.** Allocate a new data extent, write its checked
   payload, and write new metadata that maps it. Persist data and metadata
   in order with appropriate block flush/FUA semantics. Publish a checksummed,
   monotonically sequenced checkpoint through alternating slots, with ordering
   barriers and a validated recovery path. Keep old extents until a durable
   checkpoint references the replacement, all old mapping readers drop their
   references, and no retained recovery root needs those extents. Include
   allocation state in the commit so recovery can reclaim interrupted writes.
4. **fsync and disk full.** Flush the required dirty data and metadata
   checkpoint before successful `fsync`. Include file size and the relevant
   inode updates, with separate directory `fsync` semantics for namespace
   changes. Propagate I/O and writeback failures via VFS mapping error
   tracking and handle reservations exhausted with `ENOSPC`. Retain the last
   readable extent if a replacement fails. Reserve metadata headroom for
   committing progress at low free space. Crash-inject during every checkpoint
   stage and exercise short writes, concurrent truncate, hard failures,
   writeback retries, and watchdog timeouts. [iomap and writeback operations](https://docs.kernel.org/filesystems/iomap/operations.html)

## Adaptive compression

Give foreground writes and fault-driven reads priority. Start with raw or
fast compression for writeback, then benchmark level 10 as an asynchronous
first pass and level 19 after a configurable cold interval (60 seconds is a
workload hypothesis). Use a bounded revisit policy that considers CPU load,
queue depth, memory pressure, time since access, rewrite rate, and expected
physical bytes saved. Coalesce repeat work, cap work per mount, and apply
backpressure before ingest can consume all free space. Work already enqueued
can be cancelled if a generation changes or a chunk becomes hot.

A recompression job verifies the original generation, stages a replacement
extent, and publishes it through the same durable copy-on-write path. Revalidate
the generation under the chunk lock before committing. Recompression only
changes encoding. The same logical bytes remain usable in resident page-cache
folios, with invalidation of generation-specific decoded scratch. Cancel
and drain jobs before freeing a mount. For evaluation, export per-mount
compression and queue counters plus trace events and aggregate them in
userspace.

## NVMe and multiqueue I/O

The filesystem is a client of the Linux block layer. The current synchronous
4 KiB buffer-head reader establishes a baseline over loop. Evaluate changes
using a disposable image and controlled storage rather than production paths.
[Linux blk-mq documentation](https://docs.kernel.org/block/blk-mq.html)

- Implement chunk-aware VFS readahead after measuring cold-cache misses.
  Group locked folios by extent, coalesce in-flight requests, and decode a
  frame once into the folios that need it. Keep a bounded synchronous
  fallback for demand reads. Evaluate larger folios with EOF and cross-chunk
  cases before enabling them.
- Submit contiguous physical ranges in bios and bound the number of in-flight
  chunks. Consider plugging adjacent disk reads, then use multiple bios for
  parallelism when the underlying queue can use them. Keep sleeping decode
  work out of bio completion context. Measure physical read amplification,
  decode cycles, queue occupancy, and tail latency.
- Replace the single-mount scratch lock with bounded worker-local contexts
  plus a small shared in-flight map when measurements warrant it. Evaluate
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
