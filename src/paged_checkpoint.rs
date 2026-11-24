// SPDX-License-Identifier: GPL-2.0-only

//! Experimental checkpoint records for paged metadata.

use crate::{
    extent_tree::{self, Extent, Key, PAGE_SIZE},
    format::crc32,
};
use std::io;

pub(crate) const MAGIC: &[u8; 8] = b"CFSPG001";
const CRC_OFFSET: usize = PAGE_SIZE - 4;
pub const DATA_START: u64 = 2 * PAGE_SIZE as u64;
const NAME_MAX: usize = crate::format::NAME_MAX;
const INODE_END: usize = 57 + NAME_MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Inode {
    pub size: u64,
    name: [u8; NAME_MAX],
    name_len: u8,
}

impl Inode {
    pub fn new(name: &[u8], size: u64) -> io::Result<Self> {
        if !crate::format::valid_name(name) || size > crate::disk_v2::MAX_SIZE {
            return Err(invalid("invalid paged inode name or size"));
        }
        let mut stored = [0; NAME_MAX];
        stored[..name.len()].copy_from_slice(name);
        Ok(Self {
            name: stored,
            name_len: name.len() as u8,
            size,
        })
    }

    pub fn name(&self) -> &[u8] {
        &self.name[..self.name_len as usize]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checkpoint {
    pub uuid: [u8; 16],
    pub capacity: u64,
    pub sequence: u64,
    pub extent_root: u64,
    pub inode: Option<Inode>,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

impl Checkpoint {
    pub fn slot(&self) -> u64 {
        self.sequence % 2
    }

    fn validate(&self, device_capacity: u64) -> io::Result<()> {
        if self.uuid == [0; 16]
            || self.capacity < DATA_START + PAGE_SIZE as u64
            || self.capacity > device_capacity
            || !self.capacity.is_multiple_of(PAGE_SIZE as u64)
            || self
                .inode
                .is_some_and(|inode| inode.size > crate::disk_v2::MAX_SIZE)
            || (self.extent_root != 0
                && (self.extent_root < DATA_START
                    || !self.extent_root.is_multiple_of(PAGE_SIZE as u64)
                    || self.extent_root > self.capacity - PAGE_SIZE as u64))
        {
            return Err(invalid("invalid paged checkpoint geometry"));
        }
        Ok(())
    }

    pub fn encode(&self) -> io::Result<[u8; PAGE_SIZE]> {
        self.validate(self.capacity)?;
        let mut page = [0; PAGE_SIZE];
        page[..8].copy_from_slice(MAGIC);
        page[8..24].copy_from_slice(&self.uuid);
        page[24..32].copy_from_slice(&self.capacity.to_le_bytes());
        page[32..40].copy_from_slice(&self.sequence.to_le_bytes());
        page[40..48].copy_from_slice(&self.extent_root.to_le_bytes());
        if let Some(inode) = self.inode {
            page[48..56].copy_from_slice(&inode.size.to_le_bytes());
            page[56] = inode.name_len;
            page[57..57 + inode.name().len()].copy_from_slice(inode.name());
        }
        let checksum = crc32(&page[..CRC_OFFSET]);
        page[CRC_OFFSET..].copy_from_slice(&checksum.to_le_bytes());
        Ok(page)
    }

    pub fn decode(page: &[u8; PAGE_SIZE], slot: u64, device_capacity: u64) -> io::Result<Self> {
        if &page[..8] != MAGIC
            || page[INODE_END..CRC_OFFSET].iter().any(|&byte| byte != 0)
            || crc32(&page[..CRC_OFFSET])
                != u32::from_le_bytes(page[CRC_OFFSET..].try_into().unwrap())
        {
            return Err(invalid("invalid paged checkpoint header"));
        }
        let length = usize::from(page[56]);
        let size = u64::from_le_bytes(page[48..56].try_into().unwrap());
        if length > NAME_MAX
            || page[57 + length..INODE_END].iter().any(|&byte| byte != 0)
            || (length == 0 && size != 0)
        {
            return Err(invalid("invalid paged inode record"));
        }
        let inode = (length != 0)
            .then(|| Inode::new(&page[57..57 + length], size))
            .transpose()?;
        let checkpoint = Self {
            uuid: page[8..24].try_into().unwrap(),
            capacity: u64::from_le_bytes(page[24..32].try_into().unwrap()),
            sequence: u64::from_le_bytes(page[32..40].try_into().unwrap()),
            extent_root: u64::from_le_bytes(page[40..48].try_into().unwrap()),
            inode,
        };
        if checkpoint.slot() != slot {
            return Err(invalid("paged checkpoint in wrong slot"));
        }
        checkpoint.validate(device_capacity)?;
        Ok(checkpoint)
    }

    pub fn lookup(
        &self,
        key: Key,
        read: impl FnMut(u64, &mut [u8; PAGE_SIZE]) -> io::Result<()>,
    ) -> io::Result<Option<Extent>> {
        self.validate(self.capacity)?;
        let extent = extent_tree::lookup(
            self.extent_root,
            DATA_START,
            self.capacity,
            self.sequence,
            key,
            read,
        )?;
        if let Some(extent) = extent {
            self.validate_extent(key, extent)?;
        }
        Ok(extent)
    }

    fn validate_extent(&self, key: Key, extent: Extent) -> io::Result<()> {
        if let Some(inode) = self.inode {
            let logical_end =
                u64::from(key.1) * crate::format::CHUNK as u64 + u64::from(extent.visible);
            if key.0 != 1 || logical_end > inode.size {
                return Err(invalid("paged extent lies outside its inode"));
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct CheckpointSet {
    current: Checkpoint,
    previous: Option<Checkpoint>,
    degraded: bool,
}

impl CheckpointSet {
    /// Select the newest valid checkpoint header. A read error is returned to
    /// the caller because an unreadable slot may hide a newer generation.
    pub fn open(
        device_capacity: u64,
        mut read: impl FnMut(u64, &mut [u8; PAGE_SIZE]) -> io::Result<()>,
    ) -> io::Result<Self> {
        if device_capacity < DATA_START + PAGE_SIZE as u64 {
            return Err(invalid("device too small for paged checkpoints"));
        }
        let mut read_slot = |slot| {
            let mut page = [0; PAGE_SIZE];
            read(slot * PAGE_SIZE as u64, &mut page)?;
            Ok::<_, io::Error>((
                Checkpoint::decode(&page, slot, device_capacity).ok(),
                page.iter().all(|&byte| byte == 0),
            ))
        };
        let (left, _) = read_slot(0)?;
        let (right, right_blank) = read_slot(1)?;
        let result = match (left, right) {
            (Some(left), Some(right)) => {
                let (previous, current) = if left.sequence < right.sequence {
                    (left, right)
                } else {
                    (right, left)
                };
                if previous.uuid != current.uuid
                    || previous.sequence.checked_add(1) != Some(current.sequence)
                    || previous.capacity > current.capacity
                {
                    return Err(invalid("conflicting paged checkpoints"));
                }
                Self {
                    current,
                    previous: Some(previous),
                    degraded: false,
                }
            }
            (Some(current), None) | (None, Some(current)) => Self {
                current,
                previous: None,
                degraded: current.sequence != 0 || !right_blank,
            },
            (None, None) => return Err(invalid("no valid paged checkpoint")),
        };
        Ok(result)
    }

    pub fn current(&self) -> &Checkpoint {
        &self.current
    }

    pub fn previous(&self) -> Option<&Checkpoint> {
        self.previous.as_ref()
    }

    pub fn degraded(&self) -> bool {
        self.degraded
    }

    pub fn verify_extent_allocations(
        &self,
        read: impl FnMut(u64, &mut [u8; PAGE_SIZE]) -> io::Result<()>,
    ) -> io::Result<(u64, u64)> {
        self.verify_extents(read, |_| Ok(()))
    }

    pub(crate) fn verify_extents(
        &self,
        read: impl FnMut(u64, &mut [u8; PAGE_SIZE]) -> io::Result<()>,
        verify_payload: impl FnMut(Extent) -> io::Result<()>,
    ) -> io::Result<(u64, u64)> {
        let root = |checkpoint: Checkpoint| {
            (
                checkpoint.extent_root,
                checkpoint.sequence,
                checkpoint.capacity,
            )
        };
        let validate_inode = |index, key: Key, extent: Extent| {
            let checkpoint = if index == 0 {
                self.previous.unwrap_or(self.current)
            } else {
                self.current
            };
            checkpoint.validate_extent(key, extent)
        };
        let current = root(self.current);
        if let Some(previous) = self.previous {
            extent_tree::verify_root_allocations(
                &[root(previous), current],
                DATA_START,
                read,
                validate_inode,
                verify_payload,
            )
        } else {
            extent_tree::verify_root_allocations(
                &[current],
                DATA_START,
                read,
                validate_inode,
                verify_payload,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_retained_headers_and_falls_back_only_on_invalid_metadata() {
        let old = Checkpoint {
            uuid: [1; 16],
            capacity: 16384,
            sequence: 0,
            extent_root: 0,
            inode: None,
        };
        let new = Checkpoint {
            sequence: 1,
            capacity: 20480,
            ..old
        };
        let mut pages = [old.encode().unwrap(), new.encode().unwrap()];
        let open = |pages: &[[u8; PAGE_SIZE]; 2]| {
            CheckpointSet::open(20480, |offset, dest| {
                *dest = pages[offset as usize / PAGE_SIZE];
                Ok(())
            })
        };
        let set = open(&pages).unwrap();
        assert_eq!(set.current(), &new);
        assert_eq!(set.previous(), Some(&old));
        assert!(!set.degraded());
        pages[1][24] ^= 1;
        let set = open(&pages).unwrap();
        assert_eq!(set.current(), &old);
        assert!(set.degraded());
        pages[1].fill(0);
        assert!(!open(&pages).unwrap().degraded());
        let unrelated = Checkpoint {
            uuid: [2; 16],
            ..new
        };
        pages[1] = unrelated.encode().unwrap();
        assert!(open(&pages).is_err());
        let error = CheckpointSet::open(20480, |offset, dest| {
            if offset == 0 {
                *dest = pages[0];
                Ok(())
            } else {
                Err(io::Error::from_raw_os_error(libc::EIO))
            }
        })
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
    }

    #[test]
    fn verifies_each_extent_root_at_its_own_capacity() {
        let old = Checkpoint {
            uuid: [1; 16],
            capacity: 16384,
            sequence: 0,
            extent_root: DATA_START,
            inode: None,
        };
        let new = Checkpoint {
            capacity: 20480,
            sequence: 1,
            ..old
        };
        let mut leaf = [0; PAGE_SIZE];
        extent_tree::build(
            DATA_START,
            12288,
            DATA_START,
            new.capacity,
            0,
            [Ok((
                (1, 0),
                Extent {
                    offset: old.capacity,
                    generation: 0,
                    stored: 1,
                    logical: 1,
                    visible: 1,
                    codec: 0,
                    crc: 0,
                },
            ))],
            |_, page| {
                leaf = *page;
                Ok(())
            },
        )
        .unwrap();
        let pages = [old.encode().unwrap(), new.encode().unwrap(), leaf];
        let read = |offset: u64, dest: &mut [u8; PAGE_SIZE]| {
            *dest = pages[offset as usize / PAGE_SIZE];
            Ok(())
        };
        let set = CheckpointSet::open(new.capacity, read).unwrap();
        assert!(set.current().lookup((1, 0), read).unwrap().is_some());
        assert_eq!(
            set.verify_extent_allocations(read).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn checks_crc_slot_and_geometry() {
        let checkpoint = Checkpoint {
            uuid: [1; 16],
            capacity: 16384,
            sequence: 5,
            extent_root: DATA_START,
            inode: None,
        };
        let mut page = checkpoint.encode().unwrap();
        assert_eq!(Checkpoint::decode(&page, 1, 16384).unwrap(), checkpoint);
        assert!(Checkpoint::decode(&page, 0, 16384).is_err());
        assert!(Checkpoint::decode(&page, 1, 12288).is_err());
        page[40] ^= 1;
        assert!(Checkpoint::decode(&page, 1, 16384).is_err());
        assert!(Checkpoint {
            extent_root: 4096,
            ..checkpoint
        }
        .encode()
        .is_err());
    }

    #[test]
    fn opens_an_extent_tree_through_a_serialized_checkpoint() {
        let capacity = 16384;
        let key = (1 << 40, 9);
        let extent = Extent {
            offset: 12288,
            generation: 1,
            stored: 1,
            logical: 1,
            visible: 1,
            codec: 0,
            crc: crc32(b"x"),
        };
        let mut image = vec![0; capacity as usize];
        let extent_root = extent_tree::build(
            DATA_START,
            12288,
            DATA_START,
            capacity,
            1,
            [Ok((key, extent))],
            |offset, page| {
                let at = offset as usize;
                image[at..at + PAGE_SIZE].copy_from_slice(page);
                Ok(())
            },
        )
        .unwrap();
        let checkpoint = Checkpoint {
            uuid: [1; 16],
            capacity,
            sequence: 1,
            extent_root,
            inode: None,
        };
        image[PAGE_SIZE..2 * PAGE_SIZE].copy_from_slice(&checkpoint.encode().unwrap());
        let reopened = Checkpoint::decode(
            image[PAGE_SIZE..2 * PAGE_SIZE].try_into().unwrap(),
            1,
            capacity,
        )
        .unwrap();
        assert_eq!(
            reopened
                .lookup(key, |offset, page| {
                    let at = offset as usize;
                    page.copy_from_slice(&image[at..at + PAGE_SIZE]);
                    Ok(())
                })
                .unwrap(),
            Some(extent)
        );
    }
}
