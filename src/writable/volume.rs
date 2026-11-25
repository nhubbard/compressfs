// SPDX-License-Identifier: GPL-2.0-only
use super::wire::*;
use crate::{
    codec,
    format::{crc32, valid_name, CHUNK},
};
use std::{cell::OnceCell, collections::BTreeMap, fmt, io};

pub const MAX_WRITE: usize = 16 * CHUNK;

pub trait Device {
    fn read(&self, offset: u64, bytes: &mut [u8]) -> io::Result<()>;
    fn write(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()>;
    fn flush(&mut self) -> io::Result<()>;
}

impl<D: Device> Device for &mut D {
    fn read(&self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        D::read(self, offset, bytes)
    }

    fn write(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        D::write(self, offset, bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        D::flush(self)
    }
}

pub struct Volume<D> {
    pub(crate) device: D,
    pub(crate) current: Checkpoint,
    pub(crate) snapshot: Snapshot,
    previous: Option<Snapshot>,
    retained_ranges: OnceCell<BTreeMap<u64, LiveExtent>>,
    frozen: bool,
}

pub(super) struct PayloadScan {
    pub checkpoints: usize,
    pub unique_payloads: usize,
    pub findings: Vec<PayloadFinding>,
    pub read_errors: bool,
}

#[derive(Default)]
pub(super) struct FreeSpace {
    pub bytes: u64,
    pub ranges: u64,
    pub largest: u64,
}

pub(super) struct PayloadFinding {
    pub sequence: u64,
    pub range: Range,
    pub reason: String,
}

fn bad_input(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

#[derive(Debug)]
struct PayloadError {
    offset: u64,
    source: io::Error,
}

impl fmt::Display for PayloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "payload at image offset {}: {}",
            self.offset, self.source
        )
    }
}

impl std::error::Error for PayloadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

fn recoverable_payload(error: &io::Error, copy_only: bool) -> bool {
    error.kind() == io::ErrorKind::InvalidData
        || (copy_only
            && error
                .get_ref()
                .and_then(|cause| cause.downcast_ref::<PayloadError>())
                .is_some_and(|cause| cause.source.raw_os_error() == Some(libc::EIO)))
}

fn full() -> io::Error {
    io::Error::from(io::ErrorKind::StorageFull)
}

#[derive(PartialEq, Eq)]
struct LiveExtent {
    end: u64,
    key: (u32, u32),
    payload: Extent,
}

fn live_ranges(
    snapshot: &Snapshot,
    previous: Option<&Snapshot>,
    data: u64,
) -> io::Result<BTreeMap<u64, LiveExtent>> {
    let mut ranges = BTreeMap::new();
    for root in previous.into_iter().chain([snapshot]) {
        for (&key, extent) in &root.extents {
            // A truncate can narrow visibility without changing the immutable payload.
            let payload = Extent {
                visible: extent.logical,
                ..*extent
            };
            let value = LiveExtent {
                end: extent.end(),
                key,
                payload,
            };
            if let Some(old) = ranges.get(&extent.offset) {
                if *old != value {
                    return Err(corrupt("checkpoints alias different payloads"));
                }
            } else {
                ranges.insert(extent.offset, value);
            }
        }
    }
    let mut end = data;
    for (&start, value) in &ranges {
        if start < end {
            return Err(corrupt("overlap between retained checkpoints"));
        }
        end = value.end;
    }
    Ok(ranges)
}

fn roots(device: &impl Device, slot: u64, capacity: u64) -> io::Result<(Checkpoint, Snapshot)> {
    let checkpoint = read_checkpoint(device, slot, capacity)?;
    let mut metadata = vec![0; checkpoint.length];
    device.read(checkpoint.bank(), &mut metadata)?;
    let root = Snapshot::decode(&metadata, &checkpoint)?;
    Ok((checkpoint, root))
}

fn read_checkpoint(device: &impl Device, slot: u64, capacity: u64) -> io::Result<Checkpoint> {
    let mut header = [0; BLOCK as usize];
    device.read(slot * BLOCK, &mut header)?;
    Checkpoint::decode(&header, slot, capacity).map_err(|e| corrupt(e.0))
}

impl<D: Device> Volume<D> {
    pub fn format(
        mut device: D,
        capacity: u64,
        version: u32,
        uuid: [u8; 16],
        mut names: Vec<Vec<u8>>,
    ) -> io::Result<Self> {
        names.sort_unstable();
        if !matches!(version, 2..=4)
            || names.len() > MAX_FILES
            || names.windows(2).any(|pair| pair[0] == pair[1])
            || names.iter().any(|name| !valid_name(name))
            || capacity < data_start(version) + BLOCK
            || !capacity.is_multiple_of(BLOCK)
            || uuid == [0; 16]
        {
            return Err(bad_input("invalid v2 geometry or file names"));
        }
        let snapshot = Snapshot {
            file_width: if version >= 3 { OWNED_FILE } else { FILE },
            files: names
                .into_iter()
                .map(|name| FileRecord {
                    name,
                    size: 0,
                    mtime_ns: 0,
                    attrs: FileAttrs::default(),
                    orphan: false,
                    directory: false,
                    parent: 0,
                })
                .collect(),
            ..Snapshot::default()
        };
        let bytes = snapshot.encode();
        let current = Checkpoint {
            version,
            uuid,
            capacity,
            sequence: 0,
            length: bytes.len(),
            snapshot_crc: crc32(&bytes),
        };
        // Formatting requires fresh storage. Clear both slots before publishing the first root.
        device.write(0, &[0; (2 * BLOCK) as usize])?;
        device.write(current.bank(), &bytes)?;
        device.flush()?;
        device.write(0, &current.encode())?;
        device.flush()?;
        let volume = Self::open(device, capacity)?;
        if volume.current != current
            || volume.snapshot != snapshot
            || volume.checkpoint_count() != 1
            || !volume.has_complete_root_set()?
        {
            return Err(corrupt("unexpected checkpoint after format"));
        }
        Ok(volume)
    }

    pub fn open(device: D, capacity: u64) -> io::Result<Self> {
        Self::open_inner(device, capacity, false, false).map(|(volume, _)| volume)
    }

    pub fn open_for_inspection(device: D, capacity: u64) -> io::Result<(Self, Option<u64>)> {
        Self::open_inner(device, capacity, true, false)
    }

    pub(super) fn open_for_copy_repair(device: D, capacity: u64) -> io::Result<(Self, Option<u64>)> {
        Self::open_inner(device, capacity, true, true)
    }

    fn open_inner(
        device: D,
        capacity: u64,
        allow_unreadable: bool,
        allow_allocation_conflict: bool,
    ) -> io::Result<(Self, Option<u64>)> {
        // With an unreadable slot, only a separate destination can be written.
        let mut unreadable = None;
        let mut read = |slot| match roots(&device, slot, capacity) {
            Ok(root) => Ok(Some(root)),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => Ok(None),
            Err(e) if allow_unreadable && e.raw_os_error() == Some(libc::EIO) => {
                unreadable = Some((slot, e));
                Ok(None)
            }
            Err(e) => Err(e),
        };
        let a = read(0)?;
        let b = read(1)?;
        let ((current, snapshot), previous) = match (a, b) {
            (Some(a), Some(b)) => {
                let (latest, old) = if a.0.sequence > b.0.sequence {
                    (a, b)
                } else {
                    (b, a)
                };
                if latest.0.uuid != old.0.uuid
                    || latest.0.version != old.0.version
                    || latest.0.sequence - old.0.sequence != 1
                    || latest.0.capacity < old.0.capacity
                    || old.1.files.len() > latest.1.files.len()
                    || (latest.0.version == 2
                        && !old.1.files.iter().map(|file| &file.name).eq(latest
                            .1
                            .files
                            .iter()
                            .map(|file| &file.name)))
                    || old.1.files.iter().zip(&latest.1.files).any(|(old, new)| {
                        (old.orphan && !new.name.is_empty())
                            || (old.name.is_empty() && !old.orphan && (new.orphan || new.size != 0))
                            || (!old.name.is_empty()
                                && (!new.name.is_empty() || new.orphan)
                                && old.directory != new.directory)
                    })
                {
                    return Err(corrupt("conflicting checkpoints"));
                }
                (latest, Some(old.1))
            }
            (Some(a), None) | (None, Some(a)) => (a, None),
            (None, None) => {
                return Err(unreadable.map_or_else(|| corrupt("no valid checkpoint"), |(_, e)| e));
            }
        };
        let data = data_start(current.version);
        let ranges = match live_ranges(&snapshot, previous.as_ref(), data) {
            Ok(ranges) => Some(ranges),
            Err(error) => {
                // Only copy repair may open a pair with conflicting allocation
                // ownership. Both roots must still be structurally valid alone.
                let old = previous.as_ref().filter(|_| allow_allocation_conflict).ok_or(error)?;
                live_ranges(old, None, data)?;
                live_ranges(&snapshot, None, data)?;
                None
            }
        };
        let unreadable = unreadable.map(|(slot, _)| slot);
        Ok((
            Self {
                device,
                current,
                snapshot,
                previous,
                frozen: unreadable.is_some() || ranges.is_none(),
                retained_ranges: ranges.map_or_else(OnceCell::new, OnceCell::from),
            },
            unreadable,
        ))
    }

    fn child(&self, parent: u16, name: &[u8]) -> Option<usize> {
        self.snapshot
            .files
            .iter()
            .position(|file| file.parent == parent && !file.name.is_empty() && file.name == name)
    }

    pub fn inode(&self, path: &[u8]) -> io::Result<u32> {
        let mut parent = 0;
        let path = path.strip_prefix(b"/").unwrap_or(path);
        let mut parts = path.split(|&byte| byte == b'/').peekable();
        while let Some(part) = parts.next() {
            let index = self.child(parent, part).ok_or(io::ErrorKind::NotFound)?;
            if parts.peek().is_none() {
                return Ok(index as u32);
            }
            if !self.snapshot.files[index].directory {
                return Err(io::ErrorKind::NotADirectory.into());
            }
            parent = index as u16 + 1;
        }
        Err(io::ErrorKind::NotFound.into())
    }

    #[cfg(test)]
    pub fn create(&mut self, name: &[u8], mtime_ns: u64) -> io::Result<()> {
        self.create_node(name, mtime_ns, false)
    }

    pub fn inode_path(&self, sequence: u64, inode: u32) -> Option<Vec<u8>> {
        let snapshot = if sequence == self.current.sequence {
            &self.snapshot
        } else if self.current.sequence.checked_sub(1) == Some(sequence) {
            self.previous.as_ref()?
        } else {
            return None;
        };
        let mut file = snapshot.files.get(inode as usize)?;
        let mut components = Vec::new();
        loop {
            if file.name.is_empty() {
                return None;
            }
            components.push(file.name.as_slice());
            if file.parent == 0 {
                break;
            }
            file = snapshot.files.get(usize::from(file.parent) - 1)?;
        }
        let mut path = Vec::new();
        for name in components.into_iter().rev() {
            path.push(b'/');
            path.extend_from_slice(name);
        }
        Some(path)
    }

    fn split_parent<'a>(&self, path: &'a [u8], default: u16) -> io::Result<(u16, &'a [u8])> {
        match path.iter().rposition(|&byte| byte == b'/') {
            Some(split) => {
                if split == 0 {
                    return Ok((0, &path[1..]));
                }
                let index = self.inode(&path[..split])? as usize;
                if !self.snapshot.files[index].directory {
                    return Err(io::ErrorKind::NotADirectory.into());
                }
                Ok((index as u16 + 1, &path[split + 1..]))
            }
            None => Ok((default, path)),
        }
    }

    pub fn create_node(&mut self, path: &[u8], mtime_ns: u64, directory: bool) -> io::Result<()> {
        let (parent, name) = self.split_parent(path, 0)?;
        if self.current.version < 3 || !valid_name(name) {
            return Err(bad_input(
                "creation requires a v3 or v4 image and a valid name",
            ));
        }
        if self.child(parent, name).is_some() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let slot = if self.snapshot.files.len() < MAX_FILES {
            self.snapshot.files.len()
        } else {
            self.snapshot
                .files
                .iter()
                .position(|file| file.name.is_empty() && !file.orphan)
                .ok_or_else(full)?
        };
        let mut transaction = self.transaction()?;
        transaction.snapshot.file_width = transaction.snapshot.file_width.max(OWNED_FILE);
        let record = FileRecord {
            name: name.to_vec(),
            orphan: false,
            directory,
            parent,
            size: 0,
            mtime_ns,
            attrs: FileAttrs {
                ctime_ns: mtime_ns,
                mode: if directory { 0o755 } else { 0o644 },
                ..FileAttrs::default()
            },
        };
        if slot == transaction.snapshot.files.len() {
            transaction.snapshot.files.push(record);
        } else {
            transaction.snapshot.files[slot] = record;
        }
        self.commit(transaction)
    }

    pub fn rename(&mut self, file: u32, path: &[u8]) -> io::Result<()> {
        let (parent, name) = self.split_parent(path, self.snapshot.files[file as usize].parent)?;
        if self.current.version < 3 || !valid_name(name) {
            return Err(bad_input(
                "rename requires a v3 or v4 image and a valid name",
            ));
        }
        if let Some(existing) = self.child(parent, name) {
            return if existing == file as usize {
                Ok(())
            } else {
                Err(io::ErrorKind::AlreadyExists.into())
            };
        }
        let mut transaction = self.transaction()?;
        let record = &mut transaction.snapshot.files[file as usize];
        record.name = name.to_vec();
        record.parent = parent;
        self.commit(transaction)
    }

    pub fn exchange(&mut self, first: u32, second: u32) -> io::Result<()> {
        if self.current.version < 3 {
            return Err(bad_input("exchange requires a v3 or v4 image"));
        }
        if first == second {
            return Ok(());
        }
        let mut tx = self.transaction()?;
        let (lo, hi) = (first.min(second) as usize, first.max(second) as usize);
        let (left, right) = tx.snapshot.files.split_at_mut(hi);
        std::mem::swap(&mut left[lo].name, &mut right[0].name);
        std::mem::swap(&mut left[lo].parent, &mut right[0].parent);
        self.commit(tx)
    }

    pub fn remove(&mut self, file: u32) -> io::Result<()> {
        if self.current.version < 3 {
            return Err(bad_input("remove requires a v3 or v4 image"));
        }
        if self
            .snapshot
            .files
            .iter()
            .any(|record| u32::from(record.parent) == file + 1)
        {
            return Err(io::ErrorKind::DirectoryNotEmpty.into());
        }
        let mut tx = self.transaction()?;
        let record = tx
            .snapshot
            .files
            .get_mut(file as usize)
            .filter(|record| !record.name.is_empty())
            .ok_or(io::ErrorKind::NotFound)?;
        record.name.clear();
        record.directory = false;
        record.parent = 0;
        record.size = 0;
        record.mtime_ns = 0;
        record.attrs = FileAttrs::default();
        tx.snapshot.extents.retain(|&(owner, _), _| owner != file);
        self.commit(tx)
    }

    pub fn size(&self, file: u32) -> io::Result<u64> {
        self.snapshot
            .files
            .get(file as usize)
            .ok_or_else(|| io::ErrorKind::NotFound.into())
            .and_then(|file| {
                if file.directory {
                    Err(io::ErrorKind::IsADirectory.into())
                } else {
                    Ok(file.size)
                }
            })
    }

    fn decode_extent(
        &self,
        extent: &Extent,
        packed: &mut [u8],
        output: &mut [u8],
    ) -> io::Result<()> {
        let dst = &mut output[..extent.logical as usize];
        if extent.codec == RAW {
            self.read_payload(extent, dst)?;
        } else {
            let packed = &mut packed[..extent.stored as usize];
            self.read_payload(extent, packed)?;
            codec::decode(packed, dst)?;
        }
        Ok(())
    }

    fn verify_extent(
        &self,
        extent: &Extent,
        packed: &mut [u8],
        scratch: &mut [u8],
        decoder: &mut codec::Decoder,
    ) -> io::Result<()> {
        let frame = &mut packed[..extent.stored as usize];
        self.read_payload(extent, frame)?;
        if extent.codec == ZSTD {
            decoder.verify(frame, &mut scratch[..extent.logical as usize])?;
        }
        Ok(())
    }

    fn read_payload(&self, extent: &Extent, bytes: &mut [u8]) -> io::Result<()> {
        self.device.read(extent.offset, bytes)?;
        if crc32(bytes) != extent.crc {
            return Err(corrupt("payload checksum mismatch"));
        }
        Ok(())
    }

    fn chunk(
        &self,
        file: u32,
        index: u32,
        packed: &mut Vec<u8>,
        output: &mut [u8],
    ) -> io::Result<()> {
        let Some(extent) = self.snapshot.extents.get(&(file, index)) else {
            output.fill(0);
            return Ok(());
        };
        if extent.codec == ZSTD && packed.len() < extent.stored as usize {
            packed.resize(extent.stored as usize, 0);
        }
        self.decode_extent(extent, packed, output)?;
        output[extent.visible as usize..].fill(0);
        Ok(())
    }

    fn retained_ranges(&self) -> io::Result<&BTreeMap<u64, LiveExtent>> {
        if let Some(ranges) = self.retained_ranges.get() {
            return Ok(ranges);
        }
        let ranges = live_ranges(
            &self.snapshot,
            self.previous.as_ref(),
            data_start(self.current.version),
        )?;
        Ok(self.retained_ranges.get_or_init(|| ranges))
    }

    pub(super) fn checkpoint_count(&self) -> usize {
        1 + usize::from(self.previous.is_some())
    }

    pub fn verify(&self) -> io::Result<(u64, usize, usize)> {
        let ranges = self.retained_ranges()?;
        self.verify_payloads(ranges.values().map(|entry| &entry.payload))?;
        Ok((self.current.sequence, self.checkpoint_count(), ranges.len()))
    }

    pub(super) fn scan_payloads(&self) -> io::Result<PayloadScan> {
        let ranges = self.retained_ranges()?;
        let mut packed = vec![0; MAX_STORED as usize];
        let mut decoded = vec![0; CHUNK];
        let mut decoder = codec::Decoder::default();
        let mut scan = PayloadScan {
            checkpoints: self.checkpoint_count(),
            unique_payloads: ranges.len(),
            findings: Vec::new(),
            read_errors: false,
        };
        for entry in ranges.values() {
            let error = match self.verify_extent(
                &entry.payload, &mut packed, &mut decoded, &mut decoder,
            ) {
                Ok(()) => continue,
                Err(error) if error.kind() == io::ErrorKind::InvalidData => error,
                Err(error) if error.raw_os_error() == Some(libc::EIO) => {
                    scan.read_errors = true;
                    error
                }
                Err(error) => return Err(error),
            };
            for (age, root) in [Some(&self.snapshot), self.previous.as_ref()]
                .into_iter()
                .enumerate()
            {
                if let Some(extent) = root.and_then(|root| root.extents.get(&entry.key)) {
                    if extent.offset == entry.payload.offset {
                        scan.findings.push(PayloadFinding {
                            sequence: self.current.sequence - age as u64,
                            range: Range {
                                key: entry.key,
                                extent: *extent,
                            },
                            reason: error.to_string(),
                        });
                    }
                }
            }
        }
        Ok(scan)
    }

    fn verify_payloads<'a>(&self, extents: impl IntoIterator<Item = &'a Extent>) -> io::Result<()> {
        let mut packed = vec![0; MAX_STORED as usize];
        let mut output = vec![0; CHUNK];
        let mut decoder = codec::Decoder::default();
        for extent in extents {
            let offset = extent.offset;
            self.verify_extent(extent, &mut packed, &mut output, &mut decoder)
                .map_err(|error| {
                    io::Error::new(
                        error.kind(),
                        PayloadError {
                            offset,
                            source: error,
                        },
                    )
                })?;
        }
        Ok(())
    }

    pub fn repair_sequence(&self, copy_only: bool) -> io::Result<u64> {
        if self.previous.is_none() {
            self.verify()?;
            return Ok(self.current.sequence);
        }
        match self.verify() {
            Ok(_) => return Err(bad_input("both checkpoints and all payloads are healthy")),
            Err(error) if recoverable_payload(&error, copy_only) => {}
            Err(error) => return Err(error),
        }
        self.repair_sequence_after_damage(copy_only)
    }

    // The caller already checked the union of both checkpoints' payloads.
    pub(super) fn repair_sequence_after_damage(&self, copy_only: bool) -> io::Result<u64> {
        let previous = self
            .previous
            .as_ref()
            .ok_or_else(|| corrupt("no alternate checkpoint to recover damaged payloads"))?;
        match self.verify_payloads(self.snapshot.extents.values()) {
            Ok(()) => Ok(self.current.sequence),
            Err(error) if recoverable_payload(&error, copy_only) => {
                self.verify_payloads(previous.extents.values())?;
                Ok(self.current.sequence - 1)
            }
            Err(error) => Err(error),
        }
    }

    pub fn grow(&mut self, capacity: u64) -> io::Result<bool> {
        if self.frozen {
            return Err(io::Error::other(
                "checkpoint outcome unknown; reopen the device",
            ));
        }
        if capacity < self.current.capacity || !capacity.is_multiple_of(BLOCK) {
            return Err(bad_input(
                "backing storage must cover the current capacity and be 4096-byte aligned",
            ));
        }
        self.verify()?;
        if capacity == self.current.capacity {
            return Ok(false);
        }
        // Leave the old geometry readable until the new checkpoint is durable.
        let mut transaction = self.transaction()?;
        transaction.capacity = capacity;
        self.commit_metadata_and_check(transaction)?;
        Ok(true)
    }

    pub fn reclaim(&mut self) -> io::Result<u64> {
        if self.frozen {
            return Err(io::Error::other(
                "checkpoint outcome unknown; reopen the device",
            ));
        }
        self.require_retained_roots()?;
        let ranges = self.retained_ranges()?;
        self.verify_payloads(ranges.values().map(|entry| &entry.payload))?;
        let used: u64 = ranges.iter().map(|(&start, entry)| entry.end - start).sum();
        let reclaimed = used - self.allocated_bytes();
        if reclaimed != 0 {
            let transaction = self.transaction()?;
            self.commit_metadata_and_check(transaction)?;
        }
        Ok(reclaimed)
    }

    fn commit_metadata_and_check(&mut self, transaction: Transaction) -> io::Result<()> {
        self.commit(transaction)?;
        // These operations leave the already verified payloads in place.
        self.frozen = true;
        let reopened = Volume::open(&mut self.device, self.current.capacity)?;
        if reopened.current != self.current
            || reopened.snapshot != self.snapshot
            || reopened.previous.as_ref() != self.previous.as_ref()
        {
            return Err(corrupt("new checkpoint was not recovered from the device"));
        }
        self.frozen = false;
        Ok(())
    }

    pub fn repair_in_place(&mut self, sequence: u64) -> io::Result<()> {
        if self.frozen {
            return Err(io::Error::other(
                "checkpoint outcome unknown; reopen the device",
            ));
        }
        let older = sequence != self.current.sequence;
        let expected = if older {
            self.previous
                .as_ref()
                .filter(|_| self.current.sequence.checked_sub(1) == Some(sequence))
                .ok_or_else(|| bad_input("invalid repair checkpoint sequence"))?
        } else {
            &self.snapshot
        };
        let (checkpoint, snapshot) = roots(&self.device, sequence % 2, self.current.capacity)
            .inspect_err(|_| self.frozen = true)?;
        if checkpoint.sequence != sequence
            || checkpoint.uuid != self.current.uuid
            || checkpoint.version != self.current.version
            || (!older && checkpoint != self.current)
            || &snapshot != expected
        {
            self.frozen = true;
            return Err(corrupt(
                "selected repair checkpoint changed before publication",
            ));
        }
        if older {
            self.snapshot = snapshot;
            self.current = checkpoint;
        }
        // A metadata-only commit selects the alternate slot and a bank other
        // than the selected root's. The verified root and its payloads stay intact.
        self.previous = None;
        self.retained_ranges.take();
        let result = self
            .transaction()
            .and_then(|transaction| self.commit(transaction));
        // The selected root may differ from the root the next open will see,
        // even if publication failed before writing the checkpoint slot.
        self.frozen = true;
        result?;
        let reopened = Volume::open(&mut self.device, self.current.capacity)?;
        if reopened.current != self.current
            || reopened.snapshot != self.snapshot
            || reopened.previous.as_ref() != Some(&self.snapshot)
        {
            return Err(corrupt("repair did not restore both checkpoints"));
        }
        reopened.verify()?;
        self.frozen = false;
        Ok(())
    }

    // Preserve only the verified root and its live payloads in the new image.
    // Then publish a second root through the normal checkpoint commit path.
    pub fn repair_copy(&self, device: D, sequence: u64) -> io::Result<()> {
        let snapshot = if sequence == self.current.sequence {
            &self.snapshot
        } else {
            self.previous
                .as_ref()
                .filter(|_| self.current.sequence.checked_sub(1) == Some(sequence))
                .ok_or_else(|| bad_input("invalid repair checkpoint sequence"))?
        };
        self.copy_verified_snapshot(device, snapshot, sequence)
    }

    pub fn salvage_copy(&self, device: D) -> io::Result<Vec<(Range, io::Error)>> {
        let mut snapshot = self.snapshot.clone();
        let mut damaged = Vec::new();
        let mut packed = vec![0; MAX_STORED as usize];
        let mut decoded = vec![0; CHUNK];
        let mut decoder = codec::Decoder::default();
        for (&key, &extent) in &self.snapshot.extents {
            match self.verify_extent(&extent, &mut packed, &mut decoded, &mut decoder) {
                Ok(()) => {}
                Err(error)
                    if error.kind() == io::ErrorKind::InvalidData
                        || error.raw_os_error() == Some(libc::EIO) =>
                {
                    snapshot.extents.remove(&key);
                    damaged.push((Range { key, extent }, error));
                }
                Err(error) => return Err(error),
            }
        }
        if damaged.is_empty() {
            return Err(bad_input("the selected checkpoint has no damaged payloads"));
        }
        self.copy_verified_snapshot(device, &snapshot, self.current.sequence)?;
        Ok(damaged)
    }

    fn copy_verified_snapshot(
        &self,
        mut device: D,
        snapshot: &Snapshot,
        sequence: u64,
    ) -> io::Result<()> {
        self.copy_payloads(&mut device, snapshot.extents.values(), 0)?;
        let current = self.write_root(
            &mut device,
            snapshot,
            sequence,
            self.current.capacity,
            self.current.version,
        )?;
        let mut copy = Self::open(device, current.capacity)?;
        if copy.current != current || &copy.snapshot != snapshot || copy.checkpoint_count() != 1 {
            return Err(corrupt(
                "repaired copy did not retain the selected checkpoint",
            ));
        }
        let transaction = copy.transaction()?;
        copy.commit(transaction)?;
        let reopened = Volume::open(&mut copy.device, current.capacity)?;
        if reopened.current != copy.current
            || &reopened.snapshot != snapshot
            || reopened.previous.as_ref() != Some(snapshot)
        {
            return Err(corrupt("repaired copy did not retain both checkpoints"));
        }
        reopened.verify()?;
        Ok(())
    }

    pub(super) fn has_complete_root_set(&self) -> io::Result<bool> {
        if self.previous.is_some() {
            return Ok(true);
        }
        if self.current.sequence != 0 {
            return Ok(false);
        }
        let mut alternate = [0; BLOCK as usize];
        self.device
            .read((1 - self.current.slot()) * BLOCK, &mut alternate)?;
        Ok(alternate.iter().all(|&byte| byte == 0))
    }

    fn require_retained_roots(&self) -> io::Result<()> {
        if !self.has_complete_root_set()? {
            return Err(bad_input("repair degraded checkpoints before proceeding"));
        }
        Ok(())
    }

    pub(super) fn allocated_bytes(&self) -> u64 {
        self.snapshot
            .extents
            .values()
            .map(|extent| blocks(u64::from(extent.stored)))
            .sum()
    }

    pub(super) fn free_space(&self) -> io::Result<FreeSpace> {
        let mut stats = FreeSpace::default();
        self.visit_free_ranges(|_, length| {
            stats.bytes += length;
            stats.ranges += 1;
            stats.largest = stats.largest.max(length);
            Ok(())
        })?;
        Ok(stats)
    }

    pub fn visit_free_ranges(
        &self,
        mut visit: impl FnMut(u64, u64) -> io::Result<()>,
    ) -> io::Result<()> {
        self.require_retained_roots()?;
        let mut cursor = data_start(self.current.version);
        let ranges = self.retained_ranges()?;
        for (&start, extent) in ranges {
            if start > cursor {
                visit(cursor, start - cursor)?;
            }
            cursor = extent.end;
        }
        if cursor < self.current.capacity {
            visit(cursor, self.current.capacity - cursor)?;
        }
        Ok(())
    }

    pub fn copy_retained(&self, mut device: D, capacity: u64, version: u32) -> io::Result<()> {
        let shift = data_start(version)
            .checked_sub(data_start(self.current.version))
            .ok_or_else(|| bad_input("cannot shrink the reserved metadata area"))?;
        if self
            .current
            .capacity
            .checked_add(shift)
            .is_none_or(|minimum| capacity < minimum)
            || !capacity.is_multiple_of(BLOCK)
        {
            return Err(bad_input(
                "invalid capacity for the copied checkpoint geometry",
            ));
        }
        self.require_retained_roots()?;
        let ranges = self.retained_ranges()?;
        self.copy_payloads(
            &mut device,
            ranges.values().map(|entry| &entry.payload),
            shift,
        )?;
        let publish =
            |destination: &mut D, snapshot: &Snapshot, sequence| -> io::Result<Checkpoint> {
                if shift == 0 {
                    self.write_root(destination, snapshot, sequence, capacity, version)
                } else {
                    let mut relocated = snapshot.clone();
                    for extent in relocated.extents.values_mut() {
                        extent.offset = extent
                            .offset
                            .checked_add(shift)
                            .ok_or_else(|| bad_input("relocated payload offset overflows"))?;
                    }
                    self.write_root(destination, &relocated, sequence, capacity, version)
                }
            };
        let previous = self
            .previous
            .as_ref()
            .map(|snapshot| publish(&mut device, snapshot, self.current.sequence - 1))
            .transpose()?;
        let expected = publish(&mut device, &self.snapshot, self.current.sequence)?;
        // Copying checks the stored CRC. Decode the destination so the full
        // verification also checks the bytes that will actually be published.
        let reopened = Self::open(device, capacity)?;
        if reopened.current != expected || reopened.checkpoint_count() != self.checkpoint_count() {
            return Err(corrupt("copy did not retain all source checkpoints"));
        }
        if let Some(previous) = previous {
            if read_checkpoint(&reopened.device, previous.slot(), capacity)? != previous {
                return Err(corrupt("copy did not retain the expected older checkpoint"));
            }
        } else {
            reopened.require_retained_roots()?;
        }
        reopened.verify()?;
        Ok(())
    }

    fn copy_payloads<'a>(
        &self,
        destination: &mut D,
        extents: impl IntoIterator<Item = &'a Extent>,
        shift: u64,
    ) -> io::Result<()> {
        let mut payload = vec![0; MAX_STORED as usize];
        for extent in extents {
            let bytes = &mut payload[..extent.stored as usize];
            self.device.read(extent.offset, bytes)?;
            if crc32(bytes) != extent.crc {
                return Err(corrupt("payload checksum mismatch while copying"));
            }
            let offset = extent
                .offset
                .checked_add(shift)
                .ok_or_else(|| bad_input("relocated payload offset overflows"))?;
            destination.write(offset, bytes)?;
        }
        Ok(())
    }

    fn write_root(
        &self,
        destination: &mut D,
        snapshot: &Snapshot,
        sequence: u64,
        capacity: u64,
        version: u32,
    ) -> io::Result<Checkpoint> {
        let metadata = snapshot.encode();
        let checkpoint = Checkpoint {
            version,
            sequence,
            capacity,
            length: metadata.len(),
            snapshot_crc: crc32(&metadata),
            ..self.current.clone()
        };
        destination.write(checkpoint.bank(), &metadata)?;
        destination.flush()?;
        destination.write(checkpoint.slot() * BLOCK, &checkpoint.encode())?;
        destination.flush()?;
        Ok(checkpoint)
    }

    pub fn read(&self, file: u32, offset: u64, output: &mut [u8]) -> io::Result<usize> {
        let total = self
            .size(file)?
            .saturating_sub(offset)
            .min(output.len() as u64) as usize;
        if total == 0 {
            return Ok(0);
        }
        let mut copied = 0;
        let mut scratch = Vec::new();
        let mut packed = Vec::new();
        while copied < total {
            let at = offset + copied as u64;
            let index = (at / CHUNK as u64) as u32;
            let within = (at % CHUNK as u64) as usize;
            let len = (total - copied).min(CHUNK - within);
            let destination = &mut output[copied..copied + len];
            if len == CHUNK {
                self.chunk(file, index, &mut packed, destination)?;
            } else {
                scratch.resize(CHUNK, 0);
                self.chunk(file, index, &mut packed, &mut scratch)?;
                destination.copy_from_slice(&scratch[within..within + len]);
            }
            copied += len;
        }
        Ok(total)
    }

    pub fn write(&mut self, file: u32, offset: u64, input: &[u8], mtime_ns: u64) -> io::Result<()> {
        let old_size = self.size(file)?;
        if input.is_empty() {
            return Ok(());
        }
        if input.len() > MAX_WRITE {
            return Err(bad_input("write exceeds the transaction limit"));
        }
        let end = offset
            .checked_add(input.len() as u64)
            .filter(|&end| end <= MAX_SIZE)
            .ok_or_else(|| bad_input("write exceeds maximum file size"))?;
        let size = old_size.max(end);
        let mut txn = self.transaction()?;
        let retained = self.retained_ranges()?;
        let mut copied = 0;
        let mut packed = Vec::new();
        while copied < input.len() {
            let at = offset + copied as u64;
            let base = at / CHUNK as u64 * CHUNK as u64;
            let within = (at - base) as usize;
            let index = (base / CHUNK as u64) as u32;
            let len = (input.len() - copied).min(CHUNK - within);
            let mut data = vec![0; CHUNK];
            if within != 0 || len != CHUNK {
                self.chunk(file, index, &mut packed, &mut data)?;
            }
            data[within..within + len].copy_from_slice(&input[copied..copied + len]);
            data.truncate((size - base).min(CHUNK as u64) as usize);
            txn.stage(
                retained,
                (file, index),
                data,
                RAW,
                (size - base).min(CHUNK as u64) as u32,
            )?;
            copied += len;
        }
        txn.snapshot.files[file as usize].size = size;
        txn.snapshot.files[file as usize].mtime_ns = mtime_ns;
        txn.snapshot.files[file as usize].attrs.ctime_ns = mtime_ns;
        self.commit(txn)
    }

    pub fn truncate(&mut self, file: u32, size: u64, mtime_ns: u64) -> io::Result<()> {
        let old = self.size(file)?;
        if size == old {
            return Ok(());
        }
        if size > MAX_SIZE {
            return Err(bad_input("truncate exceeds maximum file size"));
        }
        let mut txn = self.transaction()?;
        if size < old {
            let chunks = size.div_ceil(CHUNK as u64);
            txn.snapshot
                .extents
                .retain(|&(ino, index), _| ino != file || u64::from(index) < chunks);
            let tail = (size % CHUNK as u64) as u32;
            if tail != 0 {
                let index = (chunks - 1) as u32;
                if let Some(extent) = txn.snapshot.extents.get_mut(&(file, index)) {
                    extent.visible = extent.visible.min(tail);
                }
            }
        }
        txn.snapshot.files[file as usize].size = size;
        txn.snapshot.files[file as usize].mtime_ns = mtime_ns;
        txn.snapshot.files[file as usize].attrs.ctime_ns = mtime_ns;
        self.commit(txn)
    }

    pub fn recompress(&mut self, file: u32, index: u32, level: i32) -> io::Result<bool> {
        if ![10, 19].contains(&level) {
            return Err(bad_input("recompression level must be 10 or 19"));
        }
        self.size(file)?;
        let Some(old) = self.snapshot.extents.get(&(file, index)) else {
            return Ok(false);
        };
        let mut decoded = vec![0; CHUNK];
        self.chunk(file, index, &mut Vec::new(), &mut decoded)?;
        let packed = codec::encode(&decoded[..old.visible as usize], level)?;
        if blocks(packed.len() as u64) >= blocks(old.stored as u64) {
            return Ok(false);
        }
        let mut txn = self.transaction()?;
        txn.stage(
            self.retained_ranges()?,
            (file, index),
            packed,
            ZSTD,
            old.visible,
        )?;
        self.commit(txn)?;
        Ok(true)
    }

    fn transaction(&self) -> io::Result<Transaction> {
        if self.frozen {
            return Err(io::Error::other(
                "checkpoint outcome unknown; reopen the device",
            ));
        }
        Ok(Transaction {
            reservations: BTreeMap::new(),
            capacity: self.current.capacity,
            version: self.current.version,
            allocation_cursor: data_start(self.current.version),
            last_allocation_size: 0,
            sequence: self
                .current
                .sequence
                .checked_add(1)
                .ok_or_else(|| io::Error::other("checkpoint sequence exhausted"))?,
            snapshot: self.snapshot.clone(),
            payloads: Vec::new(),
        })
    }

    fn commit(&mut self, txn: Transaction) -> io::Result<()> {
        let bytes = txn.snapshot.encode();
        let checkpoint = Checkpoint {
            sequence: txn.sequence,
            capacity: txn.capacity,
            length: bytes.len(),
            snapshot_crc: crc32(&bytes),
            ..self.current.clone()
        };
        // The transaction already owns the candidate snapshot. Validate the
        // encoded tables without rebuilding that snapshot or rechecking the CRC
        // just computed from these bytes.
        let view = View::tables(
            &bytes,
            checkpoint.capacity,
            checkpoint.sequence,
            checkpoint.version,
        )
        .map_err(|error| corrupt(error.0))?;
        let mut ranges = vec![Range::default(); view.extents];
        view.validate(checkpoint.version, &mut ranges, |_| {})
            .map_err(|error| corrupt(error.0))?;
        for (offset, payload) in txn.payloads {
            self.device.write(offset, &payload)?;
        }
        self.device.write(checkpoint.bank(), &bytes)?;
        self.device.flush()?;

        // From this point even a device error can leave a valid new checkpoint.
        self.frozen = true;
        self.device
            .write(checkpoint.slot() * BLOCK, &checkpoint.encode())?;
        self.device.flush()?;
        self.previous = Some(std::mem::replace(&mut self.snapshot, txn.snapshot));
        self.current = checkpoint;
        self.retained_ranges.take();
        self.frozen = false;
        Ok(())
    }
}

struct Transaction {
    version: u32,
    reservations: BTreeMap<u64, u64>,
    capacity: u64,
    allocation_cursor: u64,
    last_allocation_size: u64,
    sequence: u64,
    snapshot: Snapshot,
    payloads: Vec<(u64, Vec<u8>)>,
}

impl Transaction {
    fn stage(
        &mut self,
        retained: &BTreeMap<u64, LiveExtent>,
        key: (u32, u32),
        bytes: Vec<u8>,
        codec: u32,
        logical: u32,
    ) -> io::Result<()> {
        if !self.snapshot.extents.contains_key(&key)
            && self.snapshot.extents.len() == max_extents(self.version)
        {
            return Err(full());
        }
        let allocated = blocks(bytes.len() as u64);
        // Earlier holes were too small for the last reservation. A shorter
        // allocation may fit there, so restart first-fit in that case.
        let mut offset = if allocated < self.last_allocation_size {
            data_start(self.version)
        } else {
            self.allocation_cursor
        };
        let mut live = retained
            .range(offset..)
            .map(|(&start, entry)| (start, entry.end))
            .peekable();
        let mut staged = self
            .reservations
            .range(offset..)
            .map(|(&start, &end)| (start, end))
            .peekable();
        let occupied = std::iter::from_fn(|| match (live.peek(), staged.peek()) {
            (Some(a), Some(b)) if b.0 < a.0 => staged.next(),
            (Some(_), _) => live.next(),
            _ => staged.next(),
        });
        for (start, end) in occupied {
            if start - offset >= allocated {
                break;
            }
            offset = end;
        }
        let end = offset
            .checked_add(allocated)
            .filter(|&end| end <= self.capacity)
            .ok_or_else(full)?;
        self.reservations.insert(offset, end);
        self.allocation_cursor = end;
        self.last_allocation_size = allocated;
        self.snapshot.extents.insert(
            key,
            Extent {
                offset,
                id: self.sequence,
                stored: bytes.len() as u32,
                logical,
                visible: logical,
                codec,
                crc: crc32(&bytes),
            },
        );
        self.payloads.push((offset, bytes));
        Ok(())
    }
}
