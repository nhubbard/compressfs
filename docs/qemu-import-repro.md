# Reproduce a CompressFS import in QEMU

Build the Arch guest once, store a read-only QCOW2 image in your home
directory, and boot an independent writable copy for each run. The launcher
uses a reflink where available and a regular sparse copy elsewhere. The
physical target remains writable across runs, so restore its baseline before
each import.

## Create the base once

Run QEMU on the host and do the entire Arch installation inside the VM.
The installer sees one blank virtual disk and has internet access through
QEMU user networking. The guest uses the official Arch repositories and
stock `linux` kernel. The setup uses a fixed virtual CPU model without
x86-64-v4 features.

On the host, install `edk2-ovmf` alongside QEMU and run this from a
graphical session. The netboot.xyz ISO supports UEFI boot.

```bash
vm="$HOME/cfs-repro-vm"
mkdir -p "$vm/runs"
curl -fL https://boot.netboot.xyz/ipxe/netboot.xyz.iso -o "$vm/netboot.xyz.iso"
test ! -e "$vm/install.qcow2" && qemu-img create -f qcow2 "$vm/install.qcow2" 128G
ovmf=/usr/share/edk2/x64
install -m 0600 "$ovmf/OVMF_VARS.4m.fd" "$vm/install-vars.fd"
qemu-system-x86_64 -machine q35,accel=kvm -cpu Nehalem -m 4G -smp 4 \
    -drive "if=pflash,unit=0,format=raw,readonly=on,file=$ovmf/OVMF_CODE.4m.fd" \
    -drive "if=pflash,unit=1,format=raw,file=$vm/install-vars.fd" \
    -drive "if=virtio,format=qcow2,file=$vm/install.qcow2" \
    -vga none -device virtio-vga -nic user,model=virtio-net-pci -cdrom "$vm/netboot.xyz.iso" -boot order=d
```

In netboot.xyz, choose **Linux Network Installs**,
then **Arch Linux**, then the offered Arch release. Wait for the Arch
live shell. [netboot.xyz download and boot options](https://github.com/netbootxyz/netboot.xyz) · [Arch Linux netboot menu source](https://raw.githubusercontent.com/netbootxyz/netboot.xyz/development/roles/netbootxyz/templates/menu/archlinux.ipxe.j2)

Run the following commands **at the Arch live shell inside QEMU**. Check
`lsblk` first. The partitioning command initializes the blank virtual
disk at `/dev/vda`.

```bash
test -d /sys/firmware/efi && echo 'Booted in UEFI mode'
lsblk -o NAME,SIZE,TYPE,MOUNTPOINTS
sfdisk /dev/vda <<'PARTITIONS'
label: gpt
size=512MiB, type=U
type=L
PARTITIONS
udevadm settle
mkfs.fat -F 32 /dev/vda1
mkfs.ext4 /dev/vda2
mount /dev/vda2 /mnt
mkdir -p /mnt/efi
mount /dev/vda1 /mnt/efi
pacstrap -K /mnt base base-devel linux linux-headers grub dosfstools \
    rust rust-src rust-bindgen clang llvm lld cmake ninja pkgconf \
    fuse3 liburing zstd sqlite numactl attr tmux xfsprogs \
    gdb git ripgrep strace bc cpio pahole perl python
genfstab -U /mnt > /mnt/etc/fstab
echo cfs-repro > /mnt/etc/hostname
printf 'fuse\n' > /mnt/etc/modules-load.d/cfs-repro-fuse.conf
printf 'options fuse enable_uring=1\n' > /mnt/etc/modprobe.d/cfs-repro-fuse.conf
printf 'kernel.io_uring_disabled = 0\n' > /mnt/etc/sysctl.d/90-cfs-repro-uring.conf
arch-chroot /mnt passwd root
cat >> /mnt/etc/default/grub <<'GRUB'

GRUB_SERIAL_COMMAND="serial --unit=0 --speed=115200"
GRUB_TERMINAL="console serial"
GRUB_CMDLINE_LINUX="console=tty0 console=ttyS0,115200 nokaslr sysrq_always_enabled fuse.enable_uring=1"
GRUB
arch-chroot /mnt grub-install --target=x86_64-efi --efi-directory=/efi --removable --no-nvram
arch-chroot /mnt grub-mkconfig -o /boot/grub/grub.cfg
arch-chroot /mnt pacman -Q > /mnt/root/base-packages.txt
umount -R /mnt
poweroff
```

Back on the host, check the closed image and save the read-only base.
Then smoke boot it through the ordinary guest bootloader with no physical
disks attached. Log in on the serial console, check `uname -r`, and
power off.

```bash
qemu-img check "$vm/install.qcow2"
test ! -e "$vm/base.qcow2" &&
    cp --reflink=auto --sparse=always "$vm/install.qcow2" "$vm/base.qcow2" &&
    chmod 0444 "$vm/base.qcow2"
mkdir -p "$vm/empty-kit"
RUN_PARENT="$vm/runs" tools/run-import-repro-vm.sh \
    "$vm/base.qcow2" - "$vm/empty-kit" - -
```

The `-` in the kernel position tells QEMU to boot GRUB from the copied
disk through OVMF. GRUB is installed at the standard EFI fallback path
`EFI/BOOT/BOOTX64.EFI`, so every run can start with fresh firmware
variables. The QCOW2 contains its own kernel, initramfs and userspace.
The package list inside it records the installed versions. [Arch installation guide](https://wiki.archlinux.org/title/Installation_guide)

## Provision the stock Arch development base

The revised installer provisions the development packages and startup
settings in `base.qcow2` once. If you already installed Arch from the
earlier instructions, keep that install and use the one-time `packages`
step below to bring it up to date. From the guest console, power off and
start one writable provisioning copy of the saved `base.qcow2`. This step
attaches neither physical partition nor source directory.

On the host, from the CompressFS checkout:

```bash
vm="$HOME/cfs-repro-vm"
kit_parent=$(mktemp -d "$vm/dev-inputs.XXXXXXXX")
dev_kit="$kit_parent/kit"
tools/stage-import-repro-dev.sh base "$dev_kit"
VM_ACCEL=kvm VM_NETWORK=1 RUN_PARENT="$vm/runs" tools/run-import-repro-vm.sh \
    "$vm/base.qcow2" - "$dev_kit" - -
```

The base kit contains a snapshot of libzstdio, the unchanged
`~/libzstdio/exec.sh`, and the stable `compressfs-packed.cfs` image.
It also contains the Cargo manifests used to warm the dependency cache.
The 64 GiB image is staged with a reflink where possible and sparseness
preserved. Budget host and guest space for its allocated blocks.

In the provisioning guest as root, start DHCP and DNS for its VirtIO NIC,
and mount the kit:

```bash
install -d /run/systemd/network /run/cfs-kit
cat > /run/systemd/network/20-cfs-repro.network <<'NETWORK'
[Match]
Name=en* eth*

[Network]
DHCP=yes
NETWORK
systemctl start systemd-networkd systemd-resolved
ln -sfn /run/systemd/resolve/stub-resolv.conf /etc/resolv.conf
modprobe 9pnet_virtio
mount -t 9p -o ro,trans=virtio,version=9p2000.L,msize=1048576 cfs-kit /run/cfs-kit
```

For a base installed with the earlier instructions, run
`bash /run/cfs-kit/provision-import-repro-guest.sh packages` once and reboot
after it succeeds. Repeat the network and kit mount commands after the
reboot. A base from the revised installer can go straight to the build:

```bash
bash /run/cfs-kit/provision-import-repro-guest.sh build
```

The build phase compiles and tests Zstdio-Fuse with the guest libraries,
requires that its FUSE test opens an io_uring ring, and configures FUSE
to load at startup with io_uring enabled. It caches the Cargo
dependencies from the lockfile for offline builds. The base retains
`/root/libzstdio` and the packed image and manifests in
`/var/lib/cfs-repro`. Each test VM gets its own CompressFS working tree
and builds it with the guest's headers and toolchain.
[Linux FUSE io_uring documentation](https://kernel.org/doc/html/latest/filesystems/fuse/fuse-io-uring.html)

After provisioning succeeds, power off the guest. On the host, set
`run` to the **provisioning** run directory printed by the launcher:

```bash
run=/path/to/the/printed/provisioning-run
qemu-img check "$run/root.qcow2"
test ! -e "$vm/dev-base.qcow2" &&
    cp --reflink=auto --sparse=always "$run/root.qcow2" "$vm/dev-base.qcow2" &&
    chmod 0444 "$vm/dev-base.qcow2"
```

Keep `dev-base.qcow2` to reproduce the same software environment. For a
fresh build from mirrors on another day, use the recorded Arch package
versions and an Arch Linux Archive snapshot. Keep each run kit if you want to reproduce that run’s source tree.
If you built a development base from the earlier instructions, provision
a new one from the original Arch image so it starts with an empty
`/root/compressfs` and the updated guest commands. Save it under a new
name if `dev-base.qcow2` already exists.

## Run the complete reproduction automatically

The automation starts from the saved development base. It stages the current
checkout, boots QEMU, logs in as root over the serial socket, starts and detaches
the guest tmux session, builds and restores the baseline, and starts the import.
It needs no further input when given the guest password in `.env`:

```bash
vm="$HOME/cfs-repro-vm"
target=/dev/disk/by-partuuid/26bbc4ec-a06a-40f0-9878-5beb5f941431
lsblk -o NAME,PATH,SERIAL,PARTUUID,RO,SIZE,TYPE,MOUNTPOINTS
cp --no-clobber .env.example .env
chmod 600 .env
# Set CFS_REPRO_ROOT_PASSWORD in .env, then run:
tools/automate-import-repro-run.py --overwrite-cfs-target \
    "$vm/dev-base.qcow2" "$target" "$HOME/grh-backing"
```

For an unattended model-driven debugging loop and complete-kernel-hang
detection, follow [Model-driven kernel-hang reproduction](model-import-repro.md).

The overwrite flag confirms that the physical partition is disposable. The
runner imports without asking for additional confirmation, so check the target
identity first. Omit `--root-password-file` to enter the guest password once at
a hidden prompt when neither `.env` nor `CFS_REPRO_ROOT_PASSWORD` supplies it.
Use `--env-file` to select a different dotenv file. `sudo` can separately prompt
for the host password before the VM starts.

The runner records `automation.log`, `serial.log`, and `automation.json` in the
printed run directory. The JSON summary reports the import and QEMU statuses.
Import logs remain under `artifacts/import.*/`. A kernel panic, oops, protection
fault, sanitizer report, or watchdog fault produces `fault.log`, stops QEMU
after a short evidence-collection delay, and returns status 4. A normal guest
poweroff follows every completed import. Timeouts and automation failures also
stop QEMU so they do not leave the physical partition attached.
A hung-task warning produces `gdb-hung-task.log` and resumes the guest instead
of stopping at the first warning. A later fatal fault or heartbeat timeout
still produces the usual `gdb.log` and stops the run.
During the build and import, a guest heartbeat allows the runner to detect a
complete kernel hang that emits no panic or oops. By default, 120 seconds
without a new ten-second heartbeat produces the `kernel-hang` outcome,
`fault.log`, and return status 4.

The return status is 0 for a clean import and shutdown, 1 for a nonzero import
or setup command, 3 for an automation or QEMU failure, and 4 for a detected
kernel fault or hang. The default overall timeout is six hours; use `--timeout`,
`--login-timeout`, `--crash-grace`, `--heartbeat-interval`, and
`--heartbeat-timeout` to adjust the timing. Host settings for
`BUILD_JOBS`, `CFS_READERS`, `CFS_JOBS`, `CFS_BUFFER_MIB`, and
`CFS_MOUNT_OPTIONS` are forwarded to the guest. The `VM_*`, `RUN_PARENT`, and
OVMF settings accepted by the ordinary launcher also apply. Each invocation
restores the packed baseline before importing, including after a prior crash.
Unless explicitly overridden, automation sets `CFS_BUFFER_MIB=4096` so the
importer's read-ahead budget fits the default 12 GiB guest.

## Start an interactive hardware-backed test run

On the host:

```bash
vm="$HOME/cfs-repro-vm"
target=/dev/disk/by-partuuid/26bbc4ec-a06a-40f0-9878-5beb5f941431
lsblk -o NAME,PATH,SERIAL,PARTUUID,RO,SIZE,TYPE,MOUNTPOINTS
tools/start-import-repro-run.sh "$vm/dev-base.qcow2" "$target" "$HOME/grh-backing"
```

The launcher exposes the host partition as `/dev/disk/by-id/virtio-cfs-target`
with its host logical and physical sector sizes. Keep it unmounted on the
host until the guest shuts down. The guest can write directly to the
partition. `~/grh-backing` is exported through a read-only VirtIO 9p
share. Keep it quiescent throughout the run. If the data changes between
runs, export the same read-only snapshot each time. The launcher makes a
fresh writable copy of the development base and records the serial log
and GDB socket in the printed run directory. The host wrapper also
exports a writable `artifacts/` directory for guest logs. The kit and
backing data are separate read-only exports. Use guest `poweroff` for a
clean shutdown. If stuck at the serial login prompt, press `Ctrl+a`, then
`x` to stop QEMU immediately.

For manual kernel debugging, connect GDB to the printed `gdb.sock` through
`socat` and the matching uncompressed kernel ELF:

```bash
gdb /usr/lib/modules/$(uname -r)/build/vmlinux
(gdb) target remote | socat - UNIX-CONNECT:/path/to/run/gdb.sock
```

Attaching stops all guest CPUs; `detach` resumes them. The automated driver
captures all-CPU backtraces and registers here on a fault or heartbeat timeout.
Use `--vmlinux /usr/lib/modules/$(uname -r)/build/vmlinux` if the matching ELF
is not in the default `build/` directory beside the selected kernel image.

## Replay after a source change

After shutting down the previous VM, rerun the same host launcher command.
It stages the current checkout and boots a fresh copy of the development
base. At the guest root console run `start-import-repro-guest`. In the
tmux **build** window, run:

```bash
bash ~/compressfs/tools/run-import-repro-guest.sh --overwrite-cfs-target
```

This builds the current module and tools, waits for the Zstdio-Fuse mount,
restores the packed baseline to the designated test partition, and runs
the import in the same window. Use the overwrite flag only for the
throwaway target. The command stops before restoring the partition if the
build fails or the source mount is unavailable. Set `CFS_MOUNT_OPTIONS`
or `CFS_BUFFER_MIB` on this command to override the defaults. Because the
command comes from the staged checkout, you can reuse your current
development base.

## Build, restore and import manually

At the guest root console, run:

```bash
start-import-repro-guest
```

If an older base reports `FUSE with enable_uring=1 is required`,
run these commands as guest root, then retry:

```bash
modprobe fuse
printf 'Y\n' > /sys/module/fuse/parameters/enable_uring
sysctl -w kernel.io_uring_disabled=0
start-import-repro-guest
```

The session extracts the current CompressFS snapshot into `/root/compressfs`.
The kit includes tracked source and non-ignored changes in the project
directories, including uncommitted files. It excludes host build output.
The command mounts the source share read-only and puts the maintenance
writes from libzstdio in a guest-local writable filesystem layer.

If an older guest script starts Zstdio-Fuse with
`Could not initialize compression storage: Permission denied`, check
that `/root/grh-backing` is an OverlayFS mount, then make the daemon's
private directory root-owned in that mount. Run these in the **zstdio**
window:

```bash
test "$(findmnt -n -o FSTYPE --mountpoint /root/grh-backing)" = overlay &&
    chown 0:0 /root/grh-backing/.zstdio-storage &&
    chmod 0700 /root/grh-backing/.zstdio-storage &&
    (cd /root/libzstdio && bash ./exec.sh)
```

The tmux session has three windows. Use `Ctrl-b w` to select one.

- **zstdio** starts your unchanged `~/libzstdio/exec.sh` in its own terminal.
- **build** is a shell in `~/compressfs`. Build with
  `prepare-import-repro-guest build`, or use the Makefile directly.
  The helper builds debug symbols into the module and uses the saved
  Cargo cache. The Makefile selects GCC or Clang from the guest kernel's
  build configuration. For source snapshots that predate compiler
  detection, run `make module LLVM= KCFLAGS=-g KRUSTFLAGS=-Cdebuginfo=2`
  on a GCC-built Arch kernel, then `make tools 'CARGO=cargo --offline --locked'`. If `Cargo.lock` gains a dependency, refresh the cache on
  a writable guest with networking before using the offline build.
- **import** is a shell ready for `run-import-repro-guest` after the
  FUSE and CompressFS mounts are ready.

From the **build** window, explicitly apply the packed baseline and mount
the designated throwaway partition:

```bash
prepare-import-repro-guest --overwrite-cfs-target
```

This loads the current guest-built module, runs the current
`mkcompressfs --indexed install-packed`, and mounts at `/mnt/compressfs`.
It defaults to the latest mount options in your shell history,
`rw,recompress=60`. To replay the earlier allocation and readahead run,
set `CFS_MOUNT_OPTIONS=rw,nosuid,nodev,verify_allocations,read_workspaces=4,max_folio_order=2,no_pair_readahead`
on the preparation command. Writable packed CompressFS requires
512-byte logical and physical sectors.

From the **import** window, run the helper from the staged checkout.
This uses the current logging helper even with an older base:

```bash
bash ~/compressfs/tools/run-import-repro-guest.sh
```

The defaults match your recent Fish history. The source is
`~/grh-verification/test`, the destination is `/mnt/compressfs/lean-test`,
and the flags are `--pre-scan --skip-existing --readers 64 --jobs 64
--buffer-mib 32768`. For a guest with less RAM, run
`CFS_BUFFER_MIB=8192 bash ~/compressfs/tools/run-import-repro-guest.sh`. The buffer is a budget and
the workload also needs room for FUSE, page cache and worker memory.

## Capture failures and stop the VM

The import helper preserves the terminal display and records importer
output as it is emitted. Look in `artifacts/import.*/import.log` inside
the host run directory, or in `/var/log/cfs-repro/` in the guest when the
log share is unavailable. On return, the helper writes `exit-status`
and a kernel journal snapshot to `kernel.log`. If a panic prevents those
files from being written, check the host's `serial.log`, which QEMU has
been recording since boot.

If an import is **already running** under the older helper, open the
**build** window and capture the import window's existing scrollback
and subsequent output:

```bash
mkdir -p /var/log/cfs-repro
tmux capture-pane -p -S - -t cfs-repro:import > /var/log/cfs-repro/import-before.log
tmux pipe-pane -o -t cfs-repro:import 'cat >> /var/log/cfs-repro/import-live.log'
```

After a failure, run `journalctl -k -b --no-pager` in the guest if it
still responds. If your running VM has no writable log share, print the
captured logs from the plain serial console after detaching from tmux so
QEMU records them in the host serial log.

When you finish inspecting the failure, stop the importer if it is
still running and unmount `/mnt/compressfs`. Then use guest `poweroff`
or request an ACPI shutdown from a second host terminal:

```bash
sudo tools/stop-import-repro-run.py /absolute/path/to/the/printed/run-directory
```

The stop command waits for QEMU to exit and leaves the run disk and logs
available. The interactive workflow leaves the build, restore and import to the
operator; restore the physical target from the same baseline before its next
test. The automatic runner performs that restore itself on every invocation.

## Attach the kernel debugger

The guest boots with `nokaslr` and records kernel output on the serial
console. Set `VM_PAUSE=1` on launch to attach before boot. Use the matching
Arch kernel's `vmlinux` and the exact guest-built `compressfs.ko` from
`/root/compressfs/kernel/` when debugging on the host. Archive the debug
artifacts with any run where you rebuild the module. If QEMU runs under
sudo, grant your account access to the private run directory and socket
with `sudo setfacl -m "u:$USER:--x" "$run"` and
`sudo setfacl -m "u:$USER:rw-" "$run/gdb.sock"`.

```gdb
target remote /absolute/path/to/run/gdb.sock
hbreak panic
hbreak oops_enter
hbreak __warn
continue
```

After `insmod`, interrupt execution and use `lx-symbols` with the staged
module directory if the matching kernel has GDB scripts available. Use
`bt` and `info registers` at a stop. For a run that turns warnings and
oopses into a panic, add `oops=panic panic_on_warn=1 panic=0 ignore_loglevel`
to the Linux command line in GRUB. If you need additional instrumentation
or kernel-wide DWARF that the Arch packages do not provide, build a separate
debug kernel inside the guest and rebuild CompressFS against its headers.
[QEMU GDB documentation](https://www.qemu.org/docs/master/system/gdb.html) · [Linux kernel GDB documentation](https://kernel.org/doc/html/latest/process/debugging/gdb-kernel-debugging.html)

## Reproduce with the host CachyOS kernel

The stock Arch guest did not reproduce the failure. The host currently
runs `7.3.8-1-cachyos`, with matching kernel and headers packages in its
package cache. This kernel requires x86-64-v4. Use KVM with the host CPU
model and save a separate guest base for this experiment.

Create `.env` as described above, then automate both the installation and
direct-boot smoke test:

```bash
tools/create-cachyos-repro-base.py --non-interactive --no-sudo
```

The command is idempotent and leaves the existing base untouched. When creation
is needed, it stages the exact cached host kernel and headers, installs them in
a writable copy of `dev-base.qcow2`, installs the current Arch Rust compiler
and sources needed by the precompiled kernel Rust crates, checks and saves a candidate image, and
direct-boots that candidate with the host `vmlinuz`. It publishes
`cachyos-base.qcow2` only after the guest reports the expected `uname -r` and a
readable matching module build tree. Each phase leaves serial output and a JSON
summary in its run directory. The default timeout is 30 minutes per boot.
The `--no-sudo` mode is valid because these provisioning VMs attach no physical
devices; hardware-backed import runs still need their normal device privileges.

The manual equivalent follows.

On the host, stage the exact packages and boot a writable copy of the
existing development base without physical devices:

```bash
vm="$HOME/cfs-repro-vm"
kit_parent=$(mktemp -d "$vm/host-kernel-inputs.XXXXXXXX")
kernel_kit="$kit_parent/kit"
tools/stage-host-kernel-repro.sh "$kernel_kit"
VM_ACCEL=kvm RUN_PARENT="$vm/runs" tools/run-import-repro-vm.sh \
    "$vm/dev-base.qcow2" - "$kernel_kit" - -
```

Inside that guest, copy the matching kernel modules and build tree into
the VM. The guest's Arch userspace remains installed.

```bash
mkdir -p /run/cfs-kit
modprobe 9pnet_virtio
mount -t 9p -o ro,trans=virtio,version=9p2000.L cfs-kit /run/cfs-kit
bash /run/cfs-kit/install-guest.sh
poweroff
```

On the host, set `run` to the path printed by the launcher. Save this
guest disk as its own read-only base, then smoke boot it with the host
kernel directly. The direct boot uses the existing ext4 root partition.

```bash
run=/path/to/the/printed/run-directory
qemu-img check "$run/root.qcow2"
test ! -e "$vm/cachyos-base.qcow2" &&
    cp --reflink=auto --sparse=always "$run/root.qcow2" "$vm/cachyos-base.qcow2" &&
    chmod 0444 "$vm/cachyos-base.qcow2"
release=$(cat "$kernel_kit/release")
kernel="/usr/lib/modules/$release/vmlinuz"
VM_ACCEL=kvm RUN_PARENT="$vm/runs" tools/run-import-repro-vm.sh \
    "$vm/cachyos-base.qcow2" "$kernel" "$vm/empty-kit" - -
```

Check `uname -r` and the matching build tree in the smoke guest. For a
hardware run, stage the current CompressFS source and set `VM_KERNEL_IMAGE`:

```bash
target=/dev/disk/by-partuuid/26bbc4ec-a06a-40f0-9878-5beb5f941431
VM_KERNEL_IMAGE="$kernel" tools/start-import-repro-run.sh \
    "$vm/cachyos-base.qcow2" "$target" "$HOME/grh-backing"
```

Build CompressFS in that guest. The existing host module has an older release
string. The model-driven runner accepts the same image through
`--kernel-image`.
