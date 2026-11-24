// SPDX-License-Identifier: GPL-2.0-only
use std::{
    fs::{self, OpenOptions},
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
        Command::new(env!("CARGO_BIN_EXE_mkcompressfs"))
            .current_dir(&self.0)
            .arg("--v2")
            .args(args)
            .output()
            .unwrap()
    }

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

    let expected = vec![0x6b; 140_000];
    fs::write(scratch.0.join("input"), &expected).unwrap();
    scratch.expect(&["write", "v2.img", "sample", "0", "input"]);
    assert_eq!(scratch.expect(&["read", "v2.img", "sample"]), expected);
    scratch.expect(&["recompress", "v2.img", "sample", "0", "19"]);
    assert_eq!(
        scratch.expect(&["read", "v2.img", "sample", "131070", "4"]),
        vec![0x6b; 4]
    );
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
    drop(file);
    assert_eq!(scratch.expect(&["read", "v2.img", "sample"]), wanted);
}
