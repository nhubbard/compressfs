// SPDX-License-Identifier: GPL-2.0-only
use super::wire::corrupt;
use crate::format::CHUNK;
use std::{
    ffi::{c_int, c_uint, c_void},
    io,
};

#[link(name = "zstd")]
extern "C" {
    fn ZSTD_compress(
        dst: *mut c_void,
        cap: usize,
        src: *const c_void,
        len: usize,
        level: c_int,
    ) -> usize;
    fn ZSTD_decompress(dst: *mut c_void, cap: usize, src: *const c_void, len: usize) -> usize;
    fn ZSTD_getFrameContentSize(src: *const c_void, len: usize) -> u64;
    fn ZSTD_findFrameCompressedSize(src: *const c_void, len: usize) -> usize;
    fn ZSTD_getDictID_fromFrame(src: *const c_void, len: usize) -> c_uint;
}

pub fn encode(src: &[u8], level: i32) -> io::Result<Vec<u8>> {
    let mut result = vec![0u8; CHUNK + 1024];
    // SAFETY: Input and output are live, disjoint, and sized as specified.
    let size = unsafe {
        ZSTD_compress(
            result.as_mut_ptr().cast(),
            result.len(),
            src.as_ptr().cast(),
            src.len(),
            level,
        )
    };
    if size == 0 || size > result.len() {
        return Err(io::Error::other("Zstd encoding failed"));
    }
    result.truncate(size);
    Ok(result)
}

pub fn decode(src: &[u8], dst: &mut [u8]) -> io::Result<()> {
    if !src.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) || src.len() < 6 {
        return Err(corrupt("invalid Zstd frame"));
    }
    // A single-segment frame's window equals its declared content size.
    if src[4] & 0x20 == 0 {
        let descriptor = src[5];
        let base = 1u64 << (10 + (descriptor >> 3));
        if base + (base / 8) * u64::from(descriptor & 7) > CHUNK as u64 {
            return Err(corrupt("Zstd window exceeds the chunk size"));
        }
    }
    let input = src.as_ptr().cast();
    // SAFETY: The input is readable for the stated length and output is disjoint.
    if unsafe {
        ZSTD_getFrameContentSize(input, src.len()) != dst.len() as u64
            || ZSTD_findFrameCompressedSize(input, src.len()) != src.len()
            || ZSTD_getDictID_fromFrame(input, src.len()) != 0
            || ZSTD_decompress(dst.as_mut_ptr().cast(), dst.len(), input, src.len()) != dst.len()
    } {
        return Err(corrupt("Zstd frame failed validation or decoding"));
    }
    Ok(())
}
