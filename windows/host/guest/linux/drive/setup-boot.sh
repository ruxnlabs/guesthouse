#!/bin/sh
# Guesthouse: the one boot that sets this system up (or takes the setup back out) as a guest. The
# host puts this on its own small disk (GHSETUP), as guesthouse/setup-boot.sh, with a copy of the
# system's boot loader; the machine boots that disk, whose kernel command line runs this
# (systemd.run=) and powers off after. The system's EFI partition isn't part of that boot: the disk
# has its FAT serial, so the system mounts the disk where it mounts its EFI partition. On the bare
# machine this does nothing and restarts; as a guest it runs drive-setup.sh from the disk.
disk=$(cd "$(dirname "$0")/.." && pwd)
say() {
    printf 'guesthouse: setup: %s\n' "$*"
    [ -w /dev/ttyS0 ] && printf 'guesthouse: setup: %s\n' "$*" > /dev/ttyS0
    return 0
}
if [ "$(systemd-detect-virt --vm 2> /dev/null)" != microsoft ]; then
    say "not running under Hyper-V: nothing set up; restarting"
    systemctl reboot
    exit 0
fi
[ -f "$disk/drive-setup.sh" ] && [ -f "$disk/action" ] || {
    say "$disk isn't the setup's disk (GHSETUP): it has no drive-setup.sh and action"
    exit 1
}
say "the setup's disk is $disk"
exec /bin/sh "$disk/drive-setup.sh"
