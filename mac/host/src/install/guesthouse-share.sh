#!/bin/sh
# SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
fwcfg=/sys/firmware/qemu_fw_cfg/by_name/opt/com.ruxn.guesthouse/share/raw
[ -r "$fwcfg" ] || modprobe qemu_fw_cfg 2>/dev/null || true
[ -r "$fwcfg" ] || exit 0
tag=$(tr -d '\0\r\n' < "$fwcfg")
mnt=/mnt/Guesthouse
case "$tag" in
    guesthouse-fs) access=ro ;;
    guesthouse-fs-rw) access=rw; tag=guesthouse-fs ;;
    guesthouse-share) access= ;;
    *) exit 0 ;;
esac
if [ -n "$access" ]; then
    # Prefer Guesthouse-Bus FS (`guesthousefs`, or legacy `kosmfs`) when present; fall back to PCI virtiofs (0x001a).
    modprobe guesthouse_fs 2>/dev/null || modprobe kosm_fs 2>/dev/null || true
    fstype=
    if [ -d /sys/bus/auxiliary/devices ]; then
        for dev in /sys/bus/auxiliary/devices/guesthouse_bus.fs.*; do
            if [ -e "$dev" ]; then
                fstype=guesthousefs
                break
            fi
        done
        if [ -z "$fstype" ]; then
            for dev in /sys/bus/auxiliary/devices/kosm_bus.fs.*; do
                if [ -e "$dev" ]; then
                    fstype=kosmfs
                    break
                fi
            done
        fi
    fi
    if [ -z "$fstype" ]; then
        # Virtio device 26. Older kernels check the tag only at mount time.
        modprobe virtiofs 2>/dev/null || true
        if grep -qsx 0x001a /sys/bus/virtio/devices/virtio*/device &&
           { [ ! -d /sys/fs/virtiofs ] || grep -qsx "$tag" /sys/fs/virtiofs/*/tag; }; then
            fstype=virtiofs
        fi
    fi
    if [ -z "$fstype" ]; then
        echo "Guesthouse: no guesthousefs or virtiofs device for $tag" >&2
        exit 1
    fi
    mkdir -p "$mnt" || exit 1
    if mountpoint -q "$mnt"; then
        # Accept a restart only with a single mount and the requested mode and both restrictions.
        awk -v mnt="$mnt" -v tag="$tag" -v fstype="$fstype" -v mode="$access" '
            $2 == mnt {
                count++
                opts = "," $4 ","
                ok = ($1 == tag && $3 == fstype && index(opts, "," mode ",") &&
                      !(opts ~ /,ro,/ && opts ~ /,rw,/) &&
                      opts ~ /,nosuid,/ && opts ~ /,nodev,/)
            }
            END { exit !(count == 1 && ok) }
        ' /proc/self/mounts && exit 0
        echo "Guesthouse: $mnt already has a conflicting mount" >&2
        exit 1
    fi
    # A failed Guesthouse-Bus FS or VirtIO-FS mount must never fall back to 9p.
    exec mount -t "$fstype" -o "$access,nosuid,nodev" "$tag" "$mnt"
fi
modprobe 9pnet_virtio 2>/dev/null || true
modprobe 9p 2>/dev/null || true
mkdir -p "$mnt" || exit 1
mountpoint -q "$mnt" && exit 0
exec mount -t 9p -o trans=virtio,version=9p2000.L,msize=1048576,cache=loose,nosuid,nodev "$tag" "$mnt"
