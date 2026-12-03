#!/bin/sh
# Builds ghkms, the desktop's display on a guest made with a desktop, for the running kernel, and
# installs it. Its source is beside this script. gpu.sh runs this whenever the running kernel has
# no ghkms, as after a kernel update, once dxgkrnl's build has put the compiler and headers in.
set -eu
kernel=$(uname -r)
here=$(dirname "$0")
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

export DEBIAN_FRONTEND=noninteractive
[ -d "/lib/modules/$kernel/build" ] || {
    apt-get update
    apt-get install -y --no-install-recommends build-essential "linux-headers-$kernel"
}
cp "$here"/Kbuild "$here"/*.c "$here"/*.h "$work/"
make -C "/lib/modules/$kernel/build" M="$work" modules
install -D -m 0644 "$work/ghkms.ko" "/lib/modules/$kernel/updates/ghkms.ko"
depmod -a "$kernel"
