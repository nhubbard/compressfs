#!/usr/bin/env bash
set -euo pipefail

die() { printf '%s\n' "$*" >&2; exit 1; }

[[ $# -eq 1 && $EUID -eq 0 ]] || die "Usage as guest root: $0 packages|build"
kit=$(dirname -- "$(realpath -e -- "${BASH_SOURCE[0]}")")
release=$(uname -r)
kdir="/usr/lib/modules/$release/build"

case $1 in
    packages)
        pacman -Syu --needed base-devel linux linux-headers rust rust-src rust-bindgen \
            clang llvm lld cmake ninja pkgconf liburing fuse3 zstd sqlite numactl \
            gdb git ripgrep strace attr tmux xfsprogs bc cpio pahole perl python
        printf 'Running kernel: %s. Reboot before running the build phase.\n' "$release"
        exit
        ;;
    build) ;;
    *) die "Usage: $0 packages|build" ;;
esac

[[ -r $kdir/.config ]] || die "Headers for running kernel $release are missing. Reboot into the installed kernel."
for option in RUST IO_URING FUSE_IO_URING; do
    grep -qx "CONFIG_$option=y" "$kdir/.config" ||
        die "Kernel $release lacks CONFIG_$option=y. Boot a kernel built with the required features."
done
pkg-config --atleast-version=3.18 fuse3 || die 'libfuse 3.18 or newer is required.'

(cd -- "$kit" && sha256sum -c SHA256SUMS)
mkdir -p /root/libzstdio
tar -xf "$kit/libzstdio.tar" -C /root/libzstdio
install -m755 "$kit/exec.sh" /root/libzstdio/exec.sh
for script in start-import-repro-guest prepare-import-repro-guest run-import-repro-guest restore-import-repro-target; do
    install -Dm755 "$kit/$script.sh" "/usr/local/bin/$script"
done

printf 'fuse\n' > /etc/modules-load.d/cfs-repro-fuse.conf
printf 'options fuse enable_uring=1\n' > /etc/modprobe.d/cfs-repro-fuse.conf
printf 'kernel.io_uring_disabled = 0\n' > /etc/sysctl.d/90-cfs-repro-uring.conf
modprobe fuse
sysctl -p /etc/sysctl.d/90-cfs-repro-uring.conf
[[ -w /sys/module/fuse/parameters/enable_uring ]] || die 'The running FUSE driver has no enable_uring parameter.'
printf 'Y\n' > /sys/module/fuse/parameters/enable_uring
[[ -c /dev/fuse ]] || die '/dev/fuse is missing.'

jobs=${BUILD_JOBS:-$(nproc)}
# Cache locked dependencies so unchanged CompressFS manifests build offline.
cargo fetch --locked --manifest-path "$kit/Cargo.toml"

(
    cd /root/libzstdio
    CMAKE_BUILD_PARALLEL_LEVEL="$jobs" ZSTDIO_REQUIRE_IO_URING=1 \
        bash ./build.sh -R '^(fuse_classic|fuse_io_uring)$' -V
)
ldd /root/libzstdio/build/zstdio_fuse

mkdir -p /var/lib/cfs-repro
fixture=/var/lib/cfs-repro/compressfs-packed.cfs
source_image="$kit/compressfs-packed.cfs"
candidate=$fixture
image_size=$(stat -c %s -- "$source_image")
if [[ ! -f $fixture ]]; then
    candidate="$fixture.partial"
    printf 'Copying packed image (%s bytes) into the guest.\n' "$image_size"
    dd if="$source_image" of="$candidate" bs=4M iflag=fullblock conv=sparse status=progress
fi

hash_image() {
    dd if="$1" bs=4M status=progress | sha256sum | cut -d' ' -f1
}

printf 'Hashing the staged image (%s bytes).\n' "$image_size"
source_hash=$(hash_image "$source_image")
printf 'Verifying the guest image (%s bytes).\n' "$image_size"
guest_hash=$(hash_image "$candidate")
[[ $source_hash == "$guest_hash" ]] ||
    die "Guest fixture differs from the staged image at $source_image."
if [[ $candidate != "$fixture" ]]; then
    mv -- "$candidate" "$fixture"
fi
cp -- "$kdir/.config" /var/lib/cfs-repro/kernel.config
pacman -Q > /var/lib/cfs-repro/packages.txt
rustc -vV > /var/lib/cfs-repro/rustc.txt
printf '%s\n' "$release" > /var/lib/cfs-repro/kernel-release
cp -- "$kit/SHA256SUMS" /var/lib/cfs-repro/source-sha256sums
{
    printf '%s  %s\n' "$guest_hash" "$fixture"
    sha256sum /root/libzstdio/build/zstdio_fuse
} > /var/lib/cfs-repro/artifact-sha256sums
printf 'Development guest is ready. Shut it down before saving the QCOW2 base.\n'
