#!/bin/bash
# Walks the app's pages on GTK's Broadway backend, which draws in software, with a scratch store.
# Nothing appears on the desktop and nothing touches the GPU. Usage: page-shots.sh FOLDER [HOME]
# HOME is a folder whose files go into the scratch home first: a desktop's gtk.css, say, or the
# app's preferences (.config/guesthouse/app.json).
# Needs a build first: cargo build -p guesthouse-app-gtk --example page_shots --bins
set -e
FOLDER=$(realpath -m "${1:?usage: page-shots.sh FOLDER}")
HERE=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
PROGRAM=${CARGO_TARGET_DIR:-$HERE/../../target}/debug/examples/page_shots
BROADWAY_DISPLAY=${PAGE_SHOTS_DISPLAY:-:49}
BROADWAY_PORT=${PAGE_SHOTS_PORT:-28949}
rm -rf "$FOLDER"
mkdir -p "$FOLDER/home" "$FOLDER/shm" "$FOLDER/program/guest" "$FOLDER/program/qemu/pc-bios" "$FOLDER/shots" "$FOLDER/bin"
if [ -n "$2" ]; then cp -a "$2/." "$FOLDER/home/"; fi
# The walk is also what stands in for QEMU, under QEMU's name.
cp "$PROGRAM" "$FOLDER/bin/qemu"
# Its own place, as a socket's path can't be long, and FOLDER's might be.
RUNTIME=$(mktemp -d)
# The session's services can leave mount points here, and those aren't the walk's result.
trap 'rm -rf "$RUNTIME" 2>/dev/null || true' EXIT
env -i HOME="$FOLDER/home" PATH=/usr/bin XDG_RUNTIME_DIR="$RUNTIME" \
  PAGE_SHOTS_WALK="$PAGE_SHOTS_WALK" GUESTHOUSE_SHARED_MEMORY="$FOLDER/shm" GUESTHOUSE_PROGRAM="$FOLDER/program" QEMU="$FOLDER/bin/qemu" \
  GDK_BACKEND=broadway BROADWAY_DISPLAY=$BROADWAY_DISPLAY GSK_RENDERER=cairo GTK_A11Y=none \
  dbus-run-session -- bash -c "
    gtk4-broadwayd --address 127.0.0.1 --port $BROADWAY_PORT $BROADWAY_DISPLAY >'$FOLDER/broadway.log' 2>&1 &
    daemon=\$!
    sleep 1
    '$PROGRAM' '$FOLDER/shots'
    code=\$?
    kill \$daemon
    exit \$code"
