# CompressFS

CompressFS is an experimental Linux filesystem that stores file data in
independent Zstandard frames. Applications read ordinary, uncompressed
bytes through the Linux page cache. The native kernel module supports
block devices, partitions, and loop-backed images.

The writable indexed format supports nested directories, hard links,
buffered writes, and copy-on-write checkpoints. Extended volumes support
symbolic links. Attribute-capable volumes also support user and trusted
extended attributes and POSIX ACLs. The project includes image builders,
an offline checker, compression accounting, and a parallel importer for
existing mounts such as libzstdio FUSE.

Use disposable images or partitions and keep the original data during
evaluation. The QEMU suites exercise remount and crash recovery, including
injected I/O errors. Physical-drive qualification is still in progress.

## Build and try the userspace tools

Install Rust 1.89 or newer, Cargo, a C linker, and the Zstandard and SQLite
development libraries. On Debian and Ubuntu, the library packages are
`libzstd-dev` and `libsqlite3-dev`.

From a fresh checkout, build the tools and check a small read-only image
without loading a module or touching a block device:

```sh
make tools
mkdir -p build
printf 'hello from CompressFS\n' > build/example.txt
target/release/mkcompressfs build/example.cfs \
  --file example.txt build/example.txt
target/release/fsck-compressfs -n build/example.cfs
make test
```

### Pack or migrate an indexed volume

The packed indexed format places file payloads on 512-byte boundaries
while keeping metadata pages at 4 KiB. To pack the latest checkpoint of
an unmounted, healthy indexed volume into a new sparse image:

```sh
target/release/mkcompressfs --indexed pack-copy SOURCE packed.cfs
target/release/fsck-compressfs -n packed.cfs
```

The copy keeps existing compression frames and preserves file metadata,
hard links, symlinks, and extended attributes. Both new checkpoints
reference the copied snapshot. The packed image requires a module that
supports the packed format. Writable packed mounts require backing devices
with 512-byte logical and physical sectors. To create a packed image
directly from a source directory, use `mkcompressfs --indexed format`
with `--packed-format`.

Add `--recompress` to `pack-copy` to run a synchronous Zstd level 19 pass
on the latest checkpoint. It uses the available CPUs up to 32 workers,
with at most 32 payloads in flight. The tool writes results directly to
the staging image in extent order. It keeps a replacement frame only if
it occupies fewer 512-byte sectors, reports the savings beyond packing
alone, and publishes the new image after verification.

To migrate an existing partition, unmount it and put the staging image on
separate storage. This command holds the partition exclusively while it packs
and verifies the image, then replaces the partition contents with that image.

```sh
sudo target/release/mkcompressfs --indexed migrate-packed DEVICE /other-disk/packed.cfs --force
```

The image retains the latest checkpoint and remains available for recovery.
If installation is interrupted after the image is published, use
`mkcompressfs --indexed install-packed /other-disk/packed.cfs DEVICE --force`
to reinstall it. Keep the image until the migrated volume has been checked
and mounted successfully.

Packing and installation show progress on standard error. The tool reports
metadata checks, payload verification, copying, and checkpoint publication
as separate stages. Redirected output uses periodic lines.



## Build the kernel module

Use a prepared, Rust-enabled Linux kernel build tree and its matching
compiler and linker toolchain. The module must match the kernel where it
will load.

```sh
make module KDIR=/path/to/kernel/build KERNEL_RUSTC=/path/to/rustc
```

- [Installation, formatting, and mounting](docs/usage.md#mount-a-partition)
- [Importing from a libzstdio mount](docs/usage.md#import-from-a-libzstdio-mount)
- [Reproducing a hardware-backed import in QEMU](docs/qemu-import-repro.md)
- [Model-driven kernel-hang reproduction](docs/model-import-repro.md)
- [QEMU tests and fault injection](docs/usage.md#build-the-module-and-run-the-vm-tests)
- [Offline filesystem checks](docs/usage.md#offline-filesystem-checks)
- [Architecture](docs/architecture.md) and [physical NVMe qualification](docs/nvme-qualification.md)
- On-disk formats [v1](docs/format-v1.md), [v2](docs/format-v2.md), [v3](docs/format-v3.md), and [v4](docs/format-v4.md)

## License

CompressFS is licensed under [GPL-2.0-only](LICENSE).
