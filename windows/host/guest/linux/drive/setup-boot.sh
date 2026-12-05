#!/bin/sh
# Guesthouse: the one boot that sets this system up (or takes the setup back out) as a guest. The
# host puts this on the EFI partition, as guesthouse/setup-boot.sh, with a one-time boot entry whose
# kernel command line runs it (systemd.run=). First it takes that entry off the partition again, as
# guesthouse/esp-undo lists, so the boot after this one is the system's own whatever happens. On
# the bare machine it then restarts; as a guest it finds the small disk the host attached
# (GHSETUP) and runs drive-setup.sh from it.
esp=$(cd "$(dirname "$0")/.." && pwd)
say() {
    printf 'guesthouse: setup: %s\n' "$*"
    [ -w /dev/ttyS0 ] && printf 'guesthouse: setup: %s\n' "$*" > /dev/ttyS0
    return 0
}
undo=$esp/guesthouse/esp-undo
if [ -f "$undo" ]; then
    while read -r what path; do
        case $path in /* | *..* | '') continue ;; esac # relative to the partition, never above it
        case $what in
        restore) [ -f "$esp/$path.before-guesthouse" ] && mv -f "$esp/$path.before-guesthouse" "$esp/$path" ;;
        remove) rm -f "$esp/$path" ;;
        esac
    done < "$undo"
    rm -f "$undo" "$esp/guesthouse/setup-boot.sh"
    rmdir "$esp/guesthouse" 2> /dev/null
    sync
    say "the one-time boot entry is off $esp"
fi
if [ "$(systemd-detect-virt --vm 2> /dev/null)" != microsoft ]; then
    say "not running under Hyper-V: nothing set up; restarting into the system as it was"
    systemctl reboot
    exit 0
fi
mkdir -p /run/guesthouse-setup
for try in 1 2 3 4 5 6 7 8 9 10; do
    mount LABEL=GHSETUP /run/guesthouse-setup 2> /dev/null && break
    sleep 3
done
mountpoint -q /run/guesthouse-setup || {
    say "the setup's disk (GHSETUP) isn't there (tried $try times)"
    exit 1
}
exec /bin/sh /run/guesthouse-setup/drive-setup.sh
