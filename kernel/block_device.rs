// SPDX-License-Identifier: GPL-2.0-only

//! Borrowed access to the Linux block-device API.

use core::{marker::PhantomData, ptr::NonNull};
use kernel::prelude::*;

/// Opaque C `struct block_device`. Rust never constructs or dereferences it.
#[repr(C)]
pub(super) struct RawBlockDevice {
    _private: [u8; 0],
}

unsafe extern "C" {
    fn blkdev_issue_flush(device: *mut RawBlockDevice) -> i32;
    fn blkdev_issue_discard(
        device: *mut RawBlockDevice,
        sector: u64,
        sectors: u64,
        gfp_mask: u32,
    ) -> i32;
}

/// A borrowed, open block device.
///
/// # Invariants
///
/// The open device and its request queue remain valid throughout the borrow.
pub(super) struct BlockDevice<'a> {
    device: NonNull<RawBlockDevice>,
    _borrow: PhantomData<&'a RawBlockDevice>,
}

impl<'a> BlockDevice<'a> {
    /// Borrows an already open block device.
    ///
    /// # Safety
    ///
    /// The caller must keep the device open and valid for `'a`.
    pub(super) unsafe fn from_raw(device: NonNull<RawBlockDevice>) -> Self {
        Self {
            device,
            _borrow: PhantomData,
        }
    }

    /// Issues a device cache flush and waits for completion.
    ///
    /// This may sleep. Callers must submit any dirty filesystem buffers
    /// before flushing if those buffers must be made durable.
    pub(super) fn flush(&self) -> Result {
        // SAFETY: The device and request queue are live for this borrow.
        kernel::error::to_result(unsafe { blkdev_issue_flush(self.device.as_ptr()) })
    }

    /// Issues a discard and waits for completion. Sector units are 512 bytes.
    ///
    /// # Safety
    ///
    /// The range must fit in the device and meet its alignment requirements.
    /// The caller must own the range and prevent access or reuse until the
    /// discard completes. The allocation mask must be valid for this context,
    /// which must allow sleeping.
    pub(super) unsafe fn discard(&self, sector: u64, sectors: u64, gfp_mask: u32) -> Result {
        // SAFETY: The device is live, and the caller guarantees the range and context.
        kernel::error::to_result(unsafe {
            blkdev_issue_discard(self.device.as_ptr(), sector, sectors, gfp_mask)
        })
    }
}
