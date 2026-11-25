// SPDX-License-Identifier: GPL-2.0-only

pub(crate) const MAGIC: &[u8; 8] = b"CFSZSTD\0";
pub(crate) const BLOCK: usize = 4096;
pub(crate) const CHUNK: usize = 128 * 1024;
pub(crate) const MAX_STORED: usize = CHUNK + 1024;
pub(crate) const HEADER: usize = 64;
pub(crate) const ENTRY: usize = 88;
pub(crate) const EXTENT: usize = 24;
pub(crate) const MAX_ENTRIES: usize = 4096;
pub(crate) const MAX_EXTENTS: usize = 65536;
pub(crate) const NAME_MAX: usize = 63;
pub(crate) const FILE: u8 = 1;
pub(crate) const DIR: u8 = 2;
pub(crate) const ZSTD: u32 = 1;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Invalid;

pub(crate) type Result<T> = core::result::Result<T, Invalid>;

fn field<const N: usize>(b: &[u8], at: usize) -> Result<[u8; N]> {
    b.get(at..at.checked_add(N).ok_or(Invalid)?)
        .and_then(|v| v.try_into().ok())
        .ok_or(Invalid)
}

fn u32_at(b: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(field(b, at)?))
}

fn u64_at(b: &[u8], at: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(field(b, at)?))
}

const fn crc_tables() -> [[u32; 256]; 16] {
    let mut tables = [[0; 256]; 16];
    let mut n = 0;
    while n < tables[0].len() {
        let mut v = n as u32;
        let mut bit = 0;
        while bit < 8 {
            v = (v >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(v & 1));
            bit += 1;
        }
        tables[0][n] = v;
        n += 1;
    }
    let mut slice = 1;
    while slice < tables.len() {
        let mut n = 0;
        while n < tables[0].len() {
            let previous = tables[slice - 1][n];
            tables[slice][n] = (previous >> 8) ^ tables[0][(previous & 0xff) as usize];
            n += 1;
        }
        slice += 1;
    }
    tables
}

fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    static TABLES: [[u32; 256]; 16] = crc_tables();
    let (blocks, tail) = data.as_chunks::<16>();
    for block in blocks {
        // The parallel lookups shorten the CRC dependency chain for long inputs.
        let bytes = (u128::from_le_bytes(*block) ^ u128::from(crc)).to_le_bytes();
        crc = TABLES[15][bytes[0] as usize]
            ^ TABLES[14][bytes[1] as usize]
            ^ TABLES[13][bytes[2] as usize]
            ^ TABLES[12][bytes[3] as usize]
            ^ TABLES[11][bytes[4] as usize]
            ^ TABLES[10][bytes[5] as usize]
            ^ TABLES[9][bytes[6] as usize]
            ^ TABLES[8][bytes[7] as usize]
            ^ TABLES[7][bytes[8] as usize]
            ^ TABLES[6][bytes[9] as usize]
            ^ TABLES[5][bytes[10] as usize]
            ^ TABLES[4][bytes[11] as usize]
            ^ TABLES[3][bytes[12] as usize]
            ^ TABLES[2][bytes[13] as usize]
            ^ TABLES[1][bytes[14] as usize]
            ^ TABLES[0][bytes[15] as usize];
    }
    let (words, tail) = tail.as_chunks::<8>();
    for word in words {
        // Fold eight input bytes into the IEEE CRC in parallel table lookups.
        let bytes = (u64::from_le_bytes(*word) ^ u64::from(crc)).to_le_bytes();
        crc = TABLES[7][bytes[0] as usize]
            ^ TABLES[6][bytes[1] as usize]
            ^ TABLES[5][bytes[2] as usize]
            ^ TABLES[4][bytes[3] as usize]
            ^ TABLES[3][bytes[4] as usize]
            ^ TABLES[2][bytes[5] as usize]
            ^ TABLES[1][bytes[6] as usize]
            ^ TABLES[0][bytes[7] as usize];
    }
    for &byte in tail {
        crc = (crc >> 8) ^ TABLES[0][((crc as u8) ^ byte) as usize];
    }
    crc
}

pub(crate) fn crc32(data: &[u8]) -> u32 {
    !crc32_update(!0, data)
}

pub(crate) fn crc32_parts(data: &[u8], suffix: &[u8]) -> u32 {
    !crc32_update(crc32_update(!0, data), suffix)
}

pub(crate) fn aligned(n: u64) -> Result<u64> {
    Ok(n.checked_add(BLOCK as u64 - 1).ok_or(Invalid)? & !(BLOCK as u64 - 1))
}

pub(crate) fn valid_name(name: &[u8]) -> bool {
    !name.is_empty()
        && name.len() <= NAME_MAX
        && name != b"."
        && name != b".."
        && !name.iter().any(|&b| b == 0 || b == b'/')
}

pub(crate) struct Header {
    pub(crate) entries: usize,
    pub(crate) extents: usize,
    pub(crate) metadata_len: usize,
    pub(crate) image_len: u64,
}

impl Header {
    pub(crate) fn parse(b: &[u8], device_len: u64) -> Result<Self> {
        if &field::<8>(b, 0)? != MAGIC
            || u32_at(b, 8)? != 1
            || u32_at(b, 12)? != CHUNK as u32
            || u32_at(b, 16)? != ZSTD
            || field::<16>(b, 44)? != [0; 16]
            || crc32(b.get(..60).ok_or(Invalid)?) != u32_at(b, 60)?
        {
            return Err(Invalid);
        }
        let entries = u32_at(b, 20)? as usize;
        let extents = u32_at(b, 24)? as usize;
        if entries > MAX_ENTRIES || extents > MAX_EXTENTS {
            return Err(Invalid);
        }
        let metadata_len = HEADER + entries * ENTRY + extents * EXTENT;
        let image_len = u64_at(b, 28)?;
        if aligned(metadata_len as u64)? > image_len
            || image_len > device_len
            || aligned(image_len)? != image_len
        {
            return Err(Invalid);
        }
        if u32_at(b, 36)? as usize != metadata_len {
            return Err(Invalid);
        }
        Ok(Self {
            entries,
            extents,
            metadata_len,
            image_len,
        })
    }
}

pub(crate) struct Record<'a> {
    pub(crate) name: &'a [u8],
    pub(crate) kind: u8,
    pub(crate) size: u64,
    pub(crate) first: usize,
    pub(crate) count: usize,
}

pub(crate) struct Extent {
    pub(crate) offset: u64,
    pub(crate) stored: usize,
    pub(crate) logical: usize,
    pub(crate) crc: u32,
}

pub(crate) struct Image<'a> {
    pub(crate) header: Header,
    bytes: &'a [u8],
}

impl<'a> Image<'a> {
    pub(crate) fn open(bytes: &'a [u8], device_len: u64) -> Result<Self> {
        let header = Header::parse(bytes, device_len)?;
        if bytes.len() != header.metadata_len {
            return Err(Invalid);
        }
        Ok(Self { header, bytes })
    }

    pub(crate) fn record(&self, index: usize) -> Result<Record<'a>> {
        if index >= self.header.entries {
            return Err(Invalid);
        }
        let start = HEADER + index * ENTRY;
        let b = self.bytes.get(start..start + ENTRY).ok_or(Invalid)?;
        let name_end = 24 + b[1] as usize;
        let name = b.get(24..name_end).ok_or(Invalid)?;
        if !valid_name(name)
            || !matches!(b[0], FILE | DIR)
            || field::<6>(b, 2)? != [0; 6]
            || b.get(name_end..).ok_or(Invalid)?.iter().any(|&v| v != 0)
        {
            return Err(Invalid);
        }
        Ok(Record {
            name,
            kind: b[0],
            size: u64_at(b, 8)?,
            first: u32_at(b, 16)? as usize,
            count: u32_at(b, 20)? as usize,
        })
    }

    pub(crate) fn extent(&self, index: usize) -> Result<Extent> {
        if index >= self.header.extents {
            return Err(Invalid);
        }
        let start = HEADER + self.header.entries * ENTRY + index * EXTENT;
        let b = self.bytes.get(start..start + EXTENT).ok_or(Invalid)?;
        let extent = Extent {
            offset: u64_at(b, 0)?,
            stored: u32_at(b, 8)? as usize,
            logical: u32_at(b, 12)? as usize,
            crc: u32_at(b, 16)?,
        };
        let end = extent
            .offset
            .checked_add(extent.stored as u64)
            .ok_or(Invalid)?;
        if !(1..=MAX_STORED).contains(&extent.stored)
            || !(1..=CHUNK).contains(&extent.logical)
            || extent.offset < aligned(self.header.metadata_len as u64)?
            || end > self.header.image_len
            || u32_at(b, 20)? != 0
        {
            return Err(Invalid);
        }
        Ok(extent)
    }

    pub(crate) fn validate(&self) -> Result<u32> {
        if crc32(self.bytes.get(HEADER..).ok_or(Invalid)?) != u32_at(self.bytes, 40)? {
            return Err(Invalid);
        }
        let mut directories = 0;
        let mut previous: &[u8] = &[];
        let mut next = 0;
        let mut physical = aligned(self.header.metadata_len as u64)?;
        for i in 0..self.header.entries {
            let record = self.record(i)?;
            if previous >= record.name
                || (record.kind == DIR && record.size != 0)
                || record.first != next
                || record.count as u64 != record.size.div_ceil(CHUNK as u64)
                || record.count > self.header.extents - next
            {
                return Err(Invalid);
            }
            directories += u32::from(record.kind == DIR);
            previous = record.name;
            let mut remaining = record.size;
            for _ in 0..record.count {
                let extent = self.extent(next)?;
                if extent.logical as u64 != remaining.min(CHUNK as u64) || extent.offset != physical
                {
                    return Err(Invalid);
                }
                remaining -= extent.logical as u64;
                physical += extent.stored as u64;
                next += 1;
            }
        }
        if next != self.header.extents || aligned(physical)? != self.header.image_len {
            return Err(Invalid);
        }
        Ok(directories)
    }

    pub(crate) fn lookup(&self, name: &[u8]) -> Result<Option<usize>> {
        let mut low = 0;
        let mut high = self.header.entries;
        while low < high {
            let mid = low + (high - low) / 2;
            match self.record(mid)?.name.cmp(name) {
                core::cmp::Ordering::Less => low = mid + 1,
                core::cmp::Ordering::Greater => high = mid,
                core::cmp::Ordering::Equal => return Ok(Some(mid)),
            }
        }
        Ok(None)
    }
}
