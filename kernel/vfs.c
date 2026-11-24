// SPDX-License-Identifier: GPL-2.0-only

#include <linux/blkdev.h>
#include <linux/buffer_head.h>
#include <linux/fs_context.h>
#include <linux/highmem.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/pagemap.h>
#include <linux/slab.h>
#include <linux/statfs.h>
#include <linux/vmalloc.h>
#include <linux/zstd.h>
#include "bridge.h"

#define CFS_BLOCK 4096
#define CFS_MAGIC 0x5a534643
#define CFS_ROOT_INO 1
#define CFS_FIRST_INO 2

struct cfs_sb {
	struct cfs_read_state read;
	struct mutex lock;
	u8 *metadata;
	size_t length;
	struct cfs_mount_info info;
	bool v2;
};

u8 *cfs_alloc_zeroed(size_t len)
{
	return kvzalloc(len, GFP_KERNEL);
}

void cfs_free(u8 *ptr)
{
	kvfree(ptr);
}

int cfs_read_bytes(struct super_block *sb, u64 offset, u8 *dst, size_t len)
{
	while (len) {
		size_t within = offset % CFS_BLOCK;
		size_t count = min(len, CFS_BLOCK - within);
		struct buffer_head *bh = sb_bread(sb, offset / CFS_BLOCK);

		if (!bh)
			return -EIO;
		memcpy(dst, bh->b_data + within, count);
		brelse(bh);
		dst += count;
		offset += count;
		len -= count;
	}
	return 0;
}

int cfs_decode(void *workspace, const u8 *src, size_t src_len, u8 *dst,
	       size_t dst_len, size_t max_window)
{
	zstd_frame_header frame;
	zstd_dctx *ctx;

	if (zstd_get_frame_header(&frame, src, src_len) ||
	    frame.frameType != ZSTD_frame || frame.dictID ||
	    frame.windowSize > max_window || frame.frameContentSize != dst_len ||
	    zstd_find_frame_compressed_size(src, src_len) != src_len)
		return -EIO;

	ctx = zstd_init_dctx(workspace, zstd_dctx_workspace_bound());
	if (!ctx)
		return -EIO;
	return zstd_decompress_dctx(ctx, dst, dst_len, src, src_len) == dst_len ? 0 : -EIO;
}

static int cfs_read_folio(struct file *file, struct folio *folio)
{
	struct inode *inode = folio->mapping->host;
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	const u8 *data;
	ssize_t len;

	mutex_lock(&s->lock);
	len = cfs_read_page(s->v2, &s->read, s->metadata, s->length,
			    inode->i_ino - CFS_FIRST_INO, folio_pos(folio),
			    folio_size(folio), &data);
	if (len >= 0) {
		if (len)
			memcpy_to_folio(folio, 0, data, len);
		folio_zero_segment(folio, len, folio_size(folio));
		folio_mark_uptodate(folio);
	}
	mutex_unlock(&s->lock);
	folio_unlock(folio);
	return len < 0 ? len : 0;
}

static const struct address_space_operations cfs_aops = {
	.read_folio = cfs_read_folio,
};

static const struct inode_operations cfs_root_iops;
static const struct file_operations cfs_root_fops;

static struct inode *cfs_iget(struct super_block *sb, unsigned long ino,
				  const struct cfs_entry *entry)
{
	struct cfs_sb *s = sb->s_fs_info;
	struct inode *inode = iget_locked(sb, ino);
	struct timespec64 epoch = {};

	if (!inode || !(inode_state_read_once(inode) & I_NEW))
		return inode;
	i_uid_write(inode, 0);
	i_gid_write(inode, 0);
	inode_set_atime_to_ts(inode, epoch);
	inode_set_mtime_to_ts(inode, epoch);
	inode_set_ctime_to_ts(inode, epoch);
	if (!entry || entry->directory) {
		inode->i_mode = S_IFDIR | 0555;
		set_nlink(inode, entry ? 2 : 2 + s->info.subdirs);
		inode->i_op = entry ? &simple_dir_inode_operations : &cfs_root_iops;
		inode->i_fop = entry ? &simple_dir_operations : &cfs_root_fops;
	} else {
		inode->i_mode = S_IFREG | 0444;
		i_size_write(inode, entry->size);
		inode_set_mtime_to_ts(inode, (struct timespec64) {
			.tv_sec = entry->mtime_ns / NSEC_PER_SEC,
			.tv_nsec = entry->mtime_ns % NSEC_PER_SEC,
		});
		inode->i_blocks = entry->blocks;
		inode->i_fop = &generic_ro_fops;
		inode->i_mapping->a_ops = &cfs_aops;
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

	ret = cfs_entry(s->v2, s->metadata, s->length, dentry->d_name.len,
			dentry->d_name.name, &entry);
	if (ret < 0)
		return ERR_PTR(ret);
	if (ret) {
		inode = cfs_iget(dir->i_sb, entry.index + CFS_FIRST_INO, &entry);
		if (!inode)
			return ERR_PTR(-ENOMEM);
	}
	d_add(dentry, inode);
	return NULL;
}

static int cfs_iterate(struct file *file, struct dir_context *ctx)
{
	struct cfs_sb *s = file_inode(file)->i_sb->s_fs_info;
	struct cfs_entry entry;
	int ret;

	if (!dir_emit_dots(file, ctx))
		return 0;
	while (true) {
		ret = cfs_entry(s->v2, s->metadata, s->length, ctx->pos - 2, NULL, &entry);
		if (ret <= 0)
			return ret;
		if (!dir_emit(ctx, entry.name, entry.len, entry.index + CFS_FIRST_INO,
			      entry.directory ? DT_DIR : DT_REG))
			return 0;
		ctx->pos++;
	}
}

static const struct inode_operations cfs_root_iops = {
	.lookup = cfs_lookup,
};

static const struct file_operations cfs_root_fops = {
	.llseek = generic_file_llseek,
	.read = generic_read_dir,
	.iterate_shared = cfs_iterate,
};

static int cfs_statfs(struct dentry *dentry, struct kstatfs *buf)
{
	struct cfs_sb *s = dentry->d_sb->s_fs_info;
	int ret = simple_statfs(dentry, buf);

	buf->f_bsize = CFS_BLOCK;
	buf->f_blocks = s->info.image_len / CFS_BLOCK;
	buf->f_files = s->info.entries + 1;
	buf->f_namelen = s->info.name_max;
	return ret;
}

static const struct super_operations cfs_super_ops = {
	.statfs = cfs_statfs,
};

static int cfs_load_v1(struct super_block *sb, struct cfs_sb *s, u64 size)
{
	u8 header[64];
	int ret;

	ret = cfs_read_bytes(sb, 0, header, sizeof(header));
	if (ret)
		return ret;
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

static int cfs_fill_super(struct super_block *sb, struct fs_context *fc)
{
	struct cfs_sb *s;
	struct inode *root;
	u64 size = bdev_nr_bytes(sb->s_bdev);
	int ret;

	if (!sb_set_blocksize(sb, CFS_BLOCK) || size < CFS_BLOCK)
		return -EINVAL;
	s = kzalloc(sizeof(*s), GFP_KERNEL);
	if (!s)
		return -ENOMEM;
	sb->s_fs_info = s;

	ret = cfs_load_v1(sb, s, size);
	if (ret == -EUCLEAN) {
		kvfree(s->metadata);
		s->metadata = NULL;
		/* A damaged slot zero must not hide a valid slot one. */
		ret = cfs_load_v2(sb, size, &s->metadata, &s->length, &s->info);
		s->v2 = true;
	}
	if (ret)
		return ret;

	if (s->info.chunk_size < PAGE_SIZE || s->info.chunk_size % PAGE_SIZE)
		return -EINVAL;

	mutex_init(&s->lock);
	s->read.sb = sb;
	s->read.workspace = vmalloc(zstd_dctx_workspace_bound());
	s->read.stored = vmalloc(s->info.max_stored);
	s->read.decoded = vmalloc(s->info.chunk_size);
	if (!s->read.workspace || !s->read.stored || !s->read.decoded)
		return -ENOMEM;

	sb->s_magic = CFS_MAGIC;
	sb->s_op = &cfs_super_ops;
	sb->s_maxbytes = MAX_LFS_FILESIZE;
	sb->s_time_gran = 1;
	root = cfs_iget(sb, CFS_ROOT_INO, NULL);
	sb->s_root = d_make_root(root);
	return sb->s_root ? 0 : -ENOMEM;
}

static void cfs_kill_super(struct super_block *sb)
{
	struct cfs_sb *s = sb->s_fs_info;

	kill_block_super(sb);
	if (s) {
		vfree(s->read.decoded);
		vfree(s->read.stored);
		vfree(s->read.workspace);
		kvfree(s->metadata);
		kfree(s);
	}
}

static int cfs_get_tree(struct fs_context *fc)
{
	if (!(fc->sb_flags & SB_RDONLY))
		return -EROFS;
	return get_tree_bdev(fc, cfs_fill_super);
}

static int cfs_reconfigure(struct fs_context *fc)
{
	return fc->sb_flags & SB_RDONLY ? 0 : -EROFS;
}

static const struct fs_context_operations cfs_context_ops = {
	.get_tree = cfs_get_tree,
	.reconfigure = cfs_reconfigure,
};

static int cfs_init_context(struct fs_context *fc)
{
	fc->ops = &cfs_context_ops;
	return 0;
}

static struct file_system_type cfs_type = {
	.owner = THIS_MODULE,
	.name = "compressfs",
	.init_fs_context = cfs_init_context,
	.kill_sb = cfs_kill_super,
	.fs_flags = FS_REQUIRES_DEV,
};

MODULE_ALIAS_FS("compressfs");

int cfs_register(void)
{
	return register_filesystem(&cfs_type);
}

void cfs_unregister(void)
{
	unregister_filesystem(&cfs_type);
}
