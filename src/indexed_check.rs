// SPDX-License-Identifier: GPL-2.0-only

use crate::{
    check::read_paged_payload,
    directory_page::DirectoryLeaf,
    extent_tree::{self, PAGE_SIZE},
    extent_wire::Geometry,
    format::{CHUNK, MAX_STORED},
    indexed_checkpoint::{IndexedCheckpoint, IndexedCheckpoints, InvalidIndexedCheckpoint},
    inode_page::{InodeLeaf, InodeRecord},
    namespace_tree::{self, Index},
    paged_wire::DATA_START,
};
use std::{collections::BTreeMap, fs::File, io, os::unix::fs::FileExt};

fn malformed(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

impl From<InvalidIndexedCheckpoint> for io::Error {
    fn from(_: InvalidIndexedCheckpoint) -> Self {
        malformed("invalid indexed checkpoint set")
    }
}

struct InodeUsage {
    record: InodeRecord,
    references: u32,
    subdirectories: u32,
    parent: Option<u64>,
    allocated: u64,
}

impl InodeUsage {
    fn directory(&self) -> bool {
        self.record.mode & 0o170000 == 0o040000
    }
}

fn namespace(
    file: &File,
    checkpoint: IndexedCheckpoint,
    metadata: &mut BTreeMap<u64, (Index, u64)>,
) -> io::Result<BTreeMap<u64, InodeUsage>> {
    let geometry = Geometry::new(DATA_START, checkpoint.capacity, checkpoint.sequence)?;
    let read = |offset, page: &mut [u8; PAGE_SIZE]| file.read_exact_at(page, offset);
    let mut scratch = vec![[0; PAGE_SIZE]; usize::from(namespace_tree::MAX_LEVEL) + 1];
    let mut claim = |address, index| {
        if metadata
            .insert(address, (index, checkpoint.sequence))
            .is_some_and(|(old, sequence)| old != index || sequence == checkpoint.sequence)
        {
            return Err(malformed("conflicting namespace page ownership"));
        }
        Ok(())
    };
    let mut inodes = BTreeMap::new();
    namespace_tree::walk(
        checkpoint.inode_root,
        Index::Inode,
        geometry,
        &mut scratch,
        read,
        |address, page| {
            claim(address, Index::Inode)?;
            let Some(page) = page else {
                return Ok(());
            };
            let leaf = InodeLeaf::decode(page, address, DATA_START, checkpoint.capacity)
                .map_err(|_| malformed("invalid inode index leaf"))?;
            for record in leaf.records() {
                if record.number >= checkpoint.next_inode {
                    return Err(malformed("inode number exceeds checkpoint watermark"));
                }
                inodes.insert(
                    record.number,
                    InodeUsage {
                        record,
                        references: 0,
                        subdirectories: 0,
                        parent: None,
                        allocated: 0,
                    },
                );
            }
            Ok(())
        },
    )?;
    if !inodes.get(&1).is_some_and(InodeUsage::directory) {
        return Err(malformed("missing indexed root directory"));
    }
    namespace_tree::walk(
        checkpoint.directory_root,
        Index::Directory,
        geometry,
        &mut scratch,
        read,
        |address, page| {
            claim(address, Index::Directory)?;
            let Some(page) = page else {
                return Ok(());
            };
            let directory = DirectoryLeaf::decode(page, address, DATA_START, checkpoint.capacity)
                .map_err(|_| malformed("invalid directory index leaf"))?;
            for entry in directory.records() {
                let target = inodes
                    .get_mut(&entry.inode)
                    .ok_or_else(|| malformed("directory entry points to a missing inode"))?;
                target.references = target
                    .references
                    .checked_add(1)
                    .ok_or_else(|| malformed("file link count overflows"))?;
                let is_directory = target.directory();
                if is_directory && target.parent.replace(entry.parent).is_some() {
                    return Err(malformed("directory has more than one parent"));
                }
                let parent = inodes
                    .get_mut(&entry.parent)
                    .filter(|inode| inode.directory())
                    .ok_or_else(|| malformed("directory entry has an invalid parent"))?;
                parent.subdirectories = parent
                    .subdirectories
                    .checked_add(u32::from(is_directory))
                    .ok_or_else(|| malformed("directory link count overflows"))?;
            }
            Ok(())
        },
    )?;
    for inode in inodes.values() {
        if inode.directory() {
            if Some(inode.record.links) != inode.subdirectories.checked_add(2) {
                return Err(malformed("invalid directory link count"));
            }
            let mut ancestor = inode.record.number;
            for _ in 0..inodes.len() {
                if ancestor == 1 {
                    break;
                }
                ancestor = inodes[&ancestor]
                    .parent
                    .ok_or_else(|| malformed("unreachable indexed directory"))?;
            }
            if ancestor != 1 {
                return Err(malformed("cycle in indexed directory ancestry"));
            }
        } else if inode.record.links != inode.references {
            return Err(malformed("invalid file link count"));
        }
    }
    Ok(inodes)
}

pub(crate) fn load(file: &File, capacity: u64) -> io::Result<IndexedCheckpoints> {
    IndexedCheckpoints::load(capacity, &mut [0; PAGE_SIZE], |offset, page| {
        file.read_exact_at(page, offset)
    })
}

pub(crate) fn verify(file: &File, retained: &IndexedCheckpoints) -> io::Result<(usize, u64)> {
    let read = |offset, page: &mut [u8; PAGE_SIZE]| file.read_exact_at(page, offset);
    let checkpoints: Vec<_> = retained
        .previous
        .into_iter()
        .chain([retained.current])
        .collect();
    let mut namespaces = Vec::new();
    let mut roots = Vec::new();
    let mut metadata = BTreeMap::new();
    for checkpoint in checkpoints.iter().copied() {
        namespaces.push(namespace(file, checkpoint, &mut metadata)?);
        roots.push((
            checkpoint.extent_root,
            checkpoint.sequence,
            checkpoint.capacity,
        ));
    }
    if let Some(previous) = retained.previous {
        if namespaces[1]
            .keys()
            .any(|number| *number < previous.next_inode && !namespaces[0].contains_key(number))
        {
            return Err(malformed("indexed inode number was reused"));
        }
    }
    let mut packed = vec![0; MAX_STORED];
    let mut decoded = vec![0; CHUNK];
    let usage = extent_tree::verify_root_allocations(
        &roots,
        DATA_START,
        read,
        |index, (number, chunk), extent| {
            let inode = namespaces[index]
                .get_mut(&number)
                .filter(|inode| !inode.directory())
                .ok_or_else(|| malformed("extent has no regular inode"))?;
            let end = u64::from(chunk) * CHUNK as u64 + u64::from(extent.visible);
            if end > inode.record.size {
                return Err(malformed("extent lies outside its inode"));
            }
            inode.allocated = inode
                .allocated
                .checked_add(u64::from(extent.stored).next_multiple_of(PAGE_SIZE as u64))
                .ok_or_else(|| malformed("inode allocation total overflows"))?;
            Ok(())
        },
        |extent| read_paged_payload(file, extent, &mut packed, &mut decoded),
    )?;
    let mut free = usage
        .free_ranges(DATA_START, retained.current.capacity)
        .peekable();
    for address in metadata.into_keys() {
        while free.peek().is_some_and(|range| range.end <= address) {
            free.next();
        }
        if !free
            .peek()
            .is_some_and(|range| range.start <= address && address + PAGE_SIZE as u64 <= range.end)
        {
            return Err(malformed("namespace page overlaps an extent allocation"));
        }
    }
    if namespaces
        .iter()
        .flat_map(BTreeMap::values)
        .any(|inode| inode.record.allocated != inode.allocated)
    {
        return Err(malformed(
            "indexed inode allocation total does not match its extents",
        ));
    }
    Ok((namespaces.last().map_or(0, BTreeMap::len), usage.payloads))
}

pub(crate) fn check(file: &File, capacity: u64) -> io::Result<u8> {
    let retained = load(file, capacity)?;
    let (inodes, payloads) = verify(file, &retained)?;
    let sequence = retained.current.sequence;
    if retained.degraded {
        eprintln!(
            "fsck.compressfs: verified indexed sequence {sequence}, alternate checkpoint invalid"
        );
        Ok(4)
    } else {
        println!(
            "Verified indexed sequence {sequence}, {inodes} inode(s), {payloads} unique payload(s)"
        );
        Ok(0)
    }
}
