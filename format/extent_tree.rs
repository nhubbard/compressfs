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
        let count = self.rows.len() / self.width;
        (0..count).map(move |slot| {
            let row = &self.rows[slot * self.width..];
            NodeRef {
                offset: u64_at(row, 16),
                lower: Some(key(row)),
                upper: if slot + 1 < count {
                    Some(key(&row[self.width..]))
                } else {
                    upper
                },
                level: Some(self.level - 1),
            }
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

/// A physical allocation referenced by a tree.
pub(crate) enum Item {
    Node(u64),
    Payload(Key, Extent),
}

/// Visit every reference with one caller-owned page per tree level.
/// The visitor must detect conflicting or repeated allocations.
pub(crate) fn walk_items<E: From<Invalid>>(
    root: u64,
    geometry: Geometry,
    scratch: &mut [Page],
    mut read: impl FnMut(u64, &mut Page) -> Result<(), E>,
    mut visit: impl FnMut(Item) -> Result<(), E>,
) -> Result<(), E> {
    fn descend<E: From<Invalid>>(
        reference: NodeRef,
        geometry: Geometry,
        scratch: &mut [Page],
        read: &mut impl FnMut(u64, &mut Page) -> Result<(), E>,
        visit: &mut impl FnMut(Item) -> Result<(), E>,
    ) -> Result<(), E> {
        if !geometry.contains_page(reference.offset) {
            return Err(Invalid("extent node outside volume").into());
        }
        visit(Item::Node(reference.offset))?;
        let (page, remaining) = scratch
            .split_first_mut()
            .ok_or(Invalid("extent walk scratch exhausted"))?;
        let node = read_node(page, reference, geometry, read)?;
        if node.level == 0 {
            for row in node.rows() {
                visit(Item::Payload(
                    key(row),
                    extent(row, geometry.start, geometry.capacity, geometry.sequence)?,
                ))?;
            }
        } else {
            for child in node.children(reference.upper) {
                descend(child, geometry, remaining, read, visit)?;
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
            scratch,
            &mut read,
            &mut visit,
        )?;
    }
    Ok(())
}

/// A valid tree can lack the requested key or need more reserved pages.
#[allow(dead_code, reason = "used by the offline writer")]
pub(crate) enum ReplaceError {
    Missing,
    NoSpace,
}

/// Copy an extent path into reserved pages using caller-owned scratch.
/// Insertion can create a root or add a key to a leaf with a free row.
/// The caller owns allocation and checkpoint publication.
#[allow(dead_code, reason = "used by the offline writer")]
pub(crate) fn replace<E: From<Invalid> + From<ReplaceError>>(
    root: u64,
    geometry: Geometry,
    target: Key,
    replacement: Extent,
    insert: bool,
    metadata: &[u64],
    page: &mut Page,
    mut read: impl FnMut(u64, &mut Page) -> Result<(), E>,
    mut write: impl FnMut(u64, &Page) -> Result<(), E>,
) -> Result<u64, E> {
    if metadata.len() > usize::from(MAX_LEVEL) + 1 {
        return Err(Invalid("too many replacement metadata pages").into());
    }
    let sequence = geometry
        .sequence
        .checked_add(1)
        .ok_or(Invalid("paged checkpoint sequence exhausted"))?;
    if replacement.generation != sequence {
        return Err(Invalid("replacement extent generation does not match next checkpoint").into());
    }
    let mut row = [0; LEAF_ROW];
    put_extent(&mut row, target, replacement);
    extent(&row, geometry.start, geometry.capacity, sequence)?;
    let payload_end =
        replacement.offset + u64::from(replacement.stored).next_multiple_of(PAGE_SIZE as u64);
    for (index, &address) in metadata.iter().enumerate() {
        if !geometry.contains_page(address) || metadata[..index].contains(&address) {
            return Err(Invalid("invalid replacement metadata reservation").into());
        }
        if (replacement.offset..payload_end).contains(&address) {
            return Err(Invalid("replacement payload overlaps metadata reservation").into());
        }
    }
    if root == 0 {
        if !insert {
            return Err(ReplaceError::Missing.into());
        }
        let address = *metadata.first().ok_or(ReplaceError::NoSpace)?;
        page.fill(0);
        page[..8].copy_from_slice(MAGIC);
        put32(page, 20, 1);
        page[HEADER..HEADER + LEAF_ROW].copy_from_slice(&row);
        write_relocated_page(page, address, &mut write)?;
        return Ok(address);
    }

    // Keep only node references and row offsets on descent. Each page is
    // reread on unwind, so path construction needs just one page of scratch.
    let mut path = [(NodeRef::default(), 0); MAX_LEVEL as usize];
    let mut depth = 0;
    let mut reference = NodeRef {
        offset: root,
        ..NodeRef::default()
    };
    loop {
        if metadata.contains(&reference.offset) {
            return Err(Invalid("replacement reservation overlaps the old path").into());
        }
        let node = read_node(page, reference, geometry, &mut read)?;
        if node.level == 0 {
            let count = node.rows.len() / LEAF_ROW;
            let slot = node.rows().take_while(|row| key(row) < target).count();
            let found = node.rows().nth(slot).is_some_and(|row| key(row) == target);
            let start = HEADER + slot * LEAF_ROW;
            if !found {
                if !insert {
                    return Err(ReplaceError::Missing.into());
                }
                let end = HEADER + count * LEAF_ROW;
                if end + LEAF_ROW > CRC_OFFSET {
                    return Err(ReplaceError::NoSpace.into());
                }
                for index in (start..end).rev() {
                    page[index + LEAF_ROW] = page[index];
                }
                put32(page, 20, count as u32 + 1);
            }
            page[start..start + LEAF_ROW].copy_from_slice(&row);
            break;
        }
        let mut children = node.children(reference.upper).enumerate();
        let first = children.next().ok_or(Invalid("missing extent child"))?;
        if !insert && first.1.lower > Some(target) {
            return Err(ReplaceError::Missing.into());
        }
        let (slot, child) = children
            .take_while(|(_, child)| child.lower <= Some(target))
            .last()
            .unwrap_or(first);
        *path.get_mut(depth).ok_or(Invalid("extent path too deep"))? = (reference, slot);
        depth += 1;
        reference = child;
    }
    if depth + 1 > metadata.len() {
        return Err(ReplaceError::NoSpace.into());
    }

    let mut address = metadata[0];
    let mut first_key = key(&page[HEADER..]);
    write_relocated_page(page, address, &mut write)?;
    for ((parent, slot), &next) in path[..depth].iter().copied().rev().zip(&metadata[1..]) {
        let node = read_node(page, parent, geometry, &mut read)?;
        if !node
            .children(parent.upper)
            .nth(slot)
            .is_some_and(|child| child.offset == reference.offset)
        {
            return Err(Invalid("extent parent changed during replacement").into());
        }
        let row = HEADER + slot * BRANCH_ROW;
        put_key(&mut page[row..], first_key);
        put64(page, row + 16, address);
        first_key = key(&page[HEADER..]);
        address = next;
        write_relocated_page(page, address, &mut write)?;
        reference = parent;
    }
    Ok(address)
}

fn write_relocated_page<E>(
    page: &mut Page,
    address: u64,
    write: &mut impl FnMut(u64, &Page) -> Result<(), E>,
) -> Result<(), E> {
    put64(page, 8, address);
    let checksum = crc32(&page[..CRC_OFFSET]);
    put32(page, CRC_OFFSET, checksum);
    write(address, page)
}

pub(crate) fn put_extent(row: &mut [u8], key: Key, value: Extent) {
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

/// A detached reservation for a payload and its replacement metadata path.
#[allow(dead_code, reason = "used by offline overwrite")]
pub(crate) struct Reservation {
    pub(crate) payload: u64,
    pages: [u64; MAX_LEVEL as usize + 1],
    count: usize,
}

#[allow(dead_code, reason = "used by offline overwrite")]
impl Reservation {
    /// Free ranges must be ordered, disjoint, and page aligned.
    /// The plan leaves the caller's allocation map untouched.
    pub(crate) fn plan(
        gaps: impl IntoIterator<Item = core::ops::Range<u64>>,
        payload_bytes: u64,
        count: usize,
    ) -> Option<Self> {
        let block = PAGE_SIZE as u64;
        if payload_bytes == 0
            || !payload_bytes.is_multiple_of(block)
            || !(1..=MAX_LEVEL as usize + 1).contains(&count)
        {
            return None;
        }
        let mut pages = [0; MAX_LEVEL as usize + 1];
        let mut filled = 0;
        let mut payload = None;
        for mut gap in gaps {
            if payload.is_none() && gap.end - gap.start >= payload_bytes {
                payload = Some(gap.start);
                gap.start += payload_bytes;
            }
            while filled < count && gap.start < gap.end {
                pages[filled] = gap.start;
                filled += 1;
                gap.start += block;
            }
            if filled == count {
                if let Some(payload) = payload {
                    return Some(Self {
                        payload,
                        pages,
                        count,
                    });
                }
            }
        }
        None
    }

    pub(crate) fn metadata(&self) -> &[u64] {
        &self.pages[..self.count]
    }
}
