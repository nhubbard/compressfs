// SPDX-License-Identifier: GPL-2.0-only

#include <linux/blkdev.h>
#include <linux/buffer_head.h>
#include <linux/fs_context.h>
#include <linux/highmem.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/pagemap.h>
#include <linux/slab.h>
#include <linux/sched/mm.h>
#include <linux/statfs.h>
#include <linux/uio.h>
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
	struct cfs_commit_state commit;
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

int cfs_write_blocks(struct super_block *sb, u64 offset, const u8 *src, size_t len)
{
	u64 capacity = bdev_nr_bytes(sb->s_bdev);

	if (offset % CFS_BLOCK || len % CFS_BLOCK ||
	    offset > capacity || len > capacity - offset)
		return -EINVAL;
	while (len) {
		struct buffer_head *bh = sb_getblk_gfp(sb, offset / CFS_BLOCK, GFP_NOFS);
		int ret;

		if (!bh)
			return -ENOMEM;
		lock_buffer(bh);
		clear_buffer_write_io_error(bh);
		memcpy(bh->b_data, src, CFS_BLOCK);
		set_buffer_uptodate(bh);
		mark_buffer_dirty(bh);
		unlock_buffer(bh);
		ret = sync_dirty_buffer(bh);
		if (!ret && (!buffer_uptodate(bh) || buffer_write_io_error(bh)))
			ret = -EIO;
		brelse(bh);
		if (ret)
			return ret;
		offset += CFS_BLOCK;
		src += CFS_BLOCK;
		len -= CFS_BLOCK;
	}
	return 0;
}

int cfs_flush(struct super_block *sb)
{
	return blkdev_issue_flush(sb->s_bdev);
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

static ssize_t cfs_rw_read(struct kiocb *iocb, struct iov_iter *to)
{
	struct inode *inode = file_inode(iocb->ki_filp);
	ssize_t ret;

	if (iocb->ki_flags & (IOCB_NOWAIT | IOCB_DIRECT))
		return -EOPNOTSUPP;
	inode_lock_shared(inode);
	ret = generic_file_read_iter(iocb, to);
	inode_unlock_shared(inode);
	return ret;
}

/* i_rwsem is held exclusively by write_iter or the VFS setattr path. */
static int cfs_update_inode(struct inode *inode, u64 offset, const u8 *input, size_t len)
{
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	struct cfs_write_result written;
	struct timespec64 stamp;
	unsigned int nofs;
	int ret;

	/*
	 * Shared RW reads hold i_rwsem. Writable mounts expose neither mmap
	 * nor page-cache splice. Invalidate before taking the mount lock used
	 * by read_folio.
	 */
	ret = invalidate_inode_pages2(inode->i_mapping);
	if (ret)
		return ret;

	stamp = current_time(inode);
	nofs = memalloc_nofs_save();
	mutex_lock(&s->lock);
	ret = cfs_update_file(&s->read, &s->commit, s->info.image_len,
			      &s->metadata, &s->length, inode->i_ino - CFS_FIRST_INO,
			      offset, input, len, timespec64_to_ns(&stamp), &written);
	if (!ret) {
		i_size_write(inode, written.size);
		inode->i_blocks = written.blocks;
		s->info.free_blocks = written.free_blocks;
		inode_set_mtime_to_ts(inode, stamp);
		inode_set_ctime_to_ts(inode, stamp);
	} else if (s->commit.frozen) {
		mapping_set_error(inode->i_mapping, ret);
	}
	mutex_unlock(&s->lock);
	memalloc_nofs_restore(nofs);
	return ret;
}

static int cfs_rw_setattr(struct mnt_idmap *idmap, struct dentry *dentry, struct iattr *attr)
{
	const unsigned int allowed = ATTR_SIZE | ATTR_CTIME | ATTR_MTIME | ATTR_FILE | ATTR_OPEN;
	struct inode *inode = d_inode(dentry);
	int ret;

	if (!(attr->ia_valid & ATTR_SIZE) || (attr->ia_valid & ~allowed))
		return -EOPNOTSUPP;
	ret = setattr_prepare(idmap, dentry, attr);
	if (ret)
		return ret;
	if (attr->ia_size == i_size_read(inode))
		return 0;
	return cfs_update_inode(inode, attr->ia_size, NULL, 0);
}

static const struct inode_operations cfs_rw_iops = {
	.setattr = cfs_rw_setattr,
};

static ssize_t cfs_rw_write(struct kiocb *iocb, struct iov_iter *from)
{
	struct inode *inode = file_inode(iocb->ki_filp);
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	size_t limit, copied;
	ssize_t ret;
	u8 *input;

	if (iocb->ki_flags & (IOCB_NOWAIT | IOCB_DIRECT))
		return -EOPNOTSUPP;
	inode_lock(inode);
	ret = generic_write_checks(iocb, from);
	if (ret <= 0)
		goto unlock;
	limit = min_t(size_t, ret, s->info.chunk_size - (iocb->ki_pos % s->info.chunk_size));
	input = kvmalloc(limit, GFP_NOFS);
	if (!input) {
		ret = -ENOMEM;
		goto unlock;
	}
	copied = copy_from_iter(input, limit, from);
	if (!copied) {
		ret = -EFAULT;
		goto free;
	}

	ret = cfs_update_inode(inode, iocb->ki_pos, input, copied);
	if (ret)
		goto revert;
	iocb->ki_pos += copied;
	ret = copied;
	goto free;

revert:
	iov_iter_revert(from, copied);
free:
	kvfree(input);
unlock:
	inode_unlock(inode);
	return ret;
}

static int cfs_rw_fsync(struct file *file, loff_t start, loff_t end, int datasync)
{
	struct inode *inode = file_inode(file);
	struct cfs_sb *s = inode->i_sb->s_fs_info;
	int ret;

	inode_lock_shared(inode);
	mutex_lock(&s->lock);
	ret = file_check_and_advance_wb_err(file);
	if (!ret && s->commit.frozen)
		ret = -EIO;
	mutex_unlock(&s->lock);
	inode_unlock_shared(inode);
	return ret;
}

static const struct file_operations cfs_rw_fops = {
	.llseek = generic_file_llseek,
	.read_iter = cfs_rw_read,
	.write_iter = cfs_rw_write,
	.fsync = cfs_rw_fsync,
};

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
		inode->i_mode = S_IFREG | (sb_rdonly(sb) ? 0444 : 0644);
		i_size_write(inode, entry->size);
		inode_set_mtime_to_ts(inode, (struct timespec64) {
			.tv_sec = entry->mtime_ns / NSEC_PER_SEC,
			.tv_nsec = entry->mtime_ns % NSEC_PER_SEC,
		});
		inode->i_blocks = entry->blocks;
		inode_set_ctime_to_ts(inode, inode_get_mtime(inode));
		inode->i_fop = sb_rdonly(sb) ? &generic_ro_fops : &cfs_rw_fops;
		if (!sb_rdonly(sb))
			inode->i_op = &cfs_rw_iops;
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

	mutex_lock(&s->lock);
	ret = cfs_entry(s->v2, s->metadata, s->length, dentry->d_name.len,
			dentry->d_name.name, &entry);
	if (ret > 0)
		inode = cfs_iget(dir->i_sb, entry.index + CFS_FIRST_INO, &entry);
	mutex_unlock(&s->lock);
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
	struct cfs_entry entry;
	u8 name[64];
	int ret;

	if (!dir_emit_dots(file, ctx))
		return 0;
	while (true) {
		mutex_lock(&s->lock);
		ret = cfs_entry(s->v2, s->metadata, s->length, ctx->pos - 2, NULL, &entry);
		if (ret > 0) {
			if (entry.len > sizeof(name))
				ret = -EUCLEAN;
			else
				memcpy(name, entry.name, entry.len);
		}
		mutex_unlock(&s->lock);
		if (ret <= 0)
			return ret;
		if (!dir_emit(ctx, name, entry.len, entry.index + CFS_FIRST_INO,
			      entry.directory ? DT_DIR : DT_REG))
			return 0;
		ctx->pos++;
	}
}

static int cfs_dir_setattr(struct mnt_idmap *idmap, struct dentry *dentry, struct iattr *attr)
{
	return -EOPNOTSUPP;
}

static const struct inode_operations cfs_root_iops = {
	.setattr = cfs_dir_setattr,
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
	if (!sb_rdonly(dentry->d_sb)) {
		mutex_lock(&s->lock);
		buf->f_bfree = s->info.free_blocks;
		buf->f_bavail = s->commit.frozen ? 0 : buf->f_bfree;
		mutex_unlock(&s->lock);
	}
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
		ret = cfs_load_v2(sb, size, &s->metadata, &s->length, &s->info, &s->commit);
		s->v2 = true;
	}
	if (ret)
		return ret;

	if (!s->v2 && !sb_rdonly(sb))
		return -EROFS;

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
	sb->s_maxbytes = s->v2 ? s->info.max_file_size : MAX_LFS_FILESIZE;
	sb->s_time_gran = 1;
	sb->s_flags |= SB_NOATIME;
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
		kvfree(s->commit.previous);
		kfree(s);
	}
}

static int cfs_get_tree(struct fs_context *fc)
{
	return get_tree_bdev(fc, cfs_fill_super);
}

static int cfs_reconfigure(struct fs_context *fc)
{
	return (fc->sb_flags ^ fc->root->d_sb->s_flags) & SB_RDONLY ? -EROFS : 0;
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
