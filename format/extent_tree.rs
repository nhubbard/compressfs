// SPDX-License-Identifier: GPL-2.0-only

//! Shared parser and bounded lookup for paged extent nodes.

use crate::format::{crc32, CHUNK, MAX_STORED};

pub const PAGE_SIZE: usize = 4096;
pub(crate) const HEADER: usize = 64;
pub(crate) const CRC_OFFSET: usize = PAGE_SIZE - 4;
pub(crate) const MAGIC: &[u8; 8] = b"CFSEXT01";
pub(crate) const LEAF_ROW: usize = 48;
pub(crate) const BRANCH_ROW: usize = 24;
pub(crate) const MAX_LEVEL: u8 = 8;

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

#[derive(Debug)]
pub(crate) struct Invalid(pub(crate) &'static str);

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

pub(crate) fn key(row: &[u8]) -> Key {
    (u64_at(row, 0), u32_at(row, 8))
}

pub(crate) fn extent(
    row: &[u8],
    start: u64,
    capacity: u64,
    sequence: u64,
) -> Result<Extent, Invalid> {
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
        return Err(Invalid("invalid paged extent"));
    }
    Ok(value)
}

pub(crate) fn valid_offset(offset: u64, length: u64, start: u64, capacity: u64) -> bool {
    offset >= start
        && offset.is_multiple_of(PAGE_SIZE as u64)
        && offset
            .checked_add(length)
            .is_some_and(|end| end <= capacity)
}

#[derive(Clone, Copy)]
pub(crate) struct Geometry {
    pub(crate) start: u64,
    pub(crate) capacity: u64,
    pub(crate) sequence: u64,
}

impl Geometry {
    pub(crate) fn new(start: u64, capacity: u64, sequence: u64) -> Result<Self, Invalid> {
        if start < PAGE_SIZE as u64 || start > capacity || !start.is_multiple_of(PAGE_SIZE as u64) {
            return Err(Invalid("invalid extent tree geometry"));
        }
        Ok(Self {
            start,
            capacity,
            sequence,
        })
    }

    pub(crate) fn contains_page(self, offset: u64) -> bool {
        valid_offset(offset, PAGE_SIZE as u64, self.start, self.capacity)
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct NodeRef {
    pub(crate) offset: u64,
    pub(crate) lower: Option<Key>,
    pub(crate) upper: Option<Key>,
    pub(crate) level: Option<u8>,
}

pub(crate) struct Node<'a> {
    pub(crate) level: u8,
    rows: &'a [u8],
    width: usize,
}

impl<'a> Node<'a> {
    fn parse(
        page: &'a [u8; PAGE_SIZE],
        reference: NodeRef,
        geometry: Geometry,
    ) -> Result<Self, Invalid> {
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
            return Err(Invalid("invalid extent node header"));
        }
        let end = HEADER + count * width;
        if page[end..CRC_OFFSET].iter().any(|&byte| byte != 0) {
            return Err(Invalid("invalid extent node padding"));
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
                return Err(Invalid("invalid extent node key order or range"));
            }
            previous = Some(current);
            if level == 0 {
                extent(row, geometry.start, geometry.capacity, geometry.sequence)?;
            } else if row[12..16] != [0; 4] || !geometry.contains_page(u64_at(row, 16)) {
                return Err(Invalid("invalid extent child pointer"));
            }
        }
        Ok(node)
    }

    pub(crate) fn rows(&self) -> impl Iterator<Item = &'a [u8]> + Clone {
        self.rows.chunks_exact(self.width)
    }

    pub(crate) fn children(&self, upper: Option<Key>) -> impl Iterator<Item = NodeRef> + '_ {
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

pub(crate) type Page = [u8; PAGE_SIZE];

pub(crate) fn read_node<'a, E: From<Invalid>>(
    page: &'a mut Page,
    reference: NodeRef,
    geometry: Geometry,
    read: &mut impl FnMut(u64, &mut Page) -> Result<(), E>,
) -> Result<Node<'a>, E> {
    if !geometry.contains_page(reference.offset) {
        return Err(Invalid("extent node outside volume").into());
    }
    read(reference.offset, page)?;
    Ok(Node::parse(page, reference, geometry)?)
}

/// Look up a chunk from a checkpoint's extent root using one page of scratch.
/// A zero root denotes an empty tree.
pub(crate) fn lookup<E: From<Invalid>>(
    root: u64,
    start: u64,
    capacity: u64,
    sequence: u64,
    target: Key,
    page: &mut Page,
    mut read: impl FnMut(u64, &mut Page) -> Result<(), E>,
) -> Result<Option<Extent>, E> {
    let geometry = Geometry::new(start, capacity, sequence)?;
    let mut reference = NodeRef {
        offset: root,
        ..NodeRef::default()
    };
    while reference.offset != 0 {
        let node = read_node(page, reference, geometry, &mut read)?;
        if node.level == 0 {
            return Ok(node
                .rows()
                .find(|row| key(row) == target)
                .map(|row| extent(row, start, capacity, sequence))
                .transpose()?);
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

/// Find the next mapped or unmapped byte, skipping absent logical chunks.
#[allow(dead_code, reason = "kernel sparse seek")]
pub(crate) fn seek<E: From<Invalid>>(
    root: u64,
    geometry: Geometry,
    inode: u64,
    size: u64,
    mut offset: u64,
    data: bool,
    page: &mut Page,
    mut read: impl FnMut(u64, &mut Page) -> Result<(), E>,
) -> Result<Option<u64>, E> {
    if offset >= size {
        return Ok(None);
    }
    if root == 0 {
        return Ok((!data).then_some(offset));
    }
    let mut target = (inode, (offset / CHUNK as u64) as u32);
    loop {
        let mut reference = NodeRef {
            offset: root,
            ..NodeRef::default()
        };
        let leaf = loop {
            let node = read_node(page, reference, geometry, &mut read)?;
            if node.level == 0 {
                break node;
            }
            let mut children = node.children(reference.upper);
            let Some(first) = children.next() else {
                return Err(Invalid("missing extent child").into());
            };
            reference = children
                .take_while(|child| child.lower <= Some(target))
                .last()
                .unwrap_or(first);
        };
        for row in leaf.rows().filter(|row| key(row) >= target) {
            let key = key(row);
            if key.0 != inode {
                return Ok((!data).then_some(offset));
            }
            let value = extent(row, geometry.start, geometry.capacity, geometry.sequence)?;
            let base = u64::from(key.1) * CHUNK as u64;
            let end = base + u64::from(value.visible);
            if end > size {
                return Err(Invalid("paged extent lies outside its inode").into());
            }
            if data {
                if offset < end {
                    return Ok(Some(offset.max(base)));
                }
            } else {
                if offset < base || offset >= end {
                    return Ok(Some(offset));
                }
                offset = end;
                if value.visible < CHUNK as u32 || offset == size {
                    return Ok(Some(offset));
                }
            }
        }
        let Some(next) = reference.upper.filter(|key| key.0 == inode) else {
            return Ok((!data).then_some(offset));
        };
        target = next;
    }
}
