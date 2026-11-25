// SPDX-License-Identifier: GPL-2.0-only

use std::{
    collections::BTreeMap,
    env,
    ffi::{c_char, c_int, c_void, CStr, CString},
    fmt::Write as _,
    fs::{self, File, OpenOptions, ReadDir},
    io::{self, Write},
    os::unix::{ffi::OsStrExt, fs::{MetadataExt, OpenOptionsExt}, io::{AsRawFd, FromRawFd}},
    path::{Path, PathBuf},
    process::ExitCode,
    ptr::{self, NonNull},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const USAGE: &str = "Usage: cfsstat PATH | cfsstat --summary PATH | cfsstat --io MOUNT-ROOT | \
                     cfsstat --record DATABASE MOUNT-ROOT | \
                     cfsstat --record-series DATABASE MOUNT-ROOT COUNT INTERVAL-MS | \
                     cfsstat --record-file DATABASE FILE | \
                     cfsstat --record-inventory DATABASE MOUNT-ROOT | \
                     cfsstat --record-offline-file DATABASE SOURCE INODE [--previous] | \
                     cfsstat --record-offline-volume DATABASE SOURCE | \
                     cfsstat --record-offline-inventory DATABASE SOURCE | \
                     cfsstat --history DATABASE [--after-id ID] [--limit COUNT] [--file UUID:INODE | --volume UUID] | \
                     cfsstat --delta DATABASE FROM-ID TO-ID | \
                     cfsstat --check-space DATABASE MOUNTED-ID OFFLINE-ID";
const SQLITE_READONLY: c_int = 0x01;
const SQLITE_READWRITE_CREATE: c_int = 0x02 | 0x04;
const SQLITE_FULL: c_int = 13;
const SPACE: &CStr = c"system.compressfs.stats";
const IO: &CStr = c"system.compressfs.io_stats";
const INDEXED_FILE_SAMPLE: &str = "io_json='{}'
    AND (json_extract(space_json, '$.format')='6'
         OR json_extract(space_json, '$.offline')='1')";

const OFFLINE_VOLUME_SAMPLE: &str = "json_extract(space_json, '$.offline')='1'
    AND json_extract(space_json, '$.inode_number')='1'";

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
    fn sqlite3_prepare_v2(
        db: *mut c_void,
        sql: *const c_char,
        length: c_int,
        statement: *mut *mut c_void,
        tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_bind_int64(statement: *mut c_void, slot: c_int, value: i64) -> c_int;
    fn sqlite3_bind_blob(
        statement: *mut c_void,
        slot: c_int,
        value: *const c_void,
        length: c_int,
        destructor: Option<unsafe extern "C" fn(*mut c_void)>,
    ) -> c_int;
    fn sqlite3_step(statement: *mut c_void) -> c_int;
    fn sqlite3_reset(statement: *mut c_void) -> c_int;
    fn sqlite3_clear_bindings(statement: *mut c_void) -> c_int;
    fn sqlite3_finalize(statement: *mut c_void) -> c_int;
    fn sqlite3_errmsg(db: *mut c_void) -> *const c_char;
    fn sqlite3_close(db: *mut c_void) -> c_int;
}

struct Database(NonNull<c_void>);

impl Database {
    fn open(path: &Path, flags: c_int) -> io::Result<Self> {
        let path = CString::new(path.as_os_str().as_bytes())?;
        let mut db = ptr::null_mut();
        // SAFETY: SQLite receives a live C string and exclusive handle slot.
        let code = unsafe { sqlite3_open_v2(path.as_ptr(), &mut db, flags, ptr::null()) };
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
        let kind = if code == SQLITE_FULL {
            io::ErrorKind::StorageFull
        } else {
            io::ErrorKind::Other
        };
        Err(io::Error::new(
            kind,
            format!("SQLite error {code}: {}", message.to_string_lossy()),
        ))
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
        // SAFETY: This object owns the handle, and statements borrow it.
        unsafe { sqlite3_close(self.0.as_ptr()) };
    }
}

struct SampleInsert<'a> {
    db: &'a Database,
    statement: NonNull<c_void>,
}

impl<'a> SampleInsert<'a> {
    fn prepare(db: &'a Database) -> io::Result<Self> {
        let mut statement = ptr::null_mut();
        let sql = c"INSERT INTO compressfs_samples_v1 (captured_ns, mount_path, space_json, io_json)
                    VALUES (?1, ?2, CAST(?3 AS TEXT), CAST(?4 AS TEXT));";
        // SAFETY: The database and SQL remain live and the output slot is exclusive.
        db.check(unsafe {
            sqlite3_prepare_v2(db.0.as_ptr(), sql.as_ptr(), -1, &mut statement, ptr::null_mut())
        })?;
        let statement = NonNull::new(statement)
            .ok_or_else(|| io::Error::other("SQLite returned no insert statement"))?;
        Ok(Self { db, statement })
    }

    fn insert(&mut self, captured_ns: i64, path: &[u8], space: &[u8], counters: &[u8]) -> io::Result<()> {
        const SQLITE_DONE: c_int = 101;
        let statement = self.statement.as_ptr();
        let result = (|| {
            // SAFETY: The statement is live and exclusively owned.
            self.db.check(unsafe { sqlite3_bind_int64(statement, 1, captured_ns) })?;
            for (slot, bytes) in [(2, path), (3, space), (4, counters)] {
                let length = c_int::try_from(bytes.len())
                    .map_err(|_| io::Error::other("SQLite sample field exceeds integer range"))?;
                // SAFETY: A null destructor borrows bytes until bindings are cleared
                // below. All inputs remain live even if a bind or step fails.
                self.db.check(unsafe {
                    sqlite3_bind_blob(statement, slot, bytes.as_ptr().cast(), length, None)
                })?;
            }
            // SAFETY: All bound buffers and the statement are live.
            match unsafe { sqlite3_step(statement) } {
                SQLITE_DONE => Ok(()),
                code => self.db.check(code),
            }
        })();
        // SAFETY: Only this method owns the statement, and inputs remain live
        // until both calls complete. Reset's status can repeat a step error.
        let reset = unsafe { sqlite3_reset(statement) };
        let cleared = unsafe { sqlite3_clear_bindings(statement) };
        result.and_then(|()| self.db.check(reset)).and_then(|()| self.db.check(cleared))
    }
}

impl Drop for SampleInsert<'_> {
    fn drop(&mut self) {
        // SAFETY: This object uniquely owns the statement and borrows its database.
        unsafe { sqlite3_finalize(self.statement.as_ptr()) };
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

fn report_json(report: &[u8], with_savings: bool) -> io::Result<String> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid statistics field");
    let report = std::str::from_utf8(report).map_err(|_| invalid())?;
    let mut object = String::from("{");
    let mut keys = std::collections::BTreeSet::new();
    let (mut mapped, mut stored, mut allocated) = (None, None, None);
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
        match key {
            "mapped_bytes" => mapped = Some(i128::from(number)),
            "stored_bytes" => stored = Some(i128::from(number)),
            "allocated_bytes" => allocated = Some(i128::from(number)),
            _ => {}
        }
        if object.len() > 1 {
            object.push(',');
        }
        // Store the full unsigned range exactly, including values above i64::MAX.
        write!(object, "\"{key}\":\"{number}\"").unwrap();
    }
    if with_savings && !keys.contains("savings") {
        if let Some((mapped, stored)) = mapped.zip(stored) {
            let payload = mapped - stored;
            write!(object, ",\"savings\":{{\"payload_bytes\":\"{payload}\"").unwrap();
            if mapped != 0 {
                let bps = payload * 10_000 / mapped;
                write!(object, ",\"payload_bps\":\"{bps}\"").unwrap();
            }
            if let Some(allocated) = allocated {
                let blocks = mapped - allocated;
                write!(object, ",\"allocated_bytes\":\"{blocks}\"").unwrap();
                if mapped != 0 {
                    let bps = blocks * 10_000 / mapped;
                    write!(object, ",\"allocated_bps\":\"{bps}\"").unwrap();
                }
            }
            object.push('}');
        }
    }
    object.push('}');
    Ok(object)
}

fn report_field<'a>(report: &'a [u8], prefix: &[u8]) -> Option<&'a [u8]> {
    report
        .split(|&byte| byte == b'\n')
        .find_map(|line| line.strip_prefix(prefix))
}

fn sample_reports(file: &File, file_sample: bool) -> io::Result<(Vec<u8>, Option<Vec<u8>>)> {
    if file_sample {
        return Ok((report(file, SPACE)?, None));
    }
    let (space, counters) = sample_volume_reports(|name| report(file, name))?;
    Ok((space, Some(counters)))
}

fn sample_volume_reports(
    mut read: impl FnMut(&CStr) -> io::Result<Vec<u8>>,
) -> io::Result<(Vec<u8>, Vec<u8>)> {
    for _ in 0..8 {
        let space = read(SPACE)?;
        let committed = report_field(&space, b"sequence=").ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "accounting has no checkpoint sequence",
            )
        })?;
        let counters = read(IO)?;
        // Older modules omit the sequence in the counter report. Bracket
        // their counter read with committed accounting reads instead.
        let legacy_space;
        let identity = if report_field(&counters, b"sequence=").is_some() {
            &counters
        } else {
            legacy_space = read(SPACE)?;
            &legacy_space
        };
        let matches = report_field(identity, b"sequence=") == Some(committed)
            && [b"mount_id_hi=".as_slice(), b"mount_id_lo="].iter().all(|prefix| {
                // Older accounting reports can omit mount identity.
                report_field(&space, prefix).zip(report_field(identity, prefix))
                    .is_none_or(|(before, after)| before == after)
            });
        if matches {
            return Ok((space, counters));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::WouldBlock,
        "mount or checkpoint changed during each accounting sample",
    ))
}

fn open_inventory_entry(parent: &File, name: &std::ffi::OsStr) -> io::Result<Option<File>> {
    let name = CString::new(name.as_bytes())?;
    // SAFETY: open_how contains only integer fields and zero is valid for each.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_PATH | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_XDEV | libc::RESOLVE_NO_SYMLINKS;
    // SAFETY: The directory descriptor, terminated name and open_how remain live.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2, parent.as_raw_fd(), name.as_ptr(), &how,
            std::mem::size_of_val(&how),
        )
    };
    if fd >= 0 {
        // SAFETY: The successful syscall returned a new owned descriptor.
        return Ok(Some(unsafe { File::from_raw_fd(fd as c_int) }));
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ELOOP | libc::EXDEV | libc::ENOENT) => Ok(None),
        _ => Err(error),
    }
}

fn descriptor_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn inventory_identity(report: &[u8]) -> io::Result<[u64; 3]> {
    let mut identity = [0; 3];
    for (value, field) in identity.iter_mut().zip(["sequence=", "mount_id_hi=", "mount_id_lo="]) {
        *value = report.split(|byte| *byte == b'\n')
            .find_map(|line| line.strip_prefix(field.as_bytes()))
            .and_then(|bytes| std::str::from_utf8(bytes).ok()?.parse().ok())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing inventory identity"))?;
    }
    Ok(identity)
}

fn mounted_inventory(path: &Path) -> io::Result<BTreeMap<u64, (PathBuf, Vec<u8>)>> {
    let root = OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY).open(path)?;
    let before = report(&root, SPACE)?;
    if !before.split(|byte| *byte == b'\n').any(|line| line == b"format=6") {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected an indexed mount root"));
    }
    // Only the mount root exposes mount I/O accounting.
    report(&root, IO)?;
    let identity = inventory_identity(&before)?;
    let changed = || io::Error::new(io::ErrorKind::WouldBlock, "checkpoint changed during inventory");
    let mut samples = BTreeMap::new();
    let mut stack: Vec<(File, PathBuf, ReadDir)> = vec![(
        root.try_clone()?, path.to_owned(), fs::read_dir(descriptor_path(&root))?,
    )];
    while let Some((parent, path, entries)) = stack.last_mut() {
        let Some(entry) = entries.next() else {
            stack.pop();
            continue;
        };
        let name = entry?.file_name();
        let Some(child) = open_inventory_entry(parent, &name)? else {
            continue;
        };
        let metadata = child.metadata()?;
        if metadata.is_dir() {
            let entries = fs::read_dir(descriptor_path(&child))?;
            let path = path.join(name);
            stack.push((child, path, entries));
        } else if metadata.is_file() && !samples.contains_key(&metadata.ino()) {
            // Reopen the verified descriptor, independent of later pathname changes.
            let readable = File::open(descriptor_path(&child))?;
            let space = report(&readable, SPACE)?;
            if inventory_identity(&space)? != identity {
                return Err(changed());
            }
            samples.insert(metadata.ino(), (path.join(name), space));
        }
    }
    if inventory_identity(&report(&root, SPACE)?)? != identity {
        return Err(changed());
    }
    Ok(samples)
}

#[cfg(test)]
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
    path: &Path,
    captured_ns: u128,
    space: &[u8],
    io_stats: Option<&[u8]>,
) -> io::Result<()> {
    save_samples(database, captured_ns, [(path, space, io_stats)])
}

fn save_samples<'a>(
    database: &Path,
    captured_ns: u128,
    samples: impl IntoIterator<Item = (&'a Path, &'a [u8], Option<&'a [u8]>)>,
) -> io::Result<()> {
    let captured_ns = i64::try_from(captured_ns)
        .map_err(|_| io::Error::other("sample timestamp exceeds SQLite integer range"))?;
    let db = Database::open(&std::path::absolute(database)?, SQLITE_READWRITE_CREATE)?;
    insert_samples(&db, captured_ns, samples)
}

fn insert_samples<'a>(
    db: &Database,
    captured_ns: i64,
    samples: impl IntoIterator<Item = (&'a Path, &'a [u8], Option<&'a [u8]>)>,
) -> io::Result<()> {
    let sql = format!(
        "PRAGMA busy_timeout=5000;
         PRAGMA trusted_schema=OFF;
         BEGIN IMMEDIATE;
         CREATE TABLE IF NOT EXISTS compressfs_samples_v1 (
             id INTEGER PRIMARY KEY,
             captured_ns INTEGER NOT NULL,
             mount_path BLOB NOT NULL,
             space_json TEXT NOT NULL,
             io_json TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS compressfs_file_history_v1
         ON compressfs_samples_v1 (
             json_extract(space_json, '$.volume_uuid_hi'),
             json_extract(space_json, '$.volume_uuid_lo'),
             json_extract(space_json, '$.inode_number'),
             id
         ) WHERE {INDEXED_FILE_SAMPLE};
         CREATE INDEX IF NOT EXISTS compressfs_volume_history_v1
         ON compressfs_samples_v1 (
             json_extract(space_json, '$.volume_uuid_hi'),
             json_extract(space_json, '$.volume_uuid_lo'),
             id
         ) WHERE io_json<>'{{}}';
         CREATE INDEX IF NOT EXISTS compressfs_offline_volume_history_v1
         ON compressfs_samples_v1 (
             json_extract(space_json, '$.volume_uuid_hi'),
             json_extract(space_json, '$.volume_uuid_lo'),
             id
         ) WHERE {OFFLINE_VOLUME_SAMPLE};
         "
    );
    db.exec(&sql)?;
    let mut insert = SampleInsert::prepare(db)?;
    for (path, space, io_stats) in samples {
        let space = report_json(space, true)?;
        let io_json = io_stats.map(|report| report_json(report, false)).transpose()?;
        insert.insert(
            captured_ns,
            path.as_os_str().as_bytes(),
            space.as_bytes(),
            io_json.as_deref().unwrap_or("{}").as_bytes(),
        )?;
    }
    drop(insert);
    db.exec("COMMIT;")
}

fn write_query_rows(db: &Database, sql: &str, output: &mut dyn Write) -> io::Result<()> {
    struct Rows<'a> {
        output: &'a mut dyn Write,
        error: Option<io::Error>,
    }

    unsafe extern "C" fn write_row(
        context: *mut c_void,
        count: c_int,
        columns: *mut *mut c_char,
        _names: *mut *mut c_char,
    ) -> c_int {
        // SAFETY: The synchronous query holds the exclusive borrow of Rows.
        let history = unsafe { &mut *context.cast::<Rows<'_>>() };
        let result = (|| -> io::Result<()> {
            // SAFETY: SQLite supplies count column pointers for this callback.
            if count != 1 || unsafe { (*columns).is_null() } {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "missing query row",
                ));
            }
            // SAFETY: The non-null value is a SQLite-owned C string valid for the callback.
            let row = unsafe { CStr::from_ptr(*columns) };
            history.output.write_all(row.to_bytes())?;
            history.output.write_all(b"\n")
        })();
        if let Err(error) = result {
            history.error = Some(error);
            return 1;
        }
        0
    }

    let sql = CString::new(sql)?;
    let mut history = Rows {
        output,
        error: None,
    };
    // SAFETY: SQLite calls write_row synchronously and borrows the live handle,
    // SQL string, and exclusive callback context for this call.
    let code = unsafe {
        sqlite3_exec(
            db.0.as_ptr(),
            sql.as_ptr(),
            Some(write_row),
            std::ptr::from_mut(&mut history).cast(),
            ptr::null_mut(),
        )
    };
    if let Some(error) = history.error {
        return Err(error);
    }
    db.check(code)?;
    history.output.flush()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HistoryFilter {
    File(u128, u64),
    Volume(u128),
}

fn write_history(
    database: &Path,
    after_id: i64,
    limit: Option<i64>,
    filter: Option<HistoryFilter>,
    output: &mut dyn Write,
) -> io::Result<()> {
    let db = Database::open(&std::path::absolute(database)?, SQLITE_READONLY)?;
    db.exec("PRAGMA busy_timeout=5000; PRAGMA trusted_schema=OFF;")?;
    // SQLite validates and compacts the stored JSON objects and escapes the
    // outer fields. Hex retains mount paths that are not valid UTF-8.
    let filter = filter.map_or_else(String::new, |filter| {
        let (uuid, scope) = match filter {
            HistoryFilter::File(uuid, inode) => (
                uuid,
                format!(
                "{INDEXED_FILE_SAMPLE} AND json_extract(space_json, '$.inode_number')='{inode}'"
            ),
            ),
            HistoryFilter::Volume(uuid) => (
                uuid,
                format!("(io_json<>'{{}}' OR ({OFFLINE_VOLUME_SAMPLE}))"),
            ),
        };
        format!(
            " AND {scope}
              AND json_extract(space_json, '$.volume_uuid_hi')='{}'
              AND json_extract(space_json, '$.volume_uuid_lo')='{}'",
            (uuid >> 64) as u64,
            uuid as u64,
        )
    });
    let sql = format!(
        "SELECT json_object('id', CAST(id AS TEXT), 'captured_ns', CAST(captured_ns AS TEXT),
                           CASE
                               WHEN json_extract(space_json, '$.offline')='1' THEN 'source_path_hex'
                               WHEN io_json='{{}}' THEN 'file_path_hex'
                               ELSE 'mount_path_hex'
                           END,
                           lower(hex(mount_path)),
                           'space', json(space_json), 'io', json(io_json))
        FROM compressfs_samples_v1 WHERE id > {after_id}{filter} ORDER BY id LIMIT {}",
        limit.unwrap_or(-1)
    );
    write_query_rows(&db, &sql, output)
}

fn volume_identity(uuid: &str) -> Option<u128> {
    let uuid = u128::from_be_bytes(compressfs::parse_uuid(std::ffi::OsStr::new(uuid)).ok()?);
    (uuid != 0).then_some(uuid)
}

fn file_identity(value: &str) -> Option<HistoryFilter> {
    let (uuid, inode) = value.split_once(':')?;
    let uuid = volume_identity(uuid)?;
    let inode = inode.parse().ok()?;
    (inode >= 2).then_some(HistoryFilter::File(uuid, inode))
}

fn read_sample_metrics(
    db: &Database,
    column: &str,
    from: i64,
    to: i64,
) -> io::Result<[BTreeMap<String, u64>; 2]> {
    let mut rows = Vec::new();
    write_query_rows(
        db,
        &format!(
            "SELECT sample.id || ':' || metric.key || '=' || metric.value
             FROM compressfs_samples_v1 AS sample, json_each(sample.{column}) AS metric
             WHERE sample.id IN ({from}, {to}) AND metric.type = 'text'
               AND metric.key NOT GLOB '*[^a-z0-9_]*'
               AND metric.value NOT GLOB '*[^0-9]*'
               AND instr(metric.key, char(0))=0 AND instr(metric.value, char(0))=0"
        ),
        &mut rows,
    )?;
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid stored accounting metric");
    let rows = std::str::from_utf8(&rows).map_err(|_| invalid())?;
    let mut counters = [BTreeMap::new(), BTreeMap::new()];
    for row in rows.lines() {
        let (id, metric) = row.split_once(':').ok_or_else(invalid)?;
        let (key, value) = metric.split_once('=').ok_or_else(invalid)?;
        let slot = usize::from(id.parse::<i64>().map_err(|_| invalid())? != from);
        let value = value.parse::<u64>().map_err(|_| invalid())?;
        if key.is_empty() || counters[slot].insert(key.to_owned(), value).is_some() {
            return Err(invalid());
        }
    }
    Ok(counters)
}

fn check_indexed_space(database: &Path, mounted: i64, offline: i64) -> io::Result<()> {
    let db = Database::open(&std::path::absolute(database)?, SQLITE_READONLY)?;
    db.exec("PRAGMA busy_timeout=5000; PRAGMA trusted_schema=OFF; BEGIN;")?;
    let [live, disk] = read_sample_metrics(&db, "space_json", mounted, offline)?;
    let [live_io, _] = read_sample_metrics(&db, "io_json", mounted, offline)?;
    if [&live, &disk].into_iter().any(|sample| {
        sample.get("version") != Some(&1)
            || sample.get("format") != Some(&6)
            || sample.get("checkpoint_degraded") != Some(&0)
    }) || live_io.get("version") != Some(&1)
        || live.contains_key("offline")
        || disk.get("offline") != Some(&1)
        || disk.get("inode_number") != Some(&1)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "space check requires a healthy mounted indexed volume sample and an offline volume sample",
        ));
    }
    for key in [
        "volume_uuid_hi", "volume_uuid_lo", "sequence", "checkpoint_roots",
        "filesystem_bytes", "backing_device_bytes", "inodes", "orphan_inodes",
        "orphan_allocated_bytes", "logical_bytes", "mapped_bytes", "stored_bytes", "allocated_bytes",
        "raw_extents", "zstd_extents", "retained_only_bytes", "retained_metadata_bytes",
        "retained_payload_bytes", "metadata_allocated_bytes", "checkpoint_slot_bytes",
        "free_data_bytes", "free_data_ranges", "largest_free_data_range_bytes",
    ] {
        if live.get(key).is_none() || live.get(key) != disk.get(key) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("space metric {key} differs: mounted {:?}, offline {:?}", live.get(key), disk.get(key)),
            ));
        }
    }
    if let (Some(a), Some(b)) = (live.get("indexed_extended"), disk.get("indexed_extended")) {
        if a != b || *a > 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("indexed format differs or is invalid: mounted {a}, offline {b}"),
            ));
        }
    }
    check_space_totals(&live)
}

// The caller has already checked presence and agreement for these fields.
fn check_space_totals(metrics: &BTreeMap<String, u64>) -> io::Result<()> {
    let total = |fields: &[&str]| fields.iter().map(|key| u128::from(metrics[*key])).sum::<u128>();
    let occupied = total(&[
        "checkpoint_slot_bytes",
        "metadata_allocated_bytes",
        "allocated_bytes",
        "retained_only_bytes",
        "free_data_bytes",
    ]);
    let retained = total(&["retained_metadata_bytes", "retained_payload_bytes"]);
    let free = metrics["free_data_bytes"];
    let largest = metrics["largest_free_data_range_bytes"];
    let ranges = metrics["free_data_ranges"];
    if occupied != u128::from(metrics["filesystem_bytes"])
        || retained != u128::from(metrics["retained_only_bytes"])
        || metrics["mapped_bytes"] > metrics["logical_bytes"]
        || metrics["stored_bytes"] > metrics["allocated_bytes"]
        || metrics["orphan_inodes"] > metrics["inodes"]
        || metrics["orphan_allocated_bytes"] > metrics["allocated_bytes"]
        || largest > free
        || (free == 0) != (largest == 0)
        || (free == 0) != (ranges == 0)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "indexed allocation, retention, or free-space totals do not reconcile",
        ));
    }
    Ok(())
}

fn write_delta(database: &Path, from: i64, to: i64, output: &mut dyn Write) -> io::Result<()> {
    let db = Database::open(&std::path::absolute(database)?, SQLITE_READONLY)?;
    db.exec("PRAGMA busy_timeout=5000; PRAGMA trusted_schema=OFF; BEGIN;")?;
    let [earlier, later] = read_sample_metrics(&db, "io_json", from, to)?;
    let mut capture_order = Vec::new();
    write_query_rows(
        &db,
        &format!(
            "SELECT 1 FROM compressfs_samples_v1 AS earlier, compressfs_samples_v1 AS later
             WHERE earlier.id={from} AND later.id={to}
               AND earlier.captured_ns <= later.captured_ns"
        ),
        &mut capture_order,
    )?;
    if capture_order.is_empty()
        || earlier.get("sequence").zip(later.get("sequence"))
            .is_some_and(|(before, after)| before > after)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "delta samples are out of capture or checkpoint order",
        ));
    }
    if earlier.get("version") != Some(&1)
        || later.get("version") != Some(&1)
        || ["mount_id_hi", "mount_id_lo"]
            .into_iter()
            .any(|key| earlier.get(key).is_none() || earlier.get(key) != later.get(key))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "delta requires two volume samples from the same mount",
        ));
    }
    let mut increments = BTreeMap::new();
    for (key, before) in earlier {
        if matches!(
            key.as_str(),
            "version"
                | "mount_id_hi"
                | "mount_id_lo"
                | "sequence"
                | "checkpoint_slot_busy"
                | "read_workspaces"
                | "max_folio_order"
                | "encode_workspace_bytes"
        ) {
            continue;
        }
        if let Some(after) = later.get(&key) {
            let increment = after.checked_sub(before).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("I/O counter {key} decreased"),
                )
            })?;
            increments.insert(key, increment);
        }
    }
    let mut delta = String::new();
    for (key, increment) in &increments {
        writeln!(delta, "{key}={increment}").unwrap();
    }
    let mut ratios = String::new();
    for (name, backing, user) in [
        ("read", "read_bytes", "read_iter_bytes"),
        ("indexed_write", "write_bytes", "indexed_write_committed_bytes"),
    ] {
        let Some((&backing, &user)) = increments.get(backing).zip(increments.get(user)) else {
            continue;
        };
        if user != 0 {
            if !ratios.is_empty() {
                ratios.push(',');
            }
            let ratio = u128::from(backing) * 10_000 / u128::from(user);
            write!(ratios, "\"{name}\":\"{ratio}\"").unwrap();
        }
    }
    if !ratios.is_empty() {
        ratios = format!(",\"backing_per_user_bps\":{{{ratios}}}");
    }
    let mut timings = String::new();
    for (name, elapsed, calls) in [
        ("read_window", "read_ns", "read_windows"),
        ("write_window", "write_ns", "write_windows"),
        ("flush", "flush_ns", "flush_calls"),
        ("discard", "discard_ns", "discard_calls"),
        ("payload_crc", "payload_crc_ns", "payload_crc_calls"),
        ("encode", "encode_ns", "encode_attempts"),
        ("decode", "decode_ns", "decode_attempts"),
        ("indexed_validation", "indexed_validation_ns", "indexed_validation_calls"),
        ("recompress_run", "recompress_run_ns", "recompress_runs"),
    ] {
        let Some((&elapsed, &calls)) = increments.get(elapsed).zip(increments.get(calls)) else {
            continue;
        };
        if let Some(mean) = elapsed.checked_div(calls) {
            if !timings.is_empty() {
                timings.push(',');
            }
            write!(timings, r#""{name}":"{mean}""#).unwrap();
        }
    }
    if !timings.is_empty() {
        timings = format!(r#","mean_operation_ns":{{{timings}}}"#);
    }
    let [before, after] = read_sample_metrics(&db, "space_json", from, to)?;
    let mut space = String::new();
    for key in [
        "logical_bytes",
        "mapped_bytes",
        "stored_bytes",
        "allocated_bytes",
        "metadata_allocated_bytes",
        "retained_only_bytes",
        "retained_metadata_bytes",
        "retained_payload_bytes",
        "orphan_inodes",
        "orphan_allocated_bytes",
        "free_data_bytes",
        "allocatable_data_bytes",
    ] {
        if let Some((&before, &after)) = before.get(key).zip(after.get(key)) {
            if !space.is_empty() {
                space.push(',');
            }
            let change = i128::from(after) - i128::from(before);
            write!(space, "\"{key}\":\"{change}\"").unwrap();
        }
    }
    if !space.is_empty() {
        space = format!(",\"space_delta\":{{{space}}}");
    }
    writeln!(
        output,
        "{{\"from_id\":\"{from}\",\"to_id\":\"{to}\",\"io_delta\":{}{ratios}{timings}{space}}}",
        report_json(delta.as_bytes(), false)?
    )
}

fn series_mount(report: &[u8], expected: Option<[u64; 2]>) -> io::Result<[u64; 2]> {
    let number = |key| std::str::from_utf8(report_field(report, key)?).ok()?.parse().ok();
    let mount = number(b"mount_id_hi=")
        .zip(number(b"mount_id_lo="))
        .map(|(high, low)| [high, low])
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "accounting series requires a mount identifier",
            )
        })?;
    if expected.is_some_and(|previous| previous != mount) {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "mount changed during accounting series",
        ));
    }
    Ok(mount)
}

fn record_mounted_sample(
    database: &Path,
    path: &Path,
    file_sample: bool,
    series: Option<&mut Option<[u64; 2]>>,
) -> io::Result<()> {
    let file = open_target(path.as_os_str())?;
    if file_sample && !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    let (space, counters) = sample_reports(&file, file_sample)?;
    if let Some(expected) = series {
        *expected = Some(series_mount(counters.as_deref().unwrap_or_default(), *expected)?);
    }
    let captured = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    drop(file);
    save_sample(database, path, captured.as_nanos(), &space, counters.as_deref())
}

fn run() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [help] if help == "--help" => {
            println!("{USAGE}");
            Ok(())
        }
        [flag, db, path] if flag == "--record" || flag == "--record-file" => {
            record_mounted_sample(Path::new(db), Path::new(path), flag == "--record-file", None)
        }
        [flag, db, path, count, interval] if flag == "--record-series" => {
            let positive = |value: &std::ffi::OsStr| {
                value.to_str()?.parse::<u64>().ok().filter(|&number| number != 0)
            };
            let (count, interval) = positive(count).zip(positive(interval)).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "count and interval must be positive integers",
                )
            })?;
            let interval = Duration::from_millis(interval);
            let mut mount = None;
            for sample in 0..count {
                if sample != 0 {
                    thread::sleep(interval);
                }
                record_mounted_sample(Path::new(db), Path::new(path), false, Some(&mut mount))?;
            }
            Ok(())
        }
        [flag, db, mount] if flag == "--record-inventory" => {
            let files = mounted_inventory(Path::new(mount))?;
            let captured = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(io::Error::other)?;
            save_samples(
                Path::new(db), captured.as_nanos(),
                files.values().map(|(path, report)| (path.as_path(), report.as_slice(), None)),
            )
        }
        [flag, db, source] if flag == "--record-offline-volume" => {
            let source = Path::new(source);
            let space = compressfs::inspect_indexed_volume(source)?;
            let captured = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(io::Error::other)?;
            save_sample(Path::new(db), source, captured.as_nanos(), space.as_bytes(), None)
        }
        [flag, db, source] if flag == "--record-offline-inventory" => {
            let source = Path::new(source);
            let mut files = compressfs::inspect_indexed_inventory(source)?;
            for file in &mut files {
                file.push_str("offline=1\n");
            }
            let captured = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(io::Error::other)?;
            save_samples(
                Path::new(db), captured.as_nanos(),
                files.iter().map(|file| (source, file.as_bytes(), None)),
            )
        }
        [flag, db, source, inode, options @ ..] if flag == "--record-offline-file" => {
            let inspect = match options {
                [] => compressfs::inspect_indexed_file,
                [flag] if flag == "--previous" => compressfs::inspect_previous_indexed_file,
                _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE)),
            };
            let inode = inode
                .to_str()
                .and_then(|number| number.parse().ok())
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "invalid inode number")
                })?;
            let source = Path::new(source);
            let mut space = inspect(source, inode)?;
            space.push_str("offline=1\n");
            let captured = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(io::Error::other)?;
            save_sample(
                Path::new(db),
                source,
                captured.as_nanos(),
                space.as_bytes(),
                None,
            )
        }
        [flag, db, from, to] if flag == "--delta" || flag == "--check-space" => {
            let id = |value: &std::ffi::OsStr| {
                value.to_str().and_then(|value| value.parse::<i64>().ok())
            };
            match id(from).zip(id(to)) {
                Some((from, to)) if from > 0 && to > 0 &&
                    (from < to || (flag == "--check-space" && from != to)) => {
                    if flag == "--check-space" {
                        check_indexed_space(Path::new(db), from, to)
                    } else {
                        write_delta(Path::new(db), from, to, &mut io::stdout().lock())
                    }
                }
                _ => Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE)),
            }
        }
        [flag, db, options @ ..] if flag == "--history" => {
            let mut after_id = None;
            let mut limit = None;
            let mut filter = None;
            let mut pairs = options.chunks_exact(2);
            for pair in &mut pairs {
                if filter.is_none() {
                    filter = match pair[0].to_str() {
                        Some("--file") => pair[1].to_str().and_then(file_identity),
                        Some("--volume") => pair[1]
                            .to_str()
                            .and_then(volume_identity)
                            .map(HistoryFilter::Volume),
                        _ => None,
                    };
                    if filter.is_some() {
                        continue;
                    }
                }
                let value = pair[1].to_str().and_then(|value| value.parse::<i64>().ok());
                match (pair[0].to_str(), value) {
                    (Some("--after-id"), Some(id)) if id >= 0 && after_id.is_none() => {
                        after_id = Some(id);
                    }
                    (Some("--limit"), Some(count)) if count > 0 && limit.is_none() => {
                        limit = Some(count);
                    }
                    _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE)),
                }
            }
            if !pairs.remainder().is_empty() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE));
            }
            write_history(
                Path::new(db),
                after_id.unwrap_or(0),
                limit,
                filter,
                &mut io::stdout().lock(),
            )
        }
        [flag, mount] if flag == "--io" => io::stdout()
            .lock()
            .write_all(&report(&open_target(mount)?, IO)?),
        [flag, path] if flag == "--summary" => {
            let space = report(&open_target(path)?, SPACE)?;
            writeln!(io::stdout().lock(), "{}", report_json(&space, true)?)
        }
        [path]
            if path != "--io"
                && path != "--summary"
                && path != "--record"
                && path != "--record-file"
                && path != "--record-series"
                && path != "--record-inventory"
                && path != "--record-offline-file"
                && path != "--record-offline-volume"
                && path != "--record-offline-inventory"
                && path != "--history"
                && path != "--delta" =>
        {
            io::stdout()
                .lock()
                .write_all(&report(&open_target(path)?, SPACE)?)
        }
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

    struct Scratch(std::path::PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn scratch() -> Scratch {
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
        Scratch(dir)
    }

    #[test]
    fn volume_collection_retries_across_checkpoint_changes() {
        let first = b"sequence=1\n".as_slice();
        let second = b"sequence=2\n".as_slice();
        let legacy_io = b"version=1\n".as_slice();
        for (reads, expected_io) in [
            (
                vec![(SPACE, first), (IO, second), (SPACE, second), (IO, second)],
                second,
            ),
            (
                vec![
                    (SPACE, first),
                    (IO, legacy_io),
                    (SPACE, second),
                    (SPACE, second),
                    (IO, legacy_io),
                    (SPACE, second),
                ],
                legacy_io,
            ),
        ] {
            let mut reads = reads.into_iter();
            let (space, counters) = sample_volume_reports(|name| {
                let (expected, value) = reads.next().unwrap();
                assert_eq!(name, expected);
                Ok(value.to_vec())
            })
            .unwrap();
            assert_eq!(space, second);
            assert_eq!(counters, expected_io);
            assert!(reads.next().is_none());
        }
    }

    #[test]
    fn volume_collection_rejects_counters_from_another_mount_at_the_same_sequence() {
        let first = b"sequence=1\nmount_id_hi=4\nmount_id_lo=5\n";
        let second = b"sequence=1\nmount_id_hi=4\nmount_id_lo=6\n";
        let mut samples = [first, second, second, second].into_iter();
        let (space, counters) = sample_volume_reports(|_| Ok(samples.next().unwrap().to_vec()))
            .unwrap();
        assert_eq!(space, second);
        assert_eq!(counters, second);
        assert!(samples.next().is_none());
    }

    #[test]
    fn volume_collection_rejects_missing_sequence_and_bounds_retries() {
        let error = sample_volume_reports(|name| {
            assert_eq!(name, SPACE);
            Ok(b"version=1\n".to_vec())
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);

        let mut reads = 0;
        let error = sample_volume_reports(|name| {
            reads += 1;
            Ok(if name == SPACE {
                b"sequence=1\n"
            } else {
                b"sequence=2\n"
            }
            .to_vec())
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(reads, 16);
    }

    #[test]
    fn series_requires_complete_stable_mount_identity() {
        let report = b"mount_id_hi=1\nmount_id_lo=2\n";
        assert_eq!(series_mount(report, None).unwrap(), [1, 2]);
        assert_eq!(series_mount(report, Some([1, 2])).unwrap(), [1, 2]);
        assert_eq!(
            series_mount(report, Some([1, 3])).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        for report in [b"".as_slice(), b"mount_id_hi=1\n", b"mount_id_hi=1\nmount_id_lo=wrong\n"] {
            assert_eq!(series_mount(report, None).unwrap_err().kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn persists_samples_and_full_unsigned_values() {
        let scratch = scratch();
        let db = scratch.0.join("history.sqlite");
        let label = Path::new(std::ffi::OsStr::from_bytes(b"/mount/quote'\xff"));
        let space = b"version=1\nlogical_bytes=4096\nmapped_bytes=4096\nstored_bytes=512\n\
                      allocated_bytes=4096\ngrowable_bytes=1048576\n\
                      volume_uuid_hi=1\nvolume_uuid_lo=18446744073709551615\n";
        let io = b"version=1\nmount_id_hi=18446744073709551614\nmount_id_lo=2\n\
                   read_bytes=18446744073709551615\n";
        save_sample(&db, label, 123, space, Some(io)).unwrap();
        save_sample(&db, label, 456, space, Some(io)).unwrap();
        assert!(save_sample(
            &db,
            label,
            789,
            space,
            Some(b"read_bytes=12\nread_bytes=34\n")
        )
        .is_err());

        let verify = format!(
            "CREATE TEMP TABLE valid (value INTEGER CHECK(value=2));
             INSERT INTO valid SELECT count(*) FROM compressfs_samples_v1
             WHERE captured_ns IN (123,456) AND mount_path={}
             AND json_extract(space_json, '$.logical_bytes')='4096'
             AND json_extract(space_json, '$.savings.payload_bytes')='3584'
             AND json_extract(space_json, '$.savings.payload_bps')='8750'
             AND json_extract(space_json, '$.savings.allocated_bytes')='0'
             AND json_extract(space_json, '$.growable_bytes')='1048576'
             AND json_extract(space_json, '$.volume_uuid_hi')='1'
             AND json_extract(space_json, '$.volume_uuid_lo')='18446744073709551615'
             AND json_extract(io_json, '$.mount_id_hi')='18446744073709551614'
             AND json_extract(io_json, '$.mount_id_lo')='2'
             AND json_extract(io_json, '$.read_bytes')='18446744073709551615';",
            sql_blob(label.as_os_str().as_bytes())
        );
        Database::open(&db, SQLITE_READONLY)
            .unwrap()
            .exec(&verify)
            .unwrap();

        save_sample(&db, Path::new("/file"), 789, space, None).unwrap();
        let mut exported = Vec::new();
        write_history(&db, 0, None, None, &mut exported).unwrap();
        let exported = std::str::from_utf8(&exported).unwrap();
        let rows: Vec<_> = exported.lines().collect();
        assert_eq!(rows.len(), 3);
        for (row, captured_ns) in rows.iter().zip([123, 456]) {
            assert!(row.contains(&format!(r#""captured_ns":"{captured_ns}""#)));
            assert!(row.contains(r#""mount_path_hex":"2f6d6f756e742f71756f746527ff""#));
            assert!(row.contains(r#""read_bytes":"18446744073709551615""#));
            assert!(row.contains(r#""space":{"version":"1""#));
        }
        assert!(rows[2].contains(r#""file_path_hex":"2f66696c65""#));
        assert!(rows[2].ends_with(r#","io":{}}"#));
        let mut incremental = Vec::new();
        write_history(&db, 2, None, None, &mut incremental).unwrap();
        assert_eq!(incremental, format!("{}\n", rows[2]).as_bytes());
        incremental.clear();
        write_history(&db, 3, None, None, &mut incremental).unwrap();
        assert!(incremental.is_empty());
        write_history(&db, 1, Some(1), None, &mut incremental).unwrap();
        assert_eq!(incremental, format!("{}\n", rows[1]).as_bytes());
        let missing = scratch.0.join("missing.sqlite");
        assert!(write_history(&missing, 0, None, None, &mut Vec::new()).is_err());
        assert!(!missing.exists());
    }

    #[test]
    fn inventory_insert_rolls_back_all_rows_on_error() {
        let scratch = scratch();
        let db = scratch.0.join("history.sqlite");
        let path = Path::new("/volume");
        save_sample(&db, path, 1, b"version=1\n", None).unwrap();
        let mut before = Vec::new();
        write_history(&db, 0, None, None, &mut before).unwrap();
        let samples = [(path, b"version=1\n".as_slice(), None), (path, b"malformed".as_slice(), None)];
        assert!(save_samples(&db, 2, samples).is_err());

        Database::open(&db, SQLITE_READWRITE_CREATE)
            .unwrap()
            .exec(
                "CREATE TRIGGER reject_blocked BEFORE INSERT ON compressfs_samples_v1
                 WHEN NEW.mount_path = CAST('/blocked' AS BLOB)
                 BEGIN SELECT RAISE(ABORT, 'sample rejected'); END;",
            )
            .unwrap();
        let valid = b"version=1\n".as_slice();
        let error = save_samples(&db, 3, [(path, valid, None), (Path::new("/blocked"), valid, None)])
            .unwrap_err();
        assert!(error.to_string().contains("sample rejected"));

        let mut after = Vec::new();
        write_history(&db, 0, None, None, &mut after).unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn full_database_rolls_back_inventory_and_allows_retry() {
        let scratch = scratch();
        let database = scratch.0.join("full.sqlite");
        let sample = b"version=1\n".as_slice();
        let path = Path::new("/volume");
        save_sample(&database, path, 1, sample, None).unwrap();
        let mut before = Vec::new();
        write_history(&database, 0, None, None, &mut before).unwrap();

        let db = Database::open(&database, SQLITE_READWRITE_CREATE).unwrap();
        // SQLite clamps the requested limit to the existing page count.
        db.exec("PRAGMA max_page_count=1;").unwrap();
        let oversized_path = "/".to_owned() + &"x".repeat(256 * 1024);
        let error = insert_samples(
            &db,
            2,
            [(path, sample, None), (Path::new(&oversized_path), sample, None)],
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        drop(db);

        let mut after = Vec::new();
        write_history(&database, 0, None, None, &mut after).unwrap();
        assert_eq!(before, after);
        save_samples(&database, 3, [(path, sample, None), (path, sample, None)]).unwrap();
        after.clear();
        write_history(&database, 1, None, None, &mut after).unwrap();
        assert_eq!(std::str::from_utf8(&after).unwrap().lines().count(), 2);
    }

    #[test]
    fn concurrent_collectors_publish_complete_inventory_batches() {
        const COLLECTORS: usize = 4;
        const BATCHES: usize = 8;

        let scratch = scratch();
        let database = scratch.0.join("concurrent.sqlite");
        let ready = std::sync::Barrier::new(COLLECTORS);
        std::thread::scope(|scope| {
            for collector in 0..COLLECTORS {
                let database = &database;
                let ready = &ready;
                scope.spawn(move || {
                    ready.wait();
                    for batch in 0..BATCHES {
                        let capture = (collector * BATCHES + batch + 1) as u128;
                        save_samples(
                            database,
                            capture,
                            [
                                (Path::new("/volume/first"), b"version=1\n".as_slice(), None),
                                (Path::new("/volume/second"), b"version=1\n".as_slice(), None),
                            ],
                        )
                        .unwrap();
                    }
                });
            }
        });

        // A capture identifies one batch in this fixture. Check that every
        // batch occupies two adjacent history IDs and preserves its row order.
        let db = Database::open(&database, SQLITE_READONLY).unwrap();
        let mut output = Vec::new();
        write_query_rows(
            &db,
            "SELECT CASE WHEN count(*)=2 AND max(id)=min(id)+1
                         AND min(mount_path)=CAST('/volume/first' AS BLOB)
                         AND max(mount_path)=CAST('/volume/second' AS BLOB)
                         AND min(id)=min(CASE WHEN mount_path=CAST('/volume/first' AS BLOB)
                                              THEN id END)
                    THEN captured_ns ELSE -1 END
             FROM compressfs_samples_v1 GROUP BY captured_ns ORDER BY captured_ns;",
            &mut output,
        )
        .unwrap();
        let expected: String = (1..=COLLECTORS * BATCHES)
            .map(|capture| format!("{capture}\n"))
            .collect();
        assert_eq!(output, expected.as_bytes());
    }

    #[test]
    fn volume_history_follows_uuid_across_mounts() {
        let scratch = scratch();
        let db = scratch.0.join("history.sqlite");
        let same: &[u8] = b"volume_uuid_hi=1\nvolume_uuid_lo=2\n";
        let other: &[u8] = b"volume_uuid_hi=1\nvolume_uuid_lo=3\n";
        for (id, path, report, io) in [
            (1, "/old-mount", same, Some(b"mount_id_lo=4\n".as_slice())),
            (
                2,
                "/another-volume",
                other,
                Some(b"mount_id_lo=5\n".as_slice()),
            ),
            (3, "/file", same, None),
            (4, "/new-mount", same, Some(b"mount_id_lo=6\n".as_slice())),
            (5, "/source", b"volume_uuid_hi=1\nvolume_uuid_lo=2\noffline=1\ninode_number=1\n".as_slice(), None),
            (6, "/source", b"volume_uuid_hi=1\nvolume_uuid_lo=2\noffline=1\ninode_number=2\n".as_slice(), None),
        ] {
            save_sample(&db, Path::new(path), id, report, io).unwrap();
        }
        let uuid = volume_identity("00000000-0000-0001-0000-000000000002").unwrap();
        assert_eq!(
            volume_identity("00000000000000010000000000000002"),
            Some(uuid)
        );
        let filter = Some(HistoryFilter::Volume(uuid));
        let mut output = Vec::new();
        write_history(&db, 0, None, filter, &mut output).unwrap();
        let rows: Vec<_> = std::str::from_utf8(&output).unwrap().lines().collect();
        assert_eq!(rows.len(), 3);
        assert!(rows[0].contains(r#""id":"1""#));
        assert!(rows[1].contains(r#""id":"4""#));
        assert!(rows[2].contains(r#""id":"5""#));
        assert!(rows[2].contains(r#""source_path_hex":"2f736f75726365""#));
        let mut paged = Vec::new();
        write_history(&db, 1, Some(1), filter, &mut paged).unwrap();
        assert_eq!(std::str::from_utf8(&paged).unwrap().trim_end(), rows[1]);
    }

    #[test]
    fn file_history_matches_live_and_offline_samples_by_indexed_inode() {
        let scratch = scratch();
        let db = scratch.0.join("history.sqlite");
        let identity = "volume_uuid_hi=1\nvolume_uuid_lo=18446744073709551615\ninode_number=9\n";
        for (id, path, format, identity) in [
            (1, "/old-name", "format=6\n", identity),
            (2, "/other-format", "format=4\n", identity),
            (3, "/new-name", "format=6\n", identity),
            (4, "/dev/partition", "offline=1\n", identity),
            (
                5,
                "/other-inode",
                "format=6\n",
                "volume_uuid_hi=1\nvolume_uuid_lo=18446744073709551615\ninode_number=10\n",
            ),
        ] {
            let report = format!("version=1\n{format}{identity}");
            save_sample(&db, Path::new(path), id, report.as_bytes(), None).unwrap();
        }
        let identity = file_identity("0000000000000001ffffffffffffffff:9");
        assert_eq!(
            file_identity("00000000-0000-0001-ffff-ffffffffffff:9"),
            identity
        );
        assert_eq!(
            identity,
            Some(HistoryFilter::File((1u128 << 64) | u128::from(u64::MAX), 9))
        );
        let mut output = Vec::new();
        write_history(&db, 1, Some(2), identity, &mut output).unwrap();
        let rows: Vec<_> = std::str::from_utf8(&output).unwrap().lines().collect();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].contains(r#""id":"3""#));
        assert!(rows[0].contains(r#""file_path_hex":"2f6e65772d6e616d65""#));
        assert!(rows[1].contains(r#""id":"4""#));
        assert!(rows[1].contains(r#""source_path_hex":"2f6465762f706172746974696f6e""#));
        let connection = Database::open(&db, SQLITE_READWRITE_CREATE).unwrap();
        connection
            .exec("DROP INDEX compressfs_file_history_v1")
            .unwrap();
        let mut legacy = Vec::new();
        write_history(&db, 1, Some(2), identity, &mut legacy).unwrap();
        assert_eq!(legacy, output);
        save_sample(
            &db,
            Path::new("/volume"),
            6,
            b"version=1\n",
            Some(b"version=1\n"),
        )
        .unwrap();
        connection
            .exec(
                "SELECT id FROM compressfs_samples_v1 INDEXED BY compressfs_file_history_v1
             WHERE io_json='{}'
               AND (json_extract(space_json, '$.format')='6'
                    OR json_extract(space_json, '$.offline')='1')",
            )
            .unwrap();
        let mut upgraded = Vec::new();
        write_history(&db, 1, Some(2), identity, &mut upgraded).unwrap();
        assert_eq!(upgraded, output);
        assert!(file_identity("0000000000000001ffffffffffffffff:1").is_none());
        assert!(file_identity("0000000000000001fffffffffffffff!:9").is_none());
    }

    #[test]
    fn savings_preserve_negative_overhead_and_full_unsigned_input() {
        let summary = report_json(
            b"mapped_bytes=1\nstored_bytes=1\nallocated_bytes=4096\n",
            true,
        )
        .unwrap();
        assert!(summary.contains(r#""allocated_bytes":"-4095","allocated_bps":"-40950000""#));
        let summary =
            report_json(b"mapped_bytes=18446744073709551615\nstored_bytes=1\n", true).unwrap();
        assert!(summary.contains(r#""payload_bytes":"18446744073709551614","payload_bps":"9999""#));
        let empty = report_json(b"mapped_bytes=0\nstored_bytes=0\n", true).unwrap();
        assert!(empty.contains(r#""savings":{"payload_bytes":"0"}"#));
        let unverified = report_json(b"logical_bytes=4096\n", true).unwrap();
        assert!(!unverified.contains("savings"));
    }

    #[test]
    fn indexed_space_totals_detect_double_counted_allocations() {
        let mut sample: BTreeMap<_, _> = [
            ("checkpoint_slot_bytes", 8192),
            ("metadata_allocated_bytes", 8192),
            ("allocated_bytes", 4096),
            ("retained_only_bytes", 4096),
            ("retained_metadata_bytes", 4096),
            ("retained_payload_bytes", 0),
            ("free_data_bytes", 8192),
            ("largest_free_data_range_bytes", 4096),
            ("free_data_ranges", 2),
            ("filesystem_bytes", 32768),
            ("logical_bytes", 8192),
            ("mapped_bytes", 4096),
            ("stored_bytes", 2048),
            ("orphan_inodes", 0),
            ("inodes", 2),
            ("orphan_allocated_bytes", 0),
        ].into_iter().map(|(key, value)| (key.to_owned(), value)).collect();
        assert!(check_space_totals(&sample).is_ok());
        sample.insert("retained_payload_bytes".into(), u64::MAX);
        assert_eq!(check_space_totals(&sample).unwrap_err().kind(), io::ErrorKind::InvalidData);
        sample.insert("retained_payload_bytes".into(), 0);
        sample.insert("allocated_bytes".into(), 8192);
        assert!(check_space_totals(&sample).is_err());
        sample.insert("allocated_bytes".into(), 4096);
        sample.insert("free_data_ranges".into(), 0);
        assert!(check_space_totals(&sample).is_err());
        sample.insert("free_data_ranges".into(), 2);
        sample.insert("logical_bytes".into(), 1024);
        assert!(check_space_totals(&sample).is_err());
    }

    #[test]
    fn delta_preserves_unsigned_counters_and_refuses_incompatible_samples() {
        let scratch = scratch();
        let db = scratch.0.join("delta.sqlite");
        let sample = |timestamp, counters: &[u8]| {
            save_sample(
                &db,
                Path::new("/volume"),
                timestamp,
                match timestamp {
                    1 => b"version=1\nlogical_bytes=0\nallocated_bytes=18446744073709551615\n",
                    2 => b"version=1\nlogical_bytes=18446744073709551615\nallocated_bytes=0\n",
                    _ => b"version=1\n",
                },
                Some(counters),
            )
            .unwrap();
        };
        sample(1, b"version=1\nmount_id_hi=18446744073709551615\nmount_id_lo=8\nread_bytes=1\ncheckpoint_slot_busy=1\nencode_workspace_bytes=8192\nsequence=2\n");
        sample(2, b"version=1\nmount_id_hi=18446744073709551615\nmount_id_lo=8\nread_bytes=18446744073709551615\ncheckpoint_slot_busy=0\nencode_workspace_bytes=4096\nsequence=5\n");
        sample(
            3,
            b"version=1\nmount_id_hi=18446744073709551615\nmount_id_lo=9\nread_bytes=2\n",
        );
        sample(
            4,
            b"version=1\nmount_id_hi=18446744073709551615\nmount_id_lo=8\nread_bytes=0\n",
        );
        save_sample(&db, Path::new("/file"), 5, b"version=1\n", None).unwrap();
        let mut result = Vec::new();
        write_delta(&db, 1, 2, &mut result).unwrap();
        assert_eq!(
            result,
            b"{\"from_id\":\"1\",\"to_id\":\"2\",\"io_delta\":{\"read_bytes\":\"18446744073709551614\"},\"space_delta\":{\"logical_bytes\":\"18446744073709551615\",\"allocated_bytes\":\"-18446744073709551615\"}}\n"
        );
        for to in [3, 4, 5, 6] {
            let mut result = Vec::new();
            assert!(write_delta(&db, 1, to, &mut result).is_err());
            assert!(result.is_empty());
        }
    }

    #[test]
    fn delta_rejects_out_of_order_captures_and_checkpoints() {
        let scratch = scratch();
        let db = scratch.0.join("order.sqlite");
        for (captured_ns, sequence) in [(20, 4), (10, 4), (30, 3), (40, 4)] {
            let counters = format!("version=1\nmount_id_hi=1\nmount_id_lo=2\nsequence={sequence}\n");
            save_sample(&db, Path::new("/volume"), captured_ns, b"version=1\n", Some(counters.as_bytes())).unwrap();
        }
        let mut output = Vec::new();
        for to in [2, 3] {
            assert_eq!(write_delta(&db, 1, to, &mut output).unwrap_err().kind(), io::ErrorKind::InvalidData);
            assert!(output.is_empty());
        }
        write_delta(&db, 1, 4, &mut output).unwrap();
        assert!(!output.is_empty());
    }

    #[test]
    fn delta_reports_backing_ratios_for_nonzero_user_bytes() {
        let scratch = scratch();
        let db = scratch.0.join("ratios.sqlite");
        for (timestamp, counters) in [
            (1, "read_bytes=0\nread_iter_bytes=0\nwrite_bytes=0\nindexed_write_committed_bytes=0\n"),
            (2, "read_bytes=18446744073709551615\nread_iter_bytes=1\nwrite_bytes=4506\nindexed_write_committed_bytes=4096\n"),
            (3, "read_bytes=18446744073709551615\nread_iter_bytes=4097\nwrite_bytes=4506\nindexed_write_committed_bytes=4096\n"),
        ] {
            let io = format!("version=1\nmount_id_hi=1\nmount_id_lo=2\n{counters}");
            save_sample(&db, Path::new("/volume"), timestamp, b"version=1\n", Some(io.as_bytes())).unwrap();
        }
        let mut result = Vec::new();
        write_delta(&db, 1, 2, &mut result).unwrap();
        assert!(std::str::from_utf8(&result).unwrap().contains(
            r#""backing_per_user_bps":{"read":"184467440737095516150000","indexed_write":"11000"}"#,
        ));
        result.clear();
        write_delta(&db, 2, 3, &mut result).unwrap();
        assert!(std::str::from_utf8(&result).unwrap().contains(
            r#""backing_per_user_bps":{"read":"0"}"#,
        ));
    }

    #[test]
    fn delta_reports_mean_operation_times_for_nonzero_counts() {
        let scratch = scratch();
        let db = scratch.0.join("timings.sqlite");
        for (timestamp, counters) in [
            (1, "read_ns=10\nread_windows=1\nflush_ns=2\nflush_calls=1\nwrite_ns=3\ndiscard_ns=5\ndiscard_calls=1\n"),
            (2, "read_ns=40\nread_windows=3\nflush_ns=2\nflush_calls=1\nwrite_ns=4\ndiscard_ns=26\ndiscard_calls=4\n"),
        ] {
            let io = format!("version=1\nmount_id_hi=1\nmount_id_lo=2\n{counters}");
            save_sample(&db, Path::new("/volume"), timestamp, b"version=1\n", Some(io.as_bytes())).unwrap();
        }
        let mut result = Vec::new();
        write_delta(&db, 1, 2, &mut result).unwrap();
        assert!(std::str::from_utf8(&result).unwrap().contains(
            r#""mean_operation_ns":{"read_window":"15","discard":"7"}"#,
        ));
    }

    #[test]
    fn simultaneous_collectors_create_one_complete_history() {
        const COLLECTORS: usize = 8;
        let scratch = scratch();
        let db = scratch.0.join("history.sqlite");
        let start = std::sync::Barrier::new(COLLECTORS);

        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..COLLECTORS)
                .map(|sample| {
                    let (db, start) = (&db, &start);
                    scope.spawn(move || {
                        start.wait();
                        save_sample(
                            db,
                            Path::new("/volume"),
                            sample as u128,
                            b"version=1\nlogical_bytes=4096\n",
                            Some(b"version=1\nread_buffer_hits=3\n"),
                        )
                    })
                })
                .collect();
            for worker in workers {
                worker.join().unwrap().unwrap();
            }
        });

        let mut exported = Vec::new();
        write_history(&db, 0, None, None, &mut exported).unwrap();
        let rows: Vec<_> = std::str::from_utf8(&exported).unwrap().lines().collect();
        assert_eq!(rows.len(), COLLECTORS);
        for (index, row) in rows.iter().enumerate() {
            assert!(row.starts_with(&format!(r#"{{"id":"{}","#, index + 1)));
            assert!(row.contains(r#""read_buffer_hits":"3""#));
        }
        for sample in 0..COLLECTORS {
            let timestamp = format!(r#""captured_ns":"{sample}""#);
            assert_eq!(
                rows.iter().filter(|row| row.contains(&timestamp)).count(),
                1
            );
        }
    }
}
