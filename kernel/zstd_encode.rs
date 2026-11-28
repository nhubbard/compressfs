// SPDX-License-Identifier: GPL-2.0-only

//! Slice-based access to the kernel's single-pass Zstd encoder.

use core::{ffi::c_void, ptr::NonNull};

#[repr(C)]
struct RawEncodeContext {
    _private: [u8; 0],
}

type EncodeFn = unsafe extern "C" fn(*mut c_void, *const c_void) -> usize;

unsafe extern "C" {
    fn rust_helper_zstd_with_params(
        level: i32,
        src_len: usize,
        encode: Option<EncodeFn>,
        data: *mut c_void,
    ) -> usize;
    fn zstd_init_cctx(workspace: *mut c_void, size: usize) -> *mut RawEncodeContext;
    fn zstd_min_clevel() -> i32;
    fn zstd_max_clevel() -> i32;
    fn zstd_compress_cctx(
        context: *mut RawEncodeContext,
        dst: *mut c_void,
        dst_capacity: usize,
        src: *const c_void,
        src_size: usize,
        parameters: *const c_void,
    ) -> usize;
    fn zstd_is_error(code: usize) -> u32;
}

pub(super) struct CompressionWorkspace {
    buffer: crate::Buffer,
    context: NonNull<RawEncodeContext>,
}

impl CompressionWorkspace {
    pub(super) fn new(size: usize) -> kernel::prelude::Result<Self> {
        let mut buffer = crate::Buffer::new(size)?;
        // SAFETY: Buffer owns aligned workspace and keeps its address stable.
        let context = NonNull::new(unsafe {
            zstd_init_cctx(buffer.bytes_mut().as_mut_ptr().cast(), size)
        }).ok_or(kernel::error::code::EIO)?;
        Ok(Self { buffer, context })
    }

    pub(super) fn len(&self) -> usize {
        self.buffer.bytes().len()
    }
}

/// Single-pass compression parameters for a fixed source length.
pub(super) struct CompressionPlan {
    level: i32,
    src_len: usize,
    workspace_size: usize,
}

impl CompressionPlan {
    pub(super) fn new(level: i32, src_len: usize) -> Option<Self> {
        // SAFETY: These queries take no pointers and require no initialized state.
        let levels = unsafe { zstd_min_clevel()..=zstd_max_clevel() };
        if !levels.contains(&level) {
            return None;
        }
        // SAFETY: With no callback the helper only computes the workspace size.
        let workspace_size = unsafe {
            rust_helper_zstd_with_params(level, src_len, None, core::ptr::null_mut())
        };
        (workspace_size != 0).then_some(Self {
            level,
            src_len,
            workspace_size,
        })
    }

    pub(super) fn workspace_size(&self) -> usize {
        self.workspace_size
    }
}

struct Encode<'a> {
    context: NonNull<RawEncodeContext>,
    src: &'a [u8],
    dst: &'a mut [u8],
}

unsafe extern "C" fn encode_with_params(data: *mut c_void, parameters: *const c_void) -> usize {
    // SAFETY: compress lends this exact state exclusively to the synchronous callback.
    let encode = unsafe { &mut *data.cast::<Encode<'_>>() };
    // SAFETY: The context and disjoint buffers remain live. The helper lends
    // initialized parameters matching the input size and requested level.
    unsafe {
        zstd_compress_cctx(
            encode.context.as_ptr(),
            encode.dst.as_mut_ptr().cast(),
            encode.dst.len(),
            encode.src.as_ptr().cast(),
            encode.src.len(),
            parameters,
        )
    }
}

impl CompressionPlan {
    /// Compresses a frame with its content size recorded and returns the output size.
    ///
    pub(super) fn compress(&self, workspace: &mut CompressionWorkspace, src: &[u8], dst: &mut [u8]) -> Option<usize> {
        if workspace.len() < self.workspace_size || src.len() != self.src_len {
            return None;
        }
        let mut encode = Encode { context: workspace.context, src, dst };
        // SAFETY: The helper calls encode_with_params synchronously with this state
        // and retains neither the callback nor the state pointer.
        let stored = unsafe {
            rust_helper_zstd_with_params(
                self.level,
                self.src_len,
                Some(encode_with_params),
                core::ptr::from_mut(&mut encode).cast(),
            )
        };
        // SAFETY: The error query accepts any scalar size or error code.
        (unsafe { zstd_is_error(stored) } == 0 && stored <= encode.dst.len()).then_some(stored)
    }
}
