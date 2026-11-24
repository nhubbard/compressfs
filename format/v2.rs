// SPDX-License-Identifier: GPL-2.0-only

use crate::format::{crc32, crc32_parts, valid_name, CHUNK, NAME_MAX};

#[derive(Debug)]
pub(crate) struct Invalid(#[allow(dead_code, reason = "offline diagnostic text")] pub &'static str);

type Result<T> = core::result::Result<T, Invalid>;

pub(crate) const BLOCK: u64 = 4096;
pub(crate) const BANK: u64 = 256 * 1024;
pub(crate) const DATA: u64 = 2 * BLOCK + 3 * BANK;
pub(crate) const MAX_FILES: usize = 256;
pub(crate) const MAX_EXTENTS: usize = 4096;

pub(crate) const fn bank_size(version: u32) -> u64 {
    if version == 4 {
        8 * 1024 * 1024
    } else {
        BANK
    }
}

pub(crate) const fn data_start(version: u32) -> u64 {
    if version == 4 {
        2 * BLOCK + 3 * bank_size(version)
    } else {
        DATA
    }
}

pub(crate) const fn max_extents(version: u32) -> usize {
    if version == 4 {
        131_072
    } else {
        MAX_EXTENTS
    }
}
pub(crate) const MAX_SIZE: u64 = CHUNK as u64 * (u32::MAX as u64 + 1);
pub(crate) const MAX_STORED: u32 = crate::format::MAX_STORED as u32;
pub(crate) const RAW: u32 = 0;
pub(crate) const ZSTD: u32 = 1;
pub(crate) const MAGIC: &[u8; 8] = b"CFS2COW\0";
pub(crate) const FILE: usize = 88;
pub(crate) const RETIRED: u8 = 1;
pub(crate) const ORPHAN: u8 = 2;
pub(crate) const DIRECTORY: u8 = 3;
pub(crate) const ORPHAN_DIR: u8 = 4;

pub(crate) fn is_orphan(state: u8) -> bool {
    matches!(state, ORPHAN | ORPHAN_DIR)
}

pub(crate) fn is_directory(state: u8) -> bool {
    matches!(state, DIRECTORY | ORPHAN_DIR)
}
pub(crate) const OWNED_FILE: usize = 100;
pub(crate) const OWNED_RECORDS: u32 = 1 << 31;
pub(crate) const TIMED_RECORDS: u32 = 1 << 30;
pub(crate) const TIMED_FILE: usize = 108;
pub(crate) const ATIME_RECORDS: u32 = 1 << 29;
pub(crate) const ATIME_FILE: usize = 116;
const FILE_FLAGS: u32 = OWNED_RECORDS | TIMED_RECORDS | ATIME_RECORDS;

pub(crate) fn extent_count_word(width: usize, count: usize) -> u32 {
    count as u32
        | match width {
            ATIME_FILE => FILE_FLAGS,
            TIMED_FILE => OWNED_RECORDS | TIMED_RECORDS,
            OWNED_FILE => OWNED_RECORDS,
            _ => 0,
        }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FileAttrs {
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) mode: u16,
    pub(crate) ctime_ns: u64,
    pub(crate) atime_ns: u64,
}

impl Default for FileAttrs {
    fn default() -> Self {
        Self {
            uid: 0,
            gid: 0,
            mode: 0o644,
            ctime_ns: 0,
            atime_ns: 0,
        }
    }
}

impl FileAttrs {
    pub(crate) fn encode(self, row: &mut [u8]) {
        put(row, FILE, self.uid.to_le_bytes());
        put(row, FILE + 4, self.gid.to_le_bytes());
        put(row, FILE + 8, self.mode.to_le_bytes());
        if row.len() >= TIMED_FILE {
            put(row, OWNED_FILE, self.ctime_ns.to_le_bytes());
        }
        if row.len() == ATIME_FILE {
            put(row, TIMED_FILE, self.atime_ns.to_le_bytes());
        }
    }
}
pub(crate) const EXTENT: usize = 48;

pub(crate) fn blocks(n: u64) -> u64 {
    n.div_ceil(BLOCK) * BLOCK
}

pub(crate) fn put<const N: usize>(b: &mut [u8], i: usize, value: [u8; N]) {
    b[i..i + N].copy_from_slice(&value);
}

fn n32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

fn n64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

fn zero(bytes: &[u8]) -> bool {
    bytes.iter().all(|&b| b == 0)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Extent {
    pub(crate) offset: u64,
    pub(crate) id: u64,
    pub(crate) stored: u32,
    pub(crate) logical: u32,
    pub(crate) visible: u32,
    pub(crate) codec: u32,
    pub(crate) crc: u32,
}

impl Range {
    pub(crate) fn encode(&self, row: &mut [u8]) {
        row.fill(0);
        let extent = self.extent;
        put(row, 0, self.key.0.to_le_bytes());
        put(row, 4, self.key.1.to_le_bytes());
        put(row, 8, extent.offset.to_le_bytes());
        put(row, 16, extent.id.to_le_bytes());
        put(row, 24, extent.stored.to_le_bytes());
        put(row, 28, extent.logical.to_le_bytes());
        put(row, 32, extent.codec.to_le_bytes());
        put(row, 36, extent.crc.to_le_bytes());
        put(row, 40, extent.visible.to_le_bytes());
    }
}

impl Extent {
    pub(crate) fn end(&self) -> u64 {
        self.offset + blocks(self.stored as u64)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Checkpoint {
    pub(crate) version: u32,
    pub(crate) uuid: [u8; 16],
    pub(crate) capacity: u64,
    pub(crate) sequence: u64,
    pub(crate) length: usize,
    pub(crate) snapshot_crc: u32,
}

impl Checkpoint {
    pub(crate) fn slot(&self) -> u64 {
        self.sequence % 2
    }

    pub(crate) fn bank(&self) -> u64 {
        2 * BLOCK + self.sequence % 3 * bank_size(self.version)
    }

    pub(crate) fn encode_into(&self, out: &mut [u8; BLOCK as usize]) {
        out.fill(0);
        put(out, 0, *MAGIC);
        put(out, 8, self.version.to_le_bytes());
        put(out, 12, (self.slot() as u32).to_le_bytes());
        put(out, 16, self.uuid);
        put(out, 32, self.capacity.to_le_bytes());
        put(out, 40, self.sequence.to_le_bytes());
        put(out, 48, self.bank().to_le_bytes());
        put(out, 56, (self.length as u32).to_le_bytes());
        put(out, 60, self.snapshot_crc.to_le_bytes());
        let crc = crc32(out);
        put(out, BLOCK as usize - 4, crc.to_le_bytes());
    }

    pub(crate) fn decode(block: &[u8; BLOCK as usize], slot: u64, device: u64) -> Result<Self> {
        let crc = n32(block, BLOCK as usize - 4);
        if &block[..8] != MAGIC
            || !matches!(n32(block, 8), 2..=4)
            || u64::from(n32(block, 12)) != slot
            || !zero(&block[64..BLOCK as usize - 4])
            || crc32_parts(&block[..BLOCK as usize - 4], &[0; 4]) != crc
        {
            return Err(Invalid("invalid checkpoint"));
        }
        let checkpoint = Self {
            version: n32(block, 8),
            uuid: block[16..32].try_into().unwrap(),
            capacity: n64(block, 32),
            sequence: n64(block, 40),
            length: n32(block, 56) as usize,
            snapshot_crc: n32(block, 60),
        };
        if checkpoint.slot() != slot
            || checkpoint.bank() != n64(block, 48)
            || checkpoint.capacity < data_start(checkpoint.version) + BLOCK
            || !checkpoint.capacity.is_multiple_of(BLOCK)
            || checkpoint.capacity > device
            || !(8..=bank_size(checkpoint.version) as usize).contains(&checkpoint.length)
            || zero(&checkpoint.uuid)
        {
            return Err(Invalid("invalid checkpoint geometry"));
        }
        Ok(checkpoint)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Range {
    pub(crate) key: (u32, u32),
    pub(crate) extent: Extent,
}

pub(crate) struct View<'a> {
    bytes: &'a [u8],
    pub(crate) files: usize,
    pub(crate) file_width: usize,
    pub(crate) extents: usize,
    capacity: u64,
    sequence: u64,
    data_start: u64,
}

impl<'a> View<'a> {
    pub(crate) fn open(bytes: &'a [u8], checkpoint: &Checkpoint) -> Result<Self> {
        if bytes.len() != checkpoint.length || crc32(bytes) != checkpoint.snapshot_crc {
            return Err(Invalid("invalid metadata checksum or length"));
        }
        Self::tables(
            bytes,
            checkpoint.capacity,
            checkpoint.sequence,
            checkpoint.version,
        )
    }

    // The mounted, immutable snapshot has already passed open() and validate().
    pub(crate) fn tables(
        bytes: &'a [u8],
        capacity: u64,
        sequence: u64,
        version: u32,
    ) -> Result<Self> {
        if bytes.len() < 8 {
            return Err(Invalid("missing metadata header"));
        }
        let files = n32(bytes, 0) as usize;
        let flags = n32(bytes, 4);
        let extents = (flags & !FILE_FLAGS) as usize;
        let file_width = match flags & FILE_FLAGS {
            0 => FILE,
            OWNED_RECORDS => OWNED_FILE,
            FILE_FLAGS => ATIME_FILE,
            bits if bits == OWNED_RECORDS | TIMED_RECORDS => TIMED_FILE,
            _ => return Err(Invalid("invalid file record flags")),
        };
        if files > MAX_FILES
            || extents > max_extents(version)
            || bytes.len() != 8 + files * file_width + extents * EXTENT
        {
            return Err(Invalid("invalid metadata table size"));
        }
        Ok(Self {
            bytes,
            files,
            file_width,
            extents,
            capacity,
            sequence,
            data_start: data_start(version),
        })
    }

    pub(crate) fn file(&self, index: usize) -> Result<(&'a [u8], u64, u64)> {
        if index >= self.files {
            return Err(Invalid("invalid inode number"));
        }
        let at = self.file_offset(index);
        let row = &self.bytes[at..at + FILE];
        if row[17] == RETIRED {
            if !zero(&row[..17])
                || !zero(&row[18..])
                || !zero(&self.bytes[at + FILE..at + self.file_width])
            {
                return Err(Invalid("invalid retired inode"));
            }
            return Ok((&[], 0, 0));
        }
        let length = row[16] as usize;
        if length > NAME_MAX {
            return Err(Invalid("invalid name length"));
        }
        let name = &row[24..24 + length];
        let size = n64(row, 0);
        let valid = match row[17] {
            0 => valid_name(name),
            DIRECTORY => valid_name(name) && size == 0,
            ORPHAN => name.is_empty() && self.parent(index) == 0,
            ORPHAN_DIR => name.is_empty() && self.parent(index) == 0 && size == 0,
            _ => false,
        };
        if !valid || !zero(&row[20..24]) || !zero(&row[24 + length..]) || size > MAX_SIZE {
            return Err(Invalid("invalid inode record"));
        }
        Ok((name, size, n64(row, 8)))
    }

    pub(crate) fn file_offset(&self, index: usize) -> usize {
        8 + index * self.file_width
    }

    pub(crate) fn inode_state(&self, index: usize) -> u8 {
        self.bytes[self.file_offset(index) + 17]
    }

    // Zero denotes the implicit root. Other values are inode slots plus one.
    pub(crate) fn parent(&self, index: usize) -> u16 {
        let at = self.file_offset(index) + 18;
        u16::from_le_bytes(self.bytes[at..at + 2].try_into().unwrap())
    }

    pub(crate) fn attrs(&self, index: usize) -> Result<FileAttrs> {
        if index >= self.files {
            return Err(Invalid("invalid inode attributes index"));
        }
        if self.inode_state(index) == RETIRED || self.file_width == FILE {
            return Ok(FileAttrs {
                ctime_ns: self.file(index)?.2,
                ..FileAttrs::default()
            });
        }
        let at = self.file_offset(index) + FILE;
        let mode = u16::from_le_bytes(self.bytes[at + 8..at + 10].try_into().unwrap());
        if mode & !0o7777 != 0 || !zero(&self.bytes[at + 10..at + 12]) {
            return Err(Invalid("invalid inode attributes"));
        }
        let uid = n32(self.bytes, at);
        let gid = n32(self.bytes, at + 4);
        if uid == u32::MAX || gid == u32::MAX {
            return Err(Invalid("invalid inode owner"));
        }
        let ctime_ns = if self.file_width >= TIMED_FILE {
            n64(self.bytes, self.file_offset(index) + OWNED_FILE)
        } else {
            self.file(index)?.2
        };
        Ok(FileAttrs {
            uid,
            gid,
            mode,
            ctime_ns,
            atime_ns: if self.file_width == ATIME_FILE {
                n64(self.bytes, self.file_offset(index) + TIMED_FILE)
            } else {
                0
            },
        })
    }

    pub(crate) fn extent(&self, index: usize) -> Result<Range> {
        if index >= self.extents {
            return Err(Invalid("invalid extent index"));
        }
        let at = self.file_offset(self.files) + index * EXTENT;
        let row = &self.bytes[at..at + EXTENT];
        let key = (n32(row, 0), n32(row, 4));
        let (_, size, _) = self.file(key.0 as usize)?;
        let logical_start = u64::from(key.1) * CHUNK as u64;
        let extent = Extent {
            offset: n64(row, 8),
            id: n64(row, 16),
            stored: n32(row, 24),
            logical: n32(row, 28),
            visible: n32(row, 40),
            codec: n32(row, 32),
            crc: n32(row, 36),
        };
        let end = extent
            .offset
            .checked_add(blocks(extent.stored as u64))
            .ok_or(Invalid("extent overflows"))?;
        if logical_start >= size
            || extent.visible == 0
            || extent.visible > extent.logical
            || u64::from(extent.logical) > CHUNK as u64
            || u64::from(extent.visible) > size - logical_start
            || !zero(&row[44..])
            || extent.offset < self.data_start
            || !extent.offset.is_multiple_of(BLOCK)
            || end > self.capacity
            || extent.id == 0
            || extent.id > self.sequence
            || match extent.codec {
                RAW => extent.stored != extent.logical,
                ZSTD => !(1..=MAX_STORED).contains(&extent.stored),
                _ => true,
            }
        {
            return Err(Invalid("invalid extent"));
        }
        Ok(Range { key, extent })
    }

    pub(crate) fn validate(
        &self,
        version: u32,
        ranges: &mut [Range],
        mut visit: impl FnMut(&Range),
    ) -> Result<()> {
        if self.extents != ranges.len() {
            return Err(Invalid("invalid validation workspace"));
        }
        self.validate_rows(version, |index, row| {
            visit(&row);
            ranges[index] = row;
        })?;
        sort_physical_ranges(ranges);
        if ranges
            .windows(2)
            .any(|pair| pair[0].extent.end() > pair[1].extent.offset)
        {
            return Err(Invalid("overlapping extents"));
        }
        Ok(())
    }

    // Mount and fsck must also validate physical overlap. The writer can
    // reuse that result only when the extent rows match a validated table.
    pub(crate) fn validate_rows(
        &self,
        version: u32,
        mut visit: impl FnMut(usize, Range),
    ) -> Result<()> {
        if version == 2 && self.file_width != FILE {
            return Err(Invalid("ownership records require v3"));
        }
        let mut last_name: &[u8] = &[];
        for i in 0..self.files {
            let (name, _, _) = self.file(i)?;
            self.attrs(i)?;
            if version == 2
                && (name <= last_name || self.inode_state(i) != 0 || self.parent(i) != 0)
            {
                return Err(Invalid("file names out of order"));
            }
            last_name = name;
        }
        if version >= 3 {
            // The table is at most half full. Store index plus one so
            // zero marks an empty bucket without allocating on lookup.
            let mut names = [0u16; MAX_FILES * 2];
            for i in 0..self.files {
                let name = self.file(i)?.0;
                if name.is_empty() {
                    continue;
                }
                let parent = self.parent(i);
                let mut ancestor = parent;
                let mut depth = 0;
                while ancestor != 0 {
                    let key = usize::from(ancestor - 1);
                    if key >= self.files
                        || self.inode_state(key) != DIRECTORY
                        || depth == self.files
                    {
                        return Err(Invalid("invalid directory parent or cycle"));
                    }
                    ancestor = self.parent(key);
                    depth += 1;
                }
                let mut slot = (crc32(name) as usize ^ usize::from(parent)) % names.len();
                while names[slot] != 0 {
                    let other = usize::from(names[slot] - 1);
                    if self.parent(other) == parent && self.file(other)?.0 == name {
                        return Err(Invalid("duplicate file name"));
                    }
                    slot = (slot + 1) % names.len();
                }
                names[slot] = (i + 1) as u16;
            }
        }
        let mut previous = None;
        for i in 0..self.extents {
            let range = self.extent(i)?;
            if previous.is_some_and(|old| old >= range.key) {
                return Err(Invalid("extent keys out of order"));
            }
            previous = Some(range.key);
            visit(i, range);
        }
        Ok(())
    }

    #[allow(dead_code, reason = "kernel checkpoint preparation")]
    pub(crate) fn extent_table(&self) -> &[u8] {
        &self.bytes[self.file_offset(self.files)..]
    }
}

// Kernel task stacks are small. Keep the sort iterative and allocation-free.
fn sort_physical_ranges(ranges: &mut [Range]) {
    let Some(inversion) = ranges
        .windows(2)
        .position(|pair| pair[0].extent.offset > pair[1].extent.offset)
    else {
        return;
    };
    // A single copy-on-write replacement can put one row out of physical
    // order. Repair it with a bulk move when all the other rows are sorted.
    if reinsert_range(ranges, inversion) || reinsert_range(ranges, inversion + 1) {
        return;
    }

    fn sift_down(heap: &mut [Range], mut root: usize) {
        while root < heap.len() / 2 {
            let mut child = 2 * root + 1;
            if child + 1 < heap.len() && heap[child].extent.offset < heap[child + 1].extent.offset {
                child += 1;
            }
            if heap[root].extent.offset >= heap[child].extent.offset {
                break;
            }
            heap.swap(root, child);
            root = child;
        }
    }

    for root in (0..ranges.len() / 2).rev() {
        sift_down(ranges, root);
    }
    for end in (1..ranges.len()).rev() {
        ranges.swap(0, end);
        sift_down(&mut ranges[..end], 0);
    }
}

#[inline]
fn reinsert_range(ranges: &mut [Range], index: usize) -> bool {
    let Some((before, tail)) = ranges.split_at_checked(index) else {
        return false;
    };
    let Some((row, after)) = tail.split_first() else {
        return false;
    };
    if before
        .last()
        .zip(after.first())
        .is_some_and(|(left, right)| left.extent.offset > right.extent.offset)
        || before
            .windows(2)
            .chain(after.windows(2))
            .any(|pair| pair[0].extent.offset > pair[1].extent.offset)
    {
        return false;
    }
    let left = before.partition_point(|other| other.extent.offset <= row.extent.offset);
    let (span, move_left) = if left < index {
        (ranges.get_mut(left..=index), true)
    } else {
        let right = index + after.partition_point(|other| other.extent.offset < row.extent.offset);
        (ranges.get_mut(index..=right), false)
    };
    let Some(span @ [_, ..]) = span else {
        return false;
    };
    if move_left {
        span.rotate_right(1);
    } else {
        span.rotate_left(1);
    }
    true
}

#[cfg(test)]
#[test]
fn physical_sort_preserves_rows_through_both_reinsertion_directions() {
    for offsets in [[1, 4, 2, 3], [1, 3, 4, 2], [4, 3, 2, 1], [2, 2, 1, 3]] {
        let mut rows = offsets.map(|offset| Range {
            key: (0, offset as u32),
            extent: Extent {
                offset,
                ..Extent::default()
            },
        });
        let mut expected = offsets;
        expected.sort_unstable();
        sort_physical_ranges(&mut rows);
        assert_eq!(rows.map(|row| row.extent.offset), expected);
        assert_eq!(
            rows.map(|row| row.key.1),
            expected.map(|offset| offset as u32)
        );
    }
}

// Both slices are sorted by physical offset by View::validate().
#[allow(dead_code, reason = "kernel mount validation")]
pub(crate) fn validate_retained(
    version: u32,
    a: &View<'_>,
    left: &[Range],
    b: &View<'_>,
    right: &[Range],
) -> Result<()> {
    let (older, newer) = if a.sequence < b.sequence {
        (a, b)
    } else {
        (b, a)
    };
    if older.files > newer.files || (version == 2 && older.files != newer.files) {
        return Err(Invalid("conflicting namespaces"));
    }
    for i in 0..older.files {
        let old = older.file(i)?.0;
        let (new, new_size, _) = newer.file(i)?;
        let old_state = older.inode_state(i);
        let new_state = newer.inode_state(i);
        if (version == 2 && old != new)
            || (is_orphan(old_state) && !new.is_empty())
            || (old_state == RETIRED && (is_orphan(new_state) || new_size != 0))
            || (old_state != RETIRED
                && new_state != RETIRED
                && is_directory(old_state) != is_directory(new_state))
        {
            return Err(Invalid("conflicting namespaces"));
        }
    }
    let mut i = 0;
    let mut j = 0;
    while let (Some(a), Some(b)) = (left.get(i), right.get(j)) {
        if a.extent.end() <= b.extent.offset {
            i += 1;
        } else if b.extent.end() <= a.extent.offset {
            j += 1;
        } else {
            let mut clipped = a.extent;
            clipped.visible = b.extent.visible;
            if a.key != b.key || clipped != b.extent {
                return Err(Invalid("overlap between retained roots"));
            }
            i += 1;
            j += 1;
        }
    }
    Ok(())
}

// A partial old block does not establish the padding bytes on disk.
#[allow(dead_code, reason = "native snapshot publication")]
pub(crate) fn changed_bank_runs<'a>(
    old: &'a [u8],
    new: &'a [u8],
) -> impl Iterator<Item = core::ops::Range<usize>> + 'a {
    let block = BLOCK as usize;
    let mut offset = 0;
    let changed = move |at: usize| {
        let range = at..at + block;
        old.get(range.clone()) != Some(&new[range])
    };
    core::iter::from_fn(move || {
        while offset < new.len() && !changed(offset) {
            offset += block;
        }
        if offset == new.len() {
            return None;
        }
        let start = offset;
        while offset < new.len() && changed(offset) {
            offset += block;
        }
        Some(start..offset)
    })
}

// Each input is sorted by physical offset and was validated independently.
pub(crate) fn merged<const N: usize>(mut roots: [&[Range]; N]) -> impl Iterator<Item = &Range> {
    core::iter::from_fn(move || {
        let source = roots
            .iter_mut()
            .filter(|root| !root.is_empty())
            .min_by_key(|root| root[0].extent.offset)?;
        let (head, rest) = source.split_first()?;
        *source = rest;
        Some(head)
    })
}

// A batch can continue the scan as long as requested allocations do not
// shrink. Earlier holes were too small even before the latest reservation.
#[allow(dead_code, reason = "native allocation")]
pub(crate) struct AllocationScan<'a> {
    remaining: [&'a [Range]; 2],
    cursor: u64,
    capacity: u64,
    minimum: u64,
}

#[allow(dead_code, reason = "native allocation")]
impl<'a> AllocationScan<'a> {
    pub(crate) fn new(
        current: &'a [Range],
        previous: &'a [Range],
        capacity: u64,
        start: u64,
    ) -> Self {
        Self {
            remaining: after_offset([current, previous], start),
            cursor: start,
            capacity,
            minimum: 0,
        }
    }

    pub(crate) fn can_continue(&self, length: u64) -> bool {
        blocks(length) >= self.minimum
    }

    pub(crate) fn reserve(&mut self, length: u64) -> Option<u64> {
        if !self.can_continue(length) {
            return None;
        }
        let length = blocks(length);
        while let Some(source) = self
            .remaining
            .iter_mut()
            .filter(|root| !root.is_empty())
            .min_by_key(|root| root[0].extent.offset)
        {
            let (head, rest) = source.split_first()?;
            if head.extent.offset.saturating_sub(self.cursor) >= length {
                break;
            }
            self.cursor = self.cursor.max(head.extent.end());
            *source = rest;
        }
        if self.capacity.saturating_sub(self.cursor) < length {
            return None;
        }
        self.minimum = length;
        let start = self.cursor;
        self.cursor += length;
        Some(start)
    }
}

#[allow(dead_code, reason = "native allocation")]
pub(crate) fn allocate<const N: usize>(
    roots: [&[Range]; N],
    capacity: u64,
    length: u64,
    start: u64,
) -> Option<u64> {
    let length = blocks(length);
    let mut cursor = start;
    for range in merged(after_offset(roots, start)) {
        if range.extent.offset.saturating_sub(cursor) >= length {
            break;
        }
        cursor = cursor.max(range.extent.end());
    }
    (capacity.saturating_sub(cursor) >= length).then_some(cursor)
}

fn after_offset<const N: usize>(roots: [&[Range]; N], start: u64) -> [&[Range]; N] {
    roots.map(|root| &root[root.partition_point(|range| range.extent.end() <= start)..])
}

#[allow(dead_code, reason = "native statfs")]
pub(crate) fn free_blocks(current: &[Range], previous: &[Range], capacity: u64, start: u64) -> u64 {
    free_ranges(current, previous, capacity, start)
        .map(|(_, length)| length)
        .sum::<u64>()
        / BLOCK
}

pub(crate) fn free_ranges<'a>(
    current: &'a [Range],
    previous: &'a [Range],
    capacity: u64,
    start: u64,
) -> impl Iterator<Item = (u64, u64)> + 'a {
    let mut cursor = start;
    merged([current, previous])
        .map(|range| (range.extent.offset, range.extent.end()))
        .chain([(capacity, capacity)])
        .filter_map(move |(next, end)| {
            let gap = (cursor, next.saturating_sub(cursor));
            cursor = cursor.max(end);
            (gap.1 != 0).then_some(gap)
        })
}
