#!/bin/sh
# Run as a machine made with a desktop installs: the new system gets GNOME or KDE Plasma, drawn by
# the host's GPU through ghkms and Guesthouse's Mesa, and shown in the Windows host's own viewer by
# the presenter. Ubuntu's install.sh runs it from the installer, on the new system at /target;
# Fedora's kickstart runs it inside the new system, at /. The installer's network fetches the
# packages, so the machine is "Installing" until this is done, and a failure fails the install.
#
# ghkms itself is built at the first start by gpu.sh, like dxgkrnl (it needs the running kernel's
# headers); the display manager waits for that (gdm's drop-in below). Hyper-V's own display stays
# for the console, hidden from the compositors.
#
# Usage: desktop.sh gnome|plasma PAYLOAD TARGET USER
#   PAYLOAD holds ghkms-mesa.tar.gz (Guesthouse's Mesa, built for this release) and the presenter.
set -eu
desktop=$1
payload=$2
target=$3
user=$4

say() {
    printf 'guesthouse: desktop: %s\n' "$*" > /dev/ttyS0
    printf 'desktop: %s\n' "$*"
}
in_target() {
    if [ "$target" = / ]; then "$@"; else chroot "$target" "$@"; fi
}

distro=$(. "$target/etc/os-release" && echo "$ID")
case $distro/$desktop in
ubuntu/gnome) packages="gdm3 ubuntu-desktop-minimal" session=ubuntu ;;
ubuntu/plasma) packages="gdm3 kde-plasma-desktop" session=plasma ;;
ubuntu/sway) packages="gdm3 sway swaybg swayidle foot wmenu" session=sway ;;
fedora/gnome) packages="gdm @gnome-desktop" session=gnome ;;
fedora/plasma) packages="gdm @kde-desktop" session=plasma ;;
fedora/sway) packages="gdm sway swaybg foot wmenu" session=sway ;;
*)
    say "no desktop '$desktop' for $distro"
    exit 1
    ;;
esac
[ -f "$payload/ghkms-mesa.tar.gz" ] && [ -f "$payload/guesthouse-presenter" ] || {
    say "no desktop files at $payload"
    exit 1
}

# gdm for both desktops: it's the display manager seen working on ghkms (sddm isn't yet).
say "installing $desktop ($packages) on $distro"
case $distro in
ubuntu)
    # What Guesthouse's Mesa links to (ldd of its libraries on Ubuntu 26.04), as a desktop may not
    # bring all of it; and what gpu.sh builds ghkms and dxgkrnl with.
    curtin in-target --target="$target" -- sh -c \
        'echo "gdm3 shared/default-x-display-manager select gdm3" | debconf-set-selections'
    curtin in-target --target="$target" -- env DEBIAN_FRONTEND=noninteractive apt-get update -q
    curtin in-target --target="$target" -- env DEBIAN_FRONTEND=noninteractive apt-get install -y -q \
        $packages libllvm22 libz3-4 libdisplay-info3 libsensors5 libxml2-16 libedit2 libxshmfence1 \
        libx11-xcb1 libxcb-dri3-0 libxcb-present0 libxcb-randr0 libxcb-sync1 libxcb-xfixes0 \
        libwayland-client0 libdrm2 libexpat1 libzstd1 build-essential git
    curtin in-target --target="$target" -- env DEBIAN_FRONTEND=noninteractive dpkg-reconfigure gdm3 || true
    echo /usr/sbin/gdm3 > "$target/etc/X11/default-display-manager"
    gdm_conf=$target/etc/gdm3/custom.conf
    ;;
fedora)
    # What Guesthouse's Mesa links to (ldd of its libraries on Fedora 45), as a desktop may not bring
    # all of it; and what gpu.sh builds ghkms and dxgkrnl with.
    in_target dnf install -y $packages llvm-libs spirv-tools-libs libdisplay-info lm_sensors-libs libedit \
        libxml2 libxshmfence libX11-xcb libxcb libwayland-client expat zlib-ng-compat libzstd gcc make git
    gdm_conf=$target/etc/gdm/custom.conf
    ;;
esac

say "Guesthouse's Mesa into /opt/ghkms-mesa"
rm -rf "$target/opt/ghkms-mesa"
mkdir -p "$target/opt"
tar -xzf "$payload/ghkms-mesa.tar.gz" -C "$target/opt"
# First in the loader's cache, so every program (kwin_wayland included, which ignores
# LD_LIBRARY_PATH) gets it, and Vulkan programs Dozen. Ubuntu's is lib/x86_64-linux-gnu, Fedora's lib64.
libdir=$(cd "$target/opt/ghkms-mesa" && ls -d lib/x86_64-linux-gnu lib64 2> /dev/null | head -n 1)
echo "/opt/ghkms-mesa/$libdir" > "$target/etc/ld.so.conf.d/00-ghkms-mesa.conf"
in_target ldconfig
mkdir -p "$target/etc/vulkan/icd.d"
cp "$target/opt/ghkms-mesa/share/vulkan/icd.d/dzn_icd.x86_64.json" "$target/etc/vulkan/icd.d/"

say "ghkms as the desktop's display"
echo ghkms > "$target/etc/modules-load.d/ghkms.conf"
cat > "$target/etc/udev/rules.d/70-ghkms.rules" << 'EOF'
# ghkms is the desktop's display; Hyper-V's own stays for the console only.
SUBSYSTEM=="drm", KERNEL=="card*", KERNELS=="ghkms", SYMLINK+="dri/ghkms"
SUBSYSTEM=="drm", KERNEL=="card*", DRIVERS=="hyperv_drm", TAG+="mutter-device-ignore"
EOF
mkdir -p "$target/etc/environment.d"
echo KWIN_DRM_DEVICES=/dev/dri/ghkms > "$target/etc/environment.d/90-ghkms.conf"
# Sway (wlroots) takes its display from WLR_DRM_DEVICES. gdm starts it with pam_env, which reads
# /etc/environment and not environment.d (guess), so it goes in both.
if [ "$desktop" = sway ]; then
    echo WLR_DRM_DEVICES=/dev/dri/ghkms >> "$target/etc/environment.d/90-ghkms.conf"
    grep -q '^WLR_DRM_DEVICES=' "$target/etc/environment" 2> /dev/null ||
        echo WLR_DRM_DEVICES=/dev/dri/ghkms >> "$target/etc/environment"
fi
mkdir -p "$target/etc/guesthouse"
echo "$desktop" > "$target/etc/guesthouse/desktop"

say "the presenter, for the host's viewer"
install -D -m 0755 "$payload/guesthouse-presenter" "$target/usr/lib/guesthouse/guesthouse-presenter"
cp "$target/usr/lib/guesthouse/guesthouse-presenter.service" "$target/etc/systemd/system/"
in_target systemctl enable guesthouse-presenter.service

# gdm is the display manager. A package's own enabling doesn't take inside the installer (seen: gdm
# installed, disabled, no display-manager.service), so it's enabled here, which makes that alias too.
# Fedora's KDE brings Plasma's own login manager, which holds display-manager.service (seen):
# gdm takes it over.
for other in plasmalogin.service sddm.service; do
    in_target systemctl disable "$other" 2> /dev/null || true
done
in_target systemctl enable --force gdm.service
# The display manager starts once gpu.sh has loaded dxgkrnl and ghkms (built at the first start).
mkdir -p "$target/etc/systemd/system/gdm.service.d"
cat > "$target/etc/systemd/system/gdm.service.d/guesthouse.conf" << 'EOF'
[Unit]
Wants=guesthouse-gpu.service
After=guesthouse-gpu.service
EOF

say "signing $user in at start, in the $session session"
mkdir -p "$(dirname "$gdm_conf")"
cat > "$gdm_conf" << EOF
[daemon]
AutomaticLoginEnable=true
AutomaticLogin=$user
WaylandEnable=true
EOF
mkdir -p "$target/var/lib/AccountsService/users"
printf '[User]\nSession=%s\nSystemAccount=false\n' "$session" > "$target/var/lib/AccountsService/users/$user"
home=$target/home/$user
mkdir -p "$home/.config"
echo yes > "$home/.config/gnome-initial-setup-done"
# Ubuntu's initial setup also shows its welcome (--upgrade-user) unless this release's stamp is there.
release=$(. "$target/etc/os-release" && echo "${VERSION_ID:-}")
mkdir -p "$home/.config/gnome-initial-setup"
touch "$home/.config/gnome-initial-setup/upgrade-$release-done"
printf '[Daemon]\nAutolock=false\nLockOnResume=false\n' > "$home/.config/kscreenlockerrc"
# Plasma dims an idle screen and turns it off (seen: a dimmed desktop in the viewer), and sleeps.
printf '[AC][Display]\nDimDisplayWhenIdle=false\nTurnOffDisplayWhenIdle=false\n\n[AC][SuspendAndShutdown]\nAutoSuspendAction=0\n' \
    > "$home/.config/powerdevilrc"
# Plasma's Welcome Center opens at the first login unless it has seen this Plasma (seen on Fedora).
printf '[General]\nLastSeenVersion=99.0.0\nShowUpdatePage=false\n' > "$home/.config/plasma-welcomerc"
in_target chown -R "$user:$user" "/home/$user/.config"
# A virtual machine doesn't sleep or lock on its own: the host's own lock covers it.
in_target systemctl mask sleep.target suspend.target hibernate.target hybrid-sleep.target
mkdir -p "$target/etc/dconf/db/local.d" "$target/etc/dconf/profile"
printf 'user-db:user\nsystem-db:local\n' > "$target/etc/dconf/profile/user"
cat > "$target/etc/dconf/db/local.d/00-guesthouse" << 'EOF'
[org/gnome/desktop/session]
idle-delay=uint32 0

[org/gnome/desktop/screensaver]
lock-enabled=false

[org/gnome/settings-daemon/plugins/power]
sleep-inactive-ac-type='nothing'

[org/gnome/shell]
welcome-dialog-last-shown-version='999'
EOF
in_target dconf update 2> /dev/null || true
in_target systemctl set-default graphical.target
say "done"
