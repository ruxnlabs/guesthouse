#!/bin/bash
# Card selection and Windows driver installers for vm new, on run.sh's made-up hosts.
# shellcheck disable=SC2154

run_hardware_vm() {
    local pci=$1
    shift
    run_vm win --vmid 145 --user alice --iso /srv/iso/win.iso --card "$pci" "$@"
}

# Look at the arguments received by the Guesthouse stand-in, regardless of option order.
hardware_option() {
    awk -v command="$1" -v option="$2" -v value="$3" '
        $1 == "guesthouse-vm" && $2 == command {
            for (i = 3; i < NF; i++) {
                if ($i == option && $(i + 1) == value) found = 1
            }
        }
        END { exit !found }
    ' "$T/calls" || fail "guesthouse-vm $1 didn't get $2 $3"
}

hardware_snapshot() {
    mkdir "$T/before"
    cp -a "$R" "$S" "$T/before/"
}

hardware_unchanged() {
    [ ! -s "$T/calls" ] || fail "it ran: $(cat "$T/calls")"
    diff -r --no-dereference "$T/before/root" "$R" || fail "the host's files changed"
    diff -r --no-dereference "$T/before/state" "$S" || fail "the stand-ins' state changed"
}

test_vm_hardware_amd_uses_the_selected_card_and_installer() {
    local pci=0000:03:00.0
    make_vm_stand_ins
    rm -r "$R/sys/bus/pci/devices/0000:c4:00.0"
    make_card "$pci" 0x1002 0x73bf amdgpu

    run_hardware_vm "$pci" --driver /srv/iso/amd.exe --prepare --yes
    exit_was 0
    hardware_option new --amd-card "$pci"
    hardware_option new --amd-driver /srv/iso/amd.exe
}

test_vm_hardware_amd_driver_still_works_on_another_card() {
    local pci=0000:0b:00.0
    make_vm_stand_ins
    rm -r "$R/sys/bus/pci/devices/0000:c4:00.0"
    make_card "$pci" 0x1002 0x744c amdgpu

    run_hardware_vm "$pci" --amd-driver /srv/iso/amd.exe --prepare --yes
    exit_was 0
    hardware_option new --amd-card "$pci"
    hardware_option new --amd-driver /srv/iso/amd.exe
}

test_vm_hardware_nvidia_sets_up_the_named_card_before_making_the_guest() {
    local pci=0000:07:00.0
    make_vm_stand_ins
    rm -r "$R/sys/bus/pci/devices/0000:c4:00.0"
    make_card 0000:01:00.0 0x10de 0x2684 nvidia
    make_card "$pci" 0x10de 0x2208 nvidia
    echo exe >"$R/srv/iso/nvidia.exe"

    run_hardware_vm "$pci" --driver /srv/iso/nvidia.exe --prepare --yes
    exit_was 0
    hardware_option setup --card "$pci"
    hardware_option setup --driver /srv/iso/nvidia.exe
    hardware_option new --amd-card "$pci"
    not_called ' --amd-driver '
    not_called ' --intel-driver '
    [ "$(awk '$1 == "guesthouse-vm" && ($2 == "setup" || $2 == "new") { print $2 }' "$T/calls")" = $'setup\nnew' ] ||
        fail "NVIDIA setup must precede making the machine"
}

test_vm_hardware_intel_uses_its_own_installer() {
    local pci=0000:04:00.0
    make_vm_stand_ins
    rm -r "$R/sys/bus/pci/devices/0000:c4:00.0"
    make_card "$pci" 0x8086 0xe20b xe
    echo exe >"$R/srv/iso/intel.exe"

    run_hardware_vm "$pci" --driver /srv/iso/intel.exe --prepare --yes
    exit_was 0
    hardware_option new --amd-card "$pci"
    hardware_option new --intel-driver /srv/iso/intel.exe
    not_called ' --amd-driver '
}

test_vm_hardware_mixed_cards_use_the_selected_vendor_and_address() {
    local pci=0000:d4:00.0
    make_vm_stand_ins
    make_card 0000:01:00.0 0x10de 0x2208 nvidia
    make_card "$pci" 0x8086 0xe20b xe
    echo exe >"$R/srv/iso/intel.exe"

    run_hardware_vm "$pci" --driver /srv/iso/intel.exe --prepare --yes
    exit_was 0
    hardware_option new --amd-card "$pci"
    hardware_option new --intel-driver /srv/iso/intel.exe
    not_called 'guesthouse-vm setup '
    not_called ' --amd-driver '
}

test_vm_hardware_refuses_the_named_vfio_card_even_with_a_usable_card() {
    local pci=0000:0b:00.0
    make_vm_stand_ins
    make_card "$pci" 0x1002 0x744c vfio-pci
    hardware_snapshot

    run_hardware_vm "$pci" --amd-driver /srv/iso/amd.exe --prepare --yes
    [ "$status" -ne 0 ] || fail "vm new accepted a card bound to vfio-pci"
    hardware_unchanged
}

test_vm_hardware_dry_run_changes_nothing_even_with_yes() {
    local pci=0000:07:00.0
    make_vm_stand_ins
    make_card "$pci" 0x10de 0x2208 nvidia
    echo exe >"$R/srv/iso/nvidia.exe"
    printf '%s\n' "$R/srv/iso/win.iso" "$R/srv/iso/nvidia.exe" >"$S/unreadable"
    sed -i 's/,snippets//' "$R/etc/pve/storage.cfg"
    hardware_snapshot

    run_hardware_vm "$pci" --driver /srv/iso/nvidia.exe --dry-run --yes
    exit_was 2
    # A rejected option would also return 2. Check the planned inputs without matching the wording.
    said "$pci"
    said nvidia.exe
    hardware_unchanged
}
