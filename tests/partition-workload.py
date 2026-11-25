#!/usr/bin/env python3
"""Exercise an explicitly selected scratch directory using ordinary file I/O."""

import argparse
import hashlib
import json
import os
import random
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

CHUNK = 128 * 1024
STRIDE = CHUNK + 13


def record(worker, slot, generation):
    seed = f"compressfs:{worker}:{slot}:{generation}".encode()
    if slot % 2:
        return hashlib.shake_256(seed).digest(STRIDE)
    pattern = hashlib.sha256(seed).digest()
    return (pattern * (STRIDE // len(pattern) + 1))[:STRIDE]


def exercise(root, worker, slots, rounds):
    path = root / f"worker-{worker}"
    with path.open("x+b", buffering=0) as stream:
        for slot in range(slots):
            if stream.write(record(worker, slot, 0)) != STRIDE:
                raise OSError("short initial write")
        os.fsync(stream.fileno())
        shuffled = list(range(slots))
        rng = random.Random(worker)
        for generation in range(1, rounds + 1):
            rng.shuffle(shuffled)
            for slot in shuffled:
                offset = slot * STRIDE
                expected = record(worker, slot, generation)
                if os.pwrite(stream.fileno(), expected, offset) != STRIDE:
                    raise OSError("short overwrite")
                if os.pread(stream.fileno(), STRIDE, offset) != expected:
                    raise OSError(f"read-back mismatch in {path}, slot {slot}")
            os.fsync(stream.fileno())


def verify(root, worker, slots, rounds):
    path = root / f"worker-{worker}"
    with path.open("rb") as stream:
        for slot in range(slots):
            if stream.read(STRIDE) != record(worker, slot, rounds):
                raise OSError(f"verification mismatch in {path}, slot {slot}")
        if stream.read(1):
            raise OSError(f"unexpected trailing data in {path}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("write", "verify"))
    parser.add_argument("directory", type=Path)
    parser.add_argument("--workers", type=int, default=4)
    parser.add_argument("--slots", type=int, default=32)
    parser.add_argument("--rounds", type=int, default=4)
    args = parser.parse_args()
    if min(args.workers, args.slots, args.rounds) < 1:
        parser.error("workers, slots and rounds must be positive")

    root = args.directory
    started = time.monotonic()
    if args.mode == "write":
        root.mkdir()
    action = exercise if args.mode == "write" else verify
    with ThreadPoolExecutor(max_workers=args.workers) as pool:
        jobs = [pool.submit(action, root, worker, args.slots, args.rounds)
                for worker in range(args.workers)]
        for job in jobs:
            job.result()
    if args.mode == "write":
        for directory in (root, root.parent):
            fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY)
            try:
                os.fsync(fd)
            finally:
                os.close(fd)
    print(json.dumps({
        "mode": args.mode,
        "workers": args.workers,
        "slots_per_worker": args.slots,
        "overwrite_rounds": args.rounds,
        "logical_final_bytes": args.workers * args.slots * STRIDE,
        "elapsed_seconds": time.monotonic() - started,
    }))


if __name__ == "__main__":
    main()
