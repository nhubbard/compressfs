// SPDX-License-Identifier: GPL-2.0-only

//! Experimental on-disk extent index reader.

use crate::format::crc32;
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
};

use crate::extent_wire::{
    extent, key, read_node, valid_offset, Geometry, Invalid, NodeRef, Page, BRANCH_ROW, CRC_OFFSET,
    HEADER, LEAF_ROW, MAGIC, MAX_LEVEL,
};
pub use crate::extent_wire::{Extent, Key, PAGE_SIZE};

impl From<Invalid> for io::Error {
    fn from(error: Invalid) -> Self {
        invalid(error.0)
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
    mut visit: impl FnMut(Key, Extent) -> io::Result<()>,
) -> io::Result<()> {
    let mut nodes = BTreeSet::new();
    walk_items(
        root,
        Geometry::new(start, capacity, sequence)?,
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

enum Item {
    Node(u64),
    Payload(Key, Extent),
}

fn walk_items(
    root: u64,
    geometry: Geometry,
    mut read: impl FnMut(u64, &mut Page) -> io::Result<()>,
    mut visit: impl FnMut(Item) -> io::Result<()>,
) -> io::Result<()> {
    fn descend(
        reference: NodeRef,
        geometry: Geometry,
        read: &mut impl FnMut(u64, &mut Page) -> io::Result<()>,
        visit: &mut impl FnMut(Item) -> io::Result<()>,
    ) -> io::Result<()> {
        if !geometry.contains_page(reference.offset) {
            return Err(invalid("extent node outside volume"));
        }
        visit(Item::Node(reference.offset))?;
        let mut page = [0; PAGE_SIZE];
        let node = read_node(&mut page, reference, geometry, read)?;
        if node.level == 0 {
            for row in node.rows() {
                visit(Item::Payload(
                    key(row),
                    extent(row, geometry.start, geometry.capacity, geometry.sequence)?,
                ))?;
            }
        } else {
            for child in node.children(reference.upper) {
                descend(child, geometry, read, visit)?;
            }
        }
        Ok(())
    }

    if root != 0 {
        descend(
            NodeRef {
                offset: root,
                ..NodeRef::default()
            },
            geometry,
            &mut read,
            &mut visit,
        )?;
    }
    Ok(())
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
        read,
        |_, _, _| Ok(()),
        |_| Ok(()),
    )
    .map(|usage| (usage.nodes, usage.payloads))
}

struct Allocation {
    end: u64,
    root_index: usize,
    payload: Option<(Key, Extent)>,
}

#[derive(Default)]
pub(crate) struct AllocationUsage {
    pub nodes: u64,
    pub payloads: u64,
    pub payload_bytes: u64,
    pub nodes_per_root: [u64; 2],
    occupied: BTreeMap<u64, Allocation>,
}

impl AllocationUsage {
    pub(crate) fn reserve(&mut self, start: u64, capacity: u64, length: u64) -> io::Result<u64> {
        let mut cursor = start;
        for (&offset, allocation) in &self.occupied {
            if offset - cursor >= length {
                break;
            }
            cursor = allocation.end;
        }
        if capacity - cursor < length {
            return Err(io::ErrorKind::StorageFull.into());
        }
        self.occupied.insert(
            cursor,
            Allocation {
                end: cursor + length,
                root_index: usize::MAX,
                payload: None,
            },
        );
        Ok(cursor)
    }
}

pub(crate) fn replacement_path_pages(
    checkpoint: &crate::paged_checkpoint::Checkpoint,
    mut read: impl FnMut(u64, &mut Page) -> io::Result<()>,
) -> io::Result<u64> {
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
    Ok(u64::from(root.level) + 1)
}

pub(crate) fn verify_root_allocations(
    roots: &[(u64, u64, u64)],
    start: u64,
    mut read: impl FnMut(u64, &mut Page) -> io::Result<()>,
    mut verify_record: impl FnMut(usize, Key, Extent) -> io::Result<()>,
    mut verify_payload: impl FnMut(Extent) -> io::Result<()>,
) -> io::Result<AllocationUsage> {
    let mut occupied: BTreeMap<u64, Allocation> = BTreeMap::new();
    let mut usage = AllocationUsage::default();
    for (root_index, &(root, sequence, capacity)) in roots.iter().enumerate() {
        walk_items(
            root,
            Geometry::new(start, capacity, sequence)?,
            &mut read,
            |item| {
                let (offset, length, payload) = match item {
                    Item::Node(offset) => {
                        usage.nodes_per_root[root_index] += 1;
                        (offset, PAGE_SIZE as u64, None)
                    }
                    Item::Payload(key, extent) => {
                        verify_record(root_index, key, extent)?;
                        (
                            extent.offset,
                            u64::from(extent.stored).next_multiple_of(PAGE_SIZE as u64),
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
                            && previous.root_index != root_index
                            && previous.payload == payload
                        {
                            previous.root_index = root_index;
                            return Ok(());
                        }
                        return Err(invalid("overlapping extent tree allocations"));
                    }
                }
                if let Some((_, extent)) = payload {
                    verify_payload(extent)?;
                    usage.payloads += 1;
                    usage.payload_bytes += length;
                } else {
                    usage.nodes += 1;
                }
                occupied.insert(
                    offset,
                    Allocation {
                        end,
                        root_index,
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
    mut write: impl FnMut(u64, &Page) -> io::Result<()>,
) -> io::Result<u64> {
    let geometry = Geometry::new(data_start, capacity, sequence)?;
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
            extent(row, data_start, capacity, sequence)?;
            let end = value.offset + u64::from(value.stored).next_multiple_of(PAGE_SIZE as u64);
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
    mut write: impl FnMut(u64, &Page) -> io::Result<()>,
) -> io::Result<u64> {
    use crate::paged_checkpoint::DATA_START;

    checkpoint.validate(checkpoint.capacity)?;
    let geometry = Geometry::new(DATA_START, checkpoint.capacity, checkpoint.sequence)?;
    if metadata.len() > usize::from(MAX_LEVEL) + 1 {
        return Err(invalid("too many replacement metadata pages"));
    }
    let sequence = checkpoint
        .sequence
        .checked_add(1)
        .ok_or_else(|| invalid("paged checkpoint sequence exhausted"))?;
    if replacement.generation != sequence {
        return Err(invalid(
            "replacement extent generation does not match next checkpoint",
        ));
    }
    checkpoint.validate_extent(target, replacement)?;
    let mut row = [0; LEAF_ROW];
    put_extent(&mut row, target, replacement);
    extent(&row, DATA_START, checkpoint.capacity, sequence)?;
    let payload_end = replacement.offset + crate::disk_v2::blocks(u64::from(replacement.stored));
    for (index, &address) in metadata.iter().enumerate() {
        if !geometry.contains_page(address) || metadata[..index].contains(&address) {
            return Err(invalid("invalid replacement metadata reservation"));
        }
        if (replacement.offset..payload_end).contains(&address) {
            return Err(invalid("replacement payload overlaps metadata reservation"));
        }
    }
    if checkpoint.extent_root == 0 {
        return Err(io::ErrorKind::NotFound.into());
    }

    // Keep only node references and row offsets on descent. Each page is
    // reread on unwind, so path construction needs just one page of scratch.
    let mut path = Vec::new();
    let mut page = [0; PAGE_SIZE];
    let mut reference = NodeRef {
        offset: checkpoint.extent_root,
        ..NodeRef::default()
    };
    loop {
        if metadata.contains(&reference.offset) {
            return Err(invalid("replacement reservation overlaps the old path"));
        }
        let node = read_node(&mut page, reference, geometry, &mut read)?;
        if node.level == 0 {
            let slot = node
                .rows()
                .position(|row| key(row) == target)
                .ok_or(io::ErrorKind::NotFound)?;
            let start = HEADER + slot * LEAF_ROW;
            page[start..start + LEAF_ROW].copy_from_slice(&row);
            break;
        }
        let (slot, child) = node
            .children(reference.upper)
            .enumerate()
            .take_while(|(_, child)| child.lower <= Some(target))
            .last()
            .ok_or(io::ErrorKind::NotFound)?;
        path.push((reference, slot));
        reference = child;
    }
    if path.len() + 1 > metadata.len() {
        return Err(io::ErrorKind::StorageFull.into());
    }

    let mut address = metadata[0];
    write_relocated_page(&mut page, address, &mut write)?;
    for ((parent, slot), &next) in path.into_iter().rev().zip(&metadata[1..]) {
        let node = read_node(&mut page, parent, geometry, &mut read)?;
        if !node
            .children(parent.upper)
            .nth(slot)
            .is_some_and(|child| child.offset == reference.offset)
        {
            return Err(invalid("extent parent changed during replacement"));
        }
        put64(&mut page, HEADER + slot * BRANCH_ROW + 16, address);
        address = next;
        write_relocated_page(&mut page, address, &mut write)?;
        reference = parent;
    }
    Ok(address)
}

fn write_relocated_page(
    page: &mut Page,
    address: u64,
    write: &mut impl FnMut(u64, &Page) -> io::Result<()>,
) -> io::Result<()> {
    put64(page, 8, address);
    let checksum = crc32(&page[..CRC_OFFSET]);
    put32(page, CRC_OFFSET, checksum);
    write(address, page)
}

fn put_extent(row: &mut [u8], key: Key, value: Extent) {
    put_key(row, key);
    put64(row, 12, value.offset);
    put64(row, 20, value.generation);
    put32(row, 28, value.stored);
    put32(row, 32, value.logical);
    put32(row, 36, value.visible);
    put32(row, 40, value.codec);
    put32(row, 44, value.crc);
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
    fn replacement_copies_only_the_leaf_and_its_ancestors() {
        let checkpoint = crate::paged_checkpoint::Checkpoint {
            uuid: [1; 16],
            capacity: 65536,
            sequence: 0,
            extent_root: 8192,
            extent_pages: None,
            inode: None,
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
    fn sparse_seek_skips_a_gap_between_leaves() {
        let root = page(4096, 1, &[((5, 0), 8192), ((5, 10), 12288)]);
        let first = page(8192, 0, &[((5, 0), 16384)]);
        let next = page(12288, 0, &[((5, 10), 20480)]);
        let next_offset = 10 * crate::format::CHUNK as u64;
        let seek = |offset, data| {
            crate::extent_wire::seek(
                4096,
                Geometry::new(4096, 24576, 1).unwrap(),
                5,
                next_offset + 1,
                offset,
                data,
                &mut [0; PAGE_SIZE],
                |offset, dest| -> io::Result<()> {
                    *dest = match offset {
                        4096 => root,
                        8192 => first,
                        12288 => next,
                        _ => panic!("unexpected node address"),
                    };
                    Ok(())
                },
            )
            .unwrap()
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
        assert_eq!(error.to_string(), "overlapping extent tree allocations");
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
            assert_eq!(
                verify(left, right).unwrap_err().to_string(),
                "overlapping extent tree allocations"
            );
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
            assert_eq!(
                verify_retained_allocations((4096, 1), (8192, 2), 4096, 20480, read(newer))
                    .unwrap_err()
                    .to_string(),
                "overlapping extent tree allocations"
            );
        }
    }
}
