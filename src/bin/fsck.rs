// SPDX-License-Identifier: GPL-2.0-only

use std::{env, io::ErrorKind, process::ExitCode};

fn main() -> ExitCode {
    match compressfs::check_image(env::args_os().skip(1)) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("fsck.compressfs: {e}");
            ExitCode::from(match e.kind() {
                ErrorKind::InvalidData | ErrorKind::UnexpectedEof => 4,
                ErrorKind::InvalidInput => 16,
                _ => 8,
            })
        }
    }
}
