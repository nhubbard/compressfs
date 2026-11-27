// SPDX-License-Identifier: GPL-2.0-only

//! Slice-based access to kernel checksum routines.

use core::ffi::c_void;

mod bindings {
    use super::c_void;

    unsafe extern "C" {
        pub(super) fn crc32_le(seed: u32, data: *const c_void, len: usize) -> u32;
        #[cfg(CONFIG_XXHASH)]
        pub(super) fn xxh64(data: *const c_void, len: usize, seed: u64) -> u64;
    }
}

/// Updates a little-endian CRC32 without complementing the seed or result.
pub(super) fn crc32_le(seed: u32, data: &[u8]) -> u32 {
    // SAFETY: The kernel reads only the live slice and retains no pointer.
    unsafe { bindings::crc32_le(seed, data.as_ptr().cast(), data.len()) }
}

/// Computes XXH64 using the supplied seed.
#[cfg(CONFIG_XXHASH)]
pub(super) fn xxh64(data: &[u8], seed: u64) -> u64 {
    // SAFETY: The kernel reads only the live slice and retains no pointer.
    unsafe { bindings::xxh64(data.as_ptr().cast(), data.len(), seed) }
}
