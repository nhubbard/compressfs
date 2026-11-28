// SPDX-License-Identifier: GPL-2.0-only

//! Experimental checkpoint records for paged metadata.

use crate::extent_tree::{self, Extent, Key, PAGE_SIZE};
#[cfg(test)]
use crate::format::crc32;
use std::io;

pub use crate::paged_wire::{Checkpoint, Inode, DATA_START};

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

impl Inode {
    pub fn new(name: &[u8], size: u64) -> io::Result<Self> {
        Ok(Self::from_parts(name, size)?)
    }
}

impl Checkpoint {
    pub fn encode(&self) -> io::Result<[u8; PAGE_SIZE]> {
        let mut page = [0; PAGE_SIZE];
        self.encode_wire(&mut page)?;
        Ok(page)
    }

    pub fn decode(page: &[u8; PAGE_SIZE], slot: u64, device_capacity: u64) -> io::Result<Self> {
        Ok(Self::decode_wire(page, slot, device_capacity)?)
    }

    pub fn lookup(
        &self,
        key: Key,
        read: impl FnMut(u64, &mut [u8; PAGE_SIZE]) -> io::Result<()>,
    ) -> io::Result<Option<Extent>> {
        self.lookup_with_page(key, &mut [0; PAGE_SIZE], read)
    }
}

pub(crate) fn publish_checkpoint(
    checkpoint: &Checkpoint,
    write: impl FnMut(u64, &[u8; PAGE_SIZE]) -> io::Result<()>,
    flush: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    crate::paged_wire::publish(checkpoint, &mut [0; PAGE_SIZE], write, flush)
        .map_err(|failure| failure.into_error())
}

#[derive(Debug)]
pub struct CheckpointSet {
    current: Checkpoint,
    previous: Option<Checkpoint>,
    degraded: bool,
}

impl CheckpointSet {
    pub(crate) fn single(current: Checkpoint) -> Self {
        Self {
            current,
            previous: None,
            degraded: true,
        }
    }

    /// Select the newest valid checkpoint header. A read error is returned to
    /// the caller because an unreadable slot may hide a newer generation.
    pub fn open(
        device_capacity: u64,
        read: impl FnMut(u64, &mut [u8; PAGE_SIZE]) -> io::Result<()>,
    ) -> io::Result<Self> {
        Self::open_inner(device_capacity, false, read).map(|(set, _)| set)
    }

    pub(crate) fn open_for_recovery(
        device_capacity: u64,
        read: impl FnMut(u64, &mut [u8; PAGE_SIZE]) -> io::Result<()>,
    ) -> io::Result<(Self, Option<u64>)> {
        Self::open_inner(device_capacity, true, read)
    }

    fn open_inner(
        device_capacity: u64,
        allow_unreadable: bool,
        mut read: impl FnMut(u64, &mut [u8; PAGE_SIZE]) -> io::Result<()>,
    ) -> io::Result<(Self, Option<u64>)> {
        if device_capacity < DATA_START + PAGE_SIZE as u64 {
            return Err(invalid("device too small for paged checkpoints"));
        }
        let mut unreadable = None;
        let mut read_slot = |slot| {
            let mut page = [0; PAGE_SIZE];
            match read(slot * PAGE_SIZE as u64, &mut page) {
                Ok(()) => {}
                Err(error) if allow_unreadable && error.raw_os_error() == Some(libc::EIO) => {
                    unreadable = Some((slot, error));
                    return Ok((None, false));
                }
                Err(error) => return Err(error),
            }
            Ok::<_, io::Error>((
                Checkpoint::decode(&page, slot, device_capacity).ok(),
                page.iter().all(|&byte| byte == 0),
            ))
        };
        let (left, _) = read_slot(0)?;
        let (right, right_blank) = read_slot(1)?;
        let selected = crate::paged_wire::Retained::select(left, right, right_blank);
        let selected = match selected {
            Ok(selected) => selected,
            Err(error) => return Err(unreadable.map_or_else(|| error.into(), |(_, error)| error)),
        };
        let result = Self {
            current: selected.current,
            previous: selected.previous,
            degraded: selected.degraded,
        };
        Ok((result, unreadable.map(|(slot, _)| slot)))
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
            .map(|usage| (usage.nodes, usage.payloads))
    }

    pub(crate) fn verify_extents(
        &self,
        read: impl FnMut(u64, &mut [u8; PAGE_SIZE]) -> io::Result<()>,
        verify_payload: impl FnMut(Extent) -> io::Result<()>,
    ) -> io::Result<extent_tree::AllocationUsage> {
        let root = |checkpoint: Checkpoint| {
            (
                checkpoint.extent_root,
                checkpoint.sequence,
                checkpoint.capacity,
            )
        };
        let validate_inode = |index: usize, key: Key, extent: Extent| {
            let checkpoint = if index == 0 {
                self.previous.unwrap_or(self.current)
            } else {
                self.current
            };
            Ok::<_, io::Error>(checkpoint.validate_extent(key, extent)?)
        };
        let current = root(self.current);
        let result = if let Some(previous) = self.previous {
            extent_tree::verify_root_allocations(
                &[root(previous), current],
                DATA_START,
                false,
                false,
                read,
                validate_inode,
                verify_payload,
            )
        } else {
            extent_tree::verify_root_allocations(
                &[current],
                DATA_START,
                false,
                false,
                read,
                validate_inode,
                verify_payload,
            )
        }?;
        for (checkpoint, actual) in self
            .previous
            .iter()
            .chain([&self.current])
            .zip(result.payload_per_root)
        {
            if checkpoint
                .inode
                .and_then(|inode| inode.allocated_bytes)
                .is_some_and(|expected| expected != actual.allocated)
            {
                return Err(invalid(
                    "paged inode allocation total does not match extent tree",
                ));
            }
        }
        let formatted = self.previous.unwrap_or(self.current);
        if formatted
            .extent_pages
            .is_some_and(|pages| pages != result.nodes_per_root[0])
        {
            return Err(invalid(
                "paged metadata page total does not match extent tree",
            ));
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_slots_require_adjacent_generations_and_consistent_identity() {
        let old = Checkpoint {
            uuid: [1; 16],
            capacity: 16384,
            sequence: 1,
            extent_root: 0,
            inode: None,
            extent_pages: None,
        };
        let next = Checkpoint {
            capacity: 20480,
            sequence: 2,
            ..old
        };
        let open = |left: Checkpoint| {
            CheckpointSet::open(20480, |offset, page| {
                *page = if offset == 0 { left } else { old }.encode()?;
                Ok(())
            })
        };
        let selected = open(next).unwrap();
        assert_eq!(selected.current(), &next);
        assert_eq!(selected.previous(), Some(&old));
        for invalid in [
            Checkpoint {
                uuid: [2; 16],
                ..next
            },
            Checkpoint {
                sequence: 4,
                ..next
            },
            Checkpoint {
                capacity: 12288,
                ..next
            },
        ] {
            assert_eq!(
                open(invalid).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn publication_never_exposes_a_checkpoint_before_its_payload_is_durable() {
        use std::cell::{Cell, RefCell};

        let old = Checkpoint {
            uuid: [1; 16],
            capacity: 16384,
            sequence: 0,
            extent_root: 0,
            inode: None,
            extent_pages: None,
        };
        let new = Checkpoint {
            sequence: 1,
            extent_root: DATA_START,
            inode: Some(Inode::new(b"sample", 1).unwrap()),
            ..old
        };
        for fail_at in 1..=4 {
            for persist_before_error in [false, true] {
                let steps = Cell::new(0);
                let durable_data = Cell::new(false);
                let durable_slot = RefCell::new([0; PAGE_SIZE]);
                let pending_slot = RefCell::new(None);
                let injected = || io::Error::from_raw_os_error(libc::EIO);
                let result = crate::paged_wire::publish(
                    &new,
                    &mut [0; PAGE_SIZE],
                    |offset, page| {
                        assert_eq!(offset, PAGE_SIZE as u64);
                        assert!(durable_data.get());
                        steps.set(steps.get() + 1);
                        if steps.get() == fail_at {
                            if persist_before_error {
                                *durable_slot.borrow_mut() = *page;
                            } else {
                                durable_slot.borrow_mut()[..128].copy_from_slice(&page[..128]);
                            }
                            return Err(injected());
                        }
                        *pending_slot.borrow_mut() = Some(*page);
                        Ok(())
                    },
                    || {
                        steps.set(steps.get() + 1);
                        if steps.get() != fail_at || persist_before_error {
                            durable_data.set(true);
                            if let Some(page) = pending_slot.borrow_mut().take() {
                                *durable_slot.borrow_mut() = page;
                            }
                        }
                        if steps.get() == fail_at {
                            Err(injected())
                        } else {
                            Ok(())
                        }
                    },
                );
                use crate::paged_wire::PublishFailure;
                assert!(match fail_at {
                    1 => matches!(result, Err(PublishFailure::BeforeSlot(_))),
                    2 | 3 => matches!(result, Err(PublishFailure::SlotUncertain(_))),
                    _ => result.is_ok(),
                });
                let recovered = CheckpointSet::open(old.capacity, |offset, page| {
                    *page = if offset == 0 {
                        old.encode()?
                    } else {
                        *durable_slot.borrow()
                    };
                    Ok(())
                })
                .unwrap();
                let published = fail_at == 4 || (fail_at > 1 && persist_before_error);
                assert_eq!(recovered.current(), if published { &new } else { &old });
                if published {
                    assert!(durable_data.get());
                    assert_eq!(recovered.previous(), Some(&old));
                }
            }
        }
    }

    #[test]
    fn copy_repair_can_select_either_surviving_slot_after_eio() {
        let checkpoint = Checkpoint {
            uuid: [1; 16],
            capacity: 16384,
            sequence: 0,
            extent_root: 0,
            inode: None,
            extent_pages: None,
        };
        for failed_slot in [0, 1] {
            let surviving = Checkpoint {
                sequence: 1 - failed_slot,
                ..checkpoint
            };
            let read = |offset, page: &mut [u8; PAGE_SIZE]| {
                if offset == failed_slot * PAGE_SIZE as u64 {
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                }
                *page = surviving.encode()?;
                Ok(())
            };
            assert_eq!(
                CheckpointSet::open(checkpoint.capacity, read)
                    .unwrap_err()
                    .raw_os_error(),
                Some(libc::EIO)
            );
            let (set, unreadable) =
                CheckpointSet::open_for_recovery(checkpoint.capacity, read).unwrap();
            assert_eq!(unreadable, Some(failed_slot));
            assert_eq!(set.current(), &surviving);
            assert!(set.degraded());
        }
        let error = CheckpointSet::open_for_recovery(checkpoint.capacity, |_, _| {
            Err(io::Error::from_raw_os_error(libc::EIO))
        })
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
    }

    #[test]
    fn selects_retained_headers_and_falls_back_only_on_invalid_metadata() {
        let old = Checkpoint {
            uuid: [1; 16],
            capacity: 16384,
            sequence: 0,
            extent_root: 0,
            inode: None,
            extent_pages: None,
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
            inode: Some(Inode::new(b"sample", 1).unwrap()),
            extent_pages: None,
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
            inode: Some(Inode::new(b"sample", 1).unwrap()),
            extent_pages: None,
        };
        let mut page = checkpoint.encode().unwrap();
        assert_eq!(Checkpoint::decode(&page, 1, 16384).unwrap(), checkpoint);
        let mut orphan = page;
        orphan[48..144].fill(0);
        let crc = crc32(&orphan[..PAGE_SIZE - 4]);
        orphan[PAGE_SIZE - 4..].copy_from_slice(&crc.to_le_bytes());
        assert!(Checkpoint::decode(&orphan, 1, 16384).is_err());
        assert!(Checkpoint {
            inode: None,
            ..checkpoint
        }
        .encode()
        .is_err());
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
        let key = (1, 9);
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
            inode: Some(Inode::new(b"sample", 9 * crate::format::CHUNK as u64 + 1).unwrap()),
            extent_pages: None,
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
