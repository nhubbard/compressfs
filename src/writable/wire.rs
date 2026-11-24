// SPDX-License-Identifier: GPL-2.0-only
use std::{collections::BTreeMap, io};

pub(crate) use crate::disk_v2::*;

pub fn corrupt(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileRecord {
    pub name: Vec<u8>,
    pub size: u64,
    pub mtime_ns: u64,
    pub attrs: FileAttrs,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Snapshot {
    pub files: Vec<FileRecord>,
    pub owned: bool,
    pub extents: BTreeMap<(u32, u32), Extent>,
}

impl Checkpoint {
    pub fn encode(&self) -> [u8; BLOCK as usize] {
        let mut out = [0; BLOCK as usize];
        self.encode_into(&mut out);
        out
    }
}

impl Snapshot {
    pub fn encode(&self) -> Vec<u8> {
        let width = if self.owned { OWNED_FILE } else { FILE };
        let flag = if self.owned { OWNED_RECORDS } else { 0 };
        let mut out = vec![0; 8 + self.files.len() * width + self.extents.len() * EXTENT];
        put(&mut out, 0, (self.files.len() as u32).to_le_bytes());
        put(
            &mut out,
            4,
            (self.extents.len() as u32 | flag).to_le_bytes(),
        );
        for (i, file) in self.files.iter().enumerate() {
            let at = 8 + i * width;
            put(&mut out, at, file.size.to_le_bytes());
            put(&mut out, at + 8, file.mtime_ns.to_le_bytes());
            out[at + 16] = file.name.len() as u8;
            out[at + 24..at + 24 + file.name.len()].copy_from_slice(&file.name);
            if self.owned {
                file.attrs.encode(&mut out[at..at + width]);
            }
        }
        for (i, (&(file, chunk), extent)) in self.extents.iter().enumerate() {
            let at = 8 + self.files.len() * width + i * EXTENT;
            Range {
                key: (file, chunk),
                extent: *extent,
            }
            .encode(&mut out[at..at + EXTENT]);
        }
        out
    }

    pub fn decode(bytes: &[u8], checkpoint: &Checkpoint) -> io::Result<Self> {
        let view = View::open(bytes, checkpoint).map_err(|e| corrupt(e.0))?;
        let mut ranges = vec![Range::default(); view.extents];
        view.validate(checkpoint.version, &mut ranges)
            .map_err(|e| corrupt(e.0))?;
        let mut snapshot = Self {
            owned: view.file_width == OWNED_FILE,
            ..Self::default()
        };
        for i in 0..view.files {
            let (name, size, mtime_ns) = view.file(i).map_err(|e| corrupt(e.0))?;
            snapshot.files.push(FileRecord {
                name: name.to_vec(),
                size,
                mtime_ns,
                attrs: view.attrs(i).map_err(|e| corrupt(e.0))?,
            });
        }
        for range in ranges {
            snapshot.extents.insert(range.key, range.extent);
        }
        Ok(snapshot)
    }
}
