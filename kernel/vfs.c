// SPDX-License-Identifier: GPL-2.0-only

#include <linux/atomic.h>
#include <linux/bio.h>
#include <linux/blkdev.h>
#ifndef COMPRESSFS_LINUX_6_18
#include <linux/blk_plug.h>
#include <linux/fs_dirent.h>
#endif
#include <linux/capability.h>
#include <linux/buffer_head.h>
#include <linux/completion.h>
#include <linux/cpumask.h>
#include <linux/fs_context.h>
#include <linux/falloc.h>
#include <linux/fileattr.h>
#include <linux/fs_parser.h>
#include <linux/highmem.h>
#include <linux/jiffies.h>
#include <linux/ktime.h>
#include <linux/log2.h>
#include <linux/math64.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/mount.h>
#include <linux/mutex.h>
#include <linux/overflow.h>
#include <linux/pagemap.h>
#include <linux/posix_acl_xattr.h>
#include <linux/percpu_counter.h>
#include <linux/random.h>
#include <linux/rwsem.h>
#include <linux/slab.h>
#include <linux/sched.h>
#include <linux/sched/mm.h>
#include <linux/sched/signal.h>
#include <linux/seq_buf.h>
#include <linux/seq_file.h>
#include <linux/statfs.h>
#include <linux/timer.h>
#include <linux/uaccess.h>
#include <linux/uio.h>
#include <linux/unaligned.h>
#include <linux/vmalloc.h>
#include <linux/wait.h>
#include <linux/workqueue.h>
#include <linux/xattr.h>
#include <linux/fiemap.h>
#include "bridge.h"

#ifdef COMPRESSFS_LINUX_6_18
static_assert(ENODATA == 61 && ENOTEMPTY == 39 && EUCLEAN == 117 && EOPNOTSUPP == 95);
#endif

#define CFS_BLOCK 4096
/* Include a full packed frame even when it crosses both block edges. */
#define CFS_READ_BATCH_BLOCKS 64
#define CFS_WRITE_BATCH_BLOCKS 64
#define CFS_DISCARD_BATCH_BYTES (64ULL * 1024 * 1024)
#define CFS_MAGIC 0x5a534643
#define CFS_PAGED_VERSION 5
#define CFS_INDEXED_VERSION 6
#define CFS_INDEXED_TOUCH_SLOTS 4096
#define CFS_ROOT_INO 1
#define CFS_FIRST_INO 2
#define CFS_RECOMPRESS_MAX_DELAY 86400
#define CFS_RECOMPRESS_BATCH 8
#define CFS_RECOMPRESS_BUDGET_NS (20 * NSEC_PER_MSEC)
#define CFS_RECOMPRESS_ACTIVE_MS 100
#define CFS_RECOMPRESS_PRESSURE_MS 20
#define CFS_ORPHAN_DELAY_MS 100
#define CFS_ORPHAN_SLOTS 256
#define CFS_READ_WORKSPACES_DEFAULT 4
#define CFS_READ_WORKSPACES_MAX 32
#define CFS_MAX_FOLIO_ORDER 2

/* Keep the upper bound in sync with MAX_INDEXED_WRITE_BATCH_CHUNKS. */
#define CFS_INDEXED_WRITE_BATCH_MAX 64
static unsigned int indexed_write_batch_chunks = 8;

static int cfs_set_indexed_write_batch(const char *value, const struct kernel_param *param)
{
	unsigned int chunks;
	int ret = kstrtouint(value, 0, &chunks);

	if (ret)
		return ret;
	if (!chunks || chunks > CFS_INDEXED_WRITE_BATCH_MAX)
		return -EINVAL;
	*(unsigned int *)param->arg = chunks;
	return 0;
}

static const struct kernel_param_ops cfs_indexed_write_batch_ops = {
	.set = cfs_set_indexed_write_batch,
	.get = param_get_uint,
};
module_param_cb(indexed_write_batch_chunks, &cfs_indexed_write_batch_ops,
		&indexed_write_batch_chunks, 0444);
MODULE_PARM_DESC(indexed_write_batch_chunks,
		 "Indexed write transaction size in 128 KiB chunks (1-64, default 8)");

static unsigned int indexed_claim_cache_mib = 64;

static int cfs_set_indexed_claim_cache(const char *value, const struct kernel_param *param)
{
	unsigned int mib;
	int ret = kstrtouint(value, 0, &mib);

	if (ret)
		return ret;
	if (mib > 256)
		return -EINVAL;
	*(unsigned int *)param->arg = mib;
	return 0;
}

static const struct kernel_param_ops cfs_indexed_claim_cache_ops = {
	.set = cfs_set_indexed_claim_cache,
	.get = param_get_uint,
};
module_param_cb(indexed_claim_cache_mib, &cfs_indexed_claim_cache_ops,
		&indexed_claim_cache_mib, 0444);
MODULE_PARM_DESC(indexed_claim_cache_mib,
		 "MiB of spare allocation-claim map storage per indexed mount (0-256, default 64)");

size_t cfs_indexed_claim_cache_bytes(void)
{
	return (size_t)indexed_claim_cache_mib * 1024 * 1024;
}

static unsigned int indexed_safety_level = 3;

static int cfs_set_indexed_safety_level(const char *value, const struct kernel_param *param)
{
	unsigned int level;
	int ret = kstrtouint(value, 0, &level);

	if (ret)
		return ret;
	if (level != 2 && level != 3)
		return -EINVAL;
	*(unsigned int *)param->arg = level;
	return 0;
}

static const struct kernel_param_ops cfs_indexed_safety_level_ops = {
	.set = cfs_set_indexed_safety_level,
	.get = param_get_uint,
};
module_param_cb(indexed_safety_level, &cfs_indexed_safety_level_ops,
		&indexed_safety_level, 0444);
MODULE_PARM_DESC(indexed_safety_level,
		 "Indexed validation level (2: check changed inode paths, 3: default)");

enum cfs_metric {
	CFS_READ_WORKSPACE_INITS,
	CFS_READ_WORKSPACE_FALLBACKS,
	CFS_READ_WINDOWS,
	CFS_READ_BYTES,
	CFS_READ_NS,
	CFS_READ_ERRORS,
	CFS_READ_BUFFER_HITS,
	CFS_READ_BUFFER_MISSES,
	CFS_WRITE_WINDOWS,
	CFS_WRITE_BYTES,
	CFS_WRITE_NS,
	CFS_WRITE_ERRORS,
	CFS_FLUSH_CALLS,
	CFS_FLUSH_NS,
	CFS_FLUSH_ERRORS,
	CFS_PREFLUSH_NS,
	CFS_PREFLUSH_ERRORS,
	CFS_FINAL_FLUSH_NS,
	CFS_FINAL_FLUSH_ERRORS,
	CFS_FILE_PREPARE_CALLS,
	CFS_FILE_PREPARE_NS,
	CFS_WRITE_ALLOCATION_CALLS,
	CFS_WRITE_ALLOCATION_NS,
	CFS_INDEXED_WRITE_COMMITS,
	CFS_INDEXED_WRITE_COMMITTED_BYTES,
	CFS_INDEXED_VALIDATION_CALLS,
	CFS_INDEXED_VALIDATION_NS,
	CFS_INDEXED_RETAINED_MERGE_NS,
	CFS_INDEXED_RETAINED_DELTA_MERGES,
	CFS_INDEXED_DIRECTORY_PAGE_READS,
	CFS_INDEXED_INODE_LEAF_REUSES,
	CFS_INDEXED_DIRECTORY_LEAF_REUSES,
	CFS_INDEXED_ATTRIBUTE_VALIDATION_PAGES,
	CFS_INDEXED_ATTRIBUTE_CLAIM_REUSES,
	CFS_INDEXED_CLAIM_RESERVE_NS,
	CFS_INDEXED_CLAIM_BUFFER_REUSES,
	CFS_INDEXED_CLAIM_STAGE_NS,
	CFS_INDEXED_SORT_COMPACT,
	CFS_INDEXED_SORT_PACKED,
	CFS_INDEXED_SORT_FALLBACK,
	CFS_CHECKPOINT_IO_CALLS,
	CFS_CHECKPOINT_IO_NS,
	CFS_WRITEBACK_STARTS,
	CFS_WRITEBACK_QUEUE_NS,
	CFS_WRITEBACK_DRAINS,
	CFS_WRITEBACK_DRAIN_NS,
	CFS_WRITEBACK_FSYNC_SKIPS,
	CFS_WRITEBACK_FSYNC_WAIT_NS,
	CFS_CHECKPOINT_SLOT_WAITS,
	CFS_CHECKPOINT_SLOT_WAIT_NS,
	CFS_CHECKPOINT_ADMISSION_WAITS,
	CFS_CHECKPOINT_ADMISSION_WAIT_NS,
	CFS_CHECKPOINT_PUBLISHER_RETRIES,
	CFS_CHECKPOINT_PUBLISHER_SNAPSHOT_NS,
	CFS_CHECKPOINT_PUBLISHER_SLOT_NS,
	CFS_INDEXED_PREPARE_CALLS,
	CFS_INDEXED_PARALLEL_SCANS,
	CFS_INDEXED_PREPARE_NS,
	CFS_INDEXED_PREPARE_PAYLOAD_NS,
	CFS_INDEXED_PREPARE_VALIDATION_NS,
	CFS_INDEXED_PREPARE_READ_NS,
	CFS_INDEXED_PREPARE_WRITE_NS,
	CFS_INDEXED_PREPARE_NAMESPACE_PACK_NS,
	CFS_INDEXED_PREPARE_INODE_WALK_NS,
	CFS_INDEXED_PREPARE_DIRECTORY_WALK_NS,
	CFS_INDEXED_PREPARE_LINK_CHECK_NS,
	CFS_INDEXED_PREPARE_CLAIM_SORT_NS,
	CFS_INDEXED_PREPARE_EXTENT_ACCOUNTING_NS,
	CFS_INDEXED_PREPARE_NAMESPACE_EDIT_NS,
	CFS_INDEXED_ATTR_WRITE_UNLOCKED_CALLS,
	CFS_INDEXED_ATTR_WRITE_UNLOCKED_NS,
	CFS_DISCARD_CALLS,
	CFS_DISCARD_BYTES,
	CFS_DISCARD_NS,
	CFS_DISCARD_ERRORS,
	CFS_PAGED_RAW_DEFERRALS,
	CFS_PAGED_RAW_DEFERRED_BYTES,
	CFS_INDEXED_RAW_DEFERRALS,
	CFS_INDEXED_RAW_DEFERRED_BYTES,
	CFS_ENCODE_ATTEMPTS,
	CFS_ENCODE_INPUT_BYTES,
	CFS_ENCODE_NS,
	CFS_ENCODE_SIMPLE_SUCCESSES,
	CFS_ENCODE_SIMPLE_NS,
	CFS_ENCODE_WORKSPACE_BYTES,
	CFS_ENCODE_WORKSPACE_ALLOCS,
	CFS_LEVEL10_COMMITS,
	CFS_LEVEL19_COMMITS,
	CFS_CHUNK_CACHE_HITS,
	CFS_CHUNK_CACHE_MISSES,
	CFS_PAYLOAD_CRC_CALLS,
	CFS_PAYLOAD_CRC_BYTES,
	CFS_PAYLOAD_CRC_NS,
	CFS_PAYLOAD_CRC_ERRORS,
	CFS_DECODE_WORKSPACE_INITS,
	CFS_DECODE_ATTEMPTS,
	CFS_DECODE_INPUT_BYTES,
	CFS_DECODE_NS,
	CFS_DECODE_ERRORS,
	CFS_DECODE_SIMPLE_SUCCESSES,
	CFS_DECODE_SIMPLE_NS,
	CFS_READAHEAD_LOCK_SKIPS,
	CFS_READAHEAD_PAIRS,
	CFS_READAHEAD_PAIR_BYTES,
	CFS_READAHEAD_PAIR_NS,
	CFS_LARGE_READ_FOLIOS,
	CFS_READ_LOCK_CONTENTIONS,
	CFS_READ_LOCK_WAIT_NS,
	CFS_SNAPSHOT_READ_CONTENTIONS,
	CFS_SNAPSHOT_READ_WAIT_NS,
	CFS_RECOMPRESS_RECLAIMS,
	CFS_RECOMPRESS_PICK_NS,
	CFS_RECOMPRESS_PUBLISH_NS,
	CFS_RECOMPRESS_SAVED_BYTES,
	CFS_RECOMPRESS_BUSY,
	CFS_RECOMPRESS_SCAN_YIELDS,
	CFS_RECOMPRESS_FOREGROUND_DEFERRALS,
	CFS_RECOMPRESS_CPU_YIELDS,
	CFS_RECOMPRESS_BUDGET_YIELDS,
	CFS_RECOMPRESS_BATCH_YIELDS,
	CFS_RECOMPRESS_RUNS,
	CFS_RECOMPRESS_RUN_NS,
	CFS_RECOMPRESS_NO_SPACE,
	CFS_RECOMPRESS_ERRORS,
	CFS_METRICS,
};

struct cfs_read_workspace {
	struct mutex lock;
	struct cfs_read_state state;
};

#define CFS_INDEXED_ENCODE_WORKSPACES 4

struct cfs_indexed_encode_slot {
	struct mutex lock;
	struct cfs_indexed_encode_workspace *workspace;
};

static bool debug_heartbeat;
module_param(debug_heartbeat, bool, 0444);
MODULE_PARM_DESC(debug_heartbeat, "Log lockless per-mount progress once per second");
static bool debug_rust_stages;
module_param(debug_rust_stages, bool, 0444);
MODULE_PARM_DESC(debug_rust_stages, "Log indexed Rust stage entry and exit");
static bool debug_function_trace;
module_param(debug_function_trace, bool, 0644);
MODULE_PARM_DESC(debug_function_trace, "Sample line-by-line payload claim traces");

bool cfs_payload_trace_begin(bool conversion);
void cfs_payload_trace_step(bool conversion, unsigned int line, const char *phase,
			   const char *step, u64 value);
void cfs_payload_trace_caller(bool conversion, const u8 *file, size_t len, unsigned int line);

bool cfs_payload_trace_begin(bool conversion)
{
	static atomic_long_t next_check = ATOMIC_LONG_INIT(INITIAL_JIFFIES);
	static atomic_long_t next_conversion = ATOMIC_LONG_INIT(INITIAL_JIFFIES);
	atomic_long_t *next = conversion ? &next_conversion : &next_check;
	unsigned long now;
	long deadline;

	if (!READ_ONCE(debug_function_trace))
		return false;
	now = jiffies;
	deadline = atomic_long_read(next);
	/* Claim one whole invocation per function per second across all CPUs. */
	return time_after_eq(now, (unsigned long)deadline) &&
		atomic_long_try_cmpxchg(next, &deadline, now + HZ);
}

void cfs_payload_trace_step(bool conversion, unsigned int line, const char *phase,
			   const char *step, u64 value)
{
	if (READ_ONCE(debug_function_trace))
		pr_notice("compressfs: payload %s:%u pid=%d %s %s value=%llu\n",
			  conversion ? "as_payload" : "is_payload",
			  line, task_pid_nr(current), phase, step, value);
}

void cfs_payload_trace_caller(bool conversion, const u8 *file, size_t len, unsigned int line)
{
	if (READ_ONCE(debug_function_trace))
		pr_notice("compressfs: payload %s pid=%d caller=%.*s:%u\n",
			  conversion ? "as_payload" : "is_payload",
			  task_pid_nr(current), (int)min_t(size_t, len, 256), file, line);
}

void cfs_debug_rust_stage(const u8 *name, bool entering);
void cfs_debug_rust_stage(const u8 *name, bool entering)
{
	if (debug_rust_stages)
		pr_notice("compressfs: rust %s %s pid=%d\n",
			  entering ? "enter" : "exit", name, task_pid_nr(current));
}

struct cfs_sb {
	struct timer_list debug_timer;
	atomic_t debug_jobs;
	atomic_t debug_workers;
	atomic_t debug_admission;
	atomic64_t debug_publications;
	pid_t debug_admission_owner;
	unsigned long debug_admission_since;
	const char *debug_admission_phase;
	pid_t debug_prepare_pid;
	const char *debug_prepare_caller;
	pid_t debug_publish_pid;
	const char *debug_publish_phase;
	bool verify_allocations;
	struct cfs_paged_space paged_space;
	atomic64_t metrics[CFS_METRICS];
	struct percpu_counter read_iter_bytes;
	u64 mount_id[2];
	struct cfs_read_state read;
	struct cfs_read_workspace *parallel_reads;
	u32 read_workspaces;
	u32 max_folio_order;
	bool pair_readahead;
	struct rw_semaphore snapshot_lock;
	struct mutex space_stats_lock;
	struct cfs_space_stats space_stats;
	u64 space_stats_sequence;
	bool space_stats_valid;
	struct mutex checkpoint_admission;
	struct cfs_indexed_encode_slot indexed_encode[CFS_INDEXED_ENCODE_WORKSPACES];
	u64 indexed_largest_free_range;
	bool indexed_packed;
	wait_queue_head_t checkpoint_wait;
	bool private_checkpoint;
	struct task_struct *indexed_prepare_task;
	struct task_struct *indexed_prepare_worker;
	u8 *metadata;
	size_t length;
	struct cfs_mount_info info;
	struct cfs_commit_state commit;
	u32 checkpoint_error_stage;
	int indexed_fallback_error;
	int checkpoint_error;
	bool v2;
	bool mounted_writable;
	bool remounting_ro;
	bool writeback;
	bool recompress_suspended;
	bool orphan_initialized;
	bool orphan_stopped;
	spinlock_t orphan_lock;
	struct delayed_work orphan_work;
	u64 indexed_retire_hint;
	u64 indexed_orphan_cursor;
	u8 orphan_ready[CFS_ORPHAN_SLOTS];
	struct delayed_work writeback_work;
	struct cfs_prepared *pending;
	struct inode *pending_inode;
	u64 pending_since;
	u32 checkpoint_generation;
	u32 cold_seconds;
	atomic_t foreground;
	struct workqueue_struct *recompress_wq;
	struct delayed_work recompress;
	atomic64_t *last_touch;
	struct cfs_recompress_attempt *attempts;
	size_t recompress_attempt_count;
	size_t recompress_workspace_bytes;
	size_t scan_cursor;
	u64 recompress_sequence;
	struct cfs_read_state recompress_read;
	u8 *compress_output;
	struct cfs_encoder *encoder;
};

static void cfs_debug_heartbeat(struct timer_list *timer)
{
	struct cfs_sb *s = timer_container_of(s, timer, debug_timer);
	pid_t owner = READ_ONCE(s->debug_admission_owner);
	unsigned long since = READ_ONCE(s->debug_admission_since);

	pr_notice("compressfs (%s): heartbeat seq=%llu generation=%u foreground=%d admission_wait=%d admission_owner=%d admission_phase=%s admission_age_ms=%u prepare_pid=%d prepare_caller=%s publish_pid=%d publish_phase=%s private_slot=%d publications=%lld parallel_jobs=%d workers=%d writes=%lld write_windows=%lld recompress_runs=%lld checkpoint_error=%d\n",
		  s->read.sb->s_id, READ_ONCE(s->commit.sequence),
		  READ_ONCE(s->checkpoint_generation),
		  atomic_read(&s->foreground), atomic_read(&s->debug_admission),
		  owner, READ_ONCE(s->debug_admission_phase) ?: "idle",
		  owner ? jiffies_to_msecs(jiffies - since) : 0,
		  READ_ONCE(s->debug_prepare_pid),
		  READ_ONCE(s->debug_prepare_caller) ?: "idle",
		  READ_ONCE(s->debug_publish_pid),
		  READ_ONCE(s->debug_publish_phase) ?: "idle",
		  READ_ONCE(s->private_checkpoint), atomic64_read(&s->debug_publications),
		  atomic_read(&s->debug_jobs), atomic_read(&s->debug_workers),
		  atomic64_read(&s->metrics[CFS_INDEXED_WRITE_COMMITS]),
		  atomic64_read(&s->metrics[CFS_WRITE_WINDOWS]),
		  atomic64_read(&s->metrics[CFS_RECOMPRESS_RUNS]),
		  READ_ONCE(s->checkpoint_error));
	mod_timer(timer, jiffies + HZ);
}

struct cfs_mount_options {
	bool verify_allocations;
	u32 cold_seconds;
	u32 read_workspaces;
	u32 max_folio_order;
	bool recompress_set;
	bool folio_order_set;
	bool pair_readahead;
	bool writeback;
	bool pair_readahead_set;
};

static void cfs_note_access(struct inode *inode)
{
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	atomic64_t *touch = smp_load_acquire(&s->last_touch);

	u64 index = inode->i_ino - CFS_FIRST_INO;

	if (touch) {
		if (s->commit.version == CFS_INDEXED_VERSION)
			index %= CFS_INDEXED_TOUCH_SLOTS;
		atomic64_set(&touch[index], get_jiffies_64());
	}
}

int cfs_recompress_probe(struct super_block *sb, u64 index, u32 level)
{
	struct cfs_sb *s = sb->s_fs_info;
	u32 seconds = READ_ONCE(s->cold_seconds);
	u64 touched;

	if (!seconds || !s->last_touch || s->pending || atomic_read(&s->foreground))
		return -EAGAIN;
	if (s->commit.version == CFS_INDEXED_VERSION)
		index %= CFS_INDEXED_TOUCH_SLOTS;
	else if (index >= s->info.entries)
		return false;
	if (level == 10)
		seconds = min(seconds, 5U);
	touched = atomic64_read(&s->last_touch[index]);
	return time_after_eq64(get_jiffies_64(), touched + (u64)seconds * HZ);
}

bool cfs_recompress_cold(struct super_block *sb, u64 index, u32 level)
{
	return cfs_recompress_probe(sb, index, level) > 0;
}

/* Called under the exclusive snapshot lock after publication has failed. */
static void cfs_checkpoint_failed(struct cfs_sb *s, int error, u32 stage)
{
	s->checkpoint_error = error;
	s->checkpoint_error_stage = stage;
	WRITE_ONCE(s->commit.frozen, true);
	pr_err_ratelimited("compressfs (%s): checkpoint after sequence %llu failed at stage %u: %d\n",
			   s->read.sb->s_id, s->commit.sequence, stage, error);
}

static int cfs_write_checkpoint(struct cfs_sb *s, struct cfs_prepared *prepared, u32 *stage)
{
	u64 start = ktime_get_ns();
	int ret = cfs_write_pending(s->read.sb, &s->commit, prepared, stage);

	atomic64_inc(&s->metrics[CFS_CHECKPOINT_IO_CALLS]);
	atomic64_add(ktime_get_ns() - start, &s->metrics[CFS_CHECKPOINT_IO_NS]);
	return ret;
}

/* Called under the exclusive snapshot lock after releasing the slot. */
static void cfs_checkpoint_slot_released(struct cfs_sb *s)
{
	WRITE_ONCE(s->checkpoint_generation, s->checkpoint_generation + 1);
	wake_up_all(&s->checkpoint_wait);
}

/* Keep the prepared update private until both flushes have completed. */
static int cfs_publish_checkpoint(struct cfs_sb *s, struct cfs_prepared *prepared)
{
	u32 stage;
	int ret;

	WRITE_ONCE(s->private_checkpoint, true);
	up_write(&s->snapshot_lock);
	ret = cfs_write_checkpoint(s, prepared, &stage);
	down_write(&s->snapshot_lock);
	if (!ret)
		ret = cfs_apply_pending(&s->commit, &s->metadata, &s->length, prepared,
					&s->info.free_blocks);
	if (ret)
		cfs_checkpoint_failed(s, ret, stage);
	WRITE_ONCE(s->private_checkpoint, false);
	cfs_checkpoint_slot_released(s);
	cfs_drop_pending(prepared);
	return ret;
}

/* Attribute synchronous I/O to the task preparing under snapshot_lock. */
#define cfs_measure_indexed_prepare_time(s, prepare) ({ \
	u64 cfs_prepare_start = ktime_get_ns(); \
	int cfs_prepare_result; \
	if (debug_heartbeat) { \
		WRITE_ONCE((s)->debug_prepare_caller, __func__); \
		WRITE_ONCE((s)->debug_prepare_pid, task_pid_nr(current)); \
	} \
	WRITE_ONCE((s)->indexed_prepare_task, current); \
	cfs_prepare_result = (prepare); \
	WRITE_ONCE((s)->indexed_prepare_task, NULL); \
	if (debug_heartbeat) { \
		WRITE_ONCE((s)->debug_prepare_pid, 0); \
		WRITE_ONCE((s)->debug_prepare_caller, NULL); \
	} \
	atomic64_add(ktime_get_ns() - cfs_prepare_start, &(s)->metrics[CFS_INDEXED_PREPARE_NS]); \
	cfs_prepare_result; \
})

#define cfs_measure_indexed_prepare(s, prepare) ({ \
	atomic64_inc(&(s)->metrics[CFS_INDEXED_PREPARE_CALLS]); \
	cfs_measure_indexed_prepare_time(s, prepare); \
})

static bool cfs_measuring_indexed_prepare(const struct cfs_sb *s)
{
	return READ_ONCE(s->indexed_prepare_task) == current ||
	       READ_ONCE(s->indexed_prepare_worker) == current;
}

struct cfs_parallel_job {
	struct work_struct work;
	struct cfs_sb *s;
	void (*run)(void *);
	void *context;
	bool measure;
};

static void cfs_indexed_parallel_worker(struct work_struct *work)
{
	struct cfs_parallel_job *job = container_of(work, struct cfs_parallel_job, work);
	unsigned int nofs = memalloc_nofs_save();

	if (debug_heartbeat)
		atomic_inc(&job->s->debug_workers);
	if (job->measure)
		WRITE_ONCE(job->s->indexed_prepare_worker, current);
	job->run(job->context);
	if (job->measure)
		WRITE_ONCE(job->s->indexed_prepare_worker, NULL);
	if (debug_heartbeat)
		atomic_dec(&job->s->debug_workers);
	memalloc_nofs_restore(nofs);
}

bool cfs_indexed_can_parallel(void)
{
	return num_online_cpus() > 1;
}

bool cfs_indexed_can_split_scan(void)
{
	return num_online_cpus() >= 4;
}

void cfs_indexed_parallel(struct super_block *sb, bool measure, void (*worker)(void *),
			  void *worker_context, void (*foreground)(void *),
			  void *foreground_context)
{
	struct cfs_sb *s = sb->s_fs_info;
	struct cfs_parallel_job job = {
		.s = s,
		.run = worker,
		.context = worker_context,
		.measure = measure && cfs_measuring_indexed_prepare(s),
	};

	if (measure)
		atomic64_inc(&s->metrics[CFS_INDEXED_PARALLEL_SCANS]);
	INIT_WORK_ONSTACK(&job.work, cfs_indexed_parallel_worker);
	if (debug_heartbeat)
		atomic_inc(&s->debug_jobs);
	/* A scan can wait for a copy, so use separate workqueue limits. */
	queue_work(measure ? system_unbound_wq : system_dfl_long_wq, &job.work);
	foreground(foreground_context);
	flush_work(&job.work);
	if (debug_heartbeat)
		atomic_dec(&s->debug_jobs);
	destroy_work_on_stack(&job.work);
}

static int cfs_publish_indexed_update(struct cfs_sb *s, struct cfs_indexed_update *prepared,
				      u32 *failure_stage);

#if IS_REACHABLE(CONFIG_ZSTD_COMPRESS)
static int cfs_init_read_state(struct cfs_sb *s, struct cfs_read_state *state);
static void cfs_free_read_state(struct cfs_read_state *state);

static bool cfs_recompress_can_reclaim(struct cfs_sb *s)
{
	return s->cold_seconds && s->recompress_sequence &&
	       s->recompress_sequence == s->commit.sequence &&
	       !s->remounting_ro && !s->commit.frozen && !s->private_checkpoint && !s->pending &&
	       !atomic_read(&s->foreground) &&
	       (s->commit.version != CFS_INDEXED_VERSION ||
		s->info.free_blocks <= 2 * s->info.chunk_size / CFS_BLOCK) &&
	       (s->commit.version != CFS_PAGED_VERSION ||
		(s->info.free_blocks <= 2 && s->paged_space.retained_payload_bytes));
}

static void cfs_recompress_reclaim(struct cfs_sb *s)
{
	struct cfs_prepared *prepared;
	int ret;

	if (!down_write_trylock(&s->snapshot_lock))
		return;
	if (cfs_recompress_can_reclaim(s)) {
		if (s->commit.version == CFS_INDEXED_VERSION) {
			struct cfs_indexed_update *update;
			u32 failure_stage = 0;

			ret = cfs_measure_indexed_prepare(s,
				cfs_prepare_reclaim_indexed(s->metadata, &update));
			if (ret > 0)
				ret = cfs_publish_indexed_update(s, update, &failure_stage) ?: ret;
			if (ret > 0)
				s->commit.sequence++;
			else if (failure_stage)
				cfs_checkpoint_failed(s, ret, failure_stage);
		} else if (s->commit.version == CFS_PAGED_VERSION) {
			u32 failure_stage = 0;

			ret = cfs_reclaim_paged(s->read.sb, s->metadata, &s->paged_space,
						&failure_stage);
			if (ret > 0) {
				s->commit.sequence++;
				s->info.free_blocks = s->paged_space.free_bytes / CFS_BLOCK;
			} else if (failure_stage) {
				cfs_checkpoint_failed(s, ret, failure_stage);
			}
		} else {
			ret = cfs_prepare_reclaim(&s->commit, s->info.image_len, s->metadata,
						  s->length, s->info.free_blocks, &prepared);
			if (ret > 0)
				ret = cfs_publish_checkpoint(s, prepared) ?: ret;
		}
		if (ret > 0)
			atomic64_inc(&s->metrics[CFS_RECOMPRESS_RECLAIMS]);
		else if (ret < 0)
			atomic64_inc(&s->metrics[CFS_RECOMPRESS_ERRORS]);
		if (ret != -ENOMEM)
			s->recompress_sequence = 0;
	}
	up_write(&s->snapshot_lock);
}

static int cfs_match_ino(struct inode *inode, void *key)
{
	return inode->i_ino == *(u64 *)key;
}

static bool cfs_recompress_foreground(struct cfs_sb *s)
{
	if (!atomic_read(&s->foreground))
		return false;
	atomic64_inc(&s->metrics[CFS_RECOMPRESS_FOREGROUND_DEFERRALS]);
	return true;
}

enum cfs_recompress_result {
	CFS_RECOMPRESS_IDLE,
	CFS_RECOMPRESS_PROGRESS,
	CFS_RECOMPRESS_CONTENDED,
};

static enum cfs_recompress_result cfs_recompress_one(struct cfs_sb *s)
{
	struct super_block *sb = s->read.sb;
	struct cfs_recompress_candidate candidate;
	struct cfs_prepared *prepared;
	struct inode *inode = NULL;
	unsigned int nofs;
	ssize_t stored;
	size_t workspace_bytes;
	bool simple;
	u64 start;
	bool reclaim, contended = false;
	bool paged = s->commit.version == CFS_PAGED_VERSION;
	bool indexed = s->commit.version == CFS_INDEXED_VERSION;
	int picked;

	/* Foreground operations win both snapshot lock acquisitions. */
	if (!READ_ONCE(s->cold_seconds) ||
	    !(READ_ONCE(sb->s_flags) & SB_ACTIVE) || sb_rdonly(sb))
		return CFS_RECOMPRESS_IDLE;
	contended = cfs_recompress_foreground(s);
	if (contended || !sb_start_write_trylock(sb)) {
		atomic64_inc(&s->metrics[CFS_RECOMPRESS_BUSY]);
		return contended ? CFS_RECOMPRESS_CONTENDED : CFS_RECOMPRESS_IDLE;
	}
	nofs = memalloc_nofs_save();
	if (!down_read_trylock(&s->snapshot_lock))
		goto release;
	picked = 0;
	contended = s->private_checkpoint || s->pending || cfs_recompress_foreground(s);
	if (s->remounting_ro || contended) {
		atomic64_inc(&s->metrics[CFS_RECOMPRESS_BUSY]);
	} else if (!s->commit.frozen && s->info.free_blocks <= (paged ? 2 : 1)) {
		atomic64_inc(&s->metrics[CFS_RECOMPRESS_NO_SPACE]);
	} else if (!s->commit.frozen && !(indexed && cfs_recompress_can_reclaim(s))) {
		/* Under pressure, reclaim the last indexed saving before scanning again. */
		start = ktime_get_ns();
		if (indexed)
			picked = cfs_recompress_pick_indexed(&s->recompress_read, s->metadata,
				s->attempts, s->recompress_attempt_count, &s->scan_cursor, &candidate);
		else if (paged)
			picked = cfs_recompress_pick_paged(&s->recompress_read, s->metadata,
				s->attempts, s->recompress_attempt_count, &s->scan_cursor, &candidate);
		else
			picked = cfs_recompress_pick(&s->recompress_read, &s->commit, s->info.image_len,
						     s->metadata, s->length, s->attempts,
						     &s->scan_cursor, &candidate);
		atomic64_add(ktime_get_ns() - start, &s->metrics[CFS_RECOMPRESS_PICK_NS]);
	}
	reclaim = !picked && cfs_recompress_can_reclaim(s);
	up_read(&s->snapshot_lock);
	if (reclaim)
		cfs_recompress_reclaim(s);
	memalloc_nofs_restore(nofs);
	sb_end_write(sb);
	if (picked == -EAGAIN) {
		atomic64_inc(&s->metrics[CFS_RECOMPRESS_BUSY]);
		atomic64_inc(&s->metrics[CFS_RECOMPRESS_SCAN_YIELDS]);
	} else if (picked < 0) {
		atomic64_inc(&s->metrics[CFS_RECOMPRESS_ERRORS]);
	}
	if (picked <= 0)
		return contended || picked == -EAGAIN ? CFS_RECOMPRESS_CONTENDED : CFS_RECOMPRESS_IDLE;
	if (cfs_recompress_foreground(s)) {
		atomic64_inc(&s->metrics[CFS_RECOMPRESS_BUSY]);
		cfs_recompress_retry(s->recompress_attempt_count, s->attempts, &candidate);
		return CFS_RECOMPRESS_CONTENDED;
	}

	/* No device extent or filesystem lock is pinned during CPU work. */
	start = ktime_get_ns();
	stored = cfs_encode_frame(s->encoder, s->recompress_read.decoded, candidate.visible, s->compress_output,
				  s->info.max_stored, candidate.level, &workspace_bytes, &simple);
	cfs_account_encode(sb, candidate.visible, s->recompress_workspace_bytes, workspace_bytes, start,
			   simple);
	s->recompress_workspace_bytes = workspace_bytes;
	if (stored < 0) {
		atomic64_inc(&s->metrics[CFS_RECOMPRESS_ERRORS]);
		cfs_recompress_retry(s->recompress_attempt_count, s->attempts, &candidate);
		return CFS_RECOMPRESS_IDLE;
	}
	if (!stored || ((paged || indexed) && DIV_ROUND_UP(stored, CFS_BLOCK) >=
					      DIV_ROUND_UP(candidate.stored, CFS_BLOCK)))
		return CFS_RECOMPRESS_PROGRESS;
	/* Paged and indexed publication borrow the worker's block-rounded buffer. */
	if (paged || indexed)
		memset(s->compress_output + stored, 0, round_up(stored, CFS_BLOCK) - stored);
	contended = cfs_recompress_foreground(s);
	if (contended || !sb_start_write_trylock(sb)) {
		atomic64_inc(&s->metrics[CFS_RECOMPRESS_BUSY]);
		cfs_recompress_retry(s->recompress_attempt_count, s->attempts, &candidate);
		return contended ? CFS_RECOMPRESS_CONTENDED : CFS_RECOMPRESS_IDLE;
	}
	nofs = memalloc_nofs_save();
	picked = -EAGAIN;
	if (down_write_trylock(&s->snapshot_lock)) {
		u64 blocks = DIV_ROUND_UP(stored, CFS_BLOCK);
		u64 chunk_blocks = s->info.chunk_size / CFS_BLOCK;
		u64 reserve = s->info.free_blocks > chunk_blocks ? chunk_blocks : 1;

		/* Below one raw chunk, allow reclamation while leaving a data block. */
		if (!s->cold_seconds || s->remounting_ro || s->private_checkpoint ||
		    s->pending || s->commit.frozen || cfs_recompress_foreground(s))
			picked = -EAGAIN;
		else if (s->info.free_blocks < reserve + blocks)
			picked = -ENOSPC;
		else if (indexed) {
			struct cfs_indexed_update *update;
			u32 failure_stage = 0;

			start = ktime_get_ns();
			picked = cfs_recompress_prepare_indexed(sb, s->metadata, &candidate,
				s->compress_output, stored, s->info.free_blocks - reserve, &update);
			if (picked > 0) {
				int ret = cfs_publish_indexed_update(s, update, &failure_stage);

				if (ret)
					picked = ret;
			}
			atomic64_add(ktime_get_ns() - start, &s->metrics[CFS_RECOMPRESS_PUBLISH_NS]);
			if (picked > 0)
				s->commit.sequence++;
			else if (failure_stage)
				cfs_checkpoint_failed(s, picked, failure_stage);
		}
		else if (paged) {
			u32 failure_stage = 0;

			start = ktime_get_ns();
			picked = cfs_recompress_publish_paged(sb, s->metadata, &candidate,
				s->compress_output, stored, s->info.free_blocks - reserve,
				&s->paged_space, &failure_stage);
			atomic64_add(ktime_get_ns() - start, &s->metrics[CFS_RECOMPRESS_PUBLISH_NS]);
			if (picked > 0) {
				s->commit.sequence++;
				s->info.free_blocks = s->paged_space.free_bytes / CFS_BLOCK;
			} else if (failure_stage) {
				cfs_checkpoint_failed(s, picked, failure_stage);
			}
		}
		else
			picked = cfs_prepare_recompress(sb, &s->commit, s->info.image_len,
							s->metadata, s->length, &candidate,
							s->compress_output, stored, &prepared, s->attempts);
		if (!paged && !indexed && picked > 0) {
			start = ktime_get_ns();
			picked = cfs_publish_checkpoint(s, prepared) ?: picked;
			atomic64_add(ktime_get_ns() - start, &s->metrics[CFS_RECOMPRESS_PUBLISH_NS]);
		}
		if (picked > 0) {
			u64 saved = (DIV_ROUND_UP(candidate.stored, CFS_BLOCK) - blocks) * CFS_BLOCK;
			u64 ino = candidate.index + CFS_FIRST_INO;
			bool isnew;

			/* A later iget reads the new checkpoint if no inode is cached. */
#ifdef COMPRESSFS_LINUX_6_18
			inode = ilookup5_nowait(sb, ino, cfs_match_ino, &ino);
			/* Lookup and inode initialization are serialized by snapshot_lock. */
			isnew = inode && (inode_state_read_once(inode) & I_NEW);
#else
			inode = ilookup5_nowait(sb, ino, cfs_match_ino, &ino, &isnew);
#endif
			if (inode && !isnew)
				inode_sub_bytes(inode, saved);
			s->recompress_sequence = s->commit.sequence;
			atomic64_add(saved, &s->metrics[CFS_RECOMPRESS_SAVED_BYTES]);
			atomic64_inc(&s->metrics[candidate.level == 10 ?
						 CFS_LEVEL10_COMMITS : CFS_LEVEL19_COMMITS]);
		}
		up_write(&s->snapshot_lock);
	}
	iput(inode);
	if (picked == -EAGAIN)
		atomic64_inc(&s->metrics[CFS_RECOMPRESS_BUSY]);
	else if (picked == -ENOSPC)
		atomic64_inc(&s->metrics[CFS_RECOMPRESS_NO_SPACE]);
	else if (picked < 0)
		atomic64_inc(&s->metrics[CFS_RECOMPRESS_ERRORS]);
	if (picked == -EAGAIN || picked == -ENOSPC || picked == -ENOMEM)
		cfs_recompress_retry(s->recompress_attempt_count, s->attempts, &candidate);
	memalloc_nofs_restore(nofs);
	sb_end_write(sb);
	if (picked >= 0)
		return CFS_RECOMPRESS_PROGRESS;
	return picked == -EAGAIN ? CFS_RECOMPRESS_CONTENDED : CFS_RECOMPRESS_IDLE;
release:
	atomic64_inc(&s->metrics[CFS_RECOMPRESS_BUSY]);
	memalloc_nofs_restore(nofs);
	sb_end_write(sb);
	return CFS_RECOMPRESS_CONTENDED;
}

static void cfs_recompress_work(struct work_struct *work)
{
	struct cfs_sb *s = container_of(to_delayed_work(work), struct cfs_sb, recompress);
	unsigned long delay = HZ;
	u64 start = ktime_get_ns();
	unsigned int i;

	for (i = 0; i < CFS_RECOMPRESS_BATCH; i++) {
		enum cfs_recompress_result result;
		unsigned int active_ms = CFS_RECOMPRESS_ACTIVE_MS;
		bool pressure;

		if (need_resched()) {
			atomic64_inc(&s->metrics[CFS_RECOMPRESS_CPU_YIELDS]);
			break;
		}
		result = cfs_recompress_one(s);
		pressure = s->commit.version == CFS_INDEXED_VERSION &&
			READ_ONCE(s->info.free_blocks) < READ_ONCE(s->info.image_len) / CFS_BLOCK / 20;
		if (pressure)
			active_ms = CFS_RECOMPRESS_PRESSURE_MS;
		if (result != CFS_RECOMPRESS_PROGRESS) {
			/* Foreground still wins every acquisition. Retry sooner
			 * only when work was deferred on a nearly full volume.
			 */
			delay = pressure && result == CFS_RECOMPRESS_CONTENDED ?
				msecs_to_jiffies(active_ms) : HZ;
			break;
		}
		delay = msecs_to_jiffies(active_ms);
		if (ktime_get_ns() - start >= CFS_RECOMPRESS_BUDGET_NS) {
			atomic64_inc(&s->metrics[CFS_RECOMPRESS_BUDGET_YIELDS]);
			break;
		}
		cond_resched();
	}
	if (i == CFS_RECOMPRESS_BATCH)
		atomic64_inc(&s->metrics[CFS_RECOMPRESS_BATCH_YIELDS]);
	atomic64_inc(&s->metrics[CFS_RECOMPRESS_RUNS]);
	atomic64_add(ktime_get_ns() - start, &s->metrics[CFS_RECOMPRESS_RUN_NS]);
	if (READ_ONCE(s->cold_seconds))
		queue_delayed_work(s->recompress_wq, &s->recompress, delay);
}

static int cfs_start_recompress(struct cfs_sb *s, u32 delay)
{
	struct cfs_read_state read = {};
	struct cfs_recompress_attempt *attempts;
	struct workqueue_struct *queue;
	struct cfs_encoder *encoder;
	atomic64_t *touch;
	unsigned int nofs;
	u8 *output;
	u64 now;
	bool indexed = s->commit.version == CFS_INDEXED_VERSION;
	size_t count = indexed || s->commit.version == CFS_PAGED_VERSION ? 4096 : s->info.max_extents;
	unsigned int touch_count = indexed ? CFS_INDEXED_TOUCH_SLOTS : s->info.file_slots;
	int ret = -ENOMEM;

	if (!delay)
		return 0;
	nofs = memalloc_nofs_save();
	touch = kvcalloc(max_t(u32, 1, touch_count), sizeof(*touch), GFP_KERNEL);
	attempts = kvcalloc(count, sizeof(*attempts), GFP_KERNEL);
	/* The Rust encoder borrows this as an initialized byte slice. */
	output = vzalloc(round_up(s->info.max_stored, CFS_BLOCK));
	encoder = cfs_encoder_create();
	if (!touch || !attempts || !output || !encoder || cfs_init_read_state(s, &read))
		goto free_resources;
	queue = alloc_workqueue("cfs-recompress", WQ_UNBOUND | WQ_FREEZABLE, 1);
	if (!queue)
		goto free_resources;

	down_write(&s->snapshot_lock);
	if (s->commit.frozen || s->remounting_ro) {
		ret = s->commit.frozen ? -EIO : -EROFS;
		up_write(&s->snapshot_lock);
		destroy_workqueue(queue);
		goto free_resources;
	}
	now = get_jiffies_64();
	for (unsigned int i = 0; i < touch_count; i++)
		atomic64_set(&touch[i], now);
	s->attempts = attempts;
	s->recompress_attempt_count = count;
	s->recompress_read = read;
	s->compress_output = output;
	s->encoder = encoder;
	s->recompress_wq = queue;
	INIT_DELAYED_WORK(&s->recompress, cfs_recompress_work);
	WRITE_ONCE(s->cold_seconds, delay);
	smp_store_release(&s->last_touch, touch);
	up_write(&s->snapshot_lock);
	queue_delayed_work(queue, &s->recompress, HZ);
	memalloc_nofs_restore(nofs);
	return 0;

free_resources:
	cfs_free_read_state(&read);
	cfs_encoder_destroy(encoder);
	vfree(output);
	kvfree(attempts);
	kvfree(touch);
	memalloc_nofs_restore(nofs);
	return ret;
}
#else
static int cfs_start_recompress(struct cfs_sb *s, u32 delay)
{
	return delay ? -EOPNOTSUPP : 0;
}
#endif

void cfs_account_paged_raw_deferral(struct super_block *sb, size_t bytes)
{
	struct cfs_sb *s = sb->s_fs_info;

	atomic64_inc(&s->metrics[CFS_PAGED_RAW_DEFERRALS]);
	atomic64_add(bytes, &s->metrics[CFS_PAGED_RAW_DEFERRED_BYTES]);
}

void cfs_account_indexed_raw_deferral(struct super_block *sb, size_t chunks, size_t bytes)
{
	struct cfs_sb *s = sb->s_fs_info;

	atomic64_add(chunks, &s->metrics[CFS_INDEXED_RAW_DEFERRALS]);
	atomic64_add(bytes, &s->metrics[CFS_INDEXED_RAW_DEFERRED_BYTES]);
}

void cfs_account_encode(struct super_block *sb, size_t bytes, size_t old_workspace,
			size_t workspace, u64 start, bool simple)
{
	struct cfs_sb *s = sb->s_fs_info;
	u64 elapsed = ktime_get_ns() - start;

	if (workspace > old_workspace) {
		atomic64_add(workspace - old_workspace, &s->metrics[CFS_ENCODE_WORKSPACE_BYTES]);
		atomic64_inc(&s->metrics[CFS_ENCODE_WORKSPACE_ALLOCS]);
	}
	atomic64_inc(&s->metrics[CFS_ENCODE_ATTEMPTS]);
	atomic64_add(bytes, &s->metrics[CFS_ENCODE_INPUT_BYTES]);
	atomic64_add(elapsed, &s->metrics[CFS_ENCODE_NS]);
	if (simple) {
		atomic64_inc(&s->metrics[CFS_ENCODE_SIMPLE_SUCCESSES]);
		atomic64_add(elapsed, &s->metrics[CFS_ENCODE_SIMPLE_NS]);
	}
}

u8 *cfs_alloc_zeroed_nofs(size_t len)
{
	return kvzalloc(len, GFP_NOFS);
}

/* Both directions use the same block-device buffer cache. */
static void cfs_put_buffers(struct buffer_head **buffers, unsigned int count)
{
	while (count)
		brelse(buffers[--count]);
}

static int cfs_pin_buffers(struct super_block *sb, sector_t block,
			   struct buffer_head **buffers, unsigned int count, gfp_t gfp)
{
	unsigned int i = 0;
	int ret;

	while (i < count) {
		struct buffer_head *bh = sb_getblk_gfp(sb, block + i, gfp);

		if (!bh) {
			ret = -ENOMEM;
			goto failed;
		}
		buffers[i++] = bh;
		if (!buffer_mapped(bh)) {
			ret = -EIO;
			goto failed;
		}
	}
	return 0;

failed:
	cfs_put_buffers(buffers, i);
	return ret;
}

static int cfs_wait_write_buffers(struct buffer_head **buffers, unsigned int count)
{
	unsigned int i;
	int ret = 0;

	for (i = 0; i < count; i++) {
		wait_on_buffer(buffers[i]);
		if (!buffer_uptodate(buffers[i]) || buffer_write_io_error(buffers[i]))
			ret = -EIO;
	}
	return ret;
}

static int cfs_read_block(struct super_block *sb, u64 offset, u8 *dst, size_t len)
{
	struct cfs_sb *s = sb->s_fs_info;
	struct buffer_head *bh;
	int ret;

	ret = cfs_pin_buffers(sb, offset / CFS_BLOCK, &bh, 1, GFP_NOFS | __GFP_MOVABLE);
	if (ret)
		return ret;
	if (buffer_uptodate(bh)) {
		atomic64_inc(&s->metrics[CFS_READ_BUFFER_HITS]);
	} else {
		atomic64_inc(&s->metrics[CFS_READ_BUFFER_MISSES]);
		ret = bh_read(bh, 0);
	}
	if (!ret)
		memcpy(dst, bh->b_data + offset % CFS_BLOCK, len);
	brelse(bh);
	return ret;
}

/* Keep the batch array off the stack during nested metadata page reads. */
static noinline int cfs_read_window(struct super_block *sb, u64 offset, u8 *dst, size_t len)
{
	struct cfs_sb *s = sb->s_fs_info;
	struct buffer_head *buffers[CFS_READ_BATCH_BLOCKS];
	size_t within = offset % CFS_BLOCK;
	unsigned int count = DIV_ROUND_UP(within + len, CFS_BLOCK);
	unsigned int hits = 0;
	unsigned int i;
	struct blk_plug plug;
	int ret;

	ret = cfs_pin_buffers(sb, offset / CFS_BLOCK, buffers, count, GFP_NOFS | __GFP_MOVABLE);
	if (ret)
		return ret;

	for (i = 0; i < count; i++)
		hits += buffer_uptodate(buffers[i]);
	if (hits)
		atomic64_add(hits, &s->metrics[CFS_READ_BUFFER_HITS]);
	if (hits < count) {
		atomic64_add(count - hits, &s->metrics[CFS_READ_BUFFER_MISSES]);
		/* bh_read_batch submits without waiting; the plug allows request merges. */
		blk_start_plug(&plug);
		bh_read_batch(count, buffers);
		blk_finish_plug(&plug);
	}
	/*
	 * The caller discards a failed read. Copy completed blocks while
	 * later blocks can still be in flight, and drain the batch on error.
	 */
	for (i = 0; i < count; i++) {
		size_t copied = min(len, CFS_BLOCK - within);

		wait_on_buffer(buffers[i]);
		if (!buffer_uptodate(buffers[i]))
			ret = -EIO;
		if (!ret)
			memcpy(dst, buffers[i]->b_data + within, copied);
		len -= copied;
		dst += copied;
		within = 0;
	}
	cfs_put_buffers(buffers, count);
	return ret;
}

int cfs_read_bytes(struct super_block *sb, u64 offset, u8 *dst, size_t len)
{
	struct cfs_sb *s = sb->s_fs_info;
	u64 capacity = bdev_nr_bytes(sb->s_bdev);

	if (offset > capacity || len > capacity - offset)
		return -EIO;
	while (len) {
		size_t limit = CFS_READ_BATCH_BLOCKS * CFS_BLOCK - (offset % CFS_BLOCK);
		size_t count = min(len, limit);
		u64 start = ktime_get_ns();
		int ret = count <= CFS_BLOCK - (offset % CFS_BLOCK)
			? cfs_read_block(sb, offset, dst, count)
			: cfs_read_window(sb, offset, dst, count);
		u64 elapsed = ktime_get_ns() - start;

		atomic64_inc(&s->metrics[CFS_READ_WINDOWS]);
		atomic64_add(elapsed, &s->metrics[CFS_READ_NS]);
		if (cfs_measuring_indexed_prepare(s))
			atomic64_add(elapsed, &s->metrics[CFS_INDEXED_PREPARE_READ_NS]);
		if (ret) {
			atomic64_inc(&s->metrics[CFS_READ_ERRORS]);
			return ret;
		}
		atomic64_add(count, &s->metrics[CFS_READ_BYTES]);
		dst += count;
		offset += count;
		len -= count;
	}
	return 0;
}

void cfs_account_chunk_cache(struct super_block *sb, bool hit)
{
	struct cfs_sb *s = sb->s_fs_info;

	atomic64_inc(&s->metrics[hit ? CFS_CHUNK_CACHE_HITS : CFS_CHUNK_CACHE_MISSES]);
}

void cfs_account_indexed_checkpoint(struct super_block *sb, u64 start, bool validation)
{
	struct cfs_sb *s = sb->s_fs_info;
	u64 elapsed = ktime_get_ns() - start;

	atomic64_inc(&s->metrics[validation ? CFS_INDEXED_VALIDATION_CALLS : CFS_CHECKPOINT_IO_CALLS]);
	atomic64_add(elapsed, &s->metrics[validation ? CFS_INDEXED_VALIDATION_NS : CFS_CHECKPOINT_IO_NS]);
	if (validation && cfs_measuring_indexed_prepare(s))
		atomic64_add(elapsed, &s->metrics[CFS_INDEXED_PREPARE_VALIDATION_NS]);
}

void cfs_account_indexed_prepare_payload(struct super_block *sb, u64 start)
{
	struct cfs_sb *s = sb->s_fs_info;

	if (cfs_measuring_indexed_prepare(s))
		atomic64_add(ktime_get_ns() - start, &s->metrics[CFS_INDEXED_PREPARE_PAYLOAD_NS]);
}

void cfs_account_indexed_layout_phase(struct super_block *sb, u64 start, u32 phase)
{
	static const enum cfs_metric metrics[] = {
		[CFS_LAYOUT_NAMESPACE_PACK] = CFS_INDEXED_PREPARE_NAMESPACE_PACK_NS,
		[CFS_LAYOUT_INODE_WALK] = CFS_INDEXED_PREPARE_INODE_WALK_NS,
		[CFS_LAYOUT_DIRECTORY_WALK] = CFS_INDEXED_PREPARE_DIRECTORY_WALK_NS,
		[CFS_LAYOUT_LINK_CHECK] = CFS_INDEXED_PREPARE_LINK_CHECK_NS,
		[CFS_LAYOUT_CLAIM_SORT] = CFS_INDEXED_PREPARE_CLAIM_SORT_NS,
		[CFS_LAYOUT_EXTENT_ACCOUNTING] = CFS_INDEXED_PREPARE_EXTENT_ACCOUNTING_NS,
		[CFS_LAYOUT_NAMESPACE_EDIT] = CFS_INDEXED_PREPARE_NAMESPACE_EDIT_NS,
	};
	struct cfs_sb *s = sb->s_fs_info;

	if (phase < ARRAY_SIZE(metrics) && cfs_measuring_indexed_prepare(s))
		atomic64_add(ktime_get_ns() - start, &s->metrics[metrics[phase]]);
}

void cfs_account_indexed_namespace_pack(struct super_block *sb, u64 elapsed)
{
	struct cfs_sb *s = sb->s_fs_info;

	if (cfs_measuring_indexed_prepare(s))
		atomic64_add(elapsed, &s->metrics[CFS_INDEXED_PREPARE_NAMESPACE_PACK_NS]);
}

void cfs_account_indexed_retained_merge(struct super_block *sb, u64 start, bool used_delta)
{
	struct cfs_sb *s = sb->s_fs_info;

	atomic64_add(ktime_get_ns() - start, &s->metrics[CFS_INDEXED_RETAINED_MERGE_NS]);
	if (used_delta)
		atomic64_inc(&s->metrics[CFS_INDEXED_RETAINED_DELTA_MERGES]);
}

void cfs_account_indexed_attribute_validation(struct super_block *sb, u64 pages, bool reused)
{
	struct cfs_sb *s = sb->s_fs_info;

	atomic64_add(pages, &s->metrics[CFS_INDEXED_ATTRIBUTE_VALIDATION_PAGES]);
	if (reused)
		atomic64_inc(&s->metrics[CFS_INDEXED_ATTRIBUTE_CLAIM_REUSES]);
}

bool cfs_indexed_cache_namespace_leaves(void)
{
	return indexed_safety_level == 2;
}

void cfs_account_indexed_leaf_reuse(struct super_block *sb, u64 inodes, u64 directories)
{
	struct cfs_sb *s = sb->s_fs_info;

	if (inodes)
		atomic64_add(inodes, &s->metrics[CFS_INDEXED_INODE_LEAF_REUSES]);
	if (directories)
		atomic64_add(directories, &s->metrics[CFS_INDEXED_DIRECTORY_LEAF_REUSES]);
}

void cfs_account_indexed_directory_reads(struct super_block *sb, u64 pages)
{
	struct cfs_sb *s = sb->s_fs_info;

	atomic64_add(pages, &s->metrics[CFS_INDEXED_DIRECTORY_PAGE_READS]);
}

void cfs_account_indexed_claim_reuse(struct super_block *sb)
{
	struct cfs_sb *s = sb->s_fs_info;

	atomic64_inc(&s->metrics[CFS_INDEXED_CLAIM_BUFFER_REUSES]);
}

void cfs_account_indexed_claims(struct super_block *sb, u64 start, bool reserve)
{
	struct cfs_sb *s = sb->s_fs_info;

	atomic64_add(ktime_get_ns() - start,
		     &s->metrics[reserve ? CFS_INDEXED_CLAIM_RESERVE_NS : CFS_INDEXED_CLAIM_STAGE_NS]);
}

void cfs_account_indexed_sort(struct super_block *sb, bool compact, bool packed)
{
	struct cfs_sb *s = sb->s_fs_info;

	atomic64_inc(&s->metrics[compact ? CFS_INDEXED_SORT_COMPACT : CFS_INDEXED_SORT_FALLBACK]);
	if (compact && packed)
		atomic64_inc(&s->metrics[CFS_INDEXED_SORT_PACKED]);
}

void cfs_account_write_allocation(struct super_block *sb, u64 start)
{
	struct cfs_sb *s = sb->s_fs_info;

	atomic64_add(ktime_get_ns() - start, &s->metrics[CFS_WRITE_ALLOCATION_NS]);
	atomic64_inc(&s->metrics[CFS_WRITE_ALLOCATION_CALLS]);
}

void cfs_account_payload_crc(struct super_block *sb, u64 start, size_t len, bool failed)
{
	struct cfs_sb *s = sb->s_fs_info;

	atomic64_inc(&s->metrics[CFS_PAYLOAD_CRC_CALLS]);
	atomic64_add(len, &s->metrics[CFS_PAYLOAD_CRC_BYTES]);
	atomic64_add(ktime_get_ns() - start, &s->metrics[CFS_PAYLOAD_CRC_NS]);
	if (failed)
		atomic64_inc(&s->metrics[CFS_PAYLOAD_CRC_ERRORS]);
}

void cfs_account_decode(struct super_block *sb, u64 start, size_t len, bool failed, bool initialized,
			bool simple)
{
	struct cfs_sb *s = sb->s_fs_info;
	u64 elapsed = ktime_get_ns() - start;

	if (initialized)
		atomic64_inc(&s->metrics[CFS_DECODE_WORKSPACE_INITS]);
	atomic64_inc(&s->metrics[CFS_DECODE_ATTEMPTS]);
	atomic64_add(len, &s->metrics[CFS_DECODE_INPUT_BYTES]);
	atomic64_add(elapsed, &s->metrics[CFS_DECODE_NS]);
	if (simple) {
		atomic64_inc(&s->metrics[CFS_DECODE_SIMPLE_SUCCESSES]);
		atomic64_add(elapsed, &s->metrics[CFS_DECODE_SIMPLE_NS]);
	}
	if (failed)
		atomic64_inc(&s->metrics[CFS_DECODE_ERRORS]);
}

static int cfs_submit_write_window(struct buffer_head **buffers, const u8 **sources,
				   unsigned int count)
{
	struct blk_plug plug;
	unsigned int i;

	for (i = 0; i < count; i++) {
		struct buffer_head *bh = buffers[i];

		lock_buffer(bh);
		clear_buffer_write_io_error(bh);
		memcpy(bh->b_data, sources[i], CFS_BLOCK);
		set_buffer_uptodate(bh);
		mark_buffer_dirty(bh);
		unlock_buffer(bh);
	}

	blk_start_plug(&plug);
	for (i = 0; i < count; i++)
		write_dirty_buffer(buffers[i], REQ_SYNC);
	blk_finish_plug(&plug);

	/* A checkpoint must never follow a failed payload or metadata write. */
	return cfs_wait_write_buffers(buffers, count);
}

struct cfs_write_window {
	struct buffer_head *buffers[CFS_WRITE_BATCH_BLOCKS];
	const u8 *sources[CFS_WRITE_BATCH_BLOCKS];
};

int cfs_write_segments(struct super_block *sb, const struct cfs_write_segment *segments,
		       size_t count)
{
	struct cfs_sb *s = sb->s_fs_info;
	u64 capacity = bdev_nr_bytes(sb->s_bdev);
	struct cfs_write_window *work;
	size_t segment, consumed = 0;
	int ret = 0;

	if (!count)
		return 0;
	for (segment = 0; segment < count; segment++) {
		const struct cfs_write_segment *part = &segments[segment];

		if (!part->len || part->offset % CFS_BLOCK || part->len % CFS_BLOCK ||
		    part->offset > capacity || part->len > capacity - part->offset)
			return -EINVAL;
	}

	/* A packed payload can call this while its own I/O is in flight. */
	work = kmalloc(sizeof(*work), GFP_NOFS);
	if (!work)
		return -ENOMEM;
	segment = 0;
	while (segment < count) {
		u64 start = ktime_get_ns();
		u64 elapsed;
		unsigned int pinned = 0;

		while (segment < count && pinned < ARRAY_SIZE(work->buffers)) {
			const struct cfs_write_segment *part = &segments[segment];
			unsigned int blocks = min_t(size_t, (part->len - consumed) / CFS_BLOCK,
						    ARRAY_SIZE(work->buffers) - pinned);
			unsigned int i;

			ret = cfs_pin_buffers(sb, (part->offset + consumed) / CFS_BLOCK,
					      work->buffers + pinned, blocks, GFP_NOFS);
			if (ret)
				break;
			for (i = 0; i < blocks; i++)
				work->sources[pinned + i] = part->src + consumed + i * CFS_BLOCK;
			pinned += blocks;
			consumed += blocks * CFS_BLOCK;
			if (consumed == part->len) {
				segment++;
				consumed = 0;
			}
		}
		if (!ret)
			ret = cfs_submit_write_window(work->buffers, work->sources, pinned);
		cfs_put_buffers(work->buffers, pinned);
		elapsed = ktime_get_ns() - start;
		atomic64_inc(&s->metrics[CFS_WRITE_WINDOWS]);
		atomic64_add(elapsed, &s->metrics[CFS_WRITE_NS]);
		if (cfs_measuring_indexed_prepare(s))
			atomic64_add(elapsed, &s->metrics[CFS_INDEXED_PREPARE_WRITE_NS]);
		if (ret) {
			atomic64_inc(&s->metrics[CFS_WRITE_ERRORS]);
			break;
		}
		atomic64_add(pinned * CFS_BLOCK, &s->metrics[CFS_WRITE_BYTES]);
	}
	kfree(work);
	return ret;
}

bool cfs_can_write_packed(struct super_block *sb)
{
	return bdev_logical_block_size(sb->s_bdev) == SECTOR_SIZE &&
	       bdev_physical_block_size(sb->s_bdev) == SECTOR_SIZE;
}

static void cfs_packed_write_end_io(struct bio *bio)
{
	complete(bio->bi_private);
}

static int cfs_write_packed_window(struct super_block *sb, u64 offset, const u8 *src, size_t len,
		     const struct cfs_write_segment *metadata, size_t count)
{
	struct cfs_sb *s = sb->s_fs_info;
	u64 start = ktime_get_ns(), elapsed, metadata_ns = 0;
	struct buffer_head **buffers;
	unsigned int within = offset % CFS_BLOCK, blocks, locked = 0;
	size_t consumed = 0;
	DECLARE_COMPLETION_ONSTACK(done);
	struct bio *bio;
	struct blk_plug plug;
	int ret, metadata_ret = 0;
	bool direct = len >= 128 * 1024 && IS_ALIGNED((unsigned long)src, SECTOR_SIZE);
	bool cold_lookup = direct;

	blocks = DIV_ROUND_UP(within + len, CFS_BLOCK);
	buffers = kmalloc_array(blocks, sizeof(*buffers), GFP_NOFS);
	if (!buffers)
		return -ENOMEM;
	bio = bio_alloc(sb->s_bdev, max_t(unsigned int, blocks,
			direct ? bio_add_max_vecs((void *)src, len) : 0),
			REQ_OP_WRITE | REQ_SYNC, GFP_NOFS);
	if (!bio) {
		kfree(buffers);
		return -ENOMEM;
	}
	bio->bi_iter.bi_sector = offset >> SECTOR_SHIFT;
pin:
	if (cold_lookup) {
		sector_t first = offset / CFS_BLOCK;
		unsigned int i;

		/* No retained extent can reference a fully reserved block. Under
		 * snapshot_lock there can be no filesystem read into a missing
		 * interior cache buffer. Partial blocks may contain retained sectors.
		 */
		lockdep_assert_held_write(&s->snapshot_lock);
		for (i = 0; i < blocks; i++) {
			if ((i == 0 && within) ||
			    (i == blocks - 1 && (within + len) % CFS_BLOCK)) {
				ret = cfs_pin_buffers(sb, first + i, buffers + i, 1, GFP_NOFS);
				if (ret) {
					cfs_put_buffers(buffers, i);
					goto put_bio;
				}
			} else {
				buffers[i] = sb_find_get_block_nonatomic(sb, first + i);
			}
		}
	} else {
		ret = cfs_pin_buffers(sb, offset / CFS_BLOCK, buffers, blocks, GFP_NOFS);
		if (ret)
			goto put_bio;
	}
	while (locked < blocks) {
		struct buffer_head *bh = buffers[locked++];

		if (!bh)
			continue;
		lock_buffer(bh);
		if (buffer_dirty(bh)) {
			ret = -EIO;
			goto unlock;
		}
		direct = direct && !buffer_uptodate(bh);
		if (cold_lookup && !direct) {
			while (locked) {
				bh = buffers[--locked];
				if (bh)
					unlock_buffer(bh);
			}
			cfs_put_buffers(buffers, blocks);
			cold_lookup = false;
			goto pin;
		}
	}

	if (direct) {
		/* The caller owns this kernel buffer until completion. The locked
		 * cache buffers are already invalid and stay invalid.
		 */
		if (is_vmalloc_addr(src)) {
			if (!bio_add_vmalloc(bio, (void *)src, len)) {
				ret = -EIO;
				goto unlock;
			}
		} else {
			bio_add_virt_nofail(bio, (void *)src, len);
		}
		goto submit;
	}
	/* Write only reserved sectors. Other sectors can belong to either root.
	 * A partially initialized cache buffer stays invalid until read back.
	 */
	for (unsigned int i = 0; i < blocks; i++) {
		struct buffer_head *bh = buffers[i];
		unsigned int bytes = min_t(size_t, len - consumed, CFS_BLOCK - within);

		if (!bio_add_folio(bio, bh->b_folio, bytes, bh_offset(bh) + within)) {
			ret = -EIO;
			goto unlock;
		}
		consumed += bytes;
		within = 0;
	}
	within = offset % CFS_BLOCK;
	consumed = 0;
	for (unsigned int i = 0; i < blocks; i++) {
		unsigned int bytes = min_t(size_t, len - consumed, CFS_BLOCK - within);

		memcpy(buffers[i]->b_data + within, src + consumed, bytes);
		consumed += bytes;
		within = 0;
	}
submit:
	/* Wait for both writes before allowing checkpoint publication. */
	bio->bi_private = &done;
	bio->bi_end_io = cfs_packed_write_end_io;
	blk_start_plug(&plug);
	submit_bio(bio);
	elapsed = ktime_get_ns();
	metadata_ret = cfs_write_segments(sb, metadata, count);
	metadata_ns = ktime_get_ns() - elapsed;
	blk_finish_plug(&plug);
	wait_for_completion_io(&done);
	ret = blk_status_to_errno(bio->bi_status);
	if (ret)
		for (unsigned int i = 0; i < blocks; i++)
			if (buffers[i])
				clear_buffer_uptodate(buffers[i]);
unlock:
	while (locked) {
		struct buffer_head *bh = buffers[--locked];

		if (bh)
			unlock_buffer(bh);
	}
	cfs_put_buffers(buffers, blocks);
put_bio:
	bio_put(bio);
	kfree(buffers);
	elapsed = ktime_get_ns() - start - metadata_ns;
	atomic64_inc(&s->metrics[CFS_WRITE_WINDOWS]);
	atomic64_add(elapsed, &s->metrics[CFS_WRITE_NS]);
	if (cfs_measuring_indexed_prepare(s))
		atomic64_add(elapsed, &s->metrics[CFS_INDEXED_PREPARE_WRITE_NS]);
	if (ret)
		atomic64_inc(&s->metrics[CFS_WRITE_ERRORS]);
	else
		atomic64_add(len, &s->metrics[CFS_WRITE_BYTES]);
	return ret ?: metadata_ret;
}

int cfs_write_packed(struct super_block *sb, u64 offset, const u8 *src, size_t len,
		     const struct cfs_write_segment *metadata, size_t count)
{
	const size_t window = CFS_WRITE_BATCH_BLOCKS * CFS_BLOCK;
	u64 capacity = bdev_nr_bytes(sb->s_bdev);

	if (!cfs_can_write_packed(sb) || !len || (offset | len) % SECTOR_SIZE ||
	    offset > capacity || len > capacity - offset)
		return -EINVAL;
	/* Metadata pages must be disjoint from the whole payload run. */
	for (size_t i = 0; i < count; i++) {
		u64 block = metadata[i].offset / CFS_BLOCK;

		if (metadata[i].len != CFS_BLOCK ||
		    (block >= offset / CFS_BLOCK && block <= (offset + len - 1) / CFS_BLOCK))
			return -EINVAL;
	}
	while (len > window - offset % CFS_BLOCK) {
		size_t part = window - offset % CFS_BLOCK;
		int ret = cfs_write_packed_window(sb, offset, src, part, NULL, 0);

		if (ret)
			return ret;
		offset += part;
		src += part;
		len -= part;
	}
	/* All earlier windows completed before the extent metadata is written. */
	return cfs_write_packed_window(sb, offset, src, len, metadata, count);
}

bool cfs_indexed_ordered_slot(struct super_block *sb)
{
	return indexed_safety_level == 2 && bdev_fua(sb->s_bdev) &&
	       bdev_write_cache(sb->s_bdev);
}

int cfs_write_ordered_slot(struct super_block *sb, u64 offset, const u8 *page)
{
	struct cfs_sb *s = sb->s_fs_info;
	struct buffer_head *bh;
	struct bio *bio;
	u64 start = ktime_get_ns();
	int ret;

	if (offset != 0 && offset != CFS_BLOCK)
		return -EINVAL;
	ret = cfs_pin_buffers(sb, offset / CFS_BLOCK, &bh, 1, GFP_NOFS);
	if (ret)
		goto account;
	bio = bio_alloc(sb->s_bdev, 1, REQ_OP_WRITE | REQ_SYNC | REQ_PREFLUSH | REQ_FUA,
			GFP_NOFS);
	if (!bio) {
		ret = -ENOMEM;
		goto release;
	}
	bio->bi_iter.bi_sector = offset >> SECTOR_SHIFT;
	lock_buffer(bh);
	if (buffer_dirty(bh) ||
	    !bio_add_folio(bio, bh->b_folio, CFS_BLOCK, bh_offset(bh))) {
		ret = -EIO;
	} else {
		/* Bypass buffer writeback so the slot cannot be submitted
		 * without the preflush and FUA flags.
		 */
		clear_buffer_uptodate(bh);
		memcpy(bh->b_data, page, CFS_BLOCK);
		ret = submit_bio_wait(bio);
		if (!ret) {
			clear_buffer_write_io_error(bh);
			set_buffer_uptodate(bh);
		}
	}
	unlock_buffer(bh);
	bio_put(bio);
release:
	brelse(bh);
account:
	atomic64_inc(&s->metrics[CFS_WRITE_WINDOWS]);
	atomic64_add(ktime_get_ns() - start, &s->metrics[CFS_WRITE_NS]);
	if (ret)
		atomic64_inc(&s->metrics[CFS_WRITE_ERRORS]);
	else
		atomic64_add(CFS_BLOCK, &s->metrics[CFS_WRITE_BYTES]);
	return ret;
}

struct block_device *cfs_backing_device(struct super_block *sb)
{
	return sb->s_bdev;
}

void cfs_account_flush(struct super_block *sb, u64 start, bool final, bool failed)
{
	struct cfs_sb *s = sb->s_fs_info;
	u64 elapsed = ktime_get_ns() - start;

	atomic64_inc(&s->metrics[CFS_FLUSH_CALLS]);
	atomic64_add(elapsed, &s->metrics[CFS_FLUSH_NS]);
	atomic64_add(elapsed, &s->metrics[final ? CFS_FINAL_FLUSH_NS : CFS_PREFLUSH_NS]);
	if (failed) {
		atomic64_inc(&s->metrics[CFS_FLUSH_ERRORS]);
		atomic64_inc(&s->metrics[final ? CFS_FINAL_FLUSH_ERRORS : CFS_PREFLUSH_ERRORS]);
	}
}

static void cfs_writeback_work(struct work_struct *work)
{
	struct cfs_sb *s = container_of(to_delayed_work(work), struct cfs_sb, writeback_work);
	struct super_block *sb = s->read.sb;
	struct cfs_prepared *finished = NULL;
	struct inode *inode = NULL;
	unsigned int nofs;
	u32 stage;
	int ret;

	/* Freeze drains sync_fs before blocking internal writers. */
	sb_start_intwrite(sb);
	nofs = memalloc_nofs_save();
	down_write(&s->snapshot_lock);
	if (s->pending && !s->commit.frozen) {
		/* The installed job reserves its extents and gates all other
		 * publishers. Readers may use the immutable overlay during I/O.
		 */
		atomic64_inc(&s->metrics[CFS_WRITEBACK_STARTS]);
		atomic64_add(ktime_get_ns() - s->pending_since, &s->metrics[CFS_WRITEBACK_QUEUE_NS]);
		up_write(&s->snapshot_lock);
		ret = cfs_write_checkpoint(s, s->pending, &stage);
		down_write(&s->snapshot_lock);
		if (!ret)
			ret = cfs_apply_pending(&s->commit, &s->metadata, &s->length,
						s->pending, &s->info.free_blocks);
		if (ret) {
			cfs_checkpoint_failed(s, ret, stage);
			mapping_set_error(s->pending_inode->i_mapping, ret);
		} else {
			finished = s->pending;
			inode = s->pending_inode;
			WRITE_ONCE(s->pending, NULL);
			s->pending_inode = NULL;
		}
		cfs_checkpoint_slot_released(s);
	}
	up_write(&s->snapshot_lock);
	if (finished)
		cfs_drop_pending(finished);
	if (inode)
		iput(inode);
	memalloc_nofs_restore(nofs);
	sb_end_intwrite(sb);
}

static void cfs_drain_writeback(struct cfs_sb *s)
{
	u64 start;

	if (!s->writeback)
		return;
	start = ktime_get_ns();
	if (flush_delayed_work(&s->writeback_work)) {
		atomic64_inc(&s->metrics[CFS_WRITEBACK_DRAINS]);
		atomic64_add(ktime_get_ns() - start, &s->metrics[CFS_WRITEBACK_DRAIN_NS]);
	}
}

static bool cfs_checkpoint_busy(struct cfs_sb *s)
{
	return s->private_checkpoint || (s->pending && !s->commit.frozen);
}

static u64 cfs_wait_checkpoint(struct cfs_sb *s, u32 generation)
{
	u64 start = ktime_get_ns();
	u64 elapsed;

	wait_event(s->checkpoint_wait, READ_ONCE(s->checkpoint_generation) != generation);
	elapsed = ktime_get_ns() - start;
	atomic64_inc(&s->metrics[CFS_CHECKPOINT_SLOT_WAITS]);
	atomic64_add(elapsed, &s->metrics[CFS_CHECKPOINT_SLOT_WAIT_NS]);
	return elapsed;
}

static void cfs_unlock_checkpoint_admission(struct cfs_sb *s)
{
	if (debug_heartbeat) {
		WRITE_ONCE(s->debug_admission_owner, 0);
		WRITE_ONCE(s->debug_admission_phase, NULL);
	}
	mutex_unlock(&s->checkpoint_admission);
}

/*
 * Return with the snapshot lock held and no checkpoint publisher active.
 * A caller retaining admission releases it after dropping the snapshot lock.
 */
static void cfs_lock_checkpoint_admission(struct cfs_sb *s, bool keep_admission)
{
	u64 snapshot_ns = 0, slot_ns = 0;
	bool waited = false;

	/*
	 * Only the head publisher competes for snapshot_lock after a slot
	 * release. Completion and its observers do not take admission.
	 */
	if (!mutex_trylock(&s->checkpoint_admission)) {
		u64 start = ktime_get_ns();

		if (debug_heartbeat)
			atomic_inc(&s->debug_admission);
		mutex_lock(&s->checkpoint_admission);
		if (debug_heartbeat)
			atomic_dec(&s->debug_admission);
		atomic64_inc(&s->metrics[CFS_CHECKPOINT_ADMISSION_WAITS]);
		atomic64_add(ktime_get_ns() - start, &s->metrics[CFS_CHECKPOINT_ADMISSION_WAIT_NS]);
	}
	if (debug_heartbeat) {
		WRITE_ONCE(s->debug_admission_since, jiffies);
		WRITE_ONCE(s->debug_admission_owner, task_pid_nr(current));
	}
	for (;;) {
		u64 start = ktime_get_ns();
		u32 generation;

		if (debug_heartbeat)
			WRITE_ONCE(s->debug_admission_phase, "snapshot-lock");
		down_write(&s->snapshot_lock);
		snapshot_ns += ktime_get_ns() - start;
		if (!cfs_checkpoint_busy(s))
			break;
		if (waited)
			atomic64_inc(&s->metrics[CFS_CHECKPOINT_PUBLISHER_RETRIES]);

		generation = s->checkpoint_generation;
		if (debug_heartbeat)
			WRITE_ONCE(s->debug_admission_phase, "checkpoint-slot");
		up_write(&s->snapshot_lock);
		slot_ns += cfs_wait_checkpoint(s, generation);
		waited = true;
	}
	if (!keep_admission)
		cfs_unlock_checkpoint_admission(s);
	else if (debug_heartbeat)
		WRITE_ONCE(s->debug_admission_phase, "indexed-update");
	atomic64_add(snapshot_ns, &s->metrics[CFS_CHECKPOINT_PUBLISHER_SNAPSHOT_NS]);
	if (waited)
		atomic64_add(slot_ns, &s->metrics[CFS_CHECKPOINT_PUBLISHER_SLOT_NS]);
}

static void cfs_lock_checkpoint(struct cfs_sb *s)
{
	cfs_lock_checkpoint_admission(s, false);
}

/*
 * Keep the lock between the two publications so retired keys cannot be reused
 * before we decide whether the older root still pins their blocks.
 */
static int cfs_reap_orphans(struct cfs_sb *s, const u8 *ready, size_t count_ready)
{
	struct cfs_prepared *prepared = NULL;
	int ret;

	ret = cfs_prepare_orphans(&s->commit, s->info.image_len, s->metadata,
				  s->length, ready, count_ready, &prepared);
	if (!ret && prepared)
		ret = cfs_publish_checkpoint(s, prepared);
	if (ret)
		return ret;

	prepared = NULL;
	ret = cfs_prepare_orphan_rotation(&s->commit, s->info.image_len, s->metadata,
					  s->length, &prepared);
	if (!ret && prepared)
		ret = cfs_publish_checkpoint(s, prepared);
	return ret;
}

static int cfs_reap_paged_orphan(struct cfs_sb *s)
{
	u32 failure_stage = 0;
	int ret = cfs_retire_paged_orphan(s->read.sb, s->metadata, &s->paged_space, &failure_stage);

	if (ret > 0) {
		s->commit.sequence++;
		s->info.entries = 0;
		s->info.free_blocks = s->paged_space.free_bytes / CFS_BLOCK;
	} else if (ret < 0 && failure_stage) {
		cfs_checkpoint_failed(s, ret, failure_stage);
	}
	return min(ret, 0);
}

static int cfs_reap_indexed_orphans(struct cfs_sb *s, bool recovering)
{
	bool resumed = !recovering && s->indexed_orphan_cursor;
	/* Retiring the highest slots first can keep a whole suffix on the local path. */
	u64 number = resumed ? s->indexed_orphan_cursor : U64_MAX;

	if (!recovering)
		s->indexed_orphan_cursor = 0;
	while (!s->remounting_ro &&
	       (number = cfs_indexed_previous_orphan(s->metadata, number))) {
		struct cfs_indexed_update *prepared;
		u32 failure_stage = 0;
		int ret;

		if (!recovering) {
			struct inode *inode = ilookup(s->read.sb, number);

			if (inode) {
				iput(inode);
				continue;
			}
		}
		ret = cfs_measure_indexed_prepare(s,
			cfs_prepare_reap_indexed(s->read.sb, s->metadata, number, &prepared));
		if (!ret)
			ret = cfs_publish_indexed_update(s, prepared, &failure_stage);
		if (ret) {
			if (failure_stage)
				cfs_checkpoint_failed(s, ret, failure_stage);
			return ret;
		}
		s->commit.sequence++;
		s->info.entries--;
		/*
		 * Every published retirement is complete on its own. Let a
		 * queued snapshot user run before starting another one.
		 */
		if (!recovering && (rwsem_is_contended(&s->snapshot_lock) ||
			    mutex_is_locked(&s->checkpoint_admission))) {
			s->indexed_orphan_cursor = number;
			return 1;
		}
	}
	/* A resumed pass can have missed newly evicted inodes above the cursor. */
	return resumed ? 1 : 0;
}

static void cfs_orphan_work(struct work_struct *work)
{
	struct cfs_sb *s = container_of(to_delayed_work(work), struct cfs_sb, orphan_work);
	struct super_block *sb = s->read.sb;
	u8 ready[CFS_ORPHAN_SLOTS];
	unsigned int nofs;
	int ret;

	if (!(READ_ONCE(sb->s_flags) & SB_ACTIVE))
		return;
	if (!sb_start_write_trylock(sb))
		goto retry;
	nofs = memalloc_nofs_save();
	down_write(&s->snapshot_lock);
	ret = 0;
	if (s->remounting_ro || s->commit.frozen)
		goto unlock;
	if (sb_rdonly(sb) || s->pending || s->private_checkpoint) {
		ret = -EAGAIN;
		goto unlock;
	}
	if (s->commit.version == CFS_INDEXED_VERSION) {
		ret = cfs_reap_indexed_orphans(s, false);
		if (ret == -ENOMEM && !s->commit.frozen)
			ret = -EAGAIN;
		goto unlock;
	}
	spin_lock(&s->orphan_lock);
	memcpy(ready, s->orphan_ready, sizeof(ready));
	memset(s->orphan_ready, 0, sizeof(s->orphan_ready));
	spin_unlock(&s->orphan_lock);
	if (s->commit.version == CFS_PAGED_VERSION)
		ret = ready[0] ? cfs_reap_paged_orphan(s) : 0;
	else
		ret = cfs_reap_orphans(s, ready, ARRAY_SIZE(ready));
	if (ret == -ENOMEM && !s->commit.frozen) {
		unsigned int i;

		spin_lock(&s->orphan_lock);
		for (i = 0; i < ARRAY_SIZE(ready); i++)
			s->orphan_ready[i] |= ready[i];
		spin_unlock(&s->orphan_lock);
		ret = -EAGAIN;
	}
unlock:
	up_write(&s->snapshot_lock);
	memalloc_nofs_restore(nofs);
	sb_end_write(sb);
	if (ret > 0) {
		queue_delayed_work(system_freezable_wq, &s->orphan_work, 0);
		return;
	}
	if (ret != -EAGAIN)
		return;
retry:
	queue_delayed_work(system_freezable_wq, &s->orphan_work,
			   msecs_to_jiffies(CFS_ORPHAN_DELAY_MS));
}

static void cfs_evict_inode(struct inode *inode)
{
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	unsigned long index = inode->i_ino - CFS_FIRST_INO;
	/* The hint only affects scheduling. The worker rechecks eligibility. */
	bool quick_retire = s->commit.version == CFS_INDEXED_VERSION &&
			    S_ISREG(inode->i_mode) &&
			    (!inode->i_blocks || inode->i_ino == READ_ONCE(s->indexed_retire_hint));

	truncate_inode_pages_final(&inode->i_data);
	clear_inode(inode);
	if (!s->orphan_initialized || inode->i_nlink)
		return;

	/* Eviction can run in reclaim. Only queue work, without taking the snapshot lock. */
	if (s->commit.version != CFS_INDEXED_VERSION) {
		if (index >= ARRAY_SIZE(s->orphan_ready))
			return;
		spin_lock(&s->orphan_lock);
		s->orphan_ready[index] = 1;
		spin_unlock(&s->orphan_lock);
	}
	queue_delayed_work(system_freezable_wq, &s->orphan_work,
			   quick_retire ? 0 :
			   msecs_to_jiffies(CFS_ORPHAN_DELAY_MS));
}

static int cfs_sync_fs(struct super_block *sb, int wait)
{
	struct cfs_sb *s = sb->s_fs_info;
	int ret;

	if (!wait || sb_rdonly(sb))
		return 0;
	down_read(&s->snapshot_lock);
	while (cfs_checkpoint_busy(s)) {
		u32 generation = s->checkpoint_generation;

		up_read(&s->snapshot_lock);
		cfs_wait_checkpoint(s, generation);
		down_read(&s->snapshot_lock);
	}
	ret = s->commit.frozen ? -EIO : 0;
	up_read(&s->snapshot_lock);
	return ret;
}

/* The selected mutex pins the decoded span until the caller finishes copying. */
static ssize_t cfs_read_span_locked(struct cfs_sb *s, struct cfs_read_state *state,
				   struct inode *inode,
				   loff_t offset, size_t length, bool *snapshot, const u8 **data)
{
	size_t index = inode->i_ino - CFS_FIRST_INO;
	ssize_t len = -1;

	if (s->pending && s->pending_inode == inode)
		len = cfs_pending_span(s->pending, index, offset, length, data);
	if (len == -1)
		len = cfs_read_span(s->v2, state, s->metadata, s->length,
				    index, offset, length, s->indexed_packed ? snapshot : NULL, data);
	return len;
}

static void cfs_fill_folio(struct cfs_sb *s, struct folio *folio, const u8 *data, size_t len)
{
	if (len)
		memcpy_to_folio(folio, 0, data, len);
	folio_zero_segment(folio, len, folio_size(folio));
	folio_mark_uptodate(folio);
	if (folio_order(folio))
		atomic64_inc(&s->metrics[CFS_LARGE_READ_FOLIOS]);
}

static struct cfs_read_workspace *cfs_lock_read_span(struct cfs_sb *s, unsigned int slot, bool readahead)
{
	struct cfs_read_workspace *preferred = &s->parallel_reads[slot];
	u64 start;

	if (mutex_trylock(&preferred->lock))
		return preferred;
	if (readahead && !s->indexed_packed)
		return NULL;

	/* Keep the normal hash placement for cache locality. Only look for
	 * an alternate workspace when the preferred one is busy, and avoid
	 * initializing extra decoder state merely to resolve contention.
	 */
	for (unsigned int step = 1; step < s->read_workspaces; step++) {
		unsigned int index = (slot + step) & (s->read_workspaces - 1);
		struct cfs_read_workspace *workspace = &s->parallel_reads[index];

		if (!mutex_trylock(&workspace->lock))
			continue;
		if (!workspace->state.decoder) {
			mutex_unlock(&workspace->lock);
			continue;
		}
		atomic64_inc(&s->metrics[CFS_READ_WORKSPACE_FALLBACKS]);
		return workspace;
	}

	if (readahead)
		return NULL;

	start = ktime_get_ns();
	mutex_lock(&preferred->lock);
	atomic64_inc(&s->metrics[CFS_READ_LOCK_CONTENTIONS]);
	atomic64_add(ktime_get_ns() - start, &s->metrics[CFS_READ_LOCK_WAIT_NS]);
	return preferred;
}

/* The packed reader can release its snapshot after loading a private frame. */
static void cfs_end_read(struct cfs_sb *s, struct cfs_read_workspace *workspace, bool snapshot)
{
	if (snapshot)
		up_read(&s->snapshot_lock);
	mutex_unlock(&workspace->lock);
}

/* The frame is now private to the caller's workspace. */
void cfs_unlock_indexed_read_snapshot(struct super_block *sb)
{
	struct cfs_sb *s = sb->s_fs_info;

	up_read(&s->snapshot_lock);
}

static int cfs_prepare_read_workspace(struct cfs_sb *s, struct cfs_read_workspace *workspace)
{
	unsigned int nofs;
	int ret;

	if (workspace->state.decoder)
		return 0;

	/* The locked folio still prohibits filesystem reclaim. */
	nofs = memalloc_nofs_save();
	ret = cfs_init_read_state(s, &workspace->state);
	if (ret) {
		cfs_free_read_state(&workspace->state);
		memset(&workspace->state, 0, sizeof(workspace->state));
	} else {
		atomic64_inc(&s->metrics[CFS_READ_WORKSPACE_INITS]);
	}
	memalloc_nofs_restore(nofs);
	return ret;
}

static struct cfs_read_workspace *cfs_begin_read(struct cfs_sb *s, struct inode *inode,
						  loff_t offset, bool readahead)
{
	u64 chunk = div_u64(offset, s->info.chunk_size);
	/* Fold higher bits into the index so regular strides spread across slots. */
	u64 key = inode->i_ino + (chunk ^ (chunk >> ilog2(s->read_workspaces)));
	unsigned int slot = key & (s->read_workspaces - 1);
	struct cfs_read_workspace *workspace;
	int ret;

	workspace = cfs_lock_read_span(s, slot, readahead);
	if (!workspace)
		return NULL;

	/* Scratch allocation and reclaim need no on-disk snapshot. */
	ret = cfs_prepare_read_workspace(s, workspace);
	if (ret) {
		mutex_unlock(&workspace->lock);
		return ERR_PTR(ret);
	}

	if (s->mounted_writable && !down_read_trylock(&s->snapshot_lock)) {
		u64 start, wait;

		if (readahead) {
			mutex_unlock(&workspace->lock);
			return NULL;
		}
		start = ktime_get_ns();
		down_read(&s->snapshot_lock);
		wait = ktime_get_ns() - start;
		atomic64_inc(&s->metrics[CFS_READ_LOCK_CONTENTIONS]);
		atomic64_add(wait, &s->metrics[CFS_READ_LOCK_WAIT_NS]);
		atomic64_inc(&s->metrics[CFS_SNAPSHOT_READ_CONTENTIONS]);
		atomic64_add(wait, &s->metrics[CFS_SNAPSHOT_READ_WAIT_NS]);
	}
	return workspace;
}

static int cfs_read_folio(struct file *file, struct folio *folio)
{
	struct inode *inode = folio->mapping->host;
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	const u8 *data = NULL;
	struct cfs_read_workspace *workspace;
	bool track = READ_ONCE(s->last_touch) != NULL;
	bool snapshot = s->mounted_writable;
	ssize_t len;

	/* Demand faults can enter here without passing through read_iter. */
	if (track)
		atomic_inc(&s->foreground);
	cfs_note_access(inode);
	workspace = cfs_begin_read(s, inode, folio_pos(folio), false);
	if (IS_ERR(workspace)) {
		len = PTR_ERR(workspace);
		goto unlock;
	}
	len = cfs_read_span_locked(s, &workspace->state, inode, folio_pos(folio), folio_size(folio), &snapshot, &data);
	if (len >= 0)
		cfs_fill_folio(s, folio, data, len);
	cfs_end_read(s, workspace, snapshot);
unlock:
	folio_unlock(folio);
	if (track)
		atomic_dec(&s->foreground);
	return len < 0 ? len : 0;
}

static size_t cfs_submit_readahead_pair(struct super_block *sb, u64 offset, size_t len, bool wait)
{
	struct buffer_head *buffers[CFS_READ_BATCH_BLOCKS];
	u64 block = offset / CFS_BLOCK;
	size_t prefix = offset % CFS_BLOCK;
	unsigned int blocks = DIV_ROUND_UP(prefix + len, CFS_BLOCK);
	unsigned int remaining = blocks;

	while (remaining) {
		struct blk_plug plug;
		unsigned int count = min_t(unsigned int, remaining, ARRAY_SIZE(buffers));

		if (cfs_pin_buffers(sb, block, buffers, count, GFP_NOFS | __GFP_MOVABLE))
			break;
		blk_start_plug(&plug);
		bh_readahead_batch(count, buffers, REQ_RAHEAD);
		blk_finish_plug(&plug);
		/* Finish I/O while the snapshot still protects these extents from reuse. */
		if (wait)
			for (unsigned int i = 0; i < count; i++)
				wait_on_buffer(buffers[i]);
		cfs_put_buffers(buffers, count);
		block += count;
		remaining -= count;
	}
	if (remaining == blocks)
		return 0;
	return min(len, (size_t)(blocks - remaining) * CFS_BLOCK - prefix);
}

static void cfs_readahead(struct readahead_control *ractl)
{
	struct inode *inode = ractl->mapping->host;
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	loff_t end = readahead_pos(ractl) + readahead_length(ractl);
	struct folio *folio = readahead_folio(ractl);
	struct cfs_prefetch_hint next = {};
	bool tree = s->commit.version == CFS_INDEXED_VERSION ||
		    s->commit.version == CFS_PAGED_VERSION;
	bool prefetch_pair = READ_ONCE(s->pair_readahead) && (!s->mounted_writable || tree);

	if (folio)
		cfs_note_access(inode);
	while (folio) {
		loff_t start = folio_pos(folio);
		size_t span = s->info.chunk_size - (start % s->info.chunk_size);
		const u8 *data = NULL;
		struct cfs_read_workspace *workspace;
		bool snapshot = s->mounted_writable;
		ssize_t len;

		workspace = cfs_begin_read(s, inode, start, true);
		/*
		 * Fill a whole packed chunk under one snapshot. Otherwise a
		 * contended readahead turns into separate locked folio reads.
		 */
		if (!workspace && snapshot && s->indexed_packed &&
		    span == s->info.chunk_size && end - start >= span)
			workspace = cfs_begin_read(s, inode, start, false);
		if (IS_ERR_OR_NULL(workspace)) {
			if (!workspace)
				atomic64_inc(&s->metrics[CFS_READAHEAD_LOCK_SKIPS]);
			folio_unlock(folio);
			return;
		}
		if (next.inode) {
			/* Rust checks the inode, chunk and checkpoint before using it. */
			workspace->state.prefetched = next;
			next.inode = 0;
		}
		if (prefetch_pair && end - start > span) {
			u64 physical;
			size_t bytes = cfs_prefetch_pair(&workspace->state, s->commit.version,
						s->metadata, s->length,
						inode->i_ino - CFS_FIRST_INO, start, &physical, &next);

			if (bytes) {
				u64 submit_start = ktime_get_ns();
				size_t staged;

				staged = cfs_submit_readahead_pair(inode->i_sb, physical, bytes,
								  s->mounted_writable);
				if (staged) {
					atomic64_inc(&s->metrics[CFS_READAHEAD_PAIRS]);
					atomic64_add(staged, &s->metrics[CFS_READAHEAD_PAIR_BYTES]);
					atomic64_add(ktime_get_ns() - submit_start,
						     &s->metrics[CFS_READAHEAD_PAIR_NS]);
					prefetch_pair = false;
				}
			}
		}
		len = cfs_read_span_locked(s, &workspace->state, inode, start, span, &snapshot, &data);
		if (len < 0) {
			cfs_end_read(s, workspace, snapshot);
			/* Leave this folio non-uptodate for the demand-read retry. */
			folio_unlock(folio);
			return;
		}

		do {
			size_t delta = folio_pos(folio) - start;
			size_t copy = delta < len ? min(folio_size(folio), len - delta) : 0;

			cfs_fill_folio(s, folio, copy ? data + delta : NULL, copy);
			folio_unlock(folio);
			folio = readahead_folio(ractl);
		} while (folio && folio_pos(folio) - start < span);
		cfs_end_read(s, workspace, snapshot);
	}
}

static ssize_t cfs_file_read_iter(struct kiocb *iocb, struct iov_iter *to)
{
	struct inode *inode = file_inode(iocb->ki_filp);
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	bool nowait = iocb->ki_flags & IOCB_NOWAIT;
	bool track = READ_ONCE(s->last_touch) != NULL;
	ssize_t ret;

	if (iocb->ki_flags & IOCB_DIRECT)
		return -EOPNOTSUPP;
	if (nowait)
		iocb->ki_flags |= IOCB_NOIO;
	if (!s->mounted_writable) {
		ret = generic_file_read_iter(iocb, to);
		goto account;
	}
	if (nowait && !inode_trylock_shared(inode))
		return -EAGAIN;
	if (track) {
		atomic_inc(&s->foreground);
		cfs_note_access(inode);
	}
	if (!nowait)
		inode_lock_shared(inode);
	ret = generic_file_read_iter(iocb, to);
	inode_unlock_shared(inode);
	if (track)
		atomic_dec(&s->foreground);
account:
	if (ret > 0)
		percpu_counter_add_local(&s->read_iter_bytes, ret);
	return ret;
}

/* i_rwsem is held exclusively by write_iter, fallocate or the VFS setattr path. */
static ssize_t cfs_update_inode(struct inode *inode, u64 offset, const u8 *input,
			    size_t len, u64 hole_end, bool allow_async)
{
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	struct cfs_write_result written;
	struct cfs_prepared *prepared;
	bool deferred = s->writeback && allow_async;
	struct timespec64 stamp;
	loff_t old_size = i_size_read(inode);
	unsigned int nofs;
	u64 start;
	ssize_t ret;

	/*
	 * Buffered reads hold i_rwsem. Mapping faults and explicit readahead
	 * can bypass it, so exclude cache fills until the new view is visible.
	 * Take invalidate_lock before the snapshot lock used by read_folio.
	 */
	cfs_note_access(inode);
	atomic_inc(&s->foreground);
	/*
	 * Let mapping faults continue while an existing publisher finishes.
	 * Recheck the slot below under the normal invalidate/snapshot order.
	 */
	if (READ_ONCE(s->private_checkpoint) || READ_ONCE(s->pending)) {
		cfs_lock_checkpoint(s);
		up_write(&s->snapshot_lock);
	}
	filemap_invalidate_lock(inode->i_mapping);
	if (input || hole_end)
		ret = invalidate_inode_pages2_range(inode->i_mapping,
						  offset >> PAGE_SHIFT,
						  ((hole_end ?: offset + len) - 1) >> PAGE_SHIFT);
	else
		ret = invalidate_inode_pages2(inode->i_mapping);
	if (ret)
		goto unlock_mapping;

	stamp = current_time(inode);
	nofs = memalloc_nofs_save();
	cfs_lock_checkpoint(s);
	if (s->remounting_ro && !s->commit.frozen) {
		ret = -EROFS;
		goto unlock_commit;
	}
	start = ktime_get_ns();
	ret = cfs_prepare_file(&s->read, &s->commit, s->info.image_len,
			       s->metadata, s->length, inode->i_ino - CFS_FIRST_INO,
			       offset, input, len, hole_end, timespec64_to_ns(&stamp), &written,
			       &prepared);
	atomic64_inc(&s->metrics[CFS_FILE_PREPARE_CALLS]);
	atomic64_add(ktime_get_ns() - start, &s->metrics[CFS_FILE_PREPARE_NS]);
	if (!ret && !deferred)
		ret = cfs_publish_checkpoint(s, prepared);
	if (!ret) {
		i_size_write(inode, written.size);
		inode->i_blocks = written.blocks;
		if (deferred) {
			WRITE_ONCE(s->pending, prepared);
			s->info.free_blocks -= min(s->info.free_blocks, written.reserved_blocks);
			ihold(inode);
			s->pending_inode = inode;
			s->pending_since = ktime_get_ns();
			schedule_delayed_work(&s->writeback_work, 0);
		}
		inode_set_mtime_to_ts(inode, stamp);
		inode_set_ctime_to_ts(inode, stamp);
		ret = written.accepted;
	} else if (s->commit.frozen) {
		mapping_set_error(inode->i_mapping, ret);
	}
unlock_commit:
	up_write(&s->snapshot_lock);
	memalloc_nofs_restore(nofs);
	/* Invalidation leaves anonymous MAP_PRIVATE copies alone. On shrink,
	 * revoke them beyond the new EOF after publishing the new size.
	 */
	if (ret >= 0 && !input && !hole_end && offset < old_size)
		truncate_pagecache(inode, offset);
unlock_mapping:
	filemap_invalidate_unlock(inode->i_mapping);
	atomic_dec(&s->foreground);
	return ret;
}

static int cfs_set_file_attrs(struct mnt_idmap *idmap, struct dentry *dentry,
			      struct iattr *attr)
{
	const unsigned int changes = ATTR_MODE | ATTR_UID | ATTR_GID | ATTR_ATIME | ATTR_MTIME;
	const unsigned int allowed = changes | ATTR_CTIME | ATTR_FORCE | ATTR_KILL_PRIV |
				     ATTR_ATIME_SET | ATTR_MTIME_SET | ATTR_TIMES_SET | ATTR_TOUCH |
				     ATTR_KILL_SUID | ATTR_KILL_SGID;
	struct inode *inode = d_inode(dentry);
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	struct timespec64 now = current_time(inode);
	struct timespec64 mtime, atime;
	struct cfs_prepared *prepared;
	struct cfs_entry entry = {
		.index = inode->i_ino - CFS_FIRST_INO,
		.ctime_ns = timespec64_to_ns(&now),
	};
	unsigned int nofs;
	int ret;

	if (s->commit.version < 3 || !(attr->ia_valid & changes) ||
	    (attr->ia_valid & ~allowed))
		return -EOPNOTSUPP;
	ret = setattr_prepare(idmap, dentry, attr);
	if (ret)
		return ret;
	mtime = attr->ia_valid & ATTR_MTIME ? attr->ia_mtime : inode_get_mtime(inode);
	atime = attr->ia_valid & ATTR_ATIME ? attr->ia_atime : inode_get_atime(inode);
	/* The v3 wire timestamps are non-negative nanoseconds. */
	if (((attr->ia_valid & ATTR_MTIME) && !timespec64_valid_strict(&mtime)) ||
	    ((attr->ia_valid & ATTR_ATIME) && !timespec64_valid_strict(&atime)))
		return -EOVERFLOW;
	entry.mtime_ns = (u64)mtime.tv_sec * NSEC_PER_SEC + mtime.tv_nsec;
	entry.atime_ns = (u64)atime.tv_sec * NSEC_PER_SEC + atime.tv_nsec;
	entry.uid = attr->ia_valid & ATTR_UID ?
		from_kuid(i_user_ns(inode), from_vfsuid(idmap, i_user_ns(inode), attr->ia_vfsuid)) :
		i_uid_read(inode);
	entry.gid = attr->ia_valid & ATTR_GID ?
		from_kgid(i_user_ns(inode), from_vfsgid(idmap, i_user_ns(inode), attr->ia_vfsgid)) :
		i_gid_read(inode);
	entry.mode = (attr->ia_valid & ATTR_MODE ? attr->ia_mode : inode->i_mode) & S_IALLUGO;
	if ((attr->ia_valid & ATTR_MODE) && (entry.mode & S_ISGID) &&
	    !in_group_or_capable(idmap, inode, attr->ia_valid & ATTR_GID ?
				 attr->ia_vfsgid : i_gid_into_vfsgid(idmap, inode)))
		entry.mode &= ~S_ISGID;
	if (entry.uid == (uid_t)-1 || entry.gid == (gid_t)-1)
		return -EOVERFLOW;

	nofs = memalloc_nofs_save();
	cfs_lock_checkpoint(s);
	if (s->remounting_ro)
		ret = -EROFS;
	else
		ret = cfs_prepare_attrs(&s->commit, s->info.image_len, s->metadata,
					s->length, &entry, &prepared);
	if (!ret)
		ret = cfs_publish_checkpoint(s, prepared);
	if (!ret) {
		i_uid_write(inode, entry.uid);
		i_gid_write(inode, entry.gid);
		WRITE_ONCE(inode->i_mode, S_IFREG | entry.mode);
		if (attr->ia_valid & ATTR_MTIME)
			inode_set_mtime_to_ts(inode, mtime);
		if (attr->ia_valid & ATTR_ATIME)
			inode_set_atime_to_ts(inode, atime);
		inode_set_ctime_to_ts(inode, now);
	}
	up_write(&s->snapshot_lock);
	memalloc_nofs_restore(nofs);
	return ret;
}

static ssize_t cfs_paged_update(struct inode *inode, u64 offset, const u8 *input, size_t len,
				u64 punch_end);

static int cfs_rw_setattr(struct mnt_idmap *idmap, struct dentry *dentry, struct iattr *attr)
{
	const unsigned int allowed = ATTR_SIZE | ATTR_CTIME | ATTR_MTIME | ATTR_FILE | ATTR_OPEN;
	struct inode *inode = d_inode(dentry);
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	int ret;

	if (!(attr->ia_valid & ATTR_SIZE))
		return s->commit.version == CFS_PAGED_VERSION ? -EOPNOTSUPP :
			cfs_set_file_attrs(idmap, dentry, attr);
	if (attr->ia_valid & ~allowed)
		return -EOPNOTSUPP;
	ret = setattr_prepare(idmap, dentry, attr);
	if (ret)
		return ret;
	if (attr->ia_size == i_size_read(inode))
		return 0;
	if (s->commit.version == CFS_PAGED_VERSION)
		return cfs_paged_update(inode, attr->ia_size, NULL, 0, 0);
	return cfs_update_inode(inode, attr->ia_size, NULL, 0, 0, false);
}

static int cfs_getattr(struct mnt_idmap *idmap, const struct path *path, struct kstat *stat,
			  u32 request_mask, unsigned int query_flags)
{
	struct inode *inode = d_inode(path->dentry);
	struct cfs_sb *s = inode->i_sb->s_fs_info;

	/* V1 is immutable and every nonempty regular file stores Zstd frames. */
	if (!s->commit.version) {
		generic_fillattr(idmap, request_mask, inode, stat);
		if (S_ISREG(inode->i_mode)) {
			stat->attributes_mask |= STATX_ATTR_COMPRESSED;
			if (stat->size)
				stat->attributes |= STATX_ATTR_COMPRESSED;
		}
		return 0;
	}

	down_read(&s->snapshot_lock);
	generic_fillattr(idmap, request_mask, inode, stat);
	if (s->verify_allocations && S_ISREG(inode->i_mode) &&
	    (s->commit.version == CFS_INDEXED_VERSION || s->commit.version == CFS_PAGED_VERSION)) {
		stat->attributes_mask |= STATX_ATTR_COMPRESSED;
		/* Legacy paged checkpoints can omit the inode allocation total. */
		if (s->commit.version == CFS_PAGED_VERSION)
			stat->blocks = s->paged_space.payload.allocated / 512;
		if (s->commit.version == CFS_PAGED_VERSION ? s->paged_space.payload.zstd != 0 :
		    cfs_indexed_is_compressed(s->metadata, inode->i_ino))
			stat->attributes |= STATX_ATTR_COMPRESSED;
	}
	up_read(&s->snapshot_lock);
	return 0;
}

static int cfs_fileattr_get(struct dentry *dentry, struct file_kattr *fa)
{
	struct inode *inode = d_inode(dentry);
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	struct cfs_paged_space indexed_space;
	const struct cfs_paged_space *space = &s->paged_space;
	int ret = 0;

	if (!s->verify_allocations || !S_ISREG(inode->i_mode))
		return -EOPNOTSUPP;
	down_read(&s->snapshot_lock);
	if (s->commit.version == CFS_INDEXED_VERSION) {
		struct cfs_indexed_report report;
		u64 logical, allocated;

		ret = cfs_indexed_totals(s->metadata, inode->i_ino, &logical,
					 &allocated, &indexed_space, &report);
		space = &indexed_space;
	}
	if (ret >= 0) {
		fileattr_fill_xflags(fa, 0);
		fa->fsx_nextents = min_t(u64, space->payload.raw + space->payload.zstd, U32_MAX);
		ret = 0;
	}
	up_read(&s->snapshot_lock);
	return ret;
}

static int cfs_fiemap(struct inode *inode, struct fiemap_extent_info *info,
			   u64 start, u64 length);

#ifdef CONFIG_FS_POSIX_ACL
static void *cfs_serialize_acl(struct inode *inode, const struct posix_acl *acl, size_t *size)
{
#ifdef COMPRESSFS_LINUX_6_18
	size_t capacity = posix_acl_xattr_size(acl->a_count);
	void *value;
	int written;

	if (capacity > XATTR_SIZE_MAX)
		return ERR_PTR(-E2BIG);
	value = kmalloc(capacity, GFP_NOFS);
	if (!value)
		return ERR_PTR(-ENOMEM);
	written = posix_acl_to_xattr(i_user_ns(inode), acl, value, capacity);
	if (written < 0 || written != capacity) {
		kfree(value);
		return ERR_PTR(written < 0 ? written : -EUCLEAN);
	}
	*size = written;
	return value;
#else
	return posix_acl_to_xattr(i_user_ns(inode), acl, size, GFP_NOFS);
#endif
}

static struct posix_acl *cfs_indexed_get_inode_acl(struct inode *inode, int type, bool rcu);
static int cfs_indexed_set_acl(struct mnt_idmap *idmap, struct dentry *dentry,
			       struct posix_acl *acl, int type);
#endif
static ssize_t cfs_indexed_listxattr(struct dentry *dentry, char *buffer, size_t size);

static const struct inode_operations cfs_rw_iops = {
	.fiemap = cfs_fiemap,
	.getattr = cfs_getattr,
	.fileattr_get = cfs_fileattr_get,
	.setattr = cfs_rw_setattr,
	.listxattr = generic_listxattr,
};

static const struct inode_operations cfs_ro_iops = {
	.fiemap = cfs_fiemap,
	.getattr = cfs_getattr,
	.fileattr_get = cfs_fileattr_get,
	.listxattr = generic_listxattr,
};

/* Negative timestamps can need one more second than fits as nanoseconds. */
static bool cfs_indexed_timestamp_ns(struct timespec64 time, s64 *ns)
{
	s64 seconds = time.tv_sec;
	s64 fraction = time.tv_nsec;

	if (seconds < 0) {
		seconds++;
		fraction -= NSEC_PER_SEC;
	}
	return !check_mul_overflow(seconds, (s64)NSEC_PER_SEC, ns) &&
	       !check_add_overflow(*ns, fraction, ns);
}

static int cfs_indexed_setattr(struct mnt_idmap *idmap, struct dentry *dentry,
			       struct iattr *attr)
{
	struct inode *inode = d_inode(dentry);
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	const unsigned int changes = ATTR_MODE | ATTR_UID | ATTR_GID | ATTR_ATIME | ATTR_MTIME |
				     ATTR_CTIME;
	const unsigned int allowed = changes | ATTR_FORCE | ATTR_KILL_PRIV |
				     ATTR_KILL_SUID | ATTR_KILL_SGID | ATTR_ATIME_SET |
				     ATTR_MTIME_SET | ATTR_TIMES_SET | ATTR_TOUCH;
	struct cfs_indexed_update *prepared;
	struct cfs_indexed_attr_stage *staged = NULL;
	struct timespec64 atime, mtime, ctime;
	bool set_atime = attr->ia_valid & ATTR_ATIME;
	bool set_mtime = attr->ia_valid & ATTR_MTIME;
	s64 atime_ns, mtime_ns, ctime_ns;
	unsigned int nofs;
	u16 mode, permitted_mode = S_ISDIR(inode->i_mode) ? 03777 :
				   S_ISREG(inode->i_mode) ? 01777 : 0777;
	uid_t uid;
	gid_t gid;
	u32 failure_stage = 0;
	void *acl_value = NULL;
	size_t acl_len = 0;
#ifdef CONFIG_FS_POSIX_ACL
	struct posix_acl *acl = NULL;
#endif
	int ret;

	if (attr->ia_valid & ATTR_SIZE) {
		if (!S_ISREG(inode->i_mode) ||
		    (attr->ia_valid & ~(ATTR_SIZE | ATTR_CTIME | ATTR_MTIME | ATTR_FILE | ATTR_OPEN)))
			return -EOPNOTSUPP;
		ret = setattr_prepare(idmap, dentry, attr);
		if (ret || attr->ia_size == i_size_read(inode))
			return ret;
		return cfs_paged_update(inode, attr->ia_size, NULL, 0, 0);
	}
	if (!(attr->ia_valid & changes) || (attr->ia_valid & ~allowed) ||
	    ((attr->ia_valid & ATTR_MODE) && (attr->ia_mode & S_IALLUGO & ~permitted_mode)))
		return -EOPNOTSUPP;
	ret = setattr_prepare(idmap, dentry, attr);
	if (ret)
		return ret;
	mode = (attr->ia_valid & ATTR_MODE ? attr->ia_mode : inode->i_mode) & permitted_mode;
	uid = attr->ia_valid & ATTR_UID ?
		from_kuid(i_user_ns(inode), from_vfsuid(idmap, i_user_ns(inode), attr->ia_vfsuid)) :
		i_uid_read(inode);
	gid = attr->ia_valid & ATTR_GID ?
		from_kgid(i_user_ns(inode), from_vfsgid(idmap, i_user_ns(inode), attr->ia_vfsgid)) :
		i_gid_read(inode);
	if ((attr->ia_valid & ATTR_MODE) && (mode & S_ISGID) &&
	    !in_group_or_capable(idmap, inode, attr->ia_valid & ATTR_GID ?
				 attr->ia_vfsgid : i_gid_into_vfsgid(idmap, inode)))
		mode &= ~S_ISGID;
	if (uid == (uid_t)-1 || gid == (gid_t)-1)
		return -EOVERFLOW;

	atime = set_atime ? attr->ia_atime : (struct timespec64){};
	mtime = set_mtime ? attr->ia_mtime : (struct timespec64){};
	ctime = current_time(inode);
	if (!cfs_indexed_timestamp_ns(atime, &atime_ns) ||
	    !cfs_indexed_timestamp_ns(mtime, &mtime_ns) ||
	    !cfs_indexed_timestamp_ns(ctime, &ctime_ns))
		return -EOVERFLOW;

	nofs = memalloc_nofs_save();
#ifdef CONFIG_FS_POSIX_ACL
	if (IS_POSIXACL(inode) && ((mode ^ inode->i_mode) & 0777)) {
		acl = get_inode_acl(inode, ACL_TYPE_ACCESS);
		if (IS_ERR(acl)) {
			ret = PTR_ERR(acl);
			acl = NULL;
			goto out_acl;
		}
		if (acl) {
			ret = __posix_acl_chmod(&acl, GFP_NOFS, mode);
			if (ret)
				goto out_acl;
			acl_value = cfs_serialize_acl(inode, acl, &acl_len);
			if (IS_ERR(acl_value)) {
				ret = PTR_ERR(acl_value);
				acl_value = NULL;
				goto out_acl;
			}
		}
	}
#endif
	cfs_lock_checkpoint(s);
	if (s->remounting_ro || sb_rdonly(inode->i_sb))
		ret = -EROFS;
	else if (s->commit.frozen)
		ret = -EIO;
	else
		ret = cfs_measure_indexed_prepare(s,
			cfs_prepare_set_indexed_attrs(inode->i_sb, s->metadata, inode->i_ino,
						    mode, uid, gid, set_atime, set_mtime,
						    atime_ns, mtime_ns, ctime_ns,
				acl_value, acl_len, &prepared, &staged));
	if (staged) {
		u64 start;
		int write_status;

		/* The stage owns its buffers. Keep the slot reserved until
		 * validation and publication finish, or the stage is discarded.
		 */
		WRITE_ONCE(s->private_checkpoint, true);
		up_write(&s->snapshot_lock);
		start = ktime_get_ns();
		write_status = cfs_write_staged_indexed_attrs(inode->i_sb, staged);
		atomic64_add(ktime_get_ns() - start, &s->metrics[CFS_INDEXED_ATTR_WRITE_UNLOCKED_NS]);
		atomic64_inc(&s->metrics[CFS_INDEXED_ATTR_WRITE_UNLOCKED_CALLS]);
		down_write(&s->snapshot_lock);
		ret = cfs_measure_indexed_prepare_time(s,
			cfs_finish_staged_indexed_attrs(inode->i_sb, s->metadata, staged,
							write_status, indexed_safety_level == 2, &prepared));
		if (ret < 0) {
			WRITE_ONCE(s->private_checkpoint, false);
			cfs_checkpoint_slot_released(s);
		}
	}
	if (ret > 0)
		ret = cfs_publish_indexed_update(s, prepared, &failure_stage) ?: ret;
	if (ret > 0) {
		s->commit.sequence++;
		i_uid_write(inode, uid);
		i_gid_write(inode, gid);
		WRITE_ONCE(inode->i_mode, (inode->i_mode & S_IFMT) | mode);
		if (set_atime)
			inode_set_atime_to_ts(inode, atime);
		if (set_mtime)
			inode_set_mtime_to_ts(inode, mtime);
		inode_set_ctime_to_ts(inode, ctime);
#ifdef CONFIG_FS_POSIX_ACL
		if (acl)
			set_cached_acl(inode, ACL_TYPE_ACCESS, acl);
#endif
		ret = 0;
	} else if (ret < 0 && failure_stage) {
		cfs_checkpoint_failed(s, ret, failure_stage);
		mapping_set_error(inode->i_mapping, ret);
	}
	up_write(&s->snapshot_lock);
#ifdef CONFIG_FS_POSIX_ACL
out_acl:
	posix_acl_release(acl);
#endif
	kfree(acl_value);
	memalloc_nofs_restore(nofs);
	return ret;
}

static int cfs_fiemap(struct inode *inode, struct fiemap_extent_info *info,
			       u64 start, u64 length)
{
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	struct cfs_fiemap_extent *records = NULL;
	u32 limit = min_t(u32, info->fi_extents_max, 1024);
	u32 count = 0;
	bool indexed = s->commit.version == CFS_INDEXED_VERSION;
	bool sync = info->fi_flags & FIEMAP_FLAG_SYNC;
	bool lock_inode = sync && (indexed || s->writeback);
	int ret;

	ret = fiemap_prep(inode, info, start, &length, 0);
	if (ret)
		return ret;
	if (limit) {
		records = kvmalloc_array(limit, sizeof(*records), GFP_KERNEL);
		if (!records)
			return -ENOMEM;
	}
	if (lock_inode)
		inode_lock_shared(inode);
	if (sync && s->writeback)
		cfs_drain_writeback(s);
	down_read(&s->snapshot_lock);
	if (sync && s->commit.frozen) {
		ret = -EIO;
	} else if (s->v2) {
		ret = cfs_fiemap_fixed(s->commit.version, s->metadata, s->length,
					       s->pending_inode == inode ? s->pending : NULL,
					       inode->i_ino - CFS_FIRST_INO, start, start + length,
					       records, limit, &count);
	} else if (!s->commit.version) {
		ret = cfs_fiemap_v1(s->metadata, s->length, s->info.image_len,
				   inode->i_ino - CFS_FIRST_INO, start, start + length,
				   records, limit, &count);
	} else if (!indexed && s->verify_allocations && !limit && !start && length >= i_size_read(inode)) {
		u64 mapped = s->paged_space.payload.raw + s->paged_space.payload.zstd;

		if (mapped > U32_MAX)
			ret = -EOVERFLOW;
		else
			count = mapped;
	} else {
		ret = cfs_fiemap_tree(inode->i_sb, s->metadata, indexed, inode->i_ino, start,
				     start + length, records, limit, &count);
	}
	up_read(&s->snapshot_lock);
	if (lock_inode)
		inode_unlock_shared(inode);
	if (ret)
		goto out;
	if (!limit) {
		info->fi_extents_mapped = count;
		goto out;
	}
	/* User copies may fault. The mapping snapshot is already staged. */
	ret = cfs_emit_fiemap(info, records, count);
out:
	kvfree(records);
	return ret;
}

static const struct inode_operations cfs_indexed_file_iops = {
	.fiemap = cfs_fiemap,
	.getattr = cfs_getattr,
	.fileattr_get = cfs_fileattr_get,
	.setattr = cfs_indexed_setattr,
	.listxattr = cfs_indexed_listxattr,
#ifdef CONFIG_FS_POSIX_ACL
	.get_inode_acl = cfs_indexed_get_inode_acl,
	.set_acl = cfs_indexed_set_acl,
#endif
};

static const struct inode_operations cfs_indexed_symlink_iops = {
	.get_link = page_get_link,
	.getattr = cfs_getattr,
	.setattr = cfs_indexed_setattr,
	.listxattr = cfs_indexed_listxattr,
};

/* Called with snapshot_lock held exclusively after synchronous publication. */
static void cfs_paged_commit_result(struct inode *inode, int ret, u32 failure_stage)
{
	struct cfs_sb *s = inode->i_sb->s_fs_info;

	if (!ret) {
		s->commit.sequence++;
		s->info.free_blocks = s->paged_space.free_bytes / CFS_BLOCK;
	} else if (failure_stage) {
		cfs_checkpoint_failed(s, ret, failure_stage);
		mapping_set_error(inode->i_mapping, ret);
	}
}

/* The caller owns the checkpoint slot and holds snapshot_lock exclusively. */
static int cfs_publish_indexed_update(struct cfs_sb *s, struct cfs_indexed_update *prepared,
				      u32 *failure_stage)
{
	u64 retire_hint, largest_free_range;
	int ret;

	/* Readers can keep using the old roots during slot publication. */
	if (debug_heartbeat) {
		WRITE_ONCE(s->debug_publish_phase, "checkpoint-io");
		WRITE_ONCE(s->debug_publish_pid, task_pid_nr(current));
	}
	WRITE_ONCE(s->private_checkpoint, true);
	up_write(&s->snapshot_lock);
	ret = cfs_publish_update_indexed(s->read.sb, prepared, failure_stage);
	if (debug_heartbeat)
		WRITE_ONCE(s->debug_publish_phase, "snapshot-reacquire");
	down_write(&s->snapshot_lock);
	if (debug_heartbeat)
		WRITE_ONCE(s->debug_publish_phase, "apply-update");
	cfs_apply_update_indexed(s->read.sb, s->metadata, prepared, &s->info.free_blocks,
				 &retire_hint, &largest_free_range, !ret);
	if (!ret) {
		WRITE_ONCE(s->indexed_retire_hint, retire_hint);
		WRITE_ONCE(s->indexed_largest_free_range, largest_free_range);
	}
	WRITE_ONCE(s->private_checkpoint, false);
	if (debug_heartbeat) {
		WRITE_ONCE(s->debug_publish_pid, 0);
		WRITE_ONCE(s->debug_publish_phase, NULL);
		if (!ret)
			atomic64_inc(&s->debug_publications);
	}
	cfs_checkpoint_slot_released(s);
	return ret;
}

static struct cfs_indexed_encode_slot *cfs_lock_indexed_encoder(struct cfs_sb *s)
{
	unsigned int first = task_pid_nr(current) % ARRAY_SIZE(s->indexed_encode);

	for (unsigned int i = 0; i < ARRAY_SIZE(s->indexed_encode); i++) {
		struct cfs_indexed_encode_slot *slot =
			&s->indexed_encode[(first + i) % ARRAY_SIZE(s->indexed_encode)];

		if (mutex_trylock(&slot->lock))
			return slot;
	}

	/* Encoder owners release their slots before entering checkpoint admission. */
	mutex_lock(&s->indexed_encode[first].lock);
	return &s->indexed_encode[first];
}

struct cfs_encode_job {
	struct super_block *sb;
	const u8 *input;
	size_t len;
	u64 offset;
	bool prepare_tail;
	struct cfs_indexed_encode_slot *slot;
	struct cfs_encoded_indexed_write *result;
};

static void cfs_encode_job(void *context)
{
	struct cfs_encode_job *job = context;

	job->result = cfs_encode_indexed_write(job->sb, job->input, job->len,
		job->offset, false, true, job->prepare_tail, NULL, &job->slot->workspace);
}

static noinline struct cfs_encoded_indexed_write *cfs_encode_indexed_parallel(
		struct cfs_sb *s, struct cfs_indexed_encode_slot *first,
		const u8 *input, size_t len, u64 offset, bool prepare_tail)
{
	size_t split = (len / s->info.chunk_size / 2) * s->info.chunk_size;
	struct cfs_indexed_encode_slot *second = NULL;
	struct super_block *sb = s->read.sb;
	struct cfs_encode_job head = {
		.sb = sb, .input = input, .len = split, .offset = offset, .slot = first,
	};
	struct cfs_encode_job tail = {
		.sb = sb, .input = input + split, .len = len - split, .offset = offset + split,
		.prepare_tail = prepare_tail,
	};

	/* Never wait for a second slot while another writer owns it. */
	for (unsigned int i = 0; i < ARRAY_SIZE(s->indexed_encode); i++) {
		struct cfs_indexed_encode_slot *slot = &s->indexed_encode[i];

		if (slot != first && mutex_trylock(&slot->lock)) {
			second = slot;
			break;
		}
	}
	if (!second)
		return cfs_encode_indexed_write(sb, input, len, offset, false, true,
					       prepare_tail, NULL, &first->workspace);
	tail.slot = second;
	/* Each job owns its workspace until the synchronous join returns. */
	cfs_indexed_parallel(sb, false, cfs_encode_job, &tail, cfs_encode_job, &head);
	mutex_unlock(&second->lock);
	return cfs_join_encoded_indexed_write(head.result, tail.result);
}

/* The caller holds i_rwsem exclusively. Paged writes publish synchronously. */
static ssize_t cfs_paged_update(struct inode *inode, u64 offset, const u8 *input, size_t len, u64 punch_end)
{
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	loff_t old_size = i_size_read(inode);
	bool indexed = s->commit.version == CFS_INDEXED_VERSION;
	bool mark_foreground = !indexed || !input;
	bool sparse_chunk, partial_chunk;
	struct cfs_encoded_indexed_write *encoded = NULL;
	struct timespec64 now;
	u64 logical, allocated;
	size_t written = len;
	u32 failure_stage = 0;
	unsigned int nofs;
	int ret;

	cfs_note_access(inode);
	/* The indexed write iterator accounts for its entire write. */
	if (mark_foreground)
		atomic_inc(&s->foreground);
	filemap_invalidate_lock(inode->i_mapping);
	if (input)
		ret = invalidate_inode_pages2_range(inode->i_mapping, offset >> PAGE_SHIFT,
						    (offset + len - 1) >> PAGE_SHIFT);
	else if (indexed && punch_end)
		ret = invalidate_inode_pages2_range(inode->i_mapping, offset >> PAGE_SHIFT,
						    (punch_end - 1) >> PAGE_SHIFT);
	else if (indexed && offset > old_size)
		/* Read folios already zero the portion beyond the previous EOF. */
		ret = 0;
	else if (indexed)
		ret = invalidate_inode_pages2_range(inode->i_mapping, offset >> PAGE_SHIFT, -1);
	else
		ret = invalidate_inode_pages2(inode->i_mapping);
	if (ret)
		goto unlock_mapping;
	nofs = memalloc_nofs_save();
	sparse_chunk = indexed && input && round_down(offset, s->info.chunk_size) >= old_size &&
		       len < s->info.chunk_size &&
		       len <= s->info.chunk_size - (offset % s->info.chunk_size) &&
		       len + offset % s->info.chunk_size > CFS_BLOCK;
	partial_chunk = indexed && input && offset < old_size &&
			(len > CFS_BLOCK ||
			 old_size - round_down(offset, s->info.chunk_size) >= s->info.chunk_size) &&
			len < s->info.chunk_size &&
			len <= s->info.chunk_size - (offset % s->info.chunk_size);
	/*
	 * Complete chunks are independent of the currently published roots.
	 * When space is tight, prepare compression even with deferral enabled.
	 * The locked allocator still decides whether the raw reservation fits.
	 */
	if (indexed && input &&
	    (s->indexed_packed || !READ_ONCE(s->cold_seconds) ||
	     READ_ONCE(s->info.free_blocks) <= 2 * (s->info.chunk_size / CFS_BLOCK) + 1 ||
	     READ_ONCE(s->indexed_largest_free_range) < s->info.chunk_size) &&
	    (partial_chunk || sparse_chunk || len >= s->info.chunk_size +
				 (round_up(offset, s->info.chunk_size) - offset))) {
		struct cfs_indexed_write_merge *merge = NULL;

		if (partial_chunk) {
			struct cfs_read_workspace *workspace = cfs_begin_read(s, inode, offset, false);

			if (!IS_ERR(workspace)) {
				merge = cfs_read_indexed_write_merge(&workspace->state, s->metadata,
							     inode->i_ino, offset, input, len);
				mutex_unlock(&workspace->lock);
			}
		}
		if (!partial_chunk || merge) {
			struct cfs_indexed_encode_slot *slot = cfs_lock_indexed_encoder(s);

			bool prepare_tail = s->indexed_packed && offset + len >= old_size;

			if (s->indexed_packed && !merge && cfs_indexed_can_split_scan() &&
			    atomic_read(&s->foreground) <= 2 &&
			    len >= 8 * s->info.chunk_size && !(offset % s->info.chunk_size))
				encoded = cfs_encode_indexed_parallel(s, slot, input, len, offset, prepare_tail);
			else
				encoded = cfs_encode_indexed_write(inode->i_sb, input, len, offset, sparse_chunk,
							   s->indexed_packed, prepare_tail,
							   merge, &slot->workspace);
			mutex_unlock(&slot->lock);
		}
	}
	/* Keep other publishers off snapshot_lock while indexed publication
	 * releases it for checkpoint I/O.
	 */
	cfs_lock_checkpoint_admission(s, indexed);
	if (s->remounting_ro)
		ret = -EROFS;
	else if (s->commit.frozen)
		ret = -EIO;
	else if (indexed) {
		struct cfs_indexed_update *prepared;
		s64 now_ns;

		now = current_time(inode);
		now_ns = timespec64_to_ns(&now);
		if (input) {
			ret = cfs_measure_indexed_prepare(s,
				cfs_prepare_write_indexed(&s->read, s->metadata, inode->i_ino, offset,
						input, len, now_ns, s->cold_seconds != 0,
					indexed_safety_level == 2, encoded, &logical, &allocated,
					&written, &prepared));
		} else {
			logical = punch_end ? old_size : offset;
			ret = cfs_measure_indexed_prepare(s,
				cfs_prepare_resize_indexed(&s->read, s->metadata, inode->i_ino,
					offset, punch_end, now_ns, &allocated, &prepared));
		}
		if (!ret)
			ret = cfs_publish_indexed_update(s, prepared, &failure_stage);
	} else if (input) {
		u64 reserve = s->info.chunk_size / CFS_BLOCK + 1;
		u64 raw_budget = s->cold_seconds && s->info.free_blocks > reserve ?
				 s->info.free_blocks - reserve : 0;

		ret = cfs_overwrite_paged(&s->read, s->metadata, offset, input, len,
					  raw_budget, &s->paged_space, &failure_stage);
	} else
		ret = cfs_truncate_paged(inode->i_sb, s->metadata, offset,
					 &s->paged_space, &failure_stage);
	if (!indexed) {
		cfs_paged_commit_result(inode, ret, failure_stage);
		if (!ret)
			cfs_paged_totals(s->metadata, &logical, &allocated);
	} else if (!ret) {
		s->commit.sequence++;
		if (input) {
			atomic64_inc(&s->metrics[CFS_INDEXED_WRITE_COMMITS]);
			atomic64_add(written, &s->metrics[CFS_INDEXED_WRITE_COMMITTED_BYTES]);
		}
		inode_set_mtime_to_ts(inode, now);
		inode_set_ctime_to_ts(inode, now);
	} else if (failure_stage) {
		cfs_checkpoint_failed(s, ret, failure_stage);
		mapping_set_error(inode->i_mapping, ret);
	}
	if (!ret) {
		i_size_write(inode, logical);
		inode->i_blocks = allocated == U64_MAX ? 0 : allocated / 512;
	}
	up_write(&s->snapshot_lock);
	if (indexed)
		cfs_unlock_checkpoint_admission(s);
	cfs_drop_encoded_indexed_write(encoded);
	memalloc_nofs_restore(nofs);
	/* The initial invalidation leaves anonymous MAP_PRIVATE copies alone. */
	if (!ret && !input && !punch_end && offset < old_size)
		truncate_pagecache(inode, offset);
unlock_mapping:
	filemap_invalidate_unlock(inode->i_mapping);
	if (mark_foreground)
		atomic_dec(&s->foreground);
	return ret ? ret : (ssize_t)written;
}

static ssize_t cfs_rw_write(struct kiocb *iocb, struct iov_iter *from)
{
	struct inode *inode = file_inode(iocb->ki_filp);
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	bool indexed = s->commit.version == CFS_INDEXED_VERSION;
	size_t buffer_size, batch_size, remaining, written = 0;
	ssize_t ret;
	u8 *input;

	if (iocb->ki_flags & (IOCB_NOWAIT | IOCB_DIRECT))
		return -EOPNOTSUPP;
	inode_lock(inode);
	ret = generic_write_checks(iocb, from);
	if (ret <= 0)
		goto unlock;
	remaining = ret;
	batch_size = s->info.write_batch;
	if (!indexed)
		batch_size -= iocb->ki_pos % s->info.chunk_size;
	/* Indexed writes can reach a full batch after their unaligned prefix. */
	buffer_size = min(remaining, batch_size);
	input = kvmalloc(buffer_size, GFP_NOFS);
	if (!input) {
		ret = -ENOMEM;
		goto unlock;
	}
	if (indexed)
		atomic_inc(&s->foreground);
	do {
		size_t limit = min(remaining, buffer_size);
		size_t copied;

		if (indexed)
			limit = min(limit, s->info.write_batch - (iocb->ki_pos % s->info.chunk_size));
		copied = copy_from_iter(input, limit, from);
		if (!copied) {
			ret = -EFAULT;
			break;
		}

		ret = written ? 0 : file_remove_privs(iocb->ki_filp);
		if (!ret) {
			if (s->commit.version == CFS_PAGED_VERSION || indexed)
				ret = cfs_paged_update(inode, iocb->ki_pos, input, copied, 0);
			else
				ret = cfs_update_inode(inode, iocb->ki_pos, input, copied, 0,
						       !(iocb->ki_flags & IOCB_DSYNC));
		}
		if (ret < 0) {
			iov_iter_revert(from, copied);
			break;
		}
		iov_iter_revert(from, copied - ret);
		iocb->ki_pos += ret;
		written += ret;
		remaining -= ret;
		/* A later fault returns the bytes from the preceding committed chunks. */
		if (ret != limit)
			break;
	} while (indexed && remaining);
	if (indexed)
		atomic_dec(&s->foreground);
	if (written)
		ret = written;
	kvfree(input);
unlock:
	inode_unlock(inode);
	return ret;
}

static long cfs_fallocate(struct file *file, int mode, loff_t offset, loff_t length)
{
	struct inode *inode = file_inode(file);
	int ret = 0;
	loff_t size, end;

	struct cfs_sb *s = inode->i_sb->s_fs_info;

	if (s->commit.version == CFS_PAGED_VERSION ||
	    mode != (FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE))
		return -EOPNOTSUPP;

	inode_lock(inode);
	size = i_size_read(inode);
	if (offset < size) {
		/* A keep-size punch cannot affect bytes beyond EOF. */
		end = min(offset + length, size);
		ret = file_remove_privs(file);
		if (!ret && s->commit.version == CFS_INDEXED_VERSION) {
			ret = cfs_paged_update(inode, offset, NULL, 0, end);
		} else if (!ret) {
			ret = cfs_update_inode(inode, offset, NULL, 0, end, false);
		}
	}
	inode_unlock(inode);
	return ret;
}

static int cfs_rw_fsync(struct file *file, loff_t start, loff_t end, int datasync)
{
	struct inode *inode = file_inode(file);
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	int ret;

	inode_lock_shared(inode);
	if (s->commit.version == CFS_INDEXED_VERSION) {
		/*
		 * Indexed writes and directory changes publish synchronously.
		 * The inode lock serializes writes and VFS directory edits.
		 */
		ret = file_check_and_advance_wb_err(file);
		if (!ret && READ_ONCE(s->commit.frozen))
			ret = -EIO;
		goto unlock_inode;
	}
	down_read(&s->snapshot_lock);
	/*
	 * i_rwsem excludes a new write to this file while fsync runs.
	 * Fixed-table directory fsync drains pending writeback.
	 */
	if (s->pending && S_ISDIR(inode->i_mode)) {
		up_read(&s->snapshot_lock);
		cfs_drain_writeback(s);
		down_read(&s->snapshot_lock);
	} else if (s->pending_inode == inode && !s->commit.frozen) {
		u32 generation = s->checkpoint_generation;
		u64 started = ktime_get_ns();

		up_read(&s->snapshot_lock);
		wait_event(s->checkpoint_wait, READ_ONCE(s->checkpoint_generation) != generation);
		atomic64_add(ktime_get_ns() - started, &s->metrics[CFS_WRITEBACK_FSYNC_WAIT_NS]);
		down_read(&s->snapshot_lock);
	} else if (s->pending && !s->commit.frozen) {
		atomic64_inc(&s->metrics[CFS_WRITEBACK_FSYNC_SKIPS]);
	}
	ret = file_check_and_advance_wb_err(file);
	if (!ret && s->commit.frozen)
		ret = -EIO;
	up_read(&s->snapshot_lock);
unlock_inode:
	inode_unlock_shared(inode);
	return ret;
}

static loff_t cfs_file_llseek(struct file *file, loff_t offset, int whence)
{
	struct inode *inode = file_inode(file);
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	loff_t ret;

	if (whence != SEEK_DATA && whence != SEEK_HOLE)
		return generic_file_llseek(file, offset, whence);
	if (s->commit.version == CFS_INDEXED_VERSION) {
		if (offset < 0)
			return -EINVAL;
		down_read(&s->snapshot_lock);
		ret = cfs_seek_indexed(inode->i_sb, s->metadata, inode->i_ino, offset,
				       whence == SEEK_DATA);
		up_read(&s->snapshot_lock);
		return ret < 0 ? ret : vfs_setpos(file, ret, inode->i_sb->s_maxbytes);
	}
	if (!s->v2 && s->commit.version != CFS_PAGED_VERSION)
		return generic_file_llseek(file, offset, whence);
	if (offset < 0)
		return -EINVAL;
	if (s->commit.version == CFS_PAGED_VERSION) {
		down_read(&s->snapshot_lock);
		ret = cfs_seek_paged(inode->i_sb, s->metadata, offset, whence == SEEK_DATA);
		up_read(&s->snapshot_lock);
		return ret < 0 ? ret : vfs_setpos(file, ret, inode->i_sb->s_maxbytes);
	}

	down_read(&s->snapshot_lock);
	ret = cfs_seek_extent(s->commit.version, s->metadata, s->length,
			      s->pending_inode == inode ? s->pending : NULL,
			      inode->i_ino - CFS_FIRST_INO, offset, whence == SEEK_DATA);
	if (ret >= 0)
		ret = vfs_setpos(file, ret, inode->i_sb->s_maxbytes);
	up_read(&s->snapshot_lock);
	return ret;
}

static int cfs_file_open(struct inode *inode, struct file *file)
{
	file->f_mode |= FMODE_NOWAIT;
	return generic_file_open(inode, file);
}

static int cfs_mmap_prepare(struct vm_area_desc *desc)
{
#ifdef COMPRESSFS_LINUX_6_18
	if (desc->vm_flags & VM_SHARED) {
		if (desc->vm_flags & VM_WRITE)
			return -EINVAL;
		desc->vm_flags &= ~VM_MAYWRITE;
	}
#else
	if (vma_desc_test(desc, VMA_SHARED_BIT)) {
		if (vma_desc_test(desc, VMA_WRITE_BIT))
			return -EINVAL;
		/* Shared dirty folios cannot be committed by the write path. */
		vma_desc_clear_flags(desc, VMA_MAYWRITE_BIT);
	}
#endif
	return generic_file_readonly_mmap_prepare(desc);
}

static ssize_t cfs_file_splice_read(struct file *file, loff_t *pos,
				       struct pipe_inode_info *pipe, size_t len,
				       unsigned int flags)
{
	struct cfs_sb *s = file_inode(file)->i_sb->s_fs_info;
	ssize_t ret;

	/* Writable volumes need the same read serialization as buffered I/O. */
	if (s->mounted_writable)
		return copy_splice_read(file, pos, pipe, len, flags);
	ret = filemap_splice_read(file, pos, pipe, len, flags);
	if (ret > 0)
		percpu_counter_add_local(&s->read_iter_bytes, ret);
	return ret;
}

static struct file_operations cfs_ro_fops;
static struct file_operations cfs_indexed_fops;

static const struct file_operations cfs_rw_fops = {
	.llseek = cfs_file_llseek,
	.open = cfs_file_open,
	.read_iter = cfs_file_read_iter,
	.splice_read = copy_splice_read,
	.mmap_prepare = cfs_mmap_prepare,
	.write_iter = cfs_rw_write,
	.splice_write = iter_file_splice_write,
	.fallocate = cfs_fallocate,
	.fsync = cfs_rw_fsync,
};

static const struct address_space_operations cfs_aops = {
	.read_folio = cfs_read_folio,
	.readahead = cfs_readahead,
};

static const struct inode_operations cfs_root_iops;
static const struct inode_operations cfs_indexed_dir_iops;
static const struct file_operations cfs_root_fops;

static u16 cfs_parent_key(const struct inode *dir)
{
	return dir->i_ino == CFS_ROOT_INO ? 0 : dir->i_ino - CFS_FIRST_INO + 1;
}

static struct inode *cfs_iget(struct super_block *sb, unsigned long ino,
				  const struct cfs_entry *entry)
{
	struct cfs_sb *s = sb->s_fs_info;
	struct inode *inode = iget_locked(sb, ino);

	if (!inode || !(inode_state_read_once(inode) & I_NEW))
		return inode;
	i_uid_write(inode, entry && s->commit.version >= 3 ? entry->uid : 0);
	i_gid_write(inode, entry && s->commit.version >= 3 ? entry->gid : 0);
	if (entry && s->commit.version == CFS_INDEXED_VERSION) {
		inode_set_atime_to_ts(inode, ns_to_timespec64((s64)entry->atime_ns));
		inode_set_mtime_to_ts(inode, ns_to_timespec64((s64)entry->mtime_ns));
		inode_set_ctime_to_ts(inode, ns_to_timespec64((s64)entry->ctime_ns));
	} else {
		inode_set_atime_to_ts(inode, (struct timespec64) {
			.tv_sec = entry ? entry->atime_ns / NSEC_PER_SEC : 0,
			.tv_nsec = entry ? entry->atime_ns % NSEC_PER_SEC : 0,
		});
		inode_set_mtime_to_ts(inode, (struct timespec64) {
			.tv_sec = entry ? entry->mtime_ns / NSEC_PER_SEC : 0,
			.tv_nsec = entry ? entry->mtime_ns % NSEC_PER_SEC : 0,
		});
		inode_set_ctime_to_ts(inode, (struct timespec64) {
			.tv_sec = entry ? entry->ctime_ns / NSEC_PER_SEC : 0,
			.tv_nsec = entry ? entry->ctime_ns % NSEC_PER_SEC : 0,
		});
	}
	if (!entry || entry->directory) {
		inode->i_mode = S_IFDIR | (!entry && s->commit.version >= 3 ? 0755 : 0555);
		if (entry && s->commit.version >= 3)
			inode->i_mode = s->commit.version == CFS_INDEXED_VERSION ?
				       entry->mode : S_IFDIR | entry->mode;
		set_nlink(inode, 2 + (entry ? entry->subdirs : s->info.subdirs));
		inode->i_op = entry && !s->v2 && s->commit.version != CFS_INDEXED_VERSION ?
			      &simple_dir_inode_operations : &cfs_root_iops;
		inode->i_fop = entry && !s->v2 && s->commit.version != CFS_INDEXED_VERSION ?
			       &simple_dir_operations : &cfs_root_fops;
	} else {
		inode->i_mode = S_IFREG | (s->mounted_writable ? 0644 : 0444);
		if (s->commit.version == CFS_INDEXED_VERSION)
			inode->i_mode = entry->mode;
		else if (s->v2 && s->commit.version >= 3)
			inode->i_mode = S_IFREG | entry->mode;
		if (s->commit.version == CFS_INDEXED_VERSION)
			set_nlink(inode, entry->links);
		i_size_write(inode, entry->size);
		inode->i_blocks = entry->blocks;
		inode->i_fop = s->mounted_writable ? &cfs_rw_fops : &cfs_ro_fops;
		inode->i_op = s->mounted_writable ? &cfs_rw_iops : &cfs_ro_iops;
		inode->i_mapping->a_ops = &cfs_aops;
		/* Aligned folios must fit within one compression chunk. */
		mapping_set_folio_order_range(inode->i_mapping, 0,
					     min_t(unsigned int, s->max_folio_order,
						   get_order(s->info.chunk_size)));
	}
	if (s->commit.version == CFS_INDEXED_VERSION) {
		inode->i_op = S_ISDIR(inode->i_mode) ? &cfs_indexed_dir_iops : &cfs_indexed_file_iops;
		if (S_ISREG(inode->i_mode))
			inode->i_fop = &cfs_indexed_fops;
		else if (S_ISLNK(inode->i_mode)) {
			inode->i_op = &cfs_indexed_symlink_iops;
			inode->i_fop = NULL;
			inode_nohighmem(inode);
		}
	}
	unlock_new_inode(inode);
	return inode;
}

static struct dentry *cfs_lookup(struct inode *dir, struct dentry *dentry,
				unsigned int flags)
{
	struct cfs_sb *s = dir->i_sb->s_fs_info;
	struct inode *inode = NULL;
	struct cfs_entry entry;
	int ret;

	if (dentry->d_name.len > s->info.name_max)
		return ERR_PTR(-ENAMETOOLONG);

	down_read(&s->snapshot_lock);
	if (s->commit.version == CFS_INDEXED_VERSION)
		ret = cfs_indexed_entry(s->metadata, dir->i_ino, dentry->d_name.len,
					dentry->d_name.name, &entry);
	else
		ret = cfs_entry(s->commit.version, s->metadata, s->length, dentry->d_name.len,
				cfs_parent_key(dir), dentry->d_name.name, true, &entry);
	if (ret > 0)
		inode = cfs_iget(dir->i_sb, entry.index + CFS_FIRST_INO, &entry);
	up_read(&s->snapshot_lock);
	if (ret < 0)
		return ERR_PTR(ret);
	if (ret && !inode)
		return ERR_PTR(-ENOMEM);
	d_add(dentry, inode);
	return NULL;
}

static int cfs_iterate(struct file *file, struct dir_context *ctx)
{
	struct cfs_sb *s = file_inode(file)->i_sb->s_fs_info;
	u16 parent = cfs_parent_key(file_inode(file));
	struct cfs_entry entry;
	u8 name[255];
	int ret;

	if (!dir_emit_dots(file, ctx))
		return 0;
	while (true) {
		down_read(&s->snapshot_lock);
		if (s->commit.version == CFS_INDEXED_VERSION)
			ret = cfs_indexed_entry(s->metadata, file_inode(file)->i_ino,
						ctx->pos - 2, NULL, &entry);
		else
			ret = cfs_entry(s->commit.version, s->metadata, s->length, ctx->pos - 2,
					parent, NULL, false, &entry);
		if (ret > 0) {
			if (entry.len > sizeof(name))
				ret = -EUCLEAN;
			else
				memcpy(name, entry.name, entry.len);
		}
		if (s->commit.version != CFS_INDEXED_VERSION &&
		    (ret == 0 || (ret > 0 && (!entry.len || entry.parent != parent))) &&
		    ctx->pos - 2 < s->info.entries) {
			/* A retired v3 key still occupies its directory cookie. */
			ctx->pos++;
			up_read(&s->snapshot_lock);
			continue;
		}
		up_read(&s->snapshot_lock);
		if (ret <= 0)
			return ret;
		if (!dir_emit(ctx, name, entry.len, entry.index + CFS_FIRST_INO,
			      s->commit.version == CFS_INDEXED_VERSION ?
			      fs_umode_to_dtype(entry.mode) : entry.directory ? DT_DIR : DT_REG))
			return 0;
		ctx->pos++;
	}
}

static int cfs_dir_setattr(struct mnt_idmap *idmap, struct dentry *dentry, struct iattr *attr)
{
	return -EOPNOTSUPP;
}

/* Directory locks keep the VFS namespace stable until publication completes. */
static int cfs_publish_name(struct cfs_sb *s, const struct cfs_entry *entry,
			    size_t other, bool exchange)
{
	struct cfs_prepared *prepared;
	int ret;

	ret = cfs_prepare_name(&s->commit, s->info.image_len, s->metadata,
			       s->length, entry, other, exchange, &prepared);
	if (!ret)
		ret = cfs_publish_checkpoint(s, prepared);
	return ret;
}

static int cfs_create_node(struct mnt_idmap *idmap, struct inode *dir,
			   struct dentry *dentry, umode_t mode, bool directory)
{
	struct super_block *sb = dir->i_sb;
	struct cfs_sb *s = sb->s_fs_info;
	struct cfs_entry entry = {
		.name = dentry->d_name.name,
		.len = dentry->d_name.len,
		.mode = mode & S_IALLUGO,
		.parent = cfs_parent_key(dir),
		.directory = directory,
	};
	struct inode *inode = NULL;
	struct timespec64 now = current_time(dir);
	unsigned int nofs;
	int ret;

	if (!s->v2 || s->commit.version < 3)
		return -EOPNOTSUPP;
	if (entry.len > s->info.name_max)
		return -ENAMETOOLONG;
	entry.mtime_ns = timespec64_to_ns(&now);
	entry.ctime_ns = entry.mtime_ns;
	nofs = memalloc_nofs_save();
	cfs_lock_checkpoint(s);
	if (s->remounting_ro || s->commit.frozen) {
		ret = s->commit.frozen ? -EIO : -EROFS;
		goto out;
	}
	entry.index = s->info.entries;
	if (entry.index >= s->info.file_slots) {
		ret = cfs_retired_slots(s->commit.version, s->metadata, s->length, &entry.index);
		if (ret <= 0) {
			ret = ret ?: -ENOSPC;
			goto out;
		}
	}

	/* Allocate the inode before publication so allocation cannot fail after commit. */
	inode = cfs_iget(sb, entry.index + CFS_FIRST_INO, &entry);
	if (!inode) {
		ret = -ENOMEM;
		goto out;
	}
	inode_init_owner(idmap, inode, dir, (directory ? S_IFDIR : S_IFREG) | entry.mode);
	entry.mode = inode->i_mode & S_IALLUGO;
	entry.uid = i_uid_read(inode);
	entry.gid = i_gid_read(inode);
	ret = cfs_publish_name(s, &entry, SIZE_MAX, false);
	if (!ret) {
		if (entry.index == s->info.entries)
			s->info.entries++;
		/* A retry of the retired key's final rotation must not reap a new inode. */
		spin_lock(&s->orphan_lock);
		s->orphan_ready[entry.index] = 0;
		spin_unlock(&s->orphan_lock);
		cfs_note_access(inode);
		if (directory)
			inc_nlink(dir);
	}
out:
	up_write(&s->snapshot_lock);
	if (!ret)
		d_instantiate(dentry, inode);
	else if (inode) {
		remove_inode_hash(inode);
		iput(inode);
	}
	memalloc_nofs_restore(nofs);
	return ret;
}

static int cfs_paged_create(struct inode *dir, struct dentry *dentry, umode_t mode)
{
	struct super_block *sb = dir->i_sb;
	struct cfs_sb *s = sb->s_fs_info;
	struct cfs_entry entry = {};
	struct inode *inode = NULL;
	u32 failure_stage = 0;
	unsigned int nofs;
	int ret;

	if (dentry->d_name.len > s->info.name_max)
		return -ENAMETOOLONG;
	/* Format 5 supplies a fixed owner and mode on writable mounts. */
	if ((mode & S_IALLUGO) != 0644 || !uid_eq(current_fsuid(), GLOBAL_ROOT_UID) ||
	    !gid_eq(current_fsgid(), GLOBAL_ROOT_GID))
		return -EOPNOTSUPP;

	nofs = memalloc_nofs_save();
	cfs_lock_checkpoint(s);
	if (s->commit.frozen || s->remounting_ro) {
		ret = s->commit.frozen ? -EIO : -EROFS;
		goto out;
	}
	if (s->info.entries) {
		ret = -ENOSPC;
		goto out;
	}
	inode = cfs_iget(sb, CFS_FIRST_INO, &entry);
	if (!inode) {
		ret = -ENOMEM;
		goto out;
	}
	ret = cfs_name_paged(sb, s->metadata, dentry->d_name.name, dentry->d_name.len,
			     true, &s->paged_space, &failure_stage);
	cfs_paged_commit_result(inode, ret, failure_stage);
	if (!ret)
		s->info.entries = 1;
out:
	up_write(&s->snapshot_lock);
	if (!ret)
		d_instantiate(dentry, inode);
	else if (inode) {
		remove_inode_hash(inode);
		iput(inode);
	}
	memalloc_nofs_restore(nofs);
	return ret;
}

static void cfs_indexed_update_dir_times(struct inode *dir, struct timespec64 now)
{
	inode_set_mtime_to_ts(dir, now);
	inode_set_ctime_to_ts(dir, now);
}

#ifdef CONFIG_FS_POSIX_ACL
static int cfs_inherit_acls(struct inode *dir, umode_t *mode,
			    struct cfs_inherited_acls *values)
{
	struct posix_acl *default_acl = NULL, *access = NULL;
	void *value;
	int ret;

	ret = posix_acl_create(dir, mode, &default_acl, &access);
	if (ret)
		return ret;
	if (access) {
		value = cfs_serialize_acl(dir, access, &values->access_len);
		if (IS_ERR(value)) {
			ret = PTR_ERR(value);
			goto out;
		}
		values->access = value;
	}
	if (default_acl) {
		value = cfs_serialize_acl(dir, default_acl, &values->default_len);
		if (IS_ERR(value)) {
			ret = PTR_ERR(value);
			goto out;
		}
		values->default_acl = value;
	}
out:
	posix_acl_release(access);
	posix_acl_release(default_acl);
	return ret;
}
#endif

static int cfs_indexed_create_node(struct mnt_idmap *idmap, struct inode *dir,
				   struct dentry *dentry, umode_t mode,
				   const char *target, size_t target_len, struct file *tmpfile)
{
	struct super_block *sb = dir->i_sb;
	struct cfs_sb *s = sb->s_fs_info;
	bool directory = S_ISDIR(mode);
	struct cfs_entry entry = {
		.name = tmpfile ? NULL : dentry->d_name.name,
		.len = tmpfile ? 0 : dentry->d_name.len,
		.mode = mode,
		.size = target_len,
		.blocks = target_len ? CFS_BLOCK / 512 : 0,
		.directory = directory,
		.links = 1,
	};
	struct cfs_inherited_acls acls = {};
	struct inode *inode = NULL;
	struct timespec64 now;
	struct cfs_indexed_update *prepared;
	unsigned int nofs;
	u32 failure_stage = 0;
	u64 number;
	int ret;

	if (entry.len > s->info.name_max)
		return -ENAMETOOLONG;
	if (entry.mode & (S_ISUID | (directory ? 0 : S_ISGID)))
		return -EOPNOTSUPP;
	nofs = memalloc_nofs_save();
#ifdef CONFIG_FS_POSIX_ACL
	/* VFS holds the parent inode lock, and reading the ACL takes snapshot_lock. */
	if (IS_POSIXACL(dir) && !target) {
		ret = cfs_inherit_acls(dir, &entry.mode, &acls);
		if (ret)
			goto free_acls;
	}
#endif
	cfs_lock_checkpoint(s);
	if (s->remounting_ro || sb_rdonly(sb) || s->commit.frozen) {
		ret = s->commit.frozen ? -EIO : -EROFS;
		goto out;
	}
	ret = cfs_indexed_next_inode(s->metadata, &number);
	if (ret)
		goto out;
	now = current_time(dir);
	entry.atime_ns = timespec64_to_ns(&now);
	entry.mtime_ns = entry.atime_ns;
	entry.ctime_ns = entry.atime_ns;
	entry.index = number - CFS_FIRST_INO;
	inode = cfs_iget(sb, number, &entry);
	if (!inode) {
		ret = -ENOMEM;
		goto out;
	}
	inode_init_owner(idmap, inode, dir, entry.mode);
	entry.mode = inode->i_mode;
	entry.uid = i_uid_read(inode);
	entry.gid = i_gid_read(inode);
	ret = cfs_measure_indexed_prepare(s,
		cfs_prepare_indexed_name(sb, s->metadata, dir->i_ino, &entry, false, false,
				 target, target_len,
			acls.access || acls.default_acl ? &acls : NULL, &prepared));
	if (!ret)
		ret = cfs_publish_indexed_update(s, prepared, &failure_stage);
	if (!ret) {
		s->commit.sequence++;
		s->info.entries++;
		if (!tmpfile)
			cfs_indexed_update_dir_times(dir, now);
		if (directory)
			inc_nlink(dir);
	} else if (failure_stage) {
		cfs_checkpoint_failed(s, ret, failure_stage);
		mapping_set_error(dir->i_mapping, ret);
	}
out:
	up_write(&s->snapshot_lock);
	if (!ret) {
		if (tmpfile) {
			d_tmpfile(tmpfile, inode);
			ret = finish_open_simple(tmpfile, 0);
		} else {
			d_instantiate(dentry, inode);
		}
	} else if (inode) {
		remove_inode_hash(inode);
		iput(inode);
	}
#ifdef CONFIG_FS_POSIX_ACL
free_acls:
#endif
	kfree(acls.access);
	kfree(acls.default_acl);
	memalloc_nofs_restore(nofs);
	return ret;
}

static int cfs_indexed_symlink(struct mnt_idmap *idmap, struct inode *dir,
			       struct dentry *dentry, const char *target)
{
	size_t length = strnlen(target, CFS_BLOCK);

	if (!length)
		return -ENOENT;
	if (length == CFS_BLOCK)
		return -ENAMETOOLONG;
	return cfs_indexed_create_node(idmap, dir, dentry, S_IFLNK | 0777, target, length, NULL);
}

static int cfs_indexed_tmpfile(struct mnt_idmap *idmap, struct inode *dir,
			       struct file *file, umode_t mode)
{
	return cfs_indexed_create_node(idmap, dir, file->f_path.dentry,
				       S_IFREG | (mode & S_IALLUGO), NULL, 0, file);
}

static int cfs_create(struct mnt_idmap *idmap, struct inode *dir,
		      struct dentry *dentry, umode_t mode
#ifdef COMPRESSFS_LINUX_6_18
		      , bool excl
#endif
		      )
{
	struct cfs_sb *s = dir->i_sb->s_fs_info;

	if (s->commit.version == CFS_PAGED_VERSION)
		return cfs_paged_create(dir, dentry, mode);
	if (s->commit.version == CFS_INDEXED_VERSION)
		return cfs_indexed_create_node(idmap, dir, dentry, S_IFREG | (mode & S_IALLUGO),
					       NULL, 0, NULL);
	return cfs_create_node(idmap, dir, dentry, mode, false);
}

static struct dentry *cfs_mkdir(struct mnt_idmap *idmap, struct inode *dir,
			      struct dentry *dentry, umode_t mode)
{
	struct cfs_sb *s = dir->i_sb->s_fs_info;
	int ret;

	if (s->commit.version == CFS_INDEXED_VERSION)
		ret = cfs_indexed_create_node(idmap, dir, dentry, S_IFDIR | (mode & S_IALLUGO),
					      NULL, 0, NULL);
	else
		ret = cfs_create_node(idmap, dir, dentry, mode, true);

	return ret ? ERR_PTR(ret) : NULL;
}

static int cfs_paged_rename(struct inode *old_dir, struct dentry *old,
			    struct inode *new_dir, struct dentry *new, unsigned int flags)
{
	struct super_block *sb = old_dir->i_sb;
	struct cfs_sb *s = sb->s_fs_info;
	u32 failure_stage = 0;
	unsigned int nofs;
	int ret;

	if (old_dir != new_dir || d_is_dir(old) || flags & ~RENAME_NOREPLACE)
		return -EOPNOTSUPP;
	if (d_really_is_positive(new))
		return -EEXIST;
	if (new->d_name.len > s->info.name_max)
		return -ENAMETOOLONG;

	nofs = memalloc_nofs_save();
	cfs_lock_checkpoint(s);
	if (s->remounting_ro)
		ret = -EROFS;
	else if (s->commit.frozen)
		ret = -EIO;
	else
		ret = cfs_name_paged(sb, s->metadata, new->d_name.name, new->d_name.len,
				     false, &s->paged_space, &failure_stage);
	cfs_paged_commit_result(d_inode(old), ret, failure_stage);
	up_write(&s->snapshot_lock);
	memalloc_nofs_restore(nofs);
	return ret;
}

static int cfs_indexed_rename(struct inode *old_dir, struct dentry *old,
			     struct inode *new_dir, struct dentry *new, unsigned int flags)
{
	struct super_block *sb = old_dir->i_sb;
	struct cfs_sb *s = sb->s_fs_info;
	struct cfs_entry source = { .name = old->d_name.name, .len = old->d_name.len };
	struct cfs_entry target = { .name = new->d_name.name, .len = new->d_name.len };
	bool exchange = flags & RENAME_EXCHANGE;
	struct timespec64 now;
	struct cfs_indexed_update *prepared;
	unsigned int nofs;
	u32 failure_stage = 0;
	int ret;

	if (flags & ~(RENAME_NOREPLACE | RENAME_EXCHANGE))
		return -EOPNOTSUPP;
	if (exchange && d_really_is_negative(new))
		return -ENOENT;
	if ((flags & RENAME_NOREPLACE) && d_really_is_positive(new))
		return -EEXIST;
	if (target.len > s->info.name_max)
		return -ENAMETOOLONG;

	nofs = memalloc_nofs_save();
	cfs_lock_checkpoint(s);
	now = current_time(old_dir);
	source.ctime_ns = timespec64_to_ns(&now);
	if (s->remounting_ro || sb_rdonly(sb))
		ret = -EROFS;
	else if (s->commit.frozen)
		ret = -EIO;
	else
		ret = cfs_measure_indexed_prepare(s,
			cfs_prepare_indexed_rename(sb, s->metadata, old_dir->i_ino, new_dir->i_ino,
				&source, &target, exchange, &prepared));
	if (!ret)
		ret = cfs_publish_indexed_update(s, prepared, &failure_stage);
	if (!ret) {
		s->commit.sequence++;
		cfs_indexed_update_dir_times(old_dir, now);
		if (new_dir != old_dir)
			cfs_indexed_update_dir_times(new_dir, now);
		inode_set_ctime_to_ts(d_inode(old), now);
		if (d_really_is_positive(new))
			inode_set_ctime_to_ts(d_inode(new), now);
		if (!exchange && d_really_is_positive(new)) {
			if (d_is_dir(new)) {
				clear_nlink(d_inode(new));
				drop_nlink(new_dir);
				s->info.entries--;
			} else {
				drop_nlink(d_inode(new));
			}
		}
		if (old_dir != new_dir) {
			if (d_is_dir(old)) {
				drop_nlink(old_dir);
				inc_nlink(new_dir);
			}
			if (exchange && d_is_dir(new)) {
				drop_nlink(new_dir);
				inc_nlink(old_dir);
			}
		}
	} else if (failure_stage) {
		cfs_checkpoint_failed(s, ret, failure_stage);
		mapping_set_error(old_dir->i_mapping, ret);
	}
	up_write(&s->snapshot_lock);
	memalloc_nofs_restore(nofs);
	return ret;
}

static int cfs_rename(struct mnt_idmap *idmap, struct inode *old_dir,
		      struct dentry *old, struct inode *new_dir, struct dentry *new,
		      unsigned int flags)
{
	struct super_block *sb = old_dir->i_sb;
	struct cfs_sb *s = sb->s_fs_info;
	struct cfs_entry entry = {
		.name = new->d_name.name,
		.len = new->d_name.len,
		.index = d_inode(old)->i_ino - CFS_FIRST_INO,
		.parent = cfs_parent_key(new_dir),
	};
	bool old_is_dir = d_is_dir(old);
	bool new_is_dir = d_is_dir(new);
	bool exchange = flags & RENAME_EXCHANGE;
	size_t other = SIZE_MAX;
	unsigned int nofs;
	int ret;

	if (s->commit.version == CFS_PAGED_VERSION)
		return cfs_paged_rename(old_dir, old, new_dir, new, flags);
	if (s->commit.version == CFS_INDEXED_VERSION)
		return cfs_indexed_rename(old_dir, old, new_dir, new, flags);
	if (!s->v2 || s->commit.version < 3 || flags & ~(RENAME_NOREPLACE | RENAME_EXCHANGE))
		return -EOPNOTSUPP;
	if (exchange) {
		if (d_really_is_negative(new))
			return -ENOENT;
		other = d_inode(new)->i_ino - CFS_FIRST_INO;
	} else if (d_really_is_positive(new)) {
		if (flags & RENAME_NOREPLACE)
			return -EEXIST;
		other = d_inode(new)->i_ino - CFS_FIRST_INO;
	}
	if (entry.len > s->info.name_max)
		return -ENAMETOOLONG;

	nofs = memalloc_nofs_save();
	cfs_lock_checkpoint(s);
	if (s->remounting_ro)
		ret = -EROFS;
	else
		ret = cfs_publish_name(s, &entry, other, exchange);
	if (!ret) {
		if (other != SIZE_MAX && !exchange) {
			if (new_is_dir) {
				clear_nlink(d_inode(new));
				drop_nlink(new_dir);
			} else {
				drop_nlink(d_inode(new));
			}
		}
		if (old_dir != new_dir) {
			if (old_is_dir) {
				drop_nlink(old_dir);
				inc_nlink(new_dir);
			}
			if (exchange && new_is_dir) {
				drop_nlink(new_dir);
				inc_nlink(old_dir);
			}
		}
	}
	up_write(&s->snapshot_lock);
	memalloc_nofs_restore(nofs);
	/* VFS moves the dentry after this callback succeeds. */
	return ret;
}

static int cfs_remove_name(struct inode *dir, struct dentry *dentry)
{
	struct inode *inode = d_inode(dentry);
	struct cfs_sb *s = dir->i_sb->s_fs_info;
	struct cfs_entry entry = { .index = inode->i_ino - CFS_FIRST_INO };
	unsigned int nofs;
	u32 failure_stage = 0;
	bool paged = s->commit.version == CFS_PAGED_VERSION;
	bool indexed = s->commit.version == CFS_INDEXED_VERSION;
	int ret;

	if (!indexed && !paged && (!s->v2 || s->commit.version < 3))
		return -EOPNOTSUPP;
	nofs = memalloc_nofs_save();
	cfs_lock_checkpoint(s);
	if (s->remounting_ro)
		ret = -EROFS;
	else if (paged) {
		ret = s->commit.frozen ? -EIO :
			cfs_unlink_paged(dir->i_sb, s->metadata, &s->paged_space, &failure_stage);
		cfs_paged_commit_result(inode, ret, failure_stage);
	} else if (indexed) {
		struct cfs_indexed_update *prepared;
		struct timespec64 now = current_time(dir);

		entry.ctime_ns = timespec64_to_ns(&now);
		entry.name = dentry->d_name.name;
		entry.len = dentry->d_name.len;
		ret = s->commit.frozen ? -EIO :
			cfs_measure_indexed_prepare(s,
				cfs_prepare_indexed_remove(dir->i_sb, s->metadata, dir->i_ino, &entry,
					&prepared));
		if (!ret)
			ret = cfs_publish_indexed_update(s, prepared, &failure_stage);
		if (!ret) {
			s->commit.sequence++;
			cfs_indexed_update_dir_times(dir, now);
			inode_set_ctime_to_ts(inode, now);
			if (S_ISDIR(inode->i_mode))
				s->info.entries--;
		} else if (failure_stage) {
			cfs_checkpoint_failed(s, ret, failure_stage);
			mapping_set_error(dir->i_mapping, ret);
		}
	} else {
		ret = cfs_publish_name(s, &entry, SIZE_MAX, false);
	}
	if (!ret) {
		if (S_ISDIR(inode->i_mode)) {
			clear_nlink(inode);
			drop_nlink(dir);
		} else {
			drop_nlink(inode);
		}
	}
	up_write(&s->snapshot_lock);
	memalloc_nofs_restore(nofs);
	return ret;
}

static const struct inode_operations cfs_root_iops = {
	.listxattr = generic_listxattr,
	.create = cfs_create,
	.mkdir = cfs_mkdir,
	.rename = cfs_rename,
	.unlink = cfs_remove_name,
	.rmdir = cfs_remove_name,
	.setattr = cfs_dir_setattr,
	.lookup = cfs_lookup,
};

static int cfs_indexed_link(struct dentry *source, struct inode *dir, struct dentry *target)
{
	struct super_block *sb = dir->i_sb;
	struct cfs_sb *s = sb->s_fs_info;
	struct inode *inode = d_inode(source);
	struct cfs_entry entry = {
		.name = target->d_name.name,
		.len = target->d_name.len,
		.index = inode->i_ino - CFS_FIRST_INO,
	};
	struct timespec64 now;
	struct cfs_indexed_update *prepared;
	unsigned int nofs;
	u32 failure_stage = 0;
	int ret;

	if (entry.len > s->info.name_max)
		return -ENAMETOOLONG;
	nofs = memalloc_nofs_save();
	cfs_lock_checkpoint(s);
	now = current_time(dir);
	entry.ctime_ns = timespec64_to_ns(&now);
	if (s->remounting_ro || sb_rdonly(sb))
		ret = -EROFS;
	else if (s->commit.frozen)
		ret = -EIO;
	else
		ret = cfs_measure_indexed_prepare(s,
			cfs_prepare_indexed_name(sb, s->metadata, dir->i_ino, &entry, true,
					   inode_state_read_once(inode) & I_LINKABLE,
				NULL, 0, NULL, &prepared));
	if (!ret)
		ret = cfs_publish_indexed_update(s, prepared, &failure_stage);
	if (!ret) {
		s->commit.sequence++;
		cfs_indexed_update_dir_times(dir, now);
		inode_set_ctime_to_ts(inode, now);
		inc_nlink(inode);
		ihold(inode);
	} else if (failure_stage) {
		cfs_checkpoint_failed(s, ret, failure_stage);
		mapping_set_error(dir->i_mapping, ret);
	}
	up_write(&s->snapshot_lock);
	if (!ret)
		d_instantiate(target, inode);
	memalloc_nofs_restore(nofs);
	return ret;
}

static const struct inode_operations cfs_indexed_dir_iops = {
	.getattr = cfs_getattr,
	.setattr = cfs_indexed_setattr,
	.listxattr = cfs_indexed_listxattr,
	.lookup = cfs_lookup,
	.create = cfs_create,
	.mkdir = cfs_mkdir,
	.rename = cfs_rename,
	.unlink = cfs_remove_name,
	.rmdir = cfs_remove_name,
	.link = cfs_indexed_link,
	.symlink = cfs_indexed_symlink,
	.tmpfile = cfs_indexed_tmpfile,
#ifdef CONFIG_FS_POSIX_ACL
	.get_inode_acl = cfs_indexed_get_inode_acl,
	.set_acl = cfs_indexed_set_acl,
#endif
};

void cfs_account_discard(struct super_block *sb, u64 start, u64 length, bool failed)
{
	struct cfs_sb *s = sb->s_fs_info;

	atomic64_inc(&s->metrics[CFS_DISCARD_CALLS]);
	atomic64_add(ktime_get_ns() - start, &s->metrics[CFS_DISCARD_NS]);
	if (failed)
		atomic64_inc(&s->metrics[CFS_DISCARD_ERRORS]);
	else
		atomic64_add(length, &s->metrics[CFS_DISCARD_BYTES]);
}

static int cfs_trim(struct cfs_sb *s, struct fstrim_range *range)
{
	u64 cursor = range->start;
	u64 discarded = 0;
	int ret;

	for (;;) {
		u64 length = 0;
		u64 offset;

		if (fatal_signal_pending(current))
			return -EINTR;
		cfs_lock_checkpoint(s);
		ret = 0;
		if (s->commit.frozen || s->commit.degraded)
			ret = -EIO;
		else if (s->remounting_ro)
			ret = -EROFS;
		else if (s->commit.version == CFS_INDEXED_VERSION)
			length = cfs_find_indexed_trim_range(s->metadata, range->start, range->len,
							     range->minlen, cursor, &offset);
		else if (s->commit.version == CFS_PAGED_VERSION)
			length = cfs_find_paged_trim_range(s->metadata, range->start, range->len,
							   range->minlen, cursor, &offset);
		else
			length = cfs_find_trim_range(&s->commit, s->info.image_len,
						     range->start, range->len, range->minlen,
						     cursor, &offset);
		if (ret || !length) {
			up_write(&s->snapshot_lock);
			break;
		}

		/* Keep the selected range free until this submission completes. */
		length = min(length, CFS_DISCARD_BATCH_BYTES);
		WRITE_ONCE(s->private_checkpoint, true);
		up_write(&s->snapshot_lock);
		ret = cfs_discard_range(s->read.sb, offset, length, GFP_NOFS);
		down_write(&s->snapshot_lock);
		WRITE_ONCE(s->private_checkpoint, false);
		cfs_checkpoint_slot_released(s);
		up_write(&s->snapshot_lock);
		if (ret)
			break;
		discarded += length;
		cursor = offset + length;
		cond_resched();
	}
	range->len = discarded;
	return ret;
}

static long cfs_dir_ioctl(struct file *file, unsigned int cmd, unsigned long arg)
{
	struct super_block *sb = file_inode(file)->i_sb;
	struct cfs_sb *s = sb->s_fs_info;
	struct fstrim_range __user *user = (void __user *)arg;
	struct fstrim_range range;
	unsigned int nofs;
	int ret;

	if (cmd != FITRIM)
		return -ENOTTY;
	if (!capable(CAP_SYS_ADMIN))
		return -EPERM;
	if ((!s->v2 && s->commit.version != CFS_PAGED_VERSION &&
	     s->commit.version != CFS_INDEXED_VERSION) ||
	    !bdev_max_discard_sectors(sb->s_bdev))
		return -EOPNOTSUPP;
	if (copy_from_user(&range, user, sizeof(range)))
		return -EFAULT;
	if (range.start >= s->info.image_len || !range.len)
		return -EINVAL;
	range.minlen = max_t(u64, range.minlen,
			     max_t(u32, CFS_BLOCK, bdev_discard_granularity(sb->s_bdev)));
	ret = mnt_want_write_file(file);
	if (ret)
		return ret;

	nofs = memalloc_nofs_save();
	ret = cfs_trim(s, &range);
	memalloc_nofs_restore(nofs);
	mnt_drop_write_file(file);
	if (!ret && copy_to_user(user, &range, sizeof(range)))
		ret = -EFAULT;
	return ret;
}

static const struct file_operations cfs_root_fops = {
	.llseek = generic_file_llseek,
	.read = generic_read_dir,
	.iterate_shared = cfs_iterate,
	.fsync = cfs_rw_fsync,
	.unlocked_ioctl = cfs_dir_ioctl,
	.compat_ioctl = compat_ptr_ioctl,
};

/* Call under snapshot_lock so the availability and checkpoint state agree. */
static bool cfs_can_allocate(struct super_block *sb, const struct cfs_sb *s)
{
	return !sb_rdonly(sb) && !s->remounting_ro && !s->commit.frozen;
}

static int cfs_statfs(struct dentry *dentry, struct kstatfs *buf)
{
	struct cfs_sb *s = dentry->d_sb->s_fs_info;
	int ret = simple_statfs(dentry, buf);

	buf->f_bsize = CFS_BLOCK;
	down_read(&s->snapshot_lock);
	buf->f_blocks = s->info.image_len / CFS_BLOCK;
	buf->f_namelen = s->info.name_max;
	if (s->v2 || s->commit.version == CFS_PAGED_VERSION ||
	    s->commit.version == CFS_INDEXED_VERSION)
		buf->f_fsid = u64_to_fsid(get_unaligned_le64(s->commit.uuid) ^
					 get_unaligned_le64(s->commit.uuid + 8));
	buf->f_files = s->info.entries + 1;
	if (s->commit.version == CFS_INDEXED_VERSION) {
		buf->f_bfree = s->info.free_blocks;
		buf->f_bavail = cfs_can_allocate(dentry->d_sb, s) ? buf->f_bfree : 0;
	}
	if (s->commit.version == CFS_PAGED_VERSION) {
		buf->f_files = 2;
		buf->f_ffree = 1 - s->info.entries;
		buf->f_bfree = s->info.free_blocks;
		buf->f_bavail = cfs_can_allocate(dentry->d_sb, s) ? buf->f_bfree : 0;
	}
	if (s->v2 && !sb_rdonly(dentry->d_sb)) {
		if (s->commit.version >= 3) {
			int retired = cfs_retired_slots(s->commit.version, s->metadata, s->length, NULL);

			buf->f_files = s->info.file_slots + 1;
			if (retired < 0)
				ret = retired;
			else
				buf->f_ffree = s->info.file_slots - s->info.entries + retired;
		}
		buf->f_bfree = s->info.free_blocks;
		buf->f_bavail = cfs_can_allocate(dentry->d_sb, s) ? buf->f_bfree : 0;
	}
	up_read(&s->snapshot_lock);
	return ret;
}

static int cfs_show_options(struct seq_file *seq, struct dentry *root)
{
	struct cfs_sb *s = root->d_sb->s_fs_info;
	u32 seconds = READ_ONCE(s->cold_seconds);

	if (s->writeback)
		seq_puts(seq, ",writeback");
	if (READ_ONCE(s->last_touch))
		seq_printf(seq, ",recompress=%u", seconds);
	seq_printf(seq, ",read_workspaces=%u", s->read_workspaces);
	seq_printf(seq, ",max_folio_order=%u", s->max_folio_order);
	seq_puts(seq, READ_ONCE(s->pair_readahead) ? ",pair_readahead" : ",no_pair_readahead");
	if (s->verify_allocations)
		seq_puts(seq, ",verify_allocations");
	return 0;
}

static int cfs_freeze_fs(struct super_block *sb)
{
	struct cfs_sb *s = sb->s_fs_info;
	int ret;

	/* sync_fs has already drained accepted work before this freeze level. */
	down_read(&s->snapshot_lock);
	ret = s->private_checkpoint || s->pending || s->commit.frozen ? -EIO : 0;
	up_read(&s->snapshot_lock);
	return ret;
}

#define CFS_STATS_XATTR "system.compressfs.stats"

static bool cfs_list_stats(struct dentry *dentry)
{
	struct inode *inode = d_inode(dentry);

	return inode->i_ino == CFS_ROOT_INO || S_ISREG(inode->i_mode);
}

static bool cfs_list_io_stats(struct dentry *dentry)
{
	return d_inode(dentry)->i_ino == CFS_ROOT_INO;
}

static void cfs_report_capacity(struct seq_buf *report, struct inode *inode)
{
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	u64 device_bytes = bdev_nr_bytes(inode->i_sb->s_bdev);
	u64 growable = 0;
	bool paged = s->commit.version == CFS_PAGED_VERSION ||
		     s->commit.version == CFS_INDEXED_VERSION;

	if ((s->v2 || (paged && !s->commit.degraded)) &&
	    device_bytes > s->info.image_len && IS_ALIGNED(device_bytes, CFS_BLOCK))
		growable = device_bytes - s->info.image_len;
	seq_buf_printf(report,
		       "filesystem_bytes=%llu\nbacking_device_bytes=%llu\ngrowable_bytes=%llu\n",
		       s->info.image_len, device_bytes, growable);
}

static int cfs_get_stats(const struct xattr_handler *handler, struct dentry *dentry,
			 struct inode *inode, const char *name, void *buffer, size_t size)
{
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	bool root = inode->i_ino == CFS_ROOT_INO;
	size_t index = root ? SIZE_MAX : inode->i_ino - CFS_FIRST_INO;
	struct cfs_space_stats stats;
	char value[1536];
	struct seq_buf report;
	int ret;

	if (!root && !S_ISREG(inode->i_mode))
		return -ENODATA;
	seq_buf_init(&report, value, sizeof(value));
	if (s->commit.version == CFS_PAGED_VERSION || s->commit.version == CFS_INDEXED_VERSION) {
		u64 logical, allocated;
		struct cfs_indexed_report indexed;
		int roots;
		struct cfs_paged_space indexed_space;
		const struct cfs_paged_space *space = &s->paged_space;

		down_read(&s->snapshot_lock);
		if (s->commit.version == CFS_INDEXED_VERSION) {
			roots = cfs_indexed_totals(s->metadata, inode->i_ino, &logical,
						  &allocated, &indexed_space, &indexed);
			if (roots < 0) {
				up_read(&s->snapshot_lock);
				return roots;
			}
			space = &indexed_space;
		} else {
			roots = cfs_paged_totals(s->metadata, &logical, &allocated);
		}
		seq_buf_printf(&report,
			       "version=1\nformat=%u\nsequence=%llu\nlogical_bytes=%llu\nfrozen=%u\n"
			       "mount_id_hi=%llu\nmount_id_lo=%llu\n"
			       "volume_uuid_hi=%llu\nvolume_uuid_lo=%llu\n",
			       s->commit.version, s->commit.sequence, logical, s->commit.frozen,
			       s->mount_id[0], s->mount_id[1],
			       get_unaligned_be64(s->commit.uuid), get_unaligned_be64(s->commit.uuid + 8));
		if (s->verify_allocations) {
			allocated = space->payload.allocated;
			seq_buf_printf(&report,
				       "mapped_bytes=%llu\nstored_bytes=%llu\nraw_extents=%llu\nzstd_extents=%llu\n",
				       space->payload.mapped, space->payload.stored,
				       space->payload.raw, space->payload.zstd);
		}
		if (allocated != U64_MAX)
			seq_buf_printf(&report, "allocated_bytes=%llu\n", allocated);
		if (root) {
			cfs_report_capacity(&report, inode);
			if (s->commit.version == CFS_INDEXED_VERSION) {
				seq_buf_printf(&report, "inodes=%llu\norphan_inodes=%llu\n",
					       (u64)s->info.entries + 1, indexed.orphans.inodes);
				seq_buf_printf(&report, "indexed_extended=%u\n", indexed.extended_format);
				seq_buf_printf(&report, "checkpoint_fallback_error=%u\n",
					       (unsigned int)-s->indexed_fallback_error);
				if (s->verify_allocations)
					seq_buf_printf(&report, "orphan_allocated_bytes=%llu\n",
						       indexed.orphans.allocated_bytes);
				if (s->mounted_writable)
					seq_buf_printf(&report, "recompress_candidates=%llu\n",
						       indexed.recompress_candidates);
			}
			seq_buf_printf(&report,
				       "checkpoint_roots=%u\ncheckpoint_degraded=%u\n"
				       "checkpoint_error=%u\ncheckpoint_error_stage=%u\n",
				       roots, s->commit.degraded, (unsigned int)-s->checkpoint_error,
				       s->checkpoint_error_stage);
		} else {
			seq_buf_printf(&report,
				       "inode_number=%llu\ncheckpoint_roots=%u\ncheckpoint_degraded=%u\n",
				       (u64)inode->i_ino, roots, s->commit.degraded);
		}
		if (root && s->verify_allocations &&
		    (s->commit.version != CFS_INDEXED_VERSION || !s->commit.degraded)) {
			seq_buf_printf(&report,
				       "free_data_bytes=%llu\nallocatable_data_bytes=%llu\nfree_data_ranges=%llu\n"
				       "largest_free_data_range_bytes=%llu\nretained_only_bytes=%llu\n",
				       space->free_bytes,
				       cfs_can_allocate(inode->i_sb, s) ? space->free_bytes : 0,
				       space->free_ranges,
				       space->largest_free_range, space->retained_payload_bytes +
				       (s->commit.version == CFS_INDEXED_VERSION ?
					space->retained_metadata_bytes : 0));
			{
				const unsigned int slots = 2 * CFS_BLOCK;
				u64 metadata = s->info.image_len - slots - space->free_bytes -
					space->payload.allocated - space->retained_metadata_bytes -
					space->retained_payload_bytes;

				seq_buf_printf(&report,
					       "retained_metadata_bytes=%llu\nretained_payload_bytes=%llu\n"
					       "metadata_allocated_bytes=%llu\ncheckpoint_slot_bytes=%u\n",
					       space->retained_metadata_bytes,
					       space->retained_payload_bytes, metadata, slots);
			}
		}
		up_read(&s->snapshot_lock);
		goto copy_report;
	}
	if (root)
		mutex_lock(&s->space_stats_lock);
	down_read(&s->snapshot_lock);
	/* Cache committed totals only. Pending reservations and mount state
	 * can change without publishing a new checkpoint.
	 */
	if (root && s->space_stats_valid && s->space_stats_sequence == s->commit.sequence) {
		stats = s->space_stats;
		ret = 0;
	} else {
		ret = cfs_space_stats(&s->commit, s->metadata, s->length, s->info.image_len,
				      index, &stats);
		if (!ret && root) {
			s->space_stats = stats;
			s->space_stats_sequence = s->commit.sequence;
			s->space_stats_valid = true;
		}
	}
	if (!ret)
		seq_buf_printf(&report,
				"version=1\nformat=%u\nsequence=%llu\n"
				"logical_bytes=%llu\nmapped_bytes=%llu\n"
				"stored_bytes=%llu\nallocated_bytes=%llu\n"
				"raw_extents=%llu\nzstd_extents=%llu\n"
				"pending=%u\nfrozen=%u\n",
				s->v2 ? s->commit.version : 1, s->commit.sequence,
				stats.logical, stats.mapped, stats.stored, stats.allocated,
				stats.raw_extents, stats.zstd_extents,
				s->pending && (root || inode == s->pending_inode), s->commit.frozen);
	if (!ret && root)
		cfs_report_capacity(&report, inode);
	if (!ret && !root)
		seq_buf_printf(&report,
				 "inode_number=%llu\n", (u64)inode->i_ino);
	if (!ret && !root && s->v2)
		seq_buf_printf(&report, "checkpoint_roots=%u\ncheckpoint_degraded=%u\n",
			       s->commit.previous ? 2 : 1, s->commit.degraded);
	if (!ret)
		seq_buf_printf(&report, "mount_id_hi=%llu\nmount_id_lo=%llu\n",
				 s->mount_id[0], s->mount_id[1]);
	if (!ret && s->v2)
		seq_buf_printf(&report,
				 "volume_uuid_hi=%llu\nvolume_uuid_lo=%llu\n",
				 get_unaligned_be64(s->commit.uuid),
				 get_unaligned_be64(s->commit.uuid + 8));
	if (!ret && root && s->v2) {
		u64 available = s->info.free_blocks * CFS_BLOCK;
		u64 extents = stats.raw_extents + stats.zstd_extents;

		seq_buf_printf(&report,
				 "retained_only_bytes=%llu\npending_reserved_bytes=%llu\n"
				 "free_data_bytes=%llu\nallocatable_data_bytes=%llu\n"
				 "extent_limit=%zu\nfree_extent_slots=%llu\n"
				 "checkpoint_roots=%u\ncheckpoint_degraded=%u\n"
				 "checkpoint_error=%u\ncheckpoint_error_stage=%u\n",
				 stats.retained, stats.committed_free - min(stats.committed_free, available),
				 available, cfs_can_allocate(inode->i_sb, s) ? available : 0,
				 s->info.max_extents, s->info.max_extents - extents,
				 s->commit.previous ? 2 : 1, s->commit.degraded,
				 (unsigned int)-s->checkpoint_error, s->checkpoint_error_stage);
		if (!s->commit.degraded)
			seq_buf_printf(&report,
				       "free_data_ranges=%llu\nlargest_free_data_range_bytes=%llu\n",
				       stats.free_ranges, stats.largest_free_range);
	}
	up_read(&s->snapshot_lock);
	if (root)
		mutex_unlock(&s->space_stats_lock);
	if (ret)
		return ret;
copy_report:
	if (seq_buf_has_overflowed(&report))
		return -EOVERFLOW;
	ret = seq_buf_used(&report);
	if (!buffer)
		return ret;
	if (size < ret)
		return -ERANGE;
	memcpy(buffer, value, ret);
	return ret;
}

static const struct xattr_handler cfs_stats_xattr = {
	.name = CFS_STATS_XATTR,
	.list = cfs_list_stats,
	.get = cfs_get_stats,
};

static int cfs_get_io_stats(const struct xattr_handler *handler, struct dentry *dentry,
			    struct inode *inode, const char *name, void *buffer, size_t size)
{
	static const char * const keys[CFS_METRICS] = {
		[CFS_READ_WORKSPACE_INITS] = "read_workspace_inits",
		[CFS_READ_WORKSPACE_FALLBACKS] = "read_workspace_fallbacks",
		[CFS_READ_WINDOWS] = "read_windows",
		[CFS_READ_BYTES] = "read_bytes",
		[CFS_READ_NS] = "read_ns",
		[CFS_READ_ERRORS] = "read_errors",
		[CFS_READ_BUFFER_HITS] = "read_buffer_hits",
		[CFS_READ_BUFFER_MISSES] = "read_buffer_misses",
		[CFS_WRITE_WINDOWS] = "write_windows",
		[CFS_WRITE_BYTES] = "write_bytes",
		[CFS_WRITE_NS] = "write_ns",
		[CFS_WRITE_ERRORS] = "write_errors",
		[CFS_FLUSH_CALLS] = "flush_calls",
		[CFS_FLUSH_NS] = "flush_ns",
		[CFS_FLUSH_ERRORS] = "flush_errors",
		[CFS_PREFLUSH_NS] = "preflush_ns",
		[CFS_PREFLUSH_ERRORS] = "preflush_errors",
		[CFS_FINAL_FLUSH_NS] = "final_flush_ns",
		[CFS_FINAL_FLUSH_ERRORS] = "final_flush_errors",
		[CFS_FILE_PREPARE_CALLS] = "file_prepare_calls",
		[CFS_FILE_PREPARE_NS] = "file_prepare_ns",
		[CFS_WRITE_ALLOCATION_CALLS] = "write_allocation_calls",
		[CFS_WRITE_ALLOCATION_NS] = "write_allocation_ns",
		[CFS_INDEXED_WRITE_COMMITS] = "indexed_write_commits",
		[CFS_INDEXED_WRITE_COMMITTED_BYTES] = "indexed_write_committed_bytes",
		[CFS_INDEXED_VALIDATION_CALLS] = "indexed_validation_calls",
		[CFS_INDEXED_VALIDATION_NS] = "indexed_validation_ns",
		[CFS_INDEXED_RETAINED_MERGE_NS] = "indexed_retained_merge_ns",
		[CFS_INDEXED_RETAINED_DELTA_MERGES] = "indexed_retained_delta_merges",
		[CFS_INDEXED_DIRECTORY_PAGE_READS] = "indexed_directory_page_reads",
		[CFS_INDEXED_INODE_LEAF_REUSES] = "indexed_inode_leaf_reuses",
		[CFS_INDEXED_DIRECTORY_LEAF_REUSES] = "indexed_directory_leaf_reuses",
		[CFS_INDEXED_ATTRIBUTE_VALIDATION_PAGES] = "indexed_attribute_validation_pages",
		[CFS_INDEXED_ATTRIBUTE_CLAIM_REUSES] = "indexed_attribute_claim_reuses",
		[CFS_INDEXED_CLAIM_RESERVE_NS] = "indexed_claim_reserve_ns",
		[CFS_INDEXED_CLAIM_BUFFER_REUSES] = "indexed_claim_buffer_reuses",
		[CFS_INDEXED_CLAIM_STAGE_NS] = "indexed_claim_stage_ns",
		[CFS_INDEXED_SORT_COMPACT] = "indexed_sort_compact",
		[CFS_INDEXED_SORT_PACKED] = "indexed_sort_packed",
		[CFS_INDEXED_SORT_FALLBACK] = "indexed_sort_fallback",
		[CFS_CHECKPOINT_IO_CALLS] = "checkpoint_io_calls",
		[CFS_CHECKPOINT_IO_NS] = "checkpoint_io_ns",
		[CFS_WRITEBACK_STARTS] = "writeback_starts",
		[CFS_WRITEBACK_QUEUE_NS] = "writeback_queue_ns",
		[CFS_WRITEBACK_DRAINS] = "writeback_drains",
		[CFS_WRITEBACK_DRAIN_NS] = "writeback_drain_ns",
		[CFS_WRITEBACK_FSYNC_SKIPS] = "writeback_fsync_skips",
		[CFS_WRITEBACK_FSYNC_WAIT_NS] = "writeback_fsync_wait_ns",
		[CFS_CHECKPOINT_SLOT_WAITS] = "checkpoint_slot_waits",
		[CFS_CHECKPOINT_SLOT_WAIT_NS] = "checkpoint_slot_wait_ns",
		[CFS_CHECKPOINT_ADMISSION_WAITS] = "checkpoint_admission_waits",
		[CFS_CHECKPOINT_ADMISSION_WAIT_NS] = "checkpoint_admission_wait_ns",
		[CFS_CHECKPOINT_PUBLISHER_RETRIES] = "checkpoint_publisher_retries",
		[CFS_CHECKPOINT_PUBLISHER_SNAPSHOT_NS] = "checkpoint_publisher_snapshot_ns",
		[CFS_CHECKPOINT_PUBLISHER_SLOT_NS] = "checkpoint_publisher_slot_ns",
		[CFS_INDEXED_PREPARE_CALLS] = "indexed_prepare_calls",
		[CFS_INDEXED_PARALLEL_SCANS] = "indexed_parallel_scans",
		[CFS_INDEXED_PREPARE_NS] = "indexed_prepare_ns",
		[CFS_INDEXED_PREPARE_PAYLOAD_NS] = "indexed_prepare_payload_ns",
		[CFS_INDEXED_PREPARE_VALIDATION_NS] = "indexed_prepare_validation_ns",
		[CFS_INDEXED_PREPARE_READ_NS] = "indexed_prepare_read_ns",
		[CFS_INDEXED_PREPARE_WRITE_NS] = "indexed_prepare_write_ns",
		[CFS_INDEXED_PREPARE_NAMESPACE_PACK_NS] = "indexed_prepare_namespace_pack_ns",
		[CFS_INDEXED_PREPARE_INODE_WALK_NS] = "indexed_prepare_inode_walk_ns",
		[CFS_INDEXED_PREPARE_DIRECTORY_WALK_NS] = "indexed_prepare_directory_walk_ns",
		[CFS_INDEXED_PREPARE_LINK_CHECK_NS] = "indexed_prepare_link_check_ns",
		[CFS_INDEXED_PREPARE_CLAIM_SORT_NS] = "indexed_prepare_claim_sort_ns",
		[CFS_INDEXED_PREPARE_EXTENT_ACCOUNTING_NS] = "indexed_prepare_extent_accounting_ns",
		[CFS_INDEXED_PREPARE_NAMESPACE_EDIT_NS] = "indexed_prepare_namespace_edit_ns",
		[CFS_INDEXED_ATTR_WRITE_UNLOCKED_CALLS] = "indexed_attr_write_unlocked_calls",
		[CFS_INDEXED_ATTR_WRITE_UNLOCKED_NS] = "indexed_attr_write_unlocked_ns",
		[CFS_DISCARD_CALLS] = "discard_calls",
		[CFS_DISCARD_BYTES] = "discard_bytes",
		[CFS_DISCARD_NS] = "discard_ns",
		[CFS_DISCARD_ERRORS] = "discard_errors",
		[CFS_PAGED_RAW_DEFERRALS] = "paged_raw_deferrals",
		[CFS_PAGED_RAW_DEFERRED_BYTES] = "paged_raw_deferred_bytes",
		[CFS_INDEXED_RAW_DEFERRALS] = "indexed_raw_deferrals",
		[CFS_INDEXED_RAW_DEFERRED_BYTES] = "indexed_raw_deferred_bytes",
		[CFS_ENCODE_ATTEMPTS] = "encode_attempts",
		[CFS_ENCODE_INPUT_BYTES] = "encode_input_bytes",
		[CFS_ENCODE_NS] = "encode_ns",
		[CFS_ENCODE_SIMPLE_SUCCESSES] = "encode_simple_successes",
		[CFS_ENCODE_SIMPLE_NS] = "encode_simple_ns",
		[CFS_ENCODE_WORKSPACE_BYTES] = "encode_workspace_bytes",
		[CFS_ENCODE_WORKSPACE_ALLOCS] = "encode_workspace_allocs",
		[CFS_LEVEL10_COMMITS] = "level10_commits",
		[CFS_LEVEL19_COMMITS] = "level19_commits",
		[CFS_RECOMPRESS_RECLAIMS] = "recompress_reclaims",
		[CFS_RECOMPRESS_PICK_NS] = "recompress_pick_ns",
		[CFS_RECOMPRESS_PUBLISH_NS] = "recompress_publish_ns",
		[CFS_RECOMPRESS_SAVED_BYTES] = "recompress_saved_bytes",
		[CFS_RECOMPRESS_BUSY] = "recompress_busy",
		[CFS_RECOMPRESS_SCAN_YIELDS] = "recompress_scan_yields",
		[CFS_RECOMPRESS_FOREGROUND_DEFERRALS] = "recompress_foreground_deferrals",
		[CFS_RECOMPRESS_CPU_YIELDS] = "recompress_cpu_yields",
		[CFS_RECOMPRESS_BUDGET_YIELDS] = "recompress_budget_yields",
		[CFS_RECOMPRESS_BATCH_YIELDS] = "recompress_batch_yields",
		[CFS_RECOMPRESS_RUNS] = "recompress_runs",
		[CFS_RECOMPRESS_RUN_NS] = "recompress_run_ns",
		[CFS_RECOMPRESS_NO_SPACE] = "recompress_no_space",
		[CFS_RECOMPRESS_ERRORS] = "recompress_errors",
		[CFS_CHUNK_CACHE_HITS] = "chunk_cache_hits",
		[CFS_CHUNK_CACHE_MISSES] = "chunk_cache_misses",
		[CFS_PAYLOAD_CRC_CALLS] = "payload_crc_calls",
		[CFS_PAYLOAD_CRC_BYTES] = "payload_crc_bytes",
		[CFS_PAYLOAD_CRC_NS] = "payload_crc_ns",
		[CFS_PAYLOAD_CRC_ERRORS] = "payload_crc_errors",
		[CFS_DECODE_WORKSPACE_INITS] = "decode_workspace_inits",
		[CFS_DECODE_ATTEMPTS] = "decode_attempts",
		[CFS_DECODE_INPUT_BYTES] = "decode_input_bytes",
		[CFS_DECODE_NS] = "decode_ns",
		[CFS_DECODE_ERRORS] = "decode_errors",
		[CFS_DECODE_SIMPLE_SUCCESSES] = "decode_simple_successes",
		[CFS_DECODE_SIMPLE_NS] = "decode_simple_ns",
		[CFS_READAHEAD_LOCK_SKIPS] = "readahead_lock_skips",
		[CFS_READAHEAD_PAIRS] = "readahead_pairs",
		[CFS_READAHEAD_PAIR_BYTES] = "readahead_pair_bytes",
		[CFS_READAHEAD_PAIR_NS] = "readahead_pair_ns",
		[CFS_LARGE_READ_FOLIOS] = "large_read_folios",
		[CFS_READ_LOCK_CONTENTIONS] = "read_lock_contentions",
		[CFS_READ_LOCK_WAIT_NS] = "read_lock_wait_ns",
		[CFS_SNAPSHOT_READ_CONTENTIONS] = "snapshot_read_contentions",
		[CFS_SNAPSHOT_READ_WAIT_NS] = "snapshot_read_wait_ns",
	};
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	char header[224];
	size_t len;
	int ret = -ERANGE;

	if (inode->i_ino != CFS_ROOT_INO)
		return -ENODATA;
	down_read(&s->snapshot_lock);
	len = scnprintf(header, sizeof(header),
			"version=1\nmount_id_hi=%llu\nmount_id_lo=%llu\n"
			"sequence=%llu\ncheckpoint_slot_busy=%u\n"
			"read_workspaces=%u\nmax_folio_order=%u\nread_iter_bytes=%llu\n",
			s->mount_id[0], s->mount_id[1], s->commit.sequence,
			cfs_checkpoint_busy(s),
			s->read_workspaces, s->max_folio_order,
			(u64)percpu_counter_sum(&s->read_iter_bytes));
	if (buffer) {
		if (size < len)
			goto out;
		memcpy(buffer, header, len);
	}
	for (unsigned int i = 0; i < ARRAY_SIZE(keys); i++) {
		char line[64];
		size_t written = scnprintf(line, sizeof(line), "%s=%llu\n",
					   keys[i], (u64)atomic64_read(&s->metrics[i]));

		if (buffer) {
			if (written > size - len)
				goto out;
			memcpy((char *)buffer + len, line, written);
		}
		len += written;
	}
	ret = len;
out:
	up_read(&s->snapshot_lock);
	return ret;
}

static const struct xattr_handler cfs_io_stats_xattr = {
	.name = "system.compressfs.io_stats",
	.list = cfs_list_io_stats,
	.get = cfs_get_io_stats,
};

#ifdef CONFIG_FS_POSIX_ACL
static struct posix_acl *cfs_indexed_get_inode_acl(struct inode *inode, int type, bool rcu)
{
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	struct posix_acl *acl;
	void *value;
	int space, length;
	u8 namespace;

	if (rcu)
		return ERR_PTR(-ECHILD);
	if (type == ACL_TYPE_ACCESS)
		namespace = 2;
	else if (type == ACL_TYPE_DEFAULT)
		namespace = 3;
	else
		return ERR_PTR(-EINVAL);

	down_read(&s->snapshot_lock);
	space = cfs_indexed_xattr(inode->i_sb, s->metadata, inode->i_ino,
				  "", 0, namespace, NULL, 0);
	if (space == -ENODATA || space == -EOPNOTSUPP) {
		acl = NULL;
	} else if (space <= 0) {
		acl = ERR_PTR(space ? space : -EUCLEAN);
	} else {
		value = kvmalloc(space, GFP_NOFS);
		if (!value) {
			acl = ERR_PTR(-ENOMEM);
		} else {
			length = cfs_indexed_xattr(inode->i_sb, s->metadata, inode->i_ino,
						   "", 0, namespace, value, space);
			acl = length == space ? posix_acl_from_xattr(i_user_ns(inode), value, length) :
				ERR_PTR(length < 0 ? length : -EUCLEAN);
			kvfree(value);
		}
	}
	up_read(&s->snapshot_lock);
	return acl;
}

static int cfs_indexed_set_acl(struct mnt_idmap *idmap, struct dentry *dentry,
			       struct posix_acl *acl, int type)
{
	struct inode *inode = d_inode(dentry);
	struct super_block *sb = inode->i_sb;
	struct cfs_sb *s = sb->s_fs_info;
	struct timespec64 ctime = current_time(inode);
	struct cfs_indexed_update *prepared;
	umode_t mode = inode->i_mode;
	void *value = NULL;
	size_t size = 0;
	u64 ctime_ns;
	u32 failure_stage = 0;
	unsigned int nofs;
	int ret;

	if (type == ACL_TYPE_DEFAULT && !S_ISDIR(mode))
		return acl ? -EACCES : 0;
	if (type != ACL_TYPE_ACCESS && type != ACL_TYPE_DEFAULT)
		return -EINVAL;
	if (type == ACL_TYPE_ACCESS && acl) {
		ret = posix_acl_update_mode(idmap, inode, &mode, &acl);
		if (ret)
			return ret;
	}
	if (!cfs_indexed_timestamp_ns(ctime, &ctime_ns))
		return -EOVERFLOW;

	nofs = memalloc_nofs_save();
	if (acl) {
		value = cfs_serialize_acl(inode, acl, &size);
		if (IS_ERR(value)) {
			ret = PTR_ERR(value);
			goto restore_nofs;
		}
	}
	cfs_lock_checkpoint(s);
	if (s->remounting_ro || sb_rdonly(sb))
		ret = -EROFS;
	else if (s->commit.frozen)
		ret = -EIO;
	else
		ret = cfs_measure_indexed_prepare(s,
			cfs_prepare_indexed_acl(sb, s->metadata, inode->i_ino,
					     type == ACL_TYPE_DEFAULT, value, size, mode,
				(s64)ctime_ns, &prepared));
	if (!ret)
		ret = cfs_publish_indexed_update(s, prepared, &failure_stage);
	if (!ret) {
		s->commit.sequence++;
		WRITE_ONCE(inode->i_mode, mode);
		inode_set_ctime_to_ts(inode, ctime);
		set_cached_acl(inode, type, acl);
	} else if (failure_stage) {
		cfs_checkpoint_failed(s, ret, failure_stage);
		mapping_set_error(inode->i_mapping, ret);
	}
	up_write(&s->snapshot_lock);
	kfree(value);
restore_nofs:
	memalloc_nofs_restore(nofs);
	return ret;
}

#endif

static int cfs_get_indexed_xattr(const struct xattr_handler *handler, struct dentry *dentry,
			      struct inode *inode, const char *name, void *buffer, size_t size)
{
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	int ret;

	if (s->commit.version != CFS_INDEXED_VERSION)
		return -EOPNOTSUPP;
	down_read(&s->snapshot_lock);
	ret = cfs_indexed_xattr(inode->i_sb, s->metadata, inode->i_ino,
				    name, strlen(name), handler->flags, size ? buffer : NULL, size);
	up_read(&s->snapshot_lock);
	return ret;
}

static int cfs_set_indexed_xattr(const struct xattr_handler *handler, struct mnt_idmap *idmap,
			      struct dentry *dentry, struct inode *inode, const char *name,
			      const void *value, size_t size, int flags)
{
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	struct timespec64 ctime = current_time(inode);
	u64 ctime_ns;
	u32 failure_stage = 0;
	struct cfs_indexed_update *prepared;
	unsigned int nofs;
	int ret;

	if (s->commit.version != CFS_INDEXED_VERSION)
		return -EOPNOTSUPP;
	if ((flags & (XATTR_CREATE | XATTR_REPLACE)) == (XATTR_CREATE | XATTR_REPLACE))
		return -EINVAL;
	if (!cfs_indexed_timestamp_ns(ctime, &ctime_ns))
		return -EOVERFLOW;

	nofs = memalloc_nofs_save();
	cfs_lock_checkpoint(s);
	if (s->remounting_ro || sb_rdonly(inode->i_sb))
		ret = -EROFS;
	else if (s->commit.frozen)
		ret = -EIO;
	else
		ret = cfs_measure_indexed_prepare(s,
			cfs_prepare_indexed_xattr(inode->i_sb, s->metadata, inode->i_ino,
						    name, strlen(name), handler->flags, value, size,
						    flags & XATTR_CREATE, flags & XATTR_REPLACE,
				(s64)ctime_ns, &prepared));
	if (!ret)
		ret = cfs_publish_indexed_update(s, prepared, &failure_stage);
	if (!ret) {
		s->commit.sequence++;
		inode_set_ctime_to_ts(inode, ctime);
	} else if (failure_stage) {
		cfs_checkpoint_failed(s, ret, failure_stage);
		mapping_set_error(inode->i_mapping, ret);
	}
	up_write(&s->snapshot_lock);
	memalloc_nofs_restore(nofs);
	return ret;
}

/* Generic listing handles fixed accounting names. The index lists persistent names. */
static bool cfs_hide_indexed_handler(struct dentry *dentry)
{
	return false;
}

static const struct xattr_handler cfs_user_xattr = {
	.prefix = XATTR_USER_PREFIX,
	.list = cfs_hide_indexed_handler,
	.get = cfs_get_indexed_xattr,
	.set = cfs_set_indexed_xattr,
};

static const struct xattr_handler cfs_trusted_xattr = {
	.prefix = XATTR_TRUSTED_PREFIX,
	.flags = 1,
	.list = cfs_hide_indexed_handler,
	.get = cfs_get_indexed_xattr,
	.set = cfs_set_indexed_xattr,
};

static ssize_t cfs_indexed_listxattr(struct dentry *dentry, char *buffer, size_t size)
{
	struct inode *inode = d_inode(dentry);
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	ssize_t fixed = generic_listxattr(dentry, buffer, size);
	int ret;

	if (fixed < 0)
		return fixed;
	down_read(&s->snapshot_lock);
	ret = cfs_indexed_xattr(inode->i_sb, s->metadata, inode->i_ino,
				    NULL, 0, capable(CAP_SYS_ADMIN), buffer ? buffer + fixed : NULL,
				    buffer ? size - fixed : 0);
	up_read(&s->snapshot_lock);
	if (ret < 0)
		return ret;
	return fixed + ret > XATTR_LIST_MAX ? -E2BIG : fixed + ret;
}

static const struct xattr_handler * const cfs_xattrs[] = {
	&cfs_stats_xattr,
	&cfs_io_stats_xattr,
	&cfs_user_xattr,
	&cfs_trusted_xattr,
	NULL,
};

static const struct super_operations cfs_super_ops = {
	.statfs = cfs_statfs,
	.sync_fs = cfs_sync_fs,
	.freeze_fs = cfs_freeze_fs,
	.show_options = cfs_show_options,
	.evict_inode = cfs_evict_inode,
};

static int cfs_load_v1(struct super_block *sb, struct cfs_sb *s, u64 size, u64 *magic)
{
	u8 header[64];
	int ret;

	ret = cfs_read_bytes(sb, 0, header, sizeof(header));
	if (ret)
		return ret;
	memcpy(magic, header, sizeof(*magic));
	ret = cfs_header(header, sizeof(header), size, &s->length);
	if (ret)
		return ret;
	s->metadata = kvmalloc(s->length, GFP_KERNEL);
	if (!s->metadata)
		return -ENOMEM;
	ret = cfs_read_bytes(sb, 0, s->metadata, s->length);
	if (ret)
		return ret;
	return cfs_validate(s->metadata, s->length, size, &s->info);
}

static int cfs_init_read_state(struct cfs_sb *s, struct cfs_read_state *state)
{
	state->sb = s->read.sb;
	state->version = s->read.version;
	state->decoder = cfs_decoder_create();
	state->stored = (state->version == CFS_PAGED_VERSION ||
			 state->version == CFS_INDEXED_VERSION) ?
			vzalloc(s->info.max_stored) : vmalloc(s->info.max_stored);
	state->decoded = vmalloc(s->info.chunk_size);
	return state->decoder && state->stored && state->decoded ? 0 : -ENOMEM;
}

static void cfs_free_read_state(struct cfs_read_state *state)
{
	vfree(state->decoded);
	vfree(state->stored);
	cfs_decoder_destroy(state->decoder);
}

int cfs_fill_super(struct super_block *sb, struct fs_context *fc)
{
	const struct cfs_mount_options *opts = fc->fs_private;
	bool verify = opts->verify_allocations || !sb_rdonly(sb);
	struct cfs_sb *s;
	struct inode *root;
	u64 size = bdev_nr_bytes(sb->s_bdev);
	u64 magic = 0;
	int ret;

	pr_debug("compressfs mount (%s): fill_super begin, ro=%d bytes=%llu\n",
		 sb->s_id, !!sb_rdonly(sb), size);

	if (!sb_set_blocksize(sb, CFS_BLOCK) || size < CFS_BLOCK)
		return -EINVAL;
	s = kzalloc(sizeof(*s), GFP_KERNEL);
	if (!s)
		return -ENOMEM;
	ret = percpu_counter_init(&s->read_iter_bytes, 0, GFP_KERNEL);
	if (ret) {
		kfree(s);
		return ret;
	}
	sb->s_fs_info = s;
	mutex_init(&s->space_stats_lock);
	get_random_bytes(s->mount_id, sizeof(s->mount_id));
	for (unsigned int i = 0; i < CFS_METRICS; i++)
		atomic64_set(&s->metrics[i], 0);

	pr_debug("compressfs mount (%s): probing disk format\n", sb->s_id);
	ret = cfs_load_v1(sb, s, size, &magic);
	if (ret == -EUCLEAN || (ret == -EIO && sb_rdonly(sb))) {
		bool probe_io_error = ret == -EIO;

		kvfree(s->metadata);
		s->metadata = NULL;
		ret = cfs_reject_conflicting_formats(sb, size, sb_rdonly(sb), magic);
		if (ret)
			return ret;
		/* A damaged slot zero must not hide a valid slot one. */
		ret = cfs_load_v2(sb, size, sb_rdonly(sb), &s->metadata, &s->length,
				  &s->info, &s->commit);
		s->v2 = !ret;
		probe_io_error |= ret == -EIO;
		if ((ret == -EUCLEAN || (ret == -EIO && sb_rdonly(sb))) &&
		    size >= 3 * CFS_BLOCK) {
			ret = cfs_load_paged(sb, size, &s->metadata, &s->length, &s->info,
					     s->commit.uuid, &s->commit.sequence, &s->commit.degraded,
					     verify ? &s->paged_space : NULL,
					     !sb_rdonly(sb));
			if (!ret)
				s->commit.version = CFS_PAGED_VERSION;
		}
		probe_io_error |= ret == -EIO;
		if ((ret == -EUCLEAN || (ret == -EIO && sb_rdonly(sb))) &&
		    size >= 3 * CFS_BLOCK) {
			pr_debug("compressfs mount (%s): loading indexed checkpoints, verify=%d\n",
				 sb->s_id, verify);
			ret = cfs_load_indexed(sb, size, !sb_rdonly(sb), verify,
					       IS_ENABLED(CONFIG_FS_POSIX_ACL),
					       indexed_write_batch_chunks, &s->metadata, &s->length,
					       &s->info, s->commit.uuid, &s->commit.sequence,
					       &s->commit.degraded, &s->indexed_fallback_error,
					       &s->indexed_largest_free_range);
			pr_debug("compressfs mount (%s): indexed load returned %d\n", sb->s_id, ret);
			if (!ret) {
				s->commit.version = CFS_INDEXED_VERSION;
				s->indexed_packed = cfs_indexed_is_packed(s->metadata);
				if (cfs_indexed_has_attribute_index(s->metadata)) {
					verify = true;
					if (IS_ENABLED(CONFIG_FS_POSIX_ACL))
						sb->s_flags |= SB_POSIXACL;
				}
			}
		}
		if (ret == -EUCLEAN && probe_io_error)
			ret = -EIO;
	}
	pr_debug("compressfs mount (%s): format probe returned %d, version=%u sequence=%llu\n",
		 sb->s_id, ret, s->commit.version, s->commit.sequence);
	if (ret)
		return ret;

	if (opts->verify_allocations && s->commit.version != CFS_PAGED_VERSION &&
	    s->commit.version != CFS_INDEXED_VERSION)
		return -EOPNOTSUPP;
	s->verify_allocations = verify && (s->commit.version == CFS_PAGED_VERSION ||
					  s->commit.version == CFS_INDEXED_VERSION);
	if (!s->v2 && !sb_rdonly(sb)) {
		if (!s->verify_allocations)
			return -EROFS;
		if (s->commit.version == CFS_PAGED_VERSION)
			s->info.write_batch = s->info.chunk_size;
	}
	if (s->v2 || s->commit.version == CFS_PAGED_VERSION ||
	    s->commit.version == CFS_INDEXED_VERSION)
		super_set_uuid(sb, s->commit.uuid, sizeof(s->commit.uuid));
	if (opts && ((opts->writeback && (!s->v2 || sb_rdonly(sb))) ||
		     (opts->cold_seconds && sb_rdonly(sb))))
		return -EROFS;

	if (s->info.chunk_size < PAGE_SIZE || s->info.chunk_size % PAGE_SIZE)
		return -EINVAL;

	pr_debug("compressfs mount (%s): setting up read workspaces\n", sb->s_id);
	init_rwsem(&s->snapshot_lock);
	mutex_init(&s->checkpoint_admission);
	for (unsigned int i = 0; i < ARRAY_SIZE(s->indexed_encode); i++)
		mutex_init(&s->indexed_encode[i].lock);
	init_waitqueue_head(&s->checkpoint_wait);
	s->mounted_writable = !sb_rdonly(sb);
	atomic_set(&s->foreground, 0);
	s->read.sb = sb;
	s->read.version = s->commit.version;
	if (opts && opts->writeback) {
		INIT_DELAYED_WORK(&s->writeback_work, cfs_writeback_work);
		s->writeback = true;
	}
	if (s->mounted_writable) {
		ret = cfs_init_read_state(s, &s->read);
		if (ret)
			return ret;
	}
	s->read_workspaces = opts && opts->read_workspaces ? opts->read_workspaces :
			     CFS_READ_WORKSPACES_DEFAULT;
	s->max_folio_order = opts && opts->folio_order_set ? opts->max_folio_order :
							CFS_MAX_FOLIO_ORDER;
	s->pair_readahead = opts && opts->pair_readahead;
	s->parallel_reads = kcalloc(s->read_workspaces, sizeof(*s->parallel_reads), GFP_KERNEL);
	if (!s->parallel_reads)
		return -ENOMEM;
	for (unsigned int i = 0; i < s->read_workspaces; i++)
		mutex_init(&s->parallel_reads[i].lock);

	if (s->mounted_writable && (s->commit.version == CFS_PAGED_VERSION ||
				    s->commit.version == CFS_INDEXED_VERSION ||
				    (s->v2 && s->commit.version >= 3))) {
		unsigned int nofs = memalloc_nofs_save();

		pr_debug("compressfs mount (%s): starting orphan recovery\n", sb->s_id);
		down_write(&s->snapshot_lock);
		if (s->commit.version == CFS_PAGED_VERSION)
			ret = cfs_reap_paged_orphan(s);
		else if (s->commit.version == CFS_INDEXED_VERSION)
			ret = cfs_reap_indexed_orphans(s, true);
		else
			ret = cfs_reap_orphans(s, NULL, 0);
		up_write(&s->snapshot_lock);
		memalloc_nofs_restore(nofs);
		pr_debug("compressfs mount (%s): orphan recovery returned %d\n", sb->s_id, ret);
		if (ret && !(ret == -ENOSPC && s->commit.version == CFS_INDEXED_VERSION))
			return ret;
		if (s->commit.version != CFS_INDEXED_VERSION &&
		    s->info.file_slots > ARRAY_SIZE(s->orphan_ready))
			return -EUCLEAN;
		spin_lock_init(&s->orphan_lock);
		INIT_DELAYED_WORK(&s->orphan_work, cfs_orphan_work);
		s->orphan_initialized = true;
	}

	pr_debug("compressfs mount (%s): creating root inode\n", sb->s_id);
	sb->s_magic = CFS_MAGIC;
	sb->s_op = &cfs_super_ops;
	sb->s_xattr = cfs_xattrs;
	sb->s_maxbytes = s->commit.version >= 2 ? s->info.max_file_size : MAX_LFS_FILESIZE;
	sb->s_time_gran = 1;
	sb->s_flags |= SB_NOATIME;
	if (s->commit.version == CFS_INDEXED_VERSION) {
		struct cfs_entry entry;

		ret = cfs_indexed_entry(s->metadata, 0, 0, NULL, &entry);
		if (ret <= 0)
			return ret ? ret : -EUCLEAN;
		root = cfs_iget(sb, CFS_ROOT_INO, &entry);
	} else {
		root = cfs_iget(sb, CFS_ROOT_INO, NULL);
	}
	sb->s_root = d_make_root(root);
	if (!sb->s_root)
		return -ENOMEM;
	pr_debug("compressfs mount (%s): root ready, configuring recompression\n", sb->s_id);
	ret = cfs_start_recompress(s, opts ? opts->cold_seconds : 0);
	pr_debug("compressfs mount (%s): fill_super returned %d\n", sb->s_id, ret);
	if (!ret && s->indexed_fallback_error)
		pr_warn("compressfs (%s): mounted degraded indexed checkpoint sequence %llu, peer verification error %d\n",
			sb->s_id, s->commit.sequence, s->indexed_fallback_error);
	if (!ret && debug_heartbeat) {
		timer_setup(&s->debug_timer, cfs_debug_heartbeat, 0);
		mod_timer(&s->debug_timer, jiffies + HZ);
	}
	return ret;
}

/* Serialized by s_umount during reconfigure and teardown. */
static void cfs_suspend_recompress(struct cfs_sb *s)
{
	if (!s->recompress_wq || !s->cold_seconds || s->recompress_suspended)
		return;
	disable_delayed_work_sync(&s->recompress);
	s->recompress_suspended = true;
}

static void cfs_stop_recompress(struct cfs_sb *s)
{
	if (!s->recompress_wq)
		return;
	cfs_suspend_recompress(s);
	destroy_workqueue(s->recompress_wq);
	s->recompress_wq = NULL;
}

static void cfs_stop_orphans(struct cfs_sb *s)
{
	if (!s->orphan_initialized || s->orphan_stopped)
		return;
	disable_delayed_work_sync(&s->orphan_work);
	s->orphan_stopped = true;
}

struct cfs_sb *cfs_prepare_unmount(struct super_block *sb)
{
	struct cfs_sb *s = sb->s_fs_info;

	pr_debug("compressfs mount (%s): VFS requested teardown, root=%d\n",
		 sb->s_id, !!sb->s_root);

	if (s) {
		if (debug_heartbeat && s->debug_timer.function)
			timer_shutdown_sync(&s->debug_timer);
		cfs_stop_recompress(s);
		cfs_stop_orphans(s);
	}
	if (s && s->writeback) {
		cfs_drain_writeback(s);
		disable_delayed_work_sync(&s->writeback_work);
		if (s->pending) {
			pr_err("compressfs (%s): unmount discards pending writes after checkpoint error %d at stage %u\n",
			       sb->s_id, s->checkpoint_error, s->checkpoint_error_stage);
			cfs_drop_pending(s->pending);
			s->pending = NULL;
			iput(s->pending_inode);
			s->pending_inode = NULL;
		}
	}
	return s;
}

void cfs_release_mount(struct cfs_sb *s)
{
		percpu_counter_destroy(&s->read_iter_bytes);
		cfs_encoder_destroy(s->encoder);
		vfree(s->compress_output);
		cfs_free_read_state(&s->recompress_read);
		kvfree(s->attempts);
		kvfree(s->last_touch);
		if (s->parallel_reads) {
			for (unsigned int i = 0; i < s->read_workspaces; i++)
				cfs_free_read_state(&s->parallel_reads[i].state);
			kfree(s->parallel_reads);
		}
		for (unsigned int i = 0; i < ARRAY_SIZE(s->indexed_encode); i++)
			cfs_drop_indexed_encode_workspace(s->indexed_encode[i].workspace);
		cfs_free_read_state(&s->read);
		if (s->commit.version == CFS_PAGED_VERSION)
			cfs_drop_paged(s->metadata);
		else if (s->commit.version == CFS_INDEXED_VERSION)
			cfs_drop_indexed(s->metadata);
		else
			kvfree(s->metadata);
		kvfree(s->commit.previous);
		kvfree(s->commit.inactive);
		kvfree(s->commit.current_ranges.base);
		kvfree(s->commit.previous_ranges.base);
		kfree(s);
	}

int cfs_check_mounted_options(struct fs_context *fc)
{
	const struct cfs_mount_options *opts = fc->fs_private;
	struct cfs_sb *s;

	if (!opts)
		return 0;
	s = fc->root->d_sb->s_fs_info;
	pr_debug("compressfs mount (%s): VFS root acquired, checking options\n",
		 fc->root->d_sb->s_id);
	if ((opts->verify_allocations && !s->verify_allocations) ||
	    (opts->recompress_set && READ_ONCE(s->cold_seconds) != opts->cold_seconds) ||
	    (opts->writeback && !s->writeback) ||
	    (opts->read_workspaces && opts->read_workspaces != s->read_workspaces) ||
	    (opts->folio_order_set && opts->max_folio_order != s->max_folio_order) ||
	    (opts->pair_readahead_set && opts->pair_readahead != READ_ONCE(s->pair_readahead)))
		return -EBUSY;
	return 0;
}

enum cfs_parameter {
	Opt_verify_allocations,
	Opt_recompress,
	Opt_writeback,
	Opt_read_workspaces,
	Opt_max_folio_order,
	Opt_pair_readahead,
	Opt_no_pair_readahead,
};

static const struct fs_parameter_spec cfs_parameters[] = {
	fsparam_flag("verify_allocations", Opt_verify_allocations),
	fsparam_u32("recompress", Opt_recompress),
	fsparam_flag("writeback", Opt_writeback),
	fsparam_u32("read_workspaces", Opt_read_workspaces),
	fsparam_u32("max_folio_order", Opt_max_folio_order),
	fsparam_flag("pair_readahead", Opt_pair_readahead),
	fsparam_flag("no_pair_readahead", Opt_no_pair_readahead),
	{}
};

static int cfs_parse_param(struct fs_context *fc, struct fs_parameter *param)
{
	struct cfs_mount_options *opts = fc->fs_private;
	struct fs_parse_result result;
	int ret = fs_parse(fc, cfs_parameters, param, &result);

	if (ret < 0)
		return ret;
	if (ret == Opt_verify_allocations) {
		opts->verify_allocations = true;
		return 0;
	}
	if (ret == Opt_writeback) {
		opts->writeback = true;
		return 0;
	}
	if (ret == Opt_read_workspaces) {
		if (!is_power_of_2(result.uint_32) || result.uint_32 > CFS_READ_WORKSPACES_MAX)
			return -EINVAL;
		opts->read_workspaces = result.uint_32;
		return 0;
	}
	if (ret == Opt_max_folio_order) {
		if (result.uint_32 > CFS_MAX_FOLIO_ORDER)
			return -EINVAL;
		opts->max_folio_order = result.uint_32;
		opts->folio_order_set = true;
		return 0;
	}
	if (ret == Opt_pair_readahead || ret == Opt_no_pair_readahead) {
		opts->pair_readahead = ret == Opt_pair_readahead;
		opts->pair_readahead_set = true;
		return 0;
	}
	if (result.uint_32 > CFS_RECOMPRESS_MAX_DELAY)
		return -EINVAL;
	opts->cold_seconds = result.uint_32;
	opts->recompress_set = true;
	return 0;
}

static void cfs_free_context(struct fs_context *fc)
{
	kfree(fc->fs_private);
}

/* s_umount serializes policy changes and keeps the queue live. */
static void cfs_retune_recompress(struct cfs_sb *s, u32 seconds)
{
	bool was_paused = !s->cold_seconds;

	down_write(&s->snapshot_lock);
	WRITE_ONCE(s->cold_seconds, seconds);
	up_write(&s->snapshot_lock);

	if (!seconds)
		disable_delayed_work_sync(&s->recompress);
	else if (was_paused) {
		enable_delayed_work(&s->recompress);
		queue_delayed_work(s->recompress_wq, &s->recompress, HZ);
	}
}

static int cfs_resume_writable(struct super_block *sb, struct cfs_sb *s)
{
	int ret = 0;

	/* Only mounts that acquired a writable device and inode ops can resume. */
	if (!s->mounted_writable || !(sb->s_bdev_file->f_mode & FMODE_WRITE) ||
	    bdev_read_only(sb->s_bdev))
		return -EROFS;
	down_write(&s->snapshot_lock);
	if (s->commit.frozen || s->pending)
		ret = -EIO;
	else
		s->remounting_ro = false;
	up_write(&s->snapshot_lock);
	if (ret)
		return ret;

	/* The VFS clears SB_RDONLY after this hook returns. Workers can retry. */
	if (s->recompress_suspended) {
		s->recompress_suspended = false;
		enable_delayed_work(&s->recompress);
		queue_delayed_work(s->recompress_wq, &s->recompress, HZ);
	}
	if (s->orphan_stopped) {
		s->orphan_stopped = false;
		enable_delayed_work(&s->orphan_work);
		queue_delayed_work(system_freezable_wq, &s->orphan_work,
				   msecs_to_jiffies(CFS_ORPHAN_DELAY_MS));
	}
	return 0;
}

static int cfs_reconfigure(struct fs_context *fc)
{
	const struct cfs_mount_options *opts = fc->fs_private;
	struct super_block *sb = fc->root->d_sb;
	struct cfs_sb *s = sb->s_fs_info;
	bool change_ro = (fc->sb_flags_mask & SB_RDONLY) &&
			 !!(fc->sb_flags & SB_RDONLY) != sb_rdonly(sb);
	int ret = 0;

	if (opts && ((opts->verify_allocations && !s->verify_allocations) ||
		     (opts->writeback && !s->writeback) ||
		     (opts->read_workspaces && opts->read_workspaces != s->read_workspaces) ||
		     (opts->folio_order_set && opts->max_folio_order != s->max_folio_order)))
		return -EOPNOTSUPP;
	if (opts && opts->recompress_set && opts->cold_seconds != s->cold_seconds) {
		if (change_ro || sb_rdonly(sb))
			return -EOPNOTSUPP;
		if (!s->recompress_wq)
			ret = cfs_start_recompress(s, opts->cold_seconds);
		else
			cfs_retune_recompress(s, opts->cold_seconds);
	}

	if (change_ro && !(fc->sb_flags & SB_RDONLY)) {
		ret = cfs_resume_writable(sb, s);
	} else if (change_ro) {
		/* Also gate existing writers during an emergency forced remount. */
		down_write(&s->snapshot_lock);
		s->remounting_ro = true;
		up_write(&s->snapshot_lock);
		cfs_suspend_recompress(s);
		cfs_stop_orphans(s);
		/* An EIO here means the commit path is frozen until unmount. */
		ret = cfs_sync_fs(sb, 1);
	}
	if (!ret && opts && opts->pair_readahead_set)
		WRITE_ONCE(s->pair_readahead, opts->pair_readahead);
	return ret;
}

static const struct fs_context_operations cfs_context_ops = {
	.free = cfs_free_context,
	.parse_param = cfs_parse_param,
	.get_tree = cfs_get_tree,
	.reconfigure = cfs_reconfigure,
};

static int cfs_init_context(struct fs_context *fc)
{
	pr_debug("compressfs mount: initializing VFS context\n");
	fc->fs_private = kzalloc(sizeof(struct cfs_mount_options), GFP_KERNEL);
	if (!fc->fs_private)
		return -ENOMEM;
	fc->ops = &cfs_context_ops;
	return 0;
}

static struct file_system_type cfs_type = {
	.owner = THIS_MODULE,
	.name = "compressfs",
	.init_fs_context = cfs_init_context,
	.parameters = cfs_parameters,
	.kill_sb = cfs_kill_super,
	.fs_flags = FS_REQUIRES_DEV,
};

MODULE_ALIAS_FS("compressfs");

struct file_system_type *cfs_init_fs_type(void)
{
	cfs_ro_fops = generic_ro_fops;
	cfs_ro_fops.llseek = cfs_file_llseek;
	cfs_ro_fops.open = cfs_file_open;
	cfs_ro_fops.read_iter = cfs_file_read_iter;
	cfs_ro_fops.splice_read = cfs_file_splice_read;
	cfs_ro_fops.mmap_prepare = cfs_mmap_prepare;
	cfs_indexed_fops = cfs_ro_fops;
	cfs_indexed_fops.fsync = cfs_rw_fsync;
	cfs_indexed_fops.fallocate = cfs_fallocate;
	cfs_indexed_fops.write_iter = cfs_rw_write;
	cfs_indexed_fops.splice_write = iter_file_splice_write;
	return &cfs_type;
}
