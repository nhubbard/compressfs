// SPDX-License-Identifier: GPL-2.0-only

use super::{
    cfs_read_bytes, extent_wire, fill_paged_chunk, format, Buffer, Entry, MountInfo, ReadState,
};
use core::{ffi::c_void, mem::size_of, ptr, slice};
use kernel::{
    alloc::{flags::GFP_KERNEL, KBox, KVec},
    error::{
        code::{EROFS, EUCLEAN},
        Result,
    },
};

#[path = "../format/directory_page.rs"]
#[allow(dead_code, unreachable_pub, reason = "shared offline wire codec")]
mod directory_page;
#[path = "../format/indexed_checkpoint.rs"]
#[allow(dead_code, unreachable_pub, reason = "shared offline wire codec")]
mod indexed_checkpoint;
#[path = "../format/inode_page.rs"]
#[allow(dead_code, unreachable_pub, reason = "shared offline wire codec")]
mod inode_page;

use directory_page::DirectoryLeaf;
use indexed_checkpoint::{IndexedCheckpoint, IndexedCheckpoints};
use inode_page::{InodeLeaf, InodeRecord};

const PAGE: usize = extent_wire::PAGE_SIZE;
const START: u64 = crate::paged_wire::DATA_START;

struct IndexedMount {
    checkpoint: IndexedCheckpoint,
    inodes: KVec<InodeRecord>,
    directory_page: Option<Buffer>,
}

impl IndexedMount {
    fn inode(&self, number: u64) -> Option<InodeRecord> {
        self.inodes
            .binary_search_by_key(&number, |inode| inode.number)
            .ok()
            .map(|index| self.inodes[index])
    }

    fn directory(&self) -> Result<Option<DirectoryLeaf<'_>>> {
        self.directory_page
            .as_ref()
            .map(|page| {
                DirectoryLeaf::decode(
                    page.bytes().try_into().map_err(|_| EUCLEAN)?,
                    self.checkpoint.directory_root,
                    START,
                    self.checkpoint.capacity,
                )
                .map_err(|_| EUCLEAN)
            })
            .transpose()
    }
}

impl From<indexed_checkpoint::InvalidIndexedCheckpoint> for kernel::error::Error {
    fn from(_: indexed_checkpoint::InvalidIndexedCheckpoint) -> Self {
        EUCLEAN
    }
}

fn directory(record: InodeRecord) -> bool {
    record.mode & 0o170000 == 0o040000
}

#[no_mangle]
unsafe extern "C" fn cfs_load_indexed(
    sb: *mut c_void,
    capacity: u64,
    writable: bool,
    metadata: *mut *mut u8,
    length: *mut usize,
    info: *mut MountInfo,
    uuid: *mut [u8; 16],
    sequence: *mut u64,
    degraded: *mut bool,
) -> i32 {
    let result = (|| -> Result {
        let mut inode_page = Buffer::new(PAGE)?;
        let retained = IndexedCheckpoints::load(
            capacity,
            inode_page.bytes_mut().try_into().map_err(|_| EUCLEAN)?,
            |offset, page| {
                // SAFETY: The block device stays live and page is exclusive.
                kernel::error::to_result(unsafe {
                    cfs_read_bytes(sb, offset, page.as_mut_ptr(), PAGE)
                })
            },
        )?;
        if writable {
            return Err(EROFS);
        }
        let checkpoint = retained.current;
        inode_page.read(sb, checkpoint.inode_root)?;
        let directory_page = if checkpoint.directory_root != 0 {
            let mut page = Buffer::new(PAGE)?;
            page.read(sb, checkpoint.directory_root)?;
            Some(page)
        } else {
            None
        };
        let leaf = InodeLeaf::decode(
            inode_page.bytes().try_into().map_err(|_| EUCLEAN)?,
            checkpoint.inode_root,
            START,
            checkpoint.capacity,
        )
        .map_err(|_| EUCLEAN)?;
        let mut inodes = KVec::new();
        for inode in leaf.records() {
            inodes.push(inode, GFP_KERNEL)?;
        }
        let mount = IndexedMount {
            checkpoint,
            inodes,
            directory_page,
        };
        let names = mount.directory()?;
        let root = mount
            .inode(1)
            .filter(|&inode| directory(inode))
            .ok_or(EUCLEAN)?;
        let count = mount.inodes.len();
        if mount.inodes.iter().any(|inode| {
            inode.number >= checkpoint.next_inode || usize::try_from(inode.number).is_err()
        }) {
            return Err(EUCLEAN);
        }
        if let Some(names) = names.as_ref() {
            for entry in names.records() {
                mount
                    .inode(entry.parent)
                    .filter(|&inode| directory(inode))
                    .ok_or(EUCLEAN)?;
                mount
                    .inode(entry.inode)
                    .filter(|inode| inode.links > 0)
                    .ok_or(EUCLEAN)?;
            }
        }
        for inode in mount
            .inodes
            .iter()
            .copied()
            .filter(|&inode| directory(inode) && inode.number != 1)
        {
            let names = names.as_ref().ok_or(EUCLEAN)?;
            let mut number = inode.number;
            for _ in 0..count {
                let mut parents = names.records().filter(move |entry| entry.inode == number);
                number = parents.next().ok_or(EUCLEAN)?.parent;
                if parents.next().is_some() {
                    return Err(EUCLEAN);
                }
                if number == 1 {
                    break;
                }
            }
            if number != 1 {
                return Err(EUCLEAN);
            }
        }
        let boxed = KBox::new(mount, GFP_KERNEL)?;
        // SAFETY: The outputs are distinct writable slots owned by the mount caller.
        unsafe {
            info.write(MountInfo {
                image_len: checkpoint.capacity,
                free_blocks: 0,
                max_file_size: crate::disk_v2::MAX_SIZE,
                max_extents: 0,
                entries: (count - 1) as u32,
                file_slots: count as u32,
                subdirs: root.links - 2,
                max_stored: format::MAX_STORED,
                chunk_size: format::CHUNK,
                write_batch: 0,
                name_max: directory_page::NAME_MAX,
            });
            metadata.write(KBox::into_raw(boxed).cast());
            length.write(size_of::<IndexedMount>());
            uuid.write(checkpoint.uuid);
            sequence.write(checkpoint.sequence);
            degraded.write(retained.degraded);
        }
        Ok(())
    })();
    result.map_or_else(|e| e.to_errno(), |()| 0)
}

#[no_mangle]
unsafe extern "C" fn cfs_drop_indexed(bytes: *mut u8) {
    // SAFETY: The pointer came from KBox::into_raw and teardown ends all borrows.
    unsafe { drop(KBox::from_raw(bytes.cast::<IndexedMount>())) };
}

#[no_mangle]
unsafe extern "C" fn cfs_indexed_entry(
    bytes: *const u8,
    parent: u64,
    selector: usize,
    name: *const u8,
    out: *mut Entry,
) -> i32 {
    let result = (|| -> Result<Option<Entry>> {
        // SAFETY: Mount state is live and immutable until unmount.
        let mount = unsafe { &*bytes.cast::<IndexedMount>() };
        let (number, label) = if parent == 0 {
            (1, &[][..])
        } else {
            let Some(directory) = mount.directory()? else {
                return Ok(None);
            };
            let found = if name.is_null() {
                directory
                    .records()
                    .filter(|entry| entry.parent == parent)
                    .nth(selector)
            } else {
                // SAFETY: The caller lends exactly selector bytes from a live qstr.
                let name = unsafe { slice::from_raw_parts(name, selector) };
                directory
                    .records()
                    .find(|entry| entry.parent == parent && entry.name == name)
            };
            let Some(found) = found else {
                return Ok(None);
            };
            (found.inode, found.name)
        };
        let inode = mount
            .inode(number)
            .filter(|inode| inode.links > 0)
            .ok_or(EUCLEAN)?;
        let is_dir = directory(inode);
        Ok(Some(Entry {
            name: if label.is_empty() {
                ptr::null()
            } else {
                label.as_ptr()
            },
            len: label.len(),
            size: inode.size,
            blocks: inode.allocated / 512,
            mtime_ns: 0,
            atime_ns: 0,
            ctime_ns: 0,
            index: (number as usize).saturating_sub(2),
            directory: is_dir,
            mode: inode.mode & 0o777,
            uid: inode.uid,
            gid: inode.gid,
            parent: 0,
            subdirs: if is_dir { inode.links - 2 } else { 0 },
        }))
    })();
    match result {
        Ok(Some(entry)) => {
            // SAFETY: The caller lends an aligned exclusive output slot.
            unsafe { out.write(entry) };
            1
        }
        Ok(None) => 0,
        Err(error) => error.to_errno(),
    }
}

pub(super) unsafe fn read_span(
    state: &mut ReadState,
    bytes: *const u8,
    index: usize,
    offset: u64,
    span_len: usize,
) -> Result<(*const u8, usize)> {
    // SAFETY: The caller pins immutable indexed metadata and exclusive scratch.
    let mount = unsafe { &*bytes.cast::<IndexedMount>() };
    let number = (index as u64).checked_add(2).ok_or(EUCLEAN)?;
    let inode = mount
        .inode(number)
        .filter(|&inode| !directory(inode))
        .ok_or(EUCLEAN)?;
    if offset >= inode.size {
        return Ok((state.decoded, 0));
    }
    let checkpoint = mount.checkpoint;
    // SAFETY: The stored workspace covers at least a complete metadata page.
    let page = unsafe { &mut *state.stored.cast::<extent_wire::Page>() };
    let chunk = offset / format::CHUNK as u64;
    let Some(extent) = extent_wire::lookup(
        checkpoint.extent_root,
        START,
        checkpoint.capacity,
        checkpoint.sequence,
        (number, chunk as u32),
        page,
        |at, page| {
            // SAFETY: The mount and writable page stay live through the read.
            kernel::error::to_result(unsafe {
                cfs_read_bytes(state.sb, at, page.as_mut_ptr(), PAGE)
            })
        },
    )?
    else {
        return Ok((state.decoded, 0));
    };
    if chunk * format::CHUNK as u64 + u64::from(extent.visible) > inode.size {
        return Err(EUCLEAN);
    }
    let within = (offset % format::CHUNK as u64) as usize;
    let len = span_len.min((extent.visible as usize).saturating_sub(within));
    if len == 0 {
        return Ok((state.decoded, 0));
    }
    // SAFETY: Bounds above and the extent decoder establish the valid span.
    unsafe {
        fill_paged_chunk(state, extent)?;
        Ok((state.decoded.add(within), len))
    }
}
