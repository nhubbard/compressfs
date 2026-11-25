// SPDX-License-Identifier: GPL-2.0-only
use std::{
    ffi::OsStr,
    fs::{self, OpenOptions},
    os::unix::{
        ffi::OsStrExt,
        fs::{FileExt, MetadataExt},
    },
    path::PathBuf,
    process::{Command, Output},
};

struct Scratch(PathBuf);

impl Scratch {
    fn create() -> Self {
        let target = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target");
        fs::create_dir_all(&target).unwrap();
        for i in 0.. {
            let path = target.join(format!("v2-cli-{}-{i}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("{e}"),
            }
        }
        unreachable!()
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_version("--v2", args)
    }

    fn run_version(&self, version: &str, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_mkcompressfs"))
            .current_dir(&self.0)
            .arg(version)
            .args(args)
            .output()
            .unwrap()
    }

    #[track_caller]
    fn expect(&self, args: &[&str]) -> Vec<u8> {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn writable_formatters_reject_the_nil_uuid() {
    let scratch = Scratch::create();
    fs::create_dir(scratch.0.join("tree")).unwrap();
    for version in ["--v2", "--v3", "--v4", "--paged", "--indexed"] {
        for id in ["00000000000000000000000000000000", "00000000-0000-0000-0000-000000000000"] {
            let result = scratch.run_version(version, &["format", "volume", "2097152", id, "tree"]);
            assert!(!result.status.success(), "{version}");
            assert!(String::from_utf8_lossy(&result.stderr).contains("UUID must be nonzero"));
        }
    }
    assert!(!scratch.0.join("volume").exists());
}

#[test]
fn writable_image_round_trip_across_processes() {
    let scratch = Scratch::create();
    let format = [
        "format",
        "v2.img",
        "2097152",
        "1bfb0449885b9ae2ce530fa87a304326",
        "sample",
    ];
    scratch.expect(&format);
    assert!(!scratch.run(&format).status.success());

    let original = fs::read(scratch.0.join("v2.img")).unwrap();
    let oversized = fs::File::create(scratch.0.join("oversized")).unwrap();
    oversized.set_len(2 * 1024 * 1024 + 1).unwrap();
    for source in [".", "oversized"] {
        let output = scratch.run(&["write", "v2.img", "sample", "0", source]);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr)
            .contains("write source must be a regular file up to 2 MiB"));
    }
    assert_eq!(fs::read(scratch.0.join("v2.img")).unwrap(), original);

    let expected = vec![0x6b; 140_000];
    fs::write(scratch.0.join("input"), &expected).unwrap();
    scratch.expect(&["write", "v2.img", "sample", "0", "input"]);
    assert_eq!(scratch.expect(&["read", "v2.img", "sample"]), expected);
    scratch.expect(&["recompress", "v2.img", "sample", "0", "19"]);
    let mixed = String::from_utf8(scratch.expect(&["inspect", "v2.img"])).unwrap();
    assert!(mixed.contains("raw_extents=1\nzstd_extents=1\n"));
    assert_eq!(
        scratch.expect(&["read", "v2.img", "sample", "131070", "4"]),
        vec![0x6b; 4]
    );
    assert_eq!(
        scratch.expect(&["read", "v2.img", "sample", "1", "18446744073709551615"]),
        expected[1..]
    );
    assert!(scratch
        .expect(&["read", "v2.img", "sample", "18446744073709551615", "1"])
        .is_empty());
    scratch.expect(&["truncate", "v2.img", "sample", "29"]);
    scratch.expect(&["truncate", "v2.img", "sample", "42"]);
    let mut wanted = vec![0x6b; 29];
    wanted.resize(42, 0);
    assert_eq!(scratch.expect(&["read", "v2.img", "sample"]), wanted);

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(scratch.0.join("v2.img"))
        .unwrap();
    file.try_lock().unwrap();
    assert!(!scratch
        .run(&["truncate", "v2.img", "sample", "0"])
        .status
        .success());
    assert!(!scratch.run(&["read", "v2.img", "sample"]).status.success());
    assert_eq!(scratch.fsck(&["-n", "v2.img"]).status.code(), Some(8));
    assert_eq!(
        scratch.fsck(&["--repair-in-place", "v2.img"]).status.code(),
        Some(8)
    );
    // Model a parallel test child that still has the file open before exec.
    let inherited = file.try_clone().unwrap();
    file.unlock().unwrap();
    drop(file);
    assert_eq!(scratch.expect(&["read", "v2.img", "sample"]), wanted);
    assert_eq!(scratch.fsck(&["-n", "v2.img"]).status.code(), Some(0));
    drop(inherited);
}

#[test]
fn verifier_checks_payloads_reachable_only_from_the_older_root() {
    let scratch = Scratch::create();
    scratch.expect(&[
        "format",
        "v2.img",
        "2097152",
        "1bfb0449885b9ae2ce530fa87a304326",
        "sample",
    ]);
    fs::write(scratch.0.join("input"), b"older").unwrap();
    scratch.expect(&["write", "v2.img", "sample", "0", "input"]);
    fs::write(scratch.0.join("input"), b"newer").unwrap();
    scratch.expect(&["write", "v2.img", "sample", "0", "input"]);
    let report = scratch.expect(&["verify", "v2.img"]);
    assert!(String::from_utf8_lossy(&report).contains("2 valid checkpoint(s), 2 unique payload(s)"));

    let image = OpenOptions::new()
        .write(true)
        .open(scratch.0.join("v2.img"))
        .unwrap();
    // The first allocation starts at the documented v2 data offset.
    image.write_all_at(b"X", 794624).unwrap();
    assert_eq!(scratch.expect(&["read", "v2.img", "sample"]), b"newer");
    let output = scratch.run(&["verify", "v2.img"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("offset 794624: payload checksum mismatch"));
}

impl Scratch {
    fn fsck(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_fsck-compressfs"))
            .current_dir(&self.0)
            .args(args)
            .output()
            .unwrap()
    }
}

#[test]
fn fsck_literal_sources_preserve_exit_statuses() {
    let scratch = Scratch::create();
    scratch.expect(&[
        "format",
        "image",
        "2097152",
        "1bfb0449885b9ae2ce530fa87a304326",
        "sample",
    ]);
    fs::rename(scratch.0.join("image"), scratch.0.join("--help")).unwrap();
    std::os::unix::fs::symlink("--help", scratch.0.join("image-link")).unwrap();
    fs::write(scratch.0.join("-truncated"), b"short").unwrap();
    for (args, status) in [
        (&["--", "--help"][..], 0),
        (&["-n", "--", "--help"], 0),
        (&["-n", "image-link"], 0),
        (&["-p", "--", "--help"], 0),
        (&["-a", "--", "--help"], 0),
        (&["-a", "-f", "--", "--help"], 0),
        (&["-f", "-p", "--", "--help"], 0),
        (&["-f", "--", "--help"], 0),
        (&["-a", "-f", "--", "-truncated"], 4),
        (&["-a", "-n", "--", "--help"], 16),
        (&["-a", "-f"], 16),
        (&["--", "-truncated"], 4),
        (&["--", "-missing"], 8),
        (&["-missing"], 16),
        (&["--repair-copy", "--", "--", "--help"], 1),
        (&["--", "--"], 0),
    ] {
        let output = scratch.fsck(args);
        assert_eq!(
            output.status.code(),
            Some(status),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn fsck_identifies_a_truncated_checkpoint_area() {
    let scratch = Scratch::create();
    scratch.expect(&[
        "format",
        "truncated",
        "2097152",
        "1bfb0449885b9ae2ce530fa87a304326",
        "sample",
    ]);
    let path = scratch.0.join("truncated");
    OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(4096)
        .unwrap();
    let before = fs::read(&path).unwrap();
    for args in [
        &["-n", "truncated"][..],
        &["--repair-in-place", "truncated"],
        &["--repair-copy", "copy", "truncated"],
        &["--salvage-copy", "copy", "truncated"],
    ] {
        let output = scratch.fsck(args);
        assert_eq!(output.status.code(), Some(4), "{:?}", output.stderr);
        assert!(String::from_utf8_lossy(&output.stderr).contains(
            "truncated checkpoint area: source has 4096 bytes, requires at least 8192"
        ));
    }
    assert_eq!(fs::read(path).unwrap(), before);
    assert!(!scratch.0.join("copy").exists());
    let mut alternate_only = vec![0; 4096];
    alternate_only.extend_from_slice(&before[..8]);
    fs::write(scratch.0.join("alternate-only"), &alternate_only).unwrap();
    let output = scratch.fsck(&["-n", "alternate-only"]);
    assert_eq!(output.status.code(), Some(4), "{:?}", output.stderr);
    assert!(String::from_utf8_lossy(&output.stderr).contains(
        "truncated checkpoint area: source has 4104 bytes, requires at least 8192"
    ));

    fs::write(scratch.0.join("magic-only"), &before[..8]).unwrap();
    let output = scratch.fsck(&["--repair-copy", "copy", "magic-only"]);
    assert_eq!(output.status.code(), Some(4), "{:?}", output.stderr);
    assert!(String::from_utf8_lossy(&output.stderr).contains(
        "truncated checkpoint area: source has 8 bytes, requires at least 8192"
    ));
    assert!(!scratch.0.join("copy").exists());

    fs::write(scratch.0.join("short-header"), b"CFSZSTD\0").unwrap();
    let output = scratch.fsck(&["-n", "short-header"]);
    assert_eq!(output.status.code(), Some(4), "{:?}", output.stderr);
    assert!(String::from_utf8_lossy(&output.stderr).contains(
        "truncated filesystem header: source has 8 bytes, requires at least 64"
    ));
}

#[test]
fn fsck_reports_invalid_v1_metadata_without_a_checkpoint_signature() {
    let scratch = Scratch::create();
    let mut damaged = [0; 8192];
    damaged[..8].copy_from_slice(b"CFSZSTD\0");
    let source = scratch.0.join("damaged");
    fs::write(&source, damaged).unwrap();

    for args in [
        &["-n", "damaged"][..],
        &["--repair-in-place", "damaged"],
        &["--repair-copy", "recovered", "damaged"],
    ] {
        let output = scratch.fsck(args);
        assert_eq!(output.status.code(), Some(4), "{:?}", output.stderr);
        assert!(String::from_utf8_lossy(&output.stderr).contains("invalid v1 metadata"));
    }
    assert_eq!(fs::read(source).unwrap(), damaged);
    assert!(!scratch.0.join("recovered").exists());
}

#[test]
fn fsck_refuses_to_repair_conflicting_checkpoint_families() {
    let scratch = Scratch::create();
    let id = "1bfb0449885b9ae2ce530fa87a304326";
    scratch.expect(&["format", "fixed", "2097152", id, "sample"]);
    fs::write(scratch.0.join("input"), b"fixed data").unwrap();
    scratch.expect(&["write", "fixed", "sample", "0", "input"]);
    fs::create_dir(scratch.0.join("tree")).unwrap();
    let indexed = scratch.run_version("--indexed", &["format", "indexed", "2097152", id, "tree"]);
    assert!(indexed.status.success(), "{:?}", indexed.stderr);
    let path = scratch.0.join("fixed");
    let before = fs::read(scratch.0.join("indexed")).unwrap();
    OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .write_all_at(&before[..4096], 0)
        .unwrap();
    let mixed = fs::read(&path).unwrap();
    for args in [
        &["-n", "fixed"][..],
        &["--repair-in-place", "fixed"],
        &["--repair-copy", "recovered", "fixed"],
        &["--salvage-copy", "recovered", "fixed"],
    ] {
        let output = scratch.fsck(args);
        assert_eq!(output.status.code(), Some(4), "{:?}", output.stderr);
        assert!(String::from_utf8_lossy(&output.stderr).contains("conflicting format families"));
    }
    assert_eq!(fs::read(path).unwrap(), mixed);
    assert!(!scratch.0.join("recovered").exists());
    use compressfs::indexed_checkpoint::IndexedCheckpoint;
    let mut page: [u8; 4096] = before[..4096].try_into().unwrap();
    let mut checkpoint = IndexedCheckpoint::decode(&page, 0, u64::MAX).unwrap();
    checkpoint.capacity += 4096;
    checkpoint.encode(&mut page).unwrap();
    let path = scratch.0.join("fixed");
    OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .write_all_at(&page, 0)
        .unwrap();
    let short = fs::read(&path).unwrap();
    let output = scratch.fsck(&["--repair-in-place", "fixed"]);
    assert_eq!(output.status.code(), Some(4), "{:?}", output.stderr);
    assert!(String::from_utf8_lossy(&output.stderr).contains("conflicting format families"));
    let output = scratch.run(&["write", "fixed", "sample", "0", "input"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("different format family"));
    assert_eq!(fs::read(&path).unwrap(), short);

    page[72] = 1;
    let checksum = !page[..4092].iter().fold(!0u32, |mut crc, &byte| {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb88320 & 0u32.wrapping_sub(crc & 1));
        }
        crc
    });
    page[4092..].copy_from_slice(&checksum.to_le_bytes());
    OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .write_all_at(&page, 0)
        .unwrap();
    let before = fs::read(&path).unwrap();
    let output = scratch.fsck(&["--repair-in-place", "fixed"]);
    assert_eq!(output.status.code(), Some(4), "{:?}", output.stderr);
    assert!(String::from_utf8_lossy(&output.stderr).contains("conflicting format families"));
    let output = scratch.run(&["write", "fixed", "sample", "0", "input"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("different format family"));
    assert_eq!(fs::read(path).unwrap(), before);
}

#[test]
fn fsck_repairs_a_copy_without_touching_the_source() {
    let scratch = Scratch::create();
    scratch.expect(&[
        "format",
        "v2.img",
        "2097152",
        "1bfb0449885b9ae2ce530fa87a304326",
        "sample",
    ]);
    assert_eq!(scratch.fsck(&["-n", "v2.img"]).status.code(), Some(0));
    fs::write(scratch.0.join("input"), b"recovered bytes").unwrap();
    scratch.expect(&["write", "v2.img", "sample", "0", "input"]);
    let source = scratch.0.join("v2.img");
    let image = OpenOptions::new().write(true).open(&source).unwrap();
    // A recognized magic alone cannot hide the surviving checkpoint.
    for magic in [b"CFSZSTD\0", b"CFSPG001", b"CFSPG002", b"CFSPG003"] {
        image.write_all_at(magic, 0).unwrap();
        let degraded = scratch.fsck(&["-n", "v2.img"]);
        assert_eq!(degraded.status.code(), Some(4), "{:?}", degraded.stderr);
        assert!(String::from_utf8_lossy(&degraded.stdout).contains("Verified v2 sequence 1"));
    }
    let before = fs::read(&source).unwrap();
    assert_eq!(scratch.fsck(&["-a", "-f", "v2.img"]).status.code(), Some(4));
    for flags in ["-af", "-fa", "-nf", "-fn", "-pf", "-fp"] {
        assert_eq!(scratch.fsck(&[flags, "v2.img"]).status.code(), Some(4));
    }
    for flags in ["-ap", "-ff", "-yf"] {
        assert_eq!(scratch.fsck(&[flags, "v2.img"]).status.code(), Some(16));
    }
    assert_eq!(fs::read(&source).unwrap(), before);
    let repair = ["--repair-copy", "repaired", "v2.img"];
    assert_eq!(scratch.fsck(&repair).status.code(), Some(1));
    assert_eq!(scratch.fsck(&repair).status.code(), Some(8));
    assert_eq!(fs::read(source).unwrap(), before);
    assert_eq!(scratch.fsck(&["-n", "repaired"]).status.code(), Some(0));
    assert_eq!(
        scratch.expect(&["read", "repaired", "sample"]),
        b"recovered bytes"
    );

    image.write_all_at(b"X", 794624).unwrap();
    assert_eq!(
        scratch
            .fsck(&["--repair-copy", "bad", "v2.img"])
            .status
            .code(),
        Some(4)
    );
    assert!(!scratch.0.join("bad").exists());
}

#[test]
fn fsck_checks_v1_frames() {
    let scratch = Scratch::create();
    fs::write(scratch.0.join("input"), vec![b'Z'; 2 * 131072]).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_mkcompressfs"))
        .current_dir(&scratch.0)
        .args(["v1.img", "--file", "sample", "input"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(scratch.fsck(&["v1.img"]).status.code(), Some(0));
    let image = OpenOptions::new()
        .read(true)
        .write(true)
        .open(scratch.0.join("v1.img"))
        .unwrap();
    for entry in 0..2 {
        let mut address = [0; 8];
        image
            .read_exact_at(&mut address, 64 + 88 + entry * 24)
            .unwrap();
        let offset = u64::from_le_bytes(address);
        let mut first = [0];
        image.read_exact_at(&mut first, offset).unwrap();
        image.write_all_at(&[first[0] ^ 1], offset).unwrap();
    }
    let result = scratch.fsck(&["v1.img"]);
    assert_eq!(result.status.code(), Some(4));
    let errors = String::from_utf8(result.stderr).unwrap();
    assert!(errors.contains(r#"in "sample", logical byte range 0..131072"#));
    assert!(errors.contains(r#"in "sample", logical byte range 131072..262144"#));
}

#[test]
fn fsck_repairs_from_whichever_checkpoint_has_complete_payloads() {
    let scratch = Scratch::create();
    scratch.expect(&[
        "format",
        "v2.img",
        "2097152",
        "1bfb0449885b9ae2ce530fa87a304326",
        "sample",
    ]);
    fs::write(scratch.0.join("input"), b"older").unwrap();
    scratch.expect(&["write", "v2.img", "sample", "0", "input"]);
    fs::write(scratch.0.join("input"), b"newer").unwrap();
    scratch.expect(&["write", "v2.img", "sample", "0", "input"]);
    let healthy = fs::read(scratch.0.join("v2.img")).unwrap();
    assert_eq!(
        scratch
            .fsck(&["--repair-copy", "unneeded", "v2.img"])
            .status
            .code(),
        Some(16)
    );
    assert!(!scratch.0.join("unneeded").exists());

    for (name, offset, expected, sequence) in [
        ("old-damaged", 794624, b"newer", 2),
        ("new-damaged", 798720, b"older", 1),
    ] {
        let source = scratch.0.join(name);
        let mut damaged = healthy.clone();
        damaged[offset] ^= 1;
        fs::write(&source, &damaged).unwrap();
        let info = scratch.expect(&["inspect", name]);
        assert!(String::from_utf8_lossy(&info).contains("sequence=2\ncheckpoint_roots=2"));
        let check = scratch.fsck(&["-n", name]);
        assert_eq!(check.status.code(), Some(4));
        assert!(String::from_utf8_lossy(&check.stderr).contains(&format!(
            "newest verified recovery checkpoint is sequence {sequence}"
        )));
        let output = format!("{name}-repaired");
        let repair = scratch.fsck(&["--repair-copy", &output, name]);
        assert_eq!(repair.status.code(), Some(1), "{:?}", repair.stderr);
        assert!(
            String::from_utf8_lossy(&repair.stdout).contains(&format!("from sequence {sequence}"))
        );
        assert_eq!(scratch.expect(&["read", &output, "sample"]), expected);
        assert_eq!(scratch.fsck(&["-n", &output]).status.code(), Some(0));
        assert_eq!(fs::read(source).unwrap(), damaged);
        let repair = scratch.fsck(&["--repair-in-place", name]);
        assert_eq!(repair.status.code(), Some(1), "{:?}", repair.stderr);
        assert!(
            String::from_utf8_lossy(&repair.stdout).contains(&format!("from sequence {sequence}"))
        );
        assert_eq!(scratch.expect(&["read", name, "sample"]), expected);
        assert_eq!(scratch.fsck(&["-n", name]).status.code(), Some(0));
    }

    let mut damaged = healthy;
    damaged[794624] ^= 1;
    damaged[798720] ^= 1;
    fs::write(scratch.0.join("both-damaged"), damaged).unwrap();
    let check = scratch.fsck(&["-n", "both-damaged"]);
    assert_eq!(check.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&check.stderr)
        .contains("no readable checkpoint has a complete payload set"));
}

#[test]
fn trim_image_punches_stale_allocations_and_preserves_both_roots() {
    const BLOCK: u64 = 4096;
    const FIRST: u64 = 794624;
    let scratch = Scratch::create();
    scratch.expect(&[
        "format",
        "image",
        "2097152",
        "1bfb0449885b9ae2ce530fa87a304326",
        "sample",
    ]);
    for byte in [b'A', b'B', b'C'] {
        fs::write(scratch.0.join("input"), vec![byte; BLOCK as usize]).unwrap();
        scratch.expect(&["write", "image", "sample", "0", "input"]);
    }

    let image_path = scratch.0.join("image");
    let before = fs::read(&image_path).unwrap();
    let live_start = (FIRST + BLOCK) as usize;
    let live_end = (FIRST + 3 * BLOCK) as usize;
    assert_eq!(before[FIRST as usize], b'A');
    assert_eq!(before[live_start], b'B');
    assert_eq!(before[(FIRST + 2 * BLOCK) as usize], b'C');
    let info = String::from_utf8(scratch.expect(&["inspect", "image"])).unwrap();
    let largest = before.len() as u64 - FIRST - 3 * BLOCK;
    assert!(info.contains("\nfree_data_ranges=2\n"));
    assert!(info.contains(&format!("\nlargest_free_data_range_bytes={largest}\n")));

    let allocated = fs::metadata(&image_path).unwrap().blocks();
    scratch.expect(&["trim-image", "image"]);
    let after = fs::read(&image_path).unwrap();
    assert_eq!(before.len(), after.len());
    assert_eq!(&before[..FIRST as usize], &after[..FIRST as usize]);
    assert!(after[FIRST as usize..live_start]
        .iter()
        .all(|&byte| byte == 0));
    assert_eq!(&before[live_start..live_end], &after[live_start..live_end]);
    assert!(fs::metadata(&image_path).unwrap().blocks() <= allocated);
    assert_eq!(scratch.fsck(&["-n", "image"]).status.code(), Some(0));
    assert_eq!(
        scratch.expect(&["read", "image", "sample"]),
        vec![b'C'; BLOCK as usize]
    );

    let mut degraded = before;
    degraded[BLOCK as usize] ^= 1; // Invalidate the newest checkpoint slot.
    let path = scratch.0.join("degraded");
    fs::write(&path, &degraded).unwrap();
    let info = String::from_utf8(scratch.expect(&["inspect", "degraded"])).unwrap();
    assert!(info.contains("checkpoint_roots=1"));
    assert!(info.contains("checkpoint_degraded=1"));
    assert!(!info.contains("retained_only_bytes=") && !info.contains("free_data_"));
    assert!(!scratch.run(&["trim-image", "degraded"]).status.success());
    assert_eq!(fs::read(path).unwrap(), degraded);
}

#[test]
fn grow_copy_preserves_checkpoints_and_refuses_invalid_destinations() {
    let scratch = Scratch::create();
    scratch.expect(&[
        "format",
        "source",
        "802816",
        "a9707dedcdf5462d9006e74319bc23da",
        "sample",
    ]);
    for bytes in [b"old", b"new"] {
        fs::write(scratch.0.join("input"), bytes).unwrap();
        scratch.expect(&["write", "source", "sample", "0", "input"]);
    }
    let source = scratch.0.join("source");
    let original = fs::read(&source).unwrap();
    let info = scratch.expect(&["inspect", "source"]);
    assert_eq!(
        String::from_utf8(info).unwrap(),
        "format=2\nvolume_uuid=a9707dedcdf5462d9006e74319bc23da\nsequence=2\ncheckpoint_roots=2\nfilesystem_bytes=802816\nbacking_device_bytes=802816\ngrowable_bytes=0\nextents=1\nlogical_bytes=3\nmapped_bytes=3\nstored_bytes=3\nallocated_bytes=4096\nraw_extents=1\nzstd_extents=0\nextent_limit=4096\nfree_extent_slots=4095\ncheckpoint_degraded=0\nretained_only_bytes=4096\nfree_data_bytes=0\nfree_data_ranges=0\nlargest_free_data_range_bytes=0\n"
    );
    for invalid_size in ["798720", "802816", "802817"] {
        assert!(!scratch
            .run(&["grow-copy", "source", "invalid", invalid_size])
            .status
            .success());
        assert!(!scratch.0.join("invalid").exists());
    }
    let command = ["grow-copy", "source", "grown", "806912"];
    scratch.expect(&command);
    assert!(!scratch.run(&command).status.success());
    assert_eq!(fs::read(&source).unwrap(), original);
    assert_eq!(fs::metadata(scratch.0.join("grown")).unwrap().len(), 806912);
    assert_eq!(scratch.expect(&["read", "grown", "sample"]), b"new");
    let verification = scratch.expect(&["verify", "grown"]);
    assert!(String::from_utf8_lossy(&verification)
        .contains("sequence 2, 2 valid checkpoint(s), 2 unique payload(s)"));

    let mut damaged = original.clone();
    damaged[794624] ^= 1; // Payload reachable only from the older checkpoint.
    fs::write(scratch.0.join("damaged"), &damaged).unwrap();
    let copy = scratch.run(&["grow-copy", "damaged", "rejected", "806912"]);
    assert!(!copy.status.success());
    assert!(
        String::from_utf8_lossy(&copy.stderr).contains("payload checksum mismatch while copying")
    );
    assert!(!scratch.0.join("rejected").exists());
    assert_eq!(fs::read(scratch.0.join("damaged")).unwrap(), damaged);
    assert!(fs::read_dir(&scratch.0).unwrap().all(|entry| !entry
        .unwrap()
        .file_name()
        .as_bytes()
        .starts_with(b".mkcompressfs-")));

    let grown = OpenOptions::new()
        .write(true)
        .open(scratch.0.join("grown"))
        .unwrap();
    grown.write_all_at(b"X", 0).unwrap();
    assert_eq!(scratch.expect(&["read", "grown", "sample"]), b"old");
    assert!(!scratch
        .run(&["grow-copy", "grown", "degraded", "811008"])
        .status
        .success());
    assert!(!scratch.0.join("degraded").exists());
}

#[test]
fn upgrade_v4_relocates_both_retained_generations() {
    let scratch = Scratch::create();
    scratch.expect(&[
        "format",
        "legacy",
        "802816",
        "a9707dedcdf5462d9006e74319bc23da",
        "sample",
    ]);
    for bytes in [b"older", b"newer"] {
        fs::write(scratch.0.join("input"), bytes).unwrap();
        scratch.expect(&["write", "legacy", "sample", "0", "input"]);
    }
    let source = scratch.0.join("legacy");
    let original = fs::read(&source).unwrap();
    scratch.expect(&["upgrade-v4", "legacy", "replacement"]);
    assert_eq!(fs::read(source).unwrap(), original);
    let upgraded = OpenOptions::new()
        .read(true)
        .write(true)
        .open(scratch.0.join("replacement"))
        .unwrap();
    let mut header = [0; 64];
    upgraded.read_exact_at(&mut header, 0).unwrap();
    assert_eq!(&header[8..12], &4u32.to_le_bytes());
    assert_eq!(&header[16..32], &original[16..32]);
    let capacity = 25174016 + 2 * 4096;
    assert_eq!(upgraded.metadata().unwrap().len(), capacity);
    let checked = scratch.fsck(&["-n", "replacement"]);
    assert_eq!(checked.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&checked.stdout)
        .contains("sequence 2, 2 valid checkpoint(s), 2 unique payload(s)"));

    for expected in [b"newer", b"older"] {
        let output = Command::new(env!("CARGO_BIN_EXE_mkcompressfs"))
            .current_dir(&scratch.0)
            .args(["--v4", "read", "replacement", "sample"])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, expected);
        // Damage the newest slot to force fallback to the relocated old root.
        upgraded.write_all_at(b"X", 0).unwrap();
    }
}

#[test]
fn fsck_repairs_in_place_only_when_needed() {
    let scratch = Scratch::create();
    scratch.expect(&[
        "format",
        "repair.img",
        "2097152",
        "1bfb0449885b9ae2ce530fa87a304326",
        "sample",
    ]);
    let repair = ["--repair-in-place", "repair.img"];
    assert_eq!(scratch.fsck(&repair).status.code(), Some(0));

    fs::write(scratch.0.join("input"), b"last good checkpoint").unwrap();
    scratch.expect(&["write", "repair.img", "sample", "0", "input"]);
    let source = scratch.0.join("repair.img");
    let image = OpenOptions::new().write(true).open(&source).unwrap();
    image.write_all_at(b"bad root", 0).unwrap();
    assert_eq!(scratch.fsck(&["-n", "repair.img"]).status.code(), Some(4));
    let degraded = fs::read(&source).unwrap();
    for flag in ["-p", "-a"] {
        assert_eq!(scratch.fsck(&[flag, "repair.img"]).status.code(), Some(4));
        assert_eq!(fs::read(&source).unwrap(), degraded);
    }
    assert_eq!(scratch.fsck(&repair).status.code(), Some(1));
    let repaired = fs::read(&source).unwrap();
    assert_eq!(scratch.fsck(&repair).status.code(), Some(0));
    assert_eq!(fs::read(source).unwrap(), repaired);
    assert_eq!(
        scratch.expect(&["read", "repair.img", "sample"]),
        b"last good checkpoint"
    );
}

#[test]
fn fsck_rebuilds_a_damaged_alternate_slot_on_a_fresh_volume() {
    let scratch = Scratch::create();
    scratch.expect(&[
        "format",
        "fresh.img",
        "2097152",
        "1bfb0449885b9ae2ce530fa87a304326",
        "sample",
    ]);
    assert_eq!(scratch.fsck(&["-n", "fresh.img"]).status.code(), Some(0));
    let inspect = || String::from_utf8(scratch.expect(&["inspect", "fresh.img"])).unwrap();
    assert!(inspect().contains("checkpoint_degraded=0"));
    let image = OpenOptions::new()
        .write(true)
        .open(scratch.0.join("fresh.img"))
        .unwrap();
    image.write_all_at(b"incomplete checkpoint", 4096).unwrap();
    assert!(inspect().contains("checkpoint_degraded=1"));
    assert_eq!(scratch.fsck(&["-n", "fresh.img"]).status.code(), Some(4));
    assert_eq!(
        scratch
            .fsck(&["--repair-in-place", "fresh.img"])
            .status
            .code(),
        Some(1)
    );
    let checked = scratch.fsck(&["-n", "fresh.img"]);
    assert_eq!(checked.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&checked.stdout).contains("sequence 1, 2 valid checkpoint"));
    assert!(scratch.expect(&["read", "fresh.img", "sample"]).is_empty());
}

#[test]
fn device_format_refuses_regular_images() {
    let scratch = Scratch::create();
    let path = scratch.0.join("existing.img");
    fs::write(&path, b"preserve this file").unwrap();
    let uuid = "82a67fe781144c36aa19f4817be3dd3b";

    for args in [
        vec!["format-device", "existing.img", "--force", uuid],
        vec!["format-device", "existing.img", uuid],
    ] {
        assert!(!scratch.run(&args).status.success());
        assert_eq!(fs::read(&path).unwrap(), b"preserve this file");
    }
}

#[test]
fn offline_growth_publishes_capacity_and_preserves_the_previous_root() {
    let scratch = Scratch::create();
    scratch.expect(&[
        "format",
        "grow.img",
        "2097152",
        "82a67fe781144c36aa19f4817be3dd3b",
        "sample",
    ]);
    fs::write(scratch.0.join("input"), b"keep me").unwrap();
    scratch.expect(&["write", "grow.img", "sample", "0", "input"]);
    let image = OpenOptions::new()
        .write(true)
        .open(scratch.0.join("grow.img"))
        .unwrap();
    let inspect = || String::from_utf8(scratch.expect(&["inspect", "grow.img"])).unwrap();
    image.set_len(3 * 1024 * 1024 + 1).unwrap();
    assert!(inspect().contains("growable_bytes=0\n"));
    image.set_len(3 * 1024 * 1024).unwrap();
    assert!(inspect().contains("growable_bytes=1048576\n"));
    assert_eq!(scratch.fsck(&["-n", "grow.img"]).status.code(), Some(0));
    scratch.expect(&["grow", "grow.img"]);
    let already_grown = scratch.expect(&["grow", "grow.img"]);
    assert_eq!(already_grown, b"Filesystem already spans 3145728 bytes\n");
    let grown = fs::read(scratch.0.join("grow.img")).unwrap();
    image.set_len(2 * 1024 * 1024).unwrap();
    let repaired = scratch.fsck(&["--repair-in-place", "grow.img"]);
    assert_eq!(repaired.status.code(), Some(4), "{:?}", repaired.stderr);
    assert!(String::from_utf8_lossy(&repaired.stderr).contains("restore its size"));
    for args in [
        &["grow", "grow.img"][..],
        &["write", "grow.img", "sample", "0", "input"],
        &["trim-image", "grow.img"],
    ] {
        let refused = scratch.run(args);
        assert!(!refused.status.success());
        assert!(String::from_utf8_lossy(&refused.stderr).contains("restore its size"));
    }
    image.set_len(3 * 1024 * 1024).unwrap();
    assert_eq!(fs::read(scratch.0.join("grow.img")).unwrap(), grown);
    assert_eq!(scratch.fsck(&["-n", "grow.img"]).status.code(), Some(0));
    assert_eq!(scratch.expect(&["read", "grow.img", "sample"]), b"keep me");
}

#[test]
fn salvage_copy_omits_only_damaged_payloads() {
    let scratch = Scratch::create();
    scratch.expect(&[
        "format",
        "source.img",
        "2097152",
        "82a67fe781144c36aa19f4817be3dd3b",
        "sample",
    ]);
    fs::write(scratch.0.join("bad"), b"damaged").unwrap();
    fs::write(scratch.0.join("good"), b"survives").unwrap();
    scratch.expect(&["write", "source.img", "sample", "0", "bad"]);
    scratch.expect(&["write", "source.img", "sample", "131072", "good"]);
    let path = scratch.0.join("source.img");
    let image = OpenOptions::new().write(true).open(&path).unwrap();
    image.write_all_at(b"X", 794624).unwrap();
    let before = fs::read(&path).unwrap();

    assert_eq!(
        scratch
            .fsck(&["--repair-copy", "repair.img", "source.img"])
            .status
            .code(),
        Some(4)
    );
    let check = scratch.fsck(&["-n", "source.img"]);
    assert_eq!(check.status.code(), Some(4));
    let findings = String::from_utf8(check.stderr).unwrap();
    for sequence in [1, 2] {
        assert!(findings.contains(&format!(
            "in checkpoint {sequence}, inode slot 0, logical byte range 0..7"
        )));
    }
    let salvage = ["--salvage-copy", "salvage.img", "source.img"];
    let result = scratch.fsck(&salvage);
    assert_eq!(result.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("inode slot 0 logical byte range 0..7")
    );
    assert!(String::from_utf8_lossy(&result.stderr).contains(r#"with a hole in "/sample""#));
    assert_eq!(scratch.fsck(&salvage).status.code(), Some(8));
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(scratch.fsck(&["-n", "salvage.img"]).status.code(), Some(0));

    let actual = scratch.expect(&["read", "salvage.img", "sample"]);
    let mut expected = vec![0; 131072];
    expected.extend_from_slice(b"survives");
    assert_eq!(actual, expected);

    image.write_all_at(b"X", 794624 + 4096).unwrap();
    let check = scratch.fsck(&["-n", "source.img"]);
    assert_eq!(check.status.code(), Some(4));
    let findings = String::from_utf8(check.stderr).unwrap();
    assert_eq!(findings.matches("in checkpoint ").count(), 3);
    assert!(findings.contains("in checkpoint 2, inode slot 0, logical byte range 131072..131080"));
}

#[test]
fn salvage_reports_nested_paths_with_escaped_bytes() {
    let scratch = Scratch::create();
    let mkfs = |args: &[&OsStr]| {
        let output = Command::new(env!("CARGO_BIN_EXE_mkcompressfs"))
            .current_dir(&scratch.0)
            .arg("--v3")
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    mkfs(
        &[
            "format",
            "source",
            "2097152",
            "82a67fe781144c36aa19f4817be3dd3b",
        ]
        .map(OsStr::new),
    );
    mkfs(&["mkdir", "source", "dir"].map(OsStr::new));
    let file = OsStr::from_bytes(b"dir/line\n\xff");
    mkfs(&[OsStr::new("create"), OsStr::new("source"), file]);
    fs::write(scratch.0.join("input"), b"bad").unwrap();
    mkfs(&[
        OsStr::new("write"),
        OsStr::new("source"),
        file,
        OsStr::new("0"),
        OsStr::new("input"),
    ]);
    mkfs(&["rename", "source", "dir", "moved"].map(OsStr::new));
    let image = OpenOptions::new()
        .write(true)
        .open(scratch.0.join("source"))
        .unwrap();
    image.write_all_at(b"X", 794624).unwrap();

    let result = scratch.fsck(&["--salvage-copy", "salvaged", "source"]);
    assert_eq!(result.status.code(), Some(1));
    let report = String::from_utf8(result.stderr).unwrap();
    assert_eq!(report.lines().count(), 1);
    assert!(report.contains(r#""/moved/line\n\xFF""#), "{report}");

    let result = scratch.fsck(&["-n", "source"]);
    assert_eq!(result.status.code(), Some(4));
    let report = String::from_utf8(result.stderr).unwrap();
    assert!(
        report
            .lines()
            .any(|line| line.contains("in checkpoint 3") && line.contains(r#""/dir/line\n\xFF""#)),
        "{report}"
    );
    assert!(report.lines().any(|line| line.contains("in checkpoint 4") &&
        line.contains(r#""/moved/line\n\xFF""#)), "{report}");
}

#[test]
fn in_place_repair_preserves_independently_valid_conflicting_checkpoints() {
    use compressfs::{
        extent_tree::{self, PAGE_SIZE},
        indexed_checkpoint::IndexedCheckpoint,
        paged_checkpoint::{Checkpoint, DATA_START},
    };

    let scratch = Scratch::create();
    fs::create_dir(scratch.0.join("tree")).unwrap();
    fs::write(scratch.0.join("tree/sample"), b"shared").unwrap();
    let capacity = 65536;
    let block = PAGE_SIZE as u64;
    for (version, source, key) in [
        ("--paged", "tree/sample", (1, 0)),
        ("--indexed", "tree", (2, 0)),
    ] {
        let image = &version[2..];
        let path = scratch.0.join(image);
        assert!(scratch.run_version(version, &[
            "format", image, "65536", "1bfb0449885b9ae2ce530fa87a304326", source,
        ]).status.success());
        let file = OpenOptions::new().read(true).write(true).open(&path).unwrap();
        let mut older = [0; PAGE_SIZE];
        file.read_exact_at(&mut older, 0).unwrap();
        let root = if version == "--paged" {
            Checkpoint::decode(&older, 0, capacity).unwrap().extent_root
        } else {
            IndexedCheckpoint::decode(&older, 0, capacity).unwrap().extent_root
        };
        let mut extent = extent_tree::lookup(root, DATA_START, capacity, 0, key,
            |offset, page| file.read_exact_at(page, offset),
        ).unwrap().unwrap();
        // The newer root describes the same valid bytes as a different
        // allocation. Only the combined ownership check can reject it.
        extent.generation = 1;
        let newer_root = extent_tree::build(
            capacity - block, capacity, DATA_START, capacity, 1, [Ok((key, extent))],
            |offset, page| file.write_all_at(page, offset),
        ).unwrap();
        let mut newer = [0; PAGE_SIZE];
        if version == "--paged" {
            newer = Checkpoint {
                sequence: 1,
                extent_root: newer_root,
                extent_pages: None,
                ..Checkpoint::decode(&older, 0, capacity).unwrap()
            }.encode().unwrap();
        } else {
            IndexedCheckpoint {
                sequence: 1,
                extent_root: newer_root,
                ..IndexedCheckpoint::decode(&older, 0, capacity).unwrap()
            }.encode(&mut newer).unwrap();
        }

        assert_eq!(scratch.fsck(&["-n", image]).status.code(), Some(0));
        file.write_all_at(&[0; PAGE_SIZE], 0).unwrap();
        file.write_all_at(&newer, block).unwrap();
        let alone = scratch.fsck(&["-n", image]);
        assert_eq!(alone.status.code(), Some(4), "{version}: {alone:?}");
        assert!(String::from_utf8_lossy(&alone.stderr).contains("alternate checkpoint invalid"));
        file.write_all_at(&older, 0).unwrap();
        let before = fs::read(&path).unwrap();
        let refused = scratch.fsck(&["--repair-in-place", image]);
        assert_eq!(refused.status.code(), Some(4), "{version}: {refused:?}");
        assert!(String::from_utf8_lossy(&refused.stderr).contains("verify separately but conflict"));
        assert_eq!(fs::read(&path).unwrap(), before);
        let copy = format!("{image}-copy");
        assert_eq!(scratch.fsck(&["--repair-copy", &copy, image]).status.code(), Some(1));
        assert_eq!(scratch.fsck(&["-n", &copy]).status.code(), Some(0));
        assert_eq!(fs::read(&path).unwrap(), before);
    }
}

#[test]
fn fsck_checks_paged_checkpoints_and_payloads() {
    use compressfs::{
        extent_tree::{self, Extent, PAGE_SIZE},
        paged_checkpoint::{Checkpoint, DATA_START},
    };

    let scratch = Scratch::create();
    let path = scratch.0.join("paged");
    let file = fs::File::create(path).unwrap();
    let capacity = 4 * PAGE_SIZE as u64;
    file.set_len(capacity).unwrap();
    let payload_offset = 3 * PAGE_SIZE as u64;
    file.write_all_at(b"x", payload_offset).unwrap();
    let root = extent_tree::build(
        DATA_START,
        payload_offset,
        DATA_START,
        capacity,
        0,
        [Ok((
            (1, 0),
            Extent {
                offset: payload_offset,
                generation: 0,
                stored: 1,
                logical: 1,
                visible: 1,
                codec: 0,
                crc: 0x8cdc1683,
            },
        ))],
        |offset, page| file.write_all_at(page, offset),
    )
    .unwrap();
    let mut checkpoint = Checkpoint {
        uuid: [1; 16],
        sequence: 0,
        capacity,
        extent_root: root,
        inode: Some(compressfs::paged_checkpoint::Inode::new(b"sample", 1).unwrap()),
        extent_pages: None,
    };
    for slot in 0..2 {
        checkpoint.sequence = slot;
        file.write_all_at(&checkpoint.encode().unwrap(), slot * PAGE_SIZE as u64)
            .unwrap();
    }
    let checked = scratch.fsck(&["-n", "paged"]);
    assert_eq!(checked.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&checked.stdout).contains("1 unique payload(s)"));
    assert_eq!(
        scratch
            .fsck(&["--repair-copy", "healthy-copy", "paged"])
            .status
            .code(),
        Some(16)
    );
    let broken_newest = Checkpoint {
        extent_root: payload_offset,
        ..checkpoint
    };
    file.write_all_at(&broken_newest.encode().unwrap(), PAGE_SIZE as u64)
        .unwrap();
    let bytes_before = fs::read(scratch.0.join("paged")).unwrap();
    let fallback = scratch.fsck(&["-n", "paged"]);
    assert_eq!(fallback.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&fallback.stderr)
        .contains("paged sequence 0 verified independently"));
    let recovered = scratch.fsck(&["--repair-copy", "recovered", "paged"]);
    assert_eq!(recovered.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&recovered.stdout).contains("from sequence 0"));
    assert_eq!(scratch.fsck(&["-n", "recovered"]).status.code(), Some(0));
    assert_eq!(fs::read(scratch.0.join("paged")).unwrap(), bytes_before);
    let repaired = scratch.fsck(&["--repair-in-place", "paged"]);
    assert_eq!(repaired.status.code(), Some(1), "{repaired:?}");
    let after = fs::read(scratch.0.join("paged")).unwrap();
    assert_eq!(&after[..PAGE_SIZE], &bytes_before[..PAGE_SIZE]);
    assert_eq!(&after[2 * PAGE_SIZE..], &bytes_before[2 * PAGE_SIZE..]);
    assert_eq!(scratch.fsck(&["-n", "paged"]).status.code(), Some(0));

    let oversized = Checkpoint {
        capacity: capacity + PAGE_SIZE as u64,
        ..checkpoint
    };
    file.write_all_at(&oversized.encode().unwrap(), PAGE_SIZE as u64).unwrap();
    let truncated = fs::read(scratch.0.join("paged")).unwrap();
    let refused = scratch.fsck(&["--repair-in-place", "paged"]);
    assert_eq!(refused.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("restore its size"));
    assert_eq!(fs::read(scratch.0.join("paged")).unwrap(), truncated);

    file.write_all_at(&checkpoint.encode().unwrap(), PAGE_SIZE as u64)
        .unwrap();
    assert_eq!(
        scratch.fsck(&["--repair-in-place", "paged"]).status.code(),
        Some(16)
    );
    let broken_older = Checkpoint {
        sequence: 0,
        ..broken_newest
    };
    file.write_all_at(&broken_older.encode().unwrap(), 0)
        .unwrap();
    let newest_survives = scratch.fsck(&["-n", "paged"]);
    assert_eq!(newest_survives.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&newest_survives.stderr)
        .contains("paged sequence 1 verified independently"));
    file.write_all_at(b"!", 0).unwrap();
    let degraded = scratch.fsck(&["-n", "paged"]);
    assert_eq!(degraded.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&degraded.stderr).contains("alternate checkpoint invalid"));
    let before = fs::read(scratch.0.join("paged")).unwrap();
    assert_eq!(scratch.fsck(&["--repair-in-place", "paged"]).status.code(), Some(1));
    let after = fs::read(scratch.0.join("paged")).unwrap();
    assert_eq!(&after[PAGE_SIZE..], &before[PAGE_SIZE..]);
    assert_eq!(scratch.fsck(&["-n", "paged"]).status.code(), Some(0));
    file.write_all_at(b"y", payload_offset).unwrap();
    let damaged = scratch.fsck(&["-n", "paged"]);
    assert_eq!(damaged.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&damaged.stderr).contains("paged payload checksum mismatch"));
    assert_eq!(
        scratch
            .fsck(&["--repair-copy", "unrecoverable", "paged"])
            .status
            .code(),
        Some(4)
    );
    assert!(!scratch.0.join("unrecoverable").exists());
    let before = fs::read(scratch.0.join("paged")).unwrap();
    assert_eq!(scratch.fsck(&["--repair-in-place", "paged"]).status.code(), Some(4));
    assert_eq!(fs::read(scratch.0.join("paged")).unwrap(), before);
    let salvaged = scratch.fsck(&["--salvage-copy", "all-holes", "paged"]);
    assert_eq!(salvaged.status.code(), Some(1), "{salvaged:?}");
    assert!(String::from_utf8_lossy(&salvaged.stderr).contains("omitted paged chunk 0"));
    assert_eq!(scratch.fsck(&["-n", "all-holes"]).status.code(), Some(0));
    let data = scratch.run_version("--paged", &["read", "all-holes", "sample", "0", "1"]);
    assert!(data.status.success(), "{data:?}");
    assert_eq!(data.stdout, [0]);
    assert_eq!(fs::read(scratch.0.join("paged")).unwrap(), before);
    assert_eq!(
        scratch.fsck(&["--salvage-copy", "unneeded-salvage", "all-holes"]).status.code(),
        Some(16)
    );
    assert!(!scratch.0.join("unneeded-salvage").exists());
}

#[test]
fn paged_formatter_produces_deterministic_images_checked_by_fsck() {
    let scratch = Scratch::create();
    fs::write(scratch.0.join("input"), vec![b'a'; 84 * 131072 + 7]).unwrap();
    let format = |name, capacity, source: Option<&str>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mkcompressfs"));
        command.current_dir(&scratch.0).args([
            "--paged",
            "format",
            name,
            capacity,
            "1bfb0449885b9ae2ce530fa87a304326",
        ]);
        command.args(source).output().unwrap()
    };
    for image in ["first", "second"] {
        let result = format(image, "524288", Some("input"));
        assert!(result.status.success(), "{:?}", result.stderr);
    }
    assert_eq!(
        fs::read(scratch.0.join("first")).unwrap(),
        fs::read(scratch.0.join("second")).unwrap()
    );
    let image = fs::read(scratch.0.join("first")).unwrap();
    let checkpoint = compressfs::paged_checkpoint::Checkpoint::decode(
        image[..4096].try_into().unwrap(),
        0,
        image.len() as u64,
    )
    .unwrap();
    let inode = checkpoint.inode.unwrap();
    assert_eq!(inode.name(), b"input");
    assert_eq!(inode.size, 84 * 131072 + 7);
    assert_eq!(inode.allocated_bytes, Some(85 * 4096));
    assert_eq!(checkpoint.extent_pages, Some(3));
    let mut wrong_pages = image.clone();
    let wrong_checkpoint = compressfs::paged_checkpoint::Checkpoint {
        extent_pages: Some(2),
        ..checkpoint
    };
    wrong_pages[..4096].copy_from_slice(&wrong_checkpoint.encode().unwrap());
    fs::write(scratch.0.join("wrong-pages"), wrong_pages).unwrap();
    let rejected = scratch.fsck(&["-n", "wrong-pages"]);
    assert_eq!(rejected.status.code(), Some(4));
    assert!(
        String::from_utf8_lossy(&rejected.stderr).contains("metadata page total does not match")
    );
    let mut wrong_allocation = image.clone();
    let mut wrong_inode = inode;
    wrong_inode.allocated_bytes = Some(84 * 4096);
    let wrong_checkpoint = compressfs::paged_checkpoint::Checkpoint {
        inode: Some(wrong_inode),
        ..checkpoint
    };
    wrong_allocation[..4096].copy_from_slice(&wrong_checkpoint.encode().unwrap());
    fs::write(scratch.0.join("wrong-allocation"), wrong_allocation).unwrap();
    let rejected = scratch.fsck(&["-n", "wrong-allocation"]);
    assert_eq!(rejected.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("allocation total does not match"));
    let mut short = image;
    let invalid_checkpoint = compressfs::paged_checkpoint::Checkpoint {
        inode: Some(compressfs::paged_checkpoint::Inode::new(b"input", 1).unwrap()),
        extent_pages: None,
        ..checkpoint
    };
    short[..4096].copy_from_slice(&invalid_checkpoint.encode().unwrap());
    fs::write(scratch.0.join("short-inode"), short).unwrap();
    let rejected = scratch.fsck(&["-n", "short-inode"]);
    assert_eq!(rejected.status.code(), Some(4));
    assert!(
        String::from_utf8_lossy(&rejected.stderr).contains("paged extent lies outside its inode")
    );
    let checked = scratch.fsck(&["-n", "first"]);
    assert_eq!(checked.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&checked.stdout).contains("3 extent node(s), 85 unique payload(s)")
    );
    assert!(format("empty", "12288", None).status.success());
    let inspect = Command::new(env!("CARGO_BIN_EXE_mkcompressfs"))
        .current_dir(&scratch.0)
        .args(["--paged", "inspect", "first"])
        .output()
        .unwrap();
    assert!(inspect.status.success());
    let report = String::from_utf8(inspect.stdout).unwrap();
    assert!(report.contains("volume_uuid=1bfb0449885b9ae2ce530fa87a304326\n"));
    assert!(report.contains("extent_metadata_bytes=12288\n"));
    assert!(report.contains("retained_payload_bytes=348160\n"));
    assert!(report.contains("free_data_bytes=155648\n"));
    assert!(report.contains("logical_bytes=11010055\nmapped_bytes=11010055\n"));
    assert!(report.contains("allocated_bytes=348160\nraw_extents=1\nzstd_extents=84\n"));
    assert!(report.contains("retained_only_bytes=0\n"));
    assert!(report.contains("free_data_ranges=1\nlargest_free_data_range_bytes=155648\n"));
    assert_eq!(scratch.fsck(&["-n", "empty"]).status.code(), Some(0));
    let read_chunk = |index| {
        Command::new(env!("CARGO_BIN_EXE_mkcompressfs"))
            .current_dir(&scratch.0)
            .args(["--paged", "read-chunk", "first", "1", index])
            .output()
            .unwrap()
    };
    let compressed = read_chunk("83");
    assert!(compressed.status.success());
    assert_eq!(compressed.stdout, vec![b'a'; 131072]);
    let raw_tail = read_chunk("84");
    assert!(raw_tail.status.success());
    assert_eq!(raw_tail.stdout, b"aaaaaaa");
    assert!(!read_chunk("85").status.success());
    let read_range = |image: &str, offset: u64, length: u64| {
        Command::new(env!("CARGO_BIN_EXE_mkcompressfs"))
            .current_dir(&scratch.0)
            .args([
                "--paged",
                "read",
                image,
                "input",
                &offset.to_string(),
                &length.to_string(),
            ])
            .output()
            .unwrap()
    };
    let crossing = read_range("first", 84 * 131072 - 3, 100);
    assert!(crossing.status.success());
    assert_eq!(crossing.stdout, b"aaaaaaaaaa");
    let eof = read_range("first", inode.size, 100);
    assert!(eof.status.success() && eof.stdout.is_empty());

    let mut sparse = fs::read(scratch.0.join("first")).unwrap();
    let extended = compressfs::paged_checkpoint::Checkpoint {
        inode: Some(compressfs::paged_checkpoint::Inode::new(b"input", 86 * 131072).unwrap()),
        extent_pages: None,
        ..checkpoint
    };
    sparse[..4096].copy_from_slice(&extended.encode().unwrap());
    fs::write(scratch.0.join("sparse"), sparse).unwrap();
    let tail_and_hole = read_range("sparse", inode.size - 2, 6);
    assert!(tail_and_hole.status.success());
    assert_eq!(tail_and_hole.stdout, b"aa\0\0\0\0");
    let hole = read_range("sparse", 85 * 131072, 16);
    assert!(hole.status.success());
    assert_eq!(hole.stdout, [0; 16]);
    assert!(!format("full", "32768", Some("input")).status.success());
    assert!(!scratch.0.join("full").exists());
}

#[test]
fn paged_formatter_preserves_large_sparse_source_holes() {
    let scratch = Scratch::create();
    let source = fs::File::create(scratch.0.join("sparse-input")).unwrap();
    let far = 20 * 1024 * 1024 * 1024u64;
    source.write_all_at(b"A", 0).unwrap();
    source.write_all_at(b"tail", far).unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_mkcompressfs"))
            .current_dir(&scratch.0)
            .arg("--paged")
            .args(args)
            .output()
            .unwrap()
    };
    let formatted = run(&[
        "format",
        "tiny",
        "20480",
        "1bfb0449885b9ae2ce530fa87a304326",
        "sparse-input",
    ]);
    assert!(formatted.status.success(), "{:?}", formatted.stderr);
    assert_eq!(fs::metadata(scratch.0.join("tiny")).unwrap().len(), 20480);
    let checked = scratch.fsck(&["-n", "tiny"]);
    assert_eq!(checked.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&checked.stdout).contains("2 unique payload(s)"));
    let tail = run(&["read", "tiny", "sparse-input", &(far - 2).to_string(), "20"]);
    assert!(tail.status.success());
    assert_eq!(tail.stdout, b"\0\0tail");
    let saved = run(&[
        "read", "tiny", "sparse-input", "0", &u64::MAX.to_string(), "--output", "recovered",
    ]);
    assert!(saved.status.success() && saved.stdout.is_empty(), "{:?}", saved.stderr);
    let recovered = fs::File::open(scratch.0.join("recovered")).unwrap();
    assert_eq!(recovered.metadata().unwrap().len(), far + 4);
    assert!(recovered.metadata().unwrap().blocks() * 512 < 1024 * 1024);
    let mut bytes = [0; 6];
    recovered.read_exact_at(&mut bytes, far - 2).unwrap();
    assert_eq!(&bytes, b"\0\0tail");

    let hole = run(&[
        "read", "tiny", "sparse-input", "131072", "131072", "--output", "hole",
    ]);
    assert!(hole.status.success(), "{:?}", hole.stderr);
    let hole = fs::metadata(scratch.0.join("hole")).unwrap();
    assert_eq!(hole.len(), 131072);
    assert_eq!(hole.blocks(), 0);
}

#[test]
fn paged_recovery_selects_one_checkpoint_before_writing_a_range() {
    let scratch = Scratch::create();
    let run = |args: &[&str]| scratch.run_version("--paged", args);
    const CHUNK: usize = 131072;
    fs::write(scratch.0.join("input"), vec![b'A'; 84 * CHUNK]).unwrap();
    fs::write(scratch.0.join("replace"), vec![b'B'; CHUNK]).unwrap();
    let formatted = run(&["format", "image", "524288", "1bfb0449885b9ae2ce530fa87a304326", "input"]);
    assert!(formatted.status.success(), "{:?}", formatted.stderr);
    let written = run(&["overwrite-chunk", "image", "input", "83", "replace"]);
    assert!(written.status.success(), "{:?}", written.stderr);
    let boundary = (83 * CHUNK - 1).to_string();
    let current = run(&["read", "image", "input", &boundary, "2"]);
    assert!(current.status.success());
    assert_eq!(current.stdout, b"AB");

    let image = OpenOptions::new().read(true).write(true).open(scratch.0.join("image")).unwrap();
    let mut page = [0; 4096];
    image.read_exact_at(&mut page, 4096).unwrap();
    let checkpoint = compressfs::paged_checkpoint::Checkpoint::decode(&page, 1, 524288).unwrap();
    let extent = compressfs::extent_tree::lookup(
        checkpoint.extent_root, 8192, checkpoint.capacity, checkpoint.sequence, (1, 83),
        |offset, page| image.read_exact_at(page, offset),
    ).unwrap().unwrap();
    let mut byte = [0];
    image.read_exact_at(&mut byte, extent.offset).unwrap();
    image.write_all_at(&[byte[0] ^ 1], extent.offset).unwrap();
    let recovered = run(&["read-chunk", "image", "1", "83"]);
    assert!(recovered.status.success(), "{:?}", recovered.stderr);
    assert!(String::from_utf8_lossy(&recovered.stderr).contains("surviving checkpoint 0"));
    assert_eq!(recovered.stdout, vec![b'A'; CHUNK]);
    let range = run(&["read", "image", "input", &boundary, "2", "--output", "damaged"]);
    assert!(!range.status.success());
    assert!(!scratch.0.join("damaged").exists());
    image.write_all_at(&byte, extent.offset).unwrap();

    image.read_exact_at(&mut page, checkpoint.extent_root).unwrap();
    assert_eq!(page[16], 1);
    let child = u64::from_le_bytes(page[104..112].try_into().unwrap());
    image.write_all_at(b"!", child).unwrap();

    let unaffected = run(&["read", "image", "input", "0", "2"]);
    assert!(unaffected.status.success() && unaffected.stderr.is_empty());
    assert_eq!(unaffected.stdout, b"AA");
    let recovered = run(&["read", "image", "input", &boundary, "2", "--output", "recovered"]);
    assert!(recovered.status.success(), "{:?}", recovered.stderr);
    assert!(String::from_utf8_lossy(&recovered.stderr).contains("surviving checkpoint 0"));
    assert_eq!(fs::read(scratch.0.join("recovered")).unwrap(), b"AA");
    let chunk = run(&["read-chunk", "image", "1", "83"]);
    assert!(chunk.status.success(), "{:?}", chunk.stderr);
    assert_eq!(chunk.stdout, vec![b'A'; CHUNK]);
}

#[test]
fn paged_overwrites_rotate_checkpoints_and_reuse_retired_blocks() {
    let scratch = Scratch::create();
    fs::write(scratch.0.join("input"), b"old").unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_mkcompressfs"))
            .current_dir(&scratch.0)
            .arg("--paged")
            .args(args)
            .output()
            .unwrap()
    };
    let id = "1bfb0449885b9ae2ce530fa87a304326";
    assert!(run(&["format", "image", "32768", id, "input"])
        .status
        .success());
    assert!(run(&["format", "full", "16384", id, "input"])
        .status
        .success());
    let full_before = fs::read(scratch.0.join("full")).unwrap();
    let missing = run(&["read", "image", "input", "0", "10", "--previous", "--output", "missing"]);
    assert!(!missing.status.success());
    assert!(!scratch.0.join("missing").exists());
    for data in [b"one", b"two", b"new"] {
        fs::write(scratch.0.join("replace"), data).unwrap();
        let result = run(&["overwrite-chunk", "image", "input", "0", "replace"]);
        assert!(result.status.success(), "{:?}", result.stderr);
        let read = run(&["read", "image", "input", "0", "10"]);
        assert!(read.status.success());
        assert_eq!(read.stdout, data);
        assert_eq!(scratch.fsck(&["-n", "image"]).status.code(), Some(0));
    }
    let previous = run(&["read-chunk", "image", "1", "0", "--previous"]);
    assert!(previous.status.success());
    assert_eq!(previous.stdout, b"two");
    let previous = run(&["read", "image", "input", "1", "10", "--output", "older", "--previous"]);
    assert!(previous.status.success() && previous.stdout.is_empty(), "{:?}", previous.stderr);
    assert_eq!(fs::read(scratch.0.join("older")).unwrap(), b"wo");
    let report = run(&["inspect", "image"]);
    assert!(report.status.success());
    let totals = String::from_utf8(report.stdout).unwrap();
    assert!(totals.contains("mapped_bytes=3\nstored_bytes=3\nallocated_bytes=4096\n"));
    assert!(totals.contains("retained_payload_bytes=8192\n"));
    assert!(totals.contains("retained_only_bytes=4096\nfree_data_bytes=8192\n"));
    assert!(!run(&["overwrite-chunk", "full", "input", "0", "replace"])
        .status
        .success());
    assert_eq!(fs::read(scratch.0.join("full")).unwrap(), full_before);

    fs::copy(scratch.0.join("full"), scratch.0.join("enlarged")).unwrap();
    let enlarged = OpenOptions::new()
        .write(true)
        .open(scratch.0.join("enlarged"))
        .unwrap();
    enlarged.set_len(32769).unwrap();
    let totals = String::from_utf8(run(&["inspect", "enlarged"]).stdout).unwrap();
    assert!(totals.contains("backing_device_bytes=32769\ngrowable_bytes=0\n"));
    let unaligned = fs::read(scratch.0.join("enlarged")).unwrap();
    assert!(!run(&["grow", "enlarged"]).status.success());
    assert_eq!(fs::read(scratch.0.join("enlarged")).unwrap(), unaligned);
    enlarged.set_len(32768).unwrap();
    let totals = String::from_utf8(run(&["inspect", "enlarged"]).stdout).unwrap();
    assert!(totals.contains("backing_device_bytes=32768\ngrowable_bytes=16384\n"));
    assert!(run(&["grow", "enlarged"]).status.success());
    assert_eq!(scratch.fsck(&["-n", "enlarged"]).status.code(), Some(0));
    let committed = fs::read(scratch.0.join("enlarged")).unwrap();
    assert_eq!(&committed[..4096], &full_before[..4096]);
    assert!(run(&["grow", "enlarged"]).status.success());
    assert_eq!(fs::read(scratch.0.join("enlarged")).unwrap(), committed);
    let mut degraded = committed.clone();
    degraded[0] ^= 1;
    degraded.resize(36864, 0);
    fs::write(scratch.0.join("degraded-growth"), &degraded).unwrap();
    let report = run(&["inspect", "degraded-growth"]);
    assert!(report.status.success(), "{:?}", report.stderr);
    let totals = String::from_utf8(report.stdout).unwrap();
    assert!(totals.contains("checkpoint_degraded=1\n"));
    assert!(totals.contains("backing_device_bytes=36864\ngrowable_bytes=0\n"));
    assert!(!run(&["grow", "degraded-growth"]).status.success());
    assert_eq!(
        fs::read(scratch.0.join("degraded-growth")).unwrap(),
        degraded
    );
    assert!(
        run(&["overwrite-chunk", "enlarged", "input", "0", "replace"])
            .status
            .success()
    );
    assert_eq!(run(&["read", "enlarged", "input", "0", "3"]).stdout, b"new");

    let original = fs::read(scratch.0.join("image")).unwrap();
    assert!(run(&["grow-copy", "image", "grown", "65536"])
        .status
        .success());
    let grown = run(&["inspect", "grown"]);
    assert!(grown.status.success());
    let totals = String::from_utf8(grown.stdout).unwrap();
    assert!(totals.contains("sequence=3\ncheckpoint_roots=2\ncheckpoint_degraded=0\n"));
    assert!(totals.contains("filesystem_bytes=65536\n"));
    assert!(totals.contains("free_data_bytes=40960\n"));
    assert_eq!(scratch.fsck(&["-n", "grown"]).status.code(), Some(0));
    assert_eq!(run(&["read", "grown", "input", "0", "3"]).stdout, b"new");
    let grown = OpenOptions::new()
        .write(true)
        .open(scratch.0.join("grown"))
        .unwrap();
    grown.write_all_at(b"!", 4096).unwrap();
    assert_eq!(run(&["read", "grown", "input", "0", "3"]).stdout, b"two");
    assert_eq!(fs::read(scratch.0.join("image")).unwrap(), original);
    assert!(!run(&["grow-copy", "image", "too-small", "24576"])
        .status
        .success());
    assert!(!scratch.0.join("too-small").exists());
    assert!(run(&["grow-copy", "full", "grown-full", "32768"])
        .status
        .success());
    assert!(
        run(&["overwrite-chunk", "grown-full", "input", "0", "replace"])
            .status
            .success()
    );
    assert_eq!(
        run(&["read", "grown-full", "input", "0", "3"]).stdout,
        b"new"
    );

    let image = OpenOptions::new()
        .write(true)
        .open(scratch.0.join("image"))
        .unwrap();
    image.write_all_at(b"!", 4096).unwrap();
    let read = run(&["read", "image", "input", "0", "10"]);
    assert!(read.status.success());
    assert_eq!(read.stdout, b"two");
    assert!(!run(&["overwrite-chunk", "image", "input", "0", "replace"])
        .status
        .success());

    fs::write(scratch.0.join("input"), vec![b'A'; 131072]).unwrap();
    fs::write(scratch.0.join("replace"), vec![b'B'; 131072]).unwrap();
    assert!(run(&["format", "tight", "24576", id, "input"])
        .status
        .success());
    let result = run(&["overwrite-chunk", "tight", "input", "0", "replace"]);
    assert!(result.status.success(), "{:?}", result.stderr);
    let read = run(&["read", "tight", "input", "0", "131072"]);
    assert!(read.status.success());
    assert_eq!(read.stdout, vec![b'B'; 131072]);
    assert_eq!(scratch.fsck(&["-n", "tight"]).status.code(), Some(0));
    fs::write(scratch.0.join("replace"), vec![b'C'; 131072]).unwrap();
    assert!(!run(&["overwrite-chunk", "tight", "input", "0", "replace"])
        .status
        .success());
    let reclaimed = run(&["reclaim", "tight"]);
    assert!(reclaimed.status.success());
    assert_eq!(
        reclaimed.stdout,
        b"Reclaimed 8192 bytes from the older paged checkpoint\n"
    );
    let retired = fs::read(scratch.0.join("tight")).unwrap();
    let noop = run(&["reclaim", "tight"]);
    assert!(noop.status.success());
    assert_eq!(
        noop.stdout,
        b"Reclaimed 0 bytes from the older paged checkpoint\n"
    );
    assert_eq!(fs::read(scratch.0.join("tight")).unwrap(), retired);
    assert!(run(&["overwrite-chunk", "tight", "input", "0", "replace"])
        .status
        .success());
    assert_eq!(
        run(&["read", "tight", "input", "0", "131072"]).stdout,
        vec![b'C'; 131072]
    );
    assert_eq!(scratch.fsck(&["-n", "tight"]).status.code(), Some(0));
}

#[test]
fn paged_recompression_releases_blocks_and_preserves_visible_bytes() {
    use compressfs::{
        extent_tree::{self, Extent, PAGE_SIZE},
        paged_checkpoint::{Checkpoint, Inode, DATA_START},
    };
    const CHUNK: usize = 131072;
    const VISIBLE: usize = CHUNK - 14;
    let scratch = Scratch::create();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_mkcompressfs"))
            .current_dir(&scratch.0)
            .arg("--paged")
            .args(args)
            .output()
            .unwrap()
    };
    let path = scratch.0.join("raw");
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    let capacity = 256 * 1024;
    let payload_offset = 3 * PAGE_SIZE as u64;
    let mut payload = vec![0; CHUNK];
    payload[VISIBLE..].fill(0xab);
    let crc = 0xe27c7075;
    file.set_len(capacity).unwrap();
    file.write_all_at(&payload, payload_offset).unwrap();
    let extent_root = extent_tree::build(
        DATA_START,
        payload_offset,
        DATA_START,
        capacity,
        0,
        [Ok((
            (1, 0),
            Extent {
                offset: payload_offset,
                generation: 0,
                stored: CHUNK as u32,
                logical: CHUNK as u32,
                visible: VISIBLE as u32,
                codec: 0,
                crc,
            },
        ))],
        |offset, page| file.write_all_at(page, offset),
    )
    .unwrap();
    let checkpoint = Checkpoint {
        uuid: [1; 16],
        capacity,
        sequence: 0,
        extent_root,
        inode: Some(Inode::new(b"sample", CHUNK as u64 + 5).unwrap()),
        extent_pages: None,
    };
    file.write_all_at(&checkpoint.encode().unwrap(), 0).unwrap();
    assert_eq!(scratch.fsck(&["-n", "raw"]).status.code(), Some(0));

    let result = run(&["recompress", "raw", "sample", "0", "19"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let report = run(&["inspect", "raw"]);
    assert!(report.status.success());
    let report = String::from_utf8(report.stdout).unwrap();
    assert!(report.contains("sequence=1\ncheckpoint_roots=2\n"));
    assert!(report.contains("mapped_bytes=131058\n"));
    assert!(report.contains("allocated_bytes=4096\nraw_extents=0\nzstd_extents=1\n"));
    assert!(report.contains("retained_only_bytes=131072\n"));
    assert!(report.contains("metadata_allocated_bytes=4096\n"));
    assert!(report.contains("retained_metadata_bytes=4096\n"));
    assert!(report.contains("checkpoint_slot_bytes=8192\n"));
    let read = run(&["read", "raw", "sample", "0", "131077"]);
    assert!(read.status.success());
    assert_eq!(read.stdout, vec![0; CHUNK + 5]);
    assert_eq!(scratch.fsck(&["-n", "raw"]).status.code(), Some(0));

    let before = fs::read(&path).unwrap();
    let repeated = run(&["recompress", "raw", "sample", "0", "19"]);
    assert!(repeated.status.success(), "{:?}", repeated.stderr);
    assert!(
        String::from_utf8_lossy(&repeated.stdout).contains("already occupies one allocation block")
    );
    assert!(!run(&["recompress", "raw", "sample", "0", "20"])
        .status
        .success());
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn paged_trim_image_releases_backing_blocks_without_changing_retained_data() {
    const FREE_START: usize = 6 * 4096;
    const CAPACITY: usize = 8 * 4096;
    let scratch = Scratch::create();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_mkcompressfs"))
            .current_dir(&scratch.0)
            .arg("--paged")
            .args(args)
            .output()
            .unwrap()
    };
    fs::write(scratch.0.join("input"), b"old").unwrap();
    fs::write(scratch.0.join("replace"), b"new").unwrap();
    let id = "1bfb0449885b9ae2ce530fa87a304326";
    assert!(run(&["format", "image", "32768", id, "input"])
        .status
        .success());
    assert!(run(&["overwrite-chunk", "image", "input", "0", "replace"])
        .status
        .success());
    let path = scratch.0.join("image");
    let file = OpenOptions::new().write(true).open(&path).unwrap();
    file.write_all_at(&[0xab; CAPACITY - FREE_START], FREE_START as u64)
        .unwrap();
    file.sync_all().unwrap();
    let before = fs::read(&path).unwrap();
    let allocated = file.metadata().unwrap().blocks();

    assert!(!run(&["trim-device", "image"]).status.success());
    assert!(!run(&["trim-device", "image", "--force"]).status.success());
    let trim = run(&["trim-image", "image"]);
    assert!(
        trim.status.success(),
        "{}",
        String::from_utf8_lossy(&trim.stderr)
    );
    assert_eq!(trim.stdout, b"Trimmed 8192 free paged image bytes\n");
    let after = fs::read(&path).unwrap();
    assert_eq!(after.len(), CAPACITY);
    assert_eq!(after[..FREE_START], before[..FREE_START]);
    assert_eq!(after[FREE_START..], [0; CAPACITY - FREE_START]);
    assert!(file.metadata().unwrap().blocks() <= allocated);
    assert_eq!(scratch.fsck(&["-n", "image"]).status.code(), Some(0));

    assert!(!run(&["remove", "image", "wrong-name"]).status.success());
    assert_eq!(fs::read(&path).unwrap(), after);
    assert!(run(&["remove", "image", "input"]).status.success());
    assert!(!run(&["read", "image", "input", "0", "3"]).status.success());
    assert_eq!(scratch.fsck(&["-n", "image"]).status.code(), Some(0));
    let mut fallback = fs::read(&path).unwrap();
    fallback[0] ^= 1;
    fs::write(scratch.0.join("removal-fallback"), fallback).unwrap();
    assert_eq!(
        run(&["read", "removal-fallback", "input", "0", "3"]).stdout,
        b"new"
    );
    let reclaim = run(&["reclaim", "image"]);
    assert!(reclaim.status.success());
    assert_eq!(
        reclaim.stdout,
        b"Reclaimed 8192 bytes from the older paged checkpoint\n"
    );
    assert_eq!(scratch.fsck(&["-n", "image"]).status.code(), Some(0));

    let mut degraded = before;
    degraded[4096] ^= 1;
    let degraded_path = scratch.0.join("degraded");
    fs::write(&degraded_path, &degraded).unwrap();
    assert!(!run(&["trim-image", "degraded"]).status.success());
    assert_eq!(fs::read(degraded_path).unwrap(), degraded);
}

#[test]
fn paged_overwrite_allocates_in_separate_free_ranges() {
    use compressfs::{
        extent_tree::{self, Extent, PAGE_SIZE},
        paged_checkpoint::{Checkpoint, Inode, DATA_START},
    };

    let scratch = Scratch::create();
    let file = fs::File::create(scratch.0.join("fragmented")).unwrap();
    let capacity = 24576;
    file.set_len(capacity).unwrap();
    let payload = 16384;
    file.write_all_at(b"x", payload).unwrap();
    let root = extent_tree::build(
        DATA_START,
        12288,
        DATA_START,
        capacity,
        0,
        [Ok((
            (1, 0),
            Extent {
                offset: payload,
                generation: 0,
                stored: 1,
                logical: 1,
                visible: 1,
                codec: 0,
                crc: 0x8cdc1683,
            },
        ))],
        |offset, page| file.write_all_at(page, offset),
    )
    .unwrap();
    let checkpoint = Checkpoint {
        uuid: [1; 16],
        sequence: 0,
        capacity,
        extent_root: root,
        inode: Some(Inode::new(b"sample", 1).unwrap()),
        extent_pages: None,
    };
    file.write_all_at(&checkpoint.encode().unwrap(), 0).unwrap();
    fs::write(scratch.0.join("new"), b"y").unwrap();
    let updated = Command::new(env!("CARGO_BIN_EXE_mkcompressfs"))
        .current_dir(&scratch.0)
        .args([
            "--paged",
            "overwrite-chunk",
            "fragmented",
            "sample",
            "0",
            "new",
        ])
        .output()
        .unwrap();
    assert!(updated.status.success(), "{:?}", updated.stderr);
    assert_eq!(scratch.fsck(&["-n", "fragmented"]).status.code(), Some(0));
    let image = fs::read(scratch.0.join("fragmented")).unwrap();
    let next = Checkpoint::decode(
        image[PAGE_SIZE..2 * PAGE_SIZE].try_into().unwrap(),
        1,
        capacity,
    )
    .unwrap();
    assert_eq!(next.extent_root, 20480);
    assert_eq!(image[12288], b'y');
    assert_eq!(image[payload as usize], b'x');
}

#[test]
fn fsck_checks_indexed_namespace_and_extents_together() {
    use compressfs::{
        directory_page::{DirectoryLeaf, DirectoryRecord},
        extent_tree::{self, Extent, PAGE_SIZE},
        indexed_checkpoint::IndexedCheckpoint,
        inode_page::{InodeLeaf, InodeRecord},
    };
    let scratch = Scratch::create();
    let image = fs::File::create(scratch.0.join("indexed")).unwrap();
    let (inode_root, directory_root, extent_root, payload, capacity) =
        (8192, 12288, 16384, 20480, 65536);
    image.set_len(capacity).unwrap();
    let mut page = [0; PAGE_SIZE];
    let checkpoint = IndexedCheckpoint {
        format: compressfs::indexed_checkpoint::IndexedFormat::Classic,
        uuid: [1; 16],
        capacity,
        sequence: 0,
        inode_root,
        directory_root,
        extent_root,
        next_inode: 5,
    };
    checkpoint.encode(&mut page).unwrap();
    image.write_all_at(&page, 0).unwrap();
    let root = InodeRecord {
        number: 1,
        size: 0,
        allocated: 0,
        uid: 0,
        gid: 0,
        links: 3,
        mode: 0o040755,
        atime_ns: 0,
        mtime_ns: 0,
        ctime_ns: 0,
    };
    let subdir = InodeRecord {
        number: 2,
        links: 2,
        ..root
    };
    let file = InodeRecord {
        number: 3,
        size: 8192,
        allocated: 8192,
        links: 1,
        mode: 0o100644,
        ..root
    };
    let sibling = InodeRecord {
        number: 4,
        size: 1,
        allocated: 4096,
        ..file
    };
    InodeLeaf::encode(
        &mut page,
        inode_root,
        8192,
        capacity,
        &[root, subdir, file, sibling],
    )
    .unwrap();
    image.write_all_at(&page, inode_root).unwrap();
    let mut entries = [
        DirectoryRecord {
            parent: 1,
            inode: 2,
            name: b"dir",
        },
        DirectoryRecord {
            parent: 1,
            inode: 3,
            name: b"sample",
        },
        DirectoryRecord {
            parent: 2,
            inode: 4,
            name: b"sample",
        },
    ];
    DirectoryLeaf::encode(&mut page, directory_root, 8192, capacity, &entries).unwrap();
    image.write_all_at(&page, directory_root).unwrap();
    extent_tree::build(
        extent_root,
        payload,
        8192,
        capacity,
        0,
        [
            Ok((
                (3, 0),
                Extent {
                    offset: payload,
                    generation: 0,
                    stored: 8192,
                    logical: 8192,
                    visible: 8192,
                    codec: 0,
                    crc: 0x123905c5,
                },
            )),
            Ok((
                (4, 0),
                Extent {
                    offset: payload + 8192,
                    generation: 0,
                    stored: 1,
                    logical: 1,
                    visible: 1,
                    codec: 0,
                    crc: 0x8cdc1683,
                },
            )),
        ],
        |offset, page| image.write_all_at(page, offset),
    )
    .unwrap();
    image.write_all_at(&[b'x'; 8192], payload).unwrap();
    image.write_all_at(b"x", payload + 8192).unwrap();
    let checked = scratch.fsck(&["-n", "indexed"]);
    assert_eq!(checked.status.code(), Some(0), "{:?}", checked.stderr);
    assert!(String::from_utf8_lossy(&checked.stdout).contains("4 inode(s), 2 unique payload(s)"));

    image.write_all_at(b"y", payload).unwrap();
    let damaged = scratch.fsck(&["-n", "indexed"]);
    assert_eq!(damaged.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&damaged.stderr).contains("payload checksum mismatch"));
    let run = |args: &[&str]| scratch.run_version("--indexed", args);
    let damaged_chunk = run(&["read-chunk", "indexed", "3", "0"]);
    assert!(!damaged_chunk.status.success());
    assert!(damaged_chunk.stdout.is_empty());
    let before = fs::read(scratch.0.join("indexed")).unwrap();
    let salvaged = scratch.fsck(&["--salvage-copy", "salvaged", "indexed"]);
    assert_eq!(salvaged.status.code(), Some(1), "{:?}", salvaged.stderr);
    let diagnostic = String::from_utf8_lossy(&salvaged.stderr);
    assert!(diagnostic.contains("sequence 0, inode 3, logical bytes 0..8192"));
    assert!(diagnostic.contains("replaced with a hole"));
    assert_eq!(scratch.fsck(&["-n", "salvaged"]).status.code(), Some(0));
    let hole = run(&["read", "salvaged", "3", "0", "8192"]);
    assert!(hole.status.success(), "{:?}", hole.stderr);
    assert_eq!(hole.stdout, [0; 8192]);
    let sibling = run(&["read", "salvaged", "4", "0", "1"]);
    assert!(sibling.status.success(), "{:?}", sibling.stderr);
    assert_eq!(sibling.stdout, b"x");
    assert_eq!(fs::read(scratch.0.join("indexed")).unwrap(), before);
    let refused = run(&["recompress", "indexed", "3", "0", "19"]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("payload checksum mismatch"));
    image.write_all_at(b"x", payload).unwrap();
    let raw = run(&["read-chunk", "indexed", "3", "0"]);
    assert!(raw.status.success(), "{:?}", raw.stderr);
    assert_eq!(raw.stdout, [b'x'; 8192]);
    let no_previous = run(&["read-chunk", "indexed", "3", "0", "--previous"]);
    assert!(!no_previous.status.success() && no_previous.stdout.is_empty());
    let hole = run(&["read-chunk", "indexed", "3", "1"]);
    assert!(!hole.status.success());
    assert!(hole.stdout.is_empty());

    let converted = run(&["convert-copy", "indexed", "with-attributes", "--attribute-format"]);
    assert!(converted.status.success(), "{:?}", converted.stderr);
    let recompressed = run(&["recompress", "with-attributes", "3", "0", "19"]);
    assert!(recompressed.status.success(), "{:?}", recompressed.stderr);
    assert!(String::from_utf8_lossy(&recompressed.stdout).contains("4096 bytes"));
    for options in [&[][..], &["--previous"][..]] {
        let read = run(&[&["read", "with-attributes", "3", "0", "8192"][..], options].concat());
        assert!(read.status.success());
        assert_eq!(read.stdout, raw.stdout);
    }
    assert_eq!(scratch.fsck(&["-n", "with-attributes"]).status.code(), Some(0));

    image.write_all_at(b"y", payload + 8192).unwrap();
    let inspection = run(&["inspect", "indexed"]);
    assert!(inspection.status.success(), "{:?}", inspection.stderr);
    assert!(String::from_utf8_lossy(&inspection.stdout).contains("recompress_candidates=1\n"));
    let recompressed = run(&["recompress", "indexed", "3", "0", "19"]);
    assert!(recompressed.status.success(), "{:?}", recompressed.stderr);
    assert!(String::from_utf8_lossy(&recompressed.stdout).contains("4096 bytes"));
    let inspection = run(&["inspect", "indexed"]);
    assert!(inspection.status.success(), "{:?}", inspection.stderr);
    assert!(String::from_utf8_lossy(&inspection.stdout).contains("recompress_candidates=0\n"));
    let decoded = run(&["read-chunk", "indexed", "3", "0"]);
    assert!(decoded.status.success(), "{:?}", decoded.stderr);
    assert_eq!(decoded.stdout, raw.stdout);
    let reopened = fs::File::open(scratch.0.join("indexed")).unwrap();
    reopened.read_exact_at(&mut page, 4096).unwrap();
    let next = IndexedCheckpoint::decode(&page, 4096, capacity).unwrap();
    let replacement = extent_tree::lookup(
        next.extent_root,
        8192,
        next.capacity,
        next.sequence,
        (3, 0),
        |offset, page| reopened.read_exact_at(page, offset),
    )
    .unwrap()
    .unwrap();
    let mut frame_byte = [0];
    reopened
        .read_exact_at(&mut frame_byte, replacement.offset)
        .unwrap();
    image
        .write_all_at(&[frame_byte[0] ^ 1], replacement.offset)
        .unwrap();
    let verified = run(&["verify-checkpoint", "indexed"]);
    assert!(!verified.status.success() && verified.stdout.is_empty());
    assert!(String::from_utf8_lossy(&verified.stderr).contains("payload checksum mismatch"));
    let damaged_previous = run(&["verify-checkpoint", "indexed", "--previous"]);
    assert!(!damaged_previous.status.success() && damaged_previous.stdout.is_empty());
    assert!(String::from_utf8_lossy(&damaged_previous.stderr).contains("sequence 0, inode 4"));
    image.write_all_at(b"x", payload + 8192).unwrap();
    let previous = run(&["verify-checkpoint", "indexed", "--previous"]);
    assert!(previous.status.success(), "{:?}", previous.stderr);
    assert!(String::from_utf8_lossy(&previous.stdout).starts_with("Verified indexed sequence 0,"));
    image.write_all_at(b"y", payload + 8192).unwrap();
    for (options, expected) in [
        (&[][..], ["sequence=1", "raw_extents=0", "zstd_extents=1"]),
        (&["--previous"][..], ["sequence=0", "raw_extents=1", "zstd_extents=0"]),
    ] {
        let inspection = run(&[&["inspect-file", "indexed", "3"][..], options].concat());
        assert!(inspection.status.success(), "{:?}", inspection.stderr);
        let report = String::from_utf8_lossy(&inspection.stdout);
        for metric in expected {
            assert!(report.lines().any(|line| line == metric), "{report}");
        }
    }
    let stats = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_cfsstat"))
            .current_dir(&scratch.0)
            .args(args)
            .output()
            .unwrap()
    };
    let record = ["--record-offline-file", "history.sqlite", "indexed", "3"];
    assert!(stats(&record).status.success());
    assert!(stats(&[record.as_slice(), &["--previous"]].concat()).status.success());
    let history = stats(&["--history", "history.sqlite"]);
    assert!(history.status.success());
    let history = String::from_utf8(history.stdout).unwrap();
    let rows: Vec<_> = history.lines().collect();
    assert_eq!(rows.len(), 2);
    assert!(rows[0].contains("\"sequence\":\"1\"") && rows[0].contains("\"zstd_extents\":\"1\""));
    assert!(rows[1].contains("\"sequence\":\"0\"") && rows[1].contains("\"raw_extents\":\"1\""));
    let damaged = run(&["read-chunk", "indexed", "3", "0"]);
    assert!(damaged.status.success(), "{:?}", damaged.stderr);
    assert_eq!(damaged.stdout, raw.stdout);
    let diagnostic = String::from_utf8_lossy(&damaged.stderr);
    assert!(diagnostic.contains("surviving checkpoint 0"));
    assert!(diagnostic.contains(&format!(
        "checkpoint sequence 1, inode 3, chunk 0, byte offset {}", replacement.offset,
    )));
    let older = run(&["read-chunk", "indexed", "3", "0", "--previous"]);
    assert!(older.status.success(), "{:?}", older.stderr);
    assert_eq!(older.stdout, raw.stdout);
    let export = run(&["read", "indexed", "3", "0", "8192", "--output", "exported"]);
    assert!(!export.status.success());
    assert!(export.stdout.is_empty());
    assert!(!scratch.0.join("exported").exists());
    let diagnostic = String::from_utf8_lossy(&export.stderr);
    assert!(diagnostic.contains(&format!(
        "checkpoint sequence 1, inode 3, chunk 0, byte offset {}", replacement.offset,
    )));
    let export = run(&[
        "read", "indexed", "3", "0", "8192", "--previous", "--output", "exported",
    ]);
    assert!(export.status.success(), "{:?}", export.stderr);
    assert_eq!(fs::read(scratch.0.join("exported")).unwrap(), raw.stdout);
    let damaged_recompression = run(&["recompress", "indexed", "3", "0", "19"]);
    assert!(!damaged_recompression.status.success());
    assert!(String::from_utf8_lossy(&damaged_recompression.stderr).contains("checksum mismatch"));
    image.write_all_at(&frame_byte, replacement.offset).unwrap();
    assert_eq!(scratch.fsck(&["-n", "indexed"]).status.code(), Some(4));
    image.write_all_at(b"x", payload + 8192).unwrap();
    let checked = scratch.fsck(&["-n", "indexed"]);
    assert_eq!(checked.status.code(), Some(0), "{:?}", checked.stderr);
    assert!(String::from_utf8_lossy(&checked.stdout).contains("3 unique payload(s)"));
    let mut previous_bytes = [0; 8192];
    reopened
        .read_exact_at(&mut previous_bytes, payload)
        .unwrap();
    assert_eq!(previous_bytes, [b'x'; 8192]);
    let report = run(&["inspect", "indexed"]);
    let report = String::from_utf8_lossy(&report.stdout);
    assert!(report.lines().any(|line| line == "allocated_bytes=8192"));
    assert!(report.lines().any(|line| line == "zstd_extents=1"));
    let before = fs::read(scratch.0.join("indexed")).unwrap();
    let repeated = run(&["recompress", "indexed", "3", "0", "19"]);
    assert!(repeated.status.success(), "{:?}", repeated.stderr);
    assert!(
        String::from_utf8_lossy(&repeated.stdout).contains("already occupies one allocation block")
    );
    assert_eq!(fs::read(scratch.0.join("indexed")).unwrap(), before);

    entries[2].inode = 5;
    DirectoryLeaf::encode(&mut page, directory_root, 8192, capacity, &entries).unwrap();
    image.write_all_at(&page, directory_root).unwrap();
    let dangling = scratch.fsck(&["-n", "indexed"]);
    assert_eq!(dangling.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&dangling.stderr).contains("missing inode"));
}

#[test]
fn indexed_formatter_builds_deterministic_nested_images() {
    let scratch = Scratch::create();
    let tree = scratch.0.join("tree");
    fs::create_dir_all(tree.join("nested")).unwrap();
    fs::create_dir(tree.join("empty-dir")).unwrap();
    fs::write(tree.join("sample"), vec![b'Z'; 131073]).unwrap();
    fs::write(tree.join("nested/sample"), b"distinct").unwrap();
    fs::write(tree.join("nested/empty"), b"").unwrap();
    let id = "1bfb0449885b9ae2ce530fa87a304326";
    let output = scratch.run_version(
        "--indexed",
        &["format", "tree/nested/inside.cfs", "65536", id, "tree"],
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("inside the source tree"));
    assert_eq!(fs::read_dir(tree.join("nested")).unwrap().count(), 2);

    let link = tree.join("nested/unsupported-link");
    std::os::unix::fs::symlink("../sample", &link).unwrap();
    let output = scratch.run_version(
        "--indexed",
        &["format", "unsupported.cfs", "65536", id, "tree"],
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("tree/nested/unsupported-link"));
    assert!(!scratch.0.join("unsupported.cfs").exists());
    fs::remove_file(link).unwrap();

    for target in ["one", "two"] {
        let output = scratch.run_version("--indexed", &["format", target, "65536", id, "tree"]);
        assert!(output.status.success(), "{:?}", output.stderr);
        let checked = scratch.fsck(&["-n", target]);
        assert_eq!(checked.status.code(), Some(0));
        assert!(
            String::from_utf8_lossy(&checked.stdout).contains("6 inode(s), 3 unique payload(s)")
        );
    }
    assert_eq!(
        fs::read(scratch.0.join("one")).unwrap(),
        fs::read(scratch.0.join("two")).unwrap()
    );
    let inspect = |target| {
        let output = scratch.run_version("--indexed", &["inspect", target]);
        assert!(output.status.success(), "{:?}", output.stderr);
        String::from_utf8(output.stdout).unwrap()
    };
    let report = inspect("one");
    for metric in [
        "checkpoint_degraded=0",
        "inodes=6",
        "orphan_inodes=0",
        "logical_bytes=131081",
        "mapped_bytes=131081",
        "raw_extents=2",
        "zstd_extents=1",
        "free_data_bytes=32768",
    ] {
        assert!(report.lines().any(|line| line == metric), "{report}");
    }
    let path = scratch.0.join("two");
    let mut damaged = fs::read(&path).unwrap();
    damaged[4096] = 1;
    fs::write(path, &damaged).unwrap();
    let report = inspect("two");
    assert!(report.lines().any(|line| line == "checkpoint_degraded=1"));
    assert!(!report.contains("free_data_bytes="));
    let refused = scratch.run_version("--indexed", &["reclaim", "two"]);
    assert!(!refused.status.success());
    assert_eq!(fs::read(scratch.0.join("two")).unwrap(), damaged);

    let output = scratch.run_version(
        "--indexed",
        &["format", "empty", "12288", id, "tree/empty-dir"],
    );
    assert!(output.status.success(), "{:?}", output.stderr);
    assert_eq!(scratch.fsck(&["-n", "empty"]).status.code(), Some(0));
}

#[test]
fn indexed_formatter_builds_branches_beyond_both_leaf_limits() {
    let scratch = Scratch::create();
    let tree = scratch.0.join("wide");
    fs::create_dir(&tree).unwrap();
    let suffix = "x".repeat(250);
    for index in 0..250 {
        let name = format!("{index:04}-{suffix}");
        let bytes: &[u8] = if index == 249 {
            b"far leaf payload"
        } else {
            b""
        };
        fs::write(tree.join(name), bytes).unwrap();
    }
    let output = scratch.run_version(
        "--indexed",
        &[
            "format",
            "branched",
            "1048576",
            "1bfb0449885b9ae2ce530fa87a304326",
            "wide",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let checked = scratch.fsck(&["-n", "branched"]);
    assert_eq!(checked.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&checked.stdout).contains("251 inode(s), 1 unique payload(s)"));
    let bytes = fs::read(scratch.0.join("branched")).unwrap();
    for (field, level) in [(40, 1), (48, 2)] {
        let offset = u64::from_le_bytes(bytes[field..field + 8].try_into().unwrap()) as usize;
        assert_eq!(&bytes[offset..offset + 8], b"CFSIDX01");
        assert_eq!(bytes[offset + 16], level);
    }
    let missing = scratch.run_version("--indexed", &["chmod", "branched", "999", "600"]);
    assert!(!missing.status.success());
    let unsupported = scratch.run_version("--indexed", &["chmod", "branched", "251", "2600"]);
    assert!(!unsupported.status.success());
    assert!(String::from_utf8_lossy(&unsupported.stderr).contains("sticky or setgid permissions"));
    assert_eq!(fs::read(scratch.0.join("branched")).unwrap(), bytes);
    let updated = scratch.run_version("--indexed", &["chmod", "branched", "251", "600"]);
    assert!(
        updated.status.success(),
        "{}",
        String::from_utf8_lossy(&updated.stderr)
    );
    let after = fs::read(scratch.0.join("branched")).unwrap();
    let old_root = u64::from_le_bytes(bytes[40..48].try_into().unwrap()) as usize;
    assert_eq!(&after[..4096], &bytes[..4096]);
    assert_eq!(
        &after[old_root..old_root + 4096],
        &bytes[old_root..old_root + 4096]
    );
    assert_ne!(&after[4096 + 40..4096 + 48], &bytes[40..48]);
    assert_eq!(&after[4096 + 48..4096 + 64], &bytes[48..64]);
    assert_eq!(scratch.fsck(&["-n", "branched"]).status.code(), Some(0));
    let failed = scratch.run_version(
        "--indexed",
        &[
            "format",
            "too-small",
            "24576",
            "1bfb0449885b9ae2ce530fa87a304326",
            "wide",
        ],
    );
    assert!(!failed.status.success());
    assert!(!scratch.0.join("too-small").exists());
}

#[test]
fn indexed_trim_preserves_namespace_pages_from_the_previous_checkpoint() {
    use compressfs::{
        indexed_checkpoint::IndexedCheckpoint,
        inode_page::{InodeLeaf, InodeRecord},
    };

    let scratch = Scratch::create();
    fs::create_dir(scratch.0.join("empty")).unwrap();
    let run = |args: &[&str]| scratch.run_version("--indexed", args);
    let formatted = run(&[
        "format",
        "index",
        "65536",
        "1bfb0449885b9ae2ce530fa87a304326",
        "empty",
    ]);
    assert!(formatted.status.success());
    let path = scratch.0.join("index");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let mut page = [0; 4096];
    use std::os::unix::fs::FileExt;
    file.read_exact_at(&mut page, 0).unwrap();
    let old = IndexedCheckpoint::decode(&page, 0, 65536).unwrap();
    let next = IndexedCheckpoint {
        sequence: 1,
        inode_root: 12288,
        ..old
    };
    let root = InodeRecord {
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
    };
    InodeLeaf::encode(&mut page, next.inode_root, 8192, 65536, &[root]).unwrap();
    file.write_all_at(&page, next.inode_root).unwrap();
    next.encode(&mut page).unwrap();
    file.write_all_at(&page, 4096).unwrap();
    file.write_all_at(&[0x5a; 4096], 16384).unwrap();
    let before = fs::read(&path).unwrap();

    assert!(!run(&["trim-device", "index", "--force"]).status.success());
    let trimmed = run(&["trim-image", "index"]);
    assert!(
        trimmed.status.success(),
        "{}",
        String::from_utf8_lossy(&trimmed.stderr)
    );
    let after = fs::read(&path).unwrap();
    assert_eq!(&after[..16384], &before[..16384]);
    assert_eq!(&after[16384..20480], &[0; 4096]);
    assert_eq!(scratch.fsck(&["-n", "index"]).status.code(), Some(0));
    let inspection = run(&["inspect", "index"]);
    assert!(inspection.status.success());
    let report = String::from_utf8_lossy(&inspection.stdout);
    for metric in [
        "retained_only_bytes=4096",
        "retained_metadata_bytes=4096",
        "retained_payload_bytes=0",
    ] {
        assert!(report.lines().any(|line| line == metric), "{report}");
    }
    let reclaim = run(&["reclaim", "index"]);
    assert!(reclaim.status.success(), "{:?}", reclaim.stderr);
    assert!(String::from_utf8_lossy(&reclaim.stdout).contains("Reclaimed 4096 bytes"));
    let rotated = fs::read(&path).unwrap();
    assert_eq!(&rotated[4096..16384], &after[4096..16384]);
    let repeated = run(&["reclaim", "index"]);
    assert!(repeated.status.success());
    assert!(String::from_utf8_lossy(&repeated.stdout).contains("Reclaimed 0 bytes"));
    assert_eq!(fs::read(&path).unwrap(), rotated);
    assert!(run(&["trim-image", "index"]).status.success());
    let released = fs::read(&path).unwrap();
    assert_eq!(&released[8192..12288], &[0; 4096]);
    assert_eq!(&released[12288..16384], &rotated[12288..16384]);
    assert_eq!(scratch.fsck(&["-n", "index"]).status.code(), Some(0));
}

#[test]
fn indexed_formatter_preserves_imported_hard_links() {
    let scratch = Scratch::create();
    let tree = scratch.0.join("tree");
    fs::create_dir_all(tree.join("nested")).unwrap();
    fs::write(tree.join("sample"), b"shared").unwrap();
    fs::hard_link(tree.join("sample"), tree.join("nested/alias")).unwrap();
    fs::hard_link(tree.join("sample"), scratch.0.join("outside")).unwrap();
    let output = scratch.run_version(
        "--indexed",
        &[
            "format",
            "index",
            "65536",
            "1bfb0449885b9ae2ce530fa87a304326",
            "tree",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let checked = scratch.fsck(&["-n", "index"]);
    assert_eq!(checked.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&checked.stdout).contains("3 inode(s), 1 unique payload(s)"));
}

#[test]
fn indexed_conversion_preserves_both_checkpoints_and_source() {
    let scratch = Scratch::create();
    let source = scratch.0.join("tree");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("sample"), b"payload").unwrap();
    let run = |args: &[&str]| scratch.run_version("--indexed", args);
    assert!(run(&[
        "format",
        "classic",
        "65536",
        "1bfb0449885b9ae2ce530fa87a304326",
        "tree",
    ])
    .status
    .success());
    let no_previous = run(&["ls", "classic", "--previous"]);
    assert!(!no_previous.status.success() && no_previous.stdout.is_empty());
    assert!(run(&["chmod", "classic", "2", "600"]).status.success());
    let classic = scratch.0.join("classic");
    let file = OpenOptions::new().read(true).write(true).open(&classic).unwrap();
    let mut page = [0; 4096];
    file.read_exact_at(&mut page, 4096).unwrap();
    let mut checkpoint = compressfs::indexed_checkpoint::IndexedCheckpoint::decode(&page, 4096, 65536).unwrap();
    checkpoint.directory_root = 61440;
    compressfs::directory_page::DirectoryLeaf::encode(
        &mut page, checkpoint.directory_root, 8192, 65536,
        &[compressfs::directory_page::DirectoryRecord { parent: 1, name: b"renamed", inode: 2 }],
    ).unwrap();
    file.write_all_at(&page, checkpoint.directory_root).unwrap();
    checkpoint.encode(&mut page).unwrap();
    file.write_all_at(&page, 4096).unwrap();
    drop(file);
    let before = fs::read(&classic).unwrap();
    let converted = run(&["convert-copy", "classic", "extended"]);
    assert!(converted.status.success(), "{:?}", converted.stderr);
    for name in ["classic", "extended"] {
        let report = run(&["inspect", name, "--require-healthy"]);
        assert!(report.status.success(), "{:?}", report.stderr);
        assert!(String::from_utf8_lossy(&report.stdout)
            .lines().any(|line| line == format!("indexed_format={name}")));
    }
    let extended = fs::read(scratch.0.join("extended")).unwrap();
    for offset in [0, 4096] {
        assert_eq!(&extended[offset..offset + 8], b"CFSPG003");
        assert_eq!(
            &extended[offset + 8..offset + 4092],
            &before[offset + 8..offset + 4092]
        );
    }
    assert_eq!(scratch.fsck(&["-n", "extended"]).status.code(), Some(0));
    for (options, expected) in [
        (&[][..], &b"2\trenamed\n"[..]),
        (&["--previous"][..], &b"2\tsample\n"[..]),
        (&["1", "--previous"][..], &b"2\tsample\n"[..]),
    ] {
        let listed = run(&[&["ls", "extended"][..], options].concat());
        assert!(listed.status.success(), "{:?}", listed.stderr);
        assert_eq!(listed.stdout, expected);
    }
    let current = run(&["read", "extended", "2", "0", "7"]);
    let previous = run(&["read", "extended", "2", "0", "7", "--previous"]);
    assert!(current.status.success() && previous.status.success());
    assert_eq!(current.stdout, b"payload");
    assert_eq!(current.stdout, previous.stdout);
    assert_eq!(fs::read(&classic).unwrap(), before);
    assert!(!run(&["convert-copy", "classic", "extended"])
        .status
        .success());
    assert!(!run(&["convert-copy", "extended", "duplicate"])
        .status
        .success());
    assert!(!scratch.0.join("duplicate").exists());
    assert_eq!(fs::read(scratch.0.join("extended")).unwrap(), extended);
    for source in ["classic", "extended"] {
        let target = format!("{source}-attributes");
        let converted = run(&["convert-copy", source, &target, "--attribute-format"]);
        assert!(converted.status.success(), "{:?}", converted.stderr);
        assert_eq!(scratch.fsck(&["-n", &target]).status.code(), Some(0));
        for (options, expected) in [
            (&[][..], &b"2\trenamed\n"[..]),
            (&["--previous"][..], &b"2\tsample\n"[..]),
        ] {
            let listed = run(&[&["ls", target.as_str()][..], options].concat());
            assert!(listed.status.success());
            assert_eq!(listed.stdout, expected);
        }
        let converted = fs::read(scratch.0.join(&target)).unwrap();
        for offset in [0, 4096] {
            assert_eq!(&converted[offset + 72..offset + 88], b"CFSATTR1\0\0\0\0\0\0\0\0");
        }
    }
    assert_eq!(fs::read(&classic).unwrap(), before);
    assert_eq!(fs::read(scratch.0.join("extended")).unwrap(), extended);
    let mut fresh = before.clone();
    fresh[4096..8192].fill(0);
    fs::write(scratch.0.join("fresh"), fresh).unwrap();
    let converted = run(&["convert-copy", "fresh", "fresh-attributes", "--attribute-format"]);
    assert!(converted.status.success(), "{:?}", converted.stderr);
    for options in [&[][..], &["--previous"][..]] {
        let listed = run(&[&["ls", "fresh-attributes"][..], options].concat());
        assert!(listed.status.success());
        assert_eq!(listed.stdout, b"2\tsample\n");
    }
    let mut damaged = before;
    damaged[4096] ^= 1;
    fs::write(scratch.0.join("damaged"), damaged).unwrap();
    assert!(!run(&["convert-copy", "damaged", "unverified"])
        .status
        .success());
    assert!(!scratch.0.join("unverified").exists());
    assert!(!run(&["convert-copy", "damaged", "unverified", "--attribute-format"])
        .status
        .success());
    assert!(!scratch.0.join("unverified").exists());
}

#[test]
fn indexed_formatter_publishes_two_attribute_capable_checkpoints() {
    let scratch = Scratch::create();
    let source = scratch.0.join("tree");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("sample"), [42; 4096]).unwrap();
    for image in ["first", "second"] {
        let output = scratch.run_version("--indexed", &[
            "format", image, "65536", "1bfb0449885b9ae2ce530fa87a304326",
            "tree", "--attribute-format",
        ]);
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert_eq!(scratch.fsck(&["-n", image]).status.code(), Some(0));
    }
    let bytes = fs::read(scratch.0.join("first")).unwrap();
    assert_eq!(bytes, fs::read(scratch.0.join("second")).unwrap());
    for offset in [0, 4096] {
        assert_eq!(&bytes[offset + 72..offset + 80], b"CFSATTR1");
        assert_eq!(&bytes[offset + 80..offset + 88], &[0; 8]);
    }
    let inspect = scratch.run_version("--indexed", &["inspect", "first", "--require-healthy"]);
    assert!(inspect.status.success());
    assert!(String::from_utf8_lossy(&inspect.stdout).contains("indexed_format=attributes"));
    let trim = scratch.run_version("--indexed", &["trim-image", "first"]);
    assert!(trim.status.success(), "{}", String::from_utf8_lossy(&trim.stderr));
    assert_eq!(scratch.fsck(&["-n", "first"]).status.code(), Some(0));
    for (sequence, flag) in [(1, &[][..]), (0, &["--previous"][..])] {
        let args = [&["verify-checkpoint", "first"][..], flag].concat();
        let output = scratch.run_version("--indexed", &args);
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert!(String::from_utf8_lossy(&output.stdout).contains(&format!("sequence {sequence},")));

        let args = [&["ls", "first"][..], flag].concat();
        let output = scratch.run_version("--indexed", &args);
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("2\tsample"));

        let args = [&["read", "first", "2", "7", "23"][..], flag].concat();
        let output = scratch.run_version("--indexed", &args);
        assert!(output.status.success());
        assert_eq!(output.stdout, [42; 23]);

        let args = [&["inspect-file", "first", "2"][..], flag].concat();
        let output = scratch.run_version("--indexed", &args);
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("logical_bytes=4096"));
    }
    OpenOptions::new().write(true).open(scratch.0.join("first")).unwrap()
        .set_len(131072).unwrap();
    let grow = scratch.run_version("--indexed", &["grow", "first"]);
    assert!(grow.status.success(), "{}", String::from_utf8_lossy(&grow.stderr));
    let inspect = scratch.run_version("--indexed", &["inspect", "first", "--require-healthy"]);
    assert!(inspect.status.success());
    assert!(String::from_utf8_lossy(&inspect.stdout).contains("filesystem_bytes=131072"));
    let changed = scratch.run_version("--indexed", &["chown", "first", "2", "1234", "2345"]);
    assert!(changed.status.success(), "{}", String::from_utf8_lossy(&changed.stderr));
    let stat = scratch.run_version("--indexed", &["stat", "first", "2"]);
    assert!(stat.status.success());
    assert!(String::from_utf8_lossy(&stat.stdout).contains("uid=1234\ngid=2345\n"));
    assert_eq!(scratch.fsck(&["-n", "first"]).status.code(), Some(0));
}

#[test]
fn indexed_formatter_imports_links_only_in_the_extended_format() {
    use std::os::unix::{ffi::OsStrExt, fs::symlink};
    let target = b"../dangling\xff";

    let scratch = Scratch::create();
    let source = scratch.0.join("tree");
    fs::create_dir(&source).unwrap();
    symlink(std::ffi::OsStr::from_bytes(target), source.join("link")).unwrap();
    fs::hard_link(source.join("link"), source.join("link-alias")).unwrap();
    fs::write(source.join("sample"), b"salvage-payload").unwrap();
    let run = |args: &[&str]| scratch.run_version("--indexed", args);
    let args = [
        "format",
        "index",
        "65536",
        "1bfb0449885b9ae2ce530fa87a304326",
        "tree",
    ];
    assert!(!run(&args).status.success());
    assert!(!scratch.0.join("index").exists());
    assert!(run(&[args.as_slice(), &["--extended-format"]].concat())
        .status
        .success());
    assert_eq!(scratch.fsck(&["-n", "index"]).status.code(), Some(0));
    let read = run(&["readlink", "index", "2"]);
    assert!(read.status.success());
    assert_eq!(read.stdout, target);
    assert!(!run(&["readlink", "index", "1"]).status.success());
    let path = scratch.0.join("index");
    let initial = fs::read(&path).unwrap();
    let refused = run(&["chmod", "index", "2", "700"]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("symbolic link permissions"));
    assert!(run(&["chmod", "index", "2", "777"]).status.success());
    assert_eq!(fs::read(&path).unwrap(), initial);
    let ownership = scratch.0.join("ownership");
    fs::copy(&path, &ownership).unwrap();
    let refused = run(&["chown", "ownership", "2", "4294967295", "23456"]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("invalid UID"));
    assert_eq!(fs::read(&ownership).unwrap(), initial);
    let change = ["chown", "ownership", "2", "12345", "23456"];
    assert!(run(&change).status.success());
    assert_eq!(scratch.fsck(&["-n", "ownership"]).status.code(), Some(0));
    let after = fs::read(&ownership).unwrap();
    assert_eq!(&after[..4096], &initial[..4096]);
    let inode = |slot: usize| {
        let root = u64::from_le_bytes(after[slot + 40..slot + 48].try_into().unwrap());
        let page = &after[root as usize..root as usize + 4096];
        compressfs::inode_page::InodeLeaf::decode(page.try_into().unwrap(), root, 8192, 65536)
            .unwrap().lookup(2).unwrap()
    };
    let original = inode(0);
    let updated = inode(4096);
    assert_eq!(updated, compressfs::inode_page::InodeRecord {
        uid: 12345, gid: 23456, ..original
    });
    for (sequence, record) in [(0, original), (1, updated)] {
        let mut args = vec!["stat", "ownership", "2"];
        if sequence == 0 {
            args.push("--previous");
        }
        let result = run(&args);
        assert!(result.status.success(), "{:?}", result.stderr);
        assert_eq!(String::from_utf8(result.stdout).unwrap(), format!(
            "sequence={sequence}\ninode_number=2\nmode=120777\nuid={}\ngid={}\nlinks=2\nsize={}\nallocated_bytes=4096\natime_ns={}\nmtime_ns={}\nctime_ns={}\n",
            record.uid, record.gid, target.len(), record.atime_ns, record.mtime_ns, record.ctime_ns,
        ));
    }
    let missing = run(&["stat", "ownership", "999"]);
    assert!(!missing.status.success() && missing.stdout.is_empty());
    assert_eq!(run(&["readlink", "ownership", "2"]).stdout, target);
    assert!(run(&change).status.success());
    assert_eq!(fs::read(&ownership).unwrap(), after);
    assert!(run(&["chmod", "index", "1", "700"]).status.success());
    let previous = run(&["readlink", "index", "2", "--previous"]);
    assert!(previous.status.success());
    assert_eq!(previous.stdout, target);
    let mut bytes = fs::read(&path).unwrap();

    // Give the newest checkpoint a separate link target so its corruption
    // cannot also damage the older checkpoint's copy.
    let fallback = scratch.0.join("link-fallback");
    fs::copy(&path, &fallback).unwrap();
    let file = OpenOptions::new().read(true).write(true).open(&fallback).unwrap();
    let mut slot = [0; 4096];
    file.read_exact_at(&mut slot, 4096).unwrap();
    let mut latest = compressfs::indexed_checkpoint::IndexedCheckpoint::decode(&slot, 4096, 65536).unwrap();
    let mut records = Vec::new();
    compressfs::extent_tree::walk(
        latest.extent_root, 8192, latest.capacity, latest.sequence,
        |offset, page| file.read_exact_at(page, offset),
        |key, mut extent| {
            if key == (2, 0) {
                extent.offset = 15 * 4096;
                extent.generation = latest.sequence;
            }
            records.push(Ok((key, extent)));
            Ok(())
        },
    ).unwrap();
    latest.extent_root = compressfs::extent_tree::build(
        14 * 4096, 15 * 4096, 8192, latest.capacity, latest.sequence, records,
        |offset, page| file.write_all_at(page, offset),
    ).unwrap();
    file.write_all_at(target, 15 * 4096).unwrap();
    latest.encode(&mut slot).unwrap();
    file.write_all_at(&slot, 4096).unwrap();
    assert_eq!(scratch.fsck(&["-n", "link-fallback"]).status.code(), Some(0));
    file.write_all_at(&[0], 15 * 4096).unwrap();
    let recovered = run(&["readlink", "link-fallback", "2"]);
    assert!(recovered.status.success(), "{:?}", recovered.stderr);
    assert_eq!(recovered.stdout, target);
    assert!(String::from_utf8_lossy(&recovered.stderr).contains("surviving checkpoint 0"));
    assert_eq!(scratch.fsck(&["-n", "link-fallback"]).status.code(), Some(4));

    let mut damaged_payload = bytes.clone();
    let payload = damaged_payload
        .windows(b"salvage-payload".len())
        .position(|window| window == b"salvage-payload")
        .unwrap();
    damaged_payload[payload] ^= 1;
    fs::write(scratch.0.join("damaged-payload"), damaged_payload).unwrap();
    let salvage = scratch.fsck(&["--salvage-copy", "with-link", "damaged-payload"]);
    assert_eq!(salvage.status.code(), Some(1), "{:?}", salvage.stderr);
    let link = run(&["readlink", "with-link", "2"]);
    assert!(link.status.success());
    assert_eq!(link.stdout, target);

    let offset = bytes
        .windows(target.len())
        .position(|window| window == target)
        .unwrap();
    bytes[offset] = 0;
    fs::write(&path, bytes).unwrap();
    let read = run(&["readlink", "index", "2"]);
    assert!(!read.status.success());
    assert!(read.stdout.is_empty());
    let check = scratch.fsck(&["-n", "index"]);
    assert_eq!(check.status.code(), Some(4));
    let diagnostic = String::from_utf8_lossy(&check.stderr);
    assert!(diagnostic.contains("invalid symbolic link target"));
    assert!(diagnostic.contains(&format!(
        "checkpoint sequence 0, inode 2, chunk 0, byte offset {offset}"
    )));
    let before = fs::read(&path).unwrap();
    let salvage = scratch.fsck(&["--salvage-copy", "salvaged", "index"]);
    assert_eq!(salvage.status.code(), Some(1), "{:?}", salvage.stderr);
    assert!(String::from_utf8_lossy(&salvage.stderr)
        .contains("symbolic link inode 2 and all its names omitted"));
    assert_eq!(scratch.fsck(&["-n", "salvaged"]).status.code(), Some(0));
    let names = run(&["ls", "salvaged"]);
    assert!(names.status.success());
    assert_eq!(names.stdout, b"3\tsample\n");
    let sample = run(&["read", "salvaged", "3", "0", "15"]);
    assert!(sample.status.success());
    assert_eq!(sample.stdout, b"salvage-payload");
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn indexed_offline_tools_preserve_intact_checkpoints_with_unknown_fields() {
    use std::os::unix::fs::FileExt;

    let scratch = Scratch::create();
    fs::create_dir(scratch.0.join("empty")).unwrap();
    let run = |args: &[&str]| scratch.run_version("--indexed", args);
    assert!(run(&[
        "format",
        "index",
        "65536",
        "1bfb0449885b9ae2ce530fa87a304326",
        "empty",
    ])
    .status
    .success());
    let path = scratch.0.join("index");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let mut slot = [0; 4096];
    file.read_exact_at(&mut slot, 0).unwrap();
    slot[32..40].copy_from_slice(&1u64.to_le_bytes());
    slot[72] = 1;
    let checksum = !slot[..4092].iter().fold(!0u32, |mut crc, &byte| {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb88320 & 0u32.wrapping_sub(crc & 1));
        }
        crc
    });
    slot[4092..].copy_from_slice(&checksum.to_le_bytes());
    file.write_all_at(&slot, 4096).unwrap();
    let before = fs::read(&path).unwrap();

    let checked = scratch.fsck(&["-n", "index"]);
    assert_eq!(checked.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&checked.stderr).contains("unsupported indexed checkpoint fields"));
    assert!(!scratch
        .fsck(&["--repair-copy", "repaired", "index"])
        .status
        .success());
    assert!(!scratch
        .fsck(&["--repair-in-place", "index"])
        .status
        .success());
    assert!(!run(&["trim-image", "index"]).status.success());
    assert!(!scratch.0.join("repaired").exists());
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn fsck_repairs_indexed_from_either_surviving_checkpoint() {
    use compressfs::indexed_checkpoint::IndexedCheckpoint;
    use std::os::unix::fs::FileExt;

    let scratch = Scratch::create();
    let tree = scratch.0.join("tree");
    fs::create_dir(&tree).unwrap();
    fs::write(tree.join("sample"), vec![b'Z'; 131073]).unwrap();
    let run = |args: &[&str]| scratch.run_version("--indexed", args);
    assert!(run(&[
        "format",
        "healthy",
        "65536",
        "1bfb0449885b9ae2ce530fa87a304326",
        "tree",
    ])
    .status
    .success());
    assert!(run(&["chmod", "healthy", "2", "600"]).status.success());
    let file_totals = run(&["inspect-file", "healthy", "2"]);
    assert!(file_totals.status.success(), "{:?}", file_totals.stderr);
    let file_totals = String::from_utf8(file_totals.stdout).unwrap();
    let original = scratch.0.join("healthy");
    let refused = scratch.fsck(&["--repair-copy", "unneeded", "healthy"]);
    assert_eq!(refused.status.code(), Some(16));
    assert!(!scratch.0.join("unneeded").exists());

    for damaged_sequence in [0u64, 1] {
        let source = scratch.0.join("damaged");
        fs::copy(&original, &source).unwrap();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&source)
            .unwrap();
        let mut page = [0; 4096];
        file.read_exact_at(&mut page, 4096).unwrap();
        let latest = IndexedCheckpoint::decode(&page, 4096, 65536).unwrap();
        let latest = IndexedCheckpoint {
            next_inode: latest.next_inode + 1,
            ..latest
        };
        latest.encode(&mut page).unwrap();
        file.write_all_at(&page, 4096).unwrap();
        file.read_exact_at(&mut page, damaged_sequence * 4096)
            .unwrap();
        let checkpoint = IndexedCheckpoint::decode(&page, damaged_sequence * 4096, 65536).unwrap();
        file.write_all_at(b"bad root", checkpoint.inode_root)
            .unwrap();
        let before = fs::read(&source).unwrap();
        let check = scratch.fsck(&["-n", "damaged"]);
        assert_eq!(check.status.code(), Some(4));
        let diagnostic = String::from_utf8_lossy(&check.stderr);
        assert!(diagnostic.contains(&format!(
            "checkpoint sequence {damaged_sequence}, inode index, byte offset {}",
            checkpoint.inode_root
        )));
        assert!(diagnostic.contains(&format!(
            "repair can use verified sequence {}",
            1 - damaged_sequence
        )));
        assert_eq!(
            scratch.fsck(&["-a", "-f", "damaged"]).status.code(),
            Some(4)
        );
        assert_eq!(fs::read(&source).unwrap(), before);

        let output = format!("repaired-{damaged_sequence}");
        let inspection = run(&["inspect", "damaged"]);
        assert!(inspection.status.success(), "{:?}", inspection.stderr);
        let report = String::from_utf8_lossy(&inspection.stdout);
        assert!(report
            .lines()
            .any(|line| line == format!("sequence={}", 1 - damaged_sequence)));
        assert!(report.lines().any(|line| line == "checkpoint_degraded=1"));
        assert!(!report.contains("free_data_bytes="));
        let file_inspection = run(&["inspect-file", "damaged", "2"]);
        assert!(
            file_inspection.status.success(),
            "{:?}",
            file_inspection.stderr
        );
        assert_eq!(
            String::from_utf8(file_inspection.stdout).unwrap(),
            file_totals
                .replacen(
                    "sequence=1",
                    &format!("sequence={}", 1 - damaged_sequence),
                    1
                )
                .replacen("checkpoint_roots=2", "checkpoint_roots=1", 1)
                .replacen("checkpoint_degraded=0", "checkpoint_degraded=1", 1)
        );
        let strict = run(&["inspect", "damaged", "--require-healthy"]);
        assert!(!strict.status.success() && strict.stdout.is_empty());
        assert!(String::from_utf8_lossy(&strict.stderr).contains(&format!(
            "checkpoint set is degraded; readable sequence {}",
            1 - damaged_sequence
        )));
        let chunk = run(&["read-chunk", "damaged", "2", "0"]);
        assert!(chunk.status.success(), "{:?}", chunk.stderr);
        assert_eq!(chunk.stdout, [b'Z'; 131072]);

        let repaired = scratch.fsck(&["--repair-copy", &output, "damaged"]);
        assert_eq!(repaired.status.code(), Some(1), "{:?}", repaired.stderr);
        let surviving_sequence = 1 - damaged_sequence;
        assert!(String::from_utf8_lossy(&repaired.stdout)
            .contains(&format!("from sequence {surviving_sequence}")));
        assert_eq!(scratch.fsck(&["-n", &output]).status.code(), Some(0));
        assert_eq!(fs::read(&source).unwrap(), before);

        let repaired = scratch.fsck(&["--repair-in-place", "damaged"]);
        assert_eq!(repaired.status.code(), Some(1), "{:?}", repaired.stderr);
        assert!(String::from_utf8_lossy(&repaired.stdout)
            .contains(&format!("from sequence {surviving_sequence}")));
        assert_eq!(scratch.fsck(&["-n", "damaged"]).status.code(), Some(0));
        let after = fs::read(&source).unwrap();
        let slot = damaged_sequence as usize * 4096;
        assert_eq!(&after[..slot], &before[..slot]);
        assert_eq!(&after[slot + 4096..], &before[slot + 4096..]);
        file.read_exact_at(&mut page, slot as u64).unwrap();
        let replacement = IndexedCheckpoint::decode(&page, slot as u64, 65536).unwrap();
        assert_eq!(replacement.next_inode, latest.next_inode);
        assert_eq!(
            scratch
                .fsck(&["--repair-in-place", "damaged"])
                .status
                .code(),
            Some(16)
        );
        assert_eq!(fs::read(&source).unwrap(), after);
    }

    let shared_damage = scratch.0.join("shared-damage");
    fs::copy(&original, &shared_damage).unwrap();
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&shared_damage)
        .unwrap();
    let mut page = [0; 4096];
    file.read_exact_at(&mut page, 4096).unwrap();
    let checkpoint = IndexedCheckpoint::decode(&page, 4096, 65536).unwrap();
    let extent = compressfs::extent_tree::lookup(
        checkpoint.extent_root,
        8192,
        checkpoint.capacity,
        checkpoint.sequence,
        (2, 0),
        |offset, page| file.read_exact_at(page, offset),
    )
    .unwrap()
    .unwrap();
    let mut byte = [0];
    file.read_exact_at(&mut byte, extent.offset).unwrap();
    file.write_all_at(&[byte[0] ^ 1], extent.offset).unwrap();
    let before = fs::read(&shared_damage).unwrap();
    let strict = run(&["inspect", "shared-damage", "--require-healthy"]);
    assert!(strict.status.success(), "{:?}", strict.stderr);
    assert!(String::from_utf8_lossy(&strict.stdout).contains("checkpoint_degraded=0"));
    let checked = scratch.fsck(&["-n", "shared-damage"]);
    assert_eq!(checked.status.code(), Some(4));
    let diagnostic = String::from_utf8_lossy(&checked.stderr);
    assert!(diagnostic.contains("neither indexed checkpoint passed verification"));
    assert!(diagnostic.contains("payload checksum mismatch"));
    assert!(diagnostic.contains(&format!(
        "checkpoint sequence 0, inode 2, chunk 0, byte offset {}",
        extent.offset
    )));
    assert!(!diagnostic.contains("repair can use"));
    let repaired = scratch.fsck(&["--repair-copy", "no-survivor", "shared-damage"]);
    assert_eq!(repaired.status.code(), Some(4));
    assert!(!scratch.0.join("no-survivor").exists());
    assert_eq!(fs::read(&shared_damage).unwrap(), before);

    file.write_all_at(&byte, extent.offset).unwrap();
    file.write_all_at(b"bad extent root", checkpoint.extent_root)
        .unwrap();
    let checked = scratch.fsck(&["-n", "shared-damage"]);
    assert_eq!(checked.status.code(), Some(4));
    let diagnostic = String::from_utf8_lossy(&checked.stderr);
    assert!(diagnostic.contains(&format!(
        "checkpoint sequence 0, extent index, byte offset {}",
        checkpoint.extent_root
    )));
}

#[test]
fn indexed_read_chunk_recovers_an_independently_verified_older_payload() {
    use compressfs::{extent_tree, indexed_checkpoint::IndexedCheckpoint};

    let scratch = Scratch::create();
    let tree = scratch.0.join("tree");
    fs::create_dir(&tree).unwrap();
    fs::write(tree.join("sample"), b"old").unwrap();
    let run = |args: &[&str]| scratch.run_version("--indexed", args);
    assert!(run(&["format", "image", "65536", "1bfb0449885b9ae2ce530fa87a304326", "tree"]).status.success());
    let image = OpenOptions::new().read(true).write(true).open(scratch.0.join("image")).unwrap();
    let mut page = [0; 4096];
    image.read_exact_at(&mut page, 0).unwrap();
    let mut checkpoint = IndexedCheckpoint::decode(&page, 0, 65536).unwrap();
    let mut extent = extent_tree::lookup(
        checkpoint.extent_root, 8192, 65536, 0, (2, 0),
        |offset, page| image.read_exact_at(page, offset),
    ).unwrap().unwrap();
    extent.offset = 61440;
    extent.generation = 1;
    extent.crc = 0x6be34445; // CRC-32 of b"new".
    image.write_all_at(b"new", extent.offset).unwrap();
    checkpoint.sequence = 1;
    checkpoint.extent_root = extent_tree::build(
        57344, 61440, 8192, 65536, 1, [Ok(((2, 0), extent))],
        |offset, page| image.write_all_at(page, offset),
    ).unwrap();
    checkpoint.encode(&mut page).unwrap();
    image.write_all_at(&page, 4096).unwrap();
    let current = run(&["read-chunk", "image", "2", "0"]);
    assert!(current.status.success(), "{:?}", current.stderr);
    assert_eq!(current.stdout, b"new");
    image.write_all_at(b"!", extent.offset).unwrap();
    let recovered = run(&["read-chunk", "image", "2", "0"]);
    assert!(recovered.status.success(), "{:?}", recovered.stderr);
    assert!(String::from_utf8_lossy(&recovered.stderr).contains("surviving checkpoint 0"));
    assert_eq!(recovered.stdout, b"old");
    let range = run(&["read", "image", "2", "0", "3", "--output", "failed"]);
    assert!(!range.status.success());
    assert!(!scratch.0.join("failed").exists());
}

#[test]
fn indexed_formatter_preserves_sparse_input_beyond_700_gb() {
    use std::os::unix::fs::FileExt;

    let scratch = Scratch::create();
    let tree = scratch.0.join("tree");
    fs::create_dir(&tree).unwrap();
    let file = fs::File::create(tree.join("sample")).unwrap();
    let far = 700_000_000_000_u64.next_multiple_of(131072);
    file.write_all_at(b"head", 0).unwrap();
    file.write_all_at(b"tail", far).unwrap();

    let run = |args: &[&str]| scratch.run_version("--indexed", args);
    let formatted = run(&[
        "format",
        "sparse",
        "65536",
        "1bfb0449885b9ae2ce530fa87a304326",
        "tree",
    ]);
    assert!(formatted.status.success(), "{:?}", formatted.stderr);
    let checked = scratch.fsck(&["-n", "sparse"]);
    assert!(checked.status.success(), "{:?}", checked.stderr);
    assert!(String::from_utf8_lossy(&checked.stdout).contains("2 unique payload(s)"));
    let head = run(&["read", "sparse", "2", "0", "6"]);
    assert!(head.status.success());
    assert_eq!(head.stdout, b"head\0\0");
    let tail = run(&["read", "sparse", "2", &(far - 2).to_string(), "20"]);
    assert!(tail.status.success());
    assert_eq!(tail.stdout, b"\0\0tail");

    let saved = run(&["read", "sparse", "2", "0", &u64::MAX.to_string(), "--output", "recovered"]);
    assert!(saved.status.success(), "{:?}", saved.stderr);
    assert!(saved.stdout.is_empty());
    let recovered = fs::File::open(scratch.0.join("recovered")).unwrap();
    let metadata = recovered.metadata().unwrap();
    assert_eq!(metadata.len(), far + 4);
    assert!(metadata.blocks() * 512 < 1024 * 1024);
    let mut bytes = [0; 6];
    recovered.read_exact_at(&mut bytes, far - 2).unwrap();
    assert_eq!(&bytes, b"\0\0tail");
}

#[test]
fn indexed_offline_range_read_crosses_sparse_chunks_and_stops_at_eof() {
    use std::os::unix::fs::FileExt;

    let scratch = Scratch::create();
    let tree = scratch.0.join("tree");
    fs::create_dir(&tree).unwrap();
    let file = fs::File::create(tree.join("sample")).unwrap();
    file.write_all_at(b"head", 131068).unwrap();
    file.write_all_at(b"tail", 262144).unwrap();
    let run = |args: &[&str]| scratch.run_version("--indexed", args);
    let formatted = run(&[
        "format",
        "sparse",
        "65536",
        "1bfb0449885b9ae2ce530fa87a304326",
        "tree",
    ]);
    assert!(formatted.status.success(), "{:?}", formatted.stderr);
    let range = run(&["read", "sparse", "2", "131068", "18446744073709551615"]);
    assert!(range.status.success(), "{:?}", range.stderr);
    assert_eq!(range.stdout.len(), 131072 + 8);
    assert_eq!(&range.stdout[..4], b"head");
    assert!(range.stdout[4..131076].iter().all(|&byte| byte == 0));
    assert_eq!(&range.stdout[131076..], b"tail");
    assert!(run(&["chmod", "sparse", "2", "600"]).status.success());
    let previous = run(&["read", "sparse", "2", "262143", "16", "--previous"]);
    assert!(previous.status.success(), "{:?}", previous.stderr);
    assert_eq!(previous.stdout, b"\0tail");
    let eof = run(&["read", "sparse", "2", "262148", "4"]);
    assert!(eof.status.success() && eof.stdout.is_empty());
    let directory = run(&["read", "sparse", "1", "0", "4"]);
    assert!(!directory.status.success() && directory.stdout.is_empty());

    let image = OpenOptions::new()
        .read(true)
        .write(true)
        .open(scratch.0.join("sparse"))
        .unwrap();
    let mut page = [0; 4096];
    image.read_exact_at(&mut page, 0).unwrap();
    let checkpoint = compressfs::indexed_checkpoint::IndexedCheckpoint::decode(&page, 0, 65536)
        .unwrap();
    let extent = compressfs::extent_tree::lookup(
        checkpoint.extent_root, 8192, checkpoint.capacity, checkpoint.sequence, (2, 2),
        |offset, page| image.read_exact_at(page, offset),
    )
    .unwrap()
    .unwrap();
    image.write_all_at(b"!", extent.offset).unwrap();
    let damaged = run(&["read", "sparse", "2", "131068", "131080", "--previous"]);
    assert!(!damaged.status.success());
    assert_eq!(damaged.stdout, b"head");
    let stderr = String::from_utf8_lossy(&damaged.stderr);
    assert!(stderr.contains("checkpoint sequence 0, inode 2, chunk 2"));
    assert!(stderr.contains("payload checksum mismatch"));

    let failed = run(&["read", "sparse", "2", "131068", "131080", "--previous", "--output", "failed"]);
    assert!(!failed.status.success() && failed.stdout.is_empty());
    assert!(!scratch.0.join("failed").exists());
    fs::write(scratch.0.join("existing"), b"keep").unwrap();
    let exists = run(&["read", "sparse", "2", "131068", "4", "--output", "existing"]);
    assert!(!exists.status.success());
    assert_eq!(fs::read(scratch.0.join("existing")).unwrap(), b"keep");

    image.write_all_at(b"t", extent.offset).unwrap();
    let root = checkpoint.inode_root;
    image.read_exact_at(&mut page, root).unwrap();
    let mut records: Vec<_> = compressfs::inode_page::InodeLeaf::decode(&page, root, 8192, 65536)
        .unwrap()
        .records()
        .collect();
    records[1].size = 262146;
    compressfs::inode_page::InodeLeaf::encode(&mut page, root, 8192, 65536, &records).unwrap();
    image.write_all_at(&page, root).unwrap();
    let outside = run(&["read", "sparse", "2", "262144", "2", "--previous"]);
    assert!(!outside.status.success() && outside.stdout.is_empty());
    assert!(String::from_utf8_lossy(&outside.stderr).contains("extent lies outside its inode"));
}

#[test]
fn offline_indexed_inventory_records_each_linked_regular_inode_once() {
    let scratch = Scratch::create();
    let tree = scratch.0.join("tree");
    fs::create_dir(&tree).unwrap();
    fs::write(tree.join("sample"), vec![b'A'; 131072]).unwrap();
    fs::hard_link(tree.join("sample"), tree.join("alias")).unwrap();
    fs::write(tree.join("empty"), []).unwrap();
    std::os::unix::fs::symlink("sample", tree.join("link")).unwrap();
    let formatted = scratch.run_version("--indexed", &[
        "format", "inventory.cfs", "65536", "1bfb0449885b9ae2ce530fa87a304326",
        "tree", "--extended-format",
    ]);
    assert!(formatted.status.success(), "{formatted:?}");
    let stat = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_cfsstat"))
            .current_dir(&scratch.0)
            .args(args)
            .output()
            .unwrap()
    };
    let saved = stat(&["--record-offline-inventory", "history.sqlite", "inventory.cfs"]);
    assert!(saved.status.success(), "{saved:?}");
    let report = stat(&["--history", "history.sqlite"]);
    assert!(report.status.success(), "{report:?}");
    let rows = String::from_utf8(report.stdout).unwrap();
    let rows: Vec<_> = rows.lines().collect();
    assert_eq!(rows.len(), 2);
    let timestamp = |row: &str| -> String {
        row.split_once(r#""captured_ns":""#).unwrap().1.split('"').next().unwrap().to_owned()
    };
    assert_eq!(timestamp(rows[0]), timestamp(rows[1]));
    for row in &rows {
        assert!(row.contains(r#""offline":"1""#));
        assert!(row.contains(r#""sequence":"0""#));
    }
    assert!(rows[0].contains(r#""logical_bytes":"131072""#));
    assert!(rows[0].contains(r#""zstd_extents":"1""#));
    assert!(rows[1].contains(r#""logical_bytes":"0""#));
}

#[test]
fn indexed_offline_listing_preserves_aliases_and_filename_bytes() {
    use std::os::unix::ffi::OsStrExt;

    let scratch = Scratch::create();
    let tree = scratch.0.join("tree");
    fs::create_dir_all(tree.join("dir")).unwrap();
    let file = tree.join("dir").join(OsStr::from_bytes(b"weird\t\xff"));
    fs::write(&file, b"data").unwrap();
    fs::hard_link(file, tree.join("zz-alias")).unwrap();
    let run = |args: &[&str]| scratch.run_version("--indexed", args);
    let formatted = run(&[
        "format",
        "index",
        "65536",
        "1bfb0449885b9ae2ce530fa87a304326",
        "tree",
    ]);
    assert!(formatted.status.success(), "{:?}", formatted.stderr);
    let root = run(&["ls", "index"]);
    assert!(root.status.success(), "{:?}", root.stderr);
    assert_eq!(root.stdout, b"2\tdir\n3\tzz-alias\n");
    let nested = run(&["ls", "index", "2"]);
    assert!(nested.status.success(), "{:?}", nested.stderr);
    assert_eq!(nested.stdout, b"3\tweird\\t\\xff\n");
    let regular = run(&["ls", "index", "3"]);
    assert!(!regular.status.success() && regular.stdout.is_empty());
}
