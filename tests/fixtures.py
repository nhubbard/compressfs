#!/usr/bin/env python3
"""Build deterministic guest fixtures and independently mutate the wire format."""
import pathlib
import random
from math import gcd
import struct
import subprocess
import sys
from tempfile import TemporaryDirectory
import zlib

out = pathlib.Path(sys.argv[1])
mkfs = str(pathlib.Path(sys.argv[2]).resolve())


def orphan_rotation(interrupted):
    def run_v3(*args):
        subprocess.run([mkfs, "--v3", *map(str, args)], check=True)

    # Simulate an interruption between retirement and the follow-up checkpoint.
    source = out / "orphan-source"
    run_v3("format", interrupted, 794624 + 4096,
           "f24586ac4e504b62b287e5219990f52b", "next", "sample")
    source.write_bytes(b"old")
    run_v3("write", interrupted, "sample", 0, source)
    run_v3("remove", interrupted, "sample")
    source.unlink()
    rotation = bytearray(interrupted.read_bytes())
    slot = 4096
    bank, length = struct.unpack_from("<QI", rotation, slot + 48)
    row = bank + 8 + 100  # sample is the second file.
    rotation[row + 16] = 0
    rotation[row + 17] = 2
    rotation[row + 24:row + 88] = bytes(64)
    struct.pack_into("<I", rotation, slot + 60, zlib.crc32(rotation[bank:bank + length]))
    struct.pack_into("<I", rotation, slot + 4092, 0)
    struct.pack_into("<I", rotation, slot + 4092, zlib.crc32(rotation[slot:slot + 4096]))
    interrupted.write_bytes(rotation)


def wide_checkpoint(wide, names, spare_blocks, wide_extents=4097, sparse_payloads=False):
    chunk = 128 * 1024
    wide_bank = 8 * 1024 * 1024
    wide_data = 8192 + 3 * wide_bank
    wide_capacity = wide_data + (wide_extents + spare_blocks) * 4096
    subprocess.run([mkfs, "--v4", "format", str(wide), str(wide_capacity),
                    "215bca19acd2446aabf8fdf67a484a28", *names], check=True)
    with wide.open("r+b") as image:
        header = bytearray(image.read(4096))
        image.seek(8192)
        metadata = bytearray(image.read(8 + 100 * len(names)))
        struct.pack_into("<I", metadata, 4, (1 << 31) | wide_extents)
        struct.pack_into("<Q", metadata, 8, (wide_extents - 1) * chunk + 1)
        for extent in range(wide_extents):
            physical = wide_data + extent * 4096
            keep_marker = not sparse_payloads or extent in (wide_extents // 2, wide_extents - 1)
            payload = bytes([extent % 251 if keep_marker else 0])
            metadata += struct.pack("<IIQQIIIIII", 0, extent, physical, 1,
                                    1, 1, 0, zlib.crc32(payload), 1, 0)
            if payload != b"\0":
                image.seek(physical)
                image.write(payload)
        bank = 8192 + wide_bank
        image.seek(bank)
        image.write(metadata)
        struct.pack_into("<I", header, 12, 1)
        struct.pack_into("<QQII", header, 40, 1, bank, len(metadata), zlib.crc32(metadata))
        struct.pack_into("<I", header, 4092, 0)
        struct.pack_into("<I", header, 4092, zlib.crc32(header))
        image.seek(4096)
        image.write(header)


def indexed_wide_checkpoint(image_path, compressed, count, layout, extended=False):
    page_size, chunk = 4096, 128 * 1024
    if not 131_073 <= count < 2**32:
        raise ValueError("indexed wide extent count must exceed v4 and leave room for one append")
    stride = 1
    if layout == "permuted":
        stride = count // 2
        while gcd(stride, count) != 1:
            stride += 1
    inverse_stride = pow(stride, -1, count)
    source = out / "indexed-wide-source"
    source.mkdir()
    (source / "sample").touch()
    # Reserve room for checkpoint slots, namespace roots, the extent tree,
    # and free blocks for the copy-on-write updates exercised by the guest.
    level_pages = (count + 82) // 83
    tree_pages = level_pages
    while level_pages > 1:
        level_pages = (level_pages + 166) // 167
        tree_pages += level_pages
    payload_page = max(2048, tree_pages + 4 + 64)
    capacity = (count + payload_page) * page_size
    format_args = [mkfs, "--indexed", "format", str(image_path), str(capacity),
                   "215bca19acd2446aabf8fdf67a484a28", str(source)]
    if extended:
        format_args.append("--extended-format")
    subprocess.run(format_args, check=True)
    with image_path.open("r+b") as image:
        checkpoint = bytearray(image.read(page_size))
        inode_page, directory_page = struct.unpack_from("<QQ", checkpoint, 40)
        next_page = max(inode_page, directory_page) + page_size
        payload_base = payload_page * page_size

        def write_page(address, page):
            struct.pack_into("<I", page, page_size - 4, zlib.crc32(page[:-4]))
            image.seek(address)
            image.write(page)

        def node(level, rows):
            nonlocal next_page
            address = next_page
            next_page += page_size
            page = bytearray(page_size)
            struct.pack_into("<8sQB3xI", page, 0, b"CFSEXT01", address, level, len(rows))
            content = b"".join(rows)
            page[64:64 + len(content)] = content
            write_page(address, page)
            return address

        markers = {count // 2: b"M", count - 1: b"T"}
        if compressed:
            # A single-segment frame with an explicit size and one final RLE block.
            header = bytes.fromhex("28 b5 2f fd a0") + struct.pack("<I", chunk)
            header += ((chunk << 3) | 3).to_bytes(3, "little")
            frames = {marker: header + marker for marker in (b"A", *markers.values())}
            # Each extent has a distinct physical block, even when targets match.
            image.seek(payload_base)
            for first in range(0, count, 256):
                image.write(b"".join(
                    frames[markers.get(index * inverse_stride % count, b"A")].ljust(page_size, b"\0")
                    for index in range(first, min(first + 256, count))
                ))

        children = []
        for first in range(0, count, 83):
            rows = []
            for index in range(first, min(first + 83, count)):
                offset = payload_base + (index * stride % count) * page_size
                if compressed:
                    stored, logical, codec = frames[markers.get(index, b"A")], chunk, 1
                else:
                    stored, logical, codec = markers.get(index, b"\0"), 1, 0
                    if stored != b"\0":
                        image.seek(offset)
                        image.write(stored)
                rows.append(struct.pack("<QIQQIIIII", 2, index, offset, 0, len(stored),
                                        logical, logical, codec, zlib.crc32(stored)))
            children.append((first, node(0, rows)))
        level = 1
        while len(children) > 1:
            parents = []
            for start in range(0, len(children), 167):
                rows = children[start:start + 167]
                address = node(level, [struct.pack("<QI4xQ", 2, key, offset)
                                       for key, offset in rows])
                parents.append((rows[0][0], address))
            children = parents
            level += 1
        assert next_page <= payload_base
        image.seek(inode_page)
        inodes = bytearray(image.read(page_size))
        row = 32 + {b"CFSINO01": 48, b"CFSINO02": 64}[bytes(inodes[:8])]
        assert struct.unpack_from("<Q", inodes, row)[0] == 2
        size = count * chunk if compressed else (count - 1) * chunk + 1
        struct.pack_into("<QQ", inodes, row + 8, size, count * page_size)
        write_page(inode_page, inodes)
        struct.pack_into("<Q", checkpoint, 56, children[0][1])
        write_page(0, checkpoint)


if 4 <= len(sys.argv) <= 6 and sys.argv[3] in ("--indexed-wide", "--indexed-wide-compressed", "--indexed-wide-compressed-extended"):
    count = int(sys.argv[4]) if len(sys.argv) >= 5 else 131_073
    layout = sys.argv[5] if len(sys.argv) == 6 else "ordered"
    if layout not in ("ordered", "permuted"):
        raise ValueError("indexed wide layout must be ordered or permuted")
    indexed_wide_checkpoint(out / "powercut.cfs", "-compressed" in sys.argv[3], count, layout,
                            extended=sys.argv[3].endswith("-extended"))
    sys.exit(0)

if len(sys.argv) == 4 and sys.argv[3] == "--wide-flush":
    wide_checkpoint(out / "powercut.cfs", ["bulk", "clean", "sample"], 64)
    sys.exit(0)

if len(sys.argv) == 4 and sys.argv[3] == "--v4-limit":
    wide_checkpoint(out / "powercut.cfs", ["sample"], 2, 131_072, True)
    sys.exit(0)

if len(sys.argv) == 4 and sys.argv[3] == "--orphan-rotation":
    orphan_rotation(out / "v3-orphan-rotation")
    sys.exit(0)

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
_, packed_size = struct.unpack_from("<QI", good, tables + 24)
assert packed_size > chunk  # Near-incompressible frame includes Zstd overhead.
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

# Native v2 images come from the offline engine, with corruption applied here.
def v2(*args):
    subprocess.run([mkfs, "--v2", *map(str, args)], check=True)

image = out / "v2"
source = out / "v2-source"
v2("format", image, 2 * 1024 * 1024, "9bed3714e9094210ba329a1c2859876f",
   "sample", "empty")
source.write_bytes(sample[:chunk])
v2("write", image, "sample", 0, source)
v2("recompress", image, "sample", 0, 10)
source.write_bytes(b"tail data should be clipped")
v2("write", image, "sample", 2 * chunk + 17, source)
seq3 = image.read_bytes()
v2("truncate", image, "sample", 2 * chunk + 26)
seq4 = image.read_bytes()
v2("truncate", image, "sample", 2 * chunk + 100)
seq5 = image.read_bytes()
(out / "v2-writeback").write_bytes(seq5)
source.unlink()

repair = out / "v2-new-payload-damaged"
v2("format", repair, 2 * 1024 * 1024, "a9707dedcdf5462d9006e74319bc23da", "sample")
source.write_bytes(b"older data")
v2("write", repair, "sample", 0, source)
source.write_bytes(b"newer data")
v2("write", repair, "sample", 0, source)
source.unlink()
damaged_payload = bytearray(repair.read_bytes())
damaged_payload[794624 + 4096] ^= 1
repair.write_bytes(damaged_payload)

grow_source = out / "v2-grow-source"
v2("format", grow_source, 794624 + 2 * 4096,
   "b93852baf1d94827a156478c160bb451", "sample", "extra")
source.write_bytes(b"old")
v2("write", grow_source, "sample", 0, source)
source.write_bytes(b"new")
v2("write", grow_source, "sample", 0, source)
source.unlink()
v2("grow-copy", grow_source, out / "v2-grown", 794624 + 3 * 4096)
grow_source.unlink()

expected = sample[:chunk] + bytes(chunk + 17) + b"tail data" + bytes(74)
save("v2-expected", expected)
save("v2-fallback-expected", expected[: 2 * chunk + 26])

buf = bytearray(seq5)
latest_bank = struct.unpack_from("<Q", buf, 4096 + 48)[0]
older_bank = struct.unpack_from("<Q", buf, 48)[0]
buf[latest_bank] ^= 1
save("v2-bad-latest-snapshot", buf)
buf[older_bank] ^= 1
save("v2-no-valid-root", buf)

# Damaged slot zero must allow a valid slot one even when it resembles v1.
buf = bytearray(seq4)
buf[:8] = b"CFSZSTD\0"
save("v2-bad-slot-zero", buf)
save("v2-slot-one-expected", expected[: 2 * chunk + 17] + b"tail data should be clipped")

buf = bytearray(seq5)
buf[4096 + 16] ^= 1
set32(buf, 8192 - 4, 0)
set32(buf, 8192 - 4, zlib.crc32(buf[4096:8192]))
save("v2-conflicting-uuid", buf)

conflict_source = out / "conflict-source"
conflict_source.mkdir()
conflict_image = out / "conflict-indexed"
subprocess.run([mkfs, "--indexed", "format", conflict_image, str(len(seq5)),
                "1bfb0449885b9ae2ce530fa87a304326", conflict_source], check=True)
buf = bytearray(seq5)
buf[:4096] = conflict_image.read_bytes()[:4096]
save("v2-conflicting-format", buf)
struct.pack_into("<Q", buf, 24, len(buf) + 4096)
set32(buf, 4092, zlib.crc32(buf[:4092]))
save("v2-conflicting-format-short", buf)
for slot in range(2):
    buf = bytearray(seq5)
    at = slot * 4096
    buf[at:at + 4096] = conflict_image.read_bytes()[:4096]
    struct.pack_into("<Q", buf, at + 32, slot)
    buf[at + 72] = 1
    set32(buf, at + 4092, zlib.crc32(buf[at:at + 4092]))
    save(f"v2-conflicting-unknown-indexed-{slot}", buf)
conflict_image.unlink()
conflict_source.rmdir()

buf = bytearray(seq5)
extent = latest_bank + 8 + 2 * 88
payload, = struct.unpack_from("<Q", buf, extent + 8)
buf[payload] ^= 1
save("v2-bad-payload", buf)

# Each root alone is structurally valid. Their different extent records
# must not describe the same physical allocation across generations.
buf = bytearray(seq3)
bank2 = struct.unpack_from("<Q", buf, 48)[0]
bank3 = struct.unpack_from("<Q", buf, 4096 + 48)[0]
table = 8 + 2 * 88
raw_offset, = struct.unpack_from("<Q", buf, bank3 + table + 48 + 8)
struct.pack_into("<Q", buf, bank2 + table + 8, raw_offset)
length, = struct.unpack_from("<I", buf, 56)
set32(buf, 60, zlib.crc32(buf[bank2:bank2 + length]))
set32(buf, 4092, 0)
set32(buf, 4092, zlib.crc32(buf[:4096]))
save("v2-overlapping-roots", buf)

v2("format", out / "v2-small", 794624 + 2 * 4096,
   "a4f36019712f4b8eb026fee3df4472e4", "sample")
(out / "v2-small-writeback").write_bytes((out / "v2-small").read_bytes())

v2("format", out / "v2-recompress-low-space", 794624 + 2 * chunk + 3 * 4096,
   "a2593ebff0c447348ea62d665d9ef508", "sample")

online = out / "v2-online"
strong_source = out / "v2-level19"
pattern_rng = random.Random(42)
patterns = [pattern_rng.randbytes(4) for _ in range(32)]
strong_source.write_bytes(b"".join(pattern_rng.choices(patterns, k=chunk // 4)))
v2("format", online, 2 * 1024 * 1024,
   "a63f8a02d7064f179b20f4454bf8ec08", "sample", "z-level")
v2("write", online, "z-level", 0, strong_source)
v2("recompress", online, "z-level", 0, 10)

image_v3 = out / "v3-appended"
def v3(*args):
    subprocess.run([mkfs, "--v3", *map(str, args)], check=True)

v3("format", image_v3, 2 * 1024 * 1024,
   "f384df0ea30e48a584d13a47c6234aa0", "z")
source.write_bytes(b"original inode")
v3("write", image_v3, "z", 0, source)
v3("create", image_v3, "a")
source.unlink()

# Re-encode the fixture with the original v3 record width, retaining extents.
legacy = bytearray(image_v3.read_bytes())
for slot in (0, 4096):
    bank, length = struct.unpack_from("<QI", legacy, slot + 48)
    metadata = legacy[bank:bank + length]
    files, flags = struct.unpack_from("<II", metadata)
    assert flags & (1 << 31)
    rows = b"".join(metadata[8 + i * 100:8 + i * 100 + 88] for i in range(files))
    compact = struct.pack("<II", files, flags & ~(1 << 31)) + rows + metadata[8 + files * 100:]
    legacy[bank:bank + len(compact)] = compact
    set32(legacy, slot + 56, len(compact))
    set32(legacy, slot + 60, zlib.crc32(compact))
    set32(legacy, slot + 4092, 0)
    set32(legacy, slot + 4092, zlib.crc32(legacy[slot:slot + 4096]))
image_v3.write_bytes(legacy)

retired = out / "v3-retired"
v3("format", retired, 2 * 1024 * 1024,
   "984284cab9f84d219371c357749b8d04", "a", "b", "c")
source.write_bytes(b"retained by the older checkpoint")
v3("write", retired, "b", 0, source)
v3("remove", retired, "b")
source.unlink()

v3("format", out / "v3-orphans", 2 * 1024 * 1024,
   "ee2146de93ac45a182c35f184d6fe9cc")
save("v3-orphan-cold", (out / "v3-orphans").read_bytes())
v3("format", out / "v3-orphan-full", 794624 + 4096,
   "31fe41a124bd47acbfe95f38802f06ba", "sample", "next")
orphan_rotation(out / "v3-orphan-rotation")

nested = out / "v3-nested"
v3("format", nested, 2 * 1024 * 1024,
   "1e24db07136942ed8fcc716e97ac8326")
v3("mkdir", nested, "outer")
v3("create", nested, "outer/shared")
source.write_bytes(b"offline child")
v3("write", nested, "outer/shared", 0, source)
source.unlink()

backfill = out / "v3-tail-backfill"
v3("format", backfill, 794624 + 66 * 4096,
   "659fc91aad214cc3a38efa808994ef1e", "gap", "pin", "sample")
source.write_bytes(b"occupied block")
v3("write", backfill, "gap", 0, source)
v3("write", backfill, "pin", 0, source)
v3("remove", backfill, "gap")
v3("create", backfill, "rotate")
source.unlink()

v3("upgrade-v4", nested, out / "v4-upgraded")

v3("format", out / "v3-punch", 794624 + 3 * chunk,
   "f502cb2e6cd0440fbb20bd3feb355cef", "sample")

v3("format", out / "v3-punch-edges", 794624 + 6 * chunk,
   "663bb1160ef44d168fe56745fa1d5280", "before", "sample", "z-after")
for name in ("before", "z-after"):
    source.write_bytes(name.encode())
    v3("write", out / "v3-punch-edges", name, 0, source)
source.write_bytes(b"P" * (3 * chunk))
v3("write", out / "v3-punch-edges", "sample", 0, source)
v3("recompress", out / "v3-punch-edges", "sample", 2, 10)
source.unlink()

v3("format", out / "v3-full", 2 * 1024 * 1024,
   "6cc2f6e3dce24f6186623a9b6f71242e", *(f"file-{i}" for i in range(256)))

v2("format", out / "v2-remount", 2 * 1024 * 1024,
   "60bcec92889041d09cc6bd79a87605f9", "sample")
v2("format", out / "v2-batch", 4 * 1024 * 1024,
   "da47ca4af6b74446810631435e95ad23", "sample", "second")
v2("format", out / "v2-batch-full", 794624 + chunk,
   "176508dcea4d4b7dbd13809568ca6df7", "sample")

# Independently construct short frame envelopes. Recompute both filesystem
# CRCs so these reach the actual codec path instead of failing metadata CRC.
# Build a compact sparse fixture with more extents than a v3 checkpoint.
wide_checkpoint(out / "v4-wide", ["sample"], 2)

codec_source = out / "codec-source"
codec_source.write_bytes(b"x" * 13)
create("codec-template", "--file", "sample", str(codec_source))
codec_template = (out / "codec-template").read_bytes()
codec_source.unlink()
(out / "codec-template").unlink()

magic_zstd = bytes.fromhex("28 b5 2f fd")
rle = bytes.fromhex("6b 00 00 78")  # Last, RLE, 13 decoded bytes, value 'x'.
valid_rle = magic_zstd + bytes([0x20, 13]) + rle
frames = {
    "codec-rle": valid_rle,
    "codec-mixed": magic_zstd + bytes([0x20, 13]) + bytes.fromhex("18 00 00") + b"xxx"
    + bytes.fromhex("53 00 00") + b"x",
    "codec-empty-blocks": valid_rle[:6] + bytes.fromhex("00 00 00 6a 00 00 78 03 00 00 79"),
    "codec-length-mismatch": magic_zstd + bytes([0x20, 13]) + bytes.fromhex("63 00 00") + b"x",
    # XXH64 low 32 bits of b"x" * 13, in little-endian order.
    "codec-checked-rle": magic_zstd + bytes([0x24, 13]) + rle + bytes.fromhex("bc b1 49 a3"),
    "codec-window": magic_zstd + bytes([0x80, 0x40]) + struct.pack("<I", 13) + rle,
    "codec-dict": magic_zstd + bytes([0x21, 1, 13]) + rle,
    "codec-unknown": magic_zstd + bytes([0, 0]) + rle,
    "codec-reserved": magic_zstd + bytes([0x28, 13]) + rle,
    "codec-block-type": valid_rle[:6] + bytes.fromhex("6f 00 00 78"),
    "codec-concatenated": valid_rle + valid_rle,
    "codec-skippable": bytes.fromhex("50 2a 4d 18 00 00 00 00") + valid_rle,
    "codec-checksum": magic_zstd + bytes([0x24, 13]) + rle + bytes(4),
}

for name, frame in frames.items():
    buf = bytearray(codec_template)
    extent = 64 + 88
    buf[4096:] = frame + bytes(len(buf) - 4096 - len(frame))
    set32(buf, extent + 8, len(frame))
    set32(buf, extent + 16, zlib.crc32(frame))
    metadata_crc(buf)
    save(name, buf)

paged_source = out / "sample"
with paged_source.open("wb") as source:
    for index in range(84):
        source.write(bytes([65 + index % 26]) * 131072)
    source.write(b"raw-end")
paged_uuid = "1bfb0449885b9ae2ce530fa87a304326"
subprocess.run([mkfs, "--paged", "format", out / "paged", "524288",
                paged_uuid, paged_source], check=True)
paged_source.unlink()
subprocess.run([mkfs, "--paged", "format", out / "paged-cold-level19", "262144",
                paged_uuid, strong_source], check=True)
subprocess.run([mkfs, "--paged", "format", out / "paged-empty", "65536",
                paged_uuid], check=True)
paged_source.touch()
subprocess.run([mkfs, "--paged", "format", out / "paged-empty-file", "65536",
                paged_uuid, paged_source], check=True)
subprocess.run([mkfs, "--paged", "format", out / "paged-hot-write", "524288",
                paged_uuid, paged_source], check=True)
subprocess.run([mkfs, "--paged", "format", out / "paged-write-pressure", "65536",
                paged_uuid, paged_source], check=True)
paged_source.unlink()
# Seed a raw extent with a nonzero suffix hidden by its visible length.
# The paged formatter would compress this data during image creation.
raw = b"R" * (131072 - 14) + b"X" * 14
visible = len(raw) - 14
paged = bytearray((out / "paged-empty-file").read_bytes())
paged.extend(bytes(262144 - len(paged)))
struct.pack_into("<Q", paged, 24, len(paged))
struct.pack_into("<Q", paged, 40, 8192)
struct.pack_into("<Q", paged, 48, len(raw) + 5)
struct.pack_into("<Q", paged, 128, len(raw) + 1)
struct.pack_into("<Q", paged, 136, 2)
set32(paged, 4092, zlib.crc32(paged[:4092]))
leaf = bytearray(4096)
leaf[:8] = b"CFSEXT01"
struct.pack_into("<Q", leaf, 8, 8192)
set32(leaf, 20, 1)
struct.pack_into("<QIQQIIIII", leaf, 64, 1, 0, 12288, 0,
                 len(raw), len(raw), visible, 0, zlib.crc32(raw))
set32(leaf, 4092, zlib.crc32(leaf[:4092]))
paged[8192:12288] = leaf
paged[12288:12288 + len(raw)] = raw
tight = bytearray(paged[:38 * 4096])
struct.pack_into("<Q", tight, 24, len(tight))
set32(tight, 4092, zlib.crc32(tight[:4092]))
save("paged-cold-raw", tight)
save("paged-recompressed", paged)
subprocess.run([mkfs, "--paged", "recompress", out / "paged-recompressed", "sample", "0", "19"],
               check=True)
paged = bytearray((out / "paged-recompressed").read_bytes())
paged[4096] ^= 1
save("paged-recompress-fallback", paged)
paged = bytearray((out / "paged").read_bytes())
paged[5 * 4096] ^= 1  # Two leaves and one branch follow the checkpoint slots.
save("paged-bad-payload", paged)

paged = bytearray((out / "paged").read_bytes())
paged[48:144] = bytes(96)
set32(paged, 4092, zlib.crc32(paged[:4092]))
save("paged-inode-less-root", paged)

# These headers pass CRC validation but contradict their allocation geometry.
for label, root, allocated in (
    ("root-with-zero-allocation", 4 * 4096, 0),
    ("allocation-without-root", 0, 4096),
    ("allocation-without-metadata-space", 4 * 4096, None),
):
    paged = bytearray((out / "paged").read_bytes())
    capacity = struct.unpack_from("<Q", paged, 24)[0]
    if allocated is None:
        allocated = capacity - 8192
    struct.pack_into("<Q", paged, 40, root)
    struct.pack_into("<QQ", paged, 128, allocated + 1, 0)
    set32(paged, 4092, zlib.crc32(paged[:4092]))
    save("paged-" + label, paged)

paged = bytearray((out / "paged").read_bytes())
leaf = 8192
assert paged[leaf:leaf + 8] == b"CFSEXT01"
# Keep the second key but give it the first chunk's physical allocation.
paged[leaf + 124:leaf + 132] = paged[leaf + 76:leaf + 84]
set32(paged, leaf + 4092, zlib.crc32(paged[leaf:leaf + 4092]))
save("paged-overlapping-payloads", paged)

# Mount the first full leaf as its own root to exercise root growth.
paged = bytearray((out / "paged").read_bytes())
struct.pack_into("<Q", paged, 40, 8192)
struct.pack_into("<Q", paged, 128, 83 * 4096 + 1)
struct.pack_into("<Q", paged, 136, 0)
set32(paged, 4092, zlib.crc32(paged[:4092]))
save("paged-full-leaf", paged)

leaf = paged.copy()
struct.pack_into("<Q", leaf, 48, 1)
set32(leaf, 4092, zlib.crc32(leaf[:4092]))
save("paged-leaf-past-eof", leaf)

leaf = paged.copy()
struct.pack_into("<Q", leaf, 128, 4096 + 1)
set32(leaf, 4092, zlib.crc32(leaf[:4092]))
save("paged-leaf-bad-allocation-total", leaf)

paged = bytearray((out / "paged").read_bytes())
without_allocation = paged.copy()
struct.pack_into("<QQ", without_allocation, 128, 0, 0)
set32(without_allocation, 4092, zlib.crc32(without_allocation[:4092]))
save("paged-no-allocation-summary", without_allocation)
# A newer checkpoint shares the unchanged tree and extends the inode sparsely.
newer = bytearray(paged[:4096])
struct.pack_into("<Q", newer, 32, 1)
struct.pack_into("<Q", newer, 48, 86 * 131072)
struct.pack_into("<Q", newer, 136, 0)
set32(newer, 4092, zlib.crc32(newer[:4092]))
paged[4096:8192] = newer
save("paged-sparse", paged)
paged_orphan = paged.copy()
paged_orphan[4096 + 144] = 1
set32(paged_orphan, 8192 - 4, zlib.crc32(paged_orphan[4096:8192 - 4]))
save("paged-orphan", paged_orphan)

paged[0] ^= 1
save("paged-slot-one", paged)

paged = bytearray((out / "paged-sparse").read_bytes())
struct.pack_into("<Q", paged, 40, len(paged) - 4096)
set32(paged, 4092, zlib.crc32(paged[:4092]))
save("paged-bad-older-root", paged)

paged = bytearray((out / "paged-sparse").read_bytes())
# Give the new slot a private, invalid root block in the otherwise free tail.
struct.pack_into("<Q", paged, 4096 + 40, len(paged) - 4096)
set32(paged, 8192 - 4, zlib.crc32(paged[4096:8192 - 4]))
save("paged-bad-root", paged)
paged[0] ^= 1
save("paged-no-root", paged)

# The logical size exceeds v4's fully mapped capacity, but only two chunks
# have data. The temporary source stays sparse and is removed immediately.
with paged_source.open("wb") as source:
    source.write(b"start")
    source.seek(20 * 1024**3)
    source.write(b"far-end")
try:
    subprocess.run([mkfs, "--paged", "format", out / "paged-large-sparse",
                    "20480", paged_uuid, paged_source], check=True)
finally:
    paged_source.unlink()

# Exercise the actual offline copy-on-write command on a multileaf tree.
save("paged-overwritten", (out / "paged").read_bytes())
paged_source.write_bytes(b"new-end")
try:
    subprocess.run([mkfs, "--paged", "overwrite-chunk", out / "paged-overwritten",
                    "sample", "84", paged_source], check=True)
finally:
    paged_source.unlink()
save("paged-reclaimed", (out / "paged-overwritten").read_bytes())
subprocess.run([mkfs, "--paged", "reclaim", out / "paged-reclaimed"], check=True)
subprocess.run([mkfs, "--paged", "grow-copy", out / "paged-overwritten",
                out / "paged-grown", "1048576"], check=True)
save("paged-grown-in-place", (out / "paged-overwritten").read_bytes())
with (out / "paged-grown-in-place").open("r+b") as image:
    image.truncate(1048576)
subprocess.run([mkfs, "--paged", "grow", out / "paged-grown-in-place"], check=True)
paged = bytearray((out / "paged-overwritten").read_bytes())
paged[4096] ^= 1
save("paged-overwrite-fallback", paged)

with TemporaryDirectory(dir=out) as directory:
    tree = pathlib.Path(directory)
    (tree / "v2-level19").write_bytes(strong_source.read_bytes())
    subprocess.run([mkfs, "--indexed", "format", out / "indexed-cold-level19",
                    "524288", paged_uuid, tree], check=True)

# A formatter-generated indexed volume with two distinct files named sample.
with TemporaryDirectory(dir=out) as directory:
    tree = pathlib.Path(directory)
    (tree / "empty-dir").mkdir()
    (tree / "empty-dir" / "sample").write_bytes(b"nested")
    with (tree / "sample").open("wb") as sample:
        sample.write(b"Z" * 131072 + b"tail")
        sample.seek(3 * 131072)
        sample.write(b"end")
    (tree / "sample").chmod(0o640)
    subprocess.run([mkfs, "--indexed", "format", out / "indexed", "65536",
                    "829e2b2fcbcd49d7a1dfbd492dfb4320", tree], check=True)
    with (tree / "sample").open("wb") as sample:
        sample.seek(131072)
        sample.write(b"A" * 131072 + b"B" * 131072)
    subprocess.run([mkfs, "--indexed", "format", out / "indexed-pair-after-hole", "65536",
                    "829e2b2fcbcd49d7a1dfbd492dfb4320", tree], check=True)
indexed = bytearray((out / "indexed").read_bytes())
indexed[4096] = 1
indexed.extend(bytes(4096))
save("indexed-degraded", indexed)
indexed = bytearray((out / "indexed").read_bytes())
indexed[4096:8192] = indexed[:4096]
struct.pack_into("<Q", indexed, 4096 + 32, 1)
indexed[4096 + 72] = 1
set32(indexed, 8192 - 4, zlib.crc32(indexed[4096:8192 - 4]))
save("indexed-unsupported-fields", indexed)
indexed = bytearray((out / "indexed").read_bytes())
directory_root = struct.unpack_from("<Q", indexed, 48)[0]
indexed[directory_root] ^= 1
save("indexed-bad-directory", indexed)
indexed = bytearray((out / "indexed").read_bytes())
inode_root = struct.unpack_from("<Q", indexed, 40)[0]
struct.pack_into("<Q", indexed, inode_root + 32 + 2 * 48 + 16, 0)
set32(indexed, inode_root + 4092, zlib.crc32(indexed[inode_root:inode_root + 4092]))
save("indexed-bad-allocation", indexed)
indexed = bytearray((out / "indexed").read_bytes())
inode_root = struct.unpack_from("<Q", indexed, 40)[0]
assert indexed[inode_root:inode_root + 8] == b"CFSINO01"
# Keep the leaf checksum valid so mount and fsck must validate the owner.
set32(indexed, inode_root + 32 + 2 * 48 + 24, 0xffffffff)
set32(indexed, inode_root + 4092, zlib.crc32(indexed[inode_root:inode_root + 4092]))
save("indexed-bad-owner", indexed)
indexed = bytearray((out / "indexed").read_bytes())
inode_root = struct.unpack_from("<Q", indexed, 40)[0]
extent_root = struct.unpack_from("<Q", indexed, 56)[0]
# Point a payload at the inode page, retaining a valid extent node CRC.
struct.pack_into("<Q", indexed, extent_root + 64 + 12, inode_root)
set32(indexed, extent_root + 4092, zlib.crc32(indexed[extent_root:extent_root + 4092]))
save("indexed-payload-metadata-overlap", indexed)

with TemporaryDirectory(dir=out) as directory:
    tree = pathlib.Path(directory)
    for index in range(250):
        name = f"{index:04}-" + "x" * 250
        (tree / name).write_bytes(b"W" * 131072 + b"last" if index == 249 else b"")
    subprocess.run([mkfs, "--indexed", "format", out / "indexed-branched", "1048576",
                    "829e2b2fcbcd49d7a1dfbd492dfb4320", tree], check=True)
with (out / "indexed-branched").open("r+b") as image:
    image.truncate(2 * 1048576)
subprocess.run([mkfs, "--indexed", "grow", out / "indexed-branched"], check=True)
subprocess.run([mkfs, "--indexed", "chmod", out / "indexed-branched", "251", "600"],
               check=True)


# Damage each inode root in isolation while leaving both slot headers intact.
for slot in (0, 4096):
    indexed = bytearray((out / "indexed-branched").read_bytes())
    root = struct.unpack_from("<Q", indexed, slot + 40)[0]
    peer_root = struct.unpack_from("<Q", indexed, (4096 - slot) + 40)[0]
    assert root != peer_root
    indexed[root] ^= 1
    save("indexed-bad-newest-root" if slot == 0 else "indexed-bad-older-root", indexed)
