// SPDX-License-Identifier: GPL-2.0-only

//! Buffered block I/O through the CompressFS VFS bridge.

use super::block_device::{BlockDevice, RawBlockDevice};
use core::{ffi::c_void, marker::PhantomData, ptr::NonNull};
use kernel::{block::SECTOR_SIZE, error::code::{EINVAL, EIO}, prelude::*};

unsafe extern "C" {
    fn cfs_read_bytes(sb: *mut c_void, offset: u64, dst: *mut u8, len: usize) -> i32;
    fn cfs_write_segments(sb: *mut c_void, segments: *const WriteSegment<'_>, count: usize) -> i32;
    fn cfs_backing_device(sb: *mut c_void) -> *mut RawBlockDevice;
    fn cfs_account_flush(sb: *mut c_void, started: u64, final_flush: bool, failed: bool);
    fn cfs_account_discard(sb: *mut c_void, started: u64, length: u64, failed: bool);
}

/// A borrowed CompressFS block device.
///
/// # Invariants
///
/// The superblock, filesystem-private state, and backing device remain live
/// for the lifetime of this value. The caller operates in a sleepable context.
pub(super) struct BlockIo<'a> {
    sb: NonNull<c_void>,
    _lifetime: PhantomData<&'a ()>,
}

impl<'a> BlockIo<'a> {
    /// Borrows the backing device of a mounted filesystem.
    ///
    /// # Safety
    ///
    /// `sb` must point to a live CompressFS superblock with initialized private
    /// state and a live backing device for all of `'a`. The caller must be
    /// allowed to sleep while using the returned value.
    pub(super) unsafe fn from_raw(sb: *mut c_void) -> Self {
        Self {
            // SAFETY: The caller guarantees that sb points to a live superblock.
            sb: unsafe { NonNull::new_unchecked(sb) },
            _lifetime: PhantomData,
        }
    }

    pub(super) fn read(&self, offset: u64, dst: &mut [u8]) -> Result {
        // SAFETY: The device is live by the type invariant. The C shim writes
        // at most dst.len() bytes synchronously and retains no pointer.
        kernel::error::to_result(unsafe {
            cfs_read_bytes(self.sb.as_ptr(), offset, dst.as_mut_ptr(), dst.len())
        })
    }

    pub(super) fn write(&self, offset: u64, src: &[u8]) -> Result {
        self.write_segments(core::slice::from_ref(&WriteSegment::new(offset, src)))
    }

    pub(super) fn write_segments(&self, segments: &[WriteSegment<'_>]) -> Result {
        // SAFETY: The device is live. Each descriptor borrows its data, and
        // the C shim completes the batch before returning without retaining it.
        kernel::error::to_result(unsafe {
            cfs_write_segments(self.sb.as_ptr(), segments.as_ptr(), segments.len())
        })
    }

    pub(super) fn flush(&self, final_flush: bool) -> Result {
        let started = super::monotonic::now_ns();
        let result = self.backing_device().map_or_else(
            || Err(EIO),
            |device| device.flush(),
        );
        // SAFETY: The superblock remains pinned for accounting.
        unsafe { cfs_account_flush(self.sb.as_ptr(), started, final_flush, result.is_err()) };
        result
    }

    /// # Safety
    ///
    /// The caller must hold a reservation excluding the aligned byte range
    /// from filesystem access and allocation until the discard completes.
    unsafe fn discard(&self, offset: u64, length: u64, gfp_mask: u32) -> Result {
        let sector_size = u64::from(SECTOR_SIZE);
        if !offset.is_multiple_of(sector_size) || !length.is_multiple_of(sector_size) {
            return Err(EINVAL);
        }
        let started = super::monotonic::now_ns();
        let result = self.backing_device().ok_or(EIO).and_then(|device| {
            // SAFETY: The caller reserves the aligned range. The VFS caller
            // supplies the allocation mask for this sleepable discard.
            unsafe { device.discard(offset / sector_size, length / sector_size, gfp_mask) }
        });
        // SAFETY: The superblock remains pinned for accounting.
        unsafe { cfs_account_discard(self.sb.as_ptr(), started, length, result.is_err()) };
        result
    }

    fn backing_device(&self) -> Option<BlockDevice<'_>> {
        // SAFETY: The superblock pins its backing device while self is borrowed.
        let device = NonNull::new(unsafe { cfs_backing_device(self.sb.as_ptr()) })?;
        // SAFETY: The returned borrow cannot outlive self, which pins the open device.
        Some(unsafe { BlockDevice::from_raw(device) })
    }
}

#[no_mangle]
unsafe extern "C" fn cfs_discard_range(sb: *mut c_void, offset: u64, length: u64, gfp_mask: u32) -> i32 {
    // SAFETY: FITRIM pins the device and reserves verified free blocks until return.
    let io = unsafe { BlockIo::from_raw(sb) };
    // SAFETY: FITRIM validates the range and uses GFP_NOFS in a sleepable context.
    unsafe { io.discard(offset, length, gfp_mask) }.map_or_else(|error| error.to_errno(), |()| 0)
}

/// A C write descriptor that cannot outlive its backing slice.
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct WriteSegment<'a> {
    offset: u64,
    src: *const u8,
    len: usize,
    _lifetime: PhantomData<&'a [u8]>,
}

impl<'a> WriteSegment<'a> {
    pub(super) fn new(offset: u64, bytes: &'a [u8]) -> Self {
        Self {
            offset,
            src: bytes.as_ptr(),
            len: bytes.len(),
            _lifetime: PhantomData,
        }
    }
}
