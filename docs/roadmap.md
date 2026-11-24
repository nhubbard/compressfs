# Writable operation and I/O roadmap

The [Phase 5 writable design](writable-design.md) specifies the proposed
v2 format, buffered writeback, copy-on-write checkpoints, recovery,
sync semantics, and adaptive compression. It also defines the gates
for introducing each writable feature.

## NVMe and multiqueue I/O

The filesystem is a client of the Linux block layer. The current synchronous
4 KiB buffer-head reader establishes a baseline over loop. Evaluate changes
using a disposable image and controlled storage rather than production paths.
[Linux blk-mq documentation](https://docs.kernel.org/block/blk-mq.html)

- The current VFS readahead groups locked folios by logical chunk and
  decodes each requested span once with a synchronous demand fallback.
  Measure cold-cache misses and contention before adding asynchronous
  submission or coalescing requests across callbacks. Evaluate larger
  folios with EOF and cross-chunk cases before enabling them.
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
