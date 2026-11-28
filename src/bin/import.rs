// SPDX-License-Identifier: GPL-2.0-only
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File, FileTimes, Metadata, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering::Relaxed};
use std::sync::{mpsc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

const USAGE: &str = "Usage: compressfs-import [--readers N] [--jobs N] [--buffer-mib N] [--skip-existing] [--pre-scan] [--quiet] [--] SOURCE_DIR DESTINATION_DIR";
const CFS_MAGIC: libc::c_long = 0x5a534643;
const MIB: usize = 1024 * 1024;
const CHUNK_BYTES: usize = 128 * 1024;
const DEFAULT_BATCH_BYTES: usize = 8 * CHUNK_BYTES;
const BATCH_PARAMETER: &str = "/sys/module/compressfs/parameters/indexed_write_batch_chunks";
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct Settings {
    readers: usize,
    writers: usize,
    buffer_bytes: usize,
    write_batch_bytes: usize,
    skip_existing: bool,
    pre_scan: bool,
    quiet: bool,
}

#[derive(Default)]
struct Progress {
    verbose: bool,
    terminal: bool,
    line: Mutex<String>,
    discovered: AtomicU64,
    copied: AtomicU64,
    skipped: AtomicU64,
    late_skipped: AtomicU64,
    directories_ready: AtomicU64,
    skipped_bytes: AtomicU64,
    plan: OnceLock<PlanProgress>,
    read: AtomicU64,
    written: AtomicU64,
    phase: AtomicU8,
}

struct PlanProgress {
    files: u64,
    bytes: u64,
    directories: u64,
    started: Instant,
}

impl PlanProgress {
    fn fraction(&self, paths: u64, bytes: u64) -> f64 {
        if paths >= self.files {
            1.0
        } else if self.bytes == 0 {
            paths as f64 / self.files as f64
        } else {
            (bytes as f64 / self.bytes as f64).min(0.999)
        }
    }

    fn status(&self, paths: u64, bytes: u64) -> String {
        let fraction = self.fraction(paths, bytes);
        let seconds = self.started.elapsed().as_secs_f64() * (1.0 - fraction) / fraction;
        let eta = if fraction == 0.0 || seconds >= u64::MAX as f64 {
            "--".to_string()
        } else {
            let seconds = seconds.ceil() as u64;
            format!(
                "{}:{:02}:{:02}",
                seconds / 3600,
                seconds / 60 % 60,
                seconds % 60
            )
        };
        let remaining = self.bytes.saturating_sub(bytes);
        let size = if remaining >= 1024 * MIB as u64 {
            format!("{:.2}GiB", remaining as f64 / (1024 * MIB) as f64)
        } else if remaining >= MIB as u64 {
            format!("{:.2}MiB", remaining as f64 / MIB as f64)
        } else {
            format!("{remaining}B")
        };
        format!(
            "{:.1}% {paths}/{} {size} left ETA {eta}",
            fraction * 100.0,
            self.files
        )
    }
}

impl Progress {
    const SCANNING: u8 = 0;
    const COPYING: u8 = 1;
    const METADATA: u8 = 2;
    const SYNCING: u8 = 3;
    const PRE_SCAN: u8 = 4;

    fn new(quiet: bool, pre_scan: bool) -> Self {
        Self {
            verbose: !quiet,
            terminal: !quiet
                && io::stderr().is_terminal()
                && std::env::var_os("TERM").is_none_or(|term| term != "dumb"),
            phase: AtomicU8::new(if pre_scan {
                Self::PRE_SCAN
            } else {
                Self::SCANNING
            }),
            ..Self::default()
        }
    }

    fn copying(&self, path: &Path) {
        if !self.verbose {
            return;
        }
        let line = self.line.lock().unwrap();
        let mut out = io::stderr().lock();
        if self.terminal {
            let _ = write!(out, "\r\x1b[2K");
        }
        // Debug formatting escapes control characters in filenames.
        let _ = writeln!(out, "Copying {path:?}");
        if self.terminal {
            let _ = write!(out, "{line}");
        }
    }

    fn refresh(&self, frame: usize, read_rate: f64, write_rate: f64) {
        let mut line = self.line.lock().unwrap();
        let phase = self.phase.load(Relaxed);
        let discovered = self.discovered.load(Relaxed);
        let copied = self.copied.load(Relaxed);
        let skipped = self.skipped.load(Relaxed);
        let done = copied.saturating_add(skipped);
        let planned_done = copied.saturating_add(self.late_skipped.load(Relaxed));
        let settled_bytes = self
            .written
            .load(Relaxed)
            .saturating_add(self.skipped_bytes.load(Relaxed));
        let plan = self.plan.get();
        let mut bar = [b'.'; 10];
        let label = match phase {
            Self::PRE_SCAN => {
                bar[frame % 10] = b'>';
                "Pre-scan"
            }
            Self::SCANNING => {
                bar[frame % 10] = b'>';
                "Scan+copy"
            }
            Self::COPYING => {
                let filled = if let Some(plan) = plan {
                    (10.0 * plan.fraction(planned_done, settled_bytes)) as usize
                } else if discovered == 0 {
                    10
                } else {
                    (done.saturating_mul(10) / discovered).min(10) as usize
                };
                bar[..filled].fill(b'=');
                "Copy"
            }
            Self::METADATA => {
                bar.fill(b'=');
                "Metadata"
            }
            _ => {
                bar.fill(b'=');
                "Sync"
            }
        };
        let bar = std::str::from_utf8(&bar).unwrap();
        let status = if let Some(plan) = plan.filter(|_| phase == Self::COPYING) {
            let ready = self.directories_ready.load(Relaxed);
            let directories = if ready < plan.directories {
                format!(" D{ready}/{}", plan.directories)
            } else {
                String::new()
            };
            format!(
                "[{bar}] {}{directories} R{read_rate:.2} W{write_rate:.2} MiB/s",
                plan.status(planned_done, settled_bytes)
            )
        } else {
            format!("[{bar}] {label} {done}/{discovered} ({skipped} skipped) R{read_rate:.2} W{write_rate:.2} MiB/s")
        };
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        let width = if unsafe { libc::ioctl(libc::STDERR_FILENO, libc::TIOCGWINSZ, &mut size) } == 0
            && size.ws_col > 0
        {
            usize::from(size.ws_col - 1)
        } else {
            79
        };
        // All status characters are ASCII. Keep the line from wrapping.
        line.clear();
        line.push_str(&status[..status.len().min(width)]);
        let _ = write!(io::stderr().lock(), "\r\x1b[2K{line}");
    }

    fn display(&self, stop: mpsc::Receiver<()>) {
        let mut previous = (Instant::now(), 0, 0);
        let mut frame = 0;
        self.refresh(frame, 0.0, 0.0);
        while let Err(mpsc::RecvTimeoutError::Timeout) = stop.recv_timeout(Duration::from_secs(1)) {
            let current = (
                Instant::now(),
                self.read.load(Relaxed),
                self.written.load(Relaxed),
            );
            let divisor = current.0.duration_since(previous.0).as_secs_f64() * MIB as f64;
            frame += 1;
            self.refresh(
                frame,
                (current.1 - previous.1) as f64 / divisor,
                (current.2 - previous.2) as f64 / divisor,
            );
            previous = current;
        }
        let _ = write!(io::stderr().lock(), "\r\x1b[2K");
    }
}

struct Entry {
    source: PathBuf,
    target: PathBuf,
    planned_bytes: Option<u64>,
}

struct Temporary(PathBuf);

impl Drop for Temporary {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.0);
        }
    }
}

fn temporary_file(target: &Path) -> io::Result<(Temporary, File)> {
    loop {
        let sequence = NEXT_TEMP.fetch_add(1, Relaxed);
        let path = target.with_file_name(format!(".cfs-import-{}-{sequence}", std::process::id()));
        if path == target {
            continue;
        }
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => return Ok((Temporary(path), file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

fn proc_fd_directory() -> Option<File> {
    let directory = File::open("/proc/self/fd").ok()?;
    // SAFETY: fstatfs writes into a live, suitably aligned output.
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(directory.as_raw_fd(), &mut stat) } != 0
        || stat.f_type != libc::PROC_SUPER_MAGIC
    {
        return None;
    }
    Some(directory)
}

fn open_staging_file(target: &Path, anonymous: bool, mode: u32) -> io::Result<(Option<Temporary>, File)> {
    if anonymous {
        let parent = target.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let path = CString::new(parent.as_os_str().as_bytes())?;
        // SAFETY: The path is NUL terminated and open returns an owned fd.
        let fd = unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_TMPFILE | libc::O_WRONLY | libc::O_CLOEXEC,
                mode,
            )
        };
        if fd >= 0 {
            // SAFETY: A successful open transfers the descriptor to this File.
            return Ok((None, unsafe { File::from_raw_fd(fd) }));
        }
        let error = io::Error::last_os_error();
        if !matches!(
            error.raw_os_error(),
            Some(libc::EOPNOTSUPP | libc::EINVAL | libc::EISDIR)
        ) {
            return Err(error);
        }
    }
    temporary_file(target).map(|(name, file)| (Some(name), file))
}

fn restore_metadata(file: &File, metadata: &Metadata) -> io::Result<()> {
    let mode = metadata.permissions().mode() & 0o7777;
    if file.metadata()?.permissions().mode() & 0o7777 != mode {
        file.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    file.set_times(
        FileTimes::new()
            .set_accessed(metadata.accessed()?)
            .set_modified(metadata.modified()?),
    )
}

struct Budget {
    remaining: Mutex<usize>,
    released: Condvar,
    capacity: usize,
}

struct Reservation<'a> {
    budget: &'a Budget,
    bytes: usize,
}

impl Budget {
    fn reserve(&self, bytes: usize) -> Reservation<'_> {
        let remaining = self.remaining.lock().unwrap();
        let mut remaining = self
            .released
            .wait_while(remaining, |left| *left < bytes)
            .unwrap();
        *remaining -= bytes;
        Reservation {
            budget: self,
            bytes,
        }
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        *self.budget.remaining.lock().unwrap() += self.bytes;
        self.budget.released.notify_all();
    }
}

struct Staged<'a> {
    data: Vec<u8>,
    metadata: Metadata,
    _reservation: Reservation<'a>,
}

fn open_source(path: &Path) -> io::Result<(File, Metadata)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other("source is no longer a regular file"));
    }
    Ok((file, metadata))
}

fn verify_source(file: &File, before: &Metadata) -> io::Result<()> {
    let after = file.metadata()?;
    // libzstdio can update backing atime explicitly on read, advancing ctime.
    if after.len() != before.len() || after.modified()? != before.modified()? {
        return Err(io::Error::other("source changed during import"));
    }
    Ok(())
}

fn read_batch(file: &mut File, mut buffer: &mut [u8], progress: &Progress) -> io::Result<()> {
    while !buffer.is_empty() {
        match file.read(buffer) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
            Ok(count) => {
                progress.read.fetch_add(count as u64, Relaxed);
                buffer = &mut buffer[count..];
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn stage<'a>(
    path: &Path,
    metadata: &Metadata,
    budget: &'a Budget,
    progress: &Progress,
) -> io::Result<Option<Staged<'a>>> {
    let Ok(size) = usize::try_from(metadata.len()) else {
        return Ok(None);
    };
    if size > budget.capacity {
        return Ok(None);
    }
    let reservation = budget.reserve(size);
    let (mut file, metadata) = open_source(path)?;
    if metadata.len() != size as u64 {
        return Err(io::Error::other("source changed before staging"));
    }
    let mut data = Vec::new();
    data.try_reserve_exact(size).map_err(io::Error::other)?;
    data.resize(size, 0);
    for batch in data.chunks_mut(MIB) {
        read_batch(&mut file, batch, progress)?;
    }
    verify_source(&file, &metadata)?;
    Ok(Some(Staged {
        data,
        metadata,
        _reservation: reservation,
    }))
}

fn stream_file(
    entry: &Entry,
    target: &mut File,
    buffer: &mut [u8],
    progress: &Progress,
) -> io::Result<Metadata> {
    let (mut file, metadata) = open_source(&entry.source)?;
    if entry
        .planned_bytes
        .is_some_and(|bytes| bytes != metadata.len())
    {
        return Err(io::Error::other("source size changed after pre-scan"));
    }
    let mut remaining = metadata.len();
    while remaining != 0 {
        let len = remaining.min(buffer.len() as u64) as usize;
        read_batch(&mut file, &mut buffer[..len], progress)?;
        target.write_all(&buffer[..len])?;
        progress.written.fetch_add(len as u64, Relaxed);
        remaining -= len as u64;
    }
    verify_source(&file, &metadata)?;
    Ok(metadata)
}

fn copy_file(
    entry: &Entry,
    staged: Option<Staged<'_>>,
    buffer: &mut Vec<u8>,
    progress: &Progress,
    batch_bytes: usize,
    fd_directory: Option<&File>,
) -> io::Result<u64> {
    // An unnamed inode can start with the ordinary source permissions.
    // Apply special bits and any permissions masked by creation at the end.
    let mode = staged.as_ref().map_or(0o600, |staged| staged.metadata.mode() & 0o777);
    let (temp, mut target) = open_staging_file(&entry.target, fd_directory.is_some(), mode)?;
    let metadata = if let Some(staged) = staged {
        for batch in staged.data.chunks(batch_bytes) {
            target.write_all(batch)?;
            progress.written.fetch_add(batch.len() as u64, Relaxed);
        }
        staged.metadata
    } else {
        buffer.resize(batch_bytes, 0);
        stream_file(entry, &mut target, buffer, progress)?
    };
    restore_metadata(&target, &metadata)?;
    let to = CString::new(entry.target.as_os_str().as_bytes())?;
    if let Some(mut temp) = temp {
        let from = CString::new(temp.0.as_os_str().as_bytes())?;
        // SAFETY: Both paths are NUL terminated and live through the call.
        if unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        temp.0.clear();
    } else {
        let directory = fd_directory.ok_or(io::ErrorKind::Unsupported)?;
        let fd_path = CString::new(target.as_raw_fd().to_string())?;
        // SAFETY: The owned descriptor stays open and both paths are NUL terminated.
        if unsafe {
            libc::linkat(
                directory.as_raw_fd(),
                fd_path.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::AT_SYMLINK_FOLLOW,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(metadata.len())
}

fn copy_symlink(entry: &Entry, link: PathBuf, metadata: &Metadata) -> io::Result<()> {
    let destination = CString::new(entry.target.as_os_str().as_bytes())?;
    let times = [
        libc::timespec {
            tv_sec: metadata.atime(),
            tv_nsec: metadata.atime_nsec(),
        },
        libc::timespec {
            tv_sec: metadata.mtime(),
            tv_nsec: metadata.mtime_nsec(),
        },
    ];
    symlink(link, &entry.target)?;
    if unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            destination.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        let error = io::Error::last_os_error();
        let _ = fs::remove_file(&entry.target);
        return Err(error);
    }
    Ok(())
}

fn destination_metadata(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn create_directory(
    entry: &Entry,
    skip_existing: bool,
    directories: &mut Vec<(PathBuf, Metadata)>,
) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(&entry.target) {
        Ok(()) => directories.push((entry.target.clone(), fs::symlink_metadata(&entry.source)?)),
        Err(error)
            if skip_existing
                && error.kind() == io::ErrorKind::AlreadyExists
                && fs::symlink_metadata(&entry.target).is_ok_and(|metadata| metadata.is_dir()) => {}
        Err(error) => return Err(format!("{}: {error}", entry.target.display()).into()),
    }
    Ok(())
}

fn walk(
    source: &Path,
    target: &Path,
    stopped: &AtomicBool,
    mut visit: impl FnMut(Entry, fs::FileType, bool) -> Result<bool>,
) -> Result<()> {
    let mut stack = vec![(fs::read_dir(source)?, target.to_owned(), true)];
    while let Some((children, parent, parent_exists)) = stack.last_mut() {
        if stopped.load(Relaxed) {
            break;
        }
        let Some(child) = children.next() else {
            stack.pop();
            continue;
        };
        let child = child?;
        let kind = child.file_type()?;
        let entry = Entry {
            source: child.path(),
            target: parent.join(child.file_name()),
            planned_bytes: None,
        };
        if kind.is_dir() {
            let children = fs::read_dir(&entry.source)
                .map_err(|error| format!("{}: {error}", entry.source.display()))?;
            let target = entry.target.clone();
            let exists = visit(entry, kind, *parent_exists)?;
            stack.push((children, target, exists));
        } else if kind.is_file() || kind.is_symlink() {
            visit(entry, kind, *parent_exists)?;
        } else {
            return Err(format!("{}: unsupported file type", entry.source.display()).into());
        }
    }
    Ok(())
}

enum ManifestEntry {
    Directory(Entry),
    File(Entry),
}

#[derive(Default)]
struct Manifest {
    entries: Vec<ManifestEntry>,
    files: u64,
    directories: u64,
    bytes: u64,
}

fn scan(
    source: &Path,
    target: &Path,
    settings: &Settings,
    progress: &Progress,
) -> Result<Manifest> {
    let mut manifest = Manifest::default();
    walk(
        source,
        target,
        &AtomicBool::new(false),
        |mut entry, kind, parent_exists| {
            // A directory absent at scan time has no descendants to look up.
            // The copy phase still checks for names created after the scan.
            let existing = if parent_exists {
                destination_metadata(&entry.target)
                    .map_err(|error| format!("{}: {error}", entry.target.display()))?
            } else {
                None
            };
            let exists = existing.is_some();
            if kind.is_dir() {
                if existing.is_some_and(|metadata| !settings.skip_existing || !metadata.is_dir()) {
                    return Err(
                        format!("{}: destination already exists", entry.target.display()).into(),
                    );
                }
                manifest.directories += 1;
                manifest.entries.push(ManifestEntry::Directory(entry));
            } else {
                progress.discovered.fetch_add(1, Relaxed);
                if existing.is_some() {
                    if !settings.skip_existing {
                        return Err(format!(
                            "{}: destination already exists",
                            entry.target.display()
                        )
                        .into());
                    }
                    progress.skipped.fetch_add(1, Relaxed);
                } else {
                    let bytes = if kind.is_file() {
                        fs::symlink_metadata(&entry.source)?.len()
                    } else {
                        0
                    };
                    manifest.bytes = manifest
                        .bytes
                        .checked_add(bytes)
                        .ok_or("logical byte total overflow")?;
                    entry.planned_bytes = Some(bytes);
                    manifest.files += 1;
                    manifest.entries.push(ManifestEntry::File(entry));
                }
            }
            Ok(exists)
        },
    )?;
    Ok(manifest)
}

fn show_plan(manifest: &Manifest, progress: &Progress) {
    if !progress.verbose {
        return;
    }
    let mut line = progress.line.lock().unwrap();
    let mut out = io::stderr().lock();
    if progress.terminal {
        let _ = write!(out, "\r\x1b[2K");
        line.clear();
    }
    let skipped = progress.skipped.load(Relaxed);
    let _ = writeln!(out, "Pre-scan complete. {} files and symlinks to copy, {} logical bytes remaining, {skipped} existing paths skipped.",
        manifest.files, manifest.bytes);
}

fn note_skip(progress: &Progress, planned_bytes: Option<u64>) {
    progress.skipped.fetch_add(1, Relaxed);
    if let Some(bytes) = planned_bytes {
        progress.skipped_bytes.fetch_add(bytes, Relaxed);
        progress.late_skipped.fetch_add(1, Relaxed);
    }
}

enum Payload<'a> {
    File(Option<Staged<'a>>),
    Symlink(PathBuf, Metadata),
}

fn prepare<'a>(entry: &Entry, budget: &'a Budget, progress: &Progress) -> io::Result<Payload<'a>> {
    let metadata = fs::symlink_metadata(&entry.source)?;
    if entry.planned_bytes.is_some_and(|bytes| {
        bytes
            != if metadata.is_file() {
                metadata.len()
            } else {
                0
            }
    }) {
        return Err(io::Error::other("source size changed after pre-scan"));
    }
    if metadata.is_symlink() {
        Ok(Payload::Symlink(fs::read_link(&entry.source)?, metadata))
    } else if metadata.is_file() {
        stage(&entry.source, &metadata, budget, progress).map(Payload::File)
    } else {
        Err(io::Error::other("unsupported source file type"))
    }
}

fn import(
    source: &Path,
    target: &Path,
    settings: &Settings,
    progress: &Progress,
) -> Result<(u64, u64, u64)> {
    let fd_directory = proc_fd_directory();
    let manifest = if settings.pre_scan {
        let manifest = scan(source, target, settings, progress)?;
        let _ = progress.plan.set(PlanProgress {
            files: manifest.files,
            bytes: manifest.bytes,
            directories: manifest.directories,
            started: Instant::now(),
        });
        progress.phase.store(Progress::COPYING, Relaxed);
        show_plan(&manifest, progress);
        Some(manifest)
    } else {
        None
    };
    let budget = Budget {
        remaining: Mutex::new(settings.buffer_bytes),
        released: Condvar::new(),
        capacity: settings.buffer_bytes,
    };
    let (to_read, read_queue) = mpsc::sync_channel::<Entry>(settings.readers * 4);
    let (to_write, write_queue) = mpsc::sync_channel::<(Entry, Payload<'_>)>(8192);
    let read_queue = Mutex::new(read_queue);
    let write_queue = Mutex::new(write_queue);
    let stopped = AtomicBool::new(false);
    let failure = Mutex::new(None);
    let report = |entry: &Entry, error: io::Error| {
        stopped.store(true, Relaxed);
        failure.lock().unwrap().get_or_insert_with(|| {
            format!(
                "{} -> {}: {error}",
                entry.source.display(),
                entry.target.display()
            )
        });
    };

    let mut directories = Vec::new();
    let (entries, bytes) = std::thread::scope(|scope| -> Result<(u64, u64)> {
        // Close both queues before joining if thread creation fails.
        let (to_read, to_write) = (to_read, to_write);
        let mut writers = Vec::new();
        for _ in 0..settings.writers {
            writers.push(std::thread::Builder::new().spawn_scoped(scope, || {
                let mut buffer = Vec::new();
                let mut totals = (0, 0);
                loop {
                    let next = write_queue.lock().unwrap().recv();
                    let Ok((entry, payload)) = next else { break };
                    // Drain after failure so blocked producers can release their reservations.
                    if stopped.load(Relaxed) {
                        continue;
                    }
                    progress.copying(&entry.source);
                    let result = match payload {
                        Payload::File(staged) => copy_file(
                            &entry,
                            staged,
                            &mut buffer,
                            progress,
                            settings.write_batch_bytes,
                            fd_directory.as_ref(),
                        ),
                        Payload::Symlink(link, metadata) => {
                            copy_symlink(&entry, link, &metadata).map(|()| 0)
                        }
                    };
                    match result {
                        Ok(bytes) => {
                            progress.copied.fetch_add(1, Relaxed);
                            totals.0 += 1;
                            totals.1 += bytes;
                        }
                        Err(error)
                            if settings.skip_existing
                                && error.kind() == io::ErrorKind::AlreadyExists =>
                        {
                            // Publication failed because the name appeared after the data write.
                            note_skip(progress, entry.planned_bytes.map(|_| 0));
                        }
                        Err(error) => report(&entry, error),
                    }
                }
                totals
            })?);
        }
        for _ in 0..settings.readers {
            let (send, receive, stopped, budget, report) =
                (to_write.clone(), &read_queue, &stopped, &budget, &report);
            std::thread::Builder::new().spawn_scoped(scope, move || loop {
                let next = receive.lock().unwrap().recv();
                let Ok(entry) = next else { break };
                if stopped.load(Relaxed) {
                    continue;
                }
                if settings.skip_existing {
                    match fs::symlink_metadata(&entry.target) {
                        Ok(_) => {
                            note_skip(progress, entry.planned_bytes);
                            continue;
                        }
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => {
                            report(&entry, error);
                            continue;
                        }
                    }
                }
                match prepare(&entry, budget, progress) {
                    Ok(payload) => {
                        if send.send((entry, payload)).is_err() {
                            break;
                        }
                    }
                    Err(error) => report(&entry, error),
                }
            })?;
        }
        drop(to_write);
        let walked = (|| -> Result<()> {
            if let Some(manifest) = manifest {
                for entry in manifest.entries {
                    if stopped.load(Relaxed) {
                        break;
                    }
                    match entry {
                        ManifestEntry::Directory(entry) => {
                            create_directory(&entry, settings.skip_existing, &mut directories)?;
                            progress.directories_ready.fetch_add(1, Relaxed);
                        }
                        ManifestEntry::File(entry) => to_read.send(entry)?,
                    }
                }
            } else {
                walk(source, target, &stopped, |entry, kind, _| {
                    if kind.is_dir() {
                        create_directory(&entry, settings.skip_existing, &mut directories)?;
                    } else {
                        progress.discovered.fetch_add(1, Relaxed);
                        to_read.send(entry)?;
                    }
                    Ok(true)
                })?;
            }
            Ok(())
        })();
        progress.phase.store(Progress::COPYING, Relaxed);
        if walked.is_err() {
            stopped.store(true, Relaxed);
        }
        drop(to_read);
        let mut totals = (0, 0);
        for writer in writers {
            let (entries, bytes) = writer.join().unwrap();
            totals.0 += entries;
            totals.1 += bytes;
        }
        walked?;
        if let Some(error) = failure.lock().unwrap().take() {
            return Err(error.into());
        }
        Ok(totals)
    })?;
    progress.phase.store(Progress::METADATA, Relaxed);
    for (path, metadata) in directories.into_iter().rev() {
        File::open(&path)
            .and_then(|file| restore_metadata(&file, &metadata))
            .map_err(|error| format!("{}: {error}", path.display()))?;
    }
    Ok((entries, bytes, progress.skipped.load(Relaxed)))
}

fn number(args: &mut impl Iterator<Item = OsString>, option: &str, max: usize) -> Result<usize> {
    args.next()
        .as_deref()
        .and_then(OsStr::to_str)
        .and_then(|arg| arg.parse().ok())
        .filter(|value| (1..=max).contains(value))
        .ok_or_else(|| format!("{option} requires an integer from 1 to {max}").into())
}

fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Option<(Settings, PathBuf, PathBuf)>> {
    let mut settings = Settings {
        readers: std::thread::available_parallelism().map_or(8, |count| count.get().min(16)),
        writers: 2,
        buffer_bytes: 1024 * MIB,
        write_batch_bytes: DEFAULT_BATCH_BYTES,
        skip_existing: false,
        pre_scan: false,
        quiet: false,
    };
    let mut paths = Vec::new();
    let mut options = true;
    while let Some(arg) = args.next() {
        let option = arg.to_str();
        match option.filter(|_| options) {
            Some("--") => options = false,
            Some("--help" | "-h") => {
                println!("{USAGE}\n\nCopy a directory's contents into a writable CompressFS directory.\n--readers N     Source reader threads, 1–64 (default: up to 16).\n--jobs N        Destination writer threads, 1–64 (default: 2).\n--buffer-mib N  Read-ahead limit in MiB (default: 1024).\n--skip-existing Descend into existing directories and skip existing leaf paths.\n--pre-scan      Inventory the remaining paths and show a byte-based ETA.\n--quiet         Suppress filenames and live status.");
                return Ok(None);
            }
            Some("--pre-scan") => settings.pre_scan = true,
            Some("--quiet") => settings.quiet = true,
            Some("--skip-existing") => settings.skip_existing = true,
            Some("--readers") => settings.readers = number(&mut args, "--readers", 64)?,
            Some("--jobs") => settings.writers = number(&mut args, "--jobs", 64)?,
            Some("--buffer-mib") => {
                settings.buffer_bytes =
                    number(&mut args, "--buffer-mib", isize::MAX as usize / MIB)? * MIB;
            }
            _ if options && arg.as_bytes().starts_with(b"-") => {
                return Err(format!("unknown option {:?}\n{USAGE}", arg).into());
            }
            _ => paths.push(PathBuf::from(arg)),
        }
    }
    let [source, target] = paths.try_into().map_err(|_| USAGE)?;
    Ok(Some((settings, source, target)))
}

fn configured_write_batch() -> Result<usize> {
    match fs::read_to_string(BATCH_PARAMETER) {
        Ok(value) => value
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|chunks| (1..=64).contains(chunks))
            .map(|chunks| chunks * CHUNK_BYTES)
            .ok_or_else(|| format!("invalid write batch in {BATCH_PARAMETER}").into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(DEFAULT_BATCH_BYTES),
        Err(error) => Err(format!("{BATCH_PARAMETER}: {error}").into()),
    }
}

fn run() -> Result<()> {
    let Some((mut settings, source, target)) = parse(std::env::args_os().skip(1))? else {
        return Ok(());
    };
    let source = source
        .canonicalize()
        .map_err(|error| format!("{}: {error}", source.display()))?;
    let target = target
        .canonicalize()
        .map_err(|error| format!("{}: {error}", target.display()))?;
    if !source.is_dir() || !target.is_dir() {
        return Err("source and destination must be existing directories".into());
    }
    if source.starts_with(&target) || target.starts_with(&source) {
        return Err("source and destination must be disjoint directories".into());
    }
    let mount = File::open(&target)?;
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(mount.as_raw_fd(), &mut stat) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    if stat.f_type != CFS_MAGIC {
        return Err(format!("{} is outside a CompressFS mount", target.display()).into());
    }
    let mut flags: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatvfs(mount.as_raw_fd(), &mut flags) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    if flags.f_flag & libc::ST_RDONLY != 0 {
        return Err(format!("{} is on a read-only mount", target.display()).into());
    }
    settings.write_batch_bytes = configured_write_batch()?;
    let start = Instant::now();
    let progress = Progress::new(settings.quiet, settings.pre_scan);
    let (entries, bytes, skipped) = std::thread::scope(|scope| -> Result<_> {
        let (stop, signal) = mpsc::channel();
        if progress.terminal {
            let progress = &progress;
            std::thread::Builder::new().spawn_scoped(scope, move || progress.display(signal))?;
        }
        let totals = import(&source, &target, &settings, &progress)?;
        progress.phase.store(Progress::SYNCING, Relaxed);
        if unsafe { libc::syncfs(mount.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        drop(stop);
        Ok(totals)
    })?;
    let seconds = start.elapsed().as_secs_f64();
    println!(
        "Imported {entries} files and symlinks, {bytes} logical bytes in {seconds:.2} s ({:.2} MiB/s). Skipped {skipped} existing paths.",
        bytes as f64 / MIB as f64 / seconds
    );
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("compressfs-import: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let mut template = CString::new(
                std::env::temp_dir()
                    .join("compressfs-import.XXXXXX")
                    .as_os_str()
                    .as_bytes(),
            )
            .unwrap()
            .into_bytes_with_nul();
            assert!(!unsafe { libc::mkdtemp(template.as_mut_ptr().cast()) }.is_null());
            template.pop();
            Self(PathBuf::from(OsString::from_vec(template)))
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn source_access_time_updates_do_not_abort_import() {
        let fixture = Fixture::new();
        let path = fixture.0.join("source");
        fs::write(&path, b"data").unwrap();
        let (file, before) = open_source(&path).unwrap();

        // Match libzstdio's explicit access-time update.
        file.set_times(FileTimes::new().set_accessed(std::time::UNIX_EPOCH))
            .unwrap();
        assert_eq!(
            file.metadata().unwrap().accessed().unwrap(),
            std::time::UNIX_EPOCH
        );
        verify_source(&file, &before).unwrap();

        let later = before.modified().unwrap() + std::time::Duration::from_secs(2);
        file.set_modified(later).unwrap();
        assert!(verify_source(&file, &before).is_err());
    }

    #[test]
    fn imports_nested_entries_under_memory_pressure() {
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        let target = fixture.0.join("target");
        fs::create_dir_all(source.join("nested")).unwrap();
        fs::create_dir(&target).unwrap();
        let data = vec![42; MIB * 2 + 100];
        fs::write(source.join("large"), &data).unwrap();
        symlink("../large", source.join("nested/link")).unwrap();
        fs::write(source.join("empty"), []).unwrap();
        let small = vec![99; MIB / 2 + 1];
        for index in 0..8 {
            fs::write(source.join("nested").join(index.to_string()), &small).unwrap();
        }
        let odd = OsString::from_vec(vec![b'a', 255]);
        fs::write(source.join(&odd), b"odd").unwrap();
        let input = source.join("nested/0");
        fs::set_permissions(&input, fs::Permissions::from_mode(0o751)).unwrap();
        File::open(&input)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();

        let settings = Settings {
            readers: 4,
            writers: 2,
            buffer_bytes: MIB,
            write_batch_bytes: DEFAULT_BATCH_BYTES,
            skip_existing: false,
            pre_scan: false,
            quiet: false,
        };
        assert_eq!(
            import(&source, &target, &settings, &Progress::default()).unwrap(),
            (12, (data.len() + small.len() * 8 + 3) as u64, 0)
        );
        assert_eq!(fs::read(target.join("large")).unwrap(), data);
        assert_eq!(
            fs::read_link(target.join("nested/link")).unwrap(),
            Path::new("../large")
        );
        assert!(fs::read(target.join("empty")).unwrap().is_empty());
        assert_eq!(fs::read(target.join(odd)).unwrap(), b"odd");
        for index in 0..8 {
            assert_eq!(
                fs::read(target.join("nested").join(index.to_string())).unwrap(),
                small
            );
        }
        let copied = fs::metadata(target.join("nested/0")).unwrap();
        assert_eq!(copied.permissions().mode() & 0o777, 0o751);
        assert_eq!(copied.modified().unwrap(), std::time::UNIX_EPOCH);
    }

    #[test]
    fn skip_existing_merges_directories_and_keeps_existing_leaf_paths() {
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        let target = fixture.0.join("target");
        fs::create_dir_all(source.join("lean")).unwrap();
        let existing = target.join("lean");
        fs::create_dir_all(&existing).unwrap();
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o750)).unwrap();
        fs::write(source.join("lean/copied"), b"source contents").unwrap();
        fs::write(source.join("lean/missing"), b"new").unwrap();
        fs::write(source.join("lean/link"), b"source file").unwrap();
        fs::write(existing.join("copied"), b"existing").unwrap();
        symlink("does-not-exist", existing.join("link")).unwrap();

        let settings = Settings {
            readers: 4,
            writers: 2,
            buffer_bytes: MIB,
            write_batch_bytes: DEFAULT_BATCH_BYTES,
            skip_existing: true,
            pre_scan: false,
            quiet: false,
        };
        assert_eq!(
            import(&source, &target, &settings, &Progress::default()).unwrap(),
            (1, 3, 2)
        );
        assert_eq!(fs::read(existing.join("copied")).unwrap(), b"existing");
        assert_eq!(fs::read(existing.join("missing")).unwrap(), b"new");
        assert_eq!(
            fs::read_link(existing.join("link")).unwrap(),
            Path::new("does-not-exist")
        );
        assert_eq!(
            fs::metadata(&existing).unwrap().permissions().mode() & 0o777,
            0o750
        );
        assert_eq!(
            import(&source, &target, &settings, &Progress::default()).unwrap(),
            (0, 0, 3)
        );

        fs::create_dir(source.join("conflict")).unwrap();
        symlink(&existing, target.join("conflict")).unwrap();
        assert!(import(&source, &target, &settings, &Progress::default()).is_err());
    }

    #[test]
    fn prescan_counts_only_missing_paths_without_creating_directories() {
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        let target = fixture.0.join("target");
        fs::create_dir_all(source.join("new/nested")).unwrap();
        fs::create_dir_all(target.join("existing")).unwrap();
        fs::create_dir(source.join("existing")).unwrap();
        fs::write(source.join("existing/skipped"), b"already copied").unwrap();
        fs::write(target.join("existing/skipped"), b"keep").unwrap();
        let large = vec![42; MIB + 1];
        fs::write(source.join("new/nested/large"), &large).unwrap();
        fs::write(source.join("existing/empty"), []).unwrap();
        symlink("nested/large", source.join("new/link")).unwrap();

        let settings = Settings {
            readers: 2,
            writers: 2,
            buffer_bytes: MIB,
            write_batch_bytes: DEFAULT_BATCH_BYTES,
            skip_existing: true,
            pre_scan: true,
            quiet: true,
        };
        let progress = Progress::default();
        let manifest = scan(&source, &target, &settings, &progress).unwrap();
        assert_eq!(manifest.files, 3);
        let root_entries: Vec<_> = manifest
            .entries
            .iter()
            .filter(|entry| match entry {
                ManifestEntry::Directory(entry) => entry.target.parent() == Some(&target),
                ManifestEntry::File(_) => true,
            })
            .collect();
        // Whichever root directory the filesystem lists first, its files
        // must be queued before creating the second root directory.
        assert!(matches!(root_entries[0], ManifestEntry::Directory(_)));
        assert!(matches!(root_entries[1], ManifestEntry::File(_)));
        assert_eq!(manifest.bytes, large.len() as u64);
        assert_eq!(progress.skipped.load(Relaxed), 1);
        assert!(!target.join("new").exists());
        assert!(!target.join("existing/empty").exists());

        let progress = Progress::default();
        assert_eq!(
            import(&source, &target, &settings, &progress).unwrap(),
            (3, large.len() as u64, 1)
        );
        assert_eq!(progress.plan.get().unwrap().bytes, large.len() as u64);
        assert_eq!(progress.written.load(Relaxed), large.len() as u64);
        assert_eq!(fs::read(target.join("new/nested/large")).unwrap(), large);
        assert_eq!(fs::read(target.join("existing/skipped")).unwrap(), b"keep");
    }

    #[test]
    fn collision_preserves_existing_file_and_drains_queue() {
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        let target = fixture.0.join("target");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        for index in 0..16 {
            let name = index.to_string();
            fs::write(source.join(&name), vec![1; MIB]).unwrap();
            fs::write(target.join(&name), b"original").unwrap();
        }
        let settings = Settings {
            readers: 4,
            writers: 2,
            buffer_bytes: MIB,
            write_batch_bytes: DEFAULT_BATCH_BYTES,
            skip_existing: false,
            pre_scan: false,
            quiet: false,
        };
        assert!(import(&source, &target, &settings, &Progress::default()).is_err());
        assert_eq!(fs::read_dir(&target).unwrap().count(), 16);
        for entry in fs::read_dir(target).unwrap() {
            assert_eq!(fs::read(entry.unwrap().path()).unwrap(), b"original");
        }
    }
}
