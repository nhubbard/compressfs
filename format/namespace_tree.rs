// SPDX-License-Identifier: GPL-2.0-only

//! Read traversal for the indexed inode and directory trees.

use super::{
    directory_page::{DirectoryLeaf, NAME_MAX},
    inode_page::InodeLeaf,
};
use crate::{
    attribute_page::{self, AttributeLeaf},
    extent_wire::{Geometry, Invalid, Page, PAGE_SIZE},
    format::crc32,
};

const MAGIC: &[u8; 8] = b"CFSIDX01";
const HEADER: usize = 32;
const CRC: usize = PAGE_SIZE - 4;
const PREFIX: usize = 17;
#[allow(dead_code, reason = "used by the indexed kernel writer")]
pub(crate) const MAX_INODE_CHILDREN: usize = (CRC - HEADER) / PREFIX;
pub const MAX_LEVEL: u8 = 8;

#[allow(dead_code, reason = "used by the indexed kernel writer")]
pub(crate) fn is_branch(page: &Page) -> bool {
    page.starts_with(MAGIC)
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Index {
    Inode = 1,
    Directory = 2,
    #[allow(dead_code, reason = "attribute checkpoint integration follows")]
    Attribute = 3,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub struct Key<'a> {
    pub number: u64,
    pub name: &'a [u8],
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub struct Child<'a> {
    pub lower: Key<'a>,
    pub address: u64,
}

pub struct Branch<'a> {
    pub level: u8,
    records: &'a [u8],
    first: Key<'a>,
    last: Key<'a>,
}

fn u64_at(row: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(row[offset..offset + 8].try_into().unwrap())
}

fn parse_child(bytes: &[u8]) -> Option<(Child<'_>, &[u8])> {
    let (header, tail) = bytes.split_at_checked(PREFIX)?;
    let (name, rest) = tail.split_at_checked(usize::from(header[16]))?;
    Some((
        Child {
            lower: Key {
                number: u64_at(header, 0),
                name,
            },
            address: u64_at(header, 8),
        },
        rest,
    ))
}

fn valid_child(child: Child<'_>, index: Index, geometry: Geometry, address: u64) -> bool {
    child.lower.number != 0
        && child.address != address
        && geometry.contains_page(child.address)
        && match index {
            Index::Inode => child.lower.name.is_empty(),
            Index::Directory => {
                !child.lower.name.is_empty()
                    && child.lower.name.len() <= NAME_MAX
                    && child.lower.name != b"."
                    && child.lower.name != b".."
                    && !child
                        .lower
                        .name
                        .iter()
                        .any(|&byte| byte == 0 || byte == b'/')
            }
            Index::Attribute => attribute_page::valid_name(child.lower.name),
        }
}

impl<'a> Branch<'a> {
    pub(crate) fn decode(
        page: &'a Page,
        index: Index,
        geometry: Geometry,
        address: u64,
    ) -> Result<Self, Invalid> {
        Self::decode_with(page, index, geometry, address, |_, _| {})
    }

    fn decode_with(
        page: &'a Page,
        index: Index,
        geometry: Geometry,
        address: u64,
        mut visit: impl FnMut(Child<'a>, usize),
    ) -> Result<Self, Invalid> {
        let level = page[16];
        let count = usize::from(u16::from_le_bytes([page[18], page[19]]));
        if &page[..8] != MAGIC
            || u64_at(page, 8) != address
            || !geometry.contains_page(address)
            || !(1..=MAX_LEVEL).contains(&level)
            || page[17] != index as u8
            || !(1..=(CRC - HEADER) / PREFIX).contains(&count)
            || page[20..HEADER].iter().any(|&byte| byte != 0)
            || u32::from_le_bytes(page[CRC..].try_into().unwrap()) != crc32(&page[..CRC])
        {
            return Err(Invalid("invalid namespace branch header"));
        }
        let records = &page[HEADER..CRC];
        let mut remaining = records;
        let mut first = None;
        let mut previous = None;
        for _ in 0..count {
            let (child, next) =
                parse_child(remaining).ok_or(Invalid("truncated namespace branch row"))?;
            if !valid_child(child, index, geometry, address)
                || previous.is_some_and(|key| key >= child.lower)
            {
                return Err(Invalid("invalid namespace branch child"));
            }
            visit(child, HEADER + records.len() - remaining.len());
            first.get_or_insert(child.lower);
            previous = Some(child.lower);
            remaining = next;
        }
        if remaining.iter().any(|&byte| byte != 0) {
            return Err(Invalid("invalid namespace branch padding"));
        }
        Ok(Self {
            level,
            records: &records[..records.len() - remaining.len()],
            first: first.ok_or(Invalid("empty namespace branch"))?,
            last: previous.ok_or(Invalid("empty namespace branch"))?,
        })
    }

    /// Decode a directory branch and route up to two edits during the same pass.
    #[allow(dead_code, reason = "used by the indexed kernel writer")]
    pub(crate) fn decode_directory_routes(
        page: &'a Page,
        geometry: Geometry,
        address: u64,
        left: Key<'_>,
        right: Option<Key<'_>>,
    ) -> Result<(Self, BranchChildSlot, Option<BranchChildSlot>), Invalid> {
        let two = right.is_some();
        let mut keys = [Some(left), right];
        let mut routes = [None, None];
        let branch = Self::decode_with(page, Index::Directory, geometry, address, |child, offset| {
            for (key, route) in keys.iter_mut().zip(&mut routes) {
                if let Some(target) = key {
                    if child.lower <= *target {
                        *route = Some(BranchChildSlot {
                            address: child.address,
                            first: offset == HEADER,
                            offset,
                            name_len: child.lower.name.len(),
                            records_end: 0,
                        });
                    } else {
                        *key = None;
                    }
                }
            }
        })?;
        let [left, right] = routes.map(|route| route.map(|slot| BranchChildSlot {
            records_end: HEADER + branch.records.len(),
            ..slot
        }));
        let left = left.ok_or(Invalid("missing directory branch child"))?;
        if two && right.is_none() {
            return Err(Invalid("missing directory branch child"));
        }
        Ok((branch, left, right))
    }

    pub(crate) fn children(&self) -> impl Iterator<Item = Child<'a>> {
        let mut remaining = self.records;
        core::iter::from_fn(move || {
            let (child, next) = parse_child(remaining)?;
            remaining = next;
            Some(child)
        })
    }

    pub(crate) fn fit(children: &[Child<'_>]) -> usize {
        let mut remaining = CRC - HEADER;
        children
            .iter()
            .take_while(|child| {
                let length = PREFIX + child.lower.name.len();
                if length > remaining {
                    return false;
                }
                remaining -= length;
                true
            })
            .count()
    }

    pub(crate) fn encode(
        page: &mut Page,
        index: Index,
        geometry: Geometry,
        address: u64,
        level: u8,
        children: &[Child<'_>],
    ) -> Result<(), Invalid> {
        if !(1..=(CRC - HEADER) / PREFIX).contains(&children.len()) {
            return Err(Invalid("invalid namespace branch child count"));
        }
        if !geometry.contains_page(address) || !(1..=MAX_LEVEL).contains(&level) {
            return Err(Invalid("invalid namespace branch header"));
        }
        page.fill(0);
        page[..8].copy_from_slice(MAGIC);
        page[8..16].copy_from_slice(&address.to_le_bytes());
        page[16] = level;
        page[17] = index as u8;
        page[18..20].copy_from_slice(&(children.len() as u16).to_le_bytes());
        let mut offset = HEADER;
        let mut previous = None;
        for &child in children {
            if previous.is_some_and(|key| key >= child.lower) {
                return Err(Invalid("invalid namespace branch child"));
            }
            if !valid_child(child, index, geometry, address)
                || offset + PREFIX + child.lower.name.len() > CRC
            {
                return Err(Invalid("namespace branch child does not fit"));
            }
            page[offset..offset + 8].copy_from_slice(&child.lower.number.to_le_bytes());
            page[offset + 8..offset + 16].copy_from_slice(&child.address.to_le_bytes());
            page[offset + 16] = child.lower.name.len() as u8;
            let end = offset + PREFIX + child.lower.name.len();
            page[offset + PREFIX..end].copy_from_slice(child.lower.name);
            offset = end;
            previous = Some(child.lower);
        }
        let checksum = crc32(&page[..CRC]);
        page[CRC..].copy_from_slice(&checksum.to_le_bytes());
        Ok(())
    }
}

/// A child reference located in an already decoded namespace branch.
#[derive(Clone, Copy)]
pub(crate) struct BranchChildSlot {
    pub address: u64,
    #[allow(dead_code, reason = "used by the indexed kernel writer")]
    pub first: bool,
    offset: usize,
    name_len: usize,
    records_end: usize,
}

#[allow(dead_code, reason = "used by the indexed kernel writer")]
impl Branch<'_> {
    pub(crate) fn named_child_slot(&self, target: Key<'_>) -> Option<BranchChildSlot> {
        let mut remaining = self.records;
        let mut selected = None;
        while let Some((child, next)) = parse_child(remaining) {
            if child.lower > target {
                break;
            }
            let offset = HEADER + self.records.len() - remaining.len();
            selected = Some(BranchChildSlot {
                address: child.address,
                first: offset == HEADER,
                offset,
                name_len: child.lower.name.len(),
                records_end: HEADER + self.records.len(),
            });
            remaining = next;
        }
        selected
    }

    // Inode branch keys have no name bytes, so their rows are fixed width.
    pub(crate) fn inode_child_slot(&self, number: u64) -> Option<(u64, BranchChildSlot)> {
        let (rows, remainder) = self.records.as_chunks::<PREFIX>();
        if !remainder.is_empty() {
            return None;
        }
        let index = rows.partition_point(|row| u64_at(row, 0) <= number).checked_sub(1)?;
        let row = &rows[index];
        Some((u64_at(row, 0), BranchChildSlot {
            address: u64_at(row, 8),
            first: index == 0,
            offset: HEADER + index * PREFIX,
            name_len: 0,
            records_end: HEADER + self.records.len(),
        }))
    }
}

/// Check worst-case branch growth before any replacement pages are reserved.
#[allow(dead_code, reason = "used by the indexed kernel writer")]
pub(crate) fn directory_children_fit(edits: &[(BranchChildSlot, u64, Option<Key<'_>>)]) -> bool {
    let Some((first, _, _)) = edits.first() else { return false };
    let growth: usize = edits.iter().map(|(slot, _, lower)| {
        lower.map_or(0, |key| key.name.len().saturating_sub(slot.name_len))
    }).sum();
    first.records_end + growth <= CRC
}

/// Replace child pointers in a namespace branch already checked by the caller.
#[allow(dead_code, reason = "used by the indexed kernel writer")]
pub(crate) fn retarget_namespace_children(
    page: &mut Page,
    geometry: Geometry,
    old_address: u64,
    new_address: u64,
    edits: &[(BranchChildSlot, u64, Option<Key<'_>>)],
) -> Result<(), Invalid> {
    if u64_at(page, 8) != old_address || !geometry.contains_page(new_address)
        || new_address == old_address || !(1..=2).contains(&edits.len())
    {
        return Err(Invalid("invalid namespace path reservation"));
    }
    if let [left, right] = edits {
        if left.0.offset >= right.0.offset {
            return Err(Invalid("unordered namespace child edits"));
        }
    }
    if !directory_children_fit(edits) {
        return Err(Invalid("no room for directory separator growth"));
    }
    // Resizing a row shifts later rows. Work right to left so the decoded
    // offsets for the remaining edits stay valid.
    let mut records_end = edits[0].0.records_end;
    for &(slot, new_child, lower) in edits.iter().rev() {
        if !geometry.contains_page(new_child) || new_address == new_child {
            return Err(Invalid("invalid namespace child reservation"));
        }
        if u64_at(page, slot.offset + 8) != slot.address {
            return Err(Invalid("namespace path child changed"));
        }
        if let Some(lower) = lower {
            let length = lower.name.len();
            page[slot.offset..slot.offset + 8].copy_from_slice(&lower.number.to_le_bytes());
            let name = slot.offset + PREFIX;
            if length < slot.name_len {
                let shrink = slot.name_len - length;
                for source in name + slot.name_len..records_end {
                    page[source - shrink] = page[source];
                }
                let end = records_end - shrink;
                page[end..records_end].fill(0);
                records_end = end;
            } else if length > slot.name_len {
                let growth = length - slot.name_len;
                for source in (name + slot.name_len..records_end).rev() {
                    page[source + growth] = page[source];
                }
                records_end += growth;
            }
            page[slot.offset + 16] = length as u8;
            page[name..name + length].copy_from_slice(lower.name);
        }
        page[slot.offset + 8..slot.offset + 16].copy_from_slice(&new_child.to_le_bytes());
    }
    page[8..16].copy_from_slice(&new_address.to_le_bytes());
    let checksum = crc32(&page[..CRC]);
    page[CRC..].copy_from_slice(&checksum.to_le_bytes());
    Ok(())
}

#[derive(Clone, Copy)]
struct Reference<'a> {
    address: u64,
    level: Option<u8>,
    lower: Option<Key<'a>>,
    upper: Option<Key<'a>>,
}

impl Reference<'_> {
    fn validate_leaf<'a>(self, mut keys: impl DoubleEndedIterator<Item = Key<'a>>) -> Result<(), Invalid> {
        let first = keys.next().ok_or(Invalid("empty namespace page"))?;
        self.validate_bounds(first, keys.next_back().unwrap_or(first))
    }

    fn validate_bounds(self, first: Key<'_>, last: Key<'_>) -> Result<(), Invalid> {
        if self.lower.is_some_and(|bound| first != bound)
            || self.upper.is_some_and(|bound| last >= bound)
        {
            return Err(Invalid("namespace page outside its key range"));
        }
        Ok(())
    }
}

#[allow(dead_code, reason = "decoded records are consumed by the kernel namespace loader")]
pub(crate) enum DecodedLeaf<'a> {
    Inode(InodeLeaf<'a>),
    Directory(DirectoryLeaf<'a>),
    Attribute,
    Cached(core::ops::Range<usize>),
}

pub(crate) struct CachedSubtree<'a> {
    pub first: Key<'a>,
    pub last: Key<'a>,
    pub rows: core::ops::Range<usize>,
}

/// Walk ordered leaves with one caller-supplied page per level. The visitor
/// accounts for ownership of every page, including branches (leaf is None).
pub(crate) fn walk<E: From<Invalid>>(
    root: u64,
    index: Index,
    geometry: Geometry,
    scratch: &mut [Page],
    read: impl FnMut(u64, &mut Page) -> Result<(), E>,
    mut visit: impl FnMut(u64, Option<&Page>) -> Result<(), E>,
) -> Result<(), E> {
    walk_selected(root, index, geometry, None, scratch, read, |_, _, _| None, |address, _, leaf| {
        visit(address, leaf.map(|(page, _)| page))
    })
}

/// Visit branches before their children with the verified level of each node.
/// A cached subtree replaces the visits for all its descendants.
#[allow(dead_code, reason = "used by the kernel namespace loader")]
pub(crate) fn walk_nodes<'cache, E: From<Invalid>>(
    root: u64,
    index: Index,
    geometry: Geometry,
    scratch: &mut [Page],
    read: impl FnMut(u64, &mut Page) -> Result<(), E>,
    cached: impl FnMut(u64, u8, Key<'_>) -> Option<CachedSubtree<'cache>>,
    mut visit: impl FnMut(u64, u8, Option<DecodedLeaf<'_>>) -> Result<(), E>,
) -> Result<(), E> {
    walk_selected(root, index, geometry, None, scratch, read, cached, |address, level, leaf| {
        visit(address, level, leaf.map(|(_, decoded)| decoded))
    })
}

/// Read directory leaves whose key ranges may contain entries for `parent`.
#[allow(dead_code, reason = "used by the offline directory listing tool")]
pub(crate) fn walk_directory<E: From<Invalid>>(
    root: u64,
    geometry: Geometry,
    parent: u64,
    scratch: &mut [Page],
    read: impl FnMut(u64, &mut Page) -> Result<(), E>,
    mut visit: impl FnMut(u64, &Page) -> Result<(), E>,
) -> Result<(), E> {
    walk_selected(
        root,
        Index::Directory,
        geometry,
        Some(Selection::Number(parent)),
        scratch,
        read,
        |_, _, _| None,
        |address, _, leaf| leaf.map_or(Ok(()), |(page, _)| visit(address, page)),
    )
}

/// Visit attribute leaves whose key ranges may contain records for this inode.
#[allow(dead_code, reason = "used by the kernel xattr reader")]
pub(crate) fn walk_attributes<E: From<Invalid>>(
    root: u64,
    geometry: Geometry,
    inode: u64,
    name: Option<&[u8]>,
    scratch: &mut [Page],
    read: impl FnMut(u64, &mut Page) -> Result<(), E>,
    mut visit: impl FnMut(u64, &Page) -> Result<(), E>,
) -> Result<(), E> {
    let selection = name.map_or(Selection::Number(inode), |name| {
        Selection::Exact(Key { number: inode, name })
    });
    walk_selected(root, Index::Attribute, geometry, Some(selection), scratch, read, |_, _, _| None,
        |address, _, leaf| leaf.map_or(Ok(()), |(page, _)| visit(address, page)))
}

#[derive(Clone, Copy)]
enum Selection<'a> {
    Number(u64),
    Exact(Key<'a>),
}

fn walk_selected<'cache, E: From<Invalid>>(
    root: u64,
    index: Index,
    geometry: Geometry,
    selection: Option<Selection<'_>>,
    scratch: &mut [Page],
    mut read: impl FnMut(u64, &mut Page) -> Result<(), E>,
    mut cached: impl FnMut(u64, u8, Key<'_>) -> Option<CachedSubtree<'cache>>,
    mut visit: impl FnMut(u64, u8, Option<(&Page, DecodedLeaf<'_>)>) -> Result<(), E>,
) -> Result<(), E> {
    fn descend<'cache, E: From<Invalid>>(
        reference: Reference<'_>,
        index: Index,
        geometry: Geometry,
        selection: Option<Selection<'_>>,
        scratch: &mut [Page],
        read: &mut impl FnMut(u64, &mut Page) -> Result<(), E>,
        cached: &mut impl FnMut(u64, u8, Key<'_>) -> Option<CachedSubtree<'cache>>,
        visit: &mut impl FnMut(u64, u8, Option<(&Page, DecodedLeaf<'_>)>) -> Result<(), E>,
    ) -> Result<(), E> {
        if !geometry.contains_page(reference.address) {
            return Err(Invalid("namespace page outside volume").into());
        }
        let (page, remaining) = scratch
            .split_first_mut()
            .ok_or(Invalid("namespace walk scratch exhausted"))?;
        if let Some((level, lower)) = reference.level.zip(reference.lower) {
            if let Some(subtree) = cached(reference.address, level, lower) {
                reference.validate_bounds(subtree.first, subtree.last)?;
                return visit(reference.address, level, Some((page, DecodedLeaf::Cached(subtree.rows))));
            }
        }
        read(reference.address, page)?;
        if page.starts_with(MAGIC) {
            let branch = Branch::decode(page, index, geometry, reference.address)?;
            if reference.level.is_some_and(|level| level != branch.level) {
                return Err(Invalid("namespace branch level mismatch").into());
            }
            reference.validate_bounds(branch.first, branch.last)?;
            visit(reference.address, branch.level, None)?;
            let mut children = branch.children().peekable();
            while let Some(child) = children.next() {
                let upper = children.peek().map(|next| next.lower).or(reference.upper);
                match selection {
                    Some(Selection::Exact(key)) => {
                        if child.lower > key {
                            break;
                        }
                        if upper.is_some_and(|upper| upper <= key) {
                            continue;
                        }
                    }
                    Some(Selection::Number(number)) => {
                        if child.lower.number > number {
                            break;
                        }
                        // The preceding child can contain earlier names of this inode.
                        if upper.is_some_and(|upper| upper.number < number) {
                            continue;
                        }
                    }
                    None => {}
                }
                descend(
                    Reference {
                        address: child.address,
                        level: Some(branch.level - 1),
                        lower: Some(child.lower),
                        upper,
                    },
                    index,
                    geometry,
                    selection,
                    remaining,
                    read,
                    cached,
                    visit,
                )?;
            }
        } else {
            if reference.level.is_some_and(|level| level != 0) {
                return Err(Invalid("namespace leaf level mismatch").into());
            }
            let decoded = match index {
                Index::Inode => {
                    let leaf = InodeLeaf::decode(
                        page,
                        reference.address,
                        geometry.start,
                        geometry.capacity,
                    )
                    .map_err(|_| Invalid("invalid inode index leaf"))?;
                    reference.validate_leaf(leaf.records().map(|inode| Key {
                        number: inode.number,
                        name: &[],
                    }))?;
                    DecodedLeaf::Inode(leaf)
                }
                Index::Directory => {
                    let leaf = DirectoryLeaf::decode(
                        page,
                        reference.address,
                        geometry.start,
                        geometry.capacity,
                    )
                    .map_err(|_| Invalid("invalid directory index leaf"))?;
                    reference.validate_leaf(leaf.records().map(|entry| Key {
                        number: entry.parent,
                        name: entry.name,
                    }))?;
                    DecodedLeaf::Directory(leaf)
                }
                Index::Attribute => {
                    let leaf = AttributeLeaf::decode(page, reference.address, geometry)
                        .ok_or(Invalid("invalid attribute index leaf"))?;
                    reference.validate_leaf(leaf.records().map(|entry| Key {
                        number: entry.inode,
                        name: entry.name,
                    }))?;
                    DecodedLeaf::Attribute
                }
            };
            visit(reference.address, 0, Some((page, decoded)))?;
        }
        Ok(())
    }
    if root != 0 {
        descend(
            Reference {
                address: root,
                level: None,
                lower: None,
                upper: None,
            },
            index,
            geometry,
            selection,
            scratch,
            &mut read,
            &mut cached,
            &mut visit,
        )?;
    }
    Ok(())
}

/// Copy the inode leaf and its ancestors into unused, aligned blocks
/// outside both retained checkpoints.
pub(crate) fn update_inode<E: From<Invalid>>(
    root: u64,
    geometry: Geometry,
    number: u64,
    mut edit: impl FnMut(&mut super::inode_page::InodeRecord),
    scratch: &mut [Page],
    mut read: impl FnMut(u64, &mut Page) -> Result<(), E>,
    mut reserve: impl FnMut() -> Result<u64, E>,
    mut write: impl FnMut(u64, &Page) -> Result<(), E>,
) -> Result<Option<u64>, E> {
    struct Update {
        geometry: Geometry,
        number: u64,
    }

    fn descend<E: From<Invalid>>(
        reference: Reference<'_>,
        update: &Update,
        edit: &mut impl FnMut(&mut super::inode_page::InodeRecord),
        scratch: &mut [Page],
        read: &mut impl FnMut(u64, &mut Page) -> Result<(), E>,
        reserve: &mut impl FnMut() -> Result<u64, E>,
        write: &mut impl FnMut(u64, &Page) -> Result<(), E>,
    ) -> Result<Option<u64>, E> {
        let geometry = update.geometry;
        let (page, remaining) = scratch
            .split_first_mut()
            .ok_or(Invalid("inode update scratch exhausted"))?;
        read(reference.address, page)?;
        if page.starts_with(MAGIC) {
            let branch = Branch::decode(page, Index::Inode, geometry, reference.address)?;
            if reference.level.is_some_and(|level| level != branch.level) {
                return Err(Invalid("inode branch level mismatch").into());
            }
            reference.validate_bounds(branch.first, branch.last)?;
            let Some((lower, child)) = branch.inode_child_slot(update.number) else {
                return Ok(None);
            };
            let next_row = child.offset - HEADER + PREFIX;
            let upper = branch.records.get(next_row..next_row + 8)
                .map(|row| Key { number: u64_at(row, 0), name: &[] });
            let Some(updated) = descend(
                Reference {
                    address: child.address,
                    level: Some(branch.level - 1),
                    lower: Some(Key { number: lower, name: &[] }),
                    upper: upper.or(reference.upper),
                },
                update,
                edit,
                remaining,
                read,
                reserve,
                write,
            )?
            else {
                return Ok(None);
            };
            let pointer = child.offset + 8;
            page[pointer..pointer + 8].copy_from_slice(&updated.to_le_bytes());
        } else {
            if reference.level.is_some_and(|level| level != 0) {
                return Err(Invalid("inode leaf level mismatch").into());
            }
            if !super::inode_page::update_record(
                page,
                reference.address,
                geometry.start,
                geometry.capacity,
                update.number,
                |leaf| reference.validate_leaf(leaf.records().map(|inode| Key {
                    number: inode.number,
                    name: &[],
                })).is_ok(),
                edit,
            )
            .map_err(|_| Invalid("invalid inode record update"))?
            {
                return Ok(None);
            }
        }
        let address = reserve()?;
        if !geometry.contains_page(address) || address == reference.address {
            return Err(Invalid("invalid inode page reservation").into());
        }
        page[8..16].copy_from_slice(&address.to_le_bytes());
        let checksum = crc32(&page[..CRC]);
        page[CRC..].copy_from_slice(&checksum.to_le_bytes());
        write(address, page)?;
        Ok(Some(address))
    }

    if !geometry.contains_page(root) {
        return Err(Invalid("inode root outside volume").into());
    }
    descend(
        Reference {
            address: root,
            level: None,
            lower: None,
            upper: None,
        },
        &Update { geometry, number },
        &mut edit,
        scratch,
        &mut read,
        &mut reserve,
        &mut write,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::directory_page::DirectoryRecord;

    #[test]
    fn retargeting_an_inode_child_preserves_its_separator_and_siblings() {
        let start = 8192;
        let address = |block| start + block * PAGE_SIZE as u64;
        let geometry = Geometry::new(start, address(6), 0).unwrap();
        let mut children = [10, 20, 40].map(|number| Child {
            lower: Key { number, name: &[] },
            address: address(number / 20),
        });
        let mut page = [0; PAGE_SIZE];
        Branch::encode(&mut page, Index::Inode, geometry, address(3), 1, &children).unwrap();
        let branch = Branch::decode(&page, Index::Inode, geometry, address(3)).unwrap();
        assert!(branch.inode_child_slot(9).is_none());
        assert_eq!(branch.inode_child_slot(10).unwrap().0, 10);
        assert_eq!(branch.inode_child_slot(40).unwrap().0, 40);
        let (number, slot) = branch.inode_child_slot(39).unwrap();
        assert_eq!(number, 20);
        retarget_namespace_children(&mut page, geometry, address(3), address(4),
            &[(slot, address(5), None)]).unwrap();
        children[1].address = address(5);
        let branch = Branch::decode(&page, Index::Inode, geometry, address(4)).unwrap();
        assert!(branch.children().eq(children));
    }

    #[test]
    fn inode_update_checks_the_next_separator_before_writing() {
        use crate::inode_page::InodeRecord;

        let start = 8192;
        let root = start + PAGE_SIZE as u64;
        let next = root + PAGE_SIZE as u64;
        let geometry = Geometry::new(start, next + PAGE_SIZE as u64, 0).unwrap();
        let inode = InodeRecord {
            number: 2, size: 0, allocated: 0, uid: 0, gid: 0, links: 1,
            mode: 0o100644, atime_ns: 0, mtime_ns: 0, ctime_ns: 0,
        };
        let mut leaf = [0; PAGE_SIZE];
        InodeLeaf::encode(&mut leaf, start, start, geometry.capacity,
            &[inode, InodeRecord { number: 5, ..inode }]).unwrap();
        let mut branch = [0; PAGE_SIZE];
        Branch::encode(&mut branch, Index::Inode, geometry, root, 1, &[
            Child { lower: Key { number: 2, name: &[] }, address: start },
            Child { lower: Key { number: 5, name: &[] }, address: next },
        ]).unwrap();
        let result = update_inode::<Invalid>(
            root, geometry, 2, |record| record.uid = 123,
            &mut [[0; PAGE_SIZE]; 2],
            |address, page| {
                *page = if address == root { branch } else { leaf };
                Ok(())
            },
            || panic!("out-of-range leaf reached reservation"),
            |_, _| panic!("out-of-range leaf reached write"),
        );
        assert!(result.is_err());
    }

    #[test]
    fn growing_a_directory_separator_preserves_following_children_and_checks_space() {
        let start = 8192;
        let root = start + 256 * PAGE_SIZE as u64;
        let successor = root + PAGE_SIZE as u64;
        let geometry = Geometry::new(start, successor + PAGE_SIZE as u64, 0).unwrap();
        let count = (CRC - HEADER) / (PREFIX + 1);
        let mut children: Vec<_> = (0..count).map(|index| Child {
            lower: Key { number: index as u64 + 1, name: b"a" },
            address: start + index as u64 * PAGE_SIZE as u64,
        }).collect();
        let mut page = [0; PAGE_SIZE];
        Branch::encode(&mut page, Index::Directory, geometry, root, 1, &children).unwrap();
        let (_, first, _) = Branch::decode_directory_routes(&page, geometry, root, children[0].lower, None).unwrap();
        let grown = Key { number: 1, name: b"a-longer-directory-separator" };
        let replacement = start + 255 * PAGE_SIZE as u64;
        assert!(!directory_children_fit(&[(first, replacement, Some(grown))]));
        let full = page;
        assert!(retarget_namespace_children(&mut page, geometry, root, successor,
            &[(first, replacement, Some(grown))]).is_err());
        assert_eq!(page, full);

        children.truncate(3);
        Branch::encode(&mut page, Index::Directory, geometry, root, 1, &children).unwrap();
        let (_, first, last) = Branch::decode_directory_routes(
            &page, geometry, root, children[0].lower, Some(children[2].lower),
        ).unwrap();
        let last = last.unwrap();
        assert_eq!(first.address, children[0].address);
        assert_eq!(last.address, children[2].address);
        let last_address = replacement - PAGE_SIZE as u64;
        retarget_namespace_children(&mut page, geometry, root, successor,
            &[(first, replacement, Some(grown)), (last, last_address, None)]).unwrap();
        children[0] = Child { lower: grown, address: replacement };
        children[2].address = last_address;
        let branch = Branch::decode(&page, Index::Directory, geometry, successor).unwrap();
        assert!(branch.children().eq(children));
    }

    #[test]
    fn branches_walk_ordered_leaves_and_reject_mismatched_separators() {
        let start = 8192;
        let root = start + 2 * PAGE_SIZE as u64;
        let capacity = root + PAGE_SIZE as u64;
        let geometry = Geometry::new(start, capacity, 0).unwrap();
        let mut pages = [[0; PAGE_SIZE]; 3];
        for (index, name) in [b"alpha".as_slice(), b"beta"].into_iter().enumerate() {
            let address = start + index as u64 * PAGE_SIZE as u64;
            DirectoryLeaf::encode(
                &mut pages[index],
                address,
                start,
                capacity,
                &[DirectoryRecord {
                    parent: 1,
                    name,
                    inode: index as u64 + 2,
                }],
            )
            .unwrap();
        }
        let mut children = [
            Child {
                lower: Key {
                    number: 1,
                    name: b"alpha",
                },
                address: start,
            },
            Child {
                lower: Key {
                    number: 1,
                    name: b"beta",
                },
                address: start + PAGE_SIZE as u64,
            },
        ];
        let run = |pages: &[Page; 3]| {
            let mut nodes = Vec::new();
            walk(
                root,
                Index::Directory,
                geometry,
                &mut [[0; PAGE_SIZE]; 3],
                |address, page| {
                    *page = pages[((address - start) / PAGE_SIZE as u64) as usize];
                    Ok::<_, Invalid>(())
                },
                |address, leaf| {
                    nodes.push((address, leaf.is_some()));
                    Ok(())
                },
            )?;
            Ok::<_, Invalid>(nodes)
        };
        Branch::encode(
            &mut pages[2],
            Index::Directory,
            geometry,
            root,
            1,
            &children,
        )
        .unwrap();
        assert_eq!(
            run(&pages).unwrap(),
            [
                (root, false),
                (start, true),
                (start + PAGE_SIZE as u64, true)
            ]
        );
        for (parent, expected_reads) in [(0, 1), (1, 3)] {
            let mut reads = 0;
            let mut leaves = 0;
            walk_directory(
                root,
                geometry,
                parent,
                &mut [[0; PAGE_SIZE]; 3],
                |address, page| {
                    reads += 1;
                    *page = pages[((address - start) / PAGE_SIZE as u64) as usize];
                    Ok::<_, Invalid>(())
                },
                |_, _| {
                    leaves += 1;
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(reads, expected_reads);
            assert_eq!(leaves, expected_reads - 1);
        }
        Branch::encode(
            &mut pages[2],
            Index::Directory,
            geometry,
            root,
            2,
            &children,
        )
        .unwrap();
        assert!(run(&pages).is_err());
        children[1].lower.name = b"b";
        Branch::encode(
            &mut pages[2],
            Index::Directory,
            geometry,
            root,
            1,
            &children,
        )
        .unwrap();
        assert!(run(&pages).is_err());
        for name in [b"alpha", b"aardvark".as_slice()] {
            children[1].lower.name = name;
            assert!(Branch::encode(
                &mut pages[2],
                Index::Directory,
                geometry,
                root,
                1,
                &children,
            )
            .is_err());
        }
    }
}
