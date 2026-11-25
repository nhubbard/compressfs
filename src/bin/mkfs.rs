// SPDX-License-Identifier: GPL-2.0-only

use std::{
    env,
    fs::File,
    io::{self, Read},
    path::Path,
    process::ExitCode,
};

const USAGE: &str = "Usage: mkfs.compressfs --force [--uuid UUID] DEVICE\n       mkfs.compressfs --check DEVICE";

fn run() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let (device, id) = match args.as_slice() {
        [help] if help == "--help" => {
            println!("{USAGE}");
            return Ok(());
        }
        [check, device] if check == "--check" => {
            let bytes = compressfs::check_empty_format_device(Path::new(device))?;
            println!("Blank device with {bytes} bytes available for an empty CompressFS volume");
            return Ok(());
        }
        [force, device] if force == "--force" => (device, random_uuid()?),
        [force, option, uuid, device] if force == "--force" && option == "--uuid" => {
            let id = compressfs::parse_uuid(uuid)?;
            if id == [0; 16] {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "UUID must be nonzero",
                ));
            }
            (device, id)
        }
        _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE)),
    };
    compressfs::format_empty_device(Path::new(device), id)
}

fn random_uuid() -> io::Result<[u8; 16]> {
    let mut id = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut id)?;
    id[6] = (id[6] & 0x0f) | 0x40;
    id[8] = (id[8] & 0x3f) | 0x80;
    Ok(id)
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
