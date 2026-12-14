#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
# Usage: systemctl start guesthouse-kosm-dkms.service
# The package upgrade path also uses --offline while dpkg holds its lock.
set -eu
version='@VERSION@'
name=guesthouse-kosm
grep -qsxE 'ID=(kali|"kali")' /etc/os-release || exit 0
[ "$(dpkg --print-architecture)" = arm64 ] || exit 0
grep -qsx PCI_ID=1AF4:10F1 /sys/bus/pci/devices/*/uevent || exit 0
[ -f "/usr/src/$name-$version/dkms.conf" ] || exit 1

export LC_ALL=C DEBIAN_FRONTEND=noninteractive NEEDRESTART_SUSPEND=1
# Only fetch build dependencies for an installed kernel. On a fresh ISO,
# installing the rolling headers metapackage would also upgrade the kernel.
latest=$(for image in /boot/vmlinuz-*+kali-arm64; do
	[ -f "$image" ] || continue
	release=${image#/boot/vmlinuz-}
	[ "$release" = '@ABI@' ] || echo "$release"
done | sort -V | tail -1)
[ -n "$latest" ] || exit 0
if [ -L "/var/lib/dkms/$name/$version/source" ] && modinfo -k "$latest" -n pvg >/dev/null 2>&1; then
	exit 0
fi

if [ "${1:-}" != --offline ] && { ! command -v dkms >/dev/null || [ ! -d "/lib/modules/$latest/build" ]; }; then
	apt-get -o Acquire::Retries=1 -o Acquire::http::Timeout=15 update
	set -- dkms "linux-headers-$latest"
	# Once the metapackage matches, let normal APT upgrades pull headers
	# in the same transaction as the kernel, before the next reboot.
	if apt-cache depends linux-headers-arm64 | awk '$1 == "Depends:" { print $2 }' | grep -qxF "linux-headers-$latest"; then
		set -- "$@" linux-headers-arm64
	fi
	apt-get -o DPkg::Lock::Timeout=180 -o Acquire::http::Timeout=20 \
		--no-install-recommends --no-remove --no-upgrade -y install "$@"
fi
if [ ! -L "/var/lib/dkms/$name/$version/source" ]; then
	dkms add -m "$name" -v "$version"
fi

# Also cover kernels installed before DKMS registration and package upgrades.
for build in /lib/modules/*+kali-arm64/build; do
	[ -d "$build" ] || continue
	release=${build%/build}
	release=${release##*/}
	[ "$release" != '@ABI@' ] || continue
	[ -e "/boot/vmlinuz-$release" ] || continue
	dkms install -m "$name" -v "$version" -k "$release"
done
modinfo -k "$latest" -n pvg
echo "Guesthouse graphics ready for $latest on next boot"
