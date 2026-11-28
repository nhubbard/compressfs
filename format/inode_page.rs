// SPDX-License-Identifier: GPL-2.0-only

//! Fixed-width leaf pages for an inode index keyed by inode number.

use crate::{extent_wire::PAGE_SIZE, format::crc32};

const LEGACY_MAGIC: &[u8; 8] = b"CFSINO01";
const MAGIC: &[u8; 8] = b"CFSINO02";
const HEADER: usize = 32;
const LEGACY_ROW: usize = 48;
const ROW: usize = 64;
const CRC: usize = PAGE_SIZE - 4;
pub const MAX_LINK_TARGET: usize = PAGE_SIZE - 1;

pub const MAX_RECORDS: usize = (CRC - HEADER) / ROW;
pub(crate) const MAX_LEGACY_RECORDS: usize = (CRC - HEADER) / LEGACY_ROW;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InodeRecord {
    pub number: u64,
    pub size: u64,
    pub allocated: u64,
    pub uid: u32,
    pub gid: u32,
    pub links: u32,
    pub mode: u16,
    pub atime_ns: i64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidInodePage;

impl InodeRecord {
    pub fn is_symlink(self) -> bool {
        self.mode & 0o170000 == 0o120000
    }

    pub fn symlink_extent_valid(self, chunk: u32, extent: crate::extent_wire::Extent) -> bool {
        chunk == 0
            && !extent.compressed()
            && u64::from(extent.stored) == self.size
            && u64::from(extent.logical) == self.size
            && u64::from(extent.visible) == self.size
    }

    fn valid(self) -> bool {
        if self.number == 0
            || self.size > crate::disk_v2::MAX_SIZE
            || !self.allocated.is_multiple_of(crate::extent_wire::PACKED_ALIGNMENT)
            || self.uid == u32::MAX
            || self.gid == u32::MAX
            || self.mode & 0o4000 != 0
        {
            return false;
        }
        match self.mode & 0o170000 {
            0o100000 => self.number != 1 && self.mode & 0o2000 == 0,
            0o040000 => self.size == 0 && self.allocated == 0 && self.links >= 2,
            0o120000 => {
                self.number != 1
                    && self.mode == 0o120777
                    && (1..=MAX_LINK_TARGET as u64).contains(&self.size)
                    && (self.allocated == PAGE_SIZE as u64
                        || self.allocated == self.size.next_multiple_of(crate::extent_wire::PACKED_ALIGNMENT))
            }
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

fn record(row: &[u8]) -> InodeRecord {
    let timestamp = |offset| {
        if row.len() == ROW {
            u64_at(row, offset) as i64
        } else {
            0
        }
    };
    InodeRecord {
        number: u64_at(row, 0),
        size: u64_at(row, 8),
        allocated: u64_at(row, 16),
        uid: u32_at(row, 24),
        gid: u32_at(row, 28),
        links: u32_at(row, 32),
        mode: u16::from_le_bytes([row[36], row[37]]),
        atime_ns: timestamp(40),
        mtime_ns: timestamp(48),
        ctime_ns: timestamp(56),
    }
}

pub struct InodeLeaf<'a> {
    rows: &'a [u8],
    row_size: usize,
}

impl<'a> InodeLeaf<'a> {
    pub fn decode(
        page: &'a [u8; PAGE_SIZE],
        address: u64,
        data_start: u64,
        capacity: u64,
    ) -> Result<Self, InvalidInodePage> {
        let count = u32_at(page, 16) as usize;
        let (row_size, max_records) = match &page[..8] {
            bytes if bytes == LEGACY_MAGIC => (LEGACY_ROW, MAX_LEGACY_RECORDS),
            bytes if bytes == MAGIC => (ROW, MAX_RECORDS),
            _ => return Err(InvalidInodePage),
        };
        if u64_at(page, 8) != address
            || data_start < PAGE_SIZE as u64
            || !data_start.is_multiple_of(PAGE_SIZE as u64)
            || address < data_start
            || !address.is_multiple_of(PAGE_SIZE as u64)
            || address
                .checked_add(PAGE_SIZE as u64)
                .is_none_or(|end| end > capacity)
            || !(1..=max_records).contains(&count)
            || u32_at(page, CRC) != crc32(&page[..CRC])
        {
            return Err(InvalidInodePage);
        }
        let end = HEADER + count * row_size;
        if page[20..HEADER]
            .iter()
            .chain(&page[end..CRC])
            .any(|&byte| byte != 0)
        {
            return Err(InvalidInodePage);
        }
        let rows = &page[HEADER..end];
        let mut previous = 0;
        for row in rows.chunks_exact(row_size) {
            let inode = record(row);
            if inode.number <= previous
                || !inode.valid()
                || inode.allocated > capacity - data_start
                || row[38..if row_size == ROW { 40 } else { LEGACY_ROW }]
                    .iter()
                    .any(|&byte| byte != 0)
            {
                return Err(InvalidInodePage);
            }
            previous = inode.number;
        }
        Ok(Self { rows, row_size })
    }

    pub fn lookup(&self, number: u64) -> Option<InodeRecord> {
        let index = self.find(number).ok()?;
        Some(record(self.row(index)))
    }

    fn row(&self, index: usize) -> &[u8] {
        let start = index * self.row_size;
        &self.rows[start..start + self.row_size]
    }

    fn find(&self, number: u64) -> Result<usize, ()> {
        let key = |row: &[u8]| u64_at(row, 0);
        if self.row_size == ROW {
            self.rows
                .as_chunks::<ROW>()
                .0
                .binary_search_by_key(&number, |row| key(row))
        } else {
            self.rows
                .as_chunks::<LEGACY_ROW>()
                .0
                .binary_search_by_key(&number, |row| key(row))
        }
        .map_err(|_| ())
    }

    pub fn fits_timestamps(&self) -> bool {
        self.row_size == ROW || self.records().len() <= MAX_RECORDS
    }

    pub fn records(&self) -> impl DoubleEndedIterator + ExactSizeIterator<Item = InodeRecord> + '_ {
        self.rows.chunks_exact(self.row_size).map(record)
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
        let timestamps = records
            .iter()
            .any(|inode| inode.atime_ns != 0 || inode.mtime_ns != 0 || inode.ctime_ns != 0);
        let (magic, row_size) = if timestamps {
            (MAGIC, ROW)
        } else {
            (LEGACY_MAGIC, LEGACY_ROW)
        };
        page[..8].copy_from_slice(magic);
        page[8..16].copy_from_slice(&address.to_le_bytes());
        page[16..20].copy_from_slice(&(records.len() as u32).to_le_bytes());
        for (row, inode) in page[HEADER..CRC].chunks_exact_mut(row_size).zip(records) {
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
    if row.len() == ROW {
        row[40..48].copy_from_slice(&inode.atime_ns.to_le_bytes());
        row[48..56].copy_from_slice(&inode.mtime_ns.to_le_bytes());
        row[56..64].copy_from_slice(&inode.ctime_ns.to_le_bytes());
    }
}

pub(crate) fn update_record(
    page: &mut [u8; PAGE_SIZE],
    address: u64,
    start: u64,
    capacity: u64,
    number: u64,
    validate: impl FnOnce(&InodeLeaf<'_>) -> bool,
    edit: &mut impl FnMut(&mut InodeRecord),
) -> Result<bool, InvalidInodePage> {
    let leaf = InodeLeaf::decode(page, address, start, capacity)?;
    if !validate(&leaf) {
        return Err(InvalidInodePage);
    }
    let Ok(index) = leaf.find(number) else {
        return Ok(false);
    };
    let mut inode = record(leaf.row(index));
    edit(&mut inode);
    let mut row_size = leaf.row_size;
    if inode.number != number || !inode.valid() || inode.allocated > capacity - start {
        return Err(InvalidInodePage);
    }
    if row_size == LEGACY_ROW && (inode.atime_ns != 0 || inode.mtime_ns != 0 || inode.ctime_ns != 0)
    {
        if !leaf.fits_timestamps() {
            return Err(InvalidInodePage);
        }
        let count = leaf.records().len();
        for slot in (0..count).rev() {
            let source = HEADER + slot * LEGACY_ROW;
            let destination = HEADER + slot * ROW;
            page.copy_within(source..source + 38, destination);
            page[destination + 38..destination + ROW].fill(0);
        }
        page[..8].copy_from_slice(MAGIC);
        row_size = ROW;
    }
    let offset = HEADER + index * row_size;
    encode_record(&mut page[offset..offset + row_size], inode);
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
        atime_ns: 0,
        mtime_ns: 0,
        ctime_ns: 0,
    };

    #[test]
    fn inode_update_rejected_by_the_caller_preserves_the_leaf() {
        let mut page = [0; PAGE_SIZE];
        InodeLeaf::encode(&mut page, START, START, SIZE, &[FILE]).unwrap();
        let original = page;
        assert!(update_record(
            &mut page,
            START,
            START,
            SIZE,
            FILE.number,
            |leaf| {
                assert_eq!(leaf.lookup(FILE.number), Some(FILE));
                false
            },
            &mut |_| panic!("rejected leaf reached the edit"),
        )
        .is_err());
        assert_eq!(page, original);
    }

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
    fn inode_leaf_rejects_invalid_ownership_ids() {
        for file in [
            InodeRecord {
                uid: u32::MAX,
                ..FILE
            },
            InodeRecord {
                gid: u32::MAX,
                ..FILE
            },
        ] {
            let mut page = [0; PAGE_SIZE];
            assert!(InodeLeaf::encode(&mut page, START, START, SIZE, &[file]).is_err());
            assert!(InodeLeaf::decode(&page, START, START, SIZE).is_err());
        }
    }

    #[test]
    fn timestamp_rows_round_trip_and_allow_metadata_path_updates() {
        let stamped = InodeRecord {
            atime_ns: -42_000_000_001,
            mtime_ns: 123_456_789,
            ctime_ns: i64::MAX,
            ..FILE
        };
        let mut page = [0; PAGE_SIZE];
        InodeLeaf::encode(&mut page, START, START, SIZE, &[stamped]).unwrap();
        assert_eq!(&page[..8], MAGIC);
        assert!(
            update_record(&mut page, START, START, SIZE, FILE.number, |_| true, &mut |inode| {
                inode.uid = 900;
            })
            .unwrap()
        );
        let checksum = crc32(&page[..CRC]);
        page[CRC..].copy_from_slice(&checksum.to_le_bytes());
        let leaf = InodeLeaf::decode(&page, START, START, SIZE).unwrap();
        assert_eq!(
            leaf.lookup(FILE.number),
            Some(InodeRecord {
                uid: 900,
                ..stamped
            })
        );
    }

    #[test]
    fn timestamp_update_promotes_a_legacy_leaf_without_changing_neighbors() {
        let mut records: Vec<_> = (2..2 + MAX_RECORDS as u64)
            .map(|number| InodeRecord {
                number,
                uid: number as u32,
                ..FILE
            })
            .collect();
        let mut page = [0; PAGE_SIZE];
        InodeLeaf::encode(&mut page, START, START, SIZE, &records).unwrap();
        assert_eq!(&page[..8], LEGACY_MAGIC);
        let index = MAX_RECORDS / 2;
        records[index].mtime_ns = -123_456;
        assert!(update_record(
            &mut page,
            START,
            START,
            SIZE,
            records[index].number,
            |_| true,
            &mut |inode| inode.mtime_ns = -123_456,
        )
        .unwrap());
        assert_eq!(&page[..8], MAGIC);
        let checksum = crc32(&page[..CRC]);
        page[CRC..].copy_from_slice(&checksum.to_le_bytes());
        let leaf = InodeLeaf::decode(&page, START, START, SIZE).unwrap();
        assert_eq!(leaf.records().collect::<Vec<_>>(), records);
    }

    #[test]
    fn legacy_leaf_still_accepts_its_original_maximum_record_count() {
        let mut page = [0; PAGE_SIZE];
        let count = (CRC - HEADER) / LEGACY_ROW;
        page[..8].copy_from_slice(LEGACY_MAGIC);
        page[8..16].copy_from_slice(&START.to_le_bytes());
        page[16..20].copy_from_slice(&(count as u32).to_le_bytes());
        for (index, row) in page[HEADER..CRC].chunks_exact_mut(LEGACY_ROW).enumerate() {
            encode_record(
                row,
                InodeRecord {
                    number: index as u64 + 2,
                    ..FILE
                },
            );
        }
        let checksum = crc32(&page[..CRC]);
        page[CRC..].copy_from_slice(&checksum.to_le_bytes());
        let leaf = InodeLeaf::decode(&page, START, START, SIZE).unwrap();
        assert_eq!(leaf.records().len(), 84);
        assert_eq!(leaf.lookup(count as u64 + 1).unwrap().mtime_ns, 0);
        assert!(!leaf.fits_timestamps());
        let original = page;
        assert!(
            update_record(&mut page, START, START, SIZE, 2, |_| true, &mut |inode| {
                inode.mtime_ns = 1;
            })
            .is_err()
        );
        assert_eq!(page, original);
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
