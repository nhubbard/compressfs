// SPDX-License-Identifier: GPL-2.0-only

//! Access to the kernel's monotonic clock.

unsafe extern "C" {
    fn ktime_get() -> i64;
}

/// Reads the monotonic clock in nanoseconds, excluding time spent suspended.
pub(super) fn now_ns() -> u64 {
    // SAFETY: ktime_get takes no pointers and is available in this context.
    unsafe { ktime_get() as u64 }
}
