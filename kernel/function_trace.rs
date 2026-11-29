// SPDX-License-Identifier: GPL-2.0-only

use core::{
    ffi::{c_char, CStr},
    panic::Location,
};

unsafe extern "C" {
    fn cfs_payload_trace_begin(conversion: bool) -> bool;
    fn cfs_payload_trace_step(
        conversion: bool, line: u32, phase: *const c_char, step: *const c_char, value: u64,
    );
    fn cfs_payload_trace_caller(conversion: bool, file: *const u8, len: usize, line: u32);
}

pub(super) struct PayloadTrace {
    enabled: bool,
    conversion: bool,
}

impl PayloadTrace {
    #[inline]
    pub(super) fn begin(conversion: bool, follow_parent: bool) -> Self {
        // SAFETY: The sampler inspects only module state.
        let enabled = follow_parent || unsafe { cfs_payload_trace_begin(conversion) };
        Self { enabled, conversion }
    }

    pub(super) fn enabled(&self) -> bool {
        self.enabled
    }

    pub(super) fn caller(&self, caller: &Location<'_>) {
        if self.enabled {
            let file = caller.file().as_bytes();
            // SAFETY: The logger bounds its read to the length of the static filename.
            unsafe {
                cfs_payload_trace_caller(self.conversion, file.as_ptr(), file.len(), caller.line())
            };
        }
    }

    #[inline]
    pub(super) fn operation<T>(
        &self, line: u32, step: &'static CStr, input: u64, operation: impl FnOnce() -> (T, u64),
    ) -> T {
        self.record(line, c"before", step, input);
        let (result, output) = operation();
        self.record(line, c"after", step, output);
        result
    }

    #[inline]
    pub(super) fn field<T: Copy + Into<u64>>(&self, line: u32, step: &'static CStr, read: impl FnOnce() -> T) -> T {
        self.operation(line, step, 0, || {
            let value = read();
            (value, value.into())
        })
    }

    #[inline]
    pub(super) fn record(&self, line: u32, phase: &'static CStr, step: &'static CStr, value: u64) {
        if self.enabled {
            // SAFETY: The logger reads two static NUL-terminated labels.
            unsafe {
                cfs_payload_trace_step(self.conversion, line,
                    phase.as_ptr(), step.as_ptr(), value)
            };
        }
    }
}
