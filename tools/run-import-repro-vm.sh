#!/usr/bin/env bash
set -euo pipefail

die() { printf '%s\n' "$*" >&2; exit 1; }

if [[ ${1:-} == --help || $# -ne 5 ]]; then
    printf 'Usage: %s BASE.qcow2 VMLINUZ|- KIT TARGET_PARTITION|- SOURCE_DIR|SOURCE_PARTITION|-\n' "$0"
    printf 'Optional environment: INITRAMFS, VM_ACCEL (kvm or tcg), VM_VCPUS, VM_MEMORY, VM_PAUSE=1, VM_KERNEL_ARGS, VM_ROOT_DEVICE, VM_CPU, VM_NETWORK=1, VM_EXPORT_LOGS=1, VM_SERIAL_SOCKET=1, RUN_OWNER, RUN_PARENT, OVMF_CODE, OVMF_VARS_TEMPLATE\n'
    [[ ${1:-} == --help ]]
    exit
fi

base=$(realpath -e -- "$1")
kernel=$2
kit=$(realpath -e -- "$3")
target=$4
source=$5
[[ -f $base && -d $kit ]] || die 'Expected a QCOW2 root image and a kit directory.'
command -v qemu-system-x86_64 >/dev/null || die 'qemu-system-x86_64 is required.'

ovmf_code=${OVMF_CODE:-/usr/share/edk2/x64/OVMF_CODE.4m.fd}
ovmf_vars=${OVMF_VARS_TEMPLATE:-/usr/share/edk2/x64/OVMF_VARS.4m.fd}
[[ -f $ovmf_code && -r $ovmf_code && -f $ovmf_vars && -r $ovmf_vars ]] ||
    die 'OVMF is required. Install edk2-ovmf or set OVMF_CODE and OVMF_VARS_TEMPLATE.'

# QEMU's comma-separated option syntax represents a literal comma with two.
qemu_path() { printf '%s' "${1//,/,,}"; }

partition() {
    local device type
    device=$(realpath -e -- "$1")
    [[ -b $device ]] || die "Expected a block device at $1"
    type=$(lsblk -dnro TYPE -- "$device")
    [[ $type == part ]] || die "Expected a partition at $device (found $type)"
    printf '%s\n' "$device"
}

block_disk() {
    local device=$1 serial=$2 access=$3 logical physical
    logical=$(blockdev --getss "$device")
    physical=$(blockdev --getpbsz "$device")
    args+=(
        -drive "if=none,id=$serial,format=raw,file=$(qemu_path "$device"),readonly=$access,cache=none"
        -device "virtio-blk-pci,drive=$serial,serial=$serial,logical_block_size=$logical,physical_block_size=$physical"
    )
}

share() {
    local path=$1 tag=$2
    args+=(-virtfs "local,path=$(qemu_path "$path"),mount_tag=$tag,security_model=none,readonly=on")
}

args=()
if [[ $target != - ]]; then
    target=$(partition "$target")
    [[ -r $target && -w $target ]] || die "QEMU needs read/write access to $target"
    [[ $(blockdev --getro "$target") == 0 ]] || die "$target is read-only"
    mounts=$(lsblk -nro MOUNTPOINTS -- "$target")
    [[ -z $mounts ]] || die "$target is mounted or in use as swap"
    holders=(/sys/class/block/"${target##*/}"/holders/*)
    [[ ! -e ${holders[0]} ]] || die "$target has a block-device holder"
    block_disk "$target" cfs-target off
fi

if [[ $source != - ]]; then
    source=$(realpath -e -- "$source")
    if [[ -d $source ]]; then
        share "$source" cfs-source
    else
        source=$(partition "$source")
        [[ $source != "$target" ]] || die 'Source and target refer to the same partition'
        [[ -r $source ]] || die "QEMU needs read access to $source"
        block_disk "$source" cfs-source on
    fi
fi
share "$kit" cfs-kit

if [[ $kernel != - ]]; then
    kernel=$(realpath -e -- "$kernel")
    [[ -f $kernel ]] || die 'Expected a kernel image.'
    args+=(-kernel "$kernel" -append "root=${VM_ROOT_DEVICE:-/dev/vda2} rootfstype=ext4 rw console=ttyS0,115200 nokaslr sysrq_always_enabled ${VM_KERNEL_ARGS:-}")
    if [[ -n ${INITRAMFS:-} ]]; then
        args+=(-initrd "$(realpath -e -- "$INITRAMFS")")
    fi
elif [[ -n ${INITRAMFS:-}${VM_KERNEL_ARGS:-} ]]; then
    die 'For firmware boot, set kernel arguments in GRUB and use the guest initramfs.'
fi
if [[ ${VM_NETWORK:-0} == 1 ]]; then
    args+=(-nic user,model=virtio-net-pci)
else
    args+=(-nic none -no-reboot)
fi
if [[ ${VM_PAUSE:-0} == 1 ]]; then
    args+=(-S)
fi

accel=${VM_ACCEL:-tcg}
if [[ -z ${VM_ACCEL:-} && -r /dev/kvm && -w /dev/kvm ]]; then
    accel=kvm
fi
case $accel in
    kvm) cpu=host ;;
    tcg) cpu=max ;;
    *) die 'VM_ACCEL must be kvm or tcg' ;;
esac
if [[ $kernel == - ]]; then
    cpu=Nehalem
fi
cpu=${VM_CPU:-$cpu}

umask 077
run=$(mktemp -d "${RUN_PARENT:-/tmp}/cfs-repro.XXXXXXXX")
run=$(realpath -e -- "$run")
if [[ -n ${RUN_OWNER:-} ]]; then
    id "$RUN_OWNER" >/dev/null || die "Unknown run owner: $RUN_OWNER"
    chown "$RUN_OWNER" "$run"
fi
cp --reflink=auto --sparse=always -- "$base" "$run/root.qcow2"
install -m 0600 -- "$ovmf_vars" "$run/OVMF_VARS.fd"
chmod 0600 "$run/root.qcow2"
if [[ ${VM_EXPORT_LOGS:-0} == 1 ]]; then
    mkdir "$run/artifacts"
    if [[ -n ${RUN_OWNER:-} ]]; then
        chown "$RUN_OWNER" "$run/artifacts"
    fi
    args+=(-virtfs "local,path=$(qemu_path "$run/artifacts"),mount_tag=cfs-logs,security_model=mapped-xattr")
fi
console=(-chardev "stdio,id=console,mux=on,signal=off,logfile=$(qemu_path "$run/serial.log")" -serial chardev:console)
case ${VM_SERIAL_SOCKET:-0} in
    0) ;;
    1)
        console=(-chardev "socket,id=console,path=$(qemu_path "$run/serial.sock"),server=on,wait=on,logfile=$(qemu_path "$run/serial.log")" -serial chardev:console)
        ;;
    *) die 'VM_SERIAL_SOCKET must be 0 or 1' ;;
esac
printf 'Run directory: %s\nKit: %s\nTarget: %s\nSource: %s\n' "$run" "$kit" "$target" "$source"
umask 022
exec qemu-system-x86_64 \
    -machine q35,accel="$accel" -cpu "$cpu" -smp "${VM_VCPUS:-8}" -m "${VM_MEMORY:-12G}" \
    -drive "if=pflash,unit=0,format=raw,readonly=on,file=$(qemu_path "$ovmf_code")" \
    -drive "if=pflash,unit=1,format=raw,file=$(qemu_path "$run/OVMF_VARS.fd")" \
    -display none -vga none -monitor none \
    -qmp "unix:$(qemu_path "$run/qmp.sock"),server=on,wait=off" \
    "${console[@]}" \
    -chardev "socket,id=debug,path=$(qemu_path "$run/gdb.sock"),server=on,wait=off" -gdb chardev:debug \
    -drive "if=none,id=cfs-root,format=qcow2,file=$(qemu_path "$run/root.qcow2")" \
    -device "virtio-blk-pci,drive=cfs-root,serial=cfs-root" \
    "${args[@]}"
