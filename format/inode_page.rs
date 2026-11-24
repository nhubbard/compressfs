// SPDX-License-Identifier: GPL-2.0-only

//! Fixed-width leaf pages for an inode index keyed by inode number.

use crate::{extent_wire::PAGE_SIZE, format::crc32};

const MAGIC: &[u8; 8] = b"CFSINO01";
const HEADER: usize = 32;
const ROW: usize = 48;
const CRC: usize = PAGE_SIZE - 4;
pub const MAX_RECORDS: usize = (CRC - HEADER) / ROW;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InodeRecord {
    pub number: u64,
    pub size: u64,
    pub allocated: u64,
    pub uid: u32,
    pub gid: u32,
    pub links: u32,
    pub mode: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidInodePage;

impl InodeRecord {
    fn valid(self) -> bool {
        if self.number == 0
            || self.size > crate::disk_v2::MAX_SIZE
            || !self.allocated.is_multiple_of(PAGE_SIZE as u64)
            || self.mode & 0o7000 != 0
        {
            return false;
        }
        match self.mode & 0o170000 {
            0o100000 => self.number != 1,
            0o040000 => self.size == 0 && self.allocated == 0 && self.links >= 2,
            _ => false,
        }
    }
}

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn record(row: &[u8; ROW]) -> InodeRecord {
    InodeRecord {
        number: u64_at(row, 0),
        size: u64_at(row, 8),
        allocated: u64_at(row, 16),
        uid: u32_at(row, 24),
        gid: u32_at(row, 28),
        links: u32_at(row, 32),
        mode: u16::from_le_bytes([row[36], row[37]]),
    }
}

pub struct InodeLeaf<'a> {
    rows: &'a [[u8; ROW]],
}

impl<'a> InodeLeaf<'a> {
    pub fn decode(
        page: &'a [u8; PAGE_SIZE],
        address: u64,
        data_start: u64,
        capacity: u64,
    ) -> Result<Self, InvalidInodePage> {
        let count = u32_at(page, 16) as usize;
        if &page[..8] != MAGIC
            || u64_at(page, 8) != address
            || data_start < PAGE_SIZE as u64
            || !data_start.is_multiple_of(PAGE_SIZE as u64)
            || address < data_start
            || !address.is_multiple_of(PAGE_SIZE as u64)
            || address
                .checked_add(PAGE_SIZE as u64)
                .is_none_or(|end| end > capacity)
            || !(1..=MAX_RECORDS).contains(&count)
            || u32_at(page, CRC) != crc32(&page[..CRC])
        {
            return Err(InvalidInodePage);
        }
        let end = HEADER + count * ROW;
        if page[20..HEADER]
            .iter()
            .chain(&page[end..CRC])
            .any(|&byte| byte != 0)
        {
            return Err(InvalidInodePage);
        }
        let (rows, _) = page[HEADER..end].as_chunks::<ROW>();
        let mut previous = 0;
        for row in rows {
            let inode = record(row);
            if inode.number <= previous
                || !inode.valid()
                || inode.allocated > capacity - data_start
                || row[38..].iter().any(|&byte| byte != 0)
            {
                return Err(InvalidInodePage);
            }
            previous = inode.number;
        }
        Ok(Self { rows })
    }

    pub fn lookup(&self, number: u64) -> Option<InodeRecord> {
        self.rows
            .binary_search_by_key(&number, |row| u64_at(row, 0))
            .ok()
            .map(|index| record(&self.rows[index]))
    }

    pub fn records(&self) -> impl ExactSizeIterator<Item = InodeRecord> + '_ {
        self.rows.iter().map(record)
    }

    pub fn encode(
        page: &mut [u8; PAGE_SIZE],
        address: u64,
        data_start: u64,
        capacity: u64,
        records: &[InodeRecord],
    ) -> Result<(), InvalidInodePage> {
        if !(1..=MAX_RECORDS).contains(&records.len()) {
            return Err(InvalidInodePage);
        }
        page.fill(0);
        page[..8].copy_from_slice(MAGIC);
        page[8..16].copy_from_slice(&address.to_le_bytes());
        page[16..20].copy_from_slice(&(records.len() as u32).to_le_bytes());
        for (row, inode) in page[HEADER..CRC].chunks_exact_mut(ROW).zip(records) {
            encode_record(row, *inode);
        }
        let checksum = crc32(&page[..CRC]);
        page[CRC..].copy_from_slice(&checksum.to_le_bytes());
        InodeLeaf::decode(page, address, data_start, capacity)?;
        Ok(())
    }
}

fn encode_record(row: &mut [u8], inode: InodeRecord) {
    row[..8].copy_from_slice(&inode.number.to_le_bytes());
    row[8..16].copy_from_slice(&inode.size.to_le_bytes());
    row[16..24].copy_from_slice(&inode.allocated.to_le_bytes());
    row[24..28].copy_from_slice(&inode.uid.to_le_bytes());
    row[28..32].copy_from_slice(&inode.gid.to_le_bytes());
    row[32..36].copy_from_slice(&inode.links.to_le_bytes());
    row[36..38].copy_from_slice(&inode.mode.to_le_bytes());
}

pub(crate) fn update_record(
    page: &mut [u8; PAGE_SIZE],
    address: u64,
    start: u64,
    capacity: u64,
    number: u64,
    edit: &mut impl FnMut(&mut InodeRecord),
) -> Result<bool, InvalidInodePage> {
    let leaf = InodeLeaf::decode(page, address, start, capacity)?;
    let Ok(index) = leaf
        .rows
        .binary_search_by_key(&number, |row| u64_at(row, 0))
    else {
        return Ok(false);
    };
    let mut inode = record(&leaf.rows[index]);
    edit(&mut inode);
    if inode.number != number || !inode.valid() || inode.allocated > capacity - start {
        return Err(InvalidInodePage);
    }
    let offset = HEADER + index * ROW;
    encode_record(&mut page[offset..offset + ROW], inode);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: u64 = 8192;
    const SIZE: u64 = 65536;
    const FILE: InodeRecord = InodeRecord {
        number: 2,
        size: 3,
        allocated: 4096,
        uid: 123,
        gid: 456,
        links: 1,
        mode: 0o100644,
    };

    #[test]
    fn inode_leaf_lookup_handles_sparse_keys_and_orphans() {
        let orphan = InodeRecord {
            number: u64::MAX - 1,
            links: 0,
            ..FILE
        };
        let mut page = [0; PAGE_SIZE];
        InodeLeaf::encode(&mut page, START, START, SIZE, &[FILE, orphan]).unwrap();
        let leaf = InodeLeaf::decode(&page, START, START, SIZE).unwrap();
        assert_eq!(leaf.records().collect::<Vec<_>>(), [FILE, orphan]);
        assert_eq!(leaf.lookup(orphan.number), Some(orphan));
        assert_eq!(leaf.lookup(3), None);
    }

    #[test]
    fn inode_leaf_rejects_duplicate_keys_and_rechecksummed_corruption() {
        let mut page = [0; PAGE_SIZE];
        assert!(InodeLeaf::encode(&mut page, START, START, SIZE, &[FILE, FILE]).is_err());
        InodeLeaf::encode(&mut page, START, START, SIZE, &[FILE]).unwrap();
        assert!(InodeLeaf::decode(&page, START + 4096, START, SIZE).is_err());
        page[HEADER + 38] = 1;
        let checksum = crc32(&page[..CRC]);
        page[CRC..].copy_from_slice(&checksum.to_le_bytes());
        assert!(InodeLeaf::decode(&page, START, START, SIZE).is_err());
    }
}
