#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
set -euo pipefail

usage() {
    cat <<'USAGE'
Usage: sudo bash tests/run-filesystem-stress.sh [PJDFSTEST_SRC XFSTESTS_SRC]

Run from a full Linux VM with the running kernel's build tools and headers,
Perl with prove, and the upstream pjdfstest and xfstests build dependencies.
With no source directories, clone both suites over HTTPS. With directories,
build from those checkouts. The test creates a private 4 GiB sparse loop image
and keeps logs and the image under /var/tmp. No existing device is formatted.

Set KERNEL_RUSTC and LLVM if needed for the guest kernel build.
Set STRESS_TIMEOUT to bound each test (default 600 seconds).
USAGE
}

die() {
    printf '%s\n' "$*" >&2
    exit 1
}

if [[ ${1:-} == --help && $# == 1 ]]; then
    usage
    exit 0
fi
if (( $# != 0 && $# != 2 )); then
    usage >&2
    exit 2
fi
(( EUID == 0 )) || die "Run this script as root inside the Linux guest."

pjdfstest=
xfstests=
if (( $# == 2 )); then
    pjdfstest=$(realpath -e -- "$1")
    xfstests=$(realpath -e -- "$2")
    [[ -f "$pjdfstest/pjdfstest.c" && -f "$xfstests/ltp/fsx.c" &&
       -f "$xfstests/ltp/fsstress.c" ]] || die "Expected pjdfstest and xfstests source checkouts."
fi

for tool in autoreconf make git prove losetup modprobe insmod rmmod dmesg timeout; do
    command -v "$tool" >/dev/null || die "Missing guest tool $tool."
done
[[ ! -d /sys/module/compressfs ]] || die "Unload the guest's existing compressfs module before running this test."
repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
results=$(mktemp -d "${STRESS_RESULTS_ROOT:-/var/tmp}/compressfs-stress.XXXXXXXX")
printf 'Results directory %s\n' "$results"
mount_path="$results/mnt"
image="$results/stress.img"
mkdir -- "$mount_path"
device=
mounted=0
loaded=0
cleanup() {
    local status=$?
    trap - EXIT
    if (( mounted )) && ! umount -- "$mount_path"; then
        printf 'Could not unmount %s\n' "$mount_path" >&2
        exit 1
    fi
    if [[ -n "$device" ]] && ! losetup --detach "$device"; then
        status=1
    fi
    if (( loaded )) && ! rmmod compressfs; then
        status=1
    fi
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

make_args=()
for option in KERNEL_RUSTC LLVM; do
    if [[ -v "$option" ]]; then
        make_args+=("$option=${!option}")
    fi
done
if (( $# == 0 )); then
    pjdfstest="$results/pjdfstest"
    xfstests="$results/xfstests"
fi
printf 'Building filesystem tests and CompressFS. See %s/build.log\n' "$results"
(
    if (( $# == 0 )); then
        git clone --depth 1 https://github.com/pjd/pjdfstest.git "$pjdfstest"
        git clone --depth 1 https://git.kernel.org/pub/scm/fs/xfs/xfstests-dev.git "$xfstests"
    fi
    (cd -- "$pjdfstest" && autoreconf -ifs && ./configure && make pjdfstest)
    make -C "$xfstests" include/builddefs
    make -C "$xfstests" ltp
    if [[ -z ${STRESS_PAYLOAD:-} ]]; then
        make -C "$repo" "${make_args[@]}" tools module
    fi
) > "$results/build.log" 2>&1
for binary in "$pjdfstest/pjdfstest" "$xfstests/ltp/"{fsx,fsstress}; do
    [[ -x "$binary" ]] || die "Build did not produce $binary. See $results/build.log."
done

{
    uname -a
    if [[ -n ${STRESS_PAYLOAD:-} ]]; then
        cat "$STRESS_PAYLOAD/host-build.log"
    else
        git -C "$repo" rev-parse HEAD
        git -C "$repo" status --short
    fi
    printf 'pjdfstest '; git -C "$pjdfstest" rev-parse HEAD
    printf 'xfstests '; git -C "$xfstests" rev-parse HEAD
    if [[ -r /proc/config.gz ]]; then
        zcat /proc/config.gz | awk '/^CONFIG_(PROVE_LOCKING|LOCK_STAT|DETECT_HUNG_TASK)=/'
    elif [[ -r "/boot/config-$(uname -r)" ]]; then
        awk '/^CONFIG_(PROVE_LOCKING|LOCK_STAT|DETECT_HUNG_TASK)=/' "/boot/config-$(uname -r)"
    fi
} > "$results/environment.log"

kernel_start=$(date '+%Y-%m-%d %H:%M:%S')
module="$repo/kernel/compressfs.ko"
if [[ -n ${STRESS_PAYLOAD:-} ]]; then
    module="$STRESS_PAYLOAD/compressfs.ko"
    tools="$STRESS_PAYLOAD/bin"
else
    tools=$(cd -- "$repo" && realpath -e -- "${CARGO_TARGET_DIR:-target}/release")
fi
insmod "$module"
loaded=1
[[ -d /sys/module/loop ]] || modprobe loop
truncate -s 4G "$image"
device=$(losetup --find --show "$image")
"$tools/mkfs-compressfs" --check "$device" > "$results/mkfs.log" 2>&1
"$tools/mkfs-compressfs" --force --attribute-format "$device" >> "$results/mkfs.log" 2>&1
mount -t compressfs -o verify_allocations "$device" "$mount_path"
mounted=1

failed=0
run_case() {
    local name=$1 status=0
    shift
    printf 'Running %s\n' "$name"
    timeout --kill-after=10s "${STRESS_TIMEOUT:-600}" "$@" > "$results/$name.log" 2>&1 || status=$?
    printf '%s\t%s\n' "$name" "$status" >> "$results/status.tsv"
    if (( status )); then
        printf '%s failed (exit %s). See %s/%s.log\n' "$name" "$status" "$results" "$name" >&2
        failed=1
    fi
}

mkdir -- "$mount_path/"{posix,random}
cd -- "$mount_path/posix"
run_case pjdfstest prove -rv "$pjdfstest/tests"
cd -- "$results"
# CompressFS allows read-only mmap. Keep mapped reads in fsx's operation mix.
run_case fsx "$xfstests/ltp/fsx" -W -S 13579 -N 5000 -P "$results" "$mount_path/random/fsx-file"
mkdir -- "$mount_path/random/fsstress"
run_case fsstress "$xfstests/ltp/fsstress" -d "$mount_path/random/fsstress" -p 4 -n 2500 -s 24680 -v
run_case io "$tools/cfsstat" --io "$mount_path"
umount -- "$mount_path"
mounted=0
run_case fsck "$tools/fsck-compressfs" -n "$device"
dmesg --color=never --since "$kernel_start" > "$results/kernel.log"
if grep -Ei 'BUG:|WARNING:|Oops:|kernel panic|general protection fault|KASAN:|UBSAN:|possible (circular|recursive) locking|inconsistent lock state|task .* blocked for more than|soft lockup|hard lockup' \
    "$results/kernel.log" > "$results/kernel-faults.log"; then
    printf 'Kernel diagnostics found. See %s/kernel-faults.log\n' "$results" >&2
    failed=1
fi
cat -- "$results/status.tsv"
exit "$failed"
