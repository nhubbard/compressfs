# Model-driven kernel-hang reproduction

Use this workflow to let a coding model reproduce and investigate a complete
kernel hang from the CompressFS Rust implementation. The model controls source
changes and launches one reproduction at a time; the runner controls the VM,
evidence collection, hang detection, and cleanup.

## Prerequisites

- Use only the documented disposable target partition. Verify its PARTUUID
  before every new target configuration and never substitute a mounted or
  valuable partition.
- Keep the source directory quiescent for the entire attempt.
- Create the development base described in `qemu-import-repro.md`. Keep the
  matching cached CachyOS kernel and headers packages on the host. The stock
  Arch kernel did not reproduce the failure and is useful only as a control.
- Copy `.env.example` to `.env`, set `CFS_REPRO_ROOT_PASSWORD` to the guest root
  password, and run `chmod 600 .env`. The drivers parse this file without
  executing it and never include the password in their commands or logs.
- Give the host invocation noninteractive sudo authorization, either through a
  current sudo timestamp or a narrowly scoped administrator policy. The runner
  uses `sudo -n` and fails instead of prompting.
- Alternatively, after verifying the disposable target, an administrator can
  grant only that partition to your account with
  `sudo setfacl -m "u:$USER:rw-" /dev/nvme0n1p2`. Then add `--no-sudo` to the
  reproduction command. The ACL may need to be restored after a reboot.
- Do not run two attempts concurrently. They share the physical target and the
  source must not change during an attempt.

## Run one attempt

From the CompressFS checkout:

```bash
vm="$HOME/cfs-repro-vm"
target=/dev/disk/by-partuuid/26bbc4ec-a06a-40f0-9878-5beb5f941431
tools/create-cachyos-repro-base.py --non-interactive --no-sudo
release=$(uname -r)
kernel="/usr/lib/modules/$release/vmlinuz"
test -r "$kernel" && test -r "$vm/cachyos-base.qcow2" &&
CFS_MOUNT_OPTIONS='rw,nosuid,nodev,verify_allocations,read_workspaces=4,max_folio_order=2,no_pair_readahead' \
tools/automate-import-repro-run.py --non-interactive --overwrite-cfs-target \
    --kernel-image "$kernel" \
    --timeout 86400 \
    --heartbeat-interval 10 --heartbeat-timeout 120 \
    "$vm/cachyos-base.qcow2" "$target" "$HOME/grh-backing"
```

The command requires no standard input. It stages the current checkout,
including uncommitted source changes, and prints the run directory and final
JSON summary path. Direct kernel boot selects KVM's host CPU model for the
CachyOS kernel's x86-64-v4 requirement. The mount options replay the documented
allocation and readahead configuration. A guest shell emits a heartbeat every
ten seconds throughout the build and import. The host requires a new heartbeat
at least every 120 seconds, so a silent but still-running importer does not look
like a hang. Keep the timeout at several heartbeat intervals to avoid false
positives. The first command is idempotent: if the CachyOS base is absent, it
stages the exact cached kernel packages, installs them in a writable VM copy,
checks the QCOW2, saves a candidate, and direct-boot tests its kernel and module
build tree before publishing `cachyos-base.qcow2`. Provisioning logs and JSON
summaries remain in the printed run directories. For a stock-Arch control, use `dev-base.qcow2`, omit
`--kernel-image`, and choose the desired mount options explicitly.
Provisioning needs no host sudo because it attaches no physical devices.

Zstdio performs its two-pass startup maintenance before mounting the source.
The guest therefore allows up to 1800 seconds for that scan; set
`CFS_SOURCE_TIMEOUT` on the host command to override this limit. The scan is
still covered by guest heartbeats and the overall run timeout.

The automated replay limits importer read-ahead to 4096 MiB for the 12 GiB
guest instead of using the interactive helper's 32768 MiB default. Set
`CFS_BUFFER_MIB` on the host command to override this limit explicitly.

Set `CFS_MODULE_PARAMS` to pass module parameters through `insmod`. For the
instrumented checkout, `CFS_MODULE_PARAMS='debug_heartbeat=1
debug_rust_stages=1 debug_function_trace=1'` records lock ownership, indexed
stage transitions, and sampled payload-claim operations. The guest helper skips
module BTF generation because the repro does not use it and the CachyOS BTF
toolchain otherwise stops the build; DWARF and GDB symbols remain enabled.

## Interpret and iterate

Read the printed `automation.json` before inspecting other files:

- `passed` with exit status 0 means the import and shutdown completed. Do not
  call a fix validated until the relevant targeted tests also pass.
- `import-failed` with status 1 means the guest setup, build, restore, or import
  returned nonzero. Inspect `automation.log` and `artifacts/import.*/`.
- `automation-error` with status 3 indicates a launcher, login, QEMU, or overall
  timeout problem. This alone is not evidence of a kernel defect.
- `kernel-fault` with status 4 means a panic, oops, protection fault, sanitizer
  report, or watchdog signature was captured.
- `kernel-hang` with status 4 means heartbeats stopped without an import result.
  The `heartbeat-timeout` fault and `last_heartbeat_sequence` are recorded.
  This is the expected classification for a complete kernel hang.

For either status-4 outcome, inspect `fault.log` and the end of `serial.log`.
The driver attaches to QEMU's gdbstub before stopping the VM and writes
all-CPU backtraces and registers to `gdb.log`. A hung-task warning instead
writes `gdb-hung-task.log` and resumes the guest, allowing the run to expose a
later complete hang; the warning still makes the final outcome `kernel-fault`
if no fatal fault or heartbeat timeout occurs. It uses the `vmlinux` beside
`--kernel-image`, or an explicit `--vmlinux` path. When the guest exports the
loaded module and its `.text` address, the capture also resolves CompressFS and
Rust frames. This does not require kernel KGDB support, which the CachyOS kernel
does not enable.
A complete hang may have no oops or Rust backtrace. Use the last importer path,
last heartbeat, and any final kernel messages to choose a minimal instrumented
change. Do not claim a precise Rust root cause without a trace or instrumentation
that localizes it.

After each diagnosis, make a focused source change and rerun the identical
command. Every attempt uses a fresh QCOW2 copy and reapplies the packed target
baseline. Preserve the run directory associated with each source revision. Stop
iterating only after a clean reproduction and appropriate regression tests, or
report the remaining blocker with the latest summary and logs.
