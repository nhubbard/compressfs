// SPDX-License-Identifier: GPL-2.0-only

//! Rust driver for the CompressFS VFS bridge.
use core::{
    ffi::c_void,
    mem::{size_of, MaybeUninit},
    ptr::NonNull,
    slice,
};
use kernel::{
    alloc::{flags::GFP_KERNEL, KBox, KVVec, KVec},
    error::code::{
        EAGAIN, EEXIST, EFBIG, EINVAL, EIO, ENOMEM, ENOSPC, ENXIO,
    },
    prelude::*,
};

mod block_device;
mod block_io;
use block_io::{BlockIo, WriteSegment};

mod checksum;
mod kvbuffer;
mod monotonic;
use kvbuffer::ZeroedBuffer;

mod function_trace;
mod compat_errno;
use compat_errno::{enotempty, euclean};

#[path = "../format/v1.rs"]
mod format;
use format::{Header, Image, CHUNK, DIR};
#[path = "../format/v2.rs"]
mod disk_v2;
#[allow(dead_code, reason = "offline traversal shares the node parser")]
#[allow(unreachable_pub, reason = "shared public userspace wire types")]
#[path = "../format/extent_tree.rs"]
mod extent_wire;
#[allow(unreachable_pub, reason = "shared public userspace wire types")]
#[path = "../format/paged_checkpoint.rs"]
mod paged_wire;
const PAGED_VERSION: u32 = 5;
const INDEXED_VERSION: u32 = 6;
mod indexed;
use indexed::indexed_checkpoint;
#[path = "../format/checkpoint_family.rs"]
mod checkpoint_family;
use checkpoint_family::CheckpointFamily;

impl From<extent_wire::Invalid> for kernel::error::Error {
    fn from(error: extent_wire::Invalid) -> Self {
        let _ = error.0;
        euclean()
    }
}

mod fiemap;
mod vfs;
mod zstd;
mod zstd_decode;
#[cfg(CONFIG_ZSTD_COMPRESS)]
mod zstd_encode;
#[path = "../format/zstd.rs"]
mod zstd_frame;
#[path = "../format/slotted_leaf.rs"]
mod slotted_leaf;
#[path = "../format/attribute_page.rs"]
mod attribute_page;
use indexed::namespace_tree;
use disk_v2::{Checkpoint, Range, View};

const MAX_BATCH_CHUNKS: usize = 8;

module! {
    type: CompressFs,
    name: "compressfs",
    authors: ["CompressFS contributors"],
    description: "Copy-on-write Zstandard chunk filesystem",
    license: "GPL",
}

struct CompressFs {
    _registration: vfs::Registration,
}

impl kernel::Module for CompressFs {
    fn init(_module: &'static ThisModule) -> Result<Self> {
        // SAFETY: Module initialization exclusively prepares the descriptor once.
        let fs_type = NonNull::new(unsafe { cfs_init_fs_type() }).ok_or(EINVAL)?;
        // SAFETY: The descriptor is static, unregistered, and owned by this module.
        let registration = unsafe { vfs::Registration::register(fs_type) }?;
        Ok(Self {
            _registration: registration,
        })
    }
}

// SAFETY: cfs_fill_super initializes the root on success. Both complete and
// partial mounts can be quiesced, and the private state survives VFS shutdown.
unsafe impl vfs::BlockMount for CompressFs {
    type UnmountState = Option<NonNull<c_void>>;

    fn fill_super(
        sb: &mut vfs::SuperBlock<'_, Self, vfs::New>,
        context: &mut vfs::MountContext<'_, Self, vfs::FillTree>,
    ) -> Result {
        // SAFETY: VFS lends the live context and new superblock to this callback.
        kernel::error::to_result(unsafe { cfs_fill_super(sb.as_raw(), context.as_raw()) })
    }

    fn prepare_unmount(sb: &mut vfs::SuperBlock<'_, Self, vfs::Unmounting>) -> Self::UnmountState {
        // SAFETY: VFS lends the superblock for teardown, including failed mounts.
        NonNull::new(unsafe { cfs_prepare_unmount(sb.as_raw()) })
    }

    fn finish_unmount(state: Self::UnmountState) {
        if let Some(state) = state {
            // SAFETY: Preparation detached workers, and VFS no longer uses this state.
            unsafe { cfs_release_mount(state.as_ptr()) };
        }
    }
}

#[no_mangle]
unsafe extern "C" fn cfs_get_tree(context: *mut vfs::RawFsContext) -> i32 {
    // SAFETY: VFS lends the context exclusively to the sleepable get_tree callback.
    let context = unsafe { vfs::MountContext::<CompressFs>::from_raw(context) };
    let result = context.get_tree_bdev().and_then(|mut context| {
        // SAFETY: A successful get_tree call populated the context's root dentry.
        kernel::error::to_result(unsafe { cfs_check_mounted_options(context.as_raw()) })
    });
    result.map_or_else(|error| error.to_errno(), |()| 0)
}

#[no_mangle]
unsafe extern "C" fn cfs_kill_super(sb: *mut vfs::RawSuperBlock) {
    // SAFETY: VFS invokes kill_sb on the live block-backed superblock.
    unsafe { vfs::kill_block_mount::<CompressFs>(sb) };
}

unsafe extern "C" {
    fn cfs_init_fs_type() -> *mut vfs::RawFileSystemType;
    fn cfs_fill_super(sb: *mut vfs::RawSuperBlock, context: *mut vfs::RawFsContext) -> i32;
    fn cfs_check_mounted_options(context: *mut vfs::RawFsContext) -> i32;
    fn cfs_prepare_unmount(sb: *mut vfs::RawSuperBlock) -> *mut c_void;
    fn cfs_release_mount(state: *mut c_void);
    fn cfs_alloc_zeroed_nofs(len: usize) -> *mut u8;
    fn cfs_recompress_cold(sb: *mut c_void, index: u64, level: u32) -> bool;
    fn cfs_recompress_probe(sb: *mut c_void, index: u64, level: u32) -> i32;
    fn cfs_read_bytes(sb: *mut c_void, offset: u64, dst: *mut u8, len: usize) -> i32;
    fn cfs_account_chunk_cache(sb: *mut c_void, hit: bool);
    fn cfs_account_encode(
        sb: *mut c_void, bytes: usize, old_workspace: usize, workspace: usize, start: u64,
        simple: bool,
    );
    fn cfs_account_paged_raw_deferral(sb: *mut c_void, bytes: usize);
    fn cfs_account_indexed_raw_deferral(sb: *mut c_void, chunks: usize, bytes: usize);
    fn cfs_account_indexed_prepare_payload(sb: *mut c_void, start: u64);
    fn cfs_account_indexed_checkpoint(sb: *mut c_void, start: u64, validation: bool);
    fn cfs_account_indexed_directory_reads(sb: *mut c_void, pages: u64);
    fn cfs_account_indexed_attribute_validation(sb: *mut c_void, pages: u64, reused: bool);
    fn cfs_account_indexed_claim_reuse(sb: *mut c_void);
    fn cfs_account_indexed_claims(sb: *mut c_void, start: u64, reserve: bool);
    fn cfs_account_indexed_sort(sb: *mut c_void, compact: bool, packed: bool);
    fn cfs_account_indexed_retained_merge(sb: *mut c_void, start: u64, used_delta: bool);
    fn cfs_account_write_allocation(sb: *mut c_void, start: u64);
    fn cfs_account_payload_crc(sb: *mut c_void, start: u64, len: usize, failed: bool);
    fn cfs_account_decode(
        sb: *mut c_void, start: u64, len: usize, failed: bool, initialized: bool, simple: bool,
    );
}

fn kernel_crc32(data: &[u8]) -> u32 {
    !checksum::crc32_le(!0, data)
}

#[repr(C)]
struct Entry {
    name: *const u8,
    len: usize,
    size: u64,
    blocks: u64,
    mtime_ns: u64,
    ctime_ns: u64,
    atime_ns: u64,
    index: usize,
    directory: bool,
    mode: u16,
    uid: u32,
    gid: u32,
    parent: u16,
    subdirs: u32,
    links: u32,
}

#[repr(C)]
struct MountInfo {
    image_len: u64,
    free_blocks: u64,
    max_file_size: u64,
    max_extents: usize,
    entries: u32,
    file_slots: u32,
    subdirs: u32,
    max_stored: usize,
    chunk_size: usize,
    write_batch: usize,
    name_max: usize,
}

#[repr(C)]
struct PrefetchHint {
    inode: u64,
    sequence: u64,
    chunk: u32,
    extent: extent_wire::Extent,
}

#[repr(C)]
struct ReadState {
    sb: *mut c_void,
    decoder: *mut zstd::Decoder,
    stored: *mut u8,
    decoded: *mut u8,
    cached_offset: u64,
    cached_id: u64,
    version: u32,
    prefetched: PrefetchHint,
}

impl ReadState {
    fn take_prefetched(&mut self, sequence: u64, key: extent_wire::Key) -> Option<extent_wire::Extent> {
        let inode = core::mem::take(&mut self.prefetched.inode);
        (inode == key.0 && self.prefetched.chunk == key.1 && self.prefetched.sequence == sequence)
            .then_some(self.prefetched.extent)
    }
}

fn status(_: format::Invalid) -> i32 {
    euclean().to_errno()
}

// SAFETY for callbacks: vfs.c supplies live buffers of the stated sizes and
// exclusive out-parameters. Each metadata allocation is immutable while it
// is published. The snapshot lock serializes callbacks with snapshot replacement.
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
            free_blocks: 0,
            max_file_size: 0,
            max_extents: 0,
            entries: image.header.entries as u32,
            file_slots: image.header.entries as u32,
            subdirs: image.validate()?,
            max_stored: format::MAX_STORED,
            chunk_size: CHUNK,
            write_batch: MAX_BATCH_CHUNKS * CHUNK,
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
        ctime_ns: 0,
        atime_ns: 0,
        index,
        directory: record.kind == DIR,
        mode: 0,
        uid: 0,
        gid: 0,
        parent: 0,
        subdirs: 0,
        links: 1,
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

fn seek_extent(view: &View<'_>, index: usize, offset: u64, data: bool) -> Result<u64> {
    let (_, size, _) = view.file(index).map_err(|_| euclean())?;
    if offset >= size {
        return Err(ENXIO);
    }
    let key = (index as u32, (offset / CHUNK as u64) as u32);
    let first = find_index(view.extents, key, |i| Ok(view.extent(i)?.key)).map_err(|_| euclean())?;
    let mut cursor = offset;
    for slot in first..view.extents {
        let mapping = view.extent(slot).map_err(|_| euclean())?;
        if mapping.key.0 != key.0 {
            break;
        }
        let start = u64::from(mapping.key.1) * CHUNK as u64;
        let end = start + u64::from(mapping.extent.visible);
        if end <= cursor {
            continue;
        }
        if data {
            return Ok(cursor.max(start));
        }
        if start > cursor {
            break;
        }
        cursor = end;
    }
    if data {
        Err(ENXIO)
    } else {
        Ok(cursor)
    }
}

#[no_mangle]
unsafe extern "C" fn cfs_seek_extent(
    version: u32,
    metadata: *const u8,
    length: usize,
    pending: *const Prepared,
    index: usize,
    offset: u64,
    data: bool,
) -> i64 {
    // SAFETY: The mount lock pins the selected committed or staged snapshot.
    let bytes = unsafe { slice::from_raw_parts(metadata, length) };
    let bytes = if pending.is_null() {
        bytes
    } else {
        // SAFETY: The mount owns the pending job while this lock is held.
        let pending = unsafe { &*pending };
        let Some(snapshot) = &pending.snapshot else {
            return EIO.to_errno() as i64;
        };
        &snapshot.bytes()[..pending.checkpoint.length]
    };
    View::tables(bytes, u64::MAX, u64::MAX, version)
        .map_err(|_| euclean())
        .and_then(|view| seek_extent(&view, index, offset, data))
        .map_or_else(|error| error.to_errno() as i64, |offset| offset as i64)
}

#[repr(C)]
struct FiemapExtent {
    logical: u64,
    physical: u64,
    length: u64,
    encoded: bool,
    last: bool,
    delalloc: bool,
}

#[no_mangle]
unsafe extern "C" fn cfs_emit_fiemap(
    info: *mut fiemap::RawExtentInfo,
    records: *const FiemapExtent,
    count: u32,
) -> i32 {
    if count == 0 {
        return 0;
    }
    // SAFETY: C passes the exclusive result after dropping the snapshot and inode locks.
    let mut output = unsafe { fiemap::ExtentWriter::from_raw(info) };
    // SAFETY: The C caller keeps the staged allocation live and initialized for count records.
    let records = unsafe { slice::from_raw_parts(records, count as usize) };
    for extent in records {
        let mut flags = fiemap::ExtentFlags::empty();
        if extent.encoded {
            flags |= fiemap::ExtentFlags::ENCODED;
        }
        if extent.delalloc {
            flags |= fiemap::ExtentFlags::DELALLOC | fiemap::ExtentFlags::UNKNOWN;
        }
        if extent.last {
            flags |= fiemap::ExtentFlags::LAST;
        }
        if (extent.physical | extent.length) % disk_v2::BLOCK != 0 {
            flags |= fiemap::ExtentFlags::NOT_ALIGNED;
        }
        match output.emit(extent.logical, extent.physical, extent.length, flags) {
            Ok(fiemap::Emission::Continue) => {}
            Ok(fiemap::Emission::Complete) => break,
            Err(error) => return error.to_errno(),
        }
    }
    0
}

#[no_mangle]
unsafe extern "C" fn cfs_fiemap_fixed(
    version: u32,
    metadata: *const u8,
    length: usize,
    pending: *const Prepared,
    index: usize,
    start: u64,
    end: u64,
    records: *mut FiemapExtent,
    limit: u32,
    count: *mut u32,
) -> i32 {
    let result = (|| -> Result<u32> {
        // SAFETY: C pins the committed metadata under the snapshot lock.
        let bytes = unsafe { slice::from_raw_parts(metadata, length) };
        // SAFETY: The same snapshot lock pins any pending write and its buffers.
        let pending = unsafe { pending.as_ref() };
        let bytes = if let Some(pending) = pending {
            let snapshot = pending.snapshot.as_ref().ok_or(EIO)?;
            &snapshot.bytes()[..pending.checkpoint.length]
        } else {
            bytes
        };
        let view = View::tables(bytes, u64::MAX, u64::MAX, version).map_err(|_| euclean())?;
        let (_, size, _) = view.file(index).map_err(|_| euclean())?;
        let end = end.min(size);
        if start >= end {
            return Ok(0);
        }
        let key = (index as u32, (start / CHUNK as u64) as u32);
        let get_key = |slot| Ok(view.extent(slot)?.key);
        let first = find_index(view.extents, key, get_key).map_err(|_| euclean())?;
        let last = find_index(view.extents, (key.0 + 1, 0), get_key).map_err(|_| euclean())?;
        let mut emitted = 0;
        for slot in first..last {
            let mapping = view.extent(slot).map_err(|_| euclean())?;
            let logical = u64::from(mapping.key.1) * CHUNK as u64;
            let length = u64::from(mapping.extent.visible);
            if logical >= end || (limit != 0 && emitted == limit) {
                break;
            }
            if logical + length <= start {
                continue;
            }
            if limit != 0 {
                let delalloc = pending.is_some_and(|pending| {
                    pending.payloads.iter().any(|payload| payload.record.key == mapping.key)
                });
                // SAFETY: C lends limit records and emitted is less than limit.
                unsafe { records.add(emitted as usize).write(FiemapExtent {
                    logical,
                    physical: if delalloc { 0 } else { mapping.extent.offset },
                    length,
                    encoded: !delalloc && mapping.extent.codec == disk_v2::ZSTD,
                    last: slot + 1 == last,
                    delalloc,
                }) };
            }
            emitted += 1;
        }
        Ok(emitted)
    })();
    match result {
        Ok(value) => {
            // SAFETY: C lends the count slot exclusively.
            unsafe { count.write(value) };
            0
        }
        Err(error) => error.to_errno(),
    }
}

fn v2_entry(
    version: u32,
    bytes: &[u8],
    selector: usize,
    parent: u16,
    query: Option<&[u8]>,
    with_inode_stats: bool,
) -> core::result::Result<Option<Entry>, disk_v2::Invalid> {
    let view = View::tables(bytes, u64::MAX, u64::MAX, version)?;
    let index = match query {
        Some(name) => {
            let mut index = 0;
            while index < view.files
                && (view.parent(index) != parent || view.file(index)?.0 != name)
            {
                index += 1;
            }
            index
        }
        None => selector,
    };
    if index >= view.files {
        return Ok(None);
    }
    let (name, size, mtime_ns) = view.file(index)?;
    let attrs = view.attrs(index)?;
    if view.inode_state(index) == disk_v2::RETIRED || query.is_some_and(|query| name != query) {
        return Ok(None);
    }
    let mut blocks = 0;
    if with_inode_stats && !disk_v2::is_directory(view.inode_state(index)) {
        let owner = |slot| Ok(view.extent(slot)?.key.0);
        let first = find_index(view.extents, index as u32, owner)?;
        let last = find_index(view.extents, index as u32 + 1, owner)?;
        for i in first..last {
            blocks += disk_v2::blocks(view.extent(i)?.extent.stored as u64) / 512;
        }
    }
    Ok(Some(Entry {
        name: name.as_ptr(),
        len: name.len(),
        size,
        blocks,
        mtime_ns,
        ctime_ns: attrs.ctime_ns,
        atime_ns: attrs.atime_ns,
        index,
        directory: disk_v2::is_directory(view.inode_state(index)),
        mode: attrs.mode,
        uid: attrs.uid,
        gid: attrs.gid,
        parent: view.parent(index),
        links: 1,
        subdirs: if with_inode_stats && view.inode_state(index) == disk_v2::DIRECTORY {
            (0..view.files)
                .filter(|&i| {
                    view.inode_state(i) == disk_v2::DIRECTORY
                        && view.parent(i) as usize == index + 1
                })
                .count() as u32
        } else {
            0
        },
    }))
}

#[no_mangle]
unsafe extern "C" fn cfs_seek_paged(
    sb: *mut c_void,
    state: *const u8,
    offset: u64,
    data: bool,
) -> i64 {
    // SAFETY: The file pins the mount and the caller holds the snapshot lock.
    let index = unsafe { &(*state.cast::<PagedMount>()).index };
    let checkpoint = &index.retained.current;
    let result = (|| -> Result<u64> {
        let inode = checkpoint.inode.ok_or(ENXIO)?;
        if offset >= inode.size {
            return Err(ENXIO);
        }
        // Unverified mounts leave the mapped total at zero.
        if index.current_claims.payload.mapped == inode.size {
            return Ok(if data { offset } else { inode.size });
        }
        let geometry = extent_wire::Geometry::new(
            paged_wire::DATA_START, checkpoint.capacity, checkpoint.sequence,
        )?;
        // SAFETY: The file pins the mount and the caller holds the snapshot lock.
        unsafe { seek_extent_tree(sb, checkpoint.extent_root, geometry, 1, inode.size, offset, data) }
    })();
    result.map_or_else(|error| error.to_errno() as i64, |offset| offset as i64)
}

// SAFETY: The caller pins sb and the supplied extent root for the lookup.
unsafe fn seek_extent_tree(
    sb: *mut c_void, root: u64, geometry: extent_wire::Geometry, inode: u64,
    size: u64, offset: u64, data: bool,
) -> Result<u64> {
    const PAGE: usize = extent_wire::PAGE_SIZE;
    let mut scratch = Buffer::new(PAGE * (extent_wire::MAX_LEVEL as usize + 1))?;
    let pages = scratch.bytes_mut().as_chunks_mut::<PAGE>().0;
    extent_wire::seek(root, geometry, inode, size, offset, data, pages, |offset, page| {
        // SAFETY: The caller pins sb and this lookup exclusively lends the page.
        kernel::error::to_result(unsafe { cfs_read_bytes(sb, offset, page.as_mut_ptr(), page.len()) })
    })?.ok_or(ENXIO)
}

fn paged_entry(
    checkpoint: &paged_wire::Checkpoint,
    selector: usize,
    query: Option<&[u8]>,
) -> Option<Entry> {
    let inode = checkpoint.linked_inode()?;
    let name = inode.name();
    if query.map_or(selector != 0, |query| query != name) {
        return None;
    }
    Some(Entry {
        name: name.as_ptr(),
        len: name.len(),
        size: inode.size,
        blocks: inode.allocated_bytes.unwrap_or(0) / 512,
        mtime_ns: 0,
        ctime_ns: 0,
        atime_ns: 0,
        index: 0,
        directory: false,
        mode: 0o444,
        uid: 0,
        gid: 0,
        parent: 0,
        subdirs: 0,
        links: 1,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PagedClaim {
    offset: u64,
    generation: u64,
    inode: u64,
    chunk: u32,
    stored: u32,
    logical: u32,
    visible: u32,
    codec_or_node_kind: u32,
    crc: u32,
}

const _: () = assert!(size_of::<PagedClaim>() <= 48);

impl PagedClaim {
    fn node(offset: u64) -> Self {
        Self::metadata(offset, 0)
    }

    fn metadata(offset: u64, kind: u32) -> Self {
        Self {
            offset, generation: 0, inode: 0, chunk: 0, stored: 0,
            logical: 0, visible: 0, codec_or_node_kind: kind, crc: 0,
        }
    }

    fn payload((inode, chunk): extent_wire::Key, extent: extent_wire::Extent) -> Self {
        Self {
            offset: extent.offset,
            generation: extent.generation,
            inode,
            chunk,
            stored: extent.stored,
            logical: extent.logical,
            visible: extent.visible,
            codec_or_node_kind: extent.codec,
            crc: extent.crc,
        }
    }

    fn trace_payload_arguments(&self, trace: &function_trace::PayloadTrace) {
        if !trace.enabled() {
            return;
        }
        trace.record(line!(), c"argument", c"self.offset", self.offset);
        trace.record(line!(), c"argument", c"self.generation", self.generation);
        trace.record(line!(), c"argument", c"self.inode", self.inode);
        trace.record(line!(), c"argument", c"self.chunk", self.chunk.into());
        trace.record(line!(), c"argument", c"self.stored", self.stored.into());
        trace.record(line!(), c"argument", c"self.logical", self.logical.into());
        trace.record(line!(), c"argument", c"self.visible", self.visible.into());
        trace.record(line!(), c"argument", c"self.codec_or_node_kind", self.codec_or_node_kind.into());
        trace.record(line!(), c"argument", c"self.crc", self.crc.into());
    }

    // Only metadata claims have zero stored length. Every payload was
    // validated by the decoder or constructed by the writer.
    #[track_caller]
    fn is_payload(&self) -> bool {
        self.is_payload_traced(false)
    }

    #[track_caller]
    fn is_payload_traced(&self, follow_parent: bool) -> bool {
        let trace = function_trace::PayloadTrace::begin(false, follow_parent);
        trace.record(line!(), c"before", c"is_payload", 0);
        trace.caller(core::panic::Location::caller());
        self.trace_payload_arguments(&trace);
        let stored = trace.field(line!(), c"read self.stored", || self.stored);
        let result = trace.operation(line!(), c"stored != 0", stored.into(), || {
            let nonzero = stored != 0;
            (nonzero, nonzero.into())
        });
        trace.record(line!(), c"after", c"is_payload", result.into());
        result
    }

    // The same word stores either the codec or the metadata node kind.
    // Payloads and extent-tree nodes both belong to the extent index.
    fn node_kind(&self) -> u32 {
        if self.is_payload() { 0 } else { self.codec_or_node_kind }
    }

    #[track_caller]
    fn as_payload(&self) -> Option<(extent_wire::Key, extent_wire::Extent)> {
        let trace = function_trace::PayloadTrace::begin(true, false);
        trace.record(line!(), c"before", c"as_payload", 0);
        trace.caller(core::panic::Location::caller());
        self.trace_payload_arguments(&trace);
        let has_payload = trace.operation(line!(), c"call is_payload(self)", self.offset, || {
            let result = self.is_payload_traced(trace.enabled());
            (result, result.into())
        });
        let empty = trace.operation(line!(), c"!has_payload", has_payload.into(), || {
            (!has_payload, (!has_payload).into())
        });
        if empty {
            let result = trace.operation(line!(), c"construct None", 0, || (None, 0));
            trace.record(line!(), c"after", c"as_payload", 0);
            return result;
        }
        let key = trace.operation(line!(), c"construct key", 0, || {
            let inode = trace.field(line!(), c"read self.inode", || self.inode);
            let chunk = trace.field(line!(), c"read self.chunk", || self.chunk);
            ((inode, chunk), inode)
        });
        let extent = trace.operation(line!(), c"construct extent", 0, || {
            let extent = extent_wire::Extent {
                offset: trace.field(line!(), c"read self.offset", || self.offset),
                generation: trace.field(line!(), c"read self.generation", || self.generation),
                stored: trace.field(line!(), c"read self.stored", || self.stored),
                logical: trace.field(line!(), c"read self.logical", || self.logical),
                visible: trace.field(line!(), c"read self.visible", || self.visible),
                codec: trace.field(line!(), c"read self.codec_or_node_kind", || self.codec_or_node_kind),
                crc: trace.field(line!(), c"read self.crc", || self.crc),
            };
            (extent, extent.offset)
        });
        let result = trace.operation(line!(), c"construct Some(key, extent)", extent.offset, || {
            (Some((key, extent)), 1)
        });
        trace.record(line!(), c"after", c"as_payload", 1);
        result
    }

    fn allocated(&self) -> u64 {
        self.as_payload().map_or_else(
            || disk_v2::blocks(u64::from(self.stored)).max(extent_wire::PAGE_SIZE as u64),
            |(_, extent)| extent.allocated(),
        )
    }

    fn end(&self) -> u64 {
        self.offset + self.allocated()
    }

    fn same_allocation(&self, other: &Self) -> bool {
        // Truncate can clip visibility without changing the stored frame.
        self.offset == other.offset && self.inode == other.inode
            && self.chunk == other.chunk && self.generation == other.generation
            && self.stored == other.stored && self.logical == other.logical
            && self.codec_or_node_kind == other.codec_or_node_kind && self.crc == other.crc
    }
}

type PagedGaps = KVVec<core::ops::Range<u64>>;

#[derive(Default)]
struct PagedClaims {
    sorted: KVVec<PagedClaim>,
    payload: extent_wire::PayloadTotals,
}

struct PagedIndex {
    retained: paged_wire::Retained,
    current_claims: PagedClaims,
    gaps: PagedGaps,
}

struct PagedMount {
    index: PagedIndex,
    encoder: zstd::Encoder,
    packed: Option<Buffer>,
    write_scratch: Option<Buffer>,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PagedSpace {
    payload: extent_wire::PayloadTotals,
    free_bytes: u64,
    free_ranges: u64,
    largest_free_range: u64,
    retained_payload_bytes: u64,
    retained_metadata_bytes: u64,
}

impl PagedSpace {
    fn add_gap(&mut self, bytes: u64) {
        self.free_bytes += bytes;
        self.free_ranges += u64::from(bytes != 0);
        self.largest_free_range = self.largest_free_range.max(bytes);
    }
}

fn paged_claims(sb: *mut c_void, checkpoint: &paged_wire::Checkpoint) -> Result<PagedClaims> {
    const LEVELS: usize = extent_wire::MAX_LEVEL as usize + 1;
    let mut scratch = Buffer::new(LEVELS * extent_wire::PAGE_SIZE)?;
    let (pages, _) = scratch.bytes_mut().as_chunks_mut::<{ extent_wire::PAGE_SIZE }>();
    let mut claims = PagedClaims::default();
    let geometry = extent_wire::Geometry::new(
        paged_wire::DATA_START, checkpoint.capacity, checkpoint.sequence,
    )?;
    let mut nodes = 0;
    let mut unclaimed = checkpoint.capacity - paged_wire::DATA_START;
    extent_wire::walk_items(
        checkpoint.extent_root,
        geometry,
        pages,
        |offset, page| {
            // SAFETY: Mount owns the block device and the walker lends a writable page.
            kernel::error::to_result(unsafe {
                cfs_read_bytes(sb, offset, page.as_mut_ptr(), page.len())
            })
        },
        |item| -> Result {
            let claim = match item {
                extent_wire::Item::Node(offset) => {
                    nodes += 1;
                    PagedClaim::node(offset)
                }
                extent_wire::Item::Payload(key, extent) => {
                    checkpoint.validate_extent(key, extent)?;
                    let claim = PagedClaim::payload(key, extent);
                    claims.payload.add(extent_wire::PayloadTotals::from_extent(extent))?;
                    claim
                }
            };
            // Every allocation must fit within its own checkpoint even
            // before exact ownership and cross-root sharing are checked.
            unclaimed = unclaimed.checked_sub(claim.allocated()).ok_or(euclean())?;
            claims.sorted.push(claim, GFP_KERNEL).map_err(|_| ENOMEM)?;
            Ok(())
        },
    )?;
    if checkpoint.extent_pages.is_some_and(|pages| pages != nodes)
        || checkpoint.inode.and_then(|inode| inode.allocated_bytes)
            .is_some_and(|bytes| bytes != claims.payload.allocated)
    {
        return Err(euclean());
    }
    sort_paged_claims(&mut claims.sorted);
    if claims.sorted.windows(2).any(|pair| pair[0].end() > pair[1].offset) {
        return Err(euclean());
    }
    Ok(claims)
}

// Core's quicksort can use several KiB per recursive frame for a claim.
// Heap sort keeps kernel stack use constant even for fragmented images.
fn sort_paged_claims(claims: &mut [PagedClaim]) {
    sort_physical_offsets(claims, |claim| claim.offset);
}

fn sort_physical_offsets<T: Copy>(claims: &mut [T], offset: impl Fn(&T) -> u64) {
    fn sift<T: Copy>(claims: &mut [T], mut parent: usize, offset: &impl Fn(&T) -> u64) {
        // Move each child up once, then fill the final slot with the held claim.
        let value = claims[parent];
        while parent < claims.len() / 2 {
            let mut child = 2 * parent + 1;
            if child + 1 < claims.len() && offset(&claims[child]) < offset(&claims[child + 1]) {
                child += 1;
            }
            if offset(&value) >= offset(&claims[child]) {
                break;
            }
            claims[parent] = claims[child];
            parent = child;
        }
        claims[parent] = value;
    }

    if claims.is_sorted_by_key(&offset) {
        return;
    }
    for parent in (0..claims.len() / 2).rev() {
        sift(claims, parent, &offset);
    }
    for end in (1..claims.len()).rev() {
        claims.swap(0, end);
        sift(&mut claims[..end], 0, &offset);
    }
}

fn replace_paged_claims(
    previous: &PagedClaims,
    obsolete: &[u64],
    new_pages: &[u64],
    replaced: Option<PagedClaim>,
    payload: PagedClaim,
) -> Result<PagedClaims> {
    let mut added = [payload; extent_wire::MAX_UPDATE_PAGES + 1];
    for (claim, &offset) in added[1..].iter_mut().zip(new_pages) {
        *claim = PagedClaim::node(offset);
    }
    let added = &mut added[..=new_pages.len()];
    sort_paged_claims(added);

    let expected_removed = obsolete.len() + usize::from(replaced.is_some());
    let capacity = previous.sorted.len().checked_sub(expected_removed)
        .and_then(|kept| kept.checked_add(added.len()))
        .ok_or(euclean())?;
    let mut updated = PagedClaims {
        sorted: KVVec::with_capacity(capacity, GFP_KERNEL)?,
        payload: previous.payload,
    };
    if let Some((_, extent)) = replaced.and_then(|claim| claim.as_payload()) {
        updated.payload.remove(extent_wire::PayloadTotals::from_extent(extent))?;
    }
    let (_, extent) = payload.as_payload().ok_or(euclean())?;
    updated.payload.add(extent_wire::PayloadTotals::from_extent(extent))?;
    let mut added = added.iter().copied().peekable();
    let mut removed = 0;
    for &claim in previous.sorted.iter() {
        if replaced == Some(claim) || (!claim.is_payload() && obsolete.contains(&claim.offset)) {
            removed += 1;
            continue;
        }
        while added.peek().is_some_and(|next| next.offset < claim.offset) {
            updated.sorted.push(added.next().ok_or(euclean())?, GFP_KERNEL).map_err(|_| ENOMEM)?;
        }
        updated.sorted.push(claim, GFP_KERNEL).map_err(|_| ENOMEM)?;
    }
    for claim in added {
        updated.sorted.push(claim, GFP_KERNEL).map_err(|_| ENOMEM)?;
    }

    if removed != expected_removed
        || updated.sorted.windows(2).any(|pair| pair[0].end() > pair[1].offset)
    {
        return Err(euclean());
    }
    Ok(updated)
}

fn merge_paged_claims(
    current: &PagedClaims,
    previous: &[PagedClaim],
    capacity: u64,
    mut gap: impl FnMut(core::ops::Range<u64>) -> Result,
) -> Result<PagedSpace> {
    merge_paged_claims_with_retained(current, previous, capacity, |range, retained| {
        if retained { Ok(()) } else { gap(range) }
    })
}

fn merge_paged_claims_with_retained(
    current: &PagedClaims,
    previous: &[PagedClaim],
    capacity: u64,
    mut range: impl FnMut(core::ops::Range<u64>, bool) -> Result,
) -> Result<PagedSpace> {
    let mut left = &current.sorted[..];
    let mut right = previous;
    let mut space = PagedSpace { payload: current.payload, ..PagedSpace::default() };
    let mut cursor = paged_wire::DATA_START;
    loop {
        let (claim, retained) = match (left, right) {
            ([a, later @ ..], [b, prior @ ..]) if a.offset == b.offset => {
                if !a.same_allocation(b) {
                    return Err(euclean());
                }
                left = later;
                right = prior;
                (a, false)
            }
            ([a, rest @ ..], []) => {
                left = rest;
                (a, false)
            }
            ([a, rest @ ..], [b, ..]) if a.offset < b.offset => {
                left = rest;
                (a, false)
            }
            (_, [prior, rest @ ..]) => {
                right = rest;
                if prior.is_payload() {
                    space.retained_payload_bytes += prior.allocated();
                } else {
                    space.retained_metadata_bytes += prior.allocated();
                }
                (prior, true)
            }
            ([], []) => break,
        };
        if claim.offset < cursor {
            return Err(euclean());
        }
        if cursor < claim.offset {
            range(cursor..claim.offset, false)?;
            space.add_gap(claim.offset - cursor);
        }
        if retained {
            range(claim.offset..claim.end(), true)?;
        }
        cursor = claim.end();
    }
    if cursor < capacity {
        range(cursor..capacity, false)?;
        space.add_gap(capacity - cursor);
    }
    Ok(space)
}

fn paged_write_pages(scratch: &mut Option<Buffer>) -> Result<&mut [extent_wire::Page]> {
    const PAGES: usize = 2 + extent_wire::MAX_LEVEL as usize + extent_wire::MAX_UPDATE_PAGES;
    if scratch.is_none() {
        *scratch = Some(Buffer::new(PAGES * extent_wire::PAGE_SIZE)?);
    }
    let buffer = scratch.as_mut().ok_or(euclean())?;
    Ok(buffer.bytes_mut().as_chunks_mut::<{ extent_wire::PAGE_SIZE }>().0)
}

/// The caller serializes access to the retained state and freezes further
/// writes if the slot outcome is uncertain.
#[no_mangle]
unsafe extern "C" fn cfs_overwrite_paged(
    read_state: *mut ReadState,
    state: *mut u8,
    offset: u64,
    input: *const u8,
    length: usize,
    raw_budget: u64,
    verified_space: *mut PagedSpace,
    failure_stage: *mut u32,
) -> i32 {
    let result = (|| -> Result {
        if !(1..=CHUNK).contains(&length) {
            return Err(EINVAL);
        }
        // SAFETY: The caller holds the snapshot lock exclusively, lends the
        // mounted PagedMount allocation and separate live input and outputs.
        let (mount, input, read_state) = unsafe {
            (&mut *state.cast::<PagedMount>(), slice::from_raw_parts(input, length),
             &mut *read_state)
        };
        let sb = read_state.sb;
        let current = mount.index.retained.current;
        let mut inode = current.inode.ok_or(ENXIO)?;
        let end = offset.checked_add(length as u64).ok_or(EFBIG)?;
        if end > disk_v2::MAX_SIZE {
            return Err(EFBIG);
        }
        let key = (1, (offset / CHUNK as u64) as u32);
        let pages = paged_write_pages(&mut mount.write_scratch)?;
        let (path_pages, staged) = pages.split_at_mut(2 + extent_wire::MAX_LEVEL as usize);
        let [page, sibling, ancestors @ ..] = path_pages else { return Err(euclean()); };
        let read = |offset, page: &mut extent_wire::Page| {
            // SAFETY: The caller pins the mount and the page is writable.
            kernel::error::to_result(unsafe {
                cfs_read_bytes(sb, offset, page.as_mut_ptr(), page.len())
            })
        };
        let geometry = extent_wire::Geometry::new(
            paged_wire::DATA_START, current.capacity, current.sequence,
        )?;
        let path = extent_wire::update_path(
            current.extent_root, geometry, key, true, page, ancestors, read,
        )?;
        let old = path.old();
        if let Some(extent) = old {
            current.validate_extent(key, extent)?;
        }
        let visible = old.map_or(0, |extent| extent.visible as usize);
        let within = (offset % CHUNK as u64) as usize;
        let write_end = within + length;
        if write_end > CHUNK {
            return Err(EINVAL);
        }
        let new_visible = visible.max(write_end);
        let mut merged;
        let input = if within == 0 && length == new_visible {
            input
        } else {
            merged = Buffer::new(new_visible)?;
            if let Some(old) = old {
                // SAFETY: The workspace is exclusive and the extent validated.
                unsafe { fill_paged_chunk(read_state, old)? };
                // SAFETY: The successful read initialized the visible prefix.
                let decoded = unsafe { slice::from_raw_parts(read_state.decoded, visible) };
                merged.bytes_mut()[..visible].copy_from_slice(decoded);
            }
            merged.bytes_mut()[within..write_end].copy_from_slice(input);
            merged.bytes()
        };
        let sequence = current.sequence.checked_add(1).ok_or(ENOSPC)?;
        if mount.packed.is_none() {
            mount.packed = Some(Buffer::new(disk_v2::blocks(format::MAX_STORED as u64) as usize)?);
        }
        let packed = mount.packed.as_mut().ok_or(euclean())?;
        let raw_bytes = disk_v2::blocks(new_visible as u64);
        let defer = raw_bytes > disk_v2::BLOCK
            && raw_bytes / disk_v2::BLOCK + path.required() as u64 <= raw_budget
            && extent_wire::Reservation::plan(
                mount.index.gaps.iter().cloned(), raw_bytes, path.required(),
            ).is_some();
        let stored = if raw_bytes > disk_v2::BLOCK && !defer {
            let start = monotonic::now_ns();
            let old_workspace = mount.encoder.workspace_bytes();
            let result = mount.encoder.encode_chunk(input, packed.bytes_mut());
            // SAFETY: The same caller keeps sb alive for the accounting update.
            unsafe {
                cfs_account_encode(
                    sb, input.len(), old_workspace, mount.encoder.workspace_bytes(), start,
                    matches!(&result, Ok((_, true))),
                )
            };
            result?.0
        } else {
            0
        };
        let (stored, payload_bytes, codec) = if stored != 0 && disk_v2::blocks(stored as u64) < raw_bytes {
            (stored, disk_v2::blocks(stored as u64), disk_v2::ZSTD)
        } else {
            packed.bytes_mut()[..new_visible].copy_from_slice(input);
            (new_visible, raw_bytes, disk_v2::RAW)
        };
        packed.bytes_mut()[stored..payload_bytes as usize].fill(0);
        let payload = &packed.bytes()[..payload_bytes as usize];
        inode.size = inode.size.max(end);
        let replacement = extent_wire::Extent {
            offset: 0, generation: sequence,
            stored: stored as u32, logical: new_visible as u32, visible: new_visible as u32,
            codec, crc: kernel_crc32(&payload[..stored]),
        };
        // SAFETY: C pins the device and serializes publication.
        let space = unsafe {
            publish_paged_extent(sb, &mut mount.index, path, sibling, staged, key, replacement,
                                 inode, payload, failure_stage)?
        };
        if defer {
            // SAFETY: The caller pins sb. Only durable publications count.
            unsafe { cfs_account_paged_raw_deferral(sb, new_visible) };
        }
        // SAFETY: The caller lends the accounting output exclusively.
        unsafe { verified_space.write(space) };
        Ok(())
    })();
    result.map_or_else(|error| error.to_errno(), |()| 0)
}

// SAFETY: The caller pins the device and serializes publication. The payload
// is block padded, and failure_stage is an exclusive output slot.
unsafe fn publish_paged_extent(
    sb: *mut c_void,
    index: &mut PagedIndex,
    path: extent_wire::UpdatePath<'_>,
    sibling: &mut extent_wire::Page,
    staged: &mut [extent_wire::Page],
    key: extent_wire::Key,
    mut replacement: extent_wire::Extent,
    inode: paged_wire::Inode,
    payload: &[u8],
    failure_stage: *mut u32,
) -> Result<PagedSpace> {
    let old = path.old();
    let current = index.retained.current;
    let bytes = disk_v2::blocks(u64::from(replacement.stored));
    if bytes != payload.len() as u64 {
        return Err(euclean());
    }
    let plan = extent_wire::Reservation::plan(
        index.gaps.iter().cloned(), bytes, path.required(),
    ).ok_or(ENOSPC)?;
    replacement.offset = plan.payload_range().start;
    let mut obsolete = [0; extent_wire::MAX_LEVEL as usize + 1];
    let mut obsolete_count = 0;
    let mut offsets = [0; extent_wire::MAX_UPDATE_PAGES];
    let mut count = 1;
    // SAFETY: The caller pins the live device in a sleepable transaction.
    let io = unsafe { BlockIo::from_raw(sb) };
    let extent_root = path.replace(
        replacement, extent_wire::EditGeneration::Successor, plan.metadata(), sibling,
        |offset, page| io.read(offset, page),
        |offset, page| {
            let buffer = staged.get_mut(count - 1).ok_or(euclean())?;
            buffer.copy_from_slice(page);
            offsets[count - 1] = offset;
            count += 1;
            Ok::<_, kernel::error::Error>(())
        },
        |offset| {
            obsolete[obsolete_count] = offset;
            obsolete_count += 1;
        },
    )?;
    if count != plan.metadata().len() + 1 {
        return Err(euclean());
    }
    let updated = paged_wire::Checkpoint {
        extent_root, sequence: replacement.generation, extent_pages: None,
        inode: Some(inode), ..current
    };
    let claims = replace_paged_claims(
        &index.current_claims, &obsolete[..obsolete_count], plan.metadata(),
        old.map(|extent| PagedClaim::payload(key, extent)), PagedClaim::payload(key, replacement),
    )?;
    let mut segments = [WriteSegment::new(replacement.offset, payload); extent_wire::MAX_UPDATE_PAGES + 1];
    for ((segment, &offset), page) in segments[1..count]
        .iter_mut().zip(&offsets[..count - 1]).zip(&staged[..count - 1])
    {
        *segment = WriteSegment::new(offset, page);
    }
    io.write_segments(&segments[..count])?;
    // SAFETY: The same lock and device pin cover publication and installation.
    unsafe { finish_paged(sb, index, updated, Some(claims), sibling, failure_stage) }
}

// SAFETY: The caller pins the block device and serializes publication.
unsafe fn finish_paged(
    sb: *mut c_void,
    index: &mut PagedIndex,
    mut updated: paged_wire::Checkpoint,
    claims: Option<PagedClaims>,
    page: &mut extent_wire::Page,
    failure_stage: *mut u32,
) -> Result<PagedSpace> {
    let mut next = paged_wire::Retained {
        current: updated, previous: Some(index.retained.current), degraded: false,
    };
    let mut gaps = PagedGaps::new();
    // A metadata-only change that keeps the root has the same claims.
    // Truncate already checked and pruned the right edge when shrinking.
    let fresh_claims = if claims.is_some() {
        claims
    } else if updated.extent_root == index.retained.current.extent_root {
        None
    } else {
        Some(paged_claims(sb, &updated)?)
    };
    let space = merge_paged_claims(
        fresh_claims.as_ref().unwrap_or(&index.current_claims),
        &index.current_claims.sorted, updated.capacity,
        |gap| gaps.push(gap, GFP_KERNEL).map_err(|_| ENOMEM),
    )?;
    if let Some(inode) = updated.inode.as_mut() {
        inode.allocated_bytes = Some(space.payload.allocated);
    }
    next.current = updated;
    let mut final_flush = false;
    let mut reached_final_flush = false;
    // SAFETY: The caller pins the live device throughout sleepable publication.
    let io = unsafe { BlockIo::from_raw(sb) };
    if let Err(failure) = paged_wire::publish(&updated, page, |offset, page| {
        io.write(offset, page)
    }, || {
        reached_final_flush = final_flush;
        let result = io.flush(final_flush);
        final_flush = true;
        result
    }) {
        if matches!(failure, paged_wire::PublishFailure::SlotUncertain(_)) {
            let stage = if reached_final_flush { CheckpointStage::FinalFlush } else { CheckpointStage::Slot };
            // SAFETY: The caller lends the status output exclusively.
            unsafe { failure_stage.write(stage as u32) };
        }
        return Err(failure.into_error());
    }
    index.retained = next;
    index.gaps = gaps;
    if let Some(claims) = fresh_claims {
        index.current_claims = claims;
    }
    Ok(space)
}

#[no_mangle]
unsafe extern "C" fn cfs_reclaim_paged(
    sb: *mut c_void,
    metadata: *mut u8,
    verified_space: *mut PagedSpace,
    failure_stage: *mut u32,
) -> i32 {
    // SAFETY: C pins the device and holds the snapshot lock exclusively.
    let mount = unsafe { &mut *metadata.cast::<PagedMount>() };
    let result = (|| -> Result {
        let mut successor = mount.index.retained.current;
        successor.sequence = successor.sequence.checked_add(1).ok_or(ENOSPC)?;
        successor.extent_pages = None;
        let mut scratch = Buffer::new(extent_wire::PAGE_SIZE)?;
        let page: &mut extent_wire::Page = scratch.bytes_mut().try_into().map_err(|_| euclean())?;
        // SAFETY: The device and mount remain pinned through publication.
        let space = unsafe { finish_paged(sb, &mut mount.index, successor, None, page, failure_stage)? };
        // SAFETY: C lends a separate writable accounting output.
        unsafe { verified_space.write(space) };
        Ok(())
    })();
    result.map_or_else(|error| error.to_errno(), |()| 1)
}

#[no_mangle]
unsafe extern "C" fn cfs_unlink_paged(
    sb: *mut c_void,
    state: *mut u8,
    verified_space: *mut PagedSpace,
    failure_stage: *mut u32,
) -> i32 {
    let result = (|| -> Result {
        // SAFETY: C pins the mount and serializes the namespace change.
        let mount = unsafe { &mut *state.cast::<PagedMount>() };
        let mut updated = mount.index.retained.current;
        let mut inode = updated.linked_inode().copied().ok_or(ENXIO)?;
        inode.orphan = true;
        updated.inode = Some(inode);
        updated.sequence = updated.sequence.checked_add(1).ok_or(ENOSPC)?;
        updated.extent_pages = None;
        let mut scratch = Buffer::new(extent_wire::PAGE_SIZE)?;
        let page = scratch.bytes_mut().try_into().map_err(|_| euclean())?;
        // SAFETY: The mount stays pinned and locked through publication.
        let space = unsafe { finish_paged(sb, &mut mount.index, updated, None, page, failure_stage)? };
        // SAFETY: C lends the separate accounting slot exclusively.
        unsafe { verified_space.write(space) };
        Ok(())
    })();
    result.map_or_else(|error| error.to_errno(), |()| 0)
}

#[no_mangle]
unsafe extern "C" fn cfs_retire_paged_orphan(
    sb: *mut c_void,
    state: *mut u8,
    verified_space: *mut PagedSpace,
    failure_stage: *mut u32,
) -> i32 {
    let result = (|| -> Result<i32> {
        // SAFETY: C pins the mount and holds the snapshot lock exclusively.
        let mount = unsafe { &mut *state.cast::<PagedMount>() };
        let current = mount.index.retained.current;
        if !current.inode.is_some_and(|inode| inode.orphan) {
            return Ok(0);
        }
        let updated = paged_wire::Checkpoint {
            sequence: current.sequence.checked_add(1).ok_or(ENOSPC)?,
            inode: None, extent_root: 0, extent_pages: None, ..current
        };
        let mut scratch = Buffer::new(extent_wire::PAGE_SIZE)?;
        let page = scratch.bytes_mut().try_into().map_err(|_| euclean())?;
        // SAFETY: C pins the device and serializes publication. The old
        // orphan root remains protected by the retained checkpoint.
        let space = unsafe {
            finish_paged(sb, &mut mount.index, updated, Some(PagedClaims::default()), page,
                         failure_stage)?
        };
        // SAFETY: The caller lends the separate accounting slot exclusively.
        unsafe { verified_space.write(space) };
        Ok(1)
    })();
    result.unwrap_or_else(|error| error.to_errno())
}

#[no_mangle]
unsafe extern "C" fn cfs_name_paged(
    sb: *mut c_void,
    state: *mut u8,
    name: *const u8,
    length: usize,
    create: bool,
    verified_space: *mut PagedSpace,
    failure_stage: *mut u32,
) -> i32 {
    let result = (|| -> Result {
        // SAFETY: VFS pins the name and holds the snapshot lock exclusively.
        let (mount, name) = unsafe {
            (&mut *state.cast::<PagedMount>(), slice::from_raw_parts(name, length))
        };
        let mut updated = mount.index.retained.current;
        let old = match (create, updated.inode) {
            (true, None) if updated.extent_root == 0 => None,
            (true, None) => return Err(euclean()),
            (true, Some(_)) => return Err(ENOSPC),
            (false, Some(inode)) => Some(inode),
            (false, None) => return Err(ENXIO),
        };
        let mut inode = paged_wire::Inode::from_parts(name, old.map_or(0, |inode| inode.size))
            .map_err(|_| EINVAL)?;
        inode.allocated_bytes = old.and_then(|inode| inode.allocated_bytes);
        updated.inode = Some(inode);
        updated.sequence = updated.sequence.checked_add(1).ok_or(ENOSPC)?;
        updated.extent_pages = None;
        let mut scratch = Buffer::new(extent_wire::PAGE_SIZE)?;
        let page: &mut extent_wire::Page = scratch.bytes_mut().try_into().map_err(|_| euclean())?;
        // SAFETY: VFS pins the device and serializes the transaction.
        let space = unsafe { finish_paged(sb, &mut mount.index, updated, None, page, failure_stage)? };
        // SAFETY: The caller lends the accounting output exclusively.
        unsafe { verified_space.write(space) };
        Ok(())
    })();
    result.map_or_else(|error| error.to_errno(), |()| 0)
}

#[no_mangle]
unsafe extern "C" fn cfs_truncate_paged(
    sb: *mut c_void,
    state: *mut u8,
    size: u64,
    verified_space: *mut PagedSpace,
    failure_stage: *mut u32,
) -> i32 {
    let result = (|| -> Result {
        if size > disk_v2::MAX_SIZE {
            return Err(EFBIG);
        }
        // SAFETY: The caller holds the snapshot lock exclusively.
        let mount = unsafe { &mut *state.cast::<PagedMount>() };
        let current = mount.index.retained.current;
        let mut inode = current.inode.ok_or(ENXIO)?;
        let mut updated = current;
        updated.sequence = current.sequence.checked_add(1).ok_or(ENOSPC)?;
        updated.extent_pages = None;
        let mut scratch = Buffer::new(extent_wire::PAGE_SIZE)?;
        let page: &mut extent_wire::Page = scratch.bytes_mut().try_into().map_err(|_| euclean())?;
        if size < inode.size {
            let geometry = extent_wire::Geometry::new(
                paged_wire::DATA_START, current.capacity, current.sequence,
            )?;
            let read = |offset, page: &mut extent_wire::Page| {
                // SAFETY: The live device and writable page are borrowed for this call.
                kernel::error::to_result(unsafe {
                    cfs_read_bytes(sb, offset, page.as_mut_ptr(), page.len())
                })
            };
            let mut needed = 0;
            let planned_root = extent_wire::prune(
                current.extent_root, geometry, size, page, read,
                |old, _| { needed += 1; Ok::<_, kernel::error::Error>(old) },
            )?;
            let mut reservations = [0; extent_wire::MAX_LEVEL as usize + 1];
            if needed == 0 {
                updated.extent_root = planned_root;
            } else {
                let mut reserved = 0;
                let free_pages = mount.index.gaps.iter()
                    .flat_map(|gap| gap.clone().step_by(extent_wire::PAGE_SIZE));
                for address in free_pages.take(needed) {
                    reservations[reserved] = address;
                    reserved += 1;
                }
                if reserved != needed {
                    return Err(ENOSPC);
                }
                let staged = paged_write_pages(&mut mount.write_scratch)?;
                let mut count = 0;
                updated.extent_root = extent_wire::prune(
                    current.extent_root, geometry, size, page, read, |_, page| {
                        let address = *reservations[..needed].get(count).ok_or(euclean())?;
                        extent_wire::write_relocated_page(page, address, &mut |_, relocated| {
                            staged[count].copy_from_slice(relocated);
                            Ok::<_, kernel::error::Error>(())
                        })?;
                        count += 1;
                        Ok::<_, kernel::error::Error>(address)
                    },
                )?;
                if count != needed {
                    return Err(euclean());
                }
                let mut segments = [WriteSegment::new(0, &[]); extent_wire::MAX_LEVEL as usize + 1];
                for ((segment, &address), page) in segments.iter_mut()
                    .zip(&reservations[..count]).zip(&staged[..count])
                {
                    *segment = WriteSegment::new(address, page);
                }
                // SAFETY: C pins the live device for the sleepable transaction.
                let io = unsafe { BlockIo::from_raw(sb) };
                io.write_segments(&segments[..count])?;
            }
            inode.allocated_bytes = None;
        }
        inode.size = size;
        updated.inode = Some(inode);
        // SAFETY: C pins the device and serializes the transaction.
        let space = unsafe { finish_paged(sb, &mut mount.index, updated, None, page, failure_stage)? };
        // SAFETY: The caller lends the accounting output exclusively.
        unsafe { verified_space.write(space) };
        Ok(())
    })();
    result.map_or_else(|error| error.to_errno(), |()| 0)
}

impl From<extent_wire::ReplaceError> for kernel::error::Error {
    fn from(error: extent_wire::ReplaceError) -> Self {
        match error {
            extent_wire::ReplaceError::Missing => ENXIO,
            extent_wire::ReplaceError::NoSpace => ENOSPC,
        }
    }
}

#[no_mangle]
unsafe extern "C" fn cfs_reject_conflicting_formats(
    sb: *mut c_void,
    capacity: u64,
    readonly: bool,
    magic: u64,
) -> i32 {
    let result = (|| -> Result {
        const SIZE: usize = extent_wire::PAGE_SIZE;
        if capacity < (2 * SIZE) as u64 {
            return Ok(());
        }
        // C copied the first eight disk bytes into the integer without interpreting them.
        let Some(first) = CheckpointFamily::recognize(&magic.to_ne_bytes()) else {
            return Ok(());
        };
        let mut alternate = [0u8; 8];
        // SAFETY: C pins the live device for the sleepable mount callback.
        let io = unsafe { BlockIo::from_raw(sb) };
        let read = io.read(SIZE as u64, &mut alternate);
        if let Err(error) = read {
            return if readonly { Ok(()) } else { Err(error) };
        }
        let Some(second) = CheckpointFamily::recognize(&alternate) else {
            return Ok(());
        };
        if first == second {
            return Ok(());
        }
        // Each format's loader validates matching headers. Only competing
        // families need complete header validation at this stage.
        let mut scratch = Buffer::new(SIZE)?;
        for (slot, family) in [(0, first), (1, second)] {
            if let Err(error) = io.read(slot * SIZE as u64, scratch.bytes_mut()) {
                return if readonly { Ok(()) } else { Err(error) };
            }
            if !family.intact(scratch.bytes().try_into().map_err(|_| euclean())?, slot) {
                return Ok(());
            }
        }
        Err(euclean())
    })();
    result.map_or_else(|error| error.to_errno(), |_| 0)
}

#[no_mangle]
unsafe extern "C" fn cfs_load_paged(
    sb: *mut c_void,
    capacity: u64,
    metadata: *mut *mut u8,
    length: *mut usize,
    info: *mut MountInfo,
    uuid: *mut [u8; 16],
    sequence: *mut u64,
    degraded: *mut bool,
    verified_space: *mut PagedSpace,
    writable: bool,
) -> i32 {
    let result = (|| -> Result {
        let mut left = Buffer::new(extent_wire::PAGE_SIZE)?;
        let mut right = Buffer::new(extent_wire::PAGE_SIZE)?;
        // SAFETY: C pins the live device for the sleepable mount callback.
        let io = unsafe { BlockIo::from_raw(sb) };
        io.read(0, left.bytes_mut())?;
        io.read(extent_wire::PAGE_SIZE as u64, right.bytes_mut())?;
        let alternate_blank = right.bytes().iter().all(|&byte| byte == 0);
        let decode = |buffer: &Buffer, slot| {
            paged_wire::Checkpoint::decode_wire(buffer.bytes().try_into().map_err(|_| euclean())?,
                                                slot, capacity).map_err(kernel::error::Error::from)
        };
        let retained = paged_wire::Retained::select(
            decode(&left, 0).ok(),
            decode(&right, 1).ok(),
            alternate_blank,
        )?;
        let newest = retained.current;
        let older = retained.previous;
        let scratch: &mut extent_wire::Page = left.bytes_mut().try_into().map_err(|_| euclean())?;
        let mut validate_root = |checkpoint: &paged_wire::Checkpoint| -> Result {
            if checkpoint.extent_root == 0 {
                return Ok(());
            }
            let geometry = extent_wire::Geometry::new(
                paged_wire::DATA_START, checkpoint.capacity, checkpoint.sequence,
            )?;
            let reference = extent_wire::NodeRef {
                offset: checkpoint.extent_root,
                ..Default::default()
            };
            let root = extent_wire::read_node(scratch, reference, geometry, &mut |offset, page| {
                // SAFETY: Mount owns the live block device and page scratch.
                kernel::error::to_result(unsafe {
                    cfs_read_bytes(sb, offset, page.as_mut_ptr(), page.len())
                })
            })?;
            if root.level == 0 {
                let mut allocated = 0;
                for row in root.rows() {
                    let extent = extent_wire::extent(
                        row, geometry,
                    )?;
                    checkpoint.validate_extent(extent_wire::key(row), extent)?;
                    allocated += u64::from(extent.stored)
                        .next_multiple_of(extent_wire::PAGE_SIZE as u64);
                }
                if checkpoint.inode.and_then(|inode| inode.allocated_bytes)
                    .is_some_and(|bytes| bytes != allocated)
                    || checkpoint.extent_pages.is_some_and(|pages| pages != 1)
                {
                    return Err(euclean());
                }
            }
            Ok(())
        };
        let retained = match validate_root(&newest) {
            Ok(()) => match older.as_ref().map(&mut validate_root).transpose() {
                Err(error) if error == euclean() => paged_wire::Retained {
                    current: newest,
                    previous: None,
                    degraded: true,
                },
                Err(error) => return Err(error),
                Ok(_) => retained,
            },
            Err(error) if error == euclean() => {
                let previous = older.ok_or(error)?;
                validate_root(&previous)?;
                paged_wire::Retained {
                    current: previous,
                    previous: None,
                    degraded: true,
                }
            }
            Err(error) => return Err(error),
        };
        let checkpoint = retained.current;
        let degraded_mount = retained.degraded;
        let entries = u32::from(checkpoint.linked_inode().is_some());
        let mut gaps = PagedGaps::new();
        let mut current_claims = PagedClaims::default();
        let space = if verified_space.is_null() {
            None
        } else {
            if degraded_mount {
                return Err(euclean());
            }
            let current = paged_claims(sb, &checkpoint)?;
            let previous = retained.previous.as_ref()
                .map(|checkpoint| paged_claims(sb, checkpoint)).transpose()?;
            let space = merge_paged_claims(
                &current, previous.as_ref().map_or(&[], |claims| &claims.sorted[..]),
                checkpoint.capacity,
                |gap| {
                    if writable {
                        gaps.push(gap, GFP_KERNEL).map_err(|_| ENOMEM)?;
                    }
                    Ok(())
                },
            )?;
            if writable {
                current_claims = current;
            } else {
                current_claims.payload = current.payload;
            }
            Some(space)
        };
        let free_blocks = if let Some(space) = &space {
            space.free_bytes / extent_wire::PAGE_SIZE as u64
        } else if alternate_blank && checkpoint.sequence == 0 {
            checkpoint.fresh_free_blocks().unwrap_or(0)
        } else {
            0
        };
        let state = KBox::new(PagedMount {
            index: PagedIndex { retained, current_claims, gaps },
            encoder: zstd::Encoder::default(),
            packed: None,
            write_scratch: None,
        }, GFP_KERNEL)?;
        // SAFETY: C lends distinct aligned result slots and takes ownership of
        // the mount state through the pointer returned here.
        unsafe {
            info.write(MountInfo {
                image_len: checkpoint.capacity,
                free_blocks,
                max_file_size: disk_v2::MAX_SIZE,
                max_extents: 0,
                entries,
                file_slots: 1,
                subdirs: 0,
                max_stored: format::MAX_STORED,
                chunk_size: CHUNK,
                write_batch: 0,
                name_max: format::NAME_MAX,
            });
            metadata.write(KBox::into_raw(state).cast());
            length.write(size_of::<PagedMount>());
            uuid.write(checkpoint.uuid);
            sequence.write(checkpoint.sequence);
            degraded.write(degraded_mount);
            if let Some(space) = space {
                verified_space.write(space);
            }
        }
        Ok(())
    })();
    result.map_or_else(|error| error.to_errno(), |()| 0)
}

#[no_mangle]
unsafe extern "C" fn cfs_drop_paged(state: *mut u8) {
    // SAFETY: Teardown runs after the VFS releases all borrows of the
    // allocation. The pointer came from KBox::into_raw in cfs_load_paged.
    unsafe { drop(KBox::from_raw(state.cast::<PagedMount>())) };
}

#[no_mangle]
unsafe extern "C" fn cfs_paged_totals(state: *const u8, logical: *mut u64, allocated: *mut u64) -> u32 {
    // SAFETY: The caller pins the decoded checkpoint under the snapshot lock and
    // supplies distinct writable result slots.
    unsafe {
        let retained = &(*state.cast::<PagedMount>()).index.retained;
        let checkpoint = &retained.current;
        logical.write(checkpoint.inode.map_or(0, |inode| inode.size));
        allocated.write(checkpoint.inode.map_or(0, |inode| {
            inode.allocated_bytes.unwrap_or(u64::MAX)
        }));
        1 + u32::from(retained.previous.is_some())
    }
}

#[no_mangle]
unsafe extern "C" fn cfs_entry(
    version: u32,
    bytes: *const u8,
    length: usize,
    selector: usize,
    parent: u16,
    name: *const u8,
    with_inode_stats: bool,
    out: *mut Entry,
) -> i32 {
    let query = if name.is_null() {
        None
    } else {
        // SAFETY: The lookup name is a live qstr with selector bytes.
        Some(unsafe { slice::from_raw_parts(name, selector) })
    };
    let result = if version == PAGED_VERSION {
        // SAFETY: The paged mount published an aligned paged mount state protected by the snapshot lock.
        let checkpoint = unsafe { &(*bytes.cast::<PagedMount>()).index.retained.current };
        Ok(paged_entry(checkpoint, selector, query))
    } else {
        // SAFETY: For the flat formats, C supplies length live wire bytes.
        let bytes = unsafe { slice::from_raw_parts(bytes, length) };
        if version >= 2 {
            v2_entry(version, bytes, selector, parent, query, with_inode_stats)
                .map_err(|_| euclean())
        } else {
            Image::open(bytes, u64::MAX)
                .and_then(|image| match query {
                    Some(name) => match image.lookup(name)? {
                        Some(index) => entry(&image, index),
                        None => Ok(None),
                    },
                    None => entry(&image, selector),
                })
                .map_err(|_| euclean())
        }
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
unsafe extern "C" fn cfs_read_span(
    v2: bool,
    state: *mut ReadState,
    bytes: *const u8,
    length: usize,
    index: usize,
    offset: u64,
    span_len: usize,
    snapshot: *mut bool,
    out: *mut *const u8,
) -> isize {
    // SAFETY: C holds the workspace mutex through the subsequent copy. The
    // indexed reader may return the snapshot lock after loading its frame.
    let state = unsafe { &mut *state };
    // SAFETY: The mount allocated both disjoint scratch buffers using MountInfo.
    let result = unsafe {
        if state.version == INDEXED_VERSION {
            indexed::read_span(state, bytes, index, offset, span_len, snapshot)
        } else if state.version == PAGED_VERSION {
            let checkpoint = &(*bytes.cast::<PagedMount>()).index.retained.current;
            paged_read_span(state, checkpoint, index, offset, span_len)
        } else {
            let bytes = slice::from_raw_parts(bytes, length);
            if v2 {
                v2_read_span(state, bytes, index, offset, span_len)
            } else {
                read_span(state, bytes, index, offset, span_len)
            }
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

#[no_mangle]
unsafe extern "C" fn cfs_prefetch_pair(
    state: *mut ReadState,
    version: u32,
    bytes: *const u8,
    length: usize,
    index: usize,
    offset: u64,
    physical: *mut u64,
    next: *mut PrefetchHint,
) -> usize {
    let pair = if version == INDEXED_VERSION {
        // SAFETY: The caller pins indexed metadata and lends the workspace and next hint.
        unsafe { indexed::prefetch_pair(&mut *state, bytes, index, offset, &mut *next) }
    } else if version == PAGED_VERSION {
        // SAFETY: The caller pins the snapshot and exclusively lends both mutable slots.
        unsafe { paged_prefetch_pair(&mut *state, bytes, index, offset, &mut *next) }
    } else {
        // SAFETY: The flat-format mount supplies live metadata.
        let bytes = unsafe { slice::from_raw_parts(bytes, length) };
        if version >= 2 {
            checkpoint_prefetch_pair(version, bytes, index, offset)
        } else {
            packed_prefetch_pair(bytes, index, offset)
        }
    };
    let Some((start, len)) = pair else {
        return 0;
    };
    // SAFETY: The caller exclusively lends space for the payload start.
    unsafe { physical.write(start) };
    len
}

unsafe fn paged_prefetch_pair(
    state: &mut ReadState,
    bytes: *const u8,
    index: usize,
    offset: u64,
    next_hint: &mut PrefetchHint,
) -> Option<(u64, usize)> {
    if index != 0 {
        return None;
    }
    // SAFETY: The caller pins the mount and lends an exclusive read workspace.
    let mount = unsafe { &*bytes.cast::<PagedMount>() };
    let checkpoint = &mount.index.retained.current;
    let inode = checkpoint.inode?;
    checkpoint.validate(checkpoint.capacity).ok()?;
    let geometry = extent_wire::Geometry::new(
        paged_wire::DATA_START, checkpoint.capacity, checkpoint.sequence,
    ).ok()?;
    // SAFETY: The mount pins the root and device throughout the lookup.
    unsafe {
        prefetch_tree_pair(
            state, checkpoint.extent_root, geometry, 1, inode.size, offset, next_hint,
            |chunk, extent| checkpoint.validate_extent((1, chunk), extent).is_ok(),
        )
    }
}

// SAFETY: The caller pins the device and extent root and owns the workspace.
unsafe fn prefetch_tree_pair(
    state: &mut ReadState,
    root: u64,
    geometry: extent_wire::Geometry,
    inode: u64,
    size: u64,
    offset: u64,
    next_hint: &mut PrefetchHint,
    validate: impl Fn(u32, extent_wire::Extent) -> bool,
) -> Option<(u64, usize)> {
    if offset >= size {
        return None;
    }
    let chunk = u32::try_from(offset / CHUNK as u64).ok()?;
    let next = chunk.checked_add(1)?;
    let next_offset = u64::from(next) * CHUNK as u64;
    if next_offset >= size {
        return None;
    }
    // SAFETY: The exclusive workspace owns a buffer large enough for one page.
    let page = unsafe { &mut *state.stored.cast::<extent_wire::Page>() };
    let (first, second) = extent_wire::lookup_pair::<kernel::error::Error>(
        root, geometry, (inode, chunk), page, |at, page| {
            // SAFETY: The device is pinned and the walker lends a full page.
            kernel::error::to_result(unsafe {
                cfs_read_bytes(state.sb, at, page.as_mut_ptr(), page.len())
            })
        },
    ).ok().flatten()?;
    if !validate(chunk, first) || !validate(next, second) {
        return None;
    }
    if next_offset + u64::from(second.visible) > size
        || first.offset + first.allocated() != second.offset
    {
        return None;
    }
    let sequence = geometry.sequence;
    state.prefetched = PrefetchHint { inode, sequence, chunk, extent: first };
    *next_hint = PrefetchHint { inode, sequence, chunk: next, extent: second };
    Some((first.offset, (second.offset - first.offset) as usize + second.stored as usize))
}

fn packed_prefetch_pair(bytes: &[u8], index: usize, offset: u64) -> Option<(u64, usize)> {
    let image = Image::open(bytes, u64::MAX).ok()?;
    let record = image.record(index).ok()?;
    if offset >= record.size {
        return None;
    }
    let chunk = (offset / CHUNK as u64) as usize;
    if chunk + 1 >= record.count {
        return None;
    }
    let first = image.extent(record.first + chunk).ok()?;
    let second = image.extent(record.first + chunk + 1).ok()?;
    (first.offset.checked_add(first.stored as u64)? == second.offset)
        .then_some((first.offset, first.stored + second.stored))
}

fn checkpoint_prefetch_pair(
    version: u32,
    bytes: &[u8],
    index: usize,
    offset: u64,
) -> Option<(u64, usize)> {
    let view = View::tables(bytes, u64::MAX, u64::MAX, version).ok()?;
    let (_, size, _) = view.file(index).ok()?;
    if offset >= size {
        return None;
    }
    let key = (index as u32, (offset / CHUNK as u64) as u32);
    let slot = find_index(view.extents, key, |i| Ok(view.extent(i)?.key)).ok()?;
    let first = view.extent(slot).ok()?;
    let second = view.extent(slot + 1).ok()?;
    if first.key != key
        || second.key != (key.0, key.1.checked_add(1)?)
        || first.extent.end() != second.extent.offset
    {
        return None;
    }
    let len = second.extent.offset - first.extent.offset + u64::from(second.extent.stored);
    Some((first.extent.offset, len as usize))
}

// SAFETY: The state owns live, disjoint scratch buffers and a Zstd workspace.
// The caller must hold exclusive access until it has consumed the returned range.
unsafe fn read_span(
    state: &mut ReadState,
    bytes: &[u8],
    index: usize,
    offset: u64,
    span_len: usize,
) -> Result<(*const u8, usize)> {
    let image = Image::open(bytes, u64::MAX).map_err(|_| euclean())?;
    let record = image.record(index).map_err(|_| euclean())?;
    if offset >= record.size {
        return Ok((state.decoded, 0));
    }
    let chunk = (offset / CHUNK as u64) as usize;
    if chunk >= record.count {
        return Err(euclean());
    }
    let key = record.first + chunk;
    let ext = image.extent(key).map_err(|_| euclean())?;
    let within = (offset % CHUNK as u64) as usize;
    let len = (span_len as u64).min(record.size - offset) as usize;
    if len > ext.logical.saturating_sub(within) {
        return Err(EIO);
    }
    let chunk = ChunkRead {
        id: (key + 1) as u64,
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

unsafe fn v2_read_span(
    state: &mut ReadState,
    bytes: &[u8],
    index: usize,
    offset: u64,
    span_len: usize,
) -> Result<(*const u8, usize)> {
    let view = View::tables(bytes, u64::MAX, u64::MAX, state.version).map_err(|_| euclean())?;
    let (_, size, _) = view.file(index).map_err(|_| euclean())?;
    if offset >= size {
        return Ok((state.decoded, 0));
    }
    let key = (index as u32, (offset / CHUNK as u64) as u32);
    let slot = find_index(view.extents, key, |i| Ok(view.extent(i)?.key)).map_err(|_| euclean())?;
    if slot == view.extents {
        return Ok((state.decoded, 0));
    }
    let range = view.extent(slot).map_err(|_| euclean())?;
    let ext = range.extent;
    let within = (offset % CHUNK as u64) as usize;
    let len = span_len.min((ext.visible as usize).saturating_sub(within));
    if range.key != key || len == 0 {
        return Ok((state.decoded, 0));
    }
    let chunk = ChunkRead {
        id: ext.id,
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

unsafe fn paged_read_span(
    state: &mut ReadState,
    checkpoint: &paged_wire::Checkpoint,
    index: usize,
    offset: u64,
    span_len: usize,
) -> Result<(*const u8, usize)> {
    if index != 0 || checkpoint.inode.is_none_or(|inode| offset >= inode.size) {
        return Ok((state.decoded, 0));
    }
    let key = (1, (offset / CHUNK as u64) as u32);
    let extent = if let Some(extent) = state.take_prefetched(checkpoint.sequence, key) {
        extent
    } else {
        // SAFETY: The exclusive stored workspace contains a metadata page.
        let page = unsafe { &mut *state.stored.cast::<extent_wire::Page>() };
        let Some(extent) = checkpoint.lookup_with_page(key, page, |at, page| {
            // SAFETY: The mount and writable page stay live through the read.
            kernel::error::to_result(unsafe {
                cfs_read_bytes(state.sb, at, page.as_mut_ptr(), page.len())
            })
        })? else {
            return Ok((state.decoded, 0));
        };
        extent
    };
    let within = (offset % CHUNK as u64) as usize;
    let len = span_len.min((extent.visible as usize).saturating_sub(within));
    if len == 0 {
        return Ok((state.decoded, 0));
    }
    // SAFETY: The validated extent fits the workspace and the checkpoint is pinned.
    unsafe { fill_paged_chunk(state, extent)? };
    // SAFETY: A nonempty visible prefix includes the returned start.
    Ok((unsafe { state.decoded.add(within) }, len))
}

// SAFETY: The caller exclusively owns the workspace and the extent is validated.
unsafe fn fill_paged_chunk(state: &mut ReadState, extent: extent_wire::Extent) -> Result {
    // SAFETY: The validated extent fits the exclusive read workspace.
    unsafe { fill_chunk(state, extent.into()) }
}

struct ChunkRead {
    id: u64,
    offset: u64,
    stored: usize,
    logical: usize,
    crc: u32,
    raw: bool,
}

impl From<extent_wire::Extent> for ChunkRead {
    fn from(extent: extent_wire::Extent) -> Self {
        Self {
            id: extent.generation, offset: extent.offset, stored: extent.stored as usize,
            logical: extent.logical as usize, crc: extent.crc, raw: !extent.compressed(),
        }
    }
}

// SAFETY: The state must own live disjoint scratch allocations. The extent
// must have been validated to fit them and a raw extent has equal lengths.
unsafe fn fill_chunk(state: &mut ReadState, ext: ChunkRead) -> Result {
    if unsafe { load_chunk(state, &ext)? } {
        unsafe { decode_loaded_chunk(state, &ext)? };
    }
    Ok(())
}

// SAFETY: The caller pins the extent and exclusively owns sufficiently large scratch.
unsafe fn load_chunk(state: &mut ReadState, ext: &ChunkRead) -> Result<bool> {
    // An allocation keeps its bytes until replaced. Reusing its offset gets a new ID.
    let hit = state.cached_offset == ext.offset && state.cached_id == ext.id;
    // SAFETY: The mount and its atomic counters are live.
    unsafe { cfs_account_chunk_cache(state.sb, hit) };
    if hit {
        return Ok(false);
    }
    // Offset zero is outside every payload range, including generation zero.
    state.cached_offset = 0;
    // Raw payloads already have the logical representation expected by folio
    // fills and recompression. Read and verify them in the decoded buffer.
    let target = if ext.raw { state.decoded } else { state.stored };
    // SAFETY: A mounted block device and sufficiently large scratch are live.
    kernel::error::to_result(unsafe {
        cfs_read_bytes(state.sb, ext.offset, target, ext.stored)
    })?;
    Ok(true)
}

// SAFETY: load_chunk initialized this exact frame in the exclusive workspace.
unsafe fn decode_loaded_chunk(state: &mut ReadState, ext: &ChunkRead) -> Result {
    let target = if ext.raw { state.decoded } else { state.stored };
    // SAFETY: A successful block read initialized exactly ext.stored bytes.
    let stored = unsafe { slice::from_raw_parts(target, ext.stored) };
    let start = monotonic::now_ns();
    let bad_crc = kernel_crc32(stored) != ext.crc;
    // SAFETY: The live mount owns the counters and start uses the same clock.
    unsafe { cfs_account_payload_crc(state.sb, start, stored.len(), bad_crc) };
    if bad_crc {
        return Err(EIO);
    }
    if !ext.raw {
        // SAFETY: The mount owns the decoder and output scratch, which are
        // disjoint from stored and exclusively borrowed under the workspace mutex.
        let (decoder, output) = unsafe {
            (
                &mut *state.decoder,
                slice::from_raw_parts_mut(state.decoded.cast::<MaybeUninit<u8>>(), ext.logical),
            )
        };
        let start = monotonic::now_ns();
        let was_initialized = decoder.initialized();
        let decoded = decoder.decode(stored, output);
        // SAFETY: The mount is live and start came from the matching clock.
        unsafe {
            cfs_account_decode(
                state.sb, start, stored.len(), decoded.is_err(),
                !was_initialized && decoder.initialized(),
                matches!(&decoded, Ok(true)),
            )
        };
        decoded?;
    }
    state.cached_offset = ext.offset;
    state.cached_id = ext.id;
    Ok(())
}

struct Buffer(ZeroedBuffer);

impl Buffer {
    fn new(len: usize) -> Result<Self> {
        ZeroedBuffer::new(len, core::mem::align_of::<Range>().max(8), GFP_KERNEL).map(Self)
    }

    fn new_nofs(len: usize) -> Result<Self> {
        if len > isize::MAX as usize {
            return Err(ENOMEM);
        }
        // SAFETY: The C shim takes a size and returns a zeroed kvfree allocation.
        let base = NonNull::new(unsafe { cfs_alloc_zeroed_nofs(len.max(1)) }).ok_or(ENOMEM)?;
        // SAFETY: The allocation is initialized, uniquely owned, and slice-sized.
        let buffer = Self(unsafe { ZeroedBuffer::from_raw_zeroed(base, len) });
        if buffer.bytes().as_ptr().align_offset(core::mem::align_of::<Range>().max(8)) != 0 {
            return Err(EIO);
        }
        Ok(buffer)
    }

    fn bytes(&self) -> &[u8] {
        self.0.as_slice()
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        self.0.as_mut_slice()
    }

    fn into_raw_parts(self) -> (*mut u8, usize) {
        self.0.into_raw_parts()
    }

    fn ranges(&mut self) -> &mut [Range] {
        let bytes = self.bytes_mut();
        // SAFETY: Range contains only integers, and both constructors ensure
        // its alignment. The returned slice stays within the allocation.
        unsafe {
            slice::from_raw_parts_mut(bytes.as_mut_ptr().cast(), bytes.len() / size_of::<Range>())
        }
    }
}

struct Root {
    checkpoint: Checkpoint,
    data: Buffer,
    sorted: Buffer,
}

fn load_root(
    io: &BlockIo<'_>, device: u64, slot: u64, header: &mut Buffer, readonly: bool,
) -> Result<Option<Root>> {
    io.read(slot * disk_v2::BLOCK, header.bytes_mut())?;
    let header = header.bytes().try_into().map_err(|_| EIO)?;
    let Ok(checkpoint) = Checkpoint::decode(header, slot, u64::MAX) else {
        return Ok(None);
    };
    if checkpoint.capacity > device {
        // A temporarily shortened partition must not turn a newer durable
        // checkpoint into writable free space.
        return if readonly { Ok(None) } else { Err(euclean()) };
    }
    let mut data = Buffer::new(checkpoint.length)?;
    io.read(checkpoint.bank(), data.bytes_mut())?;
    let Ok(view) = View::open(data.bytes(), &checkpoint) else {
        return Ok(None);
    };
    let mut sorted = Buffer::new(view.extents * size_of::<Range>())?;
    if view.validate(checkpoint.version, sorted.ranges(), |_| {}).is_err() {
        return Ok(None);
    }
    Ok(Some(Root {
        checkpoint,
        data,
        sorted,
    }))
}

fn select_v2(io: &BlockIo<'_>, device: u64, readonly: bool) -> Result<(Root, Option<Root>, bool)> {
    if device < disk_v2::DATA + disk_v2::BLOCK {
        return Err(euclean());
    }
    let mut header = Buffer::new(disk_v2::BLOCK as usize)?;
    let mut read_error = false;
    let mut load = |slot, header: &mut Buffer| match load_root(io, device, slot, header, readonly) {
        Err(error) if readonly && error == EIO => {
            read_error = true;
            Ok(None)
        }
        result => result,
    };
    let first = load(0, &mut header)?;
    let second = load(1, &mut header)?;
    let blank_alternate =
        !read_error && second.is_none() && header.bytes().iter().all(|&byte| byte == 0);
    match (first, second) {
        (Some(mut a), Some(mut b)) => {
            if a.checkpoint.uuid != b.checkpoint.uuid
                || a.checkpoint.version != b.checkpoint.version
                || a.checkpoint.sequence.abs_diff(b.checkpoint.sequence) != 1
                || (a.checkpoint.sequence > b.checkpoint.sequence
                    && a.checkpoint.capacity < b.checkpoint.capacity)
                || (b.checkpoint.sequence > a.checkpoint.sequence
                    && b.checkpoint.capacity < a.checkpoint.capacity)
            {
                return Err(euclean());
            }
            let left = View::tables(
                a.data.bytes(),
                a.checkpoint.capacity,
                a.checkpoint.sequence,
                a.checkpoint.version,
            )
            .map_err(|_| euclean())?;
            let right = View::tables(
                b.data.bytes(),
                b.checkpoint.capacity,
                b.checkpoint.sequence,
                b.checkpoint.version,
            )
            .map_err(|_| euclean())?;
            disk_v2::validate_retained(
                a.checkpoint.version,
                &left,
                a.sorted.ranges(),
                &right,
                b.sorted.ranges(),
            )
            .map_err(|_| euclean())?;
            Ok(if a.checkpoint.sequence > b.checkpoint.sequence {
                (a, Some(b), false)
            } else {
                (b, Some(a), false)
            })
        }
        (Some(root), None) => {
            let degraded = root.checkpoint.sequence != 0 || !blank_alternate;
            Ok((root, None, degraded))
        }
        (None, Some(root)) => Ok((root, None, true)),
        (None, None) if read_error => Err(EIO),
        (None, None) => Err(euclean()),
    }
}

#[no_mangle]
unsafe extern "C" fn cfs_load_v2(
    sb: *mut c_void,
    device: u64,
    readonly: bool,
    metadata: *mut *mut u8,
    length: *mut usize,
    info: *mut MountInfo,
    commit: *mut CommitState,
) -> i32 {
    let result = (|| -> Result {
        // SAFETY: C pins the live device for the sleepable mount callback.
        let io = unsafe { BlockIo::from_raw(sb) };
        let (mut root, mut previous, degraded) = select_v2(&io, device, readonly)?;
        let capacity = root.checkpoint.capacity;
        let allocation = allocation_space(
            root.sorted.ranges(),
            previous.as_mut().map_or(&[], |root| root.sorted.ranges()),
            capacity,
            root.checkpoint.version,
        );
        let view = View::tables(
            root.data.bytes(),
            capacity,
            root.checkpoint.sequence,
            root.checkpoint.version,
        )
        .map_err(|_| euclean())?;
        let mount = MountInfo {
            image_len: capacity,
            max_file_size: disk_v2::MAX_SIZE,
            max_extents: disk_v2::max_extents(root.checkpoint.version),
            free_blocks: allocation.free_blocks,
            entries: view.files as u32,
            file_slots: if root.checkpoint.version >= 3 {
                disk_v2::MAX_FILES as u32
            } else {
                view.files as u32
            },
            subdirs: (0..view.files)
                .filter(|&i| view.inode_state(i) == disk_v2::DIRECTORY && view.parent(i) == 0)
                .count() as u32,
            max_stored: format::MAX_STORED,
            chunk_size: CHUNK,
            write_batch: MAX_BATCH_CHUNKS * CHUNK,
            name_max: format::NAME_MAX,
        };
        let (data, data_len) = root.data.into_raw_parts();
        let mut retained = CommitState {
            uuid: root.checkpoint.uuid,
            sequence: root.checkpoint.sequence,
            allocation,
            previous: core::ptr::null_mut(),
            previous_len: 0,
            inactive: core::ptr::null_mut(),
            inactive_len: 0,
            frozen: false,
            degraded,
            version: root.checkpoint.version,
            current_ranges: RangeIndex::from_buffer(root.sorted),
            previous_ranges: RangeIndex::empty(),
        };
        if let Some(previous) = previous {
            retained.previous_ranges = RangeIndex::from_buffer(previous.sorted);
            (retained.previous, retained.previous_len) = previous.data.into_raw_parts();
        }
        // SAFETY: C lends the result slots exclusively and assumes ownership
        // of the returned metadata allocation on success.
        unsafe {
            info.write(mount);
            commit.write(retained);
            metadata.write(data);
            length.write(data_len);
        }
        Ok(())
    })();
    result.map_or_else(|e| e.to_errno(), |()| 0)
}

#[repr(C)]
struct RangeIndex {
    base: *mut u8,
    count: usize,
}

impl RangeIndex {
    fn empty() -> Self {
        Self {
            base: core::ptr::null_mut(),
            count: 0,
        }
    }

    fn from_buffer(buffer: Buffer) -> Self {
        let (base, len) = buffer.into_raw_parts();
        Self { base, count: len / size_of::<Range>() }
    }

    fn ranges(&self) -> &[Range] {
        if self.count == 0 {
            return &[];
        }
        // SAFETY: Nonempty indexes are transferred from validated Buffer
        // allocations. CommitState owns them for the borrow's duration.
        unsafe { slice::from_raw_parts(self.base.cast(), self.count) }
    }
}

#[repr(C)]
struct CommitState {
    uuid: [u8; 16],
    sequence: u64,
    allocation: AllocationSpace,
    previous: *mut u8,
    previous_len: usize,
    inactive: *mut u8,
    inactive_len: usize,
    frozen: bool,
    degraded: bool,
    version: u32,
    current_ranges: RangeIndex,
    previous_ranges: RangeIndex,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct WriteResult {
    size: u64,
    blocks: u64,
    free_blocks: u64,
    reserved_blocks: u64,
    accepted: usize,
}

struct Payload {
    record: Range,
    data: Buffer,
}

type Payloads = KVec<Payload>;

struct Change {
    snapshot: Buffer,
    len: usize,
    size: u64,
    accepted: usize,
    payloads: Payloads,
}

fn build_snapshot(
    bytes: &[u8],
    view: &View<'_>,
    index: usize,
    payloads: &Payloads,
    new_extents: usize,
    size: u64,
    mtime_ns: u64,
    data_changed: bool,
) -> Result<(Buffer, usize)> {
    let table = view.file_offset(view.files);
    let len = bytes.len() + new_extents * disk_v2::EXTENT;
    let mut snapshot = Buffer::new(disk_v2::blocks(len as u64) as usize)?;
    let out = snapshot.bytes_mut();
    out[..table].copy_from_slice(&bytes[..table]);
    disk_v2::put(
        out,
        4,
        disk_v2::extent_count_word(view.file_width, view.extents + new_extents).to_le_bytes(),
    );
    disk_v2::put(out, view.file_offset(index), size.to_le_bytes());
    disk_v2::put(out, view.file_offset(index) + 8, mtime_ns.to_le_bytes());
    if data_changed && view.file_width >= disk_v2::TIMED_FILE {
        disk_v2::put(
            out,
            view.file_offset(index) + disk_v2::OWNED_FILE,
            mtime_ns.to_le_bytes(),
        );
    }

    let mut old_at = table;
    let mut out_at = table;
    for payload in payloads {
        let record = &payload.record;
        let slot = find_index(view.extents, record.key, |i| Ok(view.extent(i)?.key))
            .map_err(|_| euclean())?;
        let next = table + slot * disk_v2::EXTENT;
        let unchanged = bytes.get(old_at..next).ok_or(euclean())?;
        let row_at = out_at + unchanged.len();
        out.get_mut(out_at..row_at)
            .ok_or(euclean())?
            .copy_from_slice(unchanged);
        out_at = row_at + disk_v2::EXTENT;
        record.encode(out.get_mut(row_at..out_at).ok_or(euclean())?);
        let replaces = slot < view.extents
            && view.extent(slot).map_err(|_| euclean())?.key == record.key;
        old_at = next + usize::from(replaces) * disk_v2::EXTENT;
    }
    let remaining = bytes.get(old_at..).ok_or(euclean())?;
    let tail = out.get_mut(out_at..len).ok_or(euclean())?;
    if tail.len() != remaining.len() {
        return Err(euclean());
    }
    tail.copy_from_slice(remaining);
    Ok((snapshot, len))
}

/// # Safety
///
/// The caller must pin the live device in a sleepable context.
unsafe fn write_blocks(sb: *mut c_void, offset: u64, data: &[u8]) -> Result {
    // SAFETY: The caller guarantees the live device and sleepable context.
    unsafe { BlockIo::from_raw(sb) }.write(offset, data)
}

#[no_mangle]
unsafe extern "C" fn cfs_prepare_file(
    state: *mut ReadState,
    commit: *const CommitState,
    capacity: u64,
    metadata: *const u8,
    length: usize,
    index: usize,
    offset: u64,
    input: *const u8,
    len: usize,
    hole_end: u64,
    mtime_ns: u64,
    output: *mut WriteResult,
    pending: *mut *mut Prepared,
) -> i32 {
    // SAFETY: C holds its snapshot lock and supplies the live metadata, input,
    // scratch, and exclusive result slots for the full operation.
    let (state, commit, bytes) = unsafe {
        (
            &mut *state,
            &*commit,
            slice::from_raw_parts(metadata, length),
        )
    };
    let result = (|| -> Result {
        if commit.frozen {
            return Err(EIO);
        }
        let sequence = commit.sequence.checked_add(1).ok_or(EFBIG)?;
        let view =
            View::tables(bytes, capacity, commit.sequence, commit.version).map_err(|_| euclean())?;
        let (_, old_size, _) = view.file(index).map_err(|_| euclean())?;
        let change = if hole_end != 0 {
            build_punch(
                state,
                commit,
                &view,
                bytes,
                index,
                offset..hole_end,
                old_size,
                mtime_ns,
                sequence,
                capacity,
            )?
        } else if input.is_null() {
            if offset > disk_v2::MAX_SIZE {
                return Err(EFBIG);
            }
            let (snapshot, len) = build_pruned_snapshot(
                bytes,
                &view,
                index,
                offset,
                mtime_ns,
                |mut record, base| {
                    if base >= offset {
                        return Ok(None);
                    }
                    record.extent.visible =
                        (offset - base).min(u64::from(record.extent.visible)) as u32;
                    Ok(Some(record))
                },
            )?;
            Change {
                snapshot,
                len,
                size: offset,
                accepted: 0,
                payloads: Payloads::new(),
            }
        } else {
            // SAFETY: C supplies a live initialized input buffer of len bytes.
            let input = unsafe { slice::from_raw_parts(input, len) };
            // SAFETY: The caller holds the snapshot lock and the scratch is live.
            unsafe {
                build_write(
                    state, commit, bytes, &view, index, offset, input, mtime_ns, old_size,
                    sequence, capacity,
                )?
            }
        };
        let prepared = prepare_snapshot(commit, capacity, bytes, index, change)?;
        let written = prepared.written;
        let boxed = KBox::new(prepared, GFP_KERNEL)?;
        // SAFETY: C assumes ownership of the box and owns the result slot.
        unsafe { pending.write(KBox::into_raw(boxed)) };
        // SAFETY: C exclusively lends this write result slot.
        unsafe { output.write(written) };
        Ok(())
    })();
    result.map_or_else(|e| e.to_errno(), |()| 0)
}

struct Prepared {
    checkpoint: Checkpoint,
    block: Buffer,
    snapshot: Option<Buffer>,
    ranges: Option<Buffer>,
    payloads: Payloads,
    allocation: AllocationSpace,
    written: WriteResult,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AllocationSpace {
    start: u64,
    free_blocks: u64,
    ranges: u64,
    largest: u64,
}

fn allocation_space(
    current: &[Range],
    previous: &[Range],
    capacity: u64,
    version: u32,
) -> AllocationSpace {
    let mut stats = AllocationSpace {
        start: capacity,
        free_blocks: 0,
        ranges: 0,
        largest: 0,
    };
    for (start, length) in
        disk_v2::free_ranges(current, previous, capacity, disk_v2::data_start(version))
    {
        stats.start = stats.start.min(start);
        stats.free_blocks += length / disk_v2::BLOCK;
        stats.ranges += 1;
        stats.largest = stats.largest.max(length);
    }
    stats
}

fn prepare_snapshot(
    commit: &CommitState,
    capacity: u64,
    previous_bytes: &[u8],
    index: usize,
    change: Change,
) -> Result<Prepared> {
    let Change {
        snapshot,
        len,
        size,
        accepted,
        payloads,
    } = change;
    let sequence = commit.sequence.checked_add(1).ok_or(EFBIG)?;
    let checkpoint = Checkpoint {
        version: commit.version,
        uuid: commit.uuid,
        capacity,
        sequence,
        length: len,
        snapshot_crc: kernel_crc32(&snapshot.bytes()[..len]),
    };
    let mut block = Buffer::new(disk_v2::BLOCK as usize)?;
    checkpoint.encode_into(block.bytes_mut().try_into().map_err(|_| EIO)?);
    // The checksum was just computed over this immutable buffer. Validate
    // the table and ranges without re-reading every byte for the same CRC.
    let candidate = View::tables(&snapshot.bytes()[..len], capacity, sequence, commit.version)
        .map_err(|_| euclean())?;
    let mut ranges = Buffer::new(candidate.extents * size_of::<Range>())?;
    let mut blocks = 0;
    let mut account = |entry: &Range| {
        if entry.key.0 as usize == index {
            blocks += disk_v2::blocks(u64::from(entry.extent.stored)) / 512;
        }
    };
    let unchanged_extents = payloads.is_empty()
        && View::tables(previous_bytes, capacity, commit.sequence, commit.version)
            .map_err(|_| euclean())?
            .extent_table() == candidate.extent_table();
    if unchanged_extents {
        candidate
            .validate_rows(commit.version, |_, row| account(&row))
            .map_err(|_| euclean())?;
        let retained = commit.current_ranges.ranges();
        if retained.len() != candidate.extents {
            return Err(euclean());
        }
        ranges.ranges().copy_from_slice(retained);
    } else {
        candidate
            .validate(commit.version, ranges.ranges(), account)
            .map_err(|_| euclean())?;
    }
    // The new and current indexes describe the same allocations when the
    // extent table is unchanged. The older generation still rotates out.
    let previous = if unchanged_extents {
        &[]
    } else {
        commit.current_ranges.ranges()
    };
    let allocation = allocation_space(ranges.ranges(), previous, capacity, commit.version);
    let reserved_blocks = payloads
        .iter()
        .map(|payload| payload.data.bytes().len() as u64 / disk_v2::BLOCK)
        .sum();
    Ok(Prepared {
        checkpoint,
        block,
        snapshot: Some(snapshot),
        ranges: Some(ranges),
        payloads,
        allocation,
        written: WriteResult {
            size,
            blocks,
            free_blocks: allocation.free_blocks,
            reserved_blocks,
            accepted,
        },
    })
}

// Error stages are reported as integers in system.compressfs.stats.
#[repr(u32)]
enum CheckpointStage {
    Validate = 1,
    Payload,
    Metadata,
    Preflush,
    Slot,
    FinalFlush,
    Install,
}

// SAFETY: The caller supplies a live superblock, pins both retained roots,
// and reserves the prepared allocations.
unsafe fn write_prepared(
    sb: *mut c_void,
    commit: &CommitState,
    prepared: &Prepared,
    stage: &mut CheckpointStage,
) -> Result {
    let checkpoint = &prepared.checkpoint;
    let snapshot = prepared.snapshot.as_ref().ok_or(EIO)?;
    let len = checkpoint.length;

    // SAFETY: The caller pins the live device and can sleep during commit.
    let io = unsafe { BlockIo::from_raw(sb) };
    if !prepared.payloads.is_empty() {
        *stage = CheckpointStage::Payload;
        let mut segments = [WriteSegment::new(0, &[]); MAX_BATCH_CHUNKS];
        for (segment, payload) in segments.iter_mut().zip(prepared.payloads.iter()) {
            *segment = WriteSegment::new(payload.record.extent.offset, payload.data.bytes());
        }
        io.write_segments(&segments[..prepared.payloads.len()])?;
    }
    *stage = CheckpointStage::Metadata;
    let padded = &snapshot.bytes()[..disk_v2::blocks(len as u64) as usize];
    if commit.inactive.is_null() {
        io.write(checkpoint.bank(), padded)?;
    } else {
        // The inactive image is the checkpoint two generations behind
        // current. Its bank is the one selected by the next checkpoint.
        // SAFETY: The caller pins inactive metadata for the duration of commit.
        let old = unsafe { slice::from_raw_parts(commit.inactive, commit.inactive_len) };
        for run in disk_v2::changed_bank_runs(old, padded) {
            io.write(checkpoint.bank() + run.start as u64, &padded[run])?;
        }
    }
    *stage = CheckpointStage::Preflush;
    io.flush(false)?;
    *stage = CheckpointStage::Slot;
    io.write(checkpoint.slot() * disk_v2::BLOCK, prepared.block.bytes())?;
    *stage = CheckpointStage::FinalFlush;
    io.flush(true)?;
    Ok(())
}

// SAFETY: The replacement is durable and the snapshot lock is exclusive.
unsafe fn install_prepared(
    commit: &mut CommitState,
    metadata: *mut *mut u8,
    length: *mut usize,
    prepared: &mut Prepared,
) -> Result {
    let checkpoint = &prepared.checkpoint;
    let len = checkpoint.length;
    let snapshot = prepared.snapshot.take().ok_or(EIO)?;
    let current_ranges = RangeIndex::from_buffer(prepared.ranges.take().ok_or(EIO)?);
    let (snapshot, _) = snapshot.into_raw_parts();
    // SAFETY: No slice is used after changing the metadata. The previous
    // buffer is retired under the lock, and ownership of snapshot transfers to C.
    unsafe {
        ZeroedBuffer::free_raw(commit.inactive);
        if commit.version >= 4 {
            commit.inactive = commit.previous;
            commit.inactive_len = commit.previous_len;
        } else {
            ZeroedBuffer::free_raw(commit.previous);
        }
        ZeroedBuffer::free_raw(commit.previous_ranges.base);
        commit.previous = *metadata;
        commit.previous_len = *length;
        *metadata = snapshot;
        *length = len;
    }
    commit.previous_ranges = core::mem::replace(&mut commit.current_ranges, current_ranges);
    commit.sequence = checkpoint.sequence;
    commit.allocation = prepared.allocation;
    commit.frozen = false;
    commit.degraded = false;
    Ok(())
}

fn append_file(bytes: &[u8], view: &View<'_>, name: &[u8], entry: &Entry) -> Result<Change> {
    if !format::valid_name(name) || entry.index > view.files {
        return Err(EINVAL);
    }
    let files = view.files + usize::from(entry.index == view.files);
    if files > disk_v2::MAX_FILES {
        return Err(ENOSPC);
    }
    let old_table = view.file_offset(view.files);
    let width = view.file_width.max(disk_v2::OWNED_FILE);
    let new_table = 8 + files * width;
    let len = new_table + bytes.len() - old_table;
    let mut snapshot = Buffer::new(disk_v2::blocks(len as u64) as usize)?;
    let out = snapshot.bytes_mut();
    disk_v2::put(out, 0, (files as u32).to_le_bytes());
    disk_v2::put(
        out,
        4,
        disk_v2::extent_count_word(width, view.extents).to_le_bytes(),
    );
    for i in 0..view.files {
        if view.parent(i) == entry.parent && view.file(i).map_err(|_| euclean())?.0 == name {
            return Err(EEXIST);
        }
        let old = view.file_offset(i);
        let at = 8 + i * width;
        out[at..at + view.file_width].copy_from_slice(&bytes[old..old + view.file_width]);
        if view.inode_state(i) != disk_v2::RETIRED {
            view.attrs(i)
                .map_err(|_| euclean())?
                .encode(&mut out[at..at + width]);
        }
    }
    let at = 8 + entry.index * width;
    let row = &mut out[at..at + width];
    row.fill(0);
    disk_v2::put(row, 8, entry.mtime_ns.to_le_bytes());
    row[16] = name.len() as u8;
    row[17] = if entry.directory {
        disk_v2::DIRECTORY
    } else {
        0
    };
    disk_v2::put(row, 18, entry.parent.to_le_bytes());
    row[24..24 + name.len()].copy_from_slice(name);
    disk_v2::FileAttrs {
        mode: entry.mode,
        uid: entry.uid,
        gid: entry.gid,
        ctime_ns: entry.mtime_ns,
        atime_ns: 0,
    }
    .encode(row);
    out[new_table..len].copy_from_slice(&bytes[old_table..]);
    Ok(Change {
        snapshot,
        len,
        size: 0,
        accepted: 0,
        payloads: Payloads::new(),
    })
}

fn orphan_name(bytes: &mut [u8], at: usize) {
    bytes[at + 16] = 0;
    bytes[at + 17] = if bytes[at + 17] == disk_v2::DIRECTORY {
        disk_v2::ORPHAN_DIR
    } else {
        disk_v2::ORPHAN
    };
    bytes[at + 18..at + 20].fill(0);
    bytes[at + 24..at + disk_v2::FILE].fill(0);
}

fn check_empty_directory(view: &View<'_>, index: usize) -> Result {
    if view.inode_state(index) == disk_v2::DIRECTORY
        && (0..view.files).any(|i| usize::from(view.parent(i)) == index + 1)
    {
        return Err(enotempty());
    }
    Ok(())
}

fn rename_file(
    bytes: &[u8],
    view: &View<'_>,
    name: &[u8],
    index: usize,
    parent: u16,
    target: Option<usize>,
    exchange: bool,
) -> Result<Change> {
    if !format::valid_name(name) || index >= view.files {
        return Err(EINVAL);
    }
    let (old_name, size, _) = view.file(index).map_err(|_| euclean())?;
    if let Some(other) = target {
        if other == index
            || view.file(other).map_err(|_| euclean())?.0 != name
            || view.parent(other) != parent
        {
            return Err(euclean());
        }
        if !exchange {
            check_empty_directory(view, other)?;
        }
    } else {
        for i in 0..view.files {
            if i != index
                && view.parent(i) == parent
                && view.file(i).map_err(|_| euclean())?.0 == name
            {
                return Err(EEXIST);
            }
        }
    }
    let len = bytes.len();
    let mut snapshot = Buffer::new(disk_v2::blocks(len as u64) as usize)?;
    let out = snapshot.bytes_mut();
    out[..len].copy_from_slice(bytes);
    let mut set_name = |index, name: &[u8], parent: u16| {
        let at = view.file_offset(index);
        out[at + 16] = name.len() as u8;
        disk_v2::put(out, at + 18, parent.to_le_bytes());
        let field = &mut out[at + 24..at + disk_v2::FILE];
        field.fill(0);
        field[..name.len()].copy_from_slice(name);
    };
    set_name(index, name, parent);
    if let Some(other) = target {
        if exchange {
            set_name(other, old_name, view.parent(index));
        } else {
            orphan_name(out, view.file_offset(other));
        }
    }
    Ok(Change {
        snapshot,
        len,
        size,
        accepted: 0,
        payloads: Payloads::new(),
    })
}

#[no_mangle]
unsafe extern "C" fn cfs_retired_slots(
    version: u32,
    metadata: *const u8,
    length: usize,
    first: *mut usize,
) -> i32 {
    // SAFETY: The snapshot lock pins the validated metadata buffer and C
    // lends the optional result slot exclusively.
    let bytes = unsafe { slice::from_raw_parts(metadata, length) };
    let Ok(view) = View::tables(bytes, u64::MAX, u64::MAX, version) else {
        return euclean().to_errno();
    };
    let mut count = 0;
    for index in 0..view.files {
        if view.inode_state(index) == disk_v2::RETIRED {
            if count == 0 && !first.is_null() {
                // SAFETY: The non-null result slot is exclusively borrowed.
                unsafe { first.write(index) };
            }
            count += 1;
        }
    }
    count
}

#[no_mangle]
unsafe extern "C" fn cfs_prepare_name(
    commit: *const CommitState,
    capacity: u64,
    metadata: *const u8,
    length: usize,
    entry: *const Entry,
    other: usize,
    exchange: bool,
    output: *mut *mut Prepared,
) -> i32 {
    // SAFETY: C keeps the committed roots pinned and lends the VFS entry.
    let (commit, bytes, entry) =
        unsafe { (&*commit, slice::from_raw_parts(metadata, length), &*entry) };
    let result = (|| -> Result {
        if commit.frozen {
            return Err(EIO);
        }
        let view =
            View::tables(bytes, capacity, commit.sequence, commit.version).map_err(|_| euclean())?;
        // SAFETY: The dentry name remains immutable under the VFS directory lock.
        let name = if entry.len == 0 {
            &[]
        } else {
            unsafe { slice::from_raw_parts(entry.name, entry.len) }
        };
        let change = if name.is_empty() {
            let (old_name, size, _) = view.file(entry.index).map_err(|_| euclean())?;
            if old_name.is_empty() {
                return Err(euclean());
            }
            check_empty_directory(&view, entry.index)?;
            let len = bytes.len();
            let mut snapshot = Buffer::new(disk_v2::blocks(len as u64) as usize)?;
            snapshot.bytes_mut()[..len].copy_from_slice(bytes);
            orphan_name(snapshot.bytes_mut(), view.file_offset(entry.index));
            Change {
                snapshot,
                len,
                size,
                accepted: 0,
                payloads: Payloads::new(),
            }
        } else if entry.index == view.files
            || (entry.index < view.files && view.inode_state(entry.index) == disk_v2::RETIRED)
        {
            append_file(bytes, &view, name, entry)?
        } else {
            rename_file(
                bytes,
                &view,
                name,
                entry.index,
                entry.parent,
                (other != usize::MAX).then_some(other),
                exchange,
            )?
        };
        let prepared = prepare_snapshot(commit, capacity, bytes, entry.index, change)?;
        let boxed = KBox::new(prepared, GFP_KERNEL)?;
        // SAFETY: C owns the result slot and takes ownership of the prepared job.
        unsafe { output.write(KBox::into_raw(boxed)) };
        Ok(())
    })();
    result.map_or_else(|e| e.to_errno(), |()| 0)
}

#[no_mangle]
unsafe extern "C" fn cfs_prepare_orphans(
    commit: *const CommitState,
    capacity: u64,
    metadata: *const u8,
    length: usize,
    ready: *const u8,
    count_ready: usize,
    output: *mut *mut Prepared,
) -> i32 {
    // SAFETY: C holds the snapshot lock and pins the committed root.
    let (commit, bytes) = unsafe { (&*commit, slice::from_raw_parts(metadata, length)) };
    let result = (|| -> Result {
        let view =
            View::tables(bytes, capacity, commit.sequence, commit.version).map_err(|_| euclean())?;
        let selected = if ready.is_null() {
            None
        } else {
            // SAFETY: The caller lends an immutable selection of this length.
            Some(unsafe { slice::from_raw_parts(ready, count_ready) })
        };
        let reap = |i| {
            disk_v2::is_orphan(view.inode_state(i))
                && selected.is_none_or(|keys| keys.get(i).copied().unwrap_or(0) != 0)
        };
        if !(0..view.files).any(reap) {
            return Ok(());
        }
        let table = view.file_offset(view.files);
        let mut snapshot = Buffer::new(disk_v2::blocks(bytes.len() as u64) as usize)?;
        let out = snapshot.bytes_mut();
        out[..table].copy_from_slice(&bytes[..table]);
        for i in 0..view.files {
            if reap(i) {
                let at = view.file_offset(i);
                out[at..at + view.file_width].fill(0);
                out[at + 17] = disk_v2::RETIRED;
            }
        }
        // Extents are grouped by inode key. Copy surviving byte spans
        // between reaped owners, including empty or adjacent owners.
        let owner = |slot| Ok(view.extent(slot)?.key.0);
        let mut read = table;
        let mut write = table;
        for i in (0..view.files).filter(|&i| reap(i)) {
            let first = find_index(view.extents, i as u32, owner).map_err(|_| euclean())?;
            let end = find_index(view.extents, i as u32 + 1, owner).map_err(|_| euclean())?;
            let start = table + first * disk_v2::EXTENT;
            let kept = &bytes[read..start];
            out[write..write + kept.len()].copy_from_slice(kept);
            write += kept.len();
            read = table + end * disk_v2::EXTENT;
        }
        let tail = &bytes[read..];
        let len = write + tail.len();
        out[write..len].copy_from_slice(tail);
        let count = (len - table) / disk_v2::EXTENT;
        disk_v2::put(
            out,
            4,
            disk_v2::extent_count_word(view.file_width, count).to_le_bytes(),
        );
        let change = Change {
            snapshot,
            len,
            size: 0,
            accepted: 0,
            payloads: Payloads::new(),
        };
        let prepared = prepare_snapshot(commit, capacity, bytes, usize::MAX, change)?;
        let boxed = KBox::new(prepared, GFP_KERNEL)?;
        // SAFETY: C owns the result slot and takes ownership of the prepared job.
        unsafe { output.write(KBox::into_raw(boxed)) };
        Ok(())
    })();
    result.map_or_else(|e| e.to_errno(), |()| 0)
}

#[no_mangle]
unsafe extern "C" fn cfs_prepare_orphan_rotation(
    commit: *const CommitState,
    capacity: u64,
    metadata: *const u8,
    length: usize,
    output: *mut *mut Prepared,
) -> i32 {
    // SAFETY: C holds the snapshot lock and pins both committed roots.
    let commit = unsafe { &*commit };
    let result = (|| -> Result {
        if commit.previous.is_null() {
            return Ok(());
        }
        // SAFETY: Both committed roots live through preparation.
        let (bytes, previous) = unsafe {
            (
                slice::from_raw_parts(metadata, length),
                slice::from_raw_parts(commit.previous, commit.previous_len),
            )
        };
        let current =
            View::tables(bytes, capacity, commit.sequence, commit.version).map_err(|_| euclean())?;
        let previous = View::tables(previous, capacity, commit.sequence - 1, commit.version)
            .map_err(|_| euclean())?;
        let mut pinned = false;
        for slot in 0..previous.extents {
            let key = previous.extent(slot).map_err(|_| euclean())?.key.0 as usize;
            if previous.inode_state(key) == disk_v2::ORPHAN
                && current.inode_state(key) == disk_v2::RETIRED
            {
                pinned = true;
                break;
            }
        }
        if !pinned {
            return Ok(());
        }

        // Republish the current namespace in a new bank. Until that commit
        // succeeds, the older root still owns the retired orphan's blocks.
        let len = bytes.len();
        let mut snapshot = Buffer::new(disk_v2::blocks(len as u64) as usize)?;
        snapshot.bytes_mut()[..len].copy_from_slice(bytes);
        let change = Change {
            snapshot,
            len,
            size: 0,
            accepted: 0,
            payloads: Payloads::new(),
        };
        let prepared = prepare_snapshot(commit, capacity, bytes, usize::MAX, change)?;
        let boxed = KBox::new(prepared, GFP_KERNEL)?;
        // SAFETY: C owns the result slot and takes ownership of the prepared job.
        unsafe { output.write(KBox::into_raw(boxed)) };
        Ok(())
    })();
    result.map_or_else(|e| e.to_errno(), |()| 0)
}

#[no_mangle]
unsafe extern "C" fn cfs_prepare_attrs(
    commit: *const CommitState,
    capacity: u64,
    metadata: *const u8,
    length: usize,
    entry: *const Entry,
    output: *mut *mut Prepared,
) -> i32 {
    // SAFETY: C keeps the committed roots pinned and lends the VFS entry.
    let (commit, bytes, entry) =
        unsafe { (&*commit, slice::from_raw_parts(metadata, length), &*entry) };
    let result = (|| -> Result {
        if commit.frozen {
            return Err(EIO);
        }
        let view =
            View::tables(bytes, capacity, commit.sequence, commit.version).map_err(|_| euclean())?;
        let (_, size, _) = view.file(entry.index).map_err(|_| euclean())?;
        let old_table = view.file_offset(view.files);
        let width = disk_v2::ATIME_FILE;
        let new_table = 8 + view.files * width;
        let len = bytes.len() - old_table + new_table;
        let mut snapshot = Buffer::new(disk_v2::blocks(len as u64) as usize)?;
        let out = snapshot.bytes_mut();
        out[..4].copy_from_slice(&bytes[..4]);
        disk_v2::put(
            out,
            4,
            disk_v2::extent_count_word(width, view.extents).to_le_bytes(),
        );
        for i in 0..view.files {
            let old = view.file_offset(i);
            let at = 8 + i * width;
            let row = &mut out[at..at + width];
            row[..disk_v2::FILE].copy_from_slice(&bytes[old..old + disk_v2::FILE]);
            if view.inode_state(i) == disk_v2::RETIRED {
                continue;
            }
            let attrs = if i == entry.index {
                disk_v2::put(row, 8, entry.mtime_ns.to_le_bytes());
                disk_v2::FileAttrs {
                    mode: entry.mode,
                    uid: entry.uid,
                    gid: entry.gid,
                    ctime_ns: entry.ctime_ns,
                    atime_ns: entry.atime_ns,
                }
            } else {
                view.attrs(i).map_err(|_| euclean())?
            };
            attrs.encode(row);
        }
        out[new_table..len].copy_from_slice(&bytes[old_table..]);
        let change = Change {
            snapshot,
            len,
            size,
            accepted: 0,
            payloads: Payloads::new(),
        };
        let prepared = prepare_snapshot(commit, capacity, bytes, entry.index, change)?;
        let boxed = KBox::new(prepared, GFP_KERNEL)?;
        // SAFETY: C owns the result slot and takes ownership of the prepared job.
        unsafe { output.write(KBox::into_raw(boxed)) };
        Ok(())
    })();
    result.map_or_else(|e| e.to_errno(), |()| 0)
}

#[no_mangle]
unsafe extern "C" fn cfs_write_pending(
    sb: *mut c_void,
    commit: *const CommitState,
    pending: *const Prepared,
    stage_out: *mut u32,
) -> i32 {
    // SAFETY: C keeps the prepared job alive and gates every publisher
    // until this worker returns. Readers only borrow these objects.
    let (commit, pending) = unsafe { (&*commit, &*pending) };
    let mut stage = CheckpointStage::Validate;
    let result = if commit.frozen
        || commit.sequence.checked_add(1) != Some(pending.checkpoint.sequence)
    {
        Err(EIO)
    } else {
        // SAFETY: The live job pins the roots and reserves its allocations.
        unsafe { write_prepared(sb, commit, pending, &mut stage) }
    };
    if result.is_ok() {
        stage = CheckpointStage::Install;
    }
    // SAFETY: C lends its local output slot exclusively for the call.
    unsafe { stage_out.write(stage as u32) };
    result.map_or_else(|error| error.to_errno(), |()| 0)
}

#[no_mangle]
unsafe extern "C" fn cfs_apply_pending(
    commit: *mut CommitState,
    metadata: *mut *mut u8,
    length: *mut usize,
    pending: *mut Prepared,
    free_blocks: *mut u64,
) -> i32 {
    // SAFETY: C holds the snapshot lock and owns a live, exclusive pending box.
    let result = unsafe { install_prepared(&mut *commit, metadata, length, &mut *pending) };
    match result {
        Ok(()) => {
            // SAFETY: C owns the result slot and the pending box still lives.
            unsafe { free_blocks.write((*pending).written.free_blocks) };
            0
        }
        Err(error) => error.to_errno(),
    }
}

#[no_mangle]
unsafe extern "C" fn cfs_drop_pending(pending: *mut Prepared) {
    // SAFETY: C transfers its unique ownership after removing the job from
    // the mount, so no live overlay can refer to it.
    unsafe { drop(KBox::from_raw(pending)) };
}

#[no_mangle]
unsafe extern "C" fn cfs_pending_span(
    pending: *const Prepared,
    index: usize,
    offset: u64,
    span_len: usize,
    out: *mut *const u8,
) -> isize {
    // SAFETY: The mount lock pins the pending job through the folio copy.
    let pending = unsafe { &*pending };
    if offset >= pending.written.size {
        return -1;
    }
    let chunk = (offset / CHUNK as u64) as u32;
    let Some(payload) = pending
        .payloads
        .iter()
        .find(|payload| payload.record.key == (index as u32, chunk))
    else {
        return -1;
    };
    let within = (offset % CHUNK as u64) as usize;
    let visible = payload.record.extent.visible as usize;
    let len = span_len.min(visible.saturating_sub(within));
    // SAFETY: C owns the output slot and the mount lock pins the payload.
    unsafe {
        out.write(
            payload
                .data
                .bytes()
                .get(within..)
                .map_or(payload.data.bytes().as_ptr(), |v| v.as_ptr()),
        );
    }
    len as isize
}

// SAFETY: The snapshot lock protects all live scratch and retained metadata.
unsafe fn build_write(
    state: &mut ReadState,
    commit: &CommitState,
    bytes: &[u8],
    view: &View<'_>,
    index: usize,
    offset: u64,
    input: &[u8],
    mtime_ns: u64,
    old_size: u64,
    sequence: u64,
    capacity: u64,
) -> Result<Change> {
    let end = offset
        .checked_add(input.len() as u64)
        .filter(|&end| end <= disk_v2::MAX_SIZE)
        .ok_or(EFBIG)?;
    if end == offset {
        return Err(EIO);
    }
    let chunks = (input.len() + (offset % CHUNK as u64) as usize)
        .div_ceil(CHUNK)
        .min(MAX_BATCH_CHUNKS);
    let current = commit.current_ranges.ranges();
    let previous = commit.previous_ranges.ranges();
    let allocation_start = commit.allocation.start;
    let mut scan = None;
    let mut reserved = [Range::default(); MAX_BATCH_CHUNKS];
    let mut payloads = Payloads::with_capacity(chunks, GFP_KERNEL)?;
    let mut accepted = 0;
    let mut reserved_len = 0;
    let mut new_extents = 0;
    for _ in 0..chunks {
        if accepted == input.len() {
            break;
        }
        let at = offset + accepted as u64;
        let within = (at % CHUNK as u64) as usize;
        let base = at - within as u64;
        let key = (index as u32, (base / CHUNK as u64) as u32);
        let count = (input.len() - accepted).min(CHUNK - within);
        let slot =
            find_index(view.extents, key, |i| Ok(view.extent(i)?.key)).map_err(|_| euclean())?;
        let old = if slot == view.extents {
            None
        } else {
            let record = view.extent(slot).map_err(|_| euclean())?;
            (record.key == key).then_some(record.extent)
        };
        if old.is_none() && view.extents + new_extents == disk_v2::max_extents(commit.version) {
            break;
        }
        let logical = (old_size.max(at + count as u64) - base).min(CHUNK as u64) as usize;
        let length = logical as u64;
        let started = monotonic::now_ns();
        let scan = scan.get_or_insert_with(|| {
            disk_v2::AllocationScan::new(current, previous, capacity, allocation_start)
        });
        let placement = if scan.can_continue(length) {
            scan.reserve(length)
        } else {
            // Only the final chunk of a crossing write can be shorter.
            disk_v2::allocate(
                [current, previous, &reserved[..reserved_len]],
                capacity,
                length,
                allocation_start,
            )
        };
        // SAFETY: The snapshot lock pins the mounted superblock.
        unsafe { cfs_account_write_allocation(state.sb, started) };
        let Some(physical) = placement else {
            break;
        };
        let mut payload = Buffer::new(disk_v2::blocks(logical as u64) as usize)?;
        if let Some(ext) = old {
            let preserved = (ext.visible as usize).min(logical);
            let prefix = within.min(preserved);
            let suffix = (within + count).min(preserved);
            if prefix != 0 || suffix < preserved {
                let chunk = ChunkRead {
                    id: ext.id,
                    offset: ext.offset,
                    stored: ext.stored as usize,
                    logical: ext.logical as usize,
                    crc: ext.crc,
                    raw: ext.codec == disk_v2::RAW,
                };
                // SAFETY: The lock protects scratch and the old committed root.
                unsafe { fill_chunk(state, chunk)? };
                // SAFETY: The preceding decode initialized the visible prefix.
                let decoded = unsafe { slice::from_raw_parts(state.decoded, preserved) };
                let data = payload.bytes_mut();
                data[..prefix].copy_from_slice(&decoded[..prefix]);
                data[suffix..preserved].copy_from_slice(&decoded[suffix..]);
            }
        }
        payload.bytes_mut()[within..within + count]
            .copy_from_slice(&input[accepted..accepted + count]);
        let record = Range {
            key,
            extent: disk_v2::Extent {
                offset: physical,
                id: sequence,
                stored: logical as u32,
                logical: logical as u32,
                visible: logical as u32,
                codec: disk_v2::RAW,
                crc: kernel_crc32(&payload.bytes()[..logical]),
            },
        };
        let pos = reserved[..reserved_len].partition_point(|entry| entry.extent.offset < physical);
        reserved.copy_within(pos..reserved_len, pos + 1);
        reserved[pos] = record;
        reserved_len += 1;
        new_extents += usize::from(old.is_none());
        payloads
            .push_within_capacity(Payload {
                record,
                data: payload,
            })
            .map_err(|_| ENOMEM)?;
        accepted += count;
    }
    if accepted == 0 {
        return Err(ENOSPC);
    }
    let size = old_size.max(offset + accepted as u64);
    let (snapshot, len) = build_snapshot(
        bytes,
        view,
        index,
        &payloads,
        new_extents,
        size,
        mtime_ns,
        true,
    )?;
    Ok(Change {
        snapshot,
        len,
        size,
        accepted,
        payloads,
    })
}

fn build_pruned_snapshot(
    bytes: &[u8],
    view: &View<'_>,
    index: usize,
    size: u64,
    stamp: u64,
    mut update: impl FnMut(Range, u64) -> Result<Option<Range>>,
) -> Result<(Buffer, usize)> {
    let table = view.file_offset(view.files);
    let owner = |i| Ok(view.extent(i)?.key.0);
    let first = find_index(view.extents, index as u32, owner).map_err(|_| euclean())?;
    let last = find_index(view.extents, index as u32 + 1, owner).map_err(|_| euclean())?;
    let prefix = table + first * disk_v2::EXTENT;
    let suffix = table + last * disk_v2::EXTENT;

    let mut snapshot = Buffer::new(disk_v2::blocks(bytes.len() as u64) as usize)?;
    let out = snapshot.bytes_mut();
    out[..prefix].copy_from_slice(&bytes[..prefix]);
    disk_v2::put(out, view.file_offset(index), size.to_le_bytes());
    disk_v2::put(out, view.file_offset(index) + 8, stamp.to_le_bytes());
    if view.file_width >= disk_v2::TIMED_FILE {
        disk_v2::put(
            out,
            view.file_offset(index) + disk_v2::OWNED_FILE,
            stamp.to_le_bytes(),
        );
    }
    let mut written = prefix;
    for i in first..last {
        let record = view.extent(i).map_err(|_| euclean())?;
        let base = u64::from(record.key.1) * CHUNK as u64;
        if let Some(updated) = update(record, base)? {
            updated.encode(&mut out[written..written + disk_v2::EXTENT]);
            written += disk_v2::EXTENT;
        }
    }
    let untouched = &bytes[suffix..];
    let len = written + untouched.len();
    out[written..len].copy_from_slice(untouched);
    let count = (len - table) / disk_v2::EXTENT;
    disk_v2::put(
        out,
        4,
        disk_v2::extent_count_word(view.file_width, count).to_le_bytes(),
    );
    Ok((snapshot, len))
}

fn build_punch(
    state: &mut ReadState,
    commit: &CommitState,
    view: &View<'_>,
    bytes: &[u8],
    index: usize,
    hole: core::ops::Range<u64>,
    size: u64,
    stamp: u64,
    sequence: u64,
    capacity: u64,
) -> Result<Change> {
    let mut payloads = Payloads::new();
    let (snapshot, len) =
        build_pruned_snapshot(bytes, view, index, size, stamp, |mut record, base| {
            let old = record.extent;
            let visible = u64::from(old.visible);
            let start = hole.start.saturating_sub(base).min(visible);
            let end = hole.end.saturating_sub(base).min(visible);

            if start >= end {
                return Ok(Some(record));
            }
            if end == visible {
                if start == 0 {
                    return Ok(None);
                }
                // A suffix can be clipped without replacing the immutable payload.
                record.extent.visible = start as u32;
                return Ok(Some(record));
            }

            // The left edge is a clipped suffix. At most one chunk
            // needs a replacement, with both old roots still pinned.
            let physical = disk_v2::allocate(
                [
                    commit.current_ranges.ranges(),
                    commit.previous_ranges.ranges(),
                ],
                capacity,
                visible,
                commit.allocation.start,
            )
            .ok_or(ENOSPC)?;
            let mut payload = Buffer::new(disk_v2::blocks(visible) as usize)?;
            let chunk = ChunkRead {
                id: old.id,
                offset: old.offset,
                stored: old.stored as usize,
                logical: old.logical as usize,
                crc: old.crc,
                raw: old.codec == disk_v2::RAW,
            };
            // SAFETY: The caller holds the snapshot lock. The validated old extent
            // and the uniquely borrowed decode workspace remain live.
            unsafe { fill_chunk(state, chunk)? };
            let visible_usize = visible as usize;
            // SAFETY: fill_chunk initialized at least the validated visible prefix.
            let decoded = unsafe { slice::from_raw_parts(state.decoded, visible_usize) };
            let out = &mut payload.bytes_mut()[..visible_usize];
            // The new buffer is already zeroed. Copy only the retained edges.
            let (start, end) = (start as usize, end as usize);
            out[..start].copy_from_slice(&decoded[..start]);
            out[end..].copy_from_slice(&decoded[end..]);
            record.extent = disk_v2::Extent {
                offset: physical,
                id: sequence,
                stored: visible as u32,
                logical: visible as u32,
                visible: visible as u32,
                codec: disk_v2::RAW,
                crc: kernel_crc32(out),
            };
            payloads
                .push(
                    Payload {
                        record,
                        data: payload,
                    },
                    GFP_KERNEL,
                )
                .map_err(|_| ENOMEM)?;
            Ok(Some(record))
        })?;
    Ok(Change {
        snapshot,
        len,
        size,
        accepted: 0,
        payloads,
    })
}

#[repr(C)]
struct RecompressAttempt {
    id: u64,
    index: u64,
    chunk: u32,
    levels: u8,
}

#[repr(C)]
struct RecompressCandidate {
    id: u64,
    size: u64,
    index: u64,
    chunk: u32,
    visible: u32,
    stored: u32,
    level: u32,
    attempt_slot: u32,
}

#[no_mangle]
unsafe extern "C" fn cfs_recompress_pick(
    state: *mut ReadState,
    commit: *const CommitState,
    capacity: u64,
    bytes: *const u8,
    length: usize,
    attempts: *mut RecompressAttempt,
    cursor: *mut usize,
    candidate: *mut RecompressCandidate,
) -> i32 {
    // SAFETY: The shared snapshot lock pins the committed roots. The worker
    // exclusively owns its decoder, attempts, cursor and result.
    let (state, commit, bytes, attempts, cursor) = unsafe {
        (
            &mut *state,
            &*commit,
            slice::from_raw_parts(bytes, length),
            slice::from_raw_parts_mut(attempts, disk_v2::max_extents((*commit).version)),
            &mut *cursor,
        )
    };
    let result = (|| -> Result<bool> {
        if commit.frozen {
            return Ok(false);
        }
        let view =
            View::tables(bytes, capacity, commit.sequence, commit.version).map_err(|_| euclean())?;
        for _ in 0..view.extents.min(256) {
            let slot = *cursor % view.extents;
            *cursor = slot + 1;
            let Range {
                key: (index, chunk),
                extent,
            } = view.extent(slot).map_err(|_| euclean())?;
            if disk_v2::blocks(extent.stored as u64) <= disk_v2::BLOCK {
                continue;
            }
            let attempt = &mut attempts[slot];
            let index = u64::from(index);
            if (attempt.id, attempt.index, attempt.chunk) != (extent.id, index, chunk) {
                *attempt = RecompressAttempt {
                    id: extent.id,
                    index,
                    chunk,
                    levels: 0,
                };
            }
            let (level, bit) = if extent.codec == disk_v2::RAW && attempt.levels & 1 == 0 {
                (10, 1)
            } else {
                (19, 2)
            };
            if attempt.levels & bit != 0 {
                continue;
            }
            // SAFETY: The worker has a live superblock and a valid file index.
            let cold = unsafe { cfs_recompress_probe(state.sb, index, level) };
            if let Err(error) = kernel::error::to_result(cold) {
                *cursor = slot;
                return Err(error);
            }
            if cold == 0 {
                continue;
            }
            let (name, size, _) = view.file(index as usize).map_err(|_| euclean())?;
            if name.is_empty() {
                continue;
            }
            attempt.levels |= bit;
            let decode = ChunkRead {
                id: extent.id,
                offset: extent.offset,
                stored: extent.stored as usize,
                logical: extent.logical as usize,
                crc: extent.crc,
                raw: extent.codec == disk_v2::RAW,
            };
            // SAFETY: The snapshot lock and validated extent protect scratch.
            if let Err(error) = unsafe { fill_chunk(state, decode) } {
                if error == ENOMEM {
                    attempt.levels &= !bit;
                }
                return Err(error);
            }
            // SAFETY: C lends the exclusive result slot. The decoded prefix
            // stays in worker-owned scratch for encoding after unlocking.
            unsafe {
                candidate.write(RecompressCandidate {
                    id: extent.id,
                    size,
                    index,
                    chunk,
                    visible: extent.visible,
                    stored: extent.stored,
                    level,
                    attempt_slot: slot as u32,
                });
            }
            return Ok(true);
        }
        Ok(false)
    })();
    result.map_or_else(|e| e.to_errno(), i32::from)
}

#[no_mangle]
unsafe extern "C" fn cfs_recompress_pick_paged(
    state: *mut ReadState,
    metadata: *const u8,
    attempts: *mut RecompressAttempt,
    attempt_count: usize,
    cursor: *mut usize,
    candidate: *mut RecompressCandidate,
) -> i32 {
    // SAFETY: The snapshot lock pins mount state. Only the worker owns the
    // other inputs, scratch, and output.
    let (state, mount, attempts, cursor) = unsafe {
        (&mut *state, &*metadata.cast::<PagedMount>(),
         slice::from_raw_parts_mut(attempts, attempt_count), &mut *cursor)
    };
    let result = (|| -> Result<bool> {
        let claims = &mount.index.current_claims.sorted;
        let Some(inode) = mount.index.retained.current.inode else { return Ok(false); };
        if attempts.is_empty() {
            return Err(euclean());
        }
        for _ in 0..claims.len().min(256) {
            let position = *cursor % claims.len();
            *cursor = position + 1;
            let Some(((1, chunk), extent)) = claims[position].as_payload() else { continue; };
            if disk_v2::blocks(u64::from(extent.stored)) <= disk_v2::BLOCK {
                continue;
            }
            let slot = chunk as usize % attempts.len();
            let attempt = &mut attempts[slot];
            if (attempt.id, attempt.chunk) != (extent.generation, chunk) {
                *attempt = RecompressAttempt { id: extent.generation, index: 0, chunk, levels: 0 };
            }
            let (level, bit) = if extent.codec == disk_v2::RAW && attempt.levels & 1 == 0 {
                (10, 1)
            } else {
                (19, 2)
            };
            if attempt.levels & bit != 0 {
                continue;
            }
            // SAFETY: The caller pins the superblock and the single file slot.
            let cold = unsafe { cfs_recompress_probe(state.sb, 0, level) };
            if let Err(error) = kernel::error::to_result(cold) {
                *cursor = position;
                return Err(error);
            }
            if cold == 0 {
                continue;
            }
            // SAFETY: Worker scratch is exclusive and the claim was validated.
            unsafe { fill_paged_chunk(state, extent)? };
            attempt.levels |= bit;
            // SAFETY: C lends the result slot exclusively.
            unsafe { candidate.write(RecompressCandidate {
                id: extent.generation, size: inode.size, index: 0, chunk,
                visible: extent.visible, stored: extent.stored, level,
                attempt_slot: slot as u32,
            }) };
            return Ok(true);
        }
        Ok(false)
    })();
    result.map_or_else(|error| error.to_errno(), i32::from)
}

#[no_mangle]
unsafe extern "C" fn cfs_recompress_publish_paged(
    sb: *mut c_void,
    metadata: *mut u8,
    candidate: *const RecompressCandidate,
    encoded: *const u8,
    stored: usize,
    budget: u64,
    verified_space: *mut PagedSpace,
    failure_stage: *mut u32,
) -> i32 {
    let result = (|| -> Result<bool> {
        if stored == 0 || stored > format::MAX_STORED {
            return Err(EINVAL);
        }
        let bytes = disk_v2::blocks(stored as u64);
        // SAFETY: The snapshot lock pins the mount. The worker owns the
        // candidate, output slots, and encoded bytes with initialized padding.
        let (mount, candidate, payload) = unsafe {
            (&mut *metadata.cast::<PagedMount>(), &*candidate,
             slice::from_raw_parts(encoded, bytes as usize))
        };
        let current = mount.index.retained.current;
        let inode = current.inode.ok_or(EAGAIN)?;
        if inode.size != candidate.size {
            return Err(EAGAIN);
        }
        // SAFETY: C pins the mount and the only file slot.
        if !unsafe { cfs_recompress_cold(sb, 0, candidate.level) } {
            return Err(EAGAIN);
        }
        if bytes >= disk_v2::blocks(u64::from(candidate.stored)) {
            return Ok(false);
        }
        let pages = paged_write_pages(&mut mount.write_scratch)?;
        let (path_pages, staged) = pages.split_at_mut(2 + extent_wire::MAX_LEVEL as usize);
        let [page, sibling, ancestors @ ..] = path_pages else { return Err(euclean()); };
        let key = (1, candidate.chunk);
        let geometry = extent_wire::Geometry::new(paged_wire::DATA_START, current.capacity, current.sequence)?;
        let path = extent_wire::update_path(current.extent_root, geometry, key, false, page, ancestors,
            |offset, page| {
                // SAFETY: The mount and writable scratch page are live.
                kernel::error::to_result(unsafe { cfs_read_bytes(sb, offset, page.as_mut_ptr(), page.len()) })
            },
        ).map_err(|error: kernel::error::Error| if error == ENXIO { EAGAIN } else { error })?;
        if bytes / disk_v2::BLOCK + path.required() as u64 > budget {
            return Err(ENOSPC);
        }
        let old = path.old().ok_or(EAGAIN)?;
        if (old.generation, old.visible, old.stored) != (candidate.id, candidate.visible, candidate.stored) {
            return Err(EAGAIN);
        }
        let replacement = extent_wire::Extent {
            offset: 0, generation: current.sequence.checked_add(1).ok_or(ENOSPC)?,
            stored: stored as u32, logical: old.visible, visible: old.visible,
            codec: disk_v2::ZSTD, crc: kernel_crc32(&payload[..stored]),
        };
        // SAFETY: C pins the mount and serializes the transaction.
        let space = unsafe {
            publish_paged_extent(sb, &mut mount.index, path, sibling, staged, key, replacement,
                                 inode, payload, failure_stage)?
        };
        // SAFETY: The caller lends a distinct accounting result.
        unsafe { verified_space.write(space) };
        Ok(true)
    })();
    result.map_or_else(|error| error.to_errno(), i32::from)
}

#[no_mangle]
unsafe extern "C" fn cfs_recompress_retry(
    count: usize,
    attempts: *mut RecompressAttempt,
    candidate: *const RecompressCandidate,
) {
    // SAFETY: Only the delayed worker touches its attempts array and candidate.
    let (attempts, candidate) =
        unsafe { (slice::from_raw_parts_mut(attempts, count), &*candidate) };
    if let Some(attempt) = attempts.get_mut(candidate.attempt_slot as usize) {
        let bit = if candidate.level == 10 { 1 } else { 2 };
        attempt.levels &= !bit;
    }
}

#[no_mangle]
unsafe extern "C" fn cfs_prepare_recompress(
    sb: *mut c_void,
    commit: *const CommitState,
    capacity: u64,
    metadata: *const u8,
    length: usize,
    candidate: *const RecompressCandidate,
    encoded: *const u8,
    stored: usize,
    output: *mut *mut Prepared,
    attempts: *mut RecompressAttempt,
) -> i32 {
    // SAFETY: The snapshot lock protects the metadata and state. The caller
    // lends initialized encoded bytes, candidate, and a result slot.
    let (commit, bytes, candidate, encoded) = unsafe {
        (
            &*commit,
            slice::from_raw_parts(metadata, length),
            &*candidate,
            slice::from_raw_parts(encoded, stored),
        )
    };
    let result = (|| -> Result<bool> {
        if commit.frozen || stored == 0 || stored > format::MAX_STORED {
            return Ok(false);
        }
        // SAFETY: The mutex pins the superblock and candidate file index.
        if !unsafe { cfs_recompress_cold(sb, candidate.index, candidate.level) } {
            return Err(EAGAIN);
        }
        let view =
            View::tables(bytes, capacity, commit.sequence, commit.version).map_err(|_| euclean())?;
        let index = candidate.index as usize;
        let (name, size, stamp) = view.file(index).map_err(|_| euclean())?;
        if name.is_empty() {
            return Ok(false);
        }
        let key = (u32::try_from(candidate.index).map_err(|_| euclean())?, candidate.chunk);
        let slot =
            find_index(view.extents, key, |i| Ok(view.extent(i)?.key)).map_err(|_| euclean())?;
        if slot == view.extents || size != candidate.size {
            return Ok(false);
        }
        let old = view.extent(slot).map_err(|_| euclean())?;
        if old.key != key
            || old.extent.id != candidate.id
            || old.extent.stored != candidate.stored
            || old.extent.visible != candidate.visible
            || disk_v2::blocks(stored as u64) >= disk_v2::blocks(old.extent.stored as u64)
        {
            return Ok(false);
        }
        let sequence = commit.sequence.checked_add(1).ok_or(EFBIG)?;
        // SAFETY: The mount lock pins both retained roots.
        let physical = disk_v2::allocate(
            [
                commit.current_ranges.ranges(),
                commit.previous_ranges.ranges(),
            ],
            capacity,
            stored as u64,
            commit.allocation.start,
        )
        .ok_or(ENOSPC)?;
        let mut payload = Buffer::new(disk_v2::blocks(stored as u64) as usize)?;
        payload.bytes_mut()[..stored].copy_from_slice(encoded);
        let record = Range {
            key,
            extent: disk_v2::Extent {
                offset: physical,
                id: sequence,
                stored: stored as u32,
                logical: candidate.visible,
                visible: candidate.visible,
                codec: disk_v2::ZSTD,
                crc: kernel_crc32(encoded),
            },
        };
        let mut payloads = Payloads::with_capacity(1, GFP_KERNEL)?;
        payloads
            .push_within_capacity(Payload {
                record,
                data: payload,
            })
            .map_err(|_| ENOMEM)?;
        let (snapshot, len) =
            build_snapshot(bytes, &view, index, &payloads, 0, size, stamp, false)?;
        let change = Change {
            snapshot,
            len,
            size,
            accepted: 0,
            payloads,
        };
        let prepared = prepare_snapshot(commit, capacity, bytes, usize::MAX, change)?;
        let boxed = KBox::new(prepared, GFP_KERNEL)?;
        // SAFETY: C owns the result slot and attempt table. A failed device
        // commit freezes the mount, so no later scan can use that attempt.
        unsafe {
            output.write(KBox::into_raw(boxed));
            // The destination slot is validated by the current snapshot.
            attempts.add(slot).write(RecompressAttempt {
                id: sequence,
                index: candidate.index,
                chunk: candidate.chunk,
                levels: if candidate.level == 19 { 3 } else { 1 },
            });
        }
        Ok(true)
    })();
    result.map_or_else(|e| e.to_errno(), i32::from)
}

#[no_mangle]
unsafe extern "C" fn cfs_prepare_reclaim(
    commit: *const CommitState,
    capacity: u64,
    metadata: *const u8,
    length: usize,
    available: u64,
    output: *mut *mut Prepared,
) -> i32 {
    // SAFETY: C holds the exclusive snapshot lock and supplies live slots.
    let (commit, bytes) = unsafe {
        (
            &*commit,
            slice::from_raw_parts(metadata, length),
        )
    };
    let result = (|| -> Result<bool> {
        let free = disk_v2::free_blocks(
            commit.current_ranges.ranges(),
            &[],
            capacity,
            disk_v2::data_start(commit.version),
        );
        if commit.frozen || free <= available {
            return Ok(false);
        }
        let mut snapshot = Buffer::new(disk_v2::blocks(bytes.len() as u64) as usize)?;
        snapshot.bytes_mut()[..bytes.len()].copy_from_slice(bytes);
        let change = Change {
            snapshot,
            len: bytes.len(),
            size: 0,
            accepted: 0,
            payloads: Payloads::new(),
        };
        let prepared = prepare_snapshot(commit, capacity, bytes, usize::MAX, change)?;
        let boxed = KBox::new(prepared, GFP_KERNEL)?;
        // SAFETY: C owns the result slot and takes ownership of the prepared job.
        unsafe { output.write(KBox::into_raw(boxed)) };
        Ok(true)
    })();
    result.map_or_else(|e| e.to_errno(), i32::from)
}

#[repr(C)]
#[derive(Default)]
struct SpaceStats {
    logical: u64,
    mapped: u64,
    stored: u64,
    allocated: u64,
    raw_extents: u64,
    zstd_extents: u64,
    retained: u64,
    committed_free: u64,
    free_ranges: u64,
    largest_free_range: u64,
}

impl SpaceStats {
    fn add_extent(&mut self, visible: u64, stored: u64, raw: bool) {
        self.mapped += visible;
        self.stored += stored;
        self.allocated += disk_v2::blocks(stored);
        if raw {
            self.raw_extents += 1;
        } else {
            self.zstd_extents += 1;
        }
    }

    fn v1(bytes: &[u8], index: Option<usize>) -> format::Result<Self> {
        let image = Image::open(bytes, u64::MAX)?;
        let mut stats = Self::default();
        let files = index.map_or(0..image.header.entries, |i| i..i + 1);
        for i in files {
            let record = image.record(i)?;
            stats.logical += record.size;
            for slot in record.first..record.first + record.count {
                let extent = image.extent(slot)?;
                stats.add_extent(extent.logical as u64, extent.stored as u64, false);
            }
        }
        // v1 packs frames back to back. The image-level tail padding
        // cannot be attributed to a particular extent or file.
        stats.allocated = stats.stored;
        Ok(stats)
    }

    fn v2(view: &View<'_>, index: Option<usize>) -> Result<Self> {
        let mut stats = Self::default();
        let files = index.map_or(0..view.files, |i| i..i + 1);
        for i in files {
            stats.logical += view.file(i).map_err(|_| euclean())?.1;
        }
        let start = match index {
            Some(i) => find_index(view.extents, i as u32, |slot| Ok(view.extent(slot)?.key.0))
                .map_err(|_| euclean())?,
            None => 0,
        };
        for slot in start..view.extents {
            let row = view.extent(slot).map_err(|_| euclean())?;
            if index.is_some_and(|i| row.key.0 as usize != i) {
                break;
            }
            let extent = row.extent;
            stats.add_extent(
                u64::from(extent.visible),
                u64::from(extent.stored),
                extent.codec == disk_v2::RAW,
            );
        }
        Ok(stats)
    }
}

#[no_mangle]
unsafe extern "C" fn cfs_space_stats(
    commit: *const CommitState,
    metadata: *const u8,
    length: usize,
    capacity: u64,
    index: usize,
    out: *mut SpaceStats,
) -> i32 {
    // SAFETY: The snapshot lock pins the validated metadata buffer. The C
    // caller lends a distinct result slot and a live inode index or SIZE_MAX.
    let (commit, bytes) = unsafe { (&*commit, slice::from_raw_parts(metadata, length)) };
    let version = commit.version;
    let index = (index != usize::MAX).then_some(index);
    let result = if version >= 2 {
        View::tables(bytes, capacity, commit.sequence, version)
            .map_err(|_| euclean())
            .and_then(|view| SpaceStats::v2(&view, index))
    } else {
        SpaceStats::v1(bytes, index).map_err(|_| euclean())
    };
    match result {
        Ok(mut stats) => {
            if version >= 2 && index.is_none() {
                let start = disk_v2::data_start(version);
                stats.committed_free = commit.allocation.free_blocks * disk_v2::BLOCK;
                stats.free_ranges = commit.allocation.ranges;
                stats.largest_free_range = commit.allocation.largest;
                let Some(retained) = capacity
                    .checked_sub(start)
                    .and_then(|data| data.checked_sub(stats.committed_free))
                    .and_then(|used| used.checked_sub(stats.allocated))
                else {
                    return euclean().to_errno();
                };
                stats.retained = retained;
            }
            // SAFETY: The result slot is exclusively borrowed for this call.
            unsafe { out.write(stats) };
            0
        }
        Err(error) => error.to_errno(),
    }
}

#[no_mangle]
unsafe extern "C" fn cfs_find_trim_range(
    commit: *const CommitState,
    capacity: u64,
    start: u64,
    length: u64,
    minlen: u64,
    resume: u64,
    offset: *mut u64,
) -> u64 {
    // SAFETY: C holds the snapshot lock and lends the result slot exclusively.
    let commit = unsafe { &*commit };
    let end = (start.saturating_add(length).min(capacity) / disk_v2::BLOCK) * disk_v2::BLOCK;
    let Some(aligned_start) = start.checked_next_multiple_of(disk_v2::BLOCK) else {
        return 0;
    };
    let mut gap_start = aligned_start.max(disk_v2::data_start(commit.version));
    let mut cursor = resume.max(gap_start);
    if cursor >= end {
        return 0;
    }

    // Retain the preceding end from each index so a resumed gap is tested
    // against minlen as a whole, even when its final batch is shorter.
    let roots = [commit.current_ranges.ranges(), commit.previous_ranges.ranges()];
    let remaining = roots.map(|ranges| {
        let index = ranges.partition_point(|range| range.extent.end() <= cursor);
        if let Some(previous) = index.checked_sub(1).and_then(|i| ranges.get(i)) {
            gap_start = gap_start.max(previous.extent.end());
        }
        &ranges[index..]
    });
    let used = disk_v2::merged(remaining).map(|range| (range.extent.offset, range.extent.end()));
    for (next, extent_end) in Iterator::chain(used, [(end, end)]) {
        let gap_end = next.min(end);
        if gap_end > cursor && gap_end.saturating_sub(gap_start) >= minlen {
            // SAFETY: The result slot remains exclusively owned by the caller.
            unsafe { offset.write(cursor) };
            return gap_end - cursor;
        }
        cursor = cursor.max(extent_end);
        gap_start = gap_start.max(extent_end);
        if cursor >= end {
            break;
        }
    }
    0
}

#[no_mangle]
unsafe extern "C" fn cfs_find_paged_trim_range(
    state: *const u8,
    start: u64,
    length: u64,
    minlen: u64,
    resume: u64,
    offset: *mut u64,
) -> u64 {
    // SAFETY: C holds the snapshot lock and lends the result slot exclusively.
    let mount = unsafe { &*state.cast::<PagedMount>() };
    if let Some(range) = find_paged_trim_range(
        &mount.index.gaps, mount.index.retained.current.capacity, start, length, minlen, resume,
    ) {
        // SAFETY: C exclusively owns the output slot.
        unsafe { offset.write(range.start) };
        return range.end - range.start;
    }
    0
}

fn find_paged_trim_range(
    gaps: &[core::ops::Range<u64>],
    capacity: u64,
    start: u64,
    length: u64,
    minlen: u64,
    resume: u64,
) -> Option<core::ops::Range<u64>> {
    let block = extent_wire::PAGE_SIZE as u64;
    let start_aligned = start.checked_next_multiple_of(block)?;
    let end = start.saturating_add(length).min(capacity) / block * block;
    let cursor = start_aligned.max(resume);
    let first = gaps.partition_point(|gap| gap.end <= cursor);
    for gap in &gaps[first..] {
        let last = gap.end.min(end) / block * block;
        let gap_start = gap.start.checked_next_multiple_of(block)?;
        let next = gap_start.max(cursor);
        if next >= end {
            break;
        }
        // Keep the original gap start for the minlen check on later batches.
        if last > next && last - gap_start.max(start_aligned) >= minlen {
            return Some(next..last);
        }
    }
    None
}
