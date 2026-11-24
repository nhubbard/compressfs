// SPDX-License-Identifier: GPL-2.0-only

use crate::{
    directory_page::{DirectoryLeaf, DirectoryRecord},
    extent_tree::{self, Extent, PAGE_SIZE},
    format::{crc32, CHUNK, MAX_STORED},
    indexed_checkpoint::IndexedCheckpoint,
    inode_page::{InodeLeaf, InodeRecord, MAX_RECORDS},
    invalid,
    paged_image::{encode_payload, mapped_chunks},
    paged_wire::DATA_START,
    publish, same_source,
    writable::{number, uuid},
};
use std::{
    cell::Cell,
    ffi::{OsStr, OsString},
    fs::{self, File, Metadata, OpenOptions},
    io,
    ops::Range,
    os::unix::{
        ffi::OsStrExt,
        fs::{FileExt, MetadataExt, OpenOptionsExt},
    },
    path::Path,
};

const USAGE: &str = "Usage: mkcompressfs --indexed format IMAGE CAPACITY UUID SOURCE_DIRECTORY";

struct Input {
    inode: InodeRecord,
    parent: u64,
    name: OsString,
    source: Option<(File, Metadata, Vec<Range<u64>>)>,
}

fn collect(path: &Path, parent: u64, name: &OsStr, inputs: &mut Vec<Input>) -> io::Result<()> {
    if inputs.len() == MAX_RECORDS {
        return Err(invalid("source exceeds one indexed inode leaf"));
    }
    let metadata = path.symlink_metadata()?;
    let directory = metadata.is_dir();
    if !directory && !metadata.is_file() {
        return Err(invalid(
            "indexed source entries must be regular files or directories",
        ));
    }
    let inode_number = inputs.len() as u64 + 1;
    let inode = InodeRecord {
        number: inode_number,
        mode: (metadata.mode() & 0o170777) as u16,
        uid: metadata.uid(),
        gid: metadata.gid(),
        links: if directory { 2 } else { 1 },
        size: if directory { 0 } else { metadata.len() },
        allocated: 0,
    };
    let source = if directory {
        None
    } else {
        if inode.size > crate::disk_v2::MAX_SIZE {
            return Err(invalid("input exceeds the indexed file size limit"));
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        if !same_source(&metadata, &file.metadata()?) {
            return Err(invalid("indexed input changed while opening"));
        }
        let mapped = mapped_chunks(&file, inode.size)?;
        Some((file, metadata, mapped))
    };
    inputs.push(Input {
        inode,
        parent,
        name: name.to_owned(),
        source,
    });
    if directory {
        let mut entries = Vec::new();
        for entry in fs::read_dir(path)? {
            if entries.len() == MAX_RECORDS - inputs.len() {
                return Err(invalid("source exceeds one indexed inode leaf"));
            }
            entries.push(entry?);
        }
        entries.sort_unstable_by_key(|entry| entry.file_name());
        for entry in entries {
            let child = inputs.len();
            collect(&entry.path(), inode_number, &entry.file_name(), inputs)?;
            if inputs[child].source.is_none() {
                inputs[(inode_number - 1) as usize].inode.links += 1;
            }
        }
    }
    Ok(())
}

pub(super) fn run(args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let args: Vec<_> = args.collect();
    if args.as_slice() == ["--help"] {
        println!("{USAGE}");
        return Ok(());
    }
    let [command, output, capacity, id, source] = args.as_slice() else {
        return Err(invalid(USAGE));
    };
    if command != "format" || !Path::new(source).symlink_metadata()?.is_dir() {
        return Err(invalid(USAGE));
    }
    let capacity = number(capacity)?;
    let mut inputs = Vec::new();
    collect(Path::new(source), 0, OsStr::new(""), &mut inputs)?;
    let inode_root = DATA_START;
    let directory_root = if inputs.len() > 1 {
        DATA_START + PAGE_SIZE as u64
    } else {
        0
    };
    let extent_start = inode_root + PAGE_SIZE as u64 * (1 + u64::from(directory_root != 0));
    let chunk_count = inputs
        .iter()
        .filter_map(|input| input.source.as_ref())
        .flat_map(|(_, _, runs)| runs)
        .map(|run| run.end - run.start)
        .sum();
    let metadata_end =
        extent_start + extent_tree::pages_for_records(chunk_count) * PAGE_SIZE as u64;
    if metadata_end > capacity {
        return Err(io::ErrorKind::StorageFull.into());
    }
    let mut checkpoint = IndexedCheckpoint {
        uuid: uuid(id)?,
        capacity,
        sequence: 0,
        inode_root,
        directory_root,
        extent_root: 0,
        next_inode: inputs.len() as u64 + 1,
    };
    let mut page = [0; PAGE_SIZE];
    checkpoint.encode(&mut page)?;
    publish(Path::new(output), |image| {
        image.set_len(capacity)?;
        if directory_root != 0 {
            let mut entries: Vec<_> = inputs[1..]
                .iter()
                .map(|input| DirectoryRecord {
                    parent: input.parent,
                    name: input.name.as_bytes(),
                    inode: input.inode.number,
                })
                .collect();
            entries.sort_unstable_by(|a, b| (a.parent, a.name).cmp(&(b.parent, b.name)));
            DirectoryLeaf::encode(&mut page, directory_root, DATA_START, capacity, &entries)
                .map_err(|_| invalid("source namespace exceeds one directory leaf"))?;
            image.write_all_at(&page, directory_root)?;
        }
        if chunk_count != 0 {
            let offset = Cell::new(metadata_end);
            let records = inputs
                .iter_mut()
                .filter_map(|input| {
                    let (source, _, runs) = input.source.as_ref()?;
                    let inode = &mut input.inode;
                    let offset = &offset;
                    let image = &*image;
                    let mut raw = vec![0; CHUNK];
                    let mut packed = vec![0; MAX_STORED];
                    Some(runs.iter().cloned().flatten().map(move |index| {
                        let base = index * CHUNK as u64;
                        let logical = (inode.size - base).min(CHUNK as u64) as usize;
                        source.read_exact_at(&mut raw[..logical], base)?;
                        let (bytes, codec) = encode_payload(&raw[..logical], &mut packed)?;
                        let start = offset.get();
                        let end = start
                            .checked_add(crate::disk_v2::blocks(bytes.len() as u64))
                            .filter(|&end| end <= capacity)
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
                                codec,
                                crc: crc32(bytes),
                            },
                        ))
                    }))
                })
                .flatten();
            checkpoint.extent_root = extent_tree::build(
                extent_start,
                metadata_end,
                DATA_START,
                capacity,
                0,
                records,
                |address, page| image.write_all_at(page, address),
            )?;
        }
        for input in &inputs {
            if let Some((file, expected, _)) = &input.source {
                if !same_source(expected, &file.metadata()?) {
                    return Err(invalid("indexed input changed during format"));
                }
            }
        }
        let inodes: Vec<_> = inputs.iter().map(|input| input.inode).collect();
        InodeLeaf::encode(&mut page, inode_root, DATA_START, capacity, &inodes)
            .map_err(|_| invalid("invalid formatted inode leaf"))?;
        image.write_all_at(&page, inode_root)?;
        image.sync_all()?;
        checkpoint.encode(&mut page)?;
        image.write_all_at(&page, 0)?;
        image.sync_all()?;
        if crate::indexed_check::check(image, capacity)? != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "formatted checkpoint failed verification",
            ));
        }
        Ok(())
    })
}
