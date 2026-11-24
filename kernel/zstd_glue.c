// SPDX-License-Identifier: GPL-2.0-only

#include <linux/errno.h>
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

size_t cfs_zstd_encoder_capacity(size_t src_len, u32 level)
{
#if IS_REACHABLE(CONFIG_ZSTD_COMPRESS)
	zstd_parameters params = zstd_get_params(level, src_len);
	size_t bound = zstd_cctx_workspace_bound(&params.cParams);

	return bound <= CFS_COMPRESS_MAX_WORKSPACE ? bound : 0;
#else
	return 0;
#endif
}

size_t cfs_zstd_encode(void *workspace, size_t workspace_len, const u8 *src,
		       size_t src_len, u8 *dst, size_t dst_len, u32 level)
{
#if IS_REACHABLE(CONFIG_ZSTD_COMPRESS)
	zstd_parameters params = zstd_get_params(level, src_len);
	zstd_cctx *ctx = zstd_init_cctx(workspace, workspace_len);
	size_t stored;

	if (!ctx)
		return 0;
	params.fParams.contentSizeFlag = 1;
	stored = zstd_compress_cctx(ctx, dst, dst_len, src, src_len, &params);
	return zstd_is_error(stored) || stored > dst_len ? 0 : stored;
#else
	return 0;
#endif
}
