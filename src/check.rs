// SPDX-License-Identifier: GPL-2.0-only
use crate::{codec, format, invalid, writable};
use std::{
    ffi::OsString,
    fs::{File, OpenOptions},
    io::{self, Seek, SeekFrom},
    os::unix::fs::{FileExt, FileTypeExt, OpenOptionsExt},
    path::Path,
};

const USAGE: &str = "Usage: fsck.compressfs [-n | --repair-copy OUTPUT | --salvage-copy OUTPUT | --repair-in-place] SOURCE";

pub(super) enum Repair<'a> {
    Check,
    Copy(&'a Path),
    Salvage(&'a Path),
    InPlace,
}

impl Repair<'_> {
    pub(super) fn writes_copy(&self) -> bool {
        matches!(self, Self::Copy(_) | Self::Salvage(_))
    }
}

pub fn check_image(args: impl Iterator<Item = OsString>) -> io::Result<u8> {
    let args: Vec<_> = args.collect();
    let (path, repair) = match args.as_slice() {
        [help] if help == "--help" => {
            println!("{USAGE}");
            return Ok(0);
        }
        [path] if !path.as_encoded_bytes().starts_with(b"-") => (path, Repair::Check),
        [flag, path] if flag == "-n" => (path, Repair::Check),
        [flag, path] if flag == "--repair-in-place" => (path, Repair::InPlace),
        [flag, output, path] if flag == "--repair-copy" => (path, Repair::Copy(Path::new(output))),
        [flag, output, path] if flag == "--salvage-copy" => {
            (path, Repair::Salvage(Path::new(output)))
        }
        _ => return Err(invalid(USAGE)),
    };
    let (file, capacity) = open_source(Path::new(path), matches!(repair, Repair::InPlace))?;
    let mut header = [0; format::HEADER];
    match file.read_exact_at(&mut header, 0) {
        Ok(()) => {}
        Err(error) if repair.writes_copy() && error.raw_os_error() == Some(libc::EIO) => {
            return writable::check_image(&file, capacity, repair);
        }
        Err(error) => return Err(error),
    }
    if &header[..format::MAGIC.len()] == format::MAGIC {
        match load_v1(&file, &header, capacity) {
            Ok(metadata) => {
                if !matches!(repair, Repair::Check) {
                    return Err(invalid("repair is supported only for checkpointed images"));
                }
                check_v1_payloads(&file, &metadata, capacity)?;
                return Ok(0);
            }
            // A damaged slot zero can still leave a valid v2 slot one.
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {}
            Err(e) => return Err(e),
        }
    }
    writable::check_image(&file, capacity, repair)
}

pub(super) fn open_source(path: &Path, writable: bool) -> io::Result<(File, u64)> {
    let kind = path.metadata()?.file_type();
    if kind.is_file() {
        return writable::open_image(path, writable);
    }
    if !kind.is_block_device() {
        return Err(invalid("checker requires a regular image or block device"));
    }
    open_block_device(path, writable)
}

pub(super) fn open_block_device(path: &Path, writable: bool) -> io::Result<(File, u64)> {
    if !path.metadata()?.file_type().is_block_device() {
        return Err(invalid("operation requires a block device"));
    }

    // Linux treats O_EXCL without O_CREAT as a block-device claim. Keep it
    // for the whole check so a filesystem mount cannot race the reads.
    let mut file = OpenOptions::new()
        .read(true)
        .write(writable)
        .custom_flags(libc::O_EXCL | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.file_type().is_block_device() {
        return Err(invalid("block device changed while opening"));
    }
    let capacity = file.seek(SeekFrom::End(0))?;
    Ok((file, capacity))
}

fn invalid_v1(_: format::Invalid) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid v1 metadata")
}

fn load_v1(file: &File, header: &[u8], capacity: u64) -> io::Result<Vec<u8>> {
    let header = format::Header::parse(header, capacity).map_err(invalid_v1)?;
    let mut bytes = vec![0; header.metadata_len];
    file.read_exact_at(&mut bytes, 0)?;
    format::Image::open(&bytes, capacity)
        .and_then(|image| image.validate())
        .map_err(invalid_v1)?;
    Ok(bytes)
}

fn check_v1_payloads(file: &File, metadata: &[u8], capacity: u64) -> io::Result<()> {
    let image = format::Image::open(metadata, capacity).map_err(invalid_v1)?;
    let mut packed = vec![0; format::MAX_STORED];
    let mut logical = vec![0; format::CHUNK];
    for index in 0..image.header.extents {
        let extent = image.extent(index).map_err(invalid_v1)?;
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
