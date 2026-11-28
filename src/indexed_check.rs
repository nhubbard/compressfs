// SPDX-License-Identifier: GPL-2.0-only

use crate::{
    attribute_page::{self, Value},
    check::{read_checked_paged_payload, verify_paged_payload, verify_paged_payload_bytes},
    directory_page::{DirectoryLeaf, DirectoryRecord},
    extent_tree::{self, PAGE_SIZE},
    extent_wire::{Geometry, PayloadTotals},
    format::{CHUNK, MAX_STORED},
    indexed_checkpoint::{
        load_attribute_pair, AttributeCheckpoint, IndexedCheckpoint, IndexedCheckpoints, IndexedFormat,
        InvalidIndexedCheckpoint,
    },
    inode_page::{InodeLeaf, InodeRecord},
    migration_progress::{self, Progress},
    namespace_tree::{self, Index},
    paged_wire::DATA_START,
};
use std::{cell::Cell, collections::BTreeMap, fs::File, io, os::unix::fs::FileExt};

fn malformed(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

impl std::fmt::Display for InvalidIndexedCheckpoint {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Invalid => "invalid indexed checkpoint set",
            Self::UnsupportedFields => "unsupported indexed checkpoint fields",
        })
    }
}

impl std::error::Error for InvalidIndexedCheckpoint {}

impl From<InvalidIndexedCheckpoint> for io::Error {
    fn from(error: InvalidIndexedCheckpoint) -> Self {
        io::Error::new(io::ErrorKind::InvalidData, error)
    }
}

pub(crate) fn unsupported_fields(error: &io::Error) -> bool {
    error.get_ref().and_then(|cause| cause.downcast_ref::<InvalidIndexedCheckpoint>())
        == Some(&InvalidIndexedCheckpoint::UnsupportedFields)
}

struct InodeUsage {
    record: InodeRecord,
    references: u32,
    subdirectories: u32,
    parent: Option<u64>,
    rooted: Cell<bool>,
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
    let address = std::cell::Cell::new(DATA_START);
    let read = |offset, page: &mut [u8; PAGE_SIZE]| {
        address.set(offset);
        file.read_exact_at(page, offset)
    };
    let tree_error = |name, error: io::Error| match error.kind() {
        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => io::Error::new(
            error.kind(),
            format!(
                "checkpoint sequence {}, {name} index, byte offset {}: {error}",
                checkpoint.sequence,
                address.get()
            ),
        ),
        _ if error.raw_os_error() == Some(libc::EIO) => extent_tree::IndexedReadIo::context(
            error, checkpoint.sequence, format!("{name} index"), address.get(),
        ),
        _ => error,
    };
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
                if checkpoint.format != IndexedFormat::Packed
                    && !record.allocated.is_multiple_of(PAGE_SIZE as u64)
                {
                    return Err(malformed("invalid indexed inode allocation alignment"));
                }
                if record.is_symlink()
                    && checkpoint.format == crate::indexed_checkpoint::IndexedFormat::Classic
                {
                    return Err(malformed("symbolic link requires extended indexed format"));
                }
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
                        rooted: Cell::new(record.number == 1),
                        allocated: 0,
                    },
                );
            }
            Ok(())
        },
    )
    .map_err(|error| tree_error("inode", error))?;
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
    )
    .map_err(|error| tree_error("directory", error))?;
    verify_links(&inodes)?;
    Ok(inodes)
}

fn verify_links(inodes: &BTreeMap<u64, InodeUsage>) -> io::Result<()> {
    let parent = |inode: &InodeUsage| {
        inode
            .parent
            .and_then(|number| inodes.get(&number))
            .ok_or_else(|| malformed("unreachable indexed directory"))
    };
    for inode in inodes.values() {
        if inode.directory() {
            if Some(inode.record.links) != inode.subdirectories.checked_add(2) {
                return Err(malformed("invalid directory link count"));
            }
            let mut ancestor = inode;
            for _ in 0..inodes.len() {
                if ancestor.rooted.get() {
                    break;
                }
                ancestor = parent(ancestor)?;
            }
            if !ancestor.rooted.get() {
                return Err(malformed("cycle in indexed directory ancestry"));
            }
            // Cache only paths that reach the root. Each valid ancestor is
            // traversed at most twice, even when inode order opposes depth.
            let mut ancestor = inode;
            while !ancestor.rooted.replace(true) {
                ancestor = parent(ancestor)?;
            }
        } else if inode.record.links != inode.references {
            return Err(malformed("invalid file link count"));
        }
    }
    Ok(())
}

pub(crate) fn load(file: &File, capacity: u64) -> io::Result<IndexedCheckpoints> {
    IndexedCheckpoints::load(capacity, &mut [0; PAGE_SIZE], |offset, page| {
        file.read_exact_at(page, offset)
    })
}

// A failed read must never be mistaken for a blank alternate slot.
fn read_checkpoint(
    file: &File,
    offset: u64,
    page: &mut [u8; PAGE_SIZE],
    unreadable: &mut Option<io::Error>,
) -> io::Result<()> {
    match file.read_exact_at(page, offset) {
        Err(error) if error.raw_os_error() == Some(libc::EIO) => {
            eprintln!("indexed checkpoint at byte {offset} could not be read");
            *unreadable = Some(error);
            page.fill(0xff);
            Ok(())
        }
        result => result,
    }
}

fn load_readable(file: &File, capacity: u64) -> io::Result<IndexedCheckpoints> {
    let mut unreadable = None;
    let selected = IndexedCheckpoints::load(capacity, &mut [0; PAGE_SIZE], |offset, page| {
        read_checkpoint(file, offset, page, &mut unreadable)
    });
    selected.map_err(|error| {
        if unsupported_fields(&error) {
            error
        } else {
            unreadable.unwrap_or(error)
        }
    })
}

#[derive(Clone, Copy)]
enum FileSelection {
    None,
    Inode(u64),
    LinkedFiles,
}

impl FileSelection {
    fn includes(self, record: InodeRecord) -> bool {
        match self {
            Self::None => false,
            Self::Inode(number) => record.number == number,
            Self::LinkedFiles => record.links != 0 && record.mode & 0o170000 == 0o100000,
        }
    }
}

pub(crate) struct NamespaceTotals {
    files: Vec<(InodeRecord, PayloadTotals)>,
    pub inodes: usize,
    pub orphan_inodes: usize,
    pub orphan_allocated_bytes: u64,
    pub recompress_candidates: u64,
    pub logical_bytes: Option<u64>,
    pub retained_only_bytes: u64,
}

pub(crate) fn verify(
    file: &File,
    retained: &IndexedCheckpoints,
) -> io::Result<(NamespaceTotals, extent_tree::AllocationUsage)> {
    let (totals, usage) = verify_layout(file, retained)?;
    verify_payloads(file, retained, &usage, None)?;
    Ok((totals, usage))
}

fn verify_payloads(
    file: &File,
    retained: &IndexedCheckpoints,
    usage: &extent_tree::AllocationUsage,
    label: Option<&str>,
) -> io::Result<()> {
    let mut progress = label.map(|label| Progress::new(label, usage.payloads, "payloads"));
    let mut decoded = vec![0; CHUNK];
    let mut decoder = crate::codec::Decoder::default();
    let mut sequences = [retained.current.sequence; 2];
    if let Some(previous) = retained.previous {
        sequences[0] = previous.sequence;
    }
    usage.verify_payloads(
        sequences,
        |offset, bytes| file.read_exact_at(bytes, offset),
        |extent, bytes| {
            verify_paged_payload_bytes(extent, bytes, &mut decoded, &mut decoder)?;
            if let Some(progress) = &mut progress {
                progress.advance(1);
            }
            Ok(())
        },
    )?;
    if let Some(progress) = progress {
        progress.finish();
    }
    Ok(())
}

pub(crate) fn read_link_target(
    file: &File,
    inode: InodeRecord,
    chunk: u32,
    extent: extent_tree::Extent,
    page: &mut [u8; PAGE_SIZE],
) -> io::Result<usize> {
    if !inode.is_symlink() || !inode.symlink_extent_valid(chunk, extent) {
        return Err(malformed("invalid symbolic link extent"));
    }
    let length = extent.stored as usize;
    let target = &mut page[..length];
    file.read_exact_at(target, extent.offset)?;
    if target.contains(&0) || crate::crc32(target) != extent.crc {
        return Err(malformed("invalid symbolic link target"));
    }
    Ok(length)
}

pub(crate) fn verify_layout(
    file: &File,
    retained: &IndexedCheckpoints,
) -> io::Result<(NamespaceTotals, extent_tree::AllocationUsage)> {
    verify_layout_with_link_targets(file, retained, true, FileSelection::None)
}

fn verify_layout_with_link_targets(
    file: &File,
    retained: &IndexedCheckpoints,
    verify_link_targets: bool,
    file_selection: FileSelection,
) -> io::Result<(NamespaceTotals, extent_tree::AllocationUsage)> {
    verify_layout_with_attributes(file, retained, verify_link_targets, file_selection, [0; 2])
}

fn verify_layout_with_attributes(
    file: &File,
    retained: &IndexedCheckpoints,
    verify_link_targets: bool,
    file_selection: FileSelection,
    attribute_roots: [u64; 2],
) -> io::Result<(NamespaceTotals, extent_tree::AllocationUsage)> {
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
    let current_index = usize::from(retained.previous.is_some());
    let mut recompress_candidates = 0;
    let mut file_payload = BTreeMap::<u64, PayloadTotals>::new();
    let mut usage = extent_tree::verify_root_allocations(
        &roots,
        DATA_START,
        retained.current.format == IndexedFormat::Packed,
        true,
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
            if inode.record.is_symlink() {
                if !inode.record.symlink_extent_valid(chunk, extent) {
                    return Err(malformed("invalid symbolic link extent"));
                }
                if verify_link_targets {
                    read_link_target(file, inode.record, chunk, extent, &mut [0; PAGE_SIZE])?;
                }
            }
            let allocated = extent.allocated();
            if index == current_index && inode.record.links != 0 && allocated > PAGE_SIZE as u64 {
                recompress_candidates += 1;
            }
            if index == current_index && file_selection.includes(inode.record) {
                file_payload.entry(number).or_default().add(PayloadTotals::from_extent(extent))?;
            }
            inode.allocated = inode
                .allocated
                .checked_add(allocated)
                .ok_or_else(|| malformed("inode allocation total overflows"))?;
            Ok(())
        },
        |_| Ok(()),
    )?;
    let retained_namespace_pages = metadata
        .values()
        .filter(|(_, sequence)| *sequence != retained.current.sequence)
        .count() as u64;
    let mut retained_only_bytes = (retained_namespace_pages + usage.nodes
        - usage.nodes_per_root[current_index])
        * PAGE_SIZE as u64
        + (usage.payload_bytes - usage.payload_per_root[current_index].allocated);
    for address in metadata.into_keys() {
        usage.claim_namespace_page(address)?;
    }
    if attribute_roots != [0; 2] {
        let mut pages = vec![[0; PAGE_SIZE]; usize::from(namespace_tree::MAX_LEVEL) + 1];
        let mut values = vec![0; 64 * 1024];
        let mut claims = BTreeMap::new();
        for (index, (checkpoint, namespace)) in checkpoints.iter().zip(&namespaces).enumerate() {
            let geometry = Geometry::new(DATA_START, checkpoint.capacity, checkpoint.sequence)?;
            let address = Cell::new(attribute_roots[index]);
            attribute_page::verify_tree(
                attribute_roots[index],
                geometry,
                (&mut pages, verify_link_targets.then_some(&mut values)),
                |offset, bytes| {
                    address.set(offset);
                    file.read_exact_at(bytes, offset)
                },
                |entry| namespace.get(&entry.inode).map(|inode| inode.record.mode)
                    .ok_or_else(|| malformed("attribute points to a missing inode")),
                |range, record| {
                    let owner = record.map(|entry| {
                        let Value::External { len, checksum, .. } = entry.value else {
                            unreachable!("attribute value claim requires an external record");
                        };
                        (entry.inode, entry.name.to_vec(), len, checksum)
                    });
                    if let Some((end, previous_owner, last_index)) = claims.get_mut(&range.start) {
                        if *end != range.end || *previous_owner != owner || *last_index == index {
                            return Err(malformed("conflicting attribute allocation ownership"));
                        }
                        *last_index = index;
                    } else {
                        usage.claim_metadata_range(range.clone())?;
                        claims.insert(range.start, (range.end, owner, index));
                    }
                    Ok(())
                },
            ).map_err(|error: io::Error| {
                if error.raw_os_error() == Some(libc::EIO) {
                    extent_tree::IndexedReadIo::context(
                        error, checkpoint.sequence, String::from("attribute index"), address.get(),
                    )
                } else {
                    io::Error::new(error.kind(), format!(
                        "checkpoint sequence {}, attribute index: {error}", checkpoint.sequence
                    ))
                }
            })?;
        }
        retained_only_bytes += claims.iter()
            .filter(|(_, (_, _, index))| *index != current_index)
            .map(|(start, (end, _, _))| end - start)
            .sum::<u64>();
    }
    for (checkpoint, namespace) in checkpoints.iter().zip(&namespaces) {
        if let Some(inode) = namespace
            .values()
            .find(|inode| inode.record.allocated != inode.allocated)
        {
            return Err(malformed(&format!(
                "checkpoint sequence {}, inode {}: allocation total does not match its extents \
                 (inode records {} bytes, extents account for {} bytes)",
                checkpoint.sequence, inode.record.number, inode.record.allocated, inode.allocated,
            )));
        }
    }
    let current = namespaces
        .last()
        .ok_or_else(|| malformed("missing indexed namespace"))?;
    let orphans = current.values().filter(|inode| inode.record.links == 0);
    let sample = |inode: &InodeUsage| {
        (inode.record, file_payload.remove(&inode.record.number).unwrap_or_default())
    };
    let files = match file_selection {
        FileSelection::None => Vec::new(),
        FileSelection::Inode(number) => current.get(&number).into_iter().map(sample).collect(),
        FileSelection::LinkedFiles => current.values()
            .filter(|inode| file_selection.includes(inode.record))
            .map(sample)
            .collect(),
    };
    let totals = NamespaceTotals {
        files,
        inodes: current.len(),
        retained_only_bytes,
        recompress_candidates,
        orphan_inodes: orphans.clone().count(),
        orphan_allocated_bytes: orphans.map(|inode| inode.allocated).sum(),
        logical_bytes: current
            .values()
            .try_fold(0u64, |sum, inode| sum.checked_add(inode.record.size)),
    };
    Ok((totals, usage))
}

fn attribute_layout(
    file: &File,
    current: AttributeCheckpoint,
    previous: Option<AttributeCheckpoint>,
    degraded: bool,
    selection: FileSelection,
    verify_metadata_payloads: bool,
) -> io::Result<(IndexedCheckpoints, NamespaceTotals, extent_tree::AllocationUsage)> {
    let roots = previous.map_or([current.root, 0], |previous| [previous.root, current.root]);
    let retained = IndexedCheckpoints {
        current: current.base,
        previous: previous.map(|checkpoint| checkpoint.base),
        degraded,
    };
    let (totals, usage) =
        verify_layout_with_attributes(file, &retained, verify_metadata_payloads, selection, roots)?;
    Ok((retained, totals, usage))
}

pub(crate) fn verify_attributes(
    file: &File,
    current: AttributeCheckpoint,
    previous: Option<AttributeCheckpoint>,
) -> io::Result<(NamespaceTotals, extent_tree::AllocationUsage)> {
    verify_attributes_with_progress(file, current, previous, None)
}

pub(crate) fn verify_attributes_with_progress(
    file: &File,
    current: AttributeCheckpoint,
    previous: Option<AttributeCheckpoint>,
    label: Option<&str>,
) -> io::Result<(NamespaceTotals, extent_tree::AllocationUsage)> {
    if let Some(label) = label {
        migration_progress::stage(&format!("{label} metadata"));
    }
    let (retained, totals, usage) = attribute_layout(file, current, previous, false, FileSelection::None, true)?;
    verify_payloads(file, &retained, &usage, label)?;
    Ok((totals, usage))
}

pub(crate) fn verify_attribute_allocations(
    file: &File,
    current: AttributeCheckpoint,
    previous: Option<AttributeCheckpoint>,
) -> io::Result<extent_tree::AllocationUsage> {
    let (_, _, usage) =
        attribute_layout(file, current, previous, false, FileSelection::None, true)?;
    Ok(usage)
}

pub(crate) fn inspect_layout(
    file: &File,
    capacity: u64,
) -> io::Result<(IndexedCheckpoints, NamespaceTotals, extent_tree::AllocationUsage, bool)> {
    read_selected_layout(file, capacity, false, FileSelection::None)
}

fn read_selected_layout(
    file: &File,
    capacity: u64,
    previous: bool,
    selection: FileSelection,
) -> io::Result<(IndexedCheckpoints, NamespaceTotals, extent_tree::AllocationUsage, bool)> {
    let no_previous = || io::Error::new(io::ErrorKind::NotFound, "no previous indexed checkpoint");
    let legacy = if previous {
        load(file, capacity).and_then(|retained| {
            let checkpoint = retained.previous.ok_or_else(no_previous)?;
            let selected = IndexedCheckpoints { current: checkpoint, previous: None, degraded: false };
            let (totals, usage) = verify_layout_with_link_targets(file, &selected, true, selection)?;
            Ok((selected, totals, usage))
        })
    } else {
        select_readable_layout(file, capacity, true, selection)
    };
    match legacy {
        Ok((retained, totals, usage)) => return Ok((retained, totals, usage, false)),
        Err(error) if unsupported_fields(&error) => {}
        Err(error) => return Err(error),
    }
    if previous {
        let (_, older, _) = load_attribute_pair(capacity, &mut [0; PAGE_SIZE], |offset, page| {
            file.read_exact_at(page, offset)
        })?;
        let (retained, totals, usage) =
            attribute_layout(file, older.ok_or_else(no_previous)?, None, false, selection, true)?;
        return Ok((retained, totals, usage, true));
    }
    let pair = load_attributes(file, capacity, false)?;
    let (retained, totals, usage) = select_attribute_layout(file, pair, selection, true)?;
    Ok((retained, totals, usage, true))
}

fn select_attribute_layout(
    file: &File,
    (current, previous, degraded): (AttributeCheckpoint, Option<AttributeCheckpoint>, bool),
    selection: FileSelection,
    verify_metadata_payloads: bool,
) -> io::Result<(IndexedCheckpoints, NamespaceTotals, extent_tree::AllocationUsage)> {
    let layout = |current, previous, degraded| {
        attribute_layout(file, current, previous, degraded, selection, verify_metadata_payloads)
    };
    match (layout(current, previous, degraded), previous) {
        (Err(error), Some(previous)) if recoverable(&error) => {
            let candidate = |checkpoint| match layout(checkpoint, None, true) {
                Ok(layout) => Ok(Some(layout)),
                Err(error) if recoverable(&error) => Ok(None),
                Err(error) => Err(error),
            };
            match (candidate(current)?, candidate(previous)?) {
                (Some(layout), None) | (None, Some(layout)) => Ok(layout),
                _ => Err(error),
            }
        }
        (result, _) => result,
    }
}

pub(crate) fn trim_layout(
    file: &File,
    capacity: u64,
) -> io::Result<(u64, extent_tree::AllocationUsage)> {
    let repair = || crate::invalid("repair indexed checkpoints before trimming");
    match load(file, capacity) {
        Err(error) if unsupported_fields(&error) => {
            let (current, previous, degraded) = load_attributes(file, capacity, true)?;
            if degraded {
                return Err(repair());
            }
            let (_, usage) = verify_attributes(file, current, previous)?;
            Ok((current.base.capacity, usage))
        }
        result => {
            let retained = result?;
            if retained.degraded {
                return Err(repair());
            }
            let (_, usage) = verify(file, &retained)?;
            Ok((retained.current.capacity, usage))
        }
    }
}

pub(crate) fn load_attributes(
    file: &File,
    capacity: u64,
    strict: bool,
) -> io::Result<(AttributeCheckpoint, Option<AttributeCheckpoint>, bool)> {
    let mut unreadable = None;
    let selected = load_attribute_pair(capacity, &mut [0; PAGE_SIZE], |offset, page| {
        if !strict {
            return read_checkpoint(file, offset, page, &mut unreadable);
        }
        file.read_exact_at(page, offset)?;
        if let Ok(checkpoint) = AttributeCheckpoint::decode(page, offset, u64::MAX) {
            if checkpoint.base.capacity > capacity {
                return Err(malformed(
                    "indexed checkpoint extends beyond the backing device; restore its size before in-place repair",
                ));
            }
        }
        Ok(())
    });
    selected.map_err(|error| {
        if unsupported_fields(&error) {
            error
        } else {
            unreadable.unwrap_or(error)
        }
    })
}

fn check_attributes(file: &File, capacity: u64) -> io::Result<u8> {
    let (current, previous, degraded) = load_attributes(file, capacity, false)?;
    let (totals, usage) = match verify_attributes(file, current, previous) {
        Ok(verified) => verified,
        Err(error) if previous.is_some() && recoverable(&error) => {
            for checkpoint in Some(current).into_iter().chain(previous) {
                match verify_attributes(file, checkpoint, None) {
                    Ok(_) => {
                        eprintln!(
                            "fsck.compressfs: attribute checkpoint set failed verification ({error}); sequence {} verifies independently",
                            checkpoint.base.sequence
                        );
                        return Ok(4);
                    }
                    Err(candidate_error) if recoverable(&candidate_error) => continue,
                    Err(candidate_error) => return Err(candidate_error),
                }
            }
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    if degraded {
        eprintln!("fsck.compressfs: verified attribute-capable indexed sequence {}, alternate checkpoint invalid or unreadable", current.base.sequence);
        Ok(4)
    } else {
        println!("Verified attribute-capable indexed sequence {}, {} inode(s), {} unique payload(s)",
            current.base.sequence, totals.inodes, usage.payloads);
        Ok(0)
    }
}

pub(crate) fn check(file: &File, capacity: u64) -> io::Result<u8> {
    let retained = match load_readable(file, capacity) {
        Err(error) if unsupported_fields(&error) => {
            return check_attributes(file, capacity);
        }
        result => result?,
    };
    let (totals, usage) = match verify(file, &retained) {
        Ok(verified) => verified,
        Err(error) if retained.previous.is_some() && recoverable(&error) => {
            let checkpoint = match repair_candidate(file, &retained) {
                Ok((checkpoint, _)) => checkpoint,
                Err(candidate_error) if recoverable(&candidate_error) => {
                    eprintln!("fsck.compressfs: neither indexed checkpoint passed verification");
                    return Err(error);
                }
                Err(candidate_error) => return Err(candidate_error),
            };
            eprintln!(
                "fsck.compressfs: indexed checkpoint set failed verification ({error}); repair can use verified sequence {}",
                checkpoint.sequence
            );
            return Ok(4);
        }
        Err(error) => return Err(error),
    };
    let inodes = totals.inodes;
    let sequence = retained.current.sequence;
    if retained.degraded {
        eprintln!(
            "fsck.compressfs: verified indexed sequence {sequence}, alternate checkpoint invalid or unreadable"
        );
        Ok(4)
    } else {
        println!(
            "Verified indexed sequence {sequence}, {inodes} inode(s), {} unique payload(s)",
            usage.payloads
        );
        Ok(0)
    }
}

pub(crate) fn verify_checkpoint(file: &File, capacity: u64, previous: bool) -> io::Result<()> {
    let degraded = || malformed("indexed checkpoint slots are degraded; use fsck to identify a survivor");
    let no_previous = || io::Error::new(io::ErrorKind::NotFound, "no previous indexed checkpoint");
    let (sequence, totals, usage) = match load(file, capacity) {
        Err(error) if unsupported_fields(&error) => {
            let (current, older, is_degraded) =
                load_attribute_pair(capacity, &mut [0; PAGE_SIZE], |offset, page| {
                    file.read_exact_at(page, offset)
                })?;
            if is_degraded {
                return Err(degraded());
            }
            let selected = if previous { older.ok_or_else(no_previous)? } else { current };
            let (totals, usage) = verify_attributes(file, selected, None)?;
            (selected.base.sequence, totals, usage)
        }
        result => {
            let retained = result?;
            if retained.degraded {
                return Err(degraded());
            }
            let selected = if previous {
                retained.previous.ok_or_else(no_previous)?
            } else {
                retained.current
            };
            let (totals, usage) = verify(file, &surviving(selected))?;
            (selected.sequence, totals, usage)
        }
    };
    println!(
        "Verified indexed sequence {}, {} inode(s), {} unique payload(s)",
        sequence, totals.inodes, usage.payloads,
    );
    Ok(())
}

pub(crate) fn recoverable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
    ) || error.raw_os_error() == Some(libc::EIO)
        || error.get_ref().is_some_and(|cause| cause.is::<extent_tree::IndexedReadIo>())
}

fn surviving(checkpoint: IndexedCheckpoint) -> IndexedCheckpoints {
    IndexedCheckpoints {
        current: checkpoint,
        previous: None,
        degraded: true,
    }
}

pub(crate) fn readable_roots(
    file: &File,
    capacity: u64,
    previous: bool,
) -> io::Result<IndexedCheckpoints> {
    read_selected_layout(file, capacity, previous, FileSelection::None)
        .map(|(retained, _, _, _)| retained)
}

pub(crate) fn readable_file_totals(
    file: &File,
    capacity: u64,
    number: u64,
    previous: bool,
) -> io::Result<(IndexedCheckpoints, InodeRecord, PayloadTotals)> {
    let selection = FileSelection::Inode(number);
    let (retained, totals, _, _) = read_selected_layout(file, capacity, previous, selection)?;
    let (record, payload) = totals
        .files
        .into_iter()
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "indexed inode not found"))?;
    Ok((retained, record, payload))
}

pub(crate) fn readable_inventory(
    file: &File,
    capacity: u64,
) -> io::Result<(IndexedCheckpoints, Vec<(InodeRecord, PayloadTotals)>)> {
    let (retained, totals, _, _) = read_selected_layout(file, capacity, false, FileSelection::LinkedFiles)?;
    Ok((retained, totals.files))
}

fn select_readable_layout(
    file: &File,
    capacity: u64,
    verify_link_targets: bool,
    file_selection: FileSelection,
) -> io::Result<(
    IndexedCheckpoints,
    NamespaceTotals,
    extent_tree::AllocationUsage,
)> {
    let retained = load_readable(file, capacity)?;
    let layout = |roots: &IndexedCheckpoints| {
        verify_layout_with_link_targets(file, roots, verify_link_targets, file_selection)
    };
    let error = match layout(&retained) {
        Ok((totals, usage)) => return Ok((retained, totals, usage)),
        Err(error) if recoverable(&error) => error,
        Err(error) => return Err(error),
    };
    let Some(older) = retained.previous else {
        return Err(error);
    };
    let newer = surviving(retained.current);
    let older = surviving(older);
    let check = |roots: &IndexedCheckpoints| match layout(roots) {
        Ok(layout) => Ok(Some(layout)),
        Err(error) if recoverable(&error) => Ok(None),
        Err(error) => Err(error),
    };
    match (check(&newer)?, check(&older)?) {
        (Some((totals, usage)), None) => Ok((newer, totals, usage)),
        (None, Some((totals, usage))) => Ok((older, totals, usage)),
        // Two individually valid layouts may conflict over ownership.
        _ => Err(error),
    }
}

fn repair_candidate(
    file: &File,
    retained: &IndexedCheckpoints,
) -> io::Result<(IndexedCheckpoint, extent_tree::AllocationUsage)> {
    match verify(file, &surviving(retained.current)) {
        Ok((_, usage)) => Ok((retained.current, usage)),
        Err(error) if recoverable(&error) => {
            let older = retained.previous.ok_or(error)?;
            let (_, usage) = verify(file, &surviving(older))?;
            Ok((older, usage))
        }
        Err(error) => Err(error),
    }
}

fn repair_attributes(
    file: &File,
    capacity: u64,
    output: Option<&std::path::Path>,
) -> io::Result<u8> {
    let (current, previous, degraded) = load_attributes(file, capacity, output.is_none())?;
    let joint_error = if degraded {
        None
    } else {
        match verify_attributes(file, current, previous) {
            Ok(_) => return Err(crate::invalid("indexed checkpoints and payloads are healthy")),
            Err(error) if recoverable(&error) => Some(error),
            Err(error) => return Err(error),
        }
    };
    let (survivor, usage) = match verify_attributes(file, current, None) {
        Ok((_, usage)) => {
            if let (None, Some(previous), Some(joint_error)) = (output, previous, joint_error) {
                match verify_attributes(file, previous, None) {
                    Ok(_) => return Err(crate::check::ambiguous_checkpoint_repair("indexed", joint_error)),
                    Err(error) if recoverable(&error) => {}
                    Err(error) => return Err(error),
                }
            }
            (current, usage)
        }
        Err(error) if recoverable(&error) => {
            let previous = previous.ok_or(error)?;
            let (_, usage) = verify_attributes(file, previous, None)?;
            (previous, usage)
        }
        Err(error) => return Err(error),
    };
    let successor = AttributeCheckpoint {
        base: IndexedCheckpoint {
            sequence: survivor.base.sequence.checked_add(1)
                .ok_or_else(|| crate::invalid("indexed checkpoint sequence exhausted"))?,
            next_inode: current.base.next_inode.max(survivor.base.next_inode),
            ..survivor.base
        },
        ..survivor
    };
    let publish = |destination: &File, checkpoint: AttributeCheckpoint| -> io::Result<()> {
        let mut page = [0; PAGE_SIZE];
        checkpoint.encode(&mut page)?;
        crate::paged_wire::publish_slot(
            checkpoint.base.slot_offset(),
            &page,
            |offset, page| destination.write_all_at(page, offset),
            || destination.sync_all(),
        ).map_err(crate::paged_wire::PublishFailure::into_error)
    };
    let finish = |destination: &File, backing_capacity| -> io::Result<()> {
        successor.publish_successor(
            survivor,
            &mut [0; PAGE_SIZE],
            |offset, page| destination.write_all_at(page, offset),
            || destination.sync_all(),
        ).map_err(crate::paged_wire::PublishFailure::into_error)?;
        let pair = load_attributes(destination, backing_capacity, true)?;
        if pair != (successor, Some(survivor), false) {
            return Err(malformed("indexed attribute repair readback mismatch"));
        }
        verify_attributes(destination, successor, Some(survivor))?;
        Ok(())
    };
    if let Some(output) = output {
        crate::publish(output, |destination| {
            destination.set_len(survivor.base.capacity)?;
            copy_allocations(file, destination, &usage)?;
            publish(destination, survivor)?;
            finish(destination, survivor.base.capacity)
        })?;
    } else {
        finish(file, capacity)?;
    }
    println!("Repaired indexed attribute checkpoints from sequence {}", survivor.base.sequence);
    Ok(1)
}

pub(crate) fn repair(
    file: &File,
    capacity: u64,
    output: Option<&std::path::Path>,
) -> io::Result<u8> {
    let selected = if output.is_some() {
        load_readable(file, capacity)
    } else {
        IndexedCheckpoints::load(capacity, &mut [0; PAGE_SIZE], |offset, page| {
            file.read_exact_at(page, offset)?;
            if let Ok(checkpoint) = IndexedCheckpoint::decode(page, offset, u64::MAX) {
                if checkpoint.capacity > capacity {
                    return Err(malformed(
                        "indexed checkpoint extends beyond the backing device; restore its size before in-place repair",
                    ));
                }
            }
            Ok(())
        })
    };
    let retained = match selected {
        Err(error) if unsupported_fields(&error) => return repair_attributes(file, capacity, output),
        result => result?,
    };
    let joint_error = if retained.degraded {
        None
    } else {
        match verify(file, &retained) {
            Ok(_) => {
                return Err(crate::invalid(
                    "indexed checkpoints and payloads are healthy",
                ))
            }
            Err(error) if recoverable(&error) => Some(error),
            Err(error) => return Err(error),
        }
    };
    let (checkpoint, usage) = repair_candidate(file, &retained)?;
    if output.is_none() && checkpoint == retained.current {
        if let (Some(older), Some(joint_error)) = (retained.previous, joint_error) {
            match verify(file, &surviving(older)) {
                Ok(_) => return Err(crate::check::ambiguous_checkpoint_repair("indexed", joint_error)),
                Err(error) if recoverable(&error) => {}
                Err(error) => return Err(error),
            }
        }
    }
    let current = IndexedCheckpoint {
        sequence: checkpoint
            .sequence
            .checked_add(1)
            .ok_or_else(|| crate::invalid("indexed checkpoint sequence exhausted"))?,
        next_inode: retained.current.next_inode.max(checkpoint.next_inode),
        ..checkpoint
    };
    let expected = IndexedCheckpoints {
        current,
        previous: Some(checkpoint),
        degraded: false,
    };
    let publish_successor = |destination: &File, backing_capacity, page: &mut [u8; PAGE_SIZE]| {
        current
            .publish_successor(
                checkpoint,
                page,
                |offset, page| destination.write_all_at(page, offset),
                || destination.sync_all(),
            )
            .map_err(crate::paged_wire::PublishFailure::into_error)?;
        let published = load(destination, backing_capacity)?;
        if published != expected {
            return Err(malformed("indexed repair readback mismatch"));
        }
        verify(destination, &published)?;
        Ok(())
    };
    if let Some(output) = output {
        crate::publish(output, |destination| {
            destination.set_len(checkpoint.capacity)?;
            copy_allocations(file, destination, &usage)?;
            let mut page = [0; PAGE_SIZE];
            checkpoint.encode(&mut page)?;
            crate::paged_wire::publish_slot(
                checkpoint.slot_offset(),
                &page,
                |offset, page| destination.write_all_at(page, offset),
                || destination.sync_all(),
            )
            .map_err(crate::paged_wire::PublishFailure::into_error)?;
            publish_successor(destination, checkpoint.capacity, &mut page)
        })?;
        println!(
            "Published a repaired indexed copy from sequence {}",
            checkpoint.sequence
        );
    } else {
        // The caller holds an exclusive writable claim. Keep the verified slot
        // intact and publish only to its peer, with the usual ordered flushes.
        publish_successor(file, capacity, &mut [0; PAGE_SIZE])?;
        println!(
            "Repaired indexed checkpoints from sequence {}",
            checkpoint.sequence
        );
    }
    Ok(1)
}

fn copy_allocations(
    source: &File,
    destination: &File,
    usage: &extent_tree::AllocationUsage,
) -> io::Result<()> {
    let mut buffer = vec![0; CHUNK];
    for range in usage.copy_ranges() {
        let mut offset = range.start;
        while offset < range.end {
            let len = (range.end - offset).min(buffer.len() as u64) as usize;
            source.read_exact_at(&mut buffer[..len], offset)?;
            destination.write_all_at(&buffer[..len], offset)?;
            offset += len as u64;
        }
    }
    Ok(())
}

pub(crate) fn convert_copy(
    file: &File,
    capacity: u64,
    output: &std::path::Path,
    attributes: bool,
) -> io::Result<()> {
    let retained = load(file, capacity)?;
    if retained.degraded {
        return Err(crate::invalid(
            "repair indexed checkpoints before converting",
        ));
    }
    if !attributes && retained.current.format == IndexedFormat::Extended {
        return Err(crate::invalid(
            "indexed volume already uses the extended format",
        ));
    }
    let (_, usage) = verify(file, &retained)?;
    let convert = |checkpoint| IndexedCheckpoint {
        format: IndexedFormat::Extended,
        ..checkpoint
    };
    let expected = IndexedCheckpoints {
        current: convert(retained.current),
        previous: retained.previous.map(convert),
        degraded: false,
    };
    let capacity = expected.current.capacity;
    crate::publish(output, |destination| {
        destination.set_len(capacity)?;
        copy_allocations(file, destination, &usage)?;
        let mut page = [0; PAGE_SIZE];
        let write = |offset, page: &[u8; PAGE_SIZE]| destination.write_all_at(page, offset);
        let flush = || destination.sync_all();
        let first = expected.previous.unwrap_or(expected.current);
        if attributes {
            let first = AttributeCheckpoint { base: first, root: 0 };
            let current = AttributeCheckpoint {
                base: if expected.previous.is_some() {
                    expected.current
                } else {
                    IndexedCheckpoint { sequence: 1, ..expected.current }
                },
                root: 0,
            };
            first.encode(&mut page)?;
            crate::paged_wire::publish_slot(first.base.slot_offset(), &page, write, flush)
                .map_err(crate::paged_wire::PublishFailure::into_error)?;
            current.publish_successor(first, &mut page, write, flush)
                .map_err(crate::paged_wire::PublishFailure::into_error)?;
            if load_attributes(destination, capacity, true)? != (current, Some(first), false) {
                return Err(malformed("indexed attribute conversion checkpoint readback mismatch"));
            }
            verify_attributes(destination, current, Some(first))?;
            return Ok(());
        }
        first.encode(&mut page)?;
        crate::paged_wire::publish_slot(first.slot_offset(), &page, write, flush)
            .map_err(crate::paged_wire::PublishFailure::into_error)?;
        if expected.previous.is_some() {
            expected
                .current
                .publish_successor(first, &mut page, write, flush)
                .map_err(crate::paged_wire::PublishFailure::into_error)?;
        }
        let published = load(destination, capacity)?;
        if published != expected {
            return Err(malformed("indexed conversion checkpoint readback mismatch"));
        }
        verify(destination, &published)?;
        Ok(())
    })
}

enum SalvagedAttributeValue {
    Inline(Vec<u8>),
    External { offset: u64, len: u32, checksum: u32 },
}

fn salvage_attribute_tree(
    source: &File,
    destination: &File,
    checkpoint: AttributeCheckpoint,
    inodes: &BTreeMap<u64, InodeUsage>,
    offset: &Cell<u64>,
    omitted: &mut usize,
) -> io::Result<u64> {
    use attribute_page::{Attribute, AttributeLeaf};

    let base = checkpoint.base;
    let geometry = Geometry::new(DATA_START, base.capacity, base.sequence)?;
    let mut records = Vec::new();
    let mut values = vec![0; attribute_page::VALUE_MAX];
    namespace_tree::walk(
        checkpoint.root, Index::Attribute, geometry,
        &mut vec![[0; PAGE_SIZE]; usize::from(namespace_tree::MAX_LEVEL) + 1],
        |at, page| source.read_exact_at(page, at),
        |at, page| {
            let Some(page) = page else { return Ok(()); };
            let leaf = AttributeLeaf::decode(page, at, geometry)
                .ok_or_else(|| malformed("invalid salvage attribute leaf"))?;
            for entry in leaf.records() {
                let Some(inode) = inodes.get(&entry.inode) else {
                    continue;
                };
                let value = match entry.value {
                    Value::Inline(bytes) => SalvagedAttributeValue::Inline(bytes.to_vec()),
                    value @ Value::External { len, checksum, .. } => {
                        let range = value.external_range(geometry)
                            .ok_or_else(|| malformed("invalid salvage attribute allocation"))?;
                        let allocated = range.end - range.start;
                        let bytes = &mut values[..allocated as usize];
                        let checked = source.read_exact_at(bytes, range.start).and_then(|()| {
                            let bytes = value.verify_external(geometry, bytes)
                                .ok_or_else(|| malformed("invalid attribute value checksum"))?;
                            if !attribute_page::valid_acl(entry.name, inode.record.mode, bytes) {
                                return Err(malformed("invalid POSIX attribute ACL"));
                            }
                            Ok(bytes)
                        });
                        let verified = match checked {
                            Ok(bytes) => bytes,
                            Err(error) if recoverable(&error) => {
                                eprintln!(
                                    "fsck.compressfs: sequence {}, inode {}, attribute {:?} omitted (value at byte {}): {error}",
                                    base.sequence, entry.inode,
                                    String::from_utf8_lossy(entry.name), range.start
                                );
                                *omitted += 1;
                                continue;
                            }
                            Err(error) => return Err(error),
                        };
                        let start = offset.get();
                        let end = start.checked_add(allocated)
                            .filter(|&end| end <= base.capacity)
                            .ok_or(io::ErrorKind::StorageFull)?;
                        destination.write_all_at(verified, start)?;
                        offset.set(end);
                        SalvagedAttributeValue::External { offset: start, len, checksum }
                    }
                };
                records.push((entry.inode, entry.name.to_vec(), value));
            }
            Ok::<_, io::Error>(())
        },
    )?;
    let entries: Vec<_> = records.iter().map(|(inode, name, value)| Attribute {
        inode: *inode,
        name,
        value: match value {
            SalvagedAttributeValue::Inline(bytes) => Value::Inline(bytes),
            &SalvagedAttributeValue::External { offset, len, checksum } =>
                Value::External { offset, len, checksum },
        },
    }).collect();
    let geometry = Geometry::new(DATA_START, base.capacity, 0)?;
    crate::indexed_image::write_attribute_index(
        destination, &entries, offset, geometry, &mut [0; PAGE_SIZE],
    )
}

/// Recover readable payloads from the newest structurally readable generation.
/// Damaged regular-file extents become holes. Bad link targets lose all names.
pub(crate) fn salvage(file: &File, capacity: u64, output: &std::path::Path) -> io::Result<u8> {
    rebuild_copy(file, capacity, output, false, false)?;
    Ok(1)
}

pub(crate) fn pack_copy(
    file: &File, capacity: u64, output: &std::path::Path, recompress: bool,
) -> io::Result<()> {
    rebuild_copy(file, capacity, output, true, recompress)
}

struct RecompressJob {
    inode: InodeRecord,
    chunk: u32,
    extent: extent_tree::Extent,
}

type RecompressedPayload = (extent_tree::Extent, Vec<u8>, u64);
type RecompressResult = io::Result<RecompressedPayload>;

fn recompress_payloads(
    file: &File,
    selected: IndexedCheckpoint,
    inodes: &mut BTreeMap<u64, InodeUsage>,
    mut write: impl FnMut(extent_tree::Key, &mut InodeRecord, extent_tree::Extent, &[u8]) -> io::Result<()>,
) -> io::Result<(u64, u64)> {
    use std::{
        collections::VecDeque,
        sync::{mpsc, Mutex},
        thread,
    };

    const WINDOW: usize = 32;
    let workers = thread::available_parallelism().map_or(1, |count| count.get().min(WINDOW));
    let stopped = || io::Error::other("packed recompression worker stopped");
    let (send, receive) = mpsc::sync_channel::<(RecompressJob, mpsc::SyncSender<RecompressResult>)>(WINDOW);
    let receive = Mutex::new(receive);
    thread::scope(|scope| {
        // Drop the sender inside the scope so workers can exit on any error.
        let send = send;
        for _ in 0..workers {
            let receive = &receive;
            thread::Builder::new().spawn_scoped(scope, move || {
                let mut packed = vec![0; MAX_STORED];
                let mut decoded = vec![0; CHUNK];
                let mut target = [0; PAGE_SIZE];
                let mut encoded = vec![0; MAX_STORED];
                let mut decoder = crate::codec::Decoder::default();
                let mut encoder = crate::codec::Encoder::default();
                loop {
                    let next = receive.lock().unwrap().recv();
                    let Ok((RecompressJob { inode, chunk, mut extent }, result)) = next else {
                        break;
                    };
                    let prepared = (|| {
                        if inode.is_symlink() {
                            let length = read_link_target(file, inode, chunk, extent, &mut target)?;
                            return Ok((extent, target[..length].to_vec(), 0));
                        }
                        if u64::from(extent.stored) <= crate::extent_wire::PACKED_ALIGNMENT {
                            verify_paged_payload(file, extent, &mut packed, &mut decoded, &mut decoder)?;
                            return Ok((extent, packed[..extent.stored as usize].to_vec(), 0));
                        }
                        let bytes = read_checked_paged_payload(file, extent, &mut packed)?;
                        let visible = extent.visible as usize;
                        let input = if extent.compressed() {
                            decoder.decode(bytes, &mut decoded[..extent.logical as usize])?;
                            &decoded[..visible]
                        } else {
                            &bytes[..visible]
                        };
                        let length = encoder.encode_into(input, &mut encoded, 19)?;
                        extent.codec |= crate::extent_wire::PACKED_CODEC;
                        let mut candidate = extent_tree::Extent {
                            codec: extent.codec | crate::disk_v2::ZSTD,
                            logical: extent.visible,
                            stored: length as u32,
                            ..extent
                        };
                        if candidate.allocated() < extent.allocated() {
                            let bytes = &encoded[..length];
                            candidate.crc = crate::format::crc32(bytes);
                            return Ok((candidate, bytes.to_vec(), extent.allocated() - candidate.allocated()));
                        }
                        Ok((extent, bytes.to_vec(), 0))
                    })();
                    if result.send(prepared).is_err() {
                        break;
                    }
                }
            })?;
        }

        type Pending = (extent_tree::Key, mpsc::Receiver<RecompressResult>);
        let mut pending = VecDeque::with_capacity(WINDOW);
        let mut rewritten = 0;
        let mut saved = 0;
        let mut store = |(key, result): Pending,
                         inodes: &mut BTreeMap<u64, InodeUsage>| -> io::Result<()> {
            let (extent, bytes, savings) = result.recv().map_err(|_| stopped())??;
            let inode = &mut inodes.get_mut(&key.0)
                .ok_or_else(|| malformed("packed extent has no inode"))?.record;
            write(key, inode, extent, &bytes)?;
            rewritten += u64::from(savings != 0);
            saved += savings;
            Ok(())
        };
        extent_tree::walk_with_geometry(
            selected.extent_root, selected.geometry()?,
            |offset, page| file.read_exact_at(page, offset),
            |key, extent| {
                // Retire results in key order so offsets and the extent tree remain deterministic.
                if pending.len() == WINDOW {
                    store(pending.pop_front().unwrap(), inodes)?;
                }
                let inode = inodes.get(&key.0)
                    .ok_or_else(|| malformed("packed extent has no inode"))?.record;
                let (result, done) = mpsc::sync_channel(1);
                send.send((RecompressJob { inode, chunk: key.1, extent }, result))
                    .map_err(|_| stopped())?;
                pending.push_back((key, done));
                Ok(())
            },
        )?;
        drop(send);
        for result in pending {
            store(result, inodes)?;
        }
        Ok((rewritten, saved))
    })
}

fn rebuild_copy(
    file: &File, capacity: u64, output: &std::path::Path, pack: bool, recompress: bool,
) -> io::Result<()> {
    let (selected, attributes, payloads) = if pack {
        migration_progress::stage("Checking source metadata");
        let require_healthy = || crate::invalid("packing requires a healthy indexed checkpoint set");
        match load(file, capacity) {
            Err(error) if unsupported_fields(&error) => {
                let (current, previous, degraded) = load_attributes(file, capacity, true)?;
                if degraded {
                    return Err(require_healthy());
                }
                let usage = verify_attribute_allocations(file, current, previous)?;
                let payload = usage.payload_per_root[usize::from(previous.is_some())];
                (current.base, Some(current), payload.raw + payload.zstd)
            }
            result => {
                let retained = result?;
                if retained.degraded {
                    return Err(require_healthy());
                }
                let (_, usage) = verify_layout(file, &retained)?;
                let payload = usage.payload_per_root[usize::from(retained.previous.is_some())];
                (retained.current, None, payload.raw + payload.zstd)
            }
        }
    } else {
        match select_readable_layout(file, capacity, false, FileSelection::None) {
            Err(error) if unsupported_fields(&error) => {
                let pair = load_attributes(file, capacity, false)?;
                let (retained, _, _) = select_attribute_layout(file, pair, FileSelection::None, false)?;
                let selected = if retained.current == pair.0.base {
                    pair.0
                } else {
                    pair.1.filter(|slot| slot.base == retained.current)
                        .ok_or_else(|| malformed("missing selected attribute checkpoint"))?
                };
                (selected.base, Some(selected), 0)
            }
            result => (result?.0.current, None, 0),
        }
    };
    let capacity = selected.capacity;
    let output_format = if pack { IndexedFormat::Packed } else { selected.format };
    let packed_output = output_format == IndexedFormat::Packed;
    let mut metadata = BTreeMap::new();
    let mut inodes = namespace(file, selected, &mut metadata)?;
    for inode in inodes.values_mut() {
        inode.record.allocated = 0;
    }
    let geometry = Geometry::new(DATA_START, capacity, selected.sequence)?;
    let mut entries = Vec::new();
    namespace_tree::walk(
        selected.directory_root,
        Index::Directory,
        geometry,
        &mut vec![[0; PAGE_SIZE]; usize::from(namespace_tree::MAX_LEVEL) + 1],
        |offset, page| file.read_exact_at(page, offset),
        |address, page| {
            if let Some(page) = page {
                let leaf = DirectoryLeaf::decode(page, address, DATA_START, capacity)
                    .map_err(|_| malformed("invalid directory index leaf"))?;
                entries.extend(
                    leaf.records()
                        .map(|record| (record.parent, record.inode, record.name.to_vec())),
                );
            }
            Ok::<_, io::Error>(())
        },
    )?;
    let mut entries: Vec<_> = entries
        .iter()
        .map(|(parent, inode, name)| DirectoryRecord {
            parent: *parent,
            inode: *inode,
            name,
        })
        .collect();

    let mut damage = Vec::new();
    let mut omitted_attributes = 0;
    let mut rewritten_extents = 0u64;
    let mut saved_bytes = 0u64;
    crate::publish(output, |destination| {
        destination.set_len(capacity)?;
        let mut offset = DATA_START;
        let mut records = Vec::new();
        let mut progress = pack.then(|| Progress::new(
            if recompress { "Packing and recompressing" } else { "Packing payloads" },
            payloads,
            "payloads",
        ));
        let mut write = |key, inode: &mut InodeRecord, mut extent: extent_tree::Extent, bytes: &[u8]| {
            extent.offset = offset;
            extent.generation = 0;
            if packed_output {
                extent.codec |= crate::extent_wire::PACKED_CODEC;
            }
            let blocks = extent.allocated();
            let end = offset
                .checked_add(blocks)
                .filter(|&end| end <= capacity)
                .ok_or(io::ErrorKind::StorageFull)?;
            destination.write_all_at(bytes, offset)?;
            records.push(Ok((key, extent)));
            inode.allocated = inode
                .allocated
                .checked_add(blocks)
                .ok_or_else(|| malformed("salvage inode allocation count overflow"))?;
            offset = end;
            if let Some(progress) = &mut progress {
                progress.advance(1);
            }
            Ok(())
        };
        if recompress {
            (rewritten_extents, saved_bytes) = recompress_payloads(file, selected, &mut inodes, write)?;
        } else {
            let mut packed = vec![0; MAX_STORED];
            let mut decoded = vec![0; CHUNK];
            let mut target = [0; PAGE_SIZE];
            let mut decoder = crate::codec::Decoder::default();
            extent_tree::walk_with_geometry(
                selected.extent_root,
                selected.geometry()?,
                |offset, page| file.read_exact_at(page, offset),
                |(number, chunk), extent| {
                    let inode = &mut inodes
                        .get_mut(&number)
                        .ok_or_else(|| malformed("salvage extent has no inode"))?
                        .record;
                    let symlink = inode.is_symlink();
                    let bytes = if symlink {
                        read_link_target(file, *inode, chunk, extent, &mut target)
                            .map(|length| &target[..length])
                    } else {
                        verify_paged_payload(file, extent, &mut packed, &mut decoded, &mut decoder)
                            .map(|()| &packed[..extent.stored as usize])
                    };
                    match bytes {
                        Ok(bytes) => write((number, chunk), inode, extent, bytes),
                        Err(error) if !pack && recoverable(&error) => {
                            damage.push((number, chunk, extent, symlink, error));
                            Ok(())
                        }
                        Err(error) => Err(error),
                    }
                },
            )?;
        }
        if let Some(progress) = progress {
            progress.finish();
            migration_progress::stage("Writing and flushing packed metadata");
        }
        if !pack && damage.is_empty() && attributes.is_none() {
            return Err(crate::invalid("no damaged indexed payloads to salvage"));
        }
        for (number, _, _, symlink, _) in &damage {
            if *symlink {
                inodes.remove(number);
            }
        }
        entries.retain(|entry| inodes.contains_key(&entry.inode));
        entries.sort_unstable_by(|a, b| (a.parent, a.name).cmp(&(b.parent, b.name)));
        let namespace_bytes = crate::indexed_image::namespace_pages(inodes.len(), &entries)?
            .checked_mul(PAGE_SIZE as u64)
            .ok_or(io::ErrorKind::StorageFull)?;
        let namespace_limit = capacity.checked_sub(namespace_bytes).ok_or(io::ErrorKind::StorageFull)?;
        offset = offset.next_multiple_of(PAGE_SIZE as u64);
        let extent_end = offset
            .checked_add(extent_tree::pages_for_records(records.len() as u64) * PAGE_SIZE as u64)
            .filter(|&end| end <= namespace_limit)
            .ok_or(io::ErrorKind::StorageFull)?;
        let extent_root = extent_tree::build_with_geometry(
            offset,
            extent_end,
            Geometry { packed: packed_output, ..Geometry::new(DATA_START, capacity, 0)? },
            records,
            |offset, page| destination.write_all_at(page, offset),
        )?;
        let records: Vec<_> = inodes.values().map(|inode| inode.record).collect();
        let metadata_offset = Cell::new(extent_end);
        let mut page = [0; PAGE_SIZE];
        let (inode_root, directory_root) = crate::indexed_image::write_namespace(
            destination,
            &records,
            &entries,
            &metadata_offset,
            capacity,
            &mut page,
        )?;
        let first = IndexedCheckpoint {
            sequence: 0,
            inode_root,
            directory_root,
            extent_root,
            format: output_format,
            ..selected
        };
        let current = IndexedCheckpoint {
            sequence: 1,
            ..first
        };
        let attribute_root = attributes.map(|checkpoint| {
            salvage_attribute_tree(file, destination, checkpoint, &inodes, &metadata_offset,
                &mut omitted_attributes)
        }).transpose()?;
        if pack && omitted_attributes != 0 {
            return Err(malformed("packing encountered damaged attributes"));
        }
        let attribute_root = if packed_output { Some(attribute_root.unwrap_or(0)) } else { attribute_root };
        if !pack && damage.is_empty() && omitted_attributes == 0 {
            return Err(crate::invalid("no damaged indexed payloads to salvage"));
        }
        if let Some(root) = attribute_root {
            let first = AttributeCheckpoint { base: first, root };
            let current = AttributeCheckpoint { base: current, root };
            let write = |offset, page: &[u8; PAGE_SIZE]| destination.write_all_at(page, offset);
            let flush = || destination.sync_all();
            first.encode(&mut page)?;
            crate::paged_wire::publish_slot(0, &page, write, flush)
                .map_err(crate::paged_wire::PublishFailure::into_error)?;
            current.publish_successor(first, &mut page, write, flush)
                .map_err(crate::paged_wire::PublishFailure::into_error)?;
            if load_attributes(destination, capacity, true)? != (current, Some(first), false) {
                return Err(malformed("indexed attribute salvage readback mismatch"));
            }
            verify_attributes_with_progress(destination, current, Some(first),
                pack.then_some("Verifying packed image"))?;
            return Ok(());
        }
        let expected = IndexedCheckpoints {
            current,
            previous: Some(first),
            degraded: false,
        };
        first.encode(&mut page)?;
        let write = |offset, page: &[u8; PAGE_SIZE]| destination.write_all_at(page, offset);
        let flush = || destination.sync_all();
        crate::paged_wire::publish_slot(0, &page, write, flush)
            .map_err(crate::paged_wire::PublishFailure::into_error)?;
        current
            .publish_successor(first, &mut page, write, flush)
            .map_err(crate::paged_wire::PublishFailure::into_error)?;
        let published = load(destination, capacity)?;
        if published != expected {
            return Err(malformed("indexed salvage readback mismatch"));
        }
        verify(destination, &published)?;
        Ok(())
    })?;
    if pack {
        println!("Published a verified packed copy of indexed sequence {}", selected.sequence);
        if recompress {
            println!("Recompressed {rewritten_extents} extents at level 19, saving {saved_bytes} additional allocated payload bytes");
        }
        return Ok(());
    }
    for (number, chunk, extent, symlink, error) in &damage {
        if *symlink {
            eprintln!(
                "fsck.compressfs: sequence {}, symbolic link inode {number} and all its names omitted (target at byte {}): {error}",
                selected.sequence, extent.offset
            );
            continue;
        }
        let start = u64::from(*chunk) * CHUNK as u64;
        eprintln!(
            "fsck.compressfs: sequence {}, inode {number}, logical bytes {start}..{} replaced with a hole (payload at byte {}): {error}",
            selected.sequence, start + u64::from(extent.visible), extent.offset
        );
    }
    if omitted_attributes != 0 {
        println!("Omitted {omitted_attributes} damaged attribute value(s)");
    }
    println!(
        "Published an indexed salvage copy with {} damaged extent(s) omitted",
        damage.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fsck_verifies_attribute_allocations_across_retained_checkpoints() {
        use crate::{
            attribute_page::{Attribute, AttributeLeaf},
            indexed_checkpoint::AttributeCheckpoint,
        };
        use std::fs::OpenOptions;

        const BLOCK: u64 = PAGE_SIZE as u64;
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("fsck-attributes-{}", std::process::id()));
        let file = OpenOptions::new().read(true).write(true).create_new(true).open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let capacity = 16 * BLOCK;
        file.set_len(capacity).unwrap();
        let base = IndexedCheckpoint {
            format: IndexedFormat::Extended,
            uuid: [1; 16],
            capacity,
            sequence: 0,
            inode_root: DATA_START,
            directory_root: 0,
            extent_root: 0,
            next_inode: 2,
        };
        let mut page = [0; PAGE_SIZE];
        InodeLeaf::encode(
            &mut page, DATA_START, DATA_START, capacity,
            &[InodeRecord {
                number: 1, size: 0, allocated: 0, uid: 0, gid: 0, links: 2,
                mode: 0o040755, atime_ns: 0, mtime_ns: 0, ctime_ns: 0,
            }],
        ).unwrap();
        file.write_all_at(&page, DATA_START).unwrap();
        let root = DATA_START + BLOCK;
        let value_offset = root + BLOCK;
        let data = [7; PAGE_SIZE];
        file.write_all_at(&data, value_offset).unwrap();
        let write_leaf = |address, offset, name| {
            let geometry = Geometry::new(DATA_START, capacity, 1).unwrap();
            let mut page = [0; PAGE_SIZE];
            AttributeLeaf::encode(&mut page, address, geometry, &[Attribute {
                inode: 1, name,
                value: Value::External { offset, len: 2048, checksum: crate::crc32(&data[..2048]) },
            }]).unwrap();
            file.write_all_at(&page, address).unwrap();
        };
        write_leaf(root, value_offset, b"user.test");
        for sequence in 0..2 {
            let base = IndexedCheckpoint { sequence, ..base };
            AttributeCheckpoint { base, root }.encode(&mut page).unwrap();
            file.write_all_at(&page, base.slot_offset()).unwrap();
        }
        assert_eq!(check(&file, capacity).unwrap(), 0);
        let (_, totals, usage, attribute_capable) = inspect_layout(&file, capacity).unwrap();
        assert!(attribute_capable);
        assert_eq!(totals.retained_only_bytes, 0);
        let free: Vec<_> = usage.free_ranges(DATA_START, capacity).collect();
        assert_eq!(free, [value_offset + BLOCK..capacity]);
        let (trim_capacity, usage) = trim_layout(&file, capacity).unwrap();
        assert_eq!(trim_capacity, capacity);
        assert_eq!(usage.free_ranges(DATA_START, capacity).collect::<Vec<_>>(), free);
        file.write_all_at(&[0], value_offset).unwrap();
        assert!(trim_layout(&file, capacity).is_err());
        assert!(check(&file, capacity).unwrap_err().to_string().contains("invalid attribute value checksum"));
        write_leaf(root, DATA_START, b"user.test");
        assert!(check(&file, capacity).unwrap_err().to_string().contains("overlaps"));
        let alternate_root = value_offset + BLOCK;
        let alternate_value = alternate_root + BLOCK;
        file.write_all_at(&data, alternate_value).unwrap();
        write_leaf(alternate_root, alternate_value, b"user.test");
        let latest = IndexedCheckpoint { sequence: 1, ..base };
        AttributeCheckpoint { base: latest, root: alternate_root }.encode(&mut page).unwrap();
        file.write_all_at(&page, latest.slot_offset()).unwrap();
        assert_eq!(check(&file, capacity).unwrap(), 4);
        write_leaf(root, value_offset, b"user.test");
        file.write_all_at(&data, value_offset).unwrap();
        assert_eq!(check(&file, capacity).unwrap(), 0);
        let (retained, totals, usage, _) = inspect_layout(&file, capacity).unwrap();
        assert!(!retained.degraded);
        assert_eq!(totals.retained_only_bytes, 2 * BLOCK);
        assert_eq!(
            usage.free_ranges(DATA_START, capacity).collect::<Vec<_>>(),
            [alternate_value + BLOCK..capacity]
        );
        let second_value = alternate_value + BLOCK;
        file.write_all_at(&data, second_value).unwrap();
        let geometry = Geometry::new(DATA_START, capacity, 1).unwrap();
        let external = |offset| Value::External {
            offset, len: 2048, checksum: crate::crc32(&data[..2048]),
        };
        AttributeLeaf::encode(&mut page, alternate_root, geometry, &[
            Attribute { inode: 1, name: b"user.inline", value: Value::Inline(b"survives") },
            Attribute { inode: 1, name: b"user.second", value: external(second_value) },
            Attribute { inode: 1, name: b"user.test", value: external(alternate_value) },
        ]).unwrap();
        file.write_all_at(&page, alternate_root).unwrap();
        file.write_all_at(&[0], alternate_value).unwrap();
        assert_eq!(check(&file, capacity).unwrap(), 4);
        let (retained, ..) = inspect_layout(&file, capacity).unwrap();
        assert!(retained.degraded);
        assert_eq!(retained.current.sequence, 0);
        assert!(trim_layout(&file, capacity).is_err());
        verify_checkpoint(&file, capacity, true).unwrap();
        assert!(verify_checkpoint(&file, capacity, false)
            .unwrap_err()
            .to_string()
            .contains("invalid attribute value checksum"));
        assert_eq!(salvage(&file, capacity, &path).unwrap(), 1);
        let salvaged = File::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(check(&salvaged, capacity).unwrap(), 0);
        let checkpoint = load_attributes(&salvaged, capacity, true).unwrap().0;
        salvaged.read_exact_at(&mut page, checkpoint.root).unwrap();
        let leaf = AttributeLeaf::decode(&page, checkpoint.root, geometry).unwrap();
        let entries: Vec<_> = leaf.records().collect();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, b"user.inline");
        assert_eq!(entries[0].value, Value::Inline(b"survives"));
        assert_eq!(entries[1].name, b"user.second");
        let range = entries[1].value.external_range(geometry).unwrap();
        assert_ne!(range.start, second_value);
        let mut bytes = [0; PAGE_SIZE];
        salvaged.read_exact_at(&mut bytes, range.start).unwrap();
        assert_eq!(entries[1].value.verify_external(geometry, &bytes), Some(&data[..2048]));
        assert_eq!(check(&file, capacity).unwrap(), 4);
        assert_eq!(repair(&file, capacity, Some(&path)).unwrap(), 1);
        let copy = File::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(check(&copy, capacity).unwrap(), 0);
        assert_eq!(check(&file, capacity).unwrap(), 4);
        assert_eq!(repair(&file, capacity, None).unwrap(), 1);
        assert_eq!(check(&file, capacity).unwrap(), 0);
        assert_eq!(load_attributes(&file, capacity, true).unwrap().0.root, root);
    }

    #[test]
    fn checks_deep_directory_ancestry_and_rejects_disconnected_cycles() {
        let last = 16_385;
        let mut inodes: BTreeMap<_, _> = (1..=last)
            .map(|number| {
                let subdirectories = u32::from(number != 2);
                let record = InodeRecord {
                    number,
                    size: 0,
                    allocated: 0,
                    uid: 0,
                    gid: 0,
                    links: 2 + subdirectories,
                    mode: 0o040755,
                    atime_ns: 0,
                    mtime_ns: 0,
                    ctime_ns: 0,
                };
                let parent = match number {
                    1 => None,
                    n if n == last => Some(1),
                    n => Some(n + 1),
                };
                (
                    number,
                    InodeUsage {
                        record,
                        references: 0,
                        subdirectories,
                        parent,
                        rooted: Cell::new(number == 1),
                        allocated: 0,
                    },
                )
            })
            .collect();
        verify_links(&inodes).unwrap();
        assert!(inodes.values().all(|inode| inode.rooted.get()));

        // Reattach the deepest parent under its own descendant while keeping
        // the inode link counts consistent, so ancestry must reject the cycle.
        for (&number, inode) in &inodes {
            inode.rooted.set(number == 1);
        }
        inodes.get_mut(&last).unwrap().parent = Some(2);
        let root = inodes.get_mut(&1).unwrap();
        root.subdirectories = 0;
        root.record.links = 2;
        let leaf = inodes.get_mut(&2).unwrap();
        leaf.subdirectories = 1;
        leaf.record.links = 3;
        assert!(verify_links(&inodes)
            .unwrap_err()
            .to_string()
            .contains("cycle in indexed directory ancestry"));
    }
}
