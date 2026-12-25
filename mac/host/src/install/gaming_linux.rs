// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! 1-click "Gaming Linux" appliance profile: minimal Fedora 45 ARM64 base + lightweight Wayland
//! (Weston + `gamescope`), direct-kernel fast-boot configuration, Apple Silicon `EnTSO`,
//! `virtio-balloon` + `ram-swap`, Kosmodrom Vulkan 1.4, VA-API VideoToolbox (`kosm`), and a
//! turnkey FEX + DXVK/vkd3d-proton bootstrap script requiring no Steam login.

use super::debian;
use super::fedora;
use super::ubuntu::Desktop;

/// Default appliance hardware sizing (8 GiB RAM, 64 GiB sparse disk, 4 GiB paravirtual ram-swap).
pub const DEFAULT_RAM_MB: u64 = 8192;
pub const DEFAULT_DISK_GB: u64 = 64;
pub const DEFAULT_HOST_SWAP_MB: u64 = 4096;

/// Relative directory inside a machine folder for optional direct-kernel fast-boot artifacts.
pub const DIRECT_BOOT_DIR: &str = "boot";
pub const DIRECT_BOOT_KERNEL: &str = "boot/vmlinuz";
pub const DIRECT_BOOT_INITRD: &str = "boot/initramfs.img";
/// Default kernel command line for direct-kernel fast boot (skips UEFI menu and GRUB timeout).
pub const DIRECT_BOOT_CMDLINE: &str =
    "console=ttyAMA0,115200 root=LABEL=fedora rootflags=subvol=root rw quiet loglevel=3";

/// Seed-disc script filenames staged alongside `guesthouse-setup.sh`.
pub const BOOTSTRAP_FILE: &str = "guesthouse-gaming-bootstrap.sh";
pub const BOOTSTRAP_SERVICE_FILE: &str = "guesthouse-gaming-bootstrap.service";
pub const RUN_FILE: &str = "guesthouse-gaming-run.sh";
pub const RAM_SWAP_FILE: &str = "guesthouse-ram-swap.sh";
pub const RAM_SWAP_SERVICE_FILE: &str = "guesthouse-ram-swap.service";
pub const PROFILE_ENV_FILE: &str = "guesthouse-gaming.sh";

/// What the driver step says when the Fedora graphics driver package could not be fetched.
pub fn driver_download_failed(reason: &str) -> String {
    format!(
        "The Guesthouse graphics driver for Gaming Linux could not be downloaded: {reason} Try again, or open Gaming Linux without it for now."
    )
}

/// Cloud-init `user-data` reusing Fedora's groups and minimal Weston Wayland session.
pub fn user_data_with_ssh(
    account: &str,
    hostname: &str,
    time_zone: &str,
    _desktop: Desktop,
    keyboard: Option<crate::keyboard_layout::Xkb>,
    ssh: bool,
) -> String {
    fedora::user_data_with_ssh(account, hostname, time_zone, Desktop::Weston, keyboard, ssh)
}

pub use debian::meta_data;

/// Environment profile sourced by login shells and `guesthouse-gaming-run`.
/// Enables Kosmodrom Vulkan 1.4, VA-API VideoToolbox (`kosm`), and hardware `EnTSO` for FEX.
pub const PROFILE_ENV: &str = r#"# Guesthouse Gaming Linux environment (Vulkan 1.4 + VA-API + FEX EnTSO + DXVK/vkd3d-proton)
export LIBVA_DRIVER_NAME=kosm
if [ -d /usr/lib64/dri ]; then
    export LIBVA_DRIVERS_PATH=/usr/lib64/dri
fi
if [ -f /opt/kosm-mesa/share/vulkan/icd.d/kosmickrisp_mesa_icd.aarch64.json ] && [ -f /opt/kosm-mesa/share/vulkan/icd.d/kosmickrisp_mesa_icd.x86_64.json ]; then
    export VK_DRIVER_FILES="/opt/kosm-mesa/share/vulkan/icd.d/kosmickrisp_mesa_icd.aarch64.json:/opt/kosm-mesa/share/vulkan/icd.d/kosmickrisp_mesa_icd.x86_64.json"
fi
if [ -r /sys/firmware/qemu_fw_cfg/by_name/opt/com.ruxn.guesthouse/tso/raw ] && [ "$(cat /sys/firmware/qemu_fw_cfg/by_name/opt/com.ruxn.guesthouse/tso/raw 2>/dev/null)" = "1" ]; then
    export FEX_TSOENABLED=1
    export FEX_VECTORTSOENABLED=1
    export FEX_MEMCPYSETTSOENABLED=1
fi
export DXVK_STATE_CACHE_PATH="${XDG_CACHE_HOME:-$HOME/.cache}/dxvk"
export VKD3D_SHADER_CACHE_PATH="${XDG_CACHE_HOME:-$HOME/.cache}/vkd3d-proton"
export VKD3D_CONFIG="dxr11"
"#;

/// Systemd oneshot service activating the paravirtual host `ram-swap` block device at boot.
pub const RAM_SWAP_SERVICE: &str = "\
[Unit]
Description=Guesthouse paravirtual ram-swap activation
DefaultDependencies=no
After=local-fs-pre.target systemd-udev-settle.service
Before=swap.target

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/local/sbin/guesthouse-ram-swap

[Install]
WantedBy=swap.target
";

/// Activates the `guesthouse-vmm` `ram-swap` virtio-blk device (serial `guesthouse-swap`) as
/// high-priority swap whenever attached.
pub const RAM_SWAP_SCRIPT: &str = r#"#!/bin/sh
set -eu
for dev in /dev/disk/by-id/virtio-guesthouse-swap /dev/disk/by-id/virtio-ram-swap /dev/disk/by-id/virtio-swap*; do
    [ -b "$dev" ] || continue
    real=$(readlink -f "$dev")
    if grep -q "^${real}[[:space:]]" /proc/swaps 2>/dev/null; then
        exit 0
    fi
    if ! blkid -o value -s TYPE "$real" 2>/dev/null | grep -qx swap; then
        mkswap -L gh-ram-swap "$real" >/dev/null 2>&1 || continue
    fi
    swapon -p 100 "$real" 2>/dev/null || true
    exit 0
done
exit 0
"#;

/// Systemd service running the turnkey FEX + DXVK/vkd3d-proton bootstrap once network is up.
pub const BOOTSTRAP_SERVICE: &str = "\
[Unit]
Description=Guesthouse Gaming Linux turnkey FEX, DXVK and vkd3d-proton bootstrap
Wants=network-online.target
After=network-online.target guesthouse-driver.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/local/bin/guesthouse-gaming-bootstrap --boot
TimeoutStartSec=20min

[Install]
WantedBy=multi-user.target
";

/// Turnkey FEX + DXVK + vkd3d-proton bootstrapper requiring NO Steam login.
///
/// Subcommands:
///   --boot                       Idempotent first-boot setup (runs as root)
///   status                       Print Vulkan, VA-API, FEX, DXVK, and vkd3d-proton readiness
///   install-prefix <WINEPREFIX>  Install DXVK + vkd3d-proton DLLs into a standalone Wine prefix
pub const BOOTSTRAP_SCRIPT: &str = r#"#!/bin/sh
# Guesthouse Gaming Linux: turnkey FEX + DXVK + vkd3d-proton bootstrap (no Steam login required).
set -eu

OPT_DIR=/opt/guesthouse-gaming
STATE_DIR=/var/lib/guesthouse
STATUS_FILE="$STATE_DIR/gaming-bootstrap.status"
DXVK_VER="2.6.1"
DXVK_URL="https://github.com/doitsujin/dxvk/releases/download/v${DXVK_VER}/dxvk-${DXVK_VER}.tar.gz"
VKD3D_VER="2.14.1"
VKD3D_URL="https://github.com/HansKristian-Work/vkd3d-proton/releases/download/v${VKD3D_VER}/vkd3d-proton-${VKD3D_VER}.tar.zst"

log() { echo "gaming-bootstrap: $*"; }

configure_fex_kosm() {
    if [ -x /usr/lib/kosm-mesa/fex ]; then
        /usr/lib/kosm-mesa/fex on || true
    fi
}

stage_dxvk() {
    dest="$OPT_DIR/dxvk"
    [ -f "$dest/.version" ] && [ "$(cat "$dest/.version")" = "$DXVK_VER" ] && return 0
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    if curl -fsSL --retry 3 --connect-timeout 15 "$DXVK_URL" -o "$tmp/dxvk.tar.gz"; then
        mkdir -p "$dest"
        tar -xzf "$tmp/dxvk.tar.gz" -C "$tmp"
        rm -rf "$dest/x64" "$dest/x32"
        cp -a "$tmp/dxvk-${DXVK_VER}/x64" "$dest/x64"
        cp -a "$tmp/dxvk-${DXVK_VER}/x32" "$dest/x32"
        printf '%s\n' "$DXVK_VER" > "$dest/.version"
        log "staged DXVK $DXVK_VER"
    else
        log "DXVK download skipped (offline or unavailable)"
    fi
    rm -rf "$tmp"
    trap - EXIT
}

stage_vkd3d() {
    dest="$OPT_DIR/vkd3d-proton"
    [ -f "$dest/.version" ] && [ "$(cat "$dest/.version")" = "$VKD3D_VER" ] && return 0
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    if command -v zstd >/dev/null 2>&1 && curl -fsSL --retry 3 --connect-timeout 15 "$VKD3D_URL" -o "$tmp/vkd3d.tar.zst"; then
        mkdir -p "$dest"
        tar --zstd -xf "$tmp/vkd3d.tar.zst" -C "$tmp"
        rm -rf "$dest/x64" "$dest/x86"
        cp -a "$tmp/vkd3d-proton-${VKD3D_VER}/x64" "$dest/x64"
        cp -a "$tmp/vkd3d-proton-${VKD3D_VER}/x86" "$dest/x86"
        printf '%s\n' "$VKD3D_VER" > "$dest/.version"
        log "staged vkd3d-proton $VKD3D_VER"
    else
        log "vkd3d-proton download skipped (offline or zstd missing)"
    fi
    rm -rf "$tmp"
    trap - EXIT
}

fetch_fex_rootfs() {
    user_name=$(head -n 1 /etc/guesthouse/desktop-user 2>/dev/null || true)
    [ -n "$user_name" ] || return 0
    user_home=$(getent passwd "$user_name" | cut -d: -f6 || true)
    [ -n "$user_home" ] || return 0
    if [ -d "$user_home/.fex-emu/RootFS" ] && [ -n "$(ls -A "$user_home/.fex-emu/RootFS" 2>/dev/null)" ]; then
        return 0
    fi
    if command -v FEXRootFSFetcher >/dev/null 2>&1; then
        su - "$user_name" -c "FEXRootFSFetcher -y -x --distro-name=fedora --distro-version=42" || \
        su - "$user_name" -c "FEXRootFSFetcher -y -x" || \
        log "FEXRootFSFetcher deferred (run manually once online)"
    fi
}

install_prefix() {
    prefix=${1:?usage: guesthouse-gaming-bootstrap install-prefix <WINEPREFIX>}
    mkdir -p "$prefix/drive_c/windows/system32" "$prefix/drive_c/windows/syswow64"
    if [ -d "$OPT_DIR/dxvk/x64" ]; then
        for dll in d3d9.dll d3d10core.dll d3d11.dll dxgi.dll; do
            [ -f "$OPT_DIR/dxvk/x64/$dll" ] && cp -f "$OPT_DIR/dxvk/x64/$dll" "$prefix/drive_c/windows/system32/$dll"
            [ -f "$OPT_DIR/dxvk/x32/$dll" ] && cp -f "$OPT_DIR/dxvk/x32/$dll" "$prefix/drive_c/windows/syswow64/$dll"
        done
    fi
    if [ -d "$OPT_DIR/vkd3d-proton/x64" ]; then
        for dll in d3d12.dll d3d12core.dll; do
            [ -f "$OPT_DIR/vkd3d-proton/x64/$dll" ] && cp -f "$OPT_DIR/vkd3d-proton/x64/$dll" "$prefix/drive_c/windows/system32/$dll"
            [ -f "$OPT_DIR/vkd3d-proton/x86/$dll" ] && cp -f "$OPT_DIR/vkd3d-proton/x86/$dll" "$prefix/drive_c/windows/syswow64/$dll"
        done
    fi
    log "installed DXVK and vkd3d-proton into $prefix"
}

write_status() {
    mkdir -p "$STATE_DIR"
    {
        echo "updated=$(date -u '+%Y-%m-%dT%H:%M:%SZ')"
        echo "dxvk=$(cat "$OPT_DIR/dxvk/.version" 2>/dev/null || echo missing)"
        echo "vkd3d_proton=$(cat "$OPT_DIR/vkd3d-proton/.version" 2>/dev/null || echo missing)"
        echo "fex=$(command -v FEXInterpreter >/dev/null 2>&1 && echo ready || echo missing)"
        echo "gamescope=$(command -v gamescope >/dev/null 2>&1 && echo ready || echo missing)"
        echo "vaapi_driver=${LIBVA_DRIVER_NAME:-kosm}"
        echo "tso=$(cat /sys/firmware/qemu_fw_cfg/by_name/opt/com.ruxn.guesthouse/tso/raw 2>/dev/null || echo 0)"
    } > "$STATUS_FILE"
}

case "${1:-status}" in
    --boot)
        mkdir -p "$OPT_DIR" "$STATE_DIR"
        configure_fex_kosm
        stage_dxvk
        stage_vkd3d
        fetch_fex_rootfs
        write_status
        ;;
    install-prefix)
        shift
        install_prefix "$@"
        ;;
    status)
        [ -f "$STATUS_FILE" ] && cat "$STATUS_FILE" || echo "not initialized"
        ;;
    *)
        echo "usage: $0 [--boot | status | install-prefix <WINEPREFIX>]" >&2
        exit 2
        ;;
esac
"#;

/// Convenience launcher wrapping native ARM64, FEX x86-64, or standalone Wine+DXVK/vkd3d-proton
/// commands inside `gamescope` (with clean fallback to direct Wayland/Weston).
pub const RUN_SCRIPT: &str = r#"#!/bin/sh
# Guesthouse Gaming Linux launcher: runs a game or benchmark with Kosmodrom Vulkan, VA-API,
# FEX EnTSO, and optional gamescope fullscreen session (no Steam login required).
set -eu
[ -r /etc/profile.d/guesthouse-gaming.sh ] && . /etc/profile.d/guesthouse-gaming.sh

USE_GAMESCOPE=1
WIDTH=1920
HEIGHT=1080
REFRESH=60

while [ $# -gt 0 ]; do
    case "$1" in
        --no-gamescope) USE_GAMESCOPE=0; shift ;;
        --gamescope) USE_GAMESCOPE=1; shift ;;
        --width) WIDTH=$2; shift 2 ;;
        --height) HEIGHT=$2; shift 2 ;;
        --refresh) REFRESH=$2; shift 2 ;;
        --) shift; break ;;
        *) break ;;
    esac
done

if [ $# -eq 0 ]; then
    echo "usage: $0 [--no-gamescope] [--width W] [--height H] [--refresh HZ] [--] <command...>" >&2
    exit 2
fi

if [ "$USE_GAMESCOPE" = "1" ] && command -v gamescope >/dev/null 2>&1; then
    exec gamescope -f -W "$WIDTH" -H "$HEIGHT" -r "$REFRESH" --adaptive-sync -- "$@"
fi
exec "$@"
"#;

/// Cloud-init first-boot setup script for Gaming Linux (Fedora 45 ARM64 base).
/// Configures lightweight Weston + `gamescope`, fast boot (`GRUB_TIMEOUT=0`), paravirtual
/// `ram-swap`, Kosmodrom Vulkan 1.4 / VA-API env, and turnkey FEX + DXVK/vkd3d-proton bootstrap.
pub const SETUP: &str = r#"#!/bin/sh
# Guesthouse: Gaming Linux first start, run by cloud-init from the seed disc.
set -u
here=$(cd "$(dirname "$0")" && pwd)
account=$1 desktop=$2 layout=$3 variant=${4:-}
log=/var/log/guesthouse/setup.log
mkdir -p /var/log/guesthouse /var/lib/guesthouse /etc/guesthouse /opt/guesthouse-gaming
exec >> "$log" 2>&1
say() { echo "$*" > /dev/ttyAMA0 2>/dev/null || true; }
fail() {
	echo "setup: failed: $1"
	say "guesthouse: setup failed $1"
	say @FAILED@
	exit 1
}
echo "setup: $(date -u '+%Y-%m-%d %H:%M:%S') gaming-linux for $account, desktop $desktop, keyboard $layout $variant"
cat "$here/@ACCOUNT_FILE@" | chpasswd || fail password
case $(getent shadow "$account" | cut -d: -f2) in '$'*) ;; *) fail password ;; esac

install -D -m 0755 "$here/@RUNNER@" /usr/local/sbin/guesthouse-driver || fail service
install -D -m 0644 "$here/@SERVICE@" /etc/systemd/system/@SERVICE@ || fail service
install -D -m 0644 "$here/@DRIVER_RULES@" /etc/udev/rules.d/@DRIVER_RULES@ || fail service
install -D -m 0755 "$here/@SHARE_RUNNER@" /usr/local/sbin/guesthouse-share || fail service
install -D -m 0644 "$here/@SHARE_SERVICE@" /etc/systemd/system/@SHARE_SERVICE@ || fail service
install -D -m 0755 "$here/@AGENT_RUNNER@" /usr/local/sbin/@AGENT_RUNNER@ || fail service
install -D -m 0644 "$here/@AGENT_SERVICE@" /etc/systemd/system/@AGENT_SERVICE@ || fail service
install -D -m 0644 "$here/@PROFILE_ENV@" /etc/profile.d/@PROFILE_ENV@ || fail service
install -D -m 0755 "$here/@RAM_SWAP_RUNNER@" /usr/local/sbin/guesthouse-ram-swap || fail service
install -D -m 0644 "$here/@RAM_SWAP_SERVICE@" /etc/systemd/system/@RAM_SWAP_SERVICE@ || fail service
install -D -m 0755 "$here/@BOOTSTRAP_RUNNER@" /usr/local/bin/guesthouse-gaming-bootstrap || fail service
install -D -m 0644 "$here/@BOOTSTRAP_SERVICE@" /etc/systemd/system/@BOOTSTRAP_SERVICE@ || fail service
install -D -m 0755 "$here/@RUN_RUNNER@" /usr/local/bin/guesthouse-gaming-run || fail service

restorecon -F /usr/local/sbin/guesthouse-driver /etc/systemd/system/@SERVICE@ /etc/udev/rules.d/@DRIVER_RULES@ \
	/usr/local/sbin/guesthouse-share /etc/systemd/system/@SHARE_SERVICE@ \
	/usr/local/sbin/@AGENT_RUNNER@ /etc/systemd/system/@AGENT_SERVICE@ \
	/usr/local/sbin/guesthouse-ram-swap /etc/systemd/system/@RAM_SWAP_SERVICE@ \
	/usr/local/bin/guesthouse-gaming-bootstrap /etc/systemd/system/@BOOTSTRAP_SERVICE@ \
	/usr/local/bin/guesthouse-gaming-run /etc/profile.d/@PROFILE_ENV@ 2> /dev/null || true

systemctl enable @SHARE_SERVICE@ || fail service
systemctl enable @AGENT_SERVICE@ || fail service
systemctl enable @RAM_SWAP_SERVICE@ || fail service
systemctl enable @BOOTSTRAP_SERVICE@ || fail service

# Lightweight Wayland appliance: Weston + gamescope (no heavy desktop environment).
echo "$account" > /etc/guesthouse/desktop-user
rm -f /etc/guesthouse/desktop
localectl set-x11-keymap "$layout" "" "$variant" || echo "setup: localectl did not take $layout $variant"

# Fast boot: remove GRUB menu delay and avoid blocking boot on NetworkManager-wait-online.
if [ -f /etc/default/grub ]; then
	sed -i 's/^GRUB_TIMEOUT=.*/GRUB_TIMEOUT=0/' /etc/default/grub
	grep -q '^GRUB_TIMEOUT=' /etc/default/grub || echo 'GRUB_TIMEOUT=0' >> /etc/default/grub
	grep -q '^GRUB_TIMEOUT_STYLE=' /etc/default/grub || echo 'GRUB_TIMEOUT_STYLE=hidden' >> /etc/default/grub
	grub2-mkconfig -o /boot/grub2/grub.cfg 2>/dev/null || true
fi
systemctl mask NetworkManager-wait-online.service 2>/dev/null || true

# Install gamescope, Vulkan/VA-API tools, FEX, and standalone Wine best-effort (never fail if a
# single optional package is absent in a mirror snapshot).
dnf -y -q --setopt=install_weak_deps=False install gamescope vulkan-tools libva-utils zstd curl tar jq || true
dnf -y -q --setopt=install_weak_deps=False install fex-emu mangohud || true

touch /etc/cloud/cloud-init.disabled
echo "setup: gaming-linux done, kernel $(uname -r)"
say @FINISHED@
"#;

/// `SETUP` with every seed-disc filename and serial marker substituted.
pub fn setup_script() -> String {
    debian::fill(SETUP)
        .replace("@PROFILE_ENV@", PROFILE_ENV_FILE)
        .replace("@RAM_SWAP_RUNNER@", RAM_SWAP_FILE)
        .replace("@RAM_SWAP_SERVICE@", RAM_SWAP_SERVICE_FILE)
        .replace("@BOOTSTRAP_RUNNER@", BOOTSTRAP_FILE)
        .replace("@BOOTSTRAP_SERVICE@", BOOTSTRAP_SERVICE_FILE)
        .replace("@RUN_RUNNER@", RUN_FILE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn assert_valid_posix_sh(name: &str, script: &str) {
        let mut child = Command::new("/bin/sh")
            .arg("-n")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn /bin/sh -n");
        use std::io::Write;
        child.stdin.as_mut().unwrap().write_all(script.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{name} failed sh -n: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn gaming_linux_scripts_have_valid_posix_syntax_and_complete_substitutions() {
        let setup = setup_script();
        assert!(!setup.contains('@'), "unsubstituted placeholder in setup_script");
        assert!(setup.contains("rm -f /etc/guesthouse/desktop"));
        assert!(setup.contains("GRUB_TIMEOUT=0"));
        assert!(setup.contains("guesthouse-ram-swap.service"));
        assert!(setup.contains("guesthouse-gaming-bootstrap.service"));
        assert!(setup.contains("gamescope"));
        assert!(setup.contains("fex-emu"));
        assert!(setup.contains("say guesthouse-install-finished"));

        assert_valid_posix_sh("SETUP", &setup);
        assert_valid_posix_sh("BOOTSTRAP_SCRIPT", BOOTSTRAP_SCRIPT);
        assert_valid_posix_sh("RUN_SCRIPT", RUN_SCRIPT);
        assert_valid_posix_sh("RAM_SWAP_SCRIPT", RAM_SWAP_SCRIPT);
        assert_valid_posix_sh("PROFILE_ENV", PROFILE_ENV);

        assert!(PROFILE_ENV.contains("LIBVA_DRIVER_NAME=kosm"));
        assert!(PROFILE_ENV.contains("FEX_TSOENABLED=1"));
        assert!(PROFILE_ENV.contains("kosmickrisp_mesa_icd.x86_64.json"));
        assert!(RAM_SWAP_SCRIPT.contains("/dev/disk/by-id/virtio-guesthouse-swap"));
        assert!(BOOTSTRAP_SCRIPT.contains("dxvk"));
        assert!(BOOTSTRAP_SCRIPT.contains("vkd3d-proton"));
        assert!(BOOTSTRAP_SCRIPT.contains("install-prefix"));
        assert!(!BOOTSTRAP_SCRIPT.to_ascii_lowercase().contains("steamcmd"));
    }

    #[test]
    fn gaming_linux_user_data_uses_weston_and_fedora_groups() {
        let ud = user_data_with_ssh("gamer", "gaming-linux", "Etc/UTC", Desktop::Gnome, None, false);
        assert!(ud.contains("groups: [adm, audio, video, wheel]"));
        assert!(ud.contains("weston"));
        assert!(!ud.contains("gnome"));
    }

    #[test]
    fn gaming_linux_machine_enables_entso_balloon_ramswap_and_direct_kernel_boot() {
        use crate::install::machine::create_machine;
        use crate::install::plan::Guest;
        use crate::launch::KosmBusServices;
        use crate::store;
        use crate::vmm::native::command_args;

        let root = std::env::temp_dir().join(format!("gh-gaming-linux-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let machines = root.join("Machines");
        std::fs::create_dir_all(&machines).unwrap();

        let id = create_machine(&machines, "Gaming Linux", Guest::GamingLinux, 8, DEFAULT_RAM_MB).unwrap();
        let m = store::find(&machines, &id).unwrap();
        assert_eq!(m.kind, "linux");
        assert!(m.tso, "EnTSO must default ON for Gaming Linux");
        assert!(m.memory_give_back, "virtio-balloon must default ON for Gaming Linux");
        assert_eq!(m.host_swap_mb, Some(DEFAULT_HOST_SWAP_MB), "ram-swap must default ON");
        assert!(m.system_disk_virtio, "virtio-blk system disk must default ON");

        // Before direct-boot kernel/initrd exist on disk, launch falls back safely to UEFI.
        let launch_uefi = m.launch.as_ref().expect("startable");
        assert!(launch_uefi.installer_boot.is_none());
        let args_uefi = command_args(launch_uefi, &launch_uefi.run_dir, None, KosmBusServices::default());
        assert!(args_uefi.windows(2).any(|w| w == ["--tso", "1"]));
        assert!(args_uefi.windows(2).any(|w| w == ["--balloon", "1"]));
        assert!(args_uefi.windows(2).any(|w| w == ["--ram-swap-mb", "4096"]));
        assert!(args_uefi.windows(2).any(|w| w == ["--disk-controller", "virtio"]));
        assert!(!args_uefi.iter().any(|a| a == "--kernel"));

        // Once boot/vmlinuz and boot/initramfs.img are present, native VMM uses direct-kernel boot.
        let boot_dir = machines.join(&id).join(DIRECT_BOOT_DIR);
        std::fs::create_dir_all(&boot_dir).unwrap();
        std::fs::write(machines.join(&id).join(DIRECT_BOOT_KERNEL), b"fake-vmlinuz").unwrap();
        std::fs::write(machines.join(&id).join(DIRECT_BOOT_INITRD), b"fake-initrd").unwrap();
        let m2 = store::find(&machines, &id).unwrap();
        let launch_direct = m2.launch.as_ref().expect("startable");
        assert!(launch_direct.installer_boot.is_some());
        let args_direct =
            command_args(launch_direct, &launch_direct.run_dir, None, KosmBusServices::default());
        assert!(args_direct.windows(2).any(|w| w[0] == "--kernel" && w[1].ends_with(DIRECT_BOOT_KERNEL)));
        assert!(args_direct.windows(2).any(|w| w[0] == "--initrd" && w[1].ends_with(DIRECT_BOOT_INITRD)));
        assert!(args_direct.windows(2).any(|w| w == ["--append", DIRECT_BOOT_CMDLINE]));

        // Path traversal / absolute / empty direct-boot paths are rejected.
        for (k, i) in [
            ("", "boot/initramfs.img"),
            ("boot/vmlinuz", ""),
            ("/etc/passwd", "boot/initramfs.img"),
            ("boot/vmlinuz", "/tmp/initrd"),
            ("../escape", "boot/initramfs.img"),
            ("boot/../../escape", "boot/initramfs.img"),
            ("boot/vmlinuz", "boot/../initramfs.img"),
        ] {
            assert!(
                store::set_direct_boot(&machines, &id, Some(k), Some(i), None).is_err(),
                "expected rejection for kernel={k:?}, initrd={i:?}"
            );
        }

        // Clearing direct boot via store::set_direct_boot removes it cleanly.
        store::set_direct_boot(&machines, &id, None, None, None).unwrap();
        let m3 = store::find(&machines, &id).unwrap();
        assert!(m3.launch.as_ref().unwrap().installer_boot.is_none());

        let _ = std::fs::remove_dir_all(&root);
    }
}
