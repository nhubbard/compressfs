// SPDX-License-Identifier: GPL-2.0-only

use std::{env, process::ExitCode};

fn main() -> ExitCode {
    match compressfs::make_image(env::args_os().skip(1)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("mkcompressfs: {e}");
            ExitCode::FAILURE
        }
    }
}
