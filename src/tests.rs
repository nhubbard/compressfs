// SPDX-License-Identifier: GPL-2.0-only

use super::*;
use std::{
    fs,
    sync::atomic::{AtomicUsize, Ordering},
};

pub(super) struct Scratch(pub(super) PathBuf);

impl Scratch {
    pub(super) fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target");
        fs::create_dir_all(&base).unwrap();
        loop {
            let path = base.join(format!(
                "mkcompressfs-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("{e}"),
            }
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn image_builder_rejects_a_replaced_source_of_the_same_size() {
    let scratch = Scratch::new();
    let path = scratch.0.join("source");
    fs::write(&path, b"old").unwrap();
    let original = fs::metadata(&path).unwrap();
    fs::rename(&path, scratch.0.join("old-source")).unwrap();
    fs::write(&path, b"new").unwrap();
    let source = Source {
        name: b"sample".to_vec(),
        input: Some((path, original)),
        size: 3,
    };
    let output = scratch.0.join("image.cfs");
    let error = publish(&output, |image| write_image(image, &[source], 1)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert!(!output.exists());
}

#[test]
fn publish_preserves_a_destination_created_while_staging() {
    let scratch = Scratch::new();
    let output = scratch.0.join("image.cfs");
    let error = publish(&output, |file| {
        file.write_all(b"staged image")?;
        fs::write(&output, b"concurrently created destination")
    })
    .unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&output).unwrap(), b"concurrently created destination");
    assert_eq!(fs::read_dir(&scratch.0).unwrap().count(), 1);
}

#[test]
fn publish_follows_the_open_directory_across_a_rename() {
    let scratch = Scratch::new();
    let parent = scratch.0.join("output");
    let moved = scratch.0.join("moved");
    fs::create_dir(&parent).unwrap();
    publish(&parent.join("image.cfs"), |file| {
        fs::rename(&parent, &moved)?;
        fs::create_dir(&parent)?;
        fs::write(parent.join("image.cfs"), b"replacement directory")?;
        file.write_all(b"published image")
    })
    .unwrap();

    assert_eq!(
        fs::read(moved.join("image.cfs")).unwrap(),
        b"published image"
    );
    assert_eq!(
        fs::read(parent.join("image.cfs")).unwrap(),
        b"replacement directory"
    );
    assert_eq!(fs::read_dir(moved).unwrap().count(), 1);
}

fn parse(bytes: &[u8]) -> format::Result<Image<'_>> {
    let len = Header::parse(bytes, bytes.len() as u64)?.metadata_len;
    let image = Image::open(&bytes[..len], bytes.len() as u64)?;
    image.validate()?;
    Ok(image)
}

use format::{Header, HEADER};

fn fix_checksums(bytes: &mut [u8]) {
    let len = u32::from_le_bytes(bytes[36..40].try_into().unwrap()) as usize;
    let tables = crc32(&bytes[HEADER..len]);
    put32(bytes, 40, tables);
    let header = crc32(&bytes[..60]);
    put32(bytes, 60, header);
}

fn fixture(scratch: &Scratch, name: &str, reverse: bool) -> Vec<u8> {
    let path = scratch.0.join("source");
    fs::write(&path, vec![b'x'; CHUNK + 7]).unwrap();
    let mut inputs = vec![
        Input {
            name: b"file".to_vec(),
            path: Some(path),
        },
        Input {
            name: b"empty-dir".to_vec(),
            path: None,
        },
    ];
    if reverse {
        inputs.reverse();
    }
    let image = scratch.0.join(name);
    create(image.clone(), inputs).unwrap();
    fs::read(image).unwrap()
}

#[test]
fn crc32_matches_bitwise_reference_across_splits() {
    let bytes: Vec<_> = (0..256).map(|i| (i * 71 + 93) as u8).collect();
    for start in 0..8 {
        for length in [0, 1, 7, 8, 9, 15, 16, 17, 137, 248] {
            let data = &bytes[start..start + length];
            let mut reference = !0u32;
            for &byte in data {
                reference ^= u32::from(byte);
                for _ in 0..8 {
                    reference = (reference >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(reference & 1));
                }
            }
            assert_eq!(crc32(data), !reference);
            for split in 0..=data.len() {
                assert_eq!(
                    crate::format::crc32_parts(&data[..split], &data[split..]),
                    !reference
                );
            }
        }
    }
}

#[test]
fn deterministic_image_and_extent_checksums() {
    let scratch = Scratch::new();
    let bytes = fixture(&scratch, "a", false);
    assert_eq!(bytes, fixture(&scratch, "b", true));
    assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    let image = parse(&bytes).unwrap();
    assert_eq!(image.lookup(b"empty-dir").unwrap(), Some(0));
    assert_eq!(image.lookup(b"file").unwrap(), Some(1));
    assert_eq!(image.lookup(b"missing").unwrap(), None);
    let file = image.record(1).unwrap();
    assert_eq!(file.size, (CHUNK + 7) as u64);
    for (i, size) in [CHUNK, 7].into_iter().enumerate() {
        let extent = image.extent(file.first + i).unwrap();
        let at = extent.offset as usize;
        assert_eq!(extent.logical, size);
        assert_eq!(crc32(&bytes[at..at + extent.stored]), extent.crc);
        assert_eq!(&bytes[at..at + 4], &[0x28, 0xb5, 0x2f, 0xfd]);
    }
}

#[test]
fn structural_rejections_even_with_valid_checksums() {
    let scratch = Scratch::new();
    let original = fixture(&scratch, "image", false);
    let ext = HEADER + 2 * ENTRY;
    let second = HEADER + ENTRY;
    for (at, values) in [
        (8, 2u32.to_le_bytes().to_vec()),
        (16, 2u32.to_le_bytes().to_vec()),
        (20, u32::MAX.to_le_bytes().to_vec()),
        (24, u32::MAX.to_le_bytes().to_vec()),
        (28, u64::MAX.to_le_bytes().to_vec()),
        (HEADER + 1, vec![255]),
        (HEADER + 24, vec![b'/']),
        (second + 8, u64::MAX.to_le_bytes().to_vec()),
        (second + 16, 1u32.to_le_bytes().to_vec()),
        (ext, u64::MAX.to_le_bytes().to_vec()),
        (ext + 8, 0u32.to_le_bytes().to_vec()),
        (ext + 12, 1u32.to_le_bytes().to_vec()),
        (ext + EXTENT, 4096u64.to_le_bytes().to_vec()),
    ] {
        let mut corrupt = original.clone();
        corrupt[at..at + values.len()].copy_from_slice(&values);
        fix_checksums(&mut corrupt);
        assert!(parse(&corrupt).is_err(), "mutation at {at} was accepted");
    }
    for size in [0, HEADER - 1, original.len() - 1] {
        assert!(parse(&original[..size]).is_err());
    }
}

#[test]
fn image_creation_preserves_existing_outputs_and_rejects_duplicate_names() {
    let scratch = Scratch::new();
    let path = scratch.0.join("image");
    fs::write(&path, b"existing").unwrap();
    assert_eq!(
        create(path.clone(), vec![]).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(path).unwrap(), b"existing");

    let path = scratch.0.join("duplicate");
    let dir = || Input {
        name: b"duplicate".to_vec(),
        path: None,
    };
    assert!(create(path.clone(), vec![dir(), dir()]).is_err());
    assert!(!path.exists());
}

#[test]
fn empty_root() {
    let scratch = Scratch::new();
    let path = scratch.0.join("empty");
    create(path.clone(), vec![]).unwrap();
    let bytes = fs::read(path).unwrap();
    assert_eq!(bytes.len(), format::BLOCK);
    let image = parse(&bytes).unwrap();
    assert_eq!(image.header.entries, 0);
    assert_eq!(image.header.extents, 0);
}

#[test]
fn publication_hides_partial_output_and_preserves_a_racing_destination() {
    let scratch = Scratch::new();
    let path = scratch.0.join("image");
    let result = publish(&path, |image| {
        image.write_all(b"partial")?;
        assert!(!path.exists());
        Err(io::Error::other("injected write failure"))
    });
    assert!(result.is_err());
    assert_eq!(fs::read_dir(&scratch.0).unwrap().count(), 0);

    let result = publish(&path, |image| {
        image.write_all(b"complete")?;
        fs::write(&path, b"racing output")
    });
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&path).unwrap(), b"racing output");
    assert_eq!(fs::read_dir(&scratch.0).unwrap().count(), 1);
}

#[test]
fn accepts_the_longest_raw_byte_name() {
    let scratch = Scratch::new();
    let path = scratch.0.join("image");
    let name = vec![255; format::NAME_MAX];
    create(
        path.clone(),
        vec![Input {
            name: name.clone(),
            path: None,
        }],
    )
    .unwrap();
    let bytes = fs::read(path).unwrap();
    let image = parse(&bytes).unwrap();
    assert_eq!(image.lookup(&name).unwrap(), Some(0));
    assert_eq!(image.record(0).unwrap().name, name);
}
