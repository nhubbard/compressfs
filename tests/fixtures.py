#!/usr/bin/env python3
"""Build deterministic guest fixtures and independently mutate the wire format."""
import pathlib
import random
import struct
import subprocess
import sys
import zlib

out = pathlib.Path(sys.argv[1])
mkfs = str(pathlib.Path(sys.argv[2]).resolve())
chunk = 128 * 1024
rng = random.Random(0xC0FFEE)
sample = (bytes(range(251)) * 523)[:chunk] + rng.randbytes(chunk)
sample += (b"compressed tail\n" * 673) + b"end"
(out / "expected").write_bytes(sample)
(out / "expected.crc").write_text(f"{zlib.crc32(sample):08x}\n")
(out / "zero").touch()

def create(name, *args):
    subprocess.run([mkfs, str(out / name), *args], check=True)

entries = [
    ("--file", "sample", str(out / "expected")),
    ("--file", "empty", str(out / "zero")),
    ("--dir", "empty-dir"),
]
create("valid", *(arg for entry in entries for arg in entry))
create("duplicate", *(arg for entry in reversed(entries) for arg in entry))
create("empty-root")
(out / "expected-other").write_bytes(sample[::-1])
create("multi-file", "--file", "sample", str(out / "expected"),
       "--file", "other", str(out / "expected-other"))
good = (out / "valid").read_bytes()
assert good == (out / "duplicate").read_bytes()
(out / "duplicate").unlink()
(out / "zero").unlink()

def save(name, buf):
    (out / name).write_bytes(buf)

def set32(buf, pos, value):
    struct.pack_into("<I", buf, pos, value)

def metadata_crc(buf):
    end = struct.unpack_from("<I", buf, 36)[0]
    set32(buf, 40, zlib.crc32(buf[64:end]))
    set32(buf, 60, zlib.crc32(buf[:60]))

tables = 64 + 3 * 88
start, size = struct.unpack_from("<QI", good, tables)
last = tables + 2 * 24
last_start, last_size = struct.unpack_from("<QI", good, last)
assert start == 4096 and size < chunk and len(good) < len(sample)

buf = bytearray(good)
buf[0] ^= 1
save("bad-magic", buf)

buf = bytearray(good)
buf[64 + 24] ^= 1
save("bad-table-crc", buf)

for name, offset, value in [
    ("bad-version", 8, 2),
    ("bad-algorithm", 16, 2),
    ("bad-entry-count", 20, 4097),
    ("bad-reserved", tables + 20, 1),
]:
    buf = bytearray(good)
    set32(buf, offset, value)
    metadata_crc(buf)
    save(name, buf)

buf = bytearray(good)
buf[64 + 88 + 1] = len(b"empty")
buf[64 + 88 + 24 : 64 + 2 * 88] = b"empty" + bytes(59)
metadata_crc(buf)
save("duplicate-name", buf)

buf = bytearray(good)
struct.pack_into("<Q", buf, tables + 24, start)
metadata_crc(buf)
save("overlapping-extents", buf)

buf = bytearray(good)
struct.pack_into("<Q", buf, tables, (1 << 64) - 1)
metadata_crc(buf)
save("bad-extent-offset", buf)

buf = bytearray(good)
# Claim an incorrect logical file size, with valid metadata checksums.
struct.pack_into("<Q", buf, 64 + 2 * 88 + 8, len(sample) + 1)
metadata_crc(buf)
save("bad-size", buf)

save("short-device", good[: ((last_start + last_size - 1) // 512) * 512])

buf = bytearray(good)
buf[start + size // 2] ^= 1
save("bad-payload-crc", buf)

buf = bytearray(good)
buf[start] ^= 1
set32(buf, tables + 16, zlib.crc32(buf[start : start + size]))
metadata_crc(buf)
save("bad-frame", buf)

buf = bytearray(good)
wanted = last_start + last_size - 1
image_len = (wanted + 4095) // 4096 * 4096
buf[wanted:] = bytes(image_len - wanted)
set32(buf, last + 8, last_size - 1)
set32(buf, last + 16, zlib.crc32(buf[last_start:wanted]))
struct.pack_into("<Q", buf, 28, image_len)
metadata_crc(buf)
save("short-frame", buf)
