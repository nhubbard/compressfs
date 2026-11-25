// SPDX-License-Identifier: GPL-2.0-only

mod volume;
mod wire;

#[cfg(test)]
mod tests;

use self::volume::{Device, Volume, MAX_WRITE};
use crate::{
    check::{open_blank_format_device, open_block_device, open_source, Repair},
    invalid, publish, same_source,
};
use std::{
    ffi::{OsStr, OsString},
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::fd::AsRawFd,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{FileExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

struct ImageFile<'a>(&'a File);

fn open_for_mutation(file: &File, capacity: u64) -> io::Result<Volume<ImageFile<'_>>> {
    use crate::checkpoint_family::CheckpointFamily;
    use crate::disk_v2::{Checkpoint, BLOCK};

    let mut header = [0; BLOCK as usize];
    for slot in 0..2 {
        file.read_exact_at(&mut header, slot * BLOCK)?;
        if let Some(family) = CheckpointFamily::recognize(&header) {
            if family != CheckpointFamily::Fixed && family.intact(&header, slot) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "checkpoint identifies a different format family",
                ));
            }
        }
        if Checkpoint::decode(&header, slot, u64::MAX)
            .is_ok_and(|checkpoint| checkpoint.capacity > capacity)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "checkpoint extends beyond the backing device; restore its size before modifying it",
            ));
        }
    }
    Volume::open(ImageFile(file), capacity)
}

impl Device for ImageFile<'_> {
    fn read(&self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        self.0.read_exact_at(bytes, offset)
    }

    fn write(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.0.write_all_at(bytes, offset)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.sync_all()
    }
}

pub(super) fn number(value: &OsString) -> io::Result<u64> {
    value
        .to_str()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| invalid("expected an unsigned decimal integer"))
}

pub fn uuid(value: &OsStr) -> io::Result<[u8; 16]> {
    let bytes = value.as_bytes();
    let bad_uuid = || invalid("UUID must be 32 hex digits or use the 8-4-4-4-12 form");
    let hyphenated = match bytes.len() {
        32 => false,
        36 if [8, 13, 18, 23].iter().all(|&index| bytes[index] == b'-') => true,
        _ => return Err(bad_uuid()),
    };
    let mut result = [0; 16];
    let mut digits = bytes.iter().enumerate().filter_map(|(index, &byte)| {
        (!hyphenated || !matches!(index, 8 | 13 | 18 | 23)).then_some(char::from(byte))
    });
    for byte in &mut result {
        let high = digits
            .next()
            .and_then(|digit| digit.to_digit(16))
            .ok_or_else(bad_uuid)?;
        let low = digits
            .next()
            .and_then(|digit| digit.to_digit(16))
            .ok_or_else(bad_uuid)?;
        *byte = ((high << 4) | low) as u8;
    }
    if result == [0; 16] {
        return Err(invalid("UUID must be nonzero"));
    }
    Ok(result)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .try_into()
        .unwrap_or(u64::MAX)
}

const USAGE: &str = "Usage: mkcompressfs <--v2|--v3|--v4> <command>\n  format IMAGE CAPACITY UUID [NAME ...]\n  format-device DEVICE --force UUID [NAME ...]\n  create IMAGE NAME (v3 or v4)\n  mkdir IMAGE PATH (v3 or v4)\n  rename IMAGE OLD NEW (v3 or v4)\n  remove IMAGE NAME (v3 or v4)\n  exchange IMAGE FIRST SECOND (v3 or v4)\n  write IMAGE NAME OFFSET SOURCE\n  truncate IMAGE NAME SIZE\n  read IMAGE NAME [OFFSET LENGTH]\n  verify IMAGE\n  inspect DEVICE_OR_IMAGE\n  grow DEVICE_OR_ENLARGED_IMAGE\n  reclaim DEVICE_OR_IMAGE\n  trim-image IMAGE\n  trim-device DEVICE --force\n  grow-copy IMAGE OUTPUT CAPACITY\n  upgrade-v4 IMAGE OUTPUT (v2 or v3)\n  recompress IMAGE NAME CHUNK LEVEL";

pub(crate) fn run(version: u32, args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let args: Vec<_> = args.collect();
    if args.as_slice() == ["--help"] {
        println!("{USAGE}");
        return Ok(());
    }
    let [command, path, params @ ..] = args.as_slice() else {
        return Err(invalid(USAGE));
    };
    if command == "format" {
        let [capacity, id, names @ ..] = params else {
            return Err(invalid(USAGE));
        };
        let capacity = number(capacity)?;
        let uuid = uuid(id)?;
        let names = names.iter().cloned().map(OsStringExt::into_vec).collect();
        return publish(&PathBuf::from(path), |file| {
            file.set_len(capacity)?;
            Volume::format(ImageFile(file), capacity, version, uuid, names)?;
            Ok(())
        });
    }

    if command == "format-device" {
        let [force, id, names @ ..] = params else {
            return Err(invalid(USAGE));
        };
        if force != "--force" {
            return Err(invalid("format-device requires --force"));
        }
        let uuid = uuid(id)?;
        let names = names.iter().cloned().map(OsStringExt::into_vec).collect();
        let (file, capacity) = open_blank_format_device(Path::new(path))?;
        Volume::format(ImageFile(&file), capacity, version, uuid, names)?;
        return Ok(());
    }

    if command == "inspect" && params.is_empty() {
        let (file, capacity) = open_source(Path::new(path), false)?;
        let (volume, unreadable) = Volume::open_for_inspection(ImageFile(&file), capacity)?;
        let root = &volume.current;
        if root.version != version {
            return Err(invalid("image format does not match the selected version"));
        }
        let uuid = root
            .uuid
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let growable = if capacity.is_multiple_of(crate::disk_v2::BLOCK) {
            capacity - root.capacity
        } else {
            0
        };
        println!(
            "format={}\nvolume_uuid={uuid}\nsequence={}\ncheckpoint_roots={}\nfilesystem_bytes={}\nbacking_device_bytes={capacity}\ngrowable_bytes={growable}\nextents={}",
            root.version,
            root.sequence,
            volume.checkpoint_count(),
            root.capacity,
            volume.snapshot.extents.len()
        );
        let logical: u64 = volume.snapshot.files.iter().map(|file| file.size).sum();
        let mapped: u64 = volume
            .snapshot
            .extents
            .values()
            .map(|extent| u64::from(extent.visible))
            .sum();
        let stored: u64 = volume
            .snapshot
            .extents
            .values()
            .map(|extent| u64::from(extent.stored))
            .sum();
        let allocated = volume.allocated_bytes();
        println!("logical_bytes={logical}\nmapped_bytes={mapped}\nstored_bytes={stored}\nallocated_bytes={allocated}");
        let raw = volume
            .snapshot
            .extents
            .values()
            .filter(|extent| extent.codec == crate::disk_v2::RAW)
            .count();
        let zstd = volume.snapshot.extents.len() - raw;
        println!("raw_extents={raw}\nzstd_extents={zstd}");
        let extent_limit = crate::disk_v2::max_extents(root.version);
        let free_extent_slots = extent_limit - volume.snapshot.extents.len();
        println!("extent_limit={extent_limit}\nfree_extent_slots={free_extent_slots}");
        let complete = unreadable.is_none() && volume.has_complete_root_set()?;
        println!("checkpoint_degraded={}", u8::from(!complete));
        if complete {
            let free = volume.free_space()?;
            let retained =
                root.capacity - crate::disk_v2::data_start(root.version) - allocated - free.bytes;
            println!(
                "retained_only_bytes={retained}\nfree_data_bytes={}\nfree_data_ranges={}\nlargest_free_data_range_bytes={}",
                free.bytes, free.ranges, free.largest
            );
        }
        if let Some(slot) = unreadable {
            println!("unreadable_checkpoint_slot={slot}");
        }
        return Ok(());
    }

    if command == "trim-device" {
        if !matches!(params, [force] if force == "--force") {
            return Err(invalid("trim-device requires --force"));
        }
        let (file, capacity) = open_block_device(Path::new(path), true)?;
        let volume = open_for_mutation(&file, capacity)?;
        if volume.current.version != version {
            return Err(invalid("image format does not match the selected version"));
        }
        let mut discarded = 0;
        volume.visit_free_ranges(|offset, length| {
            discard_device_range(&file, offset, length)?;
            discarded += length;
            Ok(())
        })?;
        file.sync_all()?;
        println!("Discarded {discarded} free device bytes");
        return Ok(());
    }

    if (command == "grow" || command == "reclaim") && params.is_empty() {
        let (file, capacity) = open_source(Path::new(path), true)?;
        let mut volume = open_for_mutation(&file, capacity)?;
        if volume.current.version != version {
            return Err(invalid("image format does not match the selected version"));
        }
        if command == "grow" {
            if volume.grow(capacity)? {
                println!("Grew filesystem to {capacity} bytes");
            } else {
                println!("Filesystem already spans {capacity} bytes");
            }
        } else {
            let reclaimed = volume.reclaim()?;
            println!("Reclaimed {reclaimed} data bytes");
        }
        return Ok(());
    }

    let writable = match command.to_str() {
        Some("read" | "verify" | "grow-copy" | "upgrade-v4") => false,
        Some(
            "create" | "exchange" | "mkdir" | "rename" | "remove" | "write" | "truncate"
            | "recompress" | "trim-image",
        ) => true,
        _ => return Err(invalid(USAGE)),
    };
    let (file, capacity) = open_image(Path::new(path), writable)?;
    let mut volume = if writable {
        open_for_mutation(&file, capacity)?
    } else {
        Volume::open(ImageFile(&file), capacity)?
    };
    if volume.current.version != version {
        return Err(invalid("image format does not match the selected version"));
    }
    if command == "trim-image" && params.is_empty() {
        let mut trimmed = 0;
        volume.visit_free_ranges(|offset, length| {
            punch_image_range(&file, offset, length)?;
            trimmed += length;
            Ok(())
        })?;
        file.sync_all()?;
        println!("Trimmed {trimmed} free image bytes");
        return Ok(());
    }
    if command == "verify" && params.is_empty() {
        let (sequence, roots, payloads) = volume.verify()?;
        println!("Verified sequence {sequence}, {roots} valid checkpoint(s), {payloads} unique payload(s)");
        return Ok(());
    }
    if command == "grow-copy" {
        let [output, new_capacity] = params else {
            return Err(invalid(USAGE));
        };
        let new_capacity = number(new_capacity)?;
        if new_capacity <= capacity || !new_capacity.is_multiple_of(crate::disk_v2::BLOCK) {
            return Err(invalid(
                "new capacity must be larger and aligned to 4096 bytes",
            ));
        }
        return publish(Path::new(output), |output| {
            output.set_len(new_capacity)?;
            volume.copy_retained(ImageFile(output), new_capacity, version)
        });
    }
    if command == "upgrade-v4" {
        let [output] = params else {
            return Err(invalid(USAGE));
        };
        if !matches!(version, 2 | 3) {
            return Err(invalid("upgrade-v4 requires a v2 or v3 source"));
        }
        let shift = crate::disk_v2::data_start(4) - crate::disk_v2::data_start(version);
        let new_capacity = capacity
            .checked_add(shift)
            .ok_or_else(|| invalid("upgraded image capacity overflows"))?;
        return publish(Path::new(output), |output| {
            output.set_len(new_capacity)?;
            volume.copy_retained(ImageFile(output), new_capacity, 4)
        });
    }
    let [name, arguments @ ..] = params else {
        return Err(invalid(USAGE));
    };
    if (command == "create" || command == "mkdir") && arguments.is_empty() {
        return volume.create_node(name.as_os_str().as_bytes(), now(), command == "mkdir");
    }
    let inode = volume.inode(name.as_os_str().as_bytes())?;

    match (command.to_str(), arguments) {
        (Some("remove"), []) => volume.remove(inode),
        (Some("exchange"), [other]) => {
            let other = volume.inode(other.as_os_str().as_bytes())?;
            volume.exchange(inode, other)
        }
        (Some("rename"), [new]) => volume.rename(inode, new.as_os_str().as_bytes()),
        (Some("write"), [offset, source]) => {
            let expected = std::fs::metadata(source)?;
            if !expected.is_file() || expected.len() > MAX_WRITE as u64 {
                return Err(invalid("write source must be a regular file up to 2 MiB"));
            }
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(source)?;
            if !same_source(&expected, &file.metadata()?) {
                return Err(invalid("write source changed before reading"));
            }
            let mut bytes = Vec::with_capacity(expected.len() as usize);
            (&file).take(expected.len() + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 != expected.len() || !same_source(&expected, &file.metadata()?) {
                return Err(invalid("write source changed while reading"));
            }
            volume.write(inode, number(offset)?, &bytes, now())
        }
        (Some("truncate"), [size]) => volume.truncate(inode, number(size)?, now()),
        (Some("recompress"), [index, level]) => {
            let index =
                u32::try_from(number(index)?).map_err(|_| invalid("invalid chunk index"))?;
            let level =
                i32::try_from(number(level)?).map_err(|_| invalid("invalid compression level"))?;
            volume.recompress(inode, index, level)?;
            Ok(())
        }
        (Some("read"), [] | [_, _]) => {
            let (mut offset, requested) = match arguments {
                [offset, len] => (number(offset)?, number(len)?),
                _ => (0, u64::MAX),
            };
            let mut remaining = requested.min(volume.size(inode)?.saturating_sub(offset));
            let mut buffer = vec![0; crate::format::CHUNK];
            let mut stdout = io::stdout().lock();
            while remaining != 0 {
                // Stop at the chunk boundary so an unaligned range never
                // decodes the same frame in successive calls.
                let chunk = buffer.len() as u64;
                let len = remaining.min(chunk - offset % chunk) as usize;
                let n = volume.read(inode, offset, &mut buffer[..len])?;
                if n == 0 {
                    break;
                }
                stdout.write_all(&buffer[..n])?;
                offset += n as u64;
                remaining -= n as u64;
            }
            stdout.flush()
        }
        _ => Err(invalid(USAGE)),
    }
}

/// Punch a free range in a detached regular image held under an exclusive lock.
pub(super) fn discard_device_range(file: &File, offset: u64, length: u64) -> io::Result<()> {
    let range = [offset, length];
    // SAFETY: BLKDISCARD reads two u64 byte counts from a live buffer.
    let result = unsafe { libc::ioctl(file.as_raw_fd(), libc::_IO(0x12, 119), range.as_ptr()) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn punch_image_range(file: &File, offset: u64, length: u64) -> io::Result<()> {
    let offset = libc::off_t::try_from(offset).map_err(|_| invalid("image offset too large"))?;
    let size = libc::off_t::try_from(length).map_err(|_| invalid("image range too large"))?;
    // SAFETY: The caller supplies a live regular-file descriptor. The offset
    // and length are representable and the operation preserves file size.
    let result = unsafe {
        libc::fallocate(
            file.as_raw_fd(),
            libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
            offset,
            size,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn open_image(path: &Path, writable: bool) -> io::Result<(File, u64)> {
    // Reject block devices before opening them and check again on the open file.
    let expected = path.metadata()?;
    if !expected.is_file() {
        return Err(invalid("operation requires a regular image file"));
    }
    let file = OpenOptions::new()
        .read(true)
        .write(writable)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    let opened = file.metadata()?;
    if !opened.is_file() || opened.dev() != expected.dev() || opened.ino() != expected.ino() {
        return Err(invalid("image file changed while opening"));
    }
    if writable {
        file.try_lock()?;
    } else {
        file.try_lock_shared()?;
    }
    // A cooperating grow operation can finish between open and locking.
    let capacity = file.metadata()?.len();
    Ok((file, capacity))
}

fn display_path(path: Option<Vec<u8>>) -> String {
    path.map_or_else(
        || String::from("(unlinked)"),
        |path| format!("{:?}", OsStr::from_bytes(&path)),
    )
}

pub(super) fn check_image(file: &File, capacity: u64, repair: Repair<'_>) -> io::Result<u8> {
    let (mut volume, unreadable) = match repair {
        Repair::Copy(_) => Volume::open_for_copy_repair(ImageFile(file), capacity)?,
        Repair::Check | Repair::Salvage(_) => Volume::open_for_inspection(ImageFile(file), capacity)?,
        Repair::InPlace => (open_for_mutation(file, capacity)?, None),
    };
    if let Some(slot) = unreadable {
        eprintln!(
            "fsck.compressfs: checkpoint slot {slot} could not be read, inspecting sequence {}",
            volume.current.sequence
        );
    }
    if let Repair::Copy(output) = repair {
        let sequence = volume.repair_sequence(true)?;
        publish(output, |destination| {
            destination.set_len(capacity)?;
            volume.repair_copy(ImageFile(destination), sequence)?;
            Ok(())
        })?;
        println!("Published a repaired copy with two checkpoints from sequence {sequence}");
        return Ok(1);
    }
    if let Repair::Salvage(output) = repair {
        let mut damaged = Vec::new();
        publish(output, |destination| {
            destination.set_len(capacity)?;
            damaged = volume.salvage_copy(ImageFile(destination))?;
            Ok(())
        })?;
        for (range, error) in &damaged {
            let (inode, chunk) = range.key;
            let offset = u64::from(chunk) * crate::format::CHUNK as u64;
            let path = display_path(volume.inode_path(volume.current.sequence, inode));
            eprintln!(
                "fsck.compressfs: replaced inode slot {inode} logical byte range {offset}..{} with a hole in {path} (payload at image offset {}): {error}",
                offset + u64::from(range.extent.visible),
                range.extent.offset
            );
        }
        println!(
            "Published a salvage copy with {} damaged extent(s) omitted",
            damaged.len()
        );
        return Ok(1);
    }
    let verification = if matches!(repair, Repair::Check) {
        let scan = volume.scan_payloads()?;
        if !scan.findings.is_empty() {
            let newest = volume.current.sequence;
            let mut newest_complete = true;
            let mut older_complete = scan.checkpoints == 2;
            for finding in scan.findings {
                if finding.sequence == newest {
                    newest_complete = false;
                } else {
                    older_complete = false;
                }
                let (inode, chunk) = finding.range.key;
                let offset = u64::from(chunk) * crate::format::CHUNK as u64;
                let path = display_path(volume.inode_path(finding.sequence, inode));
                eprintln!(
                    "fsck.compressfs: damaged payload at image offset {} in checkpoint {}, inode slot {inode}, logical byte range {offset}..{} in {path}: {}",
                    finding.range.extent.offset,
                    finding.sequence,
                    offset + u64::from(finding.range.extent.visible),
                    finding.reason
                );
            }
            if newest_complete || older_complete {
                let sequence = if newest_complete { newest } else { newest - 1 };
                eprintln!(
                    "fsck.compressfs: newest verified recovery checkpoint is sequence {sequence}"
                );
            } else {
                eprintln!("fsck.compressfs: no readable checkpoint has a complete payload set");
            }
            return Ok(if scan.read_errors || unreadable.is_some() {
                8
            } else {
                4
            });
        }
        Ok((
            volume.current.sequence,
            scan.checkpoints,
            scan.unique_payloads,
        ))
    } else {
        volume.verify()
    };
    if unreadable.is_some() {
        let (sequence, _, payloads) = verification?;
        println!("Verified readable sequence {sequence}, {payloads} unique payload(s)");
        return Ok(8);
    }
    let needs_repair = match &verification {
        Ok(_) => !volume.has_complete_root_set()?,
        Err(error) => error.kind() == io::ErrorKind::InvalidData,
    };
    if needs_repair && matches!(repair, Repair::InPlace) {
        let sequence = match verification {
            Ok((sequence, _, _)) => sequence,
            Err(error) if volume.checkpoint_count() == 1 => return Err(error),
            Err(_) => volume.repair_sequence_after_damage(false)?,
        };
        volume.repair_in_place(sequence)?;
        println!("Rebuilt checkpoint redundancy from sequence {sequence}");
        return Ok(1);
    }
    let (sequence, roots, payloads) = verification?;
    println!("Verified v{} sequence {sequence}, {roots} valid checkpoint(s), {payloads} unique payload(s)", volume.current.version);
    if needs_repair {
        eprintln!("fsck.compressfs: checkpoint redundancy is degraded");
        return Ok(4);
    }
    Ok(0)
}
