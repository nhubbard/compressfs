#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
set -euo pipefail

fail() {
    printf 'VFIO: %s\n' "$*" >&2
    exit 1
}

contention=0
case "${1:-inspect}" in
    inspect) replay=0 ;;
    replay) replay=1 ;;
    contention) replay=0; contention=1 ;;
    *) fail "Usage: $0 [inspect|replay|contention]" ;;
esac
(( $# <= 1 )) || fail "Usage: $0 [inspect|replay|contention]"
(( EUID == 0 )) || fail "Run this launcher with sudo."
workers=${VM_PARTITION_CONTENTION_WORKERS:-4}
if (( contention )); then
    case "$workers" in
        1|2|4) ;;
        *) fail "VM_PARTITION_CONTENTION_WORKERS must be 1, 2, or 4." ;;
    esac
fi

cd -- "$(dirname -- "$(realpath -- "${BASH_SOURCE[0]}")")/.."
pci=0000:c2:00.0
exec 9>/run/lock/compressfs-vfio-c2-00-0.lock
flock -n 9 || fail "Another VFIO test is using this controller."
controller="/sys/bus/pci/devices/$pci"
test_id=26bbc4ec-a06a-40f0-9878-5beb5f941431
sibling_id=e6cb178a-b5ca-41c7-95ab-9aba13b306fe
test_link="/dev/disk/by-partuuid/$test_id"
sibling_link="/dev/disk/by-partuuid/$sibling_id"
nvme_driver=/sys/bus/pci/drivers/nvme
vfio_driver=/sys/bus/pci/drivers/vfio-pci
partition=$(readlink -e "$test_link") || fail "Test PARTUUID is unavailable."
sibling=$(readlink -e "$sibling_link") || fail "Sibling PARTUUID is unavailable."
disk=$(lsblk -dnro PKNAME -- "$partition")
[[ -n "$disk" && "$partition" == "/dev/${disk}p2" && "$sibling" == "/dev/${disk}p1" ]] ||
    fail "Expected both partition IDs on the same NVMe namespace."
[[ "$(readlink -e "/sys/class/block/$disk/device/device")" == "$(readlink -e "$controller")" ]] ||
    fail "The test partition belongs to a different PCI controller."
[[ "$(readlink -e "$controller/driver")" == "$nvme_driver" ]] ||
    fail "The controller must start on the host nvme driver."
group_devices=("$controller"/iommu_group/devices/*)
[[ ${#group_devices[@]} == 1 && ${group_devices[0]##*/} == "$pci" ]] ||
    fail "The controller must be alone in its IOMMU group."

# Refuse additional namespaces, partitions, stacked block devices, and mounts.
mapfile -t devices < <(lsblk -nr -o PATH -- "/dev/$disk")
[[ ${#devices[@]} == 3 ]] || fail "Unexpected block devices below /dev/$disk."
for node in "/dev/$disk" "$partition" "$sibling"; do
    mounts=$(lsblk -dnr -o MOUNTPOINTS -- "$node")
    [[ ! "$mounts" =~ [^[:space:]] ]] || fail "$node is mounted or in use as swap."
    [[ -z "$(ls -A -- "/sys/class/block/${node##*/}/holders")" ]] ||
        fail "$node has a block-device holder."
done
for namespace in "/sys/class/nvme/${disk%%n[0-9]*}"/nvme*n*; do
    [[ "${namespace##*/}" == "$disk" ]] || fail "Unexpected NVMe namespace $namespace."
done
bytes=$(lsblk -bdnr -o SIZE -- "$partition")
[[ "$bytes" == 68718428160 ]] || fail "Unexpected test partition size $bytes."
sector=$(lsblk -dnr -o LOG-SEC -- "/dev/$disk") || fail "Could not read the NVMe sector size."
[[ "$sector" == 512 ]] || fail "Unexpected NVMe sector size $sector."

release=$(uname -r)
modules="/lib/modules/$release"
nvme="$modules/kernel/drivers/nvme"
deps="$PWD/build/deps"
vermagic=$(modinfo -F vermagic kernel/compressfs.ko)
[[ "${vermagic%% *}" == "$release" ]] || fail "Build the module for $release first."
[[ -c /dev/kvm ]] || fail "/dev/kvm is unavailable."
for input in "$modules/vmlinuz" "$deps/qemu/qemu" "$deps/guest/cc" \
    "$deps/tools/rustc" "$nvme/common/nvme-keyring.ko.zst" \
    "$nvme/common/nvme-auth.ko.zst" "$nvme/host/nvme-core.ko.zst" "$nvme/host/nvme.ko.zst" \
    target/release/fsck-compressfs; do
    [[ -r "$input" ]] || fail "Missing VM input $input."
done
log=$(mktemp "$PWD/build/vfio-${1:-inspect}.XXXXXXXX.log")
chmod 0644 "$log"
printf 'VFIO: serial log %s\n' "$log"

restore_nvme() {
    local status=$?
    trap - EXIT
    set +e
    if [[ "$(readlink -e "$controller/driver")" == "$vfio_driver" ]]; then
        printf '%s\n' "$pci" > "$vfio_driver/unbind"
    fi
    printf '\n' > "$controller/driver_override"
    if [[ ! -L "$controller/driver" ]]; then
        printf '%s\n' "$pci" > /sys/bus/pci/drivers_probe
    fi
    if [[ "$(readlink -e "$controller/driver")" != "$nvme_driver" ]]; then
        printf 'VFIO: %s did not return to the host nvme driver.\n' "$pci" >&2
        exit 1
    fi
    # Namespace probing and udev link creation can outlast driver binding.
    local deadline=$((SECONDS + 15))
    until [[ -b "$test_link" && -b "$sibling_link" ]]; do
        if (( SECONDS >= deadline )); then
            printf 'VFIO: %s returned to nvme, but its partition links did not reappear.\n' "$pci" >&2
            exit 1
        fi
        sleep 0.1
    done
    exit "$status"
}

modprobe vfio-pci
trap restore_nvme EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

printf 'vfio-pci\n' > "$controller/driver_override"
printf '%s\n' "$pci" > "$nvme_driver/unbind"
printf '%s\n' "$pci" > /sys/bus/pci/drivers_probe
[[ "$(readlink -e "$controller/driver")" == "$vfio_driver" ]] ||
    fail "The controller did not bind to VFIO."

KERNEL_IMAGE="$modules/vmlinuz" \
QEMU="$deps/qemu/qemu" QEMU_ACCEL=kvm QEMU_CPU=host \
GUEST_CC="$deps/guest/cc" GUEST_FSCK_RUNTIME="$deps/partition-runtime" \
WORKLOAD_RUSTC="$deps/tools/rustc" \
NVME_MODULES="$nvme/common/nvme-keyring.ko.zst:$nvme/common/nvme-auth.ko.zst:$nvme/host/nvme-core.ko.zst:$nvme/host/nvme.ko.zst" \
VM_VFIO_NVME="$pci" VM_VFIO_PARTITION_BYTES="$bytes" VM_VFIO_REPLAY="$replay" \
VM_VFIO_CONTENTION="$contention" VM_EMULATED_PARTITION_CONTENTION=0 \
VM_PARTITION_CONTENTION_WORKERS="$workers" \
VM_NVME_LOGICAL_SECTOR="$sector" VM_LOG="$log" \
/usr/bin/bash tests/run-vm.sh --nvme-indexed-mkfs
