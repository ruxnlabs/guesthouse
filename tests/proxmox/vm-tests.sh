#!/bin/bash
# The tests of packaging/proxmox/guesthouse-pve.sh vm new. run.sh reads this file in and runs them with its
# own, on the same made-up hosts. It isn't run on its own.
# shellcheck disable=SC2154

run_vm() {
    status=0
    PATH="$T/bin:$PATH" GUESTHOUSE_PVE_ROOT="$T/root" GUESTHOUSE_PVE_SETUP_VM="$T/bin/setup-vm.sh" \
        "$SHELL_UNDER_TEST" "$SCRIPT" vm new "$@" >"$T/said" 2>&1 </dev/null || status=$?
}

# Guesthouse's guesthouse-vm for alice, and qm, pvesm, pgrep, runuser, chown and setup-vm.sh, each writing
# to calls. guesthouse-vm writes machine.json and recipe-result.json as Guesthouse does, pretty-printed.
make_vm_stand_ins() {
    b=$T/bin
    machines=$R/home/alice/.local/share/guesthouse/machines
    mkdir -p "$R/var/log" "$R/srv/iso"
    printf '{\n  "state": "done"\n}\n' >"$S/recipe-outcome"
    echo 73 >"$S/pool"
    : >"$S/running"
    : >"$S/unreadable"
    echo iso >"$R/srv/iso/win.iso"
    echo exe >"$R/srv/iso/amd.exe"
    printf 'dir: local\n\tpath /var/lib/vz\n\tcontent iso,vztmpl,backup,snippets\n\nlvmthin: local-lvm\n\tthinpool data\n\tvgname pve\n\tcontent rootdir,images\n' \
        >"$R/etc/pve/storage.cfg"
    cat >"$S/guesthouse-vm" <<EOF
#!/bin/sh
echo "guesthouse-vm \$*" >>"$T/calls"
m=$machines/\$2
case \$1 in
    new)
        title=\$2
        base=\$(printf '%s' "\$title" | tr '[:upper:]' '[:lower:]' | sed -E 's/[^a-z0-9]+/-/g; s/-$//')
        id=\$base count=1
        while [ -e "$machines/\$id" ] || [ -L "$machines/\$id" ] ||
              [ -e "$machines/.duplicating/\$id" ] || [ -L "$machines/.duplicating/\$id" ]; do
            count=\$((count + 1)); id=\$base-\$count
        done
        m=$machines/\$id
        cores=0 ram=0 iso='' card=''
        while [ \$# -gt 0 ]; do
            case \$1 in --amd-card) card=\$2 ;; --cores) cores=\$2 ;; --ram) ram=\$2 ;; --iso) iso=\$2 ;; esac
            shift
        done
        mkdir -p "\$m"
        printf '{\n  "id": "%s",\n  "name": "%s",\n  "disk": "/home/alice/.local/share/guesthouse/machines/%s/disk.qcow2",\n  "cores": %s,\n  "ram_gib": %s,\n  "iso": "%s",\n  "amd_gpu": "%s",\n  "installing": true,\n  "mac": "52:54:00:12:34:56"\n}\n' \
            "\${m##*/}" "\$title" "\${m##*/}" "\$cores" "\$ram" "\$iso" "\$card" >"\$m/machine.json" ;;
    install)
        # Guesthouse accepts either an ID or a display name for install.
        if [ ! -f "\$m/machine.json" ]; then
            for record in "$machines"/*/machine.json; do
                if grep -Fxiq -- "  \\"name\\": \\"\$2\\"," "\$record" 2>/dev/null; then
                    m=\${record%/machine.json}
                    break
                fi
            done
        fi
        sed -i -e 's/"installing": true/"installing": false/' -e 's/"iso": ".*"/"iso": ""/' "\$m/machine.json"
        cp "$S/recipe-outcome" "\$m/recipe-result.json" ;;
esac
EOF
    cat >"$b/qm" <<EOF
#!/bin/sh
case \$1 in
    status) grep -qx "\$2" "$S/running" && echo "status: running" || echo "status: stopped"; exit 0 ;;
esac
echo "qm \$*" >>"$T/calls"
case \$1 in
    create)
        id=\$2
        conf=$R/etc/pve/qemu-server/\$id.conf
        : >"\$conf"
        while [ \$# -gt 0 ]; do
            case \$1 in
                --description) printf '%s\n' "\$2" | sed 's/^/#/' >>"\$conf" ;;
                --args) echo "args: \$2" >>"\$conf" ;;
                --name) echo "name: \$2" >>"\$conf" ;;
            esac
            shift
        done ;;
    start) [ ! -e "$S/start-fails" ] || exit 1; echo "\$2" >>"$S/running" ;;
esac
EOF
    cat >"$b/setup-vm.sh" <<EOF
#!/bin/sh
echo "setup-vm.sh \$*" >>"$T/calls"
# --user USER VMID MACHINE
vmid=\$3
echo "hookscript: local:snippets/guesthouse.sh" >>"$R/etc/pve/qemu-server/\$vmid.conf"
EOF
    # pvesm status: the pool; pvesm set STORAGE --content LIST: the content line in storage.cfg.
    cat >"$b/pvesm" <<EOF
#!/bin/sh
case \$1 in
    status) printf 'Name Type Status Total Used Available %%%%\nlocal-lvm lvmthin active 100 70 30 %s%%%%\n' "\$(cat "$S/pool")" ;;
    set)
        echo "pvesm \$*" >>"$T/calls"
        sed -i "/^dir: \$2\$/,/^\$/ s/^\tcontent .*/\tcontent \$4/" "$R/etc/pve/storage.cfg" ;;
esac
EOF
    # disk-open: QEMU has the disk open; disk-open-for: it has for that many more looks.
    cat >"$b/pgrep" <<EOF
#!/bin/sh
[ ! -e "$S/disk-open" ] || exit 0
n=\$(cat "$S/disk-open-for" 2>/dev/null || echo 0)
[ "\$n" -gt 0 ] || exit 1
echo \$((n - 1)) >"$S/disk-open-for"
EOF
    # runuser -u USER -- COMMAND...: as this user, but test -r of a file in state/unreadable fails.
    cat >"$b/runuser" <<EOF
#!/bin/sh
shift 3
if [ "\$1" = test ] && [ "\$2" = -r ] && grep -qxF -- "\$3" "$S/unreadable"; then
    exit 1
fi
exec "\$@"
EOF
    printf '#!/bin/sh\necho "chown $*" >>"%s"\n' "$T/calls" >"$b/chown"
    mkdir -p "$R/usr/bin"
    cat >"$R/usr/bin/qemu-img" <<EOF
#!/bin/sh
echo "qemu-img \$*" >>"$T/calls"
[ ! -f "$S/image-error" ]
EOF
    chmod +x "$R/usr/bin/qemu-img"
    chmod +x "$b"/* "$S/guesthouse-vm"
    cp "$S/guesthouse-vm" "$R/home/alice/.local/lib/guesthouse/0.10.0/guesthouse-vm"
}

vm_args() {
    printf '%s\n' win --vmid 145 --user alice --iso /srv/iso/win.iso --amd-driver /srv/iso/amd.exe --card 0000:c4:00.0 --cores 4 --ram 6 --disk 64
}

test_vm_new_prepare_makes_the_machine_and_copies_what_the_user_cant_read() {
    make_vm_stand_ins
    echo "$R/srv/iso/win.iso" >"$S/unreadable"
    stage=$R/home/alice/guesthouse-pve/win-145
    mkdir -p "$stage"
    echo keep >"$S/old-target"
    ln -s "$S/old-target" "$stage/windows.iso"
    mapfile -t args < <(vm_args)
    run_vm "${args[@]}" --prepare --yes
    exit_was 0
    said "Copy /srv/iso/win.iso"
    not_said "Copy /srv/iso/amd.exe"
    staged_iso=$(sed -n 's/.*"iso": "\([^"]*\)".*/\1/p' "$machines/win/machine.json")
    [[ "$staged_iso" == /home/alice/guesthouse-pve/win-145/*.iso ]] || fail "unexpected ISO copy: $staged_iso"
    cmp "$R$staged_iso" "$R/srv/iso/win.iso" || fail "the ISO wasn't copied"
    [ "$(cat "$S/old-target")" = keep ] && [ -L "$stage/windows.iso" ] || fail "an old copy target changed"
    grep -q 'storahci' "$R/home/alice/.config/guesthouse/recipes/proxmox-sata.toml" || fail "no recipe"
    called "guesthouse-vm new win --iso $staged_iso --kind windows --amd-card 0000:c4:00.0 --amd-driver /srv/iso/amd.exe --cores 4 --ram 6 --disk 64 --remote-desktop on --set-up-for proxmox-sata --yes"
    said "Done. The machine win is made."
    not_called "guesthouse-vm install"
    not_called "qm "
}

test_vm_new_finish_installs_and_makes_the_vm_on_nat() {
    make_vm_stand_ins
    printf '%s\n' "$R/srv/iso/win.iso" "$R/srv/iso/amd.exe" >"$S/unreadable"
    mapfile -t args < <(vm_args)
    run_vm "${args[@]}" --prepare --yes
    staged_iso=$(sed -n 's/.*"iso": "\([^"]*\)".*/\1/p' "$machines/win/machine.json")
    [ -f "$R$staged_iso" ] || fail "the ISO's copy went before the install"
    ! compgen -G "$R/home/alice/guesthouse-pve/win-145/*.exe" >/dev/null || fail "the driver's copy stayed"
    : >"$T/calls"
    echo keep >"$R/home/alice/other.qcow2"
    import_copy=/home/alice/other.qcow2 run_vm win --vmid 145 --user alice --agent-port 18775 --finish --yes
    exit_was 0
    [ -f "$R/home/alice/other.qcow2" ] || fail "a file not made for this import was removed"
    called "guesthouse-vm install win"
    called "guesthouse-vm stop win"
    called "--cores 4 --sockets 1 --memory 6144 --balloon 0"
    called "qemu-img info -f qcow2"
    called "--sata0 local-lvm:0,import-from=/home/alice/.local/share/guesthouse/machines/win/disk.qcow2,discard=on,ssd=1"
    called "--onboot 0"
    called "--args -netdev user,id=ghnat,hostfwd=tcp:127.0.0.1:3389-:3389,hostfwd=tcp:127.0.0.1:18775-:8765 -device e1000e,netdev=ghnat,mac=52:54:00:12:34:56,bus=pcie.0,addr=0x7"
    called "setup-vm.sh --user alice 145 win"
    called "qm start 145"
    not_called "pvesm set"
    [ ! -e "$R$staged_iso" ] || fail "the ISO's copy stayed"
    grep -q '^#Made by guesthouse-pve from the machine win of alice' "$R/etc/pve/qemu-server/145.conf" || fail "no notes"
    said "Remote Desktop: 127.0.0.1:3389 on this host."
    said "Guesthouse's agent in Windows: 127.0.0.1:18775 on this host"
    said "Its password is in /home/alice/.local/share/guesthouse/machines/win/windows-password."
    grep -q "vm new win for alice: done" "$R/var/log/guesthouse-pve.log" || fail "the log has no end"
}

test_vm_new_on_a_bridge_has_no_forwards_and_says_remote_desktop_is_shut() {
    make_vm_stand_ins
    mapfile -t args < <(vm_args)
    run_vm "${args[@]}" --network bridge --bridge vmbr1 --yes
    exit_was 0
    called "--net0 e1000e=52:54:00:12:34:56,bridge=vmbr1"
    not_called "--args"
    said "a network card on vmbr1, where Remote Desktop is shut until a rule in Windows lets it in"
    said "so it's shut from the LAN until a rule in Windows lets it in."
}

test_vm_new_takes_the_next_rdp_port_that_no_vm_forwards() {
    make_vm_stand_ins
    printf 'args: -netdev user,id=ghnat,hostfwd=tcp:127.0.0.1:3389-:3389\n' >"$R/etc/pve/qemu-server/143.conf"
    mapfile -t args < <(vm_args)
    run_vm "${args[@]}" --dry-run
    exit_was 2
    said "with Remote Desktop at 127.0.0.1:3390 on this host"
}

test_vm_new_a_second_run_finds_it_done() {
    make_vm_stand_ins
    mapfile -t args < <(vm_args)
    run_vm "${args[@]}" --yes
    exit_was 0
    : >"$T/calls"
    run_vm "${args[@]}" --yes
    exit_was 0
    said "Nothing to do: VM 145 is made from the machine win, and runs."
    [ ! -s "$T/calls" ] || fail "it ran: $(cat "$T/calls")"
}

test_vm_new_waits_for_qemu_to_end_after_the_stop() {
    make_vm_stand_ins
    echo 3 >"$S/disk-open-for"
    mapfile -t args < <(vm_args)
    run_vm "${args[@]}" --yes
    exit_was 0
    called "qm create 145"
}

test_vm_new_gives_up_when_qemu_keeps_the_disk() {
    make_vm_stand_ins
    echo 9 >"$S/disk-open-for"
    mapfile -t args < <(vm_args)
    GUESTHOUSE_PVE_STOP_WAIT=2 run_vm "${args[@]}" --yes
    exit_was 1
    said "open after 2s, so it isn't imported"
    not_called "qm create"
}

# Guesthouse writes {"state": "failed", "step": ..., "why": ...} for a step that failed.
test_vm_new_goes_on_after_the_install_where_it_stopped() {
    make_vm_stand_ins
    printf '{\n  "state": "failed",\n  "step": "script",\n  "why": "no"\n}\n' >"$S/recipe-outcome"
    mapfile -t args < <(vm_args)
    run_vm "${args[@]}" --yes
    exit_was 1
    said "The recipe's step that lets Windows boot from SATA hasn't said it's done"
    not_called "guesthouse-vm stop"
    not_called "qm create"
    printf '{\n  "state": "done"\n}\n' >"$machines/win/recipe-result.json"
    : >"$T/calls"
    run_vm "${args[@]}" --yes
    exit_was 0
    not_called "guesthouse-vm new"
    not_called "guesthouse-vm install"
    called "qm create 145"
}

# The card is shared: another VM with the GPU running is said, and stops nothing.
test_vm_new_names_a_running_gpu_vm_and_goes_on() {
    make_vm_stand_ins
    echo 101 >"$S/running"
    mapfile -t args < <(vm_args)
    run_vm "${args[@]}" --yes
    exit_was 0
    said "VM 101 runs with the GPU now."
    called "guesthouse-vm install win"
    called "qm start 145"
}

test_vm_new_lets_local_hold_snippets_first() {
    make_vm_stand_ins
    sed -i 's/content iso,vztmpl,backup,snippets/content iso,vztmpl,backup/' "$R/etc/pve/storage.cfg"
    mapfile -t args < <(vm_args)
    run_vm "${args[@]}" --dry-run
    exit_was 2
    said "Let storage local hold snippets as well as iso,vztmpl,backup: pvesm set local --content iso,vztmpl,backup,snippets."
    said "To undo: pvesm set local --content iso,vztmpl,backup."
    run_vm "${args[@]}" --yes
    exit_was 0
    called "pvesm set local --content iso,vztmpl,backup,snippets"
    # Before the install, so a storage without them doesn't stop setup-vm.sh after it.
    [ "$(grep -n 'pvesm set' "$T/calls" | cut -d: -f1)" -lt "$(grep -n 'guesthouse-vm install' "$T/calls" | cut -d: -f1)" ] ||
        fail "the snippets came after the install"
    grep -q 'content iso,vztmpl,backup,snippets' "$R/etc/pve/storage.cfg" || fail "storage.cfg has no snippets"
}

test_vm_new_without_a_local_storage_leaves_it_by_hand() {
    make_vm_stand_ins
    printf 'lvmthin: local-lvm\n\tthinpool data\n\tvgname pve\n\tcontent rootdir,images\n' >"$R/etc/pve/storage.cfg"
    mapfile -t args < <(vm_args)
    run_vm "${args[@]}" --yes
    exit_was 1
    said "There's no storage local for the hookscript"
    [ ! -s "$T/calls" ] || fail "it ran: $(cat "$T/calls")"
}

test_vm_new_asks_for_room_on_a_full_pool() {
    make_vm_stand_ins
    echo 91 >"$S/pool"
    mapfile -t args < <(vm_args)
    run_vm "${args[@]}" --finish --dry-run
    exit_was 2
    said "local-lvm is 91 % used, 85 % or more."
}

# No more RAM than the host can spare beside its 2 GiB, and 8 GiB at most.
test_vm_new_takes_the_ram_the_host_can_spare() {
    make_vm_stand_ins
    run_vm win --vmid 145 --user alice --iso /srv/iso/win.iso --amd-driver /srv/iso/amd.exe --card 0000:c4:00.0 --dry-run
    exit_was 2
    said "--cores 4 --ram 8 --disk 64"
    sed -i 's/^MemAvailable: .*/MemAvailable:    8388608 kB/' "$R/proc/meminfo"
    run_vm win --vmid 145 --user alice --iso /srv/iso/win.iso --amd-driver /srv/iso/amd.exe --card 0000:c4:00.0 --dry-run
    exit_was 2
    said "--cores 4 --ram 6 --disk 64"
    sed -i 's/^MemAvailable: .*/MemAvailable:    5242880 kB/' "$R/proc/meminfo"
    run_vm win --vmid 145 --user alice --iso /srv/iso/win.iso --amd-driver /srv/iso/amd.exe --card 0000:c4:00.0 --dry-run
    exit_was 2
    said "and Windows needs 4 at least"
}

test_vm_new_says_when_the_ram_given_is_more_than_the_host_can_spare() {
    make_vm_stand_ins
    sed -i 's/^MemAvailable: .*/MemAvailable:    8388608 kB/' "$R/proc/meminfo"
    mapfile -t args < <(vm_args)
    args=("${args[@]/6/12}")
    run_vm "${args[@]}" --prepare --dry-run
    exit_was 2
    said "This host has 6 GiB of RAM to spare now"
}

test_vm_new_dry_run_for_a_user_not_made_yet() {
    make_vm_stand_ins
    mapfile -t args < <(vm_args)
    args=("${args[@]/alice/bob}")
    run_vm "${args[@]}" --dry-run
    exit_was 2
    said "There's no user bob yet. host --user bob makes it, before this."
    said "As bob: guesthouse-vm new win"
    said "qm create 145 --name win"
    [ ! -s "$T/calls" ] || fail "it ran: $(cat "$T/calls")"
}

test_vm_new_wont_touch_another_vm_of_that_id() {
    make_vm_stand_ins
    mapfile -t args < <(vm_args)
    args=("${args[@]/145/101}")
    run_vm "${args[@]}" --dry-run
    exit_was 2
    said "VM 101 is there already, and wasn't made from the machine win."
}

test_vm_new_without_landlock_doesnt_install() {
    make_vm_stand_ins
    echo 'lockdown,capability,yama,apparmor' >"$R/sys/kernel/security/lsm"
    mapfile -t args < <(vm_args)
    run_vm "${args[@]}" --prepare --yes
    exit_was 0
    : >"$T/calls"
    run_vm "${args[@]}" --finish --yes
    exit_was 1
    said "Landlock doesn't run yet"
    [ ! -s "$T/calls" ] || fail "it ran: $(cat "$T/calls")"
}

test_vm_new_says_how_to_stop_a_daemon_a_failed_start_left() {
    make_vm_stand_ins
    touch "$S/start-fails"
    mapfile -t args < <(vm_args)
    run_vm "${args[@]}" --yes
    exit_was 1
    said "systemctl stop guesthouse-daemon-145 stops it, or the next qm start 145 does."
}

test_vm_new_resumes_the_suffixed_machine_after_prepare() {
    make_vm_stand_ins
    mkdir -p "$machines/win11-test"
    printf '{"name":"Another VM"}\n' >"$machines/win11-test/machine.json"
    mapfile -t args < <(vm_args)
    args[0]=Win11-Test
    run_vm "${args[@]}" --prepare --yes
    exit_was 0
    : >"$T/calls"
    run_vm Win11-Test --vmid 145 --user alice --finish --yes
    exit_was 0
    not_called "guesthouse-vm new"
    called "guesthouse-vm install win11-test-2"
    called "guesthouse-vm stop win11-test-2"
    called "setup-vm.sh --user alice 145 win11-test-2"
    called "import-from=/home/alice/.local/share/guesthouse/machines/win11-test-2/disk.qcow2"
    said "/machines/win11-test-2/windows-password"
}

test_vm_new_stops_before_touching_two_machines_with_the_same_name() {
    make_vm_stand_ins
    for id in win11-test win11-test-2; do
        mkdir -p "$machines/$id"
        printf '{"name":"Win11-Test"}\n' >"$machines/$id/machine.json"
    done
    run_vm Win11-Test --vmid 145 --user alice --finish --yes
    [ "$status" -ne 0 ] || fail "two machines with the same name were accepted"
    said "Several Guesthouse machines have this name."
    [ ! -s "$T/calls" ] || fail "an ambiguous name ran a command: $(cat "$T/calls")"
}

test_vm_new_passes_only_a_known_qcow2_to_qm_even_when_the_guest_controls_the_raw_header() {
    make_vm_stand_ins
    mapfile -t args < <(vm_args)
    run_vm "${args[@]}" --prepare --yes
    exit_was 0
    sed -i '/"disk":/a\  "disk_format": "raw",' "$machines/win/machine.json"
    : >"$S/image-error"
    run_vm win --vmid 145 --user alice --finish --yes
    exit_was 1
    called "qemu-img convert -f raw -O qcow2"
    not_called "qm create"
    ! compgen -G "$R/home/alice/guesthouse-pve/win-145/import-*.qcow2" >/dev/null || fail "partial copy left"
    rm -f "$S/image-error"
    run_vm win --vmid 145 --user alice --finish --yes
    exit_was 0
    called "import-from=/home/alice/guesthouse-pve/win-145/import-"
    not_called "import-from=/home/alice/.local/share/guesthouse/machines/"
    ! compgen -G "$R/home/alice/guesthouse-pve/win-145/import-*.qcow2" >/dev/null || fail "copy left"
}

test_vm_new_never_guesses_an_unknown_disk_format() {
    make_vm_stand_ins
    mapfile -t args < <(vm_args)
    run_vm "${args[@]}" --prepare --yes
    exit_was 0
    sed -i '/"disk":/a\  "disk_format": "other",' "$machines/win/machine.json"
    run_vm win --vmid 145 --user alice --finish --yes
    exit_was 1
    said "Unknown disk format"
    not_called "qm create"
}
