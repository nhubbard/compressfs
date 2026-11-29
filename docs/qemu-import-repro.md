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
GRUB_CMDLINE_LINUX="console=tty0 console=ttyS0,115200 nokaslr sysrq_always_enabled"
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

## Start a hardware-backed test run

On the host:

```bash
vm="$HOME/cfs-repro-vm"
target=/dev/disk/by-partuuid/26bbc4ec-a06a-40f0-9878-5beb5f941431
lsblk -o NAME,PATH,SERIAL,PARTUUID,RO,SIZE,TYPE,MOUNTPOINTS
kit_parent=$(mktemp -d "$vm/run-inputs.XXXXXXXX")
run_kit="$kit_parent/kit"
tools/stage-import-repro-dev.sh run "$run_kit"
sudo VM_ACCEL=kvm RUN_PARENT="$vm/runs" tools/run-import-repro-vm.sh \
    "$vm/dev-base.qcow2" - "$run_kit" "$target" "$HOME/grh-backing"
```

The launcher exposes the host partition as `/dev/disk/by-id/virtio-cfs-target`
with its host logical and physical sector sizes. Keep it unmounted on the
host until the guest shuts down. The guest can write directly to the
partition. `~/grh-backing` is exported through a read-only VirtIO 9p
share. Keep it quiescent throughout the run. If the data changes between
runs, export the same read-only snapshot each time. The launcher makes a
fresh writable copy of the development base and records the serial log
and GDB socket in the printed run directory. Use guest `poweroff` for a
clean shutdown. If stuck at the serial login prompt, press `Ctrl+a`, then
`x` to stop QEMU immediately.

## Build, restore and import in the guest

At the guest root console, run:

```bash
start-import-repro-guest
```

This extracts the current CompressFS snapshot into `/root/compressfs`.
The kit includes tracked source and non-ignored changes in the project
directories, including uncommitted files. It excludes host build output.
The command mounts the source share read-only and puts the maintenance
writes from libzstdio in a guest-local writable filesystem layer.

The tmux session has three windows. Use `Ctrl-b w` to select one.

- **zstdio** starts your unchanged `~/libzstdio/exec.sh` in its own terminal.
- **build** is a shell in `~/compressfs`. Build with
  `prepare-import-repro-guest build`, or use the Makefile directly.
  The helper builds debug symbols into the module and uses the saved
  Cargo cache. If `Cargo.lock` gains a dependency, refresh the cache on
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

From the **import** window, run:

```bash
run-import-repro-guest
```

The defaults match your recent Fish history. The source is
`~/grh-verification/test`, the destination is `/mnt/compressfs/lean-test`,
and the flags are `--pre-scan --skip-existing --readers 64 --jobs 64
--buffer-mib 32768`. For a guest with less RAM, run
`CFS_BUFFER_MIB=8192 run-import-repro-guest`. The buffer is a budget and
the workload also needs room for FUSE, page cache and worker memory.

Unmount the target before a clean shutdown. After a failure, retain the
run directory and restore the physical target from the baseline before
the next test.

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
