#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
#
# Builds the Linux guest exec/copy agent, guesthouse-exec-agent
# (guest/linux/exec-agent), in the build VM or on the system build-here.sh
# runs on, for that system's libraries: from the repo in ~/panel-src or the
# folder named, sharing ~/panel-target with vm-panel.sh so dependencies build
# once. The stripped program lands in ~/exec-agent-out/guesthouse-exec-agent.
#
# Usage: vm-exec-agent.sh [REPO]
set -eu
src=${1:-$HOME/panel-src}
target=$HOME/panel-target
out=$HOME/exec-agent-out
if command -v rustup > /dev/null; then
	rustup toolchain install stable --profile minimal
	cargo="rustup run stable cargo"
elif command -v cargo > /dev/null; then
	cargo=cargo
else
	echo "vm-exec-agent: no cargo here (vm-packages.sh installs it), and no PVG_EXEC_AGENT names a program built elsewhere" >&2
	exit 1
fi
echo "vm-exec-agent: $($cargo --version)"
# Two words at most, with no spaces in them.
# shellcheck disable=SC2086
(cd "$src" && CARGO_TARGET_DIR=$target CARGO_PROFILE_RELEASE_DEBUG=false \
	$cargo build --release --locked -p guesthouse-exec-agent)
rm -rf "$out"
mkdir -p "$out"
cp "$target/release/guesthouse-exec-agent" "$out/"
strip --strip-unneeded "$out/guesthouse-exec-agent"
echo "vm-exec-agent: $out/guesthouse-exec-agent, $(wc -c < "$out/guesthouse-exec-agent") bytes"
