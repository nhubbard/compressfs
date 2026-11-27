#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
set -euo pipefail
cd "$(dirname "$0")/.."

release=$(uname -r)
kernel=${KERNEL_IMAGE:-/lib/modules/$release/vmlinuz}
qemu=${QEMU:-qemu-system-x86_64}
[[ $(uname -m) == x86_64 ]] || { echo 'The stress VM requires an x86-64 host.' >&2; exit 1; }
[[ -r "$kernel" && "$(modinfo -F vermagic kernel/compressfs.ko | cut -d' ' -f1)" == "$release" ]] ||
    { echo "Build CompressFS for $release and supply its kernel image." >&2; exit 1; }
for tool in curl ar cpio debugfs mke2fs modprobe readelf objcopy ldd "$qemu"; do
    command -v "$tool" >/dev/null || { printf 'Missing host tool %s\n' "$tool" >&2; exit 1; }
done

mkdir -p build
results=$(mktemp -d "$PWD/build/stress-vm.XXXXXXXX")
work=$(mktemp -d "$PWD/build/stress-boot.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
printf 'Stress VM results %s\n' "$results"
root="$work/root"
mkdir -p "$root"
fetch_archive() {
    local url=$1 digest=$2 name=${1##*/}
    local archive="$PWD/build/$name"
    if [[ ! -r "$archive" ]]; then
        curl -fLsS --retry 2 "$url" -o "$work/$name"
        printf '%s  %s\n' "$digest" "$work/$name" | sha256sum --check --status
        mv -- "$work/$name" "$archive"
    fi
    printf '%s  %s\n' "$digest" "$archive" | sha256sum --check --status ||
        { printf 'Invalid checksum for %s\n' "$archive" >&2; return 1; }
}
image=ubuntu-base-24.04.5-base-amd64.tar.gz
busybox=busybox-static_1.36.1-6ubuntu3.1_amd64.deb
fetch_archive "https://cdimage.ubuntu.com/ubuntu-base/releases/24.04/release/$image" \
    e77b6f10c2590cef872b33ee9f635a0e3fd1f57fb074c0e52b5c7f56147a0c86
fetch_archive "https://archive.ubuntu.com/ubuntu/pool/main/b/busybox/$busybox" \
    944b2728f53ceb3916cec2c962873c9951e612408099601751db2a0a5d81e0ed
tar --no-same-owner --exclude='./dev/*' -xzf "build/$image" -C "$root"
install -Dm755 tests/stress-vm-init.sh "$root/init"
mkdir -p "$root/"{dev,proc,sys,results} "$root/payload/"{bin,lib,programs}
ar p "build/$busybox" data.tar.zst | tar --zstd -xOf - ./usr/bin/busybox > "$root/payload/bin/busybox"
chmod +x "$root/payload/bin/busybox"
install -Dm644 /etc/ssl/certs/ca-certificates.crt "$root/etc/ssl/certs/ca-certificates.crt"
sed -i 's|^URIs: http://|URIs: https://|' "$root/etc/apt/sources.list.d/ubuntu.sources"
install -m755 tests/run-filesystem-stress.sh "$root/payload/"
install -m644 kernel/compressfs.ko "$root/payload/"
{
    git rev-parse HEAD
    git status --short
    modinfo -F vermagic kernel/compressfs.ko
} > "$root/payload/host-build.log"

runtime=${GUEST_FSCK_RUNTIME:-$PWD/build/deps/partition-runtime}
stage_program() {
    local binary=$1 name=$2 interpreter libraries library
    install -m755 "$binary" "$root/payload/programs/$name"
    interpreter=$(LC_ALL=C readelf -lW "$binary" | sed -n 's/.*Requesting program interpreter: \([^]]*\)].*/\1/p')
    if [[ -z "$interpreter" ]]; then
        mv -- "$root/payload/programs/$name" "$root/payload/bin/$name"
        return
    fi
    libraries=$(LC_ALL=C LD_LIBRARY_PATH="$runtime" ldd "$binary")
    [[ "$libraries" != *'not found'* ]] || { printf '%s\n' "$libraries" >&2; return 1; }
    local runtime_loader="$runtime/${interpreter##*/}"
    [[ ! -r "$runtime_loader" ]] || interpreter=$runtime_loader
    install -m755 "$interpreter" "$root/payload/ld.so"
    while IFS= read -r library; do
        install -m755 "$library" "$root/payload/lib/${library##*/}"
    done < <(awk '$2 == "=>" && $3 ~ /^\// {print $3}' <<< "$libraries")
    # Keep the host tool's loader separate from Ubuntu's own runtime.
    printf '/payload/ld.so\0' > "$work/interpreter"
    objcopy --update-section ".interp=$work/interpreter" "$root/payload/programs/$name"
    printf '#!/bin/sh\nLD_LIBRARY_PATH=/payload/lib exec /payload/programs/%s "$@"\n' \
        "$name" > "$root/payload/bin/$name"
    chmod +x "$root/payload/bin/$name"
}
tools=${CARGO_TARGET_DIR:-target}/release
for tool in mkfs-compressfs fsck-compressfs cfsstat; do
    stage_program "$tools/$tool" "$tool"
done
dependencies=$(modprobe -a --show-depends virtio_net loop)
while read -r action path _; do
    [[ "$action" == insmod ]] || continue
    filename=${path##*/}
    filename=${filename%%.ko*}.ko
    case "$path" in
        *.zst) zstd -dc -- "$path" > "$root/payload/$filename" ;;
        *.xz) xz -dc -- "$path" > "$root/payload/$filename" ;;
        *.gz) gzip -dc -- "$path" > "$root/payload/$filename" ;;
        *) cp -- "$path" "$root/payload/$filename" ;;
    esac
    printf '/payload/%s\n' "$filename"
done <<< "$dependencies" > "$root/payload/boot-modules"
(cd "$root" && find . -print0 | cpio --null -o --quiet -H newc --owner=0:0 | gzip) > "$work/initramfs.gz"
truncate -s 6G "$work/results.img"
mke2fs -q -F -t ext4 "$work/results.img"

qemu_status=0
timeout --kill-after=10s "${STRESS_VM_TIMEOUT:-3600}" "$qemu" -no-user-config -nodefaults \
    -machine q35 -accel "${QEMU_ACCEL:-tcg}" -cpu "${QEMU_CPU:-max}" \
    -m "${STRESS_VM_MEMORY:-3072}" -smp "${VM_VCPUS:-4}" -display none -serial stdio -monitor none -no-reboot \
    -kernel "$kernel" -initrd "$work/initramfs.gz" -append 'console=ttyS0 rdinit=/init panic=-1 net.ifnames=0' \
    -drive "if=virtio,format=raw,file=$work/results.img" \
    -nic user,model=virtio-net-pci </dev/null 2>&1 | tee "$results/serial.log" || qemu_status=$?
(
    cd "$results"
    debugfs -R 'dump /reports.tar reports.tar' "$work/results.img" 2> reports-extract.log
    if [[ -s reports.tar ]]; then tar -xf reports.tar; fi
)
(( qemu_status == 0 )) || exit "$qemu_status"
grep -Eq '^COMPRESSFS_STRESS_VM_PASS[[:space:]]*$' "$results/serial.log"
