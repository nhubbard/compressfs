// SPDX-License-Identifier: GPL-2.0-only

//! Slice-based access to the in-kernel Zstd implementation.

use crate::{zstd_frame, Buffer};
use core::{mem::MaybeUninit, ptr, slice};
use kernel::{
    alloc::{flags::GFP_KERNEL, KBox},
    error::code::EIO,
    prelude::*,
};

unsafe extern "C" {
    fn cfs_zstd_decoder_capacity() -> usize;
    fn cfs_zstd_decode(
        workspace: *mut u8,
        workspace_len: usize,
        src: *const u8,
        src_len: usize,
        dst: *mut u8,
        dst_len: usize,
    ) -> i32;
    fn cfs_zstd_encode(
        src: *const u8,
        src_len: usize,
        dst: *mut u8,
        dst_len: usize,
        level: u32,
    ) -> usize;
}

pub(crate) struct Decoder {
    workspace: Buffer,
}

impl Decoder {
    fn new() -> Result<KBox<Self>> {
        // SAFETY: The C query is a pure calculation and takes no arguments.
        let capacity = unsafe { cfs_zstd_decoder_capacity() };
        if capacity == 0 {
            return Err(EIO);
        }
        KBox::new(
            Self {
                workspace: Buffer::new(capacity)?,
            },
            GFP_KERNEL,
        )
        .map_err(Into::into)
    }

    pub(crate) fn decode(&mut self, src: &[u8], dst: &mut [MaybeUninit<u8>]) -> Result {
        if !zstd_frame::valid(src, dst.len()) {
            return Err(EIO);
        }
        // SAFETY: Rust enforces disjoint live slices and an exclusive workspace
        // allocated to the size and alignment required by the kernel codec.
        // The C function returns success only after initializing all of dst.
        kernel::error::to_result(unsafe {
            cfs_zstd_decode(
                self.workspace.base.as_ptr(),
                self.workspace.len,
                src.as_ptr(),
                src.len(),
                dst.as_mut_ptr().cast(),
                dst.len(),
            )
        })
    }
}

fn encode(src: &[u8], dst: &mut [MaybeUninit<u8>], level: u32) -> usize {
    if src.is_empty() || src.len() > crate::format::CHUNK || !matches!(level, 10 | 19) {
        return 0;
    }
    // SAFETY: Both slices are live and disjoint. C initializes the prefix it
    // reports, or returns zero on failure.
    let stored = unsafe {
        cfs_zstd_encode(
            src.as_ptr(),
            src.len(),
            dst.as_mut_ptr().cast(),
            dst.len(),
            level,
        )
    };
    if stored == 0 || stored > dst.len() {
        return 0;
    }
    // SAFETY: The codec initialized and bounds-checked the prefix above.
    let frame = unsafe { slice::from_raw_parts(dst.as_ptr().cast(), stored) };
    if zstd_frame::valid(frame, src.len()) {
        stored
    } else {
        0
    }
}

#[no_mangle]
extern "C" fn cfs_decoder_create() -> *mut Decoder {
    Decoder::new().map_or(ptr::null_mut(), KBox::into_raw)
}

#[no_mangle]
unsafe extern "C" fn cfs_decoder_destroy(decoder: *mut Decoder) {
    if !decoder.is_null() {
        // SAFETY: C transfers ownership after VFS and its workers have stopped.
        unsafe { drop(KBox::from_raw(decoder)) };
    }
}

#[no_mangle]
unsafe extern "C" fn cfs_encode_frame(
    src: *const u8,
    src_len: usize,
    dst: *mut u8,
    dst_len: usize,
    level: u32,
) -> usize {
    // SAFETY: The single worker lends initialized input and exclusive output
    // scratch buffers for the duration of the call.
    let (src, dst) = unsafe {
        (
            slice::from_raw_parts(src, src_len),
            slice::from_raw_parts_mut(dst.cast::<MaybeUninit<u8>>(), dst_len),
        )
    };
    encode(src, dst, level)
}
