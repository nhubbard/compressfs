// SPDX-License-Identifier: GPL-2.0-only

use std::{
    env,
    ffi::{c_char, c_void, CString},
    io::{self, Write},
    os::unix::ffi::OsStrExt,
    process::ExitCode,
};

const USAGE: &str = "Usage: cfsstat MOUNT-ROOT-OR-FILE";

extern "C" {
    fn getxattr(path: *const c_char, name: *const c_char, value: *mut c_void, size: usize)
        -> isize;
}

fn run() -> io::Result<()> {
    let mut args = env::args_os().skip(1);
    let path = args
        .next()
        .filter(|_| args.next().is_none())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, USAGE))?;
    if path == "--help" {
        println!("{USAGE}");
        return Ok(());
    }

    let path = CString::new(path.as_os_str().as_bytes())?;
    let name = c"system.compressfs.stats";
    let mut value = [0u8; 512];
    // SAFETY: Both input strings are NUL-terminated and live for the call.
    // The output points to a writable buffer exactly size bytes long.
    let len = unsafe {
        getxattr(
            path.as_ptr(),
            name.as_ptr(),
            value.as_mut_ptr().cast(),
            value.len(),
        )
    };
    if len < 0 {
        return Err(io::Error::last_os_error());
    }
    let report = value
        .get(..len as usize)
        .filter(|report| report.starts_with(b"version=1\n"))
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "unsupported statistics version")
        })?;
    io::stdout().lock().write_all(report)
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("cfsstat: {error}");
            ExitCode::FAILURE
        }
    }
}
