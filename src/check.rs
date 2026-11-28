// SPDX-License-Identifier: GPL-2.0-only
use crate::{
    checkpoint_family::CheckpointFamily, codec, extent_tree::PAGE_SIZE, format, invalid,
    paged_checkpoint, writable,
};
use std::{
    ffi::{OsStr, OsString},
    fs::{File, OpenOptions},
    io::{self, Seek, SeekFrom},
    os::unix::{
        ffi::OsStrExt,
        fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt},
        io::AsRawFd,
    },
    path::Path,
};

const USAGE: &str = "Usage: fsck.compressfs [-n | -p | -a] [-f] [--] SOURCE
       fsck.compressfs (--repair-copy OUTPUT | --salvage-copy OUTPUT | --repair-in-place) [--] SOURCE";

fn check_flag(flag: &OsStr) -> bool {
    matches!(flag.as_bytes(), b"-n" | b"-p" | b"-a")
}

fn check_options(options: &[OsString]) -> bool {
    match options {
        [] => true,
        [flag] => {
            check_flag(flag)
                || matches!(flag.as_bytes(), b"-f" | b"-af" | b"-fa" | b"-nf" | b"-fn" | b"-pf" | b"-fp")
        }
        [first, second] => {
            (first == "-f" && check_flag(second)) || (check_flag(first) && second == "-f")
        }
        _ => false,
    }
}

pub(super) enum Repair<'a> {
    Check,
    Copy(&'a Path),
    Salvage(&'a Path),
    InPlace,
}

fn valid_checkpoint(family: CheckpointFamily, file: &File, slot: u64) -> io::Result<bool> {
    let mut page = [0; PAGE_SIZE];
    file.read_exact_at(&mut page, slot * PAGE_SIZE as u64)?;
    Ok(family.intact(&page, slot))
}

fn truncated_checkpoint_area(capacity: u64) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "truncated checkpoint area: source has {capacity} bytes, requires at least {}",
            2 * PAGE_SIZE
        ),
    )
}

impl Repair<'_> {
    pub(super) fn can_read_degraded(&self) -> bool {
        !matches!(self, Self::InPlace)
    }
}

pub fn check_image(args: impl Iterator<Item = OsString>) -> io::Result<u8> {
    let mut args: Vec<_> = args.collect();
    // A separator immediately before the source lets image names start with '-'.
    // Keep option arguments in place so a copy destination may also be named '--'.
    let source_is_literal = match args.as_slice() {
        [options @ .., separator, _] if separator == "--" => match options {
            [flag] if flag == "--repair-in-place" => true,
            [flag, _] if flag == "--repair-copy" || flag == "--salvage-copy" => true,
            _ => check_options(options),
        },
        _ => false,
    };
    if source_is_literal {
        args.remove(args.len() - 2);
    }
    let (path, repair) = match args.as_slice() {
        [help] if !source_is_literal && help == "--help" => {
            println!("{USAGE}");
            return Ok(0);
        }
        [flag, path] if flag == "--repair-in-place" => (path, Repair::InPlace),
        [flag, output, path] if flag == "--repair-copy" => (path, Repair::Copy(Path::new(output))),
        [flag, output, path] if flag == "--salvage-copy" => {
            (path, Repair::Salvage(Path::new(output)))
        }
        // Every check verifies all payloads, so force has the same read-only semantics.
        [options @ .., path]
            if check_options(options)
                && (source_is_literal || !path.as_encoded_bytes().starts_with(b"-")) =>
        {
            (path, Repair::Check)
        }
        _ => return Err(invalid(USAGE)),
    };
    let (file, capacity) = open_source(Path::new(path), matches!(repair, Repair::InPlace))?;
    let mut header = [0; format::HEADER];
    if capacity < header.len() as u64 {
        let mut magic = [0; 8];
        if capacity >= magic.len() as u64 {
            file.read_exact_at(&mut magic, 0)?;
            if CheckpointFamily::recognize(&magic).is_some() {
                return Err(truncated_checkpoint_area(capacity));
            }
        }
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!(
                "truncated filesystem header: source has {capacity} bytes, requires at least {}",
                header.len()
            ),
        ));
    }
    let primary_readable = match file.read_exact_at(&mut header, 0) {
        Ok(()) => true,
        // A media error in slot zero need not prevent verification or a
        // recovery copy from slot one. The selected checker still validates
        // both slots and reports the unreadable one.
        Err(error) if error.raw_os_error() == Some(libc::EIO) => false,
        Err(error) => return Err(error),
    };
    let v1_error = if primary_readable && header.starts_with(format::MAGIC) {
        match load_v1(&file, &header, capacity) {
            Ok(metadata) => {
                if !matches!(repair, Repair::Check) {
                    return Err(invalid("repair is supported only for checkpointed images"));
                }
                return check_v1_payloads(&file, &metadata, capacity);
            }
            // An apparent v1 header can also be a corrupted checkpoint slot.
            Err(e) if e.kind() == io::ErrorKind::InvalidData => Some(e),
            Err(e) => return Err(e),
        }
    } else {
        None
    };
    let first = primary_readable
        .then(|| CheckpointFamily::recognize(&header))
        .flatten();
    let mut alternate = [0; 8];
    let alternate_read = file.read_exact_at(&mut alternate, PAGE_SIZE as u64);
    let second = alternate_read
        .as_ref()
        .ok()
        .and_then(|()| CheckpointFamily::recognize(&alternate));
    let checkpoint_bytes = 2 * PAGE_SIZE as u64;
    if (first.is_some() || second.is_some()) && capacity < checkpoint_bytes {
        return Err(truncated_checkpoint_area(capacity));
    }
    let family = match (first, second) {
        (Some(first), Some(second)) if first != second => {
            match (
                valid_checkpoint(first, &file, 0)?,
                valid_checkpoint(second, &file, 1)?,
            ) {
                (true, true) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "checkpoint slots contain conflicting format families",
                    ));
                }
                (false, true) => Some(second),
                _ => Some(first),
            }
        }
        _ => first.or(second),
    };
    if family == Some(CheckpointFamily::Indexed) {
        return match repair {
            Repair::Check => crate::indexed_check::check(&file, capacity),
            Repair::Copy(output) => crate::indexed_check::repair(&file, capacity, Some(output)),
            Repair::InPlace => crate::indexed_check::repair(&file, capacity, None),
            Repair::Salvage(output) => crate::indexed_check::salvage(&file, capacity, output),
        };
    }
    if family == Some(CheckpointFamily::Paged)
        && (primary_readable || repair.can_read_degraded())
    {
        return match repair {
            Repair::Check => check_paged(&file, capacity),
            Repair::Copy(output) => repair_paged(&file, capacity, Some(output)),
            Repair::InPlace => repair_paged(&file, capacity, None),
            Repair::Salvage(output) => salvage_paged(&file, capacity, output),
        };
    }
    if !primary_readable && !repair.can_read_degraded() {
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    if let (None, Some(error)) = (family, v1_error) {
        return match alternate_read {
            Err(read_error) if read_error.kind() != io::ErrorKind::UnexpectedEof => Err(read_error),
            _ => Err(error),
        };
    }
    writable::check_image(&file, capacity, repair)
}

fn check_paged(file: &File, capacity: u64) -> io::Result<u8> {
    let read = |offset, page: &mut [u8; PAGE_SIZE]| file.read_exact_at(page, offset);
    let (checkpoints, unreadable) =
        paged_checkpoint::CheckpointSet::open_for_recovery(capacity, read)?;
    let (nodes, payloads) = match verify_paged(file, &checkpoints) {
        Ok(counts) => counts,
        Err(error) => {
            if checkpoints.previous().is_some() && is_paged_damage(&error) {
                if let Ok(usable) = select_paged_checkpoint(&checkpoints, |root| verify_paged(file, root).map(drop)) {
                    eprintln!(
                        "fsck.compressfs: paged sequence {} verified independently",
                        usable.sequence
                    );
                }
            }
            return Err(error);
        }
    };
    let sequence = checkpoints.current().sequence;
    if let Some(slot) = unreadable {
        eprintln!(
            "fsck.compressfs: verified paged sequence {sequence}, checkpoint slot {slot} unreadable"
        );
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    if checkpoints.degraded() {
        eprintln!(
            "fsck.compressfs: verified paged sequence {sequence}, alternate checkpoint invalid"
        );
        return Ok(4);
    }
    println!(
        "Verified paged sequence {sequence}, {nodes} extent node(s), {payloads} unique payload(s)"
    );
    Ok(0)
}

pub(super) fn verify_paged(
    file: &File,
    checkpoints: &paged_checkpoint::CheckpointSet,
) -> io::Result<(u64, u64)> {
    verify_paged_allocations(file, checkpoints).map(|usage| (usage.nodes, usage.payloads))
}

pub(super) fn verify_paged_allocations(
    file: &File,
    checkpoints: &paged_checkpoint::CheckpointSet,
) -> io::Result<crate::extent_tree::AllocationUsage> {
    verify_or_copy_paged(file, checkpoints, None)
}

fn verify_or_copy_paged(
    file: &File,
    checkpoints: &paged_checkpoint::CheckpointSet,
    destination: Option<&File>,
) -> io::Result<crate::extent_tree::AllocationUsage> {
    let read = |offset, page: &mut [u8; PAGE_SIZE]| {
        file.read_exact_at(page, offset)?;
        if let Some(destination) = destination {
            destination.write_all_at(page, offset)?;
        }
        Ok(())
    };
    let mut packed = vec![0; format::MAX_STORED];
    let mut output = vec![0; format::CHUNK];
    let mut decoder = codec::Decoder::default();
    checkpoints.verify_extents(read, |extent| {
        verify_paged_payload(file, extent, &mut packed, &mut output, &mut decoder)?;
        if let Some(destination) = destination {
            destination.write_all_at(&packed[..extent.stored as usize], extent.offset)?;
        }
        Ok(())
    })
}

/// Copy only verified reachable pages and payloads, then publish the supplied
/// checkpoint set into a new regular image.
pub(super) fn publish_paged_copy(
    file: &File,
    source: &paged_checkpoint::CheckpointSet,
    output: &Path,
    previous: Option<paged_checkpoint::Checkpoint>,
    current: paged_checkpoint::Checkpoint,
) -> io::Result<()> {
    crate::publish(output, |destination| {
        destination.set_len(current.capacity)?;
        verify_or_copy_paged(file, source, Some(destination))?;
        write_verified_paged_checkpoints(destination, previous, current)
    })
}

fn write_verified_paged_checkpoints(
    destination: &File,
    previous: Option<paged_checkpoint::Checkpoint>,
    current: paged_checkpoint::Checkpoint,
) -> io::Result<()> {
    destination.sync_all()?;
    for checkpoint in previous.iter().chain([&current]) {
        destination
            .write_all_at(&checkpoint.encode()?, checkpoint.slot() * PAGE_SIZE as u64)?;
        destination.sync_all()?;
    }
    let reopened = paged_checkpoint::CheckpointSet::open(current.capacity, |offset, page| {
        destination.read_exact_at(page, offset)
    })?;
    if reopened.degraded()
        || reopened.current() != &current
        || reopened.previous() != previous.as_ref()
    {
        return Err(invalid(
            "paged copy did not retain the supplied checkpoints",
        ));
    }
    verify_paged(destination, &reopened)?;
    Ok(())
}

fn salvage_paged(file: &File, capacity: u64, output: &Path) -> io::Result<u8> {
    use paged_checkpoint::{Checkpoint, CheckpointSet, DATA_START};

    let read = |offset, page: &mut [u8; PAGE_SIZE]| file.read_exact_at(page, offset);
    let (checkpoints, unreadable) = CheckpointSet::open_for_recovery(capacity, read)?;
    if let Some(slot) = unreadable {
        eprintln!("fsck.compressfs: paged checkpoint slot {slot} could not be read");
    }
    let selected = select_paged_checkpoint(&checkpoints, |root| {
        root.verify_extents(read, |_| Ok(())).map(drop)
    })?;
    let mut damage = Vec::new();
    crate::publish(output, |destination| {
        destination.set_len(selected.capacity)?;
        let mut cursor = DATA_START;
        let mut records = Vec::new();
        let mut packed = vec![0; format::MAX_STORED];
        let mut decoded = vec![0; format::CHUNK];
        let mut decoder = codec::Decoder::default();
        crate::extent_tree::walk(
            selected.extent_root, DATA_START, selected.capacity, selected.sequence, read,
            |key, extent| {
                match verify_paged_payload(
                    file, extent, &mut packed, &mut decoded, &mut decoder,
                ) {
                    Ok(()) => {}
                    Err(error) if is_paged_damage(&error) => {
                        damage.push((key.1, extent.offset, error));
                        return Ok(());
                    }
                    Err(error) => return Err(error),
                }
                let end = cursor
                    .checked_add(crate::disk_v2::blocks(u64::from(extent.stored)))
                    .filter(|&end| end <= selected.capacity)
                    .ok_or(io::ErrorKind::StorageFull)?;
                destination.write_all_at(&packed[..extent.stored as usize], cursor)?;
                records.push(Ok((key, crate::extent_tree::Extent {
                    offset: cursor,
                    generation: 0,
                    ..extent
                })));
                cursor = end;
                Ok(())
            },
        )?;
        if damage.is_empty() {
            return Err(invalid("no damaged paged payloads to salvage"));
        }
        let extent_end = cursor
            .checked_add(crate::extent_tree::pages_for_records(records.len() as u64) * PAGE_SIZE as u64)
            .filter(|&end| end <= selected.capacity)
            .ok_or(io::ErrorKind::StorageFull)?;
        let extent_root = crate::extent_tree::build(
            cursor, extent_end, DATA_START, selected.capacity, 0, records,
            |offset, page| destination.write_all_at(page, offset),
        )?;
        let first = Checkpoint {
            sequence: 0,
            extent_root,
            inode: selected.inode.map(|mut inode| {
                inode.allocated_bytes = Some(cursor - DATA_START);
                inode
            }),
            extent_pages: None,
            ..selected
        };
        let current = Checkpoint { sequence: 1, ..first };
        write_verified_paged_checkpoints(destination, Some(first), current)
    })?;
    for (chunk, offset, error) in damage {
        eprintln!("fsck.compressfs: omitted paged chunk {chunk} at byte offset {offset}: {error}");
    }
    println!("Published a salvaged paged copy from sequence {}", selected.sequence);
    Ok(1)
}

fn repair_paged(file: &File, capacity: u64, output: Option<&Path>) -> io::Result<u8> {
    use paged_checkpoint::{Checkpoint, CheckpointSet};
    let checkpoints = if output.is_some() {
        let (checkpoints, unreadable) =
            CheckpointSet::open_for_recovery(capacity, |offset, page| {
                file.read_exact_at(page, offset)
            })?;
        if let Some(slot) = unreadable {
            eprintln!("fsck.compressfs: paged checkpoint slot {slot} could not be read");
        }
        checkpoints
    } else {
        CheckpointSet::open(capacity, |offset, page| {
            file.read_exact_at(page, offset)?;
            if let Ok(checkpoint) = Checkpoint::decode(page, offset / PAGE_SIZE as u64, u64::MAX) {
                if checkpoint.capacity > capacity {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "paged checkpoint extends beyond the backing device; restore its size before in-place repair",
                    ));
                }
            }
            Ok(())
        })?
    };
    let joint_error = if checkpoints.degraded() {
        None
    } else {
        match verify_paged(file, &checkpoints) {
            Ok(_) => return Err(invalid("paged checkpoints and payloads are healthy")),
            Err(error) if is_paged_damage(&error) => Some(error),
            Err(error) => return Err(error),
        }
    };
    let selected = select_paged_checkpoint(&checkpoints, |root| verify_paged(file, root).map(drop))?;
    if output.is_none() && selected == *checkpoints.current() {
        if let (Some(older), Some(joint_error)) = (checkpoints.previous(), joint_error) {
            match verify_paged(file, &CheckpointSet::single(*older)) {
                Ok(_) => return Err(ambiguous_checkpoint_repair("paged", joint_error)),
                Err(error) if is_paged_damage(&error) => {}
                Err(error) => return Err(error),
            }
        }
    }
    let latest = Checkpoint {
        sequence: selected
            .sequence
            .checked_add(1)
            .ok_or_else(|| invalid("paged checkpoint sequence exhausted"))?,
        extent_pages: None,
        ..selected
    };
    if let Some(output) = output {
        publish_paged_copy(
            file,
            &CheckpointSet::single(selected),
            output,
            Some(selected),
            latest,
        )?;
        println!(
            "Published a repaired paged copy from sequence {}",
            selected.sequence
        );
    } else {
        // The exclusive source open pins the device. The verified slot and
        // all of its allocations remain intact through both ordered flushes.
        paged_checkpoint::publish_checkpoint(
            &latest,
            |offset, page| file.write_all_at(page, offset),
            || file.sync_all(),
        )?;
        let reopened = CheckpointSet::open(capacity, |offset, page| file.read_exact_at(page, offset))?;
        if reopened.degraded()
            || reopened.current() != &latest
            || reopened.previous() != Some(&selected)
        {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "paged repair readback mismatch"));
        }
        verify_paged(file, &reopened)?;
        println!("Repaired paged checkpoints from sequence {}", selected.sequence);
    }
    Ok(1)
}

pub(super) fn ambiguous_checkpoint_repair(family: &str, cause: io::Error) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("both {family} checkpoints verify separately but conflict; use copy repair: {cause}"),
    )
}

pub(super) fn is_paged_damage(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
    ) || error.raw_os_error() == Some(libc::EIO)
}

fn select_paged_checkpoint(
    checkpoints: &paged_checkpoint::CheckpointSet,
    verify: impl Fn(&paged_checkpoint::CheckpointSet) -> io::Result<()>,
) -> io::Result<paged_checkpoint::Checkpoint> {
    use paged_checkpoint::CheckpointSet;

    let current = *checkpoints.current();
    match verify(&CheckpointSet::single(current)) {
        Ok(_) => Ok(current),
        Err(error) if is_paged_damage(&error) => {
            let previous = *checkpoints.previous().ok_or(error)?;
            verify(&CheckpointSet::single(previous))?;
            Ok(previous)
        }
        Err(error) => Err(error),
    }
}

pub(super) fn read_paged_payload(
    file: &File,
    extent: crate::extent_tree::Extent,
    packed: &mut [u8],
    output: &mut [u8],
) -> io::Result<()> {
    read_paged_payload_with_decoder(file, extent, packed, output, &mut codec::Decoder::default())
}

pub(super) fn read_paged_payload_with_decoder(
    file: &File,
    extent: crate::extent_tree::Extent,
    packed: &mut [u8],
    output: &mut [u8],
    decoder: &mut codec::Decoder,
) -> io::Result<()> {
    let frame = read_checked_paged_payload(file, extent, packed)?;
    let data = &mut output[..extent.logical as usize];
    if extent.compressed() {
        decoder.decode(frame, data)
    } else {
        data.copy_from_slice(frame);
        Ok(())
    }
}

pub(super) fn verify_paged_payload(
    file: &File,
    extent: crate::extent_tree::Extent,
    packed: &mut [u8],
    scratch: &mut [u8],
    decoder: &mut codec::Decoder,
) -> io::Result<()> {
    let frame = &mut packed[..extent.stored as usize];
    file.read_exact_at(frame, extent.offset)?;
    verify_paged_payload_bytes(extent, frame, scratch, decoder)
}

pub(super) fn verify_paged_payload_bytes(
    extent: crate::extent_tree::Extent,
    frame: &[u8],
    scratch: &mut [u8],
    decoder: &mut codec::Decoder,
) -> io::Result<()> {
    check_paged_payload_crc(extent, frame)?;
    if extent.compressed() {
        decoder.verify(frame, &mut scratch[..extent.logical as usize])?;
    }
    Ok(())
}

pub(super) fn read_checked_paged_payload<'a>(
    file: &File,
    extent: crate::extent_tree::Extent,
    packed: &'a mut [u8],
) -> io::Result<&'a [u8]> {
    let frame = &mut packed[..extent.stored as usize];
    file.read_exact_at(frame, extent.offset)?;
    check_paged_payload_crc(extent, frame)?;
    Ok(frame)
}

fn check_paged_payload_crc(extent: crate::extent_tree::Extent, frame: &[u8]) -> io::Result<()> {
    if format::crc32(frame) != extent.crc {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("paged payload checksum mismatch at byte {}", extent.offset),
        ));
    }
    Ok(())
}

pub(super) fn open_source(path: &Path, writable: bool) -> io::Result<(File, u64)> {
    let kind = path.metadata()?.file_type();
    if kind.is_file() {
        return writable::open_image(path, writable);
    }
    if !kind.is_block_device() {
        return Err(invalid("checker requires a regular image or block device"));
    }
    open_block_device(path, writable)
}

pub(super) fn open_block_device(path: &Path, writable: bool) -> io::Result<(File, u64)> {
    let expected = path.metadata()?;
    if !expected.file_type().is_block_device() {
        return Err(invalid("operation requires a block device"));
    }

    // Linux treats O_EXCL without O_CREAT as a block-device claim. Keep it
    // for the whole check so a filesystem mount cannot race the reads.
    let mut file = OpenOptions::new()
        .read(true)
        .write(writable)
        .custom_flags(libc::O_EXCL | libc::O_NONBLOCK)
        .open(path)?;
    let opened = file.metadata()?;
    if !opened.file_type().is_block_device() || opened.rdev() != expected.rdev() {
        return Err(invalid("block device changed while opening"));
    }
    if writable {
        let mut read_only: libc::c_int = 0;
        // SAFETY: BLKROGET writes one int to the supplied storage.
        if unsafe { libc::ioctl(file.as_raw_fd(), libc::_IO(0x12, 94), &mut read_only) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if read_only != 0 {
            return Err(io::Error::from_raw_os_error(libc::EROFS));
        }
    }
    let capacity = file.seek(SeekFrom::End(0))?;
    Ok((file, capacity))
}

pub(super) fn open_blank_format_device(path: &Path) -> io::Result<(File, u64)> {
    let (file, capacity) = open_format_device(path)?;
    let mut slots = [0; paged_checkpoint::DATA_START as usize];
    file.read_exact_at(&mut slots, 0)?;
    if slots.iter().any(|&byte| byte != 0) {
        return Err(invalid("format-device requires zeroed checkpoint slots"));
    }
    Ok((file, capacity))
}

pub(super) fn open_format_device(path: &Path) -> io::Result<(File, u64)> {
    let (file, capacity) = open_block_device(path, true)?;
    if capacity < paged_checkpoint::DATA_START {
        return Err(io::ErrorKind::StorageFull.into());
    }
    let mut sector_size: libc::c_int = 0;
    // SAFETY: BLKSSZGET writes one int to the supplied storage.
    if unsafe { libc::ioctl(file.as_raw_fd(), libc::_IO(0x12, 104), &mut sector_size) } < 0 {
        return Err(io::Error::last_os_error());
    }
    if !matches!(sector_size, 512 | 1024 | 2048 | 4096) {
        return Err(invalid(&format!(
            "logical sector size {sector_size} is incompatible with 4096-byte CompressFS blocks"
        )));
    }
    Ok((file, capacity))
}

pub(super) fn open_packed_device(path: &Path) -> io::Result<(File, u64)> {
    let (file, capacity) = open_format_device(path)?;
    for request in [libc::_IO(0x12, 104), libc::_IO(0x12, 123)] {
        let mut sector_size: libc::c_int = 0;
        // SAFETY: BLKSSZGET and BLKPBSZGET write one int to the supplied storage.
        if unsafe { libc::ioctl(file.as_raw_fd(), request, &mut sector_size) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if sector_size != 512 {
            return Err(invalid("writable packing requires 512-byte logical and physical sectors"));
        }
    }
    Ok((file, capacity))
}

fn invalid_v1(_: format::Invalid) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid v1 metadata")
}

fn load_v1(file: &File, header: &[u8], capacity: u64) -> io::Result<Vec<u8>> {
    let header = format::Header::parse(header, capacity).map_err(invalid_v1)?;
    let mut bytes = vec![0; header.metadata_len];
    file.read_exact_at(&mut bytes, 0)?;
    format::Image::open(&bytes, capacity)
        .and_then(|image| image.validate())
        .map_err(invalid_v1)?;
    Ok(bytes)
}

fn check_v1_payloads(file: &File, metadata: &[u8], capacity: u64) -> io::Result<u8> {
    let image = format::Image::open(metadata, capacity).map_err(invalid_v1)?;
    let mut packed = vec![0; format::MAX_STORED];
    let mut logical = vec![0; format::CHUNK];
    let mut status = 0;
    let mut decoder = codec::Decoder::default();
    for index in 0..image.header.entries {
        let record = image.record(index).map_err(invalid_v1)?;
        for chunk in 0..record.count {
            let extent = image.extent(record.first + chunk).map_err(invalid_v1)?;
            let frame = &mut packed[..extent.stored];
            let result = file.read_exact_at(frame, extent.offset).and_then(|()| {
                if format::crc32(frame) != extent.crc {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "payload checksum mismatch",
                    ));
                }
                decoder.verify(frame, &mut logical[..extent.logical])
            });
            if let Err(error) = result {
                if error.raw_os_error() == Some(libc::EIO) {
                    status = 8;
                } else if error.kind() == io::ErrorKind::InvalidData {
                    status = status.max(4);
                } else {
                    return Err(error);
                }
                let offset = chunk as u64 * format::CHUNK as u64;
                let name = OsStr::from_bytes(record.name);
                eprintln!(
                    "fsck.compressfs: damaged payload at image offset {} in {name:?}, logical byte range {offset}..{}: {error}",
                    extent.offset,
                    offset + extent.logical as u64
                );
            }
        }
    }
    if status == 0 {
        println!("Verified v1 image, {} payload(s)", image.header.extents);
    }
    Ok(status)
}
