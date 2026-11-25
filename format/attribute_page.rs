// SPDX-License-Identifier: GPL-2.0-only

//! Indexed extended-attribute leaves ordered by inode and full attribute name.

use crate::{
    extent_wire::{valid_offset, Geometry, Invalid, Page, PAGE_SIZE},
    format::crc32,
    namespace_tree::{self, Index},
    slotted_leaf::{u16_at, SlottedLeaf},
};
use core::ops::Range;

use crate::slotted_leaf::{CRC, HEADER, SLOT};

const MAGIC: &[u8; 8] = b"CFSXAT01";
const PREFIX: usize = 28;
pub(crate) const NAME_MAX: usize = 255;
pub(crate) const INLINE_MAX: usize = 1024;
pub(crate) const VALUE_MAX: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Value<'a> {
    Inline(&'a [u8]),
    External {
        offset: u64,
        len: u32,
        checksum: u32,
    },
}

impl Value<'_> {
    /// The entire physical range to claim, including the last block's padding.
    pub(crate) fn external_range(self, geometry: Geometry) -> Option<Range<u64>> {
        let Self::External { offset, len, .. } = self else {
            return None;
        };
        if !(INLINE_MAX + 1..=VALUE_MAX).contains(&(len as usize)) {
            return None;
        }
        let allocated = u64::from(len).next_multiple_of(PAGE_SIZE as u64);
        if !valid_offset(offset, allocated, geometry.start, geometry.capacity) {
            return None;
        }
        Some(offset..offset.checked_add(allocated)?)
    }

    /// Verify bytes from a complete allocation and return only the logical value.
    pub(crate) fn verify_external(self, geometry: Geometry, bytes: &[u8]) -> Option<&[u8]> {
        let Self::External { len, checksum, .. } = self else {
            return None;
        };
        let range = self.external_range(geometry)?;
        if bytes.len() as u64 != range.end - range.start {
            return None;
        }
        let value = bytes.get(..len as usize)?;
        (crc32(value) == checksum).then_some(value)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Attribute<'a> {
    pub(crate) inode: u64,
    pub(crate) name: &'a [u8],
    pub(crate) value: Value<'a>,
}

impl<'a> Attribute<'a> {
    pub(crate) fn key(self) -> (u64, &'a [u8]) {
        (self.inode, self.name)
    }

    fn valid(self, geometry: Geometry, leaf: u64) -> bool {
        if self.inode == 0 || !valid_name(self.name) {
            return false;
        }
        match self.value {
            Value::Inline(bytes) => bytes.len() <= INLINE_MAX,
            Value::External { .. } => self
                .value
                .external_range(geometry)
                .is_some_and(|range| !range.contains(&leaf)),
        }
    }

    fn row_len(self) -> usize {
        PREFIX
            + self.name.len()
            + match self.value {
                Value::Inline(bytes) => bytes.len(),
                Value::External { .. } => 0,
            }
    }
}

pub(crate) fn valid_name(name: &[u8]) -> bool {
    name.len() <= NAME_MAX
        && !name.contains(&0)
        && !name.starts_with(b"system.compressfs.")
        && [b"user.".as_slice(), b"trusted.", b"security.", b"system."]
            .into_iter()
            .any(|prefix| {
                name.strip_prefix(prefix)
                    .is_some_and(|suffix| !suffix.is_empty())
            })
}

fn decode_record(bytes: &[u8]) -> Option<Attribute<'_>> {
    let (prefix, tail) = bytes.split_at_checked(PREFIX)?;
    let (name, tail) = tail.split_at_checked(u16_at(prefix, 24))?;
    let inode = u64::from_le_bytes(prefix[..8].try_into().ok()?);
    let offset = u64::from_le_bytes(prefix[8..16].try_into().ok()?);
    let len = u32::from_le_bytes(prefix[16..20].try_into().ok()?);
    let checksum = u32::from_le_bytes(prefix[20..24].try_into().ok()?);
    if prefix[26..28] != [0; 2] {
        return None;
    }
    let value = if offset == 0 {
        if checksum != 0 {
            return None;
        }
        Value::Inline(tail.get(..len as usize)?)
    } else {
        Value::External {
            offset,
            len,
            checksum,
        }
    };
    Some(Attribute { inode, name, value })
}

pub(crate) struct AttributeLeaf<'a>(SlottedLeaf<'a>);

/// Validate an attribute index reachable from one checkpoint. The caller
/// must reject incompatible claims against all reachable allocations.
/// The optional record identifies the owner of an external value allocation.
/// Salvage can omit the value buffer to check ownership without reading
/// external payloads, then recover each verified value independently.
#[allow(dead_code, reason = "used once callers validate attribute checkpoints")]
pub(crate) fn verify_tree<E: From<Invalid>>(
    root: u64,
    geometry: Geometry,
    scratch: (&mut [Page], Option<&mut [u8]>),
    read: impl Fn(u64, &mut [u8]) -> Result<(), E>,
    inode_exists: impl Fn(u64) -> bool,
    mut claim: impl FnMut(Range<u64>, Option<Attribute<'_>>) -> Result<(), E>,
) -> Result<(), E> {
    let (pages, mut values) = scratch;
    namespace_tree::walk(
        root,
        Index::Attribute,
        geometry,
        pages,
        |offset, page| read(offset, page),
        |address, page| {
            claim(address..address + PAGE_SIZE as u64, None)?;
            let Some(page) = page else {
                return Ok(());
            };
            let leaf = AttributeLeaf::decode(page, address, geometry)
                .ok_or(Invalid("invalid attribute index leaf"))?;
            for record in leaf.records() {
                if !inode_exists(record.inode) {
                    return Err(Invalid("attribute points to a missing inode").into());
                }
                if let Value::External { .. } = record.value {
                    let range = record
                        .value
                        .external_range(geometry)
                        .ok_or(Invalid("invalid attribute value allocation"))?;
                    let offset = range.start;
                    let len = (range.end - offset) as usize;
                    claim(range, Some(record))?;
                    if let Some(values) = values.as_deref_mut() {
                        let bytes = values.get_mut(..len)
                            .ok_or(Invalid("attribute value scratch buffer too small"))?;
                        read(offset, bytes)?;
                        record.value.verify_external(geometry, bytes)
                            .ok_or(Invalid("invalid attribute value checksum"))?;
                    }
                }
            }
            Ok(())
        },
    )
}

impl<'a> AttributeLeaf<'a> {
    pub(crate) fn decode(page: &'a Page, address: u64, geometry: Geometry) -> Option<Self> {
        let mut previous = None;
        SlottedLeaf::decode(page, MAGIC, address, geometry, PREFIX + 1, |bytes| {
            let entry = decode_record(bytes)?;
            if !entry.valid(geometry, address) || previous.is_some_and(|key| key >= entry.key()) {
                return None;
            }
            previous = Some(entry.key());
            Some(entry.row_len())
        })
        .map(Self)
    }

    pub(crate) fn records(&self) -> impl ExactSizeIterator<Item = Attribute<'a>> + '_ {
        (0..self.0.count())
            .map(|index| decode_record(self.0.row(index)).expect("validated attribute row"))
    }

    #[allow(dead_code, reason = "used by the kernel attribute tree writer")]
    pub(crate) fn fit(records: &[Attribute<'_>]) -> usize {
        let mut remaining = CRC - HEADER;
        records.iter().take_while(|record| {
            let size = SLOT + record.row_len();
            if size > remaining {
                return false;
            }
            remaining -= size;
            true
        }).count()
    }

    #[allow(dead_code, reason = "used by the kernel attribute tree writer")]
    pub(crate) fn encode(
        page: &mut Page,
        address: u64,
        geometry: Geometry,
        records: &[Attribute<'_>],
    ) -> Option<()> {
        let count = records.len();
        if !(1..=(CRC - HEADER) / (SLOT + PREFIX + 1)).contains(&count) {
            return None;
        }
        page.fill(0);
        page[..8].copy_from_slice(MAGIC);
        page[8..16].copy_from_slice(&address.to_le_bytes());
        page[16..18].copy_from_slice(&(count as u16).to_le_bytes());
        let mut next = HEADER + count * SLOT;
        for (index, entry) in records.iter().enumerate() {
            if !entry.valid(geometry, address) {
                return None;
            }
            let slot = HEADER + index * SLOT;
            page[slot..slot + SLOT].copy_from_slice(&(next as u16).to_le_bytes());
            let row = page.get_mut(next..CRC)?.get_mut(..entry.row_len())?;
            row[..8].copy_from_slice(&entry.inode.to_le_bytes());
            row[24..26].copy_from_slice(&(entry.name.len() as u16).to_le_bytes());
            let value_at = PREFIX + entry.name.len();
            row[PREFIX..value_at].copy_from_slice(entry.name);
            match entry.value {
                Value::Inline(bytes) => {
                    row[16..20].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
                    row[value_at..].copy_from_slice(bytes);
                }
                Value::External {
                    offset,
                    len,
                    checksum,
                } => {
                    row[8..16].copy_from_slice(&offset.to_le_bytes());
                    row[16..20].copy_from_slice(&len.to_le_bytes());
                    row[20..24].copy_from_slice(&checksum.to_le_bytes());
                }
            }
            next += row.len();
        }
        let checksum = crc32(&page[..CRC]);
        page[CRC..].copy_from_slice(&checksum.to_le_bytes());
        AttributeLeaf::decode(page, address, geometry).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK: u64 = PAGE_SIZE as u64;
    const LEAF: u64 = 2 * BLOCK;

    #[test]
    fn attribute_leaf_fit_counts_slots_and_inline_bytes() {
        let geometry = Geometry::new(LEAF, 32 * BLOCK, 1).unwrap();
        let mut page = [0; PAGE_SIZE];
        let value = [7; INLINE_MAX];
        let records = [b"user.a", b"user.b", b"user.c", b"user.d"].map(|name| Attribute {
            inode: 1,
            name,
            value: Value::Inline(&value),
        });
        let count = AttributeLeaf::fit(&records);
        assert_eq!(count, 3);
        assert!(AttributeLeaf::encode(&mut page, LEAF, geometry, &records).is_none());
        AttributeLeaf::encode(&mut page, LEAF, geometry, &records[..count]).unwrap();
        assert_eq!(AttributeLeaf::decode(&page, LEAF, geometry).unwrap().records().len(), count);
    }

    #[test]
    fn attribute_tree_checks_ownership_before_reading_external_bytes() {
        use core::cell::Cell;
        use std::io;

        let geometry = Geometry::new(LEAF, 32 * BLOCK, 1).unwrap();
        let offset = 3 * BLOCK;
        let payload = [7; 2 * PAGE_SIZE];
        let len = PAGE_SIZE + 1;
        let record = Attribute {
            inode: 2,
            name: b"user.external",
            value: Value::External {
                offset,
                len: len as u32,
                checksum: crc32(&payload[..len]),
            },
        };
        let mut leaf = [0; PAGE_SIZE];
        AttributeLeaf::encode(&mut leaf, LEAF, geometry, &[record]).unwrap();
        let verify = |exists: bool, overlap: bool, damaged: bool| {
            let value_claimed = Cell::new(false);
            let mut claims = Vec::new();
            verify_tree(
                LEAF,
                geometry,
                (&mut [[0; PAGE_SIZE]], Some(&mut [0; 2 * PAGE_SIZE])),
                |at, bytes| -> io::Result<()> {
                    if at == LEAF {
                        bytes.copy_from_slice(&leaf);
                    } else {
                        assert_eq!(at, offset);
                        assert!(exists && !overlap && value_claimed.get());
                        bytes.copy_from_slice(&payload);
                        if damaged {
                            bytes[len - 1] ^= 1;
                        }
                    }
                    Ok(())
                },
                |inode| exists && inode == record.inode,
                |range, owner| {
                    if owner.is_some() {
                        if overlap {
                            return Err(Invalid("conflicting attribute value allocation").into());
                        }
                        assert_eq!(owner, Some(record));
                        value_claimed.set(true);
                    }
                    claims.push(range);
                    Ok(())
                },
            )?;
            Ok::<_, io::Error>(claims)
        };
        assert_eq!(
            verify(true, false, false).unwrap(),
            [LEAF..offset, offset..offset + 2 * BLOCK]
        );
        for (exists, overlap, damaged, error) in [
            (false, false, false, "missing inode"),
            (true, true, false, "conflicting attribute value allocation"),
            (true, false, true, "invalid attribute value checksum"),
        ] {
            assert!(verify(exists, overlap, damaged)
                .unwrap_err()
                .to_string()
                .contains(error));
        }
    }

    #[test]
    fn external_value_claims_padding_and_checks_only_logical_bytes() {
        let geometry = Geometry::new(LEAF, 32 * BLOCK, 1).unwrap();
        let offset = 30 * BLOCK;
        let len = PAGE_SIZE + 1;
        let mut allocation = [39; 2 * PAGE_SIZE];
        let value = Value::External {
            offset,
            len: len as u32,
            checksum: crc32(&allocation[..len]),
        };
        assert_eq!(value.external_range(geometry), Some(offset..32 * BLOCK));
        allocation[len] ^= 1;
        assert_eq!(
            value.verify_external(geometry, &allocation),
            Some(&allocation[..len])
        );
        assert!(value
            .verify_external(geometry, &allocation[..len])
            .is_none());
        allocation[len - 1] ^= 1;
        assert!(value.verify_external(geometry, &allocation).is_none());
    }

    #[test]
    fn attribute_leaf_round_trip_including_maximum_and_empty_values() {
        let geometry = Geometry::new(LEAF, 32 * BLOCK, 1).unwrap();
        let large = [39; VALUE_MAX];
        let records = [
            Attribute {
                inode: 1,
                name: b"user.empty",
                value: Value::Inline(&[]),
            },
            Attribute {
                inode: 1,
                name: b"user.inline",
                value: Value::Inline(b"abc\0def"),
            },
            Attribute {
                inode: 2,
                name: b"system.posix_acl_access",
                value: Value::External {
                    offset: 16 * BLOCK,
                    len: large.len() as u32,
                    checksum: crc32(&large),
                },
            },
        ];
        let mut page = [0; PAGE_SIZE];
        AttributeLeaf::encode(&mut page, LEAF, geometry, &records).unwrap();
        assert_eq!(
            AttributeLeaf::decode(&page, LEAF, geometry)
                .unwrap()
                .records()
                .collect::<Vec<_>>(),
            records
        );
        page[24] ^= 1;
        assert!(AttributeLeaf::decode(&page, LEAF, geometry).is_none());
    }

    #[test]
    fn attribute_tree_enforces_branch_bounds_and_index_type() {
        use crate::namespace_tree::{self, Branch, Child, Index, Key};
        use std::io;

        let root_address = LEAF;
        let leaf_addresses = [3 * BLOCK, 4 * BLOCK];
        let geometry = Geometry::new(LEAF, 32 * BLOCK, 1).unwrap();
        let attributes = [
            Attribute {
                inode: 2,
                name: b"user.a",
                value: Value::Inline(b"one"),
            },
            Attribute {
                inode: 2,
                name: b"user.b",
                value: Value::Inline(b"two"),
            },
        ];
        let mut children = [0, 1].map(|index| Child {
            lower: Key {
                number: attributes[index].inode,
                name: attributes[index].name,
            },
            address: leaf_addresses[index],
        });
        let mut leaves = [[0; PAGE_SIZE]; 2];
        for i in 0..2 {
            AttributeLeaf::encode(
                &mut leaves[i],
                leaf_addresses[i],
                geometry,
                &attributes[i..=i],
            )
            .unwrap();
        }
        let mut root = [0; PAGE_SIZE];
        Branch::encode(
            &mut root,
            Index::Attribute,
            geometry,
            root_address,
            1,
            &children,
        )
        .unwrap();
        let walk = |root, index| {
            let mut pages = Vec::new();
            namespace_tree::walk(
                root_address,
                index,
                geometry,
                &mut [[0; PAGE_SIZE]; 2],
                |at, page| -> io::Result<()> {
                    *page = match at {
                        at if at == root_address => root,
                        at if at == leaf_addresses[0] => leaves[0],
                        at if at == leaf_addresses[1] => leaves[1],
                        _ => panic!("unexpected attribute page"),
                    };
                    Ok(())
                },
                |at, leaf| {
                    pages.push((at, leaf.is_some()));
                    Ok(())
                },
            )?;
            Ok::<_, io::Error>(pages)
        };
        assert_eq!(
            walk(root, Index::Attribute).unwrap(),
            [
                (root_address, false),
                (leaf_addresses[0], true),
                (leaf_addresses[1], true)
            ]
        );
        assert!(walk(root, Index::Directory).is_err());

        children[1].lower.name = b"user.c";
        Branch::encode(
            &mut root,
            Index::Attribute,
            geometry,
            root_address,
            1,
            &children,
        )
        .unwrap();
        assert!(walk(root, Index::Attribute)
            .unwrap_err()
            .to_string()
            .contains("outside its key range"));
    }

    #[test]
    fn attribute_leaf_rejects_invalid_order_names_and_value_allocations() {
        let geometry = Geometry::new(LEAF, 32 * BLOCK, 1).unwrap();
        let mut page = [0; PAGE_SIZE];
        let first = Attribute {
            inode: 1,
            name: b"user.valid",
            value: Value::Inline(b"x"),
        };
        assert!(AttributeLeaf::encode(&mut page, LEAF, geometry, &[first, first]).is_none());
        for name in [
            b"user.".as_slice(),
            b"user.bad\0name",
            b"unknown.name",
            b"system.compressfs.stats",
        ] {
            assert!(AttributeLeaf::encode(
                &mut page,
                LEAF,
                geometry,
                &[Attribute { name, ..first }]
            )
            .is_none());
        }
        for (offset, len) in [
            (LEAF, 1025),
            (31 * BLOCK, 4097),
            (3 * BLOCK + 1, 1025),
            (3 * BLOCK, 1024),
            (3 * BLOCK, 65537),
        ] {
            let value = Value::External {
                offset,
                len,
                checksum: 0,
            };
            assert!(AttributeLeaf::encode(
                &mut page,
                LEAF,
                geometry,
                &[Attribute { value, ..first }]
            )
            .is_none());
        }
        AttributeLeaf::encode(&mut page, LEAF, geometry, &[first]).unwrap();
        let first_row = HEADER + SLOT;
        page[first_row + 16..first_row + 20].copy_from_slice(&u32::MAX.to_le_bytes());
        let checksum = crc32(&page[..CRC]);
        page[CRC..].copy_from_slice(&checksum.to_le_bytes());
        assert!(AttributeLeaf::decode(&page, LEAF, geometry).is_none());
    }
}
