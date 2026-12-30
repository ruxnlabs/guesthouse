#!/bin/bash
# Sets up what runs the commands of `guesthouse-vm exec` and `cp` in this guest: the service of
# guesthouse-exec-agent, and the rule that starts it at the host's port. The program comes with these scripts
# on the driver image, or on the install's seed. setup-own.sh and first-boot.sh run this at each setup and
# refresh, once the scripts are in place and labelled.
set -euo pipefail
export LC_ALL=C # or the letters of a name's pattern are the language's
here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
. "$here/common.sh"
name=guesthouse-exec-agent
port_name=com.ruxn.guesthouse.agent.v2
unit=$root/etc/systemd/system/$name.service
rule=$root/etc/udev/rules.d/71-$name.rules
# The names the agent takes, and the numbers that people's accounts have.
name_pattern='^[A-Za-z_][A-Za-z0-9_.-]{0,31}$'
first_uid=1000
last_uid=60000
# SIGUSR1 among the signals that a process has something to run at, as /proc has them.
gives_way_bit=0x200

# The accounts of people who can log in here, one a line.
people() {
    awk -F: -v first="$first_uid" -v last="$last_uid" \
        '$3 >= first && $3 <= last && $7 !~ /\/(nologin|false)$/ { print $1 }' "$root/etc/passwd"
}

# Whom a command without --admin runs as. Ubuntu's install wrote that down. In a Linux someone installed it's
# who ran the setup with sudo, or else the one person with an account. With more than one, nobody is guessed.
name_the_user() {
    local user=
    [ ! -e "$account_file" ] || user=$(value_of "$account_file" user)
    [ -z "$user" ] || return 0
    user=${SUDO_USER:-}
    [ -n "$user" ] && [ "$user" != root ] || user=$(people)
    if [[ ! $user =~ $name_pattern ]] || [ "$user" = root ]; then
        echo "Commands from the host only run with --admin so far. For the others, write user=NAME to /etc/nvfwd/account.conf."
        return 0
    fi
    mkdir -p "$(dirname "$account_file")"
    [ ! -e "$account_file" ] || sed -i '/^user=/d' "$account_file"
    echo "user=$user" >> "$account_file"
    echo "Commands from the host run as $user. /etc/nvfwd/account.conf says so."
}

# Takes away a unit and rule from an earlier image when this one carries no executable, and stops
# the running service so an unlinked older binary doesn't stay up.
retire() {
    [ -e "$unit" ] || [ -L "$unit" ] || [ -e "$rule" ] || [ -L "$rule" ] || return 0
    rm -f "$unit" "$rule"
    udevadm control --reload
    if [ -e "$root/dev/virtio-ports/$port_name" ]; then
        udevadm trigger --action=change --subsystem-match=virtio-ports --attr-match="name=$port_name"
    fi
    # Not from one of the agent's own commands, as stopping the service would end it mid-way.
    if ! grep -q "/$name.service" /proc/self/cgroup; then
        systemctl stop --no-block "$name.service" 2>/dev/null || true
    fi
    systemctl daemon-reload
}

# Has a program that runs already, which is the last one, end as soon as nothing runs for the host. The service
# starts the new one then. If there is always something, the next boot does. One from before it knew that signal
# would end at it with all its commands, so that one stays until the next boot as well.
replace_the_running() {
    local pid caught
    pid=$(systemctl show --property=MainPID --value "$name.service") || return 0
    [ "${pid:-0}" != 0 ] && ! cmp -s "/proc/$pid/exe" "$installed/$name" || return 0
    caught=$(awk '$1 == "SigCgt:" { print $2 }' "/proc/$pid/status" 2>/dev/null) && [ -n "$caught" ] || return 0
    if (( 16#$caught & gives_way_bit )); then
        kill -USR1 "$pid" 2>/dev/null || true
    else
        echo "The $name that runs is replaced at the next boot."
    fi
}

if [ ! -x "$installed/$name" ]; then
    retire
    echo "These scripts came without $name, so guesthouse-vm exec and cp don't reach this guest through it."
    exit 0
fi
name_the_user
install -D -m 644 "$here/units/$name.service" "$unit"
install -D -m 644 "$here/files/71-$name.rules" "$rule"
systemctl daemon-reload
udevadm control --reload
# A port that is there already was found before the rule was.
if [ -e "$root/dev/virtio-ports/$port_name" ]; then
    replace_the_running
    udevadm trigger --action=change --subsystem-match=virtio-ports --attr-match="name=$port_name"
fi
