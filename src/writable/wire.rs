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
    pub orphan: bool,
    pub directory: bool,
    pub parent: u16,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Snapshot {
    pub files: Vec<FileRecord>,
    pub file_width: usize,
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
        let width = self.file_width;
        let mut out = vec![0; 8 + self.files.len() * width + self.extents.len() * EXTENT];
        put(&mut out, 0, (self.files.len() as u32).to_le_bytes());
        put(
            &mut out,
            4,
            extent_count_word(width, self.extents.len()).to_le_bytes(),
        );
        for (i, file) in self.files.iter().enumerate() {
            let at = 8 + i * width;
            if file.name.is_empty() && !file.orphan {
                out[at + 17] = RETIRED;
                continue;
            }
            put(&mut out, at, file.size.to_le_bytes());
            put(&mut out, at + 8, file.mtime_ns.to_le_bytes());
            out[at + 16] = file.name.len() as u8;
            if file.orphan {
                out[at + 17] = if file.directory { ORPHAN_DIR } else { ORPHAN };
            } else if file.directory {
                out[at + 17] = DIRECTORY;
            }
            put(&mut out, at + 18, file.parent.to_le_bytes());
            out[at + 24..at + 24 + file.name.len()].copy_from_slice(&file.name);
            if width != FILE {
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
        view.validate(checkpoint.version, &mut ranges, |_| {})
            .map_err(|e| corrupt(e.0))?;
        let mut snapshot = Self {
            file_width: view.file_width,
            ..Self::default()
        };
        for i in 0..view.files {
            let (name, size, mtime_ns) = view.file(i).map_err(|e| corrupt(e.0))?;
            snapshot.files.push(FileRecord {
                name: name.to_vec(),
                size,
                mtime_ns,
                attrs: view.attrs(i).map_err(|e| corrupt(e.0))?,
                orphan: is_orphan(view.inode_state(i)),
                directory: is_directory(view.inode_state(i)),
                parent: view.parent(i),
            });
        }
        for range in ranges {
            snapshot.extents.insert(range.key, range.extent);
        }
        Ok(snapshot)
    }
}
