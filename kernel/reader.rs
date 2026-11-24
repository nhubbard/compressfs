// SPDX-License-Identifier: GPL-2.0-only

//! Rust driver for the CompressFS VFS bridge.
use core::{ffi::c_void, mem::size_of, ptr::NonNull, slice};
use kernel::{
    error::code::{EIO, ENOMEM, EUCLEAN},
    prelude::*,
};

#[path = "../format/v1.rs"]
mod format;
use format::{Header, Image, CHUNK, DIR};
#[path = "../format/v2.rs"]
mod disk_v2;
use disk_v2::{Checkpoint, Range, View};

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
    fn cfs_alloc_zeroed(len: usize) -> *mut u8;
    fn cfs_free(ptr: *mut u8);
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
    mtime_ns: u64,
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
        mtime_ns: 0,
        index,
        directory: record.kind == DIR,
    }))
}

fn find_index<K: Ord>(
    count: usize,
    wanted: K,
    key: impl Fn(usize) -> core::result::Result<K, disk_v2::Invalid>,
) -> core::result::Result<usize, disk_v2::Invalid> {
    let mut low = 0;
    let mut high = count;
    while low < high {
        let mid = low + (high - low) / 2;
        if key(mid)? < wanted {
            low = mid + 1;
        } else {
            high = mid;
        }
    }
    Ok(low)
}

fn v2_entry(
    bytes: &[u8],
    selector: usize,
    query: Option<&[u8]>,
) -> core::result::Result<Option<Entry>, disk_v2::Invalid> {
    let view = View::tables(bytes, u64::MAX, u64::MAX)?;
    let index = match query {
        Some(name) => find_index(view.files, name, |i| Ok(view.file(i)?.0))?,
        None => selector,
    };
    if index >= view.files {
        return Ok(None);
    }
    let (name, size, mtime_ns) = view.file(index)?;
    if query.is_some_and(|query| name != query) {
        return Ok(None);
    }
    let first = find_index(view.extents, (index as u32, 0), |i| Ok(view.extent(i)?.key))?;
    let last = find_index(view.extents, (index as u32 + 1, 0), |i| {
        Ok(view.extent(i)?.key)
    })?;
    let mut blocks = 0;
    for i in first..last {
        blocks += disk_v2::blocks(view.extent(i)?.extent.stored as u64) / 512;
    }
    Ok(Some(Entry {
        name: name.as_ptr(),
        len: name.len(),
        size,
        blocks,
        mtime_ns,
        index,
        directory: false,
    }))
}

#[no_mangle]
unsafe extern "C" fn cfs_entry(
    v2: bool,
    bytes: *const u8,
    length: usize,
    selector: usize,
    name: *const u8,
    out: *mut Entry,
) -> i32 {
    // SAFETY: Metadata is immutable and name, when supplied, is a live qstr
    // with selector bytes. Neither slice is retained by Rust.
    let bytes = unsafe { slice::from_raw_parts(bytes, length) };
    let query = if name.is_null() {
        None
    } else {
        // SAFETY: This is the lookup variant of the callback, described above.
        Some(unsafe { slice::from_raw_parts(name, selector) })
    };
    let result = if v2 {
        v2_entry(bytes, selector, query).map_err(|_| EUCLEAN)
    } else {
        Image::open(bytes, u64::MAX)
            .and_then(|image| match query {
                Some(name) => match image.lookup(name)? {
                    Some(index) => entry(&image, index),
                    None => Ok(None),
                },
                None => entry(&image, selector),
            })
            .map_err(|_| EUCLEAN)
    };
    match result {
        Ok(None) => 0,
        Ok(Some(value)) => {
            // SAFETY: The caller lends the output slot exclusively.
            unsafe { out.write(value) };
            1
        }
        Err(e) => e.to_errno(),
    }
}

#[no_mangle]
unsafe extern "C" fn cfs_read_page(
    v2: bool,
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
    let result = unsafe {
        if v2 {
            v2_read_page(state, bytes, index, offset, page_len)
        } else {
            read_page(state, bytes, index, offset, page_len)
        }
    };
    match result {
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
    let chunk = ChunkRead {
        key,
        offset: ext.offset,
        stored: ext.stored,
        logical: ext.logical,
        crc: ext.crc,
        raw: false,
    };
    // SAFETY: The validated extent and scratch buffers meet the decode contract.
    unsafe { fill_chunk(state, chunk)? };
    // SAFETY: within is bounded by the validated extent and the decoded allocation.
    Ok((unsafe { state.decoded.add(within) }, len))
}

unsafe fn v2_read_page(
    state: &mut ReadState,
    bytes: &[u8],
    index: usize,
    offset: u64,
    page_len: usize,
) -> Result<(*const u8, usize)> {
    let view = View::tables(bytes, u64::MAX, u64::MAX).map_err(|_| EUCLEAN)?;
    let (_, size, _) = view.file(index).map_err(|_| EUCLEAN)?;
    if offset >= size {
        return Ok((state.decoded, 0));
    }
    let key = (index as u32, (offset / CHUNK as u64) as u32);
    let slot = find_index(view.extents, key, |i| Ok(view.extent(i)?.key)).map_err(|_| EUCLEAN)?;
    if slot == view.extents {
        return Ok((state.decoded, 0));
    }
    let range = view.extent(slot).map_err(|_| EUCLEAN)?;
    let ext = range.extent;
    let within = (offset % CHUNK as u64) as usize;
    let len = page_len.min((ext.visible as usize).saturating_sub(within));
    if range.key != key || len == 0 {
        return Ok((state.decoded, 0));
    }
    let chunk = ChunkRead {
        key: slot,
        offset: ext.offset,
        stored: ext.stored as usize,
        logical: ext.logical as usize,
        crc: ext.crc,
        raw: ext.codec == disk_v2::RAW,
    };
    // SAFETY: The validated extent and scratch buffers meet the decode contract.
    unsafe { fill_chunk(state, chunk)? };
    // SAFETY: The returned slice is within the decoded visible prefix.
    Ok((unsafe { state.decoded.add(within) }, len))
}

struct ChunkRead {
    key: usize,
    offset: u64,
    stored: usize,
    logical: usize,
    crc: u32,
    raw: bool,
}

// SAFETY: The state must own live disjoint scratch allocations. The extent
// must have been validated to fit them and a raw extent has equal lengths.
unsafe fn fill_chunk(state: &mut ReadState, ext: ChunkRead) -> Result {
    if state.cached == ext.key + 1 {
        return Ok(());
    }
    state.cached = 0;
    // SAFETY: A mounted block device and a sufficiently large buffer are live.
    kernel::error::to_result(unsafe {
        cfs_read_bytes(state.sb, ext.offset, state.stored, ext.stored)
    })?;
    // SAFETY: A successful block read initialized exactly ext.stored bytes.
    let stored = unsafe { slice::from_raw_parts(state.stored, ext.stored) };
    if format::crc32(stored) != ext.crc {
        return Err(EIO);
    }
    if ext.raw {
        // SAFETY: The scratch buffers are disjoint and large enough.
        unsafe { core::ptr::copy_nonoverlapping(state.stored, state.decoded, ext.logical) };
    } else {
        // SAFETY: The workspace and both buffers are live and disjoint.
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
    }
    state.cached = ext.key + 1;
    Ok(())
}

struct Buffer {
    base: NonNull<u8>,
    len: usize,
}

impl Buffer {
    fn new(len: usize) -> Result<Self> {
        // SAFETY: The allocator takes a size and returns an aligned, zeroed buffer.
        let base = NonNull::new(unsafe { cfs_alloc_zeroed(len.max(1)) }).ok_or(ENOMEM)?;
        Ok(Self { base, len })
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: The allocation is initialized and borrowed for self's lifetime.
        unsafe { slice::from_raw_parts(self.base.as_ptr(), self.len) }
    }

    fn ranges(&mut self) -> &mut [Range] {
        // SAFETY: The allocation is aligned and zeroed, and Range contains only
        // integers. All callers allocate an exact multiple of Range's size.
        unsafe {
            slice::from_raw_parts_mut(self.base.as_ptr().cast(), self.len / size_of::<Range>())
        }
    }

    fn read(&mut self, sb: *mut c_void, offset: u64) -> Result {
        // SAFETY: The caller owns the live superblock for the duration of mount.
        kernel::error::to_result(unsafe {
            cfs_read_bytes(sb, offset, self.base.as_ptr(), self.len)
        })
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        // SAFETY: This buffer owns the unique deallocation responsibility.
        unsafe { cfs_free(self.base.as_ptr()) };
    }
}

struct Root {
    checkpoint: Checkpoint,
    data: Buffer,
    sorted: Buffer,
}

fn load_root(sb: *mut c_void, device: u64, slot: u64, header: &mut Buffer) -> Result<Option<Root>> {
    header.read(sb, slot * disk_v2::BLOCK)?;
    let header = header.bytes().try_into().map_err(|_| EIO)?;
    let Ok(checkpoint) = Checkpoint::decode(header, slot, device) else {
        return Ok(None);
    };
    let mut data = Buffer::new(checkpoint.length)?;
    data.read(sb, checkpoint.bank())?;
    let Ok(view) = View::open(data.bytes(), &checkpoint) else {
        return Ok(None);
    };
    let mut sorted = Buffer::new(view.extents * size_of::<Range>())?;
    if view.validate(sorted.ranges()).is_err() {
        return Ok(None);
    }
    Ok(Some(Root {
        checkpoint,
        data,
        sorted,
    }))
}

fn select_v2(sb: *mut c_void, device: u64) -> Result<Root> {
    if device < disk_v2::DATA + disk_v2::BLOCK {
        return Err(EUCLEAN);
    }
    let mut header = Buffer::new(disk_v2::BLOCK as usize)?;
    match (
        load_root(sb, device, 0, &mut header)?,
        load_root(sb, device, 1, &mut header)?,
    ) {
        (Some(mut a), Some(mut b)) => {
            if a.checkpoint.uuid != b.checkpoint.uuid
                || a.checkpoint.sequence.abs_diff(b.checkpoint.sequence) != 1
            {
                return Err(EUCLEAN);
            }
            let left =
                View::tables(a.data.bytes(), device, a.checkpoint.sequence).map_err(|_| EUCLEAN)?;
            let right =
                View::tables(b.data.bytes(), device, b.checkpoint.sequence).map_err(|_| EUCLEAN)?;
            disk_v2::validate_retained(&left, a.sorted.ranges(), &right, b.sorted.ranges())
                .map_err(|_| EUCLEAN)?;
            Ok(if a.checkpoint.sequence > b.checkpoint.sequence {
                a
            } else {
                b
            })
        }
        (Some(root), None) | (None, Some(root)) => Ok(root),
        (None, None) => Err(EUCLEAN),
    }
}

#[no_mangle]
unsafe extern "C" fn cfs_load_v2(
    sb: *mut c_void,
    device: u64,
    metadata: *mut *mut u8,
    length: *mut usize,
    info: *mut MountInfo,
) -> i32 {
    let result = (|| -> Result {
        let root = select_v2(sb, device)?;
        let view = View::tables(root.data.bytes(), device, root.checkpoint.sequence)
            .map_err(|_| EUCLEAN)?;
        let mount = MountInfo {
            image_len: device,
            entries: view.files as u32,
            subdirs: 0,
            max_stored: format::MAX_STORED,
            chunk_size: CHUNK,
            name_max: format::NAME_MAX,
        };
        let data = core::mem::ManuallyDrop::new(root.data);
        // SAFETY: C lends the result slots exclusively and assumes ownership
        // of the returned metadata allocation on success.
        unsafe {
            info.write(mount);
            metadata.write(data.base.as_ptr());
            length.write(data.len);
        }
        Ok(())
    })();
    result.map_or_else(|e| e.to_errno(), |()| 0)
}
