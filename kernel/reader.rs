// SPDX-License-Identifier: GPL-2.0-only

//! Rust driver for the CompressFS VFS bridge.
use core::{ffi::c_void, slice};
use kernel::{
    error::code::{EIO, EUCLEAN},
    prelude::*,
};

#[path = "../format/v1.rs"]
mod format;
use format::{Header, Image, CHUNK, DIR};

module! {
    type: CompressFs,
    name: "compressfs",
    authors: ["CompressFS contributors"],
    description: "Read-only Zstandard chunk filesystem",
    license: "GPL",
}

struct CompressFs;

impl kernel::Module for CompressFs {
    fn init(_module: &'static ThisModule) -> Result<Self> {
        // SAFETY: Module initialization runs once before any filesystem callbacks.
        kernel::error::to_result(unsafe { cfs_register() })?;
        Ok(Self)
    }
}

impl Drop for CompressFs {
    fn drop(&mut self) {
        // SAFETY: VFS module references keep mounts alive until teardown completes.
        unsafe { cfs_unregister() };
    }
}

unsafe extern "C" {
    fn cfs_register() -> i32;
    fn cfs_unregister();
    fn cfs_read_bytes(sb: *mut c_void, offset: u64, dst: *mut u8, len: usize) -> i32;
    fn cfs_decode(
        workspace: *mut c_void,
        src: *const u8,
        src_len: usize,
        dst: *mut u8,
        dst_len: usize,
        max_window: usize,
    ) -> i32;
}

#[repr(C)]
struct Entry {
    name: *const u8,
    len: usize,
    size: u64,
    blocks: u64,
    index: usize,
    directory: bool,
}

#[repr(C)]
struct MountInfo {
    image_len: u64,
    entries: u32,
    subdirs: u32,
    max_stored: usize,
    chunk_size: usize,
    name_max: usize,
}

#[repr(C)]
struct ReadState {
    sb: *mut c_void,
    workspace: *mut c_void,
    stored: *mut u8,
    decoded: *mut u8,
    cached: usize,
}

fn status(_: format::Invalid) -> i32 {
    EUCLEAN.to_errno()
}

// SAFETY for callbacks: vfs.c supplies live buffers of the stated sizes and
// exclusive out-parameters. The validated metadata remains immutable until
// after generic_shutdown_super has finished draining inodes and their mappings.
#[no_mangle]
unsafe extern "C" fn cfs_header(
    bytes: *const u8,
    length: usize,
    device: u64,
    metadata_len: *mut usize,
) -> i32 {
    // SAFETY: The header buffer covers length bytes.
    let bytes = unsafe { slice::from_raw_parts(bytes, length) };
    match Header::parse(bytes, device) {
        Ok(header) => {
            // SAFETY: The caller owns the output slot and lends it exclusively.
            unsafe { metadata_len.write(header.metadata_len) };
            0
        }
        Err(e) => status(e),
    }
}

#[no_mangle]
unsafe extern "C" fn cfs_validate(
    bytes: *const u8,
    length: usize,
    device: u64,
    out: *mut MountInfo,
) -> i32 {
    // SAFETY: The mount owns the fully initialized metadata buffer.
    let bytes = unsafe { slice::from_raw_parts(bytes, length) };
    let result = Image::open(bytes, device).and_then(|image| {
        Ok(MountInfo {
            image_len: image.header.image_len,
            entries: image.header.entries as u32,
            subdirs: image.validate()?,
            max_stored: format::MAX_STORED,
            chunk_size: CHUNK,
            name_max: format::NAME_MAX,
        })
    });
    match result {
        Ok(info) => {
            // SAFETY: C lends the output slot exclusively.
            unsafe { out.write(info) };
            0
        }
        Err(e) => status(e),
    }
}

fn entry(image: &Image<'_>, index: usize) -> format::Result<Option<Entry>> {
    if index >= image.header.entries {
        return Ok(None);
    }
    let record = image.record(index)?;
    let blocks = if record.count == 0 {
        0
    } else {
        let start = image.extent(record.first)?.offset;
        let last = image.extent(record.first + record.count - 1)?;
        (last.offset + last.stored as u64 - start).div_ceil(512)
    };
    Ok(Some(Entry {
        name: record.name.as_ptr(),
        len: record.name.len(),
        size: record.size,
        blocks,
        index,
        directory: record.kind == DIR,
    }))
}

#[no_mangle]
unsafe extern "C" fn cfs_entry(
    bytes: *const u8,
    length: usize,
    selector: usize,
    name: *const u8,
    out: *mut Entry,
) -> i32 {
    // SAFETY: Metadata is immutable and name, when supplied, is a live qstr
    // with selector bytes. Neither slice is retained by Rust.
    let bytes = unsafe { slice::from_raw_parts(bytes, length) };
    let result = Image::open(bytes, u64::MAX).and_then(|image| {
        if name.is_null() {
            return entry(&image, selector);
        }
        // SAFETY: This is the lookup variant of the callback, described above.
        let name = unsafe { slice::from_raw_parts(name, selector) };
        match image.lookup(name)? {
            Some(index) => entry(&image, index),
            None => Ok(None),
        }
    });
    match result {
        Ok(None) => 0,
        Ok(Some(value)) => {
            // SAFETY: The caller lends the output slot exclusively.
            unsafe { out.write(value) };
            1
        }
        Err(e) => status(e),
    }
}

#[no_mangle]
unsafe extern "C" fn cfs_read_page(
    state: *mut ReadState,
    bytes: *const u8,
    length: usize,
    index: usize,
    offset: u64,
    page_len: usize,
    out: *mut *const u8,
) -> isize {
    // SAFETY: C holds the scratch/cache mutex throughout the call and the
    // subsequent copy. Metadata is immutable and valid for the call.
    let (state, bytes) = unsafe { (&mut *state, slice::from_raw_parts(bytes, length)) };
    // SAFETY: The mount allocated both disjoint scratch buffers using MountInfo.
    match unsafe { read_page(state, bytes, index, offset, page_len) } {
        Ok((ptr, len)) => {
            // SAFETY: C owns the result slot and consumes the pointer under the mutex.
            unsafe { out.write(ptr) };
            len as isize
        }
        Err(error) => error.to_errno() as isize,
    }
}

// SAFETY: The state owns live, disjoint scratch buffers and a Zstd workspace.
// The caller must hold exclusive access until it has consumed the returned range.
unsafe fn read_page(
    state: &mut ReadState,
    bytes: &[u8],
    index: usize,
    offset: u64,
    page_len: usize,
) -> Result<(*const u8, usize)> {
    let image = Image::open(bytes, u64::MAX).map_err(|_| EUCLEAN)?;
    let record = image.record(index).map_err(|_| EUCLEAN)?;
    if offset >= record.size {
        return Ok((state.decoded, 0));
    }
    let chunk = (offset / CHUNK as u64) as usize;
    if chunk >= record.count {
        return Err(EUCLEAN);
    }
    let key = record.first + chunk;
    let ext = image.extent(key).map_err(|_| EUCLEAN)?;
    let within = (offset % CHUNK as u64) as usize;
    let len = (page_len as u64).min(record.size - offset) as usize;
    if len > ext.logical.saturating_sub(within) {
        return Err(EIO);
    }
    if state.cached != key + 1 {
        state.cached = 0;
        // SAFETY: The caller owns disjoint scratch buffers with MAX_STORED and
        // CHUNK bytes and a live superblock. Extent sizes passed validation.
        kernel::error::to_result(unsafe {
            cfs_read_bytes(state.sb, ext.offset, state.stored, ext.stored)
        })?;
        // SAFETY: A successful block read initialized exactly ext.stored bytes.
        let stored = unsafe { slice::from_raw_parts(state.stored, ext.stored) };
        if format::crc32(stored) != ext.crc {
            return Err(EIO);
        }
        // SAFETY: The workspace and both buffers are live and disjoint. The
        // helper validates the frame and initializes ext.logical bytes on success.
        kernel::error::to_result(unsafe {
            cfs_decode(
                state.workspace,
                state.stored,
                ext.stored,
                state.decoded,
                ext.logical,
                CHUNK,
            )
        })?;
        state.cached = key + 1;
    }
    // SAFETY: within is bounded by the validated extent and decoded allocation.
    Ok((unsafe { state.decoded.add(within) }, len))
}
