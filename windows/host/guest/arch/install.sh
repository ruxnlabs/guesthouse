#!/bin/sh
# Run in Arch's live system by cloud-init (user-data): installs Arch on the machine's own disk, the
# largest, with an EFI partition and systemd-boot, then Guesthouse's files with install.sh.
# Usage: arch-install.sh FILES_DISK
set -eu
files=$1
target=/mnt
say() { printf 'guesthouse: arch: %s\n' "$*"; }

disk=/dev/$(lsblk -dbno NAME,SIZE,TYPE | awk '$3 == "disk" { print $2, $1 }' | sort -n | tail -n 1 | cut -d' ' -f2)
say "installing on $disk"
case $disk in *[0-9]) part=${disk}p ;; *) part=$disk ;; esac
sgdisk --zap-all "$disk"
sgdisk -n 1:0:+1G -t 1:ef00 -c 1:EFI -n 2:0:0 -t 2:8304 -c 2:root "$disk"
udevadm settle
mkfs.fat -F 32 -n EFI "${part}1"
mkfs.ext4 -F -q -L root "${part}2"
mount "${part}2" "$target"
mount --mkdir "${part}1" "$target/boot"

say "pacstrap"
# Mirrors: the live system's reflector picks them at its start; wait for it so pacstrap gets them.
systemctl is-active --quiet reflector.service && timeout 120 sh -c 'while systemctl is-active --quiet reflector.service; do sleep 2; done' || true
pacman-key --init > /dev/null 2>&1 || true
pacman-key --populate archlinux > /dev/null 2>&1 || true
pacstrap -K "$target" base linux linux-headers sudo openssh base-devel git tar gzip python cloud-guest-utils
genfstab -U "$target" >> "$target/etc/fstab"

say "the system's settings"
arch-chroot "$target" sh -c '
    ln -sf /usr/share/zoneinfo/Etc/UTC /etc/localtime
    echo en_US.UTF-8 UTF-8 > /etc/locale.gen
    locale-gen > /dev/null
    echo LANG=en_US.UTF-8 > /etc/locale.conf
    echo arch > /etc/hostname
    echo "%wheel ALL=(ALL:ALL) ALL" > /etc/sudoers.d/10-wheel
    chmod 0440 /etc/sudoers.d/10-wheel
    systemctl enable sshd.service systemd-networkd.service systemd-resolved.service
    bootctl install
'
# Every wired card by DHCP, as the installers of the other releases leave it.
printf '[Match]\nType=ether\n\n[Network]\nDHCP=yes\n' > "$target/etc/systemd/network/20-wired.network"
ln -sf /run/systemd/resolve/stub-resolv.conf "$target/etc/resolv.conf"
root_uuid=$(blkid -s UUID -o value "${part}2")
printf 'default arch.conf\ntimeout 0\n' > "$target/boot/loader/loader.conf"
printf 'title Arch Linux\nlinux /vmlinuz-linux\ninitrd /initramfs-linux.img\noptions root=UUID=%s rw console=tty0 console=ttyS0,115200\n' \
    "$root_uuid" > "$target/boot/loader/entries/arch.conf"

say "Guesthouse's files"
sh "$files/guesthouse/install.sh" "$files" "$target"
sync
say "done"
