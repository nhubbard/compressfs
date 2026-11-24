/* SPDX-License-Identifier: GPL-2.0-only */
#ifndef COMPRESSFS_BRIDGE_H
#define COMPRESSFS_BRIDGE_H

#include <linux/types.h>

struct super_block;

struct cfs_entry {
	const u8 *name;
	size_t len;
	u64 size;
	u64 blocks;
	u64 mtime_ns;
	size_t index;
	bool directory;
};

struct cfs_mount_info {
	u64 image_len;
	u64 free_blocks;
	u64 max_file_size;
	u32 entries;
	u32 subdirs;
	size_t max_stored;
	size_t chunk_size;
	size_t name_max;
};

struct cfs_commit_state {
	u8 uuid[16];
	u64 sequence;
	u8 *previous;
	size_t previous_len;
	bool frozen;
};

struct cfs_write_result {
	u64 size;
	u64 blocks;
	u64 free_blocks;
};

struct cfs_read_state {
	struct super_block *sb;
	void *workspace;
	u8 *stored;
	u8 *decoded;
	size_t cached;
};

int cfs_register(void);
void cfs_unregister(void);
u8 *cfs_alloc_zeroed(size_t len);
void cfs_free(u8 *ptr);
int cfs_read_bytes(struct super_block *sb, u64 offset, u8 *dst, size_t len);
int cfs_write_blocks(struct super_block *sb, u64 offset, const u8 *src, size_t len);
int cfs_flush(struct super_block *sb);
int cfs_decode(void *workspace, const u8 *src, size_t src_len, u8 *dst,
	       size_t dst_len, size_t max_window);
int cfs_header(const u8 *bytes, size_t length, u64 device, size_t *metadata_len);
int cfs_validate(const u8 *bytes, size_t length, u64 device,
		 struct cfs_mount_info *info);
int cfs_load_v2(struct super_block *sb, u64 device, u8 **metadata,
		size_t *length, struct cfs_mount_info *info,
		struct cfs_commit_state *commit);
int cfs_update_file(struct cfs_read_state *state, struct cfs_commit_state *commit,
		    u64 capacity, u8 **metadata, size_t *length, size_t index,
		    u64 offset, const u8 *input, size_t len, u64 mtime_ns,
		    struct cfs_write_result *output);
int cfs_entry(bool v2, const u8 *bytes, size_t length, size_t selector,
	      const u8 *name, struct cfs_entry *out);
ssize_t cfs_read_page(bool v2, struct cfs_read_state *state, const u8 *bytes,
		      size_t length, size_t index, u64 offset, size_t page_len,
		      const u8 **out);

#endif
