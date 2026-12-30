#!/bin/sh
# Makes a pretend release in FAKE_RELEASES, and an install.sh that names it, the way a real release
# changes the one on main. Its programs are small shell scripts. The scripts put the bridge helper in
# system/ beside FAKE_RELEASES, where root would have put it in /usr/local.
#
# Usage: make-release.sh REPO FAKE_RELEASES VERSION [PARTS]
# PARTS is any of `windows` and `linux`. The script for the release is left as install-VERSION.sh.
set -eu

repo=$1
releases=$2
version=$3
parts=${4:-}
name=guesthouse-$version-x86_64
tree=$releases/tree-$version/$name
system=$(CDPATH='' cd -- "$releases/.." && pwd)/system
helper_folder=$system/libexec/guesthouse
# The app's window's files: a Vulkan driver's and fontconfig's (run.sh's give_window_files).
window=${system%/system}/window

# The scripts as a test runs them, with the helper's folder, AppArmor's files and the kernel's list of
# security modules in reach.
for_tests() {
    sed -e "s|^BRIDGE_HELPER_FOLDER=.*|BRIDGE_HELPER_FOLDER=$helper_folder|" \
        -e "s|^SWTPM_PROFILE=.*|SWTPM_PROFILE=$system/apparmor.d/usr.bin.swtpm|" \
        -e "s|^SWTPM_LOCAL=.*|SWTPM_LOCAL=$system/apparmor.d/local/usr.bin.swtpm|" \
        -e "s|^SECURITY_MODULES=.*|SECURITY_MODULES=$system/lsm|" \
        -e "s|^VULKAN_DRIVER_FOLDERS=.*|VULKAN_DRIVER_FOLDERS=$window/vulkan/icd.d|" \
        -e "s|^FONTCONFIG_FILE=.*|FONTCONFIG_FILE=$window/fonts/fonts.conf|" \
        -e "s|^CA_BUNDLES=.*|CA_BUNDLES=$releases/ca.pem|" "$@"
}

mkdir -p "$tree/qemu/build" "$tree/qemu/pc-bios" "$tree/share" "$releases/v$version"
# The CA certificates curl would check a server with; the stand-in curl needs none, the script asks.
[ -s "$releases/ca.pem" ] || printf 'a stand-in CA bundle\n' >"$releases/ca.pem"
for program in guesthouse guesthouse-vm guesthouse-screen guesthouse-screen-no-hdr guesthouse-daemon guesthouse-jail guesthouse-task guesthouse-share guesthouse-agent-broker guesthouse-exec-agent; do
    printf '#!/bin/sh\necho "%s %s"\n' "$program" "$version" >"$tree/$program"
done
printf '#!/bin/sh\necho "qemu %s"\n' "$version" >"$tree/qemu/build/qemu-system-x86_64"
# The same in every release unless a test says otherwise, as QEMU's helper rarely changes.
printf '#!/bin/sh\necho "bridge helper %s"\n' "${HELPER_VERSION:-1}" >"$tree/qemu/build/qemu-bridge-helper"
# Guesthouse's clock helper, only in a release a test makes with one.
if [ -n "${CLOCK_HELPER_VERSION:-}" ]; then
    printf '#!/bin/sh\necho "clock helper %s"\n' "$CLOCK_HELPER_VERSION" >"$tree/guesthouse-clock-helper"
    chmod +x "$tree/guesthouse-clock-helper"
fi
echo bios >"$tree/qemu/pc-bios/bios.bin"
cat >"$tree/guesthouse-check" <<'CHECK'
#!/bin/sh
printf 'check\tok\tVirtualization\t/dev/kvm can be opened.\t\n'
[ -z "${FAKE_GTK:-}" ] || printf 'gtk\t%s\n' "$FAKE_GTK"
if [ -n "${FAKE_GPU_REFUSED:-}" ]; then
    printf 'check\tfailed\tHost driver branch\t%s\tGPU machines stay off until the branches match.\n' "$FAKE_GPU_REFUSED"
    printf 'gpu\tno\n'
else
    printf 'gpu\tyes\n'
fi
printf 'amd\t%s\n' "${FAKE_AMD:-no}"
printf 'intel\t%s\n' "${FAKE_INTEL:-no}"
CHECK
chmod +x "$tree"/guesthouse* "$tree/qemu/build/qemu-system-x86_64" "$tree/qemu/build/qemu-bridge-helper"
cp "$repo/linux/app/data/io.github.xnixy.Guesthouse.desktop" "$tree/share/"
cp -R "$repo/linux/app/data/icons" "$tree/share/"
for script in install.sh uninstall.sh; do
    for_tests "$repo/$script" >"$tree/$script"
done
printf 'adw_new_thing\ngtk_new_thing\n' >"$tree/needs-symbols"
for part in $parts; do
    case $part in
        windows) mkdir -p "$tree/guest" && echo script >"$tree/guest/setup.ps1" ;;
        linux) mkdir -p "$tree/linux/setup/seed" && echo seed >"$tree/linux/setup/seed/meta-data" ;;
    esac
done
printf 'version=%s\ncommit=test\nglibc=2.30\nparts=app %s\n' "$version" "$parts" >"$tree/RELEASE"

tar -C "$releases/tree-$version" -cJf "$releases/v$version/$name.tar.xz" "$name"
: >"$releases/v$version/guesthouse-$version-source.tar.xz"
payload=$(sha256sum "$releases/v$version/$name.tar.xz" | cut -d ' ' -f 1)
source=$(sha256sum "$releases/v$version/guesthouse-$version-source.tar.xz" | cut -d ' ' -f 1)
sed -e "s/^RELEASE_VERSION=.*/RELEASE_VERSION=\"$version\"/" \
    -e "s/^PAYLOAD_SHA256=.*/PAYLOAD_SHA256=\"$payload\"/" \
    -e "s/^SOURCE_SHA256=.*/SOURCE_SHA256=\"$source\"/" \
    "$repo/install.sh" | for_tests >"$releases/install-$version.sh"
