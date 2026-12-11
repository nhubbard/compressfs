#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ne 3 ]]; then
    printf 'Usage: %s DEV_BASE.qcow2 TARGET_PARTITION SOURCE_DIRECTORY\n' "$0" >&2
    printf 'Optional environment: VM_KERNEL_IMAGE and the VM_* settings accepted by run-import-repro-vm.sh\n' >&2
    exit 2
fi

tool_dir=$(dirname -- "$(realpath -e -- "${BASH_SOURCE[0]}")")
base=$(realpath -e -- "$1")
target=$(realpath -e -- "$2")
source=$(realpath -e -- "$3")
kernel=${VM_KERNEL_IMAGE:--}
run_parent=${RUN_PARENT:-"$HOME/cfs-repro-vm/runs"}
mkdir -p -- "$run_parent"

# Authenticate before preparing the kit so the console can open immediately.
if [[ ${CFS_REPRO_NO_SUDO:-0} == 1 ]]; then
    privilege=(env)
else
    sudo -v
    privilege=(sudo)
fi
kit_parent=$(mktemp -d "$run_parent/input.XXXXXXXX")
"$tool_dir/stage-import-repro-dev.sh" run "$kit_parent/kit"
exec "${privilege[@]}" RUN_PARENT="$(realpath -e -- "$run_parent")" VM_ACCEL="${VM_ACCEL:-kvm}" \
    VM_MEMORY="${VM_MEMORY:-12G}" VM_VCPUS="${VM_VCPUS:-8}" VM_PAUSE="${VM_PAUSE:-0}" \
    VM_CPU="${VM_CPU:-}" VM_NETWORK="${VM_NETWORK:-0}" VM_ROOT_DEVICE="${VM_ROOT_DEVICE:-}" \
    VM_KERNEL_ARGS="${VM_KERNEL_ARGS:-}" INITRAMFS="${INITRAMFS:-}" \
    OVMF_CODE="${OVMF_CODE:-}" OVMF_VARS_TEMPLATE="${OVMF_VARS_TEMPLATE:-}" \
    VM_EXPORT_LOGS=1 VM_SERIAL_SOCKET="${VM_SERIAL_SOCKET:-0}" RUN_OWNER="$(id -u)" \
    "$tool_dir/run-import-repro-vm.sh" "$base" "$kernel" "$kit_parent/kit" "$target" "$source"
