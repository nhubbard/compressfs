// SPDX-License-Identifier: GPL-2.0-only

use crate::{
    disk_v2,
    extent_wire::PAGE_SIZE,
    indexed_checkpoint::{IndexedCheckpoint, IndexedFormat, InvalidIndexedCheckpoint},
    paged_wire,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CheckpointFamily {
    Fixed,
    Paged,
    Indexed,
}

impl CheckpointFamily {
    pub(crate) fn recognize(header: &[u8]) -> Option<Self> {
        if header.starts_with(disk_v2::MAGIC) {
            Some(Self::Fixed)
        } else if header.starts_with(paged_wire::MAGIC) {
            Some(Self::Paged)
        } else if IndexedFormat::from_header(header).is_some() {
            Some(Self::Indexed)
        } else {
            None
        }
    }

    /// A header beyond the visible device can still identify a conflicting format.
    pub(crate) fn intact(self, page: &[u8; PAGE_SIZE], slot: u64) -> bool {
        let capacity = u64::MAX;
        match self {
            Self::Fixed => disk_v2::Checkpoint::decode(page, slot, capacity).is_ok(),
            Self::Paged => paged_wire::Checkpoint::decode_wire(page, slot, capacity).is_ok(),
            Self::Indexed => {
                // An intact newer indexed slot may reference metadata that
                // any other family would treat as unallocated.
                matches!(
                    IndexedCheckpoint::decode(page, slot * PAGE_SIZE as u64, capacity),
                    Ok(_) | Err(InvalidIndexedCheckpoint::UnsupportedFields)
                )
            }
        }
    }
}
