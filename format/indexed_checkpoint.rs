// SPDX-License-Identifier: GPL-2.0-only

//! Checkpoint slot for the paged format with separate namespace indexes.

use crate::{
    extent_wire::{Geometry, PAGE_SIZE},
    format::crc32,
    paged_wire::DATA_START,
};

pub const MAGIC: &[u8; 8] = b"CFSPG002";
const CRC: usize = PAGE_SIZE - 4;
const FIELDS_END: usize = 72;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IndexedCheckpoint {
    pub uuid: [u8; 16],
    pub capacity: u64,
    pub sequence: u64,
    pub inode_root: u64,
    pub directory_root: u64,
    pub extent_root: u64,
    /// Next never-issued inode number. Inode 1 is the root directory.
    pub next_inode: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidIndexedCheckpoint;

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

impl IndexedCheckpoint {
    pub fn slot_offset(&self) -> u64 {
        (self.sequence % 2) * PAGE_SIZE as u64
    }

    fn validate(self, device_capacity: u64) -> Result<(), InvalidIndexedCheckpoint> {
        if self.uuid == [0; 16]
            || self.capacity > device_capacity
            || !self.capacity.is_multiple_of(PAGE_SIZE as u64)
            || self.next_inode < 2
        {
            return Err(InvalidIndexedCheckpoint);
        }
        let geometry = Geometry::new(DATA_START, self.capacity, self.sequence)
            .map_err(|_| InvalidIndexedCheckpoint)?;
        let (inode, dir, extents) = (self.inode_root, self.directory_root, self.extent_root);
        if !geometry.contains_page(inode)
            || (dir != 0 && (!geometry.contains_page(dir) || dir == inode))
            || (extents != 0
                && (!geometry.contains_page(extents) || extents == inode || extents == dir))
        {
            return Err(InvalidIndexedCheckpoint);
        }
        Ok(())
    }

    pub fn encode(self, page: &mut [u8; PAGE_SIZE]) -> Result<(), InvalidIndexedCheckpoint> {
        self.validate(self.capacity)?;
        page.fill(0);
        page[..8].copy_from_slice(MAGIC);
        page[8..24].copy_from_slice(&self.uuid);
        let fields = [
            self.capacity,
            self.sequence,
            self.inode_root,
            self.directory_root,
            self.extent_root,
            self.next_inode,
        ];
        for (wire, value) in page[24..FIELDS_END].chunks_exact_mut(8).zip(fields) {
            wire.copy_from_slice(&value.to_le_bytes());
        }
        let checksum = crc32(&page[..CRC]);
        page[CRC..].copy_from_slice(&checksum.to_le_bytes());
        Ok(())
    }

    pub fn decode(
        page: &[u8; PAGE_SIZE],
        offset: u64,
        device_capacity: u64,
    ) -> Result<Self, InvalidIndexedCheckpoint> {
        if &page[..8] != MAGIC
            || page[FIELDS_END..CRC].iter().any(|&byte| byte != 0)
            || u32::from_le_bytes(page[CRC..].try_into().unwrap()) != crc32(&page[..CRC])
        {
            return Err(InvalidIndexedCheckpoint);
        }
        let checkpoint = Self {
            uuid: page[8..24].try_into().unwrap(),
            capacity: u64_at(page, 24),
            sequence: u64_at(page, 32),
            inode_root: u64_at(page, 40),
            directory_root: u64_at(page, 48),
            extent_root: u64_at(page, 56),
            next_inode: u64_at(page, 64),
        };
        if checkpoint.slot_offset() != offset {
            return Err(InvalidIndexedCheckpoint);
        }
        checkpoint.validate(device_capacity)?;
        Ok(checkpoint)
    }
}

/// A header-level selection. Callers also validate all reachable index pages.
#[derive(Debug, Eq, PartialEq)]
pub struct IndexedCheckpoints {
    pub current: IndexedCheckpoint,
    pub previous: Option<IndexedCheckpoint>,
    pub degraded: bool,
}

impl IndexedCheckpoints {
    pub fn load<E: From<InvalidIndexedCheckpoint>>(
        device_capacity: u64,
        scratch: &mut [u8; PAGE_SIZE],
        mut read: impl FnMut(u64, &mut [u8; PAGE_SIZE]) -> Result<(), E>,
    ) -> Result<Self, E> {
        read(0, scratch)?;
        let left = IndexedCheckpoint::decode(scratch, 0, device_capacity).ok();
        let right_offset = PAGE_SIZE as u64;
        read(right_offset, scratch)?;
        let right_blank = scratch.iter().all(|&byte| byte == 0);
        let right = IndexedCheckpoint::decode(scratch, right_offset, device_capacity).ok();
        match (left, right) {
            (Some(left), Some(right)) => {
                let (previous, current) = if left.sequence < right.sequence {
                    (left, right)
                } else {
                    (right, left)
                };
                if previous.uuid != current.uuid
                    || previous.sequence.checked_add(1) != Some(current.sequence)
                    || previous.capacity > current.capacity
                    || previous.next_inode > current.next_inode
                {
                    return Err(InvalidIndexedCheckpoint.into());
                }
                Ok(Self {
                    current,
                    previous: Some(previous),
                    degraded: false,
                })
            }
            (Some(current), None) | (None, Some(current)) => Ok(Self {
                current,
                previous: None,
                degraded: current.sequence != 0 || !right_blank,
            }),
            (None, None) => Err(InvalidIndexedCheckpoint.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: IndexedCheckpoint = IndexedCheckpoint {
        uuid: [7; 16],
        capacity: 65536,
        sequence: 0,
        inode_root: 8192,
        directory_root: 0,
        extent_root: 0,
        next_inode: 2,
    };

    fn load(pages: &[[u8; PAGE_SIZE]; 2]) -> Result<IndexedCheckpoints, InvalidIndexedCheckpoint> {
        IndexedCheckpoints::load(FIRST.capacity, &mut [0; PAGE_SIZE], |offset, page| {
            *page = pages[(offset / PAGE_SIZE as u64) as usize];
            Ok(())
        })
    }

    #[test]
    fn selects_all_roots_from_one_generation_after_a_torn_slot() {
        let next = IndexedCheckpoint {
            sequence: 1,
            inode_root: 12288,
            directory_root: 16384,
            extent_root: 20480,
            next_inode: 3,
            ..FIRST
        };
        let mut pages = [[0; PAGE_SIZE]; 2];
        FIRST.encode(&mut pages[0]).unwrap();
        assert!(!load(&pages).unwrap().degraded);
        next.encode(&mut pages[1]).unwrap();
        let selected = load(&pages).unwrap();
        assert_eq!((selected.current, selected.previous), (next, Some(FIRST)));
        pages[1][48] ^= 1;
        let selected = load(&pages).unwrap();
        assert_eq!(selected.current, FIRST);
        assert!(selected.degraded);
    }

    #[test]
    fn rejects_aliased_roots_wrong_slots_and_decreasing_inode_watermarks() {
        let mut pages = [[0; PAGE_SIZE]; 2];
        let alias = IndexedCheckpoint {
            directory_root: FIRST.inode_root,
            ..FIRST
        };
        assert!(alias.encode(&mut pages[0]).is_err());
        FIRST.encode(&mut pages[1]).unwrap();
        assert!(load(&pages).is_err());
        let earlier = IndexedCheckpoint {
            next_inode: 5,
            ..FIRST
        };
        earlier.encode(&mut pages[0]).unwrap();
        let next = IndexedCheckpoint {
            sequence: 1,
            ..FIRST
        };
        next.encode(&mut pages[1]).unwrap();
        assert!(load(&pages).is_err());
    }
}
