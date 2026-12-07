#!/bin/bash
# The tests of packaging/proxmox/guesthouse-pve.sh host. run.sh reads this file in and runs them with its
# own, on the same made-up hosts. It isn't run on its own.
# shellcheck disable=SC2154

test_host_on_a_host_that_has_run_does_nothing() {
    run_host --user alice --yes
    exit_was 0
    said "alice has Guesthouse from install.sh"
    said "Nothing to do: the host has what host sets up."
    [ ! -s "$T/calls" ] || fail "it ran: $(cat "$T/calls")"
}

test_host_plans_a_fresh_host_in_a_dry_run_and_changes_nothing() {
    make_fresh_host
    before=$(cd "$T" && find root state -exec stat -c '%n %s %Y %a' {} + | sort | sha256sum)
    run_host --dry-run
    exit_was 2
    said " 1. Make the user guesthouse, with a home folder."
    said " 2. Put guesthouse in the groups kvm,render."
    said " 3. Turn lingering on for guesthouse"
    said " 4. Put Guesthouse's signing key, 80BE19F31995110352B875E22425E7C41C3ACA45"
    said " 5. Add Guesthouse's repository"
    said " 6. apt-get update, then apt-get install --no-remove --no-install-recommends guesthouse"
    said " 7. Put lsm=landlock,lockdown,yama,apparmor on the kernel's line in /etc/default/grub"
    said "To undo: userdel --remove guesthouse."
    said "That was a dry run, so nothing was changed."
    after=$(cd "$T" && find root state -exec stat -c '%n %s %Y %a' {} + | sort | sha256sum)
    [ "$before" = "$after" ] || fail "the host's files changed"
    [ ! -s "$T/calls" ] || fail "it ran: $(cat "$T/calls")"
}

test_host_sets_a_fresh_host_up_and_a_second_run_does_nothing() {
    make_fresh_host
    run_host --yes
    exit_was 0
    called "useradd --create-home --shell /bin/bash -- guesthouse"
    called "usermod -aG kvm,render -- guesthouse"
    called "loginctl enable-linger guesthouse"
    called "curl -fsSL --proto =https -o $R/etc/apt/keyrings/ruxn-pkg.gpg.new https://pkg.ruxn.com/ruxn-pkg.gpg"
    called "apt-get update"
    grep -qxF "apt-get -s install --no-remove --no-install-recommends guesthouse" "$T/dry-runs" || fail "no dry run of apt"
    called "apt-get install -y --no-remove --no-install-recommends guesthouse"
    called "update-grub"
    not_called "proxmox-boot-tool"
    grep -qx 'GRUB_CMDLINE_LINUX_DEFAULT="quiet lsm=landlock,lockdown,yama,apparmor"' "$R/etc/default/grub" ||
        fail "GRUB's line is $(grep CMDLINE_LINUX_DEFAULT "$R/etc/default/grub")"
    grep -qx 'GRUB_CMDLINE_LINUX_DEFAULT="quiet"' "$R/etc/default/grub.guesthouse-pve" || fail "the old GRUB file isn't kept"
    grep -qx 'URIs: https://pkg.ruxn.com/guesthouse/apt' "$R/etc/apt/sources.list.d/guesthouse.sources" || fail "no sources"
    [ -f "$R/etc/apt/keyrings/ruxn-pkg.gpg" ] || fail "no key"
    [ ! -e "$R/etc/apt/keyrings/ruxn-pkg.gpg.new" ] || fail "the new key's file is left"
    grep -q 'landlock: done. To undo:' "$R/var/log/guesthouse-pve.log" || fail "the log lacks the steps"
    said "Reboot the host for Landlock"
    : >"$T/calls"
    run_host --yes
    exit_was 0
    said "Landlock is on the kernel's line in /etc/default/grub already. It counts from the next boot."
    said "Guesthouse's package is installed, 0.11.0-1."
    said "Nothing to do"
    [ ! -s "$T/calls" ] || fail "the second run ran: $(cat "$T/calls")"
}

test_host_on_systemd_boot_puts_landlock_in_place_of_the_old_lsm() {
    echo 'lockdown,capability,yama,apparmor' >"$R/sys/kernel/security/lsm"
    mkdir -p "$R/etc/kernel" "$R/sys/firmware/efi" "$R/var/log"
    echo 1234-ABCD >"$R/etc/kernel/proxmox-boot-uuids"
    echo 'root=ZFS=rpool/ROOT/pve-1 boot=zfs lsm=lockdown,yama,apparmor' >"$R/etc/kernel/cmdline"
    run_host --user alice --yes
    exit_was 0
    called "proxmox-boot-tool refresh"
    grep -qx 'root=ZFS=rpool/ROOT/pve-1 boot=zfs lsm=landlock,lockdown,yama,apparmor' "$R/etc/kernel/cmdline" ||
        fail "the line is $(cat "$R/etc/kernel/cmdline")"
}

test_host_leaves_a_grub_line_with_a_comment_after_it_to_be_done_by_hand() {
    make_fresh_host
    printf 'GRUB_DEFAULT=0\nGRUB_CMDLINE_LINUX_DEFAULT="quiet" # mine\n' >"$R/etc/default/grub"
    cp -p "$R/etc/default/grub" "$T/grub-before"
    run_host --yes
    exit_was 1
    said "Left to do by hand:"
    said "doesn't have its GRUB_CMDLINE_LINUX_DEFAULT as one plain"
    not_called update-grub
    cmp -s "$R/etc/default/grub" "$T/grub-before" || fail "GRUB's file changed"
    called "apt-get install -y --no-remove --no-install-recommends guesthouse"
}

test_host_leaves_a_grub_line_over_two_lines_to_be_done_by_hand() {
    make_fresh_host
    printf 'GRUB_CMDLINE_LINUX_DEFAULT="quiet\n iommu=pt"\n' >"$R/etc/default/grub"
    run_host --dry-run
    exit_was 2
    said "Left to do by hand:"
    not_said "on the kernel's line in /etc/default/grub, in place of"
}

test_host_leaves_grub_d_to_be_done_by_hand() {
    make_fresh_host
    mkdir -p "$R/etc/default/grub.d"
    # shellcheck disable=SC2016 # GRUB's own variable, as such a file has it
    echo 'GRUB_CMDLINE_LINUX_DEFAULT="$GRUB_CMDLINE_LINUX_DEFAULT iommu=pt"' >"$R/etc/default/grub.d/iommu.cfg"
    run_host --dry-run
    said "/etc/default/grub.d/iommu.cfg sets GRUB_CMDLINE_LINUX_DEFAULT too"
}

test_host_counts_only_landlock_in_lsm() {
    make_fresh_host
    printf 'GRUB_CMDLINE_LINUX_DEFAULT="quiet lsm=apparmor foo.landlock=1"\n' >"$R/etc/default/grub"
    run_host --yes
    exit_was 0
    called update-grub
    grep -qx 'GRUB_CMDLINE_LINUX_DEFAULT="quiet foo.landlock=1 lsm=landlock,lockdown,yama,apparmor"' "$R/etc/default/grub" ||
        fail "GRUB's line is $(cat "$R/etc/default/grub")"
}

test_host_puts_the_old_line_back_when_the_boot_loader_cant_be_refreshed() {
    make_fresh_host
    printf '#!/bin/sh\necho "update-grub $*" >>"%s"\nexit 1\n' "$T/calls" >"$T/bin/update-grub"
    run_host --yes
    exit_was 1
    said "the old /etc/default/grub goes back"
    grep -qx 'GRUB_CMDLINE_LINUX_DEFAULT="quiet"' "$R/etc/default/grub" || fail "GRUB's line is $(cat "$R/etc/default/grub")"
    : >"$T/calls"
    run_host --dry-run
    said "Put lsm=landlock,lockdown,yama,apparmor on the kernel's line"
    not_said "already"
}

test_host_without_the_running_list_leaves_landlock_by_hand() {
    make_fresh_host
    : >"$R/sys/kernel/security/lsm"
    run_host --dry-run
    said "/sys/kernel/security/lsm can't be read"
    not_said "Put lsm=landlock on"
}

test_host_leaves_a_kernel_cmdline_of_more_lines_by_hand() {
    echo 'lockdown,capability,yama,apparmor' >"$R/sys/kernel/security/lsm"
    mkdir -p "$R/etc/kernel" "$R/sys/firmware/efi" "$R/var/log"
    echo 1234-ABCD >"$R/etc/kernel/proxmox-boot-uuids"
    printf '# mine\nroot=ZFS=rpool/ROOT/pve-1 boot=zfs\n' >"$R/etc/kernel/cmdline"
    run_host --user alice --yes
    exit_was 1
    said "/etc/kernel/cmdline isn't one line"
    not_called proxmox-boot-tool
}

test_host_installs_nothing_that_apt_would_remove_proxmox_for() {
    make_fresh_host
    printf 'Remv proxmox-ve [9.2.0]\nRemv pve-qemu-kvm [11.1.3-4]\nInst qemu-utils (1:10.0.13+ds-0+deb13u1 Debian:13 [amd64])\n' >"$S/apt-sim"
    run_host --yes
    exit_was 1
    said "Remv proxmox-ve"
    said "apt would remove these for guesthouse, so it isn't installed."
    not_called "apt-get install -y"
    not_called "update-grub"
    grep -q 'package: failed, stopping' "$R/var/log/guesthouse-pve.log" || fail "the log doesn't say it stopped"
}

test_host_stops_when_apt_refuses() {
    make_fresh_host
    printf 'E: Unable to satisfy the dependencies without removing packages.\n' >"$S/apt-sim"
    echo 100 >"$S/apt-sim-status"
    run_host --yes
    exit_was 1
    said "apt can't install guesthouse here without removing something"
    not_called "apt-get install -y"
}

test_host_says_what_the_package_brings_and_logs_apt_s_dry_run() {
    make_fresh_host
    printf 'Inst libgtk-4-1 (4.18.6+ds-2 Debian:13.8/stable [amd64])\nInst gcc-14 (14.2.0-19 Debian:13.8/stable [amd64])\nInst pve-qemu-kvm [11.1.3-3] (11.1.3-4 Proxmox:pve-no-subscription [amd64])\nInst guesthouse (0.11.0-1 pkg.ruxn.com:stable [amd64])\nConf guesthouse (0.11.0-1 pkg.ruxn.com:stable [amd64])\n' >"$S/apt-sim"
    run_host --dry-run
    exit_was 2
    said "How much that brings, apt's dry run says after the update, and /var/log/guesthouse-pve.log keeps it. On a fresh Proxmox VE 9.3 it was 78 new packages"
    run_host --yes
    exit_was 0
    said "apt's dry run brings 3 new packages and 1 that change, about 8 MB to fetch and 20 MB on disk, and removes nothing."
    log=$R/var/log/guesthouse-pve.log
    grep -q 'apt dry run: Inst gcc-14 (14.2.0-19' "$log" || fail "the log lacks the dry run"
    grep -q 'apt dry run: Inst pve-qemu-kvm \[11.1.3-3\]' "$log" || fail "the log lacks the package that changes"
    grep -q "package: apt's dry run brings 3 new packages and 1 that change" "$log" || fail "the log lacks the sum"
    ! grep -q 'apt dry run: Conf' "$log" || fail "the log has apt's Conf lines"
}

test_host_says_what_the_package_brings_when_apt_knows_it_already() {
    make_fresh_host
    touch "$S/apt-known"
    run_host --dry-run
    exit_was 2
    said "apt's dry run here brings 1 new package, about 2 MB to fetch and 5 MB on disk."
    not_said "On a fresh Proxmox VE 9.3"
    printf 'Remv proxmox-ve [9.2.0]\nInst qemu-utils (1:10.0.13+ds-0+deb13u1 Debian:13 [amd64])\n' >"$S/apt-sim"
    run_host --dry-run
    said "apt's dry run here can't install it without removing something."
    [ ! -s "$T/calls" ] || fail "the dry runs ran: $(cat "$T/calls")"
}

# As a fresh Proxmox VE 9.3 runs them. Its CONFIG_LSM names integrity, which runs as ima and evm.
test_host_takes_lsm_from_the_modules_that_run() {
    make_fresh_host
    echo 'lockdown,capability,yama,apparmor,ima,evm' >"$R/sys/kernel/security/lsm"
    run_host --yes
    exit_was 0
    grep -qx 'GRUB_CMDLINE_LINUX_DEFAULT="quiet lsm=landlock,lockdown,yama,apparmor,ima,evm"' "$R/etc/default/grub" ||
        fail "GRUB's line is $(grep CMDLINE_LINUX_DEFAULT "$R/etc/default/grub")"
}

test_host_keeps_no_key_of_another_fingerprint() {
    make_fresh_host
    echo 0000000000000000000000000000000000000000 >"$S/key"
    run_host --yes
    exit_was 1
    said "isn't 80BE19F31995110352B875E22425E7C41C3ACA45 alone"
    [ ! -e "$R/etc/apt/keyrings/ruxn-pkg.gpg" ] || fail "the key was kept"
    [ ! -e "$R/etc/apt/keyrings/ruxn-pkg.gpg.new" ] || fail "the new key's file is left"
    not_called "apt-get update"
}

test_host_puts_a_user_in_the_group_it_lacks() {
    printf 'kvm:x:103:alice\nrender:x:104:\n' >"$R/etc/group"
    run_host --user alice --yes
    exit_was 0
    called "usermod -aG render -- alice"
    not_called useradd
}

test_host_stops_in_a_cluster() {
    make_fresh_host
    touch "$R/etc/pve/corosync.conf"
    run_host --yes
    exit_was 2
    said "this host is in a cluster"
    [ ! -s "$T/calls" ] || fail "it ran: $(cat "$T/calls")"
}

test_host_stops_with_the_enterprise_repository_on() {
    make_fresh_host
    mkdir -p "$R/etc/apt/sources.list.d"
    printf 'Types: deb\nURIs: https://enterprise.proxmox.com/debian/pve\nSuites: trixie\nComponents: pve-enterprise\n' \
        >"$R/etc/apt/sources.list.d/pve-enterprise.sources"
    run_host --yes
    exit_was 2
    said "Proxmox's enterprise repository is on"
    [ ! -s "$T/calls" ] || fail "it ran: $(cat "$T/calls")"
}

# A fresh Proxmox VE 9.3's sources, as its installer leaves them.
enterprise_sources_of_a_fresh_host() {
    mkdir -p "$R/etc/apt/sources.list.d"
    printf 'Types: deb\nURIs: https://enterprise.proxmox.com/debian/pve\nSuites: trixie\nComponents: pve-enterprise\nSigned-By: /usr/share/keyrings/proxmox-archive-keyring.gpg\n' \
        >"$R/etc/apt/sources.list.d/pve-enterprise.sources"
    printf 'Types: deb\nURIs: https://enterprise.proxmox.com/debian/ceph-tentacle\nSuites: trixie\nComponents: enterprise\nSigned-By: /usr/share/keyrings/proxmox-archive-keyring.gpg\n' \
        >"$R/etc/apt/sources.list.d/ceph.sources"
    printf 'Types: deb\nURIs: http://deb.debian.org/debian/\nSuites: trixie trixie-updates\nComponents: main contrib non-free-firmware\nSigned-By: /usr/share/keyrings/debian-archive-keyring.gpg\n' \
        >"$R/etc/apt/sources.list.d/debian.sources"
}

test_host_with_no_subscription_turns_the_enterprise_repositories_off() {
    make_fresh_host
    enterprise_sources_of_a_fresh_host
    run_host --no-subscription --dry-run
    exit_was 2
    said " 1. Turn Proxmox's enterprise repository off in /etc/apt/sources.list.d/ceph.sources /etc/apt/sources.list.d/pve-enterprise.sources (Enabled: no)"
    said "add the same as no-subscription in /etc/apt/sources.list.d/ceph-no-subscription.sources, /etc/apt/sources.list.d/pve-no-subscription.sources"
    said "To undo: put back /etc/apt/sources.list.d/ceph.sources.guesthouse-pve.save from beside it"
    [ ! -s "$T/calls" ] || fail "the dry run ran: $(cat "$T/calls")"
    run_host --no-subscription --yes
    exit_was 0
    d=$R/etc/apt/sources.list.d
    [ "$(cat "$d/pve-enterprise.sources")" = "$(printf 'Types: deb\nURIs: https://enterprise.proxmox.com/debian/pve\nSuites: trixie\nComponents: pve-enterprise\nSigned-By: /usr/share/keyrings/proxmox-archive-keyring.gpg\nEnabled: no')" ] ||
        fail "pve-enterprise.sources is $(cat "$d/pve-enterprise.sources")"
    [ "$(cat "$d/pve-no-subscription.sources")" = "$(printf 'Types: deb\nURIs: http://download.proxmox.com/debian/pve\nSuites: trixie\nComponents: pve-no-subscription\nSigned-By: /usr/share/keyrings/proxmox-archive-keyring.gpg')" ] ||
        fail "pve-no-subscription.sources is $(cat "$d/pve-no-subscription.sources")"
    grep -qx 'URIs: http://download.proxmox.com/debian/ceph-tentacle' "$d/ceph-no-subscription.sources" &&
        grep -qx 'Components: no-subscription' "$d/ceph-no-subscription.sources" || fail "ceph's twin is $(cat "$d/ceph-no-subscription.sources")"
    grep -qx 'Enabled: no' "$d/ceph.sources" || fail "ceph.sources is still on"
    grep -qx 'Components: pve-enterprise' "$d/pve-enterprise.sources.guesthouse-pve.save" && ! grep -q Enabled "$d/pve-enterprise.sources.guesthouse-pve.save" ||
        fail "the old pve-enterprise.sources isn't kept"
    [ ! -e "$d/debian.sources.guesthouse-pve.save" ] || fail "debian.sources was touched"
    [ "$(grep -c '^apt-get update' "$T/calls")" -ge 1 ] || fail "no apt-get update"
    grep -q 'no_subscription: done. To undo:' "$R/var/log/guesthouse-pve.log" || fail "the log lacks the step"
    : >"$T/calls"
    run_host --yes
    exit_was 0
    said "Nothing to do"
    [ ! -s "$T/calls" ] || fail "the second run ran: $(cat "$T/calls")"
}

test_host_keeps_a_stanza_that_is_off_and_one_of_another_repository() {
    make_fresh_host
    mkdir -p "$R/etc/apt/sources.list.d"
    printf '# mine\nTypes: deb\nURIs: https://enterprise.proxmox.com/debian/pve\nSuites: trixie\nComponents: pve-enterprise\nEnabled: yes\n\nTypes: deb\nURIs: http://example.org/debian\nSuites: trixie\nComponents: main\n\nTypes: deb\nURIs: https://enterprise.proxmox.com/debian/ceph-squid\nSuites: trixie\nComponents: enterprise\nEnabled: no\n' \
        >"$R/etc/apt/sources.list.d/proxmox.sources"
    run_host --no-subscription --yes
    exit_was 0
    d=$R/etc/apt/sources.list.d
    [ "$(cat "$d/proxmox.sources")" = "$(printf '# mine\nTypes: deb\nURIs: https://enterprise.proxmox.com/debian/pve\nSuites: trixie\nComponents: pve-enterprise\nEnabled: no\n\nTypes: deb\nURIs: http://example.org/debian\nSuites: trixie\nComponents: main\n\nTypes: deb\nURIs: https://enterprise.proxmox.com/debian/ceph-squid\nSuites: trixie\nComponents: enterprise\nEnabled: no')" ] ||
        fail "proxmox.sources is $(cat "$d/proxmox.sources")"
    [ "$(cat "$d/proxmox-no-subscription.sources")" = "$(printf 'Types: deb\nURIs: http://download.proxmox.com/debian/pve\nSuites: trixie\nComponents: pve-no-subscription')" ] ||
        fail "the twin is $(cat "$d/proxmox-no-subscription.sources")"
}

test_host_leaves_an_enterprise_list_file_by_hand() {
    make_fresh_host
    mkdir -p "$R/etc/apt/sources.list.d"
    echo 'deb https://enterprise.proxmox.com/debian/pve bookworm pve-enterprise' >"$R/etc/apt/sources.list.d/pve-enterprise.list"
    run_host --no-subscription --yes
    exit_was 2
    said "A .list file is left to be changed by hand"
    [ ! -s "$T/calls" ] || fail "it ran: $(cat "$T/calls")"
}

test_with_a_subscription_the_enterprise_repository_is_fine() {
    enterprise_sources_of_a_fresh_host
    printf '#!/bin/sh\nprintf "key: pve1c-0123\\nstatus: active\\n"\n' >"$T/bin/pvesubscription"
    chmod +x "$T/bin/pvesubscription"
    run_check
    said "Proxmox's enterprise repository is on, in /etc/apt/sources.list.d/ceph.sources /etc/apt/sources.list.d/pve-enterprise.sources, with a subscription."
    make_fresh_host
    run_host --yes
    exit_was 0
    not_called "Enabled"
    grep -q 'Enabled' "$R/etc/apt/sources.list.d/pve-enterprise.sources" && fail "it turned it off"
    [ ! -e "$R/etc/apt/sources.list.d/pve-no-subscription.sources" ] || fail "it added pve-no-subscription"
}

test_host_refuses_root_and_system_users() {
    run_host --user root --yes
    exit_was 2
    said "not as root"
    printf 'backup:x:34:34::/var/backups:/usr/sbin/nologin\n' >>"$R/etc/passwd"
    run_host --user backup --yes
    exit_was 2
    said "backup is a system user, with uid 34"
}

test_host_gives_the_user_a_home_that_was_there() {
    make_fresh_host
    mkdir -p "$R/home/alice"
    run_host --user alice --dry-run
    said "Make the user alice. /home/alice is there already, and becomes theirs."
    run_host --user alice --yes
    exit_was 0
    called "chown alice: $R/home/alice"
}
