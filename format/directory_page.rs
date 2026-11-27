// SPDX-License-Identifier: GPL-2.0-only

//! Slotted directory leaves ordered by parent inode number and raw name.

use crate::{
    extent_wire::{Geometry, PAGE_SIZE},
    format::crc32,
    slotted_leaf::{u16_at, SlottedLeaf, CRC, HEADER, SLOT},
};

const MAGIC: &[u8; 8] = b"CFSDIR01";
const PREFIX: usize = 18;
pub(crate) const MAX_RECORDS: usize = (CRC - HEADER) / (SLOT + PREFIX + 1);
pub const NAME_MAX: usize = 255;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DirectoryRecord<'a> {
    pub parent: u64,
    pub name: &'a [u8],
    pub inode: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidDirectoryPage;

impl<'a> DirectoryRecord<'a> {
    pub(crate) fn key(self) -> (u64, &'a [u8]) {
        (self.parent, self.name)
    }

    fn valid(self) -> bool {
        self.parent != 0
            && self.inode > 1
            && self.parent != self.inode
            && !self.name.is_empty()
            && self.name.len() <= NAME_MAX
            && self.name != b"."
            && self.name != b".."
            && !self.name.iter().any(|&byte| byte == 0 || byte == b'/')
    }
}

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn record(bytes: &[u8]) -> DirectoryRecord<'_> {
    DirectoryRecord {
        parent: u64_at(bytes, 0),
        inode: u64_at(bytes, 8),
        name: &bytes[PREFIX..PREFIX + u16_at(bytes, 16)],
    }
}

pub struct DirectoryLeaf<'a> {
    slots: SlottedLeaf<'a>,
}

impl<'a> DirectoryLeaf<'a> {
    pub fn decode(
        page: &'a [u8; PAGE_SIZE],
        address: u64,
        data_start: u64,
        capacity: u64,
    ) -> Result<Self, InvalidDirectoryPage> {
        let geometry = Geometry::new(data_start, capacity, 0).map_err(|_| InvalidDirectoryPage)?;
        let mut previous = None;
        let slots = SlottedLeaf::decode(page, MAGIC, address, geometry, PREFIX + 1, |bytes| {
            bytes.get(..PREFIX)?;
            let length = PREFIX + u16_at(bytes, 16);
            let entry = record(bytes.get(..length)?);
            if !entry.valid() || previous.is_some_and(|old| old >= entry.key()) {
                return None;
            }
            previous = Some(entry.key());
            Some(length)
        })
        .ok_or(InvalidDirectoryPage)?;
        Ok(Self { slots })
    }

    fn entry(&self, index: usize) -> DirectoryRecord<'a> {
        record(self.slots.row(index))
    }

    pub fn lookup(&self, parent: u64, name: &[u8]) -> Option<u64> {
        let mut left = 0;
        let mut right = self.slots.count();
        while left < right {
            let mid = left + (right - left) / 2;
            let entry = self.entry(mid);
            match entry.key().cmp(&(parent, name)) {
                core::cmp::Ordering::Less => left = mid + 1,
                core::cmp::Ordering::Greater => right = mid,
                core::cmp::Ordering::Equal => return Some(entry.inode),
            }
        }
        None
    }

    pub fn records(&self) -> impl DoubleEndedIterator + ExactSizeIterator<Item = DirectoryRecord<'a>> + '_ {
        (0..self.slots.count()).map(|index| self.entry(index))
    }

    pub(crate) fn fit(records: &[DirectoryRecord<'_>]) -> usize {
        let mut remaining = CRC - HEADER;
        records
            .iter()
            .take_while(|entry| {
                let length = SLOT + PREFIX + entry.name.len();
                if length > remaining {
                    return false;
                }
                remaining -= length;
                true
            })
            .count()
    }

    pub fn encode(
        page: &mut [u8; PAGE_SIZE],
        address: u64,
        data_start: u64,
        capacity: u64,
        records: &[DirectoryRecord<'_>],
    ) -> Result<(), InvalidDirectoryPage> {
        if !(1..=MAX_RECORDS).contains(&records.len()) {
            return Err(InvalidDirectoryPage);
        }
        page.fill(0);
        page[..8].copy_from_slice(MAGIC);
        page[8..16].copy_from_slice(&address.to_le_bytes());
        page[16..18].copy_from_slice(&(records.len() as u16).to_le_bytes());
        let mut offset = HEADER + records.len() * SLOT;
        for (index, entry) in records.iter().enumerate() {
            if !entry.valid() || entry.name.len() > CRC.saturating_sub(offset + PREFIX) {
                return Err(InvalidDirectoryPage);
            }
            let slot = HEADER + index * SLOT;
            page[slot..slot + SLOT].copy_from_slice(&(offset as u16).to_le_bytes());
            page[offset..offset + 8].copy_from_slice(&entry.parent.to_le_bytes());
            page[offset + 8..offset + 16].copy_from_slice(&entry.inode.to_le_bytes());
            page[offset + 16..offset + PREFIX]
                .copy_from_slice(&(entry.name.len() as u16).to_le_bytes());
            let end = offset + PREFIX + entry.name.len();
            page[offset + PREFIX..end].copy_from_slice(entry.name);
            offset = end;
        }
        let checksum = crc32(&page[..CRC]);
        page[CRC..].copy_from_slice(&checksum.to_le_bytes());
        DirectoryLeaf::decode(page, address, data_start, capacity)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: u64 = 8192;
    const SIZE: u64 = 65536;

    #[test]
    fn names_are_parent_relative_and_preserve_raw_bytes() {
        let long = [0xff; NAME_MAX];
        let records = [
            DirectoryRecord {
                parent: 1,
                inode: 2,
                name: b"subdir",
            },
            DirectoryRecord {
                parent: 1,
                inode: 3,
                name: &long,
            },
            DirectoryRecord {
                parent: 2,
                inode: 4,
                name: &long,
            },
        ];
        let mut page = [0; PAGE_SIZE];
        DirectoryLeaf::encode(&mut page, START, START, SIZE, &records).unwrap();
        let leaf = DirectoryLeaf::decode(&page, START, START, SIZE).unwrap();
        assert_eq!(leaf.records().collect::<Vec<_>>(), records);
        assert_eq!(leaf.lookup(1, &long), Some(3));
        assert_eq!(leaf.lookup(2, &long), Some(4));
        assert_eq!(leaf.lookup(3, &long), None);
    }

    #[test]
    fn rejects_duplicate_names_invalid_components_and_corrupt_slots() {
        let valid = DirectoryRecord {
            parent: 1,
            inode: 2,
            name: b"valid",
        };
        let mut page = [0; PAGE_SIZE];
        assert!(DirectoryLeaf::encode(&mut page, START, START, SIZE, &[valid, valid]).is_err());
        for name in [b".".as_slice(), b"..", b"a/b", b"a\0b"] {
            let invalid = DirectoryRecord { name, ..valid };
            assert!(DirectoryLeaf::encode(&mut page, START, START, SIZE, &[invalid]).is_err());
        }
        DirectoryLeaf::encode(&mut page, START, START, SIZE, &[valid]).unwrap();
        page[HEADER] ^= 1;
        let checksum = crc32(&page[..CRC]);
        page[CRC..].copy_from_slice(&checksum.to_le_bytes());
        assert!(DirectoryLeaf::decode(&page, START, START, SIZE).is_err());

        DirectoryLeaf::encode(&mut page, START, START, SIZE, &[valid]).unwrap();
        page[CRC - 1] = 1;
        let checksum = crc32(&page[..CRC]);
        page[CRC..].copy_from_slice(&checksum.to_le_bytes());
        assert!(DirectoryLeaf::decode(&page, START, START, SIZE).is_err());
    }
}
