// SPDX-License-Identifier: GPL-2.0-only

use super::{
    cfs_read_bytes, extent_wire, fill_paged_chunk, format, merge_paged_claims, merge_paged_claims_with_retained, sort_paged_claims,
    Buffer, Entry, FiemapExtent, MountInfo, PagedClaim, PagedClaims, PagedGaps, PagedSpace, ReadState,
};
use core::{ffi::{c_void, CStr}, mem::size_of, ptr, slice};
use kernel::{
    alloc::{flags::{GFP_KERNEL, GFP_NOWAIT}, KBox, KVVec},
    init::InPlaceInit,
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

unsafe extern "C" {
    fn cfs_debug_rust_stage(name: *const u8, entering: bool);
    fn cfs_can_write_packed(sb: *mut c_void) -> bool;
    fn cfs_write_packed(
        sb: *mut c_void, offset: u64, data: *const u8, len: usize,
        metadata: *const super::WriteSegment<'_>, count: usize,
    ) -> i32;
}

struct DebugStage(&'static CStr);

impl DebugStage {
    #[inline]
    fn enter(name: &'static CStr) -> Self {
        // SAFETY: The name is a static, NUL-terminated string.
        unsafe { cfs_debug_rust_stage(name.as_ptr().cast(), true) };
        Self(name)
    }
}

impl Drop for DebugStage {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: The name is a static, NUL-terminated string.
        unsafe { cfs_debug_rust_stage(self.0.as_ptr().cast(), false) };
    }
}

const PAGE: usize = extent_wire::PAGE_SIZE;
// Retain one bounded spare map per writable mount.
const WALK_PAGES: usize = if namespace_tree::MAX_LEVEL > extent_wire::MAX_LEVEL {
    namespace_tree::MAX_LEVEL as usize + 1
} else {
    extent_wire::MAX_LEVEL as usize + 1
};
const START: u64 = crate::paged_wire::DATA_START;
const MAX_CACHED_RANGES: usize = 1 << 18;

#[derive(Clone, Copy)]
struct MountedInode {
    record: InodeRecord,
    // Decoded inode leaf addresses are page aligned.
    leaf_flags: u64,
    parent: Option<core::num::NonZeroU32>,
    links: u32,
    payload: extent_wire::PayloadTotals,
    payload_end: u64,
}

// A million rows must fit in the mounted inode table's spare-buffer budget.
const _: () = assert!(size_of::<MountedInode>() <= 128);
const INODE_SPARE_MAX_BYTES: usize = 128 * 1024 * 1024;

impl MountedInode {
    const FITS_TIMESTAMPS: u64 = 1;
    const ROOTED: u64 = 2;
    const LEAF_FLAGS: u64 = Self::FITS_TIMESTAMPS | Self::ROOTED;

    fn leaf(&self) -> u64 {
        self.leaf_flags & !Self::LEAF_FLAGS
    }

    fn set_leaf(&mut self, address: u64) {
        // The inode path verifier only supplies page-aligned addresses.
        self.leaf_flags = address | (self.leaf_flags & Self::LEAF_FLAGS);
    }

    fn fits_timestamps(&self) -> bool {
        self.leaf_flags & Self::FITS_TIMESTAMPS != 0
    }

    fn rooted(&self) -> bool {
        self.leaf_flags & Self::ROOTED != 0
    }

    fn set_rooted(&mut self, rooted: bool) {
        self.leaf_flags = (self.leaf_flags & !Self::ROOTED) | (u64::from(rooted) * Self::ROOTED);
    }

    fn parent_slot(&self) -> Option<usize> {
        self.parent.map(|parent| (parent.get() - 1) as usize)
    }

    fn encode_parent(slot: usize) -> Result<core::num::NonZeroU32> {
        u32::try_from(slot).ok().and_then(|slot| slot.checked_add(1))
            .and_then(core::num::NonZeroU32::new).ok_or(euclean())
    }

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

#[derive(Clone, Copy)]
struct Name {
    leaf: u64,
    parent: u64,
    inode: u64,
    start: usize,
    parent_slot: u32,
    inode_slot: u32,
    section: u32,
    len: u8,
    // Cached rows preserve their original leaf, even when rebased.
    leaf_remaining: u8,
}

const _: () = assert!(directory_page::MAX_RECORDS <= u8::MAX as usize);

// Keep logical row positions independent of the buffers' front headroom.
#[derive(Default)]
struct DirectoryRows {
    storage: KVVec<Name>,
    first: usize,
}

impl core::ops::Deref for DirectoryRows {
    type Target = [Name];
    fn deref(&self) -> &[Name] {
        &self.storage[self.first..]
    }
}

impl core::ops::DerefMut for DirectoryRows {
    fn deref_mut(&mut self) -> &mut [Name] {
        &mut self.storage[self.first..]
    }
}

impl DirectoryRows {
    fn capacity(&self) -> usize { self.storage.capacity() - self.first }
    fn reserve(&mut self, extra: usize, flags: kernel::alloc::Flags) -> Result {
        Ok(self.storage.reserve(extra, flags)?)
    }
    fn truncate(&mut self, len: usize) {
        if len == 0 { self.first = 0; }
        self.storage.truncate(self.first + len);
    }
    fn resize(&mut self, len: usize, row: Name, flags: kernel::alloc::Flags) -> Result {
        Ok(self.storage.resize(self.first + len, row, flags)?)
    }
    fn push(&mut self, row: Name, flags: kernel::alloc::Flags) -> Result {
        Ok(self.storage.push(row, flags)?)
    }
    fn ensure_front(&mut self) -> Result {
        if self.first == 0 {
            let Some(&first) = self.storage.first() else { return Ok(()) };
            let len = self.storage.len();
            const HEADROOM: usize = 128;
            self.storage.resize(len + HEADROOM, first, GFP_KERNEL)?;
            self.storage.copy_within(..len, HEADROOM);
            self.first = HEADROOM;
        }
        Ok(())
    }
    fn move_prefix(&mut self, sb: *mut c_void, count: usize, direction: isize, shift: isize, parallel: bool) {
        let next = self.first.wrapping_add_signed(direction);
        let rows = &mut self.storage[self.first.min(next)..self.first.max(next) + count];
        shift_name_rows(sb, rows, direction, shift, parallel);
        self.first = next;
    }
}

// The span contains both source and destination, which differ by one row.
fn shift_name_rows(sb: *mut c_void, rows: &mut [Name], direction: isize, shift: isize, parallel: bool) {
    let rebase = |mut row: Name| {
        row.start = row.start.wrapping_add_signed(shift);
        row
    };
    let move_rows = |rows: &mut [Name]| {
        if direction < 0 {
            for slot in 1..rows.len() {
                rows[slot - 1] = rebase(rows[slot]);
            }
        } else {
            for slot in (1..rows.len()).rev() {
                rows[slot] = rebase(rows[slot - 1]);
            }
        }
        Ok(())
    };
    if parallel {
        let (left, right) = rows.split_at_mut(rows.len() / 2);
        // Save the boundary row before either worker writes its side.
        let boundary = rebase(if direction < 0 { right[0] } else { left[left.len() - 1] });
        indexed_parallel(sb, false, || move_rows(left), || move_rows(right))
            .expect("infallible directory row shift");
        if direction < 0 {
            left[left.len() - 1] = boundary;
        } else {
            right[0] = boundary;
        }
    } else {
        move_rows(rows).expect("infallible directory row shift");
    }
}

struct DirectorySection {
    first: usize,
    rows: DirectoryRows,
    names: KVVec<u8>,
}

#[derive(Default)]
struct SpareDirectory {
    entries: DirectoryRows,
    names: KVVec<u8>,
    matches: KVVec<CarriedInodes>,
}

#[derive(Default)]
struct DirectoryCursor {
    rows: usize,
    bytes: usize,
}

type InodeBranches = KVVec<KVVec<NamespaceBranch>>;
type NamespaceBranches = [KVVec<NamespaceBranch>; namespace_tree::MAX_LEVEL as usize];

#[derive(Clone, Copy)]
struct NamespaceBranch {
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
const MAX_INDEXED_REMOVAL_CHUNKS: usize = 512;

const DIRECTORY_SPARE_MAX_BYTES: usize = 64 * 1024 * 1024;

fn reserve_large_directory<T>(rows: &mut KVVec<T>, required: usize, limit: usize) -> Result {
    if rows.capacity() < required {
        // A large empty staging table can be replaced directly. Geometric
        // growth could otherwise exceed the combined directory cache cap.
        let padded = required.saturating_add(1024).min(limit);
        *rows = if padded > required {
            KVVec::with_capacity(padded, GFP_NOWAIT)
                .or_else(|_| KVVec::with_capacity(required, GFP_KERNEL))?
        } else {
            KVVec::with_capacity(required, GFP_KERNEL)?
        };
    }
    Ok(())
}

struct IndexedMount {
    verified: bool,
    checkpoint: IndexedCheckpoint,
    attribute_root: Option<u64>,
    enforce_acl: bool,
    attribute_allocations: KVVec<AttributeAllocation>,
    attribute_owners: KVVec<AttributeOwner>,
    attribute_pages: KVVec<PagedClaim>,
    inodes: KVVec<MountedInode>,
    inode_height: u8,
    inode_branches: InodeBranches,
    entries: DirectoryRows,
    directory_sections: KVVec<DirectorySection>,
    spare_directory_sections: KVVec<DirectorySection>,
    directory_branches: NamespaceBranches,
    inode_pages: KVVec<PagedClaim>,
    directory_pages: KVVec<PagedClaim>,
    spare_inode_pages: KVVec<PagedClaim>,
    spare_directory_pages: KVVec<PagedClaim>,
    names: KVVec<u8>,
    space: PagedSpace,
    totals: Option<(u64, u64)>,
    orphans: IndexedOrphans,
    orphan_numbers: KVVec<u64>,
    recompressible_offsets: Option<KVVec<u64>>,
    roots: u32,
    allocator: Option<(PagedClaims, PagedGaps)>,
    current_gaps: Option<PagedGaps>,
    spare_gaps: (PagedGaps, PagedGaps),
    claim_cache: KVVec<PagedClaim>,
    namespace_scratch: KVVec<PagedClaim>,
    claim_segments: ClaimSegments,
    spare_inodes: SpareInodes,
    next_spare_matches: KVVec<core::ops::Range<usize>>,
    spare_directory: SpareDirectory,
    encoder: super::zstd::Encoder,
    encode_output: Option<Buffer>,
    write_scratch: Option<Buffer>,
    checkpoint_slot: Option<Buffer>,
    attribute_staging: Option<Buffer>,
}

impl IndexedMount {
    fn take_checkpoint_slot(&mut self) -> Result<Buffer> {
        self.checkpoint_slot.take().map_or_else(|| Buffer::new(PAGE), Ok)
    }

    fn free_offsets(&self) -> Result<impl Iterator<Item = u64> + Send + '_> {
        let (_, gaps) = self.allocator.as_ref().ok_or(EROFS)?;
        Ok(gaps.iter().cloned().flat_map(extent_wire::page_offsets))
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
        inode_index_in(&self.inodes, number)
    }

    fn inode(&self, number: u64) -> Result<InodeRecord> {
        Ok(self.inodes[self.inode_index(number)?].record)
    }

    fn directory_names(&self, entry: &Name) -> &[u8] {
        if self.directory_sections.is_empty() { &self.names }
        else { &self.directory_sections[entry.section as usize].names }
    }

    fn label(&self, entry: &Name) -> &[u8] {
        &self.directory_names(entry)[entry.start..entry.start + usize::from(entry.len)]
    }

    fn directory_name_bytes(&self) -> usize {
        if self.directory_sections.is_empty() { self.names.len() }
        else { self.directory_sections.iter().map(|section| section.names.len()).sum() }
    }

    fn directory_range(&self, range: core::ops::Range<usize>) -> impl Iterator<Item = &Name> {
        range.map(|slot| self.directory_row(slot).expect("verified directory position"))
    }

    fn directory_rows(&self) -> impl Iterator<Item = &Name> {
        self.entries.iter().chain(self.directory_sections.iter().flat_map(|section| section.rows.iter()))
    }

    fn directory_len(&self) -> usize {
        self.directory_sections.last().map_or(self.entries.len(), |last| last.first + last.rows.len())
    }

    fn directory_section(&self, slot: usize) -> Option<usize> {
        self.directory_sections.partition_point(|section| section.first <= slot).checked_sub(1)
    }

    fn directory_row(&self, slot: usize) -> Option<&Name> {
        if let Some(section) = self.directory_section(slot) {
            let section = &self.directory_sections[section];
            return section.rows.get(slot - section.first);
        }
        self.entries.get(slot)
    }

    fn directory_leaf_rows(&self, slot: usize, count: usize) -> &[Name] {
        if let Some(section) = self.directory_section(slot) {
            let section = &self.directory_sections[section];
            let slot = slot - section.first;
            return &section.rows[slot..slot + count];
        }
        &self.entries[slot..slot + count]
    }

    fn directory_partition(&self, mut before: impl FnMut(&Name) -> bool) -> usize {
        if self.directory_sections.is_empty() {
            return self.entries.partition_point(before);
        }
        let after = self.directory_sections.partition_point(|section| {
            before(section.rows.last().expect("nonempty directory section"))
        });
        self.directory_sections.get(after).map_or_else(|| self.directory_len(), |section| {
            section.first + section.rows.partition_point(before)
        })
    }

    fn segment_directory(&mut self) -> Result {
        const SECTION_ROWS: usize = 4096;
        if !self.directory_sections.is_empty() || self.entries.len() < 131_072 {
            return Ok(());
        }
        let mut sections = KVVec::new();
        let mut spares = core::mem::take(&mut self.spare_directory_sections).into_iter();
        let mut first = 0;
        while first < self.entries.len() {
            let mut end = (first + SECTION_ROWS).min(self.entries.len());
            if end < self.entries.len() && self.entries[end - 1].leaf == self.entries[end].leaf {
                end += usize::from(self.entries[end].leaf_remaining);
            }
            let source = &self.entries[first..end];
            let name_start = source[0].start;
            let last = source.last().ok_or(euclean())?;
            let name_end = last.start + usize::from(last.len);
            let (mut rows, mut names) = spares.next().map_or_else(
                || (DirectoryRows::default(), KVVec::new()),
                |section| (section.rows, section.names),
            );
            rows.truncate(0);
            names.truncate(0);
            names.reserve(name_end - name_start + 4096, GFP_KERNEL)?;
            names.extend_from_slice(&self.names[name_start..name_end], GFP_KERNEL)?;
            rows.reserve(source.len() + 128, GFP_KERNEL)?;
            rows.storage.extend_from_slice(source, GFP_KERNEL)?;
            let section = u32::try_from(sections.len()).map_err(|_| EOVERFLOW)?;
            for row in rows.iter_mut() {
                row.start -= name_start;
                row.section = section;
            }
            sections.push(DirectorySection { first, rows, names }, GFP_KERNEL)?;
            first = end;
        }
        self.directory_sections = sections;
        self.entries = DirectoryRows::default();
        self.names = KVVec::new();
        self.spare_directory.matches.truncate(0);
        Ok(())
    }

    fn inode_index_from_hint(&self, number: u64, hint: u32) -> Result<usize> {
        let index = hint as usize;
        if self.inodes.get(index).is_some_and(|inode| inode.record.number == number) {
            return Ok(index);
        }
        self.inode_index(number)
    }

    fn account_directory_link(&mut self, parent: usize, target: usize) -> Result {
        if !directory(self.inodes[parent].record) {
            return Err(euclean());
        }
        self.account_link_to_child(parent, target)
    }

    // The caller has checked that the parent slot belongs to a directory.
    fn account_link_to_child(&mut self, parent: usize, target: usize) -> Result {
        if directory(self.inodes[target].record) {
            if self.inodes[target].parent.replace(MountedInode::encode_parent(parent)?).is_some() {
                return Err(euclean());
            }
            self.inodes[parent].links = self.inodes[parent].links.checked_add(1).ok_or(euclean())?;
        } else {
            self.inodes[target].links = self.inodes[target].links.checked_add(1).ok_or(euclean())?;
        }
        Ok(())
    }

    fn add_entry(&mut self, leaf: u64, leaf_remaining: u8, entry: DirectoryRecord<'_>, resolve: bool, cursor: &mut DirectoryCursor) -> Result {
        let (parent, target) = if resolve {
            let parent = self.inode_index(entry.parent)?;
            let target = self.inode_index(entry.inode)?;
            self.account_directory_link(parent, target)?;
            (u32::try_from(parent).map_err(|_| euclean())?, u32::try_from(target).map_err(|_| euclean())?)
        } else {
            (0, 0)
        };
        let start = cursor.bytes;
        self.write_directory_names(entry.name, cursor)?;
        let row = Name {
            leaf, parent: entry.parent, inode: entry.inode, start,
            parent_slot: parent, inode_slot: target,
            len: u8::try_from(entry.name.len()).map_err(|_| euclean())?,
            leaf_remaining,
            section: 0,
        };
        if let Some(slot) = self.entries.get_mut(cursor.rows) {
            *slot = row;
        } else {
            self.entries.push(row, GFP_KERNEL)?;
        }
        cursor.rows += 1;
        Ok(())
    }

    fn resolve_directory_links(&mut self) -> Result {
        let mut last_parent = None;
        for index in 0..self.entries.len() {
            let row = &self.entries[index];
            let parent = match last_parent {
                Some((number, slot)) if number == row.parent => slot,
                _ => {
                    let slot = self.inode_index_from_hint(row.parent, row.parent_slot)?;
                    if !directory(self.inodes[slot].record) {
                        return Err(euclean());
                    }
                    last_parent = Some((row.parent, slot));
                    slot
                }
            };
            let target = self.inode_index_from_hint(row.inode, row.inode_slot)?;
            let hints_match = row.parent_slot as usize == parent && row.inode_slot as usize == target;
            self.account_link_to_child(parent, target)?;
            if !hints_match {
                let row = &mut self.entries[index];
                row.parent_slot = u32::try_from(parent).map_err(|_| euclean())?;
                row.inode_slot = u32::try_from(target).map_err(|_| euclean())?;
            }
        }
        Ok(())
    }

    /// Carry verified links across ordinary file edits when inode slots stay stable.
    fn reuse_edited_directory_links(
        &mut self,
        prior: &Self,
        inode_runs: &[CarriedInodes],
        directory_runs: &[CarriedInodes],
    ) -> Result<bool> {
        let common = self.inodes.len().min(prior.inodes.len());
        let retired = match &prior.inodes[common..] {
            [] => None,
            [inode] if directory(inode.record) && inode.links == 2
                && inode.rooted() && !prior.has_directory_entries(inode.record.number) => Some(inode),
            _ => return Ok(false),
        };
        let mut cursor = 0;
        for run in inode_runs {
            if run.start != run.prior.start
                || !same_inode_slots(&self.inodes[cursor..run.start], &prior.inodes[cursor..run.start])
            {
                return Ok(false);
            }
            cursor = run.prior.end;
        }
        if !same_inode_slots(&self.inodes[cursor..common], &prior.inodes[cursor..common]) {
            return Ok(false);
        }

        let mut removed = KVVec::new();
        let mut added = KVVec::new();
        let mut new_directory = None;
        let mut removed_directory_parent = None;
        let end = CarriedInodes {
            prior: prior.directory_len()..prior.directory_len(),
            start: self.entries.len(),
        };
        let (mut old_cursor, mut new_cursor) = (0, 0);
        for run in directory_runs.iter().chain(core::iter::once(&end)) {
            let mut old = prior.directory_range(old_cursor..run.prior.start).peekable();
            let mut new = self.entries[new_cursor..run.start].iter().peekable();
            while old.peek().is_some() || new.peek().is_some() {
                let order = match (old.peek(), new.peek()) {
                    (Some(a), Some(b)) => prior.directory_record(a).key().cmp(&self.directory_record(b).key()),
                    (Some(_), None) => core::cmp::Ordering::Less,
                    _ => core::cmp::Ordering::Greater,
                };
                let before = (order != core::cmp::Ordering::Greater).then(|| old.next()).flatten();
                let after = (order != core::cmp::Ordering::Less).then(|| new.next()).flatten();
                if before.zip(after).is_some_and(|(a, b)| a.inode == b.inode) {
                    continue;
                }
                for (is_add, entry, links) in [(false, before, &mut removed), (true, after, &mut added)] {
                    let Some(entry) = entry else { continue };
                    let parent = self.inode_index_from_hint(entry.parent, entry.parent_slot)?;
                    if !directory(self.inodes[parent].record) {
                        return Err(euclean());
                    }
                    if !is_add && retired.is_some_and(|inode| inode.record.number == entry.inode) {
                        if parent >= common || retired.and_then(MountedInode::parent_slot) != Some(parent)
                            || removed_directory_parent.replace(parent).is_some()
                        {
                            return Ok(false);
                        }
                        continue;
                    }
                    let index = self.inode_index_from_hint(entry.inode, entry.inode_slot)?;
                    if directory(self.inodes[index].record) {
                        // A fresh empty directory may attach only to an existing
                        // rooted parent. Other directory edge edits need the
                        // full ancestry and link scan.
                        if !is_add || index < common || parent >= common
                            || !prior.inodes[parent].rooted() || self.has_directory_entries(entry.inode)
                            || new_directory.replace((parent, index)).is_some()
                        {
                            return Ok(false);
                        }
                    } else {
                        links.push(index, GFP_KERNEL)?;
                    }
                }
            }
            old_cursor = run.prior.end;
            new_cursor = run.start + run.prior.len();
        }
        if retired.is_some() != removed_directory_parent.is_some() {
            return Ok(false);
        }
        let mut cursor = 0;
        for end in inode_runs.iter().map(|run| (run.start, run.prior.end))
            .chain(core::iter::once((common, common)))
        {
            for (next, old) in self.inodes[cursor..end.0].iter_mut().zip(&prior.inodes[cursor..end.0]) {
                next.links = old.links;
                next.set_rooted(old.rooted());
                next.parent = old.parent;
            }
            cursor = end.1;
        }
        for &index in &removed {
            let inode = &mut self.inodes[index];
            inode.links = inode.links.checked_sub(1).ok_or(euclean())?;
        }
        for &index in &added {
            let inode = &mut self.inodes[index];
            inode.links = inode.links.checked_add(1).ok_or(euclean())?;
        }
        if let Some(parent) = removed_directory_parent {
            self.inodes[parent].links = self.inodes[parent].links.checked_sub(1).ok_or(euclean())?;
            removed.push(parent, GFP_KERNEL)?;
        }
        if let Some((parent, index)) = new_directory {
            self.account_link_to_child(parent, index)?;
            self.inodes[index].set_rooted(true);
            added.push(parent, GFP_KERNEL)?;
            added.push(index, GFP_KERNEL)?;
        }
        removed.extend_from_slice(&added, GFP_KERNEL)?;
        // Changed directory edges can affect inodes in otherwise reused leaves.
        // Changed inode records and newly appended inodes also need checking.
        let mut cursor = 0;
        for (start, end) in inode_runs.iter().map(|run| (run.start, run.prior.end))
            .chain(core::iter::once((self.inodes.len(), self.inodes.len())))
        {
            for index in cursor..start {
                removed.push(index, GFP_KERNEL)?;
            }
            cursor = end;
        }
        // Stable slots and verified inode runs preserve the other links and
        // directory ancestry. Rebuild the orphan list from prior orphans and
        // any inode that the transaction could have orphaned.
        for &number in &prior.orphan_numbers {
            removed.push(self.inode_index(number)?, GFP_KERNEL)?;
        }
        removed.sort_unstable();
        let mut last = None;
        for &index in &removed {
            if last == Some(index) {
                continue;
            }
            last = Some(index);
            let inode = &self.inodes[index];
            if inode.record.links != inode.links || (directory(inode.record) && !inode.rooted()) {
                return Err(euclean());
            }
            if inode.links == 0 {
                self.orphan_numbers.push(inode.record.number, GFP_KERNEL)?;
                self.orphans.inodes += 1;
                self.orphans.allocated_bytes = self.orphans.allocated_bytes
                    .checked_add(inode.record.allocated).ok_or(euclean())?;
            }
        }
        // The carried rows began with identical records and accounting.
        // Exclude every slot touched by link validation before reuse.
        if prior.inodes.len() >= 131_072 {
            for run in inode_runs {
                let (mut start, end) = (run.start, run.start + run.prior.len());
                let first = removed.partition_point(|&slot| slot < start);
                for &slot in removed[first..].iter().take_while(|&&slot| slot < end) {
                    if start < slot {
                        self.next_spare_matches.push(start..slot, GFP_KERNEL)?;
                    }
                    start = slot + 1;
                }
                if start < end {
                    self.next_spare_matches.push(start..end, GFP_KERNEL)?;
                }
            }
        }
        Ok(true)
    }

    fn write_directory_names(&mut self, bytes: &[u8], cursor: &mut DirectoryCursor) -> Result {
        let overwrite = bytes.len().min(self.names.len().saturating_sub(cursor.bytes));
        if overwrite != 0 {
            self.names[cursor.bytes..cursor.bytes + overwrite].copy_from_slice(&bytes[..overwrite]);
        }
        self.names.extend_from_slice(&bytes[overwrite..], GFP_KERNEL)?;
        cursor.bytes += bytes.len();
        Ok(())
    }

    fn add_cached_entries(&mut self, sb: *mut c_void, prior: &Self, rows: &[Name], resolve: bool, cursor: &mut DirectoryCursor) -> Result {
        let (first, last) = (rows.first().ok_or(euclean())?, rows.last().ok_or(euclean())?);
        let end = last.start.checked_add(usize::from(last.len)).ok_or(euclean())?;
        let bytes = prior.directory_names(first).get(first.start..end).ok_or(euclean())?;
        let base = cursor.bytes;
        self.write_directory_names(bytes, cursor)?;
        if !resolve {
            let extending = cursor.rows == self.entries.len();
            let slots = if extending {
                self.entries.reserve(rows.len(), GFP_KERNEL)?;
                &mut self.entries.storage.spare_capacity_mut()[..rows.len()]
            } else {
                let end = cursor.rows.checked_add(rows.len()).ok_or(EOVERFLOW)?;
                if end > self.entries.len() {
                    self.entries.resize(end, *first, GFP_KERNEL)?;
                }
                let initialized = &mut self.entries[cursor.rows..end];
                // SAFETY: The mutable view covers only initialized Copy rows
                // with the same size and alignment.
                unsafe {
                    slice::from_raw_parts_mut(
                        initialized.as_mut_ptr().cast::<core::mem::MaybeUninit<Name>>(),
                        initialized.len(),
                    )
                }
            };
            // Rebase into the copied byte range even when the new base is lower.
            let shift = base.wrapping_sub(first.start);
            let fill = |slots: &mut [core::mem::MaybeUninit<Name>], rows: &[Name]| {
                for (slot, row) in slots.iter_mut().zip(rows.iter().copied()) {
                    slot.write(Name { start: row.start.wrapping_add(shift), section: 0, ..row });
                }
                Ok(())
            };
            const PARALLEL_DIRECTORY_RUN: usize = 131_072;
            // SAFETY: The capability query only reads the kernel CPU mask.
            if rows.len() >= PARALLEL_DIRECTORY_RUN && unsafe { cfs_indexed_can_split_scan() } {
                let middle = rows.len() / 2;
                let (left, right) = slots.split_at_mut(middle);
                let (first, second) = rows.split_at(middle);
                indexed_parallel(sb, false, || fill(left, first), || fill(right, second))?;
            } else {
                fill(slots, rows)?;
            }
            if extending {
                // SAFETY: Every slot in the reserved run has been initialized.
                unsafe { self.entries.storage.inc_len(rows.len()) };
            }
            cursor.rows += rows.len();
            return Ok(());
        }
        let mut parent_slot = None;
        for row in rows {
            // Inode insertion or removal may shift a row's old slot. Check
            // identity and fall back to the ordered lookup on a mismatch.
            let parent = match parent_slot {
                Some((number, slot)) if number == row.parent => slot,
                _ => {
                    let slot = self.inode_index_from_hint(row.parent, row.parent_slot)?;
                    parent_slot = Some((row.parent, slot));
                    slot
                }
            };
            let target = self.inode_index_from_hint(row.inode, row.inode_slot)?;
            self.account_directory_link(parent, target)?;
            self.entries.push(Name {
                start: base + (row.start - first.start),
                section: 0,
                parent_slot: u32::try_from(parent).map_err(|_| euclean())?,
                inode_slot: u32::try_from(target).map_err(|_| euclean())?,
                ..*row
            }, GFP_KERNEL)?;
        }
        cursor.rows += rows.len();
        Ok(())
    }

    fn add_cached_directory_range(
        &mut self, sb: *mut c_void, prior: &Self, mut rows: core::ops::Range<usize>,
        resolve: bool, cursor: &mut DirectoryCursor,
    ) -> Result {
        while !rows.is_empty() {
            let end = prior.directory_section(rows.start).map_or(rows.end, |index| {
                let section = &prior.directory_sections[index];
                rows.end.min(section.first + section.rows.len())
            });
            let slice = prior.directory_leaf_rows(rows.start, end - rows.start);
            self.add_cached_entries(sb, prior, slice, resolve, cursor)?;
            rows.start = end;
        }
        Ok(())
    }

    fn flush_cached_directory(
        &mut self,
        sb: *mut c_void,
        prior: &Self,
        mut rows: core::ops::Range<usize>,
        cursor: &mut DirectoryCursor,
        matches: &[CarriedInodes],
    ) -> Result {
        if !prior.directory_sections.is_empty() {
            return self.add_cached_directory_range(sb, prior, rows, false, cursor);
        }
        let first = matches.partition_point(|run| run.start + run.prior.len() <= rows.start);
        for run in matches[first..].iter().take_while(|run| run.start < rows.end) {
            let start = rows.start.max(run.start);
            let end = rows.end.min(run.start + run.prior.len());
            let old = run.prior.start + (start - run.start);
            let next = cursor.rows + (start - rows.start);
            let next_bytes = cursor.bytes + (prior.entries[start].start - prior.entries[rows.start].start);
            // Compose the two verified walks. The old backing rows can
            // stay in place only if both row positions and byte offsets match.
            if old != next || self.entries[old].start != next_bytes {
                continue;
            }
            if start > rows.start {
                self.add_cached_entries(sb, prior, &prior.entries[rows.start..start], false, cursor)?;
            }
            cursor.rows += end - start;
            let last = &self.entries[cursor.rows - 1];
            cursor.bytes = last.start + usize::from(last.len);
            rows.start = end;
        }
        if !rows.is_empty() {
            self.add_cached_entries(sb, prior, &prior.entries[rows], false, cursor)?;
        }
        Ok(())
    }

    fn reuse_directory_links(&mut self, prior: &Self) -> Result {
        if self.carry_unchanged_directory_links(prior)? {
            return Ok(());
        }
        // The ordered pass may have filled some accounting before it found
        // an incompatible inode. Start the directory walk from clean counts.
        for inode in &mut self.inodes {
            reset_inode_links(inode);
        }
        for entry in prior.directory_rows() {
            let parent = self.inode_index_from_hint(entry.parent, entry.parent_slot)?;
            let target = self.inode_index_from_hint(entry.inode, entry.inode_slot)?;
            self.account_directory_link(parent, target)?;
        }
        Ok(())
    }

    fn carry_unchanged_directory_links(&mut self, prior: &Self) -> Result<bool> {
        // An unchanged directory root can retain its accounting when all
        // named inode identities and types survive. Validate and copy in
        // one pass, including when an unlinked inode shifts later slots.
        let mut old = &prior.inodes[..];
        for index in 0..self.inodes.len() {
            let record = self.inodes[index].record;
            while let Some((skipped, rest)) = old.split_first().filter(|(row, _)| {
                row.record.number < record.number
            }) {
                if skipped.links != 0 {
                    return Ok(false);
                }
                old = rest;
            }
            let Some((matched, rest)) = old.split_first().filter(|(row, _)| {
                row.record.number == record.number
            }) else { continue };
            if matched.record.mode & 0o170000 != record.mode & 0o170000 {
                return Ok(false);
            }
            old = rest;
            let parent = if let Some(slot) = matched.parent_slot() {
                let identity = prior.inodes[slot].record.number;
                let Ok(next_slot) = self.inode_index_from_hint(identity, u32::try_from(slot).map_err(|_| euclean())?) else {
                    return Ok(false);
                };
                Some(MountedInode::encode_parent(next_slot)?)
            } else {
                None
            };
            let next = &mut self.inodes[index];
            next.parent = parent;
            next.links = matched.links;
            next.set_rooted(matched.rooted());
        }
        Ok(old.iter().all(|inode| inode.links == 0))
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
            if !directory(inode.record) || inode.rooted() {
                continue;
            }
            let mut ancestor = index;
            for _ in 0..self.inodes.len() {
                if self.inodes[ancestor].rooted() {
                    break;
                }
                ancestor = self.inodes[ancestor].parent_slot().ok_or(euclean())?;
            }
            if !self.inodes[ancestor].rooted() {
                return Err(euclean());
            }
            let mut ancestor = index;
            while !self.inodes[ancestor].rooted() {
                self.inodes[ancestor].set_rooted(true);
                ancestor = self.inodes[ancestor].parent_slot().ok_or(euclean())?;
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
        let geometry = checkpoint.geometry()?;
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
            let geometry = checkpoint.geometry()?;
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
                        encoded: extent.compressed() || extent.alignment() < PAGE as u64,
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
    payload: Option<PagedClaim>,
}

// SAFETY: The caller pins the device and exclusively owns the spare map.
unsafe fn reserve_claim_map(
    sb: *mut c_void,
    cache: Option<&mut KVVec<PagedClaim>>,
    capacity: usize,
) -> Result<KVVec<PagedClaim>> {
    let started = super::monotonic::now_ns();
    let result = if let Some(cache) = cache {
        if cache.capacity() >= capacity {
            // SAFETY: The caller pins the superblock for accounting.
            unsafe { super::cfs_account_indexed_claim_reuse(sb) };
            Ok(core::mem::take(cache))
        } else {
            // A successor can gain a few claims even when the older spare
            // buffer could hold the current map. Leave room for that growth.
            // SAFETY: The module's cache budget is immutable.
            let limit = unsafe { cfs_indexed_claim_cache_bytes() } / size_of::<PagedClaim>();
            let padded = capacity.saturating_add((capacity / 64).clamp(64, 4096)).min(limit);
            if padded > capacity {
                KVVec::with_capacity(padded, GFP_NOWAIT)
                    .or_else(|_| KVVec::with_capacity(capacity, GFP_KERNEL))
            } else {
                KVVec::with_capacity(capacity, GFP_KERNEL)
            }
        }
    } else {
        KVVec::with_capacity(capacity, GFP_KERNEL)
    };
    // SAFETY: The caller pins the superblock for accounting.
    unsafe { super::cfs_account_indexed_claims(sb, started, true) };
    Ok(result?)
}

#[derive(Default)]
struct ClaimDelta {
    added: KVVec<PagedClaim>,
    shared_offsets: KVVec<u64>,
    retired: PagedGaps,
    retained_payload_bytes: u64,
    retained_metadata_bytes: u64,
}

struct ClaimSegment {
    number: u64,
    rows: KVVec<PagedClaim>,
}

struct ClaimSegments(KVVec<ClaimSegment>, u32);

impl ClaimSegments {
    fn new(packed: bool) -> Self {
        // Limit each segment to 1,024 minimum-sized allocations.
        Self(KVVec::new(), if packed { 19 } else { 22 })
    }

    fn runs<'a>(&'a self, mut base: &'a [PagedClaim], mut emit: impl FnMut(&'a [PagedClaim]) -> Result) -> Result {
        for segment in &self.0 {
            let first = base.partition_point(|row| row.offset >> self.1 < segment.number);
            let end = base.partition_point(|row| row.offset >> self.1 <= segment.number);
            emit(&base[..first])?;
            emit(&segment.rows)?;
            base = &base[end..];
        }
        emit(base)
    }

    fn len(&self, base: &[PagedClaim]) -> usize {
        let mut len = 0;
        self.runs(base, |run| {
            len += run.len();
            Ok(())
        }).expect("claim length counting cannot fail");
        len
    }

    fn rows<'a>(&'a self, base: &'a [PagedClaim], number: u64) -> &'a [PagedClaim] {
        if let Ok(index) = self.0.binary_search_by_key(&number, |segment| segment.number) {
            return &self.0[index].rows;
        }
        let start = base.partition_point(|claim| claim.offset >> self.1 < number);
        let end = base.partition_point(|claim| claim.offset >> self.1 <= number);
        &base[start..end]
    }

    fn lookup<'a>(&'a self, base: &'a [PagedClaim], offset: u64) -> Option<&'a PagedClaim> {
        let rows = if self.0.is_empty() {
            base
        } else {
            self.rows(base, offset >> self.1)
        };
        rows.binary_search_by_key(&offset, |row| row.offset).ok().map(|i| &rows[i])
    }

    fn stage(&self, base: &[PagedClaim], delta: &ClaimDelta) -> Result<KVVec<ClaimSegment>> {
        let mut retired_segments = delta.retired.iter()
            .map(|range| range.start >> self.1).peekable();
        let mut added_segments = delta.added.iter()
            .map(|claim| claim.offset >> self.1).peekable();
        let mut staged = KVVec::new();
        while let Some(number) = match (retired_segments.peek(), added_segments.peek()) {
            (Some(retired), Some(added)) if retired <= added => retired_segments.next(),
            (_, Some(_)) => added_segments.next(),
            (_, None) => retired_segments.next(),
        } {
            while retired_segments.next_if_eq(&number).is_some() {}
            while added_segments.next_if_eq(&number).is_some() {}
            let previous = self.rows(base, number);
            let start = delta.added.partition_point(|row| row.offset >> self.1 < number);
            let end = delta.added.partition_point(|row| row.offset >> self.1 <= number);
            let added = &delta.added[start..end];
            let retired = &delta.retired[delta.retired.partition_point(|range| range.start >> self.1 < number)..];
            let shared = &delta.shared_offsets[delta.shared_offsets.partition_point(|offset| offset >> self.1 < number)..];
            let mut retired = retired.iter().map(|range| range.start).peekable();
            let mut shared = shared.iter().copied().peekable();
            let mut pending = added.iter().peekable();
            let mut rows = KVVec::with_capacity(previous.len() + added.len(), GFP_KERNEL)?;
            let mut previous = previous;
            while let Some(offset) = match (retired.peek(), shared.peek()) {
                (Some(a), Some(b)) if a <= b => retired.next(),
                (_, Some(_)) => shared.next(),
                (_, None) => retired.next(),
            }.filter(|offset| offset >> self.1 == number) {
                let split = previous.partition_point(|row| row.offset < offset);
                let (unchanged, tail) = previous.split_at(split);
                emit_claim_run(unchanged, &mut pending, &mut |run| {
                    rows.extend_from_slice(run, GFP_KERNEL)?;
                    Ok(())
                })?;
                let (removed, rest) = tail.split_first().ok_or(euclean())?;
                if removed.offset != offset {
                    return Err(euclean());
                }
                previous = rest;
            }
            emit_claim_run(previous, &mut pending, &mut |run| {
                rows.extend_from_slice(run, GFP_KERNEL)?;
                Ok(())
            })?;
            for row in pending {
                rows.push(*row, GFP_KERNEL)?;
            }
            staged.push(ClaimSegment { number, rows }, GFP_KERNEL)?;
        }
        Ok(staged)
    }

    fn publish(&mut self, staged: KVVec<ClaimSegment>) {
        for segment in staged {
            match self.0.binary_search_by_key(&segment.number, |old| old.number) {
                Ok(index) => self.0[index] = segment,
                Err(index) => {
                    self.0.push(segment, GFP_KERNEL).expect("reserved claim segment slot");
                    self.0[index..].rotate_right(1);
                }
            }
        }
    }
}

impl IndexedMount {
    fn flatten_claim_segments(&mut self, sb: *mut c_void) -> Result {
        if self.claim_segments.0.is_empty() {
            return Ok(());
        }
        let (claims, _) = self.allocator.as_mut().ok_or(EROFS)?;
        let length = self.claim_segments.len(&claims.sorted);
        // SAFETY: This transaction pins the device and owns the spare map.
        let mut sorted = unsafe { reserve_claim_map(sb, Some(&mut self.claim_cache), length) }?;
        self.claim_segments.runs(&claims.sorted, |run| {
            sorted.extend_from_slice(run, GFP_KERNEL)?;
            Ok(())
        })?;
        recycle_claim_map(&mut self.claim_cache, core::mem::replace(&mut claims.sorted, sorted));
        self.claim_segments.0.truncate(0);
        Ok(())
    }
}

fn merge_verified_claims(
    edits: &[IndexedExtentEdit],
    previous: &PagedClaims,
    previous_inode_pages: &[PagedClaim],
    previous_directory_pages: &[PagedClaim],
    namespace: &[PagedClaim],
    delta: Option<&mut ClaimDelta>,
    segments: Option<&ClaimSegments>,
    delta_only: bool,
    mut record: impl FnMut(&[PagedClaim]) -> Result,
) -> Result {
    let prior = &previous.sorted[..];
    let lookup = |offset| {
        if let Some(segments) = segments {
            segments.lookup(prior, offset)
        } else {
            prior.binary_search_by_key(&offset, |claim| claim.offset).ok().map(|i| &prior[i])
        }
    };
    const ADDED: usize = extent_wire::MAX_UPDATE_PAGES + 1;
    const REMOVED: usize = extent_wire::MAX_LEVEL as usize + 2;
    if edits.len() > MAX_INDEXED_REMOVAL_CHUNKS
        || (edits.len() > MAX_INDEXED_WRITE_BATCH_CHUNKS
            && edits.iter().any(|edit| {
                !edit.reservation.payload_range().is_empty()
                    || edit.payload.is_some_and(|payload| {
                        edit.replaced.is_none_or(|old| !payload.same_allocation(&old))
                    })
            }))
    {
        return Err(euclean());
    }
    let mut single_added = [PagedClaim::node(0); ADDED];
    let mut single_removed = [0; REMOVED];
    let mut batch_added = KVVec::new();
    let mut batch_removed = KVVec::new();
    let (added, removed) = if edits.len() <= 1 {
        (&mut single_added[..], &mut single_removed[..])
    } else {
        let max_added = edits.iter().map(|edit| {
            edit.reservation.metadata().len() + usize::from(edit.payload.is_some())
        }).sum();
        let max_removed = edits.iter().map(|edit| {
            edit.obsolete_count + usize::from(edit.replaced.is_some())
        }).sum();
        batch_added.resize(max_added, PagedClaim::node(0), GFP_KERNEL)?;
        batch_removed.resize(max_removed, 0, GFP_KERNEL)?;
        (&mut batch_added[..], &mut batch_removed[..])
    };
    let (mut added_count, mut removed_count) = (0, 0);
    // Keep the live prefixes ordered by disk offset so a later edit can
    // find and cancel a private claim without rescanning earlier edits.
    for edit in edits {
        let obsolete = edit.obsolete[..edit.obsolete_count]
            .iter()
            .copied()
            .map(PagedClaim::node)
            .chain(edit.replaced);
        for expected in obsolete {
            // A later edit can obsolete a node emitted by an earlier draft.
            // Match its complete claim before cancelling the private allocation.
            if let Ok(index) = added[..added_count].binary_search_by_key(&expected.offset, |claim| claim.offset) {
                if added[index] != expected {
                    return Err(euclean());
                }
                added.copy_within(index + 1..added_count, index);
                added_count -= 1;
            } else {
                if lookup(expected.offset) != Some(&expected) {
                    return Err(euclean());
                }
                let index = removed[..removed_count].binary_search(&expected.offset)
                    .err().ok_or(euclean())?;
                removed.copy_within(index..removed_count, index + 1);
                removed[index] = expected.offset;
                removed_count += 1;
            }
        }
        let emitted = edit.reservation.metadata().iter().copied()
            .map(PagedClaim::node)
            .chain(edit.payload);
        for claim in emitted {
            let index = added[..added_count].binary_search_by_key(&claim.offset, |prior| prior.offset)
                .err().ok_or(euclean())?;
            added.copy_within(index..added_count, index + 1);
            added[index] = claim;
            added_count += 1;
        }
    }
    let added = &mut added[..added_count];
    let removed = &mut removed[..removed_count];
    let old_namespace = merge_indexed_claims(previous_inode_pages.iter(), previous_directory_pages.iter());
    let mut new_namespace = namespace.iter().peekable();
    let mut new_pages = KVVec::new();
    let mut skipped = KVVec::new();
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
        if lookup(claim.offset) != Some(claim) {
            return Err(euclean());
        }
        skipped.push(claim.offset, GFP_KERNEL)?;
    }
    for claim in new_namespace {
        new_pages.push(claim, GFP_KERNEL)?;
    }
    let mut pending = merge_indexed_claims(new_pages.iter().copied(), added.iter()).peekable();
    skipped.extend_from_slice(removed, GFP_KERNEL)?;
    skipped.sort_unstable();
    if skipped.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(euclean());
    }
    if let Some(delta) = delta {
        for claim in merge_indexed_claims(new_pages.iter().copied(), added.iter()) {
            delta.added.push(*claim, GFP_KERNEL)?;
        }
        for &offset in &skipped {
            let claim = lookup(offset).ok_or(euclean())?;
            // Visibility-only edits replace a verified claim but keep the
            // allocation shared by both checkpoints.
            if delta.added.binary_search_by_key(&claim.offset, |added| added.offset)
                .is_ok_and(|index| delta.added[index].same_allocation(claim))
            {
                delta.shared_offsets.push(claim.offset, GFP_KERNEL)?;
                continue;
            }
            delta.retired.push(claim.offset..claim.end(), GFP_KERNEL)?;
            if claim.is_payload() {
                delta.retained_payload_bytes = delta.retained_payload_bytes
                    .checked_add(claim.allocated()).ok_or(euclean())?;
            } else {
                delta.retained_metadata_bytes = delta.retained_metadata_bytes
                    .checked_add(claim.allocated()).ok_or(euclean())?;
            }
        }
    }
    if delta_only {
        return Ok(());
    }
    let mut skipped = skipped.iter().copied().peekable();
    let mut emit = |mut rows: &[PagedClaim]| -> Result {
        let Some(last) = rows.last() else { return Ok(()) };
        while let Some(offset) = skipped.next_if(|offset| *offset <= last.offset) {
            let stop = rows.partition_point(|claim| claim.offset < offset);
            let (run, tail) = rows.split_at(stop);
            emit_claim_run(run, &mut pending, &mut record)?;
            let Some((removed, rest)) = tail.split_first() else { return Err(euclean()) };
            if removed.offset != offset {
                return Err(euclean());
            }
            rows = rest;
        }
        emit_claim_run(rows, &mut pending, &mut record)
    };
    if let Some(segments) = segments {
        segments.runs(prior, &mut emit)?;
    } else {
        emit(prior)?;
    }
    if skipped.next().is_some() {
        return Err(euclean());
    }
    for claim in pending {
        record(core::slice::from_ref(claim))?;
    }
    Ok(())
}

fn emit_claim_run<'a>(
    mut rows: &[PagedClaim],
    pending: &mut core::iter::Peekable<impl Iterator<Item = &'a PagedClaim>>,
    record: &mut impl FnMut(&[PagedClaim]) -> Result,
) -> Result {
    while let Some(claim) = pending.peek() {
        let split = rows.partition_point(|old| old.offset < claim.offset);
        if split == rows.len() {
            break;
        }
        record(&rows[..split])?;
        record(core::slice::from_ref(*claim))?;
        pending.next();
        rows = &rows[split..];
    }
    record(rows)
}

fn sort_namespace_claims(claims: &mut [PagedClaim]) -> Result {
    const MIN_PACKED_NAMESPACE_CLAIMS: usize = 4096;
    if claims.len() < MIN_PACKED_NAMESPACE_CLAIMS {
        sort_paged_claims(claims);
        return Ok(());
    }
    const KIND_BITS: u32 = 2;
    const BUCKETS: usize = 256;
    const BLOCK_SHIFT: u32 = PAGE.trailing_zeros();
    let Some(capacity) = claims.len().checked_mul(2).and_then(|len| len.checked_add(BUCKETS)) else {
        sort_paged_claims(claims);
        return Ok(());
    };
    let Ok(mut scratch) = KVVec::with_capacity(capacity, GFP_NOWAIT) else {
        sort_paged_claims(claims);
        return Ok(());
    };
    let mut used_bits = 0;
    for claim in claims.iter() {
        let kind = claim.node_kind();
        // An aligned metadata offset leaves room for the exact kind.
        // Keep the full-claim sort if any row cannot round-trip.
        if claim.offset & (PAGE as u64 - 1) != 0
            || !matches!(kind, 1 | 2)
            || *claim != PagedClaim::metadata(claim.offset, kind)
        {
            sort_paged_claims(claims);
            return Ok(());
        }
        let key = (claim.offset >> BLOCK_SHIFT << KIND_BITS) | u64::from(kind);
        used_bits |= key;
        scratch.push(key, GFP_KERNEL)?;
    }
    scratch.resize(capacity, 0, GFP_KERNEL)?;
    let (mut keys, workspace) = scratch.split_at_mut(claims.len());
    let (mut output, counts) = workspace.split_at_mut(claims.len());
    for shift in (0..u64::BITS - used_bits.leading_zeros()).step_by(8) {
        let bucket = |key: u64| ((key >> shift) & 255) as usize;
        counts.fill(0);
        for &key in &*keys {
            counts[bucket(key)] += 1;
        }
        let mut prefix = 0;
        for count in &mut *counts {
            prefix += core::mem::replace(count, prefix);
        }
        for &key in &*keys {
            let slot = &mut counts[bucket(key)];
            output[*slot as usize] = key;
            *slot += 1;
        }
        core::mem::swap(&mut keys, &mut output);
    }
    for (claim, &key) in claims.iter_mut().zip(&*keys) {
        *claim = PagedClaim::metadata(key >> KIND_BITS << BLOCK_SHIFT, (key & 3) as u32);
    }
    Ok(())
}

fn sort_payload_claims(sb: *mut c_void, payload: &mut [PagedClaim], packed_layout: bool) -> Result {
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
    // Preserve physical order for distinct payloads sharing a page.
    // Larger addresses use full-width pairs.
    let alignment = if packed_layout { extent_wire::PACKED_ALIGNMENT } else { PAGE as u64 };
    let packed = u32::try_from(payload.len() - 1).is_ok()
        && payload.iter().all(|claim| u32::try_from(claim.offset / alignment).is_ok());
    let compact = if packed {
        sort_claim_order(payload, |offset, index| {
            (offset / alignment) << 32 | index as u64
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
    packed_layout: bool,
) -> Result {
    sort_payload_claims(sb, payload, packed_layout)?;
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

struct VerifiedInodeEdit {
    index: usize,
    leaf: u64,
    replaced: [u64; WALK_PAGES],
    added: [u64; WALK_PAGES],
    height: usize,
}

fn inode_index_in(inodes: &[MountedInode], number: u64) -> Result<usize> {
    // Fresh imports assign inode numbers consecutively. Confirm the
    // direct slot against the actual key so holes retain ordered lookup.
    if let Some(index) = number.checked_sub(1).and_then(|key| usize::try_from(key).ok()) {
        if inodes.get(index).is_some_and(|inode| inode.record.number == number) {
            return Ok(index);
        }
    }
    inodes
        .binary_search_by_key(&number, |inode| inode.record.number)
        .map_err(|_| euclean())
}

fn inode_leaf_range_in(inodes: &[MountedInode], edited: usize) -> core::ops::Range<usize> {
    let leaf = inodes[edited].leaf();
    let first = edited - inodes[..edited].iter().rev()
        .take_while(|inode| inode.leaf() == leaf).count();
    let count = inodes[edited..].iter().take_while(|inode| inode.leaf() == leaf).count();
    first..edited + count
}

fn inode_leaf_range(mount: &IndexedMount, edited: usize) -> core::ops::Range<usize> {
    inode_leaf_range_in(&mount.inodes, edited)
}

fn local_inode_retirement(mount: &IndexedMount, index: usize) -> bool {
    const MAX_SHIFTED_INODES: usize = 1024;
    const MAX_PARENT_ROWS: usize = 4096;
    let leaf = inode_leaf_range(mount, index);
    let suffix = &mount.inodes[index + 1..];
    // Removing a singleton still needs another child to keep its parent.
    let stable_parent = mount.inode_branches.get(1).is_some_and(|branches| {
        let slot = branches.partition_point(|branch| branch.first_entry <= index);
        slot.checked_sub(1).is_some_and(|slot| branches[slot].first_entry < index)
    });
    (leaf.len() > 1 || stable_parent) && suffix.len() <= MAX_SHIFTED_INODES
        && suffix.iter().filter(|inode| directory(inode.record) && inode.links > 2)
            .try_fold(0usize, |count, inode| {
                let count = count + retirement_directory_rows(mount, inode.record.number).len();
                (count <= MAX_PARENT_ROWS).then_some(count)
            }).is_some()
}

fn retirement_directory_rows(mount: &IndexedMount, number: u64) -> impl ExactSizeIterator<Item = &Name> {
    let first = mount.directory_partition(|entry| entry.parent < number);
    let end = mount.directory_partition(|entry| entry.parent <= number);
    (first..end).map(|slot| mount.directory_row(slot).expect("verified directory position"))
}

// Directory rows carry checked inode-number hints, so shifting the inode
// rows only requires repairing authoritative parent and branch positions.
fn remove_cached_inode(
    mount: &mut IndexedMount,
    index: usize,
    parent_fixups: KVVec<(usize, core::num::NonZeroU32)>,
) {
    let unchanged = parent_fixups.iter().map(|&(child, _)| child)
        .fold(index, usize::min);
    for (child, parent) in parent_fixups {
        mount.inodes[child].parent = Some(parent);
    }
    let last = mount.inodes.len() - 1;
    if index < last || unchanged < index {
        // Earlier slots still match unless a parent fixup
        // touched them. The shifted suffix needs a new copy.
        let matches = &mut mount.spare_inodes.matches;
        let count = matches.partition_point(|range| range.start < unchanged);
        matches.truncate(count);
        if let Some(range) = matches.last_mut() {
            range.end = range.end.min(unchanged);
        }
    }
    if index < last {
        mount.inodes.copy_within(index + 1.., index);
        for level in &mut mount.inode_branches {
            let first = level.partition_point(|branch| branch.first_entry <= index);
            for branch in &mut level[first..] {
                branch.first_entry -= 1;
            }
        }
    }
    mount.inodes.truncate(last);
}

fn retirement_parent_fixups(
    mount: &IndexedMount,
    retired: usize,
) -> Result<KVVec<(usize, core::num::NonZeroU32)>> {
    let mut fixups = KVVec::new();
    for (index, inode) in mount.inodes.iter().enumerate().skip(retired + 1) {
        if !directory(inode.record) || inode.links == 2 {
            continue;
        }
        let parent = MountedInode::encode_parent(index - 1)?;
        let start = fixups.len();
        for row in retirement_directory_rows(mount, inode.record.number) {
            let child = mount.inode_index_from_hint(row.inode, row.inode_slot)?;
            if directory(mount.inodes[child].record) {
                if mount.inodes[child].parent_slot() != Some(index) {
                    return Err(euclean());
                }
                fixups.push((child, parent), GFP_KERNEL)?;
            }
        }
        if fixups.len() - start != inode.links.checked_sub(2).ok_or(euclean())? as usize {
            return Err(euclean());
        }
    }
    Ok(fixups)
}

fn local_inode_append(mount: &IndexedMount, last: usize) -> bool {
    if inode_leaf_range(mount, last).len() < inode_page::MAX_RECORDS {
        return true;
    }
    let Some(parent) = mount.inode_branches.get(1).and_then(|level| level.last()) else {
        return false;
    };
    let leaves = &mount.inode_branches[0];
    let first = leaves.partition_point(|leaf| leaf.first_entry < parent.first_entry);
    (1..namespace_tree::MAX_INODE_CHILDREN).contains(&(leaves.len() - first))
}

fn verify_inode_leaf_edit(
    inodes: &[MountedInode],
    edited: usize,
    expected: InodeRecord,
    leaf: &InodeLeaf<'_>,
) -> Result {
    let siblings = &inodes[inode_leaf_range_in(inodes, edited)];
    if leaf.records().len() != siblings.len()
        || leaf.records().zip(siblings).any(|(record, cached)| {
            let wanted = if cached.record.number == expected.number { expected } else { cached.record };
            record != wanted || leaf.fits_timestamps() != cached.fits_timestamps()
        })
    {
        return Err(euclean());
    }
    Ok(())
}

fn reserve_namespace_pages(mut spare: KVVec<PagedClaim>, capacity: usize) -> Result<KVVec<PagedClaim>> {
    if spare.capacity() < capacity {
        return Ok(KVVec::with_capacity(capacity, GFP_KERNEL)?);
    }
    spare.truncate(0);
    Ok(spare)
}

fn install_namespace_pages(live: &mut KVVec<PagedClaim>, spare: &mut KVVec<PagedClaim>, staged: KVVec<PagedClaim>) {
    const SPARE_BYTES: usize = 4 * 1024 * 1024;
    let mut old = core::mem::replace(live, staged);
    if old.capacity() <= SPARE_BYTES / size_of::<PagedClaim>() && old.capacity() > spare.capacity() {
        old.truncate(0);
        *spare = old;
    }
}

fn replace_inode_page_claims(
    prior: &[PagedClaim],
    old: &[u64],
    new: &[u64],
    spare: KVVec<PagedClaim>,
) -> Result<KVVec<PagedClaim>> {
    let mut removed_offsets = [0; WALK_PAGES];
    let mut added_offsets = [0; WALK_PAGES];
    let removed = removed_offsets.get_mut(..old.len()).ok_or(euclean())?;
    let added = added_offsets.get_mut(..new.len()).ok_or(euclean())?;
    removed.copy_from_slice(old);
    added.copy_from_slice(new);
    removed.sort_unstable();
    added.sort_unstable();
    let mut removed = &removed[..];
    let mut added = &added[..];
    let mut prior = prior;
    let capacity = prior.len().checked_sub(removed.len()).ok_or(euclean())?
        .checked_add(added.len()).ok_or(EOVERFLOW)?;
    let mut pages = reserve_namespace_pages(spare, capacity)?;
    while let Some(offset) = removed.first().into_iter().chain(added.first()).min().copied() {
        let split = prior.partition_point(|claim| claim.offset < offset);
        pages.extend_from_slice(&prior[..split], GFP_KERNEL)?;
        prior = &prior[split..];
        if removed.first() == Some(&offset) {
            let (claim, rest) = prior.split_first().ok_or(euclean())?;
            if claim.offset != offset {
                return Err(euclean());
            }
            prior = rest;
            removed = &removed[1..];
        }
        if added.first() == Some(&offset) {
            pages.push(PagedClaim::metadata(offset, Index::Inode as u32), GFP_KERNEL)?;
            added = &added[1..];
        }
    }
    pages.extend_from_slice(prior, GFP_KERNEL)?;
    Ok(pages)
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum InodeDeltaKind {
    Update,
    PunchAll,
    PunchLast { start: u64, end: u64 },
    RemoveRange { first: u32, last: u32, tail: Option<(u64, u64)>, shrink: bool },
    Append,
    Retire,
}

// Compare the two paths and require every sibling reference and separator
// to be identical. The unchanged subtrees were verified by the predecessor.
#[derive(Clone, Copy)]
struct WriteInodeView<'a> {
    inodes: &'a [MountedInode],
    leaves: &'a [NamespaceBranch],
    root: u64,
    height: usize,
}

impl<'a> From<&'a IndexedMount> for WriteInodeView<'a> {
    fn from(mount: &'a IndexedMount) -> Self {
        Self {
            inodes: &mount.inodes,
            leaves: mount.inode_branches.first().map_or(&[], |leaves| &leaves[..]),
            root: mount.checkpoint.inode_root,
            height: usize::from(mount.inode_height),
        }
    }
}

impl InodeScanDevice {
    fn verify_write_inode(
        self,
        view: WriteInodeView<'_>,
        next: IndexedCheckpoint,
        expected: InodeRecord,
        pages: &mut [extent_wire::Page],
    ) -> Result<VerifiedInodeEdit> {
        verify_indexed_write_inode(self.0, view, next, expected, InodeDeltaKind::Update, pages)
    }
}

fn verify_indexed_write_inode(
    sb: *mut c_void,
    view: WriteInodeView<'_>,
    next: IndexedCheckpoint,
    expected: InodeRecord,
    kind: InodeDeltaKind,
    scratch: &mut [extent_wire::Page],
) -> Result<VerifiedInodeEdit> {
    let index = if kind == InodeDeltaKind::Append {
        view.inodes.len().checked_sub(1).ok_or(euclean())?
    } else {
        inode_index_in(view.inodes, expected.number)?
    };
    let geometry = next.geometry()?;
    let [old_page, new_page, ..] = scratch else { return Err(euclean()) };
    let (mut old, mut new) = (view.root, next.inode_root);
    let mut old_path = [0; WALK_PAGES];
    let mut new_path = [0; WALK_PAGES];
    let height = view.height;
    let add_leaf = kind == InodeDeltaKind::Append
        && inode_leaf_range_in(view.inodes, index).len() >= inode_page::MAX_RECORDS;
    let retired_leaf = (kind == InodeDeltaKind::Retire).then(|| inode_leaf_range_in(view.inodes, index));
    let drop_leaf = retired_leaf.as_ref().is_some_and(|leaf| leaf.len() == 1);
    let rekey_leaf = retired_leaf.filter(|leaf| leaf.start == index && leaf.len() > 1)
        .map(|_| view.inodes[index + 1].record.number);
    if height == 0 || height > WALK_PAGES {
        return Err(euclean());
    }
    let read_page = |offset, page: &mut extent_wire::Page| {
        if !geometry.contains_page(offset) {
            return Err(euclean());
        }
        // SAFETY: The transaction pins the device and owns the page buffer.
        kernel::error::to_result(unsafe { cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE) })
    };
    for depth in 0..height {
        if old == new {
            return Err(euclean());
        }
        old_path[depth] = old;
        new_path[depth] = new;
        read_page(new, new_page)?;
        let level = height - depth - 1;
        if level == 0 {
            if view.inodes[index].leaf() != old {
                return Err(euclean());
            }
            let leaf = InodeLeaf::decode(new_page, new, START, next.capacity).map_err(|_| euclean())?;
            if kind == InodeDeltaKind::Append {
                let siblings = &view.inodes[inode_leaf_range_in(view.inodes, index)];
                let mut rows = leaf.records();
                if rows.len() != siblings.len() + 1
                    || rows.next_back() != Some(expected)
                    || rows.zip(siblings).any(|(record, cached)| {
                        record != cached.record || leaf.fits_timestamps() != cached.fits_timestamps()
                    })
                {
                    return Err(euclean());
                }
            } else if kind == InodeDeltaKind::Retire {
                let siblings = &view.inodes[inode_leaf_range_in(view.inodes, index)];
                let remaining = siblings.iter().filter(|inode| inode.record.number != expected.number);
                if view.inodes[index].record != expected || leaf.records().len() + 1 != siblings.len()
                    || leaf.records().zip(remaining).any(|(record, cached)| {
                        record != cached.record || leaf.fits_timestamps() != cached.fits_timestamps()
                    })
                {
                    return Err(euclean());
                }
            } else {
                verify_inode_leaf_edit(view.inodes, index, expected, &leaf)?;
            }
            break;
        }

        read_page(old, old_page)?;
        let old_branch = Branch::decode(old_page, Index::Inode, geometry, old)?;
        let new_branch = Branch::decode(new_page, Index::Inode, geometry, new)?;
        if usize::from(old_branch.level) != level || usize::from(new_branch.level) != level {
            return Err(euclean());
        }
        let (lower, child) = old_branch.inode_child_slot(expected.number).ok_or(euclean())?;
        let selected = Child { lower: Key { number: lower, name: &[] }, address: child.address };
        let mut children = new_branch.children();
        for prior in old_branch.children() {
            if drop_leaf && level == 1 && prior.lower == selected.lower {
                continue;
            }
            let candidate = children.next().ok_or(euclean())?;
            if add_leaf && level == 1 {
                if candidate != prior {
                    return Err(euclean());
                }
                continue;
            }
            if prior.lower == selected.lower {
                // The retired key occurs on the chosen edge at each level
                // where that inode used to be the subtree's first record.
                let lower = rekey_leaf.filter(|_| prior.lower.number == expected.number)
                    .map_or(prior.lower, |number| Key { number, name: &[] });
                if candidate.lower != lower {
                    return Err(euclean());
                }
                (old, new) = (prior.address, candidate.address);
            } else if candidate != prior {
                return Err(euclean());
            }
        }
        if add_leaf && level == 1 {
            let appended = children.next().ok_or(euclean())?;
            if appended.lower.number != expected.number || children.next().is_some()
                || selected.address != view.inodes[index].leaf()
            {
                return Err(euclean());
            }
            new = appended.address;
            new_path[depth + 1] = new;
            read_page(new, old_page)?;
            let leaf = InodeLeaf::decode(old_page, new, START, next.capacity).map_err(|_| euclean())?;
            if !leaf.fits_timestamps() || !leaf.records().eq(core::iter::once(expected)) {
                return Err(euclean());
            }
            break;
        }
        if children.next().is_some() {
            return Err(euclean());
        }
        if drop_leaf && level == 1 {
            if selected.lower.number != expected.number || selected.address != view.inodes[index].leaf() {
                return Err(euclean());
            }
            let leaves = view.leaves;
            let slot = leaves.binary_search_by_key(&index, |leaf| leaf.first_entry).map_err(|_| euclean())?;
            if leaves[slot].address != selected.address {
                return Err(euclean());
            }
            old_path[depth + 1] = selected.address;
            new = 0;
            break;
        }
    }
    Ok(VerifiedInodeEdit {
        index, leaf: new, replaced: old_path, added: new_path, height,
    })
}

// Match cfs_indexed_layout_phase in bridge.h.
#[repr(u32)]
enum IndexedLayoutPhase {
    NamespacePack,
    InodeWalk,
    DirectoryWalk,
    LinkCheck,
    ClaimSort,
    ExtentAccounting,
    NamespaceEdit,
}

unsafe extern "C" {
    fn cfs_account_indexed_layout_phase(sb: *mut c_void, start: u64, phase: IndexedLayoutPhase);
    fn cfs_account_indexed_namespace_pack(sb: *mut c_void, elapsed: u64);
}

// SAFETY: The caller pins sb throughout the measured operation.
unsafe fn measure_layout<T>(sb: *mut c_void, phase: IndexedLayoutPhase, run: impl FnOnce() -> T) -> T {
    let started = super::monotonic::now_ns();
    let result = run();
    // SAFETY: The caller pins sb through this accounting call.
    unsafe { cfs_account_indexed_layout_phase(sb, started, phase) };
    result
}

unsafe extern "C" {
    fn cfs_indexed_cache_namespace_leaves() -> bool;
    fn cfs_account_indexed_leaf_reuse(sb: *mut c_void, inodes: u64, directories: u64);
}

impl IndexedMount {
    fn cached_directory_subtree(
        &self,
        address: u64,
        level: u8,
        lower: Key<'_>,
        cursor: &mut usize,
    ) -> Option<namespace_tree::CachedSubtree<'_>> {
        let key = |entry: &Name| Key { number: entry.parent, name: self.label(entry) };
        let start = if self.directory_row(*cursor).is_some_and(|entry| {
            key(entry) == lower
        }) {
            *cursor
        } else {
            self.directory_slot(lower.number, lower.name).ok()?
        };
        let first = self.directory_row(start)?;
        let end = if level == 0 {
            if first.leaf != address
                || start.checked_sub(1).is_some_and(|index| self.directory_row(index).is_some_and(|row| row.leaf == address))
            {
                return None;
            }
            start + usize::from(first.leaf_remaining)
        } else {
            let branches = &self.directory_branches[usize::from(level - 1)];
            let index = branches.binary_search_by_key(&start, |branch| branch.first_entry).ok()?;
            if branches[index].address != address {
                return None;
            }
            // The walk visits all branches at a given height in key order.
            // The next branch at the same height starts after this subtree.
            branches.get(index + 1).map_or(self.directory_len(), |branch| branch.first_entry)
        };
        *cursor = end;
        Some(namespace_tree::CachedSubtree {
            first: key(first),
            last: key(self.directory_row(end - 1)?),
            rows: start..end,
        })
    }

}

fn mounted_inode(checkpoint: IndexedCheckpoint, record: InodeRecord, leaf: u64, fits_timestamps: bool) -> Result<MountedInode> {
    if !leaf.is_multiple_of(PAGE as u64)
        || (checkpoint.format != indexed_checkpoint::IndexedFormat::Packed
            && !record.allocated.is_multiple_of(PAGE as u64))
        || (record.is_symlink() && checkpoint.format == indexed_checkpoint::IndexedFormat::Classic)
        || record.number >= checkpoint.next_inode
        || usize::try_from(record.number).is_err()
    {
        return Err(euclean());
    }
    Ok(MountedInode {
        record,
        leaf_flags: leaf | (u64::from(fits_timestamps) * MountedInode::FITS_TIMESTAMPS)
            | (u64::from(record.number == 1) * MountedInode::ROOTED),
        parent: None,
        links: if directory(record) { 2 } else { 0 },
        payload: extent_wire::PayloadTotals::default(), payload_end: 0,
    })
}

unsafe extern "C" {
    fn cfs_indexed_can_parallel() -> bool;
    fn cfs_indexed_can_split_scan() -> bool;
    fn cfs_indexed_parallel(
        sb: *mut c_void,
        measure: bool,
        worker: unsafe extern "C" fn(*mut c_void),
        worker_context: *mut c_void,
        foreground: unsafe extern "C" fn(*mut c_void),
        foreground_context: *mut c_void,
    );
}

type InodeCache<'a> = (&'a [MountedInode], &'a InodeBranches);

struct InodeScanDevice(*mut c_void);

// SAFETY: The scoped worker shares the pinned superblock for buffered reads
// and atomic accounting. Its other inputs are Send-checked by indexed_parallel.
unsafe impl Send for InodeScanDevice {}

impl InodeScanDevice {
    fn scan(self, checkpoint: IndexedCheckpoint, verify: bool, cache: Option<InodeCache<'_>>, carry_payload: bool, carry_links: bool, capacity: usize, spare: SpareInodes) -> Result<InodeLayout> {
        let mut scratch = Buffer::new(PAGE * WALK_PAGES)?;
        scan_inode_layout(
            self.0, checkpoint, verify, cache, carry_payload, carry_links, capacity, spare,
            scratch.bytes_mut().as_chunks_mut::<PAGE>().0,
        )
    }
}

// The bridge joins the worker before returning. Only the worker closure and
// its result cross threads. The foreground keeps its exclusive local borrows.
fn indexed_parallel<L: Send, R, A: Send, B>(
    sb: *mut c_void,
    measure: bool,
    worker: L,
    foreground: R,
) -> Result<(A, B)>
where
    L: FnOnce() -> Result<A>,
    R: FnOnce() -> Result<B>,
{
    struct Job<F, T> {
        run: Option<F>,
        result: Result<T>,
    }

    unsafe extern "C" fn invoke<F: FnOnce() -> Result<T>, T>(arg: *mut c_void) {
        // SAFETY: The bridge calls this once with the matching job and
        // leaves it exclusively borrowed until the callback returns.
        let job = unsafe { &mut *arg.cast::<Job<F, T>>() };
        if let Some(run) = job.run.take() {
            job.result = run();
        }
    }

    let mut worker = Job { run: Some(worker), result: Err(EIO) };
    let mut foreground = Job { run: Some(foreground), result: Err(EIO) };
    // SAFETY: The callback arguments refer to distinct live jobs. The
    // synchronous bridge stops using both jobs before returning.
    unsafe {
        cfs_indexed_parallel(
            sb, measure, invoke::<L, A>, (&mut worker as *mut Job<L, A>).cast(),
            invoke::<R, B>, (&mut foreground as *mut Job<R, B>).cast(),
        );
    }
    Ok((worker.result?, foreground.result?))
}

fn same_inode_slots(next: &[MountedInode], old: &[MountedInode]) -> bool {
    next.iter().zip(old).all(|(next, old)| {
        next.record.number == old.record.number
            && next.record.mode & 0o170000 == old.record.mode & 0o170000
    })
}

struct CarriedInodes {
    prior: core::ops::Range<usize>,
    start: usize,
}

#[derive(Default)]
struct SpareInodes {
    rows: KVVec<MountedInode>,
    matches: KVVec<core::ops::Range<usize>>,
    sequence: u64,
}

impl SpareInodes {
    fn advance(&mut self, previous: u64, next: u64, changed: core::ops::Range<usize>) {
        if self.sequence != previous || previous.checked_add(1) != Some(next) {
            self.matches.truncate(0);
            return;
        }
        self.invalidate(changed);
        self.sequence = next;
    }

    fn invalidate(&mut self, changed: core::ops::Range<usize>) {
        if !changed.is_empty() {
            let mut count = 0;
            for index in 0..self.matches.len() {
                let mut range = self.matches[index].clone();
                if range.start < changed.end && changed.start < range.end {
                    // Keep the larger unaffected side without allocating
                    // or splitting descriptors during publication.
                    let left = changed.start.saturating_sub(range.start);
                    let right = range.end.saturating_sub(changed.end);
                    if left >= right {
                        range.end = range.start + left;
                    } else {
                        range.start = range.end - right;
                    }
                }
                if !range.is_empty() {
                    self.matches[count] = range;
                    count += 1;
                }
            }
            self.matches.truncate(count);
        }
    }
}

struct InodeLayout {
    written: usize,
    inodes: KVVec<MountedInode>,
    claims: KVVec<PagedClaim>,
    height: u8,
    branches: InodeBranches,
    reuses: u64,
    carried: KVVec<CarriedInodes>,
}

fn cached_inode_leaf_len(inodes: &[MountedInode]) -> usize {
    // Both wire layouts cap the length of a verified leaf.
    inodes.first().map_or(0, |first| {
        inodes[..inodes.len().min(inode_page::MAX_LEGACY_RECORDS)]
            .partition_point(|inode| inode.leaf() == first.leaf())
    })
}

fn cached_inode_subtree<'a>(
    inodes: &'a [MountedInode],
    branches: &InodeBranches,
    address: u64,
    level: u8,
    lower: Key<'_>,
    cursor: &mut usize,
) -> Option<namespace_tree::CachedSubtree<'a>> {
    let start = if inodes.get(*cursor).is_some_and(|inode| {
        inode.record.number == lower.number
    }) {
        *cursor
    } else {
        inodes.binary_search_by_key(&lower.number, |inode| inode.record.number).ok()?
    };
    let end = if level == 0 {
        if inodes[start].leaf() != address
            || start.checked_sub(1).is_some_and(|index| inodes[index].leaf() == address)
        {
            return None;
        }
        start + cached_inode_leaf_len(&inodes[start..])
    } else {
        let branches = branches.get(usize::from(level))?;
        let index = branches.binary_search_by_key(&start, |branch| branch.first_entry).ok()?;
        if branches[index].address != address {
            return None;
        }
        branches.get(index + 1).map_or(inodes.len(), |branch| branch.first_entry)
    };
    *cursor = end;
    Some(namespace_tree::CachedSubtree {
        first: Key { number: inodes[start].record.number, name: &[] },
        last: Key { number: inodes[end - 1].record.number, name: &[] },
        rows: start..end,
    })
}

fn reset_inode_links(inode: &mut MountedInode) {
    if directory(inode.record) {
        inode.parent = None;
        inode.links = 2;
        inode.set_rooted(inode.record.number == 1);
    } else {
        // Non-directories never get parent slots or rooted flags.
        inode.links = 0;
    }
}

fn append_cached_inodes(
    sb: *mut c_void,
    layout: &mut InodeLayout,
    prior: &[MountedInode],
    rows: core::ops::Range<usize>,
    carry_payload: bool,
    carry_links: bool,
    matches: &[core::ops::Range<usize>],
) -> Result {
    let start = layout.written;
    let source = &prior[rows.clone()];
    let end = start.checked_add(source.len()).ok_or(EOVERFLOW)?;
    let extending = start == layout.inodes.len();
    let destination = if extending {
        layout.inodes.reserve(source.len(), GFP_KERNEL)?;
        &mut layout.inodes.spare_capacity_mut()[..source.len()]
    } else {
        if end > layout.inodes.len() {
            layout.inodes.resize(end, source[0], GFP_KERNEL)?;
        }
        let initialized = &mut layout.inodes[start..end];
        // SAFETY: Same size and alignment, and every overwritten row is Copy.
        // This mutable view is confined to already initialized storage.
        unsafe {
            slice::from_raw_parts_mut(
                initialized.as_mut_ptr().cast::<core::mem::MaybeUninit<MountedInode>>(),
                initialized.len(),
            )
        }
    };
    // Reset successor-only accounting while initializing the spare table.
    let fill = |destination: &mut [core::mem::MaybeUninit<MountedInode>], source: &[MountedInode]| {
        for (slot, mut inode) in destination.iter_mut().zip(source.iter().copied()) {
            if !carry_links {
                reset_inode_links(&mut inode);
            }
            if !carry_payload {
                inode.payload = extent_wire::PayloadTotals::default();
                inode.payload_end = 0;
            }
            slot.write(inode);
        }
        Ok(())
    };
    let copy = |destination: &mut [core::mem::MaybeUninit<MountedInode>], source: &[MountedInode]| -> Result {
        const PARALLEL_RUN_THRESHOLD: usize = 131_072;
        // SAFETY: The query reads the kernel CPU mask.
        if source.len() >= PARALLEL_RUN_THRESHOLD && unsafe { cfs_indexed_can_split_scan() } {
            let middle = source.len() / 2;
            let (first, second) = source.split_at(middle);
            let (first_slots, second_slots) = destination.split_at_mut(middle);
            indexed_parallel(sb, false, || fill(first_slots, first), || fill(second_slots, second))?;
        } else {
            fill(destination, source)?;
        }
        Ok(())
    };
    let mut cursor = 0;
    if !extending && carry_payload && carry_links && rows.start == start {
        let first = matches.partition_point(|range| range.end <= start);
        for range in matches[first..].iter().take_while(|range| range.start < end) {
            let left = range.start.max(start) - start;
            let right = range.end.min(end) - start;
            copy(&mut destination[cursor..left], &source[cursor..left])?;
            cursor = right;
        }
    }
    copy(&mut destination[cursor..], &source[cursor..])?;
    if extending {
        // SAFETY: The complete new run was initialized in the spare capacity.
        unsafe { layout.inodes.inc_len(source.len()) };
    }
    layout.written = end;
    if carry_payload {
        layout.carried.push(CarriedInodes { prior: rows, start }, GFP_KERNEL)?;
    }
    Ok(())
}

fn scan_inode_layout(
    sb: *mut c_void,
    checkpoint: IndexedCheckpoint,
    verify: bool,
    cache: Option<InodeCache<'_>>,
    carry_payload: bool,
    carry_links: bool,
    capacity: usize,
    spare: SpareInodes,
    pages: &mut [extent_wire::Page],
) -> Result<InodeLayout> {
    let geometry = checkpoint.geometry()?;
    let SpareInodes { mut rows, mut matches, sequence } = spare;
    // An intervening in-place publication may have changed the live rows.
    if sequence.checked_add(1) != Some(checkpoint.sequence)
        || !carry_payload || !carry_links
    {
        matches.truncate(0);
        rows.truncate(0);
    }
    if rows.capacity() < capacity {
        matches.truncate(0);

        // Spare rows are empty. Give growth a little room without letting
        // geometric reallocation push a usable buffer over the cache cap.
        let limit = INODE_SPARE_MAX_BYTES / size_of::<MountedInode>();
        let padded = capacity.saturating_add(64).min(limit);
        rows = if padded > capacity {
            KVVec::with_capacity(padded, GFP_NOWAIT)
                .or_else(|_| KVVec::with_capacity(capacity, GFP_KERNEL))?
        } else {
            KVVec::with_capacity(capacity, GFP_KERNEL)?
        };
    }
    let inode_start = super::monotonic::now_ns();
    let mut branches = KVVec::with_capacity(namespace_tree::MAX_LEVEL as usize + 1, GFP_KERNEL)?;
    let mut claim_capacity = 0usize;
    for level in 0..=namespace_tree::MAX_LEVEL {
        let prior_count = cache.and_then(|(_, prior)| prior.get(usize::from(level)))
            .map_or(0, |prior| prior.len());
        claim_capacity = claim_capacity.saturating_add(prior_count);
        // A few changed paths can split. Reserve from the verified census
        // so whole cached subtrees do not repeatedly grow these vectors.
        let rows = if prior_count != 0 {
            KVVec::with_capacity(prior_count.saturating_add(2), GFP_NOWAIT).unwrap_or_default()
        } else {
            KVVec::new()
        };
        branches.push(rows, GFP_KERNEL)?;
    }
    let claims = if verify && claim_capacity != 0 {
        KVVec::with_capacity(claim_capacity.saturating_add(8), GFP_NOWAIT).unwrap_or_default()
    } else {
        KVVec::new()
    };
    let mut layout = InodeLayout {
        written: 0,
        inodes: rows,
        claims,
        height: 0,
        branches,
        reuses: 0,
        carried: KVVec::new(),
    };
    let mut next_cached_row = 0;
    let mut pending: Option<core::ops::Range<usize>> = None;
    let walked = namespace_tree::walk_nodes(
        checkpoint.inode_root,
        Index::Inode,
        geometry,
        pages,
        |offset, page| {
            // SAFETY: The caller pins the superblock through the inode walk.
            kernel::error::to_result(unsafe { cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE) })
        },
        |address, level, lower| {
            let (inodes, branches) = cache?;
            cached_inode_subtree(inodes, branches, address, level, lower, &mut next_cached_row)
        },
        |address, level, page| {
            // The root is visited first and its level determines every leaf depth.
            if layout.height == 0 {
                layout.height = level + 1;
            }
            if verify {
                layout.claims.push(
                    PagedClaim::metadata(address, Index::Inode as u32),
                    GFP_KERNEL,
                )?;
            }
            match page {
                Some(namespace_tree::DecodedLeaf::Inode(leaf)) => {
                    if let Some(run) = pending.take() {
                        append_cached_inodes(sb, &mut layout, cache.ok_or(euclean())?.0, run, carry_payload, carry_links, &matches)?;
                    }
                    layout.branches[0].push(NamespaceBranch { first_entry: layout.written, address }, GFP_KERNEL)?;
                    for record in leaf.records() {
                        let inode = mounted_inode(checkpoint, record, address, leaf.fits_timestamps())?;
                        if let Some(slot) = layout.inodes.get_mut(layout.written) {
                            *slot = inode;
                        } else {
                            layout.inodes.push(inode, GFP_KERNEL)?;
                        }
                        layout.written += 1;
                    }
                }
                Some(namespace_tree::DecodedLeaf::Cached(rows)) => {
                    let (prior, branches) = cache.ok_or(euclean())?;
                    if prior[rows.clone()].last().is_none_or(|inode| {
                        inode.record.number >= checkpoint.next_inode
                    }) {
                        return Err(euclean());
                    }
                    let start = layout.written + pending.as_ref().map_or(0, |run| run.len());
                    if level == 0 {
                        layout.branches[0].push(NamespaceBranch { first_entry: start, address }, GFP_KERNEL)?;
                        layout.reuses += 1;
                    } else {
                        for (height, (old, new)) in branches[..=usize::from(level)].iter()
                            .zip(&mut layout.branches).enumerate()
                        {
                            let first = old.partition_point(|branch| branch.first_entry < rows.start);
                            let end = old.partition_point(|branch| branch.first_entry < rows.end);
                            for branch in &old[first..end] {
                                new.push(NamespaceBranch {
                                    first_entry: start + (branch.first_entry - rows.start),
                                    address: branch.address,
                                }, GFP_KERNEL)?;
                                if verify && branch.address != address {
                                    layout.claims.push(PagedClaim::metadata(branch.address, Index::Inode as u32), GFP_KERNEL)?;
                                }
                            }
                            if height == 0 {
                                layout.reuses += (end - first) as u64;
                            }
                        }
                    }
                    // Decode and check each leaf boundary, then copy adjacent
                    // verified rows together before the next changed leaf.
                    if let Some(run) = pending.as_mut().filter(|run| run.end == rows.start) {
                        run.end = rows.end;
                    } else if let Some(run) = pending.replace(rows) {
                        append_cached_inodes(sb, &mut layout, prior, run, carry_payload, carry_links, &matches)?;
                    }
                }
                None => {
                    layout.branches[usize::from(level)].push(NamespaceBranch {
                        first_entry: layout.written + pending.as_ref().map_or(0, |run| run.len()),
                        address,
                    }, GFP_KERNEL)?;
                }
                _ => return Err(euclean()),
            }
            Ok::<_, kernel::error::Error>(())
        },
    );
    let loaded = walked.and_then(|()| {
        if let Some(run) = pending {
            append_cached_inodes(sb, &mut layout, cache.ok_or(euclean())?.0, run, carry_payload, carry_links, &matches)?;
        }
        Ok(())
    });
    // SAFETY: The device is pinned for the whole verification pass.
    unsafe { cfs_account_indexed_layout_phase(sb, inode_start, IndexedLayoutPhase::InodeWalk) };
    loaded?;
    layout.inodes.truncate(layout.written);
    Ok(layout)
}

fn carry_extent_owners(
    prior: &[MountedInode],
    staged: &mut [MountedInode],
    carried: &[CarriedInodes],
) -> Result {
    // A reused inode leaf includes the exact records and accounting from
    // the verified extent predecessor. Match owners only in the gaps.
    let end = CarriedInodes { prior: prior.len()..prior.len(), start: staged.len() };
    let (mut prior_cursor, mut staged_cursor) = (0, 0);
    for run in carried.iter().chain(core::iter::once(&end)) {
        let prior_gap = prior.get(prior_cursor..run.prior.start).ok_or(euclean())?;
        let staged_gap = staged.get_mut(staged_cursor..run.start).ok_or(euclean())?;
        let mut candidates = staged_gap.iter_mut().peekable();
        for old in prior_gap.iter().filter(|inode| inode.payload_end != 0) {
            while candidates.peek().is_some_and(|inode| inode.record.number < old.record.number) {
                candidates.next();
            }
            let inode = candidates.next().ok_or(euclean())?;
            if inode.record.number != old.record.number
                || inode.record.mode & 0o170000 != old.record.mode & 0o170000
                || inode.record.size < old.payload_end
                || (inode.record.is_symlink() && inode.record.size != old.record.size)
            {
                return Err(euclean());
            }
            inode.payload = old.payload;
            inode.payload_end = old.payload_end;
        }
        prior_cursor = run.prior.end;
        staged_cursor = run.start + run.prior.len();
    }
    Ok(())
}

fn verify_inode_accounting(
    staged: &mut IndexedMount,
    previous: Option<&IndexedMount>,
    carried: &[CarriedInodes],
) -> Result {
    let allocated_matches = |inode: &MountedInode| {
        inode.payload.allocated == inode.record.allocated
    };
    if let Some((previous, (logical, allocated))) =
        previous.and_then(|prior| prior.totals.map(|totals| (prior, totals)))
    {
        // Each carried run retains identical records and payload accounting.
        // Validate and sum only the gaps between those runs.
        let end = CarriedInodes {
            prior: previous.inodes.len()..previous.inodes.len(),
            start: staged.inodes.len(),
        };
        let (mut prior_cursor, mut next_cursor) = (0, 0);
        let (mut old_logical, mut old_allocated) = (logical, allocated);
        let (mut new_logical, mut new_allocated) = (Some(0u64), Some(0u64));
        for run in carried.iter().chain(core::iter::once(&end)) {
            let old_gap = previous.inodes.get(prior_cursor..run.prior.start).ok_or(euclean())?;
            let new_gap = staged.inodes.get(next_cursor..run.start).ok_or(euclean())?;
            for inode in old_gap {
                old_logical = old_logical.checked_sub(inode.record.size).ok_or(euclean())?;
                old_allocated = old_allocated.checked_sub(inode.record.allocated).ok_or(euclean())?;
            }
            for inode in new_gap {
                if !allocated_matches(inode) {
                    return Err(euclean());
                }
                new_logical = new_logical.and_then(|bytes| bytes.checked_add(inode.record.size));
                new_allocated = new_allocated.and_then(|bytes| bytes.checked_add(inode.record.allocated));
            }
            prior_cursor = run.prior.end;
            next_cursor = run.start + run.prior.len();
        }
        staged.totals = new_logical.and_then(|bytes| bytes.checked_add(old_logical))
            .zip(new_allocated.and_then(|bytes| bytes.checked_add(old_allocated)));
    } else if staged.inodes.iter().any(|inode| !allocated_matches(inode)) {
        return Err(euclean());
    }
    Ok(())
}

fn collect_extent_claims(
    checkpoint: IndexedCheckpoint,
    geometry: extent_wire::Geometry,
    pages: &mut [extent_wire::Page],
    read: impl FnMut(u64, &mut extent_wire::Page) -> Result,
    mut payload: KVVec<PagedClaim>,
) -> Result<(KVVec<PagedClaim>, KVVec<PagedClaim>)> {
    let mut nodes = KVVec::new();
    extent_wire::walk_items(checkpoint.extent_root, geometry, pages, read, |item| {
        match item {
            extent_wire::Item::Node(address) => nodes.push(PagedClaim::node(address), GFP_KERNEL)?,
            extent_wire::Item::Payload(key, extent) => payload.push(PagedClaim::payload(key, extent), GFP_KERNEL)?,
        }
        Ok::<_, kernel::error::Error>(())
    })?;
    Ok((payload, nodes))
}

// The extent tree is keyed by inode, so orphan transitions only need to visit
// the changed inodes rather than every physical claim in the filesystem.
fn orphan_recompression_candidate_edits(
    previous: &IndexedMount,
    mount: &IndexedMount,
    pages: &mut [extent_wire::Page],
    mut read: impl FnMut(u64, &mut extent_wire::Page) -> Result,
) -> Result<(KVVec<u64>, KVVec<u64>)> {
    let mut old = &previous.orphan_numbers[..];
    let mut new = &mount.orphan_numbers[..];
    let mut removed = KVVec::new();
    let mut added = KVVec::new();
    while !old.is_empty() || !new.is_empty() {
        let (number, leaving) = match (old, new) {
            ([left, rest @ ..], [right, tail @ ..]) if left == right => {
                old = rest;
                new = tail;
                continue;
            }
            ([left, rest @ ..], _) if new.first().is_none_or(|right| left < right) => {
                old = rest;
                (*left, true)
            }
            (_, [right, rest @ ..]) => {
                new = rest;
                (*right, false)
            }
            _ => return Err(euclean()),
        };
        let new_index = mount.inode_index(number)?;
        let old_index = match previous.inode_index(number) {
            Ok(index) => index,
            Err(_) if !leaving
                && mount.inodes[new_index].links == 0
                && mount.inodes[new_index].record.allocated == 0 =>
            {
                // O_TMPFILE creates a new empty orphan without a predecessor.
                continue;
            }
            Err(error) => return Err(error),
        };
        if (previous.inodes[old_index].links == 0) != leaving
            || (mount.inodes[new_index].links == 0) == leaving
        {
            return Err(euclean());
        }
        let (root, geometry, offsets) = if leaving {
            (mount.checkpoint.extent_root, mount.checkpoint.geometry()?, &mut added)
        } else {
            (previous.checkpoint.extent_root, previous.checkpoint.geometry()?, &mut removed)
        };
        extent_wire::walk_inode_range(
            root,
            geometry,
            (number, 0)..=(number, u32::MAX),
            pages,
            &mut read,
            |_, extent| {
                if extent.stored as usize > PAGE {
                    offsets.push(extent.offset, GFP_KERNEL)?;
                }
                Ok(())
            },
        )?;
    }
    removed.sort_unstable();
    Ok((removed, added))
}

fn load_namespace(
    sb: *mut c_void,
    checkpoint: IndexedCheckpoint,
    verify: bool,
    writable: bool,
    verified_mount: Option<&IndexedMount>,
    prior_namespace: Option<&IndexedMount>,
    extent_edits: &[IndexedExtentEdit],
    allow_link_delta: bool,
    count_claims: bool,
    claim_cache: Option<&mut KVVec<PagedClaim>>,
    namespace_scratch: KVVec<PagedClaim>,
    delta: Option<&mut ClaimDelta>,
    spare_inodes: SpareInodes,
    spare_directory: SpareDirectory,
    pages: &mut [extent_wire::Page],
) -> Result<(KBox<IndexedMount>, PagedClaims)> {
    // SAFETY: The read-only policy is fixed when the module loads.
    let cache = prior_namespace.filter(|prior| {
        prior.checkpoint.format == checkpoint.format
            && unsafe { cfs_indexed_cache_namespace_leaves() }
    });
    let mut directory_reuses = 0;
    let mut directory_runs = KVVec::<CarriedInodes>::new();
    let mut claims = PagedClaims { sorted: namespace_scratch, ..PagedClaims::default() };
    let SpareDirectory { entries, names, mut matches } = spare_directory;
    // Keep the successor off the stack during recursive namespace walks.
    let mut mount = KBox::new(IndexedMount {
        verified: verify,
        checkpoint,
        attribute_root: None,
        enforce_acl: false,
        attribute_allocations: KVVec::new(),
        attribute_owners: KVVec::new(),
        attribute_pages: KVVec::new(),
        inodes: KVVec::new(),
        inode_height: 0,
        inode_branches: KVVec::new(),
        entries,
        directory_sections: KVVec::new(),
        spare_directory_sections: KVVec::new(),
        directory_branches: core::array::from_fn(|_| KVVec::new()),
        inode_pages: KVVec::new(),
        directory_pages: KVVec::new(),
        spare_inode_pages: KVVec::new(),
        spare_directory_pages: KVVec::new(),
        names,
        space: PagedSpace::default(),
        totals: None,
        orphans: IndexedOrphans::default(),
        orphan_numbers: KVVec::new(),
        recompressible_offsets: None,
        roots: 1,
        allocator: None,
        current_gaps: None,
        spare_gaps: Default::default(),
        claim_cache: KVVec::new(),
        namespace_scratch: KVVec::new(),
        claim_segments: ClaimSegments::new(checkpoint.format == indexed_checkpoint::IndexedFormat::Packed),
        spare_inodes: SpareInodes::default(),
        next_spare_matches: KVVec::new(),
        spare_directory: Default::default(),
        encoder: super::zstd::Encoder::default(),
        encode_output: None,
        write_scratch: None,
        checkpoint_slot: None,
        attribute_staging: None,
    }, GFP_KERNEL)?;
    let geometry = checkpoint.geometry()?;
    let read = |offset, page: &mut extent_wire::Page| {
        // SAFETY: The block device and exclusive scratch remain live through I/O.
        kernel::error::to_result(unsafe { cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE) })
    };
    let mut load_directory = |mount: &mut IndexedMount,
                             claims: &mut KVVec<PagedClaim>,
                             pages: &mut [extent_wire::Page],
                             resolve: bool| -> Result {
        let directory_start = super::monotonic::now_ns();
        if let Some(previous) = prior_namespace.filter(|previous| {
            previous.checkpoint.directory_root == checkpoint.directory_root
        }) {
            // A verified directory root pins immutable pages. Even a full
            // allocation census can use those claims and the mounted walk result.
            claims.extend_from_slice(&previous.directory_pages, GFP_KERNEL)?;
            mount.reuse_directory_links(previous)?;
        } else {
            if resolve || cache.is_none() {
                mount.entries.truncate(0);
                mount.names.truncate(0);
                matches.truncate(0);
            }
            if let Some(prior) = prior_namespace {
                if verify {
                    let mut count = prior.directory_pages.len();
                    if claims.is_empty() {
                        // The parallel walk will append its inode claims here.
                        count = count.saturating_add(prior.inode_pages.len());
                    }
                    let _ = claims.reserve(count.saturating_add(16), GFP_NOWAIT);
                }
                if writable {
                    for (next, old) in mount.directory_branches.iter_mut().zip(&prior.directory_branches) {
                        if !old.is_empty() {
                            let _ = next.reserve(old.len().saturating_add(2), GFP_NOWAIT);
                        }
                    }
                }
                let entries = prior.directory_len().saturating_add(1);
                let names = prior.directory_name_bytes().saturating_add(directory_page::NAME_MAX);
                if mount.entries.capacity() < entries || mount.names.capacity() < names {
                    mount.entries.truncate(0);
                    mount.names.truncate(0);
                    matches.truncate(0);
                }
                let bytes = entries.saturating_mul(size_of::<Name>()).saturating_add(names);
                if bytes > DIRECTORY_SPARE_MAX_BYTES / 2 {
                    let entries_limit = DIRECTORY_SPARE_MAX_BYTES
                        .saturating_sub(names.max(mount.names.capacity())) / size_of::<Name>();
                    reserve_large_directory(&mut mount.entries.storage, entries + mount.entries.first, entries_limit + mount.entries.first)?;
                    let names_limit = DIRECTORY_SPARE_MAX_BYTES
                        .saturating_sub(mount.entries.capacity().saturating_mul(size_of::<Name>()));
                    reserve_large_directory(&mut mount.names, names, names_limit)?;
                } else {
                    mount.entries.reserve(entries.saturating_sub(mount.entries.len()), GFP_KERNEL)?;
                    mount.names.reserve(names.saturating_sub(mount.names.len()), GFP_KERNEL)?;
                }
            }
            let mut cursor = DirectoryCursor::default();
            let mut reads = 0;
            let mut cached_row = 0;
            let mut pending: Option<core::ops::Range<usize>> = None;
            let walked = namespace_tree::walk_nodes(
                checkpoint.directory_root,
                Index::Directory,
                geometry,
                pages,
                |offset, page| {
                    reads += 1;
                    read(offset, page)
                },
                |address, level, lower| cache?.cached_directory_subtree(address, level, lower, &mut cached_row),
                |address, level, page| {
                    if verify {
                        claims.push(
                            PagedClaim::metadata(address, Index::Directory as u32),
                            GFP_KERNEL,
                        )?;
                    }
                    match page {
                        Some(namespace_tree::DecodedLeaf::Directory(leaf)) => {
                            if let Some(run) = pending.take() {
                                let prior = cache.ok_or(euclean())?;
                                mount.flush_cached_directory(sb, prior, run, &mut cursor, &matches)?;
                            }
                            let records = leaf.records();
                            let count = records.len();
                            for (index, entry) in records.enumerate() {
                                mount.add_entry(address, (count - index) as u8, entry, resolve, &mut cursor)?;
                            }
                        }
                        Some(namespace_tree::DecodedLeaf::Cached(rows)) => {
                            let prior = cache.ok_or(euclean())?;
                            let successor_start = cursor.rows + pending.as_ref().map_or(0, |run| run.len());
                            if level > 0 {
                                for (old, new) in prior.directory_branches[..usize::from(level)]
                                    .iter().zip(&mut mount.directory_branches)
                                {
                                    let start = old.partition_point(|branch| branch.first_entry < rows.start);
                                    let end = old.partition_point(|branch| branch.first_entry < rows.end);
                                    for branch in &old[start..end] {
                                        new.push(NamespaceBranch {
                                            first_entry: successor_start + (branch.first_entry - rows.start),
                                            address: branch.address,
                                        }, GFP_KERNEL)?;
                                        if verify && branch.address != address {
                                            claims.push(PagedClaim::metadata(branch.address, Index::Directory as u32), GFP_KERNEL)?;
                                        }
                                    }
                                }
                            }
                            if !resolve && allow_link_delta {
                                if let Some(run) = directory_runs.last_mut().filter(|run| {
                                    run.prior.end == rows.start && run.start + run.prior.len() == successor_start
                                }) {
                                    run.prior.end = rows.end;
                                } else {
                                    directory_runs.push(CarriedInodes { prior: rows.clone(), start: successor_start }, GFP_KERNEL)?;
                                }
                            }
                            let mut remaining = rows.start;
                            while remaining < rows.end {
                                let first = prior.directory_row(remaining).ok_or(euclean())?;
                                if verify && level > 0 {
                                    claims.push(PagedClaim::metadata(first.leaf, Index::Directory as u32), GFP_KERNEL)?;
                                }
                                directory_reuses += 1;
                                remaining += usize::from(first.leaf_remaining);
                            }
                            if resolve {
                                mount.add_cached_directory_range(sb, prior, rows, true, &mut cursor)?;
                            } else if let Some(run) = pending.as_mut().filter(|run| run.end == rows.start) {
                                run.end = rows.end;
                            } else if let Some(run) = pending.replace(rows) {
                                mount.flush_cached_directory(sb, prior, run, &mut cursor, &matches)?;
                            }
                        }
                        None if writable => {
                            // Preorder traversal reaches each branch before its first entry.
                            mount.directory_branches[usize::from(level - 1)].push(
                                NamespaceBranch { first_entry: cursor.rows + pending.as_ref().map_or(0, |run| run.len()), address },
                                GFP_KERNEL,
                            )?;
                        }
                        None => {}
                        _ => return Err(euclean()),
                    }
                    Ok::<_, kernel::error::Error>(())
                },
            );
            // SAFETY: The caller pins the superblock across namespace validation.
            unsafe { super::cfs_account_indexed_directory_reads(sb, reads) };
            walked?;
            if let Some(run) = pending {
                let prior = cache.ok_or(euclean())?;
                mount.flush_cached_directory(sb, prior, run, &mut cursor, &matches)?;
            }
            mount.entries.truncate(cursor.rows);
            mount.names.truncate(cursor.bytes);
        }
        // SAFETY: The device is pinned for the whole verification pass.
        unsafe { cfs_account_indexed_layout_phase(sb, directory_start, IndexedLayoutPhase::DirectoryWalk) };
        Ok(())
    };
    let inode_capacity = prior_namespace.map_or(0, |prior| {
        let appending = checkpoint.next_inode > prior.checkpoint.next_inode;
        prior.inodes.len().saturating_add(usize::from(appending))
    });
    const PARALLEL_INODE_THRESHOLD: usize = 16_384;
    let inode_cache = cache.map(|prior| (&prior.inodes[..], &prior.inode_branches));
    let carry_payload = cache.zip(verified_mount).is_some_and(|(cached, verified)| {
        core::ptr::eq(cached, verified)
    });
    let multicore = writable && inode_capacity >= PARALLEL_INODE_THRESHOLD
        // SAFETY: The query touches only the kernel CPU mask.
        && unsafe { cfs_indexed_can_parallel() };
    let directory_changed = prior_namespace.is_some_and(|prior| {
        prior.checkpoint.directory_root != checkpoint.directory_root
    });
    let mut scanned_extents = None;
    let mut claim_cache = claim_cache;
    let mut links_verified = false;
    let carry_links = carry_payload && allow_link_delta;
    let (inode_reuses, carried_inodes) = if directory_changed && (multicore || carry_links) {
        let layout = if multicore {
            let device = InodeScanDevice(sb);
            let (layout, ()) = indexed_parallel(
                sb, true,
                move || device.scan(checkpoint, verify, inode_cache, carry_payload, carry_links, inode_capacity, spare_inodes),
                || load_directory(&mut mount, &mut claims.sorted, pages, false),
            )?;
            layout
        } else {
            let layout = scan_inode_layout(
                sb, checkpoint, verify, inode_cache, carry_payload, carry_links, inode_capacity, spare_inodes, pages,
            )?;
            load_directory(&mut mount, &mut claims.sorted, pages, false)?;
            layout
        };
        mount.inodes = layout.inodes;
        mount.inode_height = layout.height;
        mount.inode_branches = layout.branches;
        claims.sorted.extend_from_slice(&layout.claims, GFP_KERNEL)?;
        // Both trees have passed wire validation. Check the relationships
        // using the successor's inode slots before the checkpoint can publish.
        unsafe { measure_layout(sb, IndexedLayoutPhase::LinkCheck, || {
            if let Some(prior) = verified_mount.filter(|_| carry_links) {
                if mount.reuse_edited_directory_links(prior, &layout.carried, &directory_runs)? {
                    mount.spare_directory.matches = core::mem::take(&mut directory_runs);
                    links_verified = true;
                    return Ok(());
                }
                for run in &layout.carried {
                    for inode in &mut mount.inodes[run.start..run.start + run.prior.len()] {
                        reset_inode_links(inode);
                    }
                }
            }
            mount.resolve_directory_links()
        }) }?;
        (layout.reuses, layout.carried)
    } else if multicore && verify && verified_mount.is_none() && !count_claims
        && checkpoint.extent_root != 0 && prior_namespace.is_some()
    {
        let (previous, _) = prior_namespace.and_then(|prior| prior.allocator.as_ref()).ok_or(euclean())?;
        // SAFETY: A single full census owns the spare map and pins the device.
        let payload = unsafe { reserve_claim_map(sb, claim_cache.take(), previous.sorted.len()) }?;
        let device = InodeScanDevice(sb);
        let (layout, extents) = indexed_parallel(
            sb, true,
            move || device.scan(checkpoint, verify, inode_cache, carry_payload, false, inode_capacity, spare_inodes),
            || collect_extent_claims(checkpoint, geometry, pages, read, payload),
        )?;
        mount.inodes = layout.inodes;
        mount.inode_height = layout.height;
        mount.inode_branches = layout.branches;
        claims.sorted = layout.claims;
        load_directory(&mut mount, &mut claims.sorted, pages, true)?;
        scanned_extents = Some(extents);
        (layout.reuses, layout.carried)
    } else {
        let layout = scan_inode_layout(sb, checkpoint, verify, inode_cache, carry_payload, false, inode_capacity, spare_inodes, pages)?;
        mount.inodes = layout.inodes;
        mount.inode_height = layout.height;
        mount.inode_branches = layout.branches;
        claims.sorted = layout.claims;
        load_directory(&mut mount, &mut claims.sorted, pages, true)?;
        (layout.reuses, layout.carried)
    };
    mount.inode(1)?;
    // SAFETY: The device remains pinned through namespace validation.
    unsafe { cfs_account_indexed_leaf_reuse(sb, inode_reuses, directory_reuses) };
    // SAFETY: The device remains pinned for the consistency checks.
    if !links_verified {
        unsafe { measure_layout(sb, IndexedLayoutPhase::LinkCheck, || mount.verify_namespace(writable)) }?;
    }
    // One-block extents never enter the recompression scan. When orphan
    // membership is unchanged, a path edit affects only its own payload.
    let candidate_unchanged = extent_edits.iter().all(|edit| {
        let one_block = |claim: PagedClaim| claim.allocated() <= PAGE as u64;
        edit.payload.is_none_or(one_block) && edit.replaced.is_none_or(one_block)
    });
    let orphan_candidate_edits = if writable && extent_edits.is_empty() {
        verified_mount
            .filter(|previous| {
                previous.recompressible_offsets.is_some()
                    && previous.orphan_numbers[..] != mount.orphan_numbers[..]
            })
            .map(|previous| orphan_recompression_candidate_edits(previous, &mount, &mut *pages, read))
            .transpose()?
    } else {
        None
    };
    let prior_candidates = verified_mount
        .filter(|previous| {
            previous.orphan_numbers[..] == mount.orphan_numbers[..] || orphan_candidate_edits.is_some()
        })
        .and_then(|previous| previous.recompressible_offsets.as_ref());
    let rebuild_candidates = writable && prior_candidates.is_none();
    if rebuild_candidates {
        mount.recompressible_offsets = Some(KVVec::new());
    } else if let Some((removed, added)) = orphan_candidate_edits {
        let prior = prior_candidates.ok_or_else(euclean)?;
        let capacity = prior.len().checked_add(added.len()).ok_or(EOVERFLOW)?;
        let mut candidates = KVVec::with_capacity(capacity, GFP_KERNEL)?;
        for &offset in prior {
            if removed.binary_search(&offset).is_err() {
                candidates.push(offset, GFP_KERNEL)?;
            }
        }
        candidates.extend_from_slice(&added, GFP_KERNEL)?;
        mount.recompressible_offsets = Some(candidates);
    } else if let Some(prior) = prior_candidates.filter(|_| writable && !candidate_unchanged) {
        let capacity = prior.len().checked_add(extent_edits.len()).ok_or(EOVERFLOW)?;
        let mut candidates = KVVec::with_capacity(capacity, GFP_KERNEL)?;
        for &offset in prior {
            if !extent_edits.iter().any(|edit| edit.replaced.is_some_and(|old| old.offset == offset)) {
                candidates.push(offset, GFP_KERNEL)?;
            }
        }
        for edit in extent_edits {
            if let Some(payload) = edit.payload.filter(|claim| claim.allocated() > PAGE as u64) {
                let (key, _) = payload.as_payload().ok_or(euclean())?;
                if mount.inodes[mount.inode_index(key.0)?].links != 0 {
                    candidates.push(payload.offset, GFP_KERNEL)?;
                }
            }
        }
        mount.recompressible_offsets = Some(candidates);
    }
    if verify {
        let mount = &mut *mount;
        let verified_extents = verified_mount
            .map(|previous| previous.allocator.as_ref().map(|(claims, _)| claims).ok_or(euclean()))
            .transpose()?;
        let mut namespace = core::mem::take(&mut claims.sorted);
        if writable {
            // Only the writable snapshot can become a transaction predecessor.
            // SAFETY: The device remains pinned while staging allocation claims.
            unsafe { measure_layout(sb, IndexedLayoutPhase::ClaimSort, || sort_namespace_claims(&mut namespace)) }?;
            if let Some(prior) = prior_namespace {
                // A copy-on-write path can split a few nodes, while the
                // rest of each page list remains close to the prior census.
                let _ = mount.inode_pages.reserve(prior.inode_pages.len().saturating_add(WALK_PAGES), GFP_NOWAIT);
                let _ = mount.directory_pages.reserve(prior.directory_pages.len().saturating_add(WALK_PAGES), GFP_NOWAIT);
            }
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
            let additions = extent_edits.iter().map(|edit| edit.reservation.metadata().len() + usize::from(edit.payload.is_some())).sum();
            let removals: usize = extent_edits.iter()
                .map(|edit| edit.obsolete_count + usize::from(edit.replaced.is_some()))
                .sum();
            let old_namespace = prior_mount.inode_pages.len() + prior_mount.directory_pages.len();
            let capacity = prior_mount.claim_segments.len(&previous.sorted).checked_sub(old_namespace).ok_or(euclean())?
                .checked_add(namespace.len())
                .and_then(|count| count.checked_add(additions))
                .ok_or(EOVERFLOW)?
                .checked_sub(removals).ok_or(euclean())?;
            expected_claims = Some(capacity);
        } else if let Some(prior) = prior_namespace.filter(|_| scanned_extents.is_none()) {
            // Full census still reads and validates every extent. The old
            // claim count is just a capacity hint for the new map.
            let (previous, _) = prior.allocator.as_ref().ok_or(euclean())?;
            // SAFETY: This scan exclusively owns the spare map and pins the device.
            claims.sorted = unsafe { reserve_claim_map(sb, claim_cache.as_deref_mut(), previous.sorted.len()) }?;
        }
        let extent_start = super::monotonic::now_ns();
        if let Some(previous) = verified_mount {
            carry_extent_owners(&previous.inodes, &mut mount.inodes, &carried_inodes)?;
            claims.payload = verified_extents.ok_or(euclean())?.payload;
        }
        for edit in extent_edits {
            let (key, extent) = edit.payload.and_then(|claim| claim.as_payload()).ok_or(euclean())?;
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
        // SAFETY: The device is pinned for the whole verification pass.
        unsafe { cfs_account_indexed_layout_phase(sb, extent_start, IndexedLayoutPhase::ExtentAccounting) };
        if verified_extents.is_none() {
            // Geometric growth can keep two large buffers live during the
            // walk and leaves spare capacity pinned into the first write.
            // Count verified records before allocating the mount map.
            const COUNT_THRESHOLD: u64 = 4 * 1024 * 1024 * 1024;
            if count_claims && mount.inodes.iter().fold(0u64, |bytes, inode| {
                bytes.saturating_add(inode.record.allocated)
            }) >= COUNT_THRESHOLD {
                let limit = (checkpoint.capacity - START) / if geometry.packed { extent_wire::PACKED_ALIGNMENT } else { PAGE as u64 };
                let count = extent_wire::count_claims(
                    checkpoint.extent_root, geometry, pages, read, namespace.len(), limit,
                )?;
                claims.sorted = KVVec::with_capacity(count, GFP_KERNEL)?;
            }
        }
        let (inodes, candidates) = (&mut mount.inodes, &mut mount.recompressible_offsets);
        let mut extent_owner = 0;
        let mut account_claims = |batch: &[PagedClaim], totals: &mut extent_wire::PayloadTotals| -> Result {
            if verified_mount.is_some() && !rebuild_candidates {
                return Ok(());
            }
            for claim in batch {
                let Some((key, extent)) = claim.as_payload() else { continue };
                let candidate = rebuild_candidates && extent.stored as usize > PAGE;
                if verified_mount.is_none() || candidate {
                    let index = if verified_mount.is_none() {
                        // The full tree walk emits increasing logical keys.
                        // Reuse a forward cursor across chunks and inode boundaries.
                        while inodes.get(extent_owner).is_some_and(|inode| inode.record.number < key.0) {
                            extent_owner += 1;
                        }
                        if !inodes.get(extent_owner).is_some_and(|inode| inode.record.number == key.0) {
                            return Err(euclean());
                        }
                        extent_owner
                    } else {
                        // Incremental claims are merged in physical order.
                        inodes.binary_search_by_key(&key.0, |inode| inode.record.number)
                            .map_err(|_| euclean())?
                    };
                    let inode = &mut inodes[index];
                    if verified_mount.is_none() {
                        totals.add(inode.account_extent(key, extent)?)?;
                    }
                    if candidate && inode.links != 0 {
                        if let Some(candidates) = &mut *candidates {
                            candidates.push(claim.offset, GFP_KERNEL)?;
                        }
                    }
                }
            }
            Ok(())
        };
        if let Some(previous) = verified_mount {
            let prior_claims = verified_extents.ok_or(euclean())?;
            // An identical directory root means identical verified claims.
            let (old_directory, edited_namespace) =
                if previous.checkpoint.directory_root == checkpoint.directory_root {
                    (&[][..], &mount.inode_pages[..])
                } else {
                    (&previous.directory_pages[..], &namespace[..])
                };
            let started = super::monotonic::now_ns();
            let capacity = expected_claims.ok_or(euclean())?;
            if delta.is_some() && !rebuild_candidates && capacity >= 131_072
                && previous.claim_segments.0.len() < 128
            {
                if let Some(current_gaps) = &previous.current_gaps {
                    let mut patch = ClaimDelta::default();
                    merge_verified_claims(extent_edits, prior_claims, &previous.inode_pages,
                        old_directory, edited_namespace, Some(&mut patch), Some(&previous.claim_segments),
                        true, |_| Ok(()))?;
                    let successor_count = previous.claim_segments.len(&prior_claims.sorted)
                        .checked_sub(patch.retired.len() + patch.shared_offsets.len())
                        .and_then(|count| count.checked_add(patch.added.len()));
                    if successor_count != Some(capacity) {
                        return Err(euclean());
                    }
                    let retained_start = super::monotonic::now_ns();
                    let retained = merge_retained_gaps(current_gaps, |claim| {
                        previous.claim_segments.lookup(&prior_claims.sorted, claim.offset)
                            .is_some_and(|old| claim.same_allocation(old))
                    }, &patch, claims.payload, checkpoint.capacity)?;
                    if let Some((space, gaps, Some(next_gaps))) = retained {
                        let segments = previous.claim_segments.stage(&prior_claims.sorted, &patch)?;
                        if !segments.is_empty() {
                            // SAFETY: The validation pins the device for accounting.
                            unsafe { super::cfs_account_indexed_retained_merge(sb, retained_start, true) };
                            // The staged mount owns only the replacement
                            // segments until publication transfers the base.
                            mount.claim_segments.0 = segments;
                            mount.space = space;
                            mount.current_gaps = Some(next_gaps);
                            mount.allocator = Some((PagedClaims::default(), gaps));
                        }
                    }
                }
            }
            if mount.claim_segments.0.is_empty() {
                // SAFETY: Validation owns the spare map and pins the device.
                claims.sorted = unsafe { reserve_claim_map(sb, claim_cache, capacity) }?;
                merge_verified_claims(
                    extent_edits,
                    prior_claims,
                    &previous.inode_pages,
                    old_directory,
                    edited_namespace,
                    delta,
                    Some(&previous.claim_segments),
                    false,
                    |batch| {
                        account_claims(batch, &mut claims.payload)?;
                        claims.sorted.extend_from_slice(batch, GFP_KERNEL)?;
                        Ok(())
                    },
                )?;
                if claims.sorted.len() != capacity {
                    return Err(euclean());
                }
            }
            // SAFETY: Validation owns a live superblock for metric accounting.
            unsafe { super::cfs_account_indexed_claims(sb, started, false) };
        } else if let Some((payload, nodes)) = scanned_extents {
            account_claims(&payload, &mut claims.payload)?;
            namespace.extend_from_slice(&nodes, GFP_KERNEL)?;
            claims.sorted = payload;
            sort_indexed_claims(sb, &mut claims.sorted, &mut namespace, geometry.packed)?;
        } else {
            extent_wire::walk_items(checkpoint.extent_root, geometry, pages, read, |item| {
                match item {
                    extent_wire::Item::Node(address) => {
                        namespace.push(PagedClaim::node(address), GFP_KERNEL)?;
                        Ok(())
                    }
                    extent_wire::Item::Payload(key, extent) => {
                        let claim = PagedClaim::payload(key, extent);
                        account_claims(core::slice::from_ref(&claim), &mut claims.payload)?;
                        claims.sorted.push(claim, GFP_KERNEL)?;
                        Ok(())
                    }
                }
            })?;
            sort_indexed_claims(sb, &mut claims.sorted, &mut namespace, geometry.packed)?;
        }
        // A namespace transaction with a verified predecessor checks every
        // overlap while merging both checkpoints to rebuild free ranges.
        // Standalone loads still need to validate their own allocations.
        if verified_mount.is_none()
            && claims.sorted.windows(2).any(|pair| pair[0].end() > pair[1].offset)
        {
            return Err(euclean());
        }
        let accounting_base = verified_mount.filter(|_| carry_payload && extent_edits.is_empty());
        verify_inode_accounting(mount, accounting_base, &carried_inodes)?;
        const NAMESPACE_SCRATCH_MAX_BYTES: usize = 4 * 1024 * 1024;
        if writable && namespace.capacity() <= NAMESPACE_SCRATCH_MAX_BYTES / size_of::<PagedClaim>() {
            namespace.truncate(0);
            mount.namespace_scratch = namespace;
        }
        if !extent_edits.is_empty() {
            mount.next_spare_matches.truncate(0);
        }
    }
    if let Some(candidates) = &mut mount.recompressible_offsets {
        super::sort_physical_offsets(candidates, |offset| *offset);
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

// Keep the full namespace construction frame out of the checkpoint selector,
// which can hold both generations while validating their relationship.
#[inline(never)]
fn load_mount_namespace(
    sb: *mut c_void,
    checkpoint: IndexedCheckpoint,
    attribute_root: Option<u64>,
    verify: bool,
    writable: bool,
    enforce_acl: bool,
    pages: &mut [extent_wire::Page],
) -> Result<(KBox<IndexedMount>, PagedClaims)> {
    let (mut mount, mut claims) =
        load_namespace(sb, checkpoint, verify, writable, None, None, &[], false, true, None, KVVec::new(), None, SpareInodes::default(), Default::default(), pages)?;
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
    let attributes = verify_attribute_tree(sb, attribute_root, enforce_acl, mount.checkpoint,
        |inode| mount.inode(inode), pages)?;
    claims.sorted.extend_from_slice(&attributes.pages, GFP_KERNEL)?;
    if !attributes.pages.is_empty() {
        sort_paged_claims(&mut claims.sorted);
        if claims.sorted.windows(2).any(|pair| pair[0].end() > pair[1].offset) {
            return Err(euclean());
        }
    }
    install_attribute_tree(mount, attributes);
    mount.enforce_acl = enforce_acl;
    Ok(())
}

struct VerifiedAttributeTree {
    root: Option<u64>,
    pages: KVVec<PagedClaim>,
    values: KVVec<AttributeAllocation>,
    owners: KVVec<AttributeOwner>,
}

fn cached_access_mode(mount: &IndexedMount, inode: u64) -> Option<u16> {
    let index = mount.attribute_owners.binary_search_by_key(&inode, |owner| owner.inode).ok()?;
    mount.attribute_owners[index].access_mode
}

fn install_attribute_tree(mount: &mut IndexedMount, attributes: VerifiedAttributeTree) {
    mount.attribute_root = attributes.root;
    mount.attribute_pages = attributes.pages;
    mount.attribute_allocations = attributes.values;
    mount.attribute_owners = attributes.owners;
}

fn verify_attribute_tree(
    sb: *mut c_void,
    attribute_root: Option<u64>,
    enforce_acl: bool,
    checkpoint: IndexedCheckpoint,
    mut inode: impl FnMut(u64) -> Result<InodeRecord>,
    pages: &mut [extent_wire::Page],
) -> Result<VerifiedAttributeTree> {
    use super::attribute_page::{self, Value};

    let mut metadata = KVVec::new();
    let mut values = KVVec::new();
    let mut owners = KVVec::<AttributeOwner>::new();
    if let Some(attribute_root) = attribute_root.filter(|&root| root != 0) {
        let geometry = checkpoint.geometry()?;
        let mut scratch = Buffer::new(64 * 1024)?;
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
                let record = inode(entry.inode).map_err(|_| euclean())?;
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
        sort_paged_claims(&mut metadata);
        if metadata.windows(2).any(|pair| pair[0].end() > pair[1].offset) {
            return Err(euclean());
        }
        values.sort_unstable_by_key(|claim| claim.range.start);
    }
    Ok(VerifiedAttributeTree { root: attribute_root, pages: metadata, values, owners })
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
    largest_free_range: *mut u64,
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
        // SAFETY: The mount pins the backing device.
        if writable && retained.current.format == indexed_checkpoint::IndexedFormat::Packed
            && !unsafe { cfs_can_write_packed(sb) }
        {
            return Err(eopnotsupp());
        }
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
            // Allocation still excludes both checkpoints. Collect the
            // current-only free map from the same ordered validation pass.
            // SAFETY: The policy is immutable throughout this mount.
            let mut current_gaps = (writable && unsafe { cfs_indexed_cache_namespace_leaves() })
                .then(PagedGaps::new);
            mount.space = merge_paged_claims_with_retained(&claims, older, checkpoint.capacity, |range, retained| {
                if let Some(current) = &mut current_gaps {
                    if current.len() >= MAX_CACHED_RANGES {
                        current_gaps = None;
                    } else if let Err(error) = extend_free_gap(current, range.clone()) {
                        if error != kernel::error::code::ENOMEM {
                            return Err(error);
                        }
                        current_gaps = None;
                    }
                }
                if writable && !retained {
                    gaps.push(range, GFP_KERNEL)?;
                }
                Ok(())
            })?;
            if writable {
                mount.current_gaps = current_gaps;
                mount.allocator = Some((claims, gaps));
            }
        }
        // The older namespace has completed retained-root validation.
        // Reuse its buffers as empty scratch for the first transaction.
        if writable {
            if let Some((mut older, _)) = previous {
                if older.inodes.capacity() <= INODE_SPARE_MAX_BYTES / size_of::<MountedInode>() {
                    older.inodes.truncate(0);
                    mount.spare_inodes.rows = core::mem::take(&mut older.inodes);
                }
                let directory_bytes = older.entries.capacity().saturating_mul(size_of::<Name>())
                    .saturating_add(older.names.capacity());
                if directory_bytes <= DIRECTORY_SPARE_MAX_BYTES {
                    older.entries.truncate(0);
                    older.names.truncate(0);
                    mount.spare_directory.entries = core::mem::take(&mut older.entries);
                    mount.spare_directory.names = core::mem::take(&mut older.names);
                }
            }
        }
        // Build the mutable directory cache before the first checkpoint
        // takes the writer slot. The verified flat cache can serve on failure.
        // SAFETY: The namespace cache policy is immutable for this mount.
        if writable && unsafe { cfs_indexed_cache_namespace_leaves() } {
            let _ = mount.segment_directory();
        }
        let free_blocks = mount.space.free_bytes / PAGE as u64;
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
            largest_free_range.write(mount.space.largest_free_range);
            metadata.write(KBox::into_raw(mount).cast());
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
    old_path: [u64; WALK_PAGES],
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
            mount.with_write_scratch(WALK_PAGES + 1 + INDEXED_METADATA_BATCH_PAGES, |mount, scratch| {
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
        let repack = update_times && !mounted_inode.fits_timestamps();
        // SAFETY: The validation policy is immutable while mounted.
        let cached_policy = unsafe { cfs_indexed_cache_namespace_leaves() };
        let acl_mode_changed = mount.enforce_acl && inode.mode & 0o777 != mode & 0o777
            && (!cached_policy || cached_access_mode(mount, number).is_some());
        let full_validation = repack || acl_mode_changed;
        mount.with_write_scratch(WALK_PAGES + INDEXED_METADATA_BATCH_PAGES, |mount, scratch| {
            let (_, gaps) = mount.allocator.as_ref().ok_or(EROFS)?;
            let current = mount.checkpoint;
            let sequence = current.sequence.checked_add(1).ok_or(ENOSPC)?;
            let (pages, staging) = scratch.bytes_mut().as_chunks_mut::<PAGE>().0.split_at_mut(WALK_PAGES);
            let staging = &mut staging[..INDEXED_METADATA_BATCH_PAGES];
            let mut batch = if full_validation {
                IndexedWriteBatch::from_storage(IndexedBatchStorage::Borrowed(staging), None)?
            } else {
                let bytes = usize::from(mount.inode_height) * PAGE;
                let buffer = match mount.attribute_staging.take() {
                    Some(buffer) if buffer.bytes().len() >= bytes => buffer,
                    _ => Buffer::new(bytes)?,
                };
                IndexedWriteBatch::from_storage(IndexedBatchStorage::Owned(buffer), None)?
            };
            let mut free = gaps.iter().cloned().flat_map(extent_wire::page_offsets);
            let geometry = current.geometry()?;
            let edit = |inode: &mut InodeRecord| {
                inode.mode = (inode.mode & !0o3777) | mode;
                inode.uid = uid;
                inode.gid = gid;
                inode.atime_ns = atime_ns;
                inode.mtime_ns = mtime_ns;
                inode.ctime_ns = ctime_ns;
            };
            let mut old_path = [0; WALK_PAGES];
            let mut path_len = 0;
            let inode_root = edit_inode_tree(
                mount,
                geometry,
                number,
                update_times,
                edit,
                pages,
                |offset, page| {
                    if !full_validation {
                        *old_path.get_mut(path_len).ok_or(euclean())? = offset;
                        path_len += 1;
                    }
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
                if path_len != batch.count {
                    return Err(euclean());
                }
                let stage = KBox::new(IndexedAttributeStage {
                    old_path,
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
    validate_changed_path: bool,
    prepared: *mut *mut IndexedUpdate,
) -> i32 {
    // SAFETY: C transfers the unique staged allocation back even if I/O failed.
    let mut staged = unsafe { KBox::from_raw(staged) };
    // SAFETY: C reacquired the exclusive snapshot lock and still owns the checkpoint slot.
    let mount = unsafe { &mut *metadata.cast::<IndexedMount>() };
    let result = if write_status != 0 {
        Err(kernel::error::Error::from_errno(write_status))
    } else {
        mount.with_write_scratch(WALK_PAGES, |mount, scratch| {
            // SAFETY: The completed writes and reserved blocks still belong to this transaction.
            unsafe { prepare_indexed_attrs(sb, mount, &staged, validate_changed_path, scratch, prepared) }
        })
    };
    // The staged pages are no longer needed after validation or an I/O error.
    // Each queued page is overwritten before the next submission.
    let storage = core::mem::replace(&mut staged.batch.staged, IndexedBatchStorage::Borrowed(&mut []));
    if let IndexedBatchStorage::Owned(buffer) = storage {
        mount.attribute_staging = Some(buffer);
    }
    result.map_or_else(|error| error.to_errno(), |()| 1)
}

// SAFETY: The caller pins the device and serializes validation and publication.
unsafe fn verify_retained_claims(
    sb: *mut c_void,
    next: &PagedClaims,
    current: &PagedClaims,
    capacity: u64,
    delta: Option<&ClaimDelta>,
    current_gaps: Option<&PagedGaps>,
    segments: &ClaimSegments,
) -> Result<(PagedSpace, PagedGaps, Option<PagedGaps>)> {
    let started = super::monotonic::now_ns();
    let mut used_delta = false;
    let mut build = || -> Result<_> {
        if let Some(delta) = delta {
            let mut initial = PagedGaps::new();
            let predecessor = if let Some(gaps) = current_gaps {
                gaps
            } else {
                if !segments.0.is_empty() {
                    return Err(euclean());
                }
                merge_paged_claims(current, &[], capacity, |gap| {
                    initial.push(gap, GFP_KERNEL)?;
                    Ok(())
                })?;
                &initial
            };
            if let Some(result) = merge_retained_gaps(predecessor, |claim| segments.lookup(&current.sorted, claim.offset)
                .is_some_and(|old| claim.same_allocation(old)), delta, next.payload, capacity)? {
                used_delta = true;
                return Ok(result);
            }
        }
        let mut materialized = KVVec::new();
        let previous = if segments.0.is_empty() {
            &current.sorted[..]
        } else {
            materialized.reserve(segments.len(&current.sorted), GFP_KERNEL)?;
            segments.runs(&current.sorted, |run| {
                materialized.extend_from_slice(run, GFP_KERNEL)?;
                Ok(())
            })?;
            &materialized[..]
        };
        let mut gaps = PagedGaps::new();
        let space = merge_paged_claims(next, previous, capacity, |gap| {
            gaps.push(gap, GFP_KERNEL)?;
            Ok(())
        })?;
        Ok((space, gaps, None))
    };
    let result = build();
    // SAFETY: The caller keeps the superblock pinned.
    unsafe { super::cfs_account_indexed_retained_merge(sb, started, used_delta) };
    result
}

// The predecessor map describes one verified root. Subtracting new
// allocations gives the free space for both retained roots. Adding back
// the predecessor-only allocations gives the successor's single-root map.
fn merge_retained_gaps(
    predecessor: &[core::ops::Range<u64>],
    shared_allocation: impl Fn(&PagedClaim) -> bool,
    delta: &ClaimDelta,
    payload: extent_wire::PayloadTotals,
    capacity: u64,
) -> Result<Option<(PagedSpace, PagedGaps, Option<PagedGaps>)>> {
    merge_retained_gaps_with_spare(predecessor, shared_allocation, delta, payload, capacity, Default::default(), false, None)
}

fn reserve_gap_growth(gaps: &mut PagedGaps, needed: usize) -> Result {
    let headroom = (needed / 32).clamp(32, 4096);
    gaps.reserve(needed.saturating_add(headroom), GFP_KERNEL)
        .or_else(|_| gaps.reserve(needed, GFP_KERNEL))?;
    Ok(())
}

fn merge_retained_gaps_with_spare(
    predecessor: &[core::ops::Range<u64>],
    shared_allocation: impl Fn(&PagedClaim) -> bool,
    delta: &ClaimDelta,
    payload: extent_wire::PayloadTotals,
    capacity: u64,
    (mut retained, mut successor): (PagedGaps, PagedGaps),
    defer_copy: bool,
    predecessor_free: Option<u64>,
) -> Result<Option<(PagedSpace, PagedGaps, Option<PagedGaps>)>> {
    let capacity_needed = predecessor.len().checked_add(delta.added.len()).ok_or(EOVERFLOW)?;
    if retained.capacity() < capacity_needed {
        if predecessor.len() >= 1024 {
            reserve_gap_growth(&mut retained, capacity_needed)?;
        } else {
            retained = PagedGaps::with_capacity(capacity_needed, GFP_KERNEL)?;
        }
    }
    let mut space = PagedSpace {
        payload,
        retained_payload_bytes: delta.retained_payload_bytes,
        retained_metadata_bytes: delta.retained_metadata_bytes,
        ..PagedSpace::default()
    };
    let add_gap = |retained: &mut PagedGaps, space: &mut PagedSpace, gap: core::ops::Range<u64>| -> Result {
        if !gap.is_empty() {
            if predecessor_free.is_none() {
                space.add_gap(gap.end - gap.start);
            }
            retained.push(gap, GFP_KERNEL)?;
        }
        Ok(())
    };
    let mut additions = delta.added.iter().filter(|claim| {
        delta.shared_offsets.binary_search(&claim.offset).is_err()
    }).peekable();
    let mut previous_added_end = START;
    let mut newly_allocated = 0;
    for claim in &delta.added {
        if claim.offset < previous_added_end || claim.end() > capacity {
            return Err(euclean());
        }
        previous_added_end = claim.end();
        if delta.shared_offsets.binary_search(&claim.offset).is_ok() {
            if !shared_allocation(claim) {
                return Ok(None);
            }
        } else {
            newly_allocated += claim.end() - claim.offset;
        }
    }
    // Untouched gaps are already validated and can be copied in runs.
    let mut gaps = predecessor;
    while !gaps.is_empty() {
        let count = additions.peek().map_or(gaps.len(), |claim| {
            gaps.partition_point(|gap| gap.end <= claim.offset)
        });
        let (untouched, rest) = gaps.split_at(count);
        if predecessor_free.is_none() {
            for gap in untouched {
                space.add_gap(gap.end - gap.start);
            }
        }
        retained.extend_from_slice(untouched, GFP_KERNEL)?;
        let Some((gap, remainder)) = rest.split_first() else { break };
        gaps = remainder;
        let mut start = gap.start;
        while let Some(claim) = additions.peek().filter(|claim| claim.offset < gap.end) {
            if claim.offset < start || claim.end() > gap.end {
                return Ok(None);
            }
            add_gap(&mut retained, &mut space, start..claim.offset)?;
            start = claim.end();
            additions.next();
        }
        add_gap(&mut retained, &mut space, start..gap.end)?;
    }
    if additions.next().is_some() {
        return Ok(None);
    }

    if let Some(predecessor_free) = predecessor_free {
        // The validated additions are disjoint and each occupies a predecessor gap.
        let free = predecessor_free.checked_sub(newly_allocated).ok_or(euclean())?;
        let tail = retained.last().map_or(0, |gap| gap.end - gap.start);
        if tail >= free.checked_sub(tail).ok_or(euclean())? {
            // All other gaps together are no longer than the final range.
            space.free_bytes = free;
            space.free_ranges = retained.len() as u64;
            space.largest_free_range = tail;
        } else {
            for gap in &retained {
                space.add_gap(gap.end - gap.start);
            }
        }
    }

    let capacity_needed = retained.len().checked_add(delta.retired.len()).ok_or(EOVERFLOW)?;
    if successor.capacity() < capacity_needed {
        if predecessor.len() >= 1024 {
            reserve_gap_growth(&mut successor, capacity_needed)?;
        } else {
            successor = PagedGaps::with_capacity(capacity_needed, GFP_KERNEL)?;
        }
    }
    if defer_copy {
        // Validate every retired range before publishing. The worker only
        // materializes the already-validated union in the reserved buffer.
        let mut previous_end = 0;
        for range in &delta.retired {
            let at = retained.partition_point(|gap| gap.end <= range.start);
            if range.start < previous_end || range.is_empty()
                || retained.get(at).is_some_and(|gap| gap.start < range.end)
            {
                return Err(euclean());
            }
            previous_end = range.end;
        }
        return Ok(Some((space, retained, Some(successor))));
    }
    let cache = copy_successor_gaps(&retained, &delta.retired, successor)?;
    Ok(Some((space, retained, cache)))
}

fn copy_successor_gaps(
    retained: &[core::ops::Range<u64>],
    retired: &[core::ops::Range<u64>],
    mut successor: PagedGaps,
) -> Result<Option<PagedGaps>> {
    // Only the first gap in each run can join a preceding retired range.
    let mut gaps = retained;
    for range in retired {
        let count = gaps.partition_point(|gap| gap.start < range.start);
        let (untouched, remaining) = gaps.split_at(count);
        if let Some((first, rest)) = untouched.split_first() {
            extend_free_gap(&mut successor, first.clone())?;
            successor.extend_from_slice(rest, GFP_KERNEL)?;
        }
        extend_free_gap(&mut successor, range.clone())?;
        gaps = remaining;
    }
    if let Some((first, rest)) = gaps.split_first() {
        extend_free_gap(&mut successor, first.clone())?;
        successor.extend_from_slice(rest, GFP_KERNEL)?;
    }
    // The auxiliary map is optional for heavily fragmented volumes.
    Ok((successor.len() <= MAX_CACHED_RANGES).then_some(successor))
}

fn extend_free_gap(gaps: &mut PagedGaps, range: core::ops::Range<u64>) -> Result {
    if let Some(last) = gaps.last_mut() {
        if last.end > range.start {
            return Err(euclean());
        }
        if last.end == range.start {
            last.end = range.end;
            return Ok(());
        }
    }
    gaps.push(range, GFP_KERNEL)?;
    Ok(())
}

// The inode editor stages a same-shape replacement, with old pages visited
// root-first and new pages emitted leaf-first. All other references remain
// in previously verified, immutable pages.
fn validate_indexed_attr_path(
    sb: *mut c_void,
    mount: &IndexedMount,
    staged: &IndexedAttributeStage,
    edited: usize,
    scratch: &mut Buffer,
) -> Result<(KVVec<PagedClaim>, u64)> {
    let count = staged.batch.count;
    let old_leaf = mount.inodes[edited].leaf();
    let old_path = staged.old_path.get(..count).ok_or(euclean())?;
    let new_path = staged.batch.offsets.get(..count).ok_or(euclean())?;
    let pages = staged.batch.staged.pages().get(..count).ok_or(euclean())?;
    if old_path.first() != Some(&mount.checkpoint.inode_root)
        || old_path.last() != Some(&old_leaf)
        || new_path.last() != Some(&staged.next.inode_root)
    {
        return Err(euclean());
    }

    let new_leaf = InodeLeaf::decode(&pages[0], new_path[0], START, staged.next.capacity)
        .map_err(|_| euclean())?;
    verify_inode_leaf_edit(&mount.inodes, edited, staged.expected, &new_leaf)?;
    verify_indexed_attr_readback(sb, staged, scratch)?;
    Ok((replace_inode_page_claims(&mount.inode_pages, old_path, new_path, KVVec::new())?, new_path[0]))
}

fn verify_indexed_attr_readback(
    sb: *mut c_void,
    staged: &IndexedAttributeStage,
    scratch: &mut Buffer,
) -> Result {
    let count = staged.batch.count;
    let offsets = staged.batch.offsets.get(..count).ok_or(euclean())?;
    let pages = staged.batch.staged.pages().get(..count).ok_or(euclean())?;
    let readback = scratch.bytes_mut().get_mut(..PAGE).ok_or(euclean())?;
    for (&offset, page) in offsets.iter().zip(pages) {
        // SAFETY: The transaction pins the device and owns the readback buffer.
        kernel::error::to_result(unsafe { cfs_read_bytes(sb, offset, readback.as_mut_ptr(), PAGE) })?;
        if readback != page {
            return Err(euclean());
        }
    }
    Ok(())
}

// SAFETY: The caller pins the device, serializes staging, and lends the output.
unsafe fn prepare_indexed_attrs(
    sb: *mut c_void,
    mount: &mut IndexedMount,
    staged: &IndexedAttributeStage,
    validate_changed_path: bool,
    scratch: &mut Buffer,
    prepared: *mut *mut IndexedUpdate,
) -> Result {
    if validate_changed_path && mount.current_gaps.is_some() && mount.claim_segments.0.len() < 128 {
        verify_indexed_attr_readback(sb, staged, scratch)?;
        // SAFETY: The caller pins the device and owns the checkpoint slot.
        if unsafe { stage_local_inode_metadata(sb, mount, staged.next, None, staged.expected, scratch, prepared) }? {
            return Ok(());
        }
    }
    mount.flatten_claim_segments(sb)?;
    let current = mount.checkpoint;
    let (next, expected) = (staged.next, staged.expected);
    let edited = mount.inode_index(expected.number)?;
    let old_leaf = mount.inodes[edited].leaf();
    let mut new_leaf = None;
    let (current_claims, _) = mount.allocator.as_ref().ok_or(EROFS)?;
    let geometry = next.geometry()?;
    let mut claim_cache = core::mem::take(&mut mount.claim_cache);
    let started = super::monotonic::now_ns();
    let checked = (|| -> Result<_> {
        let mut inode_pages = if validate_changed_path {
            let (pages, leaf) = validate_indexed_attr_path(sb, mount, staged, edited, scratch)?;
            new_leaf = Some(leaf);
            pages
        } else {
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
                            if record != wanted || leaf.fits_timestamps() != cached.fits_timestamps() {
                                return Err(euclean());
                            }
                            if cached.leaf() == old_leaf {
                                if *new_leaf.get_or_insert(address) != address {
                                    return Err(euclean());
                                }
                            } else if cached.leaf() != address {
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
            inode_pages
        };
        sort_paged_claims(&mut inode_pages);
        let expected_claims = current_claims.sorted.len()
            .checked_sub(mount.inode_pages.len()).ok_or(euclean())?
            .checked_add(inode_pages.len()).ok_or(EOVERFLOW)?;
        // SAFETY: The pinned predecessor stays separate from the spare output map.
        let sorted = unsafe { reserve_claim_map(sb, Some(&mut claim_cache), expected_claims) }?;
        let mut claims = PagedClaims { sorted, payload: current_claims.payload };
        let mut delta = ClaimDelta::default();
        merge_verified_claims(
            &[],
            current_claims,
            &mount.inode_pages,
            &[],
            &inode_pages,
            validate_changed_path.then_some(&mut delta),
            None,
            false,
            |run| {
                claims.sorted.extend_from_slice(run, GFP_KERNEL)?;
                Ok(())
            },
        )?;
        if claims.sorted.len() != expected_claims {
            return Err(euclean());
        }
        // SAFETY: The device is pinned for checkpoint validation.
        let (space, gaps, current_gaps) =
            unsafe { verify_retained_claims(sb, &claims, current_claims, next.capacity, validate_changed_path.then_some(&delta), mount.current_gaps.as_ref(), &mount.claim_segments) }?;
        Ok((claims, gaps, current_gaps, space, inode_pages))
    })();
    // SAFETY: The caller pins the device until accounting and publication complete.
    unsafe { super::cfs_account_indexed_checkpoint(sb, started, true) };
    mount.claim_cache = claim_cache;
    let (claims, gaps, current_gaps, space, inode_pages) = checked?;
    let new_leaf = new_leaf.ok_or(euclean())?;
    let staged = KBox::new(IndexedUpdate {
        current,
        next,
        attribute_roots: mount.attribute_root.map(|root| (root, root)),
        changes: IndexedChanges::Attributes(IndexedAttributeEdits {
            inode_path: KVVec::new(),
            edited, new_leaf, appended_leaf: false, expected, inode_pages: InodePageClaims::Full(inode_pages), claims: Some(claims), gaps, current_gaps, space,
        }),
        slot: mount.take_checkpoint_slot()?,
        deferred_chunks: 0,
        deferred_bytes: 0,
    }, GFP_KERNEL)?;
    // SAFETY: The caller owns the exclusive output slot and takes ownership.
    unsafe { prepared.write(KBox::into_raw(staged)) };
    Ok(())
}

fn verify_reused_attribute_owners(mount: &IndexedMount, owners: &[AttributeOwner]) -> Result {
    // Sparse owners need at most a logarithmic lookup each. For dense
    // ownership, both inputs are sorted, so scan the inode table once.
    let probes = mount.inodes.len().max(1).ilog2() as usize + 1;
    let sparse = owners.len().saturating_mul(probes) < mount.inodes.len();
    let mut inodes = mount.inodes.iter().peekable();
    for owner in owners {
        let mode = if sparse {
            mount.inode(owner.inode)?.mode
        } else {
            while inodes.peek().is_some_and(|inode| inode.record.number < owner.inode) {
                inodes.next();
            }
            inodes.next().filter(|inode| inode.record.number == owner.inode)
                .ok_or(euclean())?.record.mode
        };
        if mode & 0o170000 != owner.kind
            || owner.access_mode.is_some_and(|bits| mode & 0o777 != bits)
        {
            return Err(euclean());
        }
    }
    Ok(())
}

// SAFETY: The device and current snapshot stay pinned through validation.
unsafe fn validate_indexed_update(
    sb: *mut c_void,
    mount: &mut IndexedMount,
    next: IndexedCheckpoint,
    attribute_root: Option<u64>,
    extent_edits: &[IndexedExtentEdit],
    allow_link_delta: bool,
    scratch: &mut Buffer,
) -> Result<KBox<IndexedMount>> {
    let current = mount.checkpoint;
    if mount.attribute_root.is_some() != attribute_root.is_some() {
        return Err(euclean());
    }
    let mut claim_cache = core::mem::take(&mut mount.claim_cache);
    let namespace_scratch = core::mem::take(&mut mount.namespace_scratch);
    let spare_inodes = core::mem::take(&mut mount.spare_inodes);
    let spare_directory = if next.directory_root == current.directory_root {
        Default::default()
    } else {
        core::mem::take(&mut mount.spare_directory)
    };
    let started = super::monotonic::now_ns();
    let checked = (|| -> Result<KBox<IndexedMount>> {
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
        let extent_root_unchanged = next.extent_root == current.extent_root;
        let verified_mount = (next.capacity == current.capacity
            && (extent_root_unchanged || (!full_attribute_walk && !extent_edits.is_empty())))
            .then_some(&*mount);
        // Namespace pages can remain immutable even when the extent or
        // attribute changes force a fresh allocation census.
        let prior_namespace = (next.capacity == current.capacity).then_some(&*mount);
        let pages = scratch.bytes_mut().as_chunks_mut::<PAGE>().0;
        // Reused attribute claims are copied with their predecessor. A full
        // attribute or extent census must use the general overlap check.
        let mut delta = ClaimDelta::default();
        let use_delta = !full_attribute_walk && verified_mount.is_some()
            && unsafe { cfs_indexed_cache_namespace_leaves() };
        let tracked_edits = if full_attribute_walk { &[] } else { extent_edits };
        let (mut updated, mut claims) =
            load_namespace(
                sb, next, true, true, verified_mount, prior_namespace,
                tracked_edits, allow_link_delta, false, Some(&mut claim_cache), namespace_scratch, use_delta.then_some(&mut delta), spare_inodes, spare_directory, pages,
            )?;
        if reuse_attributes {
            // Check the assumptions that make the existing owners and ACL
            // mode validation applicable to the next checkpoint.
            verify_reused_attribute_owners(&updated, &mount.attribute_owners)?;
            updated.attribute_root = attribute_root;
            updated.enforce_acl = mount.enforce_acl;
        } else {
            if verified_mount.is_some() && mount.attribute_root.is_some_and(|root| root != 0) {
                // The namespace merge carried the verified predecessor claims.
                // Remove only its attribute allocations before checking the new tree.
                let mut kept = 0;
                for index in 0..claims.sorted.len() {
                    let claim = claims.sorted[index];
                    let kind = claim.node_kind();
                    if kind != Index::Attribute as u32 && kind != ATTRIBUTE_VALUE_CLAIM {
                        if kept != index {
                            claims.sorted[kept] = claim;
                        }
                        kept += 1;
                    }
                }
                claims.sorted.truncate(kept);
            }
            load_attribute_claims(sb, attribute_root, mount.enforce_acl, &mut updated, &mut claims, pages)?;
            verify_retained_attribute_values(&updated.attribute_allocations, &mount.attribute_allocations)?;
        }
        if updated.claim_segments.0.is_empty() {
            // SAFETY: The device is pinned for checkpoint validation.
            let (space, gaps, current_gaps) =
                unsafe { verify_retained_claims(sb, &claims, current_claims, next.capacity, use_delta.then_some(&delta), mount.current_gaps.as_ref(), &mount.claim_segments) }?;
            updated.space = space;
            updated.allocator = Some((claims, gaps));
            updated.current_gaps = current_gaps;
        } else {
            // Reserve all descriptors before publication. The predecessor's
            // rows stay unchanged until the durable checkpoint is installed.
            mount.claim_segments.0.reserve(updated.claim_segments.0.len(), GFP_KERNEL)?;
            let (staged, _) = updated.allocator.as_mut().ok_or(euclean())?;
            staged.payload = claims.payload;
        }
        if updated.totals.is_none() {
            updated.update_totals();
        }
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

unsafe extern "C" {
    fn cfs_indexed_claim_cache_bytes() -> usize;
}

fn recycle_claim_map(cache: &mut KVVec<PagedClaim>, mut old: KVVec<PagedClaim>) {
    // SAFETY: The budget is immutable after module load.
    let limit = unsafe { cfs_indexed_claim_cache_bytes() } / core::mem::size_of::<PagedClaim>();
    if old.capacity() <= limit && old.capacity() > cache.capacity() {
        old.truncate(0);
        *cache = old;
    }
}

fn apply_indexed_update(mount: &mut IndexedMount, mut updated: KBox<IndexedMount>) {
    if updated.attribute_root == mount.attribute_root {
        // The immutable tree keeps the same external value owners.
        updated.attribute_allocations = core::mem::take(&mut mount.attribute_allocations);
        updated.attribute_owners = core::mem::take(&mut mount.attribute_owners);
        updated.attribute_pages = core::mem::take(&mut mount.attribute_pages);
    }
    if updated.checkpoint.directory_root == mount.checkpoint.directory_root {
        // A staged update can validate an unchanged tree using borrowed
        // entries. Move their storage only after the checkpoint is durable.
        updated.entries = core::mem::take(&mut mount.entries);
        updated.directory_sections = core::mem::take(&mut mount.directory_sections);
        updated.names = core::mem::take(&mut mount.names);
        core::mem::swap(&mut updated.directory_branches, &mut mount.directory_branches);
        updated.spare_directory = core::mem::take(&mut mount.spare_directory);
        updated.spare_directory_sections = core::mem::take(&mut mount.spare_directory_sections);
    } else if !mount.directory_sections.is_empty() {
        // Only a durable replacement can recycle the preceding sections.
        let bytes = mount.directory_sections.iter().fold(0usize, |bytes, section| {
            bytes.saturating_add(section.rows.capacity().saturating_mul(size_of::<Name>()))
                .saturating_add(section.names.capacity())
        });
        if bytes <= DIRECTORY_SPARE_MAX_BYTES {
            updated.spare_directory_sections = core::mem::take(&mut mount.directory_sections);
        }
        updated.spare_directory.matches.truncate(0);
    } else {
        // The preceding directory rows can become scratch only after commit.
        let entries_bytes = mount.entries.capacity().saturating_mul(size_of::<Name>());
        if entries_bytes.saturating_add(mount.names.capacity()) <= DIRECTORY_SPARE_MAX_BYTES {
            if updated.spare_directory.matches.is_empty() {
                mount.entries.truncate(0);
                mount.names.truncate(0);
            }
            updated.spare_directory.entries = core::mem::take(&mut mount.entries);
            updated.spare_directory.names = core::mem::take(&mut mount.names);
        } else {
            updated.spare_directory.matches.truncate(0);
        }
    }
    // The old table can be recycled only after durable publication. Cap
    // idle memory per mount and let an oversized table drop normally.
    if mount.inodes.capacity() <= INODE_SPARE_MAX_BYTES / size_of::<MountedInode>() {
        let matches = core::mem::take(&mut updated.next_spare_matches);
        if matches.is_empty() {
            mount.inodes.truncate(0);
        }
        updated.spare_inodes = SpareInodes {
            rows: core::mem::take(&mut mount.inodes),
            matches,
            sequence: updated.checkpoint.sequence,
        };
    }
    updated.spare_inode_pages = core::mem::take(&mut mount.spare_inode_pages);
    updated.spare_directory_pages = core::mem::take(&mut mount.spare_directory_pages);
    updated.claim_cache = core::mem::take(&mut mount.claim_cache);
    if !updated.claim_segments.0.is_empty() {
        let (old, _) = mount.allocator.take().expect("verified indexed allocator");
        let (next, _) = updated.allocator.as_mut().expect("staged indexed allocator");
        next.sorted = old.sorted;
        let patch = core::mem::take(&mut updated.claim_segments.0);
        updated.claim_segments.0 = core::mem::take(&mut mount.claim_segments.0);
        updated.claim_segments.publish(patch);
    } else if let Some((claims, _)) = mount.allocator.take() {
        recycle_claim_map(&mut updated.claim_cache, claims.sorted);
    }
    updated.encoder = core::mem::take(&mut mount.encoder);
    updated.encode_output = mount.encode_output.take();
    updated.write_scratch = mount.write_scratch.take();
    updated.attribute_staging = mount.attribute_staging.take();
    if updated.recompressible_offsets.is_none() {
        updated.recompressible_offsets = mount.recompressible_offsets.take();
    }
    *mount = KBox::into_inner(updated);
}

unsafe extern "C" {
    fn cfs_indexed_ordered_slot(sb: *mut c_void) -> bool;
    fn cfs_write_ordered_slot(sb: *mut c_void, offset: u64, page: *const u8) -> i32;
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
    // SAFETY: The live device is pinned for this publication.
    let ordered = unsafe { cfs_indexed_ordered_slot(sb) };
    let write = |offset, page: &[u8; PAGE]| {
        if ordered {
            // SAFETY: The device and full checkpoint page stay live until
            // the ordered slot write completes.
            kernel::error::to_result(unsafe { cfs_write_ordered_slot(sb, offset, page.as_ptr()) })
        } else {
            io.write(offset, page)
        }
    };
    let flush = || {
        if ordered {
            // The slot request supplies both durability barriers.
            return Ok(());
        }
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

enum InodePageClaims {
    Full(KVVec<PagedClaim>),
    Patch(NamespaceClaimEdit),
}

struct IndexedAttributeEdits {
    inode_path: KVVec<u64>,
    edited: usize,
    new_leaf: u64,
    appended_leaf: bool,
    expected: InodeRecord,
    inode_pages: InodePageClaims,
    claims: Option<PagedClaims>,
    gaps: PagedGaps,
    current_gaps: Option<PagedGaps>,
    space: PagedSpace,
}

struct IndexedWriteEdits {
    gap_copy: Option<PagedGaps>,
    parent_fixups: KVVec<(usize, core::num::NonZeroU32)>,
    claim_patch: KVVec<ClaimSegment>,
    inode: MountedInode,
    kind: InodeDeltaKind,
    metadata: IndexedAttributeEdits,
    totals: Option<(u64, u64)>,
    orphan_bytes: u64,
    candidates: Option<SortedIndexEdit<u64>>,
}

enum IndexedChanges {
    Replace(KBox<IndexedMount>),
    Attributes(IndexedAttributeEdits),
    LocalMetadata {
        metadata: IndexedAttributeEdits,
        tree: Option<VerifiedAttributeTree>,
        patch: KVVec<ClaimSegment>,
    },
    Write(IndexedWriteEdits),
    NameEdit(LocalNameEdit),
    Reclaim { gaps: PagedGaps, space: PagedSpace },
}

fn declared_extent_removal_invalid(
    first: u32,
    last: u32,
    tail: Option<(u64, u64)>,
    shrink: bool,
    prior: &MountedInode,
    expected: InodeRecord,
    edits: &[IndexedExtentEdit],
) -> bool {
    let chunk = format::CHUNK as u64;
    let size_valid = if shrink {
        tail.is_some_and(|(cutoff, _)| cutoff == expected.size)
            && expected.size < prior.record.size
    } else {
        expected.size == prior.record.size
    };
    if first > last || !size_valid || edits.is_empty() {
        return true;
    }
    if let Some((cutoff, surviving_end)) = tail {
        let last_mapping = edits.iter().rfind(|edit| edit.payload.is_none()).and_then(|edit| edit.replaced)
            .and_then(|claim| claim.as_payload());
        if cutoff.div_ceil(chunk) != u64::from(first) || cutoff > expected.size
            || surviving_end > cutoff || last != u32::MAX
            || last_mapping.is_none_or(|(key, extent)| {
                u64::from(key.1) * chunk + u64::from(extent.visible) != prior.payload_end
            })
        {
            return true;
        }
    } else if (u64::from(last) + 1) * chunk >= prior.payload_end {
        return true;
    }
    let mut previous = None;
    edits.iter().enumerate().any(|(index, edit)| {
        let Some(old) = edit.replaced else { return true };
        let Some((key, _)) = old.as_payload() else { return true };
        if let Some(clipped) = edit.payload {
            let Some((_, extent)) = clipped.as_payload() else { return true };
            let Some((cutoff, surviving_end)) = tail else { return true };
            return index + 1 != edits.len() || key.0 != expected.number
                || key.1.checked_add(1) != Some(first)
                || !clipped.same_allocation(&old)
                || clipped.visible >= old.visible
                || u64::from(key.1) * chunk + u64::from(extent.visible) != cutoff
                || surviving_end != cutoff
                || !edit.reservation.payload_range().is_empty();
        }
        let out_of_order = previous.replace(key).is_some_and(|old| old >= key);
        out_of_order || key.0 != expected.number || !(first..=last).contains(&key.1)
            || !edit.reservation.payload_range().is_empty()
    })
}

// SAFETY: The caller pins the device and holds the checkpoint slot and snapshot lock.
unsafe fn prepare_indexed_write_delta(
    sb: *mut c_void,
    mount: &mut IndexedMount,
    next: IndexedCheckpoint,
    expected: InodeRecord,
    edits: &[IndexedExtentEdit],
    kind: InodeDeltaKind,
    scratch: &mut Buffer,
) -> Result<IndexedWriteEdits> {
    let started = super::monotonic::now_ns();
    let checked = (|| -> Result<_> {
        let current = mount.checkpoint;
        let next_inode = if kind == InodeDeltaKind::Append {
            if expected.number != current.next_inode || expected.mode & 0o170000 != 0o100000
                || expected.links != 0 || expected.size != 0 || expected.allocated != 0
                || !edits.is_empty()
            {
                return Err(euclean());
            }
            current.next_inode.checked_add(1).ok_or(euclean())?
        } else {
            current.next_inode
        };
        if next.directory_root != current.directory_root
            || next.next_inode != next_inode
            || next.capacity != current.capacity
            || (edits.is_empty() && next.extent_root != current.extent_root)
        {
            return Err(euclean());
        }
        let verified = verify_indexed_write_inode(
            sb, WriteInodeView::from(&*mount), next, expected, kind, scratch.bytes_mut().as_chunks_mut::<PAGE>().0,
        )?;
        let prior = if kind == InodeDeltaKind::Append {
            mount.inodes.reserve(1, GFP_KERNEL)?;
            mount.orphan_numbers.reserve(1, GFP_KERNEL)?;
            mount.orphans.inodes.checked_add(1).ok_or(euclean())?;
            mounted_inode(next, expected, verified.leaf, true)?
        } else {
            mount.inodes[verified.index]
        };
        let retire = kind == InodeDeltaKind::Retire;
        if retire
            && (expected != prior.record || prior.links != 0
                || (edits.is_empty() && (prior.record.allocated != 0 || prior.payload_end != 0))
                || edits.iter().any(|edit| edit.payload.is_some())
                || (!edits.is_empty() && edits.len() as u64 != prior.payload.raw + prior.payload.zstd)
                || !local_inode_retirement(mount, verified.index)
                || mount.orphan_numbers.binary_search(&expected.number).is_err()
                || mount.orphans.inodes == 0)
        {
            return Err(euclean());
        }
        let mut inode = prior;
        // Verify the delta preserves inode identity, namespace and ACL inputs.
        inode.record = InodeRecord {
            size: expected.size, allocated: expected.allocated,
            mtime_ns: expected.mtime_ns, ctime_ns: expected.ctime_ns, ..prior.record
        };
        if inode.record != expected {
            return Err(euclean());
        }
        let size = if retire { 0 } else { expected.size };
        let punch_all = kind == InodeDeltaKind::PunchAll;
        if punch_all && (expected.size != prior.record.size || expected.allocated != 0
            || prior.payload_end == 0 || edits.is_empty())
        {
            return Err(euclean());
        }
        if let InodeDeltaKind::RemoveRange { first, last, tail, shrink } = kind {
            if declared_extent_removal_invalid(first, last, tail, shrink, &prior, expected, edits) {
                return Err(euclean());
            }
            if let Some((_, end)) = tail {
                inode.payload_end = end;
            }
        }
        let payload_limit = match kind {
            InodeDeltaKind::PunchAll => 0,
            InodeDeltaKind::PunchLast { start, end } => {
                if expected.size != prior.record.size || start >= prior.payload_end
                    || end < prior.payload_end || !edits.iter().all(|edit| edit.payload.is_some())
                {
                    return Err(euclean());
                }
                start
            }
            _ => size,
        };
        let explicit_range = matches!(kind, InodeDeltaKind::RemoveRange { .. });
        let clipped = !explicit_range && payload_limit < prior.payload_end;
        if clipped && (punch_all || size == 0 && edits.len() > 1) {
            if edits.len() as u64 != prior.payload.raw + prior.payload.zstd {
                return Err(euclean());
            }
            // Each old claim must match the retained map. Count and ordered
            // keys prove this run covers every mapping of the inode.
            let mut previous = None;
            let mut end = 0;
            for edit in edits {
                let (key, extent) = edit.replaced.and_then(|claim| claim.as_payload()).ok_or(euclean())?;
                if key.0 != expected.number || previous.is_some_and(|prior| prior >= key)
                    || edit.payload.is_some() || !edit.reservation.payload_range().is_empty()
                {
                    return Err(euclean());
                }
                previous = Some(key);
                end = u64::from(key.1) * format::CHUNK as u64 + u64::from(extent.visible);
            }
            if end != prior.payload_end {
                return Err(euclean());
            }
            inode.payload_end = 0;
        } else if clipped {
            let [edit] = edits else { return Err(euclean()) };
            let old = edit.replaced.ok_or(euclean())?;
            let (key, old_extent) = old.as_payload().ok_or(euclean())?;
            let base = u64::from(key.1) * format::CHUNK as u64;
            if !edit.reservation.payload_range().is_empty()
                || key.0 != expected.number
                || base + u64::from(old_extent.visible) != prior.payload_end
            {
                return Err(euclean());
            }
            if let Some(claim) = edit.payload {
                let (_, extent) = claim.as_payload().ok_or(euclean())?;
                if !claim.same_allocation(&old)
                    || base + u64::from(extent.visible) != payload_limit
                {
                    return Err(euclean());
                }
                inode.payload_end = payload_limit;
            } else {
                if size > base || prior.payload.raw + prior.payload.zstd != 1 {
                    return Err(euclean());
                }
                inode.payload_end = 0;
            }
        } else if !explicit_range && !edits.is_empty() && expected.size < prior.record.size {
            return Err(euclean());
        }
        let appended_leaf = kind == InodeDeltaKind::Append && verified.replaced[verified.height - 1] == 0;
        if appended_leaf {
            mount.inode_branches[0].reserve(1, GFP_KERNEL)?;
        }
        let old_height = verified.height - usize::from(appended_leaf);
        let old_path = &verified.replaced[..old_height];
        let new_height = verified.height - usize::from(verified.leaf == 0);
        let new_path = &verified.added[..new_height];
        let mut removed = [PagedClaim::node(0); WALK_PAGES];
        let mut added = [PagedClaim::node(0); WALK_PAGES];
        for (claim, &offset) in removed.iter_mut().zip(old_path) {
            *claim = PagedClaim::metadata(offset, Index::Inode as u32);
        }
        for (claim, &offset) in added.iter_mut().zip(new_path) {
            *claim = PagedClaim::metadata(offset, Index::Inode as u32);
        }
        let removed = &mut removed[..old_height];
        let added = &mut added[..new_height];
        sort_paged_claims(removed);
        sort_paged_claims(added);
        let inode_pages = NamespaceClaimEdit::prepare(
            &mut mount.inode_pages, removed.iter().copied(), added.iter().copied(),
        )?;

        let (current_claims, _) = mount.allocator.as_ref().ok_or(EROFS)?;
        let mut payload = current_claims.payload;
        for edit in edits {
            let next_extent = edit.payload.map(|claim| claim.as_payload().ok_or(euclean())).transpose()?;
            if let Some(replaced) = edit.replaced {
                let (old_key, old) = replaced.as_payload().ok_or(euclean())?;
                if old_key.0 != expected.number
                    || next_extent.is_some_and(|(key, extent)| {
                        key != old_key || (!clipped && !explicit_range && extent.visible < old.visible)
                    })
                    || (next_extent.is_none() && !clipped && !explicit_range)
                {
                    return Err(euclean());
                }
                let old = extent_wire::PayloadTotals::from_extent(old);
                inode.payload.remove(old)?;
                payload.remove(old)?;
            }
            if let Some((key, extent)) = next_extent {
                if key.0 != expected.number {
                    return Err(euclean());
                }
                payload.add(inode.account_extent(key, extent)?)?;
            }
        }
        let successor_allocated = if retire { 0 } else { expected.allocated };
        if inode.payload.allocated != successor_allocated {
            return Err(euclean());
        }

        let mut claim_patch = KVVec::new();
        let mut segmented = None;
        let mut gap_copy = None;
        let segment_threshold = if next.format == indexed_checkpoint::IndexedFormat::Packed {
            4096
        } else {
            16_384
        };
        if current_claims.sorted.len() >= segment_threshold && mount.claim_segments.0.len() < 128 {
            if let Some(current_gaps) = &mount.current_gaps {
                let started = super::monotonic::now_ns();
                let mut delta = ClaimDelta::default();
                merge_verified_claims(edits, current_claims, removed, &[], added, Some(&mut delta),
                    Some(&mount.claim_segments), true, |_| Ok(()))?;
                // SAFETY: This query only reads the online CPU mask.
                let defer_copy = current_gaps.len() >= 1024 && unsafe { cfs_indexed_can_split_scan() };
                let predecessor_free = if current_gaps.len() >= 1024 {
                    let free = mount.space.free_bytes + mount.space.retained_payload_bytes + mount.space.retained_metadata_bytes;
                    current_gaps.last().filter(|tail| tail.end - tail.start >= free.div_ceil(2))
                        .map(|_| free)
                } else {
                    None
                };
                let retained = merge_retained_gaps_with_spare(current_gaps, |claim| {
                    mount.claim_segments.lookup(&current_claims.sorted, claim.offset)
                        .is_some_and(|old| claim.same_allocation(old))
                }, &delta, payload, next.capacity, core::mem::take(&mut mount.spare_gaps), defer_copy, predecessor_free)?;
                if let Some((space, gaps, Some(next_gaps))) = retained {
                    claim_patch = mount.claim_segments.stage(&current_claims.sorted, &delta)?;
                    mount.claim_segments.0.reserve(claim_patch.len(), GFP_KERNEL)?;
                    if defer_copy {
                        gap_copy = Some(delta.retired);
                    }
                    segmented = Some((None, space, gaps, Some(next_gaps)));
                }
                // SAFETY: The checkpoint validation owns a live device.
                unsafe { super::cfs_account_indexed_claims(sb, started, false) };
            }
        }
        let (claims, space, gaps, current_gaps) = if let Some(segmented) = segmented {
            segmented
        } else {
            mount.flatten_claim_segments(sb)?;
            let (current_claims, _) = mount.allocator.as_ref().ok_or(EROFS)?;
            let mut capacity = current_claims.sorted.len().checked_sub(old_path.len())
                .and_then(|count| count.checked_add(new_path.len())).ok_or(euclean())?;
            for edit in edits {
                capacity = capacity.checked_add(edit.reservation.metadata().len() + usize::from(edit.payload.is_some()))
                    .ok_or(EOVERFLOW)?
                    .checked_sub(edit.obsolete_count + usize::from(edit.replaced.is_some()))
                    .ok_or(euclean())?;
            }
            // SAFETY: The validation pass pins the device and borrows the spare map exclusively.
            let sorted = unsafe { reserve_claim_map(sb, Some(&mut mount.claim_cache), capacity) }?;
            let mut claims = PagedClaims { sorted, payload };
            let merge_start = super::monotonic::now_ns();
            let mut delta = ClaimDelta::default();
            let merged = merge_verified_claims(edits, current_claims, removed, &[], added, Some(&mut delta), None, false, |run| {
                claims.sorted.extend_from_slice(run, GFP_KERNEL)?;
                Ok(())
            });
            // SAFETY: The superblock is pinned for validation.
            unsafe { super::cfs_account_indexed_claims(sb, merge_start, false) };
            merged?;
            if claims.sorted.len() != capacity {
                return Err(euclean());
            }
            // SAFETY: The published predecessor and new claims remain pinned until validation ends.
            let (space, gaps, current_gaps) = unsafe { verify_retained_claims(sb, &claims, current_claims, next.capacity, Some(&delta), mount.current_gaps.as_ref(), &mount.claim_segments) }?;
            (Some(claims), space, gaps, current_gaps)
        };
        let (logical, allocated) = mount.totals.ok_or(euclean())?;
        let logical = logical.checked_sub(prior.record.size).ok_or(euclean())?
            .checked_add(size);
        let allocated = allocated.checked_sub(prior.record.allocated).ok_or(euclean())?
            .checked_add(successor_allocated);
        let totals = logical.zip(allocated);
        let orphan_bytes = if inode.links == 0 {
            mount.orphans.allocated_bytes.checked_sub(prior.record.allocated)
                .and_then(|bytes| bytes.checked_add(successor_allocated)).ok_or(euclean())?
        } else {
            mount.orphans.allocated_bytes
        };
        let candidates = update_write_recompress_candidates(mount, edits, inode.links != 0)?;
        if mount.attribute_root.is_some_and(|root| root != 0) {
            // SAFETY: The unchanged attribute tree and its device remain pinned.
            unsafe { super::cfs_account_indexed_attribute_validation(sb, 0, true) };
        }
        let mut inode_path = KVVec::new();
        inode_path.extend_from_slice(new_path, GFP_KERNEL)?;
        Ok(IndexedWriteEdits {
            gap_copy,
            parent_fixups: if retire { retirement_parent_fixups(mount, verified.index)? } else { KVVec::new() },
            claim_patch,
            inode,
            kind,
            metadata: IndexedAttributeEdits {
                inode_path,
                edited: verified.index, new_leaf: verified.leaf, appended_leaf,
                expected, inode_pages: InodePageClaims::Patch(inode_pages), claims, gaps, current_gaps, space,
            },
            totals,
            orphan_bytes,
            candidates,
        })
    })();
    // SAFETY: The superblock stays live through the validation call.
    unsafe { super::cfs_account_indexed_checkpoint(sb, started, true) };
    checked
}

fn update_write_recompress_candidates(
    mount: &mut IndexedMount,
    edits: &[IndexedExtentEdit],
    linked: bool,
) -> Result<Option<SortedIndexEdit<u64>>> {
    // Unlinked inodes and one-block payloads never enter the scan index.
    let candidate = |claim: &PagedClaim| claim.allocated() > PAGE as u64;
    if !linked || edits.iter().all(|edit| {
        edit.payload.as_ref().is_none_or(|claim| !candidate(claim))
            && edit.replaced.as_ref().is_none_or(|claim| !candidate(claim))
    }) {
        return Ok(None);
    }
    let removed = edits.iter().filter_map(|edit| edit.replaced.filter(candidate).map(|claim| claim.offset));
    let added = edits.iter().filter_map(|edit| edit.payload.filter(candidate).map(|claim| claim.offset));
    let prior = mount.recompressible_offsets.as_mut().ok_or(euclean())?;
    SortedIndexEdit::prepare_by(prior, removed, added, |offset| offset).map(Some)
}

fn install_inode_checkpoint(
    mount: &mut IndexedMount,
    next: IndexedCheckpoint,
    attrs: IndexedAttributeEdits,
    appended: Option<MountedInode>,
) {
    let previous_sequence = mount.checkpoint.sequence;
    mount.checkpoint = next;
    match attrs.inode_pages {
        InodePageClaims::Full(pages) => {
            install_namespace_pages(&mut mount.inode_pages, &mut mount.spare_inode_pages, pages);
        }
        InodePageClaims::Patch(patch) => patch.apply(&mut mount.inode_pages),
    }
    let dropped_leaf = attrs.new_leaf == 0 && !attrs.inode_path.is_empty();
    if attrs.inode_path.len() + usize::from(dropped_leaf) == usize::from(mount.inode_height) {
        if dropped_leaf {
            let leaves = &mut mount.inode_branches[0];
            let slot = leaves.binary_search_by_key(&attrs.edited, |leaf| leaf.first_entry)
                .expect("verified retired inode leaf");
            leaves.copy_within(slot + 1.., slot);
            leaves.truncate(leaves.len() - 1);
        }
        for (level, &address) in mount.inode_branches.iter_mut().skip(usize::from(dropped_leaf)).zip(attrs.inode_path.iter().rev()) {
            if attrs.appended_leaf && address == attrs.new_leaf {
                level.push(NamespaceBranch { first_entry: mount.inodes.len(), address }, GFP_KERNEL)
                    .expect("reserved appended inode leaf");
                continue;
            }
            if let Some(slot) = level.partition_point(|branch| branch.first_entry <= attrs.edited).checked_sub(1) {
                level[slot].address = address;
            }
        }
    } else {
        // A full validation without recorded path changes invalidates the
        // branch descriptors. The next walk will rebuild them.
        for level in &mut mount.inode_branches {
            level.truncate(0);
        }
    }
    if appended.is_none() {
        mount.inodes[attrs.edited].record = attrs.expected;
    }
    let leaf = if attrs.appended_leaf { 0..0 } else { inode_leaf_range(mount, attrs.edited) };
    mount.spare_inodes.advance(previous_sequence, next.sequence, leaf.clone());
    if !dropped_leaf {
        for inode in &mut mount.inodes[leaf] {
            inode.set_leaf(attrs.new_leaf);
        }
    }
    if let Some(inode) = appended {
        // Preparation reserved one slot in each vector under the
        // checkpoint slot lock. Publication cannot need an allocation.
        mount.inodes.push(inode, GFP_KERNEL).expect("reserved indexed inode slot");
        mount.orphan_numbers.push(inode.record.number, GFP_KERNEL).expect("reserved indexed orphan slot");
        mount.orphans.inodes += 1;
    }
    let old_gaps = if let Some(claims) = attrs.claims {
        mount.allocator.replace((claims, attrs.gaps)).map(|(old_claims, gaps)| {
            recycle_claim_map(&mut mount.claim_cache, old_claims.sorted);
            gaps
        })
    } else {
        let (claims, gaps) = mount.allocator.as_mut().expect("prepared indexed allocator");
        claims.payload = attrs.space.payload;
        Some(core::mem::replace(gaps, attrs.gaps))
    };
    let old_current = core::mem::replace(&mut mount.current_gaps, attrs.current_gaps);
    for (cache, old) in [&mut mount.spare_gaps.0, &mut mount.spare_gaps.1]
        .into_iter().zip([old_gaps, old_current])
    {
        if let Some(mut old) = old.filter(|old| {
            (1024..=2 * MAX_CACHED_RANGES).contains(&old.capacity())
                && old.capacity() >= cache.capacity()
        }) {
            old.truncate(0);
            *cache = old;
        }
    }
    mount.space = attrs.space;
    mount.roots = 2;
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
    unsafe { prepare_indexed_root_update(sb, mount, next, mount.attribute_root, extent_edits, false, scratch, prepared) }
}

unsafe fn prepare_indexed_root_update(
    sb: *mut c_void,
    mount: &mut IndexedMount,
    next: IndexedCheckpoint,
    attribute_root: Option<u64>,
    extent_edits: &[IndexedExtentEdit],
    allow_link_delta: bool,
    scratch: &mut Buffer,
    prepared: *mut *mut IndexedUpdate,
) -> Result {
    let updated = unsafe { validate_indexed_update(sb, mount, next, attribute_root, extent_edits, allow_link_delta, scratch)? };
    let staged = KBox::new(IndexedUpdate {
        current: mount.checkpoint,
        next,
        attribute_roots: mount.attribute_root.zip(attribute_root),
        changes: IndexedChanges::Replace(updated),
        slot: mount.take_checkpoint_slot()?,
        deferred_chunks: 0,
        deferred_bytes: 0,
    }, GFP_KERNEL)?;
    unsafe { prepared.write(KBox::into_raw(staged)) };
    Ok(())
}

// Reservations are sorted and drawn from the published free ranges. Pin
// the last complete private root until the next edit has been fully staged.
const PACKED_GAP_GROUP: usize = 128;

struct PackedGapSearch {
    enabled: bool,
    // Published gaps stay fixed during preparation. Private reservations
    // can shrink them, so each cached maximum is an upper bound.
    maxima: KVVec<u64>,
}

impl PackedGapSearch {
    fn new(chunks: usize) -> Self {
        Self { enabled: chunks >= 4, maxima: KVVec::new() }
    }

    fn find(
        &mut self,
        gaps: &[core::ops::Range<u64>],
        reservations: &[core::ops::Range<u64>],
        bytes: u64,
    ) -> Option<core::ops::Range<u64>> {
        if !self.enabled || gaps.len() < 1024 || bytes <= PAGE as u64 {
            return indexed_write_gaps(gaps, reservations)
                .find(|gap| gap.end - gap.start >= bytes);
        }
        for (index, group) in gaps.chunks(PACKED_GAP_GROUP).enumerate() {
            let largest = self.maxima.get(index).copied().unwrap_or_else(|| {
                let largest = group.iter().map(|gap| gap.end - gap.start).max().unwrap_or(0);
                if index == self.maxima.len() {
                    let _ = self.maxima.push(largest, GFP_KERNEL);
                }
                largest
            });
            if largest < bytes {
                continue;
            }
            let first = reservations.partition_point(|range| range.end <= group[0].start);
            if let Some(gap) = indexed_write_gaps(group, &reservations[first..])
                .find(|gap| gap.end - gap.start >= bytes)
            {
                return Some(gap);
            }
        }
        None
    }
}

fn indexed_write_gaps<'a>(
    published: &'a [core::ops::Range<u64>],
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

#[derive(Default)]
struct IndexedEncodeWorkspace {
    encoder: super::zstd::Encoder,
    output: Option<Buffer>,
}

struct EncodedIndexedChunk {
    payload: Option<(Buffer, u64)>,
    stored: usize,
    crc: u32,
}

struct IndexedWriteMerge {
    old: Option<extent_wire::Extent>,
    data: Buffer,
}

// C lends the read workspace and transfers its snapshot read lock.
#[no_mangle]
unsafe extern "C" fn cfs_read_indexed_write_merge(
    state: *mut ReadState, metadata: *const u8, number: u64, offset: u64,
    input: *const u8, length: usize,
) -> *mut IndexedWriteMerge {
    unsafe extern "C" {
        fn cfs_unlock_indexed_read_snapshot(sb: *mut c_void);
    }
    // SAFETY: C exclusively lends the live workspace and input for this call.
    let state = unsafe { &mut *state };
    let input = unsafe { slice::from_raw_parts(input, length) };
    let chunk = offset / format::CHUNK as u64;
    let within = (offset % format::CHUNK as u64) as usize;
    let mut read = || -> Result<_> {
        let end = within.checked_add(length).filter(|&end| end <= format::CHUNK).ok_or(EINVAL)?;
        // SAFETY: This closure runs while the committed snapshot is pinned.
        let checkpoint = unsafe { &*metadata.cast::<IndexedMount>() }.checkpoint;
        let page = unsafe { &mut *state.stored.cast::<extent_wire::Page>() };
        let old = extent_wire::lookup_with_geometry(
            checkpoint.extent_root, checkpoint.geometry()?, (number, chunk as u32),
            page, |at, page| kernel::error::to_result(unsafe {
                cfs_read_bytes(state.sb, at, page.as_mut_ptr(), PAGE)
            }),
        )?;
        let old_visible = old.map_or(0, |extent| extent.visible as usize);
        let needed = old.filter(|_| within != 0 || length < old_visible);
        let pending = if let Some(extent) = needed {
            let chunk = super::ChunkRead::from(extent);
            // SAFETY: The extent is verified and remains pinned for this read.
            unsafe { super::load_chunk(state, &chunk)? }.then_some(chunk)
        } else {
            None
        };
        Ok((old, old_visible, end, needed.is_some(), pending))
    };
    let loaded = read();
    // SAFETY: C transferred one shared snapshot lock. No metadata borrows
    // survive the read closure. The loaded bytes belong to the workspace.
    unsafe { cfs_unlock_indexed_read_snapshot(state.sb) };
    let merge = || -> Result<KBox<IndexedWriteMerge>> {
        let (old, old_visible, end, copy_old, pending) = loaded?;
        if let Some(chunk) = pending {
            // SAFETY: The frame was read above into the same exclusive workspace.
            unsafe { super::decode_loaded_chunk(state, &chunk)? };
        }
        let mut data = Buffer::new(old_visible.max(end))?;
        if copy_old {
            let decoded = unsafe { slice::from_raw_parts(state.decoded, old_visible) };
            data.bytes_mut()[..old_visible].copy_from_slice(decoded);
        }
        data.bytes_mut()[within..end].copy_from_slice(input);
        Ok(KBox::new(IndexedWriteMerge { old, data }, GFP_KERNEL)?)
    };
    merge().map_or(core::ptr::null_mut(), KBox::into_raw)
}

struct EncodedIndexedWrite {
    start: usize,
    chunks: KVVec<EncodedIndexedChunk>,
    merged: Option<KBox<IndexedWriteMerge>>,
}

// The caller exclusively owns the workspace slot and pins the input and device.
#[no_mangle]
unsafe extern "C" fn cfs_encode_indexed_write(
    sb: *mut c_void,
    input: *const u8,
    length: usize,
    offset: u64,
    sparse_chunk: bool,
    packed_layout: bool,
    prepare_tail: bool,
    merge: *mut IndexedWriteMerge,
    workspace: *mut *mut IndexedEncodeWorkspace,
) -> *mut EncodedIndexedWrite {
    let _stage = DebugStage::enter(c"cfs_encode_indexed_write");
    const CHUNK: usize = format::CHUNK;
    let alignment = if packed_layout { extent_wire::PACKED_ALIGNMENT } else { PAGE as u64 };
    // SAFETY: C transfers the sole owner of this optional read result.
    let mut merged = (!merge.is_null()).then(|| unsafe { KBox::from_raw(merge) });
    let within = (offset % CHUNK as u64) as usize;
    if sparse_chunk && within != 0 && merged.is_none() {
        let make_merge = || -> Result<KBox<IndexedWriteMerge>> {
            let end = within.checked_add(length).filter(|&end| end <= CHUNK).ok_or(EINVAL)?;
            let mut data = Buffer::new(end)?;
            // SAFETY: The caller pins the initialized input for this call.
            data.bytes_mut()[within..].copy_from_slice(unsafe { slice::from_raw_parts(input, length) });
            Ok(KBox::new(IndexedWriteMerge { old: None, data }, GFP_KERNEL)?)
        };
        match make_merge() {
            Ok(sparse) => merged = Some(sparse),
            Err(_) => return core::ptr::null_mut(),
        }
    }
    let start = if merged.is_some() { 0 } else { (CHUNK - within) % CHUNK };
    let count = if merged.is_some() || (sparse_chunk && start == 0 && (alignment as usize + 1..CHUNK).contains(&length)) {
        1
    } else if prepare_tail {
        // The staged extent decides whether an existing tail needs a merge.
        length.saturating_sub(start).div_ceil(CHUNK)
    } else {
        length.saturating_sub(start) / CHUNK
    };
    if count == 0 || count > MAX_INDEXED_WRITE_BATCH_CHUNKS {
        return core::ptr::null_mut();
    }
    let encode = || -> Result<KBox<EncodedIndexedWrite>> {
        // SAFETY: C exclusively lends the slot and the entire input.
        let slot = unsafe { &mut *workspace };
        if slot.is_null() {
            *slot = KBox::into_raw(KBox::new(IndexedEncodeWorkspace::default(), GFP_KERNEL)?);
        }
        let workspace = unsafe { &mut **slot };
        let bytes = if let Some(merged) = &merged {
            merged.data.bytes()
        } else {
            unsafe { slice::from_raw_parts(input, length) }
        };
        let mut chunks = KVVec::with_capacity(count, GFP_KERNEL)?;
        for data in bytes[start..].chunks(CHUNK).take(count) {
            // SAFETY: The mount is pinned and the slot lock protects both buffers.
            let packed = if data.len() as u64 > alignment {
                unsafe { encode_indexed_payload(sb, &mut workspace.encoder, &mut workspace.output, data, alignment)? }
            } else {
                None
            };
            let chunk = if let Some((stored, blocks)) = packed {
                // Bulk packed writes can retain the padded encoder output directly.
                let payload = if packed_layout && count >= 4 {
                    workspace.output.take().ok_or(euclean())?
                } else {
                    let encoded = workspace.output.as_ref().ok_or(euclean())?;
                    let mut compact = Buffer::new(blocks as usize)?;
                    compact.bytes_mut().copy_from_slice(&encoded.bytes()[..blocks as usize]);
                    compact
                };
                EncodedIndexedChunk {
                    crc: super::kernel_crc32(&payload.bytes()[..stored]),
                    payload: Some((payload, blocks)),
                    stored,
                }
            } else {
                EncodedIndexedChunk { payload: None, stored: data.len(), crc: super::kernel_crc32(data) }
            };
            chunks.push(chunk, GFP_KERNEL)?;
        }
        Ok(KBox::new(EncodedIndexedWrite { start, chunks, merged }, GFP_KERNEL)?)
    };
    encode().map_or(core::ptr::null_mut(), KBox::into_raw)
}

#[no_mangle]
unsafe extern "C" fn cfs_join_encoded_indexed_write(
    head: *mut EncodedIndexedWrite,
    tail: *mut EncodedIndexedWrite,
) -> *mut EncodedIndexedWrite {
    // SAFETY: C transfers both job results after the workers finish.
    let head = (!head.is_null()).then(|| unsafe { KBox::from_raw(head) });
    let tail = (!tail.is_null()).then(|| unsafe { KBox::from_raw(tail) });
    let (Some(mut head), Some(tail)) = (head, tail) else { return core::ptr::null_mut() };
    let tail = KBox::into_inner(tail);
    if head.chunks.reserve(tail.chunks.len(), GFP_KERNEL).is_err() {
        return core::ptr::null_mut();
    }
    for chunk in tail.chunks {
        if head.chunks.push(chunk, GFP_KERNEL).is_err() {
            return core::ptr::null_mut();
        }
    }
    KBox::into_raw(head)
}

#[no_mangle]
unsafe extern "C" fn cfs_drop_indexed_encode_workspace(workspace: *mut IndexedEncodeWorkspace) {
    if !workspace.is_null() {
        // SAFETY: Mount teardown transfers the sole workspace owner.
        drop(unsafe { KBox::from_raw(workspace) });
    }
}

#[no_mangle]
unsafe extern "C" fn cfs_drop_encoded_indexed_write(encoded: *mut EncodedIndexedWrite) {
    if !encoded.is_null() {
        // SAFETY: The write caller transfers the sole batch owner.
        drop(unsafe { KBox::from_raw(encoded) });
    }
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
#[inline(never)]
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
    gap_search: &mut PackedGapSearch,
    encoded: Option<&EncodedIndexedChunk>,
    merged_input: Option<&IndexedWriteMerge>,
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
    let fits_timestamps = mounted_inode.fits_timestamps();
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
    let geometry = current.geometry()?;
    let read = |offset, page: &mut extent_wire::Page| {
        // SAFETY: The transaction pins sb and exclusively lends the scratch page.
        kernel::error::to_result(unsafe { cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE) })
    };
    let key = (number, (offset / CHUNK as u64) as u32);
    let (pages, staging) = scratch.bytes_mut().as_chunks_mut::<PAGE>().0
        .split_at_mut(INDEXED_WRITE_WALK_PAGES);
    let [page, sibling, ancestors @ ..] = pages else {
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
    let had_merge = merged_input.is_some();
    let merged_input = merged_input.filter(|merged| merged.old == old && merged.data.bytes().len() == visible);
    let mut merged;
    let data = if let Some(merged) = merged_input {
        merged.data.bytes()
    } else if within == 0 && length >= old_visible {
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
    let alignment = if geometry.packed { extent_wire::PACKED_ALIGNMENT } else { PAGE as u64 };
    let raw_bytes = (visible as u64).next_multiple_of(alignment);
    let (_, gaps) = mount.allocator.as_ref().ok_or(EROFS)?;
    let free_gaps = || indexed_write_gaps(gaps, reservations);
    let mut plan_payload = |bytes| {
        let count = path.required();
        if geometry.packed {
            if bytes > PAGE as u64 && !reservations.is_empty() && gap_search.enabled && gaps.len() >= 1024 {
                let gap = gap_search.find(gaps, reservations, bytes)?;
                return extent_wire::Reservation::plan_packed_at(free_gaps(), gap.start..gap.start + bytes, count);
            }
            return if bytes > PAGE as u64 && reservations.is_empty() && gaps.len() >= 128 {
                extent_wire::Reservation::plan_verified_packed(gaps, bytes, count)
            } else {
                extent_wire::Reservation::plan_packed(free_gaps(), bytes, count)
            };
        }
        // A fragmented volume often has enough small holes for metadata
        // and a contiguous tail for payload. Try those known free ranges
        // before walking every gap. Private prefix reservations still
        // require the complete filtered iterator.
        if reservations.is_empty() && gaps.len() >= 1024 {
            if let Some(tail) = gaps.last().filter(|gap| gap.end - gap.start >= bytes) {
                let candidates = gaps.iter().take(count).chain(core::iter::once(tail)).cloned();
                if let Some(plan) = extent_wire::Reservation::plan(candidates, bytes, count) {
                    return Some(plan);
                }
            }
        }
        extent_wire::Reservation::plan(free_gaps(), bytes, count)
    };
    let raw_blocks = raw_bytes / PAGE as u64;
    let reserve_blocks = (CHUNK / PAGE + 1) as u64;
    let required_blocks = raw_blocks + metadata_pages + reserve_blocks;
    let allow_raw = defer_raw && !geometry.packed
        && raw_blocks > 1
        && fits_timestamps
        && required_blocks <= free_blocks
        && mount.space.largest_free_range >= raw_bytes;
    let raw_plan = if allow_raw {
        plan_payload(raw_bytes)
    } else {
        None
    };
    let defer = raw_plan.is_some();
    let encoded = encoded.filter(|_| !defer && if had_merge {
        merged_input.is_some()
    } else {
        within == 0 && visible == length
    });
    let packed = if let Some(encoded) = encoded {
        encoded.payload.as_ref().map(|(_, blocks)| (encoded.stored, *blocks))
    } else if !defer && raw_bytes > alignment {
        // SAFETY: The transaction pins the device and owns the encoder workspace.
        unsafe { encode_indexed_payload(sb, &mut mount.encoder, &mut mount.encode_output, data, alignment)? }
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
        .or_else(|| plan_payload(blocks))
        .ok_or(ENOSPC)?;

    let mut padded_raw;
    let (payload, stored, codec) = if let Some((stored, _)) = packed {
        let buffer = encoded.and_then(|chunk| chunk.payload.as_ref().map(|(buffer, _)| buffer))
            .or(mount.encode_output.as_ref()).ok_or(euclean())?;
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
        codec: codec | if geometry.packed { extent_wire::PACKED_CODEC } else { 0 },
        crc: encoded.map_or_else(|| kernel_crc32(&payload[..stored]), |chunk| chunk.crc),
    };
    // SAFETY: The transaction keeps the superblock pinned for accounting.
    unsafe { super::cfs_account_indexed_prepare_payload(sb, payload_start) };
    let size = inode.size.max(end);
    let total = inode
        .allocated
        .checked_sub(old.map_or(0, |extent| extent.allocated()))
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
            Some(staging),
        )?
    };
    let plan = &edit.reservation;
    let mut free = free_gaps()
        .flat_map(extent_wire::page_offsets)
        .filter(|address| {
            !plan.metadata().contains(address)
                && {
                    let range = plan.payload_range();
                    range.end <= *address || range.start >= *address + PAGE as u64
                }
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

// SAFETY: The caller pins the device and holds the exclusive snapshot lock.
#[inline(never)]
unsafe fn stage_packed_leaf_batch(
    mount: &IndexedMount,
    sb: *mut c_void,
    scratch: &mut Buffer,
    number: u64,
    offset: u64,
    input: &[u8],
    now_ns: i64,
    encoded: Option<&[EncodedIndexedChunk]>,
    previous: Option<&StagedIndexedChunk>,
    reservations: &[core::ops::Range<u64>],
    gap_search: &mut PackedGapSearch,
    edits: &mut KVVec<IndexedExtentEdit>,
) -> Result<Option<StagedIndexedChunk>> {
    let _stage = DebugStage::enter(c"stage_packed_leaf_batch");
    const CHUNK: usize = format::CHUNK;
    const MAX_COPIED_PAYLOAD: u64 = 63 * PAGE as u64;
    const MAX_BORROWED_PAYLOAD: u64 = 8 * CHUNK as u64;
    let current = previous.map_or(mount.checkpoint, |prefix| prefix.checkpoint);
    let length = input.len();
    let full_chunks = length / CHUNK;
    let Some(encoded) = encoded.filter(|frames| frames.len() >= full_chunks.max(2))
    else { return Ok(None) };
    if current.format != indexed_checkpoint::IndexedFormat::Packed
        || length <= CHUNK || !offset.is_multiple_of(CHUNK as u64)
    {
        return Ok(None);
    }
    let inode = &mount.inodes[mount.inode_index(number)?];
    if !inode.fits_timestamps() || directory(inode.record) {
        return Ok(None);
    }
    let request_end = offset.checked_add(length as u64)
        .filter(|&end| end <= super::disk_v2::MAX_SIZE).ok_or(EFBIG)?;
    let (sequence, generation) = if previous.is_some() {
        (current.sequence, extent_wire::EditGeneration::Staged)
    } else {
        (current.sequence.checked_add(1).ok_or(ENOSPC)?, extent_wire::EditGeneration::Successor)
    };
    let old_size = previous.map_or(inode.record.size, |prefix| prefix.size);
    let old_allocated = previous.map_or(inode.record.allocated, |prefix| prefix.allocated);
    let geometry = current.geometry()?;
    let first = (number, (offset / CHUNK as u64) as u32);
    let read = |at, page: &mut extent_wire::Page| {
        // SAFETY: The pinned transaction lends a complete scratch page.
        kernel::error::to_result(unsafe { cfs_read_bytes(sb, at, page.as_mut_ptr(), PAGE) })
    };
    let (pages, staging) = scratch.bytes_mut().as_chunks_mut::<PAGE>().0
        .split_at_mut(INDEXED_WRITE_WALK_PAGES);
    let [page, sibling, ancestors @ ..] = pages else { return Err(euclean()) };
    let mut path = extent_wire::update_path::<kernel::error::Error>(
        current.extent_root, geometry, first, true, page, ancestors, read,
    )?;
    // A tail reaching EOF covers any existing bytes in its final chunk.
    let eligible = if request_end >= old_size {
        length.div_ceil(CHUNK)
    } else {
        full_chunks
    };
    let allocated_bytes = |frame: &EncodedIndexedChunk| {
        frame.payload.as_ref().map_or_else(
            || (frame.stored as u64).next_multiple_of(extent_wire::PACKED_ALIGNMENT),
            |(_, bytes)| *bytes,
        )
    };
    let mut total_bytes = 0;
    let mut direct = true;
    let count = encoded.iter().take(path.same_leaf_prefix(eligible)).take_while(|frame| {
        let bytes = allocated_bytes(frame);
        let can_borrow = direct && frame.payload.is_none() && frame.stored as u64 == bytes;
        let limit = if can_borrow { MAX_BORROWED_PAYLOAD } else { MAX_COPIED_PAYLOAD };
        if total_bytes + bytes > limit {
            return false;
        }
        direct = can_borrow;
        total_bytes += bytes;
        true
    }).count();
    // The continuation completes the request. A shorter run would need
    // tracking for several new extent reservations before another edit.
    if count < 2 || (previous.is_some() && count < length.div_ceil(CHUNK)) {
        return Ok(None);
    }
    let end = offset + (count * CHUNK).min(length) as u64;
    let (_, gaps) = mount.allocator.as_ref().ok_or(EROFS)?;
    let plan = if reservations.is_empty() {
        extent_wire::Reservation::plan_verified_packed(gaps, total_bytes, path.required())
    } else {
        let free = || indexed_write_gaps(gaps, reservations);
        gap_search.find(gaps, reservations, total_bytes).and_then(|gap| {
            extent_wire::Reservation::plan_packed_at(free(), gap.start..gap.start + total_bytes, path.required())
        })
    };
    let Some(plan) = plan else { return Ok(None) };
    let payload_range = plan.payload_range();
    let mut free = indexed_write_gaps(gaps, reservations).flat_map(extent_wire::page_offsets)
        .filter(|&address| {
            !plan.metadata().contains(&address)
                && (address + PAGE as u64 <= payload_range.start || address >= payload_range.end)
        });
    let mut inode_reservations = KVVec::with_capacity(mount.inode_height as usize, GFP_KERNEL)?;
    for _ in 0..mount.inode_height {
        let Some(address) = free.next() else { return Ok(None) };
        inode_reservations.push(address..address + PAGE as u64, GFP_KERNEL)?;
    }
    let mut replacements = KVVec::with_capacity(count, GFP_KERNEL)?;
    let mut pending = KVVec::with_capacity(count, GFP_KERNEL)?;
    let mut physical = payload_range.start;
    let mut allocated = old_allocated;
    for (index, frame) in encoded[..count].iter().enumerate() {
        let key = (number, first.1.checked_add(index as u32).ok_or(EFBIG)?);
        let bytes = allocated_bytes(frame);
        let old = path.inode_rows().find_map(|(at, old)| (at == key).then_some(old));
        if old.is_some_and(|extent| {
            u64::from(key.1) * CHUNK as u64 + u64::from(extent.visible) > old_size
        }) {
            return Err(euclean());
        }
        allocated = allocated.checked_sub(old.map_or(0, |extent| extent.allocated()))
            .and_then(|allocated| allocated.checked_add(bytes)).ok_or(euclean())?;
        let visible = (length - index * CHUNK).min(CHUNK) as u32;
        let codec = if frame.payload.is_some() {
            super::disk_v2::ZSTD
        } else {
            if frame.stored != visible as usize {
                return Err(euclean());
            }
            super::disk_v2::RAW
        };
        let extent = extent_wire::Extent {
            offset: physical, generation: sequence, stored: frame.stored as u32,
            logical: visible, visible, codec: codec | extent_wire::PACKED_CODEC, crc: frame.crc,
        };
        if extent.allocated() != bytes {
            return Err(euclean());
        }
        let reservation = plan.payload_subrange(physical, bytes, index == 0).ok_or(euclean())?;
        replacements.push((key, extent), GFP_KERNEL)?;
        pending.push(IndexedExtentEdit {
            reservation,
            obsolete: [0; extent_wire::MAX_LEVEL as usize + 1],
            obsolete_count: 0,
            replaced: old.map(|extent| PagedClaim::payload(key, extent)),
            payload: Some(PagedClaim::payload(key, extent)),
        }, GFP_KERNEL)?;
        physical += bytes;
    }
    if path.stage_leaf_tail(&replacements, plan.metadata(), sequence).is_err() {
        return Ok(None);
    }
    let prefix = (count * CHUNK).min(length);
    let mut combined;
    let payload = if direct {
        &input[..prefix]
    } else {
        combined = Buffer::new(total_bytes as usize)?;
        let mut at = 0;
        for (index, frame) in encoded[..count].iter().enumerate() {
            let bytes = allocated_bytes(frame) as usize;
            let source = if let Some((buffer, _)) = &frame.payload {
                &buffer.bytes()[..bytes]
            } else {
                let start = index * CHUNK;
                &input[start..start + frame.stored]
            };
            combined.bytes_mut()[at..at + source.len()].copy_from_slice(source);
            at += bytes;
        }
        combined.bytes()
    };
    let staged_pages = plan.metadata().len() + inode_reservations.len();
    let mut batch = IndexedWriteBatch::from_storage(
        IndexedBatchStorage::Borrowed(staging.get_mut(..staged_pages).ok_or(euclean())?),
        Some((payload_range.start, payload)),
    )?;
    let head = &mut pending[0];
    let extent_root = path.replace(
        replacements[0].1, generation, plan.metadata(),
        sibling, read, |at, page| batch.push(at, page),
        |at| {
            head.obsolete[head.obsolete_count] = at;
            head.obsolete_count += 1;
        },
    )?;
    let size = old_size.max(end);
    let mut inode_pages = inode_reservations.iter().map(|range| range.start);
    let reserve = || inode_pages.next().ok_or(ENOSPC);
    let update = |record: &mut InodeRecord| {
        record.size = size;
        record.allocated = allocated;
        record.mtime_ns = now_ns;
        record.ctime_ns = now_ns;
    };
    let put = |at, page: &extent_wire::Page| batch.push(at, page);
    let inode_root = if previous.is_some() {
        namespace_tree::update_inode(current.inode_root, geometry, number, update, pages, read, reserve, put)?
            .ok_or(ENXIO)?
    } else {
        edit_inode_tree(mount, geometry, number, true, update, pages, read, reserve, put)?
    };
    // SAFETY: All submitted ranges are reserved outside both retained roots.
    unsafe { batch.submit(sb)? };
    edits.extend_from_slice(&pending, GFP_KERNEL)?;
    Ok(Some(StagedIndexedChunk {
        checkpoint: IndexedCheckpoint { sequence, extent_root, inode_root, ..current },
        edit: pending[0], size, allocated, deferred_bytes: 0, inode_reservations,
    }))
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
    validate_changed_path: bool,
    encoded: *const EncodedIndexedWrite,
    logical: *mut u64,
    allocated: *mut u64,
    written: *mut usize,
    prepared: *mut *mut IndexedUpdate,
) -> i32 {
    let _stage = DebugStage::enter(c"cfs_prepare_write_indexed");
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
    // SAFETY: The caller pins the encoded batch alongside the matching input.
    let encoded = unsafe { encoded.as_ref() };
    let result = mount.with_write_scratch(
        INDEXED_WRITE_WALK_PAGES + INDEXED_BATCH_PAGES,
        |mount, scratch| -> Result {
            let current = mount.checkpoint;
            let mut accepted = 0;
            let mut last = None;
            let mut edits = KVVec::with_capacity(
                (within + input.len()).div_ceil(format::CHUNK), GFP_KERNEL,
            )?;
            let mut deferred_bytes = 0;
            let mut deferred_chunks = 0;
            let mut gap_search = PackedGapSearch::new((within + input.len()).div_ceil(format::CHUNK));
            let batch_frames = encoded.filter(|batch| batch.start == 0 && batch.merged.is_none())
                .map(|batch| &batch.chunks[..]);
            // Mixed frames are more likely to stop at the copied-payload limit.
            let continue_batch = batch_frames
                .is_some_and(|frames| frames.iter().any(|frame| frame.payload.is_some()));
            // SAFETY: The checkpoint lock pins the free map and input.
            if let Some(chunk) = unsafe {
                stage_packed_leaf_batch(mount, state.sb, scratch, number,
                    offset, input, now_ns, batch_frames, None, &[], &mut gap_search, &mut edits)?
            } {
                accepted = (edits.len() * format::CHUNK).min(input.len());
                last = Some(chunk);
            }
            if accepted < input.len() {
                let mut reservations = KVVec::new();
                if let Some(prefix) = &last {
                    for edit in &edits {
                        reservations.push(edit.reservation.payload_range(), GFP_KERNEL)?;
                        for &at in edit.reservation.metadata() {
                            reservations.push(at..at + PAGE as u64, GFP_KERNEL)?;
                        }
                    }
                    reservations.extend_from_slice(&prefix.inode_reservations, GFP_KERNEL)?;
                    reservations.sort_unstable_by_key(|range| range.start);
                }
                let fits_timestamps = mount.inodes[mount.inode_index(number)?].fits_timestamps();
                while accepted < input.len() {
                    let next_offset = offset + accepted as u64;
                    let within_chunk = (next_offset % format::CHUNK as u64) as usize;
                    if let Some(previous) = last.as_ref().filter(|_| continue_batch && within_chunk == 0) {
                        let frames = batch_frames.and_then(|frames| frames.get(accepted / format::CHUNK..));
                        if frames.is_some() && input.len() - accepted > format::CHUNK {
                            // SAFETY: The snapshot and current private reservations remain pinned.
                            match unsafe { stage_packed_leaf_batch(mount, state.sb, scratch, number,
                                next_offset, &input[accepted..], now_ns, frames, Some(previous),
                                &reservations, &mut gap_search, &mut edits) }
                            {
                                Ok(Some(next)) => {
                                    accepted = input.len();
                                    last = Some(next);
                                    break;
                                }
                                Ok(None) => {}
                                Err(_) => break,
                            }
                        }
                    }
                    let size = (input.len() - accepted).min(format::CHUNK - within_chunk);
                    let more = accepted + size < input.len();
                    let prepared_chunk = encoded.filter(|batch| within_chunk == 0 || batch.merged.is_some())
                        .and_then(|batch| {
                            let relative = accepted.checked_sub(batch.start)?;
                            batch.chunks.get(relative / format::CHUNK)
                        });
                    // SAFETY: The snapshot lock pins both published generations.
                    // Every allocation excludes the complete private prefix.
                    let next = unsafe {
                        stage_indexed_chunk(
                            mount, scratch, state, number, next_offset,
                            &input[accepted..accepted + size], now_ns, defer_raw,
                            last.as_ref(), &reservations, more, &mut gap_search, prepared_chunk,
                            encoded.and_then(|batch| batch.merged.as_deref()),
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
            }
            let chunk = last.ok_or(euclean())?;
            let mounted = &mount.inodes[mount.inode_index(number)?];
            let changes = if validate_changed_path && mounted.fits_timestamps()
                && mount.totals.is_some() && mount.recompressible_offsets.is_some()
            {
                let record = InodeRecord {
                    size: chunk.size, allocated: chunk.allocated,
                    mtime_ns: now_ns, ctime_ns: now_ns, ..mounted.record
                };
                // SAFETY: Edits and the checkpoint slot stay pinned through validation.
                IndexedChanges::Write(unsafe {
                    prepare_indexed_write_delta(state.sb, mount, chunk.checkpoint, record, &edits, InodeDeltaKind::Update, scratch)?
                })
            } else {
                // SAFETY: Edits and the checkpoint slot stay pinned through validation.
                IndexedChanges::Replace(unsafe {
                    validate_indexed_update(state.sb, mount, chunk.checkpoint, mount.attribute_root, &edits, false, scratch)?
                })
            };
            let staged = KBox::new(IndexedUpdate {
                current,
                next: chunk.checkpoint,
                attribute_roots: mount.attribute_root.map(|root| (root, root)),
                changes,
                slot: mount.take_checkpoint_slot()?,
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
    let _stage = DebugStage::enter(c"cfs_publish_update_indexed");
    // SAFETY: C owns the detached job and has reserved the publication slot.
    let staged = unsafe { &mut *prepared };
    let publish = || unsafe {
        publish_indexed_checkpoint(
            sb, staged.current, staged.next, staged.attribute_roots, &mut staged.slot, failure_stage,
        )
    };
    // The current-root free map is an optional cache. Its absence selects
    // full verification for the next edit without changing publication.
    if let IndexedChanges::Write(write) = &mut staged.changes {
        if let Some(retired) = write.gap_copy.take() {
            let scratch = write.metadata.current_gaps.take().expect("reserved successor gap buffer");
            let retained = &write.metadata.gaps;
            let result = indexed_parallel(sb, false,
                || Ok(copy_successor_gaps(retained, &retired, scratch).unwrap_or(None)),
                publish,
            );
            return match result {
                Ok((next, ())) => {
                    write.metadata.current_gaps = next;
                    0
                }
                Err(error) => error.to_errno(),
            };
        }
    }
    let mut publish = publish;
    // No reference to the live mount crosses the unlocked I/O phase.
    publish().map_or_else(|error| error.to_errno(), |()| 0)
}

fn indexed_retire_hint(mount: &IndexedMount) -> u64 {
    let Some(tail) = mount.inodes.last() else { return 0 };
    let mappings = tail.payload.raw + tail.payload.zstd;
    if tail.links != 0 || tail.payload_end == 0
        || !(1..=MAX_INDEXED_REMOVAL_CHUNKS as u64).contains(&mappings)
        || !tail.fits_timestamps() || mount.totals.is_none()
        || mount.attribute_owners.binary_search_by_key(&tail.record.number, |owner| owner.inode).is_ok()
        || !local_inode_retirement(mount, mount.inodes.len() - 1)
    {
        return 0;
    }
    if mappings > 1 && !indexed_extent_removal_headroom(mount, mappings as usize) {
        return 0;
    }
    // SAFETY: The module's validation policy is immutable.
    if unsafe { cfs_indexed_cache_namespace_leaves() } { tail.record.number } else { 0 }
}

#[no_mangle]
unsafe extern "C" fn cfs_apply_update_indexed(
    sb: *mut c_void,
    metadata: *mut u8,
    prepared: *mut IndexedUpdate,
    free_blocks: *mut u64,
    retire_hint: *mut u64,
    largest_free_range: *mut u64,
    published: bool,
) {
    let _stage = DebugStage::enter(c"cfs_apply_update_indexed");
    // SAFETY: C transfers its owned job back exactly once.
    let staged = unsafe { KBox::from_raw(prepared) };
    let IndexedUpdate { next, changes, deferred_chunks, deferred_bytes, slot, .. } =
        KBox::into_inner(staged);
    // SAFETY: The exclusive lock has been reacquired and pins the live mount.
    let mount = unsafe { &mut *metadata.cast::<IndexedMount>() };
    if published {
        match changes {
            IndexedChanges::Replace(updated) => apply_indexed_update(mount, updated),
            IndexedChanges::NameEdit(rename) => rename.apply(sb, mount, next),
            IndexedChanges::Attributes(attrs) => install_inode_checkpoint(mount, next, attrs, None),
            IndexedChanges::LocalMetadata { metadata, tree, patch } => {
                mount.claim_segments.publish(patch);
                install_inode_checkpoint(mount, next, metadata, None);
                if let Some(tree) = tree { install_attribute_tree(mount, tree); }
            }
            IndexedChanges::Write(write) => {
                mount.claim_segments.publish(write.claim_patch);
                let index = write.metadata.edited;
                install_inode_checkpoint(mount, next, write.metadata, (write.kind == InodeDeltaKind::Append).then_some(write.inode));
                match write.kind {
                    InodeDeltaKind::Update | InodeDeltaKind::PunchAll | InodeDeltaKind::PunchLast { .. } | InodeDeltaKind::RemoveRange { .. } => {
                        mount.inodes[index].payload = write.inode.payload;
                        mount.inodes[index].payload_end = write.inode.payload_end;
                    }
                    InodeDeltaKind::Append => {}
                    InodeDeltaKind::Retire => {
                        remove_cached_inode(mount, index, write.parent_fixups);
                        let orphan = mount.orphan_numbers.binary_search(&write.inode.record.number)
                            .expect("verified orphan slot");
                        mount.orphan_numbers.copy_within(orphan + 1.., orphan);
                        mount.orphan_numbers.truncate(mount.orphan_numbers.len() - 1);
                        mount.orphans.inodes -= 1;
                    }
                }
                mount.totals = write.totals;
                mount.orphans.allocated_bytes = write.orphan_bytes;
                if let Some(candidates) = write.candidates {
                    candidates.apply(mount.recompressible_offsets.as_mut()
                        .expect("verified recompression candidate list"));
                }
            }
            IndexedChanges::Reclaim { gaps, space } => {
                // Preparation verified the allocator, and the reserved slot
                // prevents another writer from replacing it before this install.
                if let Some((_, old_gaps)) = mount.allocator.as_mut() {
                    *old_gaps = gaps;
                }
                mount.spare_inodes.advance(mount.checkpoint.sequence, next.sequence, 0..0);
                mount.checkpoint = next;
                mount.space = space;
                mount.roots = 2;
            }
        }
        // SAFETY: C lends an exclusive result and keeps the device live.
        unsafe {
            retire_hint.write(indexed_retire_hint(mount));
            largest_free_range.write(mount.space.largest_free_range);
            free_blocks.write(mount.space.free_bytes / PAGE as u64);
            if deferred_bytes != 0 {
                super::cfs_account_indexed_raw_deferral(sb, deferred_chunks, deferred_bytes);
            }
        }
    }
    // Publication I/O has completed and the checkpoint encoder overwrites
    // the whole page on the next use, even after a failed publication.
    mount.checkpoint_slot = Some(slot);
}

// SAFETY: The caller pins sb for accounting and exclusively owns the workspace.
unsafe fn encode_indexed_payload(
    sb: *mut c_void,
    encoder: &mut super::zstd::Encoder,
    output: &mut Option<Buffer>,
    data: &[u8],
    alignment: u64,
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
    let blocks = (stored as u64).next_multiple_of(alignment);
    if stored == 0 || blocks >= (data.len() as u64).next_multiple_of(alignment) {
        return Ok(None);
    }
    buffer.bytes_mut()[stored..blocks as usize].fill(0);
    Ok(Some((stored, blocks)))
}

const INDEXED_WRITE_WALK_PAGES: usize = if WALK_PAGES > 2 + extent_wire::MAX_LEVEL as usize {
    WALK_PAGES
} else {
    2 + extent_wire::MAX_LEVEL as usize
};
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
        let pages = self.staged.pages();
        for (index, (&offset, page)) in self.offsets[..self.count].iter().zip(pages).enumerate() {
            segments[index + 1] = super::WriteSegment::new(offset, page);
        }
        let mut start = 1;
        if let Some((offset, payload)) = self.payload {
            let aligned = offset.is_multiple_of(PAGE as u64) && payload.len().is_multiple_of(PAGE);
            // Large packed runs can use one BIO per window even when block aligned.
            // SAFETY: The caller pins the device.
            let packed_run = payload.len() >= format::CHUNK && unsafe { cfs_can_write_packed(sb) };
            if aligned && !packed_run {
                segments[0] = super::WriteSegment::new(offset, payload);
                start = 0;
            } else {
                // SAFETY: The transaction owns the disjoint reservations through both writes.
                return kernel::error::to_result(unsafe {
                    cfs_write_packed(sb, offset, payload.as_ptr(), payload.len(),
                        segments[1..].as_ptr(), self.count)
                });
            }
        }
        let count = self.count + 1;
        // SAFETY: The caller pins the live device in a sleepable transaction.
        let io = unsafe { super::BlockIo::from_raw(sb) };
        io.write_segments(&segments[start..count])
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
    staging: Option<&'a mut [extent_wire::Page]>,
) -> Result<(u64, IndexedExtentEdit, IndexedWriteBatch<'a>)> {
    let range = plan.payload_range();
    let reserved = range.end - range.start;
    if reserved != payload.len() as u64 || reserved != extent.allocated() {
        return Err(euclean());
    }
    extent.offset = range.start;
    let pages = plan.metadata().len() + inode_pages;
    let payload = Some((range.start, payload));
    let mut batch = match staging {
        Some(staging) => IndexedWriteBatch::from_storage(
            IndexedBatchStorage::Borrowed(staging.get_mut(..pages).ok_or(euclean())?), payload,
        )?,
        None => IndexedWriteBatch::new(pages, payload)?,
    };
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
        payload: Some(PagedClaim::payload(key, extent)),
    };
    Ok((root, edit, batch))
}

/// Stage a metadata-only shrink of the last mapped chunk.
///
/// SAFETY: The caller pins the device and serializes allocation and publication.
unsafe fn stage_indexed_last_extent(
    sb: *mut c_void,
    mount: &mut IndexedMount,
    expected: InodeRecord,
    key: extent_wire::Key,
    remove: bool,
    kind: InodeDeltaKind,
    scratch: &mut Buffer,
) -> Result<KBox<IndexedUpdate>> {
    let current = mount.checkpoint;
    let sequence = current.sequence.checked_add(1).ok_or(ENOSPC)?;
    let geometry = current.geometry()?;
    let cutoff = match kind {
        InodeDeltaKind::PunchLast { start, .. } => start,
        _ => expected.size,
    };
    let visible = (cutoff % format::CHUNK as u64) as u32;
    let read = |offset, page: &mut extent_wire::Page| {
        // SAFETY: The caller pins the device and lends exclusive page storage.
        kernel::error::to_result(unsafe { cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE) })
    };
    let (_, gaps) = mount.allocator.as_ref().ok_or(EROFS)?;
    let mut free = gaps.iter().cloned().flat_map(extent_wire::page_offsets);
    let (pages, staging) = scratch.bytes_mut().as_chunks_mut::<PAGE>().0.split_at_mut(WALK_PAGES + 1);
    let [page, sibling, ancestors @ ..] = pages else { return Err(euclean()) };
    let path = extent_wire::update_path::<kernel::error::Error>(
        current.extent_root, geometry, key, false, page, ancestors, read,
    )?;
    let old = path.old().ok_or(euclean())?;
    let storage = IndexedBatchStorage::Borrowed(&mut staging[..INDEXED_METADATA_BATCH_PAGES]);
    let mut batch = IndexedWriteBatch::from_storage(storage, None)?;
    let mut obsolete = [0; extent_wire::MAX_LEVEL as usize + 1];
    let mut obsolete_count = 0;
    let mut retire = |offset| { obsolete[obsolete_count] = offset; obsolete_count += 1; };
    let (extent_root, plan, replacement) = if remove {
        let mut written = [0; extent_wire::MAX_UPDATE_PAGES];
        let mut count = 0;
        let root = path.remove(read, |page| {
            let offset = free.next().ok_or(ENOSPC)?;
            extent_wire::write_relocated_page(page, offset, &mut |offset, page| {
                // SAFETY: The transaction owns each exclusive reservation.
                unsafe { batch.queue_metadata(sb, offset, page) }
            })?;
            written[count] = offset;
            count += 1;
            Ok::<_, kernel::error::Error>(offset)
        }, &mut retire)?;
        let plan = extent_wire::Reservation::metadata_only(written[..count].iter().copied(), count)
            .ok_or(euclean())?;
        (root, plan, None)
    } else {
        let clipped = extent_wire::Extent { visible, ..old };
        let plan = extent_wire::Reservation::metadata_only(&mut free, path.required()).ok_or(ENOSPC)?;
        let root = path.replace(
            clipped, extent_wire::EditGeneration::Clip, plan.metadata(), sibling, read,
            // SAFETY: Metadata reservations remain exclusive to this transaction.
            |offset, page| unsafe { batch.queue_metadata(sb, offset, page) },
            &mut retire,
        )?;
        (root, plan, Some(clipped))
    };
    let inode_root = if kind == InodeDeltaKind::Retire {
        stage_inode_paths(
            current.inode_root, geometry, &[], None, Some(expected.number),
            pages, read, || free.next().ok_or(ENOSPC),
            // SAFETY: The inode path uses the remaining exclusive reservations.
            |offset, page| unsafe { batch.queue_metadata(sb, offset, page) },
        )?
    } else {
        edit_inode_tree(
            mount, geometry, expected.number, true, |record| *record = expected,
            pages, read, || free.next().ok_or(ENOSPC),
            // SAFETY: The inode path uses the remaining exclusive reservations.
            |offset, page| unsafe { batch.queue_metadata(sb, offset, page) },
        )?
    };
    // SAFETY: The device and all reservations are pinned through submission.
    unsafe { batch.submit(sb)? };
    if extent_wire::lookup_with_geometry(extent_root, IndexedCheckpoint { sequence, ..current }.geometry()?, key, &mut pages[0], read)? != replacement {
        return Err(euclean());
    }
    let next = IndexedCheckpoint { sequence, inode_root, extent_root, ..current };
    let edit = IndexedExtentEdit {
        reservation: plan, obsolete, obsolete_count,
        replaced: Some(PagedClaim::payload(key, old)),
        payload: replacement.map(|extent| PagedClaim::payload(key, extent)),
    };
    // SAFETY: Both checkpoint roots, including the old payload, remain pinned.
    unsafe { stage_indexed_inode_delta(sb, mount, next, expected, core::slice::from_ref(&edit), kind, scratch) }
}

fn indexed_extent_removal_headroom(mount: &IndexedMount, mappings: usize) -> bool {
    let max_pages = mappings * (usize::from(extent_wire::MAX_LEVEL) + 1)
        + usize::from(mount.inode_height);
    mount.space.free_bytes / PAGE as u64 >= max_pages as u64
}

/// Stage a bounded removal across consecutive extent leaves.
///
/// SAFETY: The caller pins the device and serializes allocation and publication.
#[inline(never)]
unsafe fn stage_indexed_remove_extent_rows(
    sb: *mut c_void,
    mount: &mut IndexedMount,
    mut expected: InodeRecord,
    full_count: usize,
    mut kind: InodeDeltaKind,
    scratch: &mut Buffer,
) -> Result<Option<(KBox<IndexedUpdate>, u64)>> {
    let current = mount.checkpoint;
    let sequence = current.sequence.checked_add(1).ok_or(ENOSPC)?;
    let geometry = current.geometry()?;
    let read = |offset, page: &mut extent_wire::Page| {
        // SAFETY: The device is pinned and the walker lends exclusive page storage.
        kernel::error::to_result(unsafe { cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE) })
    };
    let (pages, staging) = scratch.bytes_mut().as_chunks_mut::<PAGE>().0.split_at_mut(WALK_PAGES + 1);
    let (first_chunk, last_chunk) = match kind {
        InodeDeltaKind::RemoveRange { first, last, .. } => (first, last),
        _ => (0, u32::MAX),
    };
    let cutoff = match kind {
        InodeDeltaKind::RemoveRange { tail: Some((cutoff, _)), .. } => cutoff,
        _ => 0,
    };
    let boundary = if !cutoff.is_multiple_of(format::CHUNK as u64) {
        extent_wire::last_inode_extent_before(
            current.extent_root, geometry, (expected.number, first_chunk), &mut pages[0], read,
        )?.filter(|(key, extent)| {
            u64::from(key.1) * format::CHUNK as u64 + u64::from(extent.visible) > cutoff
        })
    } else { None };
    // The boundary clip adds a claim edit without allocating a payload.
    let removal_limit = MAX_INDEXED_REMOVAL_CHUNKS - usize::from(boundary.is_some());
    let range = (expected.number, first_chunk)..=(expected.number, last_chunk);
    let empty = extent_wire::Reservation::metadata_only(core::iter::empty(), 0)
        .ok_or(euclean())?;
    let record = |edits: &mut KVVec<IndexedExtentEdit>, removed: &mut u64, key, extent| -> Result {
        if edits.len() == removal_limit {
            return Err(E2BIG);
        }
        let claim = PagedClaim::payload(key, extent);
        *removed = removed.checked_add(claim.allocated()).ok_or(euclean())?;
        edits.push(IndexedExtentEdit {
            reservation: empty,
            obsolete: [0; extent_wire::MAX_LEVEL as usize + 1],
            obsolete_count: 0,
            replaced: Some(claim),
            payload: None,
        }, GFP_KERNEL)?;
        Ok(())
    };
    let (_, gaps) = mount.allocator.as_ref().ok_or(EROFS)?;
    let mut free = gaps.iter().cloned().flat_map(extent_wire::page_offsets);
    let storage = IndexedBatchStorage::Borrowed(&mut staging[..INDEXED_METADATA_BATCH_PAGES]);
    let mut batch = IndexedWriteBatch::from_storage(storage, None)?;
    let successor = IndexedCheckpoint { sequence, ..current }.geometry()?;
    let mut extent_root = current.extent_root;
    let mut remove_leaf = |path: extent_wire::UpdatePath<'_>, count, edit: &mut IndexedExtentEdit, batch: &mut IndexedWriteBatch<'_>| -> Result<u64> {
        let mut written = [0; extent_wire::MAX_UPDATE_PAGES];
        let mut written_count = 0;
        let root = path.remove_rows(count, read, |page| {
            let offset = free.next().ok_or(ENOSPC)?;
            // SAFETY: The locked allocator owns this page.
            extent_wire::write_relocated_page(page, offset, &mut |offset, page| unsafe {
                batch.queue_metadata(sb, offset, page)
            })?;
            written[written_count] = offset;
            written_count += 1;
            Ok::<_, kernel::error::Error>(offset)
        }, |offset| {
            edit.obsolete[edit.obsolete_count] = offset;
            edit.obsolete_count += 1;
        })?;
        edit.reservation = extent_wire::Reservation::metadata_only(
            written[..written_count].iter().copied(), written_count,
        ).ok_or(euclean())?;
        Ok(root)
    };
    let mut edits = KVVec::new();
    let mut removed = 0u64;
    let mut consumed = 0;
    // A verified inode's full mapping count can prove that a single leaf
    // contains the entire removal. Keep the path from that first lookup.
    if !matches!(kind, InodeDeltaKind::RemoveRange { .. }) && full_count > 0
        && full_count <= PAGE / extent_wire::LEAF_ROW
    {
        let [page, ancestors @ ..] = pages else { return Err(euclean()) };
        if let Ok(path) = extent_wire::update_path::<kernel::error::Error>(
            current.extent_root, geometry, (expected.number, 0), true, page, ancestors, read,
        ) {
            if path.inode_rows().count() == full_count {
                edits.reserve(full_count, GFP_KERNEL)?;
                for (key, extent) in path.inode_rows() {
                    record(&mut edits, &mut removed, key, extent)?;
                }
                extent_root = remove_leaf(path, full_count, &mut edits[0], &mut batch)?;
                consumed = full_count;
            }
        }
    }
    if consumed == 0 {
        let walked = extent_wire::walk_inode_range(current.extent_root, geometry, range.clone(), pages, read,
            |key, extent| record(&mut edits, &mut removed, key, extent));
        if walked == Err(E2BIG) && matches!(kind, InodeDeltaKind::RemoveRange { .. }) {
            return Ok(None);
        }
        walked?;
        if let InodeDeltaKind::RemoveRange { .. } = kind {
            if edits.is_empty() {
                return Ok(None);
            }
            expected.allocated = expected.allocated.checked_sub(removed).ok_or(euclean())?;
        } else if edits.len() != full_count || edits.is_empty() {
            return Err(euclean());
        }
        if boundary.is_some() && !indexed_extent_removal_headroom(mount, edits.len() + 1) {
            return Ok(None);
        }
    }

    while consumed < edits.len() {
        let (key, _) = edits[consumed].replaced.and_then(|claim| claim.as_payload()).ok_or(euclean())?;
        let [page, ancestors @ ..] = pages else { return Err(euclean()) };
        let path = extent_wire::update_path::<kernel::error::Error>(
            extent_root, successor, key, false, page, ancestors, read,
        )?;
        let mut count = 0;
        for (key, extent) in path.inode_rows().take_while(|(key, _)| key.1 <= last_chunk) {
            if edits.get(consumed + count).and_then(|edit| edit.replaced) != Some(PagedClaim::payload(key, extent)) {
                return Err(euclean());
            }
            count += 1;
        }
        if count == 0 {
            return Err(euclean());
        }
        if consumed == 0 && count < edits.len() {
            // Leave low-space cases to the general edit, which may
            // reserve fewer pages by rewriting shared ancestors once.
            if !indexed_extent_removal_headroom(mount, edits.len()) {
                return Ok(None);
            }
        }
        extent_root = remove_leaf(path, count, &mut edits[consumed], &mut batch)?;
        consumed += count;
        if consumed < edits.len() || boundary.is_some() {
            // The next lookup reads the private root. Reservations are
            // never reused by this transaction, even for superseded pages.
            unsafe { batch.flush_metadata(sb)? };
        }
    }
    let mut clipped = None;
    if let Some((key, old)) = boundary {
        let [page, sibling, ancestors @ ..] = pages else { return Err(euclean()) };
        let path = extent_wire::update_path::<kernel::error::Error>(
            extent_root, geometry, key, false, page, ancestors, read,
        )?;
        if path.old() != Some(old) {
            return Err(euclean());
        }
        let extent = extent_wire::Extent { visible: (cutoff % format::CHUNK as u64) as u32, ..old };
        let plan = extent_wire::Reservation::metadata_only(&mut free, path.required()).ok_or(ENOSPC)?;
        let replacement = PagedClaim::payload(key, extent);
        let mut edit = IndexedExtentEdit {
            reservation: plan, obsolete: [0; extent_wire::MAX_LEVEL as usize + 1],
            obsolete_count: 0, replaced: Some(PagedClaim::payload(key, old)), payload: Some(replacement),
        };
        extent_root = path.replace(
            extent, extent_wire::EditGeneration::Clip, plan.metadata(), sibling, read,
            // SAFETY: The transaction exclusively owns the metadata reservations.
            |offset, page| unsafe { batch.queue_metadata(sb, offset, page) },
            |offset| {
                edit.obsolete[edit.obsolete_count] = offset;
                edit.obsolete_count += 1;
            },
        )?;
        edits.push(edit, GFP_KERNEL)?;
        clipped = Some((key, extent));
    }
    let inode_root = if kind == InodeDeltaKind::Retire {
        stage_inode_paths(
            current.inode_root, geometry, &[], None, Some(expected.number),
            pages, read, || free.next().ok_or(ENOSPC),
            // SAFETY: The inode path uses the remaining exclusive reservations.
            |offset, page| unsafe { batch.queue_metadata(sb, offset, page) },
        )?
    } else {
        edit_inode_tree(
            mount, geometry, expected.number, true, |record| *record = expected,
            pages, read, || free.next().ok_or(ENOSPC),
            // SAFETY: The inode path uses the remaining exclusive reservations.
            |offset, page| unsafe { batch.queue_metadata(sb, offset, page) },
        )?
    };
    // SAFETY: The transaction owns all written pages until submission finishes.
    unsafe { batch.submit(sb)? };
    if let Some((key, extent)) = clipped {
        if extent_wire::lookup_with_geometry(extent_root, IndexedCheckpoint { sequence, ..current }.geometry()?, key, &mut pages[0], read)? != Some(extent) {
            return Err(euclean());
        }
    }
    extent_wire::walk_inode_range(extent_root, successor, range, pages, read, |_, _| {
        Err::<(), _>(euclean())
    })?;
    if let InodeDeltaKind::RemoveRange { first, tail: Some((_, end)), .. } = &mut kind {
        *end = extent_wire::last_inode_extent_before(
            extent_root, successor, (expected.number, *first), &mut pages[0], read,
        )?.map_or(0, |(key, extent)| {
            u64::from(key.1) * format::CHUNK as u64 + u64::from(extent.visible)
        });
    }
    let next = IndexedCheckpoint { sequence, inode_root, extent_root, ..current };
    // SAFETY: Both checkpoint roots remain pinned through validation.
    unsafe { stage_indexed_inode_delta(sb, mount, next, expected, &edits, kind, scratch) }.map(|staged| Some((staged, expected.allocated)))
}

// SAFETY: The caller pins the device and serializes validation and publication.
#[inline(never)]
unsafe fn stage_indexed_inode_delta(
    sb: *mut c_void,
    mount: &mut IndexedMount,
    next: IndexedCheckpoint,
    expected: InodeRecord,
    edits: &[IndexedExtentEdit],
    kind: InodeDeltaKind,
    scratch: &mut Buffer,
) -> Result<KBox<IndexedUpdate>> {
    let current = mount.checkpoint;
    // SAFETY: Both checkpoint roots, including the old payload, remain pinned.
    let changes = IndexedChanges::Write(unsafe {
        prepare_indexed_write_delta(sb, mount, next, expected, edits, kind, scratch)?
    });
    Ok(KBox::new(IndexedUpdate {
        current, next, changes,
        attribute_roots: mount.attribute_root.map(|root| (root, root)),
        slot: mount.take_checkpoint_slot()?,
        deferred_chunks: 0,
        deferred_bytes: 0,
    }, GFP_KERNEL)?)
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
    let result = mount.with_write_scratch(WALK_PAGES + INDEXED_METADATA_BATCH_PAGES + 1, |mount, scratch| -> Result {
        let sb = state.sb;
        let current = mount.checkpoint;
        let entry = &mount.inodes[mount.inode_index(number)?];
        let inode = entry.record;
        let payload_end = entry.payload_end;
        let edit_extents = offset < payload_end;
        if directory(inode) {
            return Err(EINVAL);
        }
        let chunk = format::CHUNK as u64;
        let local_edit = !inode.is_symlink() && entry.fits_timestamps()
            && mount.totals.is_some() && mount.recompressible_offsets.is_some()
            // SAFETY: The policy is immutable for this mount.
            && unsafe { cfs_indexed_cache_namespace_leaves() };
        let local_resize = punch_end == 0 && local_edit;
        let last_chunk = payload_end.saturating_sub(1) / chunk;
        let remove_last = edit_extents && offset <= last_chunk * chunk
            && entry.payload.raw + entry.payload.zstd == 1;
        let clip_last = edit_extents && offset % chunk != 0 && offset / chunk == last_chunk;
        if local_edit && clip_last && punch_end >= payload_end {
            let expected = InodeRecord { mtime_ns: now_ns, ctime_ns: now_ns, ..inode };
            let kind = InodeDeltaKind::PunchLast { start: offset, end: punch_end };
            let key = (number, last_chunk as u32);
            // SAFETY: The device and both checkpoint roots are pinned.
            let staged = unsafe { stage_indexed_last_extent(sb, mount, expected, key, false, kind, scratch)? };
            // SAFETY: C lends distinct outputs and takes ownership of the staged update.
            unsafe {
                prepared.write(KBox::into_raw(staged));
                allocated.write(expected.allocated);
            }
            return Ok(());
        }
        if local_resize && (remove_last || clip_last) {
            let expected = InodeRecord {
                size: offset,
                allocated: if remove_last { 0 } else { inode.allocated },
                mtime_ns: now_ns, ctime_ns: now_ns, ..inode
            };
            let key = (number, last_chunk as u32);
            // SAFETY: The device and mount are pinned under the snapshot lock.
            let staged = unsafe { stage_indexed_last_extent(sb, mount, expected, key, remove_last, InodeDeltaKind::Update, scratch)? };
            // SAFETY: C lends distinct outputs and takes ownership of the staged update.
            unsafe {
                prepared.write(KBox::into_raw(staged));
                allocated.write(expected.allocated);
            }
            return Ok(());
        }
        let mappings = entry.payload.raw + entry.payload.zstd;
        if local_resize && offset == 0 && (2..=MAX_INDEXED_REMOVAL_CHUNKS as u64).contains(&mappings) {
            let expected = InodeRecord { size: 0, allocated: 0, mtime_ns: now_ns, ctime_ns: now_ns, ..inode };
            // SAFETY: The device and mount are pinned under the snapshot lock.
            if let Some((staged, _)) = unsafe { stage_indexed_remove_extent_rows(sb, mount, expected, mappings as usize, InodeDeltaKind::Update, scratch)? } {
                // SAFETY: C lends distinct outputs and takes ownership of the staged update.
                unsafe {
                    prepared.write(KBox::into_raw(staged));
                    allocated.write(0);
                }
                return Ok(());
            }
        }
        if local_edit && punch_end != 0 && offset == 0 && punch_end >= payload_end
            && (1..=MAX_INDEXED_REMOVAL_CHUNKS as u64).contains(&mappings)
        {
            // Every mapping is covered, but KEEP_SIZE preserves the
            // logical size. The staged extent walk proves none remain.
            let expected = InodeRecord { allocated: 0, mtime_ns: now_ns, ctime_ns: now_ns, ..inode };
            // SAFETY: The device and mount are pinned under the snapshot lock.
            if let Some((staged, _)) = unsafe { stage_indexed_remove_extent_rows(sb, mount, expected, mappings as usize, InodeDeltaKind::PunchAll, scratch)? } {
                // SAFETY: C lends distinct outputs and takes ownership of the staged update.
                unsafe {
                    prepared.write(KBox::into_raw(staged));
                    allocated.write(0);
                }
                return Ok(());
            }
        }
        let shrink_tail = local_resize && offset != 0 && offset < payload_end;
        let punch_tail = offset < payload_end && punch_end >= payload_end;
        let remove_tail = shrink_tail || punch_tail;
        let interior_punch = punch_end < payload_end
            && offset.div_ceil(chunk) < punch_end.div_ceil(chunk);
        let mut whole_punch = local_edit && (interior_punch || (punch_tail && offset != 0));
        if whole_punch {
            let page = &mut scratch.bytes_mut().as_chunks_mut::<PAGE>().0[0];
            let lookup = |key, page: &mut extent_wire::Page| {
                extent_wire::lookup_with_geometry(current.extent_root, current.geometry()?, key, page, |offset, page| {
                    // SAFETY: The caller pins the device and lends one scratch page.
                    kernel::error::to_result(unsafe { cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE) })
                })
            };
            // A partial leading chunk is safe to retain only when all its
            // visible data ends before the hole starts.
            if !punch_tail && !offset.is_multiple_of(chunk) {
                let key = (number, u32::try_from(offset / chunk).map_err(|_| EFBIG)?);
                whole_punch = lookup(key, page)?.is_none_or(|extent| u64::from(extent.visible) <= offset % chunk);
            }
            // Include the trailing chunk only when the hole covers its
            // entire visible mapping. Tail punches already cover it.
            if whole_punch && interior_punch && !punch_end.is_multiple_of(chunk) {
                let key = (number, u32::try_from(punch_end / chunk).map_err(|_| EFBIG)?);
                whole_punch = lookup(key, page)?.is_none_or(|extent| u64::from(extent.visible) <= punch_end % chunk);
            }
        }
        if local_edit && (shrink_tail || whole_punch) {
            let first = u32::try_from(offset.div_ceil(chunk)).map_err(|_| EFBIG)?;
            let last = if remove_tail {
                u32::MAX
            } else {
                u32::try_from(punch_end.div_ceil(chunk) - 1).map_err(|_| EFBIG)?
            };
            let size = if shrink_tail { offset } else { inode.size };
            let expected = InodeRecord { size, mtime_ns: now_ns, ctime_ns: now_ns, ..inode };
            let kind = InodeDeltaKind::RemoveRange {
                first, last, tail: remove_tail.then_some((offset, 0)), shrink: shrink_tail,
            };
            // SAFETY: The checkpoint slot and snapshot lock pin the reservations.
            if let Some((staged, blocks)) = unsafe {
                stage_indexed_remove_extent_rows(sb, mount, expected, 0, kind, scratch)?
            } {
                // SAFETY: C owns both result slots and takes the staged update.
                unsafe {
                    prepared.write(KBox::into_raw(staged));
                    allocated.write(blocks);
                }
                return Ok(());
            }
        }
        let sequence = current.sequence.checked_add(1).ok_or(ENOSPC)?;
        let geometry = current.geometry()?;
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
            .flat_map(extent_wire::page_offsets)
            .filter(|address| {
                !replacements
                    .iter()
                    .flatten()
                    .filter_map(|edit| edit.extent)
                    .any(|extent| {
                        extent.offset < *address + PAGE as u64
                            && extent.offset + extent.allocated() > *address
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
                    IndexedCheckpoint { sequence, ..current }.geometry()?;
                extent_wire::walk_inode(
                    extent_root,
                    updated_geometry,
                    (number, 0),
                    pages,
                    read,
                    |_, extent| {
                        total = total
                            .checked_add(extent.allocated())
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
            if local_edit && extent_root == current.extent_root {
                // The extent edit found no mapped bytes to change.
                // Validate the inode path without rebuilding the namespace.
                let expected = InodeRecord {
                    size, allocated: total, mtime_ns: now_ns, ctime_ns: now_ns, ..inode
                };
                let staged = stage_indexed_inode_delta(sb, mount, next, expected, &[], InodeDeltaKind::Update, scratch)?;
                prepared.write(KBox::into_raw(staged));
            } else {
                prepare_indexed_update(sb, mount, next, &[], scratch, prepared)?;
            }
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
        let Some(old) = extent_wire::lookup_with_geometry(
            current.extent_root,
            geometry,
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
            unsafe { encode_indexed_payload(state.sb, encoder, encode_output, &raw.bytes()[..visible], PAGE as u64)? }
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
                extent.offset + extent.allocated()
            });
        // The second replacement uses space after the first or a disjoint earlier gap.
        let offset = gaps
            .iter()
            .find_map(|gap| {
                let mut start = gap.start.checked_next_multiple_of(PAGE as u64)?;
                if let Some(prior) = replacements[0].and_then(|edit| edit.extent) {
                    if start < prior_end && start.checked_add(blocks)? > prior.offset {
                        start = prior_end.checked_next_multiple_of(PAGE as u64)?;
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
    if !timestamps || inode.fits_timestamps() {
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
    leaves: Option<KVVec<AttributeLeafRun>>,
}

struct AttributeLeafRun {
    address: Option<u64>,
    count: usize,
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
                    let start = self.rows.len();
                    for entry in leaf.records().filter(|&entry| keep(entry)) {
                        self.push(entry)?;
                    }
                    let count = self.rows.len() - start;
                    if let Some(leaves) = &mut self.leaves {
                        leaves.push(AttributeLeafRun {
                            address: (count == leaf.records().len()).then_some(address),
                            count,
                        }, GFP_KERNEL)?;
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
            let offset = indexed_write_gaps(gaps, &reserved)
                .find_map(|range| {
                    let start = range.start.checked_next_multiple_of(PAGE as u64)?;
                    (start.checked_add(blocks)? <= range.end).then_some(start)
                })
                .ok_or(ENOSPC)?;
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
    // The verified owner index is replaced together with the attribute root.
    if mount.attribute_owners.binary_search_by_key(&inode, |owner| owner.inode).is_err() {
        return Ok(None);
    }
    let checkpoint = mount.checkpoint;
    let geometry = checkpoint.geometry()?;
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
    records: &[super::attribute_page::Attribute<'_>],
    page: &mut extent_wire::Page,
    reserve: impl FnMut() -> Result<u64>,
    put: impl FnMut(u64, &extent_wire::Page) -> Result,
) -> Result<u64> {
    pack_attribute_runs(geometry, records, &[], None, page, reserve, put)
}

fn pack_attribute_runs<'a>(
    geometry: extent_wire::Geometry,
    mut records: &[super::attribute_page::Attribute<'a>],
    prior_leaves: &[AttributeLeafRun],
    insertion: Option<usize>,
    page: &mut extent_wire::Page,
    mut reserve: impl FnMut() -> Result<u64>,
    mut put: impl FnMut(u64, &extent_wire::Page) -> Result,
) -> Result<u64> {
    use super::attribute_page::AttributeLeaf;

    if records.windows(2).any(|pair| pair[0].key() >= pair[1].key()) {
        return Err(euclean());
    }
    let mut children = KVVec::new();
    let mut write = |mut group: &[super::attribute_page::Attribute<'a>], mut reuse: Option<u64>| -> Result {
        while !group.is_empty() {
            let (address, count) = if let Some(address) = reuse.take() {
                (address, group.len())
            } else {
                let count = AttributeLeaf::fit(group);
                if count == 0 {
                    return Err(euclean());
                }
                let address = reserve()?;
                AttributeLeaf::encode(page, address, geometry, &group[..count]).ok_or(euclean())?;
                put(address, page)?;
                (address, count)
            };
            children.push(Child {
                lower: Key { number: group[0].inode, name: group[0].name },
                address,
            }, GFP_KERNEL)?;
            group = &group[count..];
        }
        Ok(())
    };
    let mut start = 0;
    for (index, leaf) in prior_leaves.iter().enumerate() {
        let end = start + leaf.count;
        let inserted = insertion.is_some_and(|slot| {
            start <= slot && (slot < end || (slot == end && index + 1 == prior_leaves.len()))
        });
        let count = leaf.count + usize::from(inserted);
        let (group, rest) = records.split_at_checked(count).ok_or(euclean())?;
        write(group, if inserted { None } else { leaf.address })?;
        records = rest;
        start = end;
    }
    if prior_leaves.is_empty() {
        write(records, None)?;
    } else if !records.is_empty() {
        return Err(euclean());
    }
    pack_branches(children, Index::Attribute, geometry, page, |_, _, _| Ok(None), &mut reserve, &mut put)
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
    let mut prior = &mount.inodes[..];
    let mut remaining = inodes;
    while !remaining.is_empty() {
        let old_count = cached_inode_leaf_len(prior);
        let (old_leaf, later) = prior.split_at(old_count);
        prior = later;
        // Retain the successor's lower key so retiring an early inode does
        // not move every later inode into a different leaf.
        let end = prior.first().map_or(remaining.len(), |next| {
            remaining.partition_point(|record| record.number < next.record.number)
        });
        let (mut window, rest) = remaining.split_at(end);
        remaining = rest;
        if !old_leaf.is_empty()
            && (old_leaf.len() == window.len() || old_leaf.len() >= inode_page::MAX_RECORDS)
            && window.get(..old_leaf.len()).is_some_and(|records| {
                old_leaf.iter().zip(records).all(|(inode, record)| inode.record == *record)
            })
        {
            children.push(Child {
                lower: Key { number: window[0].number, name: &[] },
                address: old_leaf[0].leaf(),
            }, GFP_KERNEL)?;
            window = &window[old_leaf.len()..];
        }
        for records in window.chunks(inode_page::MAX_RECORDS) {
            let address = reserve()?;
            InodeLeaf::encode(page, address, START, geometry.capacity, records)
                .map_err(|_| euclean())?;
            put(address, page)?;
            children.push(Child {
                lower: Key { number: records[0].number, name: &[] }, address,
            }, GFP_KERNEL)?;
        }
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

#[derive(Clone, Copy)]
struct DirectoryEdit<'a> {
    row: DirectoryRecord<'a>,
    remove: bool,
}

enum NamespaceInodes<'a> {
    All(&'a [InodeRecord]),
    Paths { updates: &'a [InodeRecord], append: Option<InodeRecord>, remove: Option<u64> },
}

/// Copy the union of the affected inode paths. An optional new inode is
/// appended at the right edge and any split adds a right sibling.
fn stage_inode_paths(
    current_root: u64,
    geometry: extent_wire::Geometry,
    updates: &[InodeRecord],
    append: Option<(InodeRecord, bool)>,
    remove: Option<u64>,
    pages: &mut [extent_wire::Page],
    mut read: impl FnMut(u64, &mut extent_wire::Page) -> Result,
    mut reserve: impl FnMut() -> Result<u64>,
    mut put: impl FnMut(u64, &extent_wire::Page) -> Result,
) -> Result<u64> {
    struct NodeEdit {
        first: u64,
        level: u8,
        left: Option<Child<'static>>,
        right: Option<Child<'static>>,
    }

    fn descend(
        address: u64,
        level: Option<u8>,
        updates: &[InodeRecord],
        append: Option<(InodeRecord, bool)>,
        remove: Option<u64>,
        geometry: extent_wire::Geometry,
        pages: &mut [extent_wire::Page],
        read: &mut impl FnMut(u64, &mut extent_wire::Page) -> Result,
        reserve: &mut impl FnMut() -> Result<u64>,
        put: &mut impl FnMut(u64, &extent_wire::Page) -> Result,
    ) -> Result<NodeEdit> {
        let (page, rest) = pages.split_first_mut().ok_or(euclean())?;
        read(address, page)?;
        if level != Some(0) && namespace_tree::is_branch(page) {
            let branch = Branch::decode(page, Index::Inode, geometry, address)?;
            let height = branch.level;
            if level.is_some_and(|level| level != height) {
                return Err(euclean());
            }
            // A non-splitting append leaves the separators intact. Retarget
            // only the right edge and the optional parent timestamp path.
            if let (Some((record, true)), None, [] | [_]) = (append, remove, updates) {
                let (tail_lower, tail) = branch.inode_child_slot(u64::MAX).ok_or(euclean())?;
                let first = branch.children().next().ok_or(euclean())?.lower.number;
                let parent = updates.first()
                    .map(|row| branch.inode_child_slot(row.number).ok_or(euclean()))
                    .transpose()?;
                let mut edits = [(tail, 0, None); 2];
                let mut count = 0;
                let mut tail_updates = updates;
                if let Some((parent_lower, parent)) = parent.filter(|(lower, _)| *lower != tail_lower) {
                    let edited = descend(
                        parent.address, Some(height - 1), updates, None, None,
                        geometry, rest, read, reserve, put,
                    )?;
                    let left = edited.left.ok_or(euclean())?;
                    if edited.first != parent_lower || left.lower.number != parent_lower || edited.right.is_some() {
                        return Err(euclean());
                    }
                    edits[0] = (parent, left.address, None);
                    count += 1;
                    tail_updates = &[];
                }
                let edited = descend(
                    tail.address, Some(height - 1), tail_updates, Some((record, true)), None,
                    geometry, rest, read, reserve, put,
                )?;
                let left = edited.left.ok_or(euclean())?;
                if edited.first != tail_lower || left.lower.number != tail_lower || edited.right.is_some() {
                    return Err(euclean());
                }
                edits[count] = (tail, left.address, None);
                let replacement = reserve()?;
                namespace_tree::retarget_namespace_children(
                    page, geometry, address, replacement, &edits[..=count],
                )?;
                put(replacement, page)?;
                let lower = Key { number: first, name: &[] };
                return Ok(NodeEdit {
                    first, level: height,
                    left: Some(Child { lower, address: replacement }), right: None,
                });
            }
            // Replacing existing records under one child preserves all
            // separators. Keep the other branch rows in their wire format.
            if let (None, None, Some(first), Some(last)) =
                (append, remove, updates.first(), updates.last())
            {
                let (lower, child) = branch.inode_child_slot(first.number).ok_or(euclean())?;
                if first.number == last.number
                    || branch.inode_child_slot(last.number)
                        .is_some_and(|(last_lower, _)| last_lower == lower)
                {
                    let first = branch.children().next().ok_or(euclean())?.lower.number;
                    let edited = descend(
                        child.address, Some(height - 1), updates, None, None,
                        geometry, rest, read, reserve, put,
                    )?;
                    let left = edited.left.ok_or(euclean())?;
                    if edited.first != lower || left.lower.number != lower || edited.right.is_some() {
                        return Err(euclean());
                    }
                    let replacement = reserve()?;
                    namespace_tree::retarget_namespace_children(
                        page, geometry, address, replacement, &[(child, left.address, None)],
                    )?;
                    put(replacement, page)?;
                    let lower = Key { number: first, name: &[] };
                    return Ok(NodeEdit {
                        first, level: height,
                        left: Some(Child { lower, address: replacement }), right: None,
                    });
                }
            }
            let mut children = KVVec::new();
            let mut old = branch.children().peekable();
            let first = old.peek().ok_or(euclean())?.lower.number;
            let mut remaining = updates;
            let mut removal_found = false;
            while let Some(child) = old.next() {
                let next = old.peek();
                if remaining.first().is_some_and(|row| row.number < child.lower.number) {
                    return Err(euclean());
                }
                let end = next.map_or(remaining.len(), |next| {
                    remaining.partition_point(|row| row.number < next.lower.number)
                });
                let (changes, rest_updates) = remaining.split_at(end);
                remaining = rest_updates;
                let insert = append.filter(|_| next.is_none());
                let deletion = remove.filter(|&number| {
                    child.lower.number <= number
                        && next.is_none_or(|next| number < next.lower.number)
                });
                removal_found |= deletion.is_some();
                if changes.is_empty() && insert.is_none() && deletion.is_none() {
                    children.push(Child {
                        lower: Key { number: child.lower.number, name: &[] },
                        address: child.address,
                    }, GFP_KERNEL)?;
                    continue;
                }
                let edited = descend(
                    child.address, Some(height - 1), changes, insert, deletion,
                    geometry, rest, read, reserve, put,
                )?;
                if child.lower.number != edited.first {
                    return Err(euclean());
                }
                for replacement in [edited.left, edited.right].into_iter().flatten() {
                    children.push(replacement, GFP_KERNEL)?;
                }
            }
            drop(old);
            if !remaining.is_empty() || (remove.is_some() && !removal_found) {
                return Err(euclean());
            }
            let Some(lower) = children.first().map(|child| child.lower) else {
                return Ok(NodeEdit { first, level: height, left: None, right: None });
            };
            let count = Branch::fit(&children);
            let (left, right) = children.split_at(count);
            let replacement = reserve()?;
            Branch::encode(page, Index::Inode, geometry, replacement, height, left)?;
            put(replacement, page)?;
            let split = if let Some(child) = right.first() {
                let address = reserve()?;
                Branch::encode(page, Index::Inode, geometry, address, height, right)?;
                put(address, page)?;
                Some(Child { lower: Key { number: child.lower.number, name: &[] }, address })
            } else {
                None
            };
            return Ok(NodeEdit { first, level: height, left: Some(Child { lower, address: replacement }), right: split });
        }

        if level.is_some_and(|level| level != 0) {
            return Err(euclean());
        }
        let append = append.map(|(record, _)| record);
        let leaf = InodeLeaf::decode(page, address, START, geometry.capacity).map_err(|_| euclean())?;
        let first = leaf.records().next().ok_or(euclean())?.number;
        if append.is_some_and(|inode| {
            leaf.records().next_back().is_none_or(|row| row.number >= inode.number)
        }) {
            return Err(euclean());
        }
        let fits_append = leaf.records().len() < inode_page::MAX_RECORDS;
        let mut replacement = address;
        let mut lower = first;
        if !updates.is_empty() || remove.is_some() || (append.is_some() && fits_append) {
            if !leaf.fits_timestamps() {
                return Err(euclean());
            }
            let inserted = append.filter(|_| fits_append);
            let mut rows = KVVec::with_capacity(leaf.records().len() + usize::from(inserted.is_some()), GFP_KERNEL)?;
            let mut edits = updates.iter().peekable();
            let mut removed = false;
            for row in leaf.records() {
                if remove == Some(row.number) {
                    removed = true;
                    continue;
                }
                rows.push(edits.next_if(|edit| edit.number == row.number).copied().unwrap_or(row), GFP_KERNEL)?;
            }
            if edits.next().is_some() || (remove.is_some() && !removed) {
                return Err(euclean());
            }
            if let Some(inode) = inserted {
                rows.push(inode, GFP_KERNEL)?;
            }
            let Some(new_first) = rows.first() else {
                return Ok(NodeEdit { first, level: 0, left: None, right: None });
            };
            lower = new_first.number;
            replacement = reserve()?;
            InodeLeaf::encode(page, replacement, START, geometry.capacity, &rows).map_err(|_| euclean())?;
            put(replacement, page)?;
        }
        let split = if let Some(inode) = append.filter(|_| !fits_append) {
            let address = reserve()?;
            InodeLeaf::encode(page, address, START, geometry.capacity, core::slice::from_ref(&inode))
                .map_err(|_| euclean())?;
            put(address, page)?;
            Some(Child { lower: Key { number: inode.number, name: &[] }, address })
        } else {
            None
        };
        let left = Child { lower: Key { number: lower, name: &[] }, address: replacement };
        Ok(NodeEdit { first, level: 0, left: Some(left), right: split })
    }

    let edited = descend(
        current_root, None, updates, append, remove, geometry, pages, &mut read, &mut reserve, &mut put,
    )?;
    let left = edited.left.ok_or(euclean())?;
    if let Some(right) = edited.right {
        let page = pages.first_mut().ok_or(euclean())?;
        let address = reserve()?;
        Branch::encode(page, Index::Inode, geometry, address, edited.level + 1, &[left, right])?;
        put(address, page)?;
        Ok(address)
    } else {
        Ok(left.address)
    }
}

fn namespace_inode_updates<'a>(
    mount: &IndexedMount,
    numbers: &mut [u64],
    edit: impl Fn(InodeRecord) -> Result<Option<InodeRecord>>,
    rows: &'a mut KVVec<InodeRecord>,
) -> Result<NamespaceInodes<'a>> {
    numbers.sort_unstable();
    let mut previous = 0;
    let mut remove = None;
    for number in numbers.iter().copied().filter(|&number| number != 0) {
        if number == previous {
            continue;
        }
        previous = number;
        let inode = &mount.inodes[mount.inode_index(number)?];
        let updated = edit(inode.record)?;
        if let Some(record) = updated.filter(|_| inode.fits_timestamps()) {
            rows.push(record, GFP_KERNEL)?;
        } else if updated.is_none() && inode.fits_timestamps() && remove.is_none() {
            remove = Some(number);
        } else {
            // Full legacy leaves may require more than one output leaf.
            rows.truncate(0);
            rows.reserve(mount.inodes.len(), GFP_KERNEL)?;
            for inode in &mount.inodes {
                if let Some(record) = edit(inode.record)? {
                    rows.push(record, GFP_KERNEL)?;
                }
            }
            return Ok(NamespaceInodes::All(rows));
        }
    }
    Ok(NamespaceInodes::Paths { updates: rows, append: None, remove })
}

fn merge_directory_rows<'a>(
    mount: &'a IndexedMount,
    leaf: &[Name],
    edits: &[DirectoryEdit<'a>],
    rows: &mut KVVec<DirectoryRecord<'a>>,
) -> Result {
    rows.truncate(0);
    let mut old = leaf.iter().map(|entry| mount.directory_record(entry)).peekable();
    for change in edits {
        let key = change.row.key();
        while old.peek().is_some_and(|row| row.key() < key) {
            rows.push(old.next().ok_or(euclean())?, GFP_KERNEL)?;
        }
        let replaced = old.next_if(|row| row.key() == key);
        if change.remove {
            if replaced.is_none() {
                return Err(euclean());
            }
        } else {
            rows.push(change.row, GFP_KERNEL)?;
        }
    }
    for row in old {
        rows.push(row, GFP_KERNEL)?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DirectorySplit {
    Leaf,
    Parent,
}

struct DirectoryLeafPlan<'a> {
    address: u64,
    first_slot: usize,
    edit_slot: Option<usize>,
    lower: Key<'a>,
    new_lower: Option<Key<'a>>,
    split: Option<usize>,
    rows: KVVec<DirectoryRecord<'a>>,
}

fn plan_directory_leaf<'a>(
    mount: &'a IndexedMount,
    edits: &[DirectoryEdit<'a>],
) -> Result<Option<DirectoryLeafPlan<'a>>> {
    let first = edits.first().ok_or(euclean())?.row;
    let found = mount.directory_slot(first.parent, first.name);
    let previous = found.unwrap_or_else(|slot| slot.saturating_sub(1));
    let Some(entry) = mount.directory_row(previous) else { return Ok(None) };
    let mut start = previous;
    while start > 0 && mount.directory_row(start - 1).is_some_and(|row| row.leaf == entry.leaf) {
        start -= 1;
    }
    let first_row = mount.directory_row(start).ok_or(euclean())?;
    let leaf = entry.leaf;
    let key = mount.directory_record(first_row).key();
    let end = start + usize::from(first_row.leaf_remaining);
    let last = edits.last().ok_or(euclean())?.row.key();
    if mount.directory_row(end).is_some_and(|row| mount.directory_record(row).key() <= last) {
        return Ok(None);
    }
    let old = mount.directory_leaf_rows(start, end - start);
    let mut rows = KVVec::with_capacity(old.len() + usize::from(matches!(edits, [edit] if !edit.remove)), GFP_KERNEL)?;
    let edit_slot = if let [edit] = edits {
        let slot = found.unwrap_or_else(|slot| slot).checked_sub(start).ok_or(euclean())?;
        let replaced = usize::from(found.is_ok());
        if slot + replaced > old.len() || (edit.remove && replaced == 0) {
            return Err(euclean());
        }
        for row in &old[..slot] {
            rows.push(mount.directory_record(row), GFP_KERNEL)?;
        }
        if !edit.remove {
            rows.push(edit.row, GFP_KERNEL)?;
        }
        for row in &old[slot + replaced..] {
            rows.push(mount.directory_record(row), GFP_KERNEL)?;
        }
        Some(slot)
    } else {
        merge_directory_rows(mount, old, edits, &mut rows)?;
        None
    };
    let Some(first) = rows.first() else { return Ok(None) };
    let split = if DirectoryLeaf::fit(&rows) == rows.len() {
        None
    } else {
        let half = rows.len() / 2;
        if !matches!(edits, [change] if !change.remove)
            || first.key() != key
            || DirectoryLeaf::fit(&rows[..half]) != half
            || DirectoryLeaf::fit(&rows[half..]) != rows.len() - half
        {
            return Ok(None);
        }
        Some(half)
    };
    let lower = Key { number: key.0, name: key.1 };
    let new_lower = (first.key() != key).then_some(Key { number: first.parent, name: first.name });
    Ok(Some(DirectoryLeafPlan { address: leaf, first_slot: start, edit_slot, lower, new_lower, split, rows }))
}

/// Stage a leaf split and, if needed, split its parent at the new key.
fn stage_directory_leaf_split<'a>(
    address: u64,
    geometry: extent_wire::Geometry,
    plan: &DirectoryLeafPlan<'a>,
    split: usize,
    stage: bool,
    pages: &mut [extent_wire::Page],
    read: &mut impl FnMut(u64, &mut extent_wire::Page) -> Result,
    reserve: &mut impl FnMut() -> Result<u64>,
    put: &mut impl FnMut(u64, &extent_wire::Page) -> Result,
    parent_split: &mut bool,
) -> Result<Option<(u64, Option<Child<'a>>)>> {
    if address == plan.address {
        return Ok(None);
    }
    let (page, rest) = pages.split_first_mut().ok_or(euclean())?;
    read(address, page)?;
    let (branch, child, _) = Branch::decode_directory_routes(page, geometry, address, plan.lower, None)?;
    let right = plan.rows[split];
    let lower = Key { number: right.parent, name: right.name };
    let sibling = if branch.level > 1 {
        let Some((replacement, sibling)) = stage_directory_leaf_split(child.address, geometry, plan, split,
            stage, rest, read, reserve, put, parent_split)?
        else {
            return Ok(None);
        };
        if let Some(sibling) = sibling {
            Some((replacement, sibling))
        } else {
            if !stage {
                return Ok(Some((address, None)));
            }
            let next = reserve()?;
            namespace_tree::retarget_namespace_children(page, geometry, address, next, &[(child, replacement, None)])?;
            put(next, page)?;
            return Ok(Some((next, None)));
        }
    } else {
        if child.address != plan.address {
            return Err(euclean());
        }
        None
    };
    let child_count = branch.children().count();
    let mut children = KVVec::with_capacity(child_count + 1, GFP_KERNEL)?;
    let mut inserted = None;
    for mut entry in branch.children() {
        if entry.address == child.address {
            let (replacement, extra) = sibling.unwrap_or((entry.address, Child { lower, address: entry.address }));
            inserted = Some(children.len());
            entry.address = replacement;
            children.push(entry, GFP_KERNEL)?;
            children.push(extra, GFP_KERNEL)?;
        } else {
            children.push(entry, GFP_KERNEL)?;
        }
    }
    let slot = inserted.ok_or(euclean())?;
    let split_at = if Branch::fit(&children) == children.len() {
        children.len()
    } else {
        let boundary = slot + 1;
        if branch.level != 1 || Branch::fit(&children[..boundary]) != boundary
            || Branch::fit(&children[boundary..]) != children.len() - boundary
        {
            return Ok(None);
        }
        *parent_split = true;
        boundary
    };
    if !stage {
        let extra = (split_at < children.len()).then_some(Child { lower, address });
        return Ok(Some((address, extra)));
    }
    let scratch = rest.first_mut().ok_or(euclean())?;
    if branch.level == 1 {
        for (index, rows) in [&plan.rows[..split], &plan.rows[split..]].into_iter().enumerate() {
            let next = reserve()?;
            DirectoryLeaf::encode(scratch, next, START, geometry.capacity, rows).map_err(|_| EINVAL)?;
            put(next, scratch)?;
            children[slot + index].address = next;
        }
    }
    let next = reserve()?;
    Branch::encode(scratch, Index::Directory, geometry, next, branch.level, &children[..split_at])?;
    put(next, scratch)?;
    let extra = if split_at < children.len() {
        let address = reserve()?;
        Branch::encode(scratch, Index::Directory, geometry, address, branch.level, &children[split_at..])?;
        put(address, scratch)?;
        Some(Child { lower, address })
    } else {
        None
    };
    Ok(Some((next, extra)))
}

/// Stage the union of affected paths, reading and copying each ancestor once.
#[inline(never)]
fn stage_directory_paths(
    mount: &IndexedMount,
    geometry: extent_wire::Geometry,
    edits: &[DirectoryEdit<'_>],
    pages: &mut [extent_wire::Page],
    mut read: impl FnMut(u64, &mut extent_wire::Page) -> Result,
    mut reserve: impl FnMut() -> Result<u64>,
    mut put: impl FnMut(u64, &extent_wire::Page) -> Result,
    split_staged: &mut Option<DirectorySplit>,
) -> Result<Option<u64>> {
    fn rewrite<'a>(
        address: u64,
        geometry: extent_wire::Geometry,
        plans: &[DirectoryLeafPlan<'a>],
        stage: bool,
        pages: &mut [extent_wire::Page],
        read: &mut impl FnMut(u64, &mut extent_wire::Page) -> Result,
        reserve: &mut impl FnMut() -> Result<u64>,
        put: &mut impl FnMut(u64, &extent_wire::Page) -> Result,
    ) -> Result<Option<(u64, Option<Key<'a>>)>> {
        let (page, rest) = pages.split_first_mut().ok_or(euclean())?;
        if let [plan] = plans {
            if address == plan.address {
                if !stage {
                    return Ok(Some((address, plan.new_lower)));
                }
                let next = reserve()?;
                DirectoryLeaf::encode(page, next, START, geometry.capacity, &plan.rows).map_err(|_| EINVAL)?;
                put(next, page)?;
                return Ok(Some((next, plan.new_lower)));
            }
        }
        read(address, page)?;
        let (_, left, right) = Branch::decode_directory_routes(
            page, geometry, address, plans[0].lower, plans.get(1).map(|plan| plan.lower),
        )?;
        let split = right.filter(|right| right.address != left.address);
        let left_plans = if split.is_some() { &plans[..1] } else { plans };
        let Some((next_left, left_lower)) =
            rewrite(left.address, geometry, left_plans, stage, rest, read, reserve, put)?
        else {
            return Ok(None);
        };
        let left_edit = (left, next_left, left_lower);
        let mut edits = [left_edit; 2];
        let count = if let Some(right) = split {
            let Some((next_right, right_lower)) =
                rewrite(right.address, geometry, &plans[1..], stage, rest, read, reserve, put)?
            else {
                return Ok(None);
            };
            edits[1] = (right, next_right, right_lower);
            2
        } else {
            1
        };
        let edits = &edits[..count];
        let lower = if left.first { left_lower } else { None };
        if !stage {
            return Ok(namespace_tree::directory_children_fit(edits).then_some((address, lower)));
        }
        let next = reserve()?;
        namespace_tree::retarget_namespace_children(page, geometry, address, next, edits)?;
        put(next, page)?;
        Ok(Some((next, lower)))
    }

    let root = mount.checkpoint.directory_root;
    let mut stage_plans = |plans: &[DirectoryLeafPlan<'_>]| -> Result<Option<u64>> {
        let grows = plans.iter().any(|plan| plan.new_lower.is_some_and(|key| {
            key.name.len() > plan.lower.name.len()
        }));
        if grows && rewrite(root, geometry, plans, false, pages, &mut read, &mut reserve, &mut put)?.is_none() {
            return Ok(None);
        }
        let (next, _) = rewrite(root, geometry, plans, true, pages, &mut read, &mut reserve, &mut put)?
            .ok_or(euclean())?;
        Ok(Some(next))
    };
    if let Some(plan) = plan_directory_leaf(mount, edits)? {
        if let Some(split) = plan.split {
            let mut parent_split = false;
            let preflight = stage_directory_leaf_split(root, geometry, &plan, split, false, pages,
                &mut read, &mut reserve, &mut put, &mut parent_split)?;
            if !matches!(preflight, Some((_, None))) {
                return Ok(None);
            }
            let (next, None) = stage_directory_leaf_split(root, geometry, &plan, split, true, pages,
                &mut read, &mut reserve, &mut put, &mut parent_split)?.ok_or(euclean())?
            else {
                return Err(euclean());
            };
            *split_staged = Some(if parent_split { DirectorySplit::Parent } else { DirectorySplit::Leaf });
            return Ok(Some(next));
        }
        return stage_plans(&[plan]);
    }
    if edits.len() != 2 {
        return Ok(None);
    }
    let Some(left) = plan_directory_leaf(mount, &edits[..1])? else { return Ok(None) };
    let Some(right) = plan_directory_leaf(mount, &edits[1..])? else { return Ok(None) };
    if left.address == right.address || left.split.is_some() || right.split.is_some() {
        return Ok(None);
    }
    stage_plans(&[left, right])
}

fn pack_directory(
    mount: &IndexedMount,
    geometry: extent_wire::Geometry,
    mut edits: &[DirectoryEdit<'_>],
    pages: &mut [extent_wire::Page],
    mut read: impl FnMut(u64, &mut extent_wire::Page) -> Result,
    mut reserve: impl FnMut() -> Result<u64>,
    mut put: impl FnMut(u64, &extent_wire::Page) -> Result,
    split_staged: &mut Option<DirectorySplit>,
) -> Result<u64> {
    let mut children = KVVec::new();
    if edits.is_empty() {
        return Ok(mount.checkpoint.directory_root);
    }
    if let Some(root) = stage_directory_paths(mount, geometry, edits, pages, &mut read, &mut reserve, &mut put, split_staged)? {
        return Ok(root);
    }
    let page = &mut pages[0];
    let mut prior = 0;
    let mut rows = KVVec::new();
    while prior < mount.directory_len() || !edits.is_empty() {
        let old_count = mount.directory_row(prior).map_or(0, |row| usize::from(row.leaf_remaining));
        let old_leaf = if old_count == 0 { &[] } else { mount.directory_leaf_rows(prior, old_count) };
        prior += old_count;
        // Route edits to the old leaf's key range so unrelated leaves keep
        // their original addresses even when an edited leaf splits.
        let end = mount.directory_row(prior).map_or(edits.len(), |next| {
            let upper = mount.directory_record(next).key();
            edits.partition_point(|edit| edit.row.key() < upper)
        });
        let (changes, remaining) = edits.split_at(end);
        edits = remaining;
        if changes.is_empty() {
            let first = mount.directory_record(&old_leaf[0]);
            children.push(Child {
                lower: Key { number: first.parent, name: first.name },
                address: old_leaf[0].leaf,
            }, GFP_KERNEL)?;
            continue;
        }

        merge_directory_rows(mount, old_leaf, changes, &mut rows)?;
        let mut window = &rows[..];
        while !window.is_empty() {
            let mut count = DirectoryLeaf::fit(window);
            if count == 0 {
                return Err(euclean());
            }
            // Spread rows between both pages when a full leaf splits in two.
            let half = window.len() / 2;
            if count < window.len() && half < count
                && DirectoryLeaf::fit(&window[half..]) == window.len() - half
            {
                count = half;
            }
            let address = reserve()?;
            DirectoryLeaf::encode(page, address, START, geometry.capacity, &window[..count])
                .map_err(|_| EINVAL)?;
            put(address, page)?;
            children.push(Child {
                lower: Key { number: window[0].parent, name: window[0].name },
                address,
            }, GFP_KERNEL)?;
            window = &window[count..];
        }
    }
    pack_branches(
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
    )
}

impl IndexedMount {
    fn directory_slot(&self, parent: u64, name: &[u8]) -> core::result::Result<usize, usize> {
        if self.directory_sections.is_empty() {
            return self.entries.binary_search_by(|record| (record.parent, self.label(record)).cmp(&(parent, name)));
        }
        let key = (parent, name);
        let slot = self.directory_partition(|row| (row.parent, self.label(row)) < key);
        if self.directory_row(slot).is_some_and(|row| (row.parent, self.label(row)) == key) {
            Ok(slot)
        } else {
            Err(slot)
        }
    }

    fn has_directory_entries(&self, parent: u64) -> bool {
        let slot = self.directory_partition(|row| row.parent < parent);
        self.directory_row(slot).is_some_and(|row| row.parent == parent)
    }

    fn directory_branch(&self, level: u8, lower: Key<'_>) -> Option<u64> {
        let first = self.directory_slot(lower.number, lower.name).ok()?;
        let branches = &self.directory_branches[usize::from(level - 1)];
        let index = branches.binary_search_by_key(&first, |branch| branch.first_entry).ok()?;
        Some(branches[index].address)
    }

    fn directory_record(&self, entry: &Name) -> DirectoryRecord<'_> {
        DirectoryRecord {
            parent: entry.parent,
            inode: entry.inode,
            name: self.label(entry),
        }
    }
}

const NAMESPACE_STAGE_PAGES: usize = WALK_PAGES + INDEXED_METADATA_BATCH_PAGES;

fn namespace_stage_pages() -> usize {
    // SAFETY: The helper reads only the online CPU mask.
    NAMESPACE_STAGE_PAGES * if unsafe { cfs_indexed_can_split_scan() } { 2 } else { 1 }
}

struct NamespacePathReadback {
    inode: Result<KVVec<NamePathEdit>>,
    directory: Result<KVVec<NamePathEdit>>,
}

impl InodeScanDevice {
    fn stage_namespace_path(
        self,
        root: u64,
        geometry: extent_wire::Geometry,
        updates: &[InodeRecord],
        append: Option<(InodeRecord, bool)>,
        remove: Option<u64>,
        scratch: &mut [extent_wire::Page],
        reserve: impl FnMut() -> Result<u64>,
        verify: Option<(extent_wire::Geometry, InodeNameEditView<'_>, &[InodeRecord])>,
    ) -> Result<(u64, u64, Option<Result<KVVec<NamePathEdit>>>)> {
        let (pages, staging) = scratch.split_at_mut(WALK_PAGES);
        let mut batch = IndexedWriteBatch::from_storage(IndexedBatchStorage::Borrowed(staging), None)?;
        let read = |offset, page: &mut extent_wire::Page| {
            // SAFETY: The pinned transaction owns the scratch buffer.
            kernel::error::to_result(unsafe { cfs_read_bytes(self.0, offset, page.as_mut_ptr(), PAGE) })
        };
        let put = |offset, page: &extent_wire::Page| {
            // SAFETY: The shared allocator issues each reservation once.
            unsafe { batch.queue_metadata(self.0, offset, page) }
        };
        let next = stage_inode_paths(root, geometry, updates, append, remove, pages, read, reserve, put)?;
        // SAFETY: The worker and its reservations are pinned until this returns.
        unsafe { batch.submit(self.0)? };
        drop(batch);
        let staged = super::monotonic::now_ns();
        let readback = verify.map(|(geometry, view, records)| {
            let mut edits = KVVec::new();
            verify_name_edit_path(self.0, geometry, (root, next),
                NameEditTree::Inode(view, records, None), None, scratch, &mut edits)?;
            Ok(edits)
        });
        Ok((next, staged, readback))
    }
}

// SAFETY: The caller pins sb and serializes the free-space reservations.
// `free` must yield unique blocks outside both retained checkpoints and any
// pages already staged by the transaction.
unsafe fn stage_namespace(
    sb: *mut c_void,
    mount: &IndexedMount,
    inodes: NamespaceInodes<'_>,
    edits: &[DirectoryEdit<'_>],
    attributes: Option<&[super::attribute_page::Attribute<'_>]>,
    scratch: &mut Buffer,
    free: &mut (impl Iterator<Item = u64> + Send),
    readback: Option<(&[InodeRecord], &mut Option<NamespacePathReadback>)>,
) -> Result<(u64, u64, Option<u64>, Option<DirectorySplit>)> {
    let current = mount.checkpoint;
    let classify_append = |record| {
        let fits = mount.inodes.len().checked_sub(1).is_some_and(|last| {
            inode_leaf_range(mount, last).len() < inode_page::MAX_RECORDS
        });
        (record, fits)
    };
    let geometry = current.geometry()?;
    let pack_start = super::monotonic::now_ns();
    let pages = scratch.bytes_mut().as_chunks_mut::<PAGE>().0;
    if let NamespaceInodes::Paths { updates, append, remove } = &inodes {
        // SAFETY: This query reads only the online CPU mask.
        if !edits.is_empty() && attributes.is_none() && unsafe { cfs_indexed_can_split_scan() }
            && pages.len() >= 2 * NAMESPACE_STAGE_PAGES
        {
            let (inode, directory) = pages[..2 * NAMESPACE_STAGE_PAGES].split_at_mut(NAMESPACE_STAGE_PAGES);
            let allocator = KBox::pin_init(kernel::new_mutex!(free), GFP_KERNEL)?;
            let allocator = allocator.as_ref().get_ref();
            let reserve = || allocator.lock().next().ok_or(ENOSPC);
            let device = InodeScanDevice(sb);
            let verify = readback.as_ref().map(|(records, _)| -> Result<_> {
                let sequence = current.sequence.checked_add(1).ok_or(ENOSPC)?;
                let geometry = IndexedCheckpoint { sequence, ..current }.geometry()?;
                let view = InodeNameEditView {
                    inodes: &mount.inodes,
                    branches: &mount.inode_branches,
                    next_inode: current.next_inode,
                };
                Ok((geometry, view, *records))
            }).transpose()?;
            let append = append.map(classify_append);
            let ((inode_root, inode_staged, inode_readback), (directory_root, split, directory_staged, directory_readback)) =
                indexed_parallel(sb, false,
                || device.stage_namespace_path(current.inode_root, geometry, updates, append, *remove, inode, reserve, verify),
                || {
                    let (pages, staging) = directory.split_at_mut(WALK_PAGES);
                    let mut batch = IndexedWriteBatch::from_storage(IndexedBatchStorage::Borrowed(staging), None)?;
                    let read = |offset, page: &mut extent_wire::Page| {
                        // SAFETY: The mounted checkpoint pins the old namespace pages.
                        kernel::error::to_result(unsafe { cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE) })
                    };
                    let put = |offset, page: &extent_wire::Page| {
                        // SAFETY: The shared allocator issues each reservation once.
                        unsafe { batch.queue_metadata(sb, offset, page) }
                    };
                    let mut split = None;
                    let root = pack_directory(mount, geometry, edits, pages, read, reserve, put, &mut split)?;
                    // SAFETY: The device and reserved pages stay pinned through submission.
                    unsafe { batch.submit(sb)? };
                    drop(batch);
                    let staged = super::monotonic::now_ns();
                    let readback = verify.map(|(geometry, _, _)| -> Result<Option<KVVec<NamePathEdit>>> {
                        let Some(plan) = plan_directory_leaf(mount, edits)? else { return Ok(None) };
                        if plan.split.is_some() != split.is_some()
                            || plan.new_lower.is_some_and(|key| key.name.len() > plan.lower.name.len())
                        {
                            return Ok(None);
                        }
                        let mut changes = KVVec::new();
                        verify_name_edit_path(sb, geometry, (current.directory_root, root),
                            NameEditTree::Directory(mount, core::slice::from_ref(&plan), split == Some(DirectorySplit::Parent)),
                            None, directory, &mut changes)?;
                        Ok(Some(changes))
                    }).and_then(Result::transpose);
                    Ok((root, split, staged, readback))
                })?;
            if let (Some((_, output)), Some(inode), Some(directory)) =
                (readback, inode_readback, directory_readback)
            {
                *output = Some(NamespacePathReadback { inode, directory });
            }
            // SAFETY: The device stays live until both jobs have joined.
            unsafe { cfs_account_indexed_namespace_pack(sb, inode_staged.max(directory_staged) - pack_start) };
            return Ok((inode_root, directory_root, None, split));
        }
    }
    let (pages, staging) = pages
        .split_at_mut_checked(WALK_PAGES).ok_or(euclean())?;
    let storage = IndexedBatchStorage::Borrowed(
        staging.get_mut(..INDEXED_METADATA_BATCH_PAGES).ok_or(euclean())?,
    );
    let mut batch = IndexedWriteBatch::from_storage(storage, None)?;
    let mut reserve = || free.next().ok_or(ENOSPC);
    let mut put = |offset, page: &extent_wire::Page| {
        // SAFETY: Every page is reserved outside the retained roots.
        unsafe { batch.queue_metadata(sb, offset, page) }
    };
    let mut read = |offset, page: &mut extent_wire::Page| {
        // SAFETY: The mounted checkpoint pins the old namespace pages.
        kernel::error::to_result(unsafe { cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE) })
    };
    let inode_root = match inodes {
        NamespaceInodes::All(inodes) => {
            pack_inodes(mount, geometry, inodes, &mut pages[0], &mut reserve, &mut put)?
        }
        NamespaceInodes::Paths { updates, append, remove } => {
            stage_inode_paths(current.inode_root, geometry, updates, append.map(classify_append), remove, pages,
                &mut read, &mut reserve, &mut put)?
        }
    };
    let mut split_staged = None;
    let directory_root = pack_directory(
        mount, geometry, edits, pages, &mut read, &mut reserve, &mut put, &mut split_staged,
    )?;
    let page = &mut pages[0];
    let attribute_root = attributes.map(|records| {
        pack_attributes(geometry, records, page, &mut reserve, &mut put)
    }).transpose()?;
    // SAFETY: The device and all reserved buffers remain live through I/O.
    unsafe { batch.submit(sb)? };
    // SAFETY: The caller pins the device for the entire staging pass.
    unsafe { cfs_account_indexed_layout_phase(sb, pack_start, IndexedLayoutPhase::NamespacePack) };
    Ok((inode_root, directory_root, attribute_root, split_staged))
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

// Keep symlink allocation and I/O scratch off the regular create stack.
// SAFETY: The snapshot lock pins the mount and serializes free-space changes.
#[inline(never)]
unsafe fn stage_indexed_symlink(
    sb: *mut c_void,
    mount: &IndexedMount,
    number: u64,
    sequence: u64,
    target: &[u8],
    scratch: &mut Buffer,
) -> Result<(u64, IndexedExtentEdit)> {
    let current = mount.checkpoint;
    let geometry = current.geometry()?;
    let alignment = if geometry.packed { extent_wire::PACKED_ALIGNMENT } else { PAGE as u64 };
    let bytes = (target.len() as u64).next_multiple_of(alignment);
    let mut payload = Buffer::new(bytes as usize)?;
    payload.bytes_mut()[..target.len()].copy_from_slice(target);
    let [page, sibling, ancestors @ ..] = scratch.bytes_mut().as_chunks_mut::<PAGE>().0 else {
        return Err(euclean());
    };
    let path = extent_wire::update_path::<kernel::error::Error>(
        current.extent_root, geometry, (number, 0), true, page, ancestors,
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
        stored: target.len() as u32,
        logical: target.len() as u32,
        visible: target.len() as u32,
        codec: if geometry.packed { extent_wire::PACKED_CODEC } else { super::disk_v2::RAW },
        crc: super::kernel_crc32(target),
    };
    let (_, gaps) = mount.allocator.as_ref().ok_or(EROFS)?;
    let plan = if geometry.packed {
        extent_wire::Reservation::plan_packed(gaps.iter().cloned(), bytes, path.required())
    } else {
        extent_wire::Reservation::plan(gaps.iter().cloned(), bytes, path.required())
    }.ok_or(ENOSPC)?;
    // SAFETY: The device and reservations remain pinned under the checkpoint lock.
    let (root, edit, batch) = unsafe {
        stage_indexed_extent(sb, plan, path, extent_wire::EditGeneration::Successor,
            sibling, extent, payload.bytes(), 0, None)?
    };
    // SAFETY: The aligned payload and staged metadata are reserved through completion.
    unsafe { batch.submit(sb)? };
    Ok((root, edit))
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
    let _stage = DebugStage::enter(c"cfs_prepare_indexed_name");
    // SAFETY: The caller holds the exclusive snapshot lock and pins the mount.
    let mount = unsafe { &mut *metadata.cast::<IndexedMount>() };
    let pages = namespace_stage_pages()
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
            if current.format == indexed_checkpoint::IndexedFormat::Classic {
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
        let mounted_parent = &mount.inodes[mount.inode_index(parent)?];
        if !directory(mounted_parent.record) {
            return Err(EINVAL);
        }
        let edit_start = super::monotonic::now_ns();
        let new_inode = InodeRecord {
            number,
            mode: entry.mode,
            uid: entry.uid,
            gid: entry.gid,
            links: if entry.directory { 2 } else { u32::from(name.is_some()) },
            size: target.len() as u64,
            allocated: if current.format == indexed_checkpoint::IndexedFormat::Packed {
                (target.len() as u64).next_multiple_of(extent_wire::PACKED_ALIGNMENT)
            } else if symlink {
                PAGE as u64
            } else {
                0
            },
            atime_ns: entry.atime_ns as i64,
            mtime_ns: entry.mtime_ns as i64,
            ctime_ns: entry.ctime_ns as i64,
        };
        let mut parent_record = mounted_parent.record;
        if !link && entry.directory {
            parent_record.links = parent_record.links.checked_add(1).ok_or(ENOSPC)?;
        }
        if name.is_some() {
            parent_record.mtime_ns = entry.ctime_ns as i64;
            parent_record.ctime_ns = entry.ctime_ns as i64;
        }
        let mut rows = KVVec::new();
        let inodes = if link {
            let edit = |mut record: InodeRecord| -> Result<Option<InodeRecord>> {
                if record.number == parent {
                    record = parent_record;
                } else if record.number == number {
                    record.links = record.links.checked_add(1).ok_or(ENOSPC)?;
                    record.ctime_ns = entry.ctime_ns as i64;
                }
                Ok(Some(record))
            };
            namespace_inode_updates(mount, &mut [parent, number], edit, &mut rows)?
        } else if name.is_none() || mounted_parent.fits_timestamps() {
            NamespaceInodes::Paths {
                updates: name.map_or(&[][..], |_| core::slice::from_ref(&parent_record)),
                append: Some(new_inode),
                remove: None,
            }
        } else {
            rows.reserve(mount.inodes.len().checked_add(1).ok_or(EOVERFLOW)?, GFP_KERNEL)?;
            for inode in &mount.inodes {
                rows.push(if inode.record.number == parent { parent_record } else { inode.record }, GFP_KERNEL)?;
            }
            rows.push(new_inode, GFP_KERNEL)?;
            NamespaceInodes::All(&rows)
        };
        if name.is_some_and(|name| mount.directory_slot(parent, name).is_ok()) {
            return Err(EEXIST);
        }
        let edit = name.map(|name| DirectoryEdit {
            row: DirectoryRecord { parent, inode: number, name },
            remove: false,
        });
        let edits = edit.as_slice();
        let mut extent_root = current.extent_root;
        let mut extent_edit = None;
        if symlink {
            // SAFETY: The snapshot lock pins the old roots and reservations.
            let (root, edit) = unsafe {
                stage_indexed_symlink(sb, mount, number, sequence, target, scratch)?
            };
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
            let geometry = current.geometry()?;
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
                let payload = plan.payload_range();
                (payload.end <= *offset || payload.start >= *offset + PAGE as u64)
                    && !plan.metadata().contains(offset)
            })
        });
        // SAFETY: The snapshot lock serializes reservations and the iterator
        // excludes the target and extent pages staged above.
        let attribute_records = (!inherited_acls.is_null()).then(|| attribute_rows.records()).transpose()?;
        let local_link = link && matches!(&inodes, NamespaceInodes::Paths { .. });
        let local_create = !link && name.is_some()
            && matches!(&inodes, NamespaceInodes::Paths { .. })
            && mount.inodes.len().checked_sub(1).is_some_and(|last| {
                local_inode_append(mount, last)
            });
        let created_records = [parent_record, new_inode];
        let (local_records, change) = if local_create {
            (&created_records[..], LocalNameChange::Create)
        } else {
            let updates = match &inodes {
                NamespaceInodes::Paths { updates, .. } => *updates,
                NamespaceInodes::All(_) => &[],
            };
            (updates, LocalNameChange::Link(number))
        };
        // SAFETY: The cache policy is fixed while the mount is live.
        let local_name = (local_link || local_create) && unsafe { cfs_indexed_cache_namespace_leaves() };
        let mut paths = None;
        let directory_height = mount.directory_branches.iter()
            .rposition(|level| !level.is_empty()).map_or(1, |level| level + 2);
        let early = local_name && mount.current_gaps.is_some() && mount.claim_segments.0.len() < 128
            && !mount.directory_sections.is_empty()
            && 2 * usize::from(mount.inode_height) <= NAMESPACE_STAGE_PAGES
            && 2 * directory_height + 1 <= NAMESPACE_STAGE_PAGES;
        // SAFETY: The device remains pinned as the edit moves to namespace packing.
        unsafe { cfs_account_indexed_layout_phase(sb, edit_start, IndexedLayoutPhase::NamespaceEdit) };
        let (inode_root, directory_root, staged_attributes, split_staged) = unsafe {
            stage_namespace(sb, mount, inodes, edits, attribute_records.as_deref(), scratch, &mut free, early.then_some((local_records, &mut paths)))?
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
        let local_tmpfile = name.is_none() && attribute_root == mount.attribute_root
            && mount.totals.is_some()
            && mount.inodes.len().checked_sub(1).is_some_and(|last| {
                local_inode_append(mount, last)
            })
            // SAFETY: The policy is immutable for this mount.
            && unsafe { cfs_indexed_cache_namespace_leaves() };
        if local_tmpfile {
            // SAFETY: The checkpoint slot and snapshot lock pin both paths.
            let staged = unsafe {
                stage_indexed_inode_delta(sb, mount, next, new_inode, &[], InodeDeltaKind::Append, scratch)?
            };
            // SAFETY: The caller owns the exclusive output slot.
            unsafe { prepared.write(KBox::into_raw(staged)) };
            return Ok(());
        }
        if local_name && attribute_root == mount.attribute_root {
            // SAFETY: The snapshot lock pins the mounted trees and staged paths.
            if unsafe { prepare_local_name_edit::<false>(sb, mount, next, local_records, edits, change, extent_edit.as_ref(), split_staged, scratch, prepared, paths) }? {
                return Ok(());
            }
        }
        // SAFETY: C pins the device, serializes staging, and lends the output.
        unsafe { prepare_indexed_root_update(sb, mount, next, attribute_root, extent_edit.as_ref().map_or(&[], core::slice::from_ref), true, scratch, prepared)? };
        Ok(())
    });
    result.map_or_else(|error| error.to_errno(), |()| 0)
}

struct NamePathEdit {
    before: u64,
    after: u64,
    level: u8,
    slot: usize,
    rows: usize,
}

struct NameLinkChange {
    target: usize,
    orphan: Option<usize>,
    remove: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LocalNameChange {
    Rename(Option<u64>),
    Link(u64),
    Create,
    RemoveDirectory(u64),
}

struct RemovedDirectory {
    inode: usize,
    parent: usize,
    parent_fixups: KVVec<(usize, core::num::NonZeroU32)>,
}

enum DirectoryFollowup {
    None,
    ShiftBranches(usize, isize),
    Edit(KBox<DirectoryCacheEdit>),
}

struct DirectoryCacheEdit {
    directory: KVVec<Name>,
    names: KVVec<u8>,
    directory_slot: usize,
    directory_section: Option<usize>,
    name_start: usize,
    old_name_end: usize,
    row_shift: isize,
    followup: DirectoryFollowup,
    move_prefix: bool,
}

struct MovedDirectory {
    inode: usize,
    old_parent: usize,
    new_parent: core::num::NonZeroU32,
}

struct LocalNameEdit {
    inode_path: KVVec<NamePathEdit>,
    directory_path: KVVec<NamePathEdit>,
    inodes: KVVec<InodeRecord>,
    directory: DirectoryCacheEdit,
    inode_pages: NamespaceClaimEdit,
    directory_pages: NamespaceClaimEdit,
    patch: KVVec<ClaimSegment>,
    space: PagedSpace,
    gaps: PagedGaps,
    current_gaps: Option<PagedGaps>,
    link: Option<NameLinkChange>,
    created: Option<(MountedInode, usize)>,
    removed_directory: Option<RemovedDirectory>,
    moved_directory: Option<MovedDirectory>,
    payload: extent_wire::PayloadTotals,
    totals: Option<(u64, u64)>,
}

impl DirectoryCacheEdit {
    fn apply(mut self, sb: *mut c_void, mount: &mut IndexedMount) {
        // Apply the higher section first so both sets of offsets refer to
        // the same predecessor.
        let followup = core::mem::replace(&mut self.followup, DirectoryFollowup::None);
        let interleaf_shift = match followup {
            DirectoryFollowup::None => None,
            DirectoryFollowup::ShiftBranches(end, shift) => Some((end, shift)),
            DirectoryFollowup::Edit(edit) => {
                KBox::into_inner(edit).apply(sb, mount);
                None
            }
        };
        let range = self.directory_slot..self.directory_slot + self.directory.len();
        let (section_start, entries, names) = if let Some(index) = self.directory_section {
            let section = &mut mount.directory_sections[index];
            (section.first, &mut section.rows, &mut section.names)
        } else {
            (0, &mut mount.entries, &mut mount.names)
        };
        let local = range.start - section_start..range.end - section_start;
        let row_shift = self.row_shift;
        let old_end = local.end.wrapping_add_signed(-row_shift);
        let new_name_end = self.name_start + self.names.len();
        let shift = new_name_end as isize - self.old_name_end as isize;
        // Row and name storage can move independently. Only split large
        // moves so worker scheduling does not dominate nearby edits.
        let shifted_rows = if self.move_prefix { local.start } else { entries.len() - old_end };
        // SAFETY: The capability query only reads the kernel CPU mask.
        let parallel = row_shift != 0 && shifted_rows >= 131_072 && unsafe { cfs_indexed_can_split_scan() };
        let prefix_name_begin = entries.first().map_or(0, |row| row.start);
        let mut move_rows = || {
            if self.move_prefix {
                entries.move_prefix(sb, local.start, -row_shift, -shift, parallel);
            } else if row_shift != 0 {
                let len = entries.len();
                if row_shift > 0 {
                    entries.resize(len + 1, self.directory[0], GFP_KERNEL)
                        .expect("reserved directory row");
                }
                let rows = &mut entries[old_end.min(local.end)..];
                shift_name_rows(sb, rows, row_shift, shift, parallel);
                if row_shift < 0 {
                    entries.truncate(len - 1);
                }
            } else if shift != 0 {
                for entry in &mut entries[local.end..] {
                    entry.start = entry.start.wrapping_add_signed(shift);
                }
            }
            entries[local.clone()].copy_from_slice(&self.directory);
            Ok(())
        };
        let mut move_names = || {
            if self.move_prefix {
                let old_begin = prefix_name_begin;
                let next_begin = old_begin.wrapping_add_signed(-shift);
                names.copy_within(old_begin..self.name_start, next_begin);
                let new_start = self.old_name_end - self.names.len();
                names[new_start..self.old_name_end].copy_from_slice(&self.names);
                return Ok(());
            }
            if shift != 0 {
                let old_len = names.len();
                let new_len = old_len.wrapping_add_signed(shift);
                if shift > 0 {
                    names.resize(new_len, 0, GFP_KERNEL).expect("reserved rename name bytes");
                }
                names.copy_within(self.old_name_end..old_len, new_name_end);
                names.truncate(new_len);
            }
            names[self.name_start..new_name_end].copy_from_slice(&self.names);
            Ok(())
        };
        if parallel && shift != 0 {
            indexed_parallel(sb, false, move_names, move_rows)
                .expect("infallible directory cache shift");
        } else {
            move_rows().expect("infallible directory row shift");
            move_names().expect("infallible directory name shift");
        }
        let old_end = old_end + section_start;
        if let Some(index) = self.directory_section {
            for section in &mut mount.directory_sections[index + 1..] {
                section.first = section.first.wrapping_add_signed(row_shift);
            }
        }
        if let Some((boundary, shift)) = interleaf_shift {
            for level in &mut mount.directory_branches {
                let start = level.partition_point(|branch| branch.first_entry <= range.start);
                let end = level.partition_point(|branch| branch.first_entry <= boundary);
                for branch in &mut level[start..end] {
                    branch.first_entry = branch.first_entry.wrapping_add_signed(shift);
                }
                if row_shift != 0 {
                    for branch in &mut level[end..] {
                        branch.first_entry = branch.first_entry.wrapping_add_signed(row_shift);
                    }
                }
            }
        } else if row_shift != 0 {
            for level in &mut mount.directory_branches {
                let start = level.partition_point(|branch| branch.first_entry <= range.start);
                for branch in &mut level[start..] {
                    branch.first_entry = branch.first_entry.wrapping_add_signed(row_shift);
                }
            }
        }
        // Keep verified row matches. Reuse separately checks each run's
        // byte offset, so a shifted name span cannot reuse stale rows.
        let mut kept = 0;
        for index in 0..mount.spare_directory.matches.len() {
            let run = &mount.spare_directory.matches[index];
            let mut start = run.start;
            let end = start + run.prior.len();
            let mut prior = run.prior.clone();
            if start < old_end && range.start < end {
                let left = range.start.saturating_sub(start);
                let right = end.saturating_sub(old_end);
                if left >= right {
                    prior.end = prior.start + left;
                } else {
                    start = end - right;
                    prior.start = prior.end - right;
                }
            }
            if !prior.is_empty() {
                if start >= old_end {
                    start = start.wrapping_add_signed(row_shift);
                }
                mount.spare_directory.matches[kept] = CarriedInodes { start, prior };
                kept += 1;
            }
        }
        mount.spare_directory.matches.truncate(kept);
    }

    fn reserve(&self, mount: &mut IndexedMount) -> Result {
        if self.move_prefix {
            return Ok(());
        }
        let (entries, names) = if let Some(index) = self.directory_section {
            let section = &mut mount.directory_sections[index];
            (&mut section.rows, &mut section.names)
        } else {
            (&mut mount.entries, &mut mount.names)
        };
        names.reserve(self.names.len().saturating_sub(self.old_name_end - self.name_start), GFP_KERNEL)?;
        if self.row_shift > 0 {
            entries.reserve(1, GFP_KERNEL)?;
        }
        Ok(())
    }
}

impl LocalNameEdit {
    fn apply(self, sb: *mut c_void, mount: &mut IndexedMount, next: IndexedCheckpoint) {
        mount.spare_inodes.advance(mount.checkpoint.sequence, next.sequence, 0..0);
        for edit in &self.inode_path {
            if edit.level == 0 {
                let range = edit.slot..edit.slot + edit.rows;
                mount.spare_inodes.invalidate(range.clone());
                // Cached subtree walks use the leaf index to collect
                // claims even when they never read the individual leaves.
                let leaves = &mut mount.inode_branches[0];
                if edit.before == 0 {
                    leaves.push(NamespaceBranch { first_entry: edit.slot, address: edit.after }, GFP_KERNEL)
                        .expect("reserved named inode leaf");
                    continue;
                }
                let leaf = leaves.binary_search_by_key(&edit.slot, |entry| entry.first_entry)
                    .expect("verified rename inode leaf");
                if edit.after == 0 {
                    leaves.copy_within(leaf + 1.., leaf);
                    leaves.truncate(leaves.len() - 1);
                    continue;
                }
                leaves[leaf].address = edit.after;
                for inode in &mut mount.inodes[range] {
                    inode.set_leaf(edit.after);
                }
            } else {
                mount.inode_branches[usize::from(edit.level)][edit.slot].address = edit.after;
            }
        }
        for record in &self.inodes {
            let slot = mount.inode_index(record.number).expect("verified rename inode");
            mount.inodes[slot].record = *record;
        }
        if let Some((inode, parent)) = self.created {
            mount.inodes[parent].links = mount.inodes[parent].record.links;
            mount.inodes.push(inode, GFP_KERNEL).expect("reserved local create inode");
        }
        if let Some(moved) = self.moved_directory {
            let new_parent = (moved.new_parent.get() - 1) as usize;
            mount.inodes[moved.old_parent].links = mount.inodes[moved.old_parent].record.links;
            mount.inodes[new_parent].links = mount.inodes[new_parent].record.links;
            mount.inodes[moved.inode].parent = Some(moved.new_parent);
        }
        if let Some(removed) = self.removed_directory {
            mount.inodes[removed.parent].links = mount.inodes[removed.parent].record.links;
            remove_cached_inode(mount, removed.inode, removed.parent_fixups);
        }
        if let Some(link) = &self.link {
            let inode = &mut mount.inodes[link.target];
            inode.links = inode.record.links;
            if let Some(orphan) = link.orphan {
                let len = mount.orphan_numbers.len();
                if link.remove {
                    mount.orphans.inodes += 1;
                    mount.orphans.allocated_bytes += inode.record.allocated;
                    mount.orphan_numbers.resize(len + 1, inode.record.number, GFP_KERNEL)
                        .expect("reserved orphan row");
                    mount.orphan_numbers.copy_within(orphan..len, orphan + 1);
                    mount.orphan_numbers[orphan] = inode.record.number;
                } else {
                    mount.orphans.inodes -= 1;
                    mount.orphans.allocated_bytes -= inode.record.allocated;
                    mount.orphan_numbers.copy_within(orphan + 1.., orphan);
                    mount.orphan_numbers.truncate(len - 1);
                }
            }
        }
        for edit in &self.directory_path {
            if edit.level > 0 && edit.before != 0 {
                mount.directory_branches[usize::from(edit.level - 1)][edit.slot].address = edit.after;
            }
        }
        self.directory.apply(sb, mount);
        if let Some(edit) = self.directory_path.iter().find(|edit| edit.level == 1 && edit.before == 0) {
            let branches = &mut mount.directory_branches[0];
            branches.push(NamespaceBranch { first_entry: edit.rows, address: edit.after }, GFP_KERNEL)
                .expect("reserved directory branch");
            branches[edit.slot..].rotate_right(1);
        }
        self.inode_pages.apply(&mut mount.inode_pages);
        self.directory_pages.apply(&mut mount.directory_pages);
        mount.claim_segments.publish(self.patch);
        let (claims, gaps) = mount.allocator.as_mut().expect("verified namespace allocator");
        *gaps = self.gaps;
        claims.payload = self.payload;
        mount.totals = self.totals;
        mount.current_gaps = self.current_gaps;
        mount.space = self.space;
        mount.roots = 2;
        mount.checkpoint = next;
    }
}

#[derive(Clone, Copy)]
struct InodeNameEditView<'a> {
    inodes: &'a [MountedInode],
    branches: &'a InodeBranches,
    next_inode: u64,
}

#[derive(Clone, Copy)]
enum NameEditTree<'a> {
    Inode(InodeNameEditView<'a>, &'a [InodeRecord], Option<u64>),
    Directory(&'a IndexedMount, &'a [DirectoryLeafPlan<'a>], bool),
}

fn verify_name_edit_path(
    sb: *mut c_void,
    geometry: extent_wire::Geometry,
    roots: (u64, u64),
    tree: NameEditTree<'_>,
    sibling: Option<Child<'_>>,
    pages: &mut [extent_wire::Page],
    changes: &mut KVVec<NamePathEdit>,
) -> Result {
    let (before, after) = roots;
    let [old_page, new_page, rest @ ..] = pages else { return Err(euclean()) };
    if before == after || !geometry.contains_page(before) || !geometry.contains_page(after) {
        return Err(euclean());
    }
    for (address, page) in [(before, &mut *old_page), (after, &mut *new_page)] {
        // SAFETY: C pins the device and the verifier owns this read buffer.
        kernel::error::to_result(unsafe { cfs_read_bytes(sb, address, page.as_mut_ptr(), PAGE) })?;
    }
    let index = match tree {
        NameEditTree::Inode(..) => Index::Inode,
        NameEditTree::Directory(..) => Index::Directory,
    };
    if namespace_tree::is_branch(old_page) {
        let old = Branch::decode(old_page, index, geometry, before)?;
        let new = Branch::decode(new_page, index, geometry, after)?;
        if old.level != new.level {
            return Err(euclean());
        }
        let first = old.children().next().ok_or(euclean())?.lower;
        let (branches, first_slot) = match tree {
            NameEditTree::Inode(view, ..) => (&view.branches[usize::from(old.level)], inode_index_in(view.inodes, first.number)?),
            NameEditTree::Directory(mount, ..) => (&mount.directory_branches[usize::from(old.level - 1)],
                mount.directory_slot(first.number, first.name).map_err(|_| euclean())?),
        };
        let slot = branches.binary_search_by_key(&first_slot, |branch| branch.first_entry).map_err(|_| euclean())?;
        if branches[slot].address != before {
            return Err(euclean());
        }
        changes.push(NamePathEdit { before, after, level: old.level, slot, rows: 0 }, GFP_KERNEL)?;
        let (sibling_branch, rest) = if let Some(sibling) = sibling {
            let NameEditTree::Directory(mount, [plan], true) = tree else { return Err(euclean()) };
            if old.level != 1 || sibling.address == before || sibling.address == after {
                return Err(euclean());
            }
            let split = plan.split.ok_or(euclean())?;
            let (page, rest) = rest.split_first_mut().ok_or(euclean())?;
            // SAFETY: The verifier owns the buffer and the device is pinned.
            kernel::error::to_result(unsafe { cfs_read_bytes(sb, sibling.address, page.as_mut_ptr(), PAGE) })?;
            let branch = Branch::decode(page, Index::Directory, geometry, sibling.address)?;
            if branch.level != 1 || branch.children().next().map(|child| child.lower) != Some(sibling.lower)
                || (sibling.lower.number, sibling.lower.name) != plan.rows[split].key()
            {
                return Err(euclean());
            }
            let leaf_start = mount.directory_slot(plan.lower.number, plan.lower.name).map_err(|_| euclean())?;
            changes.push(NamePathEdit {
                before: 0, after: sibling.address, level: 1, slot: slot + 1, rows: leaf_start + split,
            }, GFP_KERNEL)?;
            (Some(branch), rest)
        } else {
            (None, rest)
        };
        let mut old_children = old.children().peekable();
        let mut new_children = new.children().chain(sibling_branch.iter().flat_map(Branch::children));
        let mut pending = match tree { NameEditTree::Inode(_, inodes, _) => inodes, _ => &[] };
        let mut appended = None;
        if let NameEditTree::Inode(view, ..) = tree {
            if old.level == 1 && pending.last().is_some_and(|inode| inode.number == view.next_inode) {
                let last = view.inodes.len().checked_sub(1).ok_or_else(euclean)?;
                if inode_leaf_range_in(view.inodes, last).len() >= inode_page::MAX_RECORDS {
                    let (record, existing) = pending.split_last().ok_or_else(euclean)?;
                    appended = Some((*record, view.inodes.len()));
                    pending = existing;
                }
            }
        }
        let mut directory_plans = match tree {
            NameEditTree::Directory(_, plans, _) => plans,
            _ => &[],
        };
        while let Some(child) = old_children.next() {
            if let NameEditTree::Inode(view, _, Some(number)) = tree {
                if old.level == 1 && child.lower.number == number {
                    let index = inode_index_in(view.inodes, number)?;
                    if inode_leaf_range_in(view.inodes, index).len() == 1 {
                        let leaves = &view.branches[0];
                        let slot = leaves.binary_search_by_key(&index, |leaf| leaf.first_entry)
                            .map_err(|_| euclean())?;
                        if child.lower == first || view.inodes[index].leaf() != child.address
                            || leaves[slot].address != child.address
                        {
                            return Err(euclean());
                        }
                        changes.push(NamePathEdit {
                            before: child.address, after: 0, level: 0, slot: index, rows: 1,
                        }, GFP_KERNEL)?;
                        continue;
                    }
                }
            }
            let replacement = new_children.next().ok_or(euclean())?;
            let upper = old_children.peek().map(|next| next.lower);
            let nested = match tree {
                NameEditTree::Inode(view, _, removal) => {
                    let removal = removal.filter(|&number| child.lower.number <= number
                        && upper.is_none_or(|upper| number < upper.number));
                    let count = upper.map_or(pending.len(), |upper| pending.partition_point(|row| row.number < upper.number));
                    let (wanted, remaining) = pending.split_at(count);
                    pending = remaining;
                    (!wanted.is_empty() || removal.is_some()).then_some(NameEditTree::Inode(view, wanted, removal))
                }
                NameEditTree::Directory(mount, _, parent_split) => {
                    let count = upper.map_or(directory_plans.len(), |upper| {
                        directory_plans.partition_point(|plan| plan.lower < upper)
                    });
                    let (plans, rest) = directory_plans.split_at(count);
                    directory_plans = rest;
                    if plans.first().is_some_and(|plan| plan.lower < child.lower) {
                        return Err(euclean());
                    }
                    (!plans.is_empty()).then_some(NameEditTree::Directory(mount, plans, parent_split))
                }
            };
            let expected_lower = match nested {
                Some(NameEditTree::Directory(_, [plan, ..], _)) if child.lower == plan.lower => {
                    plan.new_lower.unwrap_or(child.lower)
                }
                Some(NameEditTree::Inode(view, _, Some(number))) if child.lower.number == number => {
                    let slot = inode_index_in(view.inodes, number)?;
                    let next = view.inodes.get(slot + 1).ok_or(euclean())?;
                    Key { number: next.record.number, name: &[] }
                }
                _ => child.lower,
            };
            if replacement.lower != expected_lower {
                return Err(euclean());
            }
            if let Some(nested) = nested {
                let sibling = if let NameEditTree::Directory(_, [plan], true) = nested {
                    if old.level == 2 {
                        let split = plan.split.ok_or(euclean())?;
                        let extra = new_children.next().ok_or(euclean())?;
                        if (extra.lower.number, extra.lower.name) != plan.rows[split].key()
                            || upper.is_some_and(|upper| extra.lower >= upper)
                        {
                            return Err(euclean());
                        }
                        Some(extra)
                    } else {
                        None
                    }
                } else {
                    None
                };
                verify_name_edit_path(sb, geometry, (child.address, replacement.address), nested, sibling, rest, changes)?;
                if let NameEditTree::Directory(_, [plan], _) = nested {
                    if let Some(split) = plan.split.filter(|_| old.level == 1) {
                        let extra = new_children.next().ok_or(euclean())?;
                        let right = &plan.rows[split..];
                        if (extra.lower.number, extra.lower.name) != right[0].key()
                            || upper.is_some_and(|upper| extra.lower >= upper)
                        {
                            return Err(euclean());
                        }
                        let page = rest.first_mut().ok_or(euclean())?;
                        // SAFETY: The staged sibling and buffer are pinned for readback.
                        kernel::error::to_result(unsafe { cfs_read_bytes(sb, extra.address, page.as_mut_ptr(), PAGE) })?;
                        let leaf = DirectoryLeaf::decode(page, extra.address, START, geometry.capacity).map_err(|_| euclean())?;
                        if leaf.records().len() != right.len()
                            || leaf.records().zip(right).any(|(row, want)| row.key() != want.key() || row.inode != want.inode)
                        {
                            return Err(euclean());
                        }
                        changes.push(NamePathEdit { before: 0, after: extra.address, level: 0, slot: 0, rows: right.len() }, GFP_KERNEL)?;
                    }
                }
            } else if child.address != replacement.address {
                return Err(euclean());
            }
        }
        if let Some((record, slot)) = appended {
            let child = new_children.next().ok_or_else(euclean)?;
            if child.lower.number != record.number {
                return Err(euclean());
            }
            let page = rest.first_mut().ok_or_else(euclean)?;
            // SAFETY: The verifier owns the buffer and C pins the device.
            kernel::error::to_result(unsafe { cfs_read_bytes(sb, child.address, page.as_mut_ptr(), PAGE) })?;
            let leaf = InodeLeaf::decode(page, child.address, START, geometry.capacity).map_err(|_| euclean())?;
            if !leaf.fits_timestamps() || !leaf.records().eq(core::iter::once(record)) {
                return Err(euclean());
            }
            changes.push(NamePathEdit {
                before: 0, after: child.address, level: 0, slot, rows: 0,
            }, GFP_KERNEL)?;
        }
        if new_children.next().is_some() || !pending.is_empty() || !directory_plans.is_empty() {
            return Err(euclean());
        }
        return Ok(());
    }

    if sibling.is_some() {
        return Err(euclean());
    }
    let (slot, rows) = match tree {
        NameEditTree::Inode(view, wanted, removal) => {
            let leaf = InodeLeaf::decode(new_page, after, START, geometry.capacity).map_err(|_| euclean())?;
            let first = leaf.records().next().ok_or(euclean())?.number;
            let span = inode_leaf_range_in(view.inodes, inode_index_in(view.inodes, first)?);
            let slot = span.start;
            let leaves = &view.branches[0];
            let cached = leaves.binary_search_by_key(&slot, |entry| entry.first_entry)
                .map_err(|_| euclean())?;
            if leaves[cached].address != before {
                return Err(euclean());
            }
            let append = wanted.last().filter(|row| row.number == view.next_inode);
            let mut records = leaf.records();
            if span.start != slot || view.inodes[slot].leaf() != before
                || records.len() + usize::from(removal.is_some()) != span.len() + usize::from(append.is_some())
            {
                return Err(euclean());
            }
            let wanted = if let Some(append) = append {
                if span.end != view.inodes.len() || records.next_back().as_ref() != Some(append)
                    || !leaf.fits_timestamps()
                {
                    return Err(euclean());
                }
                &wanted[..wanted.len() - 1]
            } else {
                wanted
            };
            let mut wanted = wanted.iter().peekable();
            let existing = &view.inodes[span.clone()];
            if removal.is_some_and(|number| existing.binary_search_by_key(
                &number, |cached| cached.record.number,
            ).is_err()) {
                return Err(euclean());
            }
            for (record, cached) in records.zip(existing.iter().filter(|cached| {
                removal != Some(cached.record.number)
            })) {
                let expected = wanted.next_if(|row| row.number == cached.record.number).copied().unwrap_or(cached.record);
                if record != expected || leaf.fits_timestamps() != cached.fits_timestamps() {
                    return Err(euclean());
                }
            }
            if wanted.next().is_some() { return Err(euclean()); }
            (slot, span.len())
        }
        NameEditTree::Directory(_, [plan], _) => {
            let leaf = DirectoryLeaf::decode(new_page, after, START, geometry.capacity).map_err(|_| euclean())?;
            let slot = plan.first_slot;
            let rows = &plan.rows[..plan.split.unwrap_or(plan.rows.len())];
            if before != plan.address || leaf.records().len() != rows.len()
                || leaf.records().zip(rows).any(|(row, expected)| row.key() != expected.key() || row.inode != expected.inode)
            {
                return Err(euclean());
            }
            (slot, rows.len())
        }
        NameEditTree::Directory(..) => return Err(euclean()),
    };
    changes.push(NamePathEdit { before, after, level: 0, slot, rows }, GFP_KERNEL)?;
    Ok(())
}

impl InodeScanDevice {
    fn verify_name_edit(
        self,
        geometry: extent_wire::Geometry,
        roots: (u64, u64),
        view: InodeNameEditView<'_>,
        records: &[InodeRecord],
        removal: Option<u64>,
        pages: &mut [extent_wire::Page],
        changes: &mut KVVec<NamePathEdit>,
    ) -> Result {
        verify_name_edit_path(self.0, geometry, roots,
            NameEditTree::Inode(view, records, removal), None, pages, changes)
    }
}

type NamespaceClaimEdit = SortedIndexEdit<PagedClaim>;

struct SortedIndexEdit<T> {
    removed: KVVec<usize>,
    // Positions in the compacted list, before any insertions.
    inserted: KVVec<(usize, T)>,
}

impl SortedIndexEdit<PagedClaim> {
    fn prepare(
        prior: &mut KVVec<PagedClaim>,
        removed: impl Iterator<Item = PagedClaim>,
        added: impl ExactSizeIterator<Item = PagedClaim>,
    ) -> Result<Self> {
        Self::prepare_by(prior, removed, added, |claim| claim.offset)
    }
}

impl<T: Copy + Eq> SortedIndexEdit<T> {
    fn prepare_by(
        prior: &mut KVVec<T>,
        removed: impl Iterator<Item = T>,
        added: impl Iterator<Item = T>,
        key: impl Fn(T) -> u64,
    ) -> Result<Self> {
        let mut slots = KVVec::new();
        for claim in removed {
            let slot = prior.binary_search_by_key(&key(claim), |&row| key(row))
                .map_err(|_| euclean())?;
            if prior[slot] != claim {
                return Err(euclean());
            }
            slots.push(slot, GFP_KERNEL)?;
        }
        slots.sort_unstable();
        if slots.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(euclean());
        }
        let mut inserted = KVVec::with_capacity(added.size_hint().0, GFP_KERNEL)?;
        for claim in added {
            let offset = key(claim);
            let slot = prior.partition_point(|&old| key(old) < offset);
            let retired = slots.partition_point(|&old| old < slot);
            if prior.get(slot).is_some_and(|&old| key(old) == offset)
                && slots.get(retired) != Some(&slot)
            {
                return Err(euclean());
            }
            inserted.push((slot - retired, claim), GFP_KERNEL)?;
        }
        inserted.sort_unstable_by_key(|&(_, claim)| key(claim));
        if inserted.windows(2).any(|pair| key(pair[0].1) == key(pair[1].1)) {
            return Err(euclean());
        }
        prior.reserve(inserted.len().saturating_sub(slots.len()), GFP_KERNEL)?;
        Ok(Self { removed: slots, inserted })
    }


    fn apply(self, live: &mut KVVec<T>) {
        // The predecessor stays intact until checkpoint publication.
        if !self.removed.is_empty() {
            let mut source = self.removed[0];
            let mut target = source;
            let len = live.len();
            for end in self.removed.iter().copied().skip(1).chain(core::iter::once(len)) {
                let start = source + 1;
                live.copy_within(start..end, target);
                target += end - start;
                source = end;
            }
            live.truncate(target);
        }
        if !self.inserted.is_empty() {
            let mut source = live.len();
            let mut target = source + self.inserted.len();
            live.resize(target, self.inserted[0].1, GFP_KERNEL).expect("reserved index rows");
            for &(start, claim) in self.inserted.iter().rev() {
                target -= source - start;
                live.copy_within(start..source, target);
                target -= 1;
                live[target] = claim;
                source = start;
            }
            debug_assert_eq!(target, source);
        }
    }
}

fn name_edit_page_claims(
    prior: &mut KVVec<PagedClaim>,
    path: &[NamePathEdit],
    kind: Index,
    delta: &mut ClaimDelta,
) -> Result<NamespaceClaimEdit> {
    let mut removed = KVVec::new();
    let mut added = KVVec::new();
    for edit in path {
        if edit.before != 0 {
            let claim = PagedClaim::metadata(edit.before, kind as u32);
            removed.push(claim, GFP_KERNEL)?;
            delta.retired.push(edit.before..edit.before + PAGE as u64, GFP_KERNEL)?;
            delta.retained_metadata_bytes += PAGE as u64;
        }
        if edit.after != 0 {
            let claim = PagedClaim::metadata(edit.after, kind as u32);
            added.push(claim, GFP_KERNEL)?;
            delta.added.push(claim, GFP_KERNEL)?;
        }
    }
    NamespaceClaimEdit::prepare(prior, removed.iter().copied(), added.iter().copied())
}

fn prepare_directory_cache_edit(
    mount: &IndexedMount,
    plans: &[DirectoryLeafPlan<'_>],
    directory_path: &[NamePathEdit],
    row_shift: isize,
    move_prefix: bool,
    created_inode: Option<u64>,
) -> Result<Option<DirectoryCacheEdit>> {
    let slot = plans[0].first_slot;
    let last_plan = plans.last().ok_or(euclean())?;
    let leaf_count = |slot| mount.directory_row(slot)
        .map(|row| usize::from(row.leaf_remaining)).ok_or(euclean());
    let end = last_plan.first_slot + leaf_count(last_plan.first_slot)?;
    let directory_section = mount.directory_section(slot);
    if mount.directory_section(end - 1) != directory_section
        || directory_section.is_some_and(|index| mount.directory_sections[index].rows.len() >= 8192)
        || end - slot >= 8192
    {
        return Ok(None);
    }
    let mut edited_rows = 0;
    let mut edited_bytes = 0;
    let mut replacement_rows = 0;
    let mut replacement_bytes = 0;
    for plan in plans {
        let rows = mount.directory_leaf_rows(plan.first_slot, leaf_count(plan.first_slot)?);
        edited_rows += rows.len();
        edited_bytes += rows.iter().map(|row| usize::from(row.len)).sum::<usize>();
        replacement_rows += plan.rows.len();
        replacement_bytes += plan.rows.iter().map(|row| row.name.len()).sum::<usize>();
    }
    if edited_rows.checked_add_signed(row_shift) != Some(replacement_rows) {
        return Ok(None);
    }
    let first = mount.directory_row(slot).ok_or(euclean())?;
    let last = mount.directory_row(end - 1).ok_or(euclean())?;
    let name_start = first.start;
    let old_name_end = last.start.checked_add(usize::from(last.len)).ok_or(euclean())?;
    let old_name_len = old_name_end.checked_sub(name_start).ok_or(euclean())?;
    let new_name_len = old_name_len.checked_sub(edited_bytes).ok_or(euclean())? + replacement_bytes;
    let growth = new_name_len.saturating_sub(old_name_len);
    let names_len = directory_section.map_or(mount.names.len(), |index| mount.directory_sections[index].names.len());
    if old_name_end > names_len || names_len.checked_add(growth).is_none_or(|len| len > isize::MAX as usize) {
        return Err(euclean());
    }

    let new_name_start = if move_prefix { old_name_end - new_name_len } else { name_start };
    let mut names = KVVec::with_capacity(new_name_len, GFP_KERNEL)?;
    let mut directory = KVVec::with_capacity(end - slot - edited_rows + replacement_rows, GFP_KERNEL)?;
    let mut prior_end = slot;
    for plan in plans {
        for row in mount.directory_range(prior_end..plan.first_slot) {
            let mut unchanged = *row;
            unchanged.start = new_name_start + names.len();
            directory.push(unchanged, GFP_KERNEL)?;
            names.extend_from_slice(mount.label(row), GFP_KERNEL)?;
        }
        let old_rows = mount.directory_leaf_rows(plan.first_slot, leaf_count(plan.first_slot)?);
        prior_end = plan.first_slot + old_rows.len();
        let leaf_shift = plan.rows.len() as isize - old_rows.len() as isize;
        let first_leaf = directory_path.iter().find(|edit| edit.level == 0 && edit.before == plan.address)
            .ok_or(euclean())?.after;
        let last_leaf = if plan.split.is_some() {
            directory_path.last().ok_or(euclean())?.after
        } else {
            first_leaf
        };
        let count = plan.rows.len();
        for (index, row) in plan.rows.iter().enumerate() {
            // The single-edit plan kept every other row in its original order.
            let prior = plan.edit_slot.and_then(|slot| {
                if index < slot {
                    old_rows.get(index)
                } else if leaf_shift == -1 || index > slot {
                    old_rows.get(index.wrapping_add_signed(-leaf_shift))
                } else {
                    None
                }
            });
            let (parent_slot, inode_slot) = if let Some(prior) = prior {
                (prior.parent_slot, prior.inode_slot)
            } else {
                let parent = mount.inode_index(row.parent)?;
                let inode = if created_inode == Some(row.inode) {
                    mount.inodes.len()
                } else {
                    mount.inode_index(row.inode)?
                };
                (u32::try_from(parent).map_err(|_| euclean())?, u32::try_from(inode).map_err(|_| euclean())?)
            };
            let (leaf, end) = match plan.split {
                Some(split) if index < split => (first_leaf, split),
                _ => (last_leaf, count),
            };
            directory.push(Name { leaf, parent: row.parent, inode: row.inode, parent_slot, inode_slot,
                section: directory_section.unwrap_or(0) as u32, start: new_name_start + names.len(), len: row.name.len() as u8, leaf_remaining: (end - index) as u8 }, GFP_KERNEL)?;
            names.extend_from_slice(row.name, GFP_KERNEL)?;
        }
    }
    let followup = if let [left, right] = plans {
        let shift = left.rows.len() as isize - leaf_count(left.first_slot)? as isize;
        DirectoryFollowup::ShiftBranches(right.first_slot, shift)
    } else {
        DirectoryFollowup::None
    };
    Ok(Some(DirectoryCacheEdit {
        directory, names, directory_slot: slot, directory_section,
        name_start, old_name_end, row_shift, followup, move_prefix,
    }))
}

fn verify_moved_directory(
    mount: &IndexedMount,
    edits: &[DirectoryEdit<'_>],
    records: &[InodeRecord],
) -> Result<Option<MovedDirectory>> {
    let [left, right] = edits else { return Err(euclean()) };
    let (source, target) = if left.remove { (left, right) } else { (right, left) };
    if !source.remove || target.remove || source.row.inode != target.row.inode {
        return Err(euclean());
    }
    let index = mount.inode_index(source.row.inode)?;
    let inode = &mount.inodes[index];
    if !directory(inode.record) || source.row.parent == target.row.parent {
        return Ok(None);
    }
    let old_parent = mount.inode_index(source.row.parent)?;
    let new_parent = mount.inode_index(target.row.parent)?;
    let old = &mount.inodes[old_parent];
    let new = &mount.inodes[new_parent];
    let links = |number| records.iter().find(|row| row.number == number).map(|row| row.links);
    if inode.parent_slot() != Some(old_parent) || !inode.rooted()
        || !directory(old.record) || !old.rooted() || !directory(new.record) || !new.rooted()
        || old.links.checked_sub(1) != links(old.record.number)
        || new.links.checked_add(1) != links(new.record.number)
        || links(inode.record.number) != Some(inode.links)
    {
        return Err(euclean());
    }
    let mut ancestor = new_parent;
    for _ in 0..mount.inodes.len() {
        if ancestor == index {
            return Err(EINVAL);
        }
        let row = mount.inodes.get(ancestor).ok_or(euclean())?;
        if row.record.number == 1 {
            return Ok(Some(MovedDirectory {
                inode: index, old_parent, new_parent: MountedInode::encode_parent(new_parent)?,
            }));
        }
        ancestor = row.parent_slot().ok_or(euclean())?;
    }
    Err(euclean())
}

// SAFETY: The caller pins the device and owns the exclusive checkpoint slot.
#[inline(never)]
unsafe fn prepare_local_name_edit<const REPLACING: bool>(
    sb: *mut c_void,
    mount: &mut IndexedMount,
    next: IndexedCheckpoint,
    records: &[InodeRecord],
    edits: &[DirectoryEdit<'_>],
    change: LocalNameChange,
    extent_edit: Option<&IndexedExtentEdit>,
    split_staged: Option<DirectorySplit>,
    scratch: &mut Buffer,
    prepared: *mut *mut IndexedUpdate,
    readback: Option<NamespacePathReadback>,
) -> Result<bool> {
    // The flat cache remains authoritative if building segments fails.
    let _ = mount.segment_directory();
    let Some(free) = &mount.current_gaps else { return Ok(false) };
    if next.capacity != mount.checkpoint.capacity
        || (next.extent_root == mount.checkpoint.extent_root) != extent_edit.is_none()
        || (extent_edit.is_some() && change != LocalNameChange::Create)
    {
        return Err(euclean());
    }
    let removal = match change {
        LocalNameChange::RemoveDirectory(number) => Some(number),
        _ => None,
    };
    let rename = matches!(change, LocalNameChange::Rename(_));
    let replaced = if REPLACING {
        let LocalNameChange::Rename(Some(number)) = change else { return Err(euclean()) };
        Some(number)
    } else {
        None
    };
    let moved_between_parents = rename
        && matches!(edits, [left, right] if left.row.parent != right.row.parent);
    let expected_records = 2 - usize::from(removal.is_some())
        + usize::from(moved_between_parents) + usize::from(replaced.is_some());
    if mount.claim_segments.0.len() >= 128 || records.len() != expected_records {
        return Ok(false);
    }
    let move_prefix = if !rename {
        let [edit] = edits else { return Err(euclean()) };
        // Bound bytes moved while holding the checkpoint lock. Small
        // systems keep the short suffix limit and use the existing scan.
        // SAFETY: The capability query only reads the kernel CPU mask.
        let max_shifted_names = if unsafe { cfs_indexed_can_split_scan() } {
            524_288
        } else {
            4096
        };
        let slot = match mount.directory_slot(edit.row.parent, edit.row.name) {
            Ok(slot) if edit.remove => slot,
            Err(slot) if !edit.remove => slot,
            _ => return Err(euclean()),
        };
        let suffix = mount.directory_len() - slot;
        if !mount.directory_sections.is_empty() {
            false
        } else {
            if slot.min(suffix) > max_shifted_names {
                return Ok(false);
            }
            slot < suffix
        }
    } else {
        false
    };
    if move_prefix {
        // Headroom is optional. A failed resize can use the full walk.
        if mount.entries.ensure_front().is_err() {
            return Ok(false);
        }
        let beginning = mount.entries.first().ok_or(euclean())?.start;
        if beginning < directory_page::NAME_MAX {
            const HEADROOM: usize = 32 * 1024;
            let end = mount.names.len();
            if mount.names.resize(end.checked_add(HEADROOM).ok_or(EOVERFLOW)?, 0, GFP_KERNEL).is_err() {
                return Ok(false);
            }
            mount.names.copy_within(beginning..end, beginning + HEADROOM);
            for row in mount.entries.iter_mut() {
                row.start += HEADROOM;
            }
            mount.spare_directory.matches.truncate(0);
        }
    }
    let link_edit = if let Some(number) = replaced {
        let target = edits.iter().find(|edit| !edit.remove).ok_or(euclean())?;
        let slot = mount.directory_slot(target.row.parent, target.row.name).map_err(|_| euclean())?;
        if mount.directory_row(slot).ok_or(euclean())?.inode != number {
            return Err(euclean());
        }
        Some((number, true))
    } else if let LocalNameChange::Link(number) = change {
        let [edit] = edits else { return Err(euclean()) };
        if edit.row.inode != number {
            return Err(euclean());
        }
        Some((number, edit.remove))
    } else {
        None
    };
    let link = if let Some((number, remove)) = link_edit {
        let target = mount.inode_index(number)?;
        let inode = &mount.inodes[target];
        let links = if remove { inode.links.checked_sub(1) } else { inode.links.checked_add(1) };
        let links = links.ok_or(euclean())?;
        if directory(inode.record) || !records.iter().any(|row| row.number == number && row.links == links) {
            return Err(euclean());
        }
        let orphan = if inode.links == 0 || links == 0 {
            if (inode.payload.raw + inode.payload.zstd).checked_mul(PAGE as u64) != Some(inode.payload.allocated) {
                return Ok(false);
            }
            let slot = mount.orphan_numbers.binary_search(&number);
            if remove {
                mount.orphans.inodes.checked_add(1).ok_or(euclean())?;
                mount.orphans.allocated_bytes.checked_add(inode.record.allocated).ok_or(euclean())?;
                Some(slot.err().ok_or(euclean())?)
            } else {
                if mount.orphans.inodes == 0 || mount.orphans.allocated_bytes < inode.record.allocated {
                    return Err(euclean());
                }
                Some(slot.map_err(|_| euclean())?)
            }
        } else {
            None
        };
        Some(NameLinkChange { target, orphan, remove })
    } else {
        None
    };
    let creation = if change == LocalNameChange::Create {
        let [edit] = edits else { return Err(euclean()) };
        let [parent, inode] = records else { return Err(euclean()) };
        let parent_slot = mount.inode_index(parent.number)?;
        let prior = &mount.inodes[parent_slot];
        let dir = directory(*inode);
        if edit.remove || edit.row.inode != inode.number || edit.row.parent != parent.number
            || inode.number != mount.checkpoint.next_inode || inode.number.checked_add(1) != Some(next.next_inode)
            || inode.is_symlink() != extent_edit.is_some()
            || (extent_edit.is_none() && (inode.size != 0 || inode.allocated != 0))
            || inode.links != if dir { 2 } else { 1 }
            || !directory(prior.record) || !prior.rooted()
            || prior.links.checked_add(u32::from(dir)) != Some(parent.links)
        {
            return Err(euclean());
        }
        Some((*inode, parent_slot))
    } else {
        None
    };
    let removed_directory = if let Some(number) = removal {
        let [edit] = edits else { return Err(euclean()) };
        let [parent] = records else { return Err(euclean()) };
        let index = mount.inode_index(number)?;
        let target = &mount.inodes[index];
        let parent_slot = mount.inode_index(parent.number)?;
        let prior = &mount.inodes[parent_slot];
        if !edit.remove || edit.row.inode != number || edit.row.parent != parent.number
            || !directory(target.record)
            || !target.rooted() || target.links != 2 || target.parent_slot() != Some(parent_slot)
            || target.record.size != 0 || target.record.allocated != 0 || mount.has_directory_entries(number)
            || prior.links.checked_sub(1) != Some(parent.links)
        {
            return Err(euclean());
        }
        Some(RemovedDirectory {
            inode: index, parent: parent_slot,
            parent_fixups: retirement_parent_fixups(mount, index)?,
        })
    } else {
        None
    };
    let moved_directory = if moved_between_parents {
        verify_moved_directory(mount, edits, records)?
    } else {
        None
    };
    let inode_height = usize::from(mount.inode_height);
    let directory_height = mount.directory_branches.iter().rposition(|level| !level.is_empty()).map_or(1, |level| level + 2);
    if 2 * inode_height.max(directory_height) + usize::from(split_staged == Some(DirectorySplit::Parent))
        > scratch.bytes_mut().len() / PAGE
        || mount.inode_branches.first().is_none_or(|leaves| leaves.is_empty())
        || (inode_height > 1 && mount.inode_branches.get(inode_height - 1).is_none_or(|level| level.is_empty()))
    {
        return Ok(false);
    }
    enum Plans<'a> {
        Single([DirectoryLeafPlan<'a>; 1]),
        Pair([DirectoryLeafPlan<'a>; 2]),
    }
    let planned = if let Some(plan) = plan_directory_leaf(mount, edits)? {
        Plans::Single([plan])
    } else if rename && edits.len() == 2 {
        let Some(left) = plan_directory_leaf(mount, &edits[..1])? else { return Ok(false) };
        let Some(right) = plan_directory_leaf(mount, &edits[1..])? else { return Ok(false) };
        if left.first_slot >= right.first_slot || left.split.is_some() || right.split.is_some() {
            return Ok(false);
        }
        Plans::Pair([left, right])
    } else {
        return Ok(false);
    };
    let plans = match &planned {
        Plans::Single(plan) => &plan[..],
        Plans::Pair(plans) => &plans[..],
    };
    // A longer separator can force staging to repack the tree.
    if plans.iter().any(|plan| plan.split.is_some() != split_staged.is_some()
        || plan.new_lower.is_some_and(|key| key.name.len() > plan.lower.name.len()))
    {
        return Ok(false);
    }
    let row_shift = match change {
        LocalNameChange::Create => 1,
        LocalNameChange::RemoveDirectory(_) => -1,
        _ => link.as_ref().map_or(0, |link| if link.remove { -1 } else { 1 }),
    };
    let separate_sections = plans.len() == 2
        && mount.directory_section(plans[0].first_slot) != mount.directory_section(plans[1].first_slot);

    let geometry = next.geometry()?;
    let pages = scratch.bytes_mut().as_chunks_mut::<PAGE>().0;
    let (inode_path, directory_path) = if let Some(paths) = readback {
        (paths.inode?, paths.directory?)
    } else {
        let (mut inode_path, mut directory_path) = (KVVec::new(), KVVec::new());
        let view = InodeNameEditView {
            inodes: &mount.inodes,
            branches: &mount.inode_branches,
            next_inode: mount.checkpoint.next_inode,
        };
        let inode_roots = (mount.checkpoint.inode_root, next.inode_root);
        let directory_roots = (mount.checkpoint.directory_root, next.directory_root);
        let split_parent = split_staged == Some(DirectorySplit::Parent);
        let size = 2 * inode_height;
        // The jobs borrow separate scratch pages and only read verified cache data.
        // SAFETY: The policy query reads the online CPU mask.
        if size + 2 * directory_height + usize::from(split_parent) <= pages.len()
            && unsafe { cfs_indexed_can_split_scan() }
        {
            let (inode_pages, directory_pages) = pages.split_at_mut(size);
            let device = InodeScanDevice(sb);
            indexed_parallel(sb, false,
                || device.verify_name_edit(geometry, inode_roots, view, records, removal, inode_pages, &mut inode_path),
                || verify_name_edit_path(sb, geometry, directory_roots,
                    NameEditTree::Directory(mount, plans, split_parent), None, directory_pages, &mut directory_path),
            )?;
        } else {
            verify_name_edit_path(sb, geometry, inode_roots,
                NameEditTree::Inode(view, records, removal), None, pages, &mut inode_path)?;
            verify_name_edit_path(sb, geometry, directory_roots,
                NameEditTree::Directory(mount, plans, split_parent), None, pages, &mut directory_path)?;
        }
        (inode_path, directory_path)
    };
    let mut added_payload = extent_wire::PayloadTotals::default();
    let mut totals = mount.totals;
    let created = if let Some((record, parent)) = creation {
        let last = mount.inodes.len() - 1;
        let leaf = inode_path.iter().rev().find(|edit| edit.level == 0 && edit.slot + edit.rows == last + 1)
            .ok_or(euclean())?.after;
        let mut inode = mounted_inode(next, record, leaf, true)?;
        inode.links = record.links;
        if let Some(edit) = extent_edit {
            // A symlink is a single raw target block in a new inode.
            let (key, extent) = edit.payload.and_then(|claim| claim.as_payload()).ok_or(euclean())?;
            if edit.replaced.is_some() || key != (record.number, 0)
                || edit.reservation.payload_range() != (extent.offset..extent.offset + extent.allocated())
                || extent.generation != next.sequence
            {
                return Err(euclean());
            }
            let read = |offset, page: &mut extent_wire::Page| {
                // SAFETY: The verified predecessor and staged blocks stay pinned.
                kernel::error::to_result(unsafe { cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE) })
            };
            if extent_wire::lookup_with_geometry(next.extent_root, next.geometry()?, key, &mut pages[0], read)?
                != Some(extent)
            {
                return Err(euclean());
            }
            added_payload = inode.account_extent(key, extent)?;
            if added_payload.allocated != record.allocated {
                return Err(euclean());
            }
            totals = totals.and_then(|(size, allocated)| {
                size.checked_add(record.size).zip(allocated.checked_add(record.allocated))
            });
        }
        if directory(record) {
            inode.parent = Some(MountedInode::encode_parent(parent)?);
            inode.set_rooted(true);
        }
        Some((inode, parent))
    } else {
        None
    };
    let first_plans = if separate_sections { &plans[..1] } else { plans };
    let first_shift = if separate_sections {
        let plan = &plans[0];
        plan.rows.len() as isize
            - isize::from(mount.directory_row(plan.first_slot).ok_or(euclean())?.leaf_remaining)
    } else {
        row_shift
    };
    let Some(mut directory) = prepare_directory_cache_edit(
        mount, first_plans, &directory_path, first_shift, move_prefix,
        creation.map(|(record, _)| record.number),
    )? else { return Ok(false) };
    if separate_sections {
        let Some(edit) = prepare_directory_cache_edit(
            mount, &plans[1..], &directory_path, row_shift - first_shift, false, None,
        )? else { return Ok(false) };
        directory.followup = DirectoryFollowup::Edit(KBox::new(edit, GFP_KERNEL)?);
    }
    drop(planned);
    let (claims, _) = mount.allocator.as_ref().ok_or(EROFS)?;
    let mut delta = ClaimDelta::default();
    let mut payload = claims.payload;
    if let Some(edit) = extent_edit {
        merge_verified_claims(core::slice::from_ref(edit), claims, &[], &[], &[], Some(&mut delta),
            Some(&mount.claim_segments), true, |_| Ok(()))?;
        payload.add(added_payload)?;
    }
    let inode_pages = name_edit_page_claims(&mut mount.inode_pages, &inode_path, Index::Inode, &mut delta)?;
    let directory_pages = name_edit_page_claims(&mut mount.directory_pages, &directory_path, Index::Directory, &mut delta)?;
    delta.retired.sort_unstable_by_key(|row| row.start);
    sort_paged_claims(&mut delta.added);
    let Some((space, gaps, current_gaps)) = merge_retained_gaps(free, |_| false, &delta, payload, next.capacity)? else {
        return Ok(false);
    };
    let patch = mount.claim_segments.stage(&claims.sorted, &delta)?;
    if split_staged == Some(DirectorySplit::Parent) {
        mount.directory_branches[0].reserve(1, GFP_KERNEL)?;
    }
    directory.reserve(mount)?;
    if let DirectoryFollowup::Edit(edit) = &directory.followup {
        edit.reserve(mount)?;
    }
    if link.as_ref().is_some_and(|link| link.remove && link.orphan.is_some()) {
        mount.orphan_numbers.reserve(1, GFP_KERNEL)?;
    }
    mount.claim_segments.0.reserve(patch.len(), GFP_KERNEL)?;
    let mut inodes = KVVec::new();
    if created.is_some() {
        mount.inodes.reserve(1, GFP_KERNEL)?;
        if inode_path.last().is_some_and(|edit| edit.before == 0) {
            mount.inode_branches[0].reserve(1, GFP_KERNEL)?;
        }
        inodes.extend_from_slice(&records[..1], GFP_KERNEL)?;
    } else {
        inodes.extend_from_slice(records, GFP_KERNEL)?;
    }
    let staged = KBox::new(IndexedUpdate {
        current: mount.checkpoint, next, attribute_roots: mount.attribute_root.map(|root| (root, root)),
        changes: IndexedChanges::NameEdit(LocalNameEdit {
            inode_path, directory_path, inodes, directory,
            inode_pages, directory_pages, patch, space, gaps, current_gaps, link, created, removed_directory, moved_directory, payload, totals,
        }),
        slot: mount.take_checkpoint_slot()?, deferred_chunks: 0, deferred_bytes: 0,
    }, GFP_KERNEL)?;
    // SAFETY: The caller owns the output and takes ownership of the update.
    unsafe { prepared.write(KBox::into_raw(staged)) };
    Ok(true)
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
    let pages = namespace_stage_pages();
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
        let number = mount.directory_row(source_slot).ok_or(euclean())?.inode;
        let other = match (exchange, mount.directory_slot(new_parent, new_name)) {
            (_, Ok(slot)) => Some(mount.directory_row(slot).ok_or(euclean())?.inode),
            (true, Err(_)) => return Err(ENOENT),
            (false, Err(_)) => None,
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
                && other.is_some_and(|inode| mount.has_directory_entries(inode))
            {
                return Err(enotempty());
            }
        }
        let moving_dir = i32::from(old_parent != new_parent && source_is_dir);
        let exchanging_dir = i32::from(old_parent != new_parent && exchange && target_is_dir);
        let replaced_dir = i32::from(!exchange && target_is_dir);
        let edit_start = super::monotonic::now_ns();
        let edit_inode = |mut record: InodeRecord| -> Result<Option<InodeRecord>> {
            if !exchange && Some(record.number) == other {
                if target_is_dir {
                    return Ok(None);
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
            Ok(Some(record))
        };
        let mut rows = KVVec::new();
        let inodes = namespace_inode_updates(mount, &mut [old_parent, new_parent, number, other.unwrap_or(0)], edit_inode, &mut rows)?;
        let moved = DirectoryEdit {
            row: DirectoryRecord { parent: new_parent, name: new_name, inode: number },
            remove: false,
        };
        let source = DirectoryEdit {
            row: DirectoryRecord {
                parent: old_parent, name: old_name,
                inode: if exchange { other.unwrap_or(number) } else { number },
            },
            remove: !exchange,
        };
        let mut edits = [moved, source];
        let edits = if moved.row.key() == source.row.key() {
            &edits[..1]
        } else {
            edits.sort_unstable_by_key(|edit| edit.row.key());
            &edits[..]
        };
        // SAFETY: The snapshot lock serializes reservations and sb is pinned.
        let retired_attributes = other.filter(|_| !exchange && target_is_dir)
            .map(|inode| attributes_after_retirement(sb, mount, inode, scratch))
            .transpose()?.flatten();
        let attribute_records = retired_attributes.as_ref().map(AttributeRows::records).transpose()?;
        let mut free = mount.free_offsets()?;
        // SAFETY: The device remains pinned as the edit moves to namespace packing.
        unsafe { cfs_account_indexed_layout_phase(sb, edit_start, IndexedLayoutPhase::NamespaceEdit) };
        let (inode_root, directory_root, staged_attributes, split_staged) = unsafe {
            stage_namespace(sb, mount, inodes, edits, attribute_records.as_deref(), scratch, &mut free, None)?
        };
        let attribute_root = staged_attributes.or(mount.attribute_root);
        drop(free);
        let next = IndexedCheckpoint {
            sequence,
            inode_root,
            directory_root,
            ..current
        };
        // SAFETY: C pins the device, serializes staging, and lends the output.
        if !exchange && !target_is_dir && other != Some(number)
            && unsafe { cfs_indexed_cache_namespace_leaves() }
        {
            let change = LocalNameChange::Rename(other);
            // SAFETY: The device and both retained roots stay pinned through readback.
            let local = unsafe {
                if other.is_some() {
                    prepare_local_name_edit::<true>(sb, mount, next, &rows, edits, change, None, split_staged, scratch, prepared, None)?
                } else {
                    prepare_local_name_edit::<false>(sb, mount, next, &rows, edits, change, None, split_staged, scratch, prepared, None)?
                }
            };
            if local {
                return Ok(());
            }
        }
        unsafe { prepare_indexed_root_update(sb, mount, next, attribute_root, &[], !source_is_dir && !target_is_dir, scratch, prepared)? };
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
    let pages = namespace_stage_pages();
    let result = mount.with_write_scratch(pages, |mount, scratch| -> Result {
        // SAFETY: C pins the VFS entry through the call.
        let entry = unsafe { &*entry };
        // SAFETY: The dentry name remains live through the callback.
        let name = unsafe { slice::from_raw_parts(entry.name, entry.len) };
        let slot = mount.directory_slot(parent, name).map_err(|_| ENOENT)?;
        let number = mount.directory_row(slot).ok_or(euclean())?.inode;
        let is_dir = directory(mount.inode(number)?);
        if is_dir && mount.has_directory_entries(number) {
            return Err(enotempty());
        }
        let current = mount.checkpoint;
        let sequence = current.sequence.checked_add(1).ok_or(ENOSPC)?;
        let edit_start = super::monotonic::now_ns();
        let edit_inode = |mut record: InodeRecord| -> Result<Option<InodeRecord>> {
            if record.number == number {
                if is_dir {
                    return Ok(None);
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
            Ok(Some(record))
        };
        let mut rows = KVVec::new();
        let inodes = namespace_inode_updates(mount, &mut [parent, number], edit_inode, &mut rows)?;
        let local_change = if !matches!(&inodes, NamespaceInodes::Paths { .. }) {
            None
        } else if !is_dir {
            Some(LocalNameChange::Link(number))
        } else {
            let index = mount.inode_index(number)?;
            local_inode_retirement(mount, index).then_some(LocalNameChange::RemoveDirectory(number))
        };
        let edits = &[DirectoryEdit {
            row: DirectoryRecord { parent, name, inode: number },
            remove: true,
        }];
        // SAFETY: The device is pinned and reservations are serialized.
        let retired_attributes = is_dir.then_some(number)
            .map(|inode| attributes_after_retirement(sb, mount, inode, scratch))
            .transpose()?.flatten();
        let attribute_records = retired_attributes.as_ref().map(AttributeRows::records).transpose()?;
        let mut free = mount.free_offsets()?;
        // SAFETY: The device remains pinned as the edit moves to namespace packing.
        unsafe { cfs_account_indexed_layout_phase(sb, edit_start, IndexedLayoutPhase::NamespaceEdit) };
        let (inode_root, directory_root, staged_attributes, split_staged) = unsafe {
            stage_namespace(sb, mount, inodes, edits, attribute_records.as_deref(), scratch, &mut free, None)?
        };
        let attribute_root = staged_attributes.or(mount.attribute_root);
        drop(free);
        let next = IndexedCheckpoint {
            sequence,
            inode_root,
            directory_root,
            ..current
        };
        if attribute_root == mount.attribute_root
            // SAFETY: The policy is immutable for this mount.
            && unsafe { cfs_indexed_cache_namespace_leaves() }
        {
            if let Some(change) = local_change {
                // SAFETY: The snapshot lock pins the mounted trees and staged paths.
                if unsafe { prepare_local_name_edit::<false>(sb, mount, next, &rows, edits, change, None, split_staged, scratch, prepared, None) }? {
                    return Ok(());
                }
            }
        }
        // SAFETY: C pins the device, serializes staging, and lends the output.
        unsafe { prepare_indexed_root_update(sb, mount, next, attribute_root, &[], true, scratch, prepared)? };
        Ok(())
    });
    result.map_or_else(|error| error.to_errno(), |()| 0)
}

#[no_mangle]
unsafe extern "C" fn cfs_indexed_previous_orphan(metadata: *const u8, before: u64) -> u64 {
    // SAFETY: The caller pins the mount and holds the snapshot lock.
    let mount = unsafe { &*metadata.cast::<IndexedMount>() };
    let end = mount.orphan_numbers.partition_point(|&number| number < before);
    mount.orphan_numbers[..end].last().copied().unwrap_or(0)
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
    let result = mount.with_write_scratch(WALK_PAGES + INDEXED_METADATA_BATCH_PAGES + 1, |mount, scratch| -> Result {
        let index = mount.inode_index(number)?;
        let orphan = mount.inodes[index];
        if orphan.record.links != 0 {
            return Err(euclean());
        }
        let current = mount.checkpoint;
        let sequence = current.sequence.checked_add(1).ok_or(ENOSPC)?;
        let geometry = current.geometry()?;
        let retired_attributes = attributes_after_retirement(sb, mount, number, scratch)?;
        let local_retire = orphan.fits_timestamps() && retired_attributes.is_none()
            && local_inode_retirement(mount, index) && mount.totals.is_some()
            // SAFETY: The policy is immutable for this mount.
            && unsafe { cfs_indexed_cache_namespace_leaves() };
        if local_retire
            && orphan.payload_end != 0 && orphan.payload.raw + orphan.payload.zstd == 1
        {
            let key = (number, ((orphan.payload_end - 1) / format::CHUNK as u64) as u32);
            // SAFETY: Both roots are pinned, and no directory or attribute edits are pending.
            let staged = unsafe {
                stage_indexed_last_extent(sb, mount, orphan.record, key, true, InodeDeltaKind::Retire, scratch)?
            };
            // SAFETY: C owns the exclusive output slot.
            unsafe { prepared.write(KBox::into_raw(staged)) };
            return Ok(());
        }
        let mappings = orphan.payload.raw + orphan.payload.zstd;
        if local_retire && (2..=MAX_INDEXED_REMOVAL_CHUNKS as u64).contains(&mappings) {
            // SAFETY: The snapshot lock pins both roots and excludes allocation races.
            if let Some((staged, _)) = unsafe {
                stage_indexed_remove_extent_rows(sb, mount, orphan.record, mappings as usize, InodeDeltaKind::Retire, scratch)?
            } {
                // SAFETY: C owns the exclusive output slot.
                unsafe { prepared.write(KBox::into_raw(staged)) };
                return Ok(());
            }
        }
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
        let inode_root = if orphan.fits_timestamps() {
            stage_inode_paths(
                current.inode_root, geometry, &[], None, Some(number), pages,
                |offset, page| {
                    // SAFETY: The mounted root and read scratch are pinned.
                    kernel::error::to_result(unsafe { cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE) })
                },
                &mut reserve, &mut put,
            )?
        } else {
            let mut inodes = KVVec::with_capacity(mount.inodes.len().saturating_sub(1), GFP_KERNEL)?;
            for inode in mount
                .inodes
                .iter()
                .filter(|inode| inode.record.number != number)
            {
                inodes.push(inode.record, GFP_KERNEL)?;
            }
            pack_inodes(
                mount,
                geometry,
                &inodes,
                pages.first_mut().ok_or(euclean())?,
                &mut reserve,
                &mut put,
            )?
        };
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
        if local_retire && orphan.payload_end == 0 && orphan.record.allocated == 0 {
            // SAFETY: The checkpoint slot and snapshot lock pin both paths.
            let staged = unsafe {
                stage_indexed_inode_delta(sb, mount, next, orphan.record, &[], InodeDeltaKind::Retire, scratch)?
            };
            // SAFETY: The caller owns the exclusive output slot.
            unsafe { prepared.write(KBox::into_raw(staged)) };
            return Ok(());
        }
        // SAFETY: C pins the device, serializes staging, and lends the output.
        unsafe { prepare_indexed_root_update(sb, mount, next, attribute_root, &[], false, scratch, prepared)? };
        Ok(())
    });
    result.map_or_else(|error| error.to_errno(), |()| 0)
}

#[no_mangle]
unsafe extern "C" fn cfs_indexed_is_packed(metadata: *const u8) -> bool {
    // SAFETY: The mount initializer lends the initialized indexed state.
    unsafe { &*metadata.cast::<IndexedMount>() }.checkpoint.format == indexed_checkpoint::IndexedFormat::Packed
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
        mount.with_write_scratch(WALK_PAGES + 1 + INDEXED_METADATA_BATCH_PAGES, |mount, scratch| {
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
        mount.with_write_scratch(WALK_PAGES + 1 + INDEXED_METADATA_BATCH_PAGES, |mount, scratch| {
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

// Stage a single leaf edit when its separator and shape can stay fixed.
// A fallback returns before consuming any block reservations.
fn stage_attribute_path(
    address: u64,
    geometry: extent_wire::Geometry,
    inode: u64,
    edit: &AttributeEdit<'_>,
    pages: &mut [extent_wire::Page],
    read: &mut impl FnMut(u64, &mut extent_wire::Page) -> Result,
    reserve: &mut impl FnMut() -> Result<u64>,
    put: &mut impl FnMut(u64, &extent_wire::Page) -> Result,
) -> Result<Option<u64>> {
    use super::attribute_page::{self, Attribute, AttributeLeaf, Value};

    if address == 0 || edit.value.is_some_and(|value| value.len() > attribute_page::INLINE_MAX) {
        return Ok(None);
    }
    let key = Key { number: inode, name: edit.name };
    let (page, remaining) = pages.split_first_mut().ok_or(euclean())?;
    read(address, page)?;
    if namespace_tree::is_branch(page) {
        let branch = Branch::decode(page, Index::Attribute, geometry, address)?;
        let Some(child) = branch.named_child_slot(key) else { return Ok(None) };
        let Some(replacement) = stage_attribute_path(
            child.address, geometry, inode, edit, remaining, read, reserve, put,
        )? else { return Ok(None) };
        let next = reserve()?;
        namespace_tree::retarget_namespace_children(page, geometry, address, next, &[(child, replacement, None)])?;
        put(next, page)?;
        return Ok(Some(next));
    }
    let leaf = AttributeLeaf::decode(page, address, geometry).ok_or(euclean())?;
    let first = leaf.records().next().ok_or(euclean())?.key();
    let mut records = KVVec::with_capacity(leaf.records().len() + usize::from(edit.value.is_some()), GFP_KERNEL)?;
    let mut found = false;
    for record in leaf.records() {
        if record.key() == (inode, edit.name) {
            found = true;
        } else {
            records.push(record, GFP_KERNEL)?;
        }
    }
    if edit.create && found {
        return Err(EEXIST);
    }
    if (edit.replace || (edit.value.is_none() && !attribute_page::is_acl(edit.name))) && !found {
        return Err(enodata());
    }
    if let Some(value) = edit.value {
        let slot = records.partition_point(|record| record.key() < (inode, edit.name));
        records.push(Attribute { inode, name: edit.name, value: Value::Inline(value) }, GFP_KERNEL)?;
        records[slot..].rotate_right(1);
    }
    if records.first().is_none_or(|record| record.key() != first) || AttributeLeaf::fit(&records) != records.len() {
        return Ok(None);
    }
    let replacement = remaining.first_mut().ok_or(euclean())?;
    let next = reserve()?;
    AttributeLeaf::encode(replacement, next, geometry, &records).ok_or(euclean())?;
    put(next, replacement)?;
    Ok(Some(next))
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
    let geometry = current.geometry()?;
    let (pages, staging) = scratch.bytes_mut().as_chunks_mut::<PAGE>().0.split_at_mut(WALK_PAGES + 1);
    let storage = IndexedBatchStorage::Borrowed(&mut staging[..INDEXED_METADATA_BATCH_PAGES]);
    let mut batch = IndexedWriteBatch::from_storage(storage, None)?;
    let (_, gaps) = mount.allocator.as_ref().ok_or(EROFS)?;
    let mut external = KVVec::new();
    let blocks = extent_wire::page_offsets;
    let mut offsets = indexed_write_gaps(gaps, &external).flat_map(blocks);
    let mut put = |offset, page: &extent_wire::Page| {
        // SAFETY: The device is pinned and the allocator returned a private block.
        unsafe { batch.queue_metadata(sb, offset, page) }
    };
    let local = stage_attribute_path(
        root, geometry, inode, &edit, pages,
        &mut |offset, page| {
            // SAFETY: The device and the current tree stay pinned through staging.
            kernel::error::to_result(unsafe { cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE) })
        },
        &mut || offsets.next().ok_or(ENOSPC), &mut put,
    )?;
    let root = if let Some(root) = local {
        root
    } else {
        drop(offsets);
        let mut rows = AttributeRows { leaves: Some(KVVec::new()), ..Default::default() };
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
        external = unsafe {
            stage_attribute_values(sb, mount, inode, edit.value.map(|value| (edit.name, value)), &mut rows)?
        };
        let mut records = rows.records()?;
        let insertion = if edit.value.is_some() {
            // The tree walk preserves key order. Only the replacement was appended.
            let last = records.len() - 1;
            let key = records[last].key();
            let slot = records[..last].partition_point(|record| record.key() < key);
            records[slot..].rotate_right(1);
            Some(slot)
        } else {
            None
        };
        offsets = indexed_write_gaps(gaps, &external).flat_map(blocks);
        pack_attribute_runs(
            geometry, &records, rows.leaves.as_deref().ok_or(euclean())?, insertion,
            pages.first_mut().ok_or(euclean())?, &mut || offsets.next().ok_or(ENOSPC), &mut put,
        )?
    };
    let mut reserve = || offsets.next().ok_or(ENOSPC);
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
    if unsafe { stage_local_inode_metadata(sb, mount, next, Some(root), updated, scratch, prepared) }? {
        return Ok(());
    }
    unsafe { prepare_indexed_root_update(sb, mount, next, Some(root), &[], false, scratch, prepared) }
}

// SAFETY: The caller owns the checkpoint slot, the snapshot lock, and the output.
unsafe fn stage_local_inode_metadata(
    sb: *mut c_void,
    mount: &mut IndexedMount,
    next: IndexedCheckpoint,
    root: Option<u64>,
    expected: InodeRecord,
    scratch: &mut Buffer,
    prepared: *mut *mut IndexedUpdate,
) -> Result<bool> {
    let Some(gaps) = &mount.current_gaps else { return Ok(false) };
    let index = mount.inode_index(expected.number)?;
    if !mount.inodes[index].fits_timestamps() || mount.claim_segments.0.len() >= 128 {
        return Ok(false);
    }
    // Only the requested metadata fields may differ. The inode validator
    // checks the changed leaf and proves that all sibling references match.
    let prior = mount.inodes[index].record;
    let allowed = if root.is_some() {
        InodeRecord { mode: (prior.mode & !0o777) | (expected.mode & 0o777),
            ctime_ns: expected.ctime_ns, ..prior }
    } else {
        // An unchanged ACL still has to agree with the edited mode bits.
        if cached_access_mode(mount, expected.number).is_some_and(|bits| bits != expected.mode & 0o777) {
            return Ok(false);
        }
        InodeRecord {
            mode: (prior.mode & !0o3777) | (expected.mode & 0o3777),
            uid: expected.uid, gid: expected.gid,
            atime_ns: expected.atime_ns, mtime_ns: expected.mtime_ns,
            ctime_ns: expected.ctime_ns, ..prior
        }
    };
    if expected != allowed {
        return Ok(false);
    }
    let pages = scratch.bytes_mut().as_chunks_mut::<PAGE>().0;
    let current = &*mount;
    let verify_attributes = |pages: &mut [extent_wire::Page]| {
        root.map(|root| {
            let tree = verify_attribute_tree(sb, Some(root), current.enforce_acl, next, |number| {
                if number == expected.number { Ok(expected) } else { current.inode(number) }
            }, pages)?;
            verify_retained_attribute_values(&tree.values, &current.attribute_allocations)?;
            Ok::<_, kernel::error::Error>(tree)
        }).transpose()
    };
    let device = InodeScanDevice(sb);
    let inode_view = WriteInodeView::from(current);
    // SAFETY: The policy query only reads the online CPU mask. The workers
    // read the same pinned checkpoint and own disjoint scratch pages.
    let (edit, tree) = if root.is_some() && current.attribute_pages.len() >= 3
        && pages.len() >= 2 + WALK_PAGES && unsafe { cfs_indexed_can_split_scan() }
    {
        let (inode, attributes) = pages.split_at_mut(2);
        indexed_parallel(sb, true,
            || device.verify_write_inode(inode_view, next, expected, inode),
            || verify_attributes(attributes),
        )?
    } else {
        (device.verify_write_inode(inode_view, next, expected, pages)?, verify_attributes(pages)?)
    };

    let (claims, _) = mount.allocator.as_ref().ok_or(EROFS)?;
    let lookup = |offset| mount.claim_segments.lookup(&claims.sorted, offset);
    let mut delta = ClaimDelta::default();
    for &address in &edit.replaced[..edit.height] {
        let claim = PagedClaim::metadata(address, Index::Inode as u32);
        if lookup(address) != Some(&claim) {
            return Err(euclean());
        }
        delta.retired.push(address..claim.end(), GFP_KERNEL)?;
    }
    for &address in &edit.added[..edit.height] {
        delta.added.push(PagedClaim::metadata(address, Index::Inode as u32), GFP_KERNEL)?;
    }
    if let Some(tree) = &tree {
        for claim in &mount.attribute_pages {
            if lookup(claim.offset) != Some(claim) {
                return Err(euclean());
            }
            if tree.pages.binary_search_by_key(&claim.offset, |row| row.offset).is_err() {
                delta.retired.push(claim.offset..claim.end(), GFP_KERNEL)?;
            }
        }
        for &claim in &tree.pages {
            match lookup(claim.offset) {
                Some(previous) if previous == &claim && mount.attribute_pages
                    .binary_search_by_key(&claim.offset, |row| row.offset).is_ok() => {
                    // The staged tree was read back in full. Shared external
                    // values were also matched by owner, length and checksum.
                }
                Some(_) => return Err(euclean()),
                None => delta.added.push(claim, GFP_KERNEL)?,
            }
        }
    }
    sort_paged_claims(&mut delta.added);
    delta.retired.sort_unstable_by_key(|range| range.start);
    delta.retained_metadata_bytes = delta.retired.iter().map(|range| range.end - range.start).sum();
    let Some((space, gaps, current_gaps)) = merge_retained_gaps(
        gaps, |_| false, &delta, claims.payload, next.capacity,
    )? else {
        return Ok(false);
    };
    let patch = mount.claim_segments.stage(&claims.sorted, &delta)?;
    let claim = |&offset| PagedClaim::metadata(offset, Index::Inode as u32);
    let inode_pages = NamespaceClaimEdit::prepare(
        &mut mount.inode_pages,
        edit.replaced[..edit.height].iter().map(claim),
        edit.added[..edit.height].iter().map(claim),
    )?;
    let mut inode_path = KVVec::new();
    inode_path.extend_from_slice(&edit.added[..edit.height], GFP_KERNEL)?;
    // Publication consumes these reserved descriptors without allocating.
    mount.claim_segments.0.reserve(patch.len(), GFP_KERNEL)?;
    let staged = KBox::new(IndexedUpdate {
        current: mount.checkpoint,
        next,
        attribute_roots: mount.attribute_root.map(|old| (old, root.unwrap_or(old))),
        changes: IndexedChanges::LocalMetadata {
            metadata: IndexedAttributeEdits {
                inode_path, edited: edit.index, new_leaf: edit.leaf, appended_leaf: false, expected,
                inode_pages: InodePageClaims::Patch(inode_pages), claims: None, gaps, current_gaps, space,
            },
            tree,
            patch,
        },
        slot: mount.take_checkpoint_slot()?,
        deferred_chunks: 0,
        deferred_bytes: 0,
    }, GFP_KERNEL)?;
    // SAFETY: The caller exclusively owns the output and takes the staged update.
    unsafe { prepared.write(KBox::into_raw(staged)) };
    Ok(true)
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
        let geometry = checkpoint.geometry()?;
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
                extended_format: mount.checkpoint.format != indexed_checkpoint::IndexedFormat::Classic,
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
            let found = if name.is_null() {
                let start = mount.directory_partition(|entry| entry.parent < parent);
                start.checked_add(selector).and_then(|slot| mount.directory_row(slot))
                    .filter(|entry| entry.parent == parent)
            } else {
                // SAFETY: The caller lends exactly selector bytes from a live qstr.
                let name = unsafe { slice::from_raw_parts(name, selector) };
                mount.directory_slot(parent, name).ok().and_then(|slot| mount.directory_row(slot))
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
    let geometry = checkpoint.geometry().ok()?;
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
    snapshot: *mut bool,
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
            extent_wire::lookup_with_geometry(
                checkpoint.extent_root, checkpoint.geometry()?, key,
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
    let symlink = inode.record.is_symlink();
    let frame = super::ChunkRead::from(extent);
    // SAFETY: The checkpoint pins this extent while the workspace copies it.
    let loaded = unsafe { super::load_chunk(state, &frame)? };
    // SAFETY: C lends its read lock through this flag. No mount data is
    // accessed after releasing it, and C retains the locked target folios.
    unsafe {
        if let Some(snapshot) = snapshot.as_mut().filter(|held| **held) {
            extern "C" {
                fn cfs_unlock_indexed_read_snapshot(sb: *mut c_void);
            }
            cfs_unlock_indexed_read_snapshot(state.sb);
            *snapshot = false;
        }
        if loaded {
            super::decode_loaded_chunk(state, &frame)?;
        }
        if symlink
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
        let space = if !mount.claim_segments.0.is_empty() {
            let current = mount.current_gaps.as_ref().ok_or(euclean())?;
            gaps.extend_from_slice(current, GFP_KERNEL)?;
            let mut space = PagedSpace { payload: claims.payload, ..PagedSpace::default() };
            for gap in current {
                space.add_gap(gap.end - gap.start);
            }
            space
        } else {
            merge_paged_claims(claims, &[], next.capacity, |gap| {
                gaps.push(gap, GFP_KERNEL)?;
                Ok(())
            })?
        };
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
            let claim = mount.claim_segments.lookup(claims, candidates[position]).ok_or(euclean())?;
            let ((number, chunk), extent) = claim.as_payload().ok_or(euclean())?;
            let index = number.checked_sub(2).ok_or(euclean())?;
            let (slot, levels) = recompress_attempt_slot(attempts, extent.generation, index, chunk);
            let (level, bit) = if !extent.compressed() && levels & 1 == 0 {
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
        let current = mount.checkpoint;
        let geometry = current.geometry()?;
        let alignment = if geometry.packed { extent_wire::PACKED_ALIGNMENT } else { PAGE as u64 };
        let bytes = (stored as u64).next_multiple_of(alignment);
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
        let old_bytes = old.allocated();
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
            codec: disk_v2::ZSTD | if geometry.packed { extent_wire::PACKED_CODEC } else { 0 },
            crc: super::kernel_crc32(&payload[..stored]),
        };
        let (_, gaps) = mount.allocator.as_ref().ok_or(EROFS)?;
        let plan = if geometry.packed {
            extent_wire::Reservation::plan_packed(gaps.iter().cloned(), bytes, path.required())
        } else {
            extent_wire::Reservation::plan(gaps.iter().cloned(), bytes, path.required())
        }.ok_or(ENOSPC)?;
        // SAFETY: The snapshot lock protects the reservation and pins the transaction.
        let (extent_root, edit, mut batch) = unsafe {
            stage_indexed_extent(
                sb, plan, path, extent_wire::EditGeneration::Successor,
                sibling, replacement, payload,
                usize::from(mount.inode_height), None,
            )?
        };
        let plan = &edit.reservation;
        let mut free = gaps
            .iter()
            .cloned()
            .flat_map(extent_wire::page_offsets)
            .filter(|address| {
                !plan.metadata().contains(address)
                    && {
                    let range = plan.payload_range();
                    range.end <= *address || range.start >= *address + PAGE as u64
                }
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
