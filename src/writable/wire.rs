// SPDX-License-Identifier: GPL-2.0-only
use crate::format::{crc32, valid_name, CHUNK};
use std::{collections::BTreeMap, io};

pub const BLOCK: u64 = 4096;
pub const BANK: u64 = 256 * 1024;
pub const DATA: u64 = 2 * BLOCK + 3 * BANK;
pub const MAX_FILES: usize = 256;
pub const MAX_EXTENTS: usize = 4096;
pub const MAX_SIZE: u64 = CHUNK as u64 * (u32::MAX as u64 + 1);
pub const MAX_STORED: u32 = (CHUNK + 1024) as u32;
pub const RAW: u32 = 0;
pub const ZSTD: u32 = 1;
const MAGIC: &[u8; 8] = b"CFS2COW\0";
const FILE: usize = 88;
const EXTENT: usize = 48;

pub fn corrupt(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

pub fn blocks(n: u64) -> u64 {
    n.div_ceil(BLOCK) * BLOCK
}

fn put<const N: usize>(b: &mut [u8], i: usize, value: [u8; N]) {
    b[i..i + N].copy_from_slice(&value);
}

fn n32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn n64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

fn zero(bytes: &[u8]) -> bool {
    bytes.iter().all(|&b| b == 0)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileRecord {
    pub name: Vec<u8>,
    pub size: u64,
    pub mtime_ns: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Extent {
    pub offset: u64,
    pub id: u64,
    pub stored: u32,
    pub logical: u32,
    pub visible: u32,
    pub codec: u32,
    pub crc: u32,
}

impl Extent {
    pub fn end(&self) -> u64 {
        self.offset + blocks(self.stored as u64)
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Snapshot {
    pub files: Vec<FileRecord>,
    pub extents: BTreeMap<(u32, u32), Extent>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Checkpoint {
    pub uuid: [u8; 16],
    pub capacity: u64,
    pub sequence: u64,
    pub length: usize,
    pub snapshot_crc: u32,
}

impl Checkpoint {
    pub fn slot(&self) -> u64 {
        self.sequence % 2
    }

    pub fn bank(&self) -> u64 {
        2 * BLOCK + self.sequence % 3 * BANK
    }

    pub fn encode(&self) -> [u8; BLOCK as usize] {
        let mut out = [0; BLOCK as usize];
        put(&mut out, 0, *MAGIC);
        put(&mut out, 8, 2u32.to_le_bytes());
        put(&mut out, 12, (self.slot() as u32).to_le_bytes());
        put(&mut out, 16, self.uuid);
        put(&mut out, 32, self.capacity.to_le_bytes());
        put(&mut out, 40, self.sequence.to_le_bytes());
        put(&mut out, 48, self.bank().to_le_bytes());
        put(&mut out, 56, (self.length as u32).to_le_bytes());
        put(&mut out, 60, self.snapshot_crc.to_le_bytes());
        let crc = crc32(&out);
        put(&mut out, BLOCK as usize - 4, crc.to_le_bytes());
        out
    }

    pub fn decode(mut block: [u8; BLOCK as usize], slot: u64, device: u64) -> io::Result<Self> {
        let crc = n32(&block, BLOCK as usize - 4);
        put(&mut block, BLOCK as usize - 4, [0; 4]);
        if &block[..8] != MAGIC
            || n32(&block, 8) != 2
            || u64::from(n32(&block, 12)) != slot
            || !zero(&block[64..])
            || crc32(&block) != crc
        {
            return Err(corrupt("invalid checkpoint"));
        }
        let checkpoint = Self {
            uuid: block[16..32].try_into().unwrap(),
            capacity: n64(&block, 32),
            sequence: n64(&block, 40),
            length: n32(&block, 56) as usize,
            snapshot_crc: n32(&block, 60),
        };
        if checkpoint.slot() != slot
            || checkpoint.bank() != n64(&block, 48)
            || checkpoint.capacity < DATA + BLOCK
            || !checkpoint.capacity.is_multiple_of(BLOCK)
            || checkpoint.capacity != device
            || !(8..=BANK as usize).contains(&checkpoint.length)
            || zero(&checkpoint.uuid)
        {
            return Err(corrupt("invalid checkpoint geometry"));
        }
        Ok(checkpoint)
    }
}

impl Snapshot {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![0; 8 + self.files.len() * FILE + self.extents.len() * EXTENT];
        put(&mut out, 0, (self.files.len() as u32).to_le_bytes());
        put(&mut out, 4, (self.extents.len() as u32).to_le_bytes());
        for (i, file) in self.files.iter().enumerate() {
            let at = 8 + i * FILE;
            put(&mut out, at, file.size.to_le_bytes());
            put(&mut out, at + 8, file.mtime_ns.to_le_bytes());
            out[at + 16] = file.name.len() as u8;
            out[at + 24..at + 24 + file.name.len()].copy_from_slice(&file.name);
        }
        for (i, (&(file, chunk), extent)) in self.extents.iter().enumerate() {
            let at = 8 + self.files.len() * FILE + i * EXTENT;
            put(&mut out, at, file.to_le_bytes());
            put(&mut out, at + 4, chunk.to_le_bytes());
            put(&mut out, at + 8, extent.offset.to_le_bytes());
            put(&mut out, at + 16, extent.id.to_le_bytes());
            put(&mut out, at + 24, extent.stored.to_le_bytes());
            put(&mut out, at + 28, extent.logical.to_le_bytes());
            put(&mut out, at + 32, extent.codec.to_le_bytes());
            put(&mut out, at + 36, extent.crc.to_le_bytes());
            put(&mut out, at + 40, extent.visible.to_le_bytes());
        }
        out
    }

    pub fn decode(bytes: &[u8], checkpoint: &Checkpoint) -> io::Result<Self> {
        if bytes.len() != checkpoint.length
            || bytes.len() < 8
            || crc32(bytes) != checkpoint.snapshot_crc
        {
            return Err(corrupt("invalid metadata checksum or length"));
        }
        let files = n32(bytes, 0) as usize;
        let count = n32(bytes, 4) as usize;
        if files > MAX_FILES
            || count > MAX_EXTENTS
            || bytes.len() != 8 + files * FILE + count * EXTENT
        {
            return Err(corrupt("invalid metadata table size"));
        }
        let mut snapshot = Self::default();
        let mut name_previous: &[u8] = &[];
        for row in bytes[8..8 + files * FILE].chunks_exact(FILE) {
            let length = row[16] as usize;
            if length > 63 {
                return Err(corrupt("invalid name length"));
            }
            let name = &row[24..24 + length];
            let size = n64(row, 0);
            if !valid_name(name)
                || name <= name_previous
                || !zero(&row[17..24])
                || !zero(&row[24 + length..])
                || size > MAX_SIZE
            {
                return Err(corrupt("invalid inode record"));
            }
            snapshot.files.push(FileRecord {
                name: name.to_vec(),
                size,
                mtime_ns: n64(row, 8),
            });
            name_previous = name;
        }
        let mut previous = None;
        let mut ranges = Vec::with_capacity(count);
        for row in bytes[8 + files * FILE..].chunks_exact(EXTENT) {
            let key = (n32(row, 0), n32(row, 4));
            if previous.is_some_and(|old| old >= key) {
                return Err(corrupt("extent keys out of order"));
            }
            let size = snapshot
                .files
                .get(key.0 as usize)
                .ok_or_else(|| corrupt("invalid extent inode"))?
                .size;
            let logical_start = u64::from(key.1) * CHUNK as u64;
            let extent = Extent {
                offset: n64(row, 8),
                id: n64(row, 16),
                stored: n32(row, 24),
                logical: n32(row, 28),
                visible: n32(row, 40),
                codec: n32(row, 32),
                crc: n32(row, 36),
            };
            let end = extent
                .offset
                .checked_add(blocks(extent.stored as u64))
                .ok_or_else(|| corrupt("extent overflows"))?;
            if logical_start >= size
                || extent.visible == 0
                || extent.visible > extent.logical
                || u64::from(extent.logical) > CHUNK as u64
                || u64::from(extent.visible) > size - logical_start
                || !zero(&row[44..])
                || extent.offset < DATA
                || !extent.offset.is_multiple_of(BLOCK)
                || end > checkpoint.capacity
                || extent.id == 0
                || extent.id > checkpoint.sequence
                || match extent.codec {
                    RAW => extent.stored != extent.logical,
                    ZSTD => !(1..=MAX_STORED).contains(&extent.stored),
                    _ => true,
                }
            {
                return Err(corrupt("invalid extent"));
            }
            ranges.push((extent.offset, end));
            snapshot.extents.insert(key, extent);
            previous = Some(key);
        }
        ranges.sort_unstable();
        if ranges.windows(2).any(|pair| pair[0].1 > pair[1].0) {
            return Err(corrupt("overlapping extents"));
        }
        Ok(snapshot)
    }
}
