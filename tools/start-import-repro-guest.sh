#!/usr/bin/env bash
set -euo pipefail

die() { printf '%s\n' "$*" >&2; exit 1; }

[[ $EUID -eq 0 && $# -eq 0 ]] || die "Usage as guest root: $0"

kit=/run/cfs-kit
state=/var/lib/cfs-repro
source_mount=/mnt/cfs-source
project=/root/compressfs
session=cfs-repro

modprobe fuse
uring_parameter=/sys/module/fuse/parameters/enable_uring
[[ -r $uring_parameter ]] || die 'The running FUSE driver has no enable_uring parameter.'
if [[ $(<"$uring_parameter") != Y ]]; then
    printf 'Y\n' > "$uring_parameter"
fi
[[ -c /dev/fuse ]] || die 'The FUSE device /dev/fuse is missing.'
if [[ $(sysctl -n kernel.io_uring_disabled) != 0 ]]; then
    sysctl -w kernel.io_uring_disabled=0
fi

mkdir -p "$kit" "$source_mount" "$state/upper" "$state/work" \
    /root/grh-backing /root/grh-verification/test
modprobe 9pnet_virtio
if ! mountpoint -q "$kit"; then
    mount -t 9p -o ro,trans=virtio,version=9p2000.L,msize=1048576 cfs-kit "$kit"
fi
(cd -- "$kit" && sha256sum -c SHA256SUMS)
if [[ ! -e $project ]]; then
    checkout=$(mktemp -d /root/.cfs-source.XXXXXXXX)
    trap 'rm -rf -- "$checkout"' EXIT
    tar -xf "$kit/compressfs.tar" -C "$checkout"
    cp -- "$kit/SHA256SUMS" "$checkout/.repro-source-sha256"
    mv -T -- "$checkout" "$project"
    trap - EXIT
else
    cmp -s "$kit/SHA256SUMS" "$project/.repro-source-sha256" ||
        die 'The existing CompressFS tree came from a different kit. Start a fresh VM copy.'
fi

if ! mountpoint -q "$source_mount"; then
    mount -t 9p -o ro,trans=virtio,version=9p2000.L,msize=1048576 cfs-source "$source_mount"
fi
if ! mountpoint -q /root/grh-backing; then
    mount -t overlay overlay \
        -o "lowerdir=$source_mount,upperdir=$state/upper,workdir=$state/work" /root/grh-backing
fi

# libzstdio requires its private metadata directory to belong to its daemon.
# Changing the directory through OverlayFS copies the metadata into the guest.
storage=/root/grh-backing/.zstdio-storage
[[ $(findmnt -n -o FSTYPE --mountpoint /root/grh-backing) == overlay ]] ||
    die '/root/grh-backing must be the guest OverlayFS mount.'
if [[ -e $storage || -L $storage ]]; then
    [[ -d $storage && ! -L $storage ]] || die "$storage must be a directory."
    if [[ $(stat -c '%u:%g %a' -- "$storage") != '0:0 700' ]]; then
        chown --no-dereference 0:0 -- "$storage"
        chmod 0700 -- "$storage"
    fi
fi

if ! tmux has-session -t "=$session" 2>/dev/null; then
    mkdir -p /var/log/cfs-repro
    tmux new-session -d -s "$session" -n build -c "$project"
    tmux new-window -d -t "$session" -n zstdio -c /root/libzstdio \
        "script --quiet --flush --command 'bash ./exec.sh' /var/log/cfs-repro/zstdio.log; exec bash"
    tmux new-window -d -t "$session" -n import -c "$project"
fi
exec tmux attach-session -t "=$session"
