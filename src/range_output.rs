// SPDX-License-Identifier: GPL-2.0-only

use crate::{
    extent_wire::{self, Geometry, PAGE_SIZE},
    format::{CHUNK, MAX_STORED},
};
use std::{
    ffi::OsString,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    ops::Range,
    os::unix::fs::FileExt,
    path::Path,
};

pub(super) fn parse_options(options: &[OsString]) -> Option<(bool, Option<&Path>)> {
    match options {
        [] => Some((false, None)),
        [flag] if flag == "--previous" => Some((true, None)),
        [flag, path] if flag == "--output" => Some((false, Some(Path::new(path)))),
        [flag, path, prior] if flag == "--output" && prior == "--previous" => {
            Some((true, Some(Path::new(path))))
        }
        [prior, flag, path] if flag == "--output" && prior == "--previous" => {
            Some((true, Some(Path::new(path))))
        }
        _ => None,
    }
}

pub(super) enum RangeOutput<'a> {
    Stream(io::StdoutLock<'a>),
    Sparse(&'a mut File),
}

impl RangeOutput<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        match self {
            Self::Stream(stream) => stream.write_all(bytes),
            Self::Sparse(file) => file.write_all(bytes),
        }
    }

    fn hole(&mut self, length: u64) -> io::Result<()> {
        if length == 0 {
            return Ok(());
        }
        match self {
            Self::Stream(stream) => {
                io::copy(&mut io::repeat(0).take(length), stream)?;
            }
            Self::Sparse(file) => {
                let length = i64::try_from(length).map_err(io::Error::other)?;
                file.seek(SeekFrom::Current(length))?;
            }
        }
        Ok(())
    }

    fn finish(self) -> io::Result<()> {
        match self {
            Self::Stream(mut stream) => stream.flush(),
            Self::Sparse(file) => {
                let length = file.stream_position()?;
                file.set_len(length)
            }
        }
    }
}

pub(super) fn verify_range_metadata(
    file: &File,
    root: u64,
    geometry: Geometry,
    inode: u64,
    size: u64,
    range: Range<u64>,
) -> io::Result<()> {
    walk_range_extents(
        file,
        root,
        geometry,
        inode,
        range.start..range.end.min(size),
        |index, extent| {
            let base = u64::from(index) * CHUNK as u64;
            if base + u64::from(extent.visible) > size {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "extent lies outside its inode",
                ));
            }
            Ok(())
        },
    )
}

fn walk_range_extents(
    file: &File,
    root: u64,
    geometry: Geometry,
    inode: u64,
    range: Range<u64>,
    mut visit: impl FnMut(u32, extent_wire::Extent) -> io::Result<()>,
) -> io::Result<()> {
    if range.is_empty() {
        return Ok(());
    }
    let mut pages = vec![[0; PAGE_SIZE]; extent_wire::MAX_LEVEL as usize + 1];
    let chunk = |at: u64| (inode, (at / CHUNK as u64) as u32);
    extent_wire::walk_inode_range(
        root,
        geometry,
        chunk(range.start)..=chunk(range.end - 1),
        &mut pages,
        |at, page| file.read_exact_at(page, at),
        |(_, index), extent| visit(index, extent),
    )
}

pub(super) fn read_range(
    file: &File,
    root: u64,
    geometry: Geometry,
    inode: u64,
    size: u64,
    range: Range<u64>,
    mut output: RangeOutput<'_>,
) -> io::Result<()> {
    let mut offset = range.start;
    let end = range.end.min(size);
    if offset >= end {
        return Ok(());
    }
    let mut packed = vec![0; MAX_STORED];
    let mut decoded = vec![0; CHUNK];
    let mut decoder = crate::codec::Decoder::default();
    walk_range_extents(file, root, geometry, inode, offset..end, |index, extent| {
        let base = u64::from(index) * CHUNK as u64;
        let visible_end = base + u64::from(extent.visible);
        let context = |error: io::Error| {
            io::Error::new(
                error.kind(),
                format!(
                    "checkpoint sequence {}, inode {inode}, chunk {index}, byte offset {}: {error}",
                    geometry.sequence, extent.offset,
                ),
            )
        };
        if visible_end > size {
            return Err(context(io::Error::new(
                io::ErrorKind::InvalidData,
                "extent lies outside its inode",
            )));
        }
        crate::check::read_paged_payload_with_decoder(
            file,
            extent,
            &mut packed,
            &mut decoded,
            &mut decoder,
        )
        .map_err(context)?;
        let start = offset.max(base);
        output.hole(start - offset)?;
        let stop = end.min(visible_end).max(start);
        output.write(&decoded[(start - base) as usize..(stop - base) as usize])?;
        offset = stop;
        Ok(())
    })?;
    output.hole(end - offset)?;
    output.finish()
}
