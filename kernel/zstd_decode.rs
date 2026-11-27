// SPDX-License-Identifier: GPL-2.0-only

//! Slice-based access to the kernel's single-pass Zstd decoder.

use core::{ffi::c_void, mem::MaybeUninit, ptr::NonNull, slice};
use kernel::{error::code::{EINVAL, EIO}, prelude::*};

#[repr(C)]
struct RawDecodeContext {
    _private: [u8; 0],
}

unsafe extern "C" {
    fn zstd_dctx_workspace_bound() -> usize;
    fn zstd_init_dctx(workspace: *mut c_void, size: usize) -> *mut RawDecodeContext;
    fn zstd_decompress_dctx(
        context: *mut RawDecodeContext,
        dst: *mut c_void,
        dst_capacity: usize,
        src: *const c_void,
        src_size: usize,
    ) -> usize;
    fn zstd_is_error(code: usize) -> u32;
}

/// Returns the workspace size needed by the single-pass decoder.
pub(super) fn workspace_size() -> usize {
    // SAFETY: This kernel query takes no pointers and needs no initialized state.
    unsafe { zstd_dctx_workspace_bound() }
}

/// Decodes complete frames into `dst` and returns only the initialized prefix.
///
/// The workspace must be eight-byte aligned and at least `workspace_size()`
/// bytes long. The decoder context lives entirely within the workspace.
pub(super) fn decompress<'a>(
    workspace: &mut [u8],
    src: &[u8],
    dst: &'a mut [MaybeUninit<u8>],
) -> Result<&'a mut [u8]> {
    if workspace.as_ptr().align_offset(8) != 0 || workspace.len() < workspace_size() {
        return Err(EINVAL);
    }
    // SAFETY: The workspace meets the kernel size and alignment requirements
    // and remains exclusively borrowed until decoding completes.
    let context = NonNull::new(unsafe {
        zstd_init_dctx(workspace.as_mut_ptr().cast(), workspace.len())
    }).ok_or(EIO)?;
    // SAFETY: The context and disjoint slices remain live throughout this
    // synchronous call. The kernel writes at most dst_capacity bytes.
    let written = unsafe {
        zstd_decompress_dctx(
            context.as_ptr(),
            dst.as_mut_ptr().cast(),
            dst.len(),
            src.as_ptr().cast(),
            src.len(),
        )
    };
    // SAFETY: This query accepts any scalar size or error code.
    if unsafe { zstd_is_error(written) } != 0 || written > dst.len() {
        return Err(EIO);
    }
    // SAFETY: A successful decode initializes exactly the returned prefix.
    Ok(unsafe { slice::from_raw_parts_mut(dst.as_mut_ptr().cast(), written) })
}
