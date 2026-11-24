// SPDX-License-Identifier: GPL-2.0-only

//! Shared paged checkpoint decoder.

use crate::{
    extent_wire::{self, Extent, Invalid, Key, Page, PAGE_SIZE},
    format::crc32,
};

pub(crate) const MAGIC: &[u8; 8] = b"CFSPG001";
pub(crate) const CRC_OFFSET: usize = PAGE_SIZE - 4;
pub const DATA_START: u64 = 2 * PAGE_SIZE as u64;
const NAME_MAX: usize = crate::format::NAME_MAX;
pub(crate) const ALLOCATION_OFFSET: usize = 128;
const INODE_END: usize = ALLOCATION_OFFSET + 8;
pub(crate) const PAGES_OFFSET: usize = INODE_END;
const SUMMARY_END: usize = PAGES_OFFSET + 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Inode {
    pub size: u64,
    pub allocated_bytes: Option<u64>,
    name: [u8; NAME_MAX],
    name_len: u8,
}

impl Inode {
    pub(crate) fn from_parts(name: &[u8], size: u64) -> Result<Self, Invalid> {
        if !crate::format::valid_name(name) || size > crate::disk_v2::MAX_SIZE {
            return Err(Invalid("invalid paged inode name or size"));
        }
        let mut stored = [0; NAME_MAX];
        stored[..name.len()].copy_from_slice(name);
        Ok(Self {
            name: stored,
            name_len: name.len() as u8,
            size,
            allocated_bytes: None,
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
    pub extent_pages: Option<u64>,
}

impl Checkpoint {
    pub fn slot(&self) -> u64 {
        self.sequence % 2
    }

    pub(crate) fn validate(&self, device_capacity: u64) -> Result<(), Invalid> {
        if self.uuid == [0; 16]
            || self.capacity < DATA_START + PAGE_SIZE as u64
            || self.capacity > device_capacity
            || !self.capacity.is_multiple_of(PAGE_SIZE as u64)
            || self.inode.is_some_and(|inode| {
                inode.size > crate::disk_v2::MAX_SIZE
                    || inode.allocated_bytes.is_some_and(|bytes| {
                        !bytes.is_multiple_of(PAGE_SIZE as u64)
                            || bytes > self.capacity - DATA_START
                    })
            })
            || (self.extent_root != 0
                && (self.extent_root < DATA_START
                    || !self.extent_root.is_multiple_of(PAGE_SIZE as u64)
                    || self.extent_root > self.capacity - PAGE_SIZE as u64))
        {
            return Err(Invalid("invalid paged checkpoint geometry"));
        }
        if let Some(pages) = self.extent_pages {
            if self.sequence != 0
                || (pages == 0) != (self.extent_root == 0)
                || self.fresh_free_blocks().is_none()
            {
                return Err(Invalid("invalid paged checkpoint space summary"));
            }
        }
        Ok(())
    }

    pub(crate) fn fresh_free_blocks(&self) -> Option<u64> {
        let pages = self.extent_pages?;
        let payload = match self.inode {
            Some(inode) => inode.allocated_bytes?,
            None if self.extent_root == 0 => 0,
            None => return None,
        };
        let bytes = pages.checked_mul(PAGE_SIZE as u64)?.checked_add(payload)?;
        Some(self.capacity.checked_sub(DATA_START)?.checked_sub(bytes)? / PAGE_SIZE as u64)
    }

    pub(crate) fn decode_wire(
        page: &[u8; PAGE_SIZE],
        slot: u64,
        device_capacity: u64,
    ) -> Result<Self, Invalid> {
        if &page[..8] != MAGIC
            || page[SUMMARY_END..CRC_OFFSET].iter().any(|&byte| byte != 0)
            || crc32(&page[..CRC_OFFSET])
                != u32::from_le_bytes(page[CRC_OFFSET..].try_into().unwrap())
        {
            return Err(Invalid("invalid paged checkpoint header"));
        }
        let allocated = u64::from_le_bytes(page[ALLOCATION_OFFSET..INODE_END].try_into().unwrap());
        let length = usize::from(page[56]);
        let size = u64::from_le_bytes(page[48..56].try_into().unwrap());
        if length > NAME_MAX
            || page[57 + length..ALLOCATION_OFFSET]
                .iter()
                .any(|&byte| byte != 0)
            || (length == 0 && (size != 0 || allocated != 0))
        {
            return Err(Invalid("invalid paged inode record"));
        }
        let mut inode = (length != 0)
            .then(|| Inode::from_parts(&page[57..57 + length], size))
            .transpose()?;
        if let Some(inode) = &mut inode {
            inode.allocated_bytes = allocated.checked_sub(1);
        }
        let checkpoint = Self {
            uuid: page[8..24].try_into().unwrap(),
            capacity: u64::from_le_bytes(page[24..32].try_into().unwrap()),
            sequence: u64::from_le_bytes(page[32..40].try_into().unwrap()),
            extent_root: u64::from_le_bytes(page[40..48].try_into().unwrap()),
            inode,
            extent_pages: u64::from_le_bytes(page[PAGES_OFFSET..SUMMARY_END].try_into().unwrap())
                .checked_sub(1),
        };
        if checkpoint.slot() != slot {
            return Err(Invalid("paged checkpoint in wrong slot"));
        }
        checkpoint.validate(device_capacity)?;
        Ok(checkpoint)
    }

    pub(crate) fn lookup_with_page<E: From<Invalid>>(
        &self,
        key: Key,
        page: &mut Page,
        read: impl FnMut(u64, &mut Page) -> Result<(), E>,
    ) -> Result<Option<Extent>, E> {
        self.validate(self.capacity)?;
        let extent = extent_wire::lookup(
            self.extent_root,
            DATA_START,
            self.capacity,
            self.sequence,
            key,
            page,
            read,
        )?;
        if let Some(extent) = extent {
            self.validate_extent(key, extent)?;
        }
        Ok(extent)
    }

    pub(crate) fn validate_extent(&self, key: Key, extent: Extent) -> Result<(), Invalid> {
        if let Some(inode) = self.inode {
            let logical_end =
                u64::from(key.1) * crate::format::CHUNK as u64 + u64::from(extent.visible);
            if key.0 != 1 || logical_end > inode.size {
                return Err(Invalid("paged extent lies outside its inode"));
            }
        }
        Ok(())
    }
}
