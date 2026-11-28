// SPDX-License-Identifier: GPL-2.0-only

use crate::{
    codec,
    extent_tree::{self, Extent, PAGE_SIZE},
    format::{crc32, CHUNK, MAX_STORED},
    invalid,
    paged_checkpoint::{Checkpoint, CheckpointSet, Inode, DATA_START},
    publish,
    range_output::{parse_options, read_range, verify_range_metadata, RangeOutput},
    same_source,
    writable::{number, uuid},
    LEVEL,
};
use std::{
    ffi::OsString,
    fs::{File, OpenOptions},
    io::{self, Write},
    ops::Range,
    os::unix::{
        ffi::OsStrExt,
        fs::{FileExt, OpenOptionsExt},
        io::AsRawFd,
    },
    path::Path,
};

const USAGE: &str = "Usage: mkcompressfs --paged format IMAGE CAPACITY UUID [SOURCE]\n       mkcompressfs --paged format-device DEVICE --force UUID [SOURCE]\n       mkcompressfs --paged inspect IMAGE\n       mkcompressfs --paged grow SOURCE\n       mkcompressfs --paged reclaim SOURCE\n       mkcompressfs --paged remove SOURCE NAME\n       mkcompressfs --paged trim-image IMAGE\n       mkcompressfs --paged trim-device DEVICE --force\n       mkcompressfs --paged grow-copy IMAGE OUTPUT CAPACITY\n       mkcompressfs --paged read IMAGE NAME OFFSET LENGTH [--previous] [--output FILE]\n       mkcompressfs --paged read-chunk IMAGE INODE CHUNK [--previous]\n       mkcompressfs --paged overwrite-chunk IMAGE NAME CHUNK SOURCE\n       mkcompressfs --paged recompress IMAGE NAME CHUNK LEVEL";

pub(super) fn run(args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let args: Vec<_> = args.collect();
    if args.as_slice() == ["--help"] {
        println!("{USAGE}");
        return Ok(());
    }
    if let [command, image] = args.as_slice() {
        match command.to_str() {
            Some("inspect") => return inspect(Path::new(image)),
            Some("grow") => return grow(Path::new(image)),
            Some("reclaim") => return reclaim(Path::new(image)),
            Some("trim-image") => return trim(Path::new(image), false),
            _ => {}
        }
    }
    if let [command, image, output, capacity] = args.as_slice() {
        if command == "grow-copy" {
            return grow_copy(Path::new(image), Path::new(output), number(capacity)?);
        }
    }
    if let [command, target, argument] = args.as_slice() {
        match command.to_str() {
            Some("trim-device") if argument == "--force" => {
                return trim(Path::new(target), true);
            }
            Some("remove") => return remove(Path::new(target), argument.as_bytes()),
            _ => {}
        }
    }
    if let [command, image, name, chunk, argument] = args.as_slice() {
        let change = match command.to_str() {
            Some("overwrite-chunk") => Some(ChunkChange::Overwrite(Path::new(argument))),
            Some("recompress") => {
                let level = match number(argument)? {
                    level @ (10 | 19) => level as i32,
                    _ => return Err(invalid("compression level must be 10 or 19")),
                };
                Some(ChunkChange::Recompress(level))
            }
            _ => None,
        };
        if let Some(change) = change {
            let chunk =
                u32::try_from(number(chunk)?).map_err(|_| invalid("chunk number exceeds u32"))?;
            return update_chunk(Path::new(image), name.as_bytes(), chunk, change);
        }
    }
    if let [command, image, name, offset, length, options @ ..] = args.as_slice() {
        if command == "read" {
            let image = Path::new(image);
            let name = name.as_bytes();
            let (offset, length) = (number(offset)?, number(length)?);
            let (previous, output) = parse_options(options).ok_or_else(|| invalid(USAGE))?;
            return match output {
                None => read_file(
                    image, name, offset, length, previous, RangeOutput::Stream(io::stdout().lock()),
                ),
                Some(output) => publish(output, |file| {
                    read_file(image, name, offset, length, previous, RangeOutput::Sparse(file))
                }),
            };
        }
    }
    if let [command, image, inode, chunk, options @ ..] = args.as_slice() {
        if command == "read-chunk" {
            let previous = match options {
                [] => false,
                [flag] if flag == "--previous" => true,
                _ => return Err(invalid(USAGE)),
            };
            let inode = number(inode)?;
            let chunk =
                u32::try_from(number(chunk)?).map_err(|_| invalid("chunk number exceeds u32"))?;
            if inode == 0 {
                return Err(invalid("inode number must be positive"));
            }
            return read_chunk(Path::new(image), (inode, chunk), previous);
        }
    }
    let [command, target, capacity_or_force, id, source @ ..] = args.as_slice() else {
        return Err(invalid(USAGE));
    };
    if source.len() > 1 {
        return Err(invalid(USAGE));
    }
    let target = Path::new(target);
    let source = source.first().map(Path::new);
    let id = uuid(id)?;
    match command.to_str() {
        Some("format") => {
            let capacity = number(capacity_or_force)?;
            publish(target, |file| {
                file.set_len(capacity)?;
                format(file, capacity, id, source)
            })
        }
        Some("format-device") if capacity_or_force == "--force" => {
            let (file, capacity) = crate::check::open_blank_format_device(target)?;
            format(&file, capacity, id, source)
        }
        _ => Err(invalid(USAGE)),
    }
}

fn format(file: &File, capacity: u64, uuid: [u8; 16], source: Option<&Path>) -> io::Result<()> {
    let mut checkpoint = Checkpoint {
        uuid,
        capacity,
        sequence: 0,
        extent_root: 0,
        inode: None,
        extent_pages: Some(0),
    };
    checkpoint.validate(capacity)?;
    if let Some(source) = source {
        let (root, inode, pages) = write_source(file, source, capacity)?;
        checkpoint.extent_root = root;
        checkpoint.inode = Some(inode);
        checkpoint.extent_pages = Some(pages);
    }
    let read = |offset, page: &mut [u8; PAGE_SIZE]| file.read_exact_at(page, offset);
    let mut packed = vec![0; MAX_STORED];
    let mut decoded = vec![0; CHUNK];
    file.sync_all()?;
    extent_tree::verify_formatted(&checkpoint, read, |extent| {
        crate::check::read_paged_payload(file, extent, &mut packed, &mut decoded)
    })?;
    file.write_all_at(&checkpoint.encode()?, 0)?;
    file.sync_all()?;
    let opened = CheckpointSet::open(capacity, read)?;
    if opened.current() != &checkpoint || opened.previous().is_some() || opened.degraded() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected paged checkpoint after format",
        ));
    }
    Ok(())
}

fn grow(path: &Path) -> io::Result<()> {
    let (file, capacity) = crate::check::open_source(path, true)?;
    if !capacity.is_multiple_of(PAGE_SIZE as u64) {
        return Err(invalid(
            "backing storage size must be aligned to 4096 bytes",
        ));
    }
    let read = |offset, page: &mut [u8; PAGE_SIZE]| file.read_exact_at(page, offset);
    let checkpoints = CheckpointSet::open(capacity, read)?;
    if checkpoints.degraded() {
        return Err(invalid("repair paged checkpoints before growing"));
    }
    crate::check::verify_paged(&file, &checkpoints)?;
    let current = *checkpoints.current();
    if capacity == current.capacity {
        println!("Paged filesystem already uses {capacity} bytes");
        return Ok(());
    }
    publish_successor(
        &file,
        capacity,
        current,
        Checkpoint {
            capacity,
            ..current
        },
    )?;
    println!("Grew paged filesystem to {capacity} bytes");
    Ok(())
}

fn reclaim(path: &Path) -> io::Result<()> {
    let (file, capacity) = crate::check::open_source(path, true)?;
    let checkpoints =
        CheckpointSet::open(capacity, |offset, page| file.read_exact_at(page, offset))?;
    if checkpoints.degraded() {
        return Err(invalid("repair paged checkpoints before reclaiming"));
    }
    let usage = crate::check::verify_paged_allocations(&file, &checkpoints)?;
    let current = *checkpoints.current();
    if current.inode.is_some_and(|inode| inode.orphan) {
        let empty = Checkpoint {
            inode: None,
            extent_root: 0,
            ..current
        };
        publish_successor(&file, capacity, current, empty)?;
        println!("Retired the paged orphan; its blocks remain in the previous checkpoint");
        return Ok(());
    }
    let released = if checkpoints.previous().is_some() {
        let metadata = (usage.nodes - usage.nodes_per_root[1]) * PAGE_SIZE as u64;
        metadata + (usage.payload_bytes - usage.payload_per_root[1].allocated)
    } else {
        0
    };
    if released > 0 {
        publish_successor(&file, capacity, current, current)?;
    }
    println!("Reclaimed {released} bytes from the older paged checkpoint");
    Ok(())
}

fn remove(path: &Path, name: &[u8]) -> io::Result<()> {
    let (file, capacity) = crate::check::open_source(path, true)?;
    let checkpoints =
        CheckpointSet::open(capacity, |offset, page| file.read_exact_at(page, offset))?;
    if checkpoints.degraded() {
        return Err(invalid("repair paged checkpoints before removing a file"));
    }
    let current = *checkpoints.current();
    if current
        .linked_inode()
        .is_none_or(|inode| inode.name() != name)
    {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "paged file not found",
        ));
    }
    crate::check::verify_paged(&file, &checkpoints)?;
    let empty = Checkpoint {
        inode: None,
        extent_root: 0,
        ..current
    };
    publish_successor(&file, capacity, current, empty)
}

fn trim(path: &Path, device: bool) -> io::Result<()> {
    let (file, capacity) = if device {
        crate::check::open_block_device(path, true)?
    } else {
        crate::writable::open_image(path, true)?
    };
    let checkpoints =
        CheckpointSet::open(capacity, |offset, page| file.read_exact_at(page, offset))?;
    if checkpoints.degraded() {
        return Err(invalid("repair paged checkpoints before trimming"));
    }
    let usage = crate::check::verify_paged_allocations(&file, &checkpoints)?;
    let mut trimmed = 0;
    for gap in usage.free_ranges(DATA_START, checkpoints.current().capacity) {
        let length = gap.end - gap.start;
        if device {
            crate::writable::discard_device_range(&file, gap.start, length)?;
        } else {
            crate::writable::punch_image_range(&file, gap.start, length)?;
        }
        trimmed += length;
    }
    file.sync_all()?;
    let target = if device { "device" } else { "image" };
    println!("Trimmed {trimmed} free paged {target} bytes");
    Ok(())
}

fn publish_successor(
    file: &File,
    device_capacity: u64,
    current: Checkpoint,
    proposed: Checkpoint,
) -> io::Result<()> {
    let successor = Checkpoint {
        sequence: current
            .sequence
            .checked_add(1)
            .ok_or_else(|| invalid("paged checkpoint sequence exhausted"))?,
        extent_pages: None,
        ..proposed
    };
    crate::paged_checkpoint::publish_checkpoint(
        &successor,
        |offset, page| file.write_all_at(page, offset),
        || file.sync_all(),
    )?;
    let reopened = CheckpointSet::open(device_capacity, |offset, page| {
        file.read_exact_at(page, offset)
    })?;
    if reopened.current() != &successor || reopened.previous() != Some(&current) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "paged successor checkpoint readback mismatch",
        ));
    }
    crate::check::verify_paged(file, &reopened)?;
    Ok(())
}

fn grow_copy(image: &Path, output: &Path, new_capacity: u64) -> io::Result<()> {
    let (file, capacity) = crate::check::open_source(image, false)?;
    let checkpoints =
        CheckpointSet::open(capacity, |offset, page| file.read_exact_at(page, offset))?;
    if checkpoints.degraded() {
        return Err(invalid("repair paged checkpoints before growing"));
    }
    let current = *checkpoints.current();
    if new_capacity <= current.capacity || !new_capacity.is_multiple_of(PAGE_SIZE as u64) {
        return Err(invalid(
            "new capacity must be larger and aligned to 4096 bytes",
        ));
    }
    crate::check::publish_paged_copy(
        &file,
        &checkpoints,
        output,
        checkpoints.previous().map(|previous| Checkpoint {
            capacity: new_capacity,
            ..*previous
        }),
        Checkpoint {
            capacity: new_capacity,
            ..current
        },
    )
}

fn inspect(image: &Path) -> io::Result<()> {
    let (file, capacity) = crate::check::open_source(image, false)?;
    let read = |offset, page: &mut [u8; PAGE_SIZE]| file.read_exact_at(page, offset);
    let checkpoints = CheckpointSet::open(capacity, read)?;
    let usage = checkpoints.verify_extents(read, |_| Ok(()))?;
    let current = checkpoints.current();
    let uuid: String = current
        .uuid
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let metadata_bytes = usage.nodes * PAGE_SIZE as u64;
    let growable = if !checkpoints.degraded() && capacity.is_multiple_of(PAGE_SIZE as u64) {
        capacity - current.capacity
    } else {
        0
    };
    println!(
        "volume_uuid={uuid}\nsequence={}\ncheckpoint_roots={}\ncheckpoint_degraded={}\nfilesystem_bytes={}\nbacking_device_bytes={capacity}\ngrowable_bytes={growable}\nextent_metadata_bytes={metadata_bytes}\nretained_payload_bytes={}",
        current.sequence,
        1 + u8::from(checkpoints.previous().is_some()),
        u8::from(checkpoints.degraded()),
        current.capacity,
        usage.payload_bytes,
    );
    let current_root = usize::from(checkpoints.previous().is_some());
    let payload = usage.payload_per_root[current_root];
    if current.inode.is_some_and(|inode| inode.orphan) {
        println!("orphan_inode=1");
    }
    let logical = current.inode.map_or(0, |inode| inode.size);
    println!(
        "logical_bytes={logical}\nmapped_bytes={}\nstored_bytes={}\nallocated_bytes={}\nraw_extents={}\nzstd_extents={}\nretained_only_bytes={}",
        payload.mapped, payload.stored, payload.allocated, payload.raw, payload.zstd,
        usage.payload_bytes - payload.allocated,
    );
    if !checkpoints.degraded() {
        let current_metadata = usage.nodes_per_root[current_root] * PAGE_SIZE as u64;
        let retained_metadata = metadata_bytes - current_metadata;
        let free = current.capacity - DATA_START - metadata_bytes - usage.payload_bytes;
        let (ranges, largest) = usage
            .free_ranges(DATA_START, current.capacity)
            .fold((0, 0), |(count, largest), gap| {
                (count + 1, largest.max(gap.end - gap.start))
            });
        println!("free_data_bytes={free}\nfree_data_ranges={ranges}\nlargest_free_data_range_bytes={largest}");
        println!(
            "metadata_allocated_bytes={current_metadata}\nretained_metadata_bytes={retained_metadata}\ncheckpoint_slot_bytes={DATA_START}"
        );
    }
    Ok(())
}

fn read_chunk(image: &Path, key: extent_tree::Key, previous: bool) -> io::Result<()> {
    let (file, capacity) = crate::check::open_source(image, false)?;
    let read = |offset, page: &mut [u8; PAGE_SIZE]| file.read_exact_at(page, offset);
    let checkpoints = open_recovery_checkpoints(capacity, read)?;
    let mut packed = vec![0; MAX_STORED];
    let mut output = vec![0; CHUNK];
    let mut decoder = codec::Decoder::default();
    let (_, visible) = recovery_checkpoint(&checkpoints, previous, |checkpoint| {
        let extent = checkpoint.lookup(key, read)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "no mapped extent for this chunk")
        })?;
        crate::check::read_paged_payload_with_decoder(
            &file, extent, &mut packed, &mut output, &mut decoder,
        )?;
        Ok(extent.visible as usize)
    })?;
    let mut stdout = io::stdout().lock();
    stdout.write_all(&output[..visible])?;
    stdout.flush()
}

fn open_recovery_checkpoints(
    capacity: u64,
    read: impl FnMut(u64, &mut [u8; PAGE_SIZE]) -> io::Result<()>,
) -> io::Result<CheckpointSet> {
    let (checkpoints, unreadable) = CheckpointSet::open_for_recovery(capacity, read)?;
    if let Some(slot) = unreadable {
        eprintln!("paged checkpoint slot {slot} could not be read");
    }
    Ok(checkpoints)
}

fn recovery_checkpoint<T>(
    checkpoints: &CheckpointSet,
    previous: bool,
    mut probe: impl FnMut(&Checkpoint) -> io::Result<T>,
) -> io::Result<(&Checkpoint, T)> {
    if previous {
        let checkpoint = checkpoints.previous().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "no previous paged checkpoint")
        })?;
        return Ok((checkpoint, probe(checkpoint)?));
    }
    let current = checkpoints.current();
    let result = match probe(current) {
        Ok(result) => result,
        Err(error) if crate::check::is_paged_damage(&error) => {
            let Some(older) = checkpoints.previous() else {
                return Err(error);
            };
            let result = probe(older)?;
            eprintln!("paged checkpoint {} failed read verification: {error}", current.sequence);
            eprintln!("reading paged data from surviving checkpoint {}", older.sequence);
            return Ok((older, result));
        }
        Err(error) => return Err(error),
    };
    if checkpoints.degraded() {
        eprintln!("reading paged data from surviving checkpoint {}", current.sequence);
    }
    Ok((current, result))
}

fn read_file(
    image: &Path,
    name: &[u8],
    offset: u64,
    length: u64,
    previous: bool,
    output: RangeOutput<'_>,
) -> io::Result<()> {
    let (file, capacity) = crate::check::open_source(image, false)?;
    let read = |offset, page: &mut [u8; PAGE_SIZE]| file.read_exact_at(page, offset);
    let checkpoints = open_recovery_checkpoints(capacity, read)?;
    let range = offset..offset.saturating_add(length);
    let (checkpoint, (size, geometry)) = recovery_checkpoint(&checkpoints, previous, |checkpoint| {
        let inode = checkpoint
            .linked_inode()
            .filter(|inode| inode.name() == name)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "paged file not found"))?;
        let geometry = crate::extent_wire::Geometry::new(
            DATA_START, checkpoint.capacity, checkpoint.sequence,
        )?;
        // Check only the requested metadata before any bytes are written.
        if !previous && checkpoints.previous().is_some() {
            verify_range_metadata(&file, checkpoint.extent_root, geometry, 1, inode.size, range.clone())?;
        }
        Ok((inode.size, geometry))
    })?;
    read_range(&file, checkpoint.extent_root, geometry, 1, size, range, output)
}

enum ChunkChange<'a> {
    Overwrite(&'a Path),
    Recompress(i32),
}

fn update_chunk(image: &Path, name: &[u8], chunk: u32, change: ChunkChange<'_>) -> io::Result<()> {
    let (file, capacity) = crate::writable::open_image(image, true)?;
    let read = |offset, page: &mut [u8; PAGE_SIZE]| file.read_exact_at(page, offset);
    let checkpoints = CheckpointSet::open(capacity, read)?;
    if checkpoints.degraded() {
        return Err(invalid("repair paged checkpoints before updating chunks"));
    }
    let current = checkpoints.current();
    let mut inode = current
        .linked_inode()
        .copied()
        .filter(|inode| inode.name() == name)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "paged file not found"))?;
    let key = (1, chunk);
    let old = current.lookup(key, read)?.ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "no mapped extent for this chunk")
    })?;
    let old_blocks = crate::disk_v2::blocks(u64::from(old.stored));
    let mut packed = vec![0; MAX_STORED];
    let mut bytes;
    let (bytes, codec) = match change {
        ChunkChange::Overwrite(input) => {
            bytes = read_replacement(input, old.visible)?;
            encode_payload(&mut codec::Encoder::default(), &bytes, &mut packed)?
        }
        ChunkChange::Recompress(level) => {
            bytes = vec![0; CHUNK];
            crate::check::read_paged_payload(&file, old, &mut packed, &mut bytes)?;
            if old_blocks == PAGE_SIZE as u64 {
                println!("Paged extent already occupies one allocation block");
                return Ok(());
            }
            let stored = codec::encode_into(&bytes[..old.visible as usize], &mut packed, level)?;
            if crate::disk_v2::blocks(stored as u64) >= old_blocks {
                println!("Paged recompression would not free an allocation block");
                return Ok(());
            }
            (&packed[..stored], crate::disk_v2::ZSTD)
        }
    };
    let sequence = current
        .sequence
        .checked_add(1)
        .ok_or_else(|| invalid("paged checkpoint sequence exhausted"))?;
    let usage = checkpoints.verify_extents(read, |_| Ok(()))?;
    let path_pages = extent_tree::replacement_path_pages(current, read)?;
    let payload_bytes = crate::disk_v2::blocks(bytes.len() as u64);
    let reservation = crate::extent_wire::Reservation::plan(
        usage.free_ranges(DATA_START, current.capacity),
        payload_bytes,
        path_pages,
    )
    .ok_or(io::ErrorKind::StorageFull)?;
    let offset = reservation.payload_range().start;
    let replacement = Extent {
        offset,
        generation: sequence,
        stored: bytes.len() as u32,
        logical: old.visible,
        visible: old.visible,
        codec,
        crc: crc32(bytes),
    };
    if let Some(allocated) = &mut inode.allocated_bytes {
        *allocated = *allocated - old_blocks + payload_bytes;
    }

    file.write_all_at(bytes, offset)?;
    let extent_root = extent_tree::replace_extent(
        current,
        key,
        replacement,
        reservation.metadata(),
        read,
        |offset, page| file.write_all_at(page, offset),
    )?;
    let next = Checkpoint {
        extent_root,
        sequence,
        inode: Some(inode),
        extent_pages: None,
        ..*current
    };
    crate::paged_checkpoint::publish_checkpoint(
        &next,
        |offset, page| file.write_all_at(page, offset),
        || file.sync_all(),
    )?;
    let reopened = CheckpointSet::open(capacity, read)?;
    if reopened.current() != &next
        || reopened.previous() != Some(current)
        || reopened.current().lookup(key, read)? != Some(replacement)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "paged chunk update readback mismatch",
        ));
    }
    let mut stored = vec![0; bytes.len()];
    file.read_exact_at(&mut stored, offset)?;
    if stored != bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "paged chunk payload readback mismatch",
        ));
    }
    Ok(())
}

fn read_replacement(input: &Path, visible: u32) -> io::Result<Vec<u8>> {
    let source = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(input)?;
    let expected = source.metadata()?;
    if !expected.is_file() || expected.len() != u64::from(visible) {
        return Err(invalid(
            "replacement must be a regular file matching the visible chunk length",
        ));
    }
    let mut bytes = vec![0; visible as usize];
    source.read_exact_at(&mut bytes, 0)?;
    if !same_source(&expected, &source.metadata()?) {
        return Err(invalid("replacement changed while reading"));
    }
    Ok(bytes)
}

fn write_source(image: &File, path: &Path, capacity: u64) -> io::Result<(u64, Inode, u64)> {
    let expected = path.metadata()?;
    let name = path
        .file_name()
        .ok_or_else(|| invalid("source has no filename"))?;
    let mut inode = Inode::new(name.as_bytes(), expected.len())?;
    let source = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !same_source(&expected, &source.metadata()?) {
        return Err(invalid("input is not a stable regular file"));
    }
    let chunks = expected.len().div_ceil(CHUNK as u64);
    if chunks > u64::from(u32::MAX) + 1 {
        return Err(invalid("input exceeds the paged chunk number range"));
    }
    let mapped = mapped_chunks(&source, expected.len())?;
    let mapped_count = mapped.iter().map(|run| run.end - run.start).sum();
    let pages = extent_tree::pages_for_records(mapped_count);
    let metadata_end = DATA_START + pages * PAGE_SIZE as u64;
    if metadata_end > capacity {
        return Err(io::ErrorKind::StorageFull.into());
    }
    let mut offset = metadata_end;
    let mut raw = vec![0; CHUNK];
    let mut packed = vec![0; MAX_STORED];
    let mut encoder = codec::Encoder::default();
    let records = mapped.into_iter().flatten().map(|index| {
        let base = index * CHUNK as u64;
        let logical = (expected.len() - base).min(CHUNK as u64) as usize;
        source.read_exact_at(&mut raw[..logical], base)?;
        let (bytes, codec) = encode_payload(&mut encoder, &raw[..logical], &mut packed)?;
        let end = offset
            .checked_add(crate::disk_v2::blocks(bytes.len() as u64))
            .filter(|&end| end <= capacity)
            .ok_or(io::ErrorKind::StorageFull)?;
        image.write_all_at(bytes, offset)?;
        let extent = Extent {
            offset,
            generation: 0,
            stored: bytes.len() as u32,
            logical: logical as u32,
            visible: logical as u32,
            codec,
            crc: crc32(bytes),
        };
        offset = end;
        Ok(((1, index as u32), extent))
    });
    let root = extent_tree::build(
        DATA_START,
        metadata_end,
        DATA_START,
        capacity,
        0,
        records,
        |offset, page| image.write_all_at(page, offset),
    )?;
    if source.read_at(&mut raw[..1], expected.len())? != 0
        || !same_source(&expected, &source.metadata()?)
    {
        return Err(invalid("input changed while reading"));
    }
    inode.allocated_bytes = Some(offset - metadata_end);
    Ok((root, inode, pages))
}

pub(super) fn encode_payload<'a>(
    encoder: &mut codec::Encoder,
    raw: &'a [u8],
    packed: &'a mut [u8],
) -> io::Result<(&'a [u8], u32)> {
    encode_payload_aligned(encoder, raw, packed, PAGE_SIZE as u64)
}

pub(super) fn encode_payload_aligned<'a>(
    encoder: &mut codec::Encoder,
    raw: &'a [u8],
    packed: &'a mut [u8],
    alignment: u64,
) -> io::Result<(&'a [u8], u32)> {
    use crate::disk_v2::{RAW, ZSTD};
    // The raw payload already occupies the minimum allocation.
    if raw.len() as u64 <= alignment {
        return Ok((raw, RAW));
    }
    let stored = encoder.encode_into(raw, packed, LEVEL)?;
    if (stored as u64).next_multiple_of(alignment) < (raw.len() as u64).next_multiple_of(alignment) {
        Ok((&packed[..stored], ZSTD))
    } else {
        Ok((raw, RAW))
    }
}

pub(super) fn mapped_chunks(source: &File, size: u64) -> io::Result<Vec<Range<u64>>> {
    let seek = |offset, mode| {
        // SAFETY: The descriptor is live and the source size fits a signed offset.
        let position = unsafe { libc::lseek(source.as_raw_fd(), offset as libc::off_t, mode) };
        if position < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(position as u64)
        }
    };
    let unsupported =
        |error: &io::Error| matches!(error.raw_os_error(), Some(libc::EINVAL | libc::EOPNOTSUPP));
    let dense = || std::iter::once(0..size.div_ceil(CHUNK as u64)).collect();
    let mut runs = Vec::new();
    let mut position = 0;
    while position < size {
        let data = match seek(position, libc::SEEK_DATA) {
            Ok(data) if data >= size => break,
            Ok(data) if data >= position => data,
            Ok(_) => return Err(invalid("source returned a backwards data offset")),
            Err(error) if error.raw_os_error() == Some(libc::ENXIO) => break,
            Err(error) if unsupported(&error) => return Ok(dense()),
            Err(error) => return Err(error),
        };
        let hole = match seek(data, libc::SEEK_HOLE) {
            Ok(hole) if hole > data => hole.min(size),
            Ok(_) => return Err(invalid("source returned an empty data range")),
            Err(error) if unsupported(&error) => return Ok(dense()),
            Err(error) => return Err(error),
        };
        let end = hole.div_ceil(CHUNK as u64);
        runs.push(data / CHUNK as u64..end);
        position = end * CHUNK as u64;
    }
    Ok(runs)
}
