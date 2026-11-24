// SPDX-License-Identifier: GPL-2.0-only

use std::{
    env,
    fs::File,
    io::{self, Read},
    path::Path,
    process::ExitCode,
};

const USAGE: &str = "Usage: mkfs.compressfs --force DEVICE";

fn run() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args.as_slice() == ["--help"] {
        println!("{USAGE}");
        return Ok(());
    }
    let [force, device] = args.as_slice() else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE));
    };
    if force != "--force" {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE));
    }
    let mut id = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut id)?;
    id[6] = (id[6] & 0x0f) | 0x40;
    id[8] = (id[8] & 0x3f) | 0x80;
    compressfs::format_empty_device(Path::new(device), id)
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("mkfs.compressfs: {error}");
            ExitCode::FAILURE
        }
    }
}
