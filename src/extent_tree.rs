// SPDX-License-Identifier: GPL-2.0-only

//! Experimental on-disk extent index reader.

use crate::format::{crc32, CHUNK, MAX_STORED};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
};

pub const PAGE_SIZE: usize = 4096;
const HEADER: usize = 64;
const CRC_OFFSET: usize = PAGE_SIZE - 4;
const MAGIC: &[u8; 8] = b"CFSEXT01";
const LEAF_ROW: usize = 48;
const BRANCH_ROW: usize = 24;
const MAX_LEVEL: u8 = 8;

/// Inode number and zero-based logical chunk number.
pub type Key = (u64, u32);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Extent {
    pub offset: u64,
    pub generation: u64,
    pub stored: u32,
    pub logical: u32,
    pub visible: u32,
    pub codec: u32,
    pub crc: u32,
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn key(row: &[u8]) -> Key {
    (u64_at(row, 0), u32_at(row, 8))
}

fn extent(row: &[u8], start: u64, capacity: u64, sequence: u64) -> io::Result<Extent> {
    let value = Extent {
        offset: u64_at(row, 12),
        generation: u64_at(row, 20),
        stored: u32_at(row, 28),
        logical: u32_at(row, 32),
        visible: u32_at(row, 36),
        codec: u32_at(row, 40),
        crc: u32_at(row, 44),
    };
    let length = u64::from(value.stored).next_multiple_of(PAGE_SIZE as u64);
    if value.visible == 0
        || value.visible > value.logical
        || value.logical > CHUNK as u32
        || value.generation > sequence
        || !valid_offset(value.offset, length, start, capacity)
        || match value.codec {
            0 => value.stored != value.logical,
            1 => !(1..=MAX_STORED as u32).contains(&value.stored),
            _ => true,
        }
    {
        return Err(invalid("invalid paged extent"));
    }
    Ok(value)
}

fn valid_offset(offset: u64, length: u64, start: u64, capacity: u64) -> bool {
    offset >= start
        && offset.is_multiple_of(PAGE_SIZE as u64)
        && offset
            .checked_add(length)
            .is_some_and(|end| end <= capacity)
}

#[derive(Clone, Copy)]
struct Geometry {
    start: u64,
    capacity: u64,
    sequence: u64,
}

impl Geometry {
    fn new(start: u64, capacity: u64, sequence: u64) -> io::Result<Self> {
        if start < PAGE_SIZE as u64 || start > capacity || !start.is_multiple_of(PAGE_SIZE as u64) {
            return Err(invalid("invalid extent tree geometry"));
        }
        Ok(Self {
            start,
            capacity,
            sequence,
        })
    }

    fn contains_page(self, offset: u64) -> bool {
        valid_offset(offset, PAGE_SIZE as u64, self.start, self.capacity)
    }
}

#[derive(Clone, Copy, Default)]
struct NodeRef {
    offset: u64,
    lower: Option<Key>,
    upper: Option<Key>,
    level: Option<u8>,
}

struct Node<'a> {
    level: u8,
    rows: &'a [u8],
    width: usize,
}

impl<'a> Node<'a> {
    fn parse(
        page: &'a [u8; PAGE_SIZE],
        reference: NodeRef,
        geometry: Geometry,
    ) -> io::Result<Self> {
        let level = page[16];
        let width = if level == 0 { LEAF_ROW } else { BRANCH_ROW };
        let count = u32_at(page, 20) as usize;
        if &page[..8] != MAGIC
            || u64_at(page, 8) != reference.offset
            || level > MAX_LEVEL
            || reference.level.is_some_and(|expected| level != expected)
            || !(1..=(CRC_OFFSET - HEADER) / width).contains(&count)
            || page[17..20]
                .iter()
                .chain(&page[24..HEADER])
                .any(|&byte| byte != 0)
            || crc32(&page[..CRC_OFFSET]) != u32_at(page, CRC_OFFSET)
        {
            return Err(invalid("invalid extent node header"));
        }
        let end = HEADER + count * width;
        if page[end..CRC_OFFSET].iter().any(|&byte| byte != 0) {
            return Err(invalid("invalid extent node padding"));
        }
        let node = Self {
            level,
            rows: &page[HEADER..end],
            width,
        };
        let mut previous = None;
        for row in node.rows() {
            let current = key(row);
            if current.0 == 0
                || previous.is_some_and(|old| old >= current)
                || (previous.is_none() && reference.lower.is_some_and(|first| first != current))
                || reference.upper.is_some_and(|limit| current >= limit)
            {
                return Err(invalid("invalid extent node key order or range"));
            }
            previous = Some(current);
            if level == 0 {
                extent(row, geometry.start, geometry.capacity, geometry.sequence)?;
            } else if row[12..16] != [0; 4] || !geometry.contains_page(u64_at(row, 16)) {
                return Err(invalid("invalid extent child pointer"));
            }
        }
        Ok(node)
    }

    fn rows(&self) -> impl Iterator<Item = &'a [u8]> + Clone {
        self.rows.chunks_exact(self.width)
    }

    fn children(&self, upper: Option<Key>) -> impl Iterator<Item = NodeRef> + '_ {
        self.rows()
            .zip(self.rows().skip(1).map(|row| Some(key(row))).chain([upper]))
            .map(|(row, upper)| NodeRef {
                offset: u64_at(row, 16),
                lower: Some(key(row)),
                upper,
                level: Some(self.level - 1),
            })
    }
}

type Page = [u8; PAGE_SIZE];

fn read_node<'a>(
    page: &'a mut Page,
    reference: NodeRef,
    geometry: Geometry,
    read: &mut impl FnMut(u64, &mut Page) -> io::Result<()>,
) -> io::Result<Node<'a>> {
    if !geometry.contains_page(reference.offset) {
        return Err(invalid("extent node outside volume"));
    }
    read(reference.offset, page)?;
    Node::parse(page, reference, geometry)
}

/// Look up a chunk from a checkpoint's extent root using one page of scratch.
/// A zero root denotes an empty tree.
pub fn lookup(
    root: u64,
    start: u64,
    capacity: u64,
    sequence: u64,
    target: Key,
    mut read: impl FnMut(u64, &mut Page) -> io::Result<()>,
) -> io::Result<Option<Extent>> {
    let geometry = Geometry::new(start, capacity, sequence)?;
    let mut reference = NodeRef {
        offset: root,
        ..NodeRef::default()
    };
    let mut page = [0; PAGE_SIZE];
    while reference.offset != 0 {
        let node = read_node(&mut page, reference, geometry, &mut read)?;
        if node.level == 0 {
            return node
                .rows()
                .find(|row| key(row) == target)
                .map(|row| extent(row, start, capacity, sequence))
                .transpose();
        }
        let Some(child) = node
            .children(reference.upper)
            .take_while(|child| child.lower <= Some(target))
            .last()
        else {
            return Ok(None);
        };
        reference = child;
    }
    Ok(None)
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
    walk_items(
        root,
        Geometry::new(start, capacity, sequence)?,
        read,
        |item| match item {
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
        seen: &mut BTreeSet<u64>,
        read: &mut impl FnMut(u64, &mut Page) -> io::Result<()>,
        visit: &mut impl FnMut(Item) -> io::Result<()>,
    ) -> io::Result<()> {
        if !seen.insert(reference.offset) {
            return Err(invalid("repeated extent node address"));
        }
        let mut page = [0; PAGE_SIZE];
        let node = read_node(&mut page, reference, geometry, read)?;
        visit(Item::Node(reference.offset))?;
        if node.level == 0 {
            for row in node.rows() {
                visit(Item::Payload(
                    key(row),
                    extent(row, geometry.start, geometry.capacity, geometry.sequence)?,
                ))?;
            }
        } else {
            for child in node.children(reference.upper) {
                descend(child, geometry, seen, read, visit)?;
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
            &mut BTreeSet::new(),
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
}

struct Allocation {
    end: u64,
    root_index: usize,
    payload: Option<(Key, Extent)>,
}

pub(crate) fn verify_root_allocations(
    roots: &[(u64, u64, u64)],
    start: u64,
    mut read: impl FnMut(u64, &mut Page) -> io::Result<()>,
    mut verify_record: impl FnMut(usize, Key, Extent) -> io::Result<()>,
    mut verify_payload: impl FnMut(Extent) -> io::Result<()>,
) -> io::Result<(u64, u64)> {
    let mut occupied: BTreeMap<u64, Allocation> = BTreeMap::new();
    let (mut nodes, mut payloads) = (0, 0);
    for (root_index, &(root, sequence, capacity)) in roots.iter().enumerate() {
        walk_items(
            root,
            Geometry::new(start, capacity, sequence)?,
            &mut read,
            |item| {
                let (offset, length, payload) = match item {
                    Item::Node(offset) => (offset, PAGE_SIZE as u64, None),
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
                    payloads += 1;
                } else {
                    nodes += 1;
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
    Ok((nodes, payloads))
}

pub(crate) fn pages_for_records(records: u64) -> u64 {
    let mut level = records.div_ceil(((CRC_OFFSET - HEADER) / LEAF_ROW) as u64);
    let mut pages = level;
    while level > 1 {
        level = level.div_ceil(((CRC_OFFSET - HEADER) / BRANCH_ROW) as u64);
        pages += level;
    }
    pages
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
    let mut children = Vec::new();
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
            put_key(row, key);
            put64(row, 12, value.offset);
            put64(row, 20, value.generation);
            put32(row, 28, value.stored);
            put32(row, 32, value.logical);
            put32(row, 36, value.visible);
            put32(row, 40, value.codec);
            put32(row, 44, value.crc);
            extent(row, data_start, capacity, sequence)?;
            let end = value.offset + u64::from(value.stored).next_multiple_of(PAGE_SIZE as u64);
            if value.offset < metadata_end && metadata_start < end {
                return Err(invalid("payload overlaps extent node reservation"));
            }
            count += 1;
        }
        let offset = emit(0, count, page)?;
        children.push((first.expect("nonempty leaf"), offset));
    }

    let fanout = (CRC_OFFSET - HEADER) / BRANCH_ROW;
    for level in 1..=MAX_LEVEL {
        if children.len() <= 1 {
            break;
        }
        let mut parents = Vec::new();
        for group in children.chunks(fanout) {
            let mut page = [0; PAGE_SIZE];
            for (row, &(key, offset)) in page[HEADER..].chunks_exact_mut(BRANCH_ROW).zip(group) {
                put_key(row, key);
                put64(row, 16, offset);
            }
            parents.push((group[0].0, emit(level, group.len(), page)?));
        }
        children = parents;
    }
    match children.as_slice() {
        [] => Ok(0),
        [(_, offset)] => Ok(*offset),
        _ => Err(invalid("extent tree exceeds maximum depth")),
    }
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
        let root = build(
            4096,
            payload_start,
            4096,
            capacity,
            2,
            (0..count).map(|chunk| Ok(record(chunk))),
            |offset, page| {
                assert!(pages.insert(offset, *page).is_none());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(pages[&root][16], 2);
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
