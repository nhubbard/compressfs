// SPDX-License-Identifier: GPL-2.0-only

//! Experimental on-disk extent index reader.

use crate::format::{crc32, CHUNK, MAX_STORED};
use std::io;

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

/// Look up a chunk from a checkpoint's extent root using one page of scratch.
/// A zero root denotes an empty tree. The caller supplies the checkpoint's
/// sequence and the bounds of the metadata and payload allocation area.
pub fn lookup(
    mut root: u64,
    start: u64,
    capacity: u64,
    sequence: u64,
    target: Key,
    mut read: impl FnMut(u64, &mut [u8; PAGE_SIZE]) -> io::Result<()>,
) -> io::Result<Option<Extent>> {
    if start < PAGE_SIZE as u64 || start > capacity || !start.is_multiple_of(PAGE_SIZE as u64) {
        return Err(invalid("invalid extent tree geometry"));
    }
    if root == 0 {
        return Ok(None);
    }
    let mut page = [0; PAGE_SIZE];
    let (mut lower, mut upper, mut expected_level) = (None, None, None);
    loop {
        if !valid_offset(root, PAGE_SIZE as u64, start, capacity) {
            return Err(invalid("extent node outside volume"));
        }
        read(root, &mut page)?;
        let level = page[16];
        let width = if level == 0 { LEAF_ROW } else { BRANCH_ROW };
        let count = u32_at(&page, 20) as usize;
        if &page[..8] != MAGIC
            || u64_at(&page, 8) != root
            || level > MAX_LEVEL
            || expected_level.is_some_and(|expected| level != expected)
            || !(1..=(CRC_OFFSET - HEADER) / width).contains(&count)
            || page[17..20]
                .iter()
                .chain(&page[24..HEADER])
                .any(|&byte| byte != 0)
            || crc32(&page[..CRC_OFFSET]) != u32_at(&page, CRC_OFFSET)
        {
            return Err(invalid("invalid extent node header"));
        }
        let end = HEADER + count * width;
        if page[end..CRC_OFFSET].iter().any(|&byte| byte != 0) {
            return Err(invalid("invalid extent node padding"));
        }
        let mut previous = None;
        let mut child = None;
        let mut child_upper = None;
        let mut hit = None;
        for row in page[HEADER..end].chunks_exact(width) {
            let current = key(row);
            if current.0 == 0
                || previous.is_some_and(|old| old >= current)
                || (previous.is_none() && lower.is_some_and(|first| first != current))
                || upper.is_some_and(|limit| current >= limit)
            {
                return Err(invalid("invalid extent node key order or range"));
            }
            previous = Some(current);
            if level == 0 {
                let value = extent(row, start, capacity, sequence)?;
                if current == target {
                    hit = Some(value);
                }
            } else {
                let offset = u64_at(row, 16);
                if row[12..16] != [0; 4] || !valid_offset(offset, PAGE_SIZE as u64, start, capacity)
                {
                    return Err(invalid("invalid extent child pointer"));
                }
                if current <= target {
                    child = Some((current, offset));
                } else {
                    child_upper.get_or_insert(current);
                }
            }
        }
        if level == 0 {
            return Ok(hit);
        }
        let Some((first, offset)) = child else {
            return Ok(None);
        };
        root = offset;
        lower = Some(first);
        upper = child_upper.or(upper);
        expected_level = Some(level - 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
