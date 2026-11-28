// SPDX-License-Identifier: GPL-2.0-only

//! Checkpoint slot for the paged format with separate namespace indexes.

use crate::{
    extent_wire::{Geometry, PAGE_SIZE},
    format::crc32,
    paged_wire::DATA_START,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IndexedFormat {
    Classic,
    Extended,
    Packed,
}

impl IndexedFormat {
    pub fn from_header(header: &[u8]) -> Option<Self> {
        match header.get(..8)? {
            b"CFSPG002" => Some(Self::Classic),
            b"CFSPG003" => Some(Self::Extended),
            b"CFSPG004" => Some(Self::Packed),
            _ => None,
        }
    }

    fn magic(self) -> &'static [u8; 8] {
        match self {
            Self::Classic => b"CFSPG002",
            Self::Extended => b"CFSPG003",
            Self::Packed => b"CFSPG004",
        }
    }
}
const CRC: usize = PAGE_SIZE - 4;
const FIELDS_END: usize = 72;
const ATTRIBUTE_TAG: &[u8; 8] = b"CFSATTR1";
const ATTRIBUTE_ROOT: usize = FIELDS_END + ATTRIBUTE_TAG.len();
const ATTRIBUTE_END: usize = ATTRIBUTE_ROOT + 8;

/// Attribute-capable checkpoint header. A zero root represents an empty index.
/// Keep capability separate from the root so empty volumes still reject legacy readers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(dead_code, reason = "used once callers validate attribute allocations")]
pub(crate) struct AttributeCheckpoint {
    pub(crate) base: IndexedCheckpoint,
    pub(crate) root: u64,
}

#[allow(dead_code, reason = "used once callers validate attribute allocations")]
impl AttributeCheckpoint {
    pub(crate) fn publish_successor<E: From<InvalidIndexedCheckpoint>>(
        self,
        previous: Self,
        page: &mut [u8; PAGE_SIZE],
        write: impl FnMut(u64, &[u8; PAGE_SIZE]) -> Result<(), E>,
        flush: impl FnMut() -> Result<(), E>,
    ) -> Result<(), crate::paged_wire::PublishFailure<E>> {
        publish_successor(
            self.base,
            previous.base,
            page,
            |page| self.encode(page),
            write,
            flush,
        )
    }

    fn validate(self) -> Result<(), InvalidIndexedCheckpoint> {
        let geometry = Geometry::new(DATA_START, self.base.capacity, self.base.sequence)
            .map_err(|_| InvalidIndexedCheckpoint::Invalid)?;
        if self.base.format == IndexedFormat::Classic
            || (self.root != 0
                && (!geometry.contains_page(self.root)
                    || [
                        self.base.inode_root,
                        self.base.directory_root,
                        self.base.extent_root,
                    ]
                    .contains(&self.root)))
        {
            return Err(InvalidIndexedCheckpoint::Invalid);
        }
        Ok(())
    }

    pub(crate) fn encode(self, page: &mut [u8; PAGE_SIZE]) -> Result<(), InvalidIndexedCheckpoint> {
        self.validate()?;
        self.base.encode(page)?;
        page[FIELDS_END..ATTRIBUTE_ROOT].copy_from_slice(ATTRIBUTE_TAG);
        page[ATTRIBUTE_ROOT..ATTRIBUTE_END].copy_from_slice(&self.root.to_le_bytes());
        let checksum = crc32(&page[..CRC]);
        page[CRC..].copy_from_slice(&checksum.to_le_bytes());
        Ok(())
    }

    pub(crate) fn decode(
        page: &[u8; PAGE_SIZE],
        offset: u64,
        device_capacity: u64,
    ) -> Result<Self, InvalidIndexedCheckpoint> {
        if !checksum_valid(page) {
            return Err(InvalidIndexedCheckpoint::Invalid);
        }
        IndexedFormat::from_header(page).ok_or(InvalidIndexedCheckpoint::Invalid)?;
        if &page[FIELDS_END..ATTRIBUTE_ROOT] != ATTRIBUTE_TAG
            || page[ATTRIBUTE_END..CRC].iter().any(|&byte| byte != 0)
        {
            return Err(InvalidIndexedCheckpoint::UnsupportedFields);
        }
        let checkpoint = Self {
            base: IndexedCheckpoint::decode_base(page, offset, device_capacity)?,
            root: u64_at(page, ATTRIBUTE_ROOT),
        };
        checkpoint.validate()?;
        Ok(checkpoint)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IndexedCheckpoint {
    pub format: IndexedFormat,
    pub uuid: [u8; 16],
    pub capacity: u64,
    pub sequence: u64,
    pub inode_root: u64,
    pub directory_root: u64,
    pub extent_root: u64,
    /// Next never-issued inode number. Inode 1 is the root directory.
    pub next_inode: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvalidIndexedCheckpoint {
    Invalid,
    UnsupportedFields,
}

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn checksum_valid(page: &[u8; PAGE_SIZE]) -> bool {
    u32::from_le_bytes(page[CRC..].try_into().unwrap()) == crc32(&page[..CRC])
}

impl IndexedCheckpoint {
    pub(crate) fn geometry(self) -> Result<Geometry, crate::extent_wire::Invalid> {
        Ok(Geometry {
            packed: self.format == IndexedFormat::Packed,
            ..Geometry::new(DATA_START, self.capacity, self.sequence)?
        })
    }

    pub fn slot_offset(&self) -> u64 {
        (self.sequence % 2) * PAGE_SIZE as u64
    }

    fn follows(self, previous: Self) -> bool {
        previous.format == self.format
            && previous.uuid == self.uuid
            && previous.sequence.checked_add(1) == Some(self.sequence)
            && previous.capacity <= self.capacity
            && previous.next_inode <= self.next_inode
    }

    #[allow(dead_code, reason = "used by the indexed writer")]
    pub(crate) fn publish_successor<E: From<InvalidIndexedCheckpoint>>(
        self,
        previous: Self,
        page: &mut [u8; PAGE_SIZE],
        write: impl FnMut(u64, &[u8; PAGE_SIZE]) -> Result<(), E>,
        flush: impl FnMut() -> Result<(), E>,
    ) -> Result<(), crate::paged_wire::PublishFailure<E>> {
        publish_successor(self, previous, page, |page| self.encode(page), write, flush)
    }

    fn validate(self, device_capacity: u64) -> Result<(), InvalidIndexedCheckpoint> {
        if self.uuid == [0; 16]
            || self.capacity > device_capacity
            || !self.capacity.is_multiple_of(PAGE_SIZE as u64)
            || self.next_inode < 2
        {
            return Err(InvalidIndexedCheckpoint::Invalid);
        }
        let geometry = Geometry::new(DATA_START, self.capacity, self.sequence)
            .map_err(|_| InvalidIndexedCheckpoint::Invalid)?;
        let (inode, dir, extents) = (self.inode_root, self.directory_root, self.extent_root);
        if !geometry.contains_page(inode)
            || (dir != 0 && (!geometry.contains_page(dir) || dir == inode))
            || (extents != 0
                && (!geometry.contains_page(extents) || extents == inode || extents == dir))
        {
            return Err(InvalidIndexedCheckpoint::Invalid);
        }
        Ok(())
    }

    pub fn encode(self, page: &mut [u8; PAGE_SIZE]) -> Result<(), InvalidIndexedCheckpoint> {
        self.validate(self.capacity)?;
        page.fill(0);
        page[..8].copy_from_slice(self.format.magic());
        page[8..24].copy_from_slice(&self.uuid);
        let fields = [
            self.capacity,
            self.sequence,
            self.inode_root,
            self.directory_root,
            self.extent_root,
            self.next_inode,
        ];
        for (wire, value) in page[24..FIELDS_END].chunks_exact_mut(8).zip(fields) {
            wire.copy_from_slice(&value.to_le_bytes());
        }
        let checksum = crc32(&page[..CRC]);
        page[CRC..].copy_from_slice(&checksum.to_le_bytes());
        Ok(())
    }

    pub fn decode(
        page: &[u8; PAGE_SIZE],
        offset: u64,
        device_capacity: u64,
    ) -> Result<Self, InvalidIndexedCheckpoint> {
        IndexedFormat::from_header(page).ok_or(InvalidIndexedCheckpoint::Invalid)?;
        if !checksum_valid(page) {
            return Err(InvalidIndexedCheckpoint::Invalid);
        }
        if IndexedFormat::from_header(page) == Some(IndexedFormat::Packed)
            || page[FIELDS_END..CRC].iter().any(|&byte| byte != 0)
        {
            return Err(InvalidIndexedCheckpoint::UnsupportedFields);
        }
        Self::decode_base(page, offset, device_capacity)
    }

    // The caller checks the checksum and negotiates the extension fields.
    fn decode_base(
        page: &[u8; PAGE_SIZE],
        offset: u64,
        device_capacity: u64,
    ) -> Result<Self, InvalidIndexedCheckpoint> {
        let format = IndexedFormat::from_header(page).ok_or(InvalidIndexedCheckpoint::Invalid)?;
        let checkpoint = Self {
            format,
            uuid: page[8..24].try_into().unwrap(),
            capacity: u64_at(page, 24),
            sequence: u64_at(page, 32),
            inode_root: u64_at(page, 40),
            directory_root: u64_at(page, 48),
            extent_root: u64_at(page, 56),
            next_inode: u64_at(page, 64),
        };
        if checkpoint.slot_offset() != offset {
            return Err(InvalidIndexedCheckpoint::Invalid);
        }
        checkpoint.validate(device_capacity)?;
        Ok(checkpoint)
    }
}

fn publish_successor<E: From<InvalidIndexedCheckpoint>>(
    next: IndexedCheckpoint,
    previous: IndexedCheckpoint,
    page: &mut [u8; PAGE_SIZE],
    encode: impl FnOnce(&mut [u8; PAGE_SIZE]) -> Result<(), InvalidIndexedCheckpoint>,
    write: impl FnMut(u64, &[u8; PAGE_SIZE]) -> Result<(), E>,
    flush: impl FnMut() -> Result<(), E>,
) -> Result<(), crate::paged_wire::PublishFailure<E>> {
    use crate::paged_wire::{publish_slot, PublishFailure};

    if !next.follows(previous) {
        return Err(PublishFailure::BeforeSlot(
            InvalidIndexedCheckpoint::Invalid.into(),
        ));
    }
    encode(page).map_err(|error| PublishFailure::BeforeSlot(error.into()))?;
    publish_slot(next.slot_offset(), page, write, flush)
}

/// A header-level selection. Callers also validate all reachable index pages.
#[derive(Debug, Eq, PartialEq)]
pub struct IndexedCheckpoints {
    pub current: IndexedCheckpoint,
    pub previous: Option<IndexedCheckpoint>,
    pub degraded: bool,
}

impl IndexedCheckpoints {
    pub fn load<E: From<InvalidIndexedCheckpoint>>(
        device_capacity: u64,
        scratch: &mut [u8; PAGE_SIZE],
        read: impl FnMut(u64, &mut [u8; PAGE_SIZE]) -> Result<(), E>,
    ) -> Result<Self, E> {
        let (current, previous, degraded) = load_pair(
            scratch,
            read,
            |page, offset| IndexedCheckpoint::decode(page, offset, device_capacity),
            |checkpoint| checkpoint,
        )?;
        Ok(Self {
            current,
            previous,
            degraded,
        })
    }
}

/// Select attribute-capable slots without allowing a legacy peer to
/// participate in recovery. The offline upgrade writes a separate volume.
#[allow(dead_code, reason = "used once callers validate attribute allocations")]
pub(crate) fn load_attribute_pair<E: From<InvalidIndexedCheckpoint>>(
    device_capacity: u64,
    scratch: &mut [u8; PAGE_SIZE],
    read: impl FnMut(u64, &mut [u8; PAGE_SIZE]) -> Result<(), E>,
) -> Result<(AttributeCheckpoint, Option<AttributeCheckpoint>, bool), E> {
    load_pair(
        scratch,
        read,
        |page, offset| AttributeCheckpoint::decode(page, offset, device_capacity),
        |checkpoint| checkpoint.base,
    )
}

fn load_pair<T: Copy, E: From<InvalidIndexedCheckpoint>>(
    scratch: &mut [u8; PAGE_SIZE],
    mut read: impl FnMut(u64, &mut [u8; PAGE_SIZE]) -> Result<(), E>,
    decode: impl Fn(&[u8; PAGE_SIZE], u64) -> Result<T, InvalidIndexedCheckpoint>,
    base: impl Fn(T) -> IndexedCheckpoint,
) -> Result<(T, Option<T>, bool), E> {
    let decode_slot = |page: &[u8; PAGE_SIZE], offset| match decode(page, offset) {
        Ok(checkpoint) => Ok(Some(checkpoint)),
        Err(InvalidIndexedCheckpoint::Invalid) => Ok(None),
        // Falling back would discard metadata that this reader cannot interpret.
        Err(error @ InvalidIndexedCheckpoint::UnsupportedFields) => Err(E::from(error)),
    };
    read(0, scratch)?;
    let left = decode_slot(scratch, 0)?;
    let right_offset = PAGE_SIZE as u64;
    read(right_offset, scratch)?;
    let right_blank = scratch.iter().all(|&byte| byte == 0);
    let right = decode_slot(scratch, right_offset)?;
    match (left, right) {
        (Some(left), Some(right)) => {
            let (previous, current) = if base(left).sequence < base(right).sequence {
                (left, right)
            } else {
                (right, left)
            };
            if !base(current).follows(base(previous)) {
                return Err(InvalidIndexedCheckpoint::Invalid.into());
            }
            Ok((current, Some(previous), false))
        }
        (Some(current), None) | (None, Some(current)) => {
            Ok((current, None, base(current).sequence != 0 || !right_blank))
        }
        (None, None) => Err(InvalidIndexedCheckpoint::Invalid.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: IndexedCheckpoint = IndexedCheckpoint {
        format: IndexedFormat::Classic,
        uuid: [7; 16],
        capacity: 65536,
        sequence: 0,
        inode_root: 8192,
        directory_root: 0,
        extent_root: 0,
        next_inode: 2,
    };

    fn load(pages: &[[u8; PAGE_SIZE]; 2]) -> Result<IndexedCheckpoints, InvalidIndexedCheckpoint> {
        IndexedCheckpoints::load(FIRST.capacity, &mut [0; PAGE_SIZE], |offset, page| {
            *page = pages[(offset / PAGE_SIZE as u64) as usize];
            Ok(())
        })
    }

    #[test]
    fn attribute_successor_publishes_root_after_data_flush() {
        use crate::paged_wire::PublishFailure;
        use core::cell::Cell;

        let first = AttributeCheckpoint {
            base: IndexedCheckpoint {
                format: IndexedFormat::Extended,
                ..FIRST
            },
            root: 0,
        };
        let next = AttributeCheckpoint {
            base: IndexedCheckpoint {
                sequence: 1,
                ..first.base
            },
            root: 3 * PAGE_SIZE as u64,
        };
        for fail_at in [0, 1, 3] {
            let stage = Cell::new(0);
            let result = next.publish_successor(
                first,
                &mut [0; PAGE_SIZE],
                |at, page| {
                    assert_eq!(stage.replace(2), 1);
                    assert_eq!(
                        AttributeCheckpoint::decode(page, at, FIRST.capacity),
                        Ok(next)
                    );
                    assert_eq!(
                        IndexedCheckpoint::decode(page, at, FIRST.capacity),
                        Err(InvalidIndexedCheckpoint::UnsupportedFields)
                    );
                    Ok(())
                },
                || {
                    let now = stage.get() + 1;
                    stage.set(now);
                    if now == fail_at {
                        Err(InvalidIndexedCheckpoint::Invalid)
                    } else {
                        Ok(())
                    }
                },
            );
            match fail_at {
                1 => {
                    assert_eq!(stage.get(), 1);
                    assert!(matches!(result, Err(PublishFailure::BeforeSlot(_))));
                }
                3 => assert!(matches!(result, Err(PublishFailure::SlotUncertain(_)))),
                _ => assert!(result.is_ok()),
            }
        }
    }

    #[test]
    fn attribute_pair_keeps_roots_with_their_generations() {
        let first = AttributeCheckpoint {
            base: IndexedCheckpoint {
                format: IndexedFormat::Extended,
                ..FIRST
            },
            root: 0,
        };
        let next = AttributeCheckpoint {
            base: IndexedCheckpoint {
                sequence: 1,
                ..first.base
            },
            root: 3 * PAGE_SIZE as u64,
        };
        let mut pages = [[0; PAGE_SIZE]; 2];
        let select = |pages: &[[u8; PAGE_SIZE]; 2]| {
            load_attribute_pair(FIRST.capacity, &mut [0; PAGE_SIZE], |offset, page| {
                *page = pages[(offset / PAGE_SIZE as u64) as usize];
                Ok::<_, InvalidIndexedCheckpoint>(())
            })
        };
        first.encode(&mut pages[0]).unwrap();
        next.encode(&mut pages[1]).unwrap();
        assert_eq!(select(&pages), Ok((next, Some(first), false)));
        pages[1][ATTRIBUTE_ROOT] ^= 1;
        assert_eq!(select(&pages), Ok((first, None, true)));
        next.encode(&mut pages[1]).unwrap();
        pages[0][CRC] ^= 1;
        assert_eq!(select(&pages), Ok((next, None, true)));
        first.base.encode(&mut pages[0]).unwrap();
        assert_eq!(
            select(&pages),
            Err(InvalidIndexedCheckpoint::UnsupportedFields)
        );
        first.encode(&mut pages[0]).unwrap();
        next.base.encode(&mut pages[1]).unwrap();
        assert_eq!(
            select(&pages),
            Err(InvalidIndexedCheckpoint::UnsupportedFields)
        );
    }

    #[test]
    fn attribute_checkpoint_round_trip_and_legacy_refusal() {
        let base = IndexedCheckpoint {
            format: IndexedFormat::Extended,
            sequence: 1,
            ..FIRST
        };
        let mut pages = [[0; PAGE_SIZE]; 2];
        IndexedCheckpoint {
            sequence: 0,
            ..base
        }
        .encode(&mut pages[0])
        .unwrap();
        for root in [0, 3 * PAGE_SIZE as u64] {
            let checkpoint = AttributeCheckpoint { base, root };
            checkpoint.encode(&mut pages[1]).unwrap();
            assert_eq!(
                AttributeCheckpoint::decode(&pages[1], base.slot_offset(), base.capacity),
                Ok(checkpoint)
            );
            assert_eq!(
                load(&pages),
                Err(InvalidIndexedCheckpoint::UnsupportedFields)
            );
            pages[1][ATTRIBUTE_ROOT] ^= 1;
            assert_eq!(
                AttributeCheckpoint::decode(&pages[1], base.slot_offset(), base.capacity),
                Err(InvalidIndexedCheckpoint::Invalid)
            );
        }
        for root in [base.inode_root, base.capacity, base.inode_root + 1] {
            assert!(AttributeCheckpoint { base, root }
                .encode(&mut pages[1])
                .is_err());
        }
    }

    #[test]
    fn retained_slots_and_published_successors_must_keep_the_same_format() {
        let first = IndexedCheckpoint {
            format: IndexedFormat::Extended,
            ..FIRST
        };
        let next = IndexedCheckpoint {
            sequence: 1,
            ..first
        };
        let mut pages = [[0; PAGE_SIZE]; 2];
        first.encode(&mut pages[0]).unwrap();
        next.encode(&mut pages[1]).unwrap();
        let selected = load(&pages).unwrap();
        assert_eq!((selected.current, selected.previous), (next, Some(first)));
        assert!(!next.follows(FIRST));
        FIRST.encode(&mut pages[0]).unwrap();
        assert!(load(&pages).is_err());
    }

    #[test]
    fn refuses_to_fall_back_past_an_intact_checkpoint_with_unknown_fields() {
        let next = IndexedCheckpoint {
            sequence: 1,
            ..FIRST
        };
        for unsupported_slot in 0..2 {
            let mut pages = [[0; PAGE_SIZE]; 2];
            FIRST.encode(&mut pages[0]).unwrap();
            next.encode(&mut pages[1]).unwrap();
            let unsupported = &mut pages[unsupported_slot];
            unsupported[FIELDS_END] = 1;
            let checksum = crc32(&unsupported[..CRC]);
            unsupported[CRC..].copy_from_slice(&checksum.to_le_bytes());
            assert_eq!(
                load(&pages),
                Err(InvalidIndexedCheckpoint::UnsupportedFields)
            );

            pages[unsupported_slot][CRC] ^= 1;
            let selected = load(&pages).unwrap();
            assert!(selected.degraded);
            assert_eq!(selected.current, [next, FIRST][unsupported_slot]);
        }
    }

    #[test]
    fn selects_all_roots_from_one_generation_after_a_torn_slot() {
        let next = IndexedCheckpoint {
            sequence: 1,
            inode_root: 12288,
            directory_root: 16384,
            extent_root: 20480,
            next_inode: 3,
            ..FIRST
        };
        let mut pages = [[0; PAGE_SIZE]; 2];
        FIRST.encode(&mut pages[0]).unwrap();
        assert!(!load(&pages).unwrap().degraded);
        next.encode(&mut pages[1]).unwrap();
        let selected = load(&pages).unwrap();
        assert_eq!((selected.current, selected.previous), (next, Some(FIRST)));
        pages[1][48] ^= 1;
        let selected = load(&pages).unwrap();
        assert_eq!(selected.current, FIRST);
        assert!(selected.degraded);
    }

    #[test]
    fn rejects_aliased_roots_wrong_slots_and_decreasing_inode_watermarks() {
        let mut pages = [[0; PAGE_SIZE]; 2];
        let alias = IndexedCheckpoint {
            directory_root: FIRST.inode_root,
            ..FIRST
        };
        assert!(alias.encode(&mut pages[0]).is_err());
        FIRST.encode(&mut pages[1]).unwrap();
        assert!(load(&pages).is_err());
        let earlier = IndexedCheckpoint {
            next_inode: 5,
            ..FIRST
        };
        earlier.encode(&mut pages[0]).unwrap();
        let next = IndexedCheckpoint {
            sequence: 1,
            ..FIRST
        };
        next.encode(&mut pages[1]).unwrap();
        assert!(load(&pages).is_err());
    }

    #[test]
    fn successor_publication_orders_flushes_and_classifies_failures() {
        use crate::paged_wire::PublishFailure;
        use core::cell::Cell;

        let next = IndexedCheckpoint {
            sequence: 1,
            ..FIRST
        };
        for failing_flush in [0, 1, 3] {
            let stage = Cell::new(0);
            let result = next.publish_successor(
                FIRST,
                &mut [0; PAGE_SIZE],
                |offset, _| {
                    assert_eq!(stage.replace(2), 1);
                    assert_eq!(offset, PAGE_SIZE as u64);
                    Ok(())
                },
                || {
                    let now = stage.get() + 1;
                    stage.set(now);
                    if now == failing_flush {
                        Err(InvalidIndexedCheckpoint::Invalid)
                    } else {
                        Ok(())
                    }
                },
            );
            match failing_flush {
                1 => assert!(matches!(result, Err(PublishFailure::BeforeSlot(_)))),
                3 => assert!(matches!(result, Err(PublishFailure::SlotUncertain(_)))),
                _ => assert!(result.is_ok()),
            }
        }
    }
}
