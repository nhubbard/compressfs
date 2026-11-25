// SPDX-License-Identifier: GPL-2.0-only
use super::{
    volume::{Device, Volume},
    wire::*,
};
use crate::format::{crc32, CHUNK};
use std::io;

#[derive(Clone, Copy, Debug)]
enum Failure {
    Before,
    After,
    Tear,
}

#[derive(Clone)]
struct Disk {
    stable: Vec<u8>,
    visible: Vec<u8>,
    pending: Vec<(usize, Vec<u8>)>,
    operation: usize,
    fail: Option<(usize, Failure)>,
    unreadable: Option<u64>,
    dropped_writes: Vec<u64>,
}

impl Disk {
    fn new(size: u64) -> Self {
        Self {
            stable: vec![0; size as usize],
            visible: vec![0; size as usize],
            pending: Vec::new(),
            operation: 0,
            fail: None,
            unreadable: None,
            dropped_writes: Vec::new(),
        }
    }

    fn fault(&mut self) -> Option<Failure> {
        self.operation += 1;
        self.fail
            .filter(|&(at, _)| at == self.operation)
            .map(|(_, mode)| mode)
    }

    fn crash(&self) -> Self {
        Self {
            stable: self.stable.clone(),
            visible: self.stable.clone(),
            pending: Vec::new(),
            operation: 0,
            fail: None,
            unreadable: None,
            dropped_writes: Vec::new(),
        }
    }
}

fn injected() -> io::Error {
    io::Error::other("injected device failure")
}

impl Device for Disk {
    fn read(&self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        if self.unreadable == Some(offset) {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        let offset = offset as usize;
        bytes.copy_from_slice(&self.visible[offset..offset + bytes.len()]);
        Ok(())
    }

    fn write(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        if self.dropped_writes.contains(&offset) {
            return Ok(());
        }
        let fault = self.fault();
        let offset = offset as usize;
        if matches!(fault, Some(Failure::Before)) {
            return Err(injected());
        }
        self.visible[offset..offset + bytes.len()].copy_from_slice(bytes);
        self.pending.push((offset, bytes.to_vec()));
        if let Some(mode) = fault {
            let len = if matches!(mode, Failure::Tear) {
                bytes.len() / 2
            } else {
                bytes.len()
            };
            self.stable[offset..offset + len].copy_from_slice(&bytes[..len]);
            return Err(injected());
        }
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        let fault = self.fault();
        if matches!(fault, Some(Failure::Before)) {
            return Err(injected());
        }
        if matches!(fault, Some(Failure::Tear)) {
            if let Some((offset, bytes)) = self.pending.last() {
                let len = bytes.len() / 2;
                self.stable[*offset..*offset + len].copy_from_slice(&bytes[..len]);
            }
            return Err(injected());
        }
        self.stable.copy_from_slice(&self.visible);
        self.pending.clear();
        if fault.is_some() {
            Err(injected())
        } else {
            Ok(())
        }
    }
}

fn volume(blocks: u64) -> Volume<Disk> {
    let capacity = DATA + blocks * BLOCK;
    Volume::format(
        Disk::new(capacity),
        capacity,
        2,
        [0x74; 16],
        vec![b"a".to_vec(), b"z".to_vec()],
    )
    .unwrap()
}

fn bytes(volume: &Volume<Disk>, file: u32) -> Vec<u8> {
    let mut result = vec![0; volume.size(file).unwrap() as usize];
    assert_eq!(volume.read(file, 0, &mut result).unwrap(), result.len());
    result
}

#[test]
fn raw_overwrite_sparse_extend_truncate_and_reopen() {
    let mut vol = volume(240);
    let mut expected = vec![0x11; CHUNK + 10];
    vol.write(0, 0, &expected, 1).unwrap();
    vol.write(0, CHUNK as u64 - 2, b"across", 2).unwrap();
    expected[CHUNK - 2..CHUNK + 4].copy_from_slice(b"across");
    vol.write(1, (CHUNK * 2 + 32) as u64, b"isolated", 3)
        .unwrap();
    assert_eq!(bytes(&vol, 0), expected);
    let other = bytes(&vol, 1);
    assert!(other[..CHUNK * 2 + 32].iter().all(|&b| b == 0));
    assert_eq!(&other[CHUNK * 2 + 32..], b"isolated");
    vol.truncate(0, CHUNK as u64 - 3, 4).unwrap();
    vol.truncate(0, (CHUNK + 47) as u64, 5).unwrap();
    expected.truncate(CHUNK - 3);
    expected.resize(CHUNK + 47, 0);
    let vol = Volume::open(vol.device.crash(), vol.current.capacity).unwrap();
    assert_eq!(bytes(&vol, 0), expected);
    assert_eq!(bytes(&vol, 1), other);
    assert_eq!(vol.snapshot.files[0].mtime_ns, 5);
}

#[test]
fn each_commit_boundary_recovers_a_complete_transaction() {
    let mut seed = volume(260);
    let before = vec![0x33; CHUNK + 4096];
    seed.write(0, 0, &before, 1).unwrap();
    seed.write(1, 0, b"other inode", 2).unwrap();
    let capacity = seed.current.capacity;
    let offset = CHUNK - 7;
    let patch = vec![0x77; 32];
    let mut after = before.clone();
    after[offset..offset + patch.len()].copy_from_slice(&patch);

    // Two payload writes, metadata write, first flush, checkpoint write, final flush.
    for at in 1..=6 {
        for mode in [Failure::Before, Failure::After, Failure::Tear] {
            let mut disk = seed.device.crash();
            disk.fail = Some((at, mode));
            let mut vol = Volume::open(disk, capacity).unwrap();
            assert!(
                vol.write(0, offset as u64, &patch, 3).is_err(),
                "{at} {mode:?}"
            );
            assert_eq!(bytes(&vol, 0), before);
            if at >= 5 {
                assert!(
                    vol.truncate(0, 0, 4).is_err(),
                    "ambiguous outcome can never reuse space"
                );
            }
            let reopened = Volume::open(vol.device.crash(), capacity).unwrap();
            let actual = bytes(&reopened, 0);
            if at < 5 {
                assert_eq!(actual, before, "{at} {mode:?}");
            } else {
                assert!(actual == before || actual == after, "{at} {mode:?}");
            }
            assert_eq!(bytes(&reopened, 1), b"other inode");
        }
    }
    let mut vol = Volume::open(seed.device.crash(), capacity).unwrap();
    vol.write(0, offset as u64, &patch, 3).unwrap();
    assert_eq!(
        bytes(&Volume::open(vol.device.crash(), capacity).unwrap(), 0),
        after
    );
}

#[test]
fn enospc_pins_both_recovery_roots_until_rotation() {
    let mut vol = volume(2);
    vol.write(0, 0, b"one", 1).unwrap();
    let first = vol.snapshot.extents[&(0, 0)].offset;
    vol.write(0, 0, b"two", 2).unwrap();
    assert_ne!(vol.snapshot.extents[&(0, 0)].offset, first);
    let seq = vol.current.sequence;
    assert_eq!(
        vol.write(0, 0, b"xxx", 3).unwrap_err().kind(),
        io::ErrorKind::StorageFull
    );
    assert_eq!(vol.current.sequence, seq);
    assert_eq!(bytes(&vol, 0), b"two");
    // Metadata has reserved space even while both data blocks are pinned.
    vol.truncate(0, 5, 4).unwrap();
    vol.write(0, 0, b"new", 5).unwrap();
    assert_eq!(vol.snapshot.extents[&(0, 0)].offset, first);
    assert_eq!(bytes(&vol, 0), b"new\0\0");
}

#[test]
fn recompression_is_durable_and_preserves_bytes_and_times() {
    let mut vol = volume(120);
    let initial = vec![0xc3; CHUNK];
    vol.write(0, 0, &initial, 101).unwrap();
    let old = vol.snapshot.extents[&(0, 0)];
    assert!(vol.recompress(0, 0, 10).unwrap());
    let new = &vol.snapshot.extents[&(0, 0)];
    assert_eq!(new.codec, ZSTD);
    assert_ne!(new.offset, old.offset);
    assert!(blocks(new.stored as u64) < blocks(old.stored as u64));
    assert!(!vol.recompress(0, 0, 19).unwrap());
    let reopened = Volume::open(vol.device.crash(), vol.current.capacity).unwrap();
    assert_eq!(reopened.snapshot.files[0].mtime_ns, 101);
    assert_eq!(bytes(&reopened, 0), initial);
    let mut vol = reopened;
    let payload = vol.snapshot.extents[&(0, 0)].offset as usize;
    vol.device.visible[payload] ^= 1;
    assert_eq!(
        vol.read(0, 0, &mut [0]).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn damaged_latest_metadata_falls_back_and_renews_checkpoint() {
    let mut vol = volume(8);
    vol.write(0, 0, b"previous", 1).unwrap();
    vol.write(0, 0, b"new data", 2).unwrap();
    let bank = vol.current.bank() as usize;
    vol.device.stable[bank] ^= 1;
    let mut reopened = Volume::open(vol.device.crash(), vol.current.capacity).unwrap();
    assert_eq!(bytes(&reopened, 0), b"previous");
    reopened.write(0, 0, b"renewed!", 3).unwrap();
    assert_eq!(
        bytes(
            &Volume::open(reopened.device.crash(), vol.current.capacity).unwrap(),
            0
        ),
        b"renewed!"
    );
}

#[test]
fn wire_rejects_overlapping_payloads_even_with_valid_crcs() {
    let mut vol = volume(8);
    vol.write(0, 0, b"a", 1).unwrap();
    vol.write(1, 0, b"b", 2).unwrap();
    let mut root = vol.snapshot.clone();
    root.extents.get_mut(&(1, 0)).unwrap().offset = root.extents[&(0, 0)].offset;
    let packed = root.encode();
    let cp = Checkpoint {
        snapshot_crc: crc32(&packed),
        ..vol.current
    };
    assert_eq!(
        Snapshot::decode(&packed, &cp).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    vol.snapshot = root;
    let operations = vol.device.operation;
    assert_eq!(
        vol.truncate(0, 2, 3).unwrap_err().to_string(),
        "overlapping extents"
    );
    assert_eq!(vol.device.operation, operations);
    assert_eq!(vol.current.sequence, cp.sequence);
}

#[test]
fn partial_shrink_can_commit_when_data_space_is_full() {
    let mut vol = volume(2);
    vol.write(0, 0, b"first payload", 1).unwrap();
    vol.write(0, 0, b"newer payload", 2).unwrap();
    vol.truncate(0, 3, 3).unwrap();
    vol.truncate(0, 13, 4).unwrap();
    let reopened = Volume::open(vol.device.crash(), vol.current.capacity).unwrap();
    assert_eq!(bytes(&reopened, 0), b"new\0\0\0\0\0\0\0\0\0\0");
}

#[test]
fn mixed_operations_match_a_byte_model_across_checkpoint_rotations() {
    let mut vol = volume(256);
    let mut model = [Vec::new(), Vec::new()];
    let mut rng = 77u64;
    for tick in 1..=48 {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
        let file = ((rng >> 40) & 1) as usize;
        let offset = ((rng >> 32) % (3 * CHUNK as u64)) as usize;
        if rng.is_multiple_of(4) {
            vol.truncate(file as u32, offset as u64, tick).unwrap();
            model[file].resize(offset, 0);
        } else {
            let len = ((rng >> 16) % 3001 + 1) as usize;
            let patch = vec![(rng >> 24) as u8; len];
            vol.write(file as u32, offset as u64, &patch, tick).unwrap();
            let new_len = model[file].len().max(offset + len);
            model[file].resize(new_len, 0);
            model[file][offset..offset + len].copy_from_slice(&patch);
        }
        vol = Volume::open(vol.device.crash(), vol.current.capacity).unwrap();
        for (file, expected) in model.iter().enumerate() {
            assert_eq!(
                bytes(&vol, file as u32),
                *expected,
                "file {file}, operation {tick}"
            );
        }
    }
}

#[test]
fn v3_namespace_creation_preserves_inode_keys_through_interrupted_commits() {
    let capacity = DATA + 8 * BLOCK;
    let mut initial = Volume::format(
        Disk::new(capacity),
        capacity,
        3,
        [1; 16],
        vec![b"z".to_vec()],
    )
    .unwrap();
    initial.write(0, 0, b"stable payload", 1).unwrap();
    for at in 1..=4 {
        for failure in [Failure::Before, Failure::After, Failure::Tear] {
            let mut volume = Volume::open(initial.device.crash(), capacity).unwrap();
            volume.device.fail = Some((at, failure));
            assert!(volume.create(b"a", 2).is_err());
            let recovered = Volume::open(volume.device.crash(), capacity).unwrap();
            assert_eq!(recovered.inode(b"z").unwrap(), 0);
            assert_eq!(bytes(&recovered, 0), b"stable payload");
            match recovered.inode(b"a") {
                Ok(inode) => {
                    assert_eq!(inode, 1);
                    assert_eq!(recovered.size(inode).unwrap(), 0);
                }
                Err(error) => assert_eq!(error.kind(), io::ErrorKind::NotFound),
            }
            recovered.verify().unwrap();
        }
    }
    initial.create(b"a", 2).unwrap();
    assert_eq!(initial.inode(b"a").unwrap(), 1);
    assert_eq!(
        initial.create(b"a", 2).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );

    let mut invalid = initial.snapshot.clone();
    invalid.files[1].name = b"z".to_vec();
    let metadata = invalid.encode();
    let checkpoint = Checkpoint {
        snapshot_crc: crc32(&metadata),
        ..initial.current.clone()
    };
    assert!(Snapshot::decode(&metadata, &checkpoint).is_err());

    for at in 1..=4 {
        for failure in [Failure::Before, Failure::After, Failure::Tear] {
            let mut volume = Volume::open(initial.device.crash(), capacity).unwrap();
            volume.device.fail = Some((at, failure));
            assert!(volume.rename(0, b"y").is_err());
            let recovered = Volume::open(volume.device.crash(), capacity).unwrap();
            assert_ne!(recovered.inode(b"z").is_ok(), recovered.inode(b"y").is_ok());
            assert_eq!(
                recovered
                    .inode(b"z")
                    .or_else(|_| recovered.inode(b"y"))
                    .unwrap(),
                0
            );
            assert_eq!(bytes(&recovered, 0), b"stable payload");
            assert_eq!(recovered.inode(b"a").unwrap(), 1);
            recovered.verify().unwrap();
        }
    }
}

#[test]
fn v3_exchange_recovers_both_names_together() {
    let capacity = DATA + 8 * BLOCK;
    let mut initial = Volume::format(
        Disk::new(capacity),
        capacity,
        3,
        [1; 16],
        vec![b"a".to_vec(), b"b".to_vec()],
    )
    .unwrap();
    initial.write(0, 0, b"first", 1).unwrap();
    initial.write(1, 0, b"second", 2).unwrap();

    for at in 1..=4 {
        for failure in [Failure::Before, Failure::After, Failure::Tear] {
            let mut volume = Volume::open(initial.device.crash(), capacity).unwrap();
            volume.device.fail = Some((at, failure));
            assert!(volume.exchange(0, 1).is_err());
            let recovered = Volume::open(volume.device.crash(), capacity).unwrap();
            let a = recovered.inode(b"a").unwrap();
            let b = recovered.inode(b"b").unwrap();
            assert!(matches!((a, b), (0, 1) | (1, 0)));
            assert_eq!(bytes(&recovered, 0), b"first");
            assert_eq!(bytes(&recovered, 1), b"second");
            recovered.verify().unwrap();
        }
    }
    initial.exchange(0, 1).unwrap();
    let recovered = Volume::open(initial.device.crash(), capacity).unwrap();
    assert_eq!(recovered.inode(b"a").unwrap(), 1);
    assert_eq!(recovered.inode(b"b").unwrap(), 0);
}

#[test]
fn v3_remove_preserves_the_older_payload_until_checkpoint_rotation() {
    let capacity = DATA + 8 * BLOCK;
    let mut volume = Volume::format(
        Disk::new(capacity),
        capacity,
        3,
        [1; 16],
        vec![b"a".to_vec(), b"b".to_vec()],
    )
    .unwrap();
    volume.write(0, 0, b"retired payload", 1).unwrap();
    volume.remove(0).unwrap();
    assert!(volume.inode(b"a").is_err());
    assert_eq!(volume.inode(b"b").unwrap(), 1);
    assert_eq!(volume.verify().unwrap().2, 1);

    volume.create(b"a", 2).unwrap();
    assert_eq!(volume.verify().unwrap().2, 0);
    let recovered = Volume::open(volume.device.crash(), capacity).unwrap();
    assert_eq!(recovered.inode(b"a").unwrap(), 2);
    assert_eq!(recovered.size(2).unwrap(), 0);
    assert_eq!(recovered.verify().unwrap().2, 0);
}

#[test]
fn v3_reuses_retired_inode_only_when_the_table_is_full() {
    let capacity = DATA + 8 * BLOCK;
    let mut volume = Volume::format(
        Disk::new(capacity),
        capacity,
        3,
        [1; 16],
        (0..MAX_FILES)
            .map(|i| format!("file-{i:03}").into_bytes())
            .collect(),
    )
    .unwrap();
    volume.write(0, 0, b"old", 1).unwrap();
    volume.remove(0).unwrap();
    volume.create(b"new", 2).unwrap();
    let mut recovered = Volume::open(volume.device.crash(), capacity).unwrap();
    assert_eq!(recovered.inode(b"new").unwrap(), 0);
    assert!(bytes(&recovered, 0).is_empty());
    assert_eq!(recovered.verify().unwrap().2, 0);
    recovered.write(0, 0, b"replacement", 3).unwrap();
    let recovered = Volume::open(recovered.device.crash(), capacity).unwrap();
    assert_eq!(bytes(&recovered, 0), b"replacement");
}

#[test]
fn v3_validates_tree_edges_and_sibling_names() {
    let capacity = DATA + 8 * BLOCK;
    let mut vol = Volume::format(Disk::new(capacity), capacity, 3, [1; 16], vec![]).unwrap();
    vol.create_node(b"parent", 1, true).unwrap();
    vol.create_node(b"parent/child", 2, true).unwrap();
    vol.create_node(b"parent/file", 3, false).unwrap();
    vol.create_node(b"parent/child/file", 4, false).unwrap();
    let file = vol.inode(b"parent/child/file").unwrap();
    vol.write(file, 0, b"nested payload", 5).unwrap();
    assert_eq!(bytes(&vol, file), b"nested payload");
    assert_eq!(vol.inode(b"parent/file").unwrap(), 2);
    assert_eq!(vol.size(0).unwrap_err().kind(), io::ErrorKind::IsADirectory);

    for (index, parent) in [(0, 2), (3, 3), (3, 100), (3, 1)] {
        let mut invalid = vol.snapshot.clone();
        invalid.files[index].parent = parent;
        let metadata = invalid.encode();
        let checkpoint = Checkpoint {
            snapshot_crc: crc32(&metadata),
            ..vol.current.clone()
        };
        assert!(Snapshot::decode(&metadata, &checkpoint).is_err());
    }
}

#[test]
fn v3_moves_directory_subtrees_and_rejects_nonempty_removal() {
    let capacity = DATA + 8 * BLOCK;
    let mut vol = Volume::format(Disk::new(capacity), capacity, 3, [1; 16], vec![]).unwrap();
    vol.create_node(b"old", 1, true).unwrap();
    vol.create_node(b"new", 2, true).unwrap();
    vol.create_node(b"old/child", 3, false).unwrap();
    let child = vol.inode(b"old/child").unwrap();
    vol.write(child, 0, b"subtree", 4).unwrap();

    assert_eq!(
        vol.remove(0).unwrap_err().kind(),
        io::ErrorKind::DirectoryNotEmpty
    );
    vol.rename(0, b"new/moved").unwrap();
    assert_eq!(vol.inode(b"new/moved/child").unwrap(), child);
    assert_eq!(
        vol.inode(b"old").unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(bytes(&vol, child), b"subtree");

    vol.remove(child).unwrap();
    vol.remove(0).unwrap();
    let recovered = Volume::open(vol.device.crash(), capacity).unwrap();
    assert_eq!(
        recovered.inode(b"new/moved").unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(recovered.inode(b"new").unwrap(), 1);
}

#[test]
fn batched_allocation_merges_both_roots_with_new_reservations() {
    let range = |block, count| Range {
        extent: Extent {
            offset: DATA + block * BLOCK,
            stored: count * BLOCK as u32,
            ..Extent::default()
        },
        ..Range::default()
    };
    let current = [range(0, 2), range(4, 1)];
    let previous = [range(0, 2), range(6, 1)];
    let reserved = [range(2, 2), range(7, 1)];
    let capacity = DATA + 8 * BLOCK;
    assert_eq!(
        allocate([&current, &previous, &reserved], capacity, BLOCK, DATA),
        Some(DATA + 5 * BLOCK)
    );
    assert_eq!(
        allocate([&current, &previous, &reserved], capacity, 2 * BLOCK, DATA),
        None
    );
    assert_eq!(free_blocks(&current, &previous, capacity, DATA), 4);
}

#[test]
fn consecutive_reservations_match_first_fit_and_short_tail_backfills() {
    let range = |block, count| Range {
        extent: Extent {
            offset: DATA + block * BLOCK,
            stored: count * BLOCK as u32,
            ..Extent::default()
        },
        ..Range::default()
    };
    let current = [range(1, 1), range(8, 1)];
    let previous = [range(1, 1), range(5, 1)];
    let capacity = DATA + 12 * BLOCK;
    let mut scan = AllocationScan::new(&current, &previous, capacity, DATA);
    let mut reserved = Vec::new();
    for expected in [2, 6, 9] {
        let first_fit = allocate(
            [&current, &previous, &reserved[..]],
            capacity,
            2 * BLOCK,
            DATA,
        );
        assert_eq!(scan.reserve(2 * BLOCK), first_fit);
        assert_eq!(first_fit, Some(DATA + expected * BLOCK));
        reserved.push(range(expected, 2));
    }
    assert!(!scan.can_continue(BLOCK));
    assert_eq!(
        allocate([&current, &previous, &reserved[..]], capacity, BLOCK, DATA),
        Some(DATA)
    );
    assert_eq!(scan.reserve(2 * BLOCK), None);
}

#[test]
fn offline_multi_chunk_write_backfills_a_short_tail() {
    let mut volume = volume(2 * CHUNK as u64 / BLOCK + 3);
    volume.write(0, 0, b"a", 1).unwrap();
    volume.write(1, 0, b"z", 2).unwrap();
    volume.truncate(0, 0, 3).unwrap();
    volume.truncate(0, 1, 4).unwrap();

    let input = vec![7; 2 * CHUNK + 1];
    volume.write(0, 0, &input, 5).unwrap();
    let recovered = Volume::open(volume.device.crash(), volume.current.capacity).unwrap();
    assert_eq!(recovered.snapshot.extents[&(0, 0)].offset, DATA + 2 * BLOCK);
    assert_eq!(
        recovered.snapshot.extents[&(0, 1)].offset,
        DATA + 2 * BLOCK + CHUNK as u64
    );
    assert_eq!(recovered.snapshot.extents[&(0, 2)].offset, DATA);
    recovered.verify().unwrap();
    assert_eq!(bytes(&recovered, 0), input);
    assert_eq!(bytes(&recovered, 1), b"z");
}

#[test]
fn v4_extent_limits_and_metadata_boundaries_follow_geometry() {
    let start = data_start(4);
    let max = max_extents(4) as u32;
    assert_eq!(max, 131_072);
    let capacity = start + (u64::from(max) + 1) * BLOCK + CHUNK as u64;
    let mut vol = Volume::format(
        Disk::new(start + BLOCK),
        start + BLOCK,
        4,
        [1; 16],
        vec![b"wide".to_vec()],
    )
    .unwrap();
    let mut snapshot = vol.snapshot.clone();
    snapshot.files[0].size = u64::from(max) * CHUNK as u64 + 1;
    for index in 0..max {
        snapshot.extents.insert(
            (0, index),
            Extent {
                offset: start + u64::from(index) * BLOCK,
                id: 1,
                stored: 1,
                logical: 1,
                visible: 1,
                codec: RAW,
                crc: 0,
            },
        );
    }
    let bytes = snapshot.encode();
    let mut cp = Checkpoint {
        sequence: 1,
        capacity,
        length: bytes.len(),
        snapshot_crc: crc32(&bytes),
        ..vol.current
    };
    assert_eq!(Snapshot::decode(&bytes, &cp).unwrap(), snapshot);
    // Only metadata is accessed by this rejected transaction. Keep the
    // in-memory device small while advertising the fixture's full geometry.
    vol.device.write(cp.bank(), &bytes).unwrap();
    vol.device.write(cp.slot() * BLOCK, &cp.encode()).unwrap();
    vol.device.flush().unwrap();
    let mut vol = Volume::open(vol.device, capacity).unwrap();
    let operations = vol.device.operation;
    // Stage a full overwrite before crossing into a chunk with no extent slot.
    // Both changes must be discarded, even though there is room for the payload.
    assert_eq!(
        vol.write(
            0,
            u64::from(max - 1) * CHUNK as u64,
            &vec![7; CHUNK + 1],
            42,
        )
        .unwrap_err()
        .kind(),
        io::ErrorKind::StorageFull
    );
    assert_eq!(vol.device.operation, operations);
    assert_eq!(vol.current.sequence, cp.sequence);
    assert_eq!(vol.snapshot, snapshot);
    assert_eq!(
        Checkpoint::decode(&cp.encode(), 1, capacity)
            .unwrap()
            .bank(),
        8192 + bank_size(4)
    );
    cp.version = 3;
    assert!(Snapshot::decode(&bytes, &cp).is_err());
    cp.version = 4;
    let mut extra = snapshot.extents[&(0, max - 1)];
    extra.offset += BLOCK;
    snapshot.extents.insert((0, max), extra);
    let oversized = snapshot.encode();
    let oversized_cp = Checkpoint {
        length: oversized.len(),
        snapshot_crc: crc32(&oversized),
        ..cp.clone()
    };
    assert!(Checkpoint::decode(&oversized_cp.encode(), 1, capacity).is_ok());
    assert_eq!(
        Snapshot::decode(&oversized, &oversized_cp)
            .unwrap_err()
            .to_string(),
        "invalid metadata table size"
    );
    snapshot.extents.remove(&(0, max));
    snapshot.extents.get_mut(&(0, 0)).unwrap().offset = start - BLOCK;
    let bytes = snapshot.encode();
    cp.snapshot_crc = crc32(&bytes);
    assert!(Snapshot::decode(&bytes, &cp).is_err());
}

#[test]
fn inactive_bank_diff_skips_only_full_matching_blocks() {
    let block = BLOCK as usize;
    let mut old = vec![0; 5 * block - 1];
    old[1] = 42;
    let mut new = vec![0; 5 * block];
    new[2 * block] = 17;
    let runs: Vec<_> = changed_bank_runs(&old, &new).collect();
    assert_eq!(
        runs,
        vec![0..block, 2 * block..3 * block, 4 * block..5 * block]
    );
    assert_eq!(
        changed_bank_runs(&[], &new).collect::<Vec<_>>(),
        vec![0..5 * block]
    );
}

#[test]
fn format_detects_silently_lost_initial_metadata() {
    let capacity = DATA + 4 * BLOCK;
    for offset in [0, 2 * BLOCK] {
        let mut disk = Disk::new(capacity);
        disk.dropped_writes.push(offset);
        let result = Volume::format(disk, capacity, 2, [0x74; 16], vec![b"sample".to_vec()]);
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::InvalidData));
    }
}

#[test]
fn offline_copies_reject_silently_lost_checkpoint_writes() {
    let mut source = volume(260);
    source.write(0, 0, b"first generation", 1).unwrap();
    source.write(0, 0, b"second generation", 2).unwrap();
    let capacity = source.current.capacity;

    for slot in [0, BLOCK] {
        let mut destination = Disk::new(capacity);
        destination.dropped_writes.push(slot);
        assert_eq!(
            source
                .copy_retained(destination, capacity, 2)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    for slot in [0, 1] {
        let mut destination = source.device.crash();
        let header = (slot * BLOCK) as usize;
        let mut stale = Checkpoint::decode(
            destination.visible[header..header + BLOCK as usize]
                .try_into()
                .unwrap(),
            slot,
            capacity,
        )
        .unwrap();
        let bank = stale.bank() as usize;
        let mut snapshot =
            Snapshot::decode(&destination.visible[bank..bank + stale.length], &stale).unwrap();
        snapshot.files[0].mtime_ns += 1;
        let bytes = snapshot.encode();
        stale.snapshot_crc = crc32(&bytes);
        destination.write(stale.bank(), &bytes).unwrap();
        destination.write(slot * BLOCK, &stale.encode()).unwrap();
        destination.flush().unwrap();
        destination
            .dropped_writes
            .extend([slot * BLOCK, stale.bank()]);
        assert_eq!(
            source
                .copy_retained(destination, capacity, 2)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    let mut destination = Disk::new(capacity);
    destination.dropped_writes.push(0);
    assert_eq!(
        source.repair_copy(destination, 1).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn interrupted_repair_preserves_the_verified_root() {
    let mut seed = volume(260);
    seed.write(0, 0, b"verified data", 1).unwrap();
    seed.write(0, 0, b"damaged data!", 2).unwrap();
    let capacity = seed.current.capacity;
    let damaged = seed.snapshot.extents[&(0, 0)].offset as usize;
    seed.device.stable[damaged] ^= 1;

    for at in 1..=4 {
        for mode in [Failure::Before, Failure::After, Failure::Tear] {
            let mut disk = seed.device.crash();
            disk.fail = Some((at, mode));
            let mut volume = Volume::open(disk, capacity).unwrap();
            assert_eq!(volume.repair_sequence(false).unwrap(), 1);
            assert!(volume.repair_in_place(1).is_err(), "{at} {mode:?}");
            let operations = volume.device.operation;
            assert!(volume.write(0, 0, b"unsafe retry", 3).is_err());
            assert!(volume.repair_in_place(1).is_err());
            assert_eq!(volume.device.operation, operations);

            let mut recovered = Volume::open(volume.device.crash(), capacity).unwrap();
            if !matches!(recovered.verify(), Ok((_, 2, _))) {
                let sequence = recovered.repair_sequence(false).unwrap();
                assert_eq!(sequence, 1);
                recovered.repair_in_place(sequence).unwrap();
            }
            assert_eq!(recovered.verify().unwrap().1, 2);
            assert_eq!(bytes(&recovered, 0), b"verified data");
        }
    }

    let mut disk = seed.device.crash();
    disk.dropped_writes.push(seed.current.slot() * BLOCK);
    let mut volume = Volume::open(disk, capacity).unwrap();
    assert!(volume.repair_in_place(1).is_err());
    let operations = volume.device.operation;
    assert!(volume.write(0, 0, b"unsafe retry", 3).is_err());
    assert_eq!(volume.device.operation, operations);
}

#[test]
fn repair_rejects_a_different_valid_checkpoint_at_the_expected_sequence() {
    let mut seed = volume(8);
    seed.write(0, 0, b"selected", 1).unwrap();
    seed.write(0, 0, b"still valid", 2).unwrap();
    let capacity = seed.current.capacity;
    let mut disk = seed.device.crash();
    // Leave the existing sequence-two slot and its bank intact. Both roots
    // still verify, but the selected older contents were not republished.
    disk.dropped_writes.push(seed.current.slot() * BLOCK);
    disk.dropped_writes.push(seed.current.bank());
    let mut volume = Volume::open(disk, capacity).unwrap();
    assert_eq!(
        volume.repair_in_place(1).unwrap_err().to_string(),
        "repair did not restore both checkpoints"
    );
    let reopened = Volume::open(volume.device.crash(), capacity).unwrap();
    assert_eq!(reopened.verify().unwrap().0, 2);
    assert_eq!(bytes(&reopened, 0), b"still valid");
}

#[test]
fn repair_stops_if_the_selected_checkpoint_has_changed() {
    let mut volume = volume(8);
    volume.write(0, 0, b"verified", 1).unwrap();
    let mut changed = volume.snapshot.clone();
    changed.files[0].mtime_ns += 1;
    let bytes = changed.encode();
    let mut header = volume.current.clone();
    header.snapshot_crc = crc32(&bytes);
    volume.device.write(header.bank(), &bytes).unwrap();
    volume
        .device
        .write(header.slot() * BLOCK, &header.encode())
        .unwrap();
    volume.device.flush().unwrap();
    let operations = volume.device.operation;

    assert_eq!(
        volume
            .repair_in_place(header.sequence)
            .unwrap_err()
            .to_string(),
        "selected repair checkpoint changed before publication"
    );
    assert!(volume.write(0, 0, b"unsafe retry", 2).is_err());
    assert_eq!(volume.device.operation, operations);
}

#[test]
fn growth_detects_a_silently_lost_checkpoint_or_snapshot() {
    let mut seed = volume(260);
    seed.write(0, 0, b"before growth", 1).unwrap();
    let old = seed.current.capacity;
    let new = old + 8 * BLOCK;
    seed.device.stable.resize(new as usize, 0);
    let mut next = seed.current.clone();
    next.sequence += 1;

    for offset in [next.slot() * BLOCK, next.bank()] {
        let mut disk = seed.device.crash();
        disk.dropped_writes.push(offset);
        let mut candidate = Volume::open(disk, new).unwrap();
        assert!(candidate.grow(new).is_err());
        assert!(candidate.grow(new).is_err());
        let mut recovered = Volume::open(candidate.device.crash(), new).unwrap();
        assert_eq!(recovered.current.capacity, old);
        assert_eq!(bytes(&recovered, 0), b"before growth");
        assert!(recovered.grow(new).unwrap());
        assert_eq!(recovered.current.capacity, new);
    }
}

#[test]
fn interrupted_growth_preserves_the_pre_growth_checkpoint() {
    let mut seed = volume(260);
    seed.write(0, 0, b"durable before growth", 1).unwrap();
    let old = seed.current.capacity;
    let new = old + 8 * BLOCK;
    seed.device.stable.resize(new as usize, 0);

    for at in 1..=4 {
        for mode in [Failure::Before, Failure::After, Failure::Tear] {
            let mut disk = seed.device.crash();
            disk.fail = Some((at, mode));
            let mut volume = Volume::open(disk, new).unwrap();
            assert!(volume.grow(new).is_err(), "{at} {mode:?}");
            let mut recovered = Volume::open(volume.device.crash(), new).unwrap();
            assert!(matches!(recovered.current.capacity, n if n == old || n == new));
            assert_eq!(bytes(&recovered, 0), b"durable before growth");
            recovered.verify().unwrap();
            let needs_growth = recovered.current.capacity == old;
            let sequence = recovered.current.sequence;
            assert_eq!(recovered.grow(new).unwrap(), needs_growth);
            assert_eq!(recovered.current.capacity, new);
            assert_eq!(
                recovered.current.sequence,
                sequence + u64::from(needs_growth)
            );
            assert!(!recovered.grow(new).unwrap());
            assert_eq!(
                recovered.current.sequence,
                sequence + u64::from(needs_growth)
            );
            assert_eq!(bytes(&recovered, 0), b"durable before growth");
        }
    }
}

#[test]
fn reclaim_detects_a_silently_lost_checkpoint() {
    let mut seed = volume(2);
    seed.write(0, 0, b"older bytes", 1).unwrap();
    seed.write(0, 0, b"current bytes", 2).unwrap();
    let capacity = seed.current.capacity;
    let mut next = seed.current.clone();
    next.sequence += 1;

    for offset in [next.slot() * BLOCK, next.bank()] {
        let mut disk = seed.device.crash();
        disk.dropped_writes.push(offset);
        let mut candidate = Volume::open(disk, capacity).unwrap();
        assert!(candidate.reclaim().is_err());
        assert!(candidate.reclaim().is_err());
        let mut recovered = Volume::open(candidate.device.crash(), capacity).unwrap();
        assert_eq!(bytes(&recovered, 0), b"current bytes");
        if offset == next.bank() {
            // The new slot points at the missing bank. Restore redundancy
            // before accepting the surviving checkpoint's free-space view.
            assert_eq!(recovered.checkpoint_count(), 1);
            assert_eq!(
                recovered.reclaim().unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
            recovered.repair_in_place(2).unwrap();
        } else {
            assert_eq!(recovered.reclaim().unwrap(), BLOCK);
        }
        assert_eq!(recovered.reclaim().unwrap(), 0);
    }
}

#[test]
fn interrupted_offline_reclaim_keeps_current_data() {
    let mut seed = volume(2);
    seed.write(0, 0, b"older bytes", 1).unwrap();
    let older = seed.snapshot.extents[&(0, 0)].offset as usize;
    seed.write(0, 0, b"current bytes", 2).unwrap();
    let capacity = seed.current.capacity;

    for at in 1..=4 {
        for mode in [Failure::Before, Failure::After, Failure::Tear] {
            let mut disk = seed.device.crash();
            disk.fail = Some((at, mode));
            let mut volume = Volume::open(disk, capacity).unwrap();
            assert!(volume.reclaim().is_err(), "{at} {mode:?}");
            let mut recovered = Volume::open(volume.device.crash(), capacity).unwrap();
            assert_eq!(bytes(&recovered, 0), b"current bytes");
            recovered.verify().unwrap();
            if recovered.checkpoint_count() == 1 {
                let sequence = recovered.repair_sequence(false).unwrap();
                recovered.repair_in_place(sequence).unwrap();
            }
            recovered.reclaim().unwrap();
            assert_eq!(recovered.reclaim().unwrap(), 0);
        }
    }

    let mut damaged = seed.device.crash();
    damaged.visible[older] ^= 1;
    let mut volume = Volume::open(damaged, capacity).unwrap();
    assert_eq!(
        volume.reclaim().unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(volume.device.operation, 0);

    let mut volume = Volume::open(seed.device.crash(), capacity).unwrap();
    assert_eq!(
        volume
            .write(0, 0, b"another overwrite", 3)
            .unwrap_err()
            .kind(),
        io::ErrorKind::StorageFull
    );
    assert_eq!(volume.reclaim().unwrap(), BLOCK);
    let seq = volume.current.sequence;
    assert_eq!(volume.reclaim().unwrap(), 0);
    assert_eq!(volume.current.sequence, seq);
    volume.write(0, 0, b"another overwrite", 3).unwrap();
}

#[test]
fn copy_recovery_uses_a_readable_root_without_writing_the_source() {
    let mut seed = volume(8);
    seed.write(0, 0, b"older", 1).unwrap();
    seed.write(0, 0, b"newer", 2).unwrap();
    let capacity = seed.current.capacity;
    let mut disk = seed.device.crash();
    disk.unreadable = Some(seed.current.bank());
    assert!(matches!(
        Volume::open(disk.clone(), capacity),
        Err(e) if e.raw_os_error() == Some(libc::EIO)
    ));
    let (mut volume, unreadable) = Volume::open_for_inspection(&mut disk, capacity).unwrap();
    assert_eq!(unreadable, Some(0));
    assert_eq!(volume.repair_sequence(false).unwrap(), 1);
    assert!(volume.write(0, 0, b"change", 3).is_err());
    let mut destination = Disk::new(capacity);
    volume.repair_copy(&mut destination, 1).unwrap();
    assert_eq!(disk.operation, 0);
    let recovered = Volume::open(destination, capacity).unwrap();
    assert_eq!(recovered.verify().unwrap().1, 2);
    assert_eq!(bytes(&recovered, 0), b"older");
}

#[test]
fn salvage_skips_unreadable_payloads_without_changing_the_source() {
    let mut seed = volume(8);
    seed.write(0, 0, b"unreadable", 1).unwrap();
    seed.write(0, CHUNK as u64, b"intact", 2).unwrap();
    let capacity = seed.current.capacity;
    let mut disk = seed.device.crash();
    disk.unreadable = Some(seed.snapshot.extents[&(0, 0)].offset);
    let volume = Volume::open(&mut disk, capacity).unwrap();
    assert_eq!(
        volume.repair_sequence(false).unwrap_err().kind(),
        io::Error::from_raw_os_error(libc::EIO).kind()
    );
    let scan = volume.scan_payloads().unwrap();
    assert!(scan.read_errors);
    assert_eq!(scan.unique_payloads, 2);
    assert_eq!(scan.findings.len(), 2);
    assert!(scan
        .findings
        .iter()
        .all(|finding| finding.range.key == (0, 0)));
    let mut destination = Disk::new(capacity);
    let damaged = volume.salvage_copy(&mut destination).unwrap();
    assert_eq!(damaged.len(), 1);
    assert_eq!(damaged[0].0.key, (0, 0));
    assert_eq!(damaged[0].1.raw_os_error(), Some(libc::EIO));
    assert_eq!(disk.operation, 0);

    let recovered = Volume::open(destination, capacity).unwrap();
    assert_eq!(recovered.verify().unwrap().1, 2);
    let mut expected = vec![0; CHUNK];
    expected.extend_from_slice(b"intact");
    assert_eq!(bytes(&recovered, 0), expected);

    let mut mixed = seed.device.crash();
    mixed.unreadable = disk.unreadable;
    let second = seed.snapshot.extents[&(0, 1)].offset as usize;
    mixed.visible[second] ^= 1;
    let scan = Volume::open(mixed, capacity)
        .unwrap()
        .scan_payloads()
        .unwrap();
    assert!(scan.read_errors);
    assert_eq!(scan.findings.len(), 3);
    assert!(scan
        .findings
        .iter()
        .any(|finding| finding.range.key == (0, 1)));
}

#[test]
fn repair_copy_accepts_cross_checkpoint_ownership_conflicts() {
    let mut seed = volume(8);
    seed.write(0, 0, b"shared", 1).unwrap();
    let mut old = seed.snapshot.clone();
    let mut checkpoint = seed.current.clone();
    seed.write(0, 0, b"shared", 2).unwrap();
    let latest = seed.snapshot.extents[&(0, 0)];
    let old_extent = old.extents.get_mut(&(0, 0)).unwrap();
    assert_ne!(old_extent.id, latest.id);
    old_extent.offset = latest.offset;
    let encoded = old.encode();
    checkpoint.snapshot_crc = crc32(&encoded);
    seed.device.write(checkpoint.bank(), &encoded).unwrap();
    seed.device.write(BLOCK, &checkpoint.encode()).unwrap();
    seed.device.flush().unwrap();

    let capacity = seed.current.capacity;
    let mut disk = seed.device.crash();
    assert!(matches!(Volume::open(&mut disk, capacity), Err(e) if e.to_string().contains("alias")));
    assert!(Volume::open_for_inspection(&mut disk, capacity).is_err());
    let (mut volume, unreadable) = Volume::open_for_copy_repair(&mut disk, capacity).unwrap();
    assert_eq!(unreadable, None);
    assert_eq!(volume.repair_sequence(true).unwrap(), 2);
    assert!(volume.repair_in_place(2).is_err());
    let mut destination = Disk::new(capacity);
    volume.repair_copy(&mut destination, 2).unwrap();
    assert_eq!(disk.operation, 0);
    let recovered = Volume::open(destination, capacity).unwrap();
    assert_eq!(recovered.verify().unwrap(), (3, 2, 1));
    assert_eq!(bytes(&recovered, 0), b"shared");
}

#[test]
fn repair_copy_falls_back_from_unreadable_newest_payloads() {
    let mut seed = volume(8);
    seed.write(0, 0, b"verified older content", 1).unwrap();
    seed.write(0, 0, b"unreadable new content", 2).unwrap();
    let capacity = seed.current.capacity;
    let mut disk = seed.device.crash();
    disk.unreadable = Some(seed.snapshot.extents[&(0, 0)].offset);
    let volume = Volume::open_for_inspection(&mut disk, capacity).unwrap().0;
    assert!(volume.repair_sequence(false).is_err());
    let sequence = volume.repair_sequence(true).unwrap();
    assert_eq!(sequence, 1);
    let mut destination = Disk::new(capacity);
    volume.repair_copy(&mut destination, sequence).unwrap();
    assert_eq!(disk.operation, 0);

    let recovered = Volume::open(destination, capacity).unwrap();
    assert_eq!(recovered.verify().unwrap().1, 2);
    assert_eq!(bytes(&recovered, 0), b"verified older content");
}
