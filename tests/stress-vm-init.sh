#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only
set -euo pipefail
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
export DEBIAN_FRONTEND=noninteractive
exec 3>&1

finish() {
    local status=$?
    trap - EXIT
    set +e
    if mountpoint -q /results; then
        tar -C /results -cf /results/reports.tar provision.log --exclude=stress.img \
            --exclude=pjdfstest --exclude=xfstests --exclude=mnt work
        archive_status=$?
        if (( status == 0 )); then status=$archive_status; fi
        sync
        umount /results
    fi
    if (( status == 0 )); then
        echo COMPRESSFS_STRESS_VM_PASS >&3
    else
        printf 'COMPRESSFS_STRESS_VM_FAIL %s\n' "$status" >&3
    fi
    /payload/bin/busybox poweroff -f
}
trap finish EXIT
mount -t devtmpfs devtmpfs /dev
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t ext4 /dev/vda /results
mkdir -p /results/work
mkdir -p /tmp
chmod 1777 /tmp
touch /results/provision.log

for tool in mkfs-compressfs fsck-compressfs cfsstat; do
    status=0
    "/payload/bin/$tool" --help > "/results/work/$tool-preflight.log" 2>&1 || status=$?
    if (( status >= 126 )); then
        printf 'Failed to start guest tool %s (exit %s)\n' "$tool" "$status" >&2
        exit "$status"
    fi
done

while IFS= read -r module; do
    /payload/bin/busybox insmod "$module"
done < /payload/boot-modules
/payload/bin/busybox ip link set lo up
/payload/bin/busybox ip link set eth0 up
/payload/bin/busybox ip addr add 10.0.2.15/24 dev eth0
/payload/bin/busybox ip route add default via 10.0.2.2
rm -f /etc/resolv.conf
printf 'nameserver 10.0.2.3\n' > /etc/resolv.conf
printf '#!/bin/sh\nexit 101\n' > /usr/sbin/policy-rc.d
chmod +x /usr/sbin/policy-rc.d

echo 'Installing filesystem test build dependencies inside the VM'
{
    apt-get -o Acquire::https::Timeout=20 -o Acquire::Retries=2 update
    apt-get -o Acquire::https::Timeout=20 -o Acquire::Retries=2 install -y --no-install-recommends \
        autoconf automake build-essential ca-certificates git kmod perl util-linux \
        libtool libtool-bin pkg-config libacl1-dev libaio-dev libcap-dev \
        libgdbm-dev libgdbm-compat-dev liburing-dev uuid-dev xfslibs-dev xfsprogs
} > /results/provision.log 2>&1
STRESS_PAYLOAD=/payload STRESS_RESULTS_ROOT=/results/work \
    bash /payload/run-filesystem-stress.sh
