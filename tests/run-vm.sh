#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
set -euo pipefail
cd "$(dirname "$0")/.."

# QEMU's serial backend must run without reading the caller's terminal.
exec </dev/null

: "${KERNEL_IMAGE:?set KERNEL_IMAGE to a bzImage or vmlinuz matching the module}"
mode=${1:-}
nvme=0
fault_v4=0
case "$mode" in
  --nvme-concurrent) nvme=1; mode=--concurrent ;;
  --nvme-concurrent-rw) nvme=1; mode=--concurrent-rw ;;
  --nvme-read) nvme=1; mode=--io-trace ;;
  --nvme-paged-fitrim) nvme=1; mode=--paged-fitrim ;;
  --nvme-fitrim) nvme=1; mode=--fitrim ;;
  --nvme-trim) nvme=1; mode=--trim ;;
  --nvme-write) nvme=1; mode=--write-io-trace ;;
  --nvme-indexed-mkfs) nvme=1; mode=--indexed-mkfs ;;
  --nvme-indexed-salvage) nvme=1; mode=--indexed-salvage ;;
  --nvme-indexed-write-enospc) nvme=1; mode=--indexed-write-enospc ;;
  --nvme-indexed-wide) nvme=1; mode=--indexed-wide ;;
  --nvme-indexed-attributes) nvme=1; mode=--indexed-attributes ;;
  --nvme-indexed-format) nvme=1; mode=--indexed-format ;;
  --nvme-indexed-symlink-power-cut) nvme=1; mode=--indexed-symlink-power-cut ;;
  --nvme-indexed-tmpfile-power-cut) nvme=1; mode=--indexed-tmpfile-power-cut ;;
  --nvme-indexed-unlink-power-cut) nvme=1; mode=--indexed-unlink-power-cut ;;
  --nvme-paged-unlink-power-cut) nvme=1; mode=--paged-unlink-power-cut ;;
  --nvme-paged-power-cut) nvme=1; mode=--paged-power-cut ;;
  --nvme-indexed-power-cut) nvme=1; mode=--indexed-power-cut ;;
  --nvme-indexed-punch-power-cut) nvme=1; mode=--indexed-punch-power-cut ;;
  --nvme-power-cut) nvme=1; mode=--power-cut ;;
  --nvme-flush-fault) nvme=1; mode=--flush-fault ;;
  --nvme-final-flush-fault) nvme=1; mode=--final-flush-fault ;;
  --nvme-v4-final-flush-fault) nvme=1; fault_v4=1; mode=--final-flush-fault ;;
  --nvme-paged-preflush-fault) nvme=1; mode=--paged-preflush-fault ;;
  --nvme-paged-final-flush-fault) nvme=1; mode=--paged-final-flush-fault ;;
  --nvme-sync-final-flush-fault) nvme=1; mode=--sync-final-flush-fault ;;
esac
case "$mode" in
  ''|--concurrent|--concurrent-rw|--power-cut|--paged-power-cut|--indexed-power-cut|--indexed-punch-power-cut|--paged-unlink-power-cut|--indexed-unlink-power-cut|--indexed-tmpfile-power-cut|--indexed-symlink-power-cut|--indexed-format|--indexed-attributes|--indexed-wide|--indexed-write-enospc|--indexed-salvage|--indexed-mkfs|--writeback-fault|--flush-fault|--final-flush-fault|--sync-final-flush-fault|--payload-write-fault|--punch-fault|--reclaim-fault|--orphan-recovery-fault|--create-fault|--rename-fault|--io-trace|--write-io-trace|--read-fault|--checkpoint-read-fault|--paged-checkpoint-read-fault|--indexed-checkpoint-read-fault|--paged-older-root-read-fault|--paged-preflush-fault|--paged-final-flush-fault|--paged-slot-fault|--paged-batch-fault|--paged-truncate-batch-fault|--paged-create-final-flush-fault|--paged-rename-final-flush-fault|--v4-limit|--trim|--fitrim|--paged-fitrim) ;;
  *) printf 'Unexpected VM test mode %s\n' "$mode" >&2; exit 2 ;;
esac
paged_flush=0
case "$mode" in
  --paged*-preflush-fault|--paged*-final-flush-fault|--paged-slot-fault|--paged-batch-fault|--paged-truncate-batch-fault) paged_flush=1 ;;
esac
if [[ ( "$mode" == --concurrent* || "$mode" == --trim || "$mode" == --fitrim || "$mode" == --paged-fitrim || "$mode" == --paged-power-cut || "$mode" == --indexed-power-cut || "$mode" == --indexed-punch-power-cut || "$mode" == --paged-unlink-power-cut || "$mode" == --indexed-format || "$mode" == --indexed-wide || "$mode" == --indexed-write-enospc || "$mode" == --indexed-salvage || "$mode" == --indexed-mkfs || "$mode" == --indexed-symlink-power-cut || "$mode" == --indexed-tmpfile-power-cut ) && "$nvme" == 0 ]]; then
  printf 'This probe requires the --nvme variant\n' >&2
  exit 2
fi
if [[ -z "$mode" || "$mode" == --indexed-salvage || "$mode" == --indexed-checkpoint-read-fault || "$mode" == --paged-checkpoint-read-fault || "$mode" == --paged-older-root-read-fault || ( "$mode" == --read-fault && "${GUEST_FSCK:-0}" == 1 ) ]]; then
  : "${LOOP_MODULE:?set LOOP_MODULE to the matching loop.ko (or loop.ko.zst/xz/gz)}"
fi
if [[ -n "${VM_READ_WORKSPACES:-}" ]]; then
  if [[ "$mode" != --concurrent && "$mode" != --concurrent-rw ]]; then
    printf 'VM_READ_WORKSPACES requires an NVMe concurrency probe\n' >&2
    exit 2
  fi
  case "$VM_READ_WORKSPACES" in
    1|2|4|8|16|32) ;;
    *) printf 'VM_READ_WORKSPACES must be one of 1, 2, 4, 8, 16, 32\n' >&2; exit 2 ;;
  esac
fi
nvme_payload=${VM_NVME_PAYLOAD:-packed}
concurrent_format=${VM_CONCURRENT_RW_FORMAT:-v2}
case "$concurrent_format:$mode" in
  v2:*|indexed:--concurrent-rw) ;;
  *) printf 'VM_CONCURRENT_RW_FORMAT must be v2 or indexed for the writable concurrency probe\n' >&2; exit 2 ;;
esac
sustained_mib=${VM_INDEXED_SUSTAINED_MIB:-0}
if [[ "$sustained_mib" != 0 ]]; then
  if [[ "$concurrent_format:$mode" != indexed:--concurrent-rw ||
        ! "$sustained_mib" =~ ^[1-9][0-9]{0,3}$ ]] || (( sustained_mib > 4096 )); then
    printf 'VM_INDEXED_SUSTAINED_MIB requires the indexed writable NVMe probe and a size from 1 to 4096 MiB\n' >&2
    exit 2
  fi
fi
mixed_truncate=${VM_INDEXED_MIXED_TRUNCATE:-0}
case "$mixed_truncate:$concurrent_format:$mode:$sustained_mib" in
  0:*|1:indexed:--concurrent-rw:0) ;;
  *) printf 'VM_INDEXED_MIXED_TRUNCATE must be 0 or 1 and requires the indexed mixed NVMe probe\n' >&2; exit 2 ;;
esac
sustained_passes=${VM_INDEXED_SUSTAINED_PASSES:-2}
if [[ ! "$sustained_passes" =~ ^[1-9][0-9]{0,2}$ ]] ||
   (( sustained_passes < 2 || sustained_passes > 255 || (sustained_mib == 0 && sustained_passes != 2) )); then
  printf 'VM_INDEXED_SUSTAINED_PASSES requires a sustained workload and a pass count from 2 to 255\n' >&2
  exit 2
fi
sustained_pressure=${VM_INDEXED_SUSTAINED_PRESSURE:-0}
case "$sustained_pressure" in
  0) sustained_headroom=72 ;;
  1)
    if (( !sustained_mib )); then
      printf 'VM_INDEXED_SUSTAINED_PRESSURE=1 requires VM_INDEXED_SUSTAINED_MIB\n' >&2
      exit 2
    fi
    sustained_headroom=8 ;;
  *) printf 'VM_INDEXED_SUSTAINED_PRESSURE must be 0 or 1\n' >&2; exit 2 ;;
esac
indexed_trim_fault=${VM_INDEXED_TRIM_FAULT:-0}
case "$indexed_trim_fault:$mode" in
  0:*|1:--indexed-format) ;;
  *) printf 'VM_INDEXED_TRIM_FAULT must be 0 or 1 and requires the indexed partition probe\n' >&2; exit 2 ;;
esac
nvme_sector=${VM_NVME_LOGICAL_SECTOR:-512}
case "$nvme_sector:$mode:$concurrent_format" in
  512:*|4096:--indexed-attributes:*|4096:--indexed-format:*|4096:--indexed-mkfs:*|4096:--indexed-salvage:*|4096:--indexed-wide:*|4096:--indexed-write-enospc:*|4096:--indexed-power-cut:*|4096:--indexed-punch-power-cut:*|4096:--indexed-unlink-power-cut:*|4096:--indexed-tmpfile-power-cut:*|4096:--indexed-symlink-power-cut:*|4096:--paged-power-cut:*|4096:--fitrim:*|4096:--paged-fitrim:*|4096:--concurrent-rw:indexed) ;;
  *) printf 'VM_NVME_LOGICAL_SECTOR=4096 requires a compatible indexed or paged NVMe probe\n' >&2; exit 2 ;;
esac
nvme_cache=${VM_NVME_CACHE:-writeback}
case "$nvme_cache" in
  writeback) ;;
  none)
    if [[ "$mode" != --concurrent ]]; then
      printf 'VM_NVME_CACHE=none requires the read-only NVMe concurrency probe\n' >&2
      exit 2
    fi ;;
  *) printf 'VM_NVME_CACHE must be writeback or none\n' >&2; exit 2 ;;
esac
case "$nvme_payload" in
  packed) ;;
  wide)
    if [[ "$mode" != --concurrent ]]; then
      printf 'VM_NVME_PAYLOAD=wide requires the read-only NVMe concurrency probe\n' >&2
      exit 2
    fi ;;
  *) printf 'VM_NVME_PAYLOAD must be packed or wide\n' >&2; exit 2 ;;
esac
qemu=${QEMU:-qemu-system-x86_64}
vcpus=${VM_VCPUS:-2}
memory_mib=${VM_MEMORY_MIB:-768}
if [[ ! "$memory_mib" =~ ^[1-9][0-9]*$ ]]; then
  printf 'VM_MEMORY_MIB must be a positive integer\n' >&2
  exit 2
fi
if [[ ! "$vcpus" =~ ^[1-9][0-9]*$ ]]; then
  printf 'VM_VCPUS must be a positive integer\n' >&2
  exit 2
fi
if (( nvme )) && [[ "$vcpus" == 1 ]]; then
  printf 'NVMe tests require at least two vCPUs for blk-mq queue verification\n' >&2
  exit 2
fi
cc=${GUEST_CC:-cc}
log=${VM_LOG:-build/vm.log}
module=${MODULE:-kernel/compressfs.ko}
for input in "$KERNEL_IMAGE" "$module"; do
  if [[ ! -r "$input" ]]; then
    printf 'VM input is not readable: %s\n' "$input" >&2
    exit 2
  fi
done
# Older file databases may not recognize an image. Leave its validation to QEMU.
if command -v file >/dev/null && command -v modinfo >/dev/null; then
  image_release=$(LC_ALL=C file -b -- "$KERNEL_IMAGE" |
    sed -nE 's/^Linux kernel x86 boot executable, bzImage, version ([^[:space:]]+).*/\1/p')
  if [[ -n "$image_release" ]] && module_release=$(modinfo -F vermagic "$module" 2>/dev/null); then
    module_release=${module_release%% *}
    if [[ "$image_release" != "$module_release" ]]; then
      printf 'VM kernel release %s does not match module release %s\n' \
        "$image_release" "$module_release" >&2
      exit 2
    fi
  fi
fi
tools_dir=${CARGO_TARGET_DIR:-target}/release
mkfs=${MKFS:-$tools_dir/mkcompressfs}
fsck=${FSCK:-$tools_dir/fsck-compressfs}
mkfs_helper=${MKFS_HELPER:-$tools_dir/mkfs-compressfs}
cfsstat=${CFSSTAT:-$tools_dir/cfsstat}
mkdir -p "$(dirname "$log")" build
: > "$log"
work=$(mktemp -d "$PWD/build/vm.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
export TMPDIR="$work"
mkdir -p "$work/root/"{dev,mnt,fixtures}
"$cc" -static -O2 -Wall -Wextra -Werror tests/guest.c -o "$work/root/init"
stage_module() {
  case "$1" in
    *.zst) zstd -qdc -- "$1" > "$2" ;;
    *.xz) xz -dc -- "$1" > "$2" ;;
    *.gz) gzip -dc -- "$1" > "$2" ;;
    *) cp -- "$1" "$2" ;;
  esac
}
stage_module "$module" "$work/root/compressfs.ko"

stage_tool() {
  install -Dm755 -- "$1" "$work/root$2"
  local interpreter libraries path source normalized
  local toolchain=${3:-} guest_prefix=${4:-}
  local library_path="${GUEST_FSCK_RUNTIME:+$GUEST_FSCK_RUNTIME:}${LD_LIBRARY_PATH:-}"
  local -a paths
  if [[ -n "$toolchain" ]]; then
    library_path="$toolchain/lib/lean:$toolchain/lib${library_path:+:$library_path}"
  fi
  # The host supplies a userspace runtime compatible with the guest CPU.
  interpreter=$(LC_ALL=C readelf -lW "$1" | sed -n 's/.*Requesting program interpreter: \([^]]*\)].*/\1/p')
  if [[ -n "$interpreter" ]]; then
    libraries=$(LC_ALL=C LD_LIBRARY_PATH="$library_path" ldd "$1")
    if [[ "$libraries" == *"not found"* ]]; then
      printf '%s\n' "$libraries" >&2
      exit 1
    fi
    mapfile -t paths < <(awk '$2 == "=>" && $3 ~ /^\// {print $3}' <<< "$libraries")
    for path in "$interpreter" "${paths[@]}"; do
      if [[ -n "$toolchain" ]]; then
        normalized=$(realpath -ms -- "$path")
        if [[ "$normalized" == "$toolchain/"* ]]; then
          install -Dm755 -- "$normalized" "$work/root$guest_prefix/${normalized#"$toolchain/"}"
          continue
        fi
      fi
      source=$path
      if [[ -n "${GUEST_FSCK_RUNTIME:-}" ]]; then
        source=$GUEST_FSCK_RUNTIME/${path##*/}
        if [[ "$path" == "$GUEST_FSCK_RUNTIME/"* ]]; then
          path=/usr/lib/${path##*/}
        fi
      fi
      install -Dm755 -- "$source" "$work/root$path"
    done
  fi
}

stage_partition_lean() {
  local lean_toolchain file
  lean_builds=${VM_LEAN_BUILDS:-1}
  [[ "$lean_builds" =~ ^[1-9][0-9]*$ ]] || { printf 'VM_LEAN_BUILDS must be a positive decimal integer\n' >&2; exit 2; }
  lean_toolchain=$(realpath -e -- "$VM_LEAN_TOOLCHAIN")
  stage_tool "$lean_toolchain/bin/lean" /opt/lean/bin/lean "$lean_toolchain" /opt/lean
  for file in "$lean_toolchain"/lib/lean/Init/Prelude.*; do
    install -Dm644 "$file" "$work/root/opt/lean/lib/lean/Init/${file##*/}"
  done
  install -Dm644 tests/lean/Fixture.lean "$work/root/fixtures/Fixture.lean"
  python3 - "$work/root/fixtures/Fixture.lean" "$1" <<'LEAN_FIXTURE'
import pathlib
import sys

# Force the compiler's object and generated C to span multiple chunks.
with pathlib.Path(sys.argv[1]).open("a") as fixture:
    for index in range(int(sys.argv[2])):
        fixture.write(f"\ndef generated{index} : Nat := stages {index % 4}\n")
LEAN_FIXTURE
  install -Dm644 tests/lean/Consumer.lean "$work/root/fixtures/Consumer.lean"
}

make_nvme_partition() {
  local mib=$1
  truncate -s "$((mib + 2))M" "$work/powercut.cfs"
  python3 - "$work/powercut.cfs" "$nvme_sector" "$mib" <<'PARTITION'
import struct
import sys

mib = 1024 * 1024
sector = int(sys.argv[2])
length = int(sys.argv[3]) * mib
mbr = bytearray(512)
struct.pack_into("<I", mbr, 440, 0x53c0f501)
struct.pack_into("<B3xB3xII", mbr, 446, 0, 0x83, mib // sector, length // sector)
mbr[510:] = b"\x55\xaa"
with open(sys.argv[1], "r+b") as disk:
    disk.write(mbr)
    disk.seek(mib - 4096)
    disk.write(b"guard-before")
    disk.seek(mib + length - 4096)
    disk.write(b"stale")
    disk.seek(mib + length)
    disk.write(b"guard")
PARTITION
  dd if="$work/powercut.cfs" of="$work/partition-before" bs=1M count=1 status=none
  dd if="$work/powercut.cfs" of="$work/partition-after" bs=1M skip="$((mib + 1))" count=1 status=none
}

check_nvme_partition() {
  local mib=$1
  cmp "$work/partition-before" <(dd if="$work/powercut.cfs" bs=1M count=1 status=none)
  cmp "$work/partition-after" <(dd if="$work/powercut.cfs" bs=1M skip="$((mib + 1))" count=1 status=none)
  dd if="$work/powercut.cfs" of="$work/partition.cfs" bs=1M skip=1 count="$mib" conv=sparse status=none
  "$fsck" -n "$work/partition.cfs" | tee -a "$log"
}

timed_indexed_fsck() {
  local phase=$1
  local TIMEFORMAT="Indexed fsck ($phase): %3R seconds"

  { time "$fsck" -n "$work/powercut.cfs"; } 2>&1 | tee -a "$log"
}

if (( nvme )) && [[ -n "${NVME_MODULES:-}" ]]; then
  IFS=: read -ra nvme_modules <<< "$NVME_MODULES"
  mkdir "$work/root/modules"
  for i in "${!nvme_modules[@]}"; do
    stage_module "${nvme_modules[i]}" "$work/root/modules/$i.ko"
  done
fi

if [[ "$mode" == --concurrent* ]]; then
  args=()
  for i in {0..3}; do
    python3 -c 'import hashlib, sys
i = int(sys.argv[1])
for chunk in range(128):
    fill = bytes([i * 32 + chunk])
    if sys.argv[2] == "wide":
        # Keep the sampled page identical and force about 64 KiB of I/O per chunk.
        noise = hashlib.shake_128(bytes([i, chunk])).digest(65536)
        sys.stdout.buffer.write(fill * 4096 + noise + fill * (65536 - 4096))
    else:
        sys.stdout.buffer.write(fill * 131072)' "$i" "$nvme_payload" > "$work/file$i"
    args+=(--file "file$i" "$work/file$i")
  done
  if [[ "$nvme_payload" == wide ]]; then
    python3 -c 'import sys, zlib
with open(sys.argv[1], "rb") as source:
    crc = 0
    while chunk := source.read(131072):
        crc = zlib.crc32(chunk, crc)
print(f"{crc:08x}")' "$work/file0" > "$work/root/fixtures/nvme-file0.crc"
  fi
  if [[ "$mode" == --concurrent-rw && "$concurrent_format" == indexed ]]; then
    mkdir "$work/tree"
    mv "$work/"file{0..3} "$work/tree/"
    touch "$work/tree/"writer{,2}
    "$mkfs" --indexed format "$work/powercut.cfs" $(((sustained_headroom + sustained_mib) * 1024 * 1024)) \
      1f43bf7fc46843c0a82cfca781a438cc "$work/tree"
  elif [[ "$mode" == --concurrent-rw ]]; then
    "$mkfs" --v2 format "$work/powercut.cfs" $((72 * 1024 * 1024)) \
      1f43bf7fc46843c0a82cfca781a438cc file{0..3} writer writer2
    for i in {0..3}; do
      for start in {0..112..16}; do
        dd if="$work/file$i" of="$work/batch" bs=131072 skip="$start" count=16 status=none
        "$mkfs" --v2 write "$work/powercut.cfs" "file$i" "$((start * 131072))" "$work/batch"
      done
      for chunk in {0..127}; do
        "$mkfs" --v2 recompress "$work/powercut.cfs" "file$i" "$chunk" 10
      done
    done
  else
    "$mkfs" "$work/powercut.cfs" "${args[@]}"
  fi
elif [[ "$mode" == --orphan-recovery-fault ]]; then
  format=--v3
  python3 tests/fixtures.py "$work" "$mkfs" --orphan-rotation
  mv "$work/v3-orphan-rotation" "$work/powercut.cfs"
elif [[ "$mode" == --paged-fitrim ]]; then
  stage_tool "$mkfs" /mkcompressfs
  printf 'first' > "$work/sample"
  printf 'other' > "$work/updated"
  python3 -c 'import sys; sys.stdout.buffer.write(b"p" * 4096)' > "$work/expected"
  "$mkfs" --paged format "$work/powercut.cfs" "$((72 * 1024 * 1024))" 829e2b2fcbcd49d7a1dfbd492dfb4320 "$work/sample"
  "$mkfs" --paged overwrite-chunk "$work/powercut.cfs" sample 0 "$work/updated"
  fallocate -l "$((76 * 1024 * 1024))" "$work/powercut.cfs"
  printf 'stale' | dd of="$work/powercut.cfs" bs=4096 seek=6 conv=notrunc status=none
  before_trim=$(stat -c %b "$work/powercut.cfs")
elif [[ "$mode" == --trim || "$mode" == --fitrim ]]; then
  stage_tool "$mkfs" /mkcompressfs
  stage_tool "$fsck" /fsck.compressfs
  capacity=$((2 * 1024 * 1024))
  if [[ "$mode" == --fitrim ]]; then capacity=$((72 * 1024 * 1024)); fi
  "$mkfs" --v3 format "$work/powercut.cfs" "$capacity" 829e2b2fcbcd49d7a1dfbd492dfb4320 sample
  for byte in A B C; do
    python3 -c 'import sys; sys.stdout.buffer.write(sys.argv[1].encode() * 131072)' "$byte" > "$work/expected"
    "$mkfs" --v3 write "$work/powercut.cfs" sample 0 "$work/expected"
  done
  before_trim=$(stat -c %b "$work/powercut.cfs")
elif [[ "$mode" == --indexed-attributes ]]; then
  attribute_fault=${VM_ATTRIBUTE_FAULT:-none}
  if (( nvme )) && [[ "$attribute_fault" == none ]]; then
    stage_tool "$mkfs_helper" /mkfs.compressfs
    truncate -s $((8 * 4096)) "$work/blank-attributes.cfs"
  fi
  if [[ "$attribute_fault" == none ]]; then
    stage_tool "$cfsstat" /cfsstat
    if [[ "${VM_ATTRIBUTE_TOOLS:-0}" == 1 ]]; then
      for tool in cp tar; do
        if [[ -n "${GUEST_PARTITION_TOOLS:-}" ]]; then
          stage_tool "$GUEST_PARTITION_TOOLS/$tool" "/bin/$tool"
        else
          stage_tool "$(command -v "$tool")" "/bin/$tool"
        fi
      done
    fi
  fi
  mkdir "$work/tree"
  printf 'attribute volume' > "$work/tree/sample"
  "$mkfs" --indexed format "$work/powercut.cfs" 1048576 \
    829e2b2fcbcd49d7a1dfbd492dfb4320 "$work/tree" --attribute-format
  python3 - "$work/powercut.cfs" <<'ATTRIBUTES'
import struct
import sys
import zlib

block = 4096
address, value_offset = 253 * block, 254 * block
name, value = b"user.fixture", b"X" * 4097
leaf = bytearray(block)
struct.pack_into("<8sQH", leaf, 0, b"CFSXAT01", address, 2)
cursor = 36
for index, (key, offset, data) in enumerate((
    (name, value_offset, value),
    (b"user.inline", 0, b"a\0b"),
)):
    struct.pack_into("<H", leaf, 32 + 2 * index, cursor)
    struct.pack_into("<QQIIH", leaf, cursor, 2, offset, len(data),
                     zlib.crc32(data) if offset else 0, len(key))
    cursor += 28
    leaf[cursor:cursor + len(key)] = key
    cursor += len(key)
    if not offset:
        leaf[cursor:cursor + len(data)] = data
        cursor += len(data)

def seal(page):
    struct.pack_into("<I", page, block - 4, zlib.crc32(page[:-4]))

seal(leaf)
with open(sys.argv[1], "r+b") as image:
    for offset in (0, block):
        image.seek(offset)
        checkpoint = bytearray(image.read(block))
        struct.pack_into("<Q", checkpoint, 80, address)
        seal(checkpoint)
        image.seek(offset)
        image.write(checkpoint)
    image.seek(address)
    image.write(leaf)
    image.write(value)
ATTRIBUTES
  "$fsck" -n "$work/powercut.cfs"
  cp --sparse=always "$work/powercut.cfs" "$work/bad-attributes.cfs"
  printf 'Y' | dd of="$work/bad-attributes.cfs" bs=4096 seek=254 conv=notrunc status=none
  python3 - "$work/bad-attributes.cfs" <<'BAD_UUID'
import struct
import sys
import zlib

block = 4096
with open(sys.argv[1], "r+b") as image:
    for offset in (0, block):
        image.seek(offset)
        slot = bytearray(image.read(block))
        slot[23] = 0x22
        struct.pack_into("<I", slot, block - 4, zlib.crc32(slot[:-4]))
        image.seek(offset)
        image.write(slot)
BAD_UUID
  if (( !nvme )) && [[ "$attribute_fault" == none ]]; then
    cp --sparse=always "$work/powercut.cfs" "$work/security-attributes.cfs"
    python3 - "$work/security-attributes.cfs" <<'SECURITY_ATTR'
import struct
import sys
import zlib

block = 4096
address = 253 * block
name = b"security.example"
value = b"label"
leaf = bytearray(block)
struct.pack_into("<8sQH", leaf, 0, b"CFSXAT01", address, 1)
struct.pack_into("<HQQIIH", leaf, 32, 34, 2, 0, len(value), 0, len(name))
leaf[62:62 + len(name) + len(value)] = name + value
struct.pack_into("<I", leaf, block - 4, zlib.crc32(leaf[:-4]))
with open(sys.argv[1], "r+b") as image:
    image.seek(address)
    image.write(leaf)
SECURITY_ATTR
    "$fsck" -n "$work/security-attributes.cfs"
  fi
  if [[ "$attribute_fault" == none || "$attribute_fault" == acl-* ]]; then
    chmod 0640 "$work/tree/sample"
    python3 - "$work/tree" <<'ACL'
import os
import struct
import sys

root = sys.argv[1]
value = struct.pack("<I", 2) + b"".join(
    struct.pack("<HHI", tag, perm, uid & 0xffffffff)
    for tag, perm, uid in ((1, 6, -1), (4, 0, -1), (8, 4, os.getgid()), (16, 4, -1), (32, 0, -1))
)
os.setxattr(os.path.join(root, "sample"), "system.posix_acl_access", value)
os.setxattr(root, "system.posix_acl_default", value)
ACL
    "$mkfs" --indexed format "$work/acl.cfs" 1048576 \
      829e2b2fcbcd49d7a1dfbd492dfb4321 "$work/tree" --attribute-format
    "$fsck" -n "$work/acl.cfs"
  fi
elif [[ "$mode" == --indexed-format ]]; then
  if [[ -n "${VM_LEAN_TOOLCHAIN:-}" ]]; then
    stage_partition_lean 512
  fi
  stage_tool "$mkfs" /mkcompressfs
  stage_tool "$fsck" /sbin/fsck.compressfs
  ln -s /sbin/fsck.compressfs "$work/root/fsck.compressfs"
  stage_tool "$cfsstat" /cfsstat
  for tool in chmod cp fsck install ln modprobe mount mv rm tar touch; do
    guest_path=/bin/$tool
    if [[ "$tool" == modprobe ]]; then guest_path=/sbin/modprobe; fi
    if [[ -n "${GUEST_PARTITION_TOOLS:-}" ]]; then
      stage_tool "$GUEST_PARTITION_TOOLS/$tool" "$guest_path"
    else
      stage_tool "$(command -v "$tool")" "$guest_path"
    fi
  done
  kernel_release=$(modinfo -F vermagic "$work/root/compressfs.ko")
  kernel_release=${kernel_release%% *}
  module_dir="$work/root/lib/modules/$kernel_release"
  install -Dm644 "$work/root/compressfs.ko" "$module_dir/updates/compressfs/compressfs.ko"
  touch "$module_dir/"{modules.order,modules.builtin,modules.builtin.modinfo}
  depmod -b "$work/root" "$kernel_release"
  mkdir -p "$work/root/tree/inside"
  python3 -c 'import sys; sys.stdout.buffer.write(b"I" * 131072 + b"tail")' > "$work/root/tree/sample"
  printf 'nested' > "$work/root/tree/inside/sample"
  make_nvme_partition 1
elif [[ "$mode" == --indexed-mkfs && -n "${VM_VFIO_NVME:-}" ]]; then
  [[ "$VM_VFIO_NVME" =~ ^[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]$ ]]
  if [[ ! "${VM_VFIO_PARTITION_BYTES:-}" =~ ^[1-9][0-9]{0,18}$ ]]; then
    printf 'Set VM_VFIO_PARTITION_BYTES to the exact test partition size in bytes.\n' >&2
    exit 2
  fi
  test "${QEMU_ACCEL:-tcg}" = kvm
  stage_tool "$fsck" /fsck.compressfs
elif [[ "$mode" == --indexed-mkfs && "${VM_EMULATED_PARTITION_CONTENTION:-0}" == 1 ]]; then
  stage_tool "$mkfs_helper" /mkfs.compressfs
  stage_tool "$fsck" /fsck.compressfs
  make_nvme_partition 512
elif [[ "$mode" == --indexed-mkfs ]]; then
  if [[ "${VM_PARTITION_WORKLOAD:-0}" == 1 ]]; then
    "${WORKLOAD_RUSTC:-rustc}" --edition=2021 -O -D warnings tests/partition-workload.rs \
      -o "$work/partition-workload"
    stage_tool "$work/partition-workload" /partition-workload
    stage_tool "$cfsstat" /cfsstat
    if [[ -n "${VM_LEAN_TOOLCHAIN:-}" ]]; then
      stage_partition_lean 4096
    fi
  fi
  stage_tool "$mkfs_helper" /mkfs.compressfs
  stage_tool "$fsck" /fsck.compressfs
  if [[ "${VM_PARTITION_WORKLOAD:-0}" == 1 ]]; then
    make_nvme_partition 64
  else
    truncate -s 1048576 "$work/powercut.cfs"
  fi
elif [[ "$mode" == --indexed-salvage ]]; then
  stage_tool "$fsck" /fsck.compressfs
  stage_module "$LOOP_MODULE" "$work/root/loop.ko"
  mkdir "$work/tree"
  python3 - "$work/tree/sample" <<'PYTHON_PAYLOAD'
import pathlib
import random
import sys

chunk = 128 * 1024
payload = b"A" * chunk + random.Random(0xC0FFEE).randbytes(chunk) + b"C" * chunk
pathlib.Path(sys.argv[1]).write_bytes(payload)
PYTHON_PAYLOAD
  ln -s sample "$work/tree/link"
  ln -s damaged-link-target "$work/tree/bad-link"
  ln -P "$work/tree/bad-link" "$work/tree/bad-link-alias"
  "$mkfs" --indexed format "$work/damaged.cfs" 1048576 829e2b2fcbcd49d7a1dfbd492dfb4320 "$work/tree" --extended-format
  "$fsck" -n "$work/damaged.cfs"
  python3 - "$work/damaged.cfs" "$work/tree/sample" <<'PYTHON_DAMAGE'
import pathlib
import sys

image = pathlib.Path(sys.argv[1])
contents = bytearray(image.read_bytes())
chunk = 128 * 1024
middle = pathlib.Path(sys.argv[2]).read_bytes()[chunk:2 * chunk]
offset = contents.index(middle)
assert contents.find(middle, offset + 1) == -1
contents[offset] ^= 1
target = b"damaged-link-target"
offset = contents.index(target)
assert contents.find(target, offset + 1) == -1
contents[offset] = 0
image.write_bytes(contents)
PYTHON_DAMAGE
  before=$(sha256sum "$work/damaged.cfs")
  result=0
  "$fsck" --salvage-copy "$work/powercut.cfs" "$work/damaged.cfs" || result=$?
  [[ "$result" == 1 ]]
  [[ "$before" == "$(sha256sum "$work/damaged.cfs")" ]]
  "$fsck" -n "$work/powercut.cfs"
elif [[ "$mode" == --indexed-symlink-power-cut ]]; then
  mkdir "$work/tree"
  printf 'seed' > "$work/tree/sample"
  for fixture in full powercut; do
    capacity=32768
    if [[ "$fixture" == powercut ]]; then capacity=65536; fi
    "$mkfs" --indexed format "$work/$fixture.cfs" "$capacity" 829e2b2fcbcd49d7a1dfbd492dfb4320 "$work/tree" --extended-format
  done
elif [[ "$mode" == --indexed-tmpfile-power-cut ]]; then
  stage_tool "$cfsstat" /cfsstat
  mkdir "$work/tree"
  printf 'keep' > "$work/tree/keep"
  "$mkfs" --indexed format "$work/powercut.cfs" 524288 829e2b2fcbcd49d7a1dfbd492dfb4320 "$work/tree" --extended-format
elif [[ "$mode" == --indexed-unlink-power-cut ]]; then
  mkdir "$work/tree"
  printf 'seed' > "$work/tree/sample"
  printf 'keep' > "$work/tree/keep"
  "$mkfs" --indexed format "$work/powercut.cfs" 524288 829e2b2fcbcd49d7a1dfbd492dfb4320 "$work/tree"
elif [[ "$mode" == --paged-unlink-power-cut ]]; then
  printf 'seed' > "$work/sample"
  "$mkfs" --paged format "$work/powercut.cfs" 524288 829e2b2fcbcd49d7a1dfbd492dfb4320 "$work/sample"
elif [[ "$mode" == --indexed-punch-power-cut ]]; then
  if [[ "${VM_INDEXED_DATA_OP:-}" == write && "${VM_INDEXED_PUNCH_FAULT:-}" == final ]]; then
    stage_tool "$cfsstat" /cfsstat
  fi
  mkdir "$work/tree"
  python3 - "$work/tree/sample" <<'PYTHON'
import pathlib
import sys

chunk = 131072
sample = pathlib.Path(sys.argv[1])
sample.write_bytes(b"A" * chunk + b"B" * chunk + b"C" * chunk)
with sample.with_name("tail").open("wb") as tail:
    for _ in range(86):
        tail.write(b"D" * chunk)
PYTHON
  "$mkfs" --indexed format "$work/powercut.cfs" 1048576 829e2b2fcbcd49d7a1dfbd492dfb4320 "$work/tree"
elif [[ "$mode" == --paged-power-cut || "$mode" == --indexed-power-cut ]]; then
  stage_tool "$mkfs" /mkcompressfs
  if [[ "$mode" == --indexed-power-cut ]]; then
    mkdir "$work/root/tree"
    printf 'seed' > "$work/root/tree/sample"
  else
    printf 'seed' > "$work/root/sample"
  fi
  truncate -s 524288 "$work/powercut.cfs"
elif (( paged_flush )); then
  source=()
  if [[ "$mode" != --paged-create-final-flush-fault ]]; then
    printf 'old' > "$work/sample"
    source=("$work/sample")
  fi
  "$mkfs" --paged format "$work/powercut.cfs" 65536 829e2b2fcbcd49d7a1dfbd492dfb4320 "${source[@]}"
elif [[ "$mode" == --indexed-checkpoint-read-fault ]]; then
  stage_tool "$mkfs" /mkcompressfs
  stage_module "$LOOP_MODULE" "$work/root/loop.ko"
  stage_tool "$fsck" /fsck.compressfs
  stage_tool "$cfsstat" /cfsstat
  mkdir "$work/tree"
  printf 'indexed recovery payload' > "$work/tree/sample"
  capacity=65536
  if [[ "${VM_INDEXED_FAULT_SLOT:-0}" == payload* || "${VM_INDEXED_FAULT_SLOT:-0}" == inode ||
        "${VM_INDEXED_FAULT_SLOT:-0}" == extent || "${VM_INDEXED_FAULT_SLOT:-0}" == directory ]]; then
    capacity=4194304
  fi
  "$mkfs" --indexed format "$work/powercut.cfs" "$capacity" 829e2b2fcbcd49d7a1dfbd492dfb4320 "$work/tree"
  "$mkfs" --indexed chmod "$work/powercut.cfs" 2 600
elif [[ "$mode" == --paged-checkpoint-read-fault || "$mode" == --paged-older-root-read-fault ]]; then
  stage_module "$LOOP_MODULE" "$work/root/loop.ko"
  stage_tool "$fsck" /fsck.compressfs
  stage_tool "$mkfs" /mkcompressfs
  printf 'paged recovery payload' > "$work/sample"
  "$mkfs" --paged format "$work/powercut.cfs" 65536 829e2b2fcbcd49d7a1dfbd492dfb4320 "$work/sample"
  if [[ "$mode" == --paged-older-root-read-fault ]]; then
    if [[ "${VM_PAGED_FAULT_ROOT:-older}" == newest ]]; then
      printf 'paged damaged! payload' > "$work/sample"
    fi
    "$mkfs" --paged overwrite-chunk "$work/powercut.cfs" sample 0 "$work/sample"
  else
    python3 - "$work/powercut.cfs" <<'PYTHON'
import struct
import sys
import zlib

with open(sys.argv[1], "r+b") as image:
    page = bytearray(image.read(4096))
    struct.pack_into("<Q", page, 32, 1)
    struct.pack_into("<Q", page, 136, 0)
    struct.pack_into("<I", page, 4092, zlib.crc32(page[:4092]))
    image.write(page)
PYTHON
  fi
elif [[ "$mode" == --indexed-write-enospc ]]; then
  stage_tool "$mkfs" /mkcompressfs
  stage_tool "$fsck" /fsck.compressfs
  mkdir "$work/tree"
  printf 'seed' > "$work/tree/sample"
  blocks=9
  if [[ "${VM_INDEXED_ENOSPC_COLD:-0}" == 1 ]]; then blocks=105; fi
  if [[ "${VM_INDEXED_ENOSPC_PRIVATE:-0}" == 1 ]]; then
    [[ "${VM_INDEXED_ENOSPC_COLD:-0}" == 0 ]]
    blocks=10
    python3 -c 'import sys; sys.stdout.buffer.write(b"A" * 131072 + b"B" * 131072)' > "$work/tree/sample"
  fi
  "$mkfs" --indexed format "$work/powercut.cfs" "$((blocks * 4096))" 829e2b2fcbcd49d7a1dfbd492dfb4320 "$work/tree"
elif [[ "$mode" == --indexed-wide ]]; then
  indexed_wide_extents=${VM_INDEXED_WIDE_EXTENTS:-131073}
  if [[ ! "$indexed_wide_extents" =~ ^[0-9]+$ ]]; then
    printf 'VM_INDEXED_WIDE_EXTENTS must be a decimal extent count\n' >&2
    exit 2
  fi
  case "${VM_INDEXED_WIDE_PAYLOAD:-sparse}" in
    sparse) fixture=--indexed-wide ;;
    compressed) fixture=--indexed-wide-compressed ;;
    compressed-extended) fixture=--indexed-wide-compressed-extended ;;
    *) printf 'VM_INDEXED_WIDE_PAYLOAD must be sparse, compressed, or compressed-extended\n' >&2; exit 2 ;;
  esac
  python3 tests/fixtures.py "$work" "$mkfs" "$fixture" "$indexed_wide_extents" "${VM_INDEXED_WIDE_LAYOUT:-ordered}"
  timed_indexed_fsck preflight
  if [[ "$fixture" == --indexed-wide-compressed ]]; then
    mv "$work/powercut.cfs" "$work/classic.cfs"
    "$mkfs" --indexed convert-copy "$work/classic.cfs" "$work/powercut.cfs"
  fi
elif [[ "$mode" == --v4-limit ]]; then
  python3 tests/fixtures.py "$work" "$mkfs" --v4-limit
elif [[ -n "$mode" ]]; then
  format=--v2
  if [[ "$mode" == --create-fault || "$mode" == --rename-fault ]]; then format=--v3; fi
  names=(sample)
  case "$mode" in
    --writeback-fault|--payload-write-fault|--flush-fault|*-final-flush-fault) names+=(clean) ;;
  esac
  if (( fault_v4 )); then
    format=--v4
    python3 tests/fixtures.py "$work" "$mkfs" --wide-flush
  else
    "$mkfs" "$format" format "$work/powercut.cfs" 2097152 829e2b2fcbcd49d7a1dfbd492dfb4320 "${names[@]}"
  fi
  if [[ "$mode" == --punch-fault ]]; then
    python3 -c 'import sys; sys.stdout.buffer.write(b"P" * (3 * 131072))' > "$work/before-punch"
    "$mkfs" "$format" write "$work/powercut.cfs" sample 0 "$work/before-punch"
  fi
  if [[ ( "$mode" == --checkpoint-read-fault || "$mode" == --read-fault ) && "${GUEST_FSCK:-0}" == 1 ]]; then
    stage_tool "$fsck" /fsck.compressfs
    if [[ "$mode" == --read-fault ]]; then
      stage_module "$LOOP_MODULE" "$work/root/loop.ko"
    fi
  fi
  if [[ "$mode" == --checkpoint-read-fault ]]; then
    printf 'old' > "$work/input"
    "$mkfs" --v2 write "$work/powercut.cfs" sample 0 "$work/input"
    printf 'new' > "$work/input"
    "$mkfs" --v2 write "$work/powercut.cfs" sample 0 "$work/input"
  fi
  if [[ "$mode" == --io-trace || "$mode" == --read-fault ]]; then
    python3 -c 'import sys; sys.stdout.buffer.write(b"Z" * 131072 + b"y" * 131072)' > "$work/input"
    "$mkfs" --v2 write "$work/powercut.cfs" sample 0 "$work/input"
  fi
else
  stage_module "$LOOP_MODULE" "$work/root/loop.ko"
  if [[ "${GUEST_FSCK:-0}" == 1 ]]; then
    stage_tool "$fsck" /fsck.compressfs
    stage_tool "$mkfs" /mkcompressfs
    stage_tool "$mkfs_helper" /mkfs.compressfs
    truncate -s 2M "$work/root/fixtures/format-device"
    stage_tool "$cfsstat" /cfsstat
  fi
  python3 tests/fixtures.py "$work/root/fixtures" "$mkfs"
  if [[ "${GUEST_FSCK:-0}" == 1 ]]; then
    cp --sparse=always "$work/root/fixtures/v2" "$work/root/fixtures/v2-accounting"
  fi
  "$fsck" -n "$work/root/fixtures/v3-appended" >> "$log"
  "$fsck" -n "$work/root/fixtures/v3-retired" >> "$log"
  "$fsck" -n "$work/root/fixtures/v3-nested" >> "$log"
  "$fsck" -n "$work/root/fixtures/v4-wide" >> "$log"
  "$fsck" -n "$work/root/fixtures/v4-upgraded" >> "$log"
  for damage in bad-latest-snapshot bad-slot-zero new-payload-damaged; do
    result=0
    "$fsck" --repair-copy "$work/root/fixtures/v2-repaired-$damage" \
      "$work/root/fixtures/v2-$damage" >> "$log" || result=$?
    [[ "$result" == 1 ]]
    "$fsck" -n "$work/root/fixtures/v2-repaired-$damage" >> "$log"
  done
  result=0
  "$fsck" --salvage-copy "$work/root/fixtures/v2-salvaged" \
    "$work/root/fixtures/v2-bad-payload" >> "$log" 2>&1 || result=$?
  [[ "$result" == 1 ]]
  "$fsck" -n "$work/root/fixtures/v2-salvaged" >> "$log"
fi
if [[ "$mode" == --indexed-mkfs &&
      ( "${VM_VFIO_REPLAY:-0}" == 1 || "${VM_VFIO_CONTENTION:-0}" == 1 ||
        "${VM_EMULATED_PARTITION_CONTENTION:-0}" == 1 ) ]]; then
  "${WORKLOAD_RUSTC:-rustc}" --edition=2021 -O -D warnings tests/partition-workload.rs \
    -o "$work/partition-workload"
  stage_tool "$work/partition-workload" /partition-workload
fi
(
  cd "$work/root"
  find . -print0 | cpio --null --quiet -o -H newc | gzip > "$work/initramfs.gz"
)
qemu_args=(
  "$qemu" -no-user-config -nodefaults
  -machine "${QEMU_MACHINE:-q35}" -accel "${QEMU_ACCEL:-tcg}" -cpu "${QEMU_CPU:-max}"
  -m "${memory_mib}M" -smp "$vcpus" -display none -serial stdio -monitor none -nic none -no-reboot
  -kernel "$KERNEL_IMAGE" -initrd "$work/initramfs.gz"
)
cmdline="console=ttyS0 rdinit=/init panic=-1 ${VM_CMDLINE:-}"
case "${VM_INDEXED_SAFETY_LEVEL:-}" in
  '') ;;
  2|3) cmdline+=" compressfs_test_indexed_safety=$VM_INDEXED_SAFETY_LEVEL" ;;
  *) printf 'VM_INDEXED_SAFETY_LEVEL must be 2 or 3\n' >&2; exit 2 ;;
esac
if (( fault_v4 )); then cmdline+=" compressfs_fault_v4=1"; fi
if [[ "$nvme_payload" == wide ]]; then
  cmdline+=" compressfs_nvme_wide=1"
fi
if [[ -n "${VM_READ_WORKSPACES:-}" ]]; then
  cmdline+=" compressfs_read_workspaces=$VM_READ_WORKSPACES"
fi
attach_nvme() {
  local backing=$1 discard=ignore
  if [[ "$mode" == --trim || "$mode" == --fitrim || "$mode" == --paged-fitrim || "$mode" == --indexed-format ]]; then discard=unmap; fi
  qemu_args+=(
    -drive "if=none,id=cfs,format=raw,cache=$nvme_cache,werror=report,rerror=report,discard=$discard,file=$backing"
    -device "nvme,drive=cfs,serial=compressfs-test,logical_block_size=$nvme_sector,physical_block_size=$nvme_sector"
  )
  cmdline+=" compressfs_nvme=1 compressfs_nvme_sector=$nvme_sector"
}
if [[ ( -z "$mode" || "$mode" == --checkpoint-read-fault || "$mode" == --read-fault ) && "${GUEST_FSCK:-0}" == 1 ]]; then
  cmdline+=" compressfs_fsck=1"
fi
faults='COMPRESSFS_VM_FAIL|BUG:|Oops:|WARNING:|Kernel panic|general protection fault|KASAN:|UBSAN:'
if [[ "${VM_VFIO_CONTENTION:-0}" == 1 || "${VM_EMULATED_PARTITION_CONTENTION:-0}" == 1 ]]; then
  case "${VM_PARTITION_CONTENTION_WORKERS:-4}" in
    1|2|4) cmdline+=" compressfs_contention_workers=${VM_PARTITION_CONTENTION_WORKERS:-4}" ;;
    *) printf 'VM_PARTITION_CONTENTION_WORKERS must be 1, 2, or 4\n' >&2; exit 2 ;;
  esac
fi
if [[ "$mode" == --indexed-mkfs && -n "${VM_VFIO_NVME:-}" ]]; then
  qemu_args+=(-device "vfio-pci,host=$VM_VFIO_NVME")
  vfio_marker=COMPRESSFS_VFIO_INSPECT_PASS
  if [[ "${VM_VFIO_REPLAY:-0}" == 1 ]]; then
    cmdline+=" compressfs_vfio_replay=1"
    vfio_marker=COMPRESSFS_VFIO_REPLAY_PASS
  fi
  if [[ "${VM_VFIO_CONTENTION:-0}" == 1 ]]; then
    cmdline+=" compressfs_partition_contention=1"
    vfio_marker=COMPRESSFS_PARTITION_CONTENTION_PASS
  fi
  timeout --kill-after=10s "${VM_TIMEOUT:-180}" "${qemu_args[@]}" \
    -append "$cmdline compressfs_nvme=1 compressfs_nvme_sector=$nvme_sector compressfs_vfio_partition_bytes=$VM_VFIO_PARTITION_BYTES compressfs_io_probe=vfio-inspect" 2>&1 | tee "$log"
  rg -q "^$vfio_marker[[:space:]]*$" "$log"
  rg -q '^COMPRESSFS_VM_PASS[[:space:]]*$' "$log"
  if rg -n "$faults" "$log"; then exit 1; fi
  exit 0
fi
if [[ "$mode" == --indexed-mkfs && "${VM_EMULATED_PARTITION_CONTENTION:-0}" == 1 ]]; then
  attach_nvme "$work/powercut.cfs"
  timeout --kill-after=10s "${VM_TIMEOUT:-180}" "${qemu_args[@]}" \
    -append "$cmdline compressfs_io_probe=partition-contention" 2>&1 | tee "$log"
  rg -q '^COMPRESSFS_PARTITION_CONTENTION_PASS[[:space:]]*$' "$log"
  rg -q '^COMPRESSFS_VM_PASS[[:space:]]*$' "$log"
  if rg -n "$faults" "$log"; then exit 1; fi
  check_nvme_partition 512
  exit 0
fi
if [[ "$mode" == --indexed-format ]]; then
  drive=$work/powercut.cfs
  backing=$drive
  if (( indexed_trim_fault )); then
    # blkdebug uses 512-byte sectors. Target the partition's last block.
    cat > "$work/trim-blkdebug.conf" <<'RULE'
[inject-error]
event = "none"
iotype = "discard"
sector = "4088"
errno = "5"
RULE
    backing=blkdebug:$work/trim-blkdebug.conf:$drive
    cmdline+=" compressfs_indexed_trim_fault=1"
  fi
  attach_nvme "$backing"
  if [[ -n "${VM_LEAN_TOOLCHAIN:-}" ]]; then
    cmdline+=" compressfs_lean_builds=$lean_builds"
  fi
  timeout --kill-after=10s "${VM_TIMEOUT:-180}" "${qemu_args[@]}" \
    -append "$cmdline compressfs_io_probe=indexed-format" 2>&1 | tee "$log"
  rg -q '^COMPRESSFS_VM_PASS[[:space:]]*$' "$log"
  if [[ -n "${VM_LEAN_TOOLCHAIN:-}" ]]; then
    rg -q '^COMPRESSFS_LEAN_BUILD_PASS[[:space:]]*$' "$log"
    lean_crcs=$(sed -nE 's/^COMPRESSFS_LEAN_REFERENCE_CRC=([0-9a-f]{8},[0-9a-f]{8},[0-9a-f]{8})[[:space:]]*$/\1/p' "$log")
    [[ "$lean_crcs" =~ ^[0-9a-f]{8},[0-9a-f]{8},[0-9a-f]{8}$ ]]
    cmdline+=" compressfs_lean_reference_crc=$lean_crcs"
  fi
  if rg -n "$faults" "$log"; then exit 1; fi
  check_nvme_partition 1
  if (( indexed_trim_fault )); then
    rg -q '^COMPRESSFS_INDEXED_TRIM_FAULT_PASS[[:space:]]*$' "$log"
    exit
  fi
  "$mkfs" --indexed inspect "$work/partition.cfs" | tee "$work/partition-report" | tee -a "$log"
  rg -qx 'filesystem_bytes=1048576' "$work/partition-report"
  rg -qx 'checkpoint_roots=2' "$work/partition-report"
  rg -qx 'retained_only_bytes=0' "$work/partition-report"
  mounted_candidates=$(tr -d '\r' < "$log" | sed -n 's/^VM: indexed mounted recompress_candidates=//p')
  [[ "$mounted_candidates" =~ ^[1-9][0-9]*$ ]]
  rg -qx "recompress_candidates=$mounted_candidates" "$work/partition-report"
  cmp <(head -c 5 /dev/zero) <(dd if="$work/partition.cfs" bs=4096 skip=255 count=1 status=none | head -c 5)
  # Publish a mode change after the last unmount, when orphan retirement
  # can no longer race with the checkpoint we intend to damage.
  "$mkfs" --indexed chmod "$work/partition.cfs" 1 1700
  "$fsck" -n "$work/partition.cfs" | tee -a "$log"
  # Damage the last inode root, so the preceding checkpoint must supply the file.
  survivor=$(python3 - "$work/partition.cfs" <<'DAMAGE'
import struct
import sys

with open(sys.argv[1], "r+b") as image:
    slots = [image.read(4096), image.read(4096)]
    assert all(slot[:8] == b"CFSPG003" for slot in slots)
    latest = max(slots, key=lambda slot: struct.unpack_from("<Q", slot, 32)[0])
    previous = slots[1 - slots.index(latest)]
    inode_root = struct.unpack_from("<Q", latest, 40)[0]
    assert inode_root != struct.unpack_from("<Q", previous, 40)[0]
    image.seek(inode_root)
    image.write(b"bad root")
    print(struct.unpack_from("<Q", previous, 32)[0])
DAMAGE
)
  damaged_hash=$(sha256sum "$work/partition.cfs")
  result=0
  "$fsck" -n "$work/partition.cfs" 2>&1 | tee -a "$log" || result=$?
  [[ "$result" == 4 ]]
  rg -q "repair can use verified sequence $survivor$" "$log"
  [[ $(sha256sum "$work/partition.cfs") == "$damaged_hash" ]]
  result=0
  "$fsck" --repair-copy "$work/recovered.cfs" "$work/partition.cfs" | tee -a "$log" || result=$?
  [[ "$result" == 1 ]]
  "$fsck" -n "$work/recovered.cfs" | tee -a "$log"
  dd if="$work/recovered.cfs" of="$drive" bs=1M seek=1 conv=notrunc status=none
  timeout --kill-after=10s "${VM_TIMEOUT:-180}" "${qemu_args[@]}" \
    -append "$cmdline compressfs_io_probe=indexed-partition-recovered" 2>&1 | tee -a "$log"
  rg -q '^COMPRESSFS_INDEXED_PARTITION_RECOVERY_PASS[[:space:]]*$' "$log"
  if rg -n "$faults" "$log"; then exit 1; fi
  dd if="$work/partition.cfs" of="$drive" bs=1M seek=1 conv=notrunc status=none
  timeout --kill-after=10s "${VM_TIMEOUT:-180}" "${qemu_args[@]}" \
    -append "$cmdline compressfs_io_probe=indexed-partition-in-place" 2>&1 | tee -a "$log"
  [[ $(rg -c '^COMPRESSFS_INDEXED_PARTITION_RECOVERY_PASS[[:space:]]*$' "$log") == 2 ]]
  if rg -n "$faults" "$log"; then exit 1; fi
  dd if="$drive" of="$work/in-place.cfs" bs=1M skip=1 count=1 status=none
  "$fsck" -n "$work/in-place.cfs" | tee -a "$log"
  exit
fi
if [[ "$mode" == --indexed-salvage ]]; then
  (
    attach_nvme "$work/damaged.cfs"
    timeout --kill-after=10s "${VM_TIMEOUT:-180}" "${qemu_args[@]}" \
      -append "$cmdline compressfs_io_probe=indexed-decode-cache-fault"
  ) 2>&1 | tee "$log.decode-cache"
  rg -q '^COMPRESSFS_INDEXED_DECODE_CACHE_PASS[[:space:]]*$' "$log.decode-cache"
  rg -q '^COMPRESSFS_VM_PASS[[:space:]]*$' "$log.decode-cache"
  # Both failures use fsck exit status 8. Check that each injected
  # condition reached its intended error path before the successful retry.
  rg -q '^fsck\.compressfs: .*\(os error 16\)[[:space:]]*$' "$log.decode-cache"
  rg -q '^fsck\.compressfs: .*\(os error 28\)[[:space:]]*$' "$log.decode-cache"
  if rg -n "$faults" "$log.decode-cache"; then exit 1; fi
  [[ "$before" == "$(sha256sum "$work/damaged.cfs")" ]]
fi
if [[ "$mode" == --indexed-symlink-power-cut ]]; then
  (
    attach_nvme "$work/full.cfs"
    timeout --kill-after=10s "${VM_TIMEOUT:-180}" "${qemu_args[@]}" \
      -append "$cmdline compressfs_io_probe=indexed-symlink-full"
  ) 2>&1 | tee "$log"
  rg -q '^COMPRESSFS_VM_PASS[[:space:]]*$' "$log"
  "$fsck" -n "$work/full.cfs" | tee -a "$log"
  for stage in committed preflush final; do
    drive=$work/symlink-$stage.cfs
    cp "$work/powercut.cfs" "$drive"
    probe=indexed-symlink
    backing=$drive
    if [[ "$stage" != committed ]]; then
      probe=indexed-symlink-$stage-fault
      config=$work/symlink-blkdebug.conf
      cat > "$config" <<'RULE'
[inject-error]
event = "flush_to_disk"
errno = "5"
once = "on"
RULE
      if [[ "$stage" == final ]]; then
        cat >> "$config" <<'RULE'
state = "2"

[set-state]
event = "flush_to_disk"
state = "1"
new_state = "2"
RULE
      fi
      backing=blkdebug:$config:$drive
    fi
    (
      attach_nvme "$backing"
      python3 tests/powercut.py "${VM_TIMEOUT:-180}" COMPRESSFS_INDEXED_SYMLINK_CUT "${qemu_args[@]}" \
        -append "$cmdline compressfs_powercut=$probe"
    ) 2>&1 | tee -a "$log"
    "$fsck" -n "$drive" | tee -a "$log"
    report=$("$mkfs" --indexed inspect "$drive")
    if rg -qx 'sequence=0' <<< "$report"; then
      [[ "$stage" != committed ]]
      recovered=old
    else
      rg -qx 'sequence=1' <<< "$report"
      [[ "$stage" != preflush ]]
      recovered=new
    fi
    (
      attach_nvme "$drive"
      timeout --kill-after=10s "${VM_TIMEOUT:-180}" "${qemu_args[@]}" \
        -append "$cmdline compressfs_io_probe=indexed-symlink-recovered-$recovered"
    ) 2>&1 | tee -a "$log"
  done
  [[ $(rg -c '^COMPRESSFS_VM_PASS[[:space:]]*$' "$log") == 4 ]]
  if rg -n "$faults" "$log"; then exit 1; fi
  exit
fi
if [[ "$mode" == --indexed-tmpfile-power-cut ]]; then
  drive=$work/powercut.cfs
  attach_nvme "$drive"
  python3 tests/powercut.py "${VM_TIMEOUT:-180}" COMPRESSFS_INDEXED_TMPFILE_CUT "${qemu_args[@]}" \
    -append "$cmdline compressfs_powercut=indexed-tmpfile" 2>&1 | tee "$log"
  "$fsck" -n "$drive" | tee -a "$log"
  report=$("$mkfs" --indexed inspect "$drive")
  rg -qx 'sequence=2' <<< "$report"
  rg -qx 'orphan_inodes=1' <<< "$report"
  rg -qx 'orphan_allocated_bytes=4096' <<< "$report"
  "$mkfs" --indexed read "$drive" 3 0 4 > "$work/orphan"
  cmp <(printf 'held') "$work/orphan"
  timeout --kill-after=10s "${VM_TIMEOUT:-180}" "${qemu_args[@]}" \
    -append "$cmdline compressfs_io_probe=indexed-tmpfile-recovered" 2>&1 | tee -a "$log"
  rg -q '^COMPRESSFS_VM_PASS[[:space:]]*$' "$log"
  if rg -n "$faults" "$log"; then exit 1; fi
  "$fsck" -n "$drive" | tee -a "$log"
  report=$("$mkfs" --indexed inspect "$drive")
  rg -qx 'sequence=5' <<< "$report"
  rg -qx 'orphan_inodes=0' <<< "$report"
  exit
fi
if [[ "$mode" == --indexed-unlink-power-cut ]]; then
  drive=$work/powercut.cfs
  attach_nvme "$drive"
  python3 tests/powercut.py "${VM_TIMEOUT:-180}" COMPRESSFS_INDEXED_UNLINK_CUT "${qemu_args[@]}" \
    -append "$cmdline compressfs_powercut=indexed-unlink" 2>&1 | tee "$log"
  if rg -n "$faults" "$log"; then exit 1; fi
  "$fsck" -n "$drive" | tee -a "$log"
  report=$("$mkfs" --indexed inspect "$drive")
  rg -qx 'orphan_inodes=1' <<< "$report"
  rg -qx 'orphan_allocated_bytes=4096' <<< "$report"
  rg -qx 'recompress_candidates=0' <<< "$report"
  for metric in retained_metadata_bytes retained_payload_bytes metadata_allocated_bytes checkpoint_slot_bytes; do
    mounted=$(tr -d '\r' < "$log" | rg "^$metric=[0-9]+$")
    offline=$(rg "^$metric=[0-9]+$" <<< "$report")
    if [[ "$mounted" != "$offline" ]]; then
      printf 'Indexed accounting mismatch: mounted %s, offline %s\n' "$mounted" "$offline" >&2
      exit 1
    fi
  done
  # The fixture has a single extent leaf, with one raw chunk per file.
  python3 - "$drive" <<'PYTHON'
import struct
import sys

with open(sys.argv[1], "rb") as image:
    slot = image.read(4096)
    assert struct.unpack_from("<Q", slot, 32)[0] == 2
    root = struct.unpack_from("<Q", slot, 56)[0]
    image.seek(root)
    leaf = image.read(4096)
    assert leaf[:8] == b"CFSEXT01" and leaf[16] == 0
    assert struct.unpack_from("<I", leaf, 20)[0] == 2
    assert struct.unpack_from("<QI", leaf, 112) == (3, 0)
    address = struct.unpack_from("<Q", leaf, 124)[0]
    assert struct.unpack_from("<I", leaf, 152)[0] == 0
    image.seek(address)
    assert image.read(4) == b"held"
PYTHON
  timeout --kill-after=10s "${VM_TIMEOUT:-180}" "${qemu_args[@]}" \
    -append "$cmdline compressfs_io_probe=indexed-unlink-recovered" 2>&1 | tee -a "$log"
  rg -q '^COMPRESSFS_VM_PASS[[:space:]]*$' "$log"
  if rg -n "$faults" "$log"; then exit 1; fi
  "$fsck" -n "$drive" | tee -a "$log"
  rg -q '^Verified indexed sequence 5, 3 inode\(s\), 2 unique payload\(s\)' "$log"
  before=$("$mkfs" --indexed inspect "$drive")
  retained=$(rg '^retained_only_bytes=[0-9]+$' <<< "$before")
  free_before=$(rg '^free_data_bytes=[0-9]+$' <<< "$before")
  retained=${retained#*=}
  free_before=${free_before#*=}
  (( retained > 0 ))
  "$mkfs" --indexed reclaim "$drive" | tee -a "$log"
  after=$("$mkfs" --indexed inspect "$drive")
  rg -qx 'retained_only_bytes=0' <<< "$after"
  rg -qx "free_data_bytes=$((free_before + retained))" <<< "$after"
  for metric in allocated_bytes metadata_allocated_bytes checkpoint_slot_bytes orphan_inodes; do
    rg -Fxq "$(rg "^$metric=[0-9]+$" <<< "$before")" <<< "$after"
  done
  "$fsck" -n "$drive" | tee -a "$log"
  exit
fi
if [[ "$mode" == --paged-unlink-power-cut ]]; then
  drive=$work/powercut.cfs
  attach_nvme "$drive"
  python3 tests/powercut.py "${VM_TIMEOUT:-180}" COMPRESSFS_PAGED_UNLINK_CUT "${qemu_args[@]}" \
    -append "$cmdline compressfs_powercut=paged-unlink" 2>&1 | tee "$log"
  if rg -n "$faults" "$log"; then exit 1; fi
  "$mkfs" --paged inspect "$drive" > "$work/inspect"
  rg -qx 'sequence=2' "$work/inspect"
  rg -qx 'orphan_inode=1' "$work/inspect"
  "$mkfs" --paged read-chunk "$drive" 1 0 > "$work/recovered"
  cmp <(printf 'held') "$work/recovered"
  "$fsck" -n "$drive" | tee -a "$log"
  timeout --kill-after=10s "${VM_TIMEOUT:-180}" "${qemu_args[@]}" \
    -append "$cmdline compressfs_io_probe=paged-unlink-recovered" 2>&1 | tee -a "$log"
  rg -q '^COMPRESSFS_VM_PASS[[:space:]]*$' "$log"
  if rg -n "$faults" "$log"; then exit 1; fi
  "$mkfs" --paged read "$drive" replacement 0 5 > "$work/recovered"
  cmp <(printf 'new!') "$work/recovered"
  "$fsck" -n "$drive" | tee -a "$log"
  exit
fi
if [[ "$mode" == --indexed-punch-power-cut ]]; then
  drive=$work/powercut.cfs
  stage=${VM_INDEXED_PUNCH_FAULT:-}
  operation=${VM_INDEXED_DATA_OP:-punch}
  case "$operation" in punch|write) ;; *) exit 2 ;; esac
  if [[ "$operation" == write ]]; then
    cmdline+=" compressfs_indexed_fault_write=1"
  fi
  clean_qemu_args=("${qemu_args[@]}")
  clean_cmdline=$cmdline
  probe=indexed-punch
  case "$stage" in
    '')
      delay_probe=${VM_INDEXED_SYNC_DELAY:-0}
      case "$delay_probe" in 0|1|freeze|fiemap) ;; *) exit 2 ;; esac
      if [[ "$delay_probe" != 0 ]]; then
        [[ "$operation" == write ]]
        cat > "$work/sync-delay.conf" <<'RULE'
[inject-error]
event = "flush_to_disk"
errno = "0"
delay-ns = "1000000000"
once = "on"
RULE
        attach_nvme "blkdebug:$work/sync-delay.conf:$drive"
        cmdline+=" compressfs_indexed_sync_delay=$delay_probe"
      else
        attach_nvme "$drive"
      fi
      ;;
    preflush|final)
      cat > "$work/punch-blkdebug.conf" <<'RULE'
[inject-error]
event = "flush_to_disk"
errno = "5"
once = "on"
RULE
      if [[ "$stage" == final ]]; then
        cat >> "$work/punch-blkdebug.conf" <<'RULE'
state = "2"

[set-state]
event = "flush_to_disk"
state = "1"
new_state = "2"
RULE
      fi
      attach_nvme "blkdebug:$work/punch-blkdebug.conf:$drive"
      probe=indexed-punch-$stage-fault
      ;;
    *) exit 2 ;;
  esac
  python3 tests/powercut.py "${VM_TIMEOUT:-180}" COMPRESSFS_INDEXED_PUNCH_CUT "${qemu_args[@]}" \
    -append "$cmdline compressfs_powercut=$probe" 2>&1 | tee "$log"
  if rg -n "$faults" "$log"; then exit 1; fi
  "$fsck" -n "$drive" | tee -a "$log"
  "$mkfs" --indexed read "$drive" 2 0 393216 > "$work/current"
  "$mkfs" --indexed inspect "$drive" > "$work/inspect"
  if rg -qx 'sequence=0' "$work/inspect"; then
    [[ -n "$stage" ]]
    cmp "$work/current" "$work/tree/sample"
    recovered_sequence=0
  else
    [[ "$stage" != preflush ]]
    rg -qx 'sequence=1' "$work/inspect"
    recovered_sequence=1
    "$mkfs" --indexed read "$drive" 2 0 393216 --previous > "$work/previous"
    cmp "$work/previous" "$work/tree/sample"
    python3 - "$work/current" "$operation" <<'PYTHON'
import pathlib
import sys

chunk = 131072
if sys.argv[2] == "write":
    expected = b"A" * chunk + b"B" * (chunk - 4) + b"new-data" + b"C" * (chunk - 4)
else:
    expected = b"A" * (chunk - 4) + bytes(chunk + 8) + b"C" * (chunk - 4)
assert pathlib.Path(sys.argv[1]).read_bytes() == expected
PYTHON
  fi
  if [[ "$operation" == write ]]; then
    qemu_args=("${clean_qemu_args[@]}")
    cmdline=$clean_cmdline
    attach_nvme "$drive"
    timeout --kill-after=10s "${VM_TIMEOUT:-180}" "${qemu_args[@]}" \
      -append "$cmdline compressfs_io_probe=indexed-overwrite-recovered compressfs_recovered_sequence=$recovered_sequence" 2>&1 | tee -a "$log"
    rg -q '^COMPRESSFS_INDEXED_OVERWRITE_RECOVERED[[:space:]]*$' "$log"
    if rg -n "$faults" "$log"; then exit 1; fi
    "$fsck" -n "$drive" | tee -a "$log"
    "$mkfs" --indexed inspect "$drive" > "$work/inspect"
    rg -qx "sequence=$((recovered_sequence + 1))" "$work/inspect"
    "$mkfs" --indexed read "$drive" 2 131072 8 > "$work/resumed"
    printf 'resumed!' | cmp - "$work/resumed"
  fi
  exit
fi
if [[ "$mode" == --paged-power-cut || "$mode" == --indexed-power-cut ]]; then
  format=paged
  marker=COMPRESSFS_PAGED_RAW_CUT
  if [[ "$mode" == --indexed-power-cut ]]; then
    format=indexed
    marker=COMPRESSFS_INDEXED_RAW_CUT
  fi
  drive=$work/powercut.cfs
  attach_nvme "$drive"
  python3 tests/powercut.py "${VM_TIMEOUT:-180}" "$marker" "${qemu_args[@]}" \
    -append "$cmdline compressfs_powercut=$format-raw" 2>&1 | tee "$log"
  if rg -n "$faults" "$log"; then exit 1; fi
  python3 -c 'import sys; sys.stdout.buffer.write(b"H" * 131072)' > "$work/expected"
  if [[ "$format" == indexed ]]; then
    "$mkfs" --indexed read-chunk "$drive" 2 0 > "$work/recovered"
  else
    "$mkfs" --paged read "$drive" sample 0 131073 > "$work/recovered"
  fi
  cmp "$work/expected" "$work/recovered"
  "$mkfs" "--$format" inspect "$drive" > "$work/inspect"
  rg -qx 'sequence=1' "$work/inspect"
  rg -qx 'raw_extents=1' "$work/inspect"
  "$fsck" -n "$drive" | tee -a "$log"
  timeout --kill-after=10s "${VM_TIMEOUT:-180}" "${qemu_args[@]}" \
    -append "$cmdline compressfs_io_probe=$format-cold-after-cut" 2>&1 | tee -a "$log"
  rg -q '^COMPRESSFS_VM_PASS[[:space:]]*$' "$log"
  if rg -n "$faults" "$log"; then exit 1; fi
  "$mkfs" "--$format" inspect "$drive" > "$work/inspect"
  rg -qx 'sequence=2' "$work/inspect"
  rg -qx 'zstd_extents=1' "$work/inspect"
  if [[ "$format" == indexed ]]; then
    "$mkfs" --indexed read-chunk "$drive" 2 0 > "$work/recovered"
  else
    "$mkfs" --paged read "$drive" sample 0 131073 > "$work/recovered"
  fi
  cmp "$work/expected" "$work/recovered"
  "$fsck" -n "$drive" | tee -a "$log"
  exit
fi
if (( paged_flush )); then
  drive=$work/powercut.cfs
  if [[ "$mode" == --paged-slot-fault || "$mode" == --paged-batch-fault || "$mode" == --paged-truncate-batch-fault ]]; then
    # With this fixture the first free page follows the committed leaf and payload.
    sector=32
    if [[ "$mode" == --paged-slot-fault ]]; then sector=8; fi
    cat > "$work/blkdebug.conf" <<RULE
[inject-error]
event = "write_aio"
sector = "$sector"
errno = "5"
once = "on"
RULE
  else
    cat > "$work/blkdebug.conf" <<'RULE'
[inject-error]
event = "flush_to_disk"
errno = "5"
once = "on"
RULE
  fi
  # A metadata-only transaction has no writes before its preflush, so
  # QEMU elides that backend flush. Fail the first actual flush in that case.
  if [[ "$mode" == --paged-final-flush-fault ]]; then
    cat >> "$work/blkdebug.conf" <<'RULE'
state = "2"

[set-state]
event = "flush_to_disk"
state = "1"
new_state = "2"
RULE
  fi
  attach_paged_disk() {
    if (( nvme )); then
      attach_nvme "$1"
    else
      qemu_args+=(-drive "if=virtio,format=raw,cache=writeback,werror=report,file=$1")
    fi
  }
  restart_args=("${qemu_args[@]}")
  restart_cmdline=$cmdline
  attach_paged_disk "blkdebug:$work/blkdebug.conf:$drive"
  python3 tests/powercut.py "${VM_TIMEOUT:-180}" COMPRESSFS_PAGED_FLUSH_CUT "${qemu_args[@]}" \
    -append "$cmdline compressfs_powercut=${mode#--}" 2>&1 | tee "$log"
  if rg -n "$faults" "$log"; then exit 1; fi
  case "$mode" in
    --paged-create-final-flush-fault)
      "$mkfs" --paged inspect "$drive" > "$work/inspect"
      if rg -qx 'sequence=1' "$work/inspect"; then
        "$mkfs" --paged read "$drive" created 0 1 > "$work/recovered"
        test ! -s "$work/recovered"
        recovery=paged-recovered-created
      else
        rg -qx 'sequence=0' "$work/inspect"
        recovery=paged-recovered-empty
      fi
      ;;
    --paged-rename-final-flush-fault)
      if "$mkfs" --paged read "$drive" renamed 0 4 > "$work/recovered"; then
        recovery=paged-recovered-renamed
      else
        "$mkfs" --paged read "$drive" sample 0 4 > "$work/recovered"
        recovery=paged-recovered-old
      fi
      cmp "$work/sample" "$work/recovered"
      ;;
    *)
      "$mkfs" --paged read "$drive" sample 0 4 > "$work/recovered"
      recovery=paged-recovered-old
      if [[ "$mode" == --paged-final-flush-fault ]] && cmp -s <(printf 'new!') "$work/recovered"; then
        recovery=paged-recovered-new
      else
        cmp "$work/sample" "$work/recovered"
      fi
      ;;
  esac
  "$fsck" -n "$drive" | tee -a "$log"
  qemu_args=("${restart_args[@]}")
  cmdline=$restart_cmdline
  attach_paged_disk "$drive"
  timeout --kill-after=10s "${VM_TIMEOUT:-180}" "${qemu_args[@]}" \
    -append "$cmdline compressfs_io_probe=$recovery" 2>&1 | tee -a "$log"
  rg -q '^COMPRESSFS_VM_PASS[[:space:]]*$' "$log"
  if rg -n "$faults" "$log"; then exit 1; fi
  case "$recovery" in
    paged-recovered-created|paged-recovered-empty)
      recovered_name=created
      : > "$work/recovered"
      ;;
    paged-recovered-renamed) recovered_name=renamed ;;
    *) recovered_name=sample ;;
  esac
  printf R >> "$work/recovered"
  "$mkfs" --paged read "$drive" "$recovered_name" 0 6 > "$work/resumed"
  cmp "$work/recovered" "$work/resumed"
  "$fsck" -n "$drive" | tee -a "$log"
  exit
fi
if [[ "$mode" == --power-cut || "$mode" == --writeback-fault || "$mode" == --flush-fault || "$mode" == *-final-flush-fault || "$mode" == --payload-write-fault || "$mode" == --punch-fault || "$mode" == --reclaim-fault || "$mode" == --orphan-recovery-fault || "$mode" == --create-fault || "$mode" == --rename-fault ]]; then
  drive=$work/powercut.cfs
  marker=COMPRESSFS_CUT_AFTER_FSYNC
  guest_mode=1
  python3 -c 'import sys; sys.stdout.buffer.write(b"Z" * 131072 + b"native checkpoint before abrupt VM stop")' > "$work/expected"
  pass=COMPRESSFS_POWER_CUT_PASS
  if [[ "$mode" == --reclaim-fault ]]; then
    # Sequences 1 and 2 use banks 1 and 2. Reclaim sequence 3 uses bank 0.
    cat > "$work/blkdebug.conf" <<'RULE'
[inject-error]
event = "write_aio"
sector = "16"
errno = "5"
RULE
    drive=blkdebug:$work/blkdebug.conf:$drive
    marker=COMPRESSFS_CUT_AFTER_RECLAIM_ERROR
    guest_mode=reclaim-error
    pass=COMPRESSFS_RECLAIM_FAULT_PASS
  elif [[ "$mode" == --flush-fault || "$mode" == *-final-flush-fault ]]; then
    cat > "$work/blkdebug.conf" <<'RULE'
[inject-error]
event = "flush_to_disk"
errno = "5"
RULE
    # NVMe can retry a failed command. Keep failing the selected flush on
    # that transport so a successful retry cannot mask the guest test.
    if (( !nvme )); then
      printf 'once = "on"\n' >> "$work/blkdebug.conf"
    fi
    drive=blkdebug:$work/blkdebug.conf:$drive
    marker=COMPRESSFS_CUT_AFTER_WRITEBACK_ERROR
    if [[ "$mode" == *-final-flush-fault ]]; then
      # Let the payload and metadata flush succeed, then fail the checkpoint flush.
      cat >> "$work/blkdebug.conf" <<'RULE'
state = "2"

[set-state]
event = "flush_to_disk"
state = "1"
new_state = "2"
RULE
      guest_mode=final-flush-error
      pass=COMPRESSFS_FINAL_FLUSH_FAULT_PASS
      if [[ "$mode" == --sync-final-flush-fault ]]; then
        guest_mode=sync-final-flush-error
        pass=COMPRESSFS_SYNC_FINAL_FLUSH_FAULT_PASS
      fi
    else
      guest_mode=flush-error
      pass=COMPRESSFS_FLUSH_FAULT_PASS
      : > "$work/expected"
    fi
  elif [[ "$mode" != --power-cut ]]; then
    sector=8
    pass=COMPRESSFS_WRITEBACK_FAULT_PASS
    if [[ "$mode" == --payload-write-fault ]]; then
      # Fail the first block of the second allocation in the same window.
      sector=1808
      pass=COMPRESSFS_PAYLOAD_WRITE_FAULT_PASS
    fi
    if [[ "$mode" == --punch-fault ]]; then
      # The seed write published slot 1. Fail slot 0 after the edge payload.
      sector=0
      pass=COMPRESSFS_PUNCH_FAULT_PASS
    fi
    cat > "$work/blkdebug.conf" <<RULE
[inject-error]
event = "write_aio"
sector = "$sector"
errno = "5"
RULE
    drive=blkdebug:$work/blkdebug.conf:$drive
    marker=COMPRESSFS_CUT_AFTER_WRITEBACK_ERROR
    guest_mode=error
    if [[ "$mode" == --create-fault || "$mode" == --rename-fault ]]; then
      marker=COMPRESSFS_CUT_AFTER_NAMESPACE_ERROR
      if [[ "$mode" == --create-fault ]]; then
        guest_mode=create-error
        pass=COMPRESSFS_CREATE_FAULT_PASS
      else
        guest_mode=rename-error
        pass=COMPRESSFS_RENAME_FAULT_PASS
      fi
    fi
    : > "$work/expected"
    if [[ "$mode" == --orphan-recovery-fault ]]; then
      # Slot 1 publishes sequence 3. Let the subsequent read-only mount read it.
      printf 'once = "on"\n' >> "$work/blkdebug.conf"
      marker=COMPRESSFS_CUT_AFTER_ORPHAN_RECOVERY_ERROR
      guest_mode=orphan-recovery-error
      pass=COMPRESSFS_ORPHAN_RECOVERY_FAULT_PASS
    fi
    if [[ "$mode" == --punch-fault ]]; then
      marker=COMPRESSFS_CUT_AFTER_PUNCH_ERROR
      guest_mode=punch-error
      cp "$work/before-punch" "$work/expected"
    fi
  fi
  if (( nvme )); then
    restart_args=("${qemu_args[@]}")
    restart_cmdline=$cmdline
    attach_nvme "$drive"
  else
    qemu_args+=(-drive "if=virtio,format=raw,cache=writeback,werror=report,file=$drive")
  fi
  python3 tests/powercut.py "${VM_TIMEOUT:-180}" "$marker" "${qemu_args[@]}" \
    -append "$cmdline compressfs_powercut=$guest_mode" 2>&1 | tee "$log"
  if rg -n "$faults" "$log"; then exit 1; fi
  if [[ "$mode" == --writeback-fault || "$mode" == --payload-write-fault ]]; then
    rg -q 'unmount discards pending writes after checkpoint error -5 at stage [1-9]' "$log"
  fi
  recovered_name=sample
  if [[ "$mode" == --orphan-recovery-fault ]]; then recovered_name=next; fi
  "$mkfs" "$format" read "$work/powercut.cfs" "$recovered_name" > "$work/recovered"
  if [[ "$mode" != *-final-flush-fault || -s "$work/recovered" ]]; then
    cmp "$work/expected" "$work/recovered"
  fi
  if [[ "$mode" == --create-fault || "$mode" == --rename-fault ]]; then
    if "$mkfs" "$format" read "$work/powercut.cfs" failed-name > "$work/new" 2> "$work/create-error"; then
      printf 'Failed namespace mutation is visible in the recovered image\n' >&2
      exit 1
    fi
    rg -q 'entity not found' "$work/create-error"
  fi
  "$mkfs" "$format" verify "$work/powercut.cfs" | tee -a "$log"
  if [[ "$mode" == --reclaim-fault || "$mode" == --orphan-recovery-fault ]]; then
    rg -q '^Verified sequence 2, 2 valid checkpoint' "$log"
  fi
  if [[ "$mode" == --flush-fault ]]; then
    rg -q '^Verified sequence 0, 1 valid checkpoint' "$log"
  fi
  if [[ "$mode" == *-final-flush-fault ]]; then
    if [[ -s "$work/recovered" ]]; then
      rg -q "^Verified sequence $((1 + fault_v4)), 2 valid checkpoint" "$log"
    elif (( fault_v4 )); then
      rg -q '^Verified sequence 1, [12] valid checkpoint' "$log"
    else
      rg -q '^Verified sequence 0, 1 valid checkpoint' "$log"
    fi
  fi
  if (( nvme )) && [[ "$mode" == --flush-fault || "$mode" == *-final-flush-fault ]]; then
    restart_mode=recovered-old
    if [[ -s "$work/recovered" ]]; then restart_mode=recovered-published; fi
    qemu_args=("${restart_args[@]}")
    cmdline=$restart_cmdline
    attach_nvme "$work/powercut.cfs"
    timeout --kill-after=10s "${VM_TIMEOUT:-180}" "${qemu_args[@]}" \
      -append "$cmdline compressfs_io_probe=$restart_mode" 2>&1 | tee -a "$log"
    rg -q '^COMPRESSFS_NVME_RECOVERY_MOUNT_PASS[[:space:]]*$' "$log"
    rg -q '^COMPRESSFS_VM_PASS[[:space:]]*$' "$log"
    if rg -n "$faults" "$log"; then exit 1; fi
    printf R >> "$work/recovered"
    "$mkfs" "$format" read "$work/powercut.cfs" sample > "$work/after-restart"
    cmp "$work/recovered" "$work/after-restart"
    "$fsck" -n "$work/powercut.cfs" | tee -a "$log"
  fi
  printf '%s\n' "$pass" | tee -a "$log"
  exit
fi

probe_marker=
if [[ "$mode" == --indexed-write-enospc ]]; then
  cmdline+=" compressfs_io_probe=indexed-write-enospc"
  if [[ "${VM_INDEXED_ENOSPC_COLD:-0}" == 1 ]]; then cmdline+=" compressfs_enospc_cold=1"; fi
  if [[ "${VM_INDEXED_ENOSPC_PRIVATE:-0}" == 1 ]]; then cmdline+=" compressfs_enospc_private=1"; fi
  probe_marker=COMPRESSFS_INDEXED_WRITE_ENOSPC_PASS
elif [[ "$mode" == --indexed-mkfs ]]; then
  cmdline+=" compressfs_io_probe=indexed-mkfs"
  if [[ "${VM_PARTITION_WORKLOAD:-0}" == 1 && "${VM_PARTITION_NAMESPACE:-0}" == 1 ]]; then
    cmdline+=" compressfs_qualification_namespace=1"
  fi
  if [[ "${VM_PARTITION_WORKLOAD:-0}" == 1 && -n "${VM_LEAN_TOOLCHAIN:-}" ]]; then
    cmdline+=" compressfs_lean_builds=$lean_builds"
  fi
  probe_marker=COMPRESSFS_INDEXED_MKFS_PASS
elif [[ "$mode" == --indexed-attributes ]]; then
  attribute_image=$work/powercut.cfs
  if [[ "$attribute_fault" == acl-* ]]; then
    attribute_image=$work/acl.cfs
  fi
  drive=$attribute_image
  case "$attribute_fault" in
    none)
      cmdline+=" compressfs_io_probe=indexed-attributes"
      if [[ "${VM_ATTRIBUTE_TOOLS:-0}" == 1 ]]; then
        cmdline+=" compressfs_attribute_tools=1"
      fi
      probe_marker=COMPRESSFS_INDEXED_ATTRIBUTES_PASS
      ;;
    cut|acl-cut)
      cmdline+=" compressfs_io_probe=indexed-attributes-$attribute_fault"
      ;;
    preflush|final|acl-preflush|acl-final)
      cat > "$work/attribute-flush.conf" <<'RULE'
[inject-error]
event = "flush_to_disk"
errno = "5"
once = "on"
RULE
      if [[ "$attribute_fault" == *final ]]; then
        cat >> "$work/attribute-flush.conf" <<'RULE'
state = "2"

[set-state]
event = "flush_to_disk"
state = "1"
new_state = "2"
RULE
      fi
      drive=blkdebug:$work/attribute-flush.conf:$drive
      cmdline+=" compressfs_io_probe=indexed-attributes-$attribute_fault"
      probe_marker=COMPRESSFS_INDEXED_ATTRIBUTE_FAULT_PASS
      ;;
    *) printf 'Invalid VM_ATTRIBUTE_FAULT: %s\n' "$attribute_fault" >&2; exit 2 ;;
  esac
  if (( nvme )) && [[ "$attribute_fault" == *cut ]]; then
    attach_nvme "$attribute_image"
  elif (( nvme )); then
    [[ "$attribute_fault" == none ]] || { echo "NVMe attribute mode supports normal and abrupt-stop probes" >&2; exit 2; }
    qemu_args+=(-device "nvme,id=attribute-nvme,serial=compressfs-xattr")
    nsid=0
    for fixture in "$attribute_image" "$work/bad-attributes.cfs" "$work/acl.cfs" "$work/blank-attributes.cfs"; do
      nsid=$((nsid + 1))
      qemu_args+=(
        -drive "if=none,id=attribute-$nsid,format=raw,cache=$nvme_cache,file=$fixture"
        -device "nvme-ns,bus=attribute-nvme,drive=attribute-$nsid,nsid=$nsid,logical_block_size=$nvme_sector,physical_block_size=$nvme_sector"
      )
    done
    cmdline+=" compressfs_nvme=1 compressfs_nvme_sector=$nvme_sector"
  else
    qemu_args+=(-drive "if=virtio,index=0,format=raw,cache=writeback,werror=report,file=$drive")
    if [[ "$attribute_fault" == none ]]; then
      qemu_args+=(-drive "if=virtio,index=1,format=raw,file=$work/bad-attributes.cfs")
      qemu_args+=(-drive "if=virtio,index=2,format=raw,file=$work/acl.cfs")
      qemu_args+=(-drive "if=virtio,index=3,format=raw,file=$work/security-attributes.cfs")
    fi
  fi
elif [[ "$mode" == --indexed-salvage ]]; then
  cmdline+=" compressfs_io_probe=indexed-salvage"
  probe_marker=COMPRESSFS_INDEXED_SALVAGE_PASS
elif [[ "$mode" == --indexed-wide ]]; then
  cmdline+=" compressfs_io_probe=indexed-wide compressfs_indexed_wide_extents=$indexed_wide_extents"
  if [[ "${VM_INDEXED_WIDE_BATCH:-0}" == 1 ]]; then
    cmdline+=" compressfs_indexed_wide_batch=1"
  fi
  if [[ "${VM_INDEXED_WIDE_LAYOUT:-ordered}" == permuted ]]; then
    cmdline+=" compressfs_indexed_wide_permuted=1"
  fi
  if [[ "$fixture" == --indexed-wide-compressed* ]]; then
    cmdline+=" compressfs_indexed_wide_compressed=1"
  fi
  probe_marker=COMPRESSFS_INDEXED_WIDE_PASS
elif [[ "$mode" == --v4-limit ]]; then
  qemu_args+=(-drive "if=virtio,format=raw,cache=writeback,werror=report,file=$work/powercut.cfs")
  cmdline+=" compressfs_io_probe=v4-limit"
  probe_marker=COMPRESSFS_V4_LIMIT_PASS
elif [[ "$mode" == --indexed-checkpoint-read-fault ]]; then
  slot=${VM_INDEXED_FAULT_SLOT:-0}
  if [[ "$slot" == payload* || "$slot" == inode || "$slot" == extent || "$slot" == directory ]]; then
    fault_offset=$(python3 - "$work/powercut.cfs" "$slot" <<'INDEXED_READ_FAULT'
import struct
import sys
import zlib

block = 4096
with open(sys.argv[1], "r+b") as image:
    image.seek(block)
    checkpoint = bytearray(image.read(block))
    root_fields = {"inode": 40, "directory": 48, "extent": 56}
    if sys.argv[2] in root_fields:
        address = 2 * 1024 * 1024
        root_field = root_fields[sys.argv[2]]
        image.seek(struct.unpack_from("<Q", checkpoint, root_field)[0])
        page = bytearray(image.read(block))
        struct.pack_into("<Q", page, 8, address)
        struct.pack_into("<I", page, block - 4, zlib.crc32(page[:-4]))
        image.seek(address)
        image.write(page)
        struct.pack_into("<Q", checkpoint, root_field, address)
        struct.pack_into("<I", checkpoint, block - 4, zlib.crc32(checkpoint[:-4]))
        image.seek(block)
        image.write(checkpoint)
        print(address)
        sys.exit(0)
    old_root = struct.unpack_from("<Q", checkpoint, 56)[0]
    image.seek(old_root)
    leaf = bytearray(image.read(block))
    assert leaf[:8] == b"CFSEXT01" and leaf[16] == 0
    assert struct.unpack_from("<I", leaf, 20)[0] == 1
    assert struct.unpack_from("<I", leaf, 64 + 40)[0] == 0
    length = struct.unpack_from("<I", leaf, 64 + 28)[0]
    # Keep the fault out of the metadata block device's readahead window.
    new_root, payload = 14 * block, 2 * 1024 * 1024

    def write_page(offset, page):
        struct.pack_into("<I", page, block - 4, zlib.crc32(page[:-4]))
        image.seek(offset)
        image.write(page)

    data = b"N" * length
    image.seek(payload)
    image.write(data)
    struct.pack_into("<Q", leaf, 8, new_root)
    struct.pack_into("<QQ", leaf, 64 + 12, payload, 1)
    struct.pack_into("<I", leaf, 64 + 44, zlib.crc32(data))
    write_page(new_root, leaf)
    struct.pack_into("<Q", checkpoint, 56, new_root)
    write_page(block, checkpoint)
    print(payload)
INDEXED_READ_FAULT
)
    "$fsck" -n "$work/powercut.cfs"
    fault_sector=$((fault_offset / 512))
    location="inode 2, chunk 0"
    if [[ "$slot" != payload* ]]; then location="$slot index"; fi
    probe_diagnostic="checkpoint sequence 1, $location, byte offset $fault_offset: Input/output error"
  else
    [[ "$slot" == 0 || "$slot" == 1 ]]
    fault_sector=$((slot * 8))
    probe_diagnostic="verified indexed sequence $((1 - slot)), alternate checkpoint invalid or unreadable"
  fi
  cat > "$work/blkdebug.conf" <<RULE
[inject-error]
event = "read_aio"
sector = "$fault_sector"
errno = "5"
RULE
  qemu_args+=(-drive "if=virtio,format=raw,rerror=report,file=blkdebug:$work/blkdebug.conf:$work/powercut.cfs")
  cmdline+=" loglevel=5 compressfs_io_probe=indexed-checkpoint-error-$slot"
  probe_marker=COMPRESSFS_INDEXED_CHECKPOINT_READ_FAULT_PASS
elif [[ "$mode" == --paged-checkpoint-read-fault || "$mode" == --paged-older-root-read-fault ]]; then
  sector=0
  slot=0
  probe=paged-checkpoint-error
  if [[ "$mode" == --paged-older-root-read-fault ]]; then
    # The formatter puts the original leaf immediately after both slots.
    sector=16
    probe=paged-older-root-error
    if [[ "${VM_PAGED_FAULT_ROOT:-older}" == newest ]]; then
      sector=$(python3 - "$work/powercut.cfs" <<'PYTHON'
import struct
import sys

with open(sys.argv[1], "rb") as image:
    image.seek(4096 + 40)
    print(struct.unpack("<Q", image.read(8))[0] // 512)
PYTHON
)
      cmdline+=" compressfs_paged_newest_root_unreadable=1"
    fi
  elif [[ "${VM_PAGED_FAULT_SLOT:-0}" == 1 ]]; then
    sector=8
    slot=1
    cmdline+=" compressfs_paged_newest_unreadable=1"
  fi
  cat > "$work/blkdebug.conf" <<RULE
[inject-error]
event = "read_aio"
sector = "$sector"
errno = "5"
RULE
  qemu_args+=(-drive "if=virtio,format=raw,rerror=report,file=blkdebug:$work/blkdebug.conf:$work/powercut.cfs")
  cmdline+=" compressfs_io_probe=$probe"
  probe_marker=COMPRESSFS_PAGED_CHECKPOINT_READ_FAULT_PASS
elif [[ "$mode" == --checkpoint-read-fault ]]; then
  # Sequence 2 uses metadata bank 2, beginning at sector 1040.
  cat > "$work/blkdebug.conf" <<'RULE'
[inject-error]
event = "read_aio"
sector = "1040"
errno = "5"
RULE
  qemu_args+=(-drive "if=virtio,format=raw,rerror=report,file=blkdebug:$work/blkdebug.conf:$work/powercut.cfs")
  cmdline+=" compressfs_io_probe=checkpoint-error"
  probe_marker=COMPRESSFS_CHECKPOINT_READ_FAULT_PASS
elif [[ "$mode" == --io-trace || "$mode" == --read-fault ]]; then
  drive=$work/powercut.cfs
  probe=trace
  probe_marker=COMPRESSFS_IO_TRACE_PASS
  if [[ "$mode" == --read-fault ]]; then
    # The second data extent starts at sector 1808. Fail its 14th 4 KiB block.
    cat > "$work/blkdebug.conf" <<'RULE'
[inject-error]
event = "read_aio"
sector = "1912"
errno = "5"
RULE
    drive=blkdebug:$work/blkdebug.conf:$drive
    probe=error
    probe_marker=COMPRESSFS_READ_FAULT_PASS
  fi
  if (( !nvme )); then
    qemu_args+=(-drive "if=virtio,format=raw,readonly=on,rerror=report,file=$drive")
  fi
  cmdline+=" compressfs_io_probe=$probe"
elif [[ "$mode" == --concurrent ]]; then
  cmdline+=" compressfs_io_probe=concurrent"
  probe_marker=COMPRESSFS_CONCURRENT_NVME_PASS
elif [[ "$mode" == --concurrent-rw ]]; then
  cmdline+=" compressfs_io_probe=concurrent-rw"
  if [[ "$concurrent_format" == indexed ]]; then
    cmdline+=" compressfs_concurrent_indexed=1 compressfs_sustained_mib=$sustained_mib compressfs_sustained_passes=$sustained_passes"
    if (( mixed_truncate )); then cmdline+=" compressfs_mixed_truncate=1"; fi
    if (( sustained_pressure )); then cmdline+=" compressfs_sustained_pressure=1"; fi
  fi
  probe_marker=COMPRESSFS_CONCURRENT_NVME_PASS
elif [[ "$mode" == --trim || "$mode" == --fitrim || "$mode" == --paged-fitrim ]]; then
  cmdline+=" compressfs_io_probe=${mode#--}"
  probe_marker=COMPRESSFS_NVME_TRIM_PASS
elif [[ "$mode" == --write-io-trace ]]; then
  if (( !nvme )); then
    qemu_args+=(-drive "if=virtio,format=raw,cache=writeback,werror=report,file=$work/powercut.cfs")
  fi
  cmdline+=" compressfs_io_probe=write"
  probe_marker=COMPRESSFS_WRITE_TRACE_PASS
fi

# The ordinary VM receives only the disposable initramfs and no drives.
if (( nvme )) && [[ "$mode" != --indexed-attributes ]]; then
  attach_nvme "$work/powercut.cfs"
fi
if [[ "$mode" == --indexed-attributes && "$attribute_fault" == *cut ]]; then
  python3 tests/powercut.py "${VM_TIMEOUT:-180}" COMPRESSFS_INDEXED_ATTRIBUTE_CUT \
    "${qemu_args[@]}" -append "$cmdline" 2>&1 | tee -a "$log"
else
  timeout --kill-after=10s "${VM_TIMEOUT:-180}" "${qemu_args[@]}" \
    -append "$cmdline" 2>&1 | tee -a "$log" || {
    status=$?
    printf 'CompressFS VM did not complete successfully (exit %s). See %s\n' "$status" "$log" >&2
    exit "$status"
  }
  if ! rg -q '^COMPRESSFS_VM_PASS[[:space:]]*$' "$log"; then
    printf 'CompressFS guest did not report a pass. See %s\n' "$log" >&2
    exit 1
  fi
fi
if [[ "$mode" == --indexed-attributes ]]; then
  "$fsck" -n "$attribute_image" | tee -a "$log"
  if [[ "$attribute_fault" == none ]]; then
    "$fsck" -n "$work/acl.cfs" | tee -a "$log"
    if [[ "${VM_ATTRIBUTE_TOOLS:-0}" == 1 ]]; then
      inode=$("$mkfs" --indexed ls "$work/acl.cfs" |
        awk -F '\t' '$2 == "offline-recompress" { print $1 }')
      [[ "$inode" =~ ^[0-9]+$ ]]
      attribute_root() {
        python3 - "$work/acl.cfs" <<'ATTR_ROOT'
import struct
import sys

with open(sys.argv[1], "rb") as image:
    slots = [image.read(4096) for _ in range(2)]
current = max(slots, key=lambda slot: struct.unpack_from("<Q", slot, 32)[0])
root, = struct.unpack_from("<Q", current, 80)
assert root != 0
print(root)
ATTR_ROOT
      }
      previous_attribute_root=$(attribute_root)
      "$mkfs" --indexed recompress "$work/acl.cfs" "$inode" 0 19 | tee -a "$log"
      rg -q '^Reduced indexed payload allocation by 4096 bytes$' "$log"
      [[ $(attribute_root) == "$previous_attribute_root" ]]
      "$fsck" -n "$work/acl.cfs" | tee -a "$log"
      for previous in '' --previous; do
        "$mkfs" --indexed read "$work/acl.cfs" "$inode" 0 8192 ${previous:+"$previous"} > "$work/recompressed"
        cmp "$work/recompressed" <(python3 -c 'import sys; sys.stdout.buffer.write(b"R" * 8192)')
      done
    fi
    if (( nvme )); then
      "$fsck" -n "$work/blank-attributes.cfs" | tee -a "$log"
    fi
    python3 - "$work/powercut.cfs" <<'ATTRIBUTES_REAPED'
import struct
import sys

with open(sys.argv[1], "rb") as image:
    slots = [image.read(4096) for _ in range(2)]
latest = max(slots, key=lambda page: struct.unpack_from("<Q", page, 32)[0])
assert struct.unpack_from("<Q", latest, 80)[0] == 0
ATTRIBUTES_REAPED
    "$mkfs" --indexed inspect "$work/powercut.cfs" --require-healthy |
      rg '^retained_metadata_bytes=[1-9][0-9]*$' | tee -a "$log"
    "$mkfs" --indexed reclaim "$work/powercut.cfs" | tee -a "$log"
    "$mkfs" --indexed inspect "$work/powercut.cfs" --require-healthy |
      rg '^retained_only_bytes=0$' | tee -a "$log"
    "$fsck" -n "$work/powercut.cfs" | tee -a "$log"
  else
    # Use a fresh guest and an ordinary drive to verify the durable result.
    if (( !nvme )); then
      qemu_args[-1]="if=virtio,index=0,format=raw,readonly=on,file=$attribute_image"
    fi
    timeout --kill-after=10s "${VM_TIMEOUT:-180}" "${qemu_args[@]}" \
      -append "${cmdline/indexed-attributes-$attribute_fault/indexed-attributes-recovered-$attribute_fault}" \
      2>&1 | tee -a "$log"
    rg -q '^COMPRESSFS_INDEXED_ATTRIBUTE_RECOVERY_PASS[[:space:]]*$' "$log"
  fi
fi
if rg -n "$faults" "$log"; then
  exit 1
fi

if [[ -n "$probe_marker" ]] && ! rg -q "^$probe_marker[[:space:]]*$" "$log"; then
  printf 'CompressFS I/O probe did not report a pass. See %s\n' "$log" >&2
  exit 1
fi
if [[ "$mode" == --indexed-checkpoint-read-fault ]]; then
  rg -Fq "$probe_diagnostic" "$log"
  case "$slot" in
    0|1) rg -Fq "mounted degraded indexed checkpoint sequence $((1 - slot)), peer verification error -5" "$log" ;;
    inode|directory|extent|payload*) "$fsck" -n "$work/powercut.cfs" | tee -a "$log" ;;
  esac
fi
if [[ "$mode" == --paged-checkpoint-read-fault ]]; then
  rg -Fq "verified paged sequence $((1 - slot)), checkpoint slot $slot unreadable" "$log"
fi

if [[ "$mode" == --trim || "$mode" == --fitrim || "$mode" == --paged-fitrim ]]; then
  after_trim=$(stat -c %b "$work/powercut.cfs")
  if (( after_trim >= before_trim )); then
    printf 'NVMe discard did not reduce backing allocation\n' >&2
    exit 1
  fi
  printf 'NVMe discard reduced backing allocation from %s to %s sectors\n' \
    "$before_trim" "$after_trim" | tee -a "$log"
  if [[ "$mode" == --paged-fitrim ]]; then
    "$mkfs" --paged read "$work/powercut.cfs" sample 0 4096 > "$work/recovered"
  else
    "$mkfs" --v3 read "$work/powercut.cfs" sample > "$work/recovered"
  fi
  cmp "$work/expected" "$work/recovered"
  "$fsck" -n "$work/powercut.cfs" | tee -a "$log"
fi

if [[ "$mode" == --write-io-trace ]]; then
  python3 -c 'import sys; sys.stdout.buffer.write(b"Z" * 262144)' > "$work/expected"
  "$mkfs" --v2 read "$work/powercut.cfs" sample > "$work/recovered"
  cmp "$work/expected" "$work/recovered"
  "$mkfs" --v2 verify "$work/powercut.cfs" | tee -a "$log"
fi

if [[ "$mode" == --v4-limit || "$mode" == --indexed-wide || "$mode" == --indexed-salvage || "$mode" == --indexed-mkfs || "$mode" == --indexed-write-enospc || ( "$mode" == --concurrent-rw && "$concurrent_format" == indexed ) ]]; then
  if [[ "$mode" == --indexed-mkfs && "${VM_PARTITION_WORKLOAD:-0}" == 1 ]]; then
    check_nvme_partition 64
  elif [[ "$mode" == --indexed-wide ]]; then
    timed_indexed_fsck post-remount
  else
    "$fsck" -n "$work/powercut.cfs" | tee -a "$log"
  fi
fi

if (( sustained_mib )); then
  inode=$("$mkfs" --indexed ls "$work/powercut.cfs" | awk -F '\t' '$2 == "writer" {print $1}')
  [[ "$inode" =~ ^[1-9][0-9]*$ ]]
  python3 - "$mkfs" "$work/powercut.cfs" "$inode" "$sustained_mib" "$sustained_pressure" "$sustained_passes" <<'PYTHON' | tee -a "$log"
import struct
import subprocess
import sys

mkfs, source, inode, mib, pressure, passes = sys.argv[1:]
passes = int(passes)
pressure = pressure == "1"
mib = int(mib)
batch_size = 1024 * 1024
command = [mkfs, "--indexed", "read", source, inode, "0", str(mib * batch_size)]
if pressure:
    chunk = bytearray(128 * 1024)
    state = 0x6d2b79f5
    for offset in range(0, len(chunk), 4):
        state ^= (state << 13) & 0xffffffff
        state ^= state >> 17
        state ^= (state << 5) & 0xffffffff
        struct.pack_into("<I", chunk, offset, state)
    templates = {value: chunk * (batch_size // len(chunk)) for value in (passes - 1, passes)}
else:
    templates = {value: bytes([value]) * batch_size for value in (passes - 1, passes)}
for previous in (False, True):
    label = "previous" if previous else "current"
    with subprocess.Popen(command + (["--previous"] if previous else []),
                          stdout=subprocess.PIPE) as reader:
        for batch in range(mib):
            value = passes - 1 if previous and batch == mib - 1 else passes
            expected = bytearray(templates[value])
            for offset in range(0, batch_size, 4096):
                sector = (batch * batch_size + offset) // 4096
                struct.pack_into("<Q", expected, offset, sector)
                if pressure:
                    expected[offset + 8] = value
            if reader.stdout.read(batch_size) != expected:
                raise SystemExit(f"{label} checkpoint data mismatch at MiB {batch}")
        if reader.stdout.read(1) or reader.wait() != 0:
            raise SystemExit(f"{label} checkpoint export failed")
    print(f"Verified all {mib} MiB of the {label} indexed checkpoint offline")
PYTHON
fi

if [[ "$mode" == --checkpoint-read-fault && "${GUEST_FSCK:-0}" == 1 ]]; then
  if ! rg -q '^Verified readable sequence 1, 1 unique payload' "$log"; then
    printf 'The checker did not verify the surviving checkpoint. See %s\n' "$log" >&2
    exit 1
  fi
fi
