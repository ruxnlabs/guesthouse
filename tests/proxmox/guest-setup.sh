#!/bin/sh
# Offline CLI checks, and the search for the guest's render node in a made-up sysfs. No guest, package manager
# or setup payload needed.
set -eu
helper=$(dirname -- "$0")/../../packaging/proxmox/guesthouse-pve-guest.sh
preview=$(sh "$helper" --profile desktop --distro fedora)
echo "$preview" | grep -q 'Dry run'
echo "$preview" | grep -q 'dnf5'
echo "$preview" | grep -q 'Keep the existing desktop'
for distro in ubuntu debian; do
    preview=$(sh "$helper" --profile server --distro "$distro" --dry-run)
    echo "$preview" | grep -q deb-src
    echo "$preview" | grep -q 'No desktop'
done
for distro in arch cachyos; do
    sh "$helper" --profile server --distro "$distro" | grep -q 'No Arch rebuild'
done
if sh "$helper" --profile server --distro opensuse >/dev/null 2>&1 ||
    sh "$helper" --profile windows-server --distro fedora >/dev/null 2>&1 ||
    sh "$helper" --profile server --distro fedora --dry-run --preflight >/dev/null 2>&1 ||
    sh "$helper" --profile server --distro fedora --dry-run --apply >/dev/null 2>&1; then
    echo 'Unexpectedly accepted an unsupported distro or conflicting modes.' >&2
    exit 1
fi

work=$(mktemp -d)
trap 'rm -rf "${work:?}"' EXIT
sed -n '/^virtio_render_node() {/,/^}/p' "$helper" >"$work/function.sh"
[ -s "$work/function.sh" ] || { echo "No virtio_render_node in $helper." >&2; exit 1; }

# Each case has a made-up system of its own, in system.
new_case() {
    system=$(mktemp -d "$work/case.XXXXXX")
    mkdir -p "$system/sys/class/drm" "$system/dev/dri"
}

# A PCI device at SLOT with PCI_DRIVER, as sysfs has it. With VIRTIO_DRIVER, its virtio child is bound to that.
pci_device() {
    device=$system/sys/devices/pci0000:00/$1
    mkdir -p "$device"
    ln -s "../../../bus/pci/drivers/$2" "$device/driver"
    [ -n "${3:-}" ] || return 0
    mkdir "$device/virtio0"
    ln -s "../../../../bus/virtio/drivers/$3" "$device/virtio0/driver"
}

# renderD128 on the device at the path under pci0000:00, with its link in class/drm and its file in dev/dri.
render_node() {
    node=$system/sys/devices/pci0000:00/$1/drm/renderD128
    mkdir -p "$node"
    ln -s "../../../${1##*/}" "$node/device"
    ln -s "../../devices/pci0000:00/$1/drm/renderD128" "$system/sys/class/drm/renderD128"
    [ "${2:-}" = no-file ] || ln -s /dev/null "$system/dev/dri/renderD128"
}

expect() {
    found=no
    if sh -euc '. "$1"; virtio_render_node "$2/sys/class/drm" "$2/dev/dri"' sh "$work/function.sh" "$system"; then
        found=yes
    fi
    [ "$found" = "$1" ] || { echo "$2: found $found, not $1." >&2; exit 1; }
}

new_case
pci_device 0000:00:01.0 virtio-pci virtio_gpu
render_node 0000:00:01.0
expect yes 'virtio-gpu on PCI, with the node on the PCI device'

new_case
pci_device 0000:00:01.0 virtio-pci virtio_gpu
render_node 0000:00:01.0/virtio0
expect yes 'virtio-gpu on an older kernel, with the node on the virtio device'

new_case
pci_device 0000:00:01.0 virtio-pci virtio_gpu
render_node 0000:00:01.0 no-file
expect no 'virtio-gpu with no file in /dev/dri'

new_case
pci_device 0000:00:01.0 virtio-pci virtio_gpu
expect no 'virtio-gpu with no render node'

# A card of its own beside a virtio GPU that has no node, and a virtio device that is no GPU.
new_case
pci_device 0000:00:01.0 virtio-pci virtio_gpu
pci_device 0000:00:10.0 amdgpu
render_node 0000:00:10.0
expect no 'an amdgpu node beside virtio-gpu'

new_case
pci_device 0000:00:12.0 virtio-pci virtio_net
render_node 0000:00:12.0
expect no 'a virtio-pci device that is no GPU'
