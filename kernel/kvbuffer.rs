// SPDX-License-Identifier: GPL-2.0-only

//! Owned, zero-initialized buffers that can be transferred to C for kvfree.

use core::{alloc::Layout, ffi::c_void, mem::ManuallyDrop, ptr::NonNull, slice};
use kernel::{
    alloc::{allocator::KVmalloc, flags::__GFP_ZERO, Allocator, Flags, NumaNode},
    error::code::ENOMEM,
    prelude::*,
};

unsafe extern "C" {
    fn kvfree(ptr: *const c_void);
}

/// Owns a zero-initialized kvmalloc allocation.
///
/// # Invariants
///
/// The pointer is the base of a unique allocation that kvfree can release.
/// Its first `len` bytes are initialized and `len` fits in a Rust slice.
pub(super) struct ZeroedBuffer {
    base: NonNull<u8>,
    len: usize,
}

impl ZeroedBuffer {
    pub(super) fn new(len: usize, alignment: usize, flags: Flags) -> Result<Self> {
        // Allocate at least one byte so even an empty buffer can transfer an
        // actual allocation to a C interface that expects to call kvfree.
        let layout = Layout::from_size_align(len.max(1), alignment).map_err(|_| ENOMEM)?;
        let base = KVmalloc::alloc(layout, flags | __GFP_ZERO, NumaNode::NO_NODE)?.cast();
        Ok(Self { base, len })
    }

    /// Takes ownership of a zero-initialized allocation from C.
    ///
    /// # Safety
    ///
    /// The pointer must be the unique base of an allocation accepted by
    /// kvfree, initialized for `len` bytes, with `len <= isize::MAX`.
    pub(super) unsafe fn from_raw_zeroed(base: NonNull<u8>, len: usize) -> Self {
        Self { base, len }
    }

    pub(super) fn as_slice(&self) -> &[u8] {
        // SAFETY: The allocation is live and initialized by the type invariant.
        unsafe { slice::from_raw_parts(self.base.as_ptr(), self.len) }
    }

    pub(super) fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: The invariant covers the allocation, and self is uniquely borrowed.
        unsafe { slice::from_raw_parts_mut(self.base.as_ptr(), self.len) }
    }

    /// Transfers ownership to the caller, which must free the base with kvfree.
    pub(super) fn into_raw_parts(self) -> (*mut u8, usize) {
        let buffer = ManuallyDrop::new(self);
        (buffer.base.as_ptr(), buffer.len)
    }

    /// Releases a previously transferred allocation, or accepts a null pointer.
    ///
    /// # Safety
    ///
    /// A non-null pointer must be the base of a uniquely owned allocation
    /// accepted by kvfree. No reference to the allocation may remain live.
    pub(super) unsafe fn free_raw(ptr: *mut u8) {
        // SAFETY: The caller guarantees kvfree ownership for non-null pointers.
        unsafe { kvfree(ptr.cast()) };
    }
}

impl Drop for ZeroedBuffer {
    fn drop(&mut self) {
        // SAFETY: This value exclusively owns the live allocation.
        unsafe { Self::free_raw(self.base.as_ptr()) };
    }
}
