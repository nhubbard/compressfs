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

#[repr(C)]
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

pub(crate) const PACKED_ALIGNMENT: u64 = 512;
pub(crate) const PACKED_CODEC: u32 = 2;

impl Extent {
    pub(crate) fn alignment(self) -> u64 {
        if self.codec & PACKED_CODEC != 0 { PACKED_ALIGNMENT } else { PAGE_SIZE as u64 }
    }

    pub(crate) fn allocated(self) -> u64 {
        u64::from(self.stored).next_multiple_of(self.alignment())
    }

    pub(crate) fn compressed(self) -> bool {
        self.codec & 1 != 0
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct PayloadTotals {
    pub(crate) allocated: u64,
    pub(crate) mapped: u64,
    pub(crate) stored: u64,
    pub(crate) raw: u64,
    pub(crate) zstd: u64,
}

impl PayloadTotals {
    pub(crate) fn from_extent(extent: Extent) -> Self {
        Self {
            allocated: extent.allocated(),
            mapped: u64::from(extent.visible),
            stored: u64::from(extent.stored),
            raw: u64::from(!extent.compressed()),
            zstd: u64::from(extent.compressed()),
        }
    }

    pub(crate) fn add(&mut self, other: Self) -> Result<(), Invalid> {
        let add = |total: u64, amount: u64| {
            total
                .checked_add(amount)
                .ok_or(Invalid("paged payload accounting overflow"))
        };
        *self = Self {
            allocated: add(self.allocated, other.allocated)?,
            mapped: add(self.mapped, other.mapped)?,
            stored: add(self.stored, other.stored)?,
            raw: add(self.raw, other.raw)?,
            zstd: add(self.zstd, other.zstd)?,
        };
        Ok(())
    }

    #[allow(dead_code, reason = "used by native accounting")]
    pub(crate) fn remove(&mut self, other: Self) -> Result<(), Invalid> {
        self.allocated = self
            .allocated
            .checked_sub(other.allocated)
            .ok_or(Invalid("invalid paged payload accounting"))?;
        self.mapped = self
            .mapped
            .checked_sub(other.mapped)
            .ok_or(Invalid("invalid paged payload accounting"))?;
        self.stored = self
            .stored
            .checked_sub(other.stored)
            .ok_or(Invalid("invalid paged payload accounting"))?;
        self.raw = self
            .raw
            .checked_sub(other.raw)
            .ok_or(Invalid("invalid paged payload accounting"))?;
        self.zstd = self
            .zstd
            .checked_sub(other.zstd)
            .ok_or(Invalid("invalid paged payload accounting"))?;
        Ok(())
    }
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

// The caller supplies a complete leaf row. Use extent() for new rows.
fn decode_extent(row: &[u8]) -> Extent {
    Extent {
        offset: u64_at(row, 12),
        generation: u64_at(row, 20),
        stored: u32_at(row, 28),
        logical: u32_at(row, 32),
        visible: u32_at(row, 36),
        codec: u32_at(row, 40),
        crc: u32_at(row, 44),
    }
}

pub(crate) fn extent(
    row: &[u8],
    geometry: Geometry,
) -> Result<Extent, Invalid> {
    let value = decode_extent(row);
    if value.visible == 0
        || value.visible > value.logical
        || value.logical > CHUNK as u32
        || value.generation > geometry.sequence
        || value.offset < geometry.start
        || !value.offset.is_multiple_of(value.alignment())
        || value.offset.checked_add(value.allocated()).is_none_or(|end| end > geometry.capacity)
        || (!geometry.packed && value.codec & PACKED_CODEC != 0)
        || match value.codec & !PACKED_CODEC {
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
    pub(crate) packed: bool,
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
            packed: false,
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
}

fn row_width(level: u8) -> usize {
    if level == 0 {
        LEAF_ROW
    } else {
        BRANCH_ROW
    }
}

impl<'a> Node<'a> {
    fn parse(
        page: &'a [u8; PAGE_SIZE],
        reference: NodeRef,
        geometry: Geometry,
    ) -> Result<Self, Invalid> {
        let level = page[16];
        let width = row_width(level);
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
                extent(row, geometry)?;
            } else if row[12..16] != [0; 4] || !geometry.contains_page(u64_at(row, 16)) {
                return Err(Invalid("invalid extent child pointer"));
            }
        }
        Ok(node)
    }

    pub(crate) fn rows(&self) -> impl Iterator<Item = &'a [u8]> + Clone {
        self.rows.chunks_exact(row_width(self.level))
    }

    pub(crate) fn children(&self, upper: Option<Key>) -> impl Iterator<Item = NodeRef> + '_ {
        let level = self.level.checked_sub(1);
        let rows = self.rows.chunks_exact(BRANCH_ROW);
        let mut next = rows.clone().skip(1);
        rows.filter_map(move |row| {
            Some(NodeRef {
                offset: u64_at(row, 16),
                lower: Some(key(row)),
                upper: next.next().map(key).or(upper),
                level: Some(level?),
            })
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
    read: impl FnMut(u64, &mut Page) -> Result<(), E>,
) -> Result<Option<Extent>, E> {
    lookup_with_geometry(root, Geometry::new(start, capacity, sequence)?, target, page, read)
}

pub(crate) fn lookup_with_geometry<E: From<Invalid>>(
    root: u64,
    geometry: Geometry,
    target: Key,
    page: &mut Page,
    mut read: impl FnMut(u64, &mut Page) -> Result<(), E>,
) -> Result<Option<Extent>, E> {
    with_leaf(
        NodeRef { offset: root, ..NodeRef::default() },
        geometry,
        target,
        None,
        page,
        &mut read,
        |node, _| node.rows().find(|row| key(row) == target).map(decode_extent),
    ).map(Option::flatten)
}

/// Find the last mapping of this inode strictly before a chunk boundary.
#[allow(dead_code, reason = "used by indexed tail removal")]
pub(crate) fn last_inode_extent_before<E: From<Invalid>>(
    root: u64,
    geometry: Geometry,
    boundary: Key,
    page: &mut Page,
    mut read: impl FnMut(u64, &mut Page) -> Result<(), E>,
) -> Result<Option<(Key, Extent)>, E> {
    let Some(chunk) = boundary.1.checked_sub(1) else { return Ok(None) };
    let upper = (boundary.0, chunk);
    with_leaf(
        NodeRef { offset: root, ..NodeRef::default() },
        geometry, upper, None, page, &mut read,
        |leaf, _| {
            // Each branch routes to the last child whose first key is at
            // or below the bound, so the predecessor is in this leaf.
            leaf.rows().take_while(|row| key(row) <= upper).last()
                .filter(|row| key(row).0 == boundary.0)
                .map(|row| (key(row), decode_extent(row)))
        },
    ).map(Option::flatten)
}

/// Find consecutive extents without rereading their common ancestors.
#[allow(dead_code, reason = "kernel readahead")]
pub(crate) fn lookup_pair<E: From<Invalid>>(
    root: u64,
    geometry: Geometry,
    target: Key,
    page: &mut Page,
    mut read: impl FnMut(u64, &mut Page) -> Result<(), E>,
) -> Result<Option<(Extent, Extent)>, E> {
    let Some(next_chunk) = target.1.checked_add(1) else {
        return Ok(None);
    };
    let next = (target.0, next_chunk);
    let Some((first, second, successor)) = with_leaf(
        NodeRef { offset: root, ..NodeRef::default() },
        geometry, target, Some(next), page, &mut read, |node, successor| {
            let mut rows = node.rows().skip_while(|row| key(row) < target);
            let first = rows.next().filter(|row| key(row) == target).map(decode_extent);
            let second = rows.next().filter(|row| key(row) == next).map(decode_extent);
            (first, second, successor)
        },
    )? else {
        return Ok(None);
    };
    let Some(first) = first.filter(|extent| extent.visible as usize == crate::format::CHUNK) else {
        return Ok(None);
    };
    let second = if let Some(successor) = successor {
        with_leaf(successor, geometry, next, None, page, &mut read, |node, _| {
            node.rows().next().filter(|row| key(row) == next).map(decode_extent)
        })?.flatten()
    } else {
        second
    };
    Ok(second.map(|second| (first, second)))
}

fn with_leaf<E: From<Invalid>, T>(
    mut reference: NodeRef,
    geometry: Geometry,
    target: Key,
    next: Option<Key>,
    page: &mut Page,
    read: &mut impl FnMut(u64, &mut Page) -> Result<(), E>,
    visit: impl FnOnce(Node<'_>, Option<NodeRef>) -> T,
) -> Result<Option<T>, E> {
    let mut successor = None;
    while reference.offset != 0 {
        let node = read_node(page, reference, geometry, read)?;
        if node.level == 0 {
            return Ok(Some(visit(node, successor)));
        }
        let mut chosen = None;
        for child in node.children(reference.upper) {
            if child.lower > Some(target) {
                // The next chunk can start in a sibling of any ancestor.
                if child.lower == next {
                    successor = Some(child);
                }
                break;
            }
            chosen = Some(child);
        }
        let Some(child) = chosen else {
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
    scratch: &mut [Page],
    read: impl FnMut(u64, &mut Page) -> Result<(), E>,
) -> Result<Option<u64>, E> {
    if offset >= size {
        return Ok(None);
    }
    let first = (inode, (offset / CHUNK as u64) as u32);
    let mut found = None;
    walk_range_until(
        root,
        geometry,
        Some((first, (inode, u32::MAX))),
        scratch,
        read,
        |step| {
            let WalkStep::Decoded(node) = step else { return Ok(false) };
            if node.level != 0 {
                return Ok(false);
            }
            for row in node.rows().filter(|row| key(row) >= first) {
                let key = key(row);
                if key.0 != inode {
                    break;
                }
                let value = decode_extent(row);
                let base = u64::from(key.1) * CHUNK as u64;
                let end = base + u64::from(value.visible);
                if end > size {
                    return Err(Invalid("paged extent lies outside its inode").into());
                }
                if data {
                    if offset < end {
                        found = Some(offset.max(base));
                        return Ok(true);
                    }
                } else {
                    if offset < base || offset >= end {
                        found = Some(offset);
                        return Ok(true);
                    }
                    offset = end;
                    if value.visible < CHUNK as u32 || offset == size {
                        found = Some(offset);
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        },
    )?;
    Ok(found.or_else(|| (!data).then_some(offset)))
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
    read: impl FnMut(u64, &mut Page) -> Result<(), E>,
    visit: impl FnMut(Item) -> Result<(), E>,
) -> Result<(), E> {
    walk_entries(root, geometry, None, scratch, read, visit)
}

/// Visit mapped chunks at or after the given key within its inode.
#[allow(dead_code, reason = "used by the indexed kernel writer")]
pub(crate) fn walk_inode<E: From<Invalid>>(
    root: u64,
    geometry: Geometry,
    first: Key,
    scratch: &mut [Page],
    read: impl FnMut(u64, &mut Page) -> Result<(), E>,
    visit: impl FnMut(Key, Extent) -> Result<(), E>,
) -> Result<(), E> {
    walk_inode_range(root, geometry, first..=(first.0, u32::MAX), scratch, read, visit)
}

pub(crate) fn walk_inode_range<E: From<Invalid>>(
    root: u64,
    geometry: Geometry,
    range: core::ops::RangeInclusive<Key>,
    scratch: &mut [Page],
    read: impl FnMut(u64, &mut Page) -> Result<(), E>,
    mut visit: impl FnMut(Key, Extent) -> Result<(), E>,
) -> Result<(), E> {
    walk_entries(root, geometry, Some((*range.start(), *range.end())), scratch, read, |item| {
        if let Item::Payload(key, extent) = item {
            visit(key, extent)?;
        }
        Ok(())
    })
}

// Counting allocation claims needs the verified row count, without
// materializing each extent and then passing it to a visitor.
#[allow(dead_code, reason = "used by the indexed kernel mount")]
pub(crate) fn count_claims<E: From<Invalid>>(
    root: u64,
    geometry: Geometry,
    scratch: &mut [Page],
    read: impl FnMut(u64, &mut Page) -> Result<(), E>,
    mut count: usize,
    limit: u64,
) -> Result<usize, E> {
    if count as u64 > limit {
        return Err(Invalid("extent claims exceed volume capacity").into());
    }
    walk_range(root, geometry, None, scratch, read, |step| {
        let WalkStep::Decoded(node) = step else { return Ok(()) };
        let payloads = if node.level == 0 { node.rows.len() / LEAF_ROW } else { 0 };
        count = count.checked_add(1 + payloads).ok_or(Invalid("extent claim count overflow"))?;
        if count as u64 > limit {
            return Err(Invalid("extent claims exceed volume capacity").into());
        }
        Ok(())
    })?;
    Ok(count)
}

fn walk_entries<E: From<Invalid>>(
    root: u64,
    geometry: Geometry,
    bounds: Option<(Key, Key)>,
    scratch: &mut [Page],
    read: impl FnMut(u64, &mut Page) -> Result<(), E>,
    mut visit: impl FnMut(Item) -> Result<(), E>,
) -> Result<(), E> {
    walk_range(root, geometry, bounds, scratch, read, |step| {
        let node = match step {
            WalkStep::Address(offset) => return visit(Item::Node(offset)),
            WalkStep::Decoded(node) => node,
        };
        if node.level == 0 {
            for row in node.rows() {
                let key = key(row);
                if bounds.is_some_and(|(first, last)| key < first || key > last) {
                    continue;
                }
                visit(Item::Payload(key, decode_extent(row)))?;
            }
        }
        Ok(())
    })
}

enum WalkStep<'a, 'page> {
    Address(u64),
    Decoded(&'a Node<'page>),
}

fn walk_range<E: From<Invalid>>(
    root: u64,
    geometry: Geometry,
    bounds: Option<(Key, Key)>,
    scratch: &mut [Page],
    read: impl FnMut(u64, &mut Page) -> Result<(), E>,
    mut visit: impl FnMut(WalkStep<'_, '_>) -> Result<(), E>,
) -> Result<(), E> {
    walk_range_until(root, geometry, bounds, scratch, read, |step| {
        visit(step)?;
        Ok(false)
    })
}

// The visitor returns true once it has found what it needs.
fn walk_range_until<E: From<Invalid>>(
    root: u64,
    geometry: Geometry,
    bounds: Option<(Key, Key)>,
    scratch: &mut [Page],
    mut read: impl FnMut(u64, &mut Page) -> Result<(), E>,
    mut visit: impl FnMut(WalkStep<'_, '_>) -> Result<bool, E>,
) -> Result<(), E> {
    fn descend<E: From<Invalid>>(
        reference: NodeRef,
        geometry: Geometry,
        bounds: Option<(Key, Key)>,
        scratch: &mut [Page],
        read: &mut impl FnMut(u64, &mut Page) -> Result<(), E>,
        visit: &mut impl FnMut(WalkStep<'_, '_>) -> Result<bool, E>,
    ) -> Result<bool, E> {
        if bounds.is_some_and(|(first, last)| {
            reference.lower.is_some_and(|key| key > last)
                || reference.upper.is_some_and(|key| key <= first)
        }) {
            return Ok(false);
        }
        if !geometry.contains_page(reference.offset) {
            return Err(Invalid("extent node outside volume").into());
        }
        if visit(WalkStep::Address(reference.offset))? {
            return Ok(true);
        }
        let (page, remaining) = scratch
            .split_first_mut()
            .ok_or(Invalid("extent walk scratch exhausted"))?;
        let node = read_node(page, reference, geometry, read)?;
        if visit(WalkStep::Decoded(&node))? {
            return Ok(true);
        }
        if node.level != 0 {
            for child in node.children(reference.upper) {
                if descend(child, geometry, bounds, remaining, read, visit)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    if root != 0 {
        descend(
            NodeRef {
                offset: root,
                ..NodeRef::default()
            },
            geometry,
            bounds,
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

pub(crate) const MAX_UPDATE_PAGES: usize = 2 * (MAX_LEVEL as usize + 1);

/// Extent generation to write relative to the root being edited.
pub(crate) enum EditGeneration {
    Successor,
    /// The input root is already private to the successor being built.
    #[allow(dead_code, reason = "used by the indexed kernel writer")]
    Staged,
    /// Shorten visibility while retaining the existing stored payload.
    #[allow(dead_code, reason = "used by indexed truncation")]
    Clip,
}

pub(crate) struct UpdatePath<'a> {
    page: &'a mut Page,
    ancestor_pages: &'a mut [Page],
    geometry: Geometry,
    target: Key,
    root: u64,
    parents: [(NodeRef, usize); MAX_LEVEL as usize],
    depth: usize,
    leaf: NodeRef,
    slot: usize,
    old: Option<Extent>,
    required: usize,
}

pub(crate) fn update_path<'a, E: From<Invalid> + From<ReplaceError>>(
    root: u64,
    geometry: Geometry,
    target: Key,
    insert: bool,
    page: &'a mut Page,
    ancestor_pages: &'a mut [Page],
    mut read: impl FnMut(u64, &mut Page) -> Result<(), E>,
) -> Result<UpdatePath<'a>, E> {
    let mut path = UpdatePath {
        page,
        ancestor_pages,
        geometry,
        target,
        root,
        parents: [(NodeRef::default(), 0); MAX_LEVEL as usize],
        depth: 0,
        leaf: NodeRef {
            offset: root,
            ..NodeRef::default()
        },
        slot: 0,
        old: None,
        required: 1,
    };
    if root == 0 && insert {
        // Batch callers may stage additional rows before replacing the target.
        init_node(path.page, 0);
        return Ok(path);
    }
    if root == 0 {
        return Err(ReplaceError::Missing.into());
    }

    let mut full_run = 0;
    loop {
        let node = read_node(path.page, path.leaf, geometry, &mut read)?;
        let width = row_width(node.level);
        let count = node.rows.len() / width;
        if count == (CRC_OFFSET - HEADER) / width {
            full_run += 1;
        } else {
            full_run = 0;
        }
        if node.level == 0 {
            path.slot = node.rows().take_while(|row| key(row) < target).count();
            path.old = node
                .rows()
                .nth(path.slot)
                .filter(|row| key(row) == target)
                .map(decode_extent);
            if path.old.is_none() && !insert {
                return Err(ReplaceError::Missing.into());
            }
            let levels = path.depth + 1;
            path.required = levels;
            if path.old.is_none() {
                path.required += full_run;
                if full_run == levels {
                    if path.depth == MAX_LEVEL as usize {
                        return Err(ReplaceError::NoSpace.into());
                    }
                    path.required += 1;
                }
            }
            return Ok(path);
        }
        let mut children = node.children(path.leaf.upper).enumerate();
        let first = children.next().ok_or(Invalid("missing extent child"))?;
        if !insert && first.1.lower > Some(target) {
            return Err(ReplaceError::Missing.into());
        }
        let (slot, child) = children
            .take_while(|(_, child)| child.lower <= Some(target))
            .last()
            .unwrap_or(first);
        *path
            .parents
            .get_mut(path.depth)
            .ok_or(Invalid("extent path too deep"))? = (path.leaf, slot);
        if let Some(cached) = path.ancestor_pages.get_mut(path.depth) {
            cached.copy_from_slice(path.page);
        }
        path.depth += 1;
        path.leaf = child;
    }
}

impl UpdatePath<'_> {
    #[allow(dead_code, reason = "used by the native writer")]
    pub(crate) fn old(&self) -> Option<Extent> {
        self.old
    }

    #[allow(dead_code, reason = "used by the native writer")]
    pub(crate) fn required(&self) -> usize {
        self.required
    }

    #[allow(dead_code, reason = "used by the indexed kernel writer")]
    pub(crate) fn target(&self) -> Key {
        self.target
    }

    /// Remove one mapped row, dropping any ancestor that becomes empty.
    #[allow(dead_code, reason = "used by indexed truncation")]
    pub(crate) fn remove<E: From<Invalid>>(
        self,
        read: impl FnMut(u64, &mut Page) -> Result<(), E>,
        relocate: impl FnMut(&mut Page) -> Result<u64, E>,
        obsolete: impl FnMut(u64),
    ) -> Result<u64, E> {
        self.remove_rows(1, read, relocate, obsolete)
    }

    /// Return the consecutive rows for this inode starting at the lookup slot.
    #[allow(dead_code, reason = "used by indexed truncation")]
    pub(crate) fn inode_rows(&self) -> impl Iterator<Item = (Key, Extent)> + '_ {
        let count = u32_at(self.page, 20) as usize;
        self.page[HEADER..HEADER + count * LEAF_ROW]
            .chunks_exact(LEAF_ROW)
            .skip(self.slot)
            .take_while(|row| key(row).0 == self.target.0)
            .map(|row| (key(row), decode_extent(row)))
    }

    #[allow(dead_code, reason = "used by the indexed kernel writer")]
    pub(crate) fn same_leaf_prefix(&self, chunks: usize) -> usize {
        let mut rows = self.inode_rows().peekable();
        let mut free = (CRC_OFFSET - HEADER) / LEAF_ROW - u32_at(self.page, 20) as usize;
        (0..chunks).take_while(|&index| {
            let Some(chunk) = self.target.1.checked_add(index as u32) else { return false };
            let key = (self.target.0, chunk);
            if self.leaf.upper.is_some_and(|upper| key >= upper) {
                return false;
            }
            if rows.peek().is_some_and(|(at, _)| *at == key) {
                rows.next();
                return true;
            }
            if free == 0 {
                return false;
            }
            free -= 1;
            true
        }).count()
    }

    /// Stage the tail of a same-leaf replacement before relocating the path.
    ///
    /// The caller reserves every payload against retained allocations and then
    /// calls `replace` for the first row. A split uses the ordinary path.
    /// A path already staged for the next checkpoint uses its current sequence.
    #[allow(dead_code, reason = "used by the indexed kernel writer")]
    pub(crate) fn stage_leaf_tail(
        &mut self,
        replacements: &[(Key, Extent)],
        metadata: &[u64],
        sequence: u64,
    ) -> Result<(), Invalid> {
        let Some(&(first, _)) = replacements.first() else {
            return Err(Invalid("empty extent replacement batch"));
        };
        if self.target != first
            || replacements.windows(2).any(|pair| pair[0].0 >= pair[1].0)
            || replacements.iter().any(|&(key, _)| {
                key.0 != first.0 || self.leaf.upper.is_some_and(|upper| key >= upper)
            })
        {
            return Err(Invalid("extent batch crosses a leaf boundary"));
        }
        if sequence != self.geometry.sequence && self.geometry.sequence.checked_add(1) != Some(sequence) {
            return Err(Invalid("invalid extent batch generation"));
        }
        let geometry = Geometry { sequence, ..self.geometry };
        if metadata.iter().any(|&at| !geometry.contains_page(at)) {
            return Err(Invalid("invalid batch metadata reservation"));
        }
        let count = u32_at(self.page, 20) as usize;
        let rows = |page: &Page| HEADER..HEADER + u32_at(page, 20) as usize * LEAF_ROW;
        let mut additions = 0;
        for (index, &(key, replacement)) in replacements.iter().enumerate() {
            let mut row = [0; LEAF_ROW];
            put_extent(&mut row, key, replacement);
            extent(&row, geometry)?;
            if replacement.generation != sequence {
                return Err(Invalid("extent batch has the wrong generation"));
            }
            let start = replacement.offset;
            let end = start + replacement.allocated();
            let overlaps = |at, len| start < at + len && at < end;
            if metadata.iter().any(|&at| overlaps(at, PAGE_SIZE as u64))
                || overlaps(self.leaf.offset, PAGE_SIZE as u64)
                || self.parents[..self.depth].iter()
                    .any(|(parent, _)| overlaps(parent.offset, PAGE_SIZE as u64))
                || replacements[..index].iter().any(|(_, prior)| overlaps(prior.offset, prior.allocated()))
            {
                return Err(Invalid("extent batch overlaps a reservation"));
            }
            let mut found = false;
            for row in self.page[rows(self.page)].chunks_exact(LEAF_ROW) {
                let old = decode_extent(row);
                if overlaps(old.offset, old.allocated())
                    || metadata.iter().any(|&at| {
                        at < old.offset + old.allocated()
                            && old.offset < at + PAGE_SIZE as u64
                    })
                {
                    return Err(Invalid("extent batch overlaps a retained payload"));
                }
                found |= self::key(row) == key;
            }
            additions += usize::from(!found);
        }
        if count + additions > (CRC_OFFSET - HEADER) / LEAF_ROW {
            return Err(Invalid("extent batch requires a leaf split"));
        }
        for &(key, replacement) in replacements.iter().skip(1) {
            let slot = self.page[rows(self.page)].chunks_exact(LEAF_ROW)
                .take_while(|row| self::key(row) < key).count();
            let start = HEADER + slot * LEAF_ROW;
            if slot < u32_at(self.page, 20) as usize && self::key(&self.page[start..]) == key {
                put_extent(&mut self.page[start..start + LEAF_ROW], key, replacement);
            } else {
                let mut row = [0; LEAF_ROW];
                put_extent(&mut row, key, replacement);
                insert_at(self.page, slot, &row);
            }
        }
        Ok(())
    }

    /// Remove a consecutive run, dropping any ancestor that becomes empty.
    #[allow(dead_code, reason = "used by indexed truncation")]
    pub(crate) fn remove_rows<E: From<Invalid>>(
        self,
        rows: usize,
        mut read: impl FnMut(u64, &mut Page) -> Result<(), E>,
        mut relocate: impl FnMut(&mut Page) -> Result<u64, E>,
        mut obsolete: impl FnMut(u64),
    ) -> Result<u64, E> {
        if self.old.is_none() {
            return Err(Invalid("missing extent to remove").into());
        }
        fn remove_row(page: &mut Page, slot: usize, width: usize, rows: usize) -> Result<bool, Invalid> {
            let count = u32_at(page, 20) as usize;
            if rows == 0 || slot.checked_add(rows).is_none_or(|end| end > count) {
                return Err(Invalid("extent removal slot outside node"));
            }
            let start = HEADER + slot * width;
            let end = HEADER + count * width;
            page.copy_within(start + rows * width..end, start);
            page[end - rows * width..end].fill(0);
            put32(page, 20, (count - rows) as u32);
            Ok(count > rows)
        }

        let page = self.page;
        obsolete(self.leaf.offset);
        let mut replacement = if remove_row(page, self.slot, LEAF_ROW, rows)? {
            let first = key(&page[HEADER..]);
            Some((first, relocate(page)?))
        } else {
            None
        };
        let mut child = self.leaf.offset;
        for (index, &(parent, slot)) in self.parents[..self.depth].iter().enumerate().rev() {
            if let Some(cached) = self.ancestor_pages.get(index) {
                page.copy_from_slice(cached);
            } else {
                read_node(page, parent, self.geometry, &mut read)?;
            }
            let start = HEADER + slot * BRANCH_ROW;
            if slot >= u32_at(page, 20) as usize || u64_at(page, start + 16) != child {
                return Err(Invalid("extent parent changed during removal").into());
            }
            obsolete(parent.offset);
            let kept = if let Some(replacement) = replacement {
                put_child(&mut page[start..], replacement);
                true
            } else {
                remove_row(page, slot, BRANCH_ROW, 1)?
            };
            replacement = if kept {
                let first = key(&page[HEADER..]);
                Some((first, relocate(page)?))
            } else {
                None
            };
            child = parent.offset;
        }
        Ok(replacement.map_or(0, |(_, address)| address))
    }

    /// Copy the prepared extent path using previously reserved pages.
    /// Insertion splits full nodes and grows the root when necessary.
    pub(crate) fn replace<E: From<Invalid> + From<ReplaceError>>(
        self,
        replacement: Extent,
        generation: EditGeneration,
        metadata: &[u64],
        sibling: &mut Page,
        mut read: impl FnMut(u64, &mut Page) -> Result<(), E>,
        mut write: impl FnMut(u64, &Page) -> Result<(), E>,
        mut obsolete: impl FnMut(u64),
    ) -> Result<u64, E> {
        let Self {
            page,
            ancestor_pages,
            geometry,
            target,
            root,
            leaf,
            depth,
            parents,
            old,
            required,
            slot,
        } = self;
        if metadata.len() > MAX_UPDATE_PAGES {
            return Err(Invalid("too many replacement metadata pages").into());
        }
        let sequence = match generation {
            EditGeneration::Successor | EditGeneration::Clip => geometry
                .sequence
                .checked_add(1)
                .ok_or(Invalid("extent checkpoint sequence exhausted"))?,
            EditGeneration::Staged => geometry.sequence,
        };
        let clip = matches!(generation, EditGeneration::Clip);
        if clip {
            if !old.is_some_and(|old| {
                replacement.visible < old.visible
                    && replacement == Extent { visible: replacement.visible, ..old }
            }) {
                return Err(Invalid("extent clip changes the stored payload").into());
            }
        } else if replacement.generation != sequence {
            return Err(Invalid("replacement extent generation does not match edit").into());
        }
        let mut row = [0; LEAF_ROW];
        put_extent(&mut row, target, replacement);
        extent(&row, Geometry { sequence, ..geometry })?;
        let payload_end = replacement.offset + replacement.allocated();
        let touches_page = |payload: &core::ops::Range<u64>, address| {
            payload.start < address + PAGE_SIZE as u64 && address < payload.end
        };
        for (index, &address) in metadata.iter().enumerate() {
            if !geometry.contains_page(address) || metadata[..index].contains(&address) {
                return Err(Invalid("invalid replacement metadata reservation").into());
            }
            if touches_page(&(replacement.offset..payload_end), address) {
                return Err(Invalid("replacement payload overlaps metadata reservation").into());
            }
        }
        if metadata.len() < required {
            return Err(ReplaceError::NoSpace.into());
        }
        if root != 0 {
            let payload = replacement.offset..payload_end;
            let overlaps = |address| metadata.contains(&address) || touches_page(&payload, address);
            if overlaps(leaf.offset) || parents[..depth].iter().any(|(node, _)| overlaps(node.offset)) {
                return Err(Invalid("replacement reservation overlaps the old path").into());
            }
            if let Some(previous) = old {
                let previous_end = previous.offset + previous.allocated();
                let previous_payload = previous.offset..previous_end;
                if (!clip && payload.start < previous_payload.end && previous_payload.start < payload.end)
                    || metadata.iter().any(|&address| touches_page(&previous_payload, address))
                {
                    return Err(Invalid("replacement reservation overlaps the old payload").into());
                }
            }
        }

        if root != 0 {
            obsolete(leaf.offset);
            for (node, _) in &parents[..depth] {
                obsolete(node.offset);
            }
        }
        let addresses = &mut metadata[..required].iter().copied();
        let mut right = if old.is_some() {
            let start = HEADER + slot * LEAF_ROW;
            page[start..start + LEAF_ROW].copy_from_slice(&row);
            None
        } else {
            insert_row(page, sibling, slot, &row)
        };
        let mut left = write_children(page, sibling, &mut right, addresses, &mut write)?;
        let mut child = leaf;
        for (index, &(parent, slot)) in parents[..depth].iter().enumerate().rev() {
            if let Some(cached) = ancestor_pages.get(index) {
                page.copy_from_slice(cached);
            } else {
                read_node(page, parent, geometry, &mut read)?;
            }
            let start = HEADER + slot * BRANCH_ROW;
            if start + BRANCH_ROW > HEADER + u32_at(page, 20) as usize * BRANCH_ROW
                || u64_at(page, start + 16) != child.offset
            {
                return Err(Invalid("extent parent changed during replacement").into());
            }
            put_child(&mut page[start..], left);
            right = if let Some(entry) = right {
                let mut row = [0; BRANCH_ROW];
                put_child(&mut row, entry);
                insert_row(page, sibling, slot + 1, &row)
            } else {
                None
            };
            left = write_children(page, sibling, &mut right, addresses, &mut write)?;
            child = parent;
        }
        if let Some(right) = right {
            let level = page[16] + 1;
            init_node(page, level);
            put32(page, 20, 2);
            put_child(&mut page[HEADER..], left);
            put_child(&mut page[HEADER + BRANCH_ROW..], right);
            let root = addresses.next().ok_or(ReplaceError::NoSpace)?;
            write_relocated_page(page, root, &mut write)?;
            return Ok(root);
        }
        Ok(left.1)
    }
}

fn init_node(page: &mut Page, level: u8) {
    page.fill(0);
    page[..8].copy_from_slice(MAGIC);
    page[16] = level;
}

fn put_child(row: &mut [u8], child: (Key, u64)) {
    put_key(row, child.0);
    put64(row, 16, child.1);
}

// Split before shifting so we never need an overfull wire page.
fn insert_row(page: &mut Page, sibling: &mut Page, slot: usize, row: &[u8]) -> Option<(Key, u64)> {
    let width = row.len();
    let count = u32_at(page, 20) as usize;
    if count < (CRC_OFFSET - HEADER) / width {
        insert_at(page, slot, row);
        return None;
    }
    let middle = count / 2;
    let split = HEADER + middle * width;
    let end = HEADER + count * width;
    init_node(sibling, page[16]);
    sibling[HEADER..HEADER + end - split].copy_from_slice(&page[split..end]);
    page[split..end].fill(0);
    put32(page, 20, middle as u32);
    put32(sibling, 20, (count - middle) as u32);
    if slot < middle {
        insert_at(page, slot, row);
    } else {
        insert_at(sibling, slot - middle, row);
    }
    Some((key(&sibling[HEADER..]), 0))
}

fn insert_at(page: &mut Page, slot: usize, row: &[u8]) {
    let width = row.len();
    let count = u32_at(page, 20) as usize;
    let start = HEADER + slot * width;
    let end = HEADER + count * width;
    for index in (start..end).rev() {
        page[index + width] = page[index];
    }
    page[start..start + width].copy_from_slice(row);
    put32(page, 20, count as u32 + 1);
}

fn write_children<E: From<ReplaceError>>(
    page: &mut Page,
    sibling: &mut Page,
    right: &mut Option<(Key, u64)>,
    addresses: &mut impl Iterator<Item = u64>,
    write: &mut impl FnMut(u64, &Page) -> Result<(), E>,
) -> Result<(Key, u64), E> {
    let address = addresses.next().ok_or(ReplaceError::NoSpace)?;
    write_relocated_page(page, address, write)?;
    if let Some((_, address)) = right {
        *address = addresses.next().ok_or(ReplaceError::NoSpace)?;
        write_relocated_page(sibling, *address, write)?;
    }
    Ok((key(&page[HEADER..]), address))
}

pub(crate) fn write_relocated_page<E>(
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

pub(crate) fn page_offsets(range: core::ops::Range<u64>) -> impl Iterator<Item = u64> {
    let page = PAGE_SIZE as u64;
    let start = range.start.checked_next_multiple_of(page).unwrap_or(u64::MAX);
    (start..range.end / page * page).step_by(PAGE_SIZE)
}

/// A detached reservation for a payload and its replacement metadata path.
#[allow(dead_code, reason = "used by offline overwrite")]
#[derive(Clone, Copy)]
pub(crate) struct Reservation {
    payload: u64,
    payload_bytes: u64,
    pages: [u64; MAX_UPDATE_PAGES],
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
            || !(1..=MAX_UPDATE_PAGES).contains(&count)
        {
            return None;
        }
        let mut pages = [0; MAX_UPDATE_PAGES];
        let mut filled = 0;
        let mut payload = None;
        let mut previous_end = 0;
        for mut gap in gaps {
            if gap.start < previous_end || gap.end < gap.start
                || !gap.start.is_multiple_of(block) || !gap.end.is_multiple_of(block)
            {
                return None;
            }
            previous_end = gap.end;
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
                        payload_bytes,
                        pages,
                        count,
                    });
                }
            }
        }
        None
    }

    /// Reserve a sector-aligned payload and disjoint, fully free metadata pages.
    pub(crate) fn plan_packed(
        gaps: impl IntoIterator<Item = core::ops::Range<u64>>,
        payload_bytes: u64,
        count: usize,
    ) -> Option<Self> {
        if payload_bytes == 0 || !payload_bytes.is_multiple_of(PACKED_ALIGNMENT)
            || !(1..=MAX_UPDATE_PAGES).contains(&count)
        {
            return None;
        }
        let mut pages = [0; MAX_UPDATE_PAGES];
        let mut filled = 0;
        let mut payload = None;
        let mut previous_end = 0;
        for mut gap in gaps {
            if gap.start < previous_end || gap.end < gap.start
                || !gap.start.is_multiple_of(PACKED_ALIGNMENT) || !gap.end.is_multiple_of(PACKED_ALIGNMENT)
            {
                return None;
            }
            previous_end = gap.end;
            if payload.is_none() && gap.end - gap.start >= payload_bytes {
                payload = Some(gap.start);
                gap.start += payload_bytes;
            }
            for offset in page_offsets(gap).take(count - filled) {
                pages[filled] = offset;
                filled += 1;
            }
            if let Some(payload) = payload.filter(|_| filled == count) {
                return Some(Self { payload, payload_bytes, pages, count });
            }
        }
        None
    }

    /// Plan against an already verified, ordered map with no private reservations.
    pub(crate) fn plan_verified_packed(
        gaps: &[core::ops::Range<u64>],
        payload_bytes: u64,
        count: usize,
    ) -> Option<Self> {
        if payload_bytes == 0 || !payload_bytes.is_multiple_of(PACKED_ALIGNMENT) {
            return None;
        }
        let index = gaps.iter().position(|gap| gap.end - gap.start >= payload_bytes)?;
        let payload = gaps[index].start;
        let offsets = gaps.iter().enumerate().flat_map(|(at, gap)| {
            let start = if at == index { payload + payload_bytes } else { gap.start };
            page_offsets(start..gap.end)
        });
        let mut plan = Self::metadata_only(offsets, count)?;
        plan.payload = payload;
        plan.payload_bytes = payload_bytes;
        Some(plan)
    }

    /// Pair a payload selected from the verified free map with metadata pages.
    pub(crate) fn plan_packed_at(
        gaps: impl IntoIterator<Item = core::ops::Range<u64>>,
        payload: core::ops::Range<u64>,
        count: usize,
    ) -> Option<Self> {
        let pages = gaps.into_iter().flat_map(|gap| {
            let start = if gap.start == payload.start { payload.end } else { gap.start };
            page_offsets(start..gap.end)
        });
        let mut plan = Self::metadata_only(pages, count)?;
        plan.payload = payload.start;
        plan.payload_bytes = payload.end - payload.start;
        Some(plan)
    }

    pub(crate) fn metadata_only(
        offsets: impl IntoIterator<Item = u64>,
        count: usize,
    ) -> Option<Self> {
        if count > MAX_UPDATE_PAGES {
            return None;
        }
        let mut pages = [0; MAX_UPDATE_PAGES];
        let mut offsets = offsets.into_iter();
        for page in &mut pages[..count] {
            *page = offsets.next()?;
        }
        Some(Self { payload: 0, payload_bytes: 0, pages, count })
    }

    pub(crate) fn payload_subrange(
        self, start: u64, bytes: u64, keep_metadata: bool,
    ) -> Option<Self> {
        let range = self.payload_range();
        if bytes == 0 || start < range.start || start.checked_add(bytes)? > range.end {
            return None;
        }
        Some(Self { payload: start, payload_bytes: bytes,
            count: if keep_metadata { self.count } else { 0 }, ..self })
    }

    pub(crate) fn payload_range(&self) -> core::ops::Range<u64> {
        self.payload..self.payload + self.payload_bytes
    }

    pub(crate) fn metadata(&self) -> &[u64] {
        &self.pages[..self.count]
    }
}

/// Retain keys through the final visible chunk and shorten its visible prefix.
/// The callback assigns a fresh address to each changed nonempty page.
#[allow(dead_code, reason = "used by native truncate")]
pub(crate) fn prune<E: From<Invalid>>(
    root: u64,
    geometry: Geometry,
    size: u64,
    page: &mut Page,
    mut read: impl FnMut(u64, &mut Page) -> Result<(), E>,
    mut relocate: impl FnMut(u64, &mut Page) -> Result<u64, E>,
) -> Result<u64, E> {
    fn descend<E: From<Invalid>>(
        reference: NodeRef,
        geometry: Geometry,
        limit: Key,
        visible: u32,
        page: &mut Page,
        read: &mut impl FnMut(u64, &mut Page) -> Result<(), E>,
        relocate: &mut impl FnMut(u64, &mut Page) -> Result<u64, E>,
    ) -> Result<(u64, bool), E> {
        let node = read_node(page, reference, geometry, read)?;
        let width = row_width(node.level);
        let count = node.rows.len() / width;
        let mut keep = node.rows().take_while(|row| key(row) <= limit).count();
        if keep == 0 {
            return Ok((0, true));
        }
        let mut changed = keep != count;
        let last = HEADER + (keep - 1) * width;
        if node.level == 0 {
            let row = &mut page[last..last + width];
            if key(row) == limit && u32_at(row, 36) > visible {
                put32(row, 36, visible);
                changed = true;
            }
        } else {
            let child = node
                .children(reference.upper)
                .nth(keep - 1)
                .ok_or(Invalid("missing extent child during prune"))?;
            let (address, child_changed) =
                descend(child, geometry, limit, visible, page, read, relocate)?;
            if address == 0 {
                keep -= 1;
                if keep == 0 {
                    return Ok((0, true));
                }
            }
            changed |= child_changed;
            if changed {
                read_node(page, reference, geometry, read)?;
                if address != 0 {
                    put64(page, last + 16, address);
                }
            }
        }
        if !changed {
            return Ok((reference.offset, false));
        }
        page[HEADER + keep * width..CRC_OFFSET].fill(0);
        put32(page, 20, keep as u32);
        Ok((relocate(reference.offset, page)?, true))
    }

    if root == 0 || size == 0 {
        return Ok(0);
    }
    let last = size - 1;
    let limit = (
        1,
        u32::try_from(last / CHUNK as u64)
            .map_err(|_| Invalid("paged prune exceeds maximum file size"))?,
    );
    let visible = (last % CHUNK as u64 + 1) as u32;
    descend(
        NodeRef {
            offset: root,
            ..NodeRef::default()
        },
        geometry,
        limit,
        visible,
        page,
        &mut read,
        &mut relocate,
    )
    .map(|(address, _)| address)
}

/// Clip one inode at EOF while preserving every neighbor in the extent index.
#[allow(dead_code, reason = "used by the indexed kernel writer")]
pub(crate) fn prune_inode<E: From<Invalid>>(
    root: u64,
    geometry: Geometry,
    inode: u64,
    size: u64,
    scratch: &mut [Page],
    read: impl FnMut(u64, &mut Page) -> Result<(), E>,
    relocate: impl FnMut(&mut Page) -> Result<u64, E>,
) -> Result<CutResult, E> {
    if root == 0 {
        return Ok(CutResult { root: 0, allocation_delta: Some(0) });
    }
    let end = (
        inode
            .checked_add(1)
            .ok_or(Invalid("invalid inode for prune"))?,
        0,
    );
    let visible = (size % CHUNK as u64) as u32;
    let chunk = size / CHUNK as u64;
    let boundary = (
        inode,
        u32::try_from(chunk).map_err(|_| Invalid("inode prune offset exceeds extent keys"))?,
    );
    let remove = if visible == 0 {
        boundary
    } else {
        boundary
            .1
            .checked_add(1)
            .map_or(end, |index| (inode, index))
    };
    let cut = Cut {
        geometry,
        boundary,
        remove,
        end,
        walk_end: end,
        visible,
        replacements: [None; 2],
    };
    cut_inode(root, cut, scratch, read, relocate)
}

#[derive(Clone, Copy)]
pub(crate) struct BoundaryEdit {
    pub key: Key,
    pub extent: Option<Extent>,
}

/// Remove covered chunks and install up to two staged boundary replacements.
#[allow(dead_code, reason = "used by the indexed kernel writer")]
pub(crate) fn punch_inode<E: From<Invalid>>(
    root: u64,
    geometry: Geometry,
    inode: u64,
    start: u64,
    end: u64,
    eof: bool,
    replacements: [Option<BoundaryEdit>; 2],
    scratch: &mut [Page],
    read: impl FnMut(u64, &mut Page) -> Result<(), E>,
    relocate: impl FnMut(&mut Page) -> Result<u64, E>,
) -> Result<CutResult, E> {
    if start >= end {
        return Err(Invalid("invalid inode punch").into());
    }
    let next_inode = (
        inode
            .checked_add(1)
            .ok_or(Invalid("invalid inode for punch"))?,
        0,
    );
    let key_for = |chunk| u32::try_from(chunk).map_or(next_inode, |index| (inode, index));
    let chunk = CHUNK as u64;
    let walk_end = key_for(end.div_ceil(chunk));
    cut_inode(
        root,
        Cut {
            geometry,
            boundary: key_for(start / chunk),
            remove: key_for(start.div_ceil(chunk)),
            end: if eof { walk_end } else { key_for(end / chunk) },
            walk_end,
            visible: 0,
            replacements,
        },
        scratch,
        read,
        relocate,
    )
}

struct Cut {
    geometry: Geometry,
    boundary: Key,
    remove: Key,
    end: Key,
    walk_end: Key,
    visible: u32,
    replacements: [Option<BoundaryEdit>; 2],
}

/// The delta is unknown if a whole subtree was dropped without visiting its leaves.
#[allow(dead_code, reason = "used by the indexed kernel writer")]
pub(crate) struct CutResult {
    pub(crate) root: u64,
    pub(crate) allocation_delta: Option<i64>,
}

fn cut_inode<E: From<Invalid>>(
    root: u64,
    cut: Cut,
    scratch: &mut [Page],
    mut read: impl FnMut(u64, &mut Page) -> Result<(), E>,
    mut relocate: impl FnMut(&mut Page) -> Result<u64, E>,
) -> Result<CutResult, E> {
    if root == 0 {
        return Ok(CutResult { root: 0, allocation_delta: Some(0) });
    }
    fn descend<E: From<Invalid>>(
        reference: NodeRef,
        cut: &Cut,
        delta: &mut Option<i64>,
        scratch: &mut [Page],
        read: &mut impl FnMut(u64, &mut Page) -> Result<(), E>,
        relocate: &mut impl FnMut(&mut Page) -> Result<u64, E>,
    ) -> Result<Option<(u64, Key)>, E> {
        let (page, deeper) = scratch
            .split_first_mut()
            .ok_or(Invalid("inode prune scratch exhausted"))?;
        let node = read_node(page, reference, cut.geometry, read)?;
        let width = row_width(node.level);
        let count = node.rows.len() / width;
        let level = node.level;
        let mut kept = 0;
        let mut changed = false;
        for index in 0..count {
            let offset = HEADER + index * width;
            let first = key(&page[offset..offset + width]);
            let kept_offset = HEADER + kept * width;
            if level == 0 {
                let old_bytes = || decode_extent(&page[offset..offset + width]).allocated() as i64;
                if first >= cut.remove && first < cut.end {
                    *delta = delta.and_then(|value| value.checked_sub(old_bytes()));
                    changed = true;
                    continue;
                }
                let edit = cut
                    .replacements
                    .iter()
                    .flatten()
                    .find(|edit| edit.key == first);
                if edit.is_some_and(|edit| edit.extent.is_none()) {
                    *delta = delta.and_then(|value| value.checked_sub(old_bytes()));
                    changed = true;
                    continue;
                }
                if let Some(extent) = edit.and_then(|edit| edit.extent) {
                    *delta = delta.and_then(|value| {
                        value.checked_add(extent.allocated() as i64 - old_bytes())
                    });
                }
                page.copy_within(offset..offset + width, kept_offset);
                let row = &mut page[kept_offset..kept_offset + width];
                if let Some(extent) = edit.and_then(|edit| edit.extent) {
                    put_extent(row, first, extent);
                    changed = true;
                } else if cut.visible != 0 && first == cut.boundary && u32_at(row, 36) > cut.visible
                {
                    put32(row, 36, cut.visible);
                    changed = true;
                }
            } else {
                let upper = if index + 1 < count {
                    Some(key(&page[offset + width..offset + 2 * width]))
                } else {
                    reference.upper
                };
                if first >= cut.remove && upper.is_some_and(|bound| bound <= cut.end) {
                    *delta = None;
                    changed = true;
                    continue;
                }
                let address = u64_at(page, offset + 16);
                let (new_address, new_first) =
                    if first < cut.walk_end && upper.is_none_or(|bound| bound > cut.boundary) {
                        let Some(updated) = descend(
                            NodeRef {
                                offset: address,
                                level: Some(level - 1),
                                lower: Some(first),
                                upper,
                            },
                            cut,
                            delta,
                            deeper,
                            read,
                            relocate,
                        )?
                        else {
                            changed = true;
                            continue;
                        };
                        updated
                    } else {
                        (address, first)
                    };
                page.copy_within(offset..offset + width, kept_offset);
                if new_address != address {
                    let row = &mut page[kept_offset..kept_offset + width];
                    put_key(row, new_first);
                    put64(row, 16, new_address);
                    changed = true;
                }
            }
            kept += 1;
        }
        if kept == 0 {
            return Ok(None);
        }
        let first = key(&page[HEADER..HEADER + width]);
        if !changed {
            return Ok(Some((reference.offset, first)));
        }
        page[HEADER + kept * width..CRC_OFFSET].fill(0);
        put32(page, 20, kept as u32);
        Ok(Some((relocate(page)?, first)))
    }

    let mut allocation_delta = Some(0);
    let root = descend(
        NodeRef {
            offset: root,
            ..NodeRef::default()
        },
        &cut,
        &mut allocation_delta,
        scratch,
        &mut read,
        &mut relocate,
    )?
    .map_or(0, |(address, _)| address);
    Ok(CutResult { root, allocation_delta })
}

#[cfg(test)]
mod predecessor_tests {
    use super::*;
    use std::{collections::BTreeMap, io};

    #[test]
    fn finds_mapping_before_sparse_boundary_without_crossing_inode() {
        let start = 2 * PAGE_SIZE as u64;
        let payload_start = 16 * PAGE_SIZE as u64;
        let capacity = 256 * PAGE_SIZE as u64;
        let keys = core::iter::once((1, 8))
            .chain((0..130).map(|chunk| (2, 2 * chunk + 4)))
            .chain(core::iter::once((3, 4)));
        let records = keys.enumerate().map(|(index, key)| {
            Ok((key, Extent {
                offset: payload_start + index as u64 * PAGE_SIZE as u64,
                generation: 0,
                stored: 1,
                logical: 1,
                visible: 1,
                codec: crate::disk_v2::RAW,
                crc: 0,
            }))
        });
        let mut pages = BTreeMap::new();
        let root = crate::extent_tree::build(
            start, payload_start, start, capacity, 0, records,
            |offset, page| { pages.insert(offset, *page); Ok(()) },
        ).unwrap();
        let geometry = Geometry::new(start, capacity, 0).unwrap();
        let lookup = |boundary| {
            last_inode_extent_before::<io::Error>(root, geometry, boundary, &mut [0; PAGE_SIZE],
                |offset, page| { *page = pages[&offset]; Ok(()) },
            ).unwrap().map(|(key, _)| key)
        };
        assert_eq!(lookup((2, 0)), None);
        assert_eq!(lookup((2, 4)), None);
        assert_eq!(lookup((2, 5)), Some((2, 4)));
        assert_eq!(lookup((2, 174)), Some((2, 172)));
        assert_eq!(lookup((2, 175)), Some((2, 174)));
        assert_eq!(lookup((2, u32::MAX)), Some((2, 262)));
        assert_eq!(lookup((3, 4)), None);
    }
}
