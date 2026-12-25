#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
#
# At boot, activates the paravirtual host-swap virtio-blk device when present,
# disables zram0 so swapped pages go directly to the host's compressed memory
# pool instead of double-compressing in guest RAM, and sets vm.page-cluster=2
# (4 x 4 KiB = 16 KiB, matching Apple Silicon host pages).
set -eu

dev=/dev/disk/by-id/virtio-guesthouse-swap
swaps=/proc/swaps
mounts=/proc/mounts
zram_sys=/sys/block/zram0

# Returns: 0 = /dev/zram0 is active swap, 1 = confirmed absent, 2 = unknown/unreadable.
zram_swaps_state() {
	[ -r "$swaps" ] || return 2
	rc=0
	grep -q '^/dev/zram0[[:space:]]' "$swaps" 2>/dev/null || rc=$?
	if [ "$rc" -eq 0 ]; then
		return 0
	elif [ "$rc" -eq 1 ]; then
		return 1
	fi
	return 2
}

# Returns 0 if /dev/zram0 is mounted as a filesystem or /proc/mounts cannot be read.
zram_mounted() {
	[ -r "$mounts" ] || return 0
	grep -q '^/dev/zram0[[:space:]]' "$mounts" 2>/dev/null
}

# Confirmed inactive swap and not a mounted filesystem.
zram_confirmed_inactive() {
	if zram_mounted; then
		return 1
	fi
	rc=0
	zram_swaps_state || rc=$?
	[ "$rc" -eq 1 ]
}

zram_unit_failed() {
	systemctl is-failed --quiet systemd-zram-setup@zram0.service 2>/dev/null ||
		systemctl is-failed --quiet dev-zram0.swap 2>/dev/null
}

zram_already_reset() {
	if [ ! -e "$zram_sys" ]; then
		return 0
	fi
	if [ -r "$zram_sys/disksize" ]; then
		size=$(cat "$zram_sys/disksize" 2>/dev/null || true)
		[ "$size" = "0" ] && return 0
	fi
	return 1
}

settle_udev() {
	if command -v udevadm >/dev/null 2>&1; then
		udevadm settle --timeout="$1" 2>/dev/null || true
	fi
}

if [ ! -b "$dev" ] && [ -n "$(find /sys/block -maxdepth 1 -name 'vd*' 2>/dev/null)" ]; then
	settle_udev 5
fi
if [ ! -b "$dev" ]; then
	exit 0
fi

real=$(readlink -f "$dev" 2>/dev/null || printf '%s' "$dev")
if ! grep -q "^${real}[[:space:]]" "$swaps" 2>/dev/null; then
	mkswap -f "$dev"
	swapon --discard=pages --priority=100 "$dev"
fi

# Disable /dev/zram0 swap before touching systemd units so zram-generator
# --reset does not race with swapoff or udev probes and fail with EBUSY.
# Never touch systemd-zram-setup@zram0.service when zram0 backs a filesystem
# or has not been positively identified as swap.
zram_seen=0
if ! zram_mounted && zram_swaps_state; then
	zram_seen=1
	swapoff /dev/zram0 2>/dev/null || true
	i=0
	while [ "$i" -lt 30 ]; do
		zram_swaps_state || break
		if sleep 0.1 2>/dev/null; then
			i=$((i + 1))
		else
			sleep 1
			i=$((i + 10))
		fi
	done
fi
if [ "$zram_seen" -eq 1 ]; then
	settle_udev 2
fi

# Stop and runtime-mask (/run) zram0 swap units for this boot so later
# swap.target pulls (e.g. user@.service on login) do not re-activate zram0.
if command -v systemctl >/dev/null 2>&1; then
	zram_is_swap=0
	if ! zram_mounted; then
		if [ "$zram_seen" -eq 1 ] || systemctl cat dev-zram0.swap >/dev/null 2>&1; then
			zram_is_swap=1
		fi
	fi

	if [ "$zram_is_swap" -eq 1 ]; then
		if zram_confirmed_inactive; then
			systemctl stop dev-zram0.swap 2>/dev/null || true
			if ! systemctl stop systemd-zram-setup@zram0.service 2>/dev/null; then
				if zram_confirmed_inactive; then
					settle_udev 2
					sleep 0.2 2>/dev/null || sleep 1
					if zram_confirmed_inactive; then
						systemctl stop systemd-zram-setup@zram0.service 2>/dev/null || true
					fi
				fi
			fi
			systemctl mask --runtime dev-zram0.swap systemd-zram-setup@zram0.service 2>/dev/null || true
			if zram_unit_failed && zram_confirmed_inactive; then
				settle_udev 2
				sleep 0.2 2>/dev/null || sleep 1
				if zram_confirmed_inactive; then
					reset_ok=0
					if zram_already_reset; then
						reset_ok=1
					elif [ -w "$zram_sys/reset" ] && (printf '1\n' > "$zram_sys/reset") 2>/dev/null; then
						reset_ok=1
					fi
					if [ "$reset_ok" -eq 1 ] && zram_confirmed_inactive; then
						systemctl reset-failed systemd-zram-setup@zram0.service dev-zram0.swap 2>/dev/null || true
					fi
				fi
			fi
		fi
	elif ! zram_mounted; then
		# No zram0 swap unit exists yet; runtime-mask dev-zram0.swap alone
		# without touching systemd-zram-setup@zram0.service.
		systemctl mask --runtime dev-zram0.swap 2>/dev/null || true
	fi
fi

sysctl -w vm.page-cluster=2
