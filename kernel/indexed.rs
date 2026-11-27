// SPDX-License-Identifier: GPL-2.0-only

use super::{
    cfs_read_bytes, extent_wire, fill_paged_chunk, format, merge_paged_claims, sort_paged_claims,
    Buffer, Entry, FiemapExtent, MountInfo, PagedClaim, PagedClaims, PagedGaps, PagedSpace, ReadState,
};
use core::{ffi::c_void, mem::size_of, ptr, slice};
use kernel::{
    alloc::{flags::{GFP_KERNEL, GFP_NOWAIT}, KBox, KVVec},
    error::{
        code::{
            E2BIG, EEXIST, EFBIG, EINVAL, EIO, ENOENT, ENOSPC, ENXIO, EOVERFLOW, ERANGE, EROFS,
        },
        Result,
    },
};

#[path = "../format/directory_page.rs"]
#[allow(dead_code, unreachable_pub, reason = "shared offline wire codec")]
mod directory_page;
#[path = "../format/indexed_checkpoint.rs"]
#[allow(dead_code, unreachable_pub, reason = "shared offline wire codec")]
pub(super) mod indexed_checkpoint;
#[path = "../format/inode_page.rs"]
#[allow(dead_code, unreachable_pub, reason = "shared offline wire codec")]
mod inode_page;

#[path = "../format/namespace_tree.rs"]
#[allow(
    dead_code,
    unreachable_pub,
    reason = "shared namespace traversal and offline encoder"
)]
pub(super) mod namespace_tree;

use super::compat_errno::{enodata, enotempty, eopnotsupp, euclean};
use directory_page::{DirectoryLeaf, DirectoryRecord};
use indexed_checkpoint::{load_attribute_pair, AttributeCheckpoint, IndexedCheckpoint, IndexedCheckpoints};
use inode_page::{InodeLeaf, InodeRecord};
use namespace_tree::{Branch, Child, Index, Key};

const PAGE: usize = extent_wire::PAGE_SIZE;
// Retain one bounded spare map per writable mount.
const CLAIM_CACHE_LIMIT: usize = 8 * 1024 * 1024 / core::mem::size_of::<PagedClaim>();
const WALK_PAGES: usize = if namespace_tree::MAX_LEVEL > extent_wire::MAX_LEVEL {
    namespace_tree::MAX_LEVEL as usize + 1
} else {
    extent_wire::MAX_LEVEL as usize + 1
};
const START: u64 = crate::paged_wire::DATA_START;

struct MountedInode {
    record: InodeRecord,
    leaf: u64,
    fits_timestamps: bool,
    parent: Option<usize>,
    links: u32,
    rooted: bool,
    payload: extent_wire::PayloadTotals,
    payload_end: u64,
}

impl MountedInode {
    fn account_extent(
        &mut self,
        key: extent_wire::Key,
        extent: extent_wire::Extent,
    ) -> Result<extent_wire::PayloadTotals> {
        let end = u64::from(key.1) * format::CHUNK as u64 + u64::from(extent.visible);
        if directory(self.record) || end > self.record.size
            || (self.record.is_symlink() && !self.record.symlink_extent_valid(key.1, extent))
        {
            return Err(euclean());
        }
        self.payload_end = self.payload_end.max(end);
        let totals = extent_wire::PayloadTotals::from_extent(extent);
        self.payload.add(totals)?;
        Ok(totals)
    }
}

#[no_mangle]
unsafe extern "C" fn cfs_find_indexed_trim_range(
    state: *const u8,
    start: u64,
    length: u64,
    minlen: u64,
    resume: u64,
    offset: *mut u64,
) -> u64 {
    // SAFETY: The caller pins the mount and holds the snapshot lock.
    let mount = unsafe { &*state.cast::<IndexedMount>() };
    let Some((_, gaps)) = &mount.allocator else {
        return 0;
    };
    if let Some(range) = super::find_paged_trim_range(
        gaps,
        mount.checkpoint.capacity,
        start,
        length,
        minlen,
        resume,
    ) {
        // SAFETY: C exclusively owns the output slot.
        unsafe { offset.write(range.start) };
        return range.end - range.start;
    }
    0
}

struct Name {
    leaf: u64,
    parent: u64,
    inode: u64,
    start: usize,
    len: usize,
}

struct DirectoryBranch {
    first_entry: usize,
    address: u64,
}

#[derive(Clone, Copy, Default)]
#[repr(C)]
struct IndexedOrphans {
    inodes: u64,
    allocated_bytes: u64,
}

#[repr(C)]
struct IndexedReport {
    orphans: IndexedOrphans,
    recompress_candidates: u64,
    extended_format: bool,
}

// Keep in sync with CFS_INDEXED_WRITE_BATCH_MAX.
const MAX_INDEXED_WRITE_BATCH_CHUNKS: usize = 64;

struct IndexedMount {
    verified: bool,
    checkpoint: IndexedCheckpoint,
    attribute_root: Option<u64>,
    enforce_acl: bool,
    attribute_allocations: KVVec<AttributeAllocation>,
    attribute_owners: KVVec<AttributeOwner>,
    inodes: KVVec<MountedInode>,
    inode_height: u8,
    entries: KVVec<Name>,
    directory_branches: [KVVec<DirectoryBranch>; namespace_tree::MAX_LEVEL as usize],
    inode_pages: KVVec<PagedClaim>,
    directory_pages: KVVec<PagedClaim>,
    names: KVVec<u8>,
    space: PagedSpace,
    totals: Option<(u64, u64)>,
    orphans: IndexedOrphans,
    orphan_numbers: KVVec<u64>,
    recompressible_offsets: Option<KVVec<u64>>,
    roots: u32,
    allocator: Option<(PagedClaims, PagedGaps)>,
    claim_cache: KVVec<PagedClaim>,
    encoder: super::zstd::Encoder,
    encode_output: Option<Buffer>,
    write_scratch: Option<Buffer>,
}

impl IndexedMount {
    fn free_offsets(&self) -> Result<impl Iterator<Item = u64> + '_> {
        let (_, gaps) = self.allocator.as_ref().ok_or(EROFS)?;
        Ok(gaps.iter().cloned().flat_map(|range| range.step_by(PAGE)))
    }

    fn update_totals(&mut self) {
        self.totals = self
            .inodes
            .iter()
            .try_fold((0u64, 0u64), |(logical, allocated), inode| {
                Some((
                    logical.checked_add(inode.record.size)?,
                    allocated.checked_add(inode.record.allocated)?,
                ))
            });
    }

    fn with_write_scratch<T>(
        &mut self,
        pages: usize,
        run: impl FnOnce(&mut Self, &mut Buffer) -> Result<T>,
    ) -> Result<T> {
        let bytes = pages * PAGE;
        if self.write_scratch.as_ref().is_none_or(|scratch| scratch.bytes().len() < bytes) {
            self.write_scratch = Some(Buffer::new(bytes)?);
        }
        // Keep scratch outside the mount while a successful commit replaces it.
        let mut scratch = self.write_scratch.take().ok_or(euclean())?;
        let result = run(self, &mut scratch);
        self.write_scratch = Some(scratch);
        result
    }

    fn inode_index(&self, number: u64) -> Result<usize> {
        self.inodes
            .binary_search_by_key(&number, |inode| inode.record.number)
            .map_err(|_| euclean())
    }

    fn inode(&self, number: u64) -> Result<InodeRecord> {
        Ok(self.inodes[self.inode_index(number)?].record)
    }

    fn label(&self, entry: &Name) -> &[u8] {
        &self.names[entry.start..entry.start + entry.len]
    }

    fn account_directory_link(&mut self, parent: u64, target: u64) -> Result {
        let parent = self.inode_index(parent)?;
        let target = self.inode_index(target)?;
        if !directory(self.inodes[parent].record) {
            return Err(euclean());
        }
        if directory(self.inodes[target].record) {
            if self.inodes[target].parent.replace(parent).is_some() {
                return Err(euclean());
            }
            self.inodes[parent].links = self.inodes[parent].links.checked_add(1).ok_or(euclean())?;
        } else {
            self.inodes[target].links = self.inodes[target].links.checked_add(1).ok_or(euclean())?;
        }
        Ok(())
    }

    fn add_entry(&mut self, leaf: u64, entry: DirectoryRecord<'_>) -> Result {
        self.account_directory_link(entry.parent, entry.inode)?;
        let start = self.names.len();
        self.names.extend_from_slice(entry.name, GFP_KERNEL)?;
        self.entries.push(
            Name {
                leaf,
                parent: entry.parent,
                inode: entry.inode,
                start,
                len: entry.name.len(),
            },
            GFP_KERNEL,
        )?;
        Ok(())
    }

    fn verify_namespace(&mut self, writable: bool) -> Result {
        for index in 0..self.inodes.len() {
            let inode = &self.inodes[index];
            if inode.record.links != inode.links {
                return Err(euclean());
            }
            if inode.links == 0 {
                if writable {
                    self.orphan_numbers.push(inode.record.number, GFP_KERNEL)?;
                }
                self.orphans.inodes += 1;
                self.orphans.allocated_bytes = self
                    .orphans
                    .allocated_bytes
                    .checked_add(inode.record.allocated)
                    .ok_or(euclean())?;
            }
            if !directory(inode.record) || inode.rooted {
                continue;
            }
            let mut ancestor = index;
            for _ in 0..self.inodes.len() {
                if self.inodes[ancestor].rooted {
                    break;
                }
                ancestor = self.inodes[ancestor].parent.ok_or(euclean())?;
            }
            if !self.inodes[ancestor].rooted {
                return Err(euclean());
            }
            let mut ancestor = index;
            while !self.inodes[ancestor].rooted {
                self.inodes[ancestor].rooted = true;
                ancestor = self.inodes[ancestor].parent.ok_or(euclean())?;
            }
        }
        Ok(())
    }
}

impl From<indexed_checkpoint::InvalidIndexedCheckpoint> for kernel::error::Error {
    fn from(error: indexed_checkpoint::InvalidIndexedCheckpoint) -> Self {
        match error {
            indexed_checkpoint::InvalidIndexedCheckpoint::Invalid => euclean(),
            indexed_checkpoint::InvalidIndexedCheckpoint::UnsupportedFields => eopnotsupp(),
        }
    }
}

fn directory(record: InodeRecord) -> bool {
    record.mode & 0o170000 == 0o040000
}

#[no_mangle]
unsafe extern "C" fn cfs_seek_indexed(
    sb: *mut c_void,
    bytes: *const u8,
    number: u64,
    offset: u64,
    data: bool,
) -> i64 {
    let result = (|| -> Result<u64> {
        // SAFETY: The file pins the immutable mount metadata.
        let mount = unsafe { &*bytes.cast::<IndexedMount>() };
        let inode = &mount.inodes[mount.inode_index(number)?];
        if directory(inode.record) {
            return Err(euclean());
        }
        if offset >= inode.record.size {
            return Err(ENXIO);
        }
        if mount.verified {
            if offset >= inode.payload_end {
                return if data { Err(ENXIO) } else { Ok(offset) };
            }
            // Verified mappings cannot overlap, so these equal totals
            // prove that every byte before the final mapping is present.
            if inode.payload.mapped == inode.payload_end {
                return Ok(if data { offset } else { inode.payload_end });
            }
        }
        let checkpoint = mount.checkpoint;
        let geometry = extent_wire::Geometry::new(START, checkpoint.capacity, checkpoint.sequence)?;
        // SAFETY: The live file pins sb and the immutable checkpoint.
        unsafe {
            super::seek_extent_tree(
                sb,
                checkpoint.extent_root,
                geometry,
                number,
                inode.record.size,
                offset,
                data,
            )
        }
    })();
    result.map_or_else(|error| error.to_errno() as i64, |offset| offset as i64)
}

#[no_mangle]
unsafe extern "C" fn cfs_fiemap_v1(
    metadata: *const u8,
    metadata_len: usize,
    capacity: u64,
    index: usize,
    start: u64,
    end: u64,
    records: *mut FiemapExtent,
    limit: u32,
    count: *mut u32,
) -> i32 {
    let result = (|| -> Result<u32> {
        // SAFETY: C pins the immutable, validated metadata buffer.
        let bytes = unsafe { slice::from_raw_parts(metadata, metadata_len) };
        let image = super::Image::open(bytes, capacity).map_err(|_| euclean())?;
        let file = image.record(index).map_err(|_| euclean())?;
        let end = end.min(file.size);
        if start >= end {
            return Ok(0);
        }
        let chunk = format::CHUNK as u64;
        let first = (start / chunk) as usize;
        let last = end.div_ceil(chunk) as usize;
        let total = u32::try_from(last - first).map_err(|_| EOVERFLOW)?;
        if limit == 0 {
            return Ok(total);
        }
        let emitted = total.min(limit);
        for i in 0..emitted as usize {
            let index = first + i;
            let extent = image.extent(file.first + index).map_err(|_| euclean())?;
            // SAFETY: C lends limit records, and emitted is at most limit.
            unsafe { records.add(i).write(FiemapExtent {
                logical: index as u64 * chunk,
                physical: extent.offset,
                length: extent.logical as u64,
                encoded: true,
                last: index + 1 == file.count,
                delalloc: false,
            }) };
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

#[no_mangle]
unsafe extern "C" fn cfs_fiemap_tree(
    sb: *mut c_void,
    metadata: *const u8,
    indexed: bool,
    number: u64,
    start: u64,
    end: u64,
    records: *mut FiemapExtent,
    limit: u32,
    count: *mut u32,
) -> i32 {
    use kernel::error::code::EINTR;
    let result = (|| -> Result<u32> {
        let (root, geometry, mapped_inode, size, mapped_end) = if indexed {
            // SAFETY: C pins the indexed snapshot and selects its matching type.
            let mount = unsafe { &*metadata.cast::<IndexedMount>() };
            let inode = &mount.inodes[mount.inode_index(number)?];
            if mount.verified && limit == 0 && start == 0 && end >= inode.payload_end {
                return u32::try_from(inode.payload.raw + inode.payload.zstd).map_err(|_| EOVERFLOW);
            }
            if mount.verified && start >= inode.payload_end {
                return Ok(0);
            }
            let checkpoint = mount.checkpoint;
            let geometry = extent_wire::Geometry::new(START, checkpoint.capacity, checkpoint.sequence)?;
            (checkpoint.extent_root, geometry, number, inode.record.size,
             mount.verified.then_some(inode.payload_end))
        } else {
            // SAFETY: C pins the paged snapshot and selects its matching type.
            let mount = unsafe { &*metadata.cast::<super::PagedMount>() };
            let checkpoint = mount.index.retained.current;
            let Some(inode) = checkpoint.inode else { return Ok(0) };
            let geometry = extent_wire::Geometry::new(
                super::paged_wire::DATA_START, checkpoint.capacity, checkpoint.sequence,
            )?;
            (checkpoint.extent_root, geometry, 1, inode.size, None)
        };
        if start >= size {
            return Ok(0);
        }
        let first = (mapped_inode, (start / format::CHUNK as u64) as u32);
        let mut scratch = Buffer::new(PAGE * WALK_PAGES)?;
        let mut pending: Option<FiemapExtent> = None;
        let mut emitted = 0u32;
        let emit = |emitted: &mut u32, record: FiemapExtent| -> Result {
            if limit != 0 {
                // SAFETY: C lends limit entries. The walker stops on reaching that limit.
                unsafe { records.add(*emitted as usize).write(record) };
            }
            *emitted = emitted.checked_add(1).ok_or(EOVERFLOW)?;
            Ok(())
        };
        let mut stopped = false;
        let walked = extent_wire::walk_inode(
            root,
            geometry,
            first,
            scratch.bytes_mut().as_chunks_mut::<PAGE>().0,
            |offset, page| {
                // SAFETY: C keeps the block device live and the walker owns scratch.
                kernel::error::to_result(unsafe {
                    cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE)
                })
            },
            |(_, chunk), extent| {
                let logical = u64::from(chunk) * format::CHUNK as u64;
                let length = u64::from(extent.visible);
                if logical + length > size {
                    return Err(euclean());
                }
                if let Some(previous) = pending.take() {
                    emit(&mut emitted, previous)?;
                }
                if logical >= end || (limit != 0 && emitted == limit) {
                    stopped = true;
                    return Err(EINTR);
                }
                if logical + length > start {
                    let record = FiemapExtent {
                        logical,
                        physical: extent.offset,
                        length,
                        encoded: extent.codec == super::disk_v2::ZSTD,
                        last: mapped_end == Some(logical + length),
                        delalloc: false,
                    };
                    if record.last {
                        // The verified inode total identifies the final
                        // mapping without reading ahead to the next leaf.
                        emit(&mut emitted, record)?;
                        stopped = true;
                        return Err(EINTR);
                    }
                    pending = Some(record);
                }
                Ok(())
            },
        );
        if !stopped {
            walked?;
            if let Some(mut record) = pending {
                record.last = true;
                emit(&mut emitted, record)?;
            }
        }
        Ok(emitted)
    })();
    match result {
        Ok(value) => {
            // SAFETY: C lends an exclusive result slot.
            unsafe { count.write(value) };
            0
        }
        Err(error) => error.to_errno(),
    }
}

// Merge physically ordered claims without dropping equal offsets. The caller
// validates overlap after merging.
fn merge_indexed_claims<'a>(
    left: impl Iterator<Item = &'a PagedClaim>,
    right: impl Iterator<Item = &'a PagedClaim>,
) -> impl Iterator<Item = &'a PagedClaim> {
    let mut left = left.peekable();
    let mut right = right.peekable();
    core::iter::from_fn(move || match (left.peek(), right.peek()) {
        (Some(a), Some(b)) if a.offset <= b.offset => left.next(),
        (_, Some(_)) => right.next(),
        (_, None) => left.next(),
    })
}

#[derive(Clone, Copy)]
struct IndexedExtentEdit {
    reservation: extent_wire::Reservation,
    obsolete: [u64; extent_wire::MAX_LEVEL as usize + 1],
    obsolete_count: usize,
    replaced: Option<PagedClaim>,
    payload: PagedClaim,
}

fn merge_verified_claims(
    edits: &[IndexedExtentEdit],
    previous: &PagedClaims,
    previous_inode_pages: &[PagedClaim],
    previous_directory_pages: &[PagedClaim],
    namespace: &[PagedClaim],
    mut record: impl FnMut(&[PagedClaim]) -> Result,
) -> Result {
    let prior = &previous.sorted[..];
    const ADDED: usize = extent_wire::MAX_UPDATE_PAGES + 1;
    const REMOVED: usize = extent_wire::MAX_LEVEL as usize + 2;
    if edits.len() > MAX_INDEXED_WRITE_BATCH_CHUNKS {
        return Err(euclean());
    }
    let mut single_added = [PagedClaim::node(0); ADDED];
    let mut single_removed = [0; REMOVED];
    let mut batch_added = KVVec::new();
    let mut batch_removed = KVVec::new();
    let (added, removed) = if edits.len() <= 1 {
        (&mut single_added[..], &mut single_removed[..])
    } else {
        batch_added.resize(edits.len() * ADDED, PagedClaim::node(0), GFP_KERNEL)?;
        batch_removed.resize(edits.len() * REMOVED, 0, GFP_KERNEL)?;
        (&mut batch_added[..], &mut batch_removed[..])
    };
    let (mut added_count, mut removed_count) = (0, 0);
    for edit in edits {
        let obsolete = edit.obsolete[..edit.obsolete_count]
            .iter()
            .copied()
            .map(PagedClaim::node)
            .chain(edit.replaced);
        for expected in obsolete {
            // A later edit can obsolete a node emitted by an earlier draft.
            // Match its complete claim before cancelling the private allocation.
            if let Some(index) = added[..added_count].iter().position(|claim| claim.offset == expected.offset) {
                if added[index] != expected {
                    return Err(euclean());
                }
                added_count -= 1;
                added[index] = added[added_count];
            } else {
                let index = prior
                    .binary_search_by_key(&expected.offset, |claim| claim.offset)
                    .map_err(|_| euclean())?;
                if prior[index] != expected || removed[..removed_count].contains(&index) {
                    return Err(euclean());
                }
                removed[removed_count] = index;
                removed_count += 1;
            }
        }
        let emitted = edit.reservation.metadata().iter().copied()
            .map(PagedClaim::node)
            .chain(core::iter::once(edit.payload));
        for claim in emitted {
            if added[..added_count].iter().any(|prior| prior.offset == claim.offset) {
                return Err(euclean());
            }
            added[added_count] = claim;
            added_count += 1;
        }
    }
    let added = &mut added[..added_count];
    let removed = &mut removed[..removed_count];
    sort_paged_claims(added);
    removed.sort_unstable();
    let old_namespace = merge_indexed_claims(previous_inode_pages.iter(), previous_directory_pages.iter());
    let mut new_namespace = namespace.iter().peekable();
    let mut new_pages = KVVec::new();
    let mut skipped = KVVec::new();
    let mut cursor = 0;
    for claim in old_namespace {
        while let Some(next) = new_namespace.next_if(|next| next.offset < claim.offset) {
            new_pages.push(next, GFP_KERNEL)?;
        }
        if let Some(shared) = new_namespace.next_if(|next| next.offset == claim.offset) {
            if shared != claim {
                return Err(euclean());
            }
            // An unchanged namespace claim stays in the copied prior runs.
            continue;
        }
        let remaining = prior.get(cursor..).ok_or(euclean())?;
        let index = if remaining.first().is_some_and(|entry| entry.offset == claim.offset) {
            cursor
        } else {
            cursor + remaining.binary_search_by_key(&claim.offset, |entry| entry.offset)
                .map_err(|_| euclean())?
        };
        if prior[index] != *claim {
            return Err(euclean());
        }
        skipped.push(index, GFP_KERNEL)?;
        cursor = index + 1;
    }
    for claim in new_namespace {
        new_pages.push(claim, GFP_KERNEL)?;
    }
    let mut pending = merge_indexed_claims(new_pages.iter().copied(), added.iter()).peekable();
    skipped.extend_from_slice(removed, GFP_KERNEL)?;
    skipped.sort_unstable();
    let mut start = 0;
    for stop in skipped.iter().copied().chain(core::iter::once(prior.len())) {
        let mut run = prior.get(start..stop).ok_or(euclean())?;
        while let Some(claim) = pending.peek() {
            let split = run.partition_point(|old| old.offset < claim.offset);
            if split == run.len() {
                break;
            }
            record(&run[..split])?;
            record(core::slice::from_ref(*claim))?;
            pending.next();
            run = &run[split..];
        }
        record(run)?;
        start = stop + 1;
    }
    for claim in pending {
        record(core::slice::from_ref(claim))?;
    }
    Ok(())
}

fn sort_payload_claims(sb: *mut c_void, payload: &mut [PagedClaim]) -> Result {
    const MIN_COMPACT_SORT_CLAIMS: usize = 4096;
    if payload.is_sorted_by_key(|claim| claim.offset) {
        return Ok(());
    }
    // This scratch is optional. Fall back to the constant-space sort under
    // memory pressure instead of reclaiming or invoking the OOM killer.
    if payload.len() < MIN_COMPACT_SORT_CLAIMS {
        sort_paged_claims(payload);
        return Ok(());
    }
    // Verified offsets are page aligned. A packed record sorts by block
    // number and then by source index. Larger values use full-width pairs.
    let packed = u32::try_from(payload.len() - 1).is_ok()
        && payload.iter().all(|claim| u32::try_from(claim.offset / PAGE as u64).is_ok());
    let compact = if packed {
        sort_claim_order(payload, |offset, index| {
            (offset / PAGE as u64) << 32 | index as u64
        }, |entry| *entry, |entry, index| {
            let source = *entry as u32 as usize;
            *entry = index as u64;
            source
        })?
    } else {
        sort_claim_order(
            payload, |offset, index| (offset, index), |entry| entry.0,
            |entry, index| core::mem::replace(&mut entry.1, index),
        )?
    };
    // SAFETY: The mount owns the live superblock during claim verification.
    unsafe { super::cfs_account_indexed_sort(sb, compact, packed) };
    if !compact {
        sort_paged_claims(payload);
    }
    Ok(())
}

fn sort_claim_order<T: Copy>(
    payload: &mut [PagedClaim],
    encode: impl Fn(u64, usize) -> T,
    key: impl Fn(&T) -> u64,
    settle: impl Fn(&mut T, usize) -> usize,
) -> Result<bool> {
    let Ok(mut order) = KVVec::with_capacity(payload.len(), GFP_NOWAIT) else {
        return Ok(false);
    };
    for (index, claim) in payload.iter().enumerate() {
        order.push(encode(claim.offset, index), GFP_KERNEL)?;
    }
    super::sort_physical_offsets(&mut order, key);
    // Each source index occurs once. Resolve cycles in place, marking each
    // destination as settled by replacing its source index.
    for start in 0..order.len() {
        let mut source = settle(&mut order[start], start);
        if source == start {
            continue;
        }
        let held = payload[start];
        let mut dest = start;
        while source != start {
            payload[dest] = payload[source];
            dest = source;
            source = settle(&mut order[dest], dest);
        }
        payload[dest] = held;
    }
    Ok(true)
}

fn sort_indexed_claims(
    sb: *mut c_void,
    payload: &mut KVVec<PagedClaim>,
    metadata: &mut [PagedClaim],
) -> Result {
    sort_payload_claims(sb, payload)?;
    sort_paged_claims(metadata);
    let Some(last_metadata) = metadata.last() else { return Ok(()) };
    if payload.last().is_none_or(|claim| claim.offset <= metadata[0].offset) {
        payload.extend_from_slice(metadata, GFP_KERNEL)?;
        return Ok(());
    }
    let mut first = payload.len();
    let mut second = metadata.len();
    let total = first.checked_add(second).ok_or(EOVERFLOW)?;
    payload.resize(total, *last_metadata, GFP_KERNEL)?;
    if last_metadata.offset <= payload[0].offset {
        // Shift backward in disjoint slices, each no longer than the shift.
        for begin in (0..first).step_by(second).rev() {
            let end = first.min(begin + second);
            let (source, destination) = payload.split_at_mut(begin + second);
            destination[..end - begin].copy_from_slice(&source[begin..end]);
        }
        payload[..second].copy_from_slice(metadata);
        return Ok(());
    }
    // Merge from the end so an unread payload claim is never overwritten.
    while second != 0 {
        let to = first + second - 1;
        if first != 0 && payload[first - 1].offset > metadata[second - 1].offset {
            first -= 1;
            payload[to] = payload[first];
        } else {
            second -= 1;
            payload[to] = metadata[second];
        }
    }
    Ok(())
}

fn load_namespace(
    sb: *mut c_void,
    checkpoint: IndexedCheckpoint,
    verify: bool,
    writable: bool,
    verified_mount: Option<&IndexedMount>,
    extent_edits: &[IndexedExtentEdit],
    count_claims: bool,
    claim_cache: Option<&mut KVVec<PagedClaim>>,
    pages: &mut [extent_wire::Page],
) -> Result<(IndexedMount, PagedClaims)> {
    let mut claims = PagedClaims::default();
    let mut mount = IndexedMount {
        verified: verify,
        checkpoint,
        attribute_root: None,
        enforce_acl: false,
        attribute_allocations: KVVec::new(),
        attribute_owners: KVVec::new(),
        inodes: KVVec::new(),
        inode_height: 0,
        entries: KVVec::new(),
        directory_branches: core::array::from_fn(|_| KVVec::new()),
        inode_pages: KVVec::new(),
        directory_pages: KVVec::new(),
        names: KVVec::new(),
        space: PagedSpace::default(),
        totals: None,
        orphans: IndexedOrphans::default(),
        orphan_numbers: KVVec::new(),
        recompressible_offsets: None,
        roots: 1,
        allocator: None,
        claim_cache: KVVec::new(),
        encoder: super::zstd::Encoder::default(),
        encode_output: None,
        write_scratch: None,
    };
    let geometry = extent_wire::Geometry::new(START, checkpoint.capacity, checkpoint.sequence)?;
    let read = |offset, page: &mut extent_wire::Page| {
        // SAFETY: The block device and exclusive scratch remain live through I/O.
        kernel::error::to_result(unsafe { cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE) })
    };
    namespace_tree::walk_nodes(
        checkpoint.inode_root,
        Index::Inode,
        geometry,
        pages,
        read,
        |address, level, page| {
            // The root is visited first and its level determines every leaf depth.
            if mount.inode_height == 0 {
                mount.inode_height = level + 1;
            }
            if verify {
                claims.sorted.push(
                    PagedClaim::metadata(address, Index::Inode as u32),
                    GFP_KERNEL,
                )?;
            }
            if let Some(page) = page {
                let leaf = InodeLeaf::decode(page, address, START, checkpoint.capacity)
                    .map_err(|_| euclean())?;
                for record in leaf.records() {
                    if (record.is_symlink() && checkpoint.format != indexed_checkpoint::IndexedFormat::Extended)
                        || record.number >= checkpoint.next_inode
                        || usize::try_from(record.number).is_err()
                    {
                        return Err(euclean());
                    }
                    mount.inodes.push(
                        MountedInode {
                            record,
                            leaf: address,
                            fits_timestamps: leaf.fits_timestamps(),
                            parent: None,
                            links: if directory(record) { 2 } else { 0 },
                            rooted: record.number == 1,
                            payload: extent_wire::PayloadTotals::default(),
                            payload_end: 0,
                        },
                        GFP_KERNEL,
                    )?;
                }
            }
            Ok::<_, kernel::error::Error>(())
        },
    )?;
    mount.inode(1)?;
    if let Some(previous) = verified_mount.filter(|previous| {
        previous.checkpoint.directory_root == checkpoint.directory_root
    }) {
        // The directory root is immutable and the prior snapshot verified
        // every page. Check its links against the new inode table as usual.
        claims.sorted.extend_from_slice(&previous.directory_pages, GFP_KERNEL)?;
        if mount.inodes.len() == previous.inodes.len()
            && mount.inodes.iter().zip(&previous.inodes).all(|(new, old)| {
                new.record.number == old.record.number
                    && new.record.mode & 0o170000 == old.record.mode & 0o170000
            })
        {
            // Parent indices and link counts depend only on the directory
            // tree and the ordered inode identities and types.
            for (new, old) in mount.inodes.iter_mut().zip(&previous.inodes) {
                new.parent = old.parent;
                new.links = old.links;
                new.rooted = old.rooted;
            }
        } else {
            for entry in &previous.entries {
                mount.account_directory_link(entry.parent, entry.inode)?;
            }
        }
    } else {
        let mut reads = 0;
        let walked = namespace_tree::walk_nodes(
            checkpoint.directory_root,
            Index::Directory,
            geometry,
            pages,
            |offset, page| {
                reads += 1;
                read(offset, page)
            },
            |address, level, page| {
                if verify {
                    claims.sorted.push(
                        PagedClaim::metadata(address, Index::Directory as u32),
                        GFP_KERNEL,
                    )?;
                }
                if let Some(page) = page {
                    let leaf = DirectoryLeaf::decode(page, address, START, checkpoint.capacity)
                        .map_err(|_| euclean())?;
                    for entry in leaf.records() {
                        mount.add_entry(address, entry)?;
                    }
                } else if writable {
                    // Preorder traversal reaches each branch before its first entry.
                    // Branches at the same level are visited in key order.
                    mount.directory_branches[usize::from(level - 1)].push(
                        DirectoryBranch {
                            first_entry: mount.entries.len(),
                            address,
                        },
                        GFP_KERNEL,
                    )?;
                }
                Ok::<_, kernel::error::Error>(())
            },
        );
        // SAFETY: The caller pins the superblock across namespace validation.
        unsafe { super::cfs_account_indexed_directory_reads(sb, reads) };
        walked?;
    }
    mount.verify_namespace(writable)?;
    // One-block extents never enter the recompression scan. When orphan
    // membership is unchanged, a path edit affects only its own payload.
    let candidate_unchanged = extent_edits.iter().all(|edit| {
        let one_block = |claim: PagedClaim| claim.allocated() <= PAGE as u64;
        one_block(edit.payload) && edit.replaced.is_none_or(one_block)
    });
    let prior_candidates = verified_mount
        .filter(|previous| {
            previous.orphan_numbers[..] == mount.orphan_numbers[..]
        })
        .and_then(|previous| previous.recompressible_offsets.as_ref());
    let rebuild_candidates = writable && prior_candidates.is_none();
    if rebuild_candidates {
        mount.recompressible_offsets = Some(KVVec::new());
    } else if let Some(prior) = prior_candidates.filter(|_| writable && !candidate_unchanged) {
        let capacity = prior.len().checked_add(extent_edits.len()).ok_or(EOVERFLOW)?;
        let mut candidates = KVVec::with_capacity(capacity, GFP_KERNEL)?;
        for &offset in prior {
            if !extent_edits.iter().any(|edit| edit.replaced.is_some_and(|old| old.offset == offset)) {
                candidates.push(offset, GFP_KERNEL)?;
            }
        }
        for edit in extent_edits {
            if edit.payload.allocated() > PAGE as u64 {
                let (key, _) = edit.payload.as_payload().ok_or(euclean())?;
                if mount.inodes[mount.inode_index(key.0)?].links != 0 {
                    candidates.push(edit.payload.offset, GFP_KERNEL)?;
                }
            }
        }
        mount.recompressible_offsets = Some(candidates);
    }
    if verify {
        let verified_extents = verified_mount
            .map(|previous| previous.allocator.as_ref().map(|(claims, _)| claims).ok_or(euclean()))
            .transpose()?;
        let mut namespace = core::mem::take(&mut claims.sorted);
        if writable {
            // Only the writable snapshot can become a transaction predecessor.
            sort_paged_claims(&mut namespace);
            for claim in &namespace {
                if claim.node_kind() == Index::Inode as u32 {
                    mount.inode_pages.push(*claim, GFP_KERNEL)?;
                } else {
                    mount.directory_pages.push(*claim, GFP_KERNEL)?;
                }
            }
        }
        let mut expected_claims = None;
        if let (Some(previous), Some(prior_mount)) = (verified_extents, verified_mount) {
            // Additions and removals include private nodes that were created
            // and then superseded within this transaction. They cancel out.
            let additions = extent_edits.iter().map(|edit| edit.reservation.metadata().len() + 1).sum();
            let removals: usize = extent_edits.iter()
                .map(|edit| edit.obsolete_count + usize::from(edit.replaced.is_some()))
                .sum();
            let old_namespace = prior_mount.inode_pages.len() + prior_mount.directory_pages.len();
            let capacity = previous.sorted.len().checked_sub(old_namespace).ok_or(euclean())?
                .checked_add(namespace.len())
                .and_then(|count| count.checked_add(additions))
                .ok_or(EOVERFLOW)?
                .checked_sub(removals).ok_or(euclean())?;
            let started = super::monotonic::now_ns();
            let reserved = if let Some(cache) = claim_cache.filter(|cache| cache.capacity() >= capacity) {
                // SAFETY: Validation owns a live superblock for metric accounting.
                unsafe { super::cfs_account_indexed_claim_reuse(sb) };
                Ok(core::mem::take(cache))
            } else {
                KVVec::with_capacity(capacity, GFP_KERNEL)
            };
            // SAFETY: Validation owns a live superblock for metric accounting.
            unsafe { super::cfs_account_indexed_claims(sb, started, true) };
            claims.sorted = reserved?;
            expected_claims = Some(capacity);
        }
        if let Some(previous) = verified_mount {
            let mut staged = mount.inodes.iter_mut();
            let mut next = staged.next();
            for prior in previous.inodes.iter().filter(|inode| inode.payload_end != 0) {
                while next.as_ref().is_some_and(|inode| inode.record.number < prior.record.number) {
                    next = staged.next();
                }
                let inode = next.take().ok_or(euclean())?;
                if inode.record.number != prior.record.number
                    || inode.record.mode & 0o170000 != prior.record.mode & 0o170000
                    || inode.record.size < prior.payload_end
                    || (inode.record.is_symlink() && inode.record.size != prior.record.size)
                {
                    return Err(euclean());
                }
                inode.payload = prior.payload;
                inode.payload_end = prior.payload_end;
                next = staged.next();
            }
            claims.payload = verified_extents.ok_or(euclean())?.payload;
        }
        for edit in extent_edits {
            let (key, extent) = edit.payload.as_payload().ok_or(euclean())?;
            let index = mount.inode_index(key.0)?;
            let inode = &mut mount.inodes[index];
            if let Some(replaced) = edit.replaced {
                let (old_key, old) = replaced.as_payload().ok_or(euclean())?;
                // The last visible offset can be reused only for non-shrinking
                // path edits. Truncate and punch use the full validation path.
                if old_key != key || extent.visible < old.visible {
                    return Err(euclean());
                }
                let totals = extent_wire::PayloadTotals::from_extent(old);
                inode.payload.remove(totals)?;
                claims.payload.remove(totals)?;
            }
            claims.payload.add(inode.account_extent(key, extent)?)?;
        }
        if verified_extents.is_none() {
            // Geometric growth can keep two large buffers live during the
            // walk and leaves spare capacity pinned into the first write.
            // Count verified records before allocating the mount map.
            const COUNT_THRESHOLD: u64 = 4 * 1024 * 1024 * 1024;
            if count_claims && mount.inodes.iter().fold(0u64, |bytes, inode| {
                bytes.saturating_add(inode.record.allocated)
            }) >= COUNT_THRESHOLD {
                let limit = (checkpoint.capacity - START) / PAGE as u64;
                let count = extent_wire::count_claims(
                    checkpoint.extent_root, geometry, pages, read, namespace.len(), limit,
                )?;
                claims.sorted = KVVec::with_capacity(count, GFP_KERNEL)?;
            }
        }
        let mut record_claims = |batch: &[PagedClaim]| -> Result {
            if verified_mount.is_some() && !rebuild_candidates {
                claims.sorted.extend_from_slice(batch, GFP_KERNEL)?;
                return Ok(());
            }
            for claim in batch {
                let Some((key, extent)) = claim.as_payload() else { continue };
                let candidate = rebuild_candidates && extent.stored as usize > PAGE;
                if verified_mount.is_none() || candidate {
                    let index = mount.inode_index(key.0)?;
                    let inode = &mut mount.inodes[index];
                    if verified_mount.is_none() {
                        claims.payload.add(inode.account_extent(key, extent)?)?;
                    }
                    if candidate && inode.links != 0 {
                        if let Some(candidates) = &mut mount.recompressible_offsets {
                            candidates.push(claim.offset, GFP_KERNEL)?;
                        }
                    }
                }
            }
            claims.sorted.extend_from_slice(batch, GFP_KERNEL)?;
            Ok(())
        };
        if let Some(previous) = verified_mount {
            let prior_claims = verified_extents.ok_or(euclean())?;
            let started = super::monotonic::now_ns();
            let staged = merge_verified_claims(
                extent_edits,
                prior_claims,
                &previous.inode_pages,
                &previous.directory_pages,
                &namespace,
                record_claims,
            );
            // SAFETY: Validation owns a live superblock for metric accounting.
            unsafe { super::cfs_account_indexed_claims(sb, started, false) };
            staged?;
            if expected_claims != Some(claims.sorted.len()) {
                return Err(euclean());
            }
        } else {
            extent_wire::walk_items(checkpoint.extent_root, geometry, pages, read, |item| {
                match item {
                    extent_wire::Item::Node(address) => {
                        namespace.push(PagedClaim::node(address), GFP_KERNEL)?;
                        Ok(())
                    }
                    extent_wire::Item::Payload(key, extent) => {
                        record_claims(core::slice::from_ref(&PagedClaim::payload(key, extent)))
                    }
                }
            })?;
            sort_indexed_claims(sb, &mut claims.sorted, &mut namespace)?;
        }
        // A namespace transaction with a verified predecessor checks every
        // overlap while merging both checkpoints to rebuild free ranges.
        // Standalone loads still need to validate their own allocations.
        if (verified_mount.is_none()
            && claims
                .sorted
                .windows(2)
                .any(|pair| pair[0].end() > pair[1].offset))
            || mount
                .inodes
                .iter()
                .any(|inode| inode.payload.allocated != inode.record.allocated)
        {
            return Err(euclean());
        }
    }
    Ok((mount, claims))
}

#[derive(Eq, PartialEq)]
struct AttributeAllocation {
    range: core::ops::Range<u64>,
    inode: u64,
    name: [u8; 255],
    len: u32,
    checksum: u32,
}

struct AttributeOwner {
    inode: u64,
    kind: u16,
    access_mode: Option<u16>,
}

// Distinguish external value blocks from all namespace and extent nodes.
const ATTRIBUTE_VALUE_CLAIM: u32 = 4;

fn load_mount_namespace(
    sb: *mut c_void,
    checkpoint: IndexedCheckpoint,
    attribute_root: Option<u64>,
    verify: bool,
    writable: bool,
    enforce_acl: bool,
    pages: &mut [extent_wire::Page],
) -> Result<(IndexedMount, PagedClaims)> {
    let (mut mount, mut claims) =
        load_namespace(sb, checkpoint, verify, writable, None, &[], true, None, pages)?;
    load_attribute_claims(sb, attribute_root, enforce_acl, &mut mount, &mut claims, pages)?;
    Ok((mount, claims))
}

fn load_attribute_claims(
    sb: *mut c_void,
    attribute_root: Option<u64>,
    enforce_acl: bool,
    mount: &mut IndexedMount,
    claims: &mut PagedClaims,
    pages: &mut [extent_wire::Page],
) -> Result {
    use super::attribute_page::{self, Value};

    let checkpoint = mount.checkpoint;
    let mut values = KVVec::new();
    let mut owners = KVVec::<AttributeOwner>::new();
    if let Some(attribute_root) = attribute_root.filter(|&root| root != 0) {
        let geometry = extent_wire::Geometry::new(START, checkpoint.capacity, checkpoint.sequence)?;
        let mut scratch = Buffer::new(64 * 1024)?;
        let mut metadata = KVVec::new();
        let mut verified_pages = 0;
        let result = attribute_page::verify_tree(
            attribute_root,
            geometry,
            (pages, Some(scratch.bytes_mut())),
            |offset, bytes| {
                // SAFETY: The mount pins sb and bytes is exclusive through the read.
                kernel::error::to_result(unsafe {
                    cfs_read_bytes(sb, offset, bytes.as_mut_ptr(), bytes.len())
                })
            },
            |entry| {
                if !(entry.name.starts_with(b"user.")
                    || entry.name.starts_with(b"trusted.")
                    || (enforce_acl && attribute_page::is_acl(entry.name)))
                {
                    // An older kernel must never mount a volume while ignoring
                    // metadata that can affect VFS or LSM permission decisions.
                    return Err(eopnotsupp());
                }
                let record = mount.inode(entry.inode).map_err(|_| euclean())?;
                if owners.last().is_none_or(|owner| owner.inode != entry.inode) {
                    owners.push(AttributeOwner {
                        inode: entry.inode,
                        kind: record.mode & 0o170000,
                        access_mode: None,
                    }, GFP_KERNEL)?;
                }
                if entry.name == b"system.posix_acl_access" {
                    owners.last_mut().ok_or(euclean())?.access_mode = Some(record.mode & 0o777);
                }
                Ok(record.mode)
            },
            |range, owner| {
                let before_end = claims.sorted.partition_point(|claim| claim.offset < range.end);
                if before_end != 0 && claims.sorted[before_end - 1].end() > range.start {
                    return Err(euclean());
                }
                let kind = if let Some(record) = owner {
                    let Value::External { len, checksum, .. } = record.value else {
                        return Err(euclean());
                    };
                    let mut name = [0; 255];
                    name[..record.name.len()].copy_from_slice(record.name);
                    values.push(AttributeAllocation {
                        range: range.clone(), inode: record.inode, name, len, checksum,
                    }, GFP_KERNEL)?;
                    ATTRIBUTE_VALUE_CLAIM
                } else {
                    verified_pages += 1;
                    Index::Attribute as u32
                };
                for offset in range.step_by(PAGE) {
                    metadata.push(PagedClaim::metadata(offset, kind), GFP_KERNEL)?;
                }
                Ok(())
            },
        );
        // SAFETY: Verification keeps the superblock pinned.
        unsafe { super::cfs_account_indexed_attribute_validation(sb, verified_pages, false) };
        result?;
        claims.sorted.extend_from_slice(&metadata, GFP_KERNEL)?;
        sort_paged_claims(&mut claims.sorted);
        if claims.sorted.windows(2).any(|pair| pair[0].end() > pair[1].offset) {
            return Err(euclean());
        }
        values.sort_unstable_by_key(|claim| claim.range.start);
    }
    mount.attribute_root = attribute_root;
    mount.enforce_acl = enforce_acl;
    mount.attribute_allocations = values;
    mount.attribute_owners = owners;
    Ok(())
}

fn verify_retained_attribute_values(
    current: &[AttributeAllocation],
    mut previous: &[AttributeAllocation],
) -> Result {
    for claim in current {
        while let [first, rest @ ..] = previous {
            if first.range.end > claim.range.start {
                if first.range.start < claim.range.end && first != claim {
                    return Err(euclean());
                }
                break;
            }
            previous = rest;
        }
    }
    Ok(())
}

#[no_mangle]
unsafe extern "C" fn cfs_load_indexed(
    sb: *mut c_void,
    capacity: u64,
    writable: bool,
    verify: bool,
    enforce_acl: bool,
    write_batch_chunks: u32,
    metadata: *mut *mut u8,
    length: *mut usize,
    info: *mut MountInfo,
    uuid: *mut [u8; 16],
    sequence: *mut u64,
    degraded: *mut bool,
    fallback_error: *mut i32,
) -> i32 {
    let result = (|| -> Result {
        let chunks = write_batch_chunks as usize;
        if !(1..=MAX_INDEXED_WRITE_BATCH_CHUNKS).contains(&chunks) {
            return Err(EINVAL);
        }
        let mut scratch = Buffer::new(PAGE * WALK_PAGES)?;
        let pages = scratch.bytes_mut().as_chunks_mut::<PAGE>().0;
        let mut read_error = false;
        let mut read = |offset, page: &mut extent_wire::Page| {
            // SAFETY: The block device stays live and page is exclusive.
            let result = kernel::error::to_result(unsafe {
                cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE)
            });
            if !writable && result == Err(EIO) {
                read_error = true;
                // A failed read is neither a valid checkpoint nor a blank slot.
                page.fill(0xff);
                Ok(())
            } else {
                result
            }
        };
        let slot = pages.first_mut().ok_or(euclean())?;
        let mut current_attributes = None;
        let mut previous_attributes = None;
        let mut retained = match IndexedCheckpoints::load(capacity, slot, &mut read) {
            Err(error) if error == eopnotsupp() => {
                let (current, previous, degraded) =
                    load_attribute_pair(capacity, slot, &mut read)?;
                current_attributes = Some(current.root);
                previous_attributes = previous.map(|slot| slot.root);
                IndexedCheckpoints {
                    current: current.base,
                    previous: previous.map(|slot| slot.base),
                    degraded,
                }
            }
            selected => selected.map_err(|error| if read_error { EIO } else { error })?,
        };
        // Attribute ownership must be verified before exposing xattrs or ACLs,
        // including on a plain read-only mount.
        let verify = verify || current_attributes.is_some();
        if writable && !verify {
            return Err(EROFS);
        }
        if writable && retained.degraded {
            return Err(euclean());
        }
        let mut fallback = if retained.degraded {
            if read_error { EIO.to_errno() } else { euclean().to_errno() }
        } else {
            0
        };
        let recoverable = |error| !writable && (error == euclean() || error == EIO);
        let (mut mount, claims) = match load_mount_namespace(
            sb, retained.current, current_attributes, verify, writable, enforce_acl, pages,
        ) {
            Ok(loaded) => loaded,
            Err(error) if recoverable(error) => {
                let previous = retained.previous.take().ok_or(error)?;
                let loaded = load_mount_namespace(sb, previous, previous_attributes, verify, false, enforce_acl, pages)?;
                retained.current = previous;
                retained.degraded = true;
                fallback = error.to_errno();
                loaded
            }
            Err(error) => return Err(error),
        };
        let checkpoint = retained.current;
        let previous = if verify {
            match retained
                .previous
                .map(|previous| load_mount_namespace(sb, previous, previous_attributes, true, false, enforce_acl, pages))
                .transpose()
            {
                Ok(previous) => previous,
                Err(error) if recoverable(error) => {
                    retained.previous = None;
                    retained.degraded = true;
                    fallback = error.to_errno();
                    None
                }
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        mount.roots += u32::from(retained.previous.is_some());
        mount.update_totals();
        let root = mount.inode(1)?;
        let count = u32::try_from(mount.inodes.len()).map_err(|_| euclean())?;
        // A degraded checkpoint set can report verified payload usage, but not free ranges.
        if retained.degraded {
            mount.space.payload = claims.payload;
        } else if verify {
            if let Some((prior, _)) = previous.as_ref() {
                verify_retained_attribute_values(&mount.attribute_allocations, &prior.attribute_allocations)?;
                if mount.inodes.iter().any(|inode| {
                    inode.record.number < prior.checkpoint.next_inode
                        && prior.inode_index(inode.record.number).is_err()
                }) {
                    return Err(euclean());
                }
            }
            let older = previous
                .as_ref()
                .map_or(&[][..], |(_, claims)| &claims.sorted);
            let mut gaps = PagedGaps::new();
            mount.space = merge_paged_claims(&claims, older, checkpoint.capacity, |gap| {
                if writable {
                    gaps.push(gap, GFP_KERNEL)?;
                }
                Ok(())
            })?;
            if writable {
                mount.allocator = Some((claims, gaps));
            }
        }
        let free_blocks = mount.space.free_bytes / PAGE as u64;
        let boxed = KBox::new(mount, GFP_KERNEL)?;
        // SAFETY: The outputs are distinct writable slots owned by the mount caller.
        unsafe {
            info.write(MountInfo {
                image_len: checkpoint.capacity,
                free_blocks,
                max_file_size: crate::disk_v2::MAX_SIZE,
                max_extents: 0,
                entries: count - 1,
                file_slots: count,
                subdirs: root.links - 2,
                max_stored: format::MAX_STORED,
                chunk_size: format::CHUNK,
                write_batch: chunks * format::CHUNK,
                name_max: directory_page::NAME_MAX,
            });
            metadata.write(KBox::into_raw(boxed).cast());
            length.write(size_of::<IndexedMount>());
            uuid.write(checkpoint.uuid);
            sequence.write(checkpoint.sequence);
            degraded.write(retained.degraded);
            fallback_error.write(fallback);
        }
        Ok(())
    })();
    result.map_or_else(|e| e.to_errno(), |()| 0)
}

struct IndexedAttributeStage {
    batch: IndexedWriteBatch<'static>,
    next: IndexedCheckpoint,
    expected: InodeRecord,
}

#[no_mangle]
unsafe extern "C" fn cfs_prepare_set_indexed_attrs(
    sb: *mut c_void,
    metadata: *mut u8,
    number: u64,
    mode: u16,
    uid: u32,
    gid: u32,
    set_atime: bool,
    set_mtime: bool,
    atime_ns: i64,
    mtime_ns: i64,
    ctime_ns: i64,
    acl: *const u8,
    acl_len: usize,
    prepared: *mut *mut IndexedUpdate,
    staged: *mut *mut IndexedAttributeStage,
) -> i32 {
    let result = (|| -> Result<i32> {
        // SAFETY: The caller pins the mount and holds the snapshot lock for write.
        let mount = unsafe { &mut *metadata.cast::<IndexedMount>() };
        let index = mount.inode_index(number)?;
        let mounted_inode = &mount.inodes[index];
        let inode = mounted_inode.record;
        let atime_ns = if set_atime { atime_ns } else { inode.atime_ns };
        let mtime_ns = if set_mtime { mtime_ns } else { inode.mtime_ns };
        if !acl.is_null() {
            // SAFETY: C pins the serialized ACL for acl_len bytes.
            let value = unsafe { slice::from_raw_parts(acl, acl_len) };
            let updated = InodeRecord {
                mode: (inode.mode & !0o3777) | mode, uid, gid, atime_ns, mtime_ns, ctime_ns, ..inode
            };
            let edit = AttributeEdit {
                name: b"system.posix_acl_access", value: Some(value), create: false, replace: true,
            };
            mount.with_write_scratch(WALK_PAGES + INDEXED_METADATA_BATCH_PAGES, |mount, scratch| {
                // SAFETY: C pins the device, serializes updates, and lends the output.
                unsafe { stage_attribute_edit(sb, mount, updated, edit, scratch, prepared) }
            })?;
            return Ok(1);
        }
        let mode_or_owner_changed =
            inode.mode & 0o3777 != mode || inode.uid != uid || inode.gid != gid;
        let update_times =
            inode.atime_ns != atime_ns || inode.mtime_ns != mtime_ns || inode.ctime_ns != ctime_ns;
        if !mode_or_owner_changed && !update_times {
            return Ok(0);
        }
        let repack = update_times && !mounted_inode.fits_timestamps;
        let full_validation = repack || (mount.enforce_acl && inode.mode & 0o777 != mode & 0o777);
        mount.with_write_scratch(WALK_PAGES + INDEXED_METADATA_BATCH_PAGES, |mount, scratch| {
            let (_, gaps) = mount.allocator.as_ref().ok_or(EROFS)?;
            let current = mount.checkpoint;
            let sequence = current.sequence.checked_add(1).ok_or(ENOSPC)?;
            let (pages, staging) = scratch.bytes_mut().as_chunks_mut::<PAGE>().0.split_at_mut(WALK_PAGES);
            let staging = &mut staging[..INDEXED_METADATA_BATCH_PAGES];
            let mut batch = if full_validation {
                IndexedWriteBatch::from_storage(IndexedBatchStorage::Borrowed(staging), None)?
            } else {
                IndexedWriteBatch::new(usize::from(mount.inode_height), None)?
            };
            let mut free = gaps.iter().cloned().flat_map(|range| range.step_by(PAGE));
            let geometry = extent_wire::Geometry::new(START, current.capacity, current.sequence)?;
            let edit = |inode: &mut InodeRecord| {
                inode.mode = (inode.mode & !0o3777) | mode;
                inode.uid = uid;
                inode.gid = gid;
                inode.atime_ns = atime_ns;
                inode.mtime_ns = mtime_ns;
                inode.ctime_ns = ctime_ns;
            };
            let inode_root = edit_inode_tree(
                mount,
                geometry,
                number,
                update_times,
                edit,
                pages,
                |offset, page| {
                    // SAFETY: The pinned device and exclusive scratch cover the read.
                    kernel::error::to_result(unsafe {
                        cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE)
                    })
                },
                || free.next().ok_or(ENOSPC),
                |offset, page| {
                    if full_validation {
                        // SAFETY: The allocator reserved the page outside the retained roots.
                        unsafe { batch.queue_metadata(sb, offset, page) }
                    } else {
                        batch.push(offset, page)
                    }
                },
            )?;
            let next = IndexedCheckpoint {
                sequence,
                inode_root,
                ..current
            };
            if full_validation {
                // SAFETY: The caller pins the device and serializes the transaction.
                unsafe {
                    batch.submit(sb)?;
                    prepare_indexed_update(sb, mount, next, &[], scratch, prepared)?;
                }
            } else {
                let mut expected = inode;
                edit(&mut expected);
                let IndexedBatchStorage::Owned(buffer) = batch.staged else {
                    return Err(euclean());
                };
                let stage = KBox::new(IndexedAttributeStage {
                    batch: IndexedWriteBatch {
                        payload: None,
                        staged: IndexedBatchStorage::Owned(buffer),
                        offsets: batch.offsets,
                        count: batch.count,
                    },
                    next,
                    expected,
                }, GFP_KERNEL)?;
                // SAFETY: C exclusively lends the output slot and takes ownership.
                unsafe { staged.write(KBox::into_raw(stage)) };
            }
            Ok(1)
        })
    })();
    result.unwrap_or_else(|error| error.to_errno())
}

#[no_mangle]
unsafe extern "C" fn cfs_write_staged_indexed_attrs(
    sb: *mut c_void,
    staged: *const IndexedAttributeStage,
) -> i32 {
    // SAFETY: The caller pins the device, batch, and every reserved block until completion.
    unsafe { (*staged).batch.submit(sb) }.map_or_else(|error| error.to_errno(), |()| 0)
}

#[no_mangle]
unsafe extern "C" fn cfs_finish_staged_indexed_attrs(
    sb: *mut c_void,
    metadata: *mut u8,
    staged: *mut IndexedAttributeStage,
    write_status: i32,
    prepared: *mut *mut IndexedUpdate,
) -> i32 {
    // SAFETY: C transfers the unique staged allocation back even if I/O failed.
    let staged = unsafe { KBox::from_raw(staged) };
    if write_status != 0 {
        return write_status;
    }
    // SAFETY: C reacquired the exclusive snapshot lock and still owns the checkpoint slot.
    let mount = unsafe { &mut *metadata.cast::<IndexedMount>() };
    let result = mount.with_write_scratch(WALK_PAGES, |mount, scratch| {
        // SAFETY: The completed writes and reserved blocks still belong to this transaction.
        unsafe { prepare_indexed_attrs(sb, mount, staged.next, staged.expected, scratch, prepared) }
    });
    result.map_or_else(|error| error.to_errno(), |()| 1)
}

// SAFETY: The caller pins the device and serializes validation and publication.
unsafe fn verify_retained_claims(
    sb: *mut c_void,
    next: &PagedClaims,
    current: &PagedClaims,
    capacity: u64,
) -> Result<(PagedSpace, PagedGaps)> {
    let mut gaps = PagedGaps::new();
    let started = super::monotonic::now_ns();
    let space = merge_paged_claims(next, &current.sorted, capacity, |gap| {
        gaps.push(gap, GFP_KERNEL)?;
        Ok(())
    });
    // SAFETY: The caller keeps the superblock pinned.
    unsafe { super::cfs_account_indexed_retained_merge(sb, started) };
    Ok((space?, gaps))
}

// SAFETY: The caller pins the device, serializes staging, and lends the output.
unsafe fn prepare_indexed_attrs(
    sb: *mut c_void,
    mount: &IndexedMount,
    next: IndexedCheckpoint,
    expected: InodeRecord,
    scratch: &mut Buffer,
    prepared: *mut *mut IndexedUpdate,
) -> Result {
    let current = mount.checkpoint;
    let edited = mount.inode_index(expected.number)?;
    let old_leaf = mount.inodes[edited].leaf;
    let mut new_leaf = None;
    let (current_claims, _) = mount.allocator.as_ref().ok_or(EROFS)?;
    let geometry = extent_wire::Geometry::new(START, next.capacity, next.sequence)?;
    let started = super::monotonic::now_ns();
    let checked = (|| -> Result<_> {
        let mut inode_pages = KVVec::new();
        let mut seen = 0;
        namespace_tree::walk(
            next.inode_root,
            Index::Inode,
            geometry,
            scratch.bytes_mut().as_chunks_mut::<PAGE>().0,
            |offset, page| {
                // SAFETY: The device is pinned and the walker exclusively borrows this page.
                kernel::error::to_result(unsafe {
                    cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE)
                })
            },
            |address, page| {
                inode_pages.push(
                    PagedClaim::metadata(address, Index::Inode as u32),
                    GFP_KERNEL,
                )?;
                if let Some(page) = page {
                    let leaf = InodeLeaf::decode(page, address, START, next.capacity)
                        .map_err(|_| euclean())?;
                    for record in leaf.records() {
                        let cached = mount.inodes.get(seen).ok_or(euclean())?;
                        let wanted = if seen == edited {
                            expected
                        } else {
                            cached.record
                        };
                        if record != wanted || leaf.fits_timestamps() != cached.fits_timestamps {
                            return Err(euclean());
                        }
                        if cached.leaf == old_leaf {
                            if *new_leaf.get_or_insert(address) != address {
                                return Err(euclean());
                            }
                        } else if cached.leaf != address {
                            return Err(euclean());
                        }
                        seen += 1;
                    }
                }
                Ok::<_, kernel::error::Error>(())
            },
        )?;
        if seen != mount.inodes.len() {
            return Err(euclean());
        }
        sort_paged_claims(&mut inode_pages);
        let expected_claims = current_claims.sorted.len()
            .checked_sub(mount.inode_pages.len()).ok_or(euclean())?
            .checked_add(inode_pages.len()).ok_or(EOVERFLOW)?;
        let mut claims = PagedClaims {
            sorted: KVVec::with_capacity(expected_claims, GFP_KERNEL)?,
            payload: current_claims.payload,
        };
        merge_verified_claims(
            &[],
            current_claims,
            &mount.inode_pages,
            &[],
            &inode_pages,
            |run| {
                claims.sorted.extend_from_slice(run, GFP_KERNEL)?;
                Ok(())
            },
        )?;
        if claims.sorted.len() != expected_claims {
            return Err(euclean());
        }
        // SAFETY: The device is pinned for checkpoint validation.
        let (space, gaps) =
            unsafe { verify_retained_claims(sb, &claims, current_claims, next.capacity) }?;
        Ok((claims, gaps, space, inode_pages))
    })();
    // SAFETY: The caller pins the device until accounting and publication complete.
    unsafe { super::cfs_account_indexed_checkpoint(sb, started, true) };
    let (claims, gaps, space, inode_pages) = checked?;
    let new_leaf = new_leaf.ok_or(euclean())?;
    let staged = KBox::new(IndexedUpdate {
        current,
        next,
        attribute_roots: mount.attribute_root.map(|root| (root, root)),
        changes: IndexedChanges::Attributes(IndexedAttributeEdits {
            edited, old_leaf, new_leaf, expected, inode_pages, claims, gaps, space,
        }),
        slot: Buffer::new(PAGE)?,
        deferred_chunks: 0,
        deferred_bytes: 0,
    }, GFP_KERNEL)?;
    // SAFETY: The caller owns the exclusive output slot and takes ownership.
    unsafe { prepared.write(KBox::into_raw(staged)) };
    Ok(())
}

// SAFETY: The device and current snapshot stay pinned through validation.
unsafe fn validate_indexed_update(
    sb: *mut c_void,
    mount: &mut IndexedMount,
    next: IndexedCheckpoint,
    attribute_root: Option<u64>,
    extent_edits: &[IndexedExtentEdit],
    scratch: &mut Buffer,
) -> Result<IndexedMount> {
    let current = mount.checkpoint;
    if mount.attribute_root.is_some() != attribute_root.is_some() {
        return Err(euclean());
    }
    let mut claim_cache = core::mem::take(&mut mount.claim_cache);
    let started = super::monotonic::now_ns();
    let checked = (|| -> Result<IndexedMount> {
        let (current_claims, _) = mount.allocator.as_ref().ok_or(EROFS)?;
        // The prior totals cover unchanged extent claims. A path edit supplies
        // the precise removal and insertion; other tree edits require a walk.
        // A transaction with an unchanged attribute tree can carry its
        // allocations forward in the incremental claim merge.
        let reuse_attributes = attribute_root.is_some_and(|root| root != 0)
            && attribute_root == mount.attribute_root
            && next.capacity == current.capacity
            && (next.extent_root == current.extent_root || !extent_edits.is_empty());
        let full_attribute_walk = !reuse_attributes && (mount.attribute_root.is_some_and(|root| root != 0)
            || attribute_root.is_some_and(|root| root != 0));
        let verified_mount = (!full_attribute_walk
            && next.capacity == current.capacity
            && (next.extent_root == current.extent_root || !extent_edits.is_empty()))
            .then_some(&*mount);
        let pages = scratch.bytes_mut().as_chunks_mut::<PAGE>().0;
        let tracked_edits = if full_attribute_walk { &[] } else { extent_edits };
        let (mut updated, mut claims) =
            load_namespace(
                sb, next, true, true, verified_mount,
                tracked_edits, false, Some(&mut claim_cache), pages,
            )?;
        if reuse_attributes {
            // Check the assumptions that make the existing owners and ACL
            // mode validation applicable to the next checkpoint.
            let mut inodes = updated.inodes.iter().peekable();
            for owner in &mount.attribute_owners {
                while inodes.peek().is_some_and(|inode| inode.record.number < owner.inode) {
                    inodes.next();
                }
                let mode = inodes.next().filter(|inode| inode.record.number == owner.inode)
                    .ok_or(euclean())?.record.mode;
                if mode & 0o170000 != owner.kind
                    || owner.access_mode.is_some_and(|bits| mode & 0o777 != bits)
                {
                    return Err(euclean());
                }
            }
            updated.attribute_root = attribute_root;
            updated.enforce_acl = mount.enforce_acl;
        } else {
            load_attribute_claims(sb, attribute_root, mount.enforce_acl, &mut updated, &mut claims, pages)?;
            verify_retained_attribute_values(&updated.attribute_allocations, &mount.attribute_allocations)?;
        }
        // SAFETY: The device is pinned for checkpoint validation.
        let (space, gaps) =
            unsafe { verify_retained_claims(sb, &claims, current_claims, next.capacity) }?;
        updated.space = space;
        updated.allocator = Some((claims, gaps));
        updated.update_totals();
        updated.roots = 2;
        if reuse_attributes {
            // SAFETY: The transaction pins the superblock through validation.
            unsafe { super::cfs_account_indexed_attribute_validation(sb, 0, true) };
        }
        Ok(updated)
    })();
    // SAFETY: C keeps the device pinned across validation and accounting.
    unsafe { super::cfs_account_indexed_checkpoint(sb, started, true) };
    mount.claim_cache = claim_cache;
    checked
}

fn apply_indexed_update(mount: &mut IndexedMount, mut updated: IndexedMount) {
    if updated.attribute_root == mount.attribute_root {
        // The immutable tree keeps the same external value owners.
        updated.attribute_allocations = core::mem::take(&mut mount.attribute_allocations);
        updated.attribute_owners = core::mem::take(&mut mount.attribute_owners);
    }
    if updated.checkpoint.directory_root == mount.checkpoint.directory_root {
        // A staged update can validate an unchanged tree using borrowed
        // entries. Move their storage only after the checkpoint is durable.
        updated.entries = core::mem::take(&mut mount.entries);
        updated.names = core::mem::take(&mut mount.names);
        core::mem::swap(&mut updated.directory_branches, &mut mount.directory_branches);
    }
    updated.claim_cache = core::mem::take(&mut mount.claim_cache);
    if let Some((claims, _)) = mount.allocator.take() {
        let mut old = claims.sorted;
        if old.capacity() <= CLAIM_CACHE_LIMIT && old.capacity() > updated.claim_cache.capacity() {
            old.truncate(0);
            updated.claim_cache = old;
        }
    }
    updated.encoder = core::mem::take(&mut mount.encoder);
    updated.encode_output = mount.encode_output.take();
    updated.write_scratch = mount.write_scratch.take();
    if updated.recompressible_offsets.is_none() {
        updated.recompressible_offsets = mount.recompressible_offsets.take();
    }
    *mount = updated;
}

// SAFETY: The caller pins the device, owns the failure output, and serializes publication.
unsafe fn publish_indexed_checkpoint(
    sb: *mut c_void,
    current: IndexedCheckpoint,
    next: IndexedCheckpoint,
    attribute_roots: Option<(u64, u64)>,
    scratch: &mut Buffer,
    failure_stage: *mut u32,
) -> Result {
    use crate::paged_wire::PublishFailure;
    let page = scratch
        .bytes_mut()
        .as_chunks_mut::<PAGE>()
        .0
        .first_mut()
        .ok_or(euclean())?;
    let mut final_flush = false;
    let mut reached_final_flush = false;
    let started = super::monotonic::now_ns();
    // SAFETY: The caller pins the live device for sleepable publication.
    let io = unsafe { super::BlockIo::from_raw(sb) };
    let write = |offset, page: &[u8; PAGE]| io.write(offset, page);
    let flush = || {
        reached_final_flush = final_flush;
        let result = io.flush(final_flush);
        final_flush = true;
        result
    };
    let result = match attribute_roots {
        Some((current_root, next_root)) => AttributeCheckpoint { base: next, root: next_root }
            .publish_successor(AttributeCheckpoint { base: current, root: current_root }, page, write, flush),
        None => next.publish_successor(current, page, write, flush),
    };
    // SAFETY: C keeps the device pinned across publication and accounting.
    unsafe { super::cfs_account_indexed_checkpoint(sb, started, false) };
    if let Err(failure) = result {
        if matches!(failure, PublishFailure::SlotUncertain(_)) {
            let stage = if reached_final_flush {
                super::CheckpointStage::FinalFlush
            } else {
                super::CheckpointStage::Slot
            };
            // SAFETY: C lends an exclusive failure stage output.
            unsafe { failure_stage.write(stage as u32) };
        }
        return Err(failure.into_error());
    }
    Ok(())
}

struct IndexedUpdate {
    current: IndexedCheckpoint,
    next: IndexedCheckpoint,
    attribute_roots: Option<(u64, u64)>,
    changes: IndexedChanges,
    slot: Buffer,
    deferred_chunks: usize,
    deferred_bytes: usize,
}

struct IndexedAttributeEdits {
    edited: usize,
    old_leaf: u64,
    new_leaf: u64,
    expected: InodeRecord,
    inode_pages: KVVec<PagedClaim>,
    claims: PagedClaims,
    gaps: PagedGaps,
    space: PagedSpace,
}

enum IndexedChanges {
    Replace(IndexedMount),
    Attributes(IndexedAttributeEdits),
    Reclaim { gaps: PagedGaps, space: PagedSpace },
}

// SAFETY: The caller pins the device and mount, serializes staging, and
// lends an exclusive output slot that takes ownership of the update.
unsafe fn prepare_indexed_update(
    sb: *mut c_void,
    mount: &mut IndexedMount,
    next: IndexedCheckpoint,
    extent_edits: &[IndexedExtentEdit],
    scratch: &mut Buffer,
    prepared: *mut *mut IndexedUpdate,
) -> Result {
    // SAFETY: The caller pins the device and serializes publication.
    unsafe { prepare_indexed_root_update(sb, mount, next, mount.attribute_root, extent_edits, scratch, prepared) }
}

unsafe fn prepare_indexed_root_update(
    sb: *mut c_void,
    mount: &mut IndexedMount,
    next: IndexedCheckpoint,
    attribute_root: Option<u64>,
    extent_edits: &[IndexedExtentEdit],
    scratch: &mut Buffer,
    prepared: *mut *mut IndexedUpdate,
) -> Result {
    let updated = unsafe { validate_indexed_update(sb, mount, next, attribute_root, extent_edits, scratch)? };
    let staged = KBox::new(IndexedUpdate {
        current: mount.checkpoint,
        next,
        attribute_roots: mount.attribute_root.zip(attribute_root),
        changes: IndexedChanges::Replace(updated),
        slot: Buffer::new(PAGE)?,
        deferred_chunks: 0,
        deferred_bytes: 0,
    }, GFP_KERNEL)?;
    unsafe { prepared.write(KBox::into_raw(staged)) };
    Ok(())
}

// Reservations are sorted and drawn from the published free ranges. Pin
// the last complete private root until the next edit has been fully staged.
fn indexed_write_gaps<'a>(
    published: &'a PagedGaps,
    reservations: &'a [core::ops::Range<u64>],
) -> impl Iterator<Item = core::ops::Range<u64>> + 'a {
    let mut gaps = published.iter().cloned();
    let mut gap = gaps.next();
    let mut reserved = reservations.iter().peekable();
    core::iter::from_fn(move || {
        loop {
            let current = gap.as_mut()?;
            if current.is_empty() {
                gap = gaps.next();
            } else if let Some(next) = reserved.peek().filter(|next| next.start < current.end) {
                let next = next.start..next.end;
                reserved.next();
                let start = current.start;
                current.start = current.start.max(next.end);
                if start < next.start {
                    return Some(start..next.start);
                }
            } else {
                let result = gap.take();
                gap = gaps.next();
                return result;
            }
        }
    })
}

struct StagedIndexedChunk {
    checkpoint: IndexedCheckpoint,
    edit: IndexedExtentEdit,
    size: u64,
    allocated: u64,
    deferred_bytes: usize,
    inode_reservations: KVVec<core::ops::Range<u64>>,
}

// SAFETY: The caller pins the device and serializes access to the mount and
// decoder. Allocations must exclude both published checkpoints.
unsafe fn stage_indexed_chunk(
    mount: &mut IndexedMount,
    scratch: &mut Buffer,
    state: &mut ReadState,
    number: u64,
    offset: u64,
    input: &[u8],
    now_ns: i64,
    defer_raw: bool,
    previous: Option<&StagedIndexedChunk>,
    reservations: &[core::ops::Range<u64>],
    track_inode_pages: bool,
) -> Result<StagedIndexedChunk> {
    use super::{disk_v2, kernel_crc32};
    const CHUNK: usize = format::CHUNK;

    let length = input.len();
    let within = (offset % CHUNK as u64) as usize;
    if length == 0 || length > CHUNK - within {
        return Err(EINVAL);
    }
    let sb = state.sb;
    let current = previous.map_or(mount.checkpoint, |chunk| chunk.checkpoint);
    let mounted_inode = &mount.inodes[mount.inode_index(number)?];
    let mut inode = mounted_inode.record;
    if let Some(chunk) = previous {
        inode.size = chunk.size;
        inode.allocated = chunk.allocated;
    }
    let fits_timestamps = mounted_inode.fits_timestamps;
    if directory(inode) {
        return Err(EINVAL);
    }
    let end = offset
        .checked_add(length as u64)
        .filter(|&end| end <= disk_v2::MAX_SIZE)
        .ok_or(EFBIG)?;
    let (sequence, generation) = if previous.is_some() {
        (current.sequence, extent_wire::EditGeneration::Staged)
    } else {
        (
            current.sequence.checked_add(1).ok_or(ENOSPC)?,
            extent_wire::EditGeneration::Successor,
        )
    };
    let geometry = extent_wire::Geometry::new(START, current.capacity, current.sequence)?;
    let read = |offset, page: &mut extent_wire::Page| {
        // SAFETY: The transaction pins sb and exclusively lends the scratch page.
        kernel::error::to_result(unsafe { cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE) })
    };
    let key = (number, (offset / CHUNK as u64) as u32);
    let [page, sibling, ancestors @ ..] = scratch.bytes_mut().as_chunks_mut::<PAGE>().0 else {
        return Err(euclean());
    };
    let path = extent_wire::update_path::<kernel::error::Error>(
        current.extent_root,
        geometry,
        key,
        true,
        page,
        ancestors,
        read,
    )?;
    let old = path.old();
    let old_visible = old.map_or(0, |extent| extent.visible as usize);
    let visible = old_visible.max(within + length);
    if old.is_some_and(|extent| {
        u64::from(key.1) * CHUNK as u64 + u64::from(extent.visible) > inode.size
    }) {
        return Err(euclean());
    }
    // A normal update copies exactly one page per inode level.
    // Legacy repacking always changes at least the leaf containing this inode.
    let inode_pages = if fits_timestamps { u64::from(mount.inode_height) } else { 1 };
    let metadata_pages = path.required() as u64 + inode_pages;
    // The private prefix's reservations are disjoint and drawn from published gaps.
    let reserved: u64 = reservations.iter().map(|range| range.end - range.start).sum();
    let free_blocks = mount.space.free_bytes.checked_sub(reserved).ok_or(euclean())? / PAGE as u64;
    if free_blocks <= metadata_pages {
        return Err(ENOSPC);
    }
    let payload_start = super::monotonic::now_ns();
    let mut merged;
    let data = if within == 0 && length >= old_visible {
        input
    } else {
        merged = Buffer::new(visible)?;
        if let Some(extent) = old {
            // SAFETY: The verified extent fits the exclusive read workspace.
            unsafe { fill_paged_chunk(state, extent)? };
            // SAFETY: The successful read initialized the old visible prefix.
            let decoded = unsafe { slice::from_raw_parts(state.decoded, old_visible) };
            merged.bytes_mut()[..old_visible].copy_from_slice(decoded);
        }
        merged.bytes_mut()[within..within + length].copy_from_slice(input);
        merged.bytes()
    };
    let raw_bytes = disk_v2::blocks(visible as u64);
    let (_, gaps) = mount.allocator.as_ref().ok_or(EROFS)?;
    let free_gaps = || indexed_write_gaps(gaps, reservations);
    let raw_blocks = raw_bytes / PAGE as u64;
    let reserve_blocks = (CHUNK / PAGE + 1) as u64;
    let required_blocks = raw_blocks + metadata_pages + reserve_blocks;
    let allow_raw = defer_raw
        && raw_blocks > 1
        && fits_timestamps
        && required_blocks <= free_blocks
        && mount.space.largest_free_range >= raw_bytes;
    let raw_plan = if allow_raw {
        extent_wire::Reservation::plan(free_gaps(), raw_bytes, path.required())
    } else {
        None
    };
    let defer = raw_plan.is_some();
    let packed = if !defer && raw_bytes > PAGE as u64 {
        // SAFETY: The transaction pins the device and owns the encoder workspace.
        unsafe { encode_indexed_payload(sb, &mut mount.encoder, &mut mount.encode_output, data)? }
    } else {
        None
    };
    let blocks = packed.map_or(raw_bytes, |(_, blocks)| blocks);
    if blocks > mount.space.largest_free_range
        || blocks / PAGE as u64 > free_blocks - metadata_pages
    {
        return Err(ENOSPC);
    }

    let plan = raw_plan
        .or_else(|| extent_wire::Reservation::plan(free_gaps(), blocks, path.required()))
        .ok_or(ENOSPC)?;

    let mut padded_raw;
    let (payload, stored, codec) = if let Some((stored, _)) = packed {
        let buffer = mount.encode_output.as_ref().ok_or(euclean())?;
        (&buffer.bytes()[..blocks as usize], stored, disk_v2::ZSTD)
    } else if raw_bytes == visible as u64 {
        (data, visible, disk_v2::RAW)
    } else {
        padded_raw = Buffer::new(raw_bytes as usize)?;
        padded_raw.bytes_mut()[..visible].copy_from_slice(data);
        (padded_raw.bytes(), visible, disk_v2::RAW)
    };
    let extent = extent_wire::Extent {
        offset: 0,
        generation: sequence,
        stored: stored as u32,
        logical: visible as u32,
        visible: visible as u32,
        codec,
        crc: kernel_crc32(&payload[..stored]),
    };
    // SAFETY: The transaction keeps the superblock pinned for accounting.
    unsafe { super::cfs_account_indexed_prepare_payload(sb, payload_start) };
    let size = inode.size.max(end);
    let total = inode
        .allocated
        .checked_sub(old.map_or(0, |extent| disk_v2::blocks(u64::from(extent.stored))))
        .and_then(|bytes| bytes.checked_add(blocks))
        .ok_or(euclean())?;
    // SAFETY: C pins the device and the exclusive snapshot lock protects the gaps.
    let (extent_root, edit, mut batch) = unsafe {
        stage_indexed_extent(
            sb,
            plan,
            path,
            generation,
            sibling,
            extent,
            payload,
            if fits_timestamps { inode_pages as usize } else { 0 },
        )?
    };
    let plan = &edit.reservation;
    let mut free = free_gaps()
        .flat_map(|range| range.step_by(PAGE))
        .filter(|address| {
            !plan.metadata().contains(address)
                && !plan.payload_range().contains(address)
        });
    let mut inode_reservations = KVVec::new();
    let reserve = || -> Result<u64> {
        let address = free.next().ok_or(ENOSPC)?;
        if track_inode_pages {
            inode_reservations.push(address..address + PAGE as u64, GFP_KERNEL)?;
        }
        Ok(address)
    };
    let update = |inode: &mut InodeRecord| {
        inode.size = size;
        inode.allocated = total;
        inode.mtime_ns = now_ns;
        inode.ctime_ns = now_ns;
    };
    let pages = scratch.bytes_mut().as_chunks_mut::<PAGE>().0;
    let put = |offset, page: &extent_wire::Page| {
        if fits_timestamps {
            batch.push(offset, page)
        } else {
            // SAFETY: Legacy repacking can write arbitrarily many reserved pages.
            unsafe { super::write_blocks(sb, offset, page) }
        }
    };
    let inode_root = if previous.is_some() {
        // If the published leaf used the legacy format, the first edit
        // already repacked the target leaf with writable timestamps.
        namespace_tree::update_inode(current.inode_root, geometry, number, update, pages, read, reserve, put)?
            .ok_or(ENXIO)?
    } else {
        edit_inode_tree(mount, geometry, number, true, update, pages, read, reserve, put)?
    };
    // SAFETY: The payload stays live and all writes use reserved free pages.
    unsafe { batch.submit(sb)? };
    let next = IndexedCheckpoint {
        sequence,
        inode_root,
        extent_root,
        ..current
    };
    Ok(StagedIndexedChunk {
        checkpoint: next,
        edit,
        size,
        allocated: total,
        deferred_bytes: if defer { visible } else { 0 },
        inode_reservations,
    })
}

#[no_mangle]
unsafe extern "C" fn cfs_prepare_write_indexed(
    read_state: *mut ReadState,
    metadata: *mut u8,
    number: u64,
    offset: u64,
    input: *const u8,
    length: usize,
    now_ns: i64,
    defer_raw: bool,
    logical: *mut u64,
    allocated: *mut u64,
    written: *mut usize,
    prepared: *mut *mut IndexedUpdate,
) -> i32 {
    let within = (offset % format::CHUNK as u64) as usize;
    // The write iterator applies the configured limit before calling here.
    if length == 0 || length > MAX_INDEXED_WRITE_BATCH_CHUNKS * format::CHUNK - within {
        return EINVAL.to_errno();
    }
    // SAFETY: C holds the exclusive snapshot lock and lends the decoder and input.
    let (mount, state, input) = unsafe {
        (
            &mut *metadata.cast::<IndexedMount>(),
            &mut *read_state,
            slice::from_raw_parts(input, length),
        )
    };
    let result = mount.with_write_scratch(
        WALK_PAGES.max(2 + usize::from(extent_wire::MAX_LEVEL)),
        |mount, scratch| -> Result {
            let current = mount.checkpoint;
            let mut accepted = 0;
            let mut last = None;
            let mut edits = KVVec::with_capacity(
                (within + input.len()).div_ceil(format::CHUNK), GFP_KERNEL,
            )?;
            let mut reservations = KVVec::new();
            let fits_timestamps = mount.inodes[mount.inode_index(number)?].fits_timestamps;
            let mut deferred_bytes = 0;
            let mut deferred_chunks = 0;
            while accepted < input.len() {
                let next_offset = offset + accepted as u64;
                let within_chunk = (next_offset % format::CHUNK as u64) as usize;
                let size = (input.len() - accepted).min(format::CHUNK - within_chunk);
                let more = accepted + size < input.len();
                // SAFETY: The snapshot lock pins both published generations.
                // Every allocation excludes the complete private prefix.
                let next = unsafe {
                    stage_indexed_chunk(
                        mount, scratch, state, number, next_offset,
                        &input[accepted..accepted + size], now_ns, defer_raw,
                        last.as_ref(), &reservations, more,
                    )
                };
                let next = match next {
                    Ok(next) => next,
                    Err(_) if last.is_some() => break,
                    Err(error) => return Err(error),
                };
                edits.push(next.edit, GFP_KERNEL)?;
                deferred_chunks += usize::from(next.deferred_bytes != 0);
                deferred_bytes += next.deferred_bytes;
                accepted += size;
                if more {
                    // The replacement is complete. Its obsolete extent pages
                    // and previous timestamp-capable inode path can be reused.
                    let obsolete = &next.edit.obsolete[..next.edit.obsolete_count];
                    let mut kept = 0;
                    for index in 0..reservations.len() {
                        let range: &core::ops::Range<u64> = &reservations[index];
                        let obsolete_inode = fits_timestamps && last.as_ref().is_some_and(|previous| {
                            previous.inode_reservations.contains(range)
                        });
                        if obsolete_inode || obsolete.contains(&range.start) {
                            continue;
                        }
                        reservations[kept] = range.clone();
                        kept += 1;
                    }
                    reservations.truncate(kept);
                    let reserve = (|| -> Result {
                        reservations.push(next.edit.reservation.payload_range(), GFP_KERNEL)?;
                        for &address in next.edit.reservation.metadata() {
                            reservations.push(address..address + PAGE as u64, GFP_KERNEL)?;
                        }
                        reservations.extend_from_slice(&next.inode_reservations, GFP_KERNEL)?;
                        // The retained prefix is already ordered. Insert
                        // only the ranges added by this edit.
                        for index in kept..reservations.len() {
                            let start = reservations[index].start;
                            let slot = reservations[..index]
                                .partition_point(|range| range.start <= start);
                            reservations[slot..=index].rotate_right(1);
                        }
                        Ok(())
                    })();
                    if reserve.is_err() {
                        last = Some(next);
                        break;
                    }
                }
                last = Some(next);
            }
            let chunk = last.ok_or(euclean())?;
            // SAFETY: Every edit was built from the published root or the
            // preceding private root. The full allocation map is checked
            // against the published predecessor before any slot is written.
            let updated = unsafe {
                validate_indexed_update(state.sb, mount, chunk.checkpoint, mount.attribute_root, &edits, scratch)?
            };
            let staged = KBox::new(IndexedUpdate {
                current,
                next: updated.checkpoint,
                attribute_roots: mount.attribute_root.map(|root| (root, root)),
                changes: IndexedChanges::Replace(updated),
                slot: Buffer::new(PAGE)?,
                deferred_chunks,
                deferred_bytes,
            }, GFP_KERNEL)?;
            // SAFETY: C lends distinct writable outputs and takes ownership of staged.
            unsafe {
                logical.write(chunk.size);
                allocated.write(chunk.allocated);
                written.write(accepted);
                prepared.write(KBox::into_raw(staged));
            }
            Ok(())
        },
    );
    result.map_or_else(|error| error.to_errno(), |()| 0)
}

#[no_mangle]
unsafe extern "C" fn cfs_publish_update_indexed(
    sb: *mut c_void,
    prepared: *mut IndexedUpdate,
    failure_stage: *mut u32,
) -> i32 {
    // SAFETY: C owns the detached job and has reserved the publication slot.
    let staged = unsafe { &mut *prepared };
    // No reference to the live mount crosses the unlocked I/O phase.
    unsafe { publish_indexed_checkpoint(
        sb, staged.current, staged.next, staged.attribute_roots, &mut staged.slot, failure_stage,
    ) }.map_or_else(|error| error.to_errno(), |()| 0)
}

#[no_mangle]
unsafe extern "C" fn cfs_apply_update_indexed(
    sb: *mut c_void,
    metadata: *mut u8,
    prepared: *mut IndexedUpdate,
    free_blocks: *mut u64,
    published: bool,
) {
    // SAFETY: C transfers its owned job back exactly once.
    let staged = unsafe { KBox::from_raw(prepared) };
    if published {
        let IndexedUpdate { next, changes, deferred_chunks, deferred_bytes, .. } =
            KBox::into_inner(staged);
        // SAFETY: The exclusive lock has been reacquired and pins the live mount.
        let mount = unsafe { &mut *metadata.cast::<IndexedMount>() };
        match changes {
            IndexedChanges::Replace(updated) => apply_indexed_update(mount, updated),
            IndexedChanges::Attributes(attrs) => {
                mount.checkpoint = next;
                mount.inode_pages = attrs.inode_pages;
                mount.inodes[attrs.edited].record = attrs.expected;
                for inode in &mut mount.inodes {
                    if inode.leaf == attrs.old_leaf {
                        inode.leaf = attrs.new_leaf;
                    }
                }
                mount.allocator = Some((attrs.claims, attrs.gaps));
                mount.space = attrs.space;
                mount.roots = 2;
            }
            IndexedChanges::Reclaim { gaps, space } => {
                // Preparation verified the allocator, and the reserved slot
                // prevents another writer from replacing it before this install.
                if let Some((_, old_gaps)) = mount.allocator.as_mut() {
                    *old_gaps = gaps;
                }
                mount.checkpoint = next;
                mount.space = space;
                mount.roots = 2;
            }
        }
        // SAFETY: C lends an exclusive result and keeps the device live.
        unsafe {
            free_blocks.write(mount.space.free_bytes / PAGE as u64);
            if deferred_bytes != 0 {
                super::cfs_account_indexed_raw_deferral(sb, deferred_chunks, deferred_bytes);
            }
        }
    }
}

// SAFETY: The caller pins sb for accounting and exclusively owns the workspace.
unsafe fn encode_indexed_payload(
    sb: *mut c_void,
    encoder: &mut super::zstd::Encoder,
    output: &mut Option<Buffer>,
    data: &[u8],
) -> Result<Option<(usize, u64)>> {
    use super::disk_v2;

    if output.is_none() {
        *output = Some(Buffer::new(disk_v2::blocks(format::MAX_STORED as u64) as usize)?);
    }
    let buffer = output.as_mut().ok_or(euclean())?;
    let started = super::monotonic::now_ns();
    let workspace = encoder.workspace_bytes();
    let result = encoder.encode_chunk(data, buffer.bytes_mut());
    // SAFETY: The caller pins sb until accounting completes.
    unsafe {
        super::cfs_account_encode(
            sb, data.len(), workspace, encoder.workspace_bytes(), started,
            matches!(&result, Ok((_, true))),
        )
    };
    let (stored, _) = result?;
    let blocks = disk_v2::blocks(stored as u64);
    if stored == 0 || blocks >= disk_v2::blocks(data.len() as u64) {
        return Ok(None);
    }
    buffer.bytes_mut()[stored..blocks as usize].fill(0);
    Ok(Some((stored, blocks)))
}

const INDEXED_METADATA_BATCH_PAGES: usize = 8;
const INDEXED_BATCH_PAGES: usize =
    extent_wire::MAX_UPDATE_PAGES + namespace_tree::MAX_LEVEL as usize + 1;

enum IndexedBatchStorage<'a> {
    Owned(Buffer),
    Borrowed(&'a mut [extent_wire::Page]),
}

impl IndexedBatchStorage<'_> {
    fn pages(&self) -> &[extent_wire::Page] {
        match self {
            Self::Owned(buffer) => buffer.bytes().as_chunks::<PAGE>().0,
            Self::Borrowed(pages) => pages,
        }
    }

    fn pages_mut(&mut self) -> &mut [extent_wire::Page] {
        match self {
            Self::Owned(buffer) => buffer.bytes_mut().as_chunks_mut::<PAGE>().0,
            Self::Borrowed(pages) => pages,
        }
    }
}

struct IndexedWriteBatch<'a> {
    payload: Option<(u64, &'a [u8])>,
    staged: IndexedBatchStorage<'a>,
    offsets: [u64; INDEXED_BATCH_PAGES],
    count: usize,
}

impl<'a> IndexedWriteBatch<'a> {
    fn new(pages: usize, payload: Option<(u64, &'a [u8])>) -> Result<Self> {
        Self::from_storage(IndexedBatchStorage::Owned(Buffer::new(pages * PAGE)?), payload)
    }

    fn from_storage(
        staged: IndexedBatchStorage<'a>,
        payload: Option<(u64, &'a [u8])>,
    ) -> Result<Self> {
        if staged.pages().len() > INDEXED_BATCH_PAGES {
            return Err(euclean());
        }
        Ok(Self {
            payload,
            staged,
            offsets: [0; INDEXED_BATCH_PAGES],
            count: 0,
        })
    }

    fn push(&mut self, offset: u64, page: &extent_wire::Page) -> Result {
        let buffer = self.staged.pages_mut()
            .get_mut(self.count).ok_or(euclean())?;
        buffer.copy_from_slice(page);
        self.offsets[self.count] = offset;
        self.count += 1;
        Ok(())
    }

    // SAFETY: The caller pins the device and reserves every page outside both roots.
    unsafe fn queue_metadata(
        &mut self,
        sb: *mut c_void,
        offset: u64,
        page: &extent_wire::Page,
    ) -> Result {
        if self.count == self.staged.pages().len() {
            // SAFETY: The caller pins the device and owns each reservation.
            unsafe { self.flush_metadata(sb)? };
        }
        self.push(offset, page)
    }

    // SAFETY: The caller pins the device until the reserved pages have been written.
    unsafe fn flush_metadata(&mut self, sb: *mut c_void) -> Result {
        // SAFETY: The device and all reserved buffers remain live through I/O.
        unsafe { self.submit(sb)? };
        self.count = 0;
        Ok(())
    }

    // SAFETY: The caller pins the device. All segments use aligned buffers
    // reserved outside both retained roots. I/O completes before returning.
    unsafe fn submit(&self, sb: *mut c_void) -> Result {
        let mut segments = [super::WriteSegment::new(0, &[]); INDEXED_BATCH_PAGES + 1];
        let prefix = usize::from(self.payload.is_some());
        if let Some((offset, payload)) = self.payload {
            segments[0] = super::WriteSegment::new(offset, payload);
        }
        let pages = self.staged.pages();
        for (index, (&offset, page)) in self.offsets[..self.count].iter().zip(pages).enumerate() {
            segments[index + prefix] = super::WriteSegment::new(offset, page);
        }
        let count = self.count + prefix;
        if count == 0 {
            return Ok(());
        }
        // SAFETY: The caller pins the live device in a sleepable transaction.
        let io = unsafe { super::BlockIo::from_raw(sb) };
        io.write_segments(&segments[..count])
    }
}

/// Stage a replacement against the free ranges of both retained checkpoints.
///
/// The returned reservation must remain excluded while allocating the inode
/// path. As with inode pages, staged writes become visible only at publication.
///
/// SAFETY: The caller pins the device and serializes allocation until publication.
unsafe fn stage_indexed_extent<'a>(
    sb: *mut c_void,
    plan: extent_wire::Reservation,
    path: extent_wire::UpdatePath<'_>,
    generation: extent_wire::EditGeneration,
    sibling: &mut extent_wire::Page,
    mut extent: extent_wire::Extent,
    payload: &'a [u8],
    inode_pages: usize,
) -> Result<(u64, IndexedExtentEdit, IndexedWriteBatch<'a>)> {
    let range = plan.payload_range();
    let reserved = range.end - range.start;
    if reserved != payload.len() as u64 || reserved != super::disk_v2::blocks(u64::from(extent.stored)) {
        return Err(euclean());
    }
    extent.offset = range.start;
    let mut batch = IndexedWriteBatch::new(plan.metadata().len() + inode_pages, Some((range.start, payload)))?;
    let old = path.old();
    let key = path.target();
    let mut obsolete = [0; extent_wire::MAX_LEVEL as usize + 1];
    let mut obsolete_count = 0;
    let root = path.replace(
        extent,
        generation,
        plan.metadata(),
        sibling,
        |offset, page| {
            // SAFETY: The device is pinned and the walker lends writable scratch.
            kernel::error::to_result(unsafe { cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE) })
        },
        |offset, page| batch.push(offset, page),
        |offset| {
            obsolete[obsolete_count] = offset;
            obsolete_count += 1;
        },
    )?;
    if batch.count != plan.metadata().len() {
        return Err(euclean());
    }
    let edit = IndexedExtentEdit {
        reservation: plan,
        obsolete,
        obsolete_count,
        replaced: old.map(|extent| PagedClaim::payload(key, extent)),
        payload: PagedClaim::payload(key, extent),
    };
    Ok((root, edit, batch))
}

#[no_mangle]
unsafe extern "C" fn cfs_prepare_resize_indexed(
    state: *mut ReadState,
    metadata: *mut u8,
    number: u64,
    offset: u64,
    punch_end: u64,
    now_ns: i64,
    allocated: *mut u64,
    prepared: *mut *mut IndexedUpdate,
) -> i32 {
    if offset > crate::disk_v2::MAX_SIZE {
        return EFBIG.to_errno();
    }
    // SAFETY: C pins the device and holds the snapshot lock exclusively.
    let (mount, state) = unsafe { (&mut *metadata.cast::<IndexedMount>(), &mut *state) };
    let result = mount.with_write_scratch(WALK_PAGES + INDEXED_METADATA_BATCH_PAGES, |mount, scratch| -> Result {
        let sb = state.sb;
        let current = mount.checkpoint;
        let entry = &mount.inodes[mount.inode_index(number)?];
        let inode = entry.record;
        let payload_end = entry.payload_end;
        let edit_extents = offset < payload_end;
        if directory(inode) {
            return Err(EINVAL);
        }
        let sequence = current.sequence.checked_add(1).ok_or(ENOSPC)?;
        let geometry = extent_wire::Geometry::new(START, current.capacity, current.sequence)?;
        let (_, gaps) = mount.allocator.as_ref().ok_or(EROFS)?;

        let (pages, staging) = scratch.bytes_mut().as_chunks_mut::<PAGE>().0.split_at_mut(WALK_PAGES);
        let read = |offset, page: &mut extent_wire::Page| {
            // SAFETY: C pins sb and the walker lends one writable page at a time.
            kernel::error::to_result(unsafe { cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE) })
        };
        let mut batch = IndexedWriteBatch::from_storage(IndexedBatchStorage::Borrowed(&mut staging[..INDEXED_METADATA_BATCH_PAGES]), None)?;
        let punch_end = punch_end.min(inode.size);
        let mut replacements = [None; 2];
        if edit_extents && punch_end != 0 {
            // SAFETY: C pins the mount and device, and lends an exclusive decode workspace.
            replacements = unsafe {
                stage_punch_boundaries(
                    state,
                    &mut mount.encoder,
                    &mut mount.encode_output,
                    current,
                    geometry,
                    gaps,
                    number,
                    offset,
                    punch_end,
                    inode.size,
                    sequence,
                    pages.first_mut().ok_or_else(euclean)?,
                )?
            };
        }
        let mut free = gaps
            .iter()
            .cloned()
            .flat_map(|range| range.step_by(PAGE))
            .filter(|address| {
                !replacements
                    .iter()
                    .flatten()
                    .filter_map(|edit| edit.extent)
                    .any(|extent| {
                        (extent.offset
                            ..extent.offset + super::disk_v2::blocks(u64::from(extent.stored)))
                            .contains(address)
                    })
            });
        let mut extent_root = current.extent_root;
        let mut total = inode.allocated;
        let size = if punch_end == 0 { offset } else { inode.size };
        if edit_extents {
            let relocate = |page: &mut extent_wire::Page| {
                let address = free.next().ok_or(ENOSPC)?;
                extent_wire::write_relocated_page(page, address, &mut |offset, page| {
                    // SAFETY: The locked allocator owns all staged pages.
                    unsafe { batch.queue_metadata(sb, offset, page) }
                })?;
                Ok::<_, kernel::error::Error>(address)
            };
            let cut = if punch_end != 0 {
                extent_wire::punch_inode(
                    extent_root,
                    geometry,
                    number,
                    offset,
                    punch_end,
                    punch_end == inode.size,
                    replacements,
                    pages,
                    read,
                    relocate,
                )?
            } else {
                extent_wire::prune_inode(
                    extent_root,
                    geometry,
                    number,
                    size,
                    pages,
                    read,
                    relocate,
                )?
            };
            extent_root = cut.root;
            if offset == 0 && (punch_end == 0 || punch_end >= payload_end) {
                total = 0;
            } else if let Some(delta) = cut.allocation_delta {
                total = total.checked_add_signed(delta).ok_or_else(euclean)?;
            } else if extent_root != current.extent_root {
                // SAFETY: All extent pages are reserved. Complete their writes
                // before walking the replacement tree to reconcile allocation.
                unsafe { batch.flush_metadata(sb)? };
                total = 0;
                let updated_geometry =
                    extent_wire::Geometry::new(START, current.capacity, sequence)?;
                extent_wire::walk_inode(
                    extent_root,
                    updated_geometry,
                    (number, 0),
                    pages,
                    read,
                    |_, extent| {
                        total = total
                            .checked_add(crate::disk_v2::blocks(u64::from(extent.stored)))
                            .ok_or(euclean())?;
                        Ok::<_, kernel::error::Error>(())
                    },
                )?;
            }
        }
        let inode_root = edit_inode_tree(
            mount,
            geometry,
            number,
            true,
            |inode| {
                inode.size = size;
                inode.allocated = total;
                inode.mtime_ns = now_ns;
                inode.ctime_ns = now_ns;
            },
            pages,
            read,
            || free.next().ok_or(ENOSPC),
            |offset, page| {
                // SAFETY: The locked allocator owns all staged pages.
                unsafe { batch.queue_metadata(sb, offset, page) }
            },
        )?;
        // SAFETY: The device and the inode page reservations remain live.
        unsafe { batch.flush_metadata(sb)? };
        let next = IndexedCheckpoint {
            sequence,
            inode_root,
            extent_root,
            ..current
        };
        // SAFETY: C pins the device, serializes staging, and lends distinct writable outputs.
        unsafe {
            prepare_indexed_update(sb, mount, next, &[], scratch, prepared)?;
            allocated.write(total);
        }
        Ok(())
    });
    result.map_or_else(|error| error.to_errno(), |()| 0)
}

// SAFETY: The caller pins the device and serializes allocations, and owns state.
unsafe fn stage_punch_boundaries(
    state: &mut ReadState,
    encoder: &mut super::zstd::Encoder,
    encode_output: &mut Option<Buffer>,
    current: IndexedCheckpoint,
    geometry: extent_wire::Geometry,
    gaps: &PagedGaps,
    number: u64,
    start: u64,
    end: u64,
    size: u64,
    sequence: u64,
    page: &mut extent_wire::Page,
) -> Result<[Option<extent_wire::BoundaryEdit>; 2]> {
    use super::disk_v2;
    let chunk_size = format::CHUNK as u64;
    let first = start / chunk_size;
    let last = (end - 1) / chunk_size;
    let mut replacements: [Option<extent_wire::BoundaryEdit>; 2] = [None; 2];
    for (slot, chunk) in [first, last].into_iter().enumerate() {
        if slot == 1 && last == first {
            break;
        }
        let base = chunk * chunk_size;
        let lo = start.saturating_sub(base) as usize;
        let hi = (end - base).min(chunk_size) as usize;
        if lo == 0 && (hi == format::CHUNK || end == size) {
            continue;
        }
        let key = (number, chunk as u32);
        let Some(old) = extent_wire::lookup(
            current.extent_root,
            geometry.start,
            geometry.capacity,
            geometry.sequence,
            key,
            page,
            |at, page| {
                // SAFETY: C pins the device and the walker lends exclusive scratch.
                kernel::error::to_result(unsafe {
                    cfs_read_bytes(state.sb, at, page.as_mut_ptr(), PAGE)
                })
            },
        )?
        else {
            continue;
        };
        let visible = old.visible as usize;
        if lo >= visible {
            continue;
        }
        if hi >= visible {
            replacements[slot] = Some(extent_wire::BoundaryEdit {
                key,
                extent: (lo != 0).then_some(extent_wire::Extent {
                    visible: lo as u32,
                    ..old
                }),
            });
            continue;
        }
        // SAFETY: The verified extent fits the caller's exclusive decode workspace.
        unsafe { fill_paged_chunk(state, old)? };
        let raw_blocks = disk_v2::blocks(visible as u64);
        let mut raw = Buffer::new(raw_blocks as usize)?;
        // SAFETY: The successful read initialized all visible bytes.
        raw.bytes_mut()[..visible]
            .copy_from_slice(unsafe { slice::from_raw_parts(state.decoded, visible) });
        raw.bytes_mut()[lo..hi].fill(0);
        let packed = if raw_blocks > PAGE as u64 {
            // SAFETY: C pins the device and lends the foreground encoder exclusively.
            unsafe { encode_indexed_payload(state.sb, encoder, encode_output, &raw.bytes()[..visible])? }
        } else {
            None
        };
        let (payload, stored, blocks, codec) = if let Some((stored, blocks)) = packed {
            let buffer = encode_output.as_ref().ok_or(euclean())?;
            (&buffer.bytes()[..blocks as usize], stored, blocks, disk_v2::ZSTD)
        } else {
            (raw.bytes(), visible, raw_blocks, disk_v2::RAW)
        };
        let prior_end = replacements[0]
            .and_then(|edit| edit.extent)
            .map_or(0, |extent| {
                extent.offset + disk_v2::blocks(u64::from(extent.stored))
            });
        // The second replacement uses space after the first or a disjoint earlier gap.
        let offset = gaps
            .iter()
            .find_map(|gap| {
                let mut start = gap.start;
                if let Some(prior) = replacements[0].and_then(|edit| edit.extent) {
                    if start < prior_end && start.checked_add(blocks)? > prior.offset {
                        start = prior_end;
                    }
                }
                (start.checked_add(blocks)? <= gap.end).then_some(start)
            })
            .ok_or(ENOSPC)?;
        // SAFETY: The reservation excludes both retained roots and any earlier staged payload.
        unsafe { super::write_blocks(state.sb, offset, payload)? };
        replacements[slot] = Some(extent_wire::BoundaryEdit {
            key,
            extent: Some(extent_wire::Extent {
                offset,
                generation: sequence,
                stored: stored as u32,
                logical: old.visible,
                visible: old.visible,
                codec,
                crc: super::kernel_crc32(&payload[..stored]),
            }),
        });
    }
    Ok(replacements)
}

fn edit_inode_tree(
    mount: &IndexedMount,
    geometry: extent_wire::Geometry,
    number: u64,
    timestamps: bool,
    mut edit: impl FnMut(&mut InodeRecord),
    pages: &mut [extent_wire::Page],
    read: impl FnMut(u64, &mut extent_wire::Page) -> Result,
    reserve: impl FnMut() -> Result<u64>,
    put: impl FnMut(u64, &extent_wire::Page) -> Result,
) -> Result<u64> {
    let inode = &mount.inodes[mount.inode_index(number)?];
    if !timestamps || inode.fits_timestamps {
        return namespace_tree::update_inode(
            mount.checkpoint.inode_root,
            geometry,
            number,
            edit,
            pages,
            read,
            reserve,
            put,
        )?
        .ok_or(ENXIO);
    }
    // A full legacy leaf needs more than one timestamp-capable replacement.
    let mut inodes = KVVec::new();
    for inode in &mount.inodes {
        let mut record = inode.record;
        if record.number == number {
            edit(&mut record);
        }
        inodes.push(record, GFP_KERNEL)?;
    }
    pack_inodes(
        mount,
        geometry,
        &inodes,
        pages.first_mut().ok_or(euclean())?,
        reserve,
        put,
    )
}

fn pack_branches(
    mut children: KVVec<Child<'_>>,
    index: Index,
    geometry: extent_wire::Geometry,
    page: &mut extent_wire::Page,
    mut reuse: impl FnMut(u8, &[Child<'_>], &mut extent_wire::Page) -> Result<Option<u64>>,
    reserve: &mut impl FnMut() -> Result<u64>,
    put: &mut impl FnMut(u64, &extent_wire::Page) -> Result,
) -> Result<u64> {
    for level in 1..=namespace_tree::MAX_LEVEL {
        if children.len() <= 1 {
            return Ok(children.first().map_or(0, |child| child.address));
        }
        let mut next = KVVec::new();
        let mut remaining = &children[..];
        while !remaining.is_empty() {
            let count = Branch::fit(remaining);
            if count == 0 {
                return Err(euclean());
            }
            let (group, rest) = remaining.split_at(count);
            let address = if let Some(address) = reuse(level, group, page)? {
                address
            } else {
                let address = reserve()?;
                Branch::encode(page, index, geometry, address, level, group)?;
                put(address, page)?;
                address
            };
            next.push(
                Child {
                    lower: group[0].lower,
                    address,
                },
                GFP_KERNEL,
            )?;
            remaining = rest;
        }
        children = next;
    }
    if children.len() != 1 {
        return Err(ENOSPC);
    }
    Ok(children[0].address)
}

/// Own the bytes needed to rebuild an attribute tree without borrowing
/// the walk's reused scratch pages.
#[derive(Default)]
struct AttributeRows {
    rows: KVVec<(u64, core::ops::Range<usize>, StoredAttributeValue)>,
    bytes: KVVec<u8>,
}

enum StoredAttributeValue {
    Inline(core::ops::Range<usize>),
    External { offset: u64, len: u32, checksum: u32 },
}

impl AttributeRows {
    fn store(&mut self, bytes: &[u8]) -> Result<core::ops::Range<usize>> {
        let start = self.bytes.len();
        self.bytes.extend_from_slice(bytes, GFP_KERNEL)?;
        Ok(start..self.bytes.len())
    }

    fn push(&mut self, entry: super::attribute_page::Attribute<'_>) -> Result {
        use super::attribute_page::Value;
        let name = self.store(entry.name)?;
        let value = match entry.value {
            Value::Inline(bytes) => StoredAttributeValue::Inline(self.store(bytes)?),
            Value::External { offset, len, checksum } =>
                StoredAttributeValue::External { offset, len, checksum },
        };
        self.rows.push((entry.inode, name, value), GFP_KERNEL)?;
        Ok(())
    }

    fn load(
        &mut self,
        sb: *mut c_void,
        root: u64,
        geometry: extent_wire::Geometry,
        pages: &mut [extent_wire::Page],
        mut keep: impl FnMut(super::attribute_page::Attribute<'_>) -> bool,
    ) -> Result {
        use super::attribute_page::AttributeLeaf;
        namespace_tree::walk(root, Index::Attribute, geometry, pages,
            |offset, page| {
                // SAFETY: The caller pins the device and the walker owns this page.
                kernel::error::to_result(unsafe { cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE) })
            },
            |address, page| {
                if let Some(page) = page {
                    let leaf = AttributeLeaf::decode(page, address, geometry).ok_or(euclean())?;
                    for entry in leaf.records().filter(|&entry| keep(entry)) {
                        self.push(entry)?;
                    }
                }
                Ok(())
            },
        )
    }

    fn records(&self) -> Result<KVVec<super::attribute_page::Attribute<'_>>> {
        use super::attribute_page::{Attribute, Value};
        let mut records = KVVec::with_capacity(self.rows.len(), GFP_KERNEL)?;
        for (inode, name, value) in &self.rows {
            let value = match value {
                StoredAttributeValue::Inline(bytes) => Value::Inline(&self.bytes[bytes.clone()]),
                &StoredAttributeValue::External { offset, len, checksum } =>
                    Value::External { offset, len, checksum },
            };
            records.push(Attribute { inode: *inode, name: &self.bytes[name.clone()], value }, GFP_KERNEL)?;
        }
        Ok(records)
    }
}

// SAFETY: The caller pins sb and holds exclusive ownership of the mount's
// free ranges. Each returned range stays reserved through publication.
unsafe fn stage_attribute_values<'a>(
    sb: *mut c_void,
    mount: &IndexedMount,
    inode: u64,
    values: impl IntoIterator<Item = (&'a [u8], &'a [u8])>,
    rows: &mut AttributeRows,
) -> Result<KVVec<core::ops::Range<u64>>> {
    use super::attribute_page::{Attribute, Value, INLINE_MAX};

    let (_, gaps) = mount.allocator.as_ref().ok_or(EROFS)?;
    let mut reserved = KVVec::new();
    for (name, bytes) in values {
        let value = if bytes.len() <= INLINE_MAX {
            Value::Inline(bytes)
        } else {
            let blocks = super::disk_v2::blocks(bytes.len() as u64);
            let gap = indexed_write_gaps(gaps, &reserved)
                .find(|range| range.end - range.start >= blocks)
                .ok_or(ENOSPC)?;
            let offset = gap.start;
            let range = offset..offset + blocks;
            let slot = reserved.partition_point(|prior| prior.start < offset);
            // One extra slot keeps the insertion fallible under memory pressure.
            reserved.push(range.clone(), GFP_KERNEL)?;
            reserved[slot..].rotate_right(1);
            let mut padded = Buffer::new(blocks as usize)?;
            padded.bytes_mut()[..bytes.len()].copy_from_slice(bytes);
            // SAFETY: The gap excludes both retained roots and this transaction's other values.
            unsafe { super::write_blocks(sb, offset, padded.bytes())? };
            Value::External {
                offset,
                len: bytes.len() as u32,
                checksum: super::kernel_crc32(bytes),
            }
        };
        rows.push(Attribute { inode, name, value })?;
    }
    Ok(reserved)
}

fn attributes_after_retirement(
    sb: *mut c_void,
    mount: &IndexedMount,
    inode: u64,
    scratch: &mut Buffer,
) -> Result<Option<AttributeRows>> {
    let Some(root) = mount.attribute_root.filter(|&root| root != 0) else {
        return Ok(None);
    };
    let checkpoint = mount.checkpoint;
    let geometry = extent_wire::Geometry::new(START, checkpoint.capacity, checkpoint.sequence)?;
    let pages = scratch.bytes_mut().as_chunks_mut::<PAGE>().0;
    let mut rows = AttributeRows::default();
    let mut removed = false;
    rows.load(sb, root, geometry, pages, |entry| {
        let matches = entry.inode == inode;
        removed |= matches;
        !matches
    })?;
    Ok(removed.then_some(rows))
}

/// Build a replacement attribute tree using only transaction reservations.
fn pack_attributes(
    geometry: extent_wire::Geometry,
    mut records: &[super::attribute_page::Attribute<'_>],
    page: &mut extent_wire::Page,
    mut reserve: impl FnMut() -> Result<u64>,
    mut put: impl FnMut(u64, &extent_wire::Page) -> Result,
) -> Result<u64> {
    use super::attribute_page::AttributeLeaf;

    if records.windows(2).any(|pair| pair[0].key() >= pair[1].key()) {
        return Err(euclean());
    }
    let mut children = KVVec::new();
    while !records.is_empty() {
        let count = AttributeLeaf::fit(records);
        if count == 0 {
            return Err(euclean());
        }
        let (group, rest) = records.split_at(count);
        let address = reserve()?;
        AttributeLeaf::encode(page, address, geometry, group).ok_or(euclean())?;
        put(address, page)?;
        children.push(
            Child {
                lower: Key {
                    number: group[0].inode,
                    name: group[0].name,
                },
                address,
            },
            GFP_KERNEL,
        )?;
        records = rest;
    }
    pack_branches(
        children,
        Index::Attribute,
        geometry,
        page,
        |_, _, _| Ok(None),
        &mut reserve,
        &mut put,
    )
}

fn pack_inodes(
    mount: &IndexedMount,
    geometry: extent_wire::Geometry,
    inodes: &[InodeRecord],
    page: &mut extent_wire::Page,
    mut reserve: impl FnMut() -> Result<u64>,
    mut put: impl FnMut(u64, &extent_wire::Page) -> Result,
) -> Result<u64> {
    let mut children = KVVec::new();
    for records in inodes.chunks(inode_page::MAX_RECORDS) {
        let address = if let Some(address) = mount.unchanged_inode_leaf(records) {
            address
        } else {
            let address = reserve()?;
            InodeLeaf::encode(page, address, START, geometry.capacity, records)
                .map_err(|_| euclean())?;
            put(address, page)?;
            address
        };
        children.push(
            Child {
                lower: Key {
                    number: records[0].number,
                    name: &[],
                },
                address,
            },
            GFP_KERNEL,
        )?;
    }
    pack_branches(
        children,
        Index::Inode,
        geometry,
        page,
        |_, _, _| Ok(None),
        &mut reserve,
        &mut put,
    )
}

fn pack_namespace(
    mount: &IndexedMount,
    geometry: extent_wire::Geometry,
    inodes: &[InodeRecord],
    entries: &[DirectoryRecord<'_>],
    page: &mut extent_wire::Page,
    mut read: impl FnMut(u64, &mut extent_wire::Page) -> Result,
    mut reserve: impl FnMut() -> Result<u64>,
    mut put: impl FnMut(u64, &extent_wire::Page) -> Result,
) -> Result<(u64, u64)> {
    let inode_root = pack_inodes(mount, geometry, inodes, page, &mut reserve, &mut put)?;
    let mut children = KVVec::new();
    let mut remaining = entries;
    while !remaining.is_empty() {
        let count = DirectoryLeaf::fit(remaining);
        if count == 0 {
            return Err(euclean());
        }
        let (group, rest) = remaining.split_at(count);
        let address = if let Some(address) = mount.unchanged_directory_leaf(group) {
            address
        } else {
            let address = reserve()?;
            DirectoryLeaf::encode(page, address, START, geometry.capacity, group)
                .map_err(|_| EINVAL)?;
            put(address, page)?;
            address
        };
        children.push(
            Child {
                lower: Key {
                    number: group[0].parent,
                    name: group[0].name,
                },
                address,
            },
            GFP_KERNEL,
        )?;
        remaining = rest;
    }
    let directory_root = pack_branches(
        children,
        Index::Directory,
        geometry,
        page,
        |level, group, page| {
            let Some(address) = mount.directory_branch(level, group[0].lower) else {
                return Ok(None);
            };
            read(address, page)?;
            let branch = Branch::decode(page, Index::Directory, geometry, address)?;
            Ok((branch.level == level && branch.children().eq(group.iter().copied()))
                .then_some(address))
        },
        &mut reserve,
        &mut put,
    )?;
    Ok((inode_root, directory_root))
}

impl IndexedMount {
    fn directory_slot(&self, parent: u64, name: &[u8]) -> core::result::Result<usize, usize> {
        self.entries
            .binary_search_by(|record| (record.parent, self.label(record)).cmp(&(parent, name)))
    }

    fn directory_branch(&self, level: u8, lower: Key<'_>) -> Option<u64> {
        let first = self.directory_slot(lower.number, lower.name).ok()?;
        let branches = &self.directory_branches[usize::from(level - 1)];
        let index = branches.binary_search_by_key(&first, |branch| branch.first_entry).ok()?;
        Some(branches[index].address)
    }

    fn unchanged_inode_leaf(&self, records: &[InodeRecord]) -> Option<u64> {
        let start = self.inode_index(records.first()?.number).ok()?;
        let end = start.checked_add(records.len())?;
        let address = self.inodes[start].leaf;
        if (start > 0 && self.inodes[start - 1].leaf == address)
            || self.inodes.get(end).is_some_and(|inode| inode.leaf == address)
        {
            return None;
        }
        self.inodes
            .get(start..end)?
            .iter()
            .zip(records)
            .all(|(inode, record)| inode.leaf == address && inode.record == *record)
            .then_some(address)
    }

    // The staged group must cover the entire verified leaf in the current root.
    fn unchanged_directory_leaf(&self, group: &[DirectoryRecord<'_>]) -> Option<u64> {
        let first = group.first()?;
        let start = self.directory_slot(first.parent, first.name).ok()?;
        let end = start.checked_add(group.len())?;
        let address = self.entries[start].leaf;
        if (start > 0 && self.entries[start - 1].leaf == address)
            || self.entries.get(end).is_some_and(|entry| entry.leaf == address)
        {
            return None;
        }
        self.entries
            .get(start..end)?
            .iter()
            .zip(group)
            .all(|(entry, record)| entry.leaf == address && self.directory_record(entry) == *record)
            .then_some(address)
    }

    fn directory_record(&self, entry: &Name) -> DirectoryRecord<'_> {
        DirectoryRecord {
            parent: entry.parent,
            inode: entry.inode,
            name: self.label(entry),
        }
    }
}

// SAFETY: The caller pins sb and serializes the free-space reservations.
// `free` must yield unique blocks outside both retained checkpoints and any
// pages already staged by the transaction.
unsafe fn stage_namespace(
    sb: *mut c_void,
    mount: &IndexedMount,
    inodes: &[InodeRecord],
    entries: &[DirectoryRecord<'_>],
    attributes: Option<&[super::attribute_page::Attribute<'_>]>,
    scratch: &mut Buffer,
    free: &mut impl Iterator<Item = u64>,
) -> Result<(u64, u64, Option<u64>)> {
    let [page, staging @ ..] = scratch.bytes_mut().as_chunks_mut::<PAGE>().0 else {
        return Err(euclean());
    };
    let storage = IndexedBatchStorage::Borrowed(
        staging.get_mut(..INDEXED_METADATA_BATCH_PAGES).ok_or(euclean())?,
    );
    let mut batch = IndexedWriteBatch::from_storage(storage, None)?;
    let current = mount.checkpoint;
    let geometry = extent_wire::Geometry::new(START, current.capacity, current.sequence)?;
    let mut reserve = || free.next().ok_or(ENOSPC);
    let mut put = |offset, page: &extent_wire::Page| {
        // SAFETY: Every page is reserved outside the retained roots.
        unsafe { batch.queue_metadata(sb, offset, page) }
    };
    let (inode_root, directory_root) = pack_namespace(
        mount,
        geometry,
        inodes,
        entries,
        page,
        |offset, page| {
            // SAFETY: The current root pins this verified directory branch.
            kernel::error::to_result(unsafe { cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE) })
        },
        &mut reserve,
        &mut put,
    )?;
    let attribute_root = attributes.map(|records| {
        pack_attributes(geometry, records, page, &mut reserve, &mut put)
    }).transpose()?;
    // SAFETY: The device and all reserved buffers remain live through I/O.
    unsafe { batch.submit(sb)? };
    Ok((inode_root, directory_root, attribute_root))
}

#[no_mangle]
unsafe extern "C" fn cfs_indexed_next_inode(metadata: *const u8, number: *mut u64) -> i32 {
    // SAFETY: The caller pins the mount and serializes namespace mutation.
    let mount = unsafe { &*metadata.cast::<IndexedMount>() };
    let next = mount.checkpoint.next_inode;
    if next == u64::MAX || usize::try_from(next).is_err() || mount.inodes.len() >= u32::MAX as usize
    {
        return ENOSPC.to_errno();
    }
    // SAFETY: C lends an exclusive result slot.
    unsafe { number.write(next) };
    0
}

#[repr(C)]
struct InheritedAcls {
    access: *const u8,
    access_len: usize,
    default: *const u8,
    default_len: usize,
}

#[no_mangle]
unsafe extern "C" fn cfs_prepare_indexed_name(
    sb: *mut c_void,
    metadata: *mut u8,
    parent: u64,
    entry: *const Entry,
    link: bool,
    linkable: bool,
    target: *const u8,
    target_len: usize,
    inherited_acls: *const InheritedAcls,
    prepared: *mut *mut IndexedUpdate,
) -> i32 {
    // SAFETY: The caller holds the exclusive snapshot lock and pins the mount.
    let mount = unsafe { &mut *metadata.cast::<IndexedMount>() };
    let pages = WALK_PAGES
        .max(1 + INDEXED_METADATA_BATCH_PAGES)
        .max(2 + usize::from(extent_wire::MAX_LEVEL));
    let result = mount.with_write_scratch(pages, |mount, scratch| -> Result {
        // SAFETY: C pins the VFS entry through the call.
        let entry = unsafe { &*entry };
        let current = mount.checkpoint;
        let symlink = !target.is_null();
        let (kind, permission_mask) = if symlink {
            (0o120000, 0o777)
        } else if entry.directory {
            (0o040000, 0o3777)
        } else {
            (0o100000, 0o1777)
        };
        if !link && entry.mode & !permission_mask != kind {
            return Err(EINVAL);
        }
        let name = if entry.name.is_null() {
            if link || entry.directory || symlink || entry.len != 0 {
                return Err(EINVAL);
            }
            None
        } else {
            if !(1..=directory_page::NAME_MAX).contains(&entry.len) {
                return Err(EINVAL);
            }
            // SAFETY: A live VFS qstr owns the entry name for the whole transaction.
            Some(unsafe { slice::from_raw_parts(entry.name, entry.len) })
        };
        let target = if symlink {
            if current.format != indexed_checkpoint::IndexedFormat::Extended {
                return Err(eopnotsupp());
            }
            if link || entry.directory || entry.mode != 0o120777
                || !(1..=inode_page::MAX_LINK_TARGET).contains(&target_len)
            {
                return Err(EINVAL);
            }
            // SAFETY: VFS lends the initialized target bytes for this synchronous call.
            let bytes = unsafe { slice::from_raw_parts(target, target_len) };
            if bytes.contains(&0) {
                return Err(EINVAL);
            }
            bytes
        } else {
            &[]
        };
        let number = (entry.index as u64).checked_add(2).ok_or(euclean())?;
        let next_inode = if link {
            let inode = mount.inode(number)?;
            if directory(inode) || (inode.links == 0 && !linkable) {
                return Err(EINVAL);
            }
            current.next_inode
        } else {
            if number != current.next_inode {
                return Err(euclean());
            }
            number.checked_add(1).ok_or(ENOSPC)?
        };
        let sequence = current.sequence.checked_add(1).ok_or(ENOSPC)?;
        if !directory(mount.inode(parent)?) {
            return Err(EINVAL);
        }
        let mut inodes = KVVec::new();
        for inode in &mount.inodes {
            let mut record = inode.record;
            if (record.number == parent && !link && entry.directory)
                || (record.number == number && link)
            {
                record.links = record.links.checked_add(1).ok_or(ENOSPC)?;
            }
            if record.number == parent && name.is_some() {
                record.mtime_ns = entry.ctime_ns as i64;
                record.ctime_ns = entry.ctime_ns as i64;
            } else if link && record.number == number {
                record.ctime_ns = entry.ctime_ns as i64;
            }
            inodes.push(record, GFP_KERNEL)?;
        }
        if !link {
            inodes.push(
                InodeRecord {
                    number,
                    mode: entry.mode,
                    uid: entry.uid,
                    gid: entry.gid,
                    links: if entry.directory { 2 } else { u32::from(name.is_some()) },
                    size: target.len() as u64,
                    allocated: if symlink { PAGE as u64 } else { 0 },
                    atime_ns: entry.atime_ns as i64,
                    mtime_ns: entry.mtime_ns as i64,
                    ctime_ns: entry.ctime_ns as i64,
                },
                GFP_KERNEL,
            )?;
        }
        let slot = match name.map(|name| mount.directory_slot(parent, name)) {
            Some(Ok(_)) => return Err(EEXIST),
            Some(Err(slot)) => slot,
            None => mount.entries.len(),
        };
        let record = |entry: &Name| mount.directory_record(entry);
        let mut entries = KVVec::new();
        for row in mount.entries[..slot]
            .iter()
            .map(record)
            .chain(name.map(|name| DirectoryRecord {
                parent,
                inode: number,
                name,
            }))
            .chain(mount.entries[slot..].iter().map(record))
        {
            entries.push(row, GFP_KERNEL)?;
        }
        let mut extent_root = current.extent_root;
        let mut extent_edit = None;
        if symlink {
            let mut payload = Buffer::new(PAGE)?;
            payload.bytes_mut()[..target.len()].copy_from_slice(target);
            let geometry = extent_wire::Geometry::new(START, current.capacity, current.sequence)?;
            let [page, sibling, ancestors @ ..] = scratch.bytes_mut().as_chunks_mut::<PAGE>().0 else {
                return Err(euclean());
            };
            let path = extent_wire::update_path::<kernel::error::Error>(
                extent_root, geometry, (number, 0), true, page, ancestors,
                |offset, page| {
                    // SAFETY: The caller pins the device and lends exclusive scratch.
                    kernel::error::to_result(unsafe { cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE) })
                },
            )?;
            if path.old().is_some() {
                return Err(euclean());
            }
            let extent = extent_wire::Extent {
                offset: 0,
                generation: sequence,
                stored: target_len as u32,
                logical: target_len as u32,
                visible: target_len as u32,
                codec: super::disk_v2::RAW,
                crc: super::kernel_crc32(target),
            };
            let (_, gaps) = mount.allocator.as_ref().ok_or(EROFS)?;
            let plan = extent_wire::Reservation::plan(
                gaps.iter().cloned(), payload.bytes().len() as u64, path.required(),
            ).ok_or(ENOSPC)?;
            // SAFETY: The device and reservations remain pinned under the checkpoint lock.
            let (root, edit, batch) = unsafe {
                stage_indexed_extent(sb, plan, path, extent_wire::EditGeneration::Successor,
                    sibling, extent, payload.bytes(), 0)?
            };
            // SAFETY: The aligned payload and staged metadata are reserved through completion.
            unsafe { batch.submit(sb)? };
            extent_root = root;
            extent_edit = Some(edit);
        }
        let attribute_root = mount.attribute_root;
        let mut attribute_rows = AttributeRows::default();
        let mut attribute_reservations = KVVec::new();
        // SAFETY: A nonnull descriptor and its value buffers are pinned by C.
        if let Some(acls) = unsafe { inherited_acls.as_ref() } {
            if link || symlink {
                return Err(EINVAL);
            }
            let root = attribute_root.ok_or(eopnotsupp())?;
            let geometry = extent_wire::Geometry::new(START, current.capacity, current.sequence)?;
            let pages = scratch.bytes_mut().as_chunks_mut::<PAGE>().0;
            attribute_rows.load(sb, root, geometry, pages, |_| true)?;
            let values = [
                (b"system.posix_acl_access".as_slice(), acls.access, acls.access_len),
                (b"system.posix_acl_default".as_slice(), acls.default, acls.default_len),
            ].into_iter().filter(|(_, bytes, _)| !bytes.is_null()).map(|(name, bytes, len)| {
                // SAFETY: C lends exactly len readable bytes for each nonnull value.
                (name, unsafe { slice::from_raw_parts(bytes, len) })
            });
            for (name, value) in values.clone() {
                if value.len() > super::attribute_page::VALUE_MAX
                    || !super::attribute_page::valid_acl(name, entry.mode, value)
                {
                    return Err(EINVAL);
                }
            }
            // SAFETY: C pins the device and the checkpoint lock protects the gaps.
            attribute_reservations = unsafe {
                stage_attribute_values(sb, mount, number, values, &mut attribute_rows)?
            };
        }
        let mut free = mount.free_offsets()?.filter(|offset| {
            !attribute_reservations.iter().any(|range| range.contains(offset))
                && extent_edit.as_ref().is_none_or(|edit| {
                let plan = &edit.reservation;
                !plan.payload_range().contains(offset) && !plan.metadata().contains(offset)
            })
        });
        // SAFETY: The snapshot lock serializes reservations and the iterator
        // excludes the target and extent pages staged above.
        let attribute_records = (!inherited_acls.is_null()).then(|| attribute_rows.records()).transpose()?;
        let (inode_root, directory_root, staged_attributes) = unsafe {
            stage_namespace(sb, mount, &inodes, &entries, attribute_records.as_deref(), scratch, &mut free)?
        };
        let attribute_root = staged_attributes.or(attribute_root);
        drop(free);
        let next = IndexedCheckpoint {
            sequence,
            next_inode,
            inode_root,
            directory_root,
            extent_root,
            ..current
        };
        drop(entries);
        // SAFETY: C pins the device, serializes staging, and lends the output.
        unsafe { prepare_indexed_root_update(sb, mount, next, attribute_root, extent_edit.as_ref().map_or(&[], core::slice::from_ref), scratch, prepared)? };
        Ok(())
    });
    result.map_or_else(|error| error.to_errno(), |()| 0)
}

#[no_mangle]
unsafe extern "C" fn cfs_prepare_indexed_rename(
    sb: *mut c_void,
    metadata: *mut u8,
    old_parent: u64,
    new_parent: u64,
    source: *const Entry,
    target: *const Entry,
    exchange: bool,
    prepared: *mut *mut IndexedUpdate,
) -> i32 {
    // SAFETY: The caller holds the exclusive snapshot lock and pins the mount.
    let mount = unsafe { &mut *metadata.cast::<IndexedMount>() };
    let pages = WALK_PAGES.max(1 + INDEXED_METADATA_BATCH_PAGES);
    let result = mount.with_write_scratch(pages, |mount, scratch| -> Result {
        // SAFETY: C pins both VFS entries through the call.
        let (source, target) = unsafe { (&*source, &*target) };
        if !(1..=directory_page::NAME_MAX).contains(&source.len)
            || !(1..=directory_page::NAME_MAX).contains(&target.len)
        {
            return Err(EINVAL);
        }
        // SAFETY: Each VFS qstr lends the stated bytes.
        let (old_name, new_name) = unsafe {
            (
                slice::from_raw_parts(source.name, source.len),
                slice::from_raw_parts(target.name, target.len),
            )
        };
        let source_slot = mount
            .directory_slot(old_parent, old_name)
            .map_err(|_| ENOENT)?;
        let number = mount.entries[source_slot].inode;
        let (target_slot, other) = match (exchange, mount.directory_slot(new_parent, new_name)) {
            (_, Ok(slot)) => (slot, Some(mount.entries[slot].inode)),
            (true, Err(_)) => return Err(ENOENT),
            (false, Err(slot)) => (slot, None),
        };
        let current = mount.checkpoint;
        let sequence = current.sequence.checked_add(1).ok_or(ENOSPC)?;
        let source_is_dir = directory(mount.inode(number)?);
        let target_is_dir = other
            .map(|number| mount.inode(number))
            .transpose()?
            .is_some_and(directory);
        if !exchange {
            if other.is_some() && source_is_dir != target_is_dir {
                return Err(EINVAL);
            }
            if target_is_dir
                && mount
                    .entries
                    .iter()
                    .any(|entry| Some(entry.parent) == other)
            {
                return Err(enotempty());
            }
        }
        let moving_dir = i32::from(old_parent != new_parent && source_is_dir);
        let exchanging_dir = i32::from(old_parent != new_parent && exchange && target_is_dir);
        let replaced_dir = i32::from(!exchange && target_is_dir);
        let mut inodes = KVVec::new();
        for inode in mount.inodes.iter() {
            let mut record = inode.record;
            if !exchange && Some(record.number) == other {
                if target_is_dir {
                    continue;
                }
                record.links = record.links.checked_sub(1).ok_or(euclean())?;
            }
            let delta = if record.number == old_parent {
                exchanging_dir - moving_dir
            } else {
                0
            } + if record.number == new_parent {
                moving_dir - exchanging_dir - replaced_dir
            } else {
                0
            };
            record.links = record.links.checked_add_signed(delta).ok_or(euclean())?;
            if record.number == old_parent || record.number == new_parent {
                record.mtime_ns = source.ctime_ns as i64;
                record.ctime_ns = source.ctime_ns as i64;
            }
            if record.number == number || Some(record.number) == other {
                record.ctime_ns = source.ctime_ns as i64;
            }
            inodes.push(record, GFP_KERNEL)?;
        }
        let moved = DirectoryRecord {
            parent: new_parent,
            name: new_name,
            inode: number,
        };
        let mut entries = KVVec::new();
        for (slot, row) in mount.entries.iter().enumerate() {
            if slot == target_slot {
                entries.push(moved, GFP_KERNEL)?;
                if other.is_some() {
                    continue;
                }
            }
            let mut record = mount.directory_record(row);
            if slot == source_slot {
                let Some(other) = other.filter(|_| exchange) else {
                    continue;
                };
                record.inode = other;
            }
            entries.push(record, GFP_KERNEL)?;
        }
        if target_slot == mount.entries.len() {
            entries.push(moved, GFP_KERNEL)?;
        }
        // SAFETY: The snapshot lock serializes reservations and sb is pinned.
        let retired_attributes = other.filter(|_| !exchange && target_is_dir)
            .map(|inode| attributes_after_retirement(sb, mount, inode, scratch))
            .transpose()?.flatten();
        let attribute_records = retired_attributes.as_ref().map(AttributeRows::records).transpose()?;
        let mut free = mount.free_offsets()?;
        let (inode_root, directory_root, staged_attributes) = unsafe {
            stage_namespace(sb, mount, &inodes, &entries, attribute_records.as_deref(), scratch, &mut free)?
        };
        let attribute_root = staged_attributes.or(mount.attribute_root);
        drop(free);
        drop(entries);
        let next = IndexedCheckpoint {
            sequence,
            inode_root,
            directory_root,
            ..current
        };
        // SAFETY: C pins the device, serializes staging, and lends the output.
        unsafe { prepare_indexed_root_update(sb, mount, next, attribute_root, &[], scratch, prepared)? };
        Ok(())
    });
    result.map_or_else(|error| error.to_errno(), |()| 0)
}

#[no_mangle]
unsafe extern "C" fn cfs_prepare_indexed_remove(
    sb: *mut c_void,
    metadata: *mut u8,
    parent: u64,
    entry: *const Entry,
    prepared: *mut *mut IndexedUpdate,
) -> i32 {
    // SAFETY: The caller holds the exclusive snapshot lock and pins the mount.
    let mount = unsafe { &mut *metadata.cast::<IndexedMount>() };
    let pages = WALK_PAGES.max(1 + INDEXED_METADATA_BATCH_PAGES);
    let result = mount.with_write_scratch(pages, |mount, scratch| -> Result {
        // SAFETY: C pins the VFS entry through the call.
        let entry = unsafe { &*entry };
        // SAFETY: The dentry name remains live through the callback.
        let name = unsafe { slice::from_raw_parts(entry.name, entry.len) };
        let slot = mount.directory_slot(parent, name).map_err(|_| ENOENT)?;
        let number = mount.entries[slot].inode;
        let is_dir = directory(mount.inode(number)?);
        if is_dir && mount.entries.iter().any(|row| row.parent == number) {
            return Err(enotempty());
        }
        let current = mount.checkpoint;
        let sequence = current.sequence.checked_add(1).ok_or(ENOSPC)?;
        let mut inodes = KVVec::new();
        for inode in mount.inodes.iter() {
            let mut record = inode.record;
            if record.number == number {
                if is_dir {
                    continue;
                }
                record.links = record.links.checked_sub(1).ok_or(euclean())?;
            } else if is_dir && record.number == parent {
                record.links = record.links.checked_sub(1).ok_or(euclean())?;
            }
            if record.number == parent {
                record.mtime_ns = entry.ctime_ns as i64;
                record.ctime_ns = entry.ctime_ns as i64;
            } else if record.number == number {
                record.ctime_ns = entry.ctime_ns as i64;
            }
            inodes.push(record, GFP_KERNEL)?;
        }
        let mut entries = KVVec::new();
        for (index, row) in mount.entries.iter().enumerate() {
            if index != slot {
                entries.push(mount.directory_record(row), GFP_KERNEL)?;
            }
        }
        // SAFETY: The device is pinned and reservations are serialized.
        let retired_attributes = is_dir.then_some(number)
            .map(|inode| attributes_after_retirement(sb, mount, inode, scratch))
            .transpose()?.flatten();
        let attribute_records = retired_attributes.as_ref().map(AttributeRows::records).transpose()?;
        let mut free = mount.free_offsets()?;
        let (inode_root, directory_root, staged_attributes) = unsafe {
            stage_namespace(sb, mount, &inodes, &entries, attribute_records.as_deref(), scratch, &mut free)?
        };
        let attribute_root = staged_attributes.or(mount.attribute_root);
        drop(free);
        drop(entries);
        let next = IndexedCheckpoint {
            sequence,
            inode_root,
            directory_root,
            ..current
        };
        // SAFETY: C pins the device, serializes staging, and lends the output.
        unsafe { prepare_indexed_root_update(sb, mount, next, attribute_root, &[], scratch, prepared)? };
        Ok(())
    });
    result.map_or_else(|error| error.to_errno(), |()| 0)
}

#[no_mangle]
unsafe extern "C" fn cfs_indexed_next_orphan(metadata: *const u8, after: u64) -> u64 {
    // SAFETY: The caller pins the mount and holds the snapshot lock.
    let mount = unsafe { &*metadata.cast::<IndexedMount>() };
    let next = mount.orphan_numbers.partition_point(|&number| number <= after);
    mount.orphan_numbers.get(next).copied().unwrap_or(0)
}

#[no_mangle]
unsafe extern "C" fn cfs_prepare_reap_indexed(
    sb: *mut c_void,
    metadata: *mut u8,
    number: u64,
    prepared: *mut *mut IndexedUpdate,
) -> i32 {
    // SAFETY: C pins the state, excludes publication, and checked VFS references.
    let mount = unsafe { &mut *metadata.cast::<IndexedMount>() };
    let result = mount.with_write_scratch(WALK_PAGES + INDEXED_METADATA_BATCH_PAGES, |mount, scratch| -> Result {
        let orphan = &mount.inodes[mount.inode_index(number)?];
        if orphan.record.links != 0 {
            return Err(euclean());
        }
        let current = mount.checkpoint;
        let sequence = current.sequence.checked_add(1).ok_or(ENOSPC)?;
        let geometry = extent_wire::Geometry::new(START, current.capacity, current.sequence)?;
        let retired_attributes = attributes_after_retirement(sb, mount, number, scratch)?;
        let attribute_records = retired_attributes.as_ref().map(AttributeRows::records).transpose()?;
        let mut offsets = mount.free_offsets()?;
        let mut reserve = || offsets.next().ok_or(ENOSPC);
        let (pages, staging) = scratch.bytes_mut().as_chunks_mut::<PAGE>().0.split_at_mut(WALK_PAGES);
        let mut batch = IndexedWriteBatch::from_storage(IndexedBatchStorage::Borrowed(&mut staging[..INDEXED_METADATA_BATCH_PAGES]), None)?;
        let mut put = |offset, page: &extent_wire::Page| {
            // SAFETY: Reservations are exclusive to this transaction.
            unsafe { batch.queue_metadata(sb, offset, page) }
        };
        let extent_root = if orphan.payload_end == 0 {
            current.extent_root
        } else {
            extent_wire::prune_inode(
                current.extent_root,
                geometry,
                number,
                0,
                pages,
                |offset, page| {
                    // SAFETY: The live device and exclusive page cover the read.
                    kernel::error::to_result(unsafe {
                        cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE)
                    })
                },
                |page| {
                    let address = reserve()?;
                    extent_wire::write_relocated_page(page, address, &mut |offset, page| {
                        put(offset, page)
                    })?;
                    Ok::<_, kernel::error::Error>(address)
                },
            )?.root
        };
        let mut inodes = KVVec::new();
        for inode in mount
            .inodes
            .iter()
            .filter(|inode| inode.record.number != number)
        {
            inodes.push(inode.record, GFP_KERNEL)?;
        }
        let inode_root = pack_inodes(
            mount,
            geometry,
            &inodes,
            pages.first_mut().ok_or(euclean())?,
            &mut reserve,
            &mut put,
        )?;
        let attribute_root = attribute_records.as_deref().map(|records| {
            pack_attributes(
                geometry, records, pages.first_mut().ok_or(euclean())?, &mut reserve, &mut put,
            )
        }).transpose()?.or(mount.attribute_root);
        // SAFETY: All staged pages remain reserved and the device is pinned.
        unsafe { batch.submit(sb)? };
        drop(offsets);
        let next = IndexedCheckpoint {
            sequence,
            inode_root,
            extent_root,
            ..current
        };
        // SAFETY: C pins the device, serializes staging, and lends the output.
        unsafe { prepare_indexed_root_update(sb, mount, next, attribute_root, &[], scratch, prepared)? };
        Ok(())
    });
    result.map_or_else(|error| error.to_errno(), |()| 0)
}

#[no_mangle]
unsafe extern "C" fn cfs_indexed_has_attribute_index(metadata: *const u8) -> bool {
    // SAFETY: The caller pins the indexed snapshot for the query.
    unsafe { &*metadata.cast::<IndexedMount>() }.attribute_root.is_some()
}

#[no_mangle]
unsafe extern "C" fn cfs_indexed_is_compressed(bytes: *const u8, number: u64) -> bool {
    // SAFETY: The caller pins the verified snapshot for the lookup.
    let mount = unsafe { &*bytes.cast::<IndexedMount>() };
    mount
        .inode_index(number)
        .is_ok_and(|index| mount.inodes[index].payload.zstd != 0)
}

fn xattr_prefix(trusted: bool) -> &'static [u8] {
    if trusted { b"trusted." } else { b"user." }
}

#[no_mangle]
unsafe extern "C" fn cfs_prepare_indexed_xattr(
    sb: *mut c_void,
    metadata: *mut u8,
    inode: u64,
    name: *const u8,
    name_len: usize,
    trusted: bool,
    input: *const u8,
    len: usize,
    create: bool,
    replace: bool,
    ctime_ns: i64,
    prepared: *mut *mut IndexedUpdate,
) -> i32 {
    // SAFETY: C holds the exclusive snapshot lock and owns the input and output.
    let mount = unsafe { &mut *metadata.cast::<IndexedMount>() };
    let result = (|| -> Result {
        let mut full_name = [0; super::attribute_page::NAME_MAX];
        let prefix = xattr_prefix(trusted);
        let end = prefix.len().checked_add(name_len).ok_or(EOVERFLOW)?;
        let full_name = full_name.get_mut(..end).ok_or(ERANGE)?;
        full_name[..prefix.len()].copy_from_slice(prefix);
        // SAFETY: The VFS name is live and contains the specified number of suffix bytes.
        full_name[prefix.len()..].copy_from_slice(unsafe { slice::from_raw_parts(name, name_len) });
        // SAFETY: C pins a nonnull input for len bytes throughout preparation.
        let value = (!input.is_null()).then(|| unsafe { slice::from_raw_parts(input, len) });
        let updated = InodeRecord { ctime_ns, ..mount.inode(inode)? };
        let edit = AttributeEdit { name: full_name, value, create, replace };
        mount.with_write_scratch(WALK_PAGES + INDEXED_METADATA_BATCH_PAGES, |mount, scratch| {
            // SAFETY: C pins the device, serializes the transaction, and owns the output.
            unsafe { stage_attribute_edit(sb, mount, updated, edit, scratch, prepared) }
        })
    })();
    result.map_or_else(|error| error.to_errno(), |()| 0)
}

#[no_mangle]
unsafe extern "C" fn cfs_prepare_indexed_acl(
    sb: *mut c_void,
    metadata: *mut u8,
    inode: u64,
    default_acl: bool,
    input: *const u8,
    len: usize,
    mode: u16,
    ctime_ns: i64,
    prepared: *mut *mut IndexedUpdate,
) -> i32 {
    // SAFETY: C holds the exclusive snapshot lock and pins the mount and ACL buffer.
    let mount = unsafe { &mut *metadata.cast::<IndexedMount>() };
    if !mount.enforce_acl {
        return eopnotsupp().to_errno();
    }
    // SAFETY: A nonnull input is readable for len bytes through preparation.
    let value = (!input.is_null()).then(|| unsafe { slice::from_raw_parts(input, len) });
    let name = if default_acl {
        b"system.posix_acl_default".as_slice()
    } else {
        b"system.posix_acl_access".as_slice()
    };
    let result = (|| -> Result {
        let old = mount.inode(inode)?;
        let mode = (old.mode & 0o170000) | (mode & 0o7777);
        let updated = InodeRecord { mode, ctime_ns, ..old };
        let edit = AttributeEdit { name, value, create: false, replace: false };
        mount.with_write_scratch(WALK_PAGES + INDEXED_METADATA_BATCH_PAGES, |mount, scratch| {
            // SAFETY: C pins the device and owns the exclusive output slot.
            unsafe { stage_attribute_edit(sb, mount, updated, edit, scratch, prepared) }
        })
    })();
    result.map_or_else(|error| error.to_errno(), |()| 0)
}

struct AttributeEdit<'a> {
    name: &'a [u8],
    value: Option<&'a [u8]>,
    create: bool,
    replace: bool,
}

// SAFETY: The caller pins sb, serializes the transaction, and lends an exclusive output slot.
unsafe fn stage_attribute_edit(
    sb: *mut c_void,
    mount: &mut IndexedMount,
    updated: InodeRecord,
    edit: AttributeEdit<'_>,
    scratch: &mut Buffer,
    prepared: *mut *mut IndexedUpdate,
) -> Result {
    use super::attribute_page;

    let root = mount.attribute_root.ok_or(eopnotsupp())?;
    let inode = updated.number;
    if !attribute_page::valid_name(edit.name) {
        return Err(EINVAL);
    }
    if let Some(value) = edit.value {
        if value.len() > attribute_page::VALUE_MAX || !attribute_page::valid_acl(edit.name, updated.mode, value) {
            return Err(EINVAL);
        }
    }
    let current = mount.checkpoint;
    let sequence = current.sequence.checked_add(1).ok_or(ENOSPC)?;
    let geometry = extent_wire::Geometry::new(START, current.capacity, current.sequence)?;
    let (pages, staging) = scratch.bytes_mut().as_chunks_mut::<PAGE>().0.split_at_mut(WALK_PAGES);
    let storage = IndexedBatchStorage::Borrowed(&mut staging[..INDEXED_METADATA_BATCH_PAGES]);
    let mut batch = IndexedWriteBatch::from_storage(storage, None)?;
    let mut rows = AttributeRows::default();
    let mut found = false;
    rows.load(sb, root, geometry, pages, |entry| {
        let matches = entry.key() == (inode, edit.name);
        found |= matches;
        !matches
    })?;
    if edit.create && found {
        return Err(EEXIST);
    }
    if (edit.replace || (edit.value.is_none() && !attribute_page::is_acl(edit.name))) && !found {
        return Err(enodata());
    }

    // SAFETY: The caller owns the published free ranges until the transaction completes.
    let external = unsafe {
        stage_attribute_values(sb, mount, inode, edit.value.map(|value| (edit.name, value)), &mut rows)?
    };
    let mut records = rows.records()?;
    records.sort_unstable_by(|a, b| a.key().cmp(&b.key()));
    let (_, gaps) = mount.allocator.as_ref().ok_or(EROFS)?;
    let mut offsets = indexed_write_gaps(gaps, &external).flat_map(|range| range.step_by(PAGE));
    let mut reserve = || offsets.next().ok_or(ENOSPC);
    let mut put = |offset, page: &extent_wire::Page| {
        // SAFETY: The device is pinned and the allocator returned a private block.
        unsafe { batch.queue_metadata(sb, offset, page) }
    };
    let root = pack_attributes(
        geometry, &records, pages.first_mut().ok_or(euclean())?, &mut reserve, &mut put,
    )?;
    let inode_root = edit_inode_tree(
        mount, geometry, inode, true, |record| *record = updated, pages,
        |offset, page| {
            // SAFETY: The current checkpoint pins the inode pages during the read.
            kernel::error::to_result(unsafe { cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE) })
        },
        &mut reserve, &mut put,
    )?;
    // SAFETY: All staged pages remain reserved after the write completes.
    unsafe { batch.submit(sb)? };
    drop(offsets);
    let next = IndexedCheckpoint { sequence, inode_root, ..current };
    // SAFETY: C keeps the snapshot locked and the device pinned through validation.
    unsafe { prepare_indexed_root_update(sb, mount, next, Some(root), &[], scratch, prepared) }
}

#[no_mangle]
unsafe extern "C" fn cfs_indexed_xattr(
    sb: *mut c_void,
    metadata: *const u8,
    inode: u64,
    name: *const u8,
    name_len: usize,
    namespace: u8,
    output: *mut u8,
    capacity: usize,
) -> i32 {
    use super::attribute_page::{AttributeLeaf, Value};

    let result = (|| -> Result<i32> {
        // SAFETY: The caller pins the indexed snapshot and owns the buffers.
        let mount = unsafe { &*metadata.cast::<IndexedMount>() };
        let Some(root) = mount.attribute_root else {
            return if name.is_null() { Ok(0) } else { Err(eopnotsupp()) };
        };
        // SAFETY: A nonnull name points to name_len readable bytes.
        let requested = (!name.is_null()).then(|| unsafe { slice::from_raw_parts(name, name_len) });
        // SAFETY: A nonnull output points to capacity exclusively writable bytes.
        let mut output = (!output.is_null()).then(|| unsafe {
            slice::from_raw_parts_mut(output, capacity)
        });
        if root == 0 {
            return if requested.is_some() { Err(enodata()) } else { Ok(0) };
        }
        let checkpoint = mount.checkpoint;
        let geometry = extent_wire::Geometry::new(START, checkpoint.capacity, checkpoint.sequence)?;
        let mut scratch = Buffer::new(PAGE * WALK_PAGES)?;
        let pages = scratch.bytes_mut().as_chunks_mut::<PAGE>().0;
        let read = |at, bytes: &mut [u8]| {
            // SAFETY: The caller pins sb and bytes is exclusive through I/O.
            kernel::error::to_result(unsafe {
                cfs_read_bytes(sb, at, bytes.as_mut_ptr(), bytes.len())
            })
        };
        let list_user = requested.is_none()
            && mount.inode(inode).is_ok_and(|record| matches!(record.mode & 0o170000, 0o100000 | 0o040000));
        let mut found = false;
        let prefix: &[u8] = match namespace {
            0 => b"user.",
            1 => b"trusted.",
            2 => b"system.posix_acl_access",
            3 => b"system.posix_acl_default",
            _ => return Err(EINVAL),
        };
        let mut full_name = [0; super::attribute_page::NAME_MAX];
        let name = if let Some(suffix) = requested {
            let end = prefix.len().checked_add(suffix.len()).ok_or(EOVERFLOW)?;
            let full_name = full_name.get_mut(..end).ok_or(enodata())?;
            full_name[..prefix.len()].copy_from_slice(prefix);
            full_name[prefix.len()..].copy_from_slice(suffix);
            Some(&full_name[..])
        } else {
            None
        };
        let mut count = 0usize;
        namespace_tree::walk_attributes(root, geometry, inode, name, pages, |at, page| read(at, page),
            |at, page| {
                let leaf = AttributeLeaf::decode(page, at, geometry).ok_or(euclean())?;
                for entry in leaf.records().filter(|entry| entry.inode == inode) {
                    if let Some(name) = name {
                        if entry.name != name {
                            continue;
                        }
                        found = true;
                        count = match entry.value {
                            Value::Inline(value) => {
                                if let Some(out) = output.as_deref_mut() {
                                    out.get_mut(..value.len()).ok_or(ERANGE)?.copy_from_slice(value);
                                }
                                value.len()
                            }
                            value @ Value::External { offset, len, .. } => {
                                if let Some(out) = output.as_deref_mut() {
                                    let out = out.get_mut(..len as usize).ok_or(ERANGE)?;
                                    let range = value.external_range(geometry).ok_or(euclean())?;
                                    let mut scratch = Buffer::new((range.end - range.start) as usize)?;
                                    read(offset, scratch.bytes_mut())?;
                                    let data = value.verify_external(geometry, scratch.bytes_mut())
                                        .ok_or(euclean())?;
                                    out.copy_from_slice(data);
                                }
                                len as usize
                            }
                        };
                    } else {
                        if !(list_user && entry.name.starts_with(b"user.")
                            || namespace == 1 && entry.name.starts_with(b"trusted.")
                            || super::attribute_page::is_acl(entry.name))
                        {
                            continue;
                        }
                        let end = count.checked_add(entry.name.len() + 1).ok_or(EOVERFLOW)?;
                        if end > 65536 {
                            return Err(E2BIG);
                        }
                        if let Some(out) = output.as_deref_mut() {
                            let (nul, full_name) = out.get_mut(count..end).ok_or(ERANGE)?
                                .split_last_mut().ok_or(euclean())?;
                            full_name.copy_from_slice(entry.name);
                            *nul = 0;
                        }
                        count = end;
                    }
                }
                Ok(())
            },
        )?;
        if requested.is_some() && !found {
            return Err(enodata());
        }
        i32::try_from(count).map_err(|_| EOVERFLOW)
    })();
    result.unwrap_or_else(|error| error.to_errno())
}

#[no_mangle]
unsafe extern "C" fn cfs_indexed_totals(
    bytes: *const u8,
    number: u64,
    logical: *mut u64,
    allocated: *mut u64,
    stats: *mut PagedSpace,
    report: *mut IndexedReport,
) -> i32 {
    let result = (|| -> Result<u32> {
        // SAFETY: The caller pins the immutable indexed mount state.
        let mount = unsafe { &*bytes.cast::<IndexedMount>() };
        let (size, blocks, space) = if number == 1 {
            let (size, blocks) = mount.totals.ok_or(EOVERFLOW)?;
            (size, blocks, mount.space)
        } else {
            let inode = &mount.inodes[mount.inode_index(number)?];
            (
                inode.record.size,
                inode.record.allocated,
                PagedSpace {
                    payload: inode.payload,
                    ..PagedSpace::default()
                },
            )
        };
        // SAFETY: The caller lends distinct writable output slots.
        unsafe {
            logical.write(size);
            allocated.write(blocks);
            stats.write(space);
            report.write(IndexedReport {
                extended_format: mount.checkpoint.format == indexed_checkpoint::IndexedFormat::Extended,
                orphans: if number == 1 { mount.orphans } else { IndexedOrphans::default() },
                recompress_candidates: mount
                    .recompressible_offsets
                    .as_ref()
                    .map_or(0, |offsets| offsets.len() as u64),
            });
        }
        Ok(mount.roots)
    })();
    result.map_or_else(|error| error.to_errno(), |roots| roots as i32)
}

#[no_mangle]
unsafe extern "C" fn cfs_drop_indexed(bytes: *mut u8) {
    // SAFETY: The pointer came from KBox::into_raw and teardown ends all borrows.
    unsafe { drop(KBox::from_raw(bytes.cast::<IndexedMount>())) };
}

#[no_mangle]
unsafe extern "C" fn cfs_indexed_entry(
    bytes: *const u8,
    parent: u64,
    selector: usize,
    name: *const u8,
    out: *mut Entry,
) -> i32 {
    let result = (|| -> Result<Option<Entry>> {
        // SAFETY: Mount state is live and immutable until unmount.
        let mount = unsafe { &*bytes.cast::<IndexedMount>() };
        let (number, label) = if parent == 0 {
            (1, &[][..])
        } else {
            let start = mount.entries.partition_point(|entry| entry.parent < parent);
            let entries = &mount.entries[start..];
            let found = if name.is_null() {
                // Ordinal lookup needs only the start of the parent range.
                entries.get(selector).filter(|entry| entry.parent == parent)
            } else {
                let end = entries.partition_point(|entry| entry.parent == parent);
                let entries = &entries[..end];
                // SAFETY: The caller lends exactly selector bytes from a live qstr.
                let name = unsafe { slice::from_raw_parts(name, selector) };
                entries
                    .binary_search_by(|entry| mount.label(entry).cmp(name))
                    .ok()
                    .map(|index| &entries[index])
            };
            let Some(found) = found else {
                return Ok(None);
            };
            (found.inode, mount.label(found))
        };
        let inode = mount.inode(number)?;
        let is_dir = directory(inode);
        Ok(Some(Entry {
            name: if label.is_empty() {
                ptr::null()
            } else {
                label.as_ptr()
            },
            len: label.len(),
            size: inode.size,
            blocks: inode.allocated / 512,
            mtime_ns: inode.mtime_ns as u64,
            atime_ns: inode.atime_ns as u64,
            ctime_ns: inode.ctime_ns as u64,
            index: (number as usize).saturating_sub(2),
            directory: is_dir,
            mode: inode.mode,
            uid: inode.uid,
            gid: inode.gid,
            parent: 0,
            subdirs: if is_dir { inode.links - 2 } else { 0 },
            links: inode.links,
        }))
    })();
    match result {
        Ok(Some(entry)) => {
            // SAFETY: The caller lends an aligned exclusive output slot.
            unsafe { out.write(entry) };
            1
        }
        Ok(None) => 0,
        Err(error) => error.to_errno(),
    }
}

pub(super) unsafe fn prefetch_pair(
    state: &mut ReadState,
    bytes: *const u8,
    index: usize,
    offset: u64,
    next_hint: &mut super::PrefetchHint,
) -> Option<(u64, usize)> {
    // SAFETY: The caller pins indexed metadata and owns the read workspace.
    let mount = unsafe { &*bytes.cast::<IndexedMount>() };
    let number = (index as u64).checked_add(2)?;
    let inode = mount.inode(number).ok()?;
    if directory(inode) {
        return None;
    }
    let checkpoint = mount.checkpoint;
    let geometry = extent_wire::Geometry::new(START, checkpoint.capacity, checkpoint.sequence).ok()?;
    // SAFETY: The metadata pins the extent root and device during this lookup.
    unsafe {
        super::prefetch_tree_pair(
            state, checkpoint.extent_root, geometry, number, inode.size,
            offset, next_hint, |_, _| true,
        )
    }
}

// SAFETY: The caller pins indexed metadata and owns the read workspace.
pub(super) unsafe fn read_span(
    state: &mut ReadState,
    bytes: *const u8,
    index: usize,
    offset: u64,
    span_len: usize,
) -> Result<(*const u8, usize)> {
    // SAFETY: The caller pins immutable indexed metadata and exclusive scratch.
    let mount = unsafe { &*bytes.cast::<IndexedMount>() };
    let number = (index as u64).checked_add(2).ok_or(euclean())?;
    let inode = &mount.inodes[mount.inode_index(number)?];
    if directory(inode.record) {
        return Err(euclean());
    }
    if offset >= inode.record.size || (mount.verified && offset >= inode.payload_end) {
        return Ok((state.decoded, 0));
    }
    let checkpoint = mount.checkpoint;
    let chunk = offset / format::CHUNK as u64;
    let key = (number, chunk as u32);
    let extent = match state.take_prefetched(checkpoint.sequence, key) {
        Some(extent) => Some(extent),
        None => {
            // SAFETY: The stored workspace covers at least a complete metadata page.
            let page = unsafe { &mut *state.stored.cast::<extent_wire::Page>() };
            extent_wire::lookup(
                checkpoint.extent_root, START, checkpoint.capacity, checkpoint.sequence, key,
                page, |at, page| {
                    // SAFETY: The mount and writable page stay live through the read.
                    kernel::error::to_result(unsafe {
                        cfs_read_bytes(state.sb, at, page.as_mut_ptr(), PAGE)
                    })
                },
            )?
        }
    };
    let Some(extent) = extent
    else {
        return if inode.record.is_symlink() {
            Err(euclean())
        } else {
            Ok((state.decoded, 0))
        };
    };
    if inode.record.is_symlink() && !inode.record.symlink_extent_valid(chunk as u32, extent) {
        return Err(euclean());
    }
    if chunk * format::CHUNK as u64 + u64::from(extent.visible) > inode.record.size {
        return Err(euclean());
    }
    let within = (offset % format::CHUNK as u64) as usize;
    let len = span_len.min((extent.visible as usize).saturating_sub(within));
    if len == 0 {
        return Ok((state.decoded, 0));
    }
    // SAFETY: Bounds above and the extent decoder establish the valid span.
    unsafe {
        fill_paged_chunk(state, extent)?;
        if inode.record.is_symlink()
            && slice::from_raw_parts(state.decoded, extent.logical as usize).contains(&0)
        {
            return Err(euclean());
        }
        Ok((state.decoded.add(within), len))
    }
}

#[no_mangle]
unsafe extern "C" fn cfs_prepare_reclaim_indexed(
    state: *const u8,
    prepared: *mut *mut IndexedUpdate,
) -> i32 {
    let result = (|| -> Result<bool> {
        // SAFETY: The caller pins the mount and holds its exclusive snapshot lock.
        let mount = unsafe { &*state.cast::<IndexedMount>() };
        if mount.space.retained_payload_bytes == 0 {
            return Ok(false);
        }
        let current = mount.checkpoint;
        let next = IndexedCheckpoint {
            sequence: current.sequence.checked_add(1).ok_or(ENOSPC)?,
            ..current
        };
        let (claims, _) = mount.allocator.as_ref().ok_or(EROFS)?;
        let mut gaps = PagedGaps::new();
        // Both slots will retain the current roots after publication.
        let space = merge_paged_claims(claims, &[], next.capacity, |gap| {
            gaps.push(gap, GFP_KERNEL)?;
            Ok(())
        })?;
        let staged = KBox::new(IndexedUpdate {
            current,
            next,
            attribute_roots: mount.attribute_root.map(|root| (root, root)),
            changes: IndexedChanges::Reclaim { gaps, space },
            slot: Buffer::new(PAGE)?,
            deferred_chunks: 0,
            deferred_bytes: 0,
        }, GFP_KERNEL)?;
        // SAFETY: C lends an exclusive output slot and takes ownership.
        unsafe { prepared.write(KBox::into_raw(staged)) };
        Ok(true)
    })();
    result.map_or_else(|error| error.to_errno(), i32::from)
}

fn recompress_attempt_slot(
    attempts: &[super::RecompressAttempt],
    id: u64,
    index: u64,
    chunk: u32,
) -> (usize, u8) {
    const WAYS: usize = 4;
    let hash = index.wrapping_mul(0x9e3779b97f4a7c15) ^ u64::from(chunk).rotate_left(32);
    let hash = (hash ^ (hash >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    let hash = (hash ^ (hash >> 27)).wrapping_mul(0x94d049bb133111eb);
    let hash = hash ^ (hash >> 31);
    let bucket = (hash as usize % (attempts.len() / WAYS)) * WAYS;
    let slots = &attempts[bucket..bucket + WAYS];
    if let Some((offset, attempt)) = slots
        .iter()
        .enumerate()
        .find(|(_, attempt)| (attempt.id, attempt.index, attempt.chunk) == (id, index, chunk))
    {
        return (bucket + offset, attempt.levels);
    }
    let offset = slots
        .iter()
        .position(|attempt| attempt.levels == 0)
        .unwrap_or((hash >> 32) as usize % WAYS);
    (bucket + offset, 0)
}

#[no_mangle]
unsafe extern "C" fn cfs_recompress_pick_indexed(
    state: *mut ReadState,
    metadata: *const u8,
    attempts: *mut super::RecompressAttempt,
    count: usize,
    cursor: *mut usize,
    candidate: *mut super::RecompressCandidate,
) -> i32 {
    let result = (|| -> Result<bool> {
        // SAFETY: The read lock pins metadata and the worker owns its scratch and scan state.
        let (state, mount, attempts, cursor) = unsafe {
            (
                &mut *state,
                &*metadata.cast::<IndexedMount>(),
                slice::from_raw_parts_mut(attempts, count),
                &mut *cursor,
            )
        };
        let (claims, _) = mount.allocator.as_ref().ok_or(EROFS)?;
        let claims = &claims.sorted;
        if attempts.len() < 4 {
            return Err(euclean());
        }
        // Even a one-block result needs an extent page, its inode path,
        // and the final free data block reserved by the worker.
        let minimum = (u64::from(mount.inode_height) + 3) * PAGE as u64;
        let candidates = mount.recompressible_offsets.as_ref().ok_or(euclean())?;
        if candidates.is_empty() || mount.space.free_bytes < minimum {
            return Ok(false);
        }
        for _ in 0..candidates.len().min(256) {
            let position = *cursor % candidates.len();
            *cursor = position + 1;
            let index = claims
                .binary_search_by_key(&candidates[position], |claim| claim.offset)
                .map_err(|_| euclean())?;
            let ((number, chunk), extent) = claims[index].as_payload().ok_or(euclean())?;
            let index = number.checked_sub(2).ok_or(euclean())?;
            let (slot, levels) = recompress_attempt_slot(attempts, extent.generation, index, chunk);
            let (level, bit) = if extent.codec == super::disk_v2::RAW && levels & 1 == 0 {
                (10, 1)
            } else {
                (19, 2)
            };
            if levels & bit != 0 {
                continue;
            }
            // SAFETY: The worker pins the superblock and uses a verified inode number.
            let cold = unsafe { super::cfs_recompress_probe(state.sb, index, level) };
            if let Err(error) = kernel::error::to_result(cold) {
                *cursor = position;
                return Err(error);
            }
            if cold == 0 {
                continue;
            }
            let size = mount.inode(number)?.size;
            // SAFETY: The worker exclusively owns the scratch and the extent is verified.
            unsafe { fill_paged_chunk(state, extent)? };
            attempts[slot] = super::RecompressAttempt {
                id: extent.generation,
                index,
                chunk,
                levels: levels | bit,
            };
            // SAFETY: The caller owns the output slot.
            unsafe {
                candidate.write(super::RecompressCandidate {
                    id: extent.generation,
                    size,
                    index,
                    chunk,
                    visible: extent.visible,
                    stored: extent.stored,
                    level,
                    attempt_slot: slot as u32,
                })
            };
            return Ok(true);
        }
        Ok(false)
    })();
    result.map_or_else(|error| error.to_errno(), i32::from)
}

#[no_mangle]
unsafe extern "C" fn cfs_recompress_prepare_indexed(
    sb: *mut c_void,
    state: *mut u8,
    candidate: *const super::RecompressCandidate,
    encoded: *const u8,
    stored: usize,
    budget: u64,
    prepared: *mut *mut IndexedUpdate,
) -> i32 {
    use super::disk_v2;
    use kernel::error::code::EAGAIN;

    if stored == 0 || stored > format::MAX_STORED {
        return EINVAL.to_errno();
    }
    // SAFETY: The caller pins the writable mount with the exclusive snapshot lock.
    let mount = unsafe { &mut *state.cast::<IndexedMount>() };
    let result = mount.with_write_scratch(WALK_PAGES.max(2 + usize::from(extent_wire::MAX_LEVEL)), |mount, scratch| -> Result<bool> {
        let bytes = disk_v2::blocks(stored as u64);
        // SAFETY: The snapshot lock pins the mount. The worker lends its candidate
        // and its output buffer, including initialized zero padding to a block boundary.
        let (candidate, payload) =
            unsafe { (&*candidate, slice::from_raw_parts(encoded, bytes as usize)) };
        let number = candidate.index.checked_add(2).ok_or(euclean())?;
        let inode = mount.inode(number).map_err(|_| EAGAIN)?;
        // SAFETY: The caller pins the device throughout publication.
        if inode.links == 0
            || inode.size != candidate.size
            || !unsafe { super::cfs_recompress_cold(sb, candidate.index, candidate.level) }
        {
            return Err(EAGAIN);
        }
        let current = mount.checkpoint;
        let geometry = extent_wire::Geometry::new(START, current.capacity, current.sequence)?;
        let read = |offset, page: &mut extent_wire::Page| {
            // SAFETY: The caller pins the device and the walker lends writable scratch.
            kernel::error::to_result(unsafe { cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE) })
        };
        let [page, sibling, ancestors @ ..] = scratch.bytes_mut().as_chunks_mut::<PAGE>().0 else {
            return Err(euclean());
        };
        let path = extent_wire::update_path(
            current.extent_root,
            geometry,
            (number, candidate.chunk),
            false,
            page,
            ancestors,
            read,
        )
        .map_err(|error| if error == ENXIO { EAGAIN } else { error })?;
        let old = path.old().ok_or(EAGAIN)?;
        if (old.generation, old.visible, old.stored)
            != (candidate.id, candidate.visible, candidate.stored)
        {
            return Err(EAGAIN);
        }
        let old_bytes = disk_v2::blocks(u64::from(old.stored));
        if bytes >= old_bytes {
            return Ok(false);
        }
        let pages = bytes / PAGE as u64 + path.required() as u64 + u64::from(mount.inode_height);
        if pages > budget || bytes > mount.space.largest_free_range {
            return Err(ENOSPC);
        }
        let total = inode
            .allocated
            .checked_sub(old_bytes - bytes)
            .ok_or(euclean())?;
        let sequence = current.sequence.checked_add(1).ok_or(ENOSPC)?;
        let replacement = extent_wire::Extent {
            offset: 0,
            generation: sequence,
            stored: stored as u32,
            logical: old.visible,
            visible: old.visible,
            codec: disk_v2::ZSTD,
            crc: super::kernel_crc32(&payload[..stored]),
        };
        let (_, gaps) = mount.allocator.as_ref().ok_or(EROFS)?;
        let plan = extent_wire::Reservation::plan(
            gaps.iter().cloned(), bytes, path.required(),
        ).ok_or(ENOSPC)?;
        // SAFETY: The snapshot lock protects the reservation and pins the transaction.
        let (extent_root, edit, mut batch) = unsafe {
            stage_indexed_extent(
                sb, plan, path, extent_wire::EditGeneration::Successor,
                sibling, replacement, payload,
                usize::from(mount.inode_height),
            )?
        };
        let plan = &edit.reservation;
        let mut free = gaps
            .iter()
            .cloned()
            .flat_map(|range| range.step_by(PAGE))
            .filter(|address| {
                !plan.metadata().contains(address)
                    && !plan.payload_range().contains(address)
            });
        let inode_root = edit_inode_tree(
            mount,
            geometry,
            number,
            false,
            |inode| inode.allocated = total,
            scratch.bytes_mut().as_chunks_mut::<PAGE>().0,
            read,
            || free.next().ok_or(ENOSPC),
            |offset, page| batch.push(offset, page),
        )?;
        // SAFETY: The worker pins all reserved buffers until synchronous I/O completes.
        unsafe { batch.submit(sb)? };
        let next = IndexedCheckpoint {
            sequence,
            inode_root,
            extent_root,
            ..current
        };
        // SAFETY: C pins the device, serializes staging, and lends the output.
        unsafe { prepare_indexed_update(sb, mount, next, core::slice::from_ref(&edit), scratch, prepared)? };
        Ok(true)
    });
    result.map_or_else(|error| error.to_errno(), i32::from)
}
