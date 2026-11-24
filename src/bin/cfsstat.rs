// SPDX-License-Identifier: GPL-2.0-only

use std::{
    env,
    ffi::{c_char, c_int, c_void, CStr, CString},
    fmt::Write as _,
    fs::{File, OpenOptions},
    io::{self, Write},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawFd},
    path::Path,
    process::ExitCode,
    ptr::{self, NonNull},
    time::{SystemTime, UNIX_EPOCH},
};

const USAGE: &str =
    "Usage: cfsstat PATH | cfsstat --io MOUNT-ROOT | cfsstat --record DATABASE MOUNT-ROOT";
const SPACE: &CStr = c"system.compressfs.stats";
const IO: &CStr = c"system.compressfs.io_stats";

#[link(name = "sqlite3")]
extern "C" {
    fn sqlite3_open_v2(
        path: *const c_char,
        out: *mut *mut c_void,
        flags: c_int,
        vfs: *const c_char,
    ) -> c_int;
    fn sqlite3_exec(
        db: *mut c_void,
        sql: *const c_char,
        callback: Option<
            unsafe extern "C" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int,
        >,
        arg: *mut c_void,
        error: *mut *mut c_char,
    ) -> c_int;
    fn sqlite3_errmsg(db: *mut c_void) -> *const c_char;
    fn sqlite3_close(db: *mut c_void) -> c_int;
}

struct Database(NonNull<c_void>);

impl Database {
    fn open(path: &Path) -> io::Result<Self> {
        const READWRITE_CREATE: c_int = 0x02 | 0x04;
        let path = CString::new(path.as_os_str().as_bytes())?;
        let mut db = ptr::null_mut();
        // SAFETY: SQLite receives a live C string and exclusive handle slot.
        let code =
            unsafe { sqlite3_open_v2(path.as_ptr(), &mut db, READWRITE_CREATE, ptr::null()) };
        let db =
            Self(NonNull::new(db).ok_or_else(|| io::Error::other("SQLite returned no handle"))?);
        db.check(code)?;
        Ok(db)
    }

    fn check(&self, code: c_int) -> io::Result<()> {
        if code == 0 {
            return Ok(());
        }
        // SAFETY: SQLite owns the message for the live database handle.
        let message = unsafe { CStr::from_ptr(sqlite3_errmsg(self.0.as_ptr())) };
        Err(io::Error::other(format!(
            "SQLite error {code}: {}",
            message.to_string_lossy()
        )))
    }

    fn exec(&self, sql: &str) -> io::Result<()> {
        let sql = CString::new(sql)?;
        // SAFETY: The live handle and SQL string are borrowed for the call.
        // A null callback and output error slot require no extra ownership.
        self.check(unsafe {
            sqlite3_exec(
                self.0.as_ptr(),
                sql.as_ptr(),
                None,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        })
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        // SAFETY: This object owns the handle and prepares no outstanding statements.
        unsafe { sqlite3_close(self.0.as_ptr()) };
    }
}

fn open_target(path: &std::ffi::OsStr) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

fn report(file: &File, name: &CStr) -> io::Result<Vec<u8>> {
    let mut value = vec![0; 1024];
    loop {
        // SAFETY: The descriptor and name are live, and the buffer is writable.
        let len = unsafe {
            libc::fgetxattr(
                file.as_raw_fd(),
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
            )
        };
        if len >= 0 {
            value.truncate(len as usize);
            break;
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ERANGE) || value.len() >= 65536 {
            return Err(error);
        }
        value.resize(value.len() * 2, 0);
    }
    if !value.starts_with(b"version=1\n") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported statistics version",
        ));
    }
    Ok(value)
}

fn report_json(report: &[u8]) -> io::Result<String> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid statistics field");
    let report = std::str::from_utf8(report).map_err(|_| invalid())?;
    let mut object = String::from("{");
    let mut keys = std::collections::BTreeSet::new();
    for line in report.lines() {
        let (key, value) = line.split_once('=').ok_or_else(invalid)?;
        if key.is_empty()
            || !key
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            || !keys.insert(key)
        {
            return Err(invalid());
        }
        let number = value.parse::<u64>().map_err(|_| invalid())?;
        if object.len() > 1 {
            object.push(',');
        }
        // Store the full unsigned range exactly, including values above i64::MAX.
        write!(object, "\"{key}\":\"{number}\"").unwrap();
    }
    object.push('}');
    Ok(object)
}

fn sql_blob(bytes: &[u8]) -> String {
    let mut literal = String::from("X'");
    for byte in bytes {
        write!(literal, "{byte:02x}").unwrap();
    }
    literal.push('\'');
    literal
}

fn save_sample(
    database: &Path,
    mount: &Path,
    captured_ns: u128,
    space: &[u8],
    io_stats: &[u8],
) -> io::Result<()> {
    let captured_ns = i64::try_from(captured_ns)
        .map_err(|_| io::Error::other("sample timestamp exceeds SQLite integer range"))?;
    let mount = sql_blob(mount.as_os_str().as_bytes());
    let space = sql_blob(report_json(space)?.as_bytes());
    let counters = sql_blob(report_json(io_stats)?.as_bytes());
    let sql = format!(
        "PRAGMA busy_timeout=5000;
         BEGIN IMMEDIATE;
         CREATE TABLE IF NOT EXISTS compressfs_samples_v1 (
             id INTEGER PRIMARY KEY,
             captured_ns INTEGER NOT NULL,
             mount_path BLOB NOT NULL,
             space_json TEXT NOT NULL,
             io_json TEXT NOT NULL
         );
         INSERT INTO compressfs_samples_v1 (captured_ns, mount_path, space_json, io_json)
         VALUES ({captured_ns}, {mount}, CAST({space} AS TEXT), CAST({counters} AS TEXT));
         COMMIT;"
    );
    Database::open(&std::path::absolute(database)?)?.exec(&sql)
}

fn run() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [help] if help == "--help" => {
            println!("{USAGE}");
            Ok(())
        }
        [flag, db, mount] if flag == "--record" => {
            let file = open_target(mount)?;
            let space = report(&file, SPACE)?;
            let io_stats = report(&file, IO)?;
            let captured = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(io::Error::other)?;
            save_sample(
                Path::new(db),
                Path::new(mount),
                captured.as_nanos(),
                &space,
                &io_stats,
            )
        }
        [flag, mount] if flag == "--io" => io::stdout()
            .lock()
            .write_all(&report(&open_target(mount)?, IO)?),
        [path] if path != "--io" && path != "--record" => io::stdout()
            .lock()
            .write_all(&report(&open_target(path)?, SPACE)?),
        _ => Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE)),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("cfsstat: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::ffi::OsStrExt};

    #[test]
    fn persists_samples_and_full_unsigned_values() {
        let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        fs::create_dir_all(&target).unwrap();
        let dir = (0..)
            .find_map(|index| {
                let dir = target.join(format!("cfsstat-{}-{index}", std::process::id()));
                match fs::create_dir(&dir) {
                    Ok(()) => Some(dir),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => None,
                    Err(error) => panic!("{error}"),
                }
            })
            .unwrap();
        struct Scratch(std::path::PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let scratch = Scratch(dir);
        let db = scratch.0.join("history.sqlite");
        let label = Path::new(std::ffi::OsStr::from_bytes(b"/mount/quote'\xff"));
        let space = b"version=1\nlogical_bytes=4096\ngrowable_bytes=1048576\n\
                      volume_uuid_hi=1\nvolume_uuid_lo=18446744073709551615\n";
        let io = b"version=1\nmount_id_hi=18446744073709551614\nmount_id_lo=2\n\
                   read_bytes=18446744073709551615\n";
        save_sample(&db, label, 123, space, io).unwrap();
        save_sample(&db, label, 456, space, io).unwrap();
        assert!(save_sample(&db, label, 789, space, b"read_bytes=12\nread_bytes=34\n").is_err());

        let verify = format!(
            "CREATE TEMP TABLE valid (value INTEGER CHECK(value=2));
             INSERT INTO valid SELECT count(*) FROM compressfs_samples_v1
             WHERE captured_ns IN (123,456) AND mount_path={}
             AND json_extract(space_json, '$.logical_bytes')='4096'
             AND json_extract(space_json, '$.growable_bytes')='1048576'
             AND json_extract(space_json, '$.volume_uuid_hi')='1'
             AND json_extract(space_json, '$.volume_uuid_lo')='18446744073709551615'
             AND json_extract(io_json, '$.mount_id_hi')='18446744073709551614'
             AND json_extract(io_json, '$.mount_id_lo')='2'
             AND json_extract(io_json, '$.read_bytes')='18446744073709551615';",
            sql_blob(label.as_os_str().as_bytes())
        );
        Database::open(&db).unwrap().exec(&verify).unwrap();
    }
}
