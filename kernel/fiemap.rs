// SPDX-License-Identifier: GPL-2.0-only

//! Writing extent records to a Linux VFS FIEMAP request.

use core::{
    marker::PhantomData,
    ops::{BitOr, BitOrAssign},
};
use kernel::prelude::*;

#[repr(C)]
pub(super) struct RawExtentInfo {
    _private: [u8; 0],
}

unsafe extern "C" {
    fn fiemap_fill_next_extent(
        info: *mut RawExtentInfo,
        logical: u64,
        physical: u64,
        length: u64,
        flags: u32,
    ) -> i32;
}

/// Extent flags from the Linux FIEMAP UAPI.
#[derive(Clone, Copy)]
pub(super) struct ExtentFlags(u32);

impl ExtentFlags {
    pub(super) const LAST: Self = Self(0x0001);
    pub(super) const UNKNOWN: Self = Self(0x0002);
    pub(super) const DELALLOC: Self = Self(0x0004);
    pub(super) const ENCODED: Self = Self(0x0008);
    pub(super) const NOT_ALIGNED: Self = Self(0x0100);

    pub(super) const fn empty() -> Self {
        Self(0)
    }
}

impl BitOr for ExtentFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for ExtentFlags {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

pub(super) enum Emission {
    Continue,
    Complete,
}

/// An exclusive borrow of the VFS's FIEMAP result during a callback.
pub(super) struct ExtentWriter<'a> {
    info: *mut RawExtentInfo,
    _borrow: PhantomData<&'a mut RawExtentInfo>,
}

impl<'a> ExtentWriter<'a> {
    /// # Safety
    ///
    /// The prepared request must be live and exclusively accessible for 'a.
    /// The calling context must permit faulting user copies for this request.
    pub(super) unsafe fn from_raw(info: *mut RawExtentInfo) -> Self {
        Self {
            info,
            _borrow: PhantomData,
        }
    }

    /// Emits one extent. Completion means the result is full or the extent was last.
    pub(super) fn emit(
        &mut self,
        logical: u64,
        physical: u64,
        length: u64,
        flags: ExtentFlags,
    ) -> Result<Emission> {
        // SAFETY: The request is exclusively borrowed in its callback context.
        let status =
            unsafe { fiemap_fill_next_extent(self.info, logical, physical, length, flags.0) };
        kernel::error::to_result(status)?;
        Ok(if status == 0 {
            Emission::Continue
        } else {
            Emission::Complete
        })
    }
}
