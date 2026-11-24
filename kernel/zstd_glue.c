// SPDX-License-Identifier: GPL-2.0-only

#include <linux/vmalloc.h>
#include <linux/zstd.h>
#include "bridge.h"

#define CFS_COMPRESS_MAX_WORKSPACE (32 * 1024 * 1024)

size_t cfs_zstd_decoder_capacity(void)
{
	return zstd_dctx_workspace_bound();
}

int cfs_zstd_decode(void *workspace, size_t workspace_len, const u8 *src,
		    size_t src_len, u8 *dst, size_t dst_len)
{
	zstd_dctx *ctx = zstd_init_dctx(workspace, workspace_len);

	if (!ctx)
		return -EIO;
	return zstd_decompress_dctx(ctx, dst, dst_len, src, src_len) == dst_len ? 0 : -EIO;
}

size_t cfs_zstd_encode(const u8 *src, size_t src_len, u8 *dst, size_t dst_len, u32 level)
{
#if IS_REACHABLE(CONFIG_ZSTD_COMPRESS)
	zstd_parameters params = zstd_get_params(level, src_len);
	size_t bound = zstd_cctx_workspace_bound(&params.cParams);
	size_t stored = 0;
	void *workspace;
	zstd_cctx *ctx;

	if (!bound || bound > CFS_COMPRESS_MAX_WORKSPACE)
		return 0;
	workspace = vmalloc(bound);
	if (!workspace)
		return 0;
	params.fParams.contentSizeFlag = 1;
	ctx = zstd_init_cctx(workspace, bound);
	if (ctx) {
		stored = zstd_compress_cctx(ctx, dst, dst_len, src, src_len, &params);
		if (zstd_is_error(stored) || stored > dst_len)
			stored = 0;
	}
	vfree(workspace);
	return stored;
#else
	return 0;
#endif
}
