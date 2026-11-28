// SPDX-License-Identifier: GPL-2.0-only

//! Slice-based access to the in-kernel Zstd implementation.

use crate::{zstd_decode, zstd_frame, Buffer};
use core::{mem::MaybeUninit, ptr, slice};
use kernel::{
    alloc::{flags::GFP_KERNEL, KBox},
    error::code::EIO,
    prelude::*,
};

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

    /// Return whether the successful decode used the Rust block decoder.
    pub(crate) fn decode(&mut self, src: &[u8], dst: &mut [MaybeUninit<u8>]) -> Result<bool> {
        match zstd_frame::decode_simple(src, dst).ok_or(EIO)? {
            zstd_frame::SimpleDecode::Decoded { checksum: None } => return Ok(true),
            #[cfg(CONFIG_XXHASH)]
            zstd_frame::SimpleDecode::Decoded { checksum: Some(expected) } => {
                // SAFETY: Decoded means the entire output was initialized.
                let decoded = unsafe { slice::from_raw_parts(dst.as_ptr().cast(), dst.len()) };
                let actual = super::checksum::xxh64(decoded, 0) as u32;
                return if actual == expected { Ok(true) } else { Err(EIO) };
            }
            _ => {}
        }
        if self.workspace.is_none() {
            let capacity = zstd_decode::workspace_size();
            if capacity == 0 {
                return Err(EIO);
            }
            self.workspace = Some(Buffer::new_nofs(capacity)?);
        }
        let workspace = self.workspace.as_mut().ok_or(EIO)?;
        let expected = dst.len();
        let output = zstd_decode::decompress(workspace.bytes_mut(), src, dst).map_err(|_| EIO)?;
        if output.len() != expected {
            return Err(EIO);
        }
        Ok(false)
    }
}

#[derive(Default)]
pub(crate) struct Encoder {
    #[cfg(CONFIG_ZSTD_COMPRESS)]
    workspace: Option<super::zstd_encode::CompressionWorkspace>,
}

impl Encoder {
    pub(crate) fn workspace_bytes(&self) -> usize {
        #[cfg(CONFIG_ZSTD_COMPRESS)]
        return self.workspace.as_ref().map_or(0, |workspace| workspace.len());
        #[cfg(not(CONFIG_ZSTD_COMPRESS))]
        0
    }

    pub(crate) fn encode_chunk(&mut self, src: &[u8], dst: &mut [u8]) -> Result<(usize, bool)> {
        self.encode(src, dst, 10)
    }

    fn encode(&mut self, src: &[u8], dst: &mut [u8], level: u32) -> Result<(usize, bool)> {
        if src.is_empty() || src.len() > crate::format::CHUNK || !matches!(level, 10 | 19) {
            return Ok((0, false));
        }
        if let Some(stored) = zstd_frame::encode_simple(src, dst) {
            return Ok((stored, true));
        }
        #[cfg(not(CONFIG_ZSTD_COMPRESS))]
        return Ok((0, false));
        #[cfg(CONFIG_ZSTD_COMPRESS)]
        self.encode_with_kernel(src, dst, level as i32)
    }

    #[cfg(CONFIG_ZSTD_COMPRESS)]
    fn encode_with_kernel(&mut self, src: &[u8], dst: &mut [u8], level: i32) -> Result<(usize, bool)> {
        const MAX_WORKSPACE: usize = 32 * 1024 * 1024;

        let Some(plan) = super::zstd_encode::CompressionPlan::new(level, src.len()) else {
            return Ok((0, false));
        };
        let required = plan.workspace_size();
        if required > MAX_WORKSPACE {
            return Ok((0, false));
        }
        if self
            .workspace
            .as_ref()
            .is_none_or(|workspace| workspace.len() < required)
        {
            self.workspace = Some(super::zstd_encode::CompressionWorkspace::new(required)?);
        }
        let workspace = self.workspace.as_mut().ok_or(EIO)?;
        let stored = plan.compress(workspace, src, dst).unwrap_or(0);
        let Some(frame) = dst.get(..stored) else {
            return Ok((0, false));
        };
        let stored = if zstd_frame::valid(frame, src.len()) { stored } else { 0 };
        Ok((stored, false))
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
    simple: *mut bool,
) -> isize {
    // SAFETY: The single worker lends initialized input and zero-allocated,
    // exclusive output scratch buffers for the duration of the call.
    let (encoder, src, dst) = unsafe {
        (
            &mut *encoder,
            slice::from_raw_parts(src, src_len),
            slice::from_raw_parts_mut(dst, dst_len),
        )
    };
    let result = encoder.encode(src, dst, level);
    // SAFETY: The worker lends distinct output slots for both accounting values.
    unsafe {
        workspace_bytes.write(encoder.workspace_bytes());
        simple.write(matches!(&result, Ok((_, true))));
    }
    result.map_or_else(|e| e.to_errno() as isize, |(n, _)| n as isize)
}
