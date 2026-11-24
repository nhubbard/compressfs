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
    #[cfg(CONFIG_XXHASH)]
    fn xxh64(input: *const core::ffi::c_void, len: usize, seed: u64) -> u64;
    fn cfs_zstd_decoder_capacity() -> usize;
    fn cfs_zstd_decode(
        workspace: *mut u8,
        workspace_len: usize,
        src: *const u8,
        src_len: usize,
        dst: *mut u8,
        dst_len: usize,
    ) -> i32;
    fn cfs_zstd_encoder_capacity(src_len: usize, level: u32) -> usize;
    fn cfs_zstd_encode(
        workspace: *mut u8,
        workspace_len: usize,
        src: *const u8,
        src_len: usize,
        dst: *mut u8,
        dst_len: usize,
        level: u32,
    ) -> usize;
}

pub(crate) struct Decoder {
    workspace: Option<Buffer>,
}

impl Decoder {
    fn new() -> Result<KBox<Self>> {
        KBox::new(Self { workspace: None }, GFP_KERNEL).map_err(Into::into)
    }

    pub(crate) fn initialized(&self) -> bool {
        self.workspace.is_some()
    }

    pub(crate) fn decode(&mut self, src: &[u8], dst: &mut [MaybeUninit<u8>]) -> Result {
        match zstd_frame::decode_simple(src, dst).ok_or(EIO)? {
            zstd_frame::SimpleDecode::Decoded { checksum: None } => return Ok(()),
            #[cfg(CONFIG_XXHASH)]
            zstd_frame::SimpleDecode::Decoded { checksum: Some(expected) } => {
                // SAFETY: Decoded means the entire output was initialized. The
                // kernel hash reads it synchronously and retains no pointer.
                let actual = unsafe { xxh64(dst.as_ptr().cast(), dst.len(), 0) } as u32;
                return if actual == expected { Ok(()) } else { Err(EIO) };
            }
            _ => {}
        }
        if self.workspace.is_none() {
            // SAFETY: The C query is a pure calculation and takes no arguments.
            let capacity = unsafe { cfs_zstd_decoder_capacity() };
            if capacity == 0 {
                return Err(EIO);
            }
            self.workspace = Some(Buffer::new_nofs(capacity)?);
        }
        let workspace = self.workspace.as_mut().ok_or(EIO)?;
        // SAFETY: Rust enforces disjoint live slices and an exclusive workspace
        // allocated to the size and alignment required by the kernel codec.
        // The C function returns success only after initializing all of dst.
        kernel::error::to_result(unsafe {
            cfs_zstd_decode(
                workspace.base.as_ptr(),
                workspace.len,
                src.as_ptr(),
                src.len(),
                dst.as_mut_ptr().cast(),
                dst.len(),
            )
        })
    }
}

#[derive(Default)]
pub(crate) struct Encoder {
    workspace: Option<Buffer>,
}

impl Encoder {
    pub(crate) fn workspace_bytes(&self) -> usize {
        self.workspace.as_ref().map_or(0, |buffer| buffer.len)
    }

    pub(crate) fn encode_chunk(&mut self, src: &[u8], dst: &mut [u8]) -> Result<usize> {
        // SAFETY: MaybeUninit<u8> has the same layout, and the encoder
        // either writes bytes or leaves the already initialized bytes intact.
        let dst = unsafe { slice::from_raw_parts_mut(dst.as_mut_ptr().cast(), dst.len()) };
        self.encode(src, dst, 10)
    }

    fn encode(&mut self, src: &[u8], dst: &mut [MaybeUninit<u8>], level: u32) -> Result<usize> {
        if src.is_empty() || src.len() > crate::format::CHUNK || !matches!(level, 10 | 19) {
            return Ok(0);
        }
        if let Some((frame, stored)) = zstd_frame::encode_rle(src) {
            let Some(output) = dst.get_mut(..stored) else {
                return Ok(0);
            };
            for (byte, literal) in output.iter_mut().zip(frame) {
                byte.write(literal);
            }
            return Ok(stored);
        }
        // SAFETY: The capacity query takes validated scalar parameters.
        let required = unsafe { cfs_zstd_encoder_capacity(src.len(), level) };
        if required == 0 {
            return Ok(0);
        }
        if self
            .workspace
            .as_ref()
            .is_none_or(|buffer| buffer.len < required)
        {
            self.workspace = Some(Buffer::new(required)?);
        }
        let workspace = self.workspace.as_mut().ok_or(EIO)?;
        // SAFETY: All buffers are live and disjoint. The exclusive workspace
        // meets the codec's size requirement for this input and level.
        let stored = unsafe {
            cfs_zstd_encode(
                workspace.base.as_ptr(),
                workspace.len,
                src.as_ptr(),
                src.len(),
                dst.as_mut_ptr().cast(),
                dst.len(),
                level,
            )
        };
        if stored == 0 || stored > dst.len() {
            return Ok(0);
        }
        // SAFETY: The codec initialized and bounds-checked the prefix above.
        let frame = unsafe { slice::from_raw_parts(dst.as_ptr().cast(), stored) };
        Ok(if zstd_frame::valid(frame, src.len()) {
            stored
        } else {
            0
        })
    }
}

#[no_mangle]
extern "C" fn cfs_decoder_create() -> *mut Decoder {
    Decoder::new().map_or(ptr::null_mut(), KBox::into_raw)
}

#[no_mangle]
unsafe extern "C" fn cfs_decoder_destroy(decoder: *mut Decoder) {
    if !decoder.is_null() {
        // SAFETY: C transfers sole ownership at teardown or before publishing
        // an incompletely initialized read workspace.
        unsafe { drop(KBox::from_raw(decoder)) };
    }
}

#[no_mangle]
extern "C" fn cfs_encoder_create() -> *mut Encoder {
    KBox::new(Encoder::default(), GFP_KERNEL).map_or(ptr::null_mut(), KBox::into_raw)
}

#[no_mangle]
unsafe extern "C" fn cfs_encoder_destroy(encoder: *mut Encoder) {
    if !encoder.is_null() {
        // SAFETY: C transfers ownership after stopping the recompression worker.
        unsafe { drop(KBox::from_raw(encoder)) };
    }
}

#[no_mangle]
unsafe extern "C" fn cfs_encode_frame(
    encoder: *mut Encoder,
    src: *const u8,
    src_len: usize,
    dst: *mut u8,
    dst_len: usize,
    level: u32,
    workspace_bytes: *mut usize,
) -> isize {
    // SAFETY: The single worker lends initialized input and exclusive output
    // scratch buffers for the duration of the call.
    let (encoder, src, dst) = unsafe {
        (
            &mut *encoder,
            slice::from_raw_parts(src, src_len),
            slice::from_raw_parts_mut(dst.cast::<MaybeUninit<u8>>(), dst_len),
        )
    };
    let result = encoder.encode(src, dst, level);
    // SAFETY: The worker lends a distinct output slot for the current capacity.
    unsafe { workspace_bytes.write(encoder.workspace_bytes()) };
    result.map_or_else(|e| e.to_errno() as isize, |n| n as isize)
}
