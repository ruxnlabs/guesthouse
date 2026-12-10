#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
#
# Builds Kosmodrom's window, guesthouse-kosm-panel (guest/linux/kosm-panel, a
# GPUI program in the look of the Guesthouse app), in the build VM or on the
# system build-here.sh runs on, for that system's libraries: from the repo in
# ~/panel-src (make-package.sh puts it there; the whole of it, as cargo reads
# every member of the workspace) or in the folder named, with the versions
# Cargo.lock names, into ~/panel-target, which stays, so a second run is
# quicker. The program lands in ~/panel-out, 18 MB of it: the workspace's
# release profile keeps line tables, with which it would be over 200 MB and
# the build's folder several GB more, so this build leaves them out, and
# the program is stripped.
#
# The workspace takes Rust 1.100 or newer (Cargo.toml's rust-version).
# Fedora's own cargo is new enough. Debian 13's is 1.85, so on Debian and
# Ubuntu vm-packages.sh installs rustup instead, and this takes rustup's
# stable toolchain, into the home of whoever builds, the first time.
#
# Usage: vm-panel.sh [REPO]
set -eu
src=${1:-$HOME/panel-src}
target=$HOME/panel-target
out=$HOME/panel-out
if command -v rustup > /dev/null; then
	rustup toolchain install stable --profile minimal
	cargo="rustup run stable cargo"
elif command -v cargo > /dev/null; then
	cargo=cargo
else
	echo "vm-panel: no cargo here (vm-packages.sh installs it), and no PVG_KOSM_PANEL names a program built elsewhere" >&2
	exit 1
fi
echo "vm-panel: $($cargo --version)"
# Two words at most, with no spaces in them.
# shellcheck disable=SC2086
(cd "$src" && CARGO_TARGET_DIR=$target CARGO_PROFILE_RELEASE_DEBUG=false \
	$cargo build --release --locked -p guesthouse-kosm-panel)
rm -rf "$out"
mkdir -p "$out"
cp "$target/release/guesthouse-kosm-panel" "$out/"
strip --strip-unneeded "$out/guesthouse-kosm-panel"
echo "vm-panel: $out/guesthouse-kosm-panel, $(wc -c < "$out/guesthouse-kosm-panel") bytes"
