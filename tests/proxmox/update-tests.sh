#!/bin/bash
# run.sh sources these tests and gives each a made-up Proxmox host.

make_update_host() {
    local share=$R/usr/share/guesthouse-pve snippets=$R/var/lib/vz/snippets
    local package=$R/usr/libexec/guesthouse home=$R/home/alice/.local/lib/guesthouse/current
    mkdir -p "$share" "$snippets" "$package" "$R/etc/apt/sources.list.d" "$R/var/lib/apt/lists" "$R/var/log"
    printf 'Types: deb\nURIs: https://pkg.ruxn.com/proxmox\nSuites: testing\nComponents: main\n' \
        >"$R/etc/apt/sources.list.d/guesthouse-gpupv.sources"
    printf '%s\n' "$QEMU_PIN" >"$R/etc/apt/preferences.d/guesthouse-gpupv"
    touch "$R/var/lib/apt/lists/pkg.ruxn.com_proxmox_dists_testing_InRelease"
    install -m 0755 "$REPO/packaging/proxmox/hookscript.sh" "$share/hookscript.sh"
    install -m 0755 "$REPO/packaging/proxmox/hookscript-snippet.sh" "$share/hookscript-snippet.sh"
    install -m 0755 "$share/hookscript-snippet.sh" "$snippets/guesthouse-pve.sh"
    install -m 0755 "$share/hookscript.sh" "$snippets/guesthouse.sh"
    printf 'bob:x:1001:1001::/home/bob:/bin/bash\n' >>"$R/etc/passwd"
    printf 'version=0.19.2\n' >"$package/RELEASE"
    for daemon in "$package/guesthouse-daemon" "$home/guesthouse-daemon"; do
        printf '#!/bin/sh\necho "guesthouse-daemon $*" >>"%s"\n' "$T/calls" >"$daemon"
        chmod +x "$daemon"
    done
    sed -i -e 's/^pve-qemu-kvm .*/pve-qemu-kvm hi 11.1.3-4+virgl1+gpupv4/' \
        -e 's/^libvirglrenderer1 .*/libvirglrenderer1 hi 1.3.0-1+amd1/' "$S/packages"
    printf 'guesthouse ii 0.19.2-1\nguesthouse-pve ii 0.19.2-1\n' >>"$S/packages"
    qemu_policy 11.1.3-4+virgl1+gpupv4 100 11.1.3-5+gpupv1 1001 own 11.1.3-5+gpupv1 >"$S/policy"
    printf '101\n102\n' >"$S/running"
    printf 'dir: local\n\tpath /var/lib/vz\n\tcontent snippets\n' >"$R/etc/pve/storage.cfg"
    : >"$S/apt-plan"
    echo 0 >"$S/apt-sim-status"

    sed -i -e 's/guesthouse\.sh/guesthouse-pve.sh/' -e 's@/run/user/1000/@/run/user/1001/@g' \
        -e 's/owner=1000/owner=1001/g' "$R/etc/pve/qemu-server/101.conf"
    sed -i 's/^user=alice$/user=bob/' "$R/etc/guesthouse/proxmox/101.conf"
    make_windows_vm 102 2 6
    make_windows_vm 103 3 6
    sed -i 's/guesthouse\.sh/site-hook.sh/' "$R/etc/pve/qemu-server/103.conf"
    printf '#!/bin/sh\necho "site hook $*" >>"%s"\n# private-hook-marker\n' "$T/calls" >"$snippets/site-hook.sh"
    chmod +x "$snippets/site-hook.sh"
    sed -i 's/^daemon_env=.*/daemon_env=GUESTHOUSE_TOKEN=private-daemon-marker/' \
        "$R/etc/guesthouse/proxmox/103.conf"
    sed -i '/^args:/ s/$/ -smbios type=1,serial=private-qemu-marker/' "$R/etc/pve/qemu-server/103.conf"

    mv "$T/bin/dpkg-query" "$T/bin/dpkg-query.base"
    cat >"$T/bin/dpkg-query" <<EOF
#!/bin/sh
if [ "\$1" = -S ]; then
    [ "\$2" = /usr/libexec/guesthouse/guesthouse-daemon ] || exit 1
    printf 'guesthouse: %s\n' "\$2"
else
    exec "$T/bin/dpkg-query.base" "\$@"
fi
EOF
    cat >"$T/bin/apt-cache" <<EOF
#!/bin/sh
for pkg; do :; done
case \$pkg in
    pve-qemu-kvm) cat "$S/policy" ;;
    guesthouse | guesthouse-pve)
        candidate=\$(cat "$S/candidate")
        printf '%s:\n  Installed: 0.19.2-1\n  Candidate: %s\n  Version table:\n     %s 500\n' "\$pkg" "\$candidate" "\$candidate"
        printf '%s\n' '        500 https://private-apt-marker@example.invalid/proxmox testing/main amd64 Packages' ;;
    libvirglrenderer1)
        printf '%s\n' 'libvirglrenderer1:' '  Installed: 1.3.0-1+amd1' '  Candidate: 1.3.0-1+amd1' ;;
    *) printf '%s:\n  Installed: (none)\n  Candidate: (none)\n' "\$pkg" ;;
esac
EOF
    cat >"$T/bin/apt-get" <<EOF
#!/bin/sh
case " \$* " in
    *" -s "* | *" --simulate "*) ;;
    *) echo "apt-get \$*" >>"$T/calls"; exit 1 ;;
esac
case " \$* " in
    *" install "*) ;;
    *) echo "unexpected apt-get \$*" >>"$T/calls"; exit 1 ;;
esac
echo "apt-get \$*" >>"$T/dry-runs"
cat "$S/apt-plan"
exit \$(cat "$S/apt-sim-status")
EOF
    cat >"$T/bin/apt-mark" <<EOF
#!/bin/sh
case \$1 in
    showhold) awk '\$2 == "hi" { print \$1 }' "$S/packages" ;;
    *) echo "apt-mark \$*" >>"$T/calls"; exit 1 ;;
esac
EOF
    cat >"$T/bin/qm" <<EOF
#!/bin/sh
case \$1 in
    config) sed '/^\[/,\$d' "$R/etc/pve/qemu-server/\$2.conf" ;;
    status) grep -qx "\$2" "$S/running" && echo 'status: running' || echo 'status: stopped' ;;
    *) echo "qm \$*" >>"$T/calls"; exit 1 ;;
esac
EOF
    cat >"$T/bin/pvesm" <<EOF
#!/bin/sh
case "\$1:\$2" in
    path:local:snippets/*) echo "/var/lib/vz/snippets/\${2#*/}" ;;
    path:*) exit 1 ;;
    *) echo "pvesm \$*" >>"$T/calls"; exit 1 ;;
esac
EOF
    local command
    for command in systemctl systemd-run reboot shutdown wget apt; do
        printf '#!/bin/sh\necho "%s $*" >>"%s"\nexit 1\n' "$command" "$T/calls" >"$T/bin/$command"
    done
    chmod +x "$T/bin/"*
}

run_update() {
    tar --sort=name -cf "$T/before.tar" -C "$T" root state || fail "couldn't snapshot the made-up host"
    : >"$T/dry-runs"
    status=0
    PATH="$T/bin:$PATH" GUESTHOUSE_PVE_ROOT="$R" "$SHELL_UNDER_TEST" "$SCRIPT" update "$@" \
        >"$T/said" 2>&1 </dev/null || status=$?
    tar --sort=name -cf "$T/after.tar" -C "$T" root state || fail "couldn't snapshot the made-up host after update"
    cmp -s "$T/before.tar" "$T/after.tar" || fail "the made-up host's files or package state changed"
    [ ! -s "$T/calls" ] || fail "it called a mutating command: $(cat "$T/calls")"
    [ ! -s "$T/reads" ] || fail "it contacted a repository instead of using the local APT index"
    ! grep -Eq 'private-(apt|hook|daemon|qemu)-marker' "$T/said" || fail "it exposed private fixture data"
    not_said 'secret-vm-name'
}

update_said() {
    grep -Eiq -- "$1" "$T/said" || fail "the update report didn't show $2"
}

update_section() {
    awk -v heading="$1" '
        $0 ~ heading { in_section = 1; print; next }
        /^[^[:space:]]/ { in_section = 0 }
        in_section { print }
    ' "$T/said"
}

update_package_said() {
    local package=$1
    update_section "^$package([[:space:]:]|$)" |
        grep -Ei -- "$2" >/dev/null || fail "the $package report didn't show $3"
}

update_vm_said() {
    local vmid=$1
    update_section "^VM[[:space:]]+$vmid([[:space:]:]|$)" |
        grep -Ei -- "$2" >/dev/null || fail "VM $vmid's report didn't show $3"
}

update_vm_did_not_say() {
    local vmid=$1
    ! update_section "^VM[[:space:]]+$vmid([[:space:]:]|$)" |
        grep -Ei -- "$2" >/dev/null || fail "VM $vmid's report incorrectly showed $3"
}

test_update_reports_the_apt_plan_and_mixed_vm_installations() {
    make_update_host
    echo 0.20.0-1 >"$S/candidate"
    cat >"$S/apt-plan" <<'EOF'
Reading package lists...
The following NEW packages will be installed:
  libguesthouse-test1
The following packages will be upgraded:
  guesthouse guesthouse-pve
2 upgraded, 1 newly installed, 0 to remove and 1 not upgraded.
Inst libguesthouse-test1 (1.2-1 pkg.ruxn.com:testing [amd64])
Inst guesthouse [0.19.2-1] (0.20.0-1 pkg.ruxn.com:testing [amd64])
Inst guesthouse-pve [0.19.2-1] (0.20.0-1 pkg.ruxn.com:testing [amd64])
Conf libguesthouse-test1 (1.2-1 pkg.ruxn.com:testing [amd64])
Conf guesthouse (0.20.0-1 pkg.ruxn.com:testing [amd64])
Conf guesthouse-pve (0.20.0-1 pkg.ruxn.com:testing [amd64])
EOF
    run_update --dry-run
    exit_was 0
    [ -s "$T/dry-runs" ] || fail "it didn't simulate the APT plan"
    update_package_said pve-qemu-kvm 'hold|held' 'the QEMU hold'
    update_package_said pve-qemu-kvm '11\.1\.3-4\+virgl1\+gpupv4' 'the installed local build'
    update_package_said pve-qemu-kvm 'candidate.*11\.1\.3-5\+gpupv1' 'the newer candidate'
    # An explicit install request could override the hold.
    ! grep -Eq ' pve-qemu-kvm([[:space:]:=]|$)| --ignore-hold([[:space:]]|$)' "$T/dry-runs" ||
        fail "the APT simulation didn't respect the QEMU hold"
    for package in guesthouse guesthouse-pve; do
        update_package_said "$package" '0\.19\.2-1' 'the installed version'
        update_package_said "$package" 'candidate.*0\.20\.0-1' 'the candidate version'
    done
    update_said 'libguesthouse-test1.*1\.2-1' 'the dependency and its version from the actual APT plan'
    update_vm_said 101 '/usr/libexec/guesthouse|daemon.*(deb|package)' 'the package daemon'
    update_vm_said 101 'hook.*(package|wrapper)|/usr/share/guesthouse-pve/hookscript\.sh' 'the package hook'
    update_vm_said 101 '(updat|upgrad|replac).*daemon.*0\.20\.0-1' 'the planned daemon replacement'
    update_vm_said 101 '(updat|upgrad|replac).*hook.*0\.20\.0-1' 'the planned hook replacement'
    update_vm_said 101 '(replacement|change|update|upgrade).*(stop.*start|restart)' \
        'that a running VM needs a controlled stop and start to pick up the changes'
    update_vm_said 102 '\.local/lib/guesthouse|daemon.*(home|user)' 'the home daemon'
    update_vm_said 102 '(leaves|keeps).*home daemon|home daemon.*(unchanged|unaffected|stays)' \
        'that this update leaves the home daemon in place'
    update_vm_said 102 '(leaves|keeps).*(copy|copied).*hook|(copy|copied).*hook.*(unchanged|unaffected|stays)' \
        'that this update leaves the independent hook copy in place'
    update_vm_said 102 'no (vm )?restart (needed|required)|restart.*unnecessary' 'that this plan requires no restart'
    update_vm_said 103 'hook.*(unknown|unclear|custom|unrecognized|unrecognised|unverified)' 'uncertain hook provenance'
    update_vm_said 103 'daemon.*(unknown|unclear|cannot|can.t|unverified)' 'why the foreign hook does not prove a daemon source'
    update_vm_did_not_say 103 'next daemon:.*(debian package|home installation)' 'a known daemon source for a custom hook'
    update_vm_said 103 '(restart|stop.*start).*(unknown|unclear|uncertain)' 'that the restart impact is uncertain'
    for vmid in 101 102 103; do
        update_vm_said "$vmid" 'qemu.*(hold|held)|(hold|held).*qemu' 'that the plan keeps the held QEMU'
        update_vm_did_not_say "$vmid" '(replac|updat|upgrad).*qemu.*11\.1\.3-5\+gpupv1' 'a replacement for the held QEMU'
    done
}

test_update_follows_the_home_daemon_link_to_the_package() {
    make_update_host
    ln -srf "$R/usr/libexec/guesthouse/guesthouse-daemon" "$R/home/alice/.local/lib/guesthouse/current/guesthouse-daemon"
    echo 0.20.0-1 >"$S/candidate"
    cat >"$S/apt-plan" <<'EOF'
1 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.
Inst guesthouse [0.19.2-1] (0.20.0-1 pkg.ruxn.com:testing [amd64])
Conf guesthouse (0.20.0-1 pkg.ruxn.com:testing [amd64])
EOF
    run_update --dry-run
    exit_was 0
    update_vm_said 102 'updates the configured package daemon to guesthouse 0\.20\.0-1' 'the updated target of the home daemon link'
    update_vm_said 102 'controlled Proxmox stop/start' 'the scheduled restart of a running VM to load the updated daemon'
}

test_update_succeeds_when_packages_are_current() {
    make_update_host
    echo 0.19.2-1 >"$S/candidate"
    policy 11.1.3-4
    echo '0 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.' >"$S/apt-plan"
    run_update --dry-run
    exit_was 0
    update_said '0 upgraded|up.to.date|nothing.*(change|upgrade|install)|no.*(changes|upgrades)' 'that no changes are due'
    update_vm_said 101 'no (vm )?restart (needed|required)|restart.*unnecessary' 'that this plan requires no restart'
}

test_update_reports_an_incomplete_apt_simulation() {
    make_update_host
    echo 0.20.0-1 >"$S/candidate"
    cat >"$S/apt-plan" <<'EOF'
2 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.
Inst guesthouse [0.19.2-1] (0.20.0-1 pkg.ruxn.com:testing [amd64])
EOF
    # A partial plan is unusable even if APT exits successfully.
    for apt_status in 100 0; do
        echo "$apt_status" >"$S/apt-sim-status"
        run_update --dry-run
        [ "$status" -ne 0 ] || fail "it accepted an incomplete plan when APT exited $apt_status"
        [ -s "$T/dry-runs" ] || fail "it didn't simulate the APT plan"
        update_said '(apt|plan|simulat).*(fail|incomplete|could not|cannot|can.t|unavailable)' \
            'that the simulated plan failed or was incomplete'
        update_vm_said 101 '(effect|restart|new start).*(unknown|unclear|uncertain|incomplete)' \
            'that the VM impact is unknown'
        update_vm_did_not_say 101 '(updat|upgrad|replac).*daemon.*0\.20\.0-1' \
            'a confirmed daemon replacement from the partial plan'
    done
}

test_update_requires_dry_run_and_rejects_apply_options() {
    make_update_host
    echo 0.20.0-1 >"$S/candidate"
    run_update
    [ "$status" -ne 0 ] || fail "it accepted update without --dry-run"
    said --dry-run
    [ ! -s "$T/dry-runs" ] || fail "it ran APT without --dry-run"
    run_update --dry-run --yes
    [ "$status" -ne 0 ] || fail "it accepted --yes"
    update_said 'unsupported|not supported|only.*option|unknown option|unexpected option|--yes' \
        'that applying updates is unsupported'
    [ ! -s "$T/dry-runs" ] || fail "it ran APT with an unsupported option"
}

test_update_distinguishes_private_virgl_from_the_system_library() {
    make_update_host
    echo 0.20.0-1 >"$S/candidate"
    sed -i 's/^libvirglrenderer1 hi /libvirglrenderer1 ii /;
        s/^pve-qemu-kvm .*/pve-qemu-kvm hi 11.1.3-4+gpupv4+virgl130~test1/' "$S/packages"
    printf 'vga: virtio-gl\nargs: -fw_cfg name=opt/guesthouse/amd-mode,string=native\n' >"$R/etc/pve/qemu-server/144.conf"
    cat >"$S/apt-plan" <<'EOF'
2 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.
Inst guesthouse [0.19.2-1] (0.20.0-1 pkg.ruxn.com:testing [amd64])
Inst libvirglrenderer1 [1.3.0-1+amd1] (1.3.0-2+amd1 local:testing [amd64])
EOF
    run_update --dry-run
    exit_was 0
    update_vm_said 144 'private virglrenderer.*updated with the QEMU package' 'how the library bundled in QEMU is updated'
    update_vm_said 144 'no restart required' 'that a system library upgrade does not affect the private renderer'

    sed -i 's/^pve-qemu-kvm .*/pve-qemu-kvm hi 11.1.3-4+virgl1+gpupv4/' "$S/packages"
    run_update --dry-run
    exit_was 0
    update_vm_said 144 'replaces virglrenderer with 1\.3\.0-2\+amd1' 'the planned system library upgrade'
    update_vm_did_not_say 144 'private virglrenderer' 'a bundled renderer for the legacy build'
}

test_update_warns_when_replacement_lacks_native_context_marker() {
    make_update_host
    echo 0.19.2-1 >"$S/candidate"
    sed -i 's/^pve-qemu-kvm hi /pve-qemu-kvm ii /' "$S/packages"
    printf 'vga: virtio-gl\n[PENDING]\nargs: -global driver=virtio-vga-gl,property=drm_native_context,value=yes\n' \
        >"$R/etc/pve/qemu-server/144.conf"
    printf 'vga: virtio-gl\n[snapshot]\nargs: -global virtio-vga-gl.drm_native_context=on\n' \
        >"$R/etc/pve/qemu-server/145.conf"
    cat >"$S/apt-plan" <<'EOF'
1 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.
Inst pve-qemu-kvm [11.1.3-4+virgl1+gpupv4] (11.1.3-5+gpupv1 pkg.ruxn.com:testing [amd64])
EOF
    run_update --dry-run
    exit_was 0
    update_vm_said 144 'replacement QEMU lacks a known AMD native context build marker' 'the incompatible QEMU replacement'
    not_said 'VM 145:'
}

make_update_apply_host() {
    make_update_host
    printf 'Types: deb\nURIs: https://pkg.ruxn.com/proxmox\nSuites: testing\nComponents: main\nSigned-By: /etc/apt/keyrings/ruxn-pkg.gpg\n' \
        >"$R/etc/apt/sources.list.d/guesthouse-gpupv.sources"
    mv "$T/bin/dpkg" "$T/bin/dpkg.base"
    cat >"$T/bin/dpkg" <<EOF
#!/bin/sh
if [ "\$1" = --print-architecture ]; then cat "$S/arch" 2>/dev/null || echo amd64; exit 0; fi
exec "$T/bin/dpkg.base" "\$@"
EOF
    cat >"$T/bin/apt-get" <<EOF
#!/bin/sh
case " \$* " in
    *" -s "* | *" --simulate "*)
        echo "apt-get \$*" >>"$T/dry-runs"
        if [ -e "$S/post-migration" ] && [ -f "$S/apt-plan-after" ]; then
            cat "$S/apt-plan-after"
            exit \$(cat "$S/apt-sim-after-status" 2>/dev/null || echo 0)
        fi
        cat "$S/apt-plan"
        exit \$(cat "$S/apt-sim-status") ;;
esac
case "\$1" in
    update)
        echo "apt-get \$*" >>"$T/calls"
        [ ! -e "$S/update-fails" ] || exit 100
        exit 0 ;;
    install)
        echo "DEBIAN_FRONTEND=\${DEBIAN_FRONTEND:-} apt-get \$*" >>"$T/calls"
        [ ! -e "$S/install-fails" ] || exit 100
        plan="$S/apt-plan"
        [ ! -e "$S/post-migration" ] || [ ! -f "$S/apt-plan-after" ] || plan="$S/apt-plan-after"
        while IFS= read -r line; do
            case \$line in
                Inst\ *)
                    pkg=\$(printf '%s\n' "\$line" | awk '{ print \$2 }')
                    ver=\$(printf '%s\n' "\$line" | sed -n 's/.*(\([^ )]*\).*/\1/p')
                    [ -n "\$ver" ] || continue
                    grep -v "^\$pkg " "$S/packages" >"$S/packages.new" || true
                    echo "\$pkg ii \$ver" >>"$S/packages.new"
                    mv "$S/packages.new" "$S/packages"
                    if [ "\$pkg" = pve-qemu-kvm ]; then
                        [ ! -f "$S/new-qemu-devices" ] || cp "$S/new-qemu-devices" "$S/devices"
                        [ ! -e "$S/new-qemu-no-owner" ] || sed -i '/owner=/d' "$S/props-gpupv-global"
                    fi ;;
            esac
        done <"\$plan"
        exit 0 ;;
    *) echo "unexpected apt-get \$*" >>"$T/calls"; exit 1 ;;
esac
EOF
    cat >"$T/bin/apt-mark" <<EOF
#!/bin/sh
case \$1 in
    showhold) awk '\$2 == "hi" { print \$1 }' "$S/packages" ;;
    unhold)
        echo "apt-mark \$*" >>"$T/calls"
        sed -i "s/^\$2 hi /\$2 ii /" "$S/packages"
        touch "$S/post-migration" ;;
    hold)
        echo "apt-mark \$*" >>"$T/calls"
        sed -i "s/^\$2 ii /\$2 hi /" "$S/packages" ;;
    *) echo "apt-mark \$*" >>"$T/calls"; exit 1 ;;
esac
EOF
    chmod +x "$T/bin/dpkg" "$T/bin/apt-get" "$T/bin/apt-mark"
}

run_update_apply() {
    : >"$T/dry-runs"
    : >"$T/calls"
    status=0
    PATH="$T/bin:$PATH" GUESTHOUSE_PVE_ROOT="$R" "$SHELL_UNDER_TEST" "$SCRIPT" update "$@" \
        >"$T/said" 2>&1 </dev/null || status=$?
}

run_update_tty() {
    local answer=$1
    shift
    : >"$T/dry-runs"
    : >"$T/calls"
    status=0
    PATH="$T/bin:$PATH" GUESTHOUSE_PVE_ROOT="$R" python3 -c '
import fcntl, os, pty, select, subprocess, sys, termios
ans = sys.argv[1].encode()
master, slave = pty.openpty()
def setup():
    os.setsid()
    fcntl.ioctl(slave, termios.TIOCSCTTY, 0)
proc = subprocess.Popen(sys.argv[2:], stdin=slave, stdout=slave, stderr=slave,
                        preexec_fn=setup, close_fds=True)
os.close(slave)
sent, out = False, bytearray()
while True:
    r, _, _ = select.select([master], [], [], 0.2)
    if r:
        try:
            chunk = os.read(master, 4096)
        except OSError:
            break
        if not chunk:
            break
        out.extend(chunk)
        if not sent and b"Go ahead? Type yes:" in out:
            os.write(master, ans + b"\n")
            sent = True
    elif proc.poll() is not None:
        break
os.close(master)
sys.stdout.buffer.write(out)
sys.exit(proc.wait())
' "$answer" "$SHELL_UNDER_TEST" "$SCRIPT" update "$@" >"$T/said" 2>&1 || status=$?
}

test_update_dry_run_refresh_updates_only_proxmox_source() {
    make_update_apply_host
    echo 0.20.0-1 >"$S/candidate"
    echo '0 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.' >"$S/apt-plan"
    run_update_apply --dry-run --refresh
    exit_was 0
    called "apt-get update -o Dir::Etc::SourceList=$R/etc/apt/sources.list.d/guesthouse-gpupv.sources -o Dir::Etc::SourceParts=- -o APT::Get::List-Cleanup=0"
    not_called "apt-get install"
    [ ! -s "$R/var/log/guesthouse-pve.log" ] || fail "dry-run --refresh wrote to the log"
    said "Read-only update plan from the local APT index."
}

test_update_apply_guards_refuse_cluster_ha_arch_pve8_and_dirty_dpkg() {
    make_update_apply_host
    echo 0.20.0-1 >"$S/candidate"
    echo '0 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.' >"$S/apt-plan"

    touch "$R/etc/pve/corosync.conf"
    run_update_apply --yes
    exit_was 1
    said "cluster"
    [ ! -s "$T/calls" ] || fail "ran commands on a cluster host"
    rm "$R/etc/pve/corosync.conf"

    mkdir -p "$R/etc/pve/ha"
    printf 'vm: 101\n\tstate started\n' >"$R/etc/pve/ha/resources.cfg"
    run_update_apply --yes
    exit_was 1
    said "HA manages VMs"
    [ ! -s "$T/calls" ] || fail "ran commands on an HA host"
    rm "$R/etc/pve/ha/resources.cfg"

    echo arm64 >"$S/arch"
    run_update_apply --yes
    exit_was 1
    said "amd64"
    rm "$S/arch"

    printf '#!/bin/sh\necho "pve-manager/8.4.14/abc (running kernel: 6.8.12-pve)"\n' >"$T/bin/pveversion"
    run_update_apply --yes
    exit_was 1
    said "Proxmox VE 9"
    printf '#!/bin/sh\necho "pve-manager/9.2.32/60a22e26 (running kernel: 7.0.14-30-pve)"\n' >"$T/bin/pveversion"

    printf 'The following packages are only half configured:\n guesthouse\n' >"$S/audit"
    run_update_apply --yes
    exit_was 1
    said "dpkg --audit"
    rm "$S/audit"

    sed -i 's/^guesthouse ii /guesthouse iF /' "$S/packages"
    run_update_apply --yes
    exit_was 1
    said "half installed"
    [ ! -s "$T/calls" ] || fail "ran commands with half-installed guesthouse"
}

test_update_apply_already_up_to_date_and_stale_daemon() {
    make_update_apply_host
    echo 0.19.2-1 >"$S/candidate"
    echo '0 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.' >"$S/apt-plan"
    mkdir -p "$R/sys/fs/cgroup/system.slice/guesthouse-daemon-101.service" "$R/proc/4242" "$R/proc/4243" "$R/run/qemu-server"
    echo 4242 >"$R/sys/fs/cgroup/system.slice/guesthouse-daemon-101.service/cgroup.procs"
    ln -s "/usr/libexec/guesthouse/guesthouse-daemon (deleted)" "$R/proc/4242/exe"
    echo 4243 >"$R/run/qemu-server/101.pid"
    ln -s "/usr/bin/qemu-system-x86_64 (deleted)" "$R/proc/4243/exe"
    run_update_apply --yes
    exit_was 0
    said "Already up to date. Nothing to do."
    said "VM 101 (running): running guesthouse-daemon is from an older replaced binary."
    said "VM 101 (running): running QEMU is from an older replaced binary."
    said "qm shutdown 101"
    not_called "apt-get install"
    [ ! -s "$R/var/log/guesthouse-pve.log" ] || fail "up-to-date run wrote to log"
}

test_update_apply_upgrades_packages_logs_undo_and_prints_vm_checklist() {
    make_update_apply_host
    make_windows_vm 104 0 4
    sed -i -e 's/guesthouse\.sh/guesthouse-pve.sh/' -e 's@/run/user/1000/@/run/user/1001/@g' \
        -e 's/owner=1000/owner=1001/g' "$R/etc/pve/qemu-server/104.conf"
    sed -i 's/^user=alice$/user=bob/' "$R/etc/guesthouse/proxmox/104.conf"
    echo 0.20.0-1 >"$S/candidate"
    cat >"$S/apt-plan" <<'EOF'
2 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.
Inst guesthouse [0.19.2-1] (0.20.0-1 pkg.ruxn.com:testing [amd64])
Inst guesthouse-pve [0.19.2-1] (0.20.0-1 pkg.ruxn.com:testing [amd64])
Conf guesthouse (0.20.0-1 pkg.ruxn.com:testing [amd64])
Conf guesthouse-pve (0.20.0-1 pkg.ruxn.com:testing [amd64])
EOF
    run_update_apply --yes
    exit_was 0
    grep -q -- '--no-install-recommends' "$T/dry-runs" || fail "simulation lacked --no-install-recommends"
    called "apt-get update -o Dir::Etc::SourceList=$R/etc/apt/sources.list.d/guesthouse-gpupv.sources -o Dir::Etc::SourceParts=- -o APT::Get::List-Cleanup=0"
    called "DEBIAN_FRONTEND=noninteractive apt-get install -y --no-remove --only-upgrade --no-install-recommends guesthouse guesthouse-pve"
    not_called "--allow-downgrades"
    not_called "pve-qemu-kvm"
    not_called "qm shutdown"
    not_called "qm start"
    said "VM 102 uses a home installation"
    said "APT does not update it"
    said "/usr/share/guesthouse-pve/setup-vm.sh --user alice 102 MACHINE"
    said "--unhold-qemu"
    said "qm shutdown 101"
    said "qm start 101"
    said "/usr/share/guesthouse-pve/setup-vm.sh --user bob 104 MACHINE"
    said "qm start 104"
    grep -q 'update: start' "$R/var/log/guesthouse-pve.log" || fail "missing start in log"
    grep -q 'update: upgrade: done. To undo:' "$R/var/log/guesthouse-pve.log" || fail "missing undo in log"
    grep -q 'update: done' "$R/var/log/guesthouse-pve.log" || fail "missing done in log"
}

test_update_apply_interactive_tty_confirm_and_decline() {
    make_update_apply_host
    echo 0.20.0-1 >"$S/candidate"
    cat >"$S/apt-plan" <<'EOF'
1 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.
Inst guesthouse [0.19.2-1] (0.20.0-1 pkg.ruxn.com:testing [amd64])
Conf guesthouse (0.20.0-1 pkg.ruxn.com:testing [amd64])
EOF
    run_update_tty no
    exit_was 2
    said "Go ahead? Type yes:"
    said "Stopped. Nothing was changed."
    not_called "apt-get install"
    [ ! -s "$R/var/log/guesthouse-pve.log" ] || fail "declined run logged changes"

    run_update_tty yes
    exit_was 0
    said "Go ahead? Type yes:"
    called "DEBIAN_FRONTEND=noninteractive apt-get install -y --no-remove --only-upgrade --no-install-recommends guesthouse guesthouse-pve"
    grep -q 'update: done' "$R/var/log/guesthouse-pve.log" || fail "confirmed run didn't log completion"
}

test_update_apply_refuses_removals_stock_qemu_and_native_virgl_loss() {
    make_update_apply_host
    echo 0.20.0-1 >"$S/candidate"
    cat >"$S/apt-plan" <<'EOF'
1 upgraded, 0 newly installed, 1 to remove and 0 not upgraded.
Remv qemu-server [9.0-1]
Inst guesthouse [0.19.2-1] (0.20.0-1 pkg.ruxn.com:testing [amd64])
EOF
    run_update_apply --yes
    exit_was 1
    said "remove or purge packages (qemu-server)"
    not_called "apt-get install"

    sed -i 's/^pve-qemu-kvm hi /pve-qemu-kvm ii /' "$S/packages"
    cat >"$S/apt-plan" <<'EOF'
1 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.
Inst pve-qemu-kvm [11.1.3-4+virgl1+gpupv4] (11.1.4-1 download.proxmox.com:trixie [amd64])
EOF
    run_update_apply --yes
    exit_was 1
    said "without +gpupv"
    not_called "apt-get install"

    printf 'vga: virtio-gl\nargs: -fw_cfg name=opt/guesthouse/amd-mode,string=native\n' >"$R/etc/pve/qemu-server/144.conf"
    cat >"$S/apt-plan" <<'EOF'
1 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.
Inst pve-qemu-kvm [11.1.3-4+virgl1+gpupv4] (11.1.3-5+gpupv1 pkg.ruxn.com:testing [amd64])
EOF
    run_update_apply --yes
    exit_was 1
    said "without +virgl130 or +virgl1"
    not_called "apt-get install"
}

test_update_apply_migrates_legacy_guesthouse_sources_only_when_pure() {
    make_update_apply_host
    echo 0.19.2-1 >"$S/candidate"
    echo '0 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.' >"$S/apt-plan"
    printf 'Types: deb\nURIs: https://pkg.ruxn.com/guesthouse/apt\nSuites: stable\nComponents: main\n' \
        >"$R/etc/apt/sources.list.d/guesthouse.sources"

    # While the desktop repository is enabled, apt could take guesthouse from it, so update refuses.
    run_update_apply --yes
    exit_was 1
    said "Refusing update: Guesthouse's desktop repository, pkg.ruxn.com/guesthouse/apt, is enabled in /etc/apt/sources.list.d/guesthouse.sources"
    said "a release not yet tested with pve-qemu-kvm"
    said "Run 'guesthouse-pve update --migrate-sources' to move /etc/apt/sources.list.d/guesthouse.sources aside first."
    [ ! -s "$T/calls" ] || fail "ran commands with the desktop repository enabled: $(cat "$T/calls")"
    [ ! -s "$R/var/log/guesthouse-pve.log" ] || fail "refused run wrote to the log"
    [ -f "$R/etc/apt/sources.list.d/guesthouse.sources" ] || fail "moved guesthouse.sources without --migrate-sources"
    run_update_apply --suite stable --dry-run
    exit_was 1
    said "Refusing update: Guesthouse's desktop repository"

    # Another file that names it too is left for the owner, also with --migrate-sources.
    printf 'deb https://pkg.ruxn.com/guesthouse/apt stable main\n' >"$R/etc/apt/sources.list.d/desktop.list"
    run_update_apply --migrate-sources --yes
    exit_was 1
    said "turn pkg.ruxn.com/guesthouse/apt off in /etc/apt/sources.list.d/desktop.list by hand, then run 'guesthouse-pve update --migrate-sources'"
    [ ! -s "$T/calls" ] || fail "ran commands with desktop.list enabled: $(cat "$T/calls")"
    [ -f "$R/etc/apt/sources.list.d/guesthouse.sources" ] || fail "moved guesthouse.sources while desktop.list stays"
    rm "$R/etc/apt/sources.list.d/desktop.list"

    run_update_apply --migrate-sources --dry-run
    exit_was 2
    said "Move /etc/apt/sources.list.d/guesthouse.sources aside"
    said "That was a dry run"
    [ -f "$R/etc/apt/sources.list.d/guesthouse.sources" ] || fail "dry-run moved guesthouse.sources"

    run_update_apply --migrate-sources --yes
    exit_was 0
    [ ! -e "$R/etc/apt/sources.list.d/guesthouse.sources" ] || fail "didn't move guesthouse.sources"
    [ -f "$R/etc/apt/sources.list.d/guesthouse.sources.guesthouse-pve.save" ] || fail "missing .save backup"
    grep -q 'update: migrate_sources: done. To undo:' "$R/var/log/guesthouse-pve.log" || fail "missing migrate_sources log"

    printf 'Types: deb\nURIs: https://pkg.ruxn.com/guesthouse/apt\nSuites: stable\nComponents: main\n\nTypes: deb\nURIs: https://deb.debian.org/debian\nSuites: trixie\nComponents: main\n' \
        >"$R/etc/apt/sources.list.d/guesthouse.sources"
    run_update_apply --migrate-sources --yes
    exit_was 1
    said "turn pkg.ruxn.com/guesthouse/apt off in /etc/apt/sources.list.d/guesthouse.sources by hand, then run update again"
    not_called "apt-get install"
    [ -f "$R/etc/apt/sources.list.d/guesthouse.sources" ] || fail "moved mixed guesthouse.sources"
}

test_update_apply_unhold_qemu_and_native_context_protection() {
    make_update_apply_host
    echo 0.19.2-1 >"$S/candidate"
    echo '0 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.' >"$S/apt-plan"
    printf 'vga: virtio-gl\nargs: -fw_cfg name=opt/guesthouse/amd-mode,string=native\n' >"$R/etc/pve/qemu-server/144.conf"

    run_update_apply --yes
    exit_was 0
    said "stays held to protect AMD native context on VM 144"
    not_said "--unhold-qemu"

    run_update_apply --unhold-qemu --yes
    exit_was 1
    said "Refusing --unhold-qemu: VM 144 require AMD native context"
    not_called "apt-mark unhold"

    rm "$R/etc/pve/qemu-server/144.conf"
    printf 'Package: pve-qemu-kvm\nPin: release o=ruxn labs,l=Guesthouse GPU-PV pve-qemu-kvm\nPin-Priority: -1\n' \
        >"$R/etc/apt/preferences.d/guesthouse-gpupv"
    cat >"$S/apt-plan-after" <<'EOF'
1 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.
Inst pve-qemu-kvm [11.1.3-4+virgl1+gpupv4] (11.1.3-5+gpupv1 pkg.ruxn.com:testing [amd64])
Conf pve-qemu-kvm (11.1.3-5+gpupv1 pkg.ruxn.com:testing [amd64])
EOF
    run_update_apply --unhold-qemu --yes
    exit_was 0
    called "apt-mark unhold pve-qemu-kvm"
    called "DEBIAN_FRONTEND=noninteractive apt-get install -y --no-remove --only-upgrade --no-install-recommends guesthouse guesthouse-pve pve-qemu-kvm"
    grep -q 'Pin-Priority: 1001' "$R/etc/apt/preferences.d/guesthouse-gpupv" || fail "didn't write 1001 pin"
    [ -f "$R/etc/apt/preferences.d/guesthouse-gpupv.guesthouse-pve.save" ] || fail "didn't save old pin"
    said "Post-check passed:"

    # Rollback when post-unhold simulation selects stock QEMU without +gpupv.
    sed -i 's/^pve-qemu-kvm .*/pve-qemu-kvm hi 11.1.3-4+virgl1+gpupv4/' "$S/packages"
    rm -f "$S/post-migration" "$R/etc/apt/preferences.d/guesthouse-gpupv.guesthouse-pve.save"
    printf 'Package: pve-qemu-kvm\nPin: release o=ruxn labs,l=Guesthouse GPU-PV pve-qemu-kvm\nPin-Priority: -1\n' \
        >"$R/etc/apt/preferences.d/guesthouse-gpupv"
    cat >"$S/apt-plan-after" <<'EOF'
1 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.
Inst pve-qemu-kvm [11.1.3-4+virgl1+gpupv4] (11.1.4-1 download.proxmox.com:trixie [amd64])
EOF
    run_update_apply --unhold-qemu --yes
    exit_was 1
    said "without +gpupv"
    called "apt-mark hold pve-qemu-kvm"
    grep -q 'Pin-Priority: -1' "$R/etc/apt/preferences.d/guesthouse-gpupv" || fail "didn't restore old pin on rollback"
    not_called "apt-get install"
}

test_update_apply_post_check_fails_when_qemu_lacks_owner() {
    make_update_apply_host
    sed -i 's/^pve-qemu-kvm hi /pve-qemu-kvm ii /' "$S/packages"
    echo 0.19.2-1 >"$S/candidate"
    touch "$S/new-qemu-no-owner"
    cat >"$S/apt-plan" <<'EOF'
1 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.
Inst pve-qemu-kvm [11.1.3-4+virgl1+gpupv4] (11.1.3-5+gpupv1 pkg.ruxn.com:testing [amd64])
Conf pve-qemu-kvm (11.1.3-5+gpupv1 pkg.ruxn.com:testing [amd64])
EOF
    run_update_apply --yes
    exit_was 1
    said "post-update QEMU check failed"
    said "owner= on gpupv-global"
}

test_update_apply_suite_switch_checks_index_and_updates_sources() {
    make_update_apply_host
    printf 'Types: deb\nURIs: https://pkg.ruxn.com/proxmox\nSuites: stable\nComponents: main\nSigned-By: /etc/apt/keyrings/ruxn-pkg.gpg\n' \
        >"$R/etc/apt/sources.list.d/guesthouse-gpupv.sources"
    echo 0.19.2-1 >"$S/candidate"
    echo '0 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.' >"$S/apt-plan"

    rm -f "$S/repo-testing"
    run_update_apply --suite testing --yes
    exit_was 1
    said "has no testing suite yet"
    grep -qx 'Suites: stable' "$R/etc/apt/sources.list.d/guesthouse-gpupv.sources" || fail "changed suite on 404"

    printf 'Package: guesthouse\nVersion: 0.20.0-1\n\nPackage: guesthouse-pve\nVersion: 0.20.0-1\n' >"$S/repo-testing"
    run_update_apply --suite testing --yes
    exit_was 0
    grep -qx 'Suites: testing' "$R/etc/apt/sources.list.d/guesthouse-gpupv.sources" || fail "didn't switch to testing"
    grep -q 'update: suite: done. To undo:' "$R/var/log/guesthouse-pve.log" || fail "missing suite undo in log"
}

test_update_apply_alternate_and_duplicate_proxmox_sources() {
    make_update_apply_host
    echo 0.19.2-1 >"$S/candidate"
    echo '0 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.' >"$S/apt-plan"
    mv "$R/etc/apt/sources.list.d/guesthouse-gpupv.sources" "$R/etc/apt/sources.list.d/custom-proxmox.sources"

    run_update_apply --yes
    exit_was 0
    called "apt-get update -o Dir::Etc::SourceList=$R/etc/apt/sources.list.d/custom-proxmox.sources -o Dir::Etc::SourceParts=- -o APT::Get::List-Cleanup=0"
    said "Refreshing pkg.ruxn.com/proxmox index from /etc/apt/sources.list.d/custom-proxmox.sources."

    cp "$R/etc/apt/sources.list.d/custom-proxmox.sources" "$R/etc/apt/sources.list.d/second-proxmox.sources"
    run_update_apply --yes
    exit_was 1
    said "Multiple APT files name pkg.ruxn.com/proxmox"
}

test_update_apply_allows_native_unhold_with_virgl130_candidate() {
    make_update_apply_host
    echo 0.19.2-1 >"$S/candidate"
    printf 'vga: virtio-gl\nargs: -fw_cfg name=opt/guesthouse/amd-mode,string=native\n' >"$R/etc/pve/qemu-server/144.conf"
    qemu_policy 11.1.3-4+virgl1+gpupv4 100 11.1.3-5+gpupv2+virgl130 500 own 11.1.3-5+gpupv2+virgl130 >"$S/policy"
    cat >"$S/apt-plan" <<'EOF'
1 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.
Inst pve-qemu-kvm [11.1.3-4+virgl1+gpupv4] (11.1.3-5+gpupv2+virgl130 local:testing [amd64])
Conf pve-qemu-kvm (11.1.3-5+gpupv2+virgl130 local:testing [amd64])
EOF
    cp "$S/apt-plan" "$S/apt-plan-after"
    printf 'Package: pve-qemu-kvm\nPin: origin local\nPin-Priority: 600\n\nPackage: pve-qemu-kvm\nPin: release o=Proxmox\nPin-Priority: -1\n' \
        >"$R/etc/apt/preferences.d/guesthouse-gpupv"
    run_update_apply --unhold-qemu --yes
    exit_was 0
    called "apt-mark unhold pve-qemu-kvm"
    called "DEBIAN_FRONTEND=noninteractive apt-get install -y --no-remove --only-upgrade --no-install-recommends guesthouse guesthouse-pve pve-qemu-kvm"
    # Native context host must NOT have its pin overwritten with pkg.ruxn.com/proxmox 1001 pin.
    grep -q 'Pin-Priority: 600' "$R/etc/apt/preferences.d/guesthouse-gpupv" || fail "overwrote native context host pin"
    said "Post-check passed:"
}

test_update_apply_native_local_candidate_and_missing_proxmox_pin_refused() {
    make_update_apply_host
    echo 0.19.2-1 >"$S/candidate"
    echo '0 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.' >"$S/apt-plan"
    sed -i 's/^pve-qemu-kvm .*/pve-qemu-kvm hi 11.1.3-4+virgl1+gpupv5/' "$S/packages"
    printf 'vga: virtio-gl\nargs: -fw_cfg name=opt/guesthouse/amd-mode,string=native\n' >"$R/etc/pve/qemu-server/144.conf"
    # Local held build whose policy reports itself as Candidate from /var/lib/dpkg/status only.
    cat >"$S/policy" <<'EOF'
pve-qemu-kvm:
  Installed: 11.1.3-4+virgl1+gpupv5
  Candidate: 11.1.3-4+virgl1+gpupv5
  Version table:
 *** 11.1.3-4+virgl1+gpupv5 100
        100 /var/lib/dpkg/status
     11.1.3-5+gpupv1 500
        500 https://example.invalid trixie/main amd64 Packages
EOF

    run_update_apply --yes
    exit_was 0
    said "stays held to protect AMD native context on VM 144"
    not_said "--unhold-qemu"
    not_called "apt-mark unhold"

    run_update_apply --unhold-qemu --yes
    exit_was 1
    said "Refusing --unhold-qemu: VM 144 require AMD native context"
    not_called "apt-mark unhold"

    # Even with a newer +virgl130 repo candidate, missing o=Proxmox Pin-Priority: -1 must refuse.
    qemu_policy 11.1.3-4+virgl1+gpupv5 100 11.1.3-5+gpupv2+virgl130 500 own 11.1.3-5+gpupv2+virgl130 >"$S/policy"
    printf 'Package: pve-qemu-kvm\nPin: origin local\nPin-Priority: 600\n' >"$R/etc/apt/preferences.d/guesthouse-gpupv"

    run_update_apply --yes
    exit_was 0
    said "stays held to protect AMD native context on VM 144"
    not_said "--unhold-qemu"

    run_update_apply --unhold-qemu --yes
    exit_was 1
    said "Refusing --unhold-qemu: VM 144 require AMD native context"
    said "o=Proxmox"
    not_called "apt-mark unhold"
}

test_update_apply_downgrade_passes_allow_downgrades_only_when_needed() {
    make_update_apply_host
    sed -i 's/^pve-qemu-kvm .*/pve-qemu-kvm ii 11.1.3-5+gpupv1/' "$S/packages"
    qemu_policy 11.1.3-5+gpupv1 100 11.1.3-4+gpupv2 1001 own 11.1.3-4+gpupv2 >"$S/policy"
    echo 0.19.2-1 >"$S/candidate"
    printf 'Package: guesthouse\nVersion: 0.19.2-1\n\nPackage: pve-qemu-kvm\nVersion: 11.1.3-4+gpupv2\n' >"$S/repo-stable"

    # Direct downgrade plan clearly labels downgraded package and passes --allow-downgrades.
    cat >"$S/apt-plan" <<'EOF'
0 upgraded, 0 newly installed, 1 downgraded, 0 to remove and 0 not upgraded.
Inst pve-qemu-kvm [11.1.3-5+gpupv1] (11.1.3-4+gpupv2 pkg.ruxn.com:stable [amd64])
Conf pve-qemu-kvm (11.1.3-4+gpupv2 pkg.ruxn.com:stable [amd64])
EOF
    run_update_apply --dry-run --suite stable
    exit_was 2
    said "(downgrade)"
    said "--allow-downgrades"

    # Switching to stable whose post-migration simulation downgrades pve-qemu-kvm passes --allow-downgrades.
    echo '0 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.' >"$S/apt-plan"
    cat >"$S/apt-plan-after" <<'EOF'
0 upgraded, 0 newly installed, 1 downgraded, 0 to remove and 0 not upgraded.
Inst pve-qemu-kvm [11.1.3-5+gpupv1] (11.1.3-4+gpupv2 pkg.ruxn.com:stable [amd64])
Conf pve-qemu-kvm (11.1.3-4+gpupv2 pkg.ruxn.com:stable [amd64])
EOF
    # Trigger post-migration plan on suite switch by making apt-get update touch post-migration.
    sed -i "s|update)|update)\n        touch \"$S/post-migration\"|" "$T/bin/apt-get"
    run_update_apply --suite stable --yes
    exit_was 0
    called "DEBIAN_FRONTEND=noninteractive apt-get install -y --no-remove --only-upgrade --no-install-recommends --allow-downgrades guesthouse guesthouse-pve pve-qemu-kvm"
}

test_update_apply_migrate_sources_refuses_without_proxmox_repo() {
    make_update_apply_host
    rm -f "$R/etc/apt/sources.list.d/guesthouse-gpupv.sources"
    printf 'Types: deb\nURIs: https://pkg.ruxn.com/guesthouse/apt\nSuites: stable\nComponents: main\n' \
        >"$R/etc/apt/sources.list.d/guesthouse.sources"
    echo 0.19.2-1 >"$S/candidate"
    echo '0 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.' >"$S/apt-plan"

    run_update_apply --migrate-sources --yes
    exit_was 1
    said "Refusing update: Guesthouse's desktop repository"
    said "Run 'guesthouse-pve host' first to configure pkg.ruxn.com/proxmox."
    [ ! -s "$T/calls" ] || fail "ran commands without pkg.ruxn.com/proxmox: $(cat "$T/calls")"
    [ -f "$R/etc/apt/sources.list.d/guesthouse.sources" ] || fail "moved guesthouse.sources without pkg.ruxn.com/proxmox"
    [ ! -e "$R/etc/apt/sources.list.d/guesthouse.sources.guesthouse-pve.save" ] || fail "created backup without proxmox repo"
}

test_update_apply_refuses_qemu_utils_and_hardens_checklist() {
    make_update_apply_host
    echo 0.20.0-1 >"$S/candidate"
    cat >"$S/apt-plan" <<'EOF'
1 upgraded, 1 newly installed, 0 to remove and 0 not upgraded.
Inst qemu-utils (1:10.0.0+ds-1 debian:trixie [amd64])
Inst guesthouse [0.19.2-1] (0.20.0-1 pkg.ruxn.com:testing [amd64])
EOF
    run_update_apply --yes
    exit_was 1
    said "qemu-utils"
    not_called "apt-get install"

    # Checklist: omit setup-vm.sh refresh hints for native-context and custom-hook-without-conf VMs;
    # keep independent home-daemon reminder even when QEMU and guesthouse-pve also update.
    sed -i 's/^pve-qemu-kvm hi /pve-qemu-kvm ii /' "$S/packages"
    qemu_policy 11.1.3-4+virgl1+gpupv4 100 11.1.3-5+gpupv2+virgl130 1001 own 11.1.3-5+gpupv2+virgl130 >"$S/policy"
    printf 'vga: virtio-gl\nargs: -fw_cfg name=opt/guesthouse/amd-mode,string=native\n' >"$R/etc/pve/qemu-server/144.conf"
    make_windows_vm 105 3 4
    sed -i 's/guesthouse\.sh/site-hook.sh/' "$R/etc/pve/qemu-server/105.conf"
    rm -f "$R/etc/guesthouse/proxmox/105.conf"
    cat >"$S/apt-plan" <<'EOF'
3 upgraded, 0 newly installed, 0 to remove and 0 not upgraded.
Inst guesthouse [0.19.2-1] (0.20.0-1 pkg.ruxn.com:testing [amd64])
Inst guesthouse-pve [0.19.2-1] (0.20.0-1 pkg.ruxn.com:testing [amd64])
Inst pve-qemu-kvm [11.1.3-4+virgl1+gpupv4] (11.1.3-5+gpupv2+virgl130 pkg.ruxn.com:testing [amd64])
Conf guesthouse (0.20.0-1 pkg.ruxn.com:testing [amd64])
Conf guesthouse-pve (0.20.0-1 pkg.ruxn.com:testing [amd64])
Conf pve-qemu-kvm (11.1.3-5+gpupv2+virgl130 pkg.ruxn.com:testing [amd64])
EOF
    run_update_apply --yes
    exit_was 0
    ! grep -Eq 'setup-vm\.sh.* 144 ' "$T/said" || fail "printed setup-vm.sh hint for native-context VM 144"
    ! grep -Eq 'setup-vm\.sh.* 105 ' "$T/said" || fail "printed setup-vm.sh hint for custom-hook VM 105"
    said "VM 102 (running): uses a home installation; APT did not update"
}
