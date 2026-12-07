#!/bin/sh
# Sets a Proxmox VE host up for Windows guests with Guesthouse's GPU, and says what it has and lacks.
# docs/proxmox.md says what each part is for.
#
# Usage: packaging/proxmox/guesthouse-pve.sh check [--report]
#        packaging/proxmox/guesthouse-pve.sh host [--user NAME] [--no-subscription] [--dry-run] [--yes]
#
# Both run as root on the host, as /etc/pve and the users' homes are root's to read.
#
# check only reads: it changes nothing and opens no device, and of other programs it runs only
# guesthouse-check, as its user, and QEMU, to list its devices. It says what the host has and lacks, in the
# order to put it right. --report prints the same without the names of users, the host and VMs, and without
# users' paths, for pasting into an issue. It ends with 1 if something stops a VM from starting with the GPU,
# or stops Guesthouse from making the guest, with 0 if not, and with 2 if it can't tell.
#
# host does what check would say for the host itself, and only what isn't done yet: an ordinary user (NAME,
# guesthouse if not given) in the groups kvm and render, with lingering on; Guesthouse's signed apt
# repository and its package, unless the user has an install of install.sh's already; and Landlock on the
# kernel's line. It shows each change and how to undo it, waits for yes, and writes what it did to
# /var/log/guesthouse-pve.log. --dry-run shows the plan and stops, and --yes doesn't ask. It never reboots:
# a new kernel line counts from the next boot, and it says so. It leaves pve-qemu-kvm and the VMs alone. It
# stops before changing anything on a host in a cluster or with HA, or with Proxmox's enterprise repository
# on and no subscription, as apt can't update then. With --no-subscription it turns that repository off
# instead (Enabled: no), with the same as no-subscription in a file beside it, and keeps the old file. It
# leaves a kernel line it can't change safely to be changed by hand. It ends with 0 when the host has everything or
# got it, with 1 when a change failed or something is left to do by hand, and with 2 when it was a dry run
# or the answer was no.
#
# GUESTHOUSE_PVE_ROOT puts a folder in front of every file it reads or writes and of QEMU, so the tests can
# give it a host of their own. The other programs it runs come from PATH.
set -u
export LC_ALL=C

ROOT=${GUESTHOUSE_PVE_ROOT:-}
# The cards Windows has run on with GPU-PV under Proxmox, as docs/proxmox.md has them. Which cards Guesthouse
# itself knows is guesthouse-check's to say, and this asks it.
PROXMOX_RAN_CARDS='1002:15bf'
# What the host needs left of its RAM beside a guest's, as the hookscript has it.
RESERVE_MIB=2048
# The first virglrenderer that QEMU turns its async fences on for, which native context needs.
VIRGL_NATIVE=1.1.2
# What Guesthouse's installer puts in swtpm's local AppArmor rules, each a line of its own.
SWTPM_RULE='owner /run/user/[0-9]*/guesthouse/** rwk,'
SWTPM_SOCKET_RULE='unix (send, receive) type=stream addr=none,'
# How long guesthouse-check may take. It reads files and asks no one, so it's done in a second.
CHECK_SECONDS=60
# Where Guesthouse's Debian package puts the release, for every user. An install of install.sh's is in a
# user's home and comes first for that user, as the app has it.
PACKAGE_PROGRAM=/usr/libexec/guesthouse
# Guesthouse's apt repository, as docs/install.md has it. The app's update reads the list by this name.
PKG_KEY_URL=https://pkg.ruxn.com/ruxn-pkg.gpg
PKG_KEY_FINGERPRINT=80BE19F31995110352B875E22425E7C41C3ACA45
PKG_KEYRING=/etc/apt/keyrings/ruxn-pkg.gpg
PKG_SOURCES=/etc/apt/sources.list.d/guesthouse.sources
PKG_SOURCES_TEXT='Types: deb
URIs: https://pkg.ruxn.com/guesthouse/apt
Suites: stable
Components: main
Signed-By: /etc/apt/keyrings/ruxn-pkg.gpg'
HOST_LOG=/var/log/guesthouse-pve.log

# The results are kept split by the unit separator, as a tab would let read join empty fields.
sep=$(printf '\037')
tab=$(printf '\t')
results=''
failed=0
report=''

die() {
    printf 'guesthouse-pve: %s\n' "$*" >&2
    exit 2
}

# One result: the state (ok, note, warning or failed), the title, what was found, and the fix.
result() {
    results="$results$1$sep$2$sep$3$sep${4:-}
"
    [ "$1" != failed ] || failed=1
}

ok() { result ok "$@"; }
note() { result note "$@"; }
warning() { result warning "$@"; }
fail() { result failed "$@"; }

file() {
    printf '%s%s' "$ROOT" "$1"
}

# A user's name as it's printed: USER for --report.
shown() {
    if [ -n "$report" ]; then
        printf 'USER'
    else
        printf '%s' "$1"
    fi
}

has() {
    command -v "$1" >/dev/null 2>&1
}

# A package's status and installed version, such as "hi 1.0": what was asked for (h for one on hold) and i.
package_status() {
    dpkg-query -W -f='${db:Status-Abbrev}${Version}\n' "$1" 2>/dev/null | sed -n 's/^\([a-z]\)i *\(.*\)/\1i \2/p' | head -n 1
}

installed() {
    package_status "$1" | sed 's/^[a-z]i //'
}

# Whether version $1 is lower than $2, as Debian sorts them.
older() {
    dpkg --compare-versions "$1" lt "$2"
}

# Proxmox's version of a build of ours: what comes before +virgl or +gpupv.
base_version() {
    printf '%s\n' "$1" | sed -e 's/+virgl.*//' -e 's/+gpupv.*//'
}

# A VM's config without its snapshots, which follow in sections of their own.
vm_config() {
    sed '/^\[/,$d' "$1"
}

vm_line() {
    printf '%s\n' "$2" | sed -n "s/^$1: //p" | head -n 1
}

# --- The host ---

check_proxmox() {
    has pveversion || die "there's no pveversion, so this isn't a Proxmox VE host."
    # pmxcfs makes /etc/pve. Without it running, the folder is empty and every VM would seem to be missing.
    [ -e "$(file /etc/pve/.version)" ] || die "/etc/pve is empty, so pve-cluster isn't running. Start it first."
    pve=$(pveversion 2>/dev/null | sed -n 's|^pve-manager/\([^/ ]*\).*|\1|p')
    debian=$(cat "$(file /etc/debian_version)" 2>/dev/null)
    kernel=$(cat "$(file /proc/sys/kernel/osrelease)" 2>/dev/null)
    case $pve in
        9.*) ok "Proxmox VE" "pve-manager $pve, Debian ${debian:-?}, kernel ${kernel:-?}." ;;
        '') warning "Proxmox VE" "pveversion said no version." "Only Proxmox VE 9 has run." ;;
        *) warning "Proxmox VE" "pve-manager $pve, Debian ${debian:-?}, kernel ${kernel:-?}." \
            "Only Proxmox VE 9 on Debian 13 has run." ;;
    esac
}

check_cluster() {
    if [ -e "$(file /etc/pve/corosync.conf)" ]; then
        warning "Cluster" "This host is in a cluster." \
            "A cluster hasn't been tried. Each node needs its own package, and a VM with the GPU can't migrate."
    else
        ok "Cluster" "This host is on its own."
    fi
    ha=$(file /etc/pve/ha/resources.cfg)
    if [ -s "$ha" ] && grep -q '^vm:' "$ha"; then
        warning "High availability" "HA manages VMs here." "HA hasn't been tried with a VM that has the GPU."
    fi
}

# The enabled sources that name Proxmox's enterprise repository, one file on each line. A .sources file
# holds stanzas split by blank lines, and Enabled: no turns one off.
enterprise_sources() {
    for list in "$(file /etc/apt/sources.list)" "$(file /etc/apt/sources.list.d)"/*.list; do
        [ -f "$list" ] || continue
        grep -Eq '^[[:space:]]*deb[[:space:]].*enterprise\.proxmox\.com' "$list" && printf '%s\n' "${list#"$ROOT"}"
    done
    for sources in "$(file /etc/apt/sources.list.d)"/*.sources; do
        [ -f "$sources" ] || continue
        awk -v name="${sources#"$ROOT"}" '
            function stanza() {
                if (uris ~ /enterprise\.proxmox\.com/ && tolower(enabled) != "no")
                    found = 1
                uris = ""
                enabled = ""
            }
            /^[[:space:]]*$/ { stanza(); next }
            /^#/ { next }
            tolower($1) == "uris:" { uris = $0 }
            tolower($1) == "enabled:" { enabled = $2 }
            END { stanza(); if (found) print name }
        ' "$sources"
    done
}

# Whether the host has an active subscription, with which the enterprise repositories work.
subscribed() {
    pvesubscription get 2>/dev/null | grep -qix 'status: *active'
}

# A fresh Proxmox VE has its enterprise repositories on. Without a subscription apt update fails at them,
# and nothing can be installed until they're off.
check_sources() {
    enterprise=$(enterprise_sources | tr '\n' ' ' | sed 's/ $//')
    if [ -z "$enterprise" ]; then
        ok "Package sources" "No enterprise repository is on."
    elif subscribed; then
        ok "Package sources" "Proxmox's enterprise repository is on, in $enterprise, with a subscription."
    else
        warning "Package sources" "Proxmox's enterprise repository is on, in $enterprise." \
            "Without a subscription apt update fails at it. host --no-subscription turns it off (Enabled: no) and adds the no-subscription one, as Proxmox's docs on package repositories say."
    fi
}

check_kvm() {
    if [ -e "$(file /dev/kvm)" ]; then
        ok "Virtualization" "/dev/kvm is there."
    else
        fail "Virtualization" "There's no /dev/kvm." "Turn virtualization on in the firmware's settings."
    fi
}

# The words in modprobe's files and the kernel's line that keep a driver off a card, or give a card to
# vfio-pci for passthrough, each with where it is.
passthrough_words() {
    cmdline=$(cat "$(file /proc/cmdline)" 2>/dev/null)
    for word in $cmdline; do
        case $word in
            vfio-pci.ids=* | vfio_pci.ids=* | modprobe.blacklist=* | module_blacklist=*) printf 'kernel line: %s\n' "$word" ;;
        esac
    done
    for conf in "$(file /etc/modprobe.d)"/*.conf; do
        [ -f "$conf" ] || continue
        sed -n -e 's/^[[:space:]]*\(blacklist[[:space:]].*\)/\1/p' \
            -e 's/^[[:space:]]*\(install[[:space:]].*\)/\1/p' \
            -e 's/^[[:space:]]*\(options[[:space:]]\{1,\}vfio[-_]pci[[:space:]].*\)/\1/p' \
            -e 's/^[[:space:]]*\(softdep[[:space:]].*vfio.*\)/\1/p' "$conf" |
            while IFS= read -r line; do
                printf '%s: %s\n' "${conf#"$ROOT"}" "$line"
            done
    done
}

# Of those, what touches this card: its ID, or its own maker's driver. Another maker's driver, such as
# nouveau beside nvidia, is no matter.
blocks_for() {
    printf '%s\n' "$words" | grep -Ei -e "$1" \
        -e "(blacklist|install)[[:space:]]+($2)([[:space:]]|$)" \
        -e "softdep[[:space:]]+($2)[[:space:]].*vfio" \
        -e "blacklist=(.*,)?($2)(,|$)" | tr '\n' ';' | sed 's/;$//; s/;/; /g'
}

check_cards() {
    usable=0
    unusable=''
    words=$(passthrough_words)
    for dev in "$(file /sys/bus/pci/devices)"/*; do
        [ -r "$dev/class" ] || continue
        case $(cat "$dev/class") in
            0x03*) ;;
            *) continue ;;
        esac
        address=${dev##*/}
        vendor=$(sed 's/^0x//' "$dev/vendor")
        device=$(sed 's/^0x//' "$dev/device")
        id=$vendor:$device
        driver=''
        [ -L "$dev/driver" ] && driver=$(basename "$(readlink "$dev/driver")")
        render=''
        for node in "$dev"/drm/renderD*; do
            [ -e "$node" ] && render=${node##*/}
        done
        case $vendor in
            1002) maker=AMD want=amdgpu drivers=amdgpu ;;
            10de) maker=NVIDIA want=nvidia drivers='nvidia|nvidia_drm|nvidia-drm' ;;
            8086) maker=Intel want='i915 or xe' drivers='i915|xe' ;;
            *) continue ;;
        esac
        title="$maker card $id at $address"
        found="driver ${driver:-none}${render:+, $render}."
        blocks=$(blocks_for "$id" "$drivers")
        # A card that can't be the GPU is held back until it's known whether another one can, as a second card
        # may be meant for passthrough.
        case $driver in
            vfio-pci)
                unusable="$unusable$title$sep$found It's given to vfio-pci, for passthrough.${blocks:+ Found: $blocks.}$sep"
                unusable="${unusable}GPU-PV needs the host's own driver ($want) on the card. Take the card's ID out of vfio-pci's options and anything else found, run update-initramfs -u -k all, and reboot.
"
                continue ;;
            amdgpu | nvidia | i915 | xe) ;;
            '')
                unusable="$unusable$title$sep$found No driver has it.${blocks:+ Found: $blocks.}$sep"
                unusable="${unusable}GPU-PV needs the host's own driver ($want) on the card. Is it kept off, or not installed?
"
                continue ;;
            *)
                unusable="$unusable$title$sep$found${sep}GPU-PV needs $want on the card, not $driver.
"
                continue ;;
        esac
        # The daemon opens an AMD or Intel card by its render node. NVIDIA's daemon talks to nvidia's own device.
        if [ -z "$render" ] && [ "$vendor" != 10de ]; then
            unusable="$unusable$title$sep$found It has no render node.${sep}The daemon opens the card's /dev/dri/renderD node.
"
            continue
        fi
        usable=$((usable + 1))
        case " $PROXMOX_RAN_CARDS " in
            *" $id "*) ok "$title" "$found It has run under Proxmox." ;;
            *) note "$title" "$found It hasn't run under Proxmox yet." \
                "Whether Guesthouse knows it is guesthouse-check's line below. A check --report in an issue helps." ;;
        esac
        [ -z "$blocks" ] || warning "$title" "These would keep $want off it at the next boot: $blocks." \
            "Take them out, then update-initramfs -u -k all."
    done
    while IFS="$sep" read -r title found fix; do
        [ -n "$title" ] || continue
        if [ "$usable" -gt 0 ]; then
            note "$title" "$found It can't be the GPU for GPU-PV. That's no matter if it's meant for something else."
        else
            fail "$title" "$found" "$fix"
        fi
    done <<EOF
$unusable
EOF
    [ "$usable" -gt 0 ] || fail "GPU" "There's no AMD, NVIDIA or Intel card with its own driver."
}

# How the kernel's line is changed. proxmox-boot-tool keeps the boot partitions of a ZFS root in step, with
# systemd-boot on UEFI, which reads /etc/kernel/cmdline, or with GRUB, which reads /etc/default/grub.
# boot_kind says which: systemd-boot, pbt-grub (GRUB through proxmox-boot-tool) or grub.
boot_kind() {
    uuids=$(file /etc/kernel/proxmox-boot-uuids)
    if [ -s "$uuids" ] && [ -d "$(file /sys/firmware/efi)" ] && [ -f "$(file /etc/kernel/cmdline)" ] &&
        ! grep -qw grub "$uuids"; then
        printf 'systemd-boot'
    elif [ -s "$uuids" ]; then
        printf 'pbt-grub'
    else
        printf 'grub'
    fi
}

boot_loader() {
    case $(boot_kind) in
        systemd-boot) printf 'Add %s to /etc/kernel/cmdline, run proxmox-boot-tool refresh' "$1" ;;
        pbt-grub) printf 'Add %s to GRUB_CMDLINE_LINUX_DEFAULT in /etc/default/grub, run proxmox-boot-tool refresh' "$1" ;;
        *) printf 'Add %s to GRUB_CMDLINE_LINUX_DEFAULT in /etc/default/grub, run update-grub' "$1" ;;
    esac
}

# The list for lsm=: the modules running now, with Landlock first. capability is always on and isn't named.
# It's the running list and not the kernel's CONFIG_LSM, which on Proxmox's kernel 7.0 still names integrity,
# a module it no longer has: it runs ima and evm instead.
lsm_line() {
    printf 'lsm=landlock'
    printf '%s\n' "$1" | tr ',' '\n' | grep -vx -e capability -e landlock -e '' | while IFS= read -r name; do
        printf ',%s' "$name"
    done
}

check_landlock() {
    lsm=$(cat "$(file /sys/kernel/security/lsm)" 2>/dev/null)
    case ,$lsm, in
        *,landlock,*)
            ok "Landlock" "The kernel runs it."
            return ;;
    esac
    where=$(boot_loader "$(lsm_line "$lsm")")
    current=$(sed -n 's/.*\(lsm=[^ ]*\).*/\1/p' "$(file /proc/cmdline)" 2>/dev/null)
    [ -z "$current" ] || where="$where, in place of $current"
    fail "Landlock" "It's off: the kernel runs ${lsm:-no modules it names}." \
        "Guesthouse makes the guest in its jail, which needs it. $where, and reboot the host."
}

mib_of() {
    sed -n "s/^$1: *\([0-9]*\) kB$/\1/p" "$(file /proc/meminfo)" 2>/dev/null | awk '{ print int($1 / 1024) }'
}

check_memory() {
    total=$(mib_of MemTotal)
    available=$(mib_of MemAvailable)
    shm=$(df -Pk "$(file /dev/shm)" 2>/dev/null | awk 'NR == 2 { print int($2 / 1024) }')
    huge=$(sed -n 's/^HugePages_Total: *\([0-9]*\)$/\1/p' "$(file /proc/meminfo)" 2>/dev/null)
    size=$(sed -n 's/^Hugepagesize: *\([0-9]*\) kB$/\1/p' "$(file /proc/meminfo)" 2>/dev/null)
    ok "Memory" "${total:-?} MiB, ${available:-?} available now. /dev/shm holds ${shm:-?} MiB."
    if [ "${huge:-0}" -gt 0 ]; then
        warning "Huge pages" "$huge pages of ${size:-?} kB are set aside." \
            "A GPU-PV guest's RAM is a file in /dev/shm and can't use them, so they're lost to it."
    fi
}

# --- QEMU ---

# apt's version table for pve-qemu-kvm, one "version priority" on each line, the newest first. apt is told
# to keep its cache in memory, so a stale cache isn't written anew.
qemu_versions() {
    apt-cache -o Dir::Cache::pkgcache= -o Dir::Cache::srcpkgcache= policy pve-qemu-kvm 2>/dev/null |
        awk '/Version table:/ { t = 1; next }
            t { sub(/^ *(\*\*\* )?/, ""); if (NF == 2 && $2 ~ /^-?[0-9]+$/) print $1, $2 }'
}

check_qemu() {
    status=$(package_status pve-qemu-kvm)
    version=${status#?? }
    if [ -z "$status" ]; then
        fail "pve-qemu-kvm" "It isn't installed." "Proxmox VE needs it. apt install pve-qemu-kvm, then a build with the GPU."
        return
    fi
    case $version in
        *+gpupv*) ;;
        *)
            fail "pve-qemu-kvm" "$version, Proxmox's own, which has no GPU-PV devices." \
                "Build one with packaging/proxmox/build-pve-qemu-kvm.sh $version, install it and hold it, as docs/proxmox.md says."
            return ;;
    esac
    # Proxmox starts every VM with this one, whatever is first in root's PATH.
    devices=$("$(file /usr/bin/qemu-system-x86_64)" -device help 2>/dev/null)
    missing=''
    for name in vmbus-bridge gpupv-global gpupv-vgpu gpupv-render hv-timesync; do
        printf '%s\n' "$devices" | grep -q "name \"$name\"" || missing="$missing $name"
    done
    if [ -n "$missing" ]; then
        fail "pve-qemu-kvm" "$version, but its QEMU lacks:$missing." "Build it again with packaging/proxmox/build-pve-qemu-kvm.sh."
        return
    fi
    ok "pve-qemu-kvm" "$version, with the GPU-PV devices."
    versions=$(qemu_versions)
    newest=$(printf '%s\n' "$versions" | grep -v -e '+gpupv' -e '+virgl' | head -n 1)
    ours=$(printf '%s\n' "$versions" | awk -v v="$version" '$1 == v { print $2; exit }')
    # A hold keeps it, and so does a pin that puts it above Proxmox's: apt takes the higher priority first.
    if [ "${status%% *}" = hi ]; then
        ok "pve-qemu-kvm, kept" "A hold keeps it."
    elif [ -n "$newest" ] && [ "${ours:-0}" -gt "${newest#* }" ]; then
        ok "pve-qemu-kvm, kept" "A pin keeps it, at priority $ours."
    else
        warning "pve-qemu-kvm, kept" "No hold or pin keeps it." \
            "The next update of Proxmox's QEMU puts its package back, and VMs with the GPU stop starting. apt-mark hold pve-qemu-kvm."
    fi
    base=$(base_version "$version")
    newest=${newest%% *}
    if [ -n "$newest" ] && older "$base" "$newest"; then
        warning "pve-qemu-kvm, Proxmox's newest" "Proxmox has $newest, and this build is of $base." \
            "Its fixes don't come until it's built: packaging/proxmox/build-pve-qemu-kvm.sh newest, then install and hold it."
    elif [ -n "$newest" ]; then
        ok "pve-qemu-kvm, Proxmox's newest" "$newest, the same as this build's."
    fi
}

# --- Guesthouse ---

# The users with a Guesthouse, one "name uid home program" on each line: those with an install of
# install.sh's in their home, and, when Guesthouse's package is installed, those in the group kvm, as
# host sets them up. A user's own install comes first for them.
guesthouse_users() {
    awk -F: '$3 >= 1000 && $3 < 65534 { print $1, $3, $6 }' "$(file /etc/passwd)" 2>/dev/null | while read -r name uid home; do
        if [ -x "$(file "$home/.local/lib/guesthouse/current/guesthouse-vm")" ]; then
            printf '%s %s %s %s\n' "$name" "$uid" "$home" "$home/.local/lib/guesthouse/current"
        elif [ -x "$(file "$PACKAGE_PROGRAM/guesthouse-vm")" ] && in_group "$name" kvm; then
            printf '%s %s %s %s\n' "$name" "$uid" "$home" "$PACKAGE_PROGRAM"
        fi
    done
}

in_group() {
    awk -F: -v g="$2" -v u="$1" '$1 == g { n = split($4, m, ","); for (i = 1; i <= n; i++) if (m[i] == u) found = 1 }
        END { exit !found }' "$(file /etc/group)"
}

check_guesthouse() {
    users=$(guesthouse_users)
    if [ -z "$users" ]; then
        if [ -x "$(file "$PACKAGE_PROGRAM/guesthouse-vm")" ]; then
            fail "Guesthouse" "Its package is installed, and no ordinary user is in the group kvm to use it." \
                "packaging/proxmox/guesthouse-pve.sh host --user NAME sets one up."
        else
            fail "Guesthouse" "No user here has it installed." \
                "packaging/proxmox/guesthouse-pve.sh host sets up a user and installs it. By hand: an ordinary user, with lingering on and in the groups kvm and render, as docs/headless.md says."
        fi
        return
    fi
    while read -r name uid home program; do
        one_user "$name" "$uid" "$home" "$program"
    done <<EOF
$users
EOF
}

# What a user's Guesthouse has, and what its own guesthouse-check says, run as the user.
one_user() {
    name=$1 uid=$2 home=$3 program=$4
    who=$(shown "$name")
    release=$(sed -n 's/^version=//p' "$(file "$program/RELEASE")" 2>/dev/null)
    ok "Guesthouse, $who" "${release:-an unnamed version}, in $program."
    missing=''
    in_group "$name" kvm || missing="$missing kvm"
    in_group "$name" render || missing="$missing render"
    [ -z "$missing" ] || fail "Guesthouse, $who's groups" "$who isn't in:$missing." "usermod -aG kvm,render $who, then log in again."
    [ -e "$(file "/var/lib/systemd/linger/$name")" ] ||
        fail "Guesthouse, $who's lingering" "It's off." "loginctl enable-linger $who, so the daemon has /run/user/$uid without a login."
    if [ ! -d "$(file "$program/guest")" ]; then
        fail "Guesthouse, $who's GPU files" "$program/guest isn't there." \
            "The installer leaves them out when guesthouse-check couldn't open /dev/kvm, as happens before the group kvm counts. Log in again and run install.sh once more."
    fi
    # Its lines are check, the state, the title, what was found and the fix, split by tabs, as check.rs says.
    # They come from a program in the user's home, so nothing but plain text of them reaches root's terminal.
    printed=$(setsid -w runuser -u "$name" -- env -i HOME="$home" USER="$name" LOGNAME="$name" PATH=/usr/local/bin:/usr/bin:/bin \
        XDG_RUNTIME_DIR="/run/user/$uid" timeout "$CHECK_SECONDS" "$(file "$program/guesthouse-check")" </dev/null 2>/dev/null) || {
        warning "guesthouse-check, $who" "It didn't run." "Run it as $who to see why."
        return
    }
    lines=$(printf '%s\n' "$printed" | tr -d '\000-\010\013-\037\177' | tr "$tab" "$sep")
    while IFS="$sep" read -r kind state title text fix; do
        case $kind:$state in
            check:ok) ok "guesthouse-check: $title" "$text" ;;
            check:warning) warning "guesthouse-check: $title" "$text" "$fix" ;;
            check:failed) fail "guesthouse-check: $title" "$text" "$fix" ;;
            gpu:no) fail "guesthouse-check: GPU" "It says this PC can't run GPU machines." "Its lines above say why." ;;
        esac
    done <<EOF
$lines
EOF
}

# Guesthouse makes the guest with these, and its installer brings none of them.
check_packages() {
    missing=''
    for package in swtpm 7zip genisoimage; do
        [ -n "$(installed "$package")" ] || missing="$missing $package"
    done
    if [ -n "$missing" ]; then
        fail "Packages for making a Windows guest" "Not installed:$missing." \
            "apt install$missing. Never qemu-utils, which removes Proxmox VE."
    else
        ok "Packages for making a Windows guest" "swtpm, 7zip and genisoimage."
    fi
}

# Guesthouse's installer adds two lines to swtpm's AppArmor profile when AppArmor runs and the profile is
# there, and only if swtpm was installed when it ran.
check_swtpm_rule() {
    [ -n "$(installed swtpm)" ] || return 0
    grep -qw apparmor "$(file /sys/kernel/security/lsm)" 2>/dev/null || return 0
    [ -f "$(file /etc/apparmor.d/usr.bin.swtpm)" ] || return 0
    rules=$(file /etc/apparmor.d/local/usr.bin.swtpm)
    if grep -qxF "$SWTPM_RULE" "$rules" 2>/dev/null && grep -qxF "$SWTPM_SOCKET_RULE" "$rules" 2>/dev/null; then
        ok "swtpm's AppArmor rules" "Both of Guesthouse's lines are there."
    else
        fail "swtpm's AppArmor rules" "/etc/apparmor.d/local/usr.bin.swtpm lacks Guesthouse's lines." \
            "Guesthouse's installer adds them only when swtpm is there before it runs. Run install.sh again, or reinstall Guesthouse's package."
    fi
}

# --- The VMs ---

check_vms() {
    seen_slots=''
    any=''
    for conf in "$(file /etc/pve/qemu-server)"/*.conf; do
        [ -f "$conf" ] || continue
        vmid=${conf##*/}
        vmid=${vmid%.conf}
        config=$(vm_config "$conf")
        args=$(vm_line args "$config")
        case $args in
            *gpupv-render*) any=1 && check_windows_vm ;;
        esac
        case $args in
            *amd-mode*) any=1 && check_linux_vm ;;
        esac
    done
    for file in "$(file /etc/guesthouse/proxmox)"/*.conf; do
        [ -f "$file" ] || continue
        id=${file##*/}
        id=${id%.conf}
        [ -f "$(file "/etc/pve/qemu-server/$id.conf")" ] ||
            warning "/etc/guesthouse/proxmox/$id.conf" "There's no VM $id." \
                "setup-vm.sh counts its slot as taken until the file goes."
    done
    [ -n "$any" ] || note "VMs" "None has the GPU's words yet." "packaging/proxmox/setup-vm.sh sets one up."
}

# A failed result for the VM being checked, which then isn't ok.
problem() {
    fail "$title" "$1" "$2"
    problems=1
}

check_windows_vm() {
    title="VM $vmid"
    # Proxmox's default when there's no line.
    memory=$(vm_line memory "$config")
    memory=${memory:-512}
    balloon=$(vm_line balloon "$config")
    hook=$(vm_line hookscript "$config")
    bios=$(vm_line bios "$config")
    machine=$(vm_line machine "$config")
    ram_size=$(printf '%s\n' "$args" | sed -n 's/.*memory-backend-file,id=ram0,size=\([0-9]*\)G,.*/\1/p')
    ram_vm=$(printf '%s\n' "$args" | sed -n 's|.*id=ram0,[^ ]*mem-path=/dev/shm/gpupv-ram\.\([0-9]*\),.*|\1|p')
    window_vm=$(printf '%s\n' "$args" | sed -n 's|.*id=gpio,[^ ]*mem-path=/dev/shm/gpupv-window\.\([0-9]*\),.*|\1|p')
    # The run folder is the uid's, and its slot names it: run for slot 0, run-N for the others.
    run=$(printf '%s\n' "$args" | sed -n 's|.*path=\(/run/user/[0-9]*/guesthouse/run[-0-9]*\)/vgpu\.sock,.*|\1|p')
    run_uid=$(printf '%s\n' "$run" | sed -n 's|^/run/user/\([0-9]*\)/.*|\1|p')
    case $run in
        */run) slot=0 ;;
        */run-[1-3]) slot=${run##*-} ;;
        *) slot='' ;;
    esac
    problems=0
    [ "$bios" = ovmf ] || problem "bios: ${bios:-seabios}." "Windows with GPU-PV needs bios: ovmf."
    case ,$machine, in
        ,q35* | ,pc-q35* | *,type=q35* | *,type=pc-q35*) ;;
        *) problem "machine: ${machine:-i440fx}." "It needs a q35 machine type." ;;
    esac
    [ "${balloon:-1}" = 0 ] || problem "balloon: ${balloon:-on}." "qm set $vmid --balloon 0, as the RAM file is taken whole at the start."
    if [ -z "$ram_size" ] || [ -z "$ram_vm" ] || [ -z "$window_vm" ] || [ -z "$slot" ]; then
        problem "args: lacks the RAM backend, the window's file or the sockets it needs." "packaging/proxmox/setup-vm.sh $vmid MACHINE writes them."
    else
        for other in "$ram_vm" "$window_vm"; do
            [ "$other" = "$vmid" ] && continue
            problem "args: names the memory files of VM $other." \
                "It came from VM $other, as a restore or a clone does. packaging/proxmox/setup-vm.sh $vmid MACHINE puts it right."
            break
        done
        [ "$((ram_size * 1024))" = "$memory" ] ||
            problem "memory: $memory, and args: gives the RAM file ${ram_size}G." "They have to agree. setup-vm.sh sets both."
    fi
    case $hook in
        '') problem "It has no hookscript, so nothing starts its daemon." "packaging/proxmox/setup-vm.sh sets one." ;;
        */guesthouse.sh) check_hook_conf ;;
        *)
            [ -z "$report" ] || hook='another hookscript'
            note "$title" "Its hookscript is $hook, not Guesthouse's, so what it reads isn't checked." ;;
    esac
    if [ -n "$slot" ]; then
        case " $seen_slots " in
            *" $run_uid:$slot:"*)
                other=$(printf '%s\n' "$seen_slots" | tr ' ' '\n' | sed -n "s/^$run_uid:$slot://p" | head -n 1)
                warning "$title" "It has slot $slot of the same user as VM $other." "Only one of them can run at a time." ;;
        esac
        seen_slots="$seen_slots $run_uid:$slot:$vmid"
    fi
    [ "$problems" = 1 ] || ok "$title" "Windows with the GPU, $ram_size GiB, slot $slot."
    # Guesthouse sets Windows' firewall up for its own NAT, where the host is 10.0.2.2. On a bridge that
    # address isn't there, so what Guesthouse let in, Remote Desktop among it, stays shut from the LAN.
    if printf '%s\n' "$config" | grep -Eq '^net[0-9]+: .*bridge='; then
        note "$title" "It's on a bridge. If its Windows was made with Guesthouse, Windows' firewall lets Remote Desktop (3389) in only from 10.0.2.2, the host on Guesthouse's own network, so it's shut from the LAN until a rule in Windows lets it in. Proxmox's console stays black after the boot. Windows+P, Duplicate, put the desktop there for one tester."
    fi
}

# What setup-vm.sh wrote for the VM, which Guesthouse's hookscript reads. The hookscript refuses to start
# the VM unless args: has these words, as check_config there has them.
check_hook_conf() {
    hook_conf=$(file "/etc/guesthouse/proxmox/$vmid.conf")
    if [ ! -r "$hook_conf" ]; then
        problem "/etc/guesthouse/proxmox/$vmid.conf isn't there, so the hookscript won't start it." \
            "packaging/proxmox/setup-vm.sh $vmid MACHINE writes it."
        return
    fi
    conf_slot=$(sed -n 's/^slot=//p' "$hook_conf")
    conf_ram=$(sed -n 's/^ram=//p' "$hook_conf")
    conf_user=$(sed -n 's/^user=//p' "$hook_conf")
    conf_uid=$(guesthouse_users | awk -v u="$conf_user" '$1 == u { print $2 }')
    if [ -z "$conf_uid" ]; then
        problem "Its file names $(shown "$conf_user"), who has no Guesthouse." "Run setup-vm.sh again with --user."
        return
    fi
    case $conf_slot in
        0) conf_run=/run/user/$conf_uid/guesthouse/run ;;
        *) conf_run=/run/user/$conf_uid/guesthouse/run-$conf_slot ;;
    esac
    case $conf_ram in
        [1-9]*G) gib=${conf_ram%G} ;;
        *) gib=x ;;
    esac
    case $gib in
        *[!0-9]*)
            problem "Its file has ram=$conf_ram, and the hookscript takes a number of GiB, like 8G." "Run setup-vm.sh again."
            return ;;
    esac
    [ "$memory" = "$((gib * 1024))" ] || problem "memory: $memory, and its file has ram=$conf_ram." "Run setup-vm.sh again."
    for word in "id=ram0,size=$conf_ram,mem-path=/dev/shm/gpupv-ram.$vmid,share=on" \
        "id=gpio,size=64G,mem-path=/dev/shm/gpupv-window.$vmid,share=on" \
        "path=$conf_run/global.sock," "path=$conf_run/vgpu.sock,"; do
        case " $args " in
            *"$word"*) ;;
            *)
                problem "args: doesn't agree with its file, which has slot $conf_slot and ram=$conf_ram for $(shown "$conf_user")." \
                    "The hookscript won't start it. Run setup-vm.sh again."
                return ;;
        esac
    done
}

check_linux_vm() {
    title="VM $vmid"
    vga=$(vm_line vga "$config")
    virgl=$(installed libvirglrenderer1)
    case $vga in
        virtio-gl*) ;;
        *) fail "$title" "It asks for AMD's native context, with vga: ${vga:-std}." "It needs vga: virtio-gl." && return ;;
    esac
    case $(installed pve-qemu-kvm) in
        *+virgl*) qemu_virgl=1 ;;
        *) qemu_virgl='' ;;
    esac
    if [ -z "$virgl" ] || older "$virgl" "$VIRGL_NATIVE" || [ -z "$qemu_virgl" ]; then
        fail "$title" "A Linux guest on AMD's native context, with virglrenderer ${virgl:-none} and pve-qemu-kvm $(installed pve-qemu-kvm)." \
            "It needs virglrenderer $VIRGL_NATIVE or newer with AMD's part, and a pve-qemu-kvm built against it. No package of Guesthouse's has that yet."
        return
    fi
    # The AMD part is a build option, and only a library built with it has its commands, named amdgpu_ccmd.
    if ! grep -qs amdgpu_ccmd "$(file /usr/lib/x86_64-linux-gnu/libvirglrenderer.so.1)"; then
        fail "$title" "A Linux guest on AMD's native context, with virglrenderer $virgl, built without AMD's part." \
            "It needs virglrenderer built with -Ddrm-renderers=amdgpu-experimental."
        return
    fi
    ok "$title" "A Linux guest on AMD's native context, with virglrenderer $virgl and AMD's part."
}

# --- Printing ---

# What --report leaves out beyond what's printed as USER: the homes and names of all ordinary users and the
# host's name, wherever they come up, such as in guesthouse-check's lines. Each is taken as it is, not as a
# pattern, and only where it stands alone, so a host called pve doesn't change pve-manager. A user called
# guesthouse keeps Guesthouse's own folders and programs.
private() {
    if [ -z "$report" ]; then
        cat
        return
    fi
    host=$(cat "$(file /etc/hostname)" 2>/dev/null)
    users=$(awk -F: '$3 >= 1000 && $3 < 65534 { printf "%s %s|", $1, $6 }' "$(file /etc/passwd)" 2>/dev/null)
    awk -v host="$host" -v users="$users" '
        function alone(s, word, to,    out, i, before, after) {
            out = ""
            while ((i = index(s, word)) > 0) {
                before = i > 1 ? substr(s, i - 1, 1) : " "
                after = substr(s, i + length(word), 1)
                if (before !~ /[A-Za-z0-9_.-]/ && after !~ /[A-Za-z0-9_-]/ && !(word == "guesthouse" && before == "/"))
                    out = out substr(s, 1, i - 1) to
                else
                    out = out substr(s, 1, i - 1 + length(word))
                s = substr(s, i + length(word))
            }
            return out s
        }
        function literal(s, word, to,    out, i) {
            out = ""
            while ((i = index(s, word)) > 0) {
                out = out substr(s, 1, i - 1) to
                s = substr(s, i + length(word))
            }
            return out s
        }
        BEGIN {
            count = split(users, line, "|")
            for (i = 1; i <= count; i++)
                if (split(line[i], f, " ") == 2) { n++; name[n] = f[1]; home[n] = f[2] }
        }
        {
            for (i = 1; i <= n; i++)
                if (home[i] != "" && home[i] != "/")
                    $0 = literal($0, home[i], "~")
            for (i = 1; i <= n; i++)
                $0 = alone($0, name[i], "USER")
            if (host != "")
                $0 = alone($0, host, "HOST")
            gsub(/\/run\/user\/[0-9]+/, "/run/user/UID")
            print
        }'
}

print_results() {
    [ -z "$report" ] || printf '```text\n'
    printf '%s' "$results" | while IFS="$sep" read -r state title found fix; do
        printf '%-8s %s: %s\n' "$state" "$title" "$found"
    done
    todo=$(printf '%s' "$results" | awk -F "$sep" -v OFS="$sep" '($1 == "failed" || $1 == "warning") && $4 != "" { print }')
    if [ -n "$todo" ]; then
        printf '\nTo put right, in this order:\n'
        n=0
        printf '%s\n' "$todo" | while IFS="$sep" read -r state title found fix; do
            n=$((n + 1))
            printf '%2d. %s (%s): %s\n' "$n" "$title" "$state" "$fix"
        done
    fi
    if [ "$failed" = 0 ]; then
        printf '\nNothing here stops a VM with the GPU, or Guesthouse making its guest.\n'
    fi
    [ -z "$report" ] || printf '```\n'
}

check() {
    while [ $# -gt 0 ]; do
        case $1 in
            --report) report=1 && shift ;;
            *) die "check has no option $1." ;;
        esac
    done
    [ -n "$ROOT" ] || [ "$(id -u)" = 0 ] || die "this runs as root, as /etc/pve and the users' homes are root's to read."
    check_proxmox
    check_cluster
    check_sources
    check_kvm
    check_cards
    check_landlock
    check_memory
    check_qemu
    check_packages
    check_swtpm_rule
    check_guesthouse
    check_vms
    print_results | private
    return "$failed"
}

# --- Setting the host up ---

# The plan: one step on each line, its name, what it does and how to undo it, split by the unit separator.
plan=''
notes=''
by_hand=''
reboot=''

say() {
    printf '%s\n' "$*"
}

step() {
    plan="$plan$1$sep$2$sep$3
"
}

host_note() {
    notes="$notes$*
"
}

# What host leaves to be done by hand, as it can't do it safely.
host_by_hand() {
    by_hand="$by_hand$*
"
}

# What host did, with the time, for the log beside the host's others.
log() {
    printf '%s %s\n' "$(date '+%Y-%m-%d %H:%M:%S')" "$*" >>"$(file "$HOST_LOG")"
}

# A command that changes the host: said, logged and run, with its output shown.
run() {
    say "  # $*"
    log "run: $*"
    "$@"
}

user_exists() {
    awk -F: -v u="$1" '$1 == u { found = 1 } END { exit !found }' "$(file /etc/passwd)" 2>/dev/null
}

group_exists() {
    awk -F: -v g="$1" '$1 == g { found = 1 } END { exit !found }' "$(file /etc/group)" 2>/dev/null
}

user_home() {
    awk -F: -v u="$1" '$1 == u { print $6 }' "$(file /etc/passwd)" 2>/dev/null
}

user_uid() {
    awk -F: -v u="$1" '$1 == u { print $3 }' "$(file /etc/passwd)" 2>/dev/null
}

# The fingerprints of the primary keys in a keyring file, one on each line. gpg gets a home of its own,
# so it leaves none in root's.
fingerprints() {
    gpg_home=$(mktemp -d) || return 1
    gpg --homedir "$gpg_home" --batch --no-default-keyring --with-colons --show-keys "$1" 2>/dev/null |
        awk -F: '$1 == "pub" { primary = 1; next } $1 == "fpr" && primary { print $10; primary = 0 }'
    rm -rf "$gpg_home"
}

# What stops host before it changes anything. check says the same with more around it.
host_guards() {
    check_proxmox
    [ ! -e "$(file /etc/pve/corosync.conf)" ] ||
        die "this host is in a cluster, and host hasn't been tried there. Each node needs its own setup, and a VM with the GPU can't migrate."
    ha=$(file /etc/pve/ha/resources.cfg)
    if [ -s "$ha" ] && grep -q '^vm:' "$ha"; then
        die "HA manages VMs here, and HA hasn't been tried with a VM that has the GPU."
    fi
    enterprise=$(enterprise_sources | tr '\n' ' ' | sed 's/ $//')
    if [ -n "$enterprise" ] && subscribed; then
        enterprise=''
    elif [ -n "$enterprise" ]; then
        [ -n "${no_subscription:-}" ] ||
            die "Proxmox's enterprise repository is on, in $enterprise, and without a subscription apt update fails at it. Turn it off (Enabled: no) and add pve-no-subscription, as Proxmox's docs on package repositories say, or let this do it with --no-subscription, then run this again."
        case " $enterprise " in
            *.list\ *) die "Proxmox's enterprise repository is on, in $enterprise, and without a subscription apt update fails at it. A .list file is left to be changed by hand: put a # before its line, and add pve-no-subscription, as Proxmox's docs on package repositories say." ;;
        esac
    fi
    [ -e "$(file /dev/kvm)" ] || die "there's no /dev/kvm. Turn virtualization on in the firmware's settings."
}

# The file beside an enterprise one that gets its no-subscription twin: pve-enterprise.sources has
# pve-no-subscription.sources, as Proxmox's docs name it, and ceph.sources has ceph-no-subscription.sources.
no_subscription_file() {
    base=${1##*/}
    base=${base%.sources}
    case $base in
        *enterprise*) base=$(printf '%s' "$base" | sed 's/enterprise/no-subscription/') ;;
        *) base=$base-no-subscription ;;
    esac
    printf '%s/%s.sources\n' "${1%/*}" "$base"
}

# With --no-subscription: the enterprise repositories off, each with its no-subscription twin beside it.
plan_no_subscription() {
    [ -n "$enterprise" ] || return 0
    added='' undo=''
    for name in $enterprise; do
        twin=$(no_subscription_file "$name")
        added="${added:+$added, }$twin"
        undo="${undo:+$undo, }put back $name.guesthouse-pve.save from beside it"
    done
    step no_subscription "Turn Proxmox's enterprise repository off in $enterprise (Enabled: no), as there's no subscription here, and add the same as no-subscription in $added, then apt-get update." \
        "$undo, rm $added, then apt-get update"
}

# Each enabled stanza that names enterprise.proxmox.com gets Enabled: no, and its twin, from
# download.proxmox.com with no-subscription for enterprise, goes in the file named second.
off_and_twin() {
    awk -v twin="$2" '
        function flush(   i, j, k, l, on, w) {
            if (!n)
                return
            on = uris ~ /enterprise\.proxmox\.com/ && tolower(enabled) != "no"
            if (printed)
                print ""
            for (i = 1; i <= n; i++)
                if (!(on && tolower(line[i]) ~ /^enabled:/))
                    print line[i]
            if (on) {
                print "Enabled: no"
                if (written)
                    print "" >twin
                for (i = 1; i <= n; i++) {
                    l = line[i]
                    if (l ~ /^#/ || tolower(l) ~ /^enabled:/)
                        continue
                    if (tolower(l) ~ /^uris:/)
                        gsub(/https:\/\/enterprise\.proxmox\.com\//, "http://download.proxmox.com/", l)
                    if (tolower(l) ~ /^components:/) {
                        k = split(l, w, /[ \t]+/)
                        l = w[1]
                        for (j = 2; j <= k; j++) {
                            if (w[j] == "pve-enterprise")
                                w[j] = "pve-no-subscription"
                            else if (w[j] == "enterprise")
                                w[j] = "no-subscription"
                            l = l " " w[j]
                        }
                    }
                    print l >twin
                }
                written = 1
            }
            printed = 1
            n = 0
            uris = ""
            enabled = ""
        }
        /^[[:space:]]*$/ { flush(); next }
        { line[++n] = $0 }
        tolower($1) == "uris:" { uris = $0 }
        tolower($1) == "enabled:" { enabled = $2 }
        END { flush(); exit !written }
    ' "$1"
}

# The old file is kept with .save at the end, which apt passes over without a word. It warns about any
# other name it doesn't know in sources.list.d, at every run.
do_no_subscription() {
    for name in $enterprise; do
        target=$(file "$name")
        twin=$(file "$(no_subscription_file "$name")")
        kept=$target.guesthouse-pve.save
        [ ! -e "$kept" ] || kept=$target.guesthouse-pve.$(date +%Y%m%d%H%M%S).save
        rm -f "$twin.new"
        if ! off_and_twin "$target" "$twin.new" >"$target.new"; then
            say "  $name didn't come out right, so it's left as it was."
            rm -f "$target.new" "$twin.new"
            return 1
        fi
        run cp -p "$target" "$kept" || return 1
        chmod --reference="$target" "$target.new" 2>/dev/null
        mv -f "$target.new" "$target" || return 1
        if [ -e "$twin" ]; then
            say "  ${twin#"$ROOT"} is there already, and stays as it is."
            rm -f "$twin.new"
        else
            chmod 644 "$twin.new" && mv -f "$twin.new" "$twin" || return 1
        fi
        log "sources: $name has the enterprise repository off, the old one is ${kept#"$ROOT"}; ${twin#"$ROOT"} has it as no-subscription"
    done
    run apt-get update
}

plan_user() {
    if ! user_exists "$user"; then
        if [ -d "$(file "/home/$user")" ]; then
            step user "Make the user $user. /home/$user is there already, and becomes theirs." "userdel $user, then chown root: /home/$user"
        else
            step user "Make the user $user, with a home folder." "userdel --remove $user"
        fi
    fi
    groups_missing=''
    for group in kvm render; do
        if ! group_exists "$group"; then
            host_note "There's no group $group here, so $user isn't put in it."
        elif ! user_exists "$user" || ! in_group "$user" "$group"; then
            groups_missing="${groups_missing:+$groups_missing,}$group"
        fi
    done
    [ -z "$groups_missing" ] || step groups "Put $user in the groups $groups_missing." "gpasswd -d $user GROUP, for each of $groups_missing"
    [ -e "$(file "/var/lib/systemd/linger/$user")" ] ||
        step linger "Turn lingering on for $user, so the daemon has its runtime folder without a login." "loginctl disable-linger $user"
}

# Guesthouse from its package, unless the user has an install of install.sh's: the two shouldn't both be
# there, and the user's own comes first.
plan_guesthouse() {
    home=$(user_home "$user")
    if [ -n "$home" ] && [ -x "$(file "$home/.local/lib/guesthouse/current/guesthouse-vm")" ]; then
        host_note "$user has Guesthouse from install.sh, in $home/.local/lib/guesthouse. It stays, and the package isn't installed beside it."
        return
    fi
    if [ -n "$(installed guesthouse)" ]; then
        host_note "Guesthouse's package is installed, $(installed guesthouse). apt upgrade brings its updates."
        return
    fi
    keyring=$(file "$PKG_KEYRING")
    if [ ! -f "$keyring" ] || ! fingerprints "$keyring" | grep -qx "$PKG_KEY_FINGERPRINT"; then
        gpg_first=''
        has gpg || gpg_first=' It installs gpg first, to check the key.'
        step key "Put Guesthouse's signing key, $PKG_KEY_FINGERPRINT, in $PKG_KEYRING, from $PKG_KEY_URL.$gpg_first" "rm $PKG_KEYRING"
    fi
    sources=$(file "$PKG_SOURCES")
    if [ ! -f "$sources" ]; then
        step sources "Add Guesthouse's repository, pkg.ruxn.com/guesthouse/apt, stable, in $PKG_SOURCES." "rm $PKG_SOURCES"
    elif [ "$(cat "$sources")" != "$PKG_SOURCES_TEXT" ]; then
        host_note "$PKG_SOURCES is there and differs from docs/install.md's. It's left as it is."
    fi
    # apt knows the package before the update only if its repository was there already.
    if ! simulated=$(package_dry_run) && printf '%s\n' "$simulated" | grep -q "Unable to locate package guesthouse"; then
        brings="How much that brings, apt's dry run says after the update, and $HOST_LOG keeps it. On a fresh Proxmox VE 9.3 it was 78 new packages, about 1.1 GB on disk, gcc and GTK 4 among them."
    elif ! printf '%s\n' "$simulated" | grep -q '^Remv ' && printf '%s\n' "$simulated" | grep -q '^Inst '; then
        brings="apt's dry run here brings $(package_summary "$simulated")."
    else
        brings="apt's dry run here can't install it without removing something. After the update it's tried again, and it stops if that's still so."
    fi
    step package "apt-get update, then apt-get install --no-remove --no-install-recommends guesthouse, once a dry run of it removes nothing. $brings Its dependencies bring swtpm, 7zip and genisoimage, and it adds swtpm's rules for AppArmor. What it only recommends, pkexec with polkit and passt, is for the app on a desktop and stays out." "apt-get remove guesthouse"
}

package_dry_run() {
    apt-get -s install --no-remove --no-install-recommends guesthouse 2>&1
}

# What a dry run of apt brings: how many packages are new and how many change, and their size, from
# apt-cache. Its sizes are those of the new versions, so for one that changes it's a little more than apt's.
package_summary() {
    new=$(printf '%s\n' "$1" | grep -c '^Inst [^ ]* (')
    changed=$(printf '%s\n' "$1" | grep -c '^Inst [^ ]* \[')
    words="$new new package$([ "$new" = 1 ] || echo s)"
    [ "$changed" = 0 ] || words="$words and $changed that change"
    # Size: is in bytes, Installed-Size: in KiB. apt counts MB as 1000000 bytes.
    sizes=$(printf '%s\n' "$1" | sed -n 's/^Inst \([^ ]*\) \(\[[^]]*\] \)\{0,1\}(\([^ ]*\) .*/\1=\3/p' |
        xargs -r apt-cache show --no-all-versions 2>/dev/null |
        awk '$1 == "Size:" { fetch += $2 } $1 == "Installed-Size:" { disk += $2 } END { if (disk) printf "%.0f %.0f", fetch / 1e6, disk * 1024 / 1e6 }')
    [ -z "$sizes" ] || words="$words, about ${sizes% *} MB to fetch and ${sizes#* } MB on disk"
    printf '%s\n' "$words"
}

# The kernel's line, in the file the boot loader reads it from, and whether that already has Landlock.
cmdline_file() {
    case $(boot_kind) in
        systemd-boot) printf '/etc/kernel/cmdline' ;;
        *) printf '/etc/default/grub' ;;
    esac
}

# The line as host can change it, in configured, or a reason in why_not. /etc/kernel/cmdline is one line.
# In /etc/default/grub it's the one GRUB_CMDLINE_LINUX_DEFAULT="...", in double quotes and on one line,
# with nothing after it, and none in /etc/default/grub.d. Anything else is left to be done by hand.
editable_line() {
    why_not='' configured=''
    case $(boot_kind) in
        systemd-boot)
            target=$(file /etc/kernel/cmdline)
            if [ "$(grep -c . "$target" 2>/dev/null)" != 1 ] || grep -q '^[[:space:]]*#' "$target"; then
                why_not="/etc/kernel/cmdline isn't one line"
                return 1
            fi
            configured=$(grep . "$target") ;;
        *)
            target=$(file /etc/default/grub)
            for extra in "$(file /etc/default/grub.d)"/*.cfg; do
                if [ -f "$extra" ] && grep -q 'GRUB_CMDLINE_LINUX_DEFAULT' "$extra"; then
                    why_not="${extra#"$ROOT"} sets GRUB_CMDLINE_LINUX_DEFAULT too"
                    return 1
                fi
            done
            count=$(grep -c 'GRUB_CMDLINE_LINUX_DEFAULT' "$target" 2>/dev/null)
            value=$(sed -n 's/^GRUB_CMDLINE_LINUX_DEFAULT="\([^"$`\\]*\)"$/\1/p' "$target" 2>/dev/null)
            if [ "$count" != 1 ] || [ "$(grep -c '^GRUB_CMDLINE_LINUX_DEFAULT="[^"$`\\]*"$' "$target")" != 1 ]; then
                why_not="/etc/default/grub doesn't have its GRUB_CMDLINE_LINUX_DEFAULT as one plain \"...\" line"
                return 1
            fi
            configured=$value ;;
    esac
}

# Whether a line's lsm= names Landlock.
has_landlock() {
    set -f
    for word in $1; do
        case $word in
            lsm=*) case ,${word#lsm=}, in *,landlock,*) set +f && return 0 ;; esac ;;
        esac
    done
    set +f
    return 1
}

plan_landlock() {
    lsm=$(cat "$(file /sys/kernel/security/lsm)" 2>/dev/null)
    case ,$lsm, in
        *,landlock,*) return ;;
    esac
    # Without the running list the new one would be Landlock alone, and AppArmor would go.
    if [ -z "$lsm" ]; then
        host_by_hand "Landlock: /sys/kernel/security/lsm can't be read, so the list for lsm= isn't known. $(boot_loader 'lsm=landlock,' ) with the modules that run now after it, and reboot."
        return
    fi
    lsm_wanted=$(lsm_line "$lsm")
    if ! editable_line; then
        host_by_hand "Landlock: $why_not, so host doesn't change it. $(boot_loader "$lsm_wanted"), and reboot."
        return
    fi
    if has_landlock "$configured"; then
        host_note "Landlock is on the kernel's line in $(cmdline_file) already. It counts from the next boot."
        reboot=1
        return
    fi
    case $(boot_kind) in
        grub) refresh='update-grub' ;;
        *) refresh='proxmox-boot-tool refresh' ;;
    esac
    step landlock "Put $lsm_wanted on the kernel's line in $(cmdline_file), in place of any lsm= there, then $refresh. It counts from the next boot, and this doesn't reboot." \
        "put back $(cmdline_file).guesthouse-pve from beside it, then $refresh"
}

do_user() {
    run useradd --create-home --shell /bin/bash -- "$user" || return 1
    # A home that was there before, such as a volume of its own mounted there, stays root's otherwise.
    home=$(user_home "$user")
    [ -z "$home" ] || [ "$(stat -c %U -- "$(file "$home")" 2>/dev/null)" = "$user" ] || run chown "$user:" "$(file "$home")"
}

do_groups() {
    run usermod -aG "$groups_missing" -- "$user"
}

do_linger() {
    run loginctl enable-linger "$user"
}

do_key() {
    has gpg || run apt-get install -y --no-remove gpg || return 1
    folder=$(file "${PKG_KEYRING%/*}")
    new=$(file "$PKG_KEYRING.new")
    run install -d -m 755 "$folder" || return 1
    run curl -fsSL --proto '=https' -o "$new" "$PKG_KEY_URL" || { rm -f "$new"; return 1; }
    if [ "$(fingerprints "$new")" != "$PKG_KEY_FINGERPRINT" ]; then
        say "  The key from $PKG_KEY_URL isn't $PKG_KEY_FINGERPRINT alone: $(fingerprints "$new" | tr '\n' ' ')"
        log "key: wrong fingerprint, not kept"
        rm -f "$new"
        return 1
    fi
    chmod 644 "$new" && mv -f "$new" "$(file "$PKG_KEYRING")" && log "key: $PKG_KEYRING"
}

do_sources() {
    run install -d -m 755 "$(file "${PKG_SOURCES%/*}")" || return 1
    printf '%s\n' "$PKG_SOURCES_TEXT" >"$(file "$PKG_SOURCES")" && log "sources: $PKG_SOURCES"
}

# The lines of apt's dry run that say what it would do, or why it can't, for the log.
log_dry_run() {
    printf '%s\n' "$simulated" | grep -E '^(Inst|Remv|E:) |^[0-9]+ upgraded' |
        while IFS= read -r line; do log "apt dry run: $line"; done
}

do_package() {
    run apt-get update || return 1
    # --no-remove refuses rather than removes. The dry run shows first whether it would have to, and what it
    # brings.
    simulated=$(package_dry_run) || {
        log_dry_run
        printf '%s\n' "$simulated" | tail -n 5
        say "  apt can't install guesthouse here without removing something, so it isn't installed."
        return 1
    }
    log_dry_run
    if printf '%s\n' "$simulated" | grep -q '^Remv '; then
        printf '%s\n' "$simulated" | grep '^Remv '
        say "  apt would remove these for guesthouse, so it isn't installed."
        return 1
    fi
    brings=$(package_summary "$simulated")
    say "  apt's dry run brings $brings, and removes nothing."
    log "package: apt's dry run brings $brings"
    run env DEBIAN_FRONTEND=noninteractive apt-get install -y --no-remove --no-install-recommends guesthouse
}

# The words of a line without its lsm=, and the new lsm= last.
with_lsm() {
    out=''
    set -f
    for word in $1; do
        case $word in
            lsm=*) ;;
            *) out="${out:+$out }$word" ;;
        esac
    done
    set +f
    printf '%s\n' "${out:+$out }$2"
}

refresh_boot() {
    case $(boot_kind) in
        grub) run update-grub ;;
        *) run proxmox-boot-tool refresh ;;
    esac
}

# The new file is written beside the old and checked before it takes its place. The old one is kept, and
# comes back if the boot loader can't be refreshed with the new one.
do_landlock() {
    target=$(file "$(cmdline_file)")
    editable_line || { say "  $why_not, so it's left as it is."; return 1; }
    line=$(with_lsm "$configured" "$lsm_wanted")
    kept=$target.guesthouse-pve
    [ ! -e "$kept" ] || kept=$target.guesthouse-pve.$(date +%Y%m%d%H%M%S)
    run cp -p "$target" "$kept" || return 1
    case $(boot_kind) in
        systemd-boot) printf '%s\n' "$line" >"$target.new" ;;
        *) awk -v line="$line" '/^GRUB_CMDLINE_LINUX_DEFAULT="/ { print "GRUB_CMDLINE_LINUX_DEFAULT=\"" line "\""; next } { print }' \
            "$target" >"$target.new" ;;
    esac || { rm -f "$target.new"; return 1; }
    if ! grep -qF -- "$lsm_wanted" "$target.new" || [ "$(wc -l <"$target.new")" -lt "$(wc -l <"$target")" ]; then
        say "  The new $(cmdline_file) didn't come out right, so it's left as it was."
        rm -f "$target.new"
        return 1
    fi
    chmod --reference="$target" "$target.new" 2>/dev/null
    mv -f "$target.new" "$target" || { rm -f "$target.new"; return 1; }
    log "landlock: $(cmdline_file) now has $lsm_wanted, the old one is ${kept#"$ROOT"}"
    if ! refresh_boot; then
        say "  That failed, so the old $(cmdline_file) goes back."
        cp -p "$kept" "$target" && log "landlock: ${kept#"$ROOT"} put back" && refresh_boot
        return 1
    fi
    reboot=1
}

print_plan() {
    if [ -n "$notes" ]; then
        printf '%s' "$notes" | while IFS= read -r line; do say "- $line"; done
        say ""
    fi
    if [ -n "$by_hand" ]; then
        say "Left to do by hand:"
        printf '%s' "$by_hand" | while IFS= read -r line; do say "- $line"; done
        say ""
    fi
    if [ -z "$plan" ]; then
        return
    fi
    say "The plan, as root:"
    n=0
    printf '%s' "$plan" | while IFS="$sep" read -r name what undo; do
        n=$((n + 1))
        say "$(printf '%2d.' "$n") $what"
        say "    To undo: $undo."
    done
}

host() {
    user=guesthouse dry_run='' yes='' no_subscription=''
    while [ $# -gt 0 ]; do
        case $1 in
            --no-subscription) no_subscription=1 && shift ;;
            --user)
                [ $# -gt 1 ] || die "--user takes a name."
                user=$2
                shift 2 ;;
            --dry-run) dry_run=1 && shift ;;
            --yes) yes=1 && shift ;;
            *) die "host has no option $1." ;;
        esac
    done
    printf '%s\n' "$user" | grep -Eqx '[a-z_][a-z0-9_-]{0,31}' || die "$user isn't a name useradd takes."
    [ "$user" != root ] || die "Guesthouse runs as an ordinary user, not as root."
    [ -n "$ROOT" ] || [ "$(id -u)" = 0 ] || die "this runs as root, on the Proxmox host."
    host_guards
    uid=$(user_uid "$user")
    if [ -n "$uid" ] && { [ "$uid" -lt 1000 ] || [ "$uid" -ge 65534 ]; }; then
        die "$user is a system user, with uid $uid. Guesthouse needs an ordinary one."
    fi
    plan_no_subscription
    plan_user
    plan_guesthouse
    plan_landlock
    print_plan
    if [ -z "$plan" ]; then
        if [ -n "$by_hand" ]; then
            say "Nothing else to do here."
            return 1
        fi
        say "Nothing to do: the host has what host sets up."
        [ -z "$reboot" ] || say "Reboot the host for Landlock, then run check."
        return 0
    fi
    if [ -n "$dry_run" ]; then
        say ""
        say "That was a dry run, so nothing was changed."
        return 2
    fi
    if [ -z "$yes" ]; then
        printf 'Go ahead? Type yes: '
        answer=''
        IFS= read -r answer </dev/tty || answer=''
        case $answer in
            y | Y | yes | Yes | YES) ;;
            *) say "Stopped. Nothing was changed." && return 2 ;;
        esac
    fi
    log "host for $user: start"
    # Each step's programs get no input, so none of them reads the plan.
    # The step's words have names of their own, as a step may use name, what or undo.
    while IFS="$sep" read -r step_name step_what step_undo; do
        [ -n "$step_name" ] || continue
        say ""
        say "$step_what"
        if "do_$step_name" </dev/null; then
            log "$step_name: done. To undo: $step_undo"
        else
            log "$step_name: failed, stopping"
            say ""
            say "That failed, so I've stopped. What was done before it stays, and $HOST_LOG says what it was."
            return 1
        fi
    done <<PLAN
$plan
PLAN
    log "host for $user: done"
    say ""
    say "Done. $HOST_LOG has each step and how to undo it."
    if [ -n "$by_hand" ]; then
        say "What's left to do by hand is above."
    elif [ -n "$reboot" ]; then
        say "Reboot the host for Landlock, then run packaging/proxmox/guesthouse-pve.sh check."
    else
        say "Run packaging/proxmox/guesthouse-pve.sh check to see the rest."
    fi
    [ -z "$by_hand" ]
}

main() {
    [ $# -gt 0 ] || die "name what to do: check or host."
    command=$1
    shift
    case $command in
        check) check "$@" ;;
        host) host "$@" ;;
        -h | --help | help) sed -n '2,/^set -u$/ { /^#/ s/^# \{0,1\}//p }' "$0" ;;
        *) die "there's no $command. There are check and host." ;;
    esac
}

main "$@"
