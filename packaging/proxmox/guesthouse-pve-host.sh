# host, for packaging/proxmox/guesthouse-pve.sh, which reads this file in when it's asked for host and has
# set ROOT, sep and the functions check uses. It isn't run on its own. guesthouse-pve.sh says what host does.
# shellcheck shell=sh disable=SC2154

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
