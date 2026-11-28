// SPDX-License-Identifier: GPL-2.0-only

use crate::{
    directory_page::{DirectoryLeaf, DirectoryRecord},
    extent_tree::{self, Extent, PAGE_SIZE},
    extent_wire::Geometry,
    format::{crc32, CHUNK, MAX_STORED},
    indexed_check,
    indexed_checkpoint::{AttributeCheckpoint, IndexedCheckpoint, IndexedCheckpoints, IndexedFormat},
    inode_page::{InodeLeaf, InodeRecord, MAX_LINK_TARGET, MAX_RECORDS},
    invalid,
    migration_progress::{self, Progress},
    namespace_tree::{self, Branch, Child, Index, Key, MAX_LEVEL},
    paged_image::{encode_payload_aligned, mapped_chunks},
    paged_wire::{publish_slot, PublishFailure, DATA_START},
    publish,
    range_output::{parse_options, read_range, RangeOutput},
    same_metadata, same_source,
    writable::{number, uuid},
};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    ffi::{CString, OsStr, OsString},
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Write},
    ops::Range,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{FileExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

const USAGE: &str = "Usage: mkcompressfs --indexed format IMAGE CAPACITY UUID SOURCE_DIRECTORY [--preserve-mtime] [--extended-format|--attribute-format|--packed-format]\n       mkcompressfs --indexed format-device DEVICE --force UUID SOURCE_DIRECTORY [--preserve-mtime] [--extended-format|--attribute-format]\n       mkcompressfs --indexed inspect SOURCE [--require-healthy]\n       mkcompressfs --indexed verify-checkpoint SOURCE [--previous]\n       mkcompressfs --indexed inspect-file SOURCE INODE [--previous]\n       mkcompressfs --indexed convert-copy SOURCE OUTPUT [--attribute-format]\n       mkcompressfs --indexed pack-copy SOURCE OUTPUT [--recompress]\n       mkcompressfs --indexed migrate-packed DEVICE OUTPUT --force [--recompress]\n       mkcompressfs --indexed install-packed IMAGE DEVICE --force\n       mkcompressfs --indexed ls SOURCE [PARENT_INODE] [--previous]\n       mkcompressfs --indexed read SOURCE INODE OFFSET LENGTH [--previous] [--output FILE]\n       mkcompressfs --indexed read-chunk SOURCE INODE CHUNK [--previous]\n       mkcompressfs --indexed readlink SOURCE INODE [--previous]\n       mkcompressfs --indexed stat SOURCE INODE [--previous]\n       mkcompressfs --indexed recompress SOURCE INODE CHUNK LEVEL\n       mkcompressfs --indexed reclaim SOURCE\n       mkcompressfs --indexed grow SOURCE\n       mkcompressfs --indexed chmod SOURCE INODE MODE\n       mkcompressfs --indexed chown SOURCE INODE UID GID\n       mkcompressfs --indexed trim-image IMAGE\n       mkcompressfs --indexed trim-device DEVICE --force";

struct Input {
    inode: InodeRecord,
    source: Option<(PathBuf, Metadata, Vec<Range<u64>>)>,
    target: Option<Vec<u8>>,
}

struct Name {
    parent: u64,
    inode: u64,
    name: OsString,
}

#[derive(Default)]
struct SourceTree {
    preserve_mtime: bool,
    allow_symlinks: bool,
    import_attributes: bool,
    attribute_sources: Vec<(u64, PathBuf)>,
    inputs: Vec<Input>,
    entries: Vec<Name>,
    hardlinks: BTreeMap<(u64, u64), usize>,
    aliases: Vec<(PathBuf, usize)>,
    directories: Vec<(PathBuf, Metadata)>,
}

impl SourceTree {
    fn collect(&mut self, root: &Path) -> io::Result<()> {
        let mut pending = vec![(root.to_owned(), 0, OsString::new())];
        while let Some((path, parent, name)) = pending.pop() {
            self.collect_entry(&path, parent, &name, &mut pending)?;
        }
        Ok(())
    }

    fn collect_entry(
        &mut self,
        path: &Path,
        parent: u64,
        name: &OsStr,
        pending: &mut Vec<(PathBuf, u64, OsString)>,
    ) -> io::Result<()> {
        let metadata = path.symlink_metadata()?;
        let directory = metadata.is_dir();
        let symlink = metadata.is_symlink();
        if symlink && !self.allow_symlinks {
            return Err(invalid(&format!(
                "indexed source symbolic link {:?} requires --extended-format",
                path
            )));
        }
        if !directory && !metadata.is_file() && !symlink {
            return Err(invalid(&format!(
                "indexed source entry {:?} must be a regular file or directory",
                path
            )));
        }
        let identity = (metadata.dev(), metadata.ino());
        if !directory {
            if let Some(&index) = self.hardlinks.get(&identity) {
                let input = &mut self.inputs[index];
                let (_, expected, _) = input
                    .source
                    .as_ref()
                    .ok_or_else(|| invalid("indexed hard link has no source"))?;
                if !same_indexed_source(expected, &metadata) {
                    return Err(invalid("indexed hard link changed during collection"));
                }
                input.inode.links = input
                    .inode
                    .links
                    .checked_add(1)
                    .ok_or_else(|| invalid("indexed file has too many links"))?;
                self.entries.push(Name {
                    parent,
                    inode: input.inode.number,
                    name: name.to_owned(),
                });
                self.aliases.push((path.to_owned(), index));
                return Ok(());
            }
        }
        let index = self.inputs.len();
        let number = index as u64 + 1;
        let mtime_ns = if self.preserve_mtime {
            let nanos =
                i128::from(metadata.mtime()) * 1_000_000_000 + i128::from(metadata.mtime_nsec());
            i64::try_from(nanos).map_err(|_| {
                invalid(&format!(
                    "indexed source mtime is out of range for {:?}",
                    path
                ))
            })?
        } else {
            0
        };
        let target = if symlink {
            let target = fs::read_link(path)?.into_os_string().into_vec();
            if !(1..=MAX_LINK_TARGET).contains(&target.len()) || target.contains(&0) {
                return Err(invalid("invalid indexed symbolic link target"));
            }
            Some(target)
        } else {
            None
        };
        let inode = InodeRecord {
            number,
            mode: (metadata.mode() & if directory { 0o173777 } else { 0o171777 }) as u16,
            uid: metadata.uid(),
            gid: metadata.gid(),
            links: if directory { 2 } else { 1 },
            size: if let Some(target) = &target {
                target.len() as u64
            } else if directory {
                0
            } else {
                metadata.len()
            },
            allocated: 0,
            atime_ns: 0,
            mtime_ns,
            ctime_ns: 0,
        };
        let source = if directory {
            self.directories.push((path.to_owned(), metadata));
            None
        } else {
            if inode.size > crate::disk_v2::MAX_SIZE {
                return Err(invalid("input exceeds the indexed file size limit"));
            }
            let mapped = if symlink {
                std::iter::once(0..1).collect()
            } else {
                let file = open_file(path, &metadata)?;
                mapped_chunks(&file, inode.size)?
            };
            if metadata.nlink() > 1 {
                self.hardlinks.insert(identity, index);
            }
            Some((path.to_owned(), metadata, mapped))
        };
        if self.import_attributes {
            self.attribute_sources.push((number, path.to_owned()));
        }
        self.inputs.push(Input {
            inode,
            source,
            target,
        });
        if parent != 0 {
            self.entries.push(Name {
                parent,
                inode: number,
                name: name.to_owned(),
            });
        }
        if directory {
            let parent = parent.checked_sub(1).map(|parent| parent as usize);
            if let Some(parent) = parent {
                let links = &mut self.inputs[parent].inode.links;
                *links = links
                    .checked_add(1)
                    .ok_or_else(|| invalid("indexed directory has too many links"))?;
            }
            let start = pending.len();
            for entry in fs::read_dir(path)? {
                let entry = entry?;
                pending.push((entry.path(), number, entry.file_name()));
            }
            // Pop the smallest name first to retain deterministic depth-first numbering.
            pending[start..].sort_unstable_by(|a, b| b.2.cmp(&a.2));
        }
        Ok(())
    }

    fn verify_sources(&self) -> io::Result<()> {
        for (path, expected) in &self.directories {
            let actual = path.symlink_metadata()?;
            if !actual.is_dir() || !same_metadata(expected, &actual) {
                return Err(invalid(&format!(
                    "indexed source directory {:?} changed during format",
                    path
                )));
            }
        }
        for input in &self.inputs {
            if let Some((path, expected, _)) = &input.source {
                if !same_indexed_source(expected, &path.symlink_metadata()?) {
                    return Err(invalid("indexed input changed during format"));
                }
            }
        }
        for (path, index) in &self.aliases {
            let (_, expected, _) = self.inputs[*index]
                .source
                .as_ref()
                .ok_or_else(|| invalid("indexed hard link has no source"))?;
            if !same_indexed_source(expected, &path.symlink_metadata()?) {
                return Err(invalid("indexed hard link changed during format"));
            }
        }
        Ok(())
    }
}

fn same_indexed_source(expected: &Metadata, actual: &Metadata) -> bool {
    if expected.is_symlink() {
        actual.is_symlink() && same_metadata(expected, actual)
    } else {
        same_source(expected, actual)
    }
}

fn open_file(path: &Path, expected: &Metadata) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !same_source(expected, &file.metadata()?) {
        return Err(invalid("indexed input changed while opening"));
    }
    Ok(file)
}

fn reserve_page(offset: &Cell<u64>, capacity: u64) -> io::Result<u64> {
    let address = offset.get();
    let end = address
        .checked_add(PAGE_SIZE as u64)
        .filter(|&end| end <= capacity)
        .ok_or(io::ErrorKind::StorageFull)?;
    offset.set(end);
    Ok(address)
}

fn build_branches(
    mut children: Vec<Child<'_>>,
    mut put: impl FnMut(u8, &[Child<'_>]) -> io::Result<u64>,
) -> io::Result<u64> {
    for level in 1..=MAX_LEVEL {
        if children.len() <= 1 {
            return Ok(children.first().map_or(0, |child| child.address));
        }
        let mut branches = Vec::new();
        let mut remaining = children.as_slice();
        while !remaining.is_empty() {
            let count = Branch::fit(remaining);
            if count == 0 {
                return Err(invalid("indexed namespace key does not fit in a branch"));
            }
            let (group, rest) = remaining.split_at(count);
            let address = put(level, group)?;
            branches.push(Child {
                lower: group[0].lower,
                address,
            });
            remaining = rest;
        }
        children = branches;
    }
    if children.len() == 1 {
        return Ok(children[0].address);
    }
    Err(invalid("indexed namespace exceeds maximum tree level"))
}

fn directory_groups<'a, 'b>(
    mut entries: &'a [DirectoryRecord<'b>],
) -> impl Iterator<Item = &'a [DirectoryRecord<'b>]> {
    std::iter::from_fn(move || {
        if entries.is_empty() {
            return None;
        }
        let (group, rest) = entries.split_at(DirectoryLeaf::fit(entries).max(1));
        entries = rest;
        Some(group)
    })
}

pub(crate) fn namespace_pages(inodes: usize, entries: &[DirectoryRecord<'_>]) -> io::Result<u64> {
    let inode_leaves = inodes.div_ceil(MAX_RECORDS);
    let inode_children = (0..inode_leaves)
        .map(|_| Child { lower: Key { number: 1, name: &[] }, address: 0 })
        .collect();
    let directory_children: Vec<_> = directory_groups(entries)
        .map(|group| Child {
            lower: Key { number: group[0].parent, name: group[0].name },
            address: 0,
        })
        .collect();
    let mut count = (inode_leaves + directory_children.len()) as u64;
    let mut count_branch = |_: u8, _: &[Child<'_>]| {
        count += 1;
        Ok(0)
    };
    build_branches(inode_children, &mut count_branch)?;
    build_branches(directory_children, count_branch)?;
    Ok(count)
}

pub(crate) fn write_namespace(
    image: &File,
    inodes: &[InodeRecord],
    entries: &[DirectoryRecord<'_>],
    offset: &Cell<u64>,
    capacity: u64,
    page: &mut [u8; PAGE_SIZE],
) -> io::Result<(u64, u64)> {
    let geometry = Geometry::new(DATA_START, capacity, 0)?;
    let write_branch = |index, level, children: &[Child<'_>], page: &mut [u8; PAGE_SIZE]| {
        let address = reserve_page(offset, capacity)?;
        Branch::encode(page, index, geometry, address, level, children)?;
        image.write_all_at(page, address)?;
        Ok(address)
    };
    let mut children = Vec::new();
    for records in inodes.chunks(MAX_RECORDS) {
        let address = reserve_page(offset, capacity)?;
        InodeLeaf::encode(page, address, DATA_START, capacity, records)
            .map_err(|_| invalid("invalid formatted inode leaf"))?;
        image.write_all_at(page, address)?;
        children.push(Child {
            lower: Key {
                number: records[0].number,
                name: &[],
            },
            address,
        });
    }
    let inode_root = build_branches(children, |level, group| {
        write_branch(Index::Inode, level, group, page)
    })?;
    let mut children = Vec::new();
    for records in directory_groups(entries) {
        let address = reserve_page(offset, capacity)?;
        DirectoryLeaf::encode(page, address, DATA_START, capacity, records)
            .map_err(|_| invalid("invalid formatted directory leaf"))?;
        image.write_all_at(page, address)?;
        children.push(Child {
            lower: Key {
                number: records[0].parent,
                name: records[0].name,
            },
            address,
        });
    }
    let directory_root = build_branches(children, |level, group| {
        write_branch(Index::Directory, level, group, page)
    })?;
    Ok((inode_root, directory_root))
}

fn read_source_attributes(
    path: &Path,
    mut visit: impl FnMut(&[u8], &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    use crate::attribute_page::{is_acl, valid_name, VALUE_MAX};

    let path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: The path is NUL-terminated and this call only returns the list size.
    let size = unsafe { libc::llistxattr(path.as_ptr(), std::ptr::null_mut(), 0) };
    if size < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EOPNOTSUPP) {
            return Ok(());
        }
        return Err(error);
    }
    if size == 0 {
        return Ok(());
    }
    if size as usize > VALUE_MAX {
        return Err(invalid("source xattr list exceeds Linux limit"));
    }
    let mut names = vec![0; size as usize];
    // SAFETY: The path is live and the buffer has exactly the requested capacity.
    let size = unsafe { libc::llistxattr(path.as_ptr(), names.as_mut_ptr().cast(), names.len()) };
    if size < 0 {
        return Err(io::Error::last_os_error());
    }
    names.truncate(size as usize);
    let names = names.strip_suffix(&[0])
        .ok_or_else(|| invalid("source attribute list changed during import"))?;
    let mut names: Vec<_> = names.split(|&byte| byte == 0)
        .filter(|name| name.starts_with(b"user.") || name.starts_with(b"trusted.") || is_acl(name))
        .collect();
    names.sort_unstable();
    let mut value = Vec::new();
    for name in names {
        if !valid_name(name) {
            return Err(invalid("invalid source attribute name"));
        }
        let key = CString::new(name)?;
        if value.is_empty() {
            value.resize(VALUE_MAX, 0);
        }
        // SAFETY: Both strings are NUL-terminated and the value buffer is writable.
        let len = unsafe {
            libc::lgetxattr(path.as_ptr(), key.as_ptr(), value.as_mut_ptr().cast(), value.len())
        };
        if len < 0 {
            return Err(io::Error::last_os_error());
        }
        visit(name, &value[..len as usize])?;
    }
    Ok(())
}

enum ImportedValue {
    Inline(Vec<u8>),
    External { offset: u64, len: u32, checksum: u32 },
}

fn write_source_attributes(
    image: &File,
    sources: &[(u64, PathBuf)],
    offset: &Cell<u64>,
    geometry: crate::extent_wire::Geometry,
    page: &mut [u8; PAGE_SIZE],
) -> io::Result<u64> {
    use crate::attribute_page::{Attribute, Value, INLINE_MAX};
    let mut rows = Vec::new();
    for (inode, path) in sources {
        read_source_attributes(path, |name, bytes| {
            let value = if bytes.len() <= INLINE_MAX {
                ImportedValue::Inline(bytes.to_vec())
            } else {
                let start = offset.get();
                let blocks = crate::disk_v2::blocks(bytes.len() as u64);
                let end = start.checked_add(blocks)
                    .filter(|&end| end <= geometry.capacity)
                    .ok_or(io::ErrorKind::StorageFull)?;
                image.write_all_at(bytes, start)?;
                offset.set(end);
                ImportedValue::External { offset: start, len: bytes.len() as u32, checksum: crc32(bytes) }
            };
            rows.push((*inode, name.to_vec(), value));
            Ok(())
        })?;
    }
    let records: Vec<_> = rows.iter().map(|(inode, name, value)| Attribute {
        inode: *inode,
        name,
        value: match value {
            ImportedValue::Inline(bytes) => Value::Inline(bytes),
            &ImportedValue::External { offset, len, checksum } => Value::External { offset, len, checksum },
        },
    }).collect();
    write_attribute_index(image, &records, offset, geometry, page)
}

pub(crate) fn write_attribute_index(
    file: &File,
    records: &[crate::attribute_page::Attribute<'_>],
    offset: &Cell<u64>,
    geometry: crate::extent_wire::Geometry,
    page: &mut [u8; PAGE_SIZE],
) -> io::Result<u64> {
    use crate::attribute_page::AttributeLeaf;
    let mut children = Vec::new();
    let mut remaining = records;
    while !remaining.is_empty() {
        let count = AttributeLeaf::fit(remaining);
        if count == 0 {
            return Err(invalid("indexed attribute does not fit in a leaf"));
        }
        let (group, rest) = remaining.split_at(count);
        let address = reserve_page(offset, geometry.capacity)?;
        AttributeLeaf::encode(page, address, geometry, group)
            .ok_or_else(|| invalid("invalid formatted attribute leaf"))?;
        file.write_all_at(page, address)?;
        children.push(Child {
            lower: Key { number: group[0].inode, name: group[0].name },
            address,
        });
        remaining = rest;
    }
    build_branches(children, |level, group| {
        let address = reserve_page(offset, geometry.capacity)?;
        Branch::encode(page, Index::Attribute, geometry, address, level, group)?;
        file.write_all_at(page, address)?;
        Ok(address)
    })
}

fn grow(path: &Path) -> io::Result<()> {
    let (file, capacity) = crate::check::open_source(path, true)?;
    if !capacity.is_multiple_of(PAGE_SIZE as u64) {
        return Err(invalid(
            "backing storage size must be aligned to 4096 bytes",
        ));
    }
    let retained = match indexed_check::load(&file, capacity) {
        Err(error) if indexed_check::unsupported_fields(&error) =>
            return update_attribute_capacity(&file, capacity, true),
        result => result?,
    };
    if retained.degraded {
        return Err(invalid("repair indexed checkpoints before growing"));
    }
    indexed_check::verify(&file, &retained)?;
    let current = retained.current;
    if current.capacity == capacity {
        println!("Indexed filesystem already uses {capacity} bytes");
        return Ok(());
    }
    let next = IndexedCheckpoint {
        capacity,
        sequence: current
            .sequence
            .checked_add(1)
            .ok_or_else(|| invalid("indexed checkpoint sequence exhausted"))?,
        ..current
    };
    publish_update(&file, capacity, current, next)?;
    println!("Grew indexed filesystem to {capacity} bytes");
    Ok(())
}

fn reclaim(path: &Path) -> io::Result<()> {
    let (file, capacity) = crate::check::open_source(path, true)?;
    let retained = match indexed_check::load(&file, capacity) {
        Err(error) if indexed_check::unsupported_fields(&error) =>
            return update_attribute_capacity(&file, capacity, false),
        result => result?,
    };
    if retained.degraded {
        return Err(invalid("repair indexed checkpoints before reclaiming"));
    }
    let (totals, _) = indexed_check::verify(&file, &retained)?;
    if totals.retained_only_bytes != 0 {
        let current = retained.current;
        let next = IndexedCheckpoint {
            sequence: current
                .sequence
                .checked_add(1)
                .ok_or_else(|| invalid("indexed checkpoint sequence exhausted"))?,
            ..current
        };
        // Both slots will reference the already-verified current roots.
        publish_verified(
            &file,
            capacity,
            IndexedCheckpoints {
                current: next,
                previous: Some(current),
                degraded: false,
            },
        )?;
    }
    println!(
        "Reclaimed {} bytes from the older indexed checkpoint",
        totals.retained_only_bytes
    );
    Ok(())
}

fn update_attribute_capacity(file: &File, capacity: u64, grow: bool) -> io::Result<()> {
    let (current, previous, degraded) = indexed_check::load_attributes(file, capacity, true)?;
    if degraded {
        return Err(invalid(if grow {
            "repair indexed checkpoints before growing"
        } else {
            "repair indexed checkpoints before reclaiming"
        }));
    }
    let (totals, _) = indexed_check::verify_attributes(file, current, previous)?;
    if grow && current.base.capacity == capacity {
        println!("Indexed filesystem already uses {capacity} bytes");
        return Ok(());
    }
    if grow || totals.retained_only_bytes != 0 {
        let next = AttributeCheckpoint {
            base: IndexedCheckpoint {
                capacity: if grow { capacity } else { current.base.capacity },
                sequence: current.base.sequence.checked_add(1)
                    .ok_or_else(|| invalid("indexed checkpoint sequence exhausted"))?,
                ..current.base
            },
            ..current
        };
        publish_verified_attribute(file, capacity, current, next)?;
    }
    if grow {
        println!("Grew indexed filesystem to {capacity} bytes");
    } else {
        println!("Reclaimed {} bytes from the older indexed checkpoint", totals.retained_only_bytes);
    }
    Ok(())
}

fn publish_verified_attribute(
    file: &File,
    capacity: u64,
    current: AttributeCheckpoint,
    next: AttributeCheckpoint,
) -> io::Result<()> {
    next.publish_successor(
        current,
        &mut [0; PAGE_SIZE],
        |offset, page| file.write_all_at(page, offset),
        || file.sync_all(),
    ).map_err(checkpoint_publish_error)?;
    if indexed_check::load_attributes(file, capacity, true)? != (next, Some(current), false) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "indexed attribute successor readback mismatch",
        ));
    }
    Ok(())
}

fn checkpoint_publish_error(failure: PublishFailure<io::Error>) -> io::Error {
    match failure {
        PublishFailure::BeforeSlot(error) => error,
        PublishFailure::SlotUncertain(error) => io::Error::other(format!(
            "indexed successor checkpoint may have been published: {error}"
        )),
    }
}

fn publish_update(
    file: &File,
    capacity: u64,
    current: IndexedCheckpoint,
    next: IndexedCheckpoint,
) -> io::Result<()> {
    let expected = IndexedCheckpoints {
        current: next,
        previous: Some(current),
        degraded: false,
    };
    indexed_check::verify(file, &expected)?;
    publish_verified(file, capacity, expected)
}

fn publish_verified(file: &File, capacity: u64, expected: IndexedCheckpoints) -> io::Result<()> {
    let previous = expected
        .previous
        .ok_or_else(|| invalid("missing indexed predecessor"))?;
    expected
        .current
        .publish_successor(
            previous,
            &mut [0; PAGE_SIZE],
            |offset, page| file.write_all_at(page, offset),
            || file.sync_all(),
        )
        .map_err(checkpoint_publish_error)?;
    if indexed_check::load(file, capacity)? != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "indexed successor readback mismatch",
        ));
    }
    Ok(())
}

fn chmod(path: &Path, number: u64, mode: u16) -> io::Result<()> {
    edit_attributes(path, number, |inode| {
        if inode.mode & 0o3777 == mode {
            return Ok(());
        }
        if inode.is_symlink() {
            return Err(invalid("cannot change indexed symbolic link permissions"));
        }
        if inode.mode & 0o170000 == 0o100000 && mode & 0o2000 != 0 {
            return Err(invalid("indexed regular files do not support setgid permissions"));
        }
        inode.mode = (inode.mode & !0o3777) | mode;
        Ok(())
    })
}

fn edit_attributes(
    path: &Path,
    number: u64,
    edit: impl FnOnce(&mut InodeRecord) -> io::Result<()>,
) -> io::Result<()> {
    let (file, capacity) = crate::check::open_source(path, true)?;
    let repair = || invalid("repair indexed checkpoints before changing inode attributes");
    let (current, attribute_checkpoint, usage) = match indexed_check::load(&file, capacity) {
        Err(error) if indexed_check::unsupported_fields(&error) => {
            let (current, previous, degraded) = indexed_check::load_attributes(&file, capacity, true)?;
            if current.base.format == IndexedFormat::Packed {
                return Err(io::Error::new(io::ErrorKind::Unsupported, "packed payload editing is unsupported"));
            }
            if degraded {
                return Err(repair());
            }
            let (_, usage) = indexed_check::verify_attributes(&file, current, previous)?;
            (current.base, Some(current), usage)
        }
        result => {
            let retained = result?;
            if retained.degraded {
                return Err(repair());
            }
            let (_, usage) = indexed_check::verify(&file, &retained)?;
            (retained.current, None, usage)
        }
    };
    let inode = find_inode(&file, current, number)?;
    let mut updated = inode;
    edit(&mut updated)?;
    if updated == inode {
        return Ok(());
    }
    let sequence = current
        .sequence
        .checked_add(1)
        .ok_or_else(|| invalid("indexed checkpoint sequence exhausted"))?;
    let mut free = usage
        .free_ranges(DATA_START, current.capacity)
        .flat_map(|range| range.step_by(PAGE_SIZE));
    let mut scratch = vec![[0; PAGE_SIZE]; usize::from(MAX_LEVEL) + 1];
    let geometry = Geometry::new(DATA_START, current.capacity, current.sequence)?;
    if let Some(checkpoint) = attribute_checkpoint.filter(|_| (updated.mode ^ inode.mode) & 0o777 != 0) {
        namespace_tree::walk_attributes(
            checkpoint.root, geometry, number, Some(b"system.posix_acl_access"), &mut scratch,
            |offset, page| file.read_exact_at(page, offset),
            |offset, page| {
                let leaf = crate::attribute_page::AttributeLeaf::decode(page, offset, geometry)
                    .ok_or_else(|| invalid("invalid indexed attribute leaf"))?;
                if leaf.records().any(|row| row.key() == (number, b"system.posix_acl_access")) {
                    return Err(invalid("change the mode of an inode with an access ACL on a mounted volume"));
                }
                Ok(())
            },
        )?;
    }
    let inode_root = namespace_tree::update_inode(
        current.inode_root,
        geometry,
        number,
        |inode| *inode = updated,
        &mut scratch,
        |offset, page| file.read_exact_at(page, offset),
        || free.next().ok_or(io::ErrorKind::StorageFull.into()),
        |offset, page| file.write_all_at(page, offset),
    )?
    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "indexed inode not found"))?;
    let next = IndexedCheckpoint { inode_root, sequence, ..current };
    if let Some(current) = attribute_checkpoint {
        let next = AttributeCheckpoint { base: next, ..current };
        indexed_check::verify_attributes(&file, next, Some(current))?;
        publish_verified_attribute(&file, capacity, current, next)
    } else {
        publish_update(&file, capacity, current, next)
    }
}

fn select_read_checkpoint(
    file: &File,
    capacity: u64,
    previous: bool,
) -> io::Result<IndexedCheckpoint> {
    Ok(read_checkpoints(file, capacity, previous)?.current)
}

fn read_checkpoints(
    file: &File,
    capacity: u64,
    previous: bool,
) -> io::Result<IndexedCheckpoints> {
    let mut retained = indexed_check::readable_roots(file, capacity, previous)?;
    if previous {
        eprintln!("reading indexed data from previous checkpoint {}", retained.current.sequence);
        retained.degraded = true;
    } else if retained.degraded {
        eprintln!("reading indexed data from surviving checkpoint {}", retained.current.sequence);
    }
    Ok(retained)
}

fn stat_inode(source: &Path, number: u64, previous: bool) -> io::Result<()> {
    let (file, capacity) = crate::check::open_source(source, false)?;
    let checkpoint = select_read_checkpoint(&file, capacity, previous)?;
    let inode = find_inode(&file, checkpoint, number)?;
    writeln!(
        io::stdout().lock(),
        "sequence={}\ninode_number={}\nmode={:06o}\nuid={}\ngid={}\nlinks={}\nsize={}\nallocated_bytes={}\natime_ns={}\nmtime_ns={}\nctime_ns={}",
        checkpoint.sequence, inode.number, inode.mode, inode.uid, inode.gid,
        inode.links, inode.size, inode.allocated, inode.atime_ns, inode.mtime_ns, inode.ctime_ns,
    )
}

fn read_link(source: &Path, number: u64, previous: bool) -> io::Result<()> {
    let (file, capacity) = crate::check::open_source(source, false)?;
    let checkpoint = select_read_checkpoint(&file, capacity, previous)?;
    let inode = find_inode(&file, checkpoint, number)?;
    if !inode.is_symlink() {
        return Err(invalid("indexed inode is not a symbolic link"));
    }
    let extent = crate::extent_wire::lookup_with_geometry(
        checkpoint.extent_root,
        checkpoint.geometry()?,
        (number, 0),
        &mut [0; PAGE_SIZE],
        |offset, page| file.read_exact_at(page, offset),
    )?
    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing symbolic link extent"))?;
    let mut target = [0; PAGE_SIZE];
    let length = indexed_check::read_link_target(&file, inode, 0, extent, &mut target)?;
    io::stdout().lock().write_all(&target[..length])
}

fn read_chunk(source: &Path, inode: u64, chunk: u32, previous: bool) -> io::Result<()> {
    let (file, capacity) = crate::check::open_source(source, false)?;
    let retained = read_checkpoints(&file, capacity, previous)?;
    let mut bytes = vec![0; CHUNK];
    let mut packed = vec![0; MAX_STORED];
    let mut decoder = crate::codec::Decoder::default();
    let mut read = |checkpoint: IndexedCheckpoint| {
        let extent = crate::extent_wire::lookup_with_geometry(
            checkpoint.extent_root,
            checkpoint.geometry()?,
            (inode, chunk),
            &mut [0; PAGE_SIZE],
            |offset, page| file.read_exact_at(page, offset),
        )?
        .ok_or_else(|| io::Error::new(
            io::ErrorKind::NotFound, "no mapped indexed extent for this chunk",
        ))?;
        crate::check::read_paged_payload_with_decoder(
            &file, extent, &mut packed, &mut bytes, &mut decoder,
        ).map_err(|error| {
            extent_tree::indexed_payload_error(error, checkpoint.sequence, (inode, chunk), extent.offset)
        })?;
        Ok(extent.visible as usize)
    };
    let length = match read(retained.current) {
        Ok(length) => length,
        Err(error) if indexed_check::recoverable(&error) => {
            let Some(older) = retained.previous else {
                return Err(error);
            };
            let length = read(older)?;
            eprintln!("indexed chunk verification failed: {error}");
            eprintln!("reading indexed data from surviving checkpoint {}", older.sequence);
            length
        }
        Err(error) => return Err(error),
    };
    let mut stdout = io::stdout().lock();
    stdout.write_all(&bytes[..length])?;
    stdout.flush()
}

fn find_inode(file: &File, checkpoint: IndexedCheckpoint, inode: u64) -> io::Result<InodeRecord> {
    // The callers have verified the checkpoint layout. Follow the keyed path
    // instead of re-reading unrelated leaves after that verification.
    let geometry = checkpoint.geometry()?;
    let missing = || io::Error::new(io::ErrorKind::NotFound, "indexed inode not found");
    let mut address = checkpoint.inode_root;
    let mut level = None;
    let mut page = [0; PAGE_SIZE];
    loop {
        file.read_exact_at(&mut page, address)?;
        if level.is_none_or(|level| level == 0) {
            if let Ok(leaf) = InodeLeaf::decode(&page, address, DATA_START, checkpoint.capacity) {
                return leaf.lookup(inode).ok_or_else(missing);
            }
        }
        let branch = Branch::decode(&page, Index::Inode, geometry, address)?;
        if level.is_some_and(|level| level != branch.level) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid inode index level",
            ));
        }
        address = branch
            .children()
            .take_while(|child| child.lower.number <= inode)
            .last()
            .ok_or_else(missing)?
            .address;
        level = Some(branch.level - 1);
    }
}

pub fn inspect_indexed_file(source: &Path, inode: u64) -> io::Result<String> {
    inspect_indexed_file_at(source, inode, false)
}

pub fn inspect_previous_indexed_file(source: &Path, inode: u64) -> io::Result<String> {
    inspect_indexed_file_at(source, inode, true)
}

fn inspect_indexed_file_at(source: &Path, inode: u64, previous: bool) -> io::Result<String> {
    let (file, capacity) = crate::check::open_source(source, false)?;
    let (retained, record, totals) = indexed_check::readable_file_totals(&file, capacity, inode, previous)?;
    let checkpoint = retained.current;
    if retained.degraded {
        eprintln!(
            "reading indexed data from surviving checkpoint {}",
            checkpoint.sequence
        );
    }
    if record.mode & 0o170000 != 0o100000 {
        return Err(invalid("indexed inode is not a regular file"));
    }
    Ok(indexed_file_report(&retained, record, totals))
}

pub fn inspect_indexed_inventory(source: &Path) -> io::Result<Vec<String>> {
    let (file, capacity) = crate::check::open_source(source, false)?;
    let (retained, files) = indexed_check::readable_inventory(&file, capacity)?;
    Ok(files.into_iter()
        .map(|(record, totals)| indexed_file_report(&retained, record, totals))
        .collect())
}

fn indexed_file_report(
    retained: &IndexedCheckpoints,
    record: InodeRecord,
    totals: crate::extent_wire::PayloadTotals,
) -> String {
    let checkpoint = retained.current;
    let inode = record.number;
    format!(
        "version=1\nsequence={}\ncheckpoint_roots={}\ncheckpoint_degraded={}\nvolume_uuid_hi={}\nvolume_uuid_lo={}\ninode_number={inode}\nlogical_bytes={}\nmapped_bytes={}\nstored_bytes={}\nallocated_bytes={}\nraw_extents={}\nzstd_extents={}\n",
        checkpoint.sequence,
        1 + u8::from(retained.previous.is_some()),
        u8::from(retained.degraded),
        u64::from_be_bytes(checkpoint.uuid[..8].try_into().unwrap()),
        u64::from_be_bytes(checkpoint.uuid[8..].try_into().unwrap()),
        record.size, totals.mapped, totals.stored, totals.allocated, totals.raw, totals.zstd,
    )
}

fn list(source: &Path, parent: u64, previous: bool) -> io::Result<()> {
    let (file, capacity) = crate::check::open_source(source, false)?;
    let checkpoint = select_read_checkpoint(&file, capacity, previous)?;
    if find_inode(&file, checkpoint, parent)?.mode & 0o170000 != 0o040000 {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    let mut output = io::stdout().lock();
    namespace_tree::walk_directory(
        checkpoint.directory_root,
        checkpoint.geometry()?,
        parent,
        &mut vec![[0; PAGE_SIZE]; usize::from(MAX_LEVEL) + 1],
        |at, page| file.read_exact_at(page, at),
        |address, page| {
            let leaf = DirectoryLeaf::decode(page, address, DATA_START, checkpoint.capacity)
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "invalid indexed directory leaf")
                })?;
            for entry in leaf.records().filter(|entry| entry.parent == parent) {
                write!(output, "{}\t", entry.inode)?;
                let escaped: Vec<_> = entry
                    .name
                    .iter()
                    .copied()
                    .flat_map(std::ascii::escape_default)
                    .collect();
                output.write_all(&escaped)?;
                output.write_all(b"\n")?;
            }
            Ok::<_, io::Error>(())
        },
    )
}

fn read_file(
    source: &Path,
    inode: u64,
    offset: u64,
    length: u64,
    previous: bool,
    output: RangeOutput<'_>,
) -> io::Result<()> {
    let (file, capacity) = crate::check::open_source(source, false)?;
    let checkpoint = select_read_checkpoint(&file, capacity, previous)?;
    let record = find_inode(&file, checkpoint, inode)?;
    if record.mode & 0o170000 != 0o100000 {
        return Err(io::ErrorKind::IsADirectory.into());
    }
    let geometry = checkpoint.geometry()?;
    read_range(&file, checkpoint.extent_root, geometry, inode, record.size,
        offset..offset.saturating_add(length), output)
}

fn chunk_number(chunk: &OsString) -> io::Result<u32> {
    u32::try_from(number(chunk)?).map_err(|_| invalid("chunk number exceeds u32"))
}

fn recompress(source: &Path, number: u64, chunk: u32, level: i32) -> io::Result<()> {
    let (file, capacity) = crate::check::open_source(source, true)?;
    let repair = || invalid("repair indexed checkpoints before recompressing");
    let (current, attributes, usage) = match indexed_check::load(&file, capacity) {
        Err(error) if indexed_check::unsupported_fields(&error) => {
            let (current, previous, degraded) =
                indexed_check::load_attributes(&file, capacity, true)?;
            if current.base.format == IndexedFormat::Packed {
                return Err(io::Error::new(io::ErrorKind::Unsupported, "packed payload editing is unsupported"));
            }
            if degraded {
                return Err(repair());
            }
            let usage = indexed_check::verify_attribute_allocations(&file, current, previous)?;
            (current.base, Some(current), usage)
        }
        result => {
            let retained = result?;
            if retained.degraded {
                return Err(repair());
            }
            let (_, usage) = indexed_check::verify_layout(&file, &retained)?;
            (retained.current, None, usage)
        }
    };
    if find_inode(&file, current, number)?.is_symlink() {
        return Err(invalid("indexed symbolic link targets are stored raw"));
    }
    let geometry = Geometry::new(DATA_START, current.capacity, current.sequence)?;
    let read = |offset, page: &mut [u8; PAGE_SIZE]| file.read_exact_at(page, offset);
    let put = |offset, page: &[u8; PAGE_SIZE]| file.write_all_at(page, offset);
    let mut page = [0; PAGE_SIZE];
    let mut ancestors = vec![[0; PAGE_SIZE]; usize::from(crate::extent_wire::MAX_LEVEL)];
    let path = crate::extent_wire::update_path::<io::Error>(
        current.extent_root,
        geometry,
        (number, chunk),
        false,
        &mut page,
        &mut ancestors,
        read,
    )?;
    let old = path.old().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "no mapped indexed extent for this chunk",
        )
    })?;
    let mut packed = vec![0; MAX_STORED];
    let mut bytes = vec![0; CHUNK];
    crate::check::read_paged_payload(&file, old, &mut packed, &mut bytes)?;
    let old_blocks = crate::disk_v2::blocks(u64::from(old.stored));
    if old_blocks == PAGE_SIZE as u64 {
        println!("Indexed extent already occupies one allocation block");
        return Ok(());
    }
    let stored = crate::codec::encode_into(&bytes[..old.visible as usize], &mut packed, level)?;
    let new_blocks = crate::disk_v2::blocks(stored as u64);
    if new_blocks >= old_blocks {
        println!("Indexed recompression would not free an allocation block");
        return Ok(());
    }

    let sequence = current
        .sequence
        .checked_add(1)
        .ok_or_else(|| invalid("indexed checkpoint sequence exhausted"))?;
    let gaps = || usage.free_ranges(DATA_START, current.capacity);
    let plan = crate::extent_wire::Reservation::plan(gaps(), new_blocks, path.required())
        .ok_or(io::ErrorKind::StorageFull)?;
    let payload = plan.payload_range();
    let mut free = gaps()
        .flat_map(|range| range.step_by(PAGE_SIZE))
        .filter(|address| !plan.metadata().contains(address) && !payload.contains(address));
    packed[stored..new_blocks as usize].fill(0);
    file.write_all_at(&packed[..new_blocks as usize], payload.start)?;
    let replacement = Extent {
        offset: payload.start,
        generation: sequence,
        stored: stored as u32,
        logical: old.visible,
        visible: old.visible,
        codec: crate::disk_v2::ZSTD,
        crc: crc32(&packed[..stored]),
    };
    let extent_root = path.replace(
        replacement,
        crate::extent_wire::EditGeneration::Successor,
        plan.metadata(),
        &mut [0; PAGE_SIZE],
        read,
        put,
        |_| {},
    )?;
    let inode_root = namespace_tree::update_inode(
        current.inode_root,
        geometry,
        number,
        |inode| inode.allocated -= old_blocks - new_blocks,
        &mut vec![[0; PAGE_SIZE]; usize::from(MAX_LEVEL) + 1],
        read,
        || free.next().ok_or(io::ErrorKind::StorageFull.into()),
        put,
    )?
    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "indexed inode not found"))?;
    let next = IndexedCheckpoint {
        sequence,
        extent_root,
        inode_root,
        ..current
    };
    let expected = IndexedCheckpoints {
        current: next,
        previous: Some(current),
        degraded: false,
    };
    let attribute_update = attributes.map(|current| (current, AttributeCheckpoint { base: next, ..current }));
    if let Some((current, next)) = attribute_update {
        indexed_check::verify_attribute_allocations(&file, next, Some(current))?;
    } else {
        indexed_check::verify_layout(&file, &expected)?;
    }
    let installed = extent_tree::lookup(
        next.extent_root,
        DATA_START,
        next.capacity,
        next.sequence,
        (number, chunk),
        read,
    )?;
    let mut readback = vec![0; CHUNK];
    crate::check::read_paged_payload(&file, replacement, &mut packed, &mut readback)?;
    let visible = old.visible as usize;
    if installed != Some(replacement) || readback[..visible] != bytes[..visible] {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "indexed recompression readback mismatch",
        ));
    }
    if let Some((current, next)) = attribute_update {
        publish_verified_attribute(&file, capacity, current, next)?;
    } else {
        publish_verified(&file, capacity, expected)?;
    }
    println!(
        "Reduced indexed payload allocation by {} bytes",
        old_blocks - new_blocks
    );
    Ok(())
}

fn trim(path: &Path, device: bool) -> io::Result<()> {
    let (file, capacity) = if device {
        crate::check::open_block_device(path, true)?
    } else {
        crate::writable::open_image(path, true)?
    };
    let (filesystem_capacity, usage) = indexed_check::trim_layout(&file, capacity)?;
    let mut trimmed = 0;
    for range in usage.free_ranges(DATA_START, filesystem_capacity) {
        let length = range.end - range.start;
        if device {
            crate::writable::discard_device_range(&file, range.start, length)?;
        } else {
            crate::writable::punch_image_range(&file, range.start, length)?;
        }
        trimmed += length;
    }
    file.sync_all()?;
    println!("Trimmed {trimmed} free indexed bytes");
    Ok(())
}

pub fn inspect_indexed_volume(source: &Path) -> io::Result<String> {
    let mut output = Vec::new();
    write_inspection(source, false, true, &mut output)?;
    String::from_utf8(output).map_err(io::Error::other)
}

fn inspect(source: &Path, require_healthy: bool) -> io::Result<()> {
    write_inspection(source, require_healthy, false, &mut io::stdout().lock())
}

fn write_inspection(
    source: &Path,
    require_healthy: bool,
    accounting: bool,
    output: &mut dyn Write,
) -> io::Result<()> {
    let (file, capacity) = crate::check::open_source(source, false)?;
    let (retained, totals, usage, attribute_capable) = indexed_check::inspect_layout(&file, capacity)?;
    if require_healthy && retained.degraded {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "indexed checkpoint set is degraded; readable sequence {}",
                retained.current.sequence
            ),
        ));
    }
    let current = retained.current;
    let previous = usize::from(retained.previous.is_some());
    let payload = usage.payload_per_root[previous];
    if accounting {
        let uuid = u128::from_be_bytes(current.uuid);
        writeln!(
            output,
            "version=1\nformat=6\noffline=1\ninode_number=1\nvolume_uuid_hi={}\nvolume_uuid_lo={}\nindexed_extended={}",
            (uuid >> 64) as u64, uuid as u64,
            u8::from(current.format != IndexedFormat::Classic),
        )?;
    } else {
        let uuid: String = current.uuid.iter().map(|byte| format!("{byte:02x}")).collect();
        let format = match (current.format, attribute_capable) {
            (IndexedFormat::Packed, _) => "packed",
            (_, true) => "attributes",
            (IndexedFormat::Classic, false) => "classic",
            (IndexedFormat::Extended, false) => "extended",
        };
        writeln!(output, "volume_uuid={uuid}\nindexed_format={format}")?;
    }
    let growable = if !retained.degraded && capacity.is_multiple_of(PAGE_SIZE as u64) {
        capacity - current.capacity
    } else {
        0
    };

    writeln!(
        output,
        "sequence={}\ncheckpoint_roots={}\ncheckpoint_degraded={}\nfilesystem_bytes={}\nbacking_device_bytes={capacity}\ngrowable_bytes={growable}\ninodes={}\norphan_inodes={}\norphan_allocated_bytes={}\nrecompress_candidates={}",
        current.sequence, 1 + previous, u8::from(retained.degraded), current.capacity,
        totals.inodes, totals.orphan_inodes, totals.orphan_allocated_bytes, totals.recompress_candidates,
    )?;
    if let Some(logical) = totals.logical_bytes {
        writeln!(output, "logical_bytes={logical}")?;
    }
    writeln!(
        output,
        "mapped_bytes={}\nstored_bytes={}\nallocated_bytes={}\nraw_extents={}\nzstd_extents={}",
        payload.mapped, payload.stored, payload.allocated, payload.raw, payload.zstd,
    )?;
    if !retained.degraded {
        let retained_payload = usage.payload_bytes - payload.allocated;
        writeln!(
            output,
            "retained_only_bytes={}\nretained_metadata_bytes={}\nretained_payload_bytes={retained_payload}",
            totals.retained_only_bytes, totals.retained_only_bytes - retained_payload,
        )?;
        let alignment = if current.format == IndexedFormat::Packed {
            crate::extent_wire::PACKED_ALIGNMENT
        } else {
            PAGE_SIZE as u64
        };
        let (free, ranges, largest) = usage.free_ranges_aligned(DATA_START, current.capacity, alignment).fold(
            (0, 0, 0),
            |(free, count, largest), gap| {
                let length = gap.end - gap.start;
                (free + length, count + 1, largest.max(length))
            },
        );
        let metadata =
            current.capacity - DATA_START - free - payload.allocated - totals.retained_only_bytes;
        writeln!(
            output,
            "metadata_allocated_bytes={metadata}\ncheckpoint_slot_bytes={DATA_START}\nfree_data_bytes={free}\nfree_data_ranges={ranges}\nlargest_free_data_range_bytes={largest}"
        )?;
    }
    Ok(())
}

fn install_packed_image(image: &Path, device: &File, capacity: u64) -> io::Result<()> {
    let (input, image_capacity) = crate::writable::open_image(image, false)?;
    let (current, previous, degraded) = indexed_check::load_attributes(&input, image_capacity, true)?;
    let previous = previous.filter(|_| !degraded).ok_or_else(|| invalid("packed image needs both checkpoints"))?;
    if current.base.format != IndexedFormat::Packed || current.base.capacity > capacity {
        return Err(invalid("packed image does not fit the target device"));
    }
    let (_, usage) = indexed_check::verify_attributes_with_progress(&input, current, Some(previous), Some("Verifying staging image"))?;
    let mut slot = [0; PAGE_SIZE];
    for address in [0, PAGE_SIZE as u64] {
        device.read_exact_at(&mut slot, address)?;
        let checkpoint = AttributeCheckpoint::decode(&slot, address, capacity)
            .map(|checkpoint| checkpoint.base)
            .or_else(|_| IndexedCheckpoint::decode(&slot, address, capacity));
        if checkpoint.is_ok_and(|checkpoint| checkpoint.uuid != current.base.uuid) {
            return Err(invalid("device contains an indexed volume with a different UUID"));
        }
    }

    let mut buffer = vec![0; 4 * 1024 * 1024];
    let total = usage.allocated_ranges().map(|range| range.end - range.start).sum();
    // Flush both invalidated slots before overwriting any reachable allocation.
    // The verified source image can be installed again after an interruption.
    migration_progress::stage("Preparing target checkpoint slots");
    device.write_all_at(&[0; DATA_START as usize], 0)?;
    device.sync_all()?;
    let mut progress = Progress::new("Installing packed data", total, "bytes");
    for range in usage.allocated_ranges() {
        let mut offset = range.start;
        while offset < range.end {
            let len = (range.end - offset).min(buffer.len() as u64) as usize;
            input.read_exact_at(&mut buffer[..len], offset)?;
            device.write_all_at(&buffer[..len], offset)?;
            offset += len as u64;
            progress.advance(len as u64);
        }
    }
    progress.finish();
    migration_progress::stage("Flushing target data");
    device.sync_all()?;
    // Verify the copied data before exposing it through either slot.
    indexed_check::verify_attributes_with_progress(device, current, Some(previous),
        Some("Verifying installed data"))?;
    migration_progress::stage("Publishing target checkpoints");
    for checkpoint in [previous, current] {
        checkpoint.encode(&mut slot)?;
        device.write_all_at(&slot, checkpoint.base.slot_offset())?;
        device.sync_all()?;
    }
    if indexed_check::load_attributes(device, capacity, true)? != (current, Some(previous), false) {
        return Err(invalid("installed checkpoint readback mismatch"));
    }
    println!("Installed and verified the packed indexed volume");
    Ok(())
}

pub(super) fn run(args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let args: Vec<_> = args.collect();
    if args.as_slice() == ["--help"] {
        println!("{USAGE}");
        return Ok(());
    }
    if let [command, source, target, force, options @ ..] = args.as_slice() {
        if command == "migrate-packed" && force == "--force" {
            let recompress = match options {
                [] => false,
                [flag] if flag == "--recompress" => true,
                _ => return Err(invalid(USAGE)),
            };
            let (device, capacity) = crate::check::open_packed_device(Path::new(source))?;
            let image = Path::new(target);
            indexed_check::pack_copy(&device, capacity, image, recompress)?;
            return install_packed_image(image, &device, capacity);
        }
        if command == "install-packed" && force == "--force" && options.is_empty() {
            let (device, capacity) = crate::check::open_packed_device(Path::new(target))?;
            return install_packed_image(Path::new(source), &device, capacity);
        }
    }
    if let [command, source, output, options @ ..] = args.as_slice() {
        if command == "pack-copy" {
            let recompress = match options {
                [] => false,
                [flag] if flag == "--recompress" => true,
                _ => return Err(invalid(USAGE)),
            };
            let (file, capacity) = crate::check::open_source(Path::new(source), false)?;
            return indexed_check::pack_copy(&file, capacity, Path::new(output), recompress);
        }
    }
    if let [command, target, options @ ..] = args.as_slice() {
        if command == "verify-checkpoint" {
            let previous = match options {
                [] => false,
                [flag] if flag == "--previous" => true,
                _ => return Err(invalid(USAGE)),
            };
            let (file, capacity) = crate::check::open_source(Path::new(target), false)?;
            return indexed_check::verify_checkpoint(&file, capacity, previous);
        }
        if command == "ls" {
            let (parent, previous) = match options {
                [] => (1, false),
                [flag] if flag == "--previous" => (1, true),
                [parent] => (number(parent)?, false),
                [parent, flag] if flag == "--previous" => (number(parent)?, true),
                _ => return Err(invalid(USAGE)),
            };
            return list(Path::new(target), parent, previous);
        }
    }
    if let [command, target] = args.as_slice() {
        if command == "inspect" {
            return inspect(Path::new(target), false);
        }
        if command == "reclaim" {
            return reclaim(Path::new(target));
        }
        if command == "grow" {
            return grow(Path::new(target));
        }
        if command == "trim-image" {
            return trim(Path::new(target), false);
        }
    }
    if let [command, target, inode, options @ ..] = args.as_slice() {
        if command == "readlink" || command == "stat" || command == "inspect-file" {
            let previous = match options {
                [] => false,
                [flag] if flag == "--previous" => true,
                _ => return Err(invalid(USAGE)),
            };
            let (source, inode) = (Path::new(target), number(inode)?);
            return match command.to_str() {
                Some("stat") => stat_inode(source, inode, previous),
                Some("inspect-file") => io::stdout().lock().write_all(
                    inspect_indexed_file_at(source, inode, previous)?.as_bytes(),
                ),
                _ => read_link(source, inode, previous),
            };
        }
    }
    if let [command, target, output, options @ ..] = args.as_slice() {
        if command == "convert-copy" {
            let attributes = match options {
                [] => false,
                [option] if option == "--attribute-format" => true,
                _ => return Err(invalid(USAGE)),
            };
            let (source, capacity) = crate::check::open_source(Path::new(target), false)?;
            return indexed_check::convert_copy(&source, capacity, Path::new(output), attributes);
        }
    }
    if let [command, target, force] = args.as_slice() {
        if command == "inspect" && force == "--require-healthy" {
            return inspect(Path::new(target), true);
        }
        if command == "trim-device" && force == "--force" {
            return trim(Path::new(target), true);
        }
    }
    if let [command, target, inode, argument] = args.as_slice() {
        if command == "read-chunk" {
            return read_chunk(
                Path::new(target),
                number(inode)?,
                chunk_number(argument)?,
                false,
            );
        }
        if command == "chmod" {
            let mode = argument
                .to_str()
                .and_then(|value| u16::from_str_radix(value, 8).ok())
                .filter(|&value| value <= 0o3777)
                .ok_or_else(|| invalid("invalid octal mode"))?;
            return chmod(Path::new(target), number(inode)?, mode);
        }
    }
    if let [command, target, inode, uid, gid] = args.as_slice() {
        if command == "chown" {
            let owner = |value: &OsString, message| {
                value
                    .to_str()
                    .and_then(|value| value.parse::<u32>().ok())
                    .filter(|&id| id != u32::MAX)
                    .ok_or_else(|| invalid(message))
            };
            let (uid, gid) = (owner(uid, "invalid UID")?, owner(gid, "invalid GID")?);
            return edit_attributes(Path::new(target), number(inode)?, |inode| {
                inode.uid = uid;
                inode.gid = gid;
                Ok(())
            });
        }
    }
    if let [command, target, inode, offset, length, options @ ..] = args.as_slice() {
        if command == "read" {
            let (previous, output) = parse_options(options).ok_or_else(|| invalid(USAGE))?;
            let source = Path::new(target);
            let (inode, offset, length) = (number(inode)?, number(offset)?, number(length)?);
            return match output {
                Some(output) => publish(output, |file| {
                    read_file(source, inode, offset, length, previous, RangeOutput::Sparse(file))
                }),
                None => read_file(
                    source, inode, offset, length, previous, RangeOutput::Stream(io::stdout().lock()),
                ),
            };
        }
    }
    if let [command, target, inode, chunk, level] = args.as_slice() {
        if command == "read-chunk" && level == "--previous" {
            return read_chunk(
                Path::new(target),
                number(inode)?,
                chunk_number(chunk)?,
                true,
            );
        }
        if command == "recompress" {
            let level = match number(level)? {
                level @ (10 | 19) => level as i32,
                _ => return Err(invalid("compression level must be 10 or 19")),
            };
            return recompress(
                Path::new(target),
                number(inode)?,
                chunk_number(chunk)?,
                level,
            );
        }
    }
    let [command, target, capacity_or_force, id, source, options @ ..] = args.as_slice() else {
        return Err(invalid(USAGE));
    };
    let mut preserve_mtime = false;
    let mut disk_format = IndexedFormat::Classic;
    let mut attributes = false;
    for option in options {
        match option.to_str() {
            Some("--preserve-mtime") if !preserve_mtime => preserve_mtime = true,
            Some("--extended-format") if disk_format == IndexedFormat::Classic => {
                disk_format = IndexedFormat::Extended
            }
            Some("--packed-format") if disk_format == IndexedFormat::Classic => {
                disk_format = IndexedFormat::Packed;
                attributes = true;
            }
            Some("--attribute-format") if disk_format == IndexedFormat::Classic => {
                disk_format = IndexedFormat::Extended;
                attributes = true;
            }
            _ => return Err(invalid(USAGE)),
        }
    }
    let target = Path::new(target);
    let source = Path::new(source);
    if !source.symlink_metadata()?.is_dir() {
        return Err(invalid("indexed source must be a directory"));
    }
    let id = uuid(id)?;
    match command.to_str() {
        Some("format") => {
            let capacity = number(capacity_or_force)?;
            check_format_capacity(capacity)?;
            let parent = target
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            if parent.canonicalize()?.starts_with(source.canonicalize()?) {
                return Err(invalid(
                    "indexed image destination is inside the source tree",
                ));
            }
            publish(target, |image| {
                image.set_len(capacity)?;
                format(image, capacity, id, source, preserve_mtime, disk_format, attributes)
            })
        }
        Some("format-device") if capacity_or_force == "--force" && disk_format != IndexedFormat::Packed => {
            let (device, capacity) = open_empty_format_device(target)?;
            format(&device, capacity, id, source, preserve_mtime, disk_format, attributes)
        }
        _ => Err(invalid(USAGE)),
    }
}

fn check_format_capacity(capacity: u64) -> io::Result<()> {
    if !capacity.is_multiple_of(PAGE_SIZE as u64) {
        return Err(invalid("backing storage size must be aligned to 4096 bytes"));
    }
    if capacity < DATA_START + PAGE_SIZE as u64 {
        return Err(io::ErrorKind::StorageFull.into());
    }
    Ok(())
}

fn open_empty_format_device(device: &Path) -> io::Result<(File, u64)> {
    let (image, capacity) = crate::check::open_blank_format_device(device)?;
    check_format_capacity(capacity)?;
    Ok((image, capacity))
}

/// Check the device claim, blank checkpoint slots, and empty-volume geometry.
pub fn check_empty_format_device(device: &Path) -> io::Result<u64> {
    open_empty_format_device(device).map(|(_, capacity)| capacity)
}

/// Claim and initialize a blank device with an empty extended indexed volume.
pub fn format_empty_device(device: &Path, id: [u8; 16]) -> io::Result<()> {
    format_empty_indexed_device(device, id, false, false)
}

/// Claim and initialize a blank device with an empty attribute-capable volume.
pub fn format_empty_attribute_device(device: &Path, id: [u8; 16]) -> io::Result<()> {
    format_empty_indexed_device(device, id, true, false)
}

/// Replace the checkpoint area while holding an exclusive writable device claim.
pub fn overwrite_empty_device(device: &Path, id: [u8; 16], attributes: bool) -> io::Result<()> {
    format_empty_indexed_device(device, id, attributes, true)
}

fn format_empty_indexed_device(
    device: &Path,
    id: [u8; 16],
    attributes: bool,
    overwrite: bool,
) -> io::Result<()> {
    let (image, capacity) = if overwrite {
        let (image, capacity) = crate::check::open_format_device(device)?;
        check_format_capacity(capacity)?;
        if id == [0; 16] {
            return Err(invalid("UUID must be nonzero"));
        }
        (image, capacity)
    } else {
        open_empty_format_device(device)?
    };
    let mut tree = SourceTree::default();
    tree.inputs.push(Input {
        inode: InodeRecord {
            number: 1,
            size: 0,
            allocated: 0,
            uid: 0,
            gid: 0,
            links: 2,
            mode: 0o040755,
            atime_ns: 0,
            mtime_ns: 0,
            ctime_ns: 0,
        },
        source: None,
        target: None,
    });
    if overwrite {
        // Make the old roots unavailable before reusing their allocation area.
        image.write_all_at(&[0; DATA_START as usize], 0)?;
        image.sync_all()?;
    }
    write_image(&image, capacity, id, tree, IndexedFormat::Extended, attributes)
}

fn format(
    image: &File,
    capacity: u64,
    id: [u8; 16],
    source: &Path,
    preserve_mtime: bool,
    disk_format: IndexedFormat,
    attributes: bool,
) -> io::Result<()> {
    let mut tree = SourceTree {
        preserve_mtime,
        allow_symlinks: disk_format != IndexedFormat::Classic,
        import_attributes: attributes,
        ..SourceTree::default()
    };
    tree.collect(source)?;
    write_image(image, capacity, id, tree, disk_format, attributes)
}

fn write_image(
    image: &File,
    capacity: u64,
    id: [u8; 16],
    mut tree: SourceTree,
    disk_format: IndexedFormat,
    attributes: bool,
) -> io::Result<()> {
    let chunk_count = tree
        .inputs
        .iter()
        .filter_map(|input| input.source.as_ref())
        .flat_map(|(_, _, runs)| runs)
        .map(|run| run.end - run.start)
        .try_fold(0u64, |count, length| count.checked_add(length))
        .ok_or(io::ErrorKind::StorageFull)?;
    let extent_pages = extent_tree::pages_for_records(chunk_count);
    let mut entries: Vec<_> = tree.entries.iter().map(|input| DirectoryRecord {
        parent: input.parent,
        name: input.name.as_bytes(),
        inode: input.inode,
    }).collect();
    entries.sort_unstable_by(|a, b| (a.parent, a.name).cmp(&(b.parent, b.name)));
    let namespace_pages = namespace_pages(tree.inputs.len(), &entries)?;
    let packed_layout = disk_format == IndexedFormat::Packed;
    let alignment = if packed_layout { crate::extent_wire::PACKED_ALIGNMENT } else { PAGE_SIZE as u64 };
    let minimum_payload_pages = chunk_count.div_ceil(PAGE_SIZE as u64 / alignment);
    let minimum_pages = extent_pages
        .checked_add(minimum_payload_pages)
        .and_then(|count| count.checked_add(namespace_pages))
        .ok_or(io::ErrorKind::StorageFull)?;
    if minimum_pages > capacity.saturating_sub(DATA_START) / PAGE_SIZE as u64 {
        return Err(io::ErrorKind::StorageFull.into());
    }
    let payload_limit = capacity - namespace_pages * PAGE_SIZE as u64;
    let metadata_end = DATA_START + extent_pages * PAGE_SIZE as u64;
    let mut checkpoint = IndexedCheckpoint {
        format: disk_format,
        uuid: id,
        capacity,
        sequence: 0,
        inode_root: DATA_START,
        directory_root: 0,
        extent_root: 0,
        next_inode: tree.inputs.len() as u64 + 1,
    };
    let mut page = [0; PAGE_SIZE];
    checkpoint.encode(&mut page)?;
    let offset = Cell::new(metadata_end);
    if chunk_count != 0 {
        let buffers = RefCell::new((vec![0; CHUNK], vec![0; MAX_STORED], crate::codec::Encoder::default()));
        let records = tree
            .inputs
            .iter_mut()
            .filter_map(|input| {
                let (path, expected, runs) = input.source.as_ref()?;
                let mut source = None;
                let inode = &mut input.inode;
                let target = input.target.as_deref();
                let offset = &offset;
                let buffers = &buffers;
                Some(runs.iter().cloned().flatten().map(move |index| {
                    let base = index * CHUNK as u64;
                    let logical = (inode.size - base).min(CHUNK as u64) as usize;
                    let mut buffers = buffers.borrow_mut();
                    let (raw, packed, encoder) = &mut *buffers;
                    let (bytes, codec) = if let Some(target) = target {
                        (target, crate::disk_v2::RAW)
                    } else {
                        if source.is_none() {
                            source = Some(open_file(path, expected)?);
                        }
                        source
                            .as_ref()
                            .unwrap()
                            .read_exact_at(&mut raw[..logical], base)?;
                        encode_payload_aligned(encoder, &raw[..logical], packed, alignment)?
                    };
                    let start = offset.get();
                    let end = start
                        .checked_add((bytes.len() as u64).next_multiple_of(alignment))
                        .filter(|&end| end <= payload_limit)
                        .ok_or(io::ErrorKind::StorageFull)?;
                    image.write_all_at(bytes, start)?;
                    offset.set(end);
                    inode.allocated += end - start;
                    Ok((
                        (inode.number, index as u32),
                        Extent {
                            offset: start,
                            generation: 0,
                            stored: bytes.len() as u32,
                            logical: logical as u32,
                            visible: logical as u32,
                            codec: codec | if packed_layout { crate::extent_wire::PACKED_CODEC } else { 0 },
                            crc: crc32(bytes),
                        },
                    ))
                }))
            })
            .flatten();
        checkpoint.extent_root = extent_tree::build_with_geometry(
            DATA_START,
            metadata_end,
            crate::extent_wire::Geometry {
                packed: packed_layout,
                ..crate::extent_wire::Geometry::new(DATA_START, capacity, 0)?
            },
            records,
            |address, page| image.write_all_at(page, address),
        )?;
    }
    let inodes: Vec<_> = tree.inputs.iter().map(|input| input.inode).collect();
    offset.set(offset.get().next_multiple_of(PAGE_SIZE as u64));
    let namespace_start = offset.get();
    (checkpoint.inode_root, checkpoint.directory_root) =
        write_namespace(image, &inodes, &entries, &offset, capacity, &mut page)?;
    if offset.get() - namespace_start != namespace_pages * PAGE_SIZE as u64 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "indexed namespace size changed during format"));
    }
    let expected = IndexedCheckpoints {
        current: checkpoint,
        previous: None,
        degraded: false,
    };
    if attributes {
        let geometry = crate::extent_wire::Geometry::new(DATA_START, capacity, checkpoint.sequence)?;
        let root = write_source_attributes(image, &tree.attribute_sources, &offset, geometry, &mut page)?;
        let first = AttributeCheckpoint { base: checkpoint, root };
        indexed_check::verify_attributes(image, first, None)?;
        tree.verify_sources()?;
        let second = AttributeCheckpoint {
            base: IndexedCheckpoint { sequence: 1, ..checkpoint },
            ..first
        };
        for slot in [first, second] {
            slot.encode(&mut page)?;
            publish_slot(
                slot.base.slot_offset(),
                &page,
                |offset, page| image.write_all_at(page, offset),
                || image.sync_all(),
            ).map_err(PublishFailure::into_error)?;
        }
        if indexed_check::load_attributes(image, capacity, true)? != (second, Some(first), false) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "formatted attribute checkpoint readback mismatch",
            ));
        }
        return Ok(());
    }
    checkpoint.encode(&mut page)?;
    indexed_check::verify(image, &expected)?;
    tree.verify_sources()?;
    publish_slot(
        0,
        &page,
        |offset, page| image.write_all_at(page, offset),
        || image.sync_all(),
    )
    .map_err(PublishFailure::into_error)?;
    if indexed_check::load(image, capacity)? != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "formatted checkpoint readback mismatch",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_copy_shares_a_block_and_rejects_corrupt_payloads() {
        let scratch = crate::tests::Scratch::new();
        let source = scratch.0.join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("a"), b"first").unwrap();
        fs::write(source.join("b"), b"second").unwrap();
        std::os::unix::fs::symlink("a", source.join("link")).unwrap();
        let image = scratch.0.join("source.cfs");
        let packed = scratch.0.join("packed.cfs");
        let capacity = 32 * PAGE_SIZE as u64;
        let open = |path: &Path| File::options().read(true).write(true).open(path).unwrap();
        let input = File::options().read(true).write(true).create_new(true)
            .open(&image).unwrap();
        input.set_len(capacity).unwrap();
        format(&input, capacity, [1; 16], &source, false, IndexedFormat::Extended, true).unwrap();
        indexed_check::pack_copy(&input, capacity, &packed, false).unwrap();

        let output = open(&packed);
        let (current, previous, _) = indexed_check::load_attributes(&output, capacity, true).unwrap();
        let (_, usage) = indexed_check::verify_attributes(&output, current, previous).unwrap();
        assert_eq!(current.base.format, IndexedFormat::Packed);
        assert_eq!(usage.payload_bytes, 3 * crate::extent_wire::PACKED_ALIGNMENT);
        let extents = |file: &File, checkpoint: IndexedCheckpoint| {
            let mut extents = Vec::new();
            extent_tree::walk_with_geometry(
                checkpoint.extent_root, checkpoint.geometry().unwrap(),
                |offset, page| file.read_exact_at(page, offset),
                |_, extent| { extents.push(extent); Ok(()) },
            ).unwrap();
            extents
        };
        let installed = scratch.0.join("installed.cfs");
        fs::copy(&image, &installed).unwrap();
        let installed = open(&installed);
        install_packed_image(&packed, &installed, capacity).unwrap();
        assert_eq!(indexed_check::load_attributes(&installed, capacity, true).unwrap(),
            (current, previous, false));

        let packed_extents = extents(&output, current.base);
        assert!(packed_extents.windows(2).all(|pair| {
            pair[0].offset / PAGE_SIZE as u64 == pair[1].offset / PAGE_SIZE as u64
                && pair[0].offset + pair[0].allocated() == pair[1].offset
        }));
        output.write_all_at(b"X", packed_extents[1].offset).unwrap();
        assert!(indexed_check::verify_attributes(&output, current, previous).is_err());
        assert!(install_packed_image(&packed, &installed, capacity).is_err());
        indexed_check::verify_attributes(&installed, current, previous).unwrap();

        let (current, _, _) = indexed_check::load_attributes(&input, capacity, true).unwrap();
        input.write_all_at(b"X", extents(&input, current.base)[1].offset).unwrap();
        let rejected = scratch.0.join("rejected.cfs");
        assert!(indexed_check::pack_copy(&input, capacity, &rejected, true).is_err());
        assert!(!rejected.exists());
    }

    #[test]
    fn pack_copy_recompresses_a_small_raw_extent_without_changing_its_bytes() {
        let scratch = crate::tests::Scratch::new();
        let source = scratch.0.join("source");
        fs::create_dir(&source).unwrap();
        let data = b"CompressFS recompression fixture.\n".repeat(80);
        fs::write(source.join("file"), &data).unwrap();

        let capacity = 32 * PAGE_SIZE as u64;
        let input = File::options().read(true).write(true).create_new(true)
            .open(scratch.0.join("input.cfs")).unwrap();
        input.set_len(capacity).unwrap();
        format(&input, capacity, [1; 16], &source, false, IndexedFormat::Extended, true).unwrap();
        let read_extent = |file: &File| {
            let (current, _, _) = indexed_check::load_attributes(file, capacity, true).unwrap();
            let mut extent = None;
            extent_tree::walk_with_geometry(
                current.base.extent_root, current.base.geometry().unwrap(),
                |offset, page| file.read_exact_at(page, offset),
                |_, row| { extent = Some(row); Ok(()) },
            ).unwrap();
            extent.unwrap()
        };
        let packed = scratch.0.join("packed.cfs");
        indexed_check::pack_copy(&input, capacity, &packed, false).unwrap();
        let original = read_extent(&File::open(&packed).unwrap());
        assert!(!original.compressed());

        let recompressed = scratch.0.join("recompressed.cfs");
        indexed_check::pack_copy(&input, capacity, &recompressed, true).unwrap();
        let output = File::open(&recompressed).unwrap();
        let extent = read_extent(&output);
        assert!(extent.compressed());
        assert_eq!(extent.allocated(), crate::extent_wire::PACKED_ALIGNMENT);
        assert!(extent.allocated() < original.allocated());
        assert_eq!(extent.visible, original.visible);
        let mut frame = vec![0; extent.stored as usize];
        output.read_exact_at(&mut frame, extent.offset).unwrap();
        let mut decoded = vec![0; extent.logical as usize];
        crate::codec::decode(&frame, &mut decoded).unwrap();
        assert_eq!(decoded, data);
    }

    #[test]
    fn attribute_formatter_imports_binary_values_once_per_inode() {
        use crate::attribute_page::{AttributeLeaf, Value};
        use crate::extent_wire::Geometry;

        let scratch = crate::tests::Scratch::new();
        let source = scratch.0.join("source");
        fs::create_dir(&source).unwrap();
        let path = source.join("a");
        fs::write(&path, b"file").unwrap();
        fs::hard_link(&path, source.join("b")).unwrap();
        let set = |path: &Path, name: &std::ffi::CStr, value: &[u8]| {
            let path = CString::new(path.as_os_str().as_bytes()).unwrap();
            // SAFETY: Both strings and the exact value buffer remain live.
            let status = unsafe {
                libc::lsetxattr(path.as_ptr(), name.as_ptr(), value.as_ptr().cast(), value.len(), 0)
            };
            assert_eq!(status, 0, "{}", io::Error::last_os_error());
        };
        let large = [0x5a; 2048];
        set(&source, c"user.root", b"a\0b");
        set(&path, c"user.large", &large);
        set(&path, c"user.empty", b"");
        let image = File::options().read(true).write(true).create_new(true)
            .open(scratch.0.join("output")).unwrap();
        let capacity = 64 * 1024;
        image.set_len(capacity).unwrap();
        format(&image, capacity, [1; 16], &source, false, IndexedFormat::Extended, true).unwrap();
        let (current, previous, degraded) = indexed_check::load_attributes(&image, capacity, true).unwrap();
        assert!(!degraded);
        assert_eq!(previous.unwrap().root, current.root);
        let geometry = Geometry::new(DATA_START, capacity, current.base.sequence).unwrap();
        let mut page = [0; PAGE_SIZE];
        image.read_exact_at(&mut page, current.root).unwrap();
        let leaf = AttributeLeaf::decode(&page, current.root, geometry).unwrap();
        let rows: Vec<_> = leaf.records().collect();
        assert_eq!(rows.iter().map(|row| row.key()).collect::<Vec<_>>(),
            [(1, &b"user.root"[..]), (2, &b"user.empty"[..]), (2, &b"user.large"[..])]);
        assert_eq!(rows[0].value, Value::Inline(b"a\0b"));
        assert_eq!(rows[1].value, Value::Inline(b""));
        let mut value = [0; PAGE_SIZE];
        image.read_exact_at(&mut value, rows[2].value.external_range(geometry).unwrap().start).unwrap();
        assert_eq!(rows[2].value.verify_external(geometry, &value), Some(large.as_slice()));
        let output = scratch.0.join("output");
        drop(image);
        edit_attributes(&output, 2, |inode| {
            inode.uid = 1234;
            inode.gid = 2345;
            Ok(())
        }).unwrap();
        let image = File::open(output).unwrap();
        let (next, previous, _) = indexed_check::load_attributes(&image, capacity, true).unwrap();
        assert_eq!(previous, Some(current));
        assert_eq!(next.root, current.root);
        let updated = find_inode(&image, next.base, 2).unwrap();
        assert_eq!((updated.uid, updated.gid), (1234, 2345));
        indexed_check::verify_attributes(&image, next, previous).unwrap();
    }

    #[test]
    fn indexed_formatter_preserves_file_and_directory_mtime_on_request() {
        use std::{
            fs::FileTimes,
            time::{Duration, UNIX_EPOCH},
        };

        let scratch = crate::tests::Scratch::new();
        let source = scratch.0.join("source");
        fs::create_dir(&source).unwrap();
        let file = File::create(source.join("file")).unwrap();
        let root = File::open(&source).unwrap();
        file.set_times(FileTimes::new().set_modified(UNIX_EPOCH - Duration::from_millis(1234)))
            .unwrap();
        root.set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_millis(5678)))
            .unwrap();

        for (preserve, expected) in [(false, [0, 0]), (true, [5_678_000_000, -1_234_000_000])] {
            let target = scratch
                .0
                .join(if preserve { "preserved" } else { "default" });
            let mut args = vec![
                OsString::from("format"),
                target.clone().into_os_string(),
                OsString::from("65536"),
                OsString::from("1bfb0449885b9ae2ce530fa87a304326"),
                source.clone().into_os_string(),
            ];
            if preserve {
                args.push(OsString::from("--preserve-mtime"));
            }
            run(args.into_iter()).unwrap();
            let image = File::open(&target).unwrap();
            let checkpoint = indexed_check::load(&image, 65536).unwrap().current;
            for (index, expected) in expected.into_iter().enumerate() {
                let inode = find_inode(&image, checkpoint, index as u64 + 1).unwrap();
                assert_eq!(inode.mtime_ns, expected);
            }
            let before = find_inode(&image, checkpoint, 2).unwrap();
            chmod(&target, 2, 0o600).unwrap();
            let updated = indexed_check::load(&image, 65536).unwrap().current;
            assert_eq!(
                find_inode(&image, updated, 2).unwrap(),
                InodeRecord {
                    mode: 0o100600,
                    ..before
                }
            );
            let bytes = fs::read(&target).unwrap();
            chmod(&target, 2, 0o600).unwrap();
            assert_eq!(fs::read(&target).unwrap(), bytes);
        }
    }

    #[test]
    fn indexed_formatter_rejects_an_impossible_capacity_before_opening_payloads() {
        let scratch = crate::tests::Scratch::new();
        let source = scratch.0.join("source");
        fs::create_dir(&source).unwrap();
        let sample = source.join("sample");
        fs::write(&sample, b"payload").unwrap();
        let mut tree = SourceTree::default();
        tree.collect(&source).unwrap();
        fs::remove_file(sample).unwrap();

        let output = File::create(scratch.0.join("image.cfs")).unwrap();
        // Two slots, one extent leaf, one payload, and one inode leaf fit.
        // The directory leaf needs one more page.
        let capacity = 5 * PAGE_SIZE as u64;
        let error = write_image(&output, capacity, [1; 16], tree, IndexedFormat::Classic, false)
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert_eq!(output.metadata().unwrap().len(), 0);
    }

    #[test]
    fn indexed_formatter_detects_a_replaced_source_directory() {
        let scratch = crate::tests::Scratch::new();
        let source = scratch.0.join("source");
        fs::create_dir(&source).unwrap();

        let mut tree = SourceTree::default();
        tree.collect(&source).unwrap();
        tree.verify_sources().unwrap();

        // Retain the old directory so the new one cannot reuse its inode.
        fs::rename(&source, scratch.0.join("original")).unwrap();
        fs::create_dir(&source).unwrap();
        let error = tree.verify_sources().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("changed during format"));
    }

    #[test]
    fn indexed_formatter_keeps_depth_first_order_in_deep_trees() {
        let scratch = crate::tests::Scratch::new();
        let source = scratch.0.join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("z"), b"last").unwrap();
        let mut deep = source.clone();
        for _ in 0..256 {
            deep.push("a");
            fs::create_dir(&deep).unwrap();
        }
        fs::write(deep.join("file"), b"first").unwrap();

        let image = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(scratch.0.join("image"))
            .unwrap();
        let capacity = 1024 * 1024;
        image.set_len(capacity).unwrap();
        format(&image, capacity, [1; 16], &source, false, IndexedFormat::Classic, false).unwrap();
        let checkpoint = indexed_check::load(&image, capacity).unwrap().current;
        assert_eq!(find_inode(&image, checkpoint, 258).unwrap().size, 5);
        assert_eq!(find_inode(&image, checkpoint, 259).unwrap().size, 4);
    }
}
