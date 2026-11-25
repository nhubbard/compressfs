// SPDX-License-Identifier: GPL-2.0-only

//! Shared framing for checksummed leaves with packed, variable-length rows.

use crate::{
    extent_wire::{Geometry, Page, PAGE_SIZE},
    format::crc32,
};

pub(crate) const HEADER: usize = 32;
pub(crate) const SLOT: usize = 2;
pub(crate) const CRC: usize = PAGE_SIZE - 4;

pub(crate) fn u16_at(bytes: &[u8], offset: usize) -> usize {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap()) as usize
}

pub(crate) struct SlottedLeaf<'a> {
    page: &'a Page,
    count: usize,
    data_end: usize,
}

impl<'a> SlottedLeaf<'a> {
    pub(crate) fn decode(
        page: &'a Page,
        magic: &[u8; 8],
        address: u64,
        geometry: Geometry,
        min_row: usize,
        mut record_len: impl FnMut(&'a [u8]) -> Option<usize>,
    ) -> Option<Self> {
        let count = u16_at(page, 16);
        let max_records = (CRC - HEADER) / (SLOT + min_row);
        if &page[..8] != magic
            || u64::from_le_bytes(page[8..16].try_into().ok()?) != address
            || !geometry.contains_page(address)
            || !(1..=max_records).contains(&count)
            || page[18..HEADER].iter().any(|&byte| byte != 0)
            || u32::from_le_bytes(page[CRC..].try_into().ok()?) != crc32(&page[..CRC])
        {
            return None;
        }
        let mut next = HEADER + count * SLOT;
        for index in 0..count {
            if u16_at(page, HEADER + index * SLOT) != next {
                return None;
            }
            let remaining = page.get(next..CRC)?;
            let length = record_len(remaining)?;
            if !(min_row..=remaining.len()).contains(&length) {
                return None;
            }
            next += length;
        }
        if page[next..CRC].iter().any(|&byte| byte != 0) {
            return None;
        }
        Some(Self { page, count, data_end: next })
    }

    pub(crate) fn count(&self) -> usize {
        self.count
    }

    pub(crate) fn row(&self, index: usize) -> &'a [u8] {
        assert!(index < self.count);
        let slot = HEADER + index * SLOT;
        let start = u16_at(self.page, slot);
        let end = if index + 1 < self.count {
            u16_at(self.page, slot + SLOT)
        } else {
            self.data_end
        };
        &self.page[start..end]
    }
}
