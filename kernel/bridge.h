/* SPDX-License-Identifier: GPL-2.0-only */
#ifndef COMPRESSFS_BRIDGE_H
#define COMPRESSFS_BRIDGE_H

#include <linux/types.h>

struct super_block;
struct block_device;
struct file_system_type;
struct fs_context;
struct cfs_sb;
struct cfs_prepared;
struct cfs_decoder;

bool cfs_indexed_can_parallel(void);
bool cfs_indexed_can_split_scan(void);
void cfs_indexed_parallel(struct super_block *sb, bool measure, void (*worker)(void *),
			  void *worker_context, void (*foreground)(void *),
			  void *foreground_context);

struct cfs_entry {
	const u8 *name;
	size_t len;
	u64 size;
	u64 blocks;
	u64 mtime_ns;
	u64 ctime_ns;
	u64 atime_ns;
	size_t index;
	bool directory;
	u16 mode;
	u32 uid;
	u32 gid;
	u16 parent;
	u32 subdirs;
	u32 links;
};

struct cfs_mount_info {
	u64 image_len;
	u64 free_blocks;
	u64 max_file_size;
	size_t max_extents;
	u32 entries;
	u32 file_slots;
	u32 subdirs;
	size_t max_stored;
	size_t chunk_size;
	size_t write_batch;
	size_t name_max;
};

int cfs_load_indexed(struct super_block *sb, u64 capacity, bool writable, bool verify, bool enforce_acl,
		     unsigned int write_batch_chunks, u8 **metadata, size_t *length, struct cfs_mount_info *info,
		     u8 *uuid, u64 *sequence, bool *degraded, int *fallback_error,
		     u64 *largest_free_range);
void cfs_drop_indexed(u8 *metadata);
int cfs_indexed_entry(const u8 *metadata, u64 parent, size_t selector,
		      const u8 *name, struct cfs_entry *out);
struct cfs_fiemap_extent {
	u64 logical;
	u64 physical;
	u64 length;
	bool encoded;
	bool last;
	bool delalloc;
};
struct fiemap_extent_info;
int cfs_emit_fiemap(struct fiemap_extent_info *info, const struct cfs_fiemap_extent *records, u32 count);
int cfs_fiemap_v1(const u8 *metadata, size_t metadata_len, u64 capacity, size_t index,
		  u64 start, u64 end, struct cfs_fiemap_extent *records, u32 limit, u32 *count);
int cfs_fiemap_fixed(u32 version, const u8 *metadata, size_t metadata_len,
		     const struct cfs_prepared *pending, size_t index,
		     u64 start, u64 end, struct cfs_fiemap_extent *records, u32 limit, u32 *count);
int cfs_fiemap_tree(struct super_block *sb, const u8 *metadata, bool indexed, u64 number,
			u64 start, u64 end, struct cfs_fiemap_extent *records,
			u32 limit, u32 *count);
s64 cfs_seek_indexed(struct super_block *sb, const u8 *metadata, u64 number,
		      u64 offset, bool data);
struct cfs_indexed_update;
struct cfs_indexed_attr_stage;
int cfs_prepare_set_indexed_attrs(struct super_block *sb, u8 *metadata, u64 number,
				  u16 mode, u32 uid, u32 gid, bool set_atime, bool set_mtime,
				  s64 atime_ns, s64 mtime_ns, s64 ctime_ns,
				  const u8 *acl, size_t acl_len,
				  struct cfs_indexed_update **prepared,
				  struct cfs_indexed_attr_stage **staged);
int cfs_write_staged_indexed_attrs(struct super_block *sb, const struct cfs_indexed_attr_stage *staged);
int cfs_finish_staged_indexed_attrs(struct super_block *sb, u8 *metadata,
				    struct cfs_indexed_attr_stage *staged, int write_status,
				    bool validate_changed_path,
				    struct cfs_indexed_update **prepared);
int cfs_indexed_next_inode(const u8 *metadata, u64 *number);
struct cfs_inherited_acls {
	const u8 *access;
	size_t access_len;
	const u8 *default_acl;
	size_t default_len;
};
int cfs_prepare_indexed_name(struct super_block *sb, u8 *metadata, u64 parent,
			     const struct cfs_entry *entry, bool link, bool linkable,
			     const char *target, size_t target_len,
			     const struct cfs_inherited_acls *inherited_acls,
			     struct cfs_indexed_update **prepared);
int cfs_prepare_indexed_rename(struct super_block *sb, u8 *metadata, u64 old_parent, u64 new_parent,
			       const struct cfs_entry *source, const struct cfs_entry *target,
			       bool exchange, struct cfs_indexed_update **prepared);
int cfs_prepare_indexed_remove(struct super_block *sb, u8 *metadata, u64 parent,
			       const struct cfs_entry *entry, struct cfs_indexed_update **prepared);
u64 cfs_indexed_previous_orphan(const u8 *metadata, u64 before);
int cfs_prepare_reap_indexed(struct super_block *sb, u8 *metadata, u64 number,
			     struct cfs_indexed_update **prepared);

struct cfs_range_index {
	u8 *base;
	size_t count;
};

struct cfs_commit_state {
	u8 uuid[16];
	u64 sequence;
	struct {
		u64 start;
		u64 free_blocks;
		u64 ranges;
		u64 largest;
	} allocation;
	u8 *previous;
	size_t previous_len;
	u8 *inactive;
	size_t inactive_len;
	bool frozen;
	bool degraded;
	u32 version;
	struct cfs_range_index current_ranges;
	struct cfs_range_index previous_ranges;
};

struct cfs_space_stats {
	u64 logical;
	u64 mapped;
	u64 stored;
	u64 allocated;
	u64 raw_extents;
	u64 zstd_extents;
	u64 retained;
	u64 committed_free;
	u64 free_ranges;
	u64 largest_free_range;
};

int cfs_space_stats(const struct cfs_commit_state *commit, const u8 *metadata,
		    size_t length, u64 capacity, size_t index, struct cfs_space_stats *out);

struct cfs_write_result {
	u64 size;
	u64 blocks;
	u64 free_blocks;
	u64 reserved_blocks;
	size_t accepted;
};

struct cfs_recompress_attempt {
	u64 id;
	u64 index;
	u32 chunk;
	u8 levels;
};

struct cfs_recompress_candidate {
	u64 id;
	u64 size;
	u64 index;
	u32 chunk;
	u32 visible;
	u32 stored;
	u32 level;
	u32 attempt_slot;
};

/* Matches the Rust ReadState and its cached Extent. */
struct cfs_prefetched_extent {
	u64 offset;
	u64 generation;
	u32 stored;
	u32 logical;
	u32 visible;
	u32 codec;
	u32 crc;
};

struct cfs_prefetch_hint {
	u64 inode;
	u64 sequence;
	u32 chunk;
	struct cfs_prefetched_extent extent;
};

struct cfs_read_state {
	struct super_block *sb;
	struct cfs_decoder *decoder;
	u8 *stored;
	u8 *decoded;
	u64 cached_offset;
	u64 cached_id;
	u32 version;
	struct cfs_prefetch_hint prefetched;
};

int cfs_prepare_reclaim(const struct cfs_commit_state *commit, u64 capacity,
			const u8 *metadata, size_t length, u64 available,
			struct cfs_prepared **output);
bool cfs_recompress_cold(struct super_block *sb, u64 index, u32 level);
int cfs_recompress_probe(struct super_block *sb, u64 index, u32 level);
int cfs_recompress_pick(struct cfs_read_state *state, const struct cfs_commit_state *commit,
			u64 capacity, const u8 *metadata, size_t length,
			struct cfs_recompress_attempt *attempts, size_t *cursor,
			struct cfs_recompress_candidate *candidate);
void cfs_recompress_retry(size_t count, struct cfs_recompress_attempt *attempts,
			  const struct cfs_recompress_candidate *candidate);
int cfs_prepare_recompress(struct super_block *sb, const struct cfs_commit_state *commit,
			   u64 capacity, const u8 *metadata, size_t length,
			   const struct cfs_recompress_candidate *candidate,
			   const u8 *encoded, size_t stored, struct cfs_prepared **output,
			   struct cfs_recompress_attempt *attempts);
struct file_system_type *cfs_init_fs_type(void);
int cfs_get_tree(struct fs_context *fc);
int cfs_fill_super(struct super_block *sb, struct fs_context *fc);
int cfs_check_mounted_options(struct fs_context *fc);
void cfs_kill_super(struct super_block *sb);
struct cfs_sb *cfs_prepare_unmount(struct super_block *sb);
void cfs_release_mount(struct cfs_sb *s);
u8 *cfs_alloc_zeroed_nofs(size_t len);
u64 cfs_find_trim_range(const struct cfs_commit_state *commit, u64 capacity,
			u64 start, u64 length, u64 minlen, u64 resume, u64 *offset);
/* The output is usable only on success. A failed read may initialize a prefix. */
bool cfs_indexed_ordered_slot(struct super_block *sb);
int cfs_write_ordered_slot(struct super_block *sb, u64 offset, const u8 *page);
int cfs_read_bytes(struct super_block *sb, u64 offset, u8 *dst, size_t len);
void cfs_account_chunk_cache(struct super_block *sb, bool hit);
/* Keep in sync with Rust IndexedLayoutPhase. */
enum cfs_indexed_layout_phase {
	CFS_LAYOUT_NAMESPACE_PACK,
	CFS_LAYOUT_INODE_WALK,
	CFS_LAYOUT_DIRECTORY_WALK,
	CFS_LAYOUT_LINK_CHECK,
	CFS_LAYOUT_CLAIM_SORT,
	CFS_LAYOUT_EXTENT_ACCOUNTING,
	CFS_LAYOUT_NAMESPACE_EDIT,
};
void cfs_account_indexed_layout_phase(struct super_block *sb, u64 start, u32 phase);
void cfs_account_indexed_namespace_pack(struct super_block *sb, u64 elapsed);
void cfs_account_indexed_prepare_payload(struct super_block *sb, u64 start);
void cfs_account_indexed_checkpoint(struct super_block *sb, u64 start, bool validation);
bool cfs_indexed_cache_namespace_leaves(void);
size_t cfs_indexed_claim_cache_bytes(void);
void cfs_account_indexed_leaf_reuse(struct super_block *sb, u64 inodes, u64 directories);
void cfs_account_indexed_directory_reads(struct super_block *sb, u64 pages);
void cfs_account_indexed_attribute_validation(struct super_block *sb, u64 pages, bool reused);
void cfs_account_indexed_claim_reuse(struct super_block *sb);
void cfs_account_indexed_claims(struct super_block *sb, u64 start, bool reserve);
void cfs_account_indexed_sort(struct super_block *sb, bool compact, bool packed);
void cfs_account_indexed_retained_merge(struct super_block *sb, u64 start, bool used_delta);
void cfs_account_write_allocation(struct super_block *sb, u64 start);
void cfs_account_payload_crc(struct super_block *sb, u64 start, size_t len, bool failed);
void cfs_account_decode(struct super_block *sb, u64 start, size_t len, bool failed, bool initialized,
			bool simple);
struct cfs_write_segment {
	u64 offset;
	const u8 *src;
	size_t len;
};
bool cfs_can_write_packed(struct super_block *sb);
int cfs_write_packed(struct super_block *sb, u64 offset, const u8 *src, size_t len,
		     const struct cfs_write_segment *metadata, size_t count);
int cfs_write_segments(struct super_block *sb, const struct cfs_write_segment *segments,
		       size_t count);
void cfs_account_paged_raw_deferral(struct super_block *sb, size_t bytes);
void cfs_account_indexed_raw_deferral(struct super_block *sb, size_t chunks, size_t bytes);
void cfs_account_encode(struct super_block *sb, size_t bytes, size_t old_workspace,
			size_t workspace, u64 start, bool simple);
struct block_device *cfs_backing_device(struct super_block *sb);
void cfs_account_flush(struct super_block *sb, u64 start, bool final, bool failed);
int cfs_discard_range(struct super_block *sb, u64 offset, u64 length, gfp_t gfp_mask);
void cfs_account_discard(struct super_block *sb, u64 start, u64 length, bool failed);
struct cfs_decoder *cfs_decoder_create(void);
void cfs_decoder_destroy(struct cfs_decoder *decoder);
struct cfs_encoder;
struct cfs_encoder *cfs_encoder_create(void);
void cfs_encoder_destroy(struct cfs_encoder *encoder);
ssize_t cfs_encode_frame(struct cfs_encoder *encoder, const u8 *src, size_t src_len,
			 u8 *dst, size_t dst_len, u32 level, size_t *workspace_bytes, bool *simple);
size_t rust_helper_zstd_with_params(int level, size_t src_len,
				   size_t (*encode)(void *, const void *), void *data);
int cfs_header(const u8 *bytes, size_t length, u64 device, size_t *metadata_len);
int cfs_validate(const u8 *bytes, size_t length, u64 device,
		 struct cfs_mount_info *info);
int cfs_reject_conflicting_formats(struct super_block *sb, u64 capacity, bool readonly, u64 magic);
int cfs_load_v2(struct super_block *sb, u64 device, bool readonly, u8 **metadata,
		size_t *length, struct cfs_mount_info *info,
		struct cfs_commit_state *commit);
struct cfs_paged_space {
	struct {
		u64 allocated;
		u64 mapped;
		u64 stored;
		u64 raw;
		u64 zstd;
	} payload;
	u64 free_bytes;
	u64 free_ranges;
	u64 largest_free_range;
	u64 retained_payload_bytes;
	u64 retained_metadata_bytes;
};
int cfs_load_paged(struct super_block *sb, u64 device, u8 **metadata,
		   size_t *length, struct cfs_mount_info *info, u8 *uuid, u64 *sequence,
		   bool *degraded, struct cfs_paged_space *verified_space, bool writable);
void cfs_drop_paged(u8 *state);
int cfs_prepare_reclaim_indexed(const u8 *state, struct cfs_indexed_update **prepared);
int cfs_recompress_pick_indexed(struct cfs_read_state *read, const u8 *state,
			       struct cfs_recompress_attempt *attempts, size_t count,
			       size_t *cursor, struct cfs_recompress_candidate *candidate);
int cfs_recompress_prepare_indexed(struct super_block *sb, u8 *state,
				  const struct cfs_recompress_candidate *candidate,
				  const u8 *encoded, size_t stored, u64 budget,
				  struct cfs_indexed_update **prepared);
int cfs_recompress_pick_paged(struct cfs_read_state *state, const u8 *metadata,
			      struct cfs_recompress_attempt *attempts, size_t attempt_count,
			      size_t *cursor, struct cfs_recompress_candidate *candidate);
int cfs_recompress_publish_paged(struct super_block *sb, u8 *metadata,
				 const struct cfs_recompress_candidate *candidate,
				 const u8 *encoded, size_t stored, u64 budget, struct cfs_paged_space *space,
				 u32 *failure_stage);
u64 cfs_find_indexed_trim_range(const u8 *state, u64 start, u64 length, u64 minlen,
				u64 resume, u64 *offset);
u64 cfs_find_paged_trim_range(const u8 *state, u64 start, u64 length, u64 minlen,
			     u64 resume, u64 *offset);
int cfs_overwrite_paged(struct cfs_read_state *read, u8 *state, u64 offset,
			const u8 *input, size_t length, u64 raw_budget,
			struct cfs_paged_space *verified_space, u32 *failure_stage);
struct cfs_indexed_encode_workspace;
struct cfs_encoded_indexed_write;
struct cfs_indexed_write_merge;
void cfs_unlock_indexed_read_snapshot(struct super_block *sb);
struct cfs_indexed_write_merge *cfs_read_indexed_write_merge(struct cfs_read_state *state,
		const u8 *metadata, u64 number, u64 offset, const u8 *input, size_t length);
struct cfs_encoded_indexed_write *cfs_encode_indexed_write(struct super_block *sb,
		const u8 *input, size_t length, u64 offset, bool sparse_chunk, bool packed,
		bool prepare_tail, struct cfs_indexed_write_merge *merge,
		struct cfs_indexed_encode_workspace **workspace);
void cfs_drop_indexed_encode_workspace(struct cfs_indexed_encode_workspace *workspace);
void cfs_drop_encoded_indexed_write(struct cfs_encoded_indexed_write *encoded);
struct cfs_encoded_indexed_write *cfs_join_encoded_indexed_write(
		struct cfs_encoded_indexed_write *head, struct cfs_encoded_indexed_write *tail);

int cfs_prepare_write_indexed(struct cfs_read_state *read, u8 *state, u64 number,
			      u64 offset, const u8 *input, size_t length, s64 now_ns, bool defer_raw,
			      bool validate_changed_path, const struct cfs_encoded_indexed_write *encoded,
			      u64 *logical, u64 *allocated, size_t *written,
			      struct cfs_indexed_update **prepared);
int cfs_publish_update_indexed(struct super_block *sb, struct cfs_indexed_update *prepared,
			      u32 *failure_stage);
void cfs_apply_update_indexed(struct super_block *sb, u8 *state, struct cfs_indexed_update *prepared,
			     u64 *free_blocks, u64 *retire_hint, u64 *largest_free_range, bool published);
int cfs_prepare_resize_indexed(struct cfs_read_state *read, u8 *state, u64 number,
			       u64 offset, u64 punch_end, s64 now_ns, u64 *allocated,
			       struct cfs_indexed_update **prepared);
int cfs_retire_paged_orphan(struct super_block *sb, u8 *metadata,
			   struct cfs_paged_space *verified_space, u32 *failure_stage);
int cfs_unlink_paged(struct super_block *sb, u8 *metadata,
		    struct cfs_paged_space *verified_space, u32 *failure_stage);
int cfs_reclaim_paged(struct super_block *sb, u8 *metadata,
		      struct cfs_paged_space *space, u32 *failure_stage);
int cfs_name_paged(struct super_block *sb, u8 *state, const u8 *name, size_t length, bool create,
		     struct cfs_paged_space *verified_space, u32 *failure_stage);
int cfs_truncate_paged(struct super_block *sb, u8 *state, u64 size,
		       struct cfs_paged_space *verified_space, u32 *failure_stage);
u32 cfs_paged_totals(const u8 *state, u64 *logical, u64 *allocated);
bool cfs_indexed_is_compressed(const u8 *state, u64 number);
struct cfs_indexed_orphans {
	u64 inodes;
	u64 allocated_bytes;
};

struct cfs_indexed_report {
	struct cfs_indexed_orphans orphans;
	u64 recompress_candidates;
	bool extended_format;
};

bool cfs_indexed_is_packed(const u8 *state);
bool cfs_indexed_has_attribute_index(const u8 *state);
int cfs_prepare_indexed_acl(struct super_block *sb, u8 *state, u64 inode, bool default_acl,
				const u8 *value, size_t size, u16 mode, s64 ctime_ns,
				struct cfs_indexed_update **prepared);
int cfs_prepare_indexed_xattr(struct super_block *sb, u8 *state, u64 inode,
				  const u8 *name, size_t name_len, bool trusted, const u8 *value, size_t size,
				  bool create, bool replace, s64 ctime_ns,
				  struct cfs_indexed_update **prepared);
int cfs_indexed_xattr(struct super_block *sb, const u8 *state, u64 inode,
			  const u8 *name, size_t name_len, u8 namespace, u8 *output, size_t capacity);
int cfs_indexed_totals(const u8 *state, u64 number, u64 *logical, u64 *allocated,
		       struct cfs_paged_space *space, struct cfs_indexed_report *report);
s64 cfs_seek_paged(struct super_block *sb, const u8 *state, u64 offset, bool data);
int cfs_retired_slots(u32 version, const u8 *metadata, size_t length, size_t *first);
int cfs_prepare_name(const struct cfs_commit_state *commit, u64 capacity,
		     const u8 *metadata, size_t length, const struct cfs_entry *entry,
		     size_t other, bool exchange, struct cfs_prepared **output);
int cfs_prepare_orphans(const struct cfs_commit_state *commit, u64 capacity,
			const u8 *metadata, size_t length, const u8 *ready,
			size_t count_ready, struct cfs_prepared **output);
int cfs_prepare_orphan_rotation(const struct cfs_commit_state *commit, u64 capacity,
				const u8 *metadata, size_t length, struct cfs_prepared **output);
int cfs_prepare_attrs(const struct cfs_commit_state *commit, u64 capacity,
		      const u8 *metadata, size_t length, const struct cfs_entry *entry,
		      struct cfs_prepared **output);
int cfs_prepare_file(struct cfs_read_state *state, const struct cfs_commit_state *commit,
		     u64 capacity, const u8 *metadata, size_t length, size_t index,
		    u64 offset, const u8 *input, size_t len, u64 hole_end, u64 mtime_ns,
		    struct cfs_write_result *output, struct cfs_prepared **pending);
int cfs_write_pending(struct super_block *sb, const struct cfs_commit_state *commit,
		      const struct cfs_prepared *pending, u32 *stage);
int cfs_apply_pending(struct cfs_commit_state *commit,
		      u8 **metadata, size_t *length, struct cfs_prepared *pending,
		      u64 *free_blocks);
void cfs_drop_pending(struct cfs_prepared *pending);
s64 cfs_seek_extent(u32 version, const u8 *metadata, size_t length,
		    const struct cfs_prepared *pending, size_t index, u64 offset, bool data);
ssize_t cfs_pending_span(const struct cfs_prepared *pending, size_t index,
			 u64 offset, size_t span_len, const u8 **out);
int cfs_entry(u32 version, const u8 *bytes, size_t length, size_t selector,
	      u16 parent, const u8 *name, bool with_inode_stats, struct cfs_entry *out);
ssize_t cfs_read_span(bool v2, struct cfs_read_state *state, const u8 *bytes,
		      size_t length, size_t index, u64 offset, size_t span_len,
		      bool *snapshot, const u8 **out);
size_t cfs_prefetch_pair(struct cfs_read_state *read, u32 version, const u8 *bytes, size_t length, size_t index,
			   u64 offset, u64 *physical, struct cfs_prefetch_hint *next);

#endif
