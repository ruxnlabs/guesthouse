# vm, for packaging/proxmox/guesthouse-pve.sh, which reads this file in after guesthouse-pve-host.sh when
# it's asked for vm. It takes the plan, the log and the user's names from there. It isn't run on its own.
# guesthouse-pve.sh says what vm new does.
# shellcheck shell=sh disable=SC2154

# Where a user's Guesthouse keeps its machines, and where files it can't read are copied for it.
MACHINES_FOLDER=.local/share/guesthouse/machines
WORK_FOLDER=guesthouse-pve
# setup-vm.sh, beside this script. The tests name one of their own.
SETUP_VM=${GUESTHOUSE_PVE_SETUP_VM:-$HERE/setup-vm.sh}
# How long vm new waits for the machine's QEMU to end after guesthouse-vm stop, in seconds.
STOP_WAIT=${GUESTHOUSE_PVE_STOP_WAIT:-60}
# The storage setup-vm.sh puts the hookscript in, as a snippet.
SNIPPETS_STORAGE=local
# The guest's RAM if --ram doesn't say, when the host can spare it.
RAM_GIB=8

# The words of a user's command, run as the user with their own environment, and nothing to read.
as_user() {
    setsid -w runuser -u "$user" -- env -i HOME="$home" USER="$user" LOGNAME="$user" PATH=/usr/local/bin:/usr/bin:/bin \
        XDG_RUNTIME_DIR="/run/user/$uid" GUESTHOUSE_PROGRAM="$program" "$@" </dev/null
}

# Whether anyone can read a file, every folder above it included, for a user that isn't made yet.
others_can_read() {
    path=$1
    case $(stat -c %A -- "$(file "$path")" 2>/dev/null) in
        ???????r??) ;;
        *) return 1 ;;
    esac
    while path=$(dirname -- "$path") && [ "$path" != / ]; do
        case $(stat -c %A -- "$(file "$path")" 2>/dev/null) in
            ?????????x | ?????????t) ;;
            *) return 1 ;;
        esac
    done
}

can_read() {
    if [ -n "$uid" ]; then
        runuser -u "$user" -- test -r "$(file "$1")"
    else
        others_can_read "$1"
    fi
}

# A value of the machine's machine.json, a string, a number or true or false, read as text. There's no
# command that says them.
machine_value() {
    sed -n "s/.*\"$1\": *\"\{0,1\}\([^\",]*\)\"\{0,1\}.*/\1/p" "$(file "$machine_dir/machine.json")" 2>/dev/null | head -n 1
}

# What the recipe's step does, run as the guest's administrator once Windows is installed and up. Guesthouse
# installs Windows on NVMe, and the Proxmox VM has the disk on SATA. Windows keeps its SATA driver from
# loading at boot with a StartOverride key, and puts it back at each boot from a disk that isn't SATA, as
# guest/windows/nvme-ready.ps1 says of the other way. So the key goes just before the machine shuts down.
SATA_RECIPE=proxmox-sata
SATA_RECIPE_TEXT='name = "Proxmox SATA"
description = "Windows that boots from SATA too, for a Proxmox VM made of this machine."
guest = "windows"

[steps]
script = '"'''"'
$ErrorActionPreference = "Stop"
$service = "HKLM:\SYSTEM\CurrentControlSet\Services\storahci"
Set-ItemProperty -LiteralPath $service -Name Start -Value 0 -Type DWord
Remove-Item -LiteralPath "$service\StartOverride" -Recurse -Force -ErrorAction SilentlyContinue
if (Test-Path -LiteralPath "$service\StartOverride") { throw "its StartOverride key is still there" }
$key = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey("SYSTEM\CurrentControlSet\Services\storahci", $true)
$key.Flush()
$key.Close()
"storahci starts at boot"
'"'''"

vm_notes() {
    printf 'Made by guesthouse-pve from the machine %s of %s. It needs Guesthouse on this host, as its hookscript starts the GPU daemon and its args have the GPU words.\nOn a host without Guesthouse it starts only once args and hookscript are taken out of its config.\n' "$name" "$user"
}

# What stops vm before it changes anything: as host's, but apt isn't needed here.
vm_guards() {
    check_proxmox
    [ ! -e "$(file /etc/pve/corosync.conf)" ] ||
        die "this host is in a cluster, and vm hasn't been tried there. A VM with the GPU can't migrate."
    ha=$(file /etc/pve/ha/resources.cfg)
    if [ -s "$ha" ] && grep -q '^vm:' "$ha"; then
        die "HA manages VMs here, and HA hasn't been tried with a VM that has the GPU."
    fi
    [ -e "$(file /dev/kvm)" ] || die "there's no /dev/kvm. Turn virtualization on in the firmware's settings."
}

# The VMs other than this one that have the GPU's words and run now, by ID.
gpu_vms_running() {
    for conf in "$(file /etc/pve/qemu-server)"/*.conf; do
        [ -f "$conf" ] || continue
        id=${conf##*/}
        id=${id%.conf}
        [ "$id" != "$vmid" ] || continue
        vm_line args "$(vm_config "$conf")" | grep -q 'gpupv-render' || continue
        [ "$(qm status "$id" 2>/dev/null)" != "status: running" ] || printf ' %s' "$id"
    done
}

# The first port from 3389 on that no VM forwards from 127.0.0.1.
free_rdp_port() {
    port=3389
    while cat "$(file /etc/pve/qemu-server)"/*.conf 2>/dev/null | grep -q "hostfwd=tcp:127.0.0.1:$port-"; do
        port=$((port + 1))
    done
    printf '%s' "$port"
}

pool_used() {
    pvesm status --storage "$storage" 2>/dev/null | awk 'NR == 2 { sub(/%$/, "", $7); print int($7) }'
}

# The content line of the snippets' storage in storage.cfg, such as iso,vztmpl,backup, and none if the
# storage isn't there.
storage_content() {
    awk -v s="$SNIPPETS_STORAGE" '
        /^[a-z]+: / { inside = ($2 == s); if (inside) found = 1; next }
        inside && $1 == "content" { content = $2 }
        END { if (found) print (content == "" ? "-" : content); else print "none" }
    ' "$(file /etc/pve/storage.cfg)" 2>/dev/null
}

net_words() {
    forwards="hostfwd=tcp:127.0.0.1:$rdp_port-:3389"
    [ -z "$agent_port" ] || forwards="$forwards,hostfwd=tcp:127.0.0.1:$agent_port-:8765"
    printf -- '-netdev user,id=ghnat,%s -device e1000e,netdev=ghnat,mac=%s,bus=pcie.0,addr=0x7' "$forwards" "$mac"
}

do_snippets() {
    run pvesm set "$SNIPPETS_STORAGE" --content "$content,snippets"
}

do_copy_iso() {
    copy_in "$iso" iso
}

do_copy_driver() {
    copy_in "$driver" driver
}

# A file the user can't read goes into a folder of theirs, theirs too.
copy_in() {
    folder=$home/$WORK_FOLDER
    run install -d -m 750 "$(file "$folder")" && run chown "$user:" "$(file "$folder")" || return 1
    run cp --sparse=always -- "$(file "$1")" "$(file "$folder/${1##*/}.part")" &&
        run chown "$user:" "$(file "$folder/${1##*/}.part")" &&
        run mv -f -- "$(file "$folder/${1##*/}.part")" "$(file "$folder/${1##*/}")" || return 1
    case $2 in
        iso) iso=$folder/${1##*/} ;;
        driver) driver=$folder/${1##*/} ;;
    esac
}

do_recipe() {
    folder=$(file "$home/.config/guesthouse/recipes")
    run runuser -u "$user" -- mkdir -p "$folder" || return 1
    printf '%s\n' "$SATA_RECIPE_TEXT" | runuser -u "$user" -- tee "$folder/$SATA_RECIPE.toml" >/dev/null &&
        log "recipe: $folder/$SATA_RECIPE.toml"
}

do_machine() {
    say "  # as $user: guesthouse-vm new $name --iso $iso --kind windows --amd-card $card --amd-driver $driver ..."
    log "run as $user: guesthouse-vm new $name --iso $iso --amd-driver $driver --amd-card $card"
    as_user "$(file "$program/guesthouse-vm")" new "$name" --iso "$iso" --kind windows --amd-card "$card" --amd-driver "$driver" \
        --cores "$cores" --ram "$ram" --disk "$disk" --remote-desktop on --set-up-for "$SATA_RECIPE" --yes || return 1
    # Guesthouse has the driver unpacked now, so a copy of it only takes room the install needs.
    drop_copy "$driver"
}

# A copy this made goes once it isn't needed. What the user gave stays.
drop_copy() {
    case $1 in
        "$home/$WORK_FOLDER/"*) [ ! -f "$(file "$1")" ] || run rm -f -- "$(file "$1")" ;;
    esac
}

do_install() {
    log "run as $user: guesthouse-vm install $name"
    say "  # as $user: guesthouse-vm install $name"
    # The machine names the ISO it was made with, the copy if one was made, until the install is done.
    machine_iso=$(machine_value iso)
    as_user "$(file "$program/guesthouse-vm")" install "$name" || return 1
    drop_copy "$machine_iso"
}

# The recipe's step has to have run in this start of Windows, which then shuts down without another boot.
do_stop_machine() {
    # Guesthouse writes {"state": "done"} there, as JSON over three lines.
    outcome=$(cat "$(file "$machine_dir/recipe-result.json")" 2>/dev/null)
    case $(printf '%s' "$outcome" | tr -d ' \t\r\n') in
        *'"state":"done"'*) ;;
        *)
            say "  The recipe's step that lets Windows boot from SATA hasn't said it's done: ${outcome:-nothing yet}."
            say "  With the machine running, guesthouse-vm recipe $name as $user runs it again. Then run this again."
            return 1 ;;
    esac
    say "  # as $user: guesthouse-vm stop $name"
    log "run as $user: guesthouse-vm stop $name"
    as_user "$(file "$program/guesthouse-vm")" stop "$name" || true
    # guesthouse-vm says the machine is off a few seconds before its QEMU has ended.
    waited=0
    while pgrep -u "$uid" -f "$disk_path" >/dev/null 2>&1; do
        if [ "$waited" -ge "$STOP_WAIT" ]; then
            say "  A QEMU of $user's still has $disk_path open after ${STOP_WAIT}s, so it isn't imported."
            return 1
        fi
        sleep 1
        waited=$((waited + 1))
    done
}

do_create() {
    # A machine made in this run wasn't there for the plan.
    machine_mac=$(machine_value mac)
    printf '%s\n' "$machine_mac" | grep -Eqx '([0-9a-f]{2}:){5}[0-9a-f]{2}' && mac=$machine_mac
    if pgrep -u "$uid" -f "$disk_path" >/dev/null 2>&1; then
        say "  A QEMU of $user's has $disk_path open, so it isn't imported. guesthouse-vm stop $name, as $user."
        return 1
    fi
    set -- create "$vmid" --name "$name" --ostype win11 --machine q35 --bios ovmf --cpu host,flags=-nested-virt \
        --cores "$cores" --sockets 1 --memory "$((ram * 1024))" --balloon 0 --vga std,memory=8 --tablet 1 --localtime 0 \
        --efidisk0 "$storage:1,efitype=4m,pre-enrolled-keys=1" --tpmstate0 "$storage:1,version=v2.0" \
        --sata0 "$storage:0,import-from=$disk_path,discard=on,ssd=1" --boot order=sata0 --onboot 0 \
        --description "$(vm_notes)"
    case $network in
        nat) set -- "$@" --args "$(net_words)" ;;
        bridge) set -- "$@" --net0 "e1000e=$mac,bridge=$bridge" ;;
    esac
    run qm "$@"
}

do_setup_vm() {
    run sh "$SETUP_VM" --user "$user" "$vmid" "$name"
}

do_start() {
    run qm start "$vmid" && return 0
    # A start that ends before QEMU does leaves the daemon and its memory files, as nothing runs post-stop.
    say "  If the hookscript started the daemon, systemctl stop guesthouse-daemon-$vmid stops it, or the next qm start $vmid does."
    return 1
}

# After the plan: stops at a dry run, and asks unless --yes. 0 to go ahead.
vm_go_ahead() {
    if [ -n "$dry_run" ]; then
        say ""
        say "That was a dry run, so nothing was changed."
        return 1
    fi
    [ -z "$yes" ] || return 0
    printf 'Go ahead? Type yes: '
    answer=''
    IFS= read -r answer </dev/tty || answer=''
    case $answer in
        y | Y | yes | Yes | YES) return 0 ;;
    esac
    say "Stopped. Nothing was changed."
    return 1
}

# The plan's steps in order, each logged with how to undo it, as host's. It stops at the first that fails.
vm_carry_out() {
    log "vm new $name for $user: start"
    # Each step's programs get no input, so none of them reads the plan.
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
    log "vm new $name for $user: done"
}

# How to get in, said at the end.
say_access() {
    say "VM $vmid, $name, is the Windows of $user's machine $name, with the GPU."
    say "Proxmox's console goes black once Windows is up, as it draws on Guesthouse's display."
    case $network in
        nat)
            say "Remote Desktop: 127.0.0.1:$rdp_port on this host. From another PC, ssh -L $rdp_port:127.0.0.1:$rdp_port root@THIS-HOST first, then 127.0.0.1:$rdp_port there."
            [ -z "$agent_port" ] || say "Guesthouse's agent in Windows: 127.0.0.1:$agent_port on this host, with the token in $machine_dir." ;;
        bridge)
            say "It's on $bridge with an address of its own. Windows lets Remote Desktop in only from 10.0.2.2, Guesthouse's own network, so it's shut from the LAN until a rule in Windows lets it in." ;;
    esac
    say "Account gpupv. Its password is in $machine_dir/windows-password."
    say "Whether the GPU works, Windows' Device Manager says: AMD's card under Display adapters, with no mark."
    say "The machine $name stays in Guesthouse, off. Don't start it while VM $vmid runs, as it's the same Windows."
}

vm_new() {
    name='' vmid='' user=guesthouse iso='' driver='' card='' cores=4 ram='' disk=64 storage=local-lvm network=nat
    rdp_port='' agent_port='' bridge=vmbr0 part='' dry_run='' yes='' pool_ok=''
    case ${1:-} in
        '' | -*) die "vm new takes the machine's name first." ;;
    esac
    name=$1
    shift
    while [ $# -gt 0 ]; do
        case $1 in
            --vmid | --user | --iso | --amd-driver | --card | --cores | --ram | --disk | --storage | --network | --rdp-port | --agent-port | --bridge)
                [ $# -gt 1 ] || die "$1 takes a value."
                case $1 in
                    --vmid) vmid=$2 ;;
                    --user) user=$2 ;;
                    --iso) iso=$2 ;;
                    --amd-driver) driver=$2 ;;
                    --card) card=$2 ;;
                    --cores) cores=$2 ;;
                    --ram) ram=$2 ;;
                    --disk) disk=$2 ;;
                    --storage) storage=$2 ;;
                    --network) network=$2 ;;
                    --rdp-port) rdp_port=$2 ;;
                    --agent-port) agent_port=$2 ;;
                    --bridge) bridge=$2 ;;
                esac
                shift 2 ;;
            --prepare) part=prepare && shift ;;
            --finish) part=finish && shift ;;
            --pool-full-ok) pool_ok=1 && shift ;;
            --dry-run) dry_run=1 && shift ;;
            --yes) yes=1 && shift ;;
            *) die "vm new has no option $1." ;;
        esac
    done
    printf '%s\n' "$name" | grep -Eqx '[A-Za-z0-9][A-Za-z0-9_.-]{0,39}' || die "$name isn't a name for a machine: letters, digits and _ . -"
    printf '%s\n' "$user" | grep -Eqx '[a-z_][a-z0-9_-]{0,31}' && [ "$user" != root ] || die "$user isn't an ordinary user's name."
    [ -n "$vmid" ] || die "vm new takes --vmid, the new VM's ID."
    for number in "vmid $vmid" "cores $cores" "ram ${ram:-1}" "disk $disk" "rdp-port ${rdp_port:-1}" "agent-port ${agent_port:-1}"; do
        case ${number#* } in
            '' | *[!0-9]*) die "--${number% *} takes a number, not ${number#* }." ;;
        esac
    done
    [ "$vmid" -ge 100 ] || die "--vmid takes the VM's ID, 100 or more."
    case $network in
        nat | bridge) ;;
        *) die "--network is nat or bridge, not $network." ;;
    esac
    printf '%s\n' "$storage$bridge" | grep -Eqx '[A-Za-z0-9_.-]+' || die "--storage and --bridge take a name."
    [ -n "$ROOT" ] || [ "$(id -u)" = 0 ] || die "this runs as root, on the Proxmox host."
    vm_guards
    uid=$(user_uid "$user")
    home=$(user_home "$user")
    if [ -z "$uid" ]; then
        [ -n "$dry_run" ] || die "there's no user $user. $SELF host --user $user makes one."
        home=/home/$user
        host_note "There's no user $user yet. host --user $user makes it, before this."
    fi
    program=$home/.local/lib/guesthouse/current
    [ -x "$(file "$program/guesthouse-vm")" ] || program=$PACKAGE_PROGRAM
    if [ -n "$uid" ] && [ ! -x "$(file "$program/guesthouse-vm")" ]; then
        [ -n "$dry_run" ] || die "$user has no Guesthouse. $SELF host --user $user puts it in."
        host_note "$user has no Guesthouse yet. host --user $user puts it in, before this."
    fi
    machine_dir=$home/$MACHINES_FOLDER/$name
    made='' installed=''
    if [ -f "$(file "$machine_dir/machine.json")" ]; then
        made=1
        [ "$(machine_value installing)" = true ] || installed=1
        # The machine's own cores and RAM, so the VM gets what Guesthouse installed with.
        cores=$(machine_value cores)
        ram=$(machine_value ram_gib)
        case $cores$ram in
            '' | *[!0-9]*) die "the machine's machine.json has cores ${cores:-?} and ram_gib ${ram:-?}, which this can't read." ;;
        esac
    fi
    spare=$(($(mib_of MemAvailable) - RESERVE_MIB))
    if [ -z "$ram" ]; then
        # As much as the host can spare now, beside its reserve, and no more than RAM_GIB.
        ram=$((spare / 1024))
        [ "$ram" -le "$RAM_GIB" ] || ram=$RAM_GIB
        [ "$ram" -ge 4 ] || die "this host has $((spare / 1024)) GiB of RAM to spare now, beside 2 GiB for itself, and Windows needs 4 at least. Name the RAM with --ram, and make room for it before the VM starts."
    fi
    disk_path=$(machine_value disk)
    disk_path=${disk_path:-$machine_dir/disk.qcow2}
    printf '%s\n' "$disk_path" | grep -Eqx '(/[A-Za-z0-9_.+-]+)+' || die "the machine's disk, $disk_path, has a path this can't pass on."
    mac=$(machine_value mac)
    printf '%s\n' "$mac" | grep -Eqx '([0-9a-f]{2}:){5}[0-9a-f]{2}' || mac=$(printf '52:54:00:9e:%02x:%02x' $((vmid / 256 % 256)) $((vmid % 256)))
    [ -n "$rdp_port" ] || rdp_port=$(free_rdp_port)

    conf=$(file "/etc/pve/qemu-server/$vmid.conf")
    vm_made='' vm_set_up='' vm_running=''
    if [ -f "$conf" ]; then
        grep -q "guesthouse-pve from the machine $name of $user" "$conf" ||
            die "VM $vmid is there already, and wasn't made from the machine $name. Name another with --vmid."
        vm_made=1
        case $(vm_line hookscript "$(vm_config "$conf")") in
            "$SNIPPETS_STORAGE:snippets/guesthouse.sh" | "$SNIPPETS_STORAGE:snippets/guesthouse-pve.sh") vm_set_up=1 ;;
        esac
        [ "$(qm status "$vmid" 2>/dev/null)" != "status: running" ] || vm_running=1
    fi

    if [ "$part" != finish ] && [ -z "$made" ]; then
        [ -n "$iso" ] && [ -n "$driver" ] || die "making the machine takes --iso and --amd-driver."
        [ -f "$(file "$iso")" ] || die "there's no $iso."
        [ -f "$(file "$driver")" ] || die "there's no $driver."
        [ -n "$card" ] || die "making the machine takes --card, the AMD card's PCI address."
        [ -d "$(file "/sys/bus/pci/devices/$card")" ] || die "there's no card at $card."
        if ! can_read "$iso"; then
            step copy_iso "Copy $iso ($(du -h "$(file "$iso")" | cut -f1)) to $home/$WORK_FOLDER, as $user can't read it where it is. Guesthouse reads it from there, and the copy goes once Windows is installed." "rm $home/$WORK_FOLDER/${iso##*/}"
        fi
        if ! can_read "$driver"; then
            step copy_driver "Copy $driver ($(du -h "$(file "$driver")" | cut -f1)) to $home/$WORK_FOLDER, as $user can't read it where it is. It's unpacked from there, never run, and the copy goes once it is." "rm $home/$WORK_FOLDER/${driver##*/}"
        fi
        recipe=$(file "$home/.config/guesthouse/recipes/$SATA_RECIPE.toml")
        [ -f "$recipe" ] && [ "$(cat "$recipe")" = "$SATA_RECIPE_TEXT" ] ||
            step recipe "Write $home/.config/guesthouse/recipes/$SATA_RECIPE.toml, as $user: a recipe whose one step lets Windows start from the SATA disk of the Proxmox VM, as Guesthouse installs it on NVMe." \
                "rm $home/.config/guesthouse/recipes/$SATA_RECIPE.toml"
        [ "$((ram * 1024))" -le "$spare" ] ||
            host_note "This host has $((spare / 1024)) GiB of RAM to spare now, beside 2 GiB for itself, and the VM takes $ram GiB whole at each start. Its hookscript won't start it until that's free."
        step machine "As $user: guesthouse-vm new $name --iso ${iso##*/} --kind windows --amd-card $card --amd-driver ${driver##*/} --cores $cores --ram $ram --disk $disk --remote-desktop on --set-up-for $SATA_RECIPE --yes. It unpacks AMD's driver and makes the disk in $machine_dir." \
            "as $user: guesthouse-vm remove $name --yes"
    elif [ "$part" = prepare ]; then
        host_note "The machine $name of $user is made already."
    fi

    if [ "$part" != prepare ]; then
        if [ -z "$made" ] && [ "$part" = finish ] && [ -z "$dry_run" ]; then
            die "there's no machine $name of $user yet. vm new $name --prepare makes it."
        fi
        if [ -z "$installed" ]; then
            case ,$(cat "$(file /sys/kernel/security/lsm)" 2>/dev/null), in
                *,landlock,*) ;;
                *) host_by_hand "Landlock doesn't run yet, and Guesthouse installs Windows in its jail. Reboot the host first, then run this again." ;;
            esac
        fi
        if [ -z "$vm_set_up" ]; then
            # setup-vm.sh puts the hookscript there, and would stop at the end without it.
            content=$(storage_content)
            case ,$content, in
                ,none,) host_by_hand "There's no storage $SNIPPETS_STORAGE for the hookscript, which setup-vm.sh puts there as a snippet." ;;
                ,-,) host_by_hand "Storage $SNIPPETS_STORAGE has no content line in /etc/pve/storage.cfg. Add snippets to what it holds, in Datacenter, Storage." ;;
                *,snippets,*) ;;
                *) step snippets "Let storage $SNIPPETS_STORAGE hold snippets as well as $content: pvesm set $SNIPPETS_STORAGE --content $content,snippets. The hookscript goes there." \
                    "pvesm set $SNIPPETS_STORAGE --content $content" ;;
            esac
        fi
        # The card is shared, so they don't stop this. The hookscript checks the RAM at each start.
        running=$(gpu_vms_running)
        [ -z "$running" ] || host_note "VM$running runs with the GPU now. The install and the VM share the card with it."
        if [ -z "$vm_made" ]; then
            used=$(pool_used)
            [ -n "$used" ] && host_note "$storage is $used % used. The disk takes up to $disk GiB there."
            if [ "${used:-0}" -ge 85 ] && [ -z "$pool_ok" ]; then
                host_by_hand "$storage is $used % used, 85 % or more. Make room, or say --pool-full-ok."
            fi
        fi
        [ -n "$installed" ] ||
            step install "As $user: guesthouse-vm install $name. Windows installs by itself, in about 10 minutes, then starts once more for the recipe's step." \
                "as $user: guesthouse-vm remove $name --yes"
        if [ -z "$vm_made" ]; then
            step stop_machine "Once the recipe's step has said it's done: as $user, guesthouse-vm stop $name, so Windows shuts down cleanly with nothing booting in between. The machine stays in Guesthouse, off." \
                "as $user: guesthouse-vm start $name, never while the VM runs"
            case $network in
                nat)
                    net="QEMU's own network, as Guesthouse has it, with Remote Desktop at 127.0.0.1:$rdp_port on this host"
                    [ -z "$agent_port" ] || net="$net, and Guesthouse's agent at 127.0.0.1:$agent_port" ;;
                bridge) net="a network card on $bridge, where Remote Desktop is shut until a rule in Windows lets it in" ;;
            esac
            step create "qm create $vmid --name $name: Windows 11, OVMF with Microsoft's keys, q35, cpu host, $cores cores, $ram GiB, balloon 0, onboot 0, a new EFI disk and TPM, $net, and the machine's disk imported from $disk_path to $storage as sata0. Its notes say it needs Guesthouse." \
                "qm destroy $vmid --purge"
        fi
        [ -n "$vm_set_up" ] ||
            step setup_vm "setup-vm.sh --user $user $vmid $name: the GPU's words and the agent's serial controller in args, memory and balloon, the hookscript in $SNIPPETS_STORAGE's snippets, and /etc/guesthouse/proxmox/$vmid.conf." \
                "qm set $vmid --delete args,hookscript, then rm /etc/guesthouse/proxmox/$vmid.conf"
        [ -n "$vm_running" ] || step start "qm start $vmid." "qm shutdown $vmid"
    fi

    print_plan
    if [ -n "$by_hand" ]; then
        [ -n "$dry_run" ] && [ -n "$plan" ] && say "That was a dry run, so nothing was changed." && return 2
        say "So nothing is done now."
        return 1
    fi
    if [ -z "$plan" ] && [ "$part" = prepare ]; then
        say "Nothing to do: the machine $name of $user is made."
        return 0
    fi
    if [ -z "$plan" ]; then
        say "Nothing to do: VM $vmid is made from the machine $name, and runs."
        say ""
        say_access
        return 0
    fi
    vm_go_ahead || return 2
    vm_carry_out || return 1
    say ""
    if [ "$part" = prepare ]; then
        say "Done. The machine $name is made. vm new $name --finish installs Windows and makes VM $vmid."
        return 0
    fi
    say "Done."
    say_access
}

vm() {
    case ${1:-} in
        new) shift && vm_new "$@" ;;
        *) die "vm takes new, for now." ;;
    esac
}
