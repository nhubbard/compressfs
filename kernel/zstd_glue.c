// SPDX-License-Identifier: GPL-2.0-only

#include <linux/zstd.h>
#include "bridge.h"

/* Keep the by-value Zstd parameter layout on the kernel C side. */
size_t rust_helper_zstd_with_params(int level, size_t src_len,
				   size_t (*encode)(void *, const void *), void *data)
{
#if IS_REACHABLE(CONFIG_ZSTD_COMPRESS)
	zstd_parameters params = zstd_get_params(level, src_len);

	if (!encode)
		return zstd_cctx_workspace_bound(&params.cParams);
	params.fParams.contentSizeFlag = 1;
	return encode(data, &params);
#else
	return 0;
#endif
}
