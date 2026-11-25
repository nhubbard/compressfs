// SPDX-License-Identifier: GPL-2.0-only

use std::{
    env,
    fs::File,
    io::{self, Read},
    path::Path,
    process::ExitCode,
};

const USAGE: &str = "Usage: mkfs.compressfs --force [--overwrite] [--attribute-format] [--uuid UUID] DEVICE\n       mkfs.compressfs --check DEVICE";

fn run() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let (device, id, attributes, overwrite) = match args.as_slice() {
        [help] if help == "--help" => {
            println!("{USAGE}");
            return Ok(());
        }
        [check, device] if check == "--check" => {
            let bytes = compressfs::check_empty_format_device(Path::new(device))?;
            println!("Device has {bytes} bytes and zeroed CompressFS checkpoint slots");
            return Ok(());
        }
        [force, options @ .., device] if force == "--force" && !device.as_encoded_bytes().starts_with(b"-") => {
            let mut attributes = false;
            let mut overwrite = false;
            let mut id = None;
            let mut options = options.iter();
            while let Some(option) = options.next() {
                if option == "--attribute-format" && !attributes {
                    attributes = true;
                } else if option == "--overwrite" && !overwrite {
                    overwrite = true;
                } else if option == "--uuid" && id.is_none() {
                    let uuid = options.next().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, USAGE))?;
                    id = Some(compressfs::parse_uuid(uuid)?);
                } else {
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE));
                }
            }
            (device, id.map_or_else(random_uuid, Ok)?, attributes, overwrite)
        }
        _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE)),
    };
    if overwrite {
        compressfs::overwrite_empty_device(Path::new(device), id, attributes)
    } else if attributes {
        compressfs::format_empty_attribute_device(Path::new(device), id)
    } else {
        compressfs::format_empty_device(Path::new(device), id)
    }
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
