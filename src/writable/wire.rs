// SPDX-License-Identifier: GPL-2.0-only
use crate::format::crc32;
use std::{collections::BTreeMap, io};

pub(crate) use crate::disk_v2::*;

pub fn corrupt(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn put<const N: usize>(b: &mut [u8], i: usize, value: [u8; N]) {
    b[i..i + N].copy_from_slice(&value);
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileRecord {
    pub name: Vec<u8>,
    pub size: u64,
    pub mtime_ns: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Snapshot {
    pub files: Vec<FileRecord>,
    pub extents: BTreeMap<(u32, u32), Extent>,
}

impl Checkpoint {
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
        let view = View::open(bytes, checkpoint).map_err(|e| corrupt(e.0))?;
        let mut ranges = vec![Range::default(); view.extents];
        view.validate(&mut ranges).map_err(|e| corrupt(e.0))?;
        let mut snapshot = Self::default();
        for i in 0..view.files {
            let (name, size, mtime_ns) = view.file(i).map_err(|e| corrupt(e.0))?;
            snapshot.files.push(FileRecord {
                name: name.to_vec(),
                size,
                mtime_ns,
            });
        }
        for range in ranges {
            snapshot.extents.insert(range.key, range.extent);
        }
        Ok(snapshot)
    }
}
