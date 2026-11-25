//! Exercise an explicitly selected scratch directory with ordinary file I/O.
use std::env;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::thread;
use std::time::Instant;

const STRIDE: usize = 128 * 1024 + 13;

// Bucket zero is exactly zero. Bucket n covers [2^(n-1), 2^n-1] ns.
struct Latency {
    buckets: [u64; 65],
    max_ns: u64,
}

impl Default for Latency {
    fn default() -> Self {
        Self {
            buckets: [0; 65],
            max_ns: 0,
        }
    }
}

impl Latency {
    fn measure<T>(&mut self, operation: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let started = Instant::now();
        let value = operation()?;
        let ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.buckets[(u64::BITS - ns.leading_zeros()) as usize] += 1;
        self.max_ns = self.max_ns.max(ns);
        Ok(value)
    }

    fn merge(&mut self, other: Self) {
        for (count, new_count) in self.buckets.iter_mut().zip(other.buckets) {
            *count += new_count;
        }
        self.max_ns = self.max_ns.max(other.max_ns);
    }

    fn count(&self) -> u64 {
        self.buckets.iter().sum()
    }

    fn json(&self) -> String {
        let count = self.count();
        if count == 0 {
            return "null".into();
        }
        let percentile = |pct: u128| {
            let rank = (u128::from(count) * pct).div_ceil(100) as u64;
            let mut running = 0;
            for (bucket, count) in self.buckets.iter().enumerate() {
                running += count;
                if running >= rank {
                    return ((1u128 << bucket) - 1).min(u128::from(self.max_ns));
                }
            }
            unreachable!("histogram count includes every bucket")
        };
        format!(
            r#"{{"count":{count},"p50_upper_ns":{},"p99_upper_ns":{},"max_ns":{}}}"#,
            percentile(50),
            percentile(99),
            self.max_ns,
        )
    }
}

#[derive(Default)]
struct Timings {
    write: Latency,
    read: Latency,
    file_sync: Latency,
    directory_sync: Latency,
}

impl Timings {
    fn merge(&mut self, other: Self) {
        self.write.merge(other.write);
        self.read.merge(other.read);
        self.file_sync.merge(other.file_sync);
        self.directory_sync.merge(other.directory_sync);
    }
}

fn next(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

fn fill(buffer: &mut [u8], file: usize, slot: usize, generation: usize) {
    let mut state = 0x9e3779b97f4a7c15u64
        .wrapping_add((file as u64).wrapping_mul(0xbf58476d1ce4e5b9))
        .wrapping_add((slot as u64).wrapping_mul(0x94d049bb133111eb))
        .wrapping_add((generation as u64).wrapping_mul(2))
        | 1;
    let high_entropy = (file ^ slot) & 1 != 0;
    let mut word = next(&mut state);
    for bytes in buffer.chunks_mut(8) {
        bytes.copy_from_slice(&word.to_le_bytes()[..bytes.len()]);
        if high_entropy {
            word = next(&mut state);
        }
    }

    // Make record identity independent of the pseudo-random seed. Include
    // it at both ends so even a stale record tail can be identified.
    const TAG_LEN: usize = 3 * size_of::<u64>();
    let tail = buffer.len() - TAG_LEN;
    for offset in [0, tail] {
        for (field, value) in buffer[offset..offset + TAG_LEN]
            .chunks_exact_mut(size_of::<u64>())
            .zip([file, slot, generation])
        {
            field.copy_from_slice(&(value as u64).to_le_bytes());
        }
    }
}

fn exercise_file(
    path: &Path,
    id: usize,
    slots: usize,
    rounds: usize,
    write: bool,
    timing: &mut Timings,
) -> io::Result<()> {
    let mut expected = vec![0; STRIDE];
    let mut actual = vec![0; STRIDE];
    if write {
        let mut file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        for slot in 0..slots {
            fill(&mut expected, id, slot, 0);
            timing.write.measure(|| file.write_all(&expected))?;
        }
        timing.file_sync.measure(|| file.sync_all())?;
        let mut order: Vec<_> = (0..slots).collect();
        let mut state = (id as u64) + 1;
        for generation in 1..=rounds {
            for index in (1..slots).rev() {
                order.swap(index, (next(&mut state) % (index as u64 + 1)) as usize);
            }
            for &slot in &order {
                let offset = (slot * STRIDE) as u64;
                fill(&mut expected, id, slot, generation);
                timing
                    .write
                    .measure(|| file.write_all_at(&expected, offset))?;
                timing
                    .read
                    .measure(|| file.read_exact_at(&mut actual, offset))?;
                if expected != actual {
                    return Err(io::Error::other(format!(
                        "read-back mismatch at slot {slot}"
                    )));
                }
            }
            timing.file_sync.measure(|| file.sync_all())?;
        }
    } else {
        if !fs::symlink_metadata(path)?.is_file() {
            return Err(io::Error::other(format!(
                "expected a regular file at {}",
                path.display()
            )));
        }
        let mut file = File::open(path)?;
        for slot in 0..slots {
            fill(&mut expected, id, slot, rounds);
            timing.read.measure(|| file.read_exact(&mut actual))?;
            if expected != actual {
                return Err(io::Error::other(format!(
                    "verification mismatch at slot {slot}"
                )));
            }
        }
        if file.read(&mut actual[..1])? != 0 {
            return Err(io::Error::other("unexpected trailing data"));
        }
    }
    Ok(())
}

fn worker(
    root: &Path,
    id: usize,
    slots: usize,
    rounds: usize,
    files: usize,
    write: bool,
) -> io::Result<Timings> {
    let mut timing = Timings::default();
    let path = root.join(format!("worker-{id}"));
    if files == 1 {
        exercise_file(&path, id, slots, rounds, write, &mut timing)?;
        return Ok(timing);
    }

    if write {
        fs::create_dir(&path)?;
    } else if !fs::symlink_metadata(&path)?.is_dir() {
        return Err(io::Error::other("expected a worker directory"));
    }
    for file in 0..files {
        let final_path = path.join(format!("artifact-{file}"));
        if write {
            let staging = path.join(".staging");
            exercise_file(
                &staging,
                id * files + file,
                slots,
                rounds,
                true,
                &mut timing,
            )?;
            fs::rename(staging, final_path)?;
            let directory = File::open(&path)?;
            timing.directory_sync.measure(|| directory.sync_all())?;
        } else {
            exercise_file(
                &final_path,
                id * files + file,
                slots,
                rounds,
                false,
                &mut timing,
            )?;
        }
    }
    let entries = fs::read_dir(&path)?.try_fold(0, |count, entry| entry.map(|_| count + 1))?;
    if entries != files {
        return Err(io::Error::other("unexpected number of artifact entries"));
    }
    Ok(timing)
}

fn main() -> io::Result<()> {
    let mut args = env::args_os().skip(1);
    let usage = || {
        io::Error::other("usage: partition-workload write|verify DIRECTORY [WORKERS SLOTS ROUNDS FILES_PER_WORKER]")
    };
    let mode = args.next().ok_or_else(usage)?;
    let write = match mode.to_str() {
        Some("write") => true,
        Some("verify") => false,
        _ => return Err(usage()),
    };
    let directory = args.next().ok_or_else(usage)?;
    let root = Path::new(&directory);
    let mut sizes: [usize; 4] = [4, 32, 4, 1];
    for (index, size) in sizes.iter_mut().enumerate() {
        if let Some(argument) = args.next() {
            *size = argument
                .to_str()
                .and_then(|value| value.parse().ok())
                .filter(|&value| value > 0 || index == 1)
                .ok_or_else(usage)?;
        }
    }
    let [workers, slots, rounds, files] = sizes;
    let total = workers
        .checked_mul(files)
        .and_then(|count| count.checked_mul(slots))
        .and_then(|records| records.checked_mul(STRIDE))
        .filter(|&bytes| bytes <= i64::MAX as usize)
        .ok_or_else(usage)?;
    if args.next().is_some() {
        return Err(usage());
    }

    let started = Instant::now();
    if write {
        fs::create_dir(root)?;
    } else if !fs::symlink_metadata(root)?.is_dir() {
        return Err(io::Error::other("expected a workload directory"));
    }
    let mut timing = thread::scope(|scope| -> io::Result<Timings> {
        let jobs: Vec<_> = (0..workers)
            .map(|id| {
                scope.spawn(move || {
                    worker(root, id, slots, rounds, files, write)
                        .map_err(|err| io::Error::other(format!("worker-{id}: {err}")))
                })
            })
            .collect();
        let mut combined = Timings::default();
        for job in jobs {
            combined.merge(
                job.join()
                    .map_err(|_| io::Error::other("worker panicked"))??,
            );
        }
        Ok(combined)
    })?;
    let entries = fs::read_dir(root)?.try_fold(0, |count, entry| entry.map(|_| count + 1))?;
    if entries != workers {
        return Err(io::Error::other("unexpected number of worker entries"));
    }
    if write {
        let parent = root.parent().filter(|path| !path.as_os_str().is_empty());
        for path in [root, parent.unwrap_or(Path::new("."))] {
            let directory = File::open(path)?;
            timing.directory_sync.measure(|| directory.sync_all())?;
        }
    }
    // Every timed read or write moves exactly one record.
    let read_bytes = u128::from(timing.read.count()) * STRIDE as u128;
    let written_bytes = u128::from(timing.write.count()) * STRIDE as u128;
    println!(
        "{{\"mode\":\"{}\",\"workers\":{workers},\"slots_per_file\":{slots},\"files_per_worker\":{files},\"overwrite_rounds\":{rounds},\"logical_final_bytes\":{total},\"logical_read_bytes\":{read_bytes},\"logical_written_bytes\":{written_bytes},\"elapsed_seconds\":{},\"write_latency\":{},\"read_latency\":{},\"file_sync_latency\":{},\"directory_sync_latency\":{}}}",
        if write { "write" } else { "verify" },
        started.elapsed().as_secs_f64(),
        timing.write.json(),
        timing.read.json(),
        timing.file_sync.json(),
        timing.directory_sync.json(),
    );
    Ok(())
}
