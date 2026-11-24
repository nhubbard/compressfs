// SPDX-License-Identifier: GPL-2.0-only

#[cfg_attr(not(test), allow(dead_code, reason = "kernel-only read helpers"))]
#[path = "../format/v1.rs"]
mod format;

use format::{aligned, crc32, valid_name, Image, CHUNK, DIR, ENTRY, EXTENT, FILE};
use std::{
    env,
    ffi::{c_int, c_uint, c_void, OsString},
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::ffi::OsStringExt,
    path::PathBuf,
    process::ExitCode,
};

const LEVEL: c_int = 10;

#[link(name = "zstd")]
extern "C" {
    fn ZSTD_compress(
        dst: *mut c_void,
        dst_capacity: usize,
        src: *const c_void,
        src_size: usize,
        level: c_int,
    ) -> usize;
    fn ZSTD_isError(code: usize) -> c_uint;
}

fn compress(input: &[u8], output: &mut [u8]) -> io::Result<usize> {
    // SAFETY: Slices are live, disjoint, and provide exactly the passed capacities.
    let size = unsafe {
        ZSTD_compress(
            output.as_mut_ptr().cast(),
            output.len(),
            input.as_ptr().cast(),
            input.len(),
            LEVEL,
        )
    };
    // SAFETY: ZSTD_isError accepts any size_t.
    if unsafe { ZSTD_isError(size) } != 0 || size == 0 || size > output.len() {
        return Err(invalid("Zstd compression failed"));
    }
    Ok(size)
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

struct Input {
    name: Vec<u8>,
    path: Option<PathBuf>,
}

struct Source {
    name: Vec<u8>,
    path: Option<PathBuf>,
    size: u64,
}

fn put32(b: &mut [u8], at: usize, value: u32) {
    b[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn put64(b: &mut [u8], at: usize, value: u64) {
    b[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

fn create(output: PathBuf, mut inputs: Vec<Input>) -> io::Result<()> {
    if inputs.len() > format::MAX_ENTRIES {
        return Err(invalid("too many directory entries"));
    }
    inputs.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    if inputs.windows(2).any(|pair| pair[0].name == pair[1].name) {
        return Err(invalid("duplicate entry name"));
    }

    let mut sources = Vec::with_capacity(inputs.len());
    let mut count = 0u64;
    for Input { name, path } in inputs {
        let size = match &path {
            Some(path) => {
                let metadata = path.metadata()?;
                if !metadata.is_file() {
                    return Err(invalid("input must be a regular file"));
                }
                metadata.len()
            }
            None => 0,
        };
        count = count
            .checked_add(size.div_ceil(CHUNK as u64))
            .ok_or_else(|| invalid("too many chunks"))?;
        if count > format::MAX_EXTENTS as u64 {
            return Err(invalid("too many chunks"));
        }
        sources.push(Source { name, path, size });
    }

    let metadata_len = format::HEADER + sources.len() * ENTRY + count as usize * EXTENT;
    let mut metadata = vec![0; metadata_len];
    let mut offset = aligned(metadata_len as u64).map_err(|_| invalid("image too large"))?;
    let mut image = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)?;
    image.seek(SeekFrom::Start(offset))?;
    let mut raw = vec![0; CHUNK];
    let mut packed = vec![0; format::MAX_STORED];
    let extent_start = format::HEADER + sources.len() * ENTRY;
    let mut extent_index = 0;
    for (i, source) in sources.iter().enumerate() {
        let at = format::HEADER + i * ENTRY;
        let entry = &mut metadata[at..at + ENTRY];
        entry[0] = if source.path.is_some() { FILE } else { DIR };
        entry[1] = source.name.len() as u8;
        put64(entry, 8, source.size);
        put32(entry, 16, extent_index as u32);
        put32(entry, 20, source.size.div_ceil(CHUNK as u64) as u32);
        entry[24..24 + source.name.len()].copy_from_slice(&source.name);

        if let Some(path) = &source.path {
            let mut file = File::open(path)?;
            let file_metadata = file.metadata()?;
            if !file_metadata.is_file() || file_metadata.len() != source.size {
                return Err(invalid("input type or size changed before reading"));
            }
            let mut remaining = source.size;
            while remaining != 0 {
                let logical = remaining.min(CHUNK as u64) as usize;
                file.read_exact(&mut raw[..logical])?;
                let stored = compress(&raw[..logical], &mut packed)?;
                image.write_all(&packed[..stored])?;
                let at = extent_start + extent_index * EXTENT;
                let extent = &mut metadata[at..at + EXTENT];
                put64(extent, 0, offset);
                put32(extent, 8, stored as u32);
                put32(extent, 12, logical as u32);
                put32(extent, 16, crc32(&packed[..stored]));
                remaining -= logical as u64;
                offset += stored as u64;
                extent_index += 1;
            }
            if file.read(&mut raw[..1])? != 0 {
                return Err(invalid("input size changed while reading"));
            }
        }
    }

    let image_len = aligned(offset).map_err(|_| invalid("image too large"))?;
    metadata[..8].copy_from_slice(format::MAGIC);
    put32(&mut metadata, 8, 1);
    put32(&mut metadata, 12, CHUNK as u32);
    put32(&mut metadata, 16, format::ZSTD);
    put32(&mut metadata, 20, sources.len() as u32);
    put32(&mut metadata, 24, count as u32);
    put64(&mut metadata, 28, image_len);
    put32(&mut metadata, 36, metadata_len as u32);
    let table_crc = crc32(&metadata[format::HEADER..]);
    put32(&mut metadata, 40, table_crc);
    let header_crc = crc32(&metadata[..60]);
    put32(&mut metadata, 60, header_crc);

    let validated =
        Image::open(&metadata, image_len).map_err(|_| invalid("invalid image header"))?;
    validated
        .validate()
        .map_err(|_| invalid("invalid image metadata"))?;
    image.set_len(image_len)?;
    image.seek(SeekFrom::Start(0))?;
    image.write_all(&metadata)?;
    image.sync_all()?;
    Ok(())
}

const USAGE: &str = "Usage: mkcompressfs IMAGE [--file NAME SOURCE | --dir NAME]...";

fn run(args: impl IntoIterator<Item = OsString>) -> io::Result<()> {
    let mut args = args.into_iter().peekable();
    let output = args.next().ok_or_else(|| invalid(USAGE))?;
    if output == "--help" && args.peek().is_none() {
        println!("{USAGE}");
        return Ok(());
    }
    let mut inputs = Vec::new();
    while let Some(flag) = args.next() {
        if flag != "--file" && flag != "--dir" {
            return Err(invalid(USAGE));
        }
        let name = args.next().ok_or_else(|| invalid(USAGE))?.into_vec();
        if !valid_name(&name) {
            return Err(invalid("invalid entry name"));
        }
        let path = if flag == "--file" {
            Some(args.next().ok_or_else(|| invalid(USAGE))?.into())
        } else {
            None
        };
        inputs.push(Input { name, path });
    }
    create(output.into(), inputs)
}

fn main() -> ExitCode {
    match run(env::args_os().skip(1)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("mkcompressfs: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests;
