// SPDX-License-Identifier: GPL-2.0-only

//! Experimental on-disk extent index reader.

use crate::format::crc32;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, io,
};

use crate::extent_wire::{
    extent, put_extent, read_node, valid_offset, Geometry, Invalid, Item, NodeRef, Page,
    BRANCH_ROW, CRC_OFFSET, HEADER, LEAF_ROW, MAGIC, MAX_LEVEL,
};
pub use crate::extent_wire::{Extent, Key, PAGE_SIZE};

impl From<Invalid> for io::Error {
    fn from(error: Invalid) -> Self {
        invalid(error.0)
    }
}

impl From<crate::extent_wire::ReplaceError> for io::Error {
    fn from(error: crate::extent_wire::ReplaceError) -> Self {
        match error {
            crate::extent_wire::ReplaceError::Missing => io::ErrorKind::NotFound,
            crate::extent_wire::ReplaceError::NoSpace => io::ErrorKind::StorageFull,
        }
        .into()
    }
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

/// Look up a chunk from a checkpoint's extent root using one page of scratch.
pub fn lookup(
    root: u64,
    start: u64,
    capacity: u64,
    sequence: u64,
    target: Key,
    read: impl FnMut(u64, &mut Page) -> io::Result<()>,
) -> io::Result<Option<Extent>> {
    crate::extent_wire::lookup(
        root,
        start,
        capacity,
        sequence,
        target,
        &mut [0; PAGE_SIZE],
        read,
    )
}

/// Validate the entire extent tree and stream its extent records in key order.
/// Metadata node addresses are unique within one checkpoint. The callback can
/// reconcile leaf records with inode and allocation metadata separately.
pub fn walk(
    root: u64,
    start: u64,
    capacity: u64,
    sequence: u64,
    read: impl FnMut(u64, &mut Page) -> io::Result<()>,
    visit: impl FnMut(Key, Extent) -> io::Result<()>,
) -> io::Result<()> {
    walk_with_geometry(root, Geometry::new(start, capacity, sequence)?, read, visit)
}

pub(crate) fn walk_with_geometry(
    root: u64,
    geometry: Geometry,
    read: impl FnMut(u64, &mut Page) -> io::Result<()>,
    mut visit: impl FnMut(Key, Extent) -> io::Result<()>,
) -> io::Result<()> {
    let mut nodes = BTreeSet::new();
    walk_items(
        root,
        geometry,
        read,
        |item| match item {
            Item::Node(offset) if !nodes.insert(offset) => {
                Err(invalid("repeated extent node address"))
            }
            Item::Node(_) => Ok(()),
            Item::Payload(key, extent) => visit(key, extent),
        },
    )
}

fn walk_items(
    root: u64,
    geometry: Geometry,
    mut read: impl FnMut(u64, &mut Page) -> io::Result<()>,
    mut visit: impl FnMut(Item) -> io::Result<()>,
) -> io::Result<()> {
    enum WalkError {
        Wire(Invalid),
        Io(io::Error),
    }

    impl From<Invalid> for WalkError {
        fn from(error: Invalid) -> Self {
            Self::Wire(error)
        }
    }

    let mut scratch = vec![[0; PAGE_SIZE]; usize::from(MAX_LEVEL) + 1];
    let mut address = root;
    crate::extent_wire::walk_items(
        root,
        geometry,
        &mut scratch,
        |offset, page| {
            address = offset;
            read(offset, page).map_err(WalkError::Io)
        },
        |item| visit(item).map_err(WalkError::Io),
    )
    .map_err(|error| match error {
        WalkError::Wire(error) => io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "checkpoint sequence {}, extent index, byte offset {address}: {}",
                geometry.sequence, error.0
            ),
        ),
        WalkError::Io(error) => error,
    })
}

/// Verify that metadata and payload allocations reached by one extent root
/// are pairwise disjoint. Returns the number of metadata pages and payloads.
pub fn verify_allocations(
    root: u64,
    start: u64,
    capacity: u64,
    sequence: u64,
    read: impl FnMut(u64, &mut Page) -> io::Result<()>,
) -> io::Result<(u64, u64)> {
    verify_root_allocations(
        &[(root, sequence, capacity)],
        start,
        false,
        false,
        read,
        |_, _, _| Ok(()),
        |_| Ok(()),
    )
    .map(|usage| (usage.nodes, usage.payloads))
}

/// Verify both retained roots on a stable backing image. Each tuple contains
/// the root address and sequence. Counts represent unique allocations.
pub fn verify_retained_allocations(
    older: (u64, u64),
    newer: (u64, u64),
    start: u64,
    capacity: u64,
    read: impl FnMut(u64, &mut Page) -> io::Result<()>,
) -> io::Result<(u64, u64)> {
    if older.1.checked_add(1) != Some(newer.1) {
        return Err(invalid("nonconsecutive extent checkpoints"));
    }
    verify_root_allocations(
        &[(older.0, older.1, capacity), (newer.0, newer.1, capacity)],
        start,
        false,
        false,
        read,
        |_, _, _| Ok(()),
        |_| Ok(()),
    )
    .map(|usage| (usage.nodes, usage.payloads))
}

struct Allocation {
    end: u64,
    first_root: u32,
    last_root: u32,
    payload: Option<(Key, Extent)>,
}

#[derive(Default)]
pub(crate) struct AllocationUsage {
    pub nodes: u64,
    pub payloads: u64,
    pub payload_bytes: u64,
    pub nodes_per_root: [u64; 2],
    pub payload_per_root: [crate::extent_wire::PayloadTotals; 2],
    occupied: BTreeMap<u64, Allocation>,
}

impl AllocationUsage {
    /// Verify unique payloads in physical order, batching across packed padding.
    pub(crate) fn verify_payloads(
        &self,
        sequences: [u64; 2],
        mut read: impl FnMut(u64, &mut [u8]) -> io::Result<()>,
        mut verify: impl FnMut(Extent, &[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        const MAX_BATCH: u64 = 1024 * 1024;
        let mut payloads = self
            .occupied
            .values()
            .filter_map(|allocation| {
                let (key, extent) = allocation.payload?;
                Some((sequences[allocation.first_root as usize], key, extent))
            })
            .peekable();
        let mut group = Vec::new();
        let mut packed = Vec::new();
        while let Some(first) = payloads.next() {
            group.clear();
            group.push(first);
            let start = first.2.offset;
            let batch_boundary = |extent: Extent| {
                if extent.alignment() == crate::extent_wire::PACKED_ALIGNMENT {
                    extent.offset + extent.allocated()
                } else {
                    extent.offset + u64::from(extent.stored)
                }
            };
            let mut last = first.2;
            while let Some(next) = payloads.next_if(|(_, _, extent)| {
                extent.offset == batch_boundary(last)
                    && extent.offset - start + u64::from(extent.stored) <= MAX_BATCH
            }) {
                last = next.2;
                group.push(next);
            }
            let end = last.offset + u64::from(last.stored);
            let len = (end - start) as usize;
            if packed.len() < len {
                packed.resize(len, 0);
            }
            let retry = match read(start, &mut packed[..len]) {
                Ok(()) => false,
                Err(error) if group.len() > 1
                    && (error.raw_os_error() == Some(libc::EIO)
                        || error.kind() == io::ErrorKind::UnexpectedEof) => true,
                Err(error) => return Err(indexed_payload_error(error, first.0, first.1, start)),
            };
            for &(sequence, key, extent) in &group {
                let at = (extent.offset - start) as usize;
                let bytes = &mut packed[at..at + extent.stored as usize];
                // Retry a failed batch by extent so a read error identifies
                // the affected inode and offset, rather than the batch start.
                let result = if retry {
                    read(extent.offset, bytes)
                } else {
                    Ok(())
                };
                result
                    .and_then(|()| verify(extent, bytes))
                    .map_err(|error| indexed_payload_error(error, sequence, key, extent.offset))?;
            }
        }
        Ok(())
    }

    pub(crate) fn copy_ranges(&self) -> impl Iterator<Item = core::ops::Range<u64>> + '_ {
        let mut claims = self
            .occupied
            .iter()
            .map(|(&offset, allocation)| {
                let end = allocation.payload.map_or(allocation.end, |(_, extent)| {
                    offset + u64::from(extent.stored)
                });
                offset..end
            })
            .peekable();
        // Extend a copy only through contiguous initialized bytes.
        core::iter::from_fn(move || {
            let mut range = claims.next()?;
            while let Some(next) = claims.next_if(|next| next.start == range.end) {
                range.end = next.end;
            }
            Some(range)
        })
    }

    pub(crate) fn allocated_ranges(&self) -> impl Iterator<Item = core::ops::Range<u64>> + '_ {
        let mut claims = self.occupied.iter().map(|(&start, allocation)| start..allocation.end).peekable();
        core::iter::from_fn(move || {
            let mut range = claims.next()?;
            while let Some(next) = claims.next_if(|next| next.start == range.end) {
                range.end = next.end;
            }
            Some(range)
        })
    }

    pub(crate) fn claim_namespace_page(&mut self, offset: u64) -> io::Result<()> {
        self.claim_metadata_range(offset..offset + PAGE_SIZE as u64)
    }

    pub(crate) fn claim_metadata_range(&mut self, range: core::ops::Range<u64>) -> io::Result<()> {
        let (offset, end) = (range.start, range.end);
        if self
            .occupied
            .range(..end)
            .next_back()
            .is_some_and(|(_, claim)| claim.end > offset)
        {
            return Err(invalid("namespace page overlaps an extent allocation"));
        }
        self.occupied.insert(
            offset,
            Allocation {
                end,
                first_root: 0,
                last_root: 0,
                payload: None,
            },
        );
        Ok(())
    }

    pub(crate) fn free_ranges(
        &self,
        start: u64,
        capacity: u64,
    ) -> impl Iterator<Item = core::ops::Range<u64>> + '_ {
        self.free_ranges_aligned(start, capacity, PAGE_SIZE as u64)
    }

    pub(crate) fn free_ranges_aligned(
        &self,
        start: u64,
        capacity: u64,
        alignment: u64,
    ) -> impl Iterator<Item = core::ops::Range<u64>> + '_ {
        self.occupied
            .iter()
            .map(|(&offset, allocation)| (offset, allocation.end))
            .chain(core::iter::once((capacity, capacity)))
            .scan(start, move |cursor, (offset, end)| {
                let gap = cursor.next_multiple_of(alignment)..(offset / alignment * alignment);
                *cursor = end;
                Some(gap)
            })
            .filter(|gap| !gap.is_empty())
    }
}

pub(crate) fn replacement_path_pages(
    checkpoint: &crate::paged_checkpoint::Checkpoint,
    mut read: impl FnMut(u64, &mut Page) -> io::Result<()>,
) -> io::Result<usize> {
    let geometry = Geometry::new(
        crate::paged_checkpoint::DATA_START,
        checkpoint.capacity,
        checkpoint.sequence,
    )?;
    let reference = NodeRef {
        offset: checkpoint.extent_root,
        ..NodeRef::default()
    };
    let mut page = [0; PAGE_SIZE];
    let root = read_node(&mut page, reference, geometry, &mut read)?;
    Ok(usize::from(root.level) + 1)
}

#[derive(Debug)]
pub(crate) struct IndexedReadIo {
    sequence: u64,
    location: String,
    offset: u64,
    source: io::Error,
}

impl IndexedReadIo {
    pub(crate) fn context(source: io::Error, sequence: u64, location: String, offset: u64) -> io::Error {
        io::Error::other(Self { sequence, location, offset, source })
    }
}

impl fmt::Display for IndexedReadIo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "checkpoint sequence {}, {}, byte offset {}: {}",
            self.sequence, self.location, self.offset, self.source,
        )
    }
}

impl std::error::Error for IndexedReadIo {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

pub(crate) fn indexed_payload_error(error: io::Error, sequence: u64, key: Key, offset: u64) -> io::Error {
    if error.raw_os_error() == Some(libc::EIO) {
        let (inode, chunk) = key;
        IndexedReadIo::context(error, sequence, format!("inode {inode}, chunk {chunk}"), offset)
    } else {
        payload_error(error, sequence, key, offset)
    }
}

fn payload_error(error: io::Error, sequence: u64, (inode, chunk): Key, offset: u64) -> io::Error {
    match error.kind() {
        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => io::Error::new(
            error.kind(),
            format!(
                "checkpoint sequence {sequence}, inode {inode}, chunk {chunk}, byte offset {offset}: {error}"
            ),
        ),
        _ => error,
    }
}

pub(crate) fn verify_root_allocations(
    roots: &[(u64, u64, u64)],
    start: u64,
    packed: bool,
    contextualize_reads: bool,
    mut read: impl FnMut(u64, &mut Page) -> io::Result<()>,
    mut verify_record: impl FnMut(usize, Key, Extent) -> io::Result<()>,
    mut verify_payload: impl FnMut(Extent) -> io::Result<()>,
) -> io::Result<AllocationUsage> {
    let mut occupied: BTreeMap<u64, Allocation> = BTreeMap::new();
    let mut usage = AllocationUsage::default();
    for (root_index, &(root, sequence, capacity)) in roots.iter().enumerate() {
        walk_items(
            root,
            Geometry { packed, ..Geometry::new(start, capacity, sequence)? },
            |offset, page| {
                read(offset, page).map_err(|error| {
                    if contextualize_reads && error.raw_os_error() == Some(libc::EIO) {
                        IndexedReadIo::context(error, sequence, "extent index".into(), offset)
                    } else {
                        error
                    }
                })
            },
            |item| {
                let (offset, length, payload) = match item {
                    Item::Node(offset) => {
                        usage.nodes_per_root[root_index] += 1;
                        (offset, PAGE_SIZE as u64, None)
                    }
                    Item::Payload(key, extent) => {
                        verify_record(root_index, key, extent)
                            .map_err(|error| {
                                if contextualize_reads {
                                    indexed_payload_error(error, sequence, key, extent.offset)
                                } else {
                                    payload_error(error, sequence, key, extent.offset)
                                }
                            })?;
                        usage.payload_per_root[root_index]
                            .add(crate::extent_wire::PayloadTotals::from_extent(extent))?;
                        (
                            extent.offset,
                            extent.allocated(),
                            Some((
                                key,
                                Extent {
                                    visible: extent.logical,
                                    ..extent
                                },
                            )),
                        )
                    }
                };
                // The parser checked volume bounds before emitting this allocation.
                let end = offset + length;
                if let Some((&previous_start, previous)) = occupied.range_mut(..end).next_back() {
                    if previous.end > offset {
                        if previous_start == offset
                            && previous.end == end
                            && previous.last_root as usize != root_index
                            && previous.payload == payload
                        {
                            previous.last_root = root_index as u32;
                            return Ok(());
                        }
                        let location = |slot, start, end, record: Option<(Key, Extent)>| {
                            let owner = match record {
                                Some(((inode, chunk), _)) => {
                                    format!("inode {inode}, chunk {chunk}")
                                }
                                None => String::from("extent metadata"),
                            };
                            format!("checkpoint sequence {slot}, {owner}, bytes {start}..{end}")
                        };
                        let left = location(sequence, offset, end, payload);
                        let right = location(
                            roots[previous.last_root as usize].1,
                            previous_start,
                            previous.end,
                            previous.payload,
                        );
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("overlapping extent tree allocations: {left} conflicts with {right}"),
                        ));
                    }
                }
                if let Some(((inode, chunk), extent)) = payload {
                    verify_payload(extent)
                        .map_err(|error| payload_error(error, sequence, (inode, chunk), offset))?;
                    usage.payloads += 1;
                    usage.payload_bytes += length;
                } else {
                    usage.nodes += 1;
                }
                occupied.insert(
                    offset,
                    Allocation {
                        end,
                        first_root: root_index as u32,
                        last_root: root_index as u32,
                        payload,
                    },
                );
                Ok(())
            },
        )?;
    }
    usage.occupied = occupied;
    Ok(usage)
}

pub(crate) fn pages_for_records(records: u64) -> u64 {
    let mut level = records.div_ceil(((CRC_OFFSET - HEADER) / LEAF_ROW) as u64);
    let mut pages = level;
    while level > 1 {
        level = level.div_ceil(BRANCH_FANOUT as u64);
        pages += level;
    }
    pages
}

/// Verify the formatter's packed layout without indexing individual allocations.
pub(crate) fn verify_formatted(
    checkpoint: &crate::paged_checkpoint::Checkpoint,
    read: impl FnMut(u64, &mut Page) -> io::Result<()>,
    mut verify_payload: impl FnMut(Extent) -> io::Result<()>,
) -> io::Result<()> {
    use crate::paged_checkpoint::DATA_START;

    checkpoint.validate(checkpoint.capacity)?;
    let pages = checkpoint
        .extent_pages
        .ok_or_else(|| invalid("missing formatted page count"))?;
    let metadata_end = DATA_START + pages * PAGE_SIZE as u64;
    let mut next_payload = metadata_end;
    let mut nodes = 0;
    walk_items(
        checkpoint.extent_root,
        Geometry::new(DATA_START, checkpoint.capacity, checkpoint.sequence)?,
        read,
        |item| match item {
            Item::Node(offset) => {
                // Distinct paths have disjoint key ranges or different levels.
                // A repeated page on a stable image fails the node parser.
                if offset >= metadata_end || nodes == pages {
                    return Err(invalid("node outside formatted metadata layout"));
                }
                nodes += 1;
                Ok(())
            }
            Item::Payload(key, extent) => {
                checkpoint.validate_extent(key, extent)?;
                if extent.offset != next_payload {
                    return Err(invalid("noncontiguous formatted payload layout"));
                }
                next_payload += crate::disk_v2::blocks(u64::from(extent.stored));
                verify_payload(extent)
            }
        },
    )?;
    let expected = checkpoint
        .inode
        .and_then(|inode| inode.allocated_bytes)
        .unwrap_or(0);
    if nodes != pages || next_payload - metadata_end != expected {
        return Err(invalid(
            "formatted allocation summary does not match extent tree",
        ));
    }
    Ok(())
}

/// Write a tree from records in strictly increasing key order.
///
/// The caller reserves `metadata_start..metadata_end` exclusively for nodes.
/// The result is the root offset, or zero for an empty input. Any partial
/// output belongs to the caller and must remain unpublished on failure.
pub fn build(
    metadata_start: u64,
    metadata_end: u64,
    data_start: u64,
    capacity: u64,
    sequence: u64,
    records: impl IntoIterator<Item = io::Result<(Key, Extent)>>,
    write: impl FnMut(u64, &Page) -> io::Result<()>,
) -> io::Result<u64> {
    build_with_geometry(metadata_start, metadata_end,
        Geometry::new(data_start, capacity, sequence)?, records, write)
}

pub(crate) fn build_with_geometry(
    metadata_start: u64,
    metadata_end: u64,
    geometry: Geometry,
    records: impl IntoIterator<Item = io::Result<(Key, Extent)>>,
    mut write: impl FnMut(u64, &Page) -> io::Result<()>,
) -> io::Result<u64> {
    let capacity = geometry.capacity;
    if metadata_end < metadata_start
        || metadata_end > capacity
        || !geometry.contains_page(metadata_start)
        || !metadata_end.is_multiple_of(PAGE_SIZE as u64)
    {
        return Err(invalid("invalid extent node reservation"));
    }
    let mut next = metadata_start;
    let mut emit = |level: u8, count: usize, mut page: Page| {
        if !valid_offset(next, PAGE_SIZE as u64, metadata_start, metadata_end) {
            return Err(io::Error::from(io::ErrorKind::StorageFull));
        }
        page[..8].copy_from_slice(MAGIC);
        put64(&mut page, 8, next);
        page[16] = level;
        put32(&mut page, 20, count as u32);
        let crc = crc32(&page[..CRC_OFFSET]);
        put32(&mut page, CRC_OFFSET, crc);
        let offset = next;
        write(offset, &page)?;
        next += PAGE_SIZE as u64;
        Ok(offset)
    };

    let mut records = records.into_iter().peekable();
    let mut pending: [Vec<(Key, u64)>; MAX_LEVEL as usize + 1] = Default::default();
    let mut previous = None;
    while records.peek().is_some() {
        let mut page = [0; PAGE_SIZE];
        let mut first = None;
        let mut count = 0;
        for row in page[HEADER..CRC_OFFSET].chunks_exact_mut(LEAF_ROW) {
            let Some((key, value)) = records.next().transpose()? else {
                break;
            };
            if key.0 == 0 || previous.is_some_and(|old| old >= key) {
                return Err(invalid("invalid extent input key order"));
            }
            previous = Some(key);
            first.get_or_insert(key);
            put_extent(row, key, value);
            extent(row, geometry)?;
            let end = value.offset + value.allocated();
            if value.offset < metadata_end && metadata_start < end {
                return Err(invalid("payload overlaps extent node reservation"));
            }
            count += 1;
        }
        let offset = emit(0, count, page)?;
        queue_child(
            &mut pending,
            0,
            (first.expect("nonempty leaf"), offset),
            &mut emit,
        )?;
    }

    for level in 0..pending.len() {
        if pending[level].is_empty() {
            continue;
        }
        if pending[level].len() == 1 && pending[level + 1..].iter().all(Vec::is_empty) {
            return Ok(pending[level][0].1);
        }
        let parent = emit_branch(level, &mut pending[level], &mut emit)?;
        queue_child(&mut pending, level + 1, parent, &mut emit)?;
    }
    Ok(0)
}

const BRANCH_FANOUT: usize = (CRC_OFFSET - HEADER) / BRANCH_ROW;

fn queue_child(
    pending: &mut [Vec<(Key, u64)>],
    mut level: usize,
    mut child: (Key, u64),
    emit: &mut impl FnMut(u8, usize, Page) -> io::Result<u64>,
) -> io::Result<()> {
    loop {
        let children = pending
            .get_mut(level)
            .ok_or_else(|| invalid("extent tree exceeds maximum depth"))?;
        children.push(child);
        if children.len() < BRANCH_FANOUT {
            return Ok(());
        }
        child = emit_branch(level, children, emit)?;
        level += 1;
    }
}

fn emit_branch(
    child_level: usize,
    children: &mut Vec<(Key, u64)>,
    emit: &mut impl FnMut(u8, usize, Page) -> io::Result<u64>,
) -> io::Result<(Key, u64)> {
    if child_level >= MAX_LEVEL as usize {
        return Err(invalid("extent tree exceeds maximum depth"));
    }
    let mut page = [0; PAGE_SIZE];
    for (row, &(key, offset)) in page[HEADER..]
        .chunks_exact_mut(BRANCH_ROW)
        .zip(children.iter())
    {
        put_key(row, key);
        put64(row, 16, offset);
    }
    let first = children[0].0;
    let offset = emit((child_level + 1) as u8, children.len(), page)?;
    children.clear();
    Ok((first, offset))
}

/// Replace an existing key by copying its leaf and ancestors.
///
/// The caller must reserve the new payload and metadata pages against
/// both retained roots and keep partial output unpublished on error.
/// The returned root belongs to the next checkpoint sequence.
pub fn replace_extent(
    checkpoint: &crate::paged_checkpoint::Checkpoint,
    target: Key,
    replacement: Extent,
    metadata: &[u64],
    mut read: impl FnMut(u64, &mut Page) -> io::Result<()>,
    write: impl FnMut(u64, &Page) -> io::Result<()>,
) -> io::Result<u64> {
    use crate::paged_checkpoint::DATA_START;

    checkpoint.validate(checkpoint.capacity)?;
    let geometry = Geometry::new(DATA_START, checkpoint.capacity, checkpoint.sequence)?;
    checkpoint.validate_extent(target, replacement)?;
    let mut page = [0; PAGE_SIZE];
    crate::extent_wire::update_path(
        checkpoint.extent_root,
        geometry,
        target,
        false,
        &mut page,
        &mut [],
        &mut read,
    )?
    .replace(
        replacement,
        crate::extent_wire::EditGeneration::Successor,
        metadata,
        &mut [0; PAGE_SIZE],
        read,
        write,
        |_| {},
    )
}

fn put32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn put64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn put_key(row: &mut [u8], key: Key) {
    put64(row, 0, key.0);
    put32(row, 8, key.1);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn inode_extent_walk_skips_disjoint_leaves() {
        let disk = BTreeMap::from([
            (
                8192,
                page(
                    8192,
                    1,
                    &[
                        ((1, 0), 12288),
                        ((2, 0), 16384),
                        ((2, 1), 20480),
                        ((3, 0), 24576),
                    ],
                ),
            ),
            (12288, page(12288, 0, &[((1, 0), 28672)])),
            (16384, page(16384, 0, &[((2, 0), 32768)])),
            (20480, page(20480, 0, &[((2, 1), 36864)])),
            (24576, page(24576, 0, &[((3, 0), 40960)])),
        ]);
        for (chunk, expected_reads, expected_payloads) in [
            (0, &[8192, 16384, 20480][..], &[32768, 36864][..]),
            (1, &[8192, 20480][..], &[36864][..]),
            (2, &[8192, 20480][..], &[][..]),
        ] {
            let mut reads = Vec::new();
            let mut payloads = Vec::new();
            crate::extent_wire::walk_inode(
                8192,
                Geometry::new(8192, 65536, 0).unwrap(),
                (2, chunk),
                &mut [[0; PAGE_SIZE]; 2],
                |offset, output| -> io::Result<()> {
                    reads.push(offset);
                    *output = disk[&offset];
                    Ok(())
                },
                |_, extent| {
                    payloads.push(extent.offset);
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(reads, expected_reads);
            assert_eq!(payloads, expected_payloads);
        }
        let mut reads = Vec::new();
        crate::extent_wire::walk_inode_range(
            8192,
            Geometry::new(8192, 65536, 0).unwrap(),
            (2, 0)..=(2, 0),
            &mut [[0; PAGE_SIZE]; 2],
            |offset, output| -> io::Result<()> {
                reads.push(offset);
                *output = disk[&offset];
                Ok(())
            },
            |key, extent| {
                assert_eq!((key, extent.offset), ((2, 0), 32768));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(reads, [8192, 16384]);
    }

    #[test]
    fn reservation_keeps_short_gaps_available_for_metadata() {
        let gaps = || [4096..8192, 12288..24576, 32768..36864];
        let plan = crate::extent_wire::Reservation::plan(gaps(), 12288, 2).unwrap();
        assert_eq!(plan.payload_range(), 12288..24576);
        assert_eq!(plan.metadata(), &[4096, 32768]);
        assert!(crate::extent_wire::Reservation::plan(gaps(), 12288, 3).is_none());
        assert!(crate::extent_wire::Reservation::plan(gaps(), 16384, 1).is_none());
    }

    #[test]
    fn verified_packed_reservations_match_first_fit() {
        use crate::extent_wire::Reservation;

        let gaps = [8704..16384, 20480..20992, 25088..49152];
        let describe = |plan: Reservation| (plan.payload_range(), plan.metadata().to_vec());
        for bytes in [512, 4096, 7680, 8192, 24576] {
            for count in 1..=5 {
                let checked = Reservation::plan_packed(gaps.iter().cloned(), bytes, count);
                let verified = Reservation::plan_verified_packed(&gaps, bytes, count);
                assert_eq!(verified.map(describe), checked.map(describe));
            }
        }
    }

    #[test]
    fn reservation_rejects_invalid_gaps_before_assigning_blocks() {
        use core::ops::Range;

        for gaps in [
            [Range { start: 8192, end: 4096 }, 12288..20480],
            [4096..8193, 12288..20480],
            [4096..8192, 12289..20480],
            [4096..8192, 4096..16384],
            [8192..12288, 4096..8192],
        ] {
            assert!(crate::extent_wire::Reservation::plan(gaps, 8192, 1).is_none());
        }
    }

    #[test]
    fn empty_tree_batch_keeps_staged_tail_in_first_leaf() {
        use crate::extent_wire::{self, EditGeneration};

        let geometry = Geometry::new(8192, 65536, 0).unwrap();
        let mut scratch = [0xa5; PAGE_SIZE];
        let mut sibling = [0; PAGE_SIZE];
        let read = |_, _: &mut Page| -> io::Result<()> { panic!("empty tree read") };
        let mut path = extent_wire::update_path::<io::Error>(
            0, geometry, (1, 0), true, &mut scratch, &mut [], read,
        ).unwrap();
        assert_eq!(path.same_leaf_prefix(2), 2);
        let first = Extent {
            offset: 12288, generation: 1, stored: 1, logical: 1, visible: 1, codec: 0, crc: 42,
        };
        let second = Extent { offset: 16384, ..first };
        path.stage_leaf_tail(&[((1, 0), first), ((1, 1), second)], &[8192], 1).unwrap();
        let mut published = [0; PAGE_SIZE];
        let root = path.replace::<io::Error>(
            first, EditGeneration::Successor, &[8192], &mut sibling, read,
            |_, page| { published = *page; Ok(()) },
            |_| panic!("empty tree retirement"),
        ).unwrap();
        for (chunk, expected) in [(0, first), (1, second)] {
            let found = extent_wire::lookup_with_geometry::<io::Error>(
                root, Geometry { sequence: 1, ..geometry }, (1, chunk), &mut scratch,
                |_, output| { *output = published; Ok(()) },
            ).unwrap();
            assert_eq!(found, Some(expected));
        }
    }

    #[test]
    fn same_leaf_batch_replaces_and_inserts_with_one_path_copy() {
        use crate::extent_wire::{self, EditGeneration};

        let geometry = Geometry::new(8192, 65536, 0).unwrap();
        let old = BTreeMap::from([
            (8192, page(8192, 1, &[((1, 0), 12288), ((1, 4), 16384)])),
            (12288, page(12288, 0, &[((1, 0), 20480), ((1, 2), 24576)])),
            (16384, page(16384, 0, &[((1, 4), 28672)])),
        ]);
        let read = |offset, output: &mut Page| -> io::Result<()> {
            *output = old[&offset];
            Ok(())
        };
        let mut scratch = [0; PAGE_SIZE];
        let mut sibling = [0; PAGE_SIZE];
        let mut ancestors = [[0; PAGE_SIZE]; 1];
        let mut path = extent_wire::update_path::<io::Error>(
            8192, geometry, (1, 0), true, &mut scratch, &mut ancestors, read,
        ).unwrap();
        assert_eq!(path.same_leaf_prefix(8), 4);
        let replacement = |offset| Extent {
            offset, generation: 1, stored: 1, logical: 1, visible: 1, codec: 0, crc: 42,
        };
        let metadata = [32768, 36864];
        let first = replacement(40960);
        let second = replacement(45056);
        let third = replacement(49152);
        assert!(path.stage_leaf_tail(&[((1, 0), first), ((1, 4), second)], &metadata, 1).is_err());
        assert!(path.stage_leaf_tail(&[((1, 0), first), ((1, 1), first)], &metadata, 1).is_err());
        assert!(path.stage_leaf_tail(&[((1, 0), first), ((1, 1), replacement(24576))], &metadata, 1).is_err());
        path.stage_leaf_tail(&[((1, 0), first), ((1, 1), second), ((1, 2), third)], &metadata, 1).unwrap();
        let mut new = BTreeMap::new();
        let mut retired = Vec::new();
        let root = path.replace::<io::Error>(
            first, EditGeneration::Successor, &metadata, &mut sibling, read,
            |offset, page| { new.insert(offset, *page); Ok(()) },
            |offset| retired.push(offset),
        ).unwrap();
        assert_eq!(new.len(), 2);
        assert_eq!(retired, [12288, 8192]);
        for (chunk, expected) in [(0, first.offset), (1, second.offset), (2, third.offset), (4, 28672)] {
            let found = extent_wire::lookup_with_geometry::<io::Error>(
                root, Geometry { sequence: 1, ..geometry }, (1, chunk), &mut scratch,
                |offset, output| { *output = *new.get(&offset).unwrap_or_else(|| &old[&offset]); Ok(()) },
            ).unwrap().unwrap();
            assert_eq!(found.offset, expected);
        }
    }

    #[test]
    fn replacement_copies_only_the_leaf_and_its_ancestors() {
        let checkpoint = crate::paged_checkpoint::Checkpoint {
            uuid: [1; 16],
            capacity: 65536,
            sequence: 0,
            extent_root: 8192,
            extent_pages: None,
            inode: Some(
                crate::paged_checkpoint::Inode::new(b"sample", crate::format::CHUNK as u64 + 1)
                    .unwrap(),
            ),
        };
        let old = BTreeMap::from([
            (8192, page(8192, 1, &[((1, 0), 12288), ((1, 1), 16384)])),
            (12288, page(12288, 0, &[((1, 0), 20480)])),
            (16384, page(16384, 0, &[((1, 1), 24576)])),
        ]);
        let read_old = |offset, output: &mut Page| {
            *output = old[&offset];
            Ok(())
        };
        let replacement = Extent {
            offset: 36864,
            generation: 1,
            stored: 1,
            logical: 1,
            visible: 1,
            codec: 0,
            crc: 42,
        };
        assert_eq!(
            replace_extent(
                &checkpoint,
                (1, 0),
                replacement,
                &[28672],
                read_old,
                |_, _| panic!("partial path must not be written on reservation exhaustion"),
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::StorageFull
        );
        // Exercise failures at both levels, including a write that reaches
        // disk only in part. The live root must stay readable in every case.
        for failing_write in 1..=2 {
            let mut disk = old.clone();
            let mut writes = 0;
            let error = replace_extent(
                &checkpoint,
                (1, 0),
                replacement,
                &[28672, 40960],
                read_old,
                |offset, page| {
                    writes += 1;
                    assert!(!disk.contains_key(&offset));
                    if writes == failing_write {
                        let mut torn = [0; PAGE_SIZE];
                        torn[..PAGE_SIZE / 2].copy_from_slice(&page[..PAGE_SIZE / 2]);
                        disk.insert(offset, torn);
                        return Err(io::Error::from_raw_os_error(libc::EIO));
                    }
                    disk.insert(offset, *page);
                    Ok(())
                },
            )
            .unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::EIO));
            assert_eq!(writes, failing_write);
            let read = |offset, output: &mut Page| {
                *output = disk[&offset];
                Ok(())
            };
            assert_eq!(
                checkpoint.lookup((1, 0), read).unwrap().unwrap().offset,
                20480
            );
            assert_eq!(
                checkpoint.lookup((1, 1), read).unwrap().unwrap().offset,
                24576
            );
        }
        let mut written = BTreeMap::new();
        let root = replace_extent(
            &checkpoint,
            (1, 0),
            replacement,
            &[28672, 40960],
            read_old,
            |offset, page| {
                written.insert(offset, *page);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(root, 40960);
        assert_eq!(written.keys().copied().collect::<Vec<_>>(), [28672, 40960]);
        let read = |offset, output: &mut Page| {
            *output = *written.get(&offset).unwrap_or_else(|| &old[&offset]);
            Ok(())
        };
        assert_eq!(
            checkpoint.lookup((1, 0), read).unwrap().unwrap().offset,
            20480
        );
        assert_eq!(
            lookup(root, 8192, 65536, 1, (1, 0), read).unwrap(),
            Some(replacement)
        );
        assert_eq!(
            verify_retained_allocations((8192, 0), (root, 1), 8192, 65536, read).unwrap(),
            (5, 3)
        );
    }

    #[test]
    fn formatted_layout_requires_contiguous_payloads() {
        let checkpoint = crate::paged_checkpoint::Checkpoint {
            uuid: [1; 16],
            capacity: 20480,
            sequence: 0,
            extent_root: 8192,
            extent_pages: Some(1),
            inode: Some({
                let mut inode = crate::paged_checkpoint::Inode::new(b"file", 1).unwrap();
                inode.allocated_bytes = Some(4096);
                inode
            }),
        };
        let verify = |payload| {
            verify_formatted(
                &checkpoint,
                |offset, output| {
                    *output = page(offset, 0, &[((1, 0), payload)]);
                    Ok(())
                },
                |_| Ok(()),
            )
        };
        verify(12288).unwrap();
        assert_eq!(
            verify(16384).unwrap_err().to_string(),
            "noncontiguous formatted payload layout"
        );
    }

    #[test]
    fn adjacent_extent_lookup_reuses_the_first_leaf() {
        let block = PAGE_SIZE as u64;
        let leaf = |address, chunks: &[u32]| {
            let records: Vec<_> = chunks
                .iter()
                .map(|&chunk| ((5, chunk), (8 + u64::from(chunk)) * block))
                .collect();
            let mut result = page(address, 0, &records);
            for (row, &(key, offset)) in result[HEADER..].chunks_mut(LEAF_ROW).zip(&records) {
                let visible = crate::format::CHUNK as u32;
                crate::extent_wire::put_extent(row, key, Extent {
                    offset,
                    generation: 0,
                    stored: 1,
                    logical: visible,
                    visible,
                    codec: crate::disk_v2::ZSTD,
                    crc: 0,
                });
            }
            let sum = crc32(&result[..CRC_OFFSET]);
            result[CRC_OFFSET..].copy_from_slice(&sum.to_le_bytes());
            result
        };
        let root = page(block, 2, &[((5, 0), 2 * block), ((5, 2), 3 * block)]);
        let first_branch = page(2 * block, 1, &[((5, 0), 4 * block)]);
        let second_branch = page(3 * block, 1, &[((5, 2), 5 * block)]);
        let first = leaf(4 * block, &[0, 1]);
        let second = leaf(5 * block, &[2, 4]);
        for (chunk, expected_second, read_count) in [(0, Some(9), 3), (1, Some(10), 5), (2, None, 3)] {
            let mut reads = 0;
            let pair = crate::extent_wire::lookup_pair(
                block,
                Geometry::new(block, 16 * block, 0).unwrap(),
                (5, chunk),
                &mut [0; PAGE_SIZE],
                |address, output| -> io::Result<()> {
                    reads += 1;
                    *output = match address / block {
                        1 => root,
                        2 => first_branch,
                        3 => second_branch,
                        4 => first,
                        5 => second,
                        _ => panic!("unexpected extent node"),
                    };
                    Ok(())
                },
            ).unwrap();
            assert_eq!(pair.map(|(_, second)| second.offset / block), expected_second);
            assert_eq!(reads, read_count);
        }
    }

    #[test]
    fn sparse_seek_skips_a_gap_between_leaves() {
        let root = page(4096, 1, &[((5, 0), 8192), ((5, 10), 12288)]);
        let first = page(8192, 0, &[((5, 0), 16384)]);
        let next = page(12288, 0, &[((5, 10), 20480)]);
        let next_offset = 10 * crate::format::CHUNK as u64;
        let seek = |offset, data| {
            let mut root_reads = 0;
            let found = crate::extent_wire::seek(
                4096,
                Geometry::new(4096, 24576, 1).unwrap(),
                5,
                next_offset + 1,
                offset,
                data,
                &mut [[0; PAGE_SIZE]; 2],
                |offset, dest| -> io::Result<()> {
                    *dest = match offset {
                        4096 => {
                            root_reads += 1;
                            root
                        }
                        8192 => first,
                        12288 => next,
                        _ => panic!("unexpected node address"),
                    };
                    Ok(())
                },
            )
            .unwrap();
            assert!(root_reads <= 1);
            found
        };
        assert_eq!(seek(0, false), Some(1));
        assert_eq!(seek(1, true), Some(next_offset));
        assert_eq!(seek(next_offset, false), Some(next_offset + 1));
        assert_eq!(seek(next_offset + 1, true), None);
    }

    #[test]
    fn generated_multilevel_tree_round_trips() {
        let payload_start = 2 * 1024 * 1024;
        let record = |chunk: u32| {
            (
                (1u64 << 40, chunk),
                Extent {
                    offset: payload_start + u64::from(chunk) * PAGE_SIZE as u64,
                    generation: 2,
                    stored: 1,
                    logical: 1,
                    visible: 1,
                    codec: 0,
                    crc: 0,
                },
            )
        };
        let count = 15_000;
        let capacity = payload_start + u64::from(count) * PAGE_SIZE as u64;
        let mut pages = BTreeMap::new();
        let consumed = std::cell::Cell::new(0);
        let mut streamed_parent = false;
        let root = build(
            4096,
            payload_start,
            4096,
            capacity,
            2,
            (0..count).map(|chunk| {
                consumed.set(chunk + 1);
                Ok(record(chunk))
            }),
            |offset, page| {
                streamed_parent |= page[16] != 0 && consumed.get() < count;
                assert!(pages.insert(offset, *page).is_none());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(pages[&root][16], 2);
        assert!(streamed_parent);
        assert_eq!(pages.len() as u64, pages_for_records(u64::from(count)));
        let read = |offset, dest: &mut Page| {
            *dest = pages[&offset];
            Ok(())
        };
        let mut seen = 0;
        walk(root, 4096, capacity, 2, read, |key, extent| {
            assert_eq!((key, extent), record(seen));
            seen += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, count);
        let (key, expected) = record(count - 1);
        assert_eq!(
            lookup(root, 4096, capacity, 2, key, read).unwrap(),
            Some(expected)
        );
        assert_eq!(
            lookup(root, 4096, capacity, 2, (key.0, count), read).unwrap(),
            None
        );
        let error = build(
            4096,
            8192,
            4096,
            capacity,
            2,
            (0..100).map(|chunk| Ok(record(chunk))),
            |_, _| Ok(()),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert!(build(
            4096,
            8192,
            4096,
            capacity,
            2,
            [Ok(record(1)), Ok(record(0))],
            |_, _| panic!("invalid leaf must not be written"),
        )
        .is_err());
    }

    fn page(offset: u64, level: u8, rows: &[(Key, u64)]) -> [u8; PAGE_SIZE] {
        let mut page = [0; PAGE_SIZE];
        page[..8].copy_from_slice(MAGIC);
        page[8..16].copy_from_slice(&offset.to_le_bytes());
        page[16] = level;
        page[20..24].copy_from_slice(&(rows.len() as u32).to_le_bytes());
        let width = if level == 0 { LEAF_ROW } else { BRANCH_ROW };
        for (row, &((inode, chunk), address)) in page[HEADER..].chunks_mut(width).zip(rows) {
            row[..8].copy_from_slice(&inode.to_le_bytes());
            row[8..12].copy_from_slice(&chunk.to_le_bytes());
            if level == 0 {
                row[12..20].copy_from_slice(&address.to_le_bytes());
                for start in [28, 32, 36] {
                    row[start..start + 4].copy_from_slice(&1u32.to_le_bytes());
                }
            } else {
                row[16..24].copy_from_slice(&address.to_le_bytes());
            }
        }
        let sum = crc32(&page[..CRC_OFFSET]);
        page[CRC_OFFSET..].copy_from_slice(&sum.to_le_bytes());
        page
    }

    #[test]
    fn insertion_splits_a_full_leaf_and_parent() {
        let block = PAGE_SIZE as u64;
        let root = block;
        let leaf = 2 * block;
        let payload = 200 * block;
        let capacity = 400 * block;
        let children: Vec<_> = (0..BRANCH_FANOUT)
            .map(|slot| ((1, (slot * 100) as u32), leaf + slot as u64 * block))
            .collect();
        let rows: Vec<_> = (0..(CRC_OFFSET - HEADER) / LEAF_ROW)
            .map(|chunk| ((1, chunk as u32), payload + chunk as u64 * block))
            .collect();
        let mut disk = BTreeMap::from([
            (root, page(root, 1, &children)),
            (leaf, page(leaf, 0, &rows)),
        ]);
        for (slot, &(key, address)) in children.iter().enumerate().skip(1) {
            disk.insert(
                address,
                page(address, 0, &[(key, (slot as u64 + 300) * block)]),
            );
        }
        // Only the selected path is rewritten. Use a capacity covering the
        // unchanged leaves and every extent when validating either root.
        let capacity = capacity + 100 * block;
        let geometry = Geometry::new(block, capacity, 0).unwrap();
        let target = (1, 90);
        let read = |offset, dest: &mut Page| -> io::Result<()> {
            *dest = disk[&offset];
            Ok(())
        };
        let mut scratch = [0; PAGE_SIZE];
        let mut sibling = [0; PAGE_SIZE];
        let mut ancestors = [[0; PAGE_SIZE]; 1];
        let path = crate::extent_wire::update_path(
            root,
            geometry,
            target,
            true,
            &mut scratch,
            &mut ancestors,
            read,
        )
        .unwrap();
        assert_eq!(path.required(), 5);
        let metadata = [490, 492, 494, 496, 498].map(|index| index * block);
        let replacement = Extent {
            offset: 489 * block,
            generation: 1,
            stored: 1,
            logical: 1,
            visible: 1,
            codec: 0,
            crc: 0,
        };
        let mut output = BTreeMap::new();
        let new = path
            .replace(
                replacement,
                crate::extent_wire::EditGeneration::Successor,
                &metadata,
                &mut sibling,
                |_, _| -> io::Result<()> { panic!("prepared split reread its cached parent") },
                |offset, bytes| {
                    output.insert(offset, *bytes);
                    Ok(())
                },
                |_| {},
            )
            .unwrap();
        assert_eq!(new, metadata[4]);
        assert_eq!(output[&new][16], 2);
        assert_eq!(
            lookup(root, block, capacity, 0, target, read).unwrap(),
            None
        );
        disk.extend(output);
        let read = |offset, dest: &mut Page| -> io::Result<()> {
            *dest = disk[&offset];
            Ok(())
        };
        assert_eq!(
            lookup(new, block, capacity, 1, target, read).unwrap(),
            Some(replacement)
        );
        verify_retained_allocations((root, 0), (new, 1), block, capacity, read).unwrap();
    }

    #[test]
    fn successive_private_extent_edits_share_one_successor_generation() {
        use crate::extent_wire::EditGeneration::{Staged, Successor};

        let block = PAGE_SIZE as u64;
        let capacity = 16 * block;
        let old_root = 2 * block;
        let first_key = (1, 0);
        let second_key = (1, 1);
        let mut disk = BTreeMap::from([(old_root, page(old_root, 0, &[(first_key, 3 * block)]))]);

        let mut edit = |root, sequence, key, generation, payload, metadata, mode| {
            let mut scratch = [0; PAGE_SIZE];
            let mut sibling = [0; PAGE_SIZE];
            let mut output = BTreeMap::new();
            let read = |offset, dest: &mut Page| -> io::Result<()> {
                *dest = disk[&offset];
                Ok(())
            };
            let path = crate::extent_wire::update_path(
                root, Geometry::new(block, capacity, sequence)?, key, true,
                &mut scratch, &mut [], read,
            )?;
            let extent = Extent {
                offset: payload,
                generation,
                stored: 1,
                logical: 1,
                visible: 1,
                codec: 0,
                crc: 0,
            };
            let result = path.replace(
                extent, mode, &[metadata], &mut sibling, read,
                |offset, bytes| {
                    output.insert(offset, *bytes);
                    Ok::<_, io::Error>(())
                },
                |_| {},
            );
            if result.is_err() {
                assert!(output.is_empty());
            }
            let root = result?;
            disk.extend(output);
            Ok::<_, io::Error>(root)
        };

        assert!(edit(old_root, 0, first_key, 1, old_root, 5 * block, Successor).is_err());
        assert!(edit(old_root, 0, first_key, 1, 3 * block, 5 * block, Successor).is_err());
        assert!(edit(old_root, 0, first_key, 1, 4 * block, 3 * block, Successor).is_err());
        let private = edit(old_root, 0, first_key, 1, 4 * block, 5 * block, Successor).unwrap();
        assert!(edit(private, 1, second_key, 1, 6 * block, 7 * block, Successor).is_err());
        let final_root = edit(private, 1, second_key, 1, 6 * block, 7 * block, Staged).unwrap();

        let read = |offset, dest: &mut Page| -> io::Result<()> {
            *dest = disk[&offset];
            Ok(())
        };
        for (root, sequence, key, expected) in [
            (old_root, 0, first_key, Some((3 * block, 0))),
            (old_root, 0, second_key, None),
            (private, 1, first_key, Some((4 * block, 1))),
            (private, 1, second_key, None),
            (final_root, 1, first_key, Some((4 * block, 1))),
            (final_root, 1, second_key, Some((6 * block, 1))),
        ] {
            assert_eq!(
                lookup(root, block, capacity, sequence, key, read)
                    .unwrap()
                    .map(|extent| (extent.offset, extent.generation)),
                expected,
            );
        }
        verify_retained_allocations((old_root, 0), (final_root, 1), block, capacity, read).unwrap();
    }

    #[test]
    fn looks_up_only_the_selected_leaf_and_handles_holes() {
        let root = page(4096, 1, &[((5, 0), 8192), ((5, 10), 12288)]);
        let leaf = page(12288, 0, &[((5, 10), 16384), ((5, 12), 20480)]);
        for (chunk, expected) in [(10, Some(16384)), (11, None)] {
            let mut visited = Vec::new();
            let found = lookup(4096, 4096, 24576, 1, (5, chunk), |offset, dest| {
                visited.push(offset);
                *dest = if offset == 4096 { root } else { leaf };
                Ok(())
            })
            .unwrap();
            assert_eq!(found.map(|extent| extent.offset), expected);
            assert_eq!(visited, [4096, 12288]);
        }
    }

    #[test]
    fn rejects_bad_checksum_child_bounds_and_non_descending_levels() {
        let root = page(4096, 1, &[((5, 0), 8192), ((5, 10), 12288)]);
        let mut damaged = page(8192, 0, &[((5, 0), 16384)]);
        damaged[HEADER] ^= 1;
        for leaf in [
            damaged,
            page(8192, 0, &[((5, 1), 16384)]),
            page(8192, 0, &[((5, 0), 16384), ((5, 10), 20480)]),
            page(8192, 1, &[((5, 0), 8192)]),
            page(8192, 0, &[((5, 0), 24576)]),
            page(8192, 0, &[((5, 0), 16384), ((5, 1), 24576)]),
        ] {
            assert_eq!(
                lookup(4096, 4096, 24576, 1, (5, 0), |offset, dest| {
                    *dest = if offset == 4096 { root } else { leaf };
                    Ok(())
                })
                .unwrap_err()
                .kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn claim_count_includes_branches_leaves_and_payloads() {
        let root = page(4096, 1, &[((5, 0), 8192), ((5, 10), 12288)]);
        let left = page(8192, 0, &[((5, 0), 16384)]);
        let right = page(12288, 0, &[((5, 10), 20480)]);
        let geometry = Geometry::new(4096, 28672, 1).unwrap();
        let mut scratch = [[0; PAGE_SIZE]; 2];
        let read = |offset, dest: &mut Page| -> io::Result<()> {
            *dest = match offset {
                4096 => root,
                8192 => left,
                12288 => right,
                _ => panic!("unexpected node address"),
            };
            Ok(())
        };
        assert_eq!(crate::extent_wire::count_claims(4096, geometry, &mut scratch, read, 1, 6).unwrap(), 6);
        assert!(crate::extent_wire::count_claims(4096, geometry, &mut scratch, read, 1, 5).is_err());
        assert!(crate::extent_wire::count_claims(0, geometry, &mut scratch, read, 1, 0).is_err());
    }

    #[test]
    fn walk_checks_both_children_and_rejects_shared_nodes() {
        let root = page(4096, 1, &[((5, 0), 8192), ((5, 10), 12288)]);
        let left = page(8192, 0, &[((5, 0), 16384)]);
        let right = page(12288, 0, &[((5, 10), 20480)]);
        let mut visited = Vec::new();
        walk(
            4096,
            4096,
            24576,
            1,
            |offset, dest| {
                *dest = match offset {
                    4096 => root,
                    8192 => left,
                    12288 => right,
                    _ => panic!("unexpected node address"),
                };
                Ok(())
            },
            |key, extent| {
                visited.push((key, extent.offset));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(visited, [((5, 0), 16384), ((5, 10), 20480)]);

        let aliased = page(4096, 1, &[((5, 0), 8192), ((5, 10), 8192)]);
        let error = walk(
            4096,
            4096,
            24576,
            1,
            |offset, dest| {
                *dest = if offset == 4096 { aliased } else { left };
                Ok(())
            },
            |_, _| Ok(()),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "repeated extent node address");

        let mut reads = Vec::new();
        let error = verify_allocations(4096, 4096, 24576, 1, |offset, dest| {
            reads.push(offset);
            *dest = if offset == 4096 { aliased } else { left };
            Ok(())
        })
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "overlapping extent tree allocations: checkpoint sequence 1, extent metadata, bytes 8192..12288 conflicts with checkpoint sequence 1, extent metadata, bytes 8192..12288"
        );
        assert_eq!(reads, [4096, 8192]);
    }

    #[test]
    fn allocation_checker_rejects_payload_aliases_and_metadata_overlap() {
        let root = page(4096, 1, &[((5, 0), 8192), ((5, 1), 12288)]);
        let verify = |left_payload, right_payload| {
            let left = page(8192, 0, &[((5, 0), left_payload)]);
            let right = page(12288, 0, &[((5, 1), right_payload)]);
            verify_allocations(4096, 4096, 24576, 1, |offset, dest| {
                *dest = match offset {
                    4096 => root,
                    8192 => left,
                    12288 => right,
                    _ => panic!("unexpected node address"),
                };
                Ok(())
            })
        };
        assert_eq!(verify(16384, 20480).unwrap(), (3, 2));
        for (left, right) in [(16384, 16384), (4096, 20480), (12288, 20480)] {
            assert!(verify(left, right)
                .unwrap_err()
                .to_string()
                .starts_with("overlapping extent tree allocations:"));
        }
    }

    #[test]
    fn retained_roots_share_only_matching_allocations() {
        let older = page(4096, 0, &[((5, 0), 12288)]);
        let read = |newer| {
            move |offset, dest: &mut Page| -> io::Result<()> {
                *dest = if offset == 4096 { older } else { newer };
                Ok(())
            }
        };
        assert_eq!(
            verify_retained_allocations((4096, 1), (4096, 2), 4096, 20480, read(older)).unwrap(),
            (1, 1)
        );
        let matching = page(8192, 0, &[((5, 0), 12288)]);
        assert_eq!(
            verify_retained_allocations((4096, 1), (8192, 2), 4096, 20480, read(matching)).unwrap(),
            (2, 1)
        );
        for newer in [
            page(8192, 0, &[((5, 1), 12288)]),
            page(8192, 0, &[((5, 0), 4096)]),
        ] {
            let error = verify_retained_allocations((4096, 1), (8192, 2), 4096, 20480, read(newer))
                .unwrap_err()
                .to_string();
            assert!(error.contains("checkpoint sequence 2, inode 5, chunk"));
            assert!(error.contains("conflicts with checkpoint sequence 1,"));
        }
    }

    #[test]
    fn copy_ranges_join_metadata_but_skip_padding_and_free_space() {
        let root = page(4096, 0, &[((5, 0), 12288), ((5, 1), 20480)]);
        let mut usage = verify_root_allocations(
            &[(4096, 7, 24576)],
            4096,
            false,
            false,
            |_, dest| {
                *dest = root;
                Ok(())
            },
            |_, _, _| Ok(()),
            |_| Ok(()),
        )
        .unwrap();
        usage.claim_namespace_page(8192).unwrap();
        assert_eq!(
            usage.copy_ranges().collect::<Vec<_>>(),
            [4096..12289, 20480..20481]
        );
    }

    #[test]
    fn indexed_record_validation_preserves_payload_device_error_context() {
        let root = page(4096, 0, &[((5, 0), 12288)]);
        let error = verify_root_allocations(
            &[(4096, 7, 16384)],
            4096,
            false,
            true,
            |_, dest| {
                *dest = root;
                Ok(())
            },
            |_, _, _| Err(io::Error::from_raw_os_error(libc::EIO)),
            |_| Ok(()),
        )
        .err()
        .expect("record verifier failed");

        assert!(error.to_string().starts_with(
            "checkpoint sequence 7, inode 5, chunk 0, byte offset 12288: "
        ));
        assert!(crate::indexed_check::recoverable(&error));
    }

    #[test]
    fn verifies_shared_payload_once_in_physical_order() {
        let older = page(4096, 0, &[((5, 0), 20480), ((5, 1), 12288)]);
        let newer = page(8192, 0, &[((5, 0), 20480), ((5, 2), 16384)]);
        let usage = verify_root_allocations(
            &[(4096, 7, 24576), (8192, 8, 24576)],
            4096,
            false,
            false,
            |offset, dest| {
                *dest = match offset {
                    4096 => older,
                    8192 => newer,
                    _ => panic!("unexpected node address"),
                };
                Ok(())
            },
            |_, _, _| Ok(()),
            |_| Ok(()),
        )
        .unwrap();

        let mut verified = Vec::new();
        let error = usage
            .verify_payloads([7, 8], |_, _| Ok(()), |extent, _| {
                verified.push(extent.offset);
                if extent.offset == 20480 {
                    return Err(invalid("bad payload"));
                }
                Ok(())
            })
            .unwrap_err();
        assert_eq!(verified, [12288, 16384, 20480]);
        assert_eq!(
            error.to_string(),
            "checkpoint sequence 7, inode 5, chunk 0, byte offset 20480: bad payload"
        );

        let error = usage
            .verify_payloads([7, 8], |_, _| Ok(()), |extent, _| {
                if extent.offset == 16384 {
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                }
                Ok(())
            })
            .unwrap_err();
        assert!(error.to_string().starts_with(
            "checkpoint sequence 8, inode 5, chunk 2, byte offset 16384: "
        ));
        assert!(crate::indexed_check::recoverable(&error));
        let cause = error.get_ref().unwrap().downcast_ref::<IndexedReadIo>().unwrap();
        assert_eq!(cause.source.raw_os_error(), Some(libc::EIO));
    }

    #[test]
    fn indexed_payload_verification_batches_complete_ranges_and_localizes_read_errors() {
        let block = PAGE_SIZE as u64;
        let mut usage = AllocationUsage::default();
        for (chunk, offset) in [2 * block, 3 * block, 5 * block].into_iter().enumerate() {
            usage.occupied.insert(offset, Allocation {
                end: offset + block,
                first_root: 0,
                last_root: 0,
                payload: Some(((3, chunk as u32), Extent {
                    offset,
                    generation: 1,
                    stored: block as u32,
                    logical: block as u32,
                    visible: block as u32,
                    codec: 0,
                    crc: 0,
                })),
            });
        }
        let mut reads = Vec::new();
        usage.verify_payloads([7, 7], |offset, bytes| {
            reads.push((offset, bytes.len()));
            for (index, page) in bytes.chunks_mut(PAGE_SIZE).enumerate() {
                page.fill((offset / block) as u8 + index as u8);
            }
            Ok(())
        }, |extent, bytes| {
            assert_eq!(bytes.len(), PAGE_SIZE);
            assert!(bytes.iter().all(|&value| u64::from(value) == extent.offset / block));
            Ok(())
        }).unwrap();
        assert_eq!(reads, [(2 * block, 2 * PAGE_SIZE), (5 * block, PAGE_SIZE)]);

        reads.clear();
        let error = usage.verify_payloads([7, 7], |offset, bytes| {
            reads.push((offset, bytes.len()));
            if offset == 3 * block || bytes.len() > PAGE_SIZE {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            Ok(())
        }, |_, _| Ok(())).unwrap_err();
        assert_eq!(reads, [(2 * block, 2 * PAGE_SIZE), (2 * block, PAGE_SIZE), (3 * block, PAGE_SIZE)]);
        assert!(error.to_string().contains("checkpoint sequence 7, inode 3, chunk 1, byte offset 12288"));
        assert!(crate::indexed_check::recoverable(&error));
    }

    #[test]
    fn packed_verification_batches_padding_and_preserves_payload_boundaries() {
        let sector = crate::extent_wire::PACKED_ALIGNMENT;
        let start = 2 * PAGE_SIZE as u64;
        let mut usage = AllocationUsage::default();
        for (chunk, offset) in [start, start + sector, start + 3 * sector].into_iter().enumerate() {
            usage.occupied.insert(offset, Allocation {
                end: offset + sector,
                first_root: 0,
                last_root: 0,
                payload: Some(((3, chunk as u32), Extent {
                    offset,
                    generation: 1,
                    stored: 12,
                    logical: 12,
                    visible: 12,
                    codec: crate::extent_wire::PACKED_CODEC,
                    crc: 0,
                })),
            });
        }
        let mut reads = Vec::new();
        usage.verify_payloads([7, 7], |offset, bytes| {
            reads.push((offset, bytes.len()));
            for (index, byte) in bytes.iter_mut().enumerate() {
                *byte = ((offset - start + index as u64) / sector) as u8;
            }
            Ok(())
        }, |extent, bytes| {
            assert_eq!(bytes, [((extent.offset - start) / sector) as u8; 12]);
            Ok(())
        }).unwrap();
        assert_eq!(reads, [(start, sector as usize + 12), (start + 3 * sector, 12)]);
    }

    #[test]
    fn indexed_prune_drops_middle_subtree_without_losing_neighbors() {
        use std::cell::RefCell;
        let disk = RefCell::new(BTreeMap::from([
            (
                4096,
                page(4096, 1, &[((2, 0), 8192), ((3, 0), 12288), ((4, 0), 16384)]),
            ),
            (8192, page(8192, 0, &[((2, 0), 20480)])),
            (12288, page(12288, 0, &[((3, 0), 24576)])),
            (16384, page(16384, 0, &[((4, 0), 28672)])),
        ]));
        let read = |offset, out: &mut Page| -> io::Result<()> {
            *out = disk.borrow()[&offset];
            Ok(())
        };
        let new = crate::extent_wire::prune_inode(
            4096,
            Geometry::new(4096, 65536, 0).unwrap(),
            3,
            0,
            &mut [[0; PAGE_SIZE]; 2],
            read,
            |page| {
                crate::extent_wire::write_relocated_page(page, 32768, &mut |offset, page| {
                    assert!(disk.borrow_mut().insert(offset, *page).is_none());
                    Ok::<_, io::Error>(())
                })?;
                Ok(32768)
            },
        )
        .unwrap();
        assert_eq!(new.allocation_delta, None);
        let mut keys = Vec::new();
        walk(new.root, 4096, 65536, 0, read, |key, _| {
            keys.push(key);
            Ok(())
        })
        .unwrap();
        assert_eq!(keys, [(2, 0), (4, 0)]);
        assert_eq!(disk.borrow().len(), 5);
        let leaf_cut = crate::extent_wire::prune_inode(
            12288,
            Geometry::new(4096, 65536, 0).unwrap(),
            3,
            0,
            &mut [[0; PAGE_SIZE]],
            read,
            |_| panic!("dropping the only leaf must not write a new page"),
        ).unwrap();
        assert_eq!(leaf_cut.root, 0);
        assert_eq!(leaf_cut.allocation_delta, Some(-(PAGE_SIZE as i64)));
    }
}
