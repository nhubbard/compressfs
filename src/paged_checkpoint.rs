// SPDX-License-Identifier: GPL-2.0-only

//! Experimental checkpoint records for paged metadata.

use crate::{
    extent_tree::{self, Extent, Key, PAGE_SIZE},
    format::crc32,
};
use std::io;

const MAGIC: &[u8; 8] = b"CFSPG001";
const CRC_OFFSET: usize = PAGE_SIZE - 4;
pub const DATA_START: u64 = 2 * PAGE_SIZE as u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checkpoint {
    pub uuid: [u8; 16],
    pub capacity: u64,
    pub sequence: u64,
    pub extent_root: u64,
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
        let checksum = crc32(&page[..CRC_OFFSET]);
        page[CRC_OFFSET..].copy_from_slice(&checksum.to_le_bytes());
        Ok(page)
    }

    pub fn decode(page: &[u8; PAGE_SIZE], slot: u64, device_capacity: u64) -> io::Result<Self> {
        if &page[..8] != MAGIC
            || page[48..CRC_OFFSET].iter().any(|&byte| byte != 0)
            || crc32(&page[..CRC_OFFSET])
                != u32::from_le_bytes(page[CRC_OFFSET..].try_into().unwrap())
        {
            return Err(invalid("invalid paged checkpoint header"));
        }
        let checkpoint = Self {
            uuid: page[8..24].try_into().unwrap(),
            capacity: u64::from_le_bytes(page[24..32].try_into().unwrap()),
            sequence: u64::from_le_bytes(page[32..40].try_into().unwrap()),
            extent_root: u64::from_le_bytes(page[40..48].try_into().unwrap()),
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
        extent_tree::lookup(
            self.extent_root,
            DATA_START,
            self.capacity,
            self.sequence,
            key,
            read,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_crc_slot_and_geometry() {
        let checkpoint = Checkpoint {
            uuid: [1; 16],
            capacity: 16384,
            sequence: 5,
            extent_root: DATA_START,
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
