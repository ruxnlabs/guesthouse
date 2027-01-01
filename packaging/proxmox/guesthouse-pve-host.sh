# host, for packaging/proxmox/guesthouse-pve.sh, which reads this file in when it's asked for host and has
# set ROOT, sep and the functions check uses. It isn't run on its own. guesthouse-pve.sh says what host does.
# shellcheck shell=sh disable=SC2154

# Guesthouse's package comes from the Proxmox repository, in the file docs/proxmox.md has for it, so the
# steps for pve-qemu-kvm take the same suite. Its key is the one Guesthouse's own packages have.
PKG_KEY_URL=https://pkg.ruxn.com/ruxn-pkg.gpg
PKG_KEY_FINGERPRINT=80BE19F31995110352B875E22425E7C41C3ACA45
PKG_KEYRING=/etc/apt/keyrings/ruxn-pkg.gpg
SUITES='stable testing'
# The repository has a pve-qemu-kvm with GPU-PV too, which sorts above Proxmox's own of the same version.
# This pin keeps it out until it's asked for, at -1, which apt never takes, also when no other source has
# pve-qemu-kvm, as on a host with Proxmox's enterprise repository and no subscription. It names
# pve-qemu-kvm alone, so Guesthouse and guesthouse-pve come from the repository as ever. The steps for
# pve-qemu-kvm put their own pin in this file in its place.
PIN=/etc/apt/preferences.d/guesthouse-gpupv
PIN_TEXT='Package: pve-qemu-kvm
Pin: release o=ruxn labs,l=Guesthouse GPU-PV pve-qemu-kvm
Pin-Priority: -1'
# host's pin before, at 100. apt took the repository's build over that when no other source had one, as the
# installed version has 100 too. host writes PIN_TEXT in its place, and qemu knows it as host's.
OLD_PIN_TEXT='Package: pve-qemu-kvm
Pin: release o=ruxn labs,l=Guesthouse GPU-PV pve-qemu-kvm
Pin-Priority: 100'
HOST_LOG=/var/log/guesthouse-pve.log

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

# Guesthouse forms a directory ID from the display name. Proxmox accepts DNS names.
machine_base_id() {
    printf '%s' "$1" | tr '[:upper:]' '[:lower:]' | sed -E 's/[^a-z0-9]+/-/g; s/-$//'
}

pve_machine_name() {
    if printf '%s\n' "$1" | grep -Eqx '[A-Za-z0-9]([A-Za-z0-9-]*[A-Za-z0-9])?(\.[A-Za-z0-9]([A-Za-z0-9-]*[A-Za-z0-9])?)*'; then
        printf '%s' "$1"
    else
        machine_base_id "$1"
    fi
}

# Resolve an existing machine just like guesthouse-vm: exact ID, then an unambiguous display
# name. For a new one, account for the IDs reserved by copies in progress. Do not invoke the
# library's list command for a dry run: it also sweeps abandoned copies and throwaway machines.
guesthouse_machine_id() {
    base=$(machine_base_id "$name")
    library=$(file "$store/machines")
    if [ ! -d "$library" ]; then
        [ "${1:-}" != created ] && printf '%s\n' "$base"
        return
    fi
    runuser -u "$user" -- python3 -I -c '
import json, os, re, sys
from pathlib import Path

root = Path(sys.argv[1])
name, base, mode = sys.argv[2:]
if mode != "created" and (root / name / "machine.json").is_file():
    print(name)
    sys.exit(0)

matches = []
for folder in root.iterdir():
    record = folder / "machine.json"
    if folder.name.startswith(".") or not record.is_file():
        continue
    try:
        with record.open() as stream:
            title = json.load(stream).get("name")
    except (OSError, ValueError, AttributeError):
        continue
    if isinstance(title, str) and title.lower() == name.lower():
        matches.append(folder.name)
if len(matches) > 1:
    sys.exit("Several Guesthouse machines have this name. Choose a unique name or an exact machine ID.")
if matches:
    result = matches[0]
elif mode == "created":
    sys.exit("Cannot identify the machine Guesthouse just created.")
else:
    result = base
    number = 1
    while os.path.lexists(root / result) or os.path.lexists(root / ".duplicating" / result):
        number += 1
        result = f"{base}-{number}"
if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]*", result):
    sys.exit("The machine ID cannot be used for a Proxmox import.")
print(result)
' "$library" "$name" "$base" "${1:-plan}" </dev/null
}

# The fingerprints of the primary keys in a keyring file, one on each line. gpg gets a home of its own,
# so it leaves none in root's.
fingerprints() {
    gpg_home=$(mktemp -d) || return 1
    gpg --homedir "$gpg_home" --batch --no-default-keyring --with-colons --show-keys "$1" 2>/dev/null |
        awk -F: '$1 == "pub" { primary = 1; next } $1 == "fpr" && primary { print $10; primary = 0 }'
    rm -rf "$gpg_home"
}

# Whether a keyring file has Guesthouse's key and no other. One with more is put anew, as a fetched one is.
key_alone() {
    [ -f "$1" ] && [ "$(fingerprints "$1" | tr '\n' ' ' | sed 's/ $//')" = "$PKG_KEY_FINGERPRINT" ]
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
    awk -v twin="$2" -v off="$APT_OFF" '
        function flush(   i, j, k, l, on, w) {
            if (!n)
                return
            on = uris ~ /enterprise\.proxmox\.com/ && enabled !~ off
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
        tolower($0) ~ /^enabled:/ { enabled = tolower($0); gsub(/^[^:]*:[[:space:]]*|[[:space:]]+$/, "", enabled) }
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

# The text of the repository's file for a suite, as docs/proxmox.md has it.
sources_text() {
    printf 'Types: deb\nURIs: %s\nSuites: %s\nComponents: main\nSigned-By: %s\n' "$PROXMOX_REPO" "$1" "$PKG_KEYRING"
}

# What a suite's index says of Guesthouse, read before anything changes: with, without, or missing when the
# suite isn't there at all, as stable isn't before its first set. It only decides whether to go on, so it
# isn't checked: apt checks what it installs.
suite_state() {
    index=$(curl -fsSL --proto '=https' --max-time 30 "$PROXMOX_REPO/dists/$1/main/binary-amd64/Packages" 2>/dev/null)
    case $? in
        0) if printf '%s\n' "$index" | grep -qx 'Package: guesthouse'; then echo with; else echo without; fi ;;
        22) echo missing ;;
        *) echo unreachable ;;
    esac
}

# When a suite gets Guesthouse, for the user who finds none there.
suite_hint() {
    case $1 in
        stable) printf '%s' " It gets one once a release has run on a card with its pve-qemu-kvm. --suite testing takes each release the day it's out, before that run." ;;
        *) printf '%s' " It gets each release the day it's out. Try again later." ;;
    esac
}

# Guesthouse from its package, unless the user has an install of install.sh's: the two shouldn't both be
# there, and the user's own comes first. The package comes from the suite, and Guesthouse's own apt
# repository goes, also for a package that's installed already.
plan_guesthouse() {
    home=$(user_home "$user")
    if [ -n "$home" ] && [ -x "$(file "$home/.local/lib/guesthouse/current/guesthouse-vm")" ]; then
        host_note "$user has Guesthouse from install.sh, in $home/.local/lib/guesthouse. It stays, and the package isn't installed beside it."
        return
    fi
    package=$(installed guesthouse)
    sources_changed=''
    if ! key_alone "$(file "$PKG_KEYRING")"; then
        gpg_first=''
        has gpg || gpg_first=' It installs gpg first, to check the key.'
        step key "Put Guesthouse's signing key, $PKG_KEY_FINGERPRINT, in $PKG_KEYRING, from $PKG_KEY_URL.$gpg_first" "rm $PKG_KEYRING"
    fi
    proxmox_on=''
    plan_sources
    own_left=''
    if [ -n "$proxmox_on" ]; then
        plan_own_sources
    elif [ -n "$(files_of "$OWN_REPO_PATTERN")" ]; then
        host_note "Guesthouse's own apt repository stays on, as no source here brings Guesthouse from ${PROXMOX_REPO#https://}."
    fi
    if [ -z "$proxmox_on" ] && [ -z "$package" ]; then
        host_note "Guesthouse's package isn't installed, as no source here brings it from ${PROXMOX_REPO#https://}."
        return
    fi
    if [ -n "$own_left" ] && [ -z "$package" ]; then
        host_note "Guesthouse's package isn't installed until Guesthouse's own apt repository is off, as apt would take it from there."
        return
    fi
    if [ -n "$package" ]; then
        host_note "Guesthouse's package is installed, $package. apt upgrade brings what $suite has."
        [ -z "$sources_changed" ] ||
            step refresh "apt-get update, so apt reads $suite. It installs nothing: apt upgrade brings Guesthouse from there once it's newer than $package." \
                "the steps above, then apt-get update"
        return
    fi
    # apt knows the package before the update only if a repository with it was there already.
    if ! simulated=$(package_dry_run) && printf '%s\n' "$simulated" | grep -q "Unable to locate package guesthouse"; then
        brings="How much that brings, apt's dry run says after the update, and $HOST_LOG keeps it. On a fresh Proxmox VE 9.3 it was 78 new packages, about 1.1 GB on disk, gcc and GTK 4 among them."
    elif ! printf '%s\n' "$simulated" | grep -q '^Remv ' && printf '%s\n' "$simulated" | grep -q '^Inst '; then
        brings="apt's dry run here brings $(package_summary "$simulated")."
    else
        brings="apt's dry run here can't install it without removing something. After the update it's tried again, and it stops if that's still so."
    fi
    step package "apt-get update, then apt-get install --no-remove --no-install-recommends guesthouse, from $suite, once a dry run of it removes nothing. $brings Its dependencies bring swtpm, 7zip and genisoimage, and it adds swtpm's rules for AppArmor. What it only recommends, pkexec with polkit and passt, is for the app on a desktop and stays out." "apt-get remove guesthouse"
}

# The repository's file: added with the suite, or changed to the suite --suite names. A file with other
# words, or another file that names the repository, is left as it is. When the package or the suite is
# still to come, the suite's index says first whether it has Guesthouse, so nothing changes for a suite that
# can't give it. proxmox_on says whether a source here brings the repository after the plan.
plan_sources() {
    sources=$(file "$GPUPV_SOURCES")
    others=$(files_of "$PROXMOX_REPO_PATTERN" | grep -vxF "$GPUPV_SOURCES" | tr '\n' ' ' | sed 's/ $//')
    if [ -n "$others" ]; then
        proxmox_on=1
        # What the step for the package names: the suite apt takes, as the first of those says it.
        suite=$(sources_of "$PROXMOX_REPO_PATTERN" | grep -vF "$GPUPV_SOURCES " | head -n 1 | cut -d ' ' -f 2-)
        host_note "$others names ${PROXMOX_REPO#https://} already. The sources are left as they are, and apt takes Guesthouse from what they name."
        return
    fi
    proxmox_on=1
    change=add
    if [ -f "$sources" ]; then
        change=other
        for name in $SUITES; do
            [ "$(cat "$sources")" != "$(sources_text "$name")" ] || change=$name
        done
    fi
    case $change in
        other)
            if files_of "$PROXMOX_REPO_PATTERN" | grep -qxF "$GPUPV_SOURCES"; then
                host_note "$GPUPV_SOURCES is there and differs from docs/proxmox.md's. It's left as it is, and apt takes Guesthouse from what it names."
            else
                proxmox_on=''
                host_by_hand "$GPUPV_SOURCES is there, but has ${PROXMOX_REPO#https://} off or doesn't name it. Turn it on there, or remove the file so host adds it."
            fi
            return ;;
        "$suite") change='' ;;
        add) ;;
        *)
            if [ -z "$suite_given" ]; then
                host_note "$GPUPV_SOURCES has $change, which stays. --suite $suite changes it."
                suite=$change
                change=''
            fi ;;
    esac
    repo=${PROXMOX_REPO#https://}
    if [ -n "$change" ] || [ -z "$package" ]; then
        case $(suite_state "$suite") in
            unreachable) die "$repo couldn't be reached, to see what $suite has. Is the host online?" ;;
            missing) die "$repo has no $suite yet, and apt update would fail at it.$(suite_hint "$suite")" ;;
            without)
                [ -n "$package" ] || die "$repo's $suite has no Guesthouse yet.$(suite_hint "$suite")"
                host_note "$repo's $suite has no Guesthouse yet, so $package stays until it has a newer one." ;;
        esac
    fi
    [ -z "$change" ] || sources_changed=1
    case $change in
        '') ;;
        add)
            if [ -e "$(file "$PIN")" ] && [ "$(cat "$(file "$PIN")")" != "$OLD_PIN_TEXT" ]; then
                host_note "$PIN is there already, and stays as it is. It says where apt takes pve-qemu-kvm from."
                step sources "Add $repo, $suite, in $GPUPV_SOURCES." "rm $GPUPV_SOURCES, then apt-get update"
            else
                step sources "Add $repo, $suite, in $GPUPV_SOURCES. It has a pve-qemu-kvm with GPU-PV too, so a pin in $PIN keeps that out, and apt keeps Proxmox's until it's asked for." \
                    "rm $GPUPV_SOURCES $PIN, then apt-get update"
            fi ;;
        *)
            older=''
            [ "$suite" != stable ] || older=" What's installed from $change stays until stable has a newer one."
            if [ "$suite" = stable ] && grep -Eq '^Pin-Priority:[[:space:]]*[0-9]{4,}' "$(file "$PIN")" 2>/dev/null; then
                older="$older The pin in $PIN holds pve-qemu-kvm to this repository at 1000 or more, so apt upgrade takes stable's in its place even when it's older."
            fi
            step suite "Change $GPUPV_SOURCES from $change to $suite.$older" "put back Suites: $change in $GPUPV_SOURCES, then apt-get update" ;;
    esac
}

# host's pin from before, at 100, goes for the one at -1, as it let the repository's pve-qemu-kvm in where
# no other source had one.
plan_old_pin() {
    [ "$(cat "$(file "$PIN")" 2>/dev/null)" = "$OLD_PIN_TEXT" ] || return 0
    step pin "Write $PIN anew, with the repository's pve-qemu-kvm at -1 in place of 100. At 100, apt upgrade takes it when no other source has pve-qemu-kvm, as with Proxmox's enterprise repository and no subscription." \
        "put back Pin-Priority: 100 in $PIN"
}

# Guesthouse's own apt repository has each release the day it's out, and apt would take that, the newer
# one, over the suite's. The file docs/install.md has for it, which host made before too, is moved aside,
# with .save at the end, which apt passes over. The app's update reads that file alone when it's there,
# and every source when it isn't. Another file that names the repository is left to be changed by hand.
plan_own_sources() {
    moved=''
    for name in $(files_of "$OWN_REPO_PATTERN"); do
        if [ "$name" = "$OWN_SOURCES" ] && only_own "$(file "$name")"; then
            moved=1
        else
            own_left=1
            host_by_hand "$name names Guesthouse's own apt repository. Turn it off there (Enabled: no, or a # before its line), so apt takes Guesthouse from ${PROXMOX_REPO#https://}."
        fi
    done
    [ -n "$moved" ] || return 0
    sources_changed=1
    own_kept=$OWN_SOURCES.guesthouse-pve.save
    [ ! -e "$(file "$own_kept")" ] || own_kept=$OWN_SOURCES.guesthouse-pve.$(date +%Y%m%d%H%M%S).save
    stays=''
    [ -z "$package" ] || stays=" The installed $package stays until $suite has a newer one."
    step own_sources "Move $OWN_SOURCES aside, to $own_kept. It's Guesthouse's own apt repository, and apt would take each release from there the day it's out, before $suite has it with the pve-qemu-kvm it ran with.$stays" \
        "mv $own_kept $OWN_SOURCES, then apt-get update"
}

# Whether each stanza of a .sources file names Guesthouse's own apt repository and nothing else.
only_own() {
    awk -v pattern="$OWN_REPO_PATTERN" '
        function stanza() {
            if (n && uris !~ pattern)
                other = 1
            n = 0
            uris = ""
        }
        /^[[:space:]]*$/ { stanza(); next }
        /^#/ { next }
        { n++ }
        tolower($1) == "uris:" { uris = $0 }
        END { stanza(); exit other }
    ' "$1"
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
    run install -d -m 755 "$(file "${GPUPV_SOURCES%/*}")" || return 1
    sources_text "$suite" >"$(file "$GPUPV_SOURCES")" && log "sources: $GPUPV_SOURCES, $suite" || return 1
    [ ! -e "$(file "$PIN")" ] || return 0
    run install -d -m 755 "$(file "${PIN%/*}")" || return 1
    printf '%s\n' "$PIN_TEXT" >"$(file "$PIN")" && log "pin: $PIN keeps the repository's pve-qemu-kvm out"
}

do_pin() {
    target=$(file "$PIN")
    printf '%s\n' "$PIN_TEXT" >"$target.new" && chmod 644 "$target.new" && mv -f "$target.new" "$target" &&
        log "pin: $PIN keeps the repository's pve-qemu-kvm out, at -1"
}

do_suite() {
    sources_text "$suite" >"$(file "$GPUPV_SOURCES")" && log "suite: $GPUPV_SOURCES now has $suite"
}

do_own_sources() {
    run mv "$(file "$OWN_SOURCES")" "$(file "$own_kept")" && log "own_sources: $OWN_SOURCES is $own_kept now"
}

do_refresh() {
    run apt-get update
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
        if printf '%s\n' "$simulated" | grep -q "Unable to locate package guesthouse"; then
            say "  apt finds no guesthouse after the update, so ${PROXMOX_REPO#https://}'s $suite hasn't got it.$(suite_hint "$suite")"
            return 1
        fi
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
    user=guesthouse dry_run='' yes='' no_subscription='' suite=stable suite_given=''
    while [ $# -gt 0 ]; do
        case $1 in
            --no-subscription) no_subscription=1 && shift ;;
            --suite)
                [ $# -gt 1 ] || die "--suite takes stable or testing."
                case " $SUITES " in
                    *" $2 "*) suite=$2 && suite_given=1 ;;
                    *) die "--suite takes stable or testing, not $2." ;;
                esac
                shift 2 ;;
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
    plan_old_pin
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
        say "Reboot the host for Landlock, then run $SELF check."
    else
        say "Run $SELF check to see the rest."
    fi
    [ -z "$by_hand" ]
}
