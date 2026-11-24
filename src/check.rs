// SPDX-License-Identifier: GPL-2.0-only
use crate::{codec, format, invalid, writable};
use std::{
    ffi::OsString,
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    os::unix::fs::FileExt,
    path::Path,
};

const USAGE: &str = "Usage: fsck.compressfs [-n | --repair-copy OUTPUT] IMAGE";

pub fn check_image(args: impl Iterator<Item = OsString>) -> io::Result<u8> {
    let args: Vec<_> = args.collect();
    let (path, output) = match args.as_slice() {
        [help] if help == "--help" => {
            println!("{USAGE}");
            return Ok(0);
        }
        [path] if !path.as_encoded_bytes().starts_with(b"-") => (path, None),
        [flag, path] if flag == "-n" => (path, None),
        [flag, output, path] if flag == "--repair-copy" => (path, Some(Path::new(output))),
        _ => return Err(invalid(USAGE)),
    };
    let (mut file, capacity) = writable::open_image(Path::new(path), false)?;
    let mut magic = [0; 8];
    file.read_exact_at(&mut magic, 0)?;
    if &magic == format::MAGIC {
        if output.is_some() {
            return Err(invalid("repair is supported only for v2 checkpoints"));
        }
        check_v1(&mut file, capacity)?;
        return Ok(0);
    }
    writable::check_image(&file, capacity, output)
}

fn check_v1(file: &mut File, capacity: u64) -> io::Result<()> {
    let corrupt = |_| io::Error::new(io::ErrorKind::InvalidData, "invalid v1 metadata");
    let mut header = [0; format::HEADER];
    file.read_exact(&mut header)?;
    let header = format::Header::parse(&header, capacity).map_err(corrupt)?;
    let mut bytes = vec![0; header.metadata_len];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut bytes)?;
    let image = format::Image::open(&bytes, capacity).map_err(corrupt)?;
    image.validate().map_err(corrupt)?;

    let mut packed = vec![0; format::MAX_STORED];
    let mut logical = vec![0; format::CHUNK];
    for index in 0..image.header.extents {
        let extent = image.extent(index).map_err(corrupt)?;
        let frame = &mut packed[..extent.stored];
        file.read_exact_at(frame, extent.offset)?;
        let result = if format::crc32(frame) == extent.crc {
            codec::decode(frame, &mut logical[..extent.logical])
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "payload checksum mismatch",
            ))
        };
        result.map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("payload at image offset {}: {error}", extent.offset),
            )
        })?;
    }
    println!("Verified v1 image, {} payload(s)", image.header.extents);
    Ok(())
}
