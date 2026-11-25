//! Exercise an explicitly selected scratch directory with ordinary file I/O.
use std::env;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::thread;
use std::time::Instant;

const STRIDE: usize = 128 * 1024 + 13;

fn next(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

fn fill(buffer: &mut [u8], worker: usize, slot: usize, generation: usize) {
    let mut state = 0x9e3779b97f4a7c15u64
        .wrapping_add((worker as u64).wrapping_mul(0xbf58476d1ce4e5b9))
        .wrapping_add((slot as u64).wrapping_mul(0x94d049bb133111eb))
        .wrapping_add((generation as u64).wrapping_mul(2))
        | 1;
    let high_entropy = (worker + slot) % 2 != 0;
    let mut word = next(&mut state);
    for bytes in buffer.chunks_mut(8) {
        bytes.copy_from_slice(&word.to_le_bytes()[..bytes.len()]);
        if high_entropy {
            word = next(&mut state);
        }
    }
}

fn exercise_file(
    path: &Path,
    id: usize,
    slots: usize,
    rounds: usize,
    write: bool,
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
            file.write_all(&expected)?;
        }
        file.sync_all()?;
        let mut order: Vec<_> = (0..slots).collect();
        let mut state = (id as u64) + 1;
        for generation in 1..=rounds {
            for index in (1..slots).rev() {
                order.swap(index, (next(&mut state) % (index as u64 + 1)) as usize);
            }
            for &slot in &order {
                let offset = (slot * STRIDE) as u64;
                fill(&mut expected, id, slot, generation);
                file.write_all_at(&expected, offset)?;
                file.read_exact_at(&mut actual, offset)?;
                if expected != actual {
                    return Err(io::Error::other(format!(
                        "read-back mismatch at slot {slot}"
                    )));
                }
            }
            file.sync_all()?;
        }
    } else {
        let mut file = File::open(&path)?;
        for slot in 0..slots {
            fill(&mut expected, id, slot, rounds);
            file.read_exact(&mut actual)?;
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
) -> io::Result<()> {
    let path = root.join(format!("worker-{id}"));
    if files == 1 {
        return exercise_file(&path, id, slots, rounds, write);
    }

    if write {
        fs::create_dir(&path)?;
    }
    for file in 0..files {
        let final_path = path.join(format!("artifact-{file}"));
        if write {
            let staging = path.join(".staging");
            exercise_file(&staging, id * files + file, slots, rounds, true)?;
            fs::rename(staging, final_path)?;
            File::open(&path)?.sync_all()?;
        } else {
            exercise_file(&final_path, id * files + file, slots, rounds, false)?;
        }
    }
    let entries = fs::read_dir(&path)?.try_fold(0, |count, entry| entry.map(|_| count + 1))?;
    if entries != files {
        return Err(io::Error::other("unexpected number of artifact entries"));
    }
    Ok(())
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
    for size in &mut sizes {
        if let Some(argument) = args.next() {
            *size = argument
                .to_str()
                .and_then(|value| value.parse().ok())
                .filter(|&value| value > 0)
                .ok_or_else(usage)?;
        }
    }
    let [workers, slots, rounds, files] = sizes;
    let total = slots
        .checked_mul(STRIDE)
        .and_then(|bytes| bytes.checked_mul(workers))
        .and_then(|bytes| bytes.checked_mul(files))
        .filter(|&bytes| bytes <= i64::MAX as usize)
        .ok_or_else(usage)?;
    if args.next().is_some() {
        return Err(usage());
    }

    let started = Instant::now();
    if write {
        fs::create_dir(root)?;
    }
    thread::scope(|scope| -> io::Result<()> {
        let jobs: Vec<_> = (0..workers)
            .map(|id| {
                scope.spawn(move || {
                    worker(root, id, slots, rounds, files, write)
                        .map_err(|err| io::Error::other(format!("worker-{id}: {err}")))
                })
            })
            .collect();
        for job in jobs {
            job.join()
                .map_err(|_| io::Error::other("worker panicked"))??;
        }
        Ok(())
    })?;
    if write {
        File::open(root)?.sync_all()?;
        let parent = root.parent().filter(|path| !path.as_os_str().is_empty());
        File::open(parent.unwrap_or(Path::new(".")))?.sync_all()?;
    }
    println!(
        "{{\"mode\":\"{}\",\"workers\":{workers},\"slots_per_file\":{slots},\"files_per_worker\":{files},\"overwrite_rounds\":{rounds},\"logical_final_bytes\":{total},\"elapsed_seconds\":{}}}",
        if write { "write" } else { "verify" },
        started.elapsed().as_secs_f64(),
    );
    Ok(())
}
