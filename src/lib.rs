// SPDX-License-Identifier: GPL-2.0-only

mod check;
pub use check::check_image;
#[path = "../format/checkpoint_family.rs"]
mod checkpoint_family;
mod codec;
#[path = "../format/directory_page.rs"]
pub mod directory_page;
#[path = "../format/v2.rs"]
mod disk_v2;
pub mod extent_tree;
#[path = "../format/extent_tree.rs"]
mod extent_wire;
mod checksum;
#[cfg_attr(not(test), allow(dead_code, reason = "kernel-only read helpers"))]
#[path = "../format/v1.rs"]
mod format;
mod indexed_check;
mod migration_progress;
#[path = "../format/indexed_checkpoint.rs"]
pub mod indexed_checkpoint;
mod indexed_image;
pub use indexed_image::{
    check_empty_format_device, format_empty_attribute_device, format_empty_device, inspect_indexed_file, inspect_previous_indexed_file,
    inspect_indexed_inventory, inspect_indexed_volume, overwrite_empty_device,
};
#[path = "../format/inode_page.rs"]
pub mod inode_page;
#[path = "../format/namespace_tree.rs"]
mod namespace_tree;
pub mod paged_checkpoint;
mod paged_image;
mod range_output;
#[path = "../format/paged_checkpoint.rs"]
mod paged_wire;
mod writable;
pub use writable::uuid as parse_uuid;
#[path = "../format/zstd.rs"]
mod zstd_frame;
#[path = "../format/slotted_leaf.rs"]
mod slotted_leaf;
#[path = "../format/attribute_page.rs"]
mod attribute_page;

use format::{aligned, crc32, valid_name, Image, CHUNK, DIR, ENTRY, EXTENT, FILE};
use std::{
    ffi::{CStr, CString, OsString},
    fs::{File, Metadata, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawFd, FromRawFd},
    },
    path::{Path, PathBuf},
};

const LEVEL: i32 = 10;

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

struct Input {
    name: Vec<u8>,
    path: Option<PathBuf>,
}

struct Source {
    name: Vec<u8>,
    input: Option<(PathBuf, Metadata)>,
    size: u64,
}

fn same_source(expected: &Metadata, actual: &Metadata) -> bool {
    actual.is_file() && same_metadata(expected, actual)
}

fn same_metadata(expected: &Metadata, actual: &Metadata) -> bool {
    actual.dev() == expected.dev()
        && actual.ino() == expected.ino()
        && actual.len() == expected.len()
        && actual.mtime() == expected.mtime()
        && actual.mtime_nsec() == expected.mtime_nsec()
        && actual.ctime() == expected.ctime()
        && actual.ctime_nsec() == expected.ctime_nsec()
}

fn put32(b: &mut [u8], at: usize, value: u32) {
    b[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn put64(b: &mut [u8], at: usize, value: u64) {
    b[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

struct StagingDir<'a> {
    parent: &'a File,
    name: CString,
    directory: Option<File>,
}

impl Drop for StagingDir<'_> {
    fn drop(&mut self) {
        // SAFETY: Each descriptor is live and names are single C string components.
        unsafe {
            if let Some(directory) = &self.directory {
                libc::unlinkat(directory.as_raw_fd(), c"image".as_ptr(), 0);
            }
            libc::unlinkat(
                self.parent.as_raw_fd(),
                self.name.as_ptr(),
                libc::AT_REMOVEDIR,
            );
        }
    }
}

fn open_at(
    directory: &File,
    name: &CStr,
    flags: libc::c_int,
    mode: libc::mode_t,
) -> io::Result<File> {
    // SAFETY: The directory and name are live. Passing mode also covers O_CREAT.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_CLOEXEC,
            mode,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat succeeded and transferred ownership of the descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn publish(output: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let output_name = output
        .file_name()
        .ok_or_else(|| invalid("missing output filename"))?;
    // Preserve pathname semantics for an output that ends with a slash or dot.
    if output
        .as_os_str()
        .as_bytes()
        .rsplit(|&byte| byte == b'/')
        .next()
        != Some(output_name.as_bytes())
    {
        return Err(invalid("output must name a file"));
    }
    let new_path = CString::new(output_name.as_bytes())?;
    // Require a directory at open time so special files such as FIFOs cannot
    // block image publication while masquerading as the output parent.
    let parent_dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(parent)?;
    let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: The descriptor and name are live and metadata can hold a stat result.
    if unsafe {
        libc::fstatat(
            parent_dir.as_raw_fd(),
            new_path.as_ptr(),
            metadata.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0
    {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    let error = io::Error::last_os_error();
    if error.kind() != io::ErrorKind::NotFound {
        return Err(error);
    }

    let mut id = 0u64;
    let mut stage = loop {
        let name = CString::new(format!(".mkcompressfs-{}-{id}", std::process::id()))?;
        // SAFETY: The descriptor and generated single-component name are live.
        if unsafe { libc::mkdirat(parent_dir.as_raw_fd(), name.as_ptr(), 0o700) } == 0 {
            break StagingDir {
                parent: &parent_dir,
                name,
                directory: None,
            };
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error);
        }
        id += 1;
    };
    let directory = stage.directory.insert(open_at(
        &parent_dir,
        &stage.name,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
        0,
    )?);
    let mut image = open_at(
        directory,
        c"image",
        libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
        0o666,
    )?;
    write(&mut image)?;
    image.sync_all()?;
    // SAFETY: Both directory descriptors and name strings are live. Both names
    // resolve against the original directories even when the parent is renamed.
    if unsafe {
        libc::renameat2(
            directory.as_raw_fd(),
            c"image".as_ptr(),
            parent_dir.as_raw_fd(),
            new_path.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    drop(stage);
    parent_dir.sync_all().map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("published output but could not sync its directory: {error}"),
        )
    })
}

fn create(output: PathBuf, mut inputs: Vec<Input>) -> io::Result<()> {
    if inputs.len() > format::MAX_ENTRIES {
        return Err(invalid("too many directory entries"));
    }
    if inputs.iter().any(|input| !valid_name(&input.name)) {
        return Err(invalid("invalid entry name"));
    }
    inputs.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    if inputs.windows(2).any(|pair| pair[0].name == pair[1].name) {
        return Err(invalid("duplicate entry name"));
    }

    let mut sources = Vec::with_capacity(inputs.len());
    let mut count = 0u64;
    for Input { name, path } in inputs {
        let input = match path {
            Some(path) => {
                let metadata = path.metadata()?;
                if !metadata.is_file() {
                    return Err(invalid("input must be a regular file"));
                }
                Some((path, metadata))
            }
            None => None,
        };
        let size = input.as_ref().map_or(0, |(_, metadata)| metadata.len());
        count = count
            .checked_add(size.div_ceil(CHUNK as u64))
            .ok_or_else(|| invalid("too many chunks"))?;
        if count > format::MAX_EXTENTS as u64 {
            return Err(invalid("too many chunks"));
        }
        sources.push(Source { name, input, size });
    }

    publish(&output, |image| write_image(image, &sources, count))
}

fn write_image(image: &mut File, sources: &[Source], count: u64) -> io::Result<()> {
    let metadata_len = format::HEADER + sources.len() * ENTRY + count as usize * EXTENT;
    let mut metadata = vec![0; metadata_len];
    let mut offset = aligned(metadata_len as u64).map_err(|_| invalid("image too large"))?;
    image.seek(SeekFrom::Start(offset))?;
    let mut raw = vec![0; CHUNK];
    let mut packed = vec![0; format::MAX_STORED];
    let mut encoder = codec::Encoder::default();
    let extent_start = format::HEADER + sources.len() * ENTRY;
    let mut extent_index = 0;
    for (i, source) in sources.iter().enumerate() {
        let at = format::HEADER + i * ENTRY;
        let entry = &mut metadata[at..at + ENTRY];
        entry[0] = if source.input.is_some() { FILE } else { DIR };
        entry[1] = source.name.len() as u8;
        put64(entry, 8, source.size);
        put32(entry, 16, extent_index as u32);
        put32(entry, 20, source.size.div_ceil(CHUNK as u64) as u32);
        entry[24..24 + source.name.len()].copy_from_slice(&source.name);

        if let Some((path, expected)) = &source.input {
            let mut file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(path)?;
            if !same_source(expected, &file.metadata()?) {
                return Err(invalid("input changed before reading"));
            }
            let mut remaining = source.size;
            while remaining != 0 {
                let logical = remaining.min(CHUNK as u64) as usize;
                file.read_exact(&mut raw[..logical])?;
                let stored = encoder.encode_into(&raw[..logical], &mut packed, LEVEL)?;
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
            if file.read(&mut raw[..1])? != 0 || !same_source(expected, &file.metadata()?) {
                return Err(invalid("input changed while reading"));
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
    image.write_all(&metadata)
}

const USAGE: &str = "Usage: mkcompressfs IMAGE [--file NAME SOURCE | --dir NAME]...";

pub fn make_image(args: impl IntoIterator<Item = OsString>) -> io::Result<()> {
    let mut args = args.into_iter().peekable();
    let output = args.next().ok_or_else(|| invalid(USAGE))?;
    if output == "--indexed" {
        return indexed_image::run(args);
    }
    if output == "--paged" {
        return paged_image::run(args);
    }
    if output == "--v2" {
        return writable::run(2, args);
    }
    if output == "--v4" {
        return writable::run(4, args);
    }
    if output == "--v3" {
        return writable::run(3, args);
    }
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
        let path = if flag == "--file" {
            Some(args.next().ok_or_else(|| invalid(USAGE))?.into())
        } else {
            None
        };
        inputs.push(Input { name, path });
    }
    create(output.into(), inputs)
}

#[cfg(test)]
mod tests;
