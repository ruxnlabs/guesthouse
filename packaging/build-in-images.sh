#!/bin/sh
# Builds a release the way it's published, each part in the image it has to be built in. QEMU and its
# libraries take the glibc of their image, so they're built on the oldest system a release runs on, and
# so are the app's window and the screen, as GPUI and the screen call more of it. The daemon and the
# helpers call little of glibc, so they're built on something newer.
#
# Usage: packaging/build-in-images.sh [--out FOLDER] [--display-driver FOLDER] [--mcp-dir FOLDER]
#        [--tools FOLDER] [STAGE...]
# The stages are build-release.sh's. It needs podman or docker and no root, and publishes nothing.
# A release needs the built display driver, and build-release.sh says what that is.
# --tools names the folder holding Guesthouse Tools signed, as build-release.sh's GUESTHOUSE_TOOLS does:
# the payload stage then gives the guests those signed files.
set -eu

# The oldest glibc a release promises to run on. Ubuntu 24.04 has this one.
GLIBC_CEILING=2.39

REPO=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
OUT=$REPO/build/release
DISPLAY_DRIVER=${GUESTHOUSE_DISPLAY_DRIVER:-}
MCP_DIR=${GUESTHOUSE_MCP_DIR:-}
TOOLS=${GUESTHOUSE_TOOLS:-}

die() {
    printf 'build-in-images: %s\n' "$*" >&2
    exit 1
}

find_engine() {
    ENGINE=$(command -v podman || command -v docker) || die "this needs podman or docker."
    case ${ENGINE##*/} in
        podman) AS_USER=--userns=keep-id ;;
        *) AS_USER=--user=$(id -u):$(id -g) ;;
    esac
}

# Named after its definition, so a change to one can't quietly use an image from before it.
make_image() {
    tag=guesthouse-build-$1:$(sha256sum <"$REPO/packaging/$2" | cut -c 1-12)
    "$ENGINE" image inspect "$tag" >/dev/null 2>&1 ||
        "$ENGINE" build -t "$tag" -f "$REPO/packaging/$2" "$REPO/packaging" >&2
    printf '%s' "$tag"
}

# A clone holds exactly what's committed, and a git worktree's .git points outside any mount. An
# unpacked source bundle has no git, and is what it is.
find_tree() {
    TREE=$REPO
    [ -e "$REPO/.git" ] || return 0
    [ -z "$(git -C "$REPO" status --porcelain)" ] ||
        die "there are uncommitted changes, and a release must be rebuildable from its tag"
    TREE=$OUT/tree
    [ ! -d "$TREE" ] || rm -rf "${TREE:?}"
    git clone -q "$REPO" "$TREE"
}

in_image() {
    driver_mount=
    driver_flag=
    if [ -n "$DISPLAY_DRIVER" ]; then
        driver_mount="-v $DISPLAY_DRIVER:$DISPLAY_DRIVER:ro"
        driver_flag="--display-driver $DISPLAY_DRIVER"
    fi
    mcp_mount=
    mcp_env=
    if [ -n "$MCP_DIR" ]; then
        mcp_mount="-v $MCP_DIR:$MCP_DIR:ro"
        mcp_env="-e GUESTHOUSE_MCP_DIR=$MCP_DIR"
    fi
    tools_mount=
    tools_env=
    if [ -n "$TOOLS" ]; then
        tools_mount="-v $TOOLS:$TOOLS:ro"
        tools_env="-e GUESTHOUSE_TOOLS=$TOOLS"
    fi
    # BUILD_JOBS keeps a build to that many jobs at once, cargo's and ninja's, so a PC someone is using
    # keeps room. CARGO_BUILD_JOBS alone still goes to cargo.
    jobs_env=
    [ -z "${CARGO_BUILD_JOBS:-${BUILD_JOBS:-}}" ] || jobs_env="-e CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-$BUILD_JOBS}"
    [ -z "${BUILD_JOBS:-}" ] || jobs_env="$jobs_env -e BUILD_JOBS=$BUILD_JOBS"
    # shellcheck disable=SC2086 # empty, or a flag and its value, and no folder here has a space
    "$ENGINE" run --rm --security-opt label=disable "$AS_USER" -e "HOME=$OUT/home" $jobs_env \
        -e "CARGO_TARGET_DIR=$OUT/target" -v "$OUT:$OUT" -v "$TREE:$TREE" $driver_mount $mcp_mount $mcp_env \
        $tools_mount $tools_env -w "$TREE" "$1" \
        nice -n 19 sh packaging/build-release.sh --out "$OUT" $driver_flag "$2"
}

image_for() {
    case $1 in
        qemu | bundled | installer-libs) printf '%s' "$QEMU_IMAGE" ;;
        window) printf '%s' "$WINDOW_IMAGE" ;;
        *) printf '%s' "$APP_IMAGE" ;;
    esac
}

# The QEMU and window images make this promise, and the app image keeps to it, so a change that breaks it stops here and not on someone's PC.
check_glibc_ceiling() {
    [ -f "$OUT/stage/RELEASE" ] || return 0
    needed=$(sed -n 's/^glibc=//p' "$OUT/stage/RELEASE")
    highest=$(printf '%s\n%s\n' "$needed" "$GLIBC_CEILING" | sort -V | tail -n 1)
    [ "$highest" = "$GLIBC_CEILING" ] ||
        die "this release needs glibc $needed, and it must run on $GLIBC_CEILING."
    printf 'this release needs glibc %s\n' "$needed"
}

# What's in the payload but isn't ours has to go out with its source, or not at all.
check_bundled_source() {
    [ -f "$OUT/SHA256SUMS" ] || return 0
    grep -q 'bundled-source' "$OUT/SHA256SUMS" ||
        die "SHA256SUMS has no bundled source, and a release can't go out without it."
}

# A PC's own build goes on without a vkd3d that compiles GPUI's shaders, and its guests without the
# window app. Here the shaders image compiles them before the payload, so a payload that lacks the
# window app means that step broke.
check_guest_window_app() {
    [ -f "$OUT/stage/guest/guesthouse-guest.exe" ] || return 0
    [ -f "$OUT/stage/guest/guesthouse-guest-app.exe" ] ||
        die "this payload has no window app for the guest, guest/guesthouse-guest-app.exe."
}

# The app's window is a stage of its own, so a payload named without it would go out with no app.
refuse_a_payload_with_no_app() {
    named=" $* "
    case $named in *" payload "*) ;; *) return 0 ;; esac
    for part in "window:guesthouse-screen" "window:guesthouse"; do
        case $named in *" ${part%%:*} "*) continue ;; esac
        [ -f "$OUT/stage/${part#*:}" ] || die "a payload needs the ${part%%:*} stage first: $OUT/stage has no ${part#*:}."
    done
}

# Found out now, and not at the end of a build that takes hours.
refuse_a_release_with_no_driver() {
    for stage in "$@"; do
        [ "$stage" != source ] || [ -n "$DISPLAY_DRIVER" ] ||
            die "a release can't go out without the display driver. Name the build with --display-driver."
    done
    [ -z "$DISPLAY_DRIVER" ] ||
        sh "$REPO/packaging/build-release.sh" --out "$OUT" --display-driver "$DISPLAY_DRIVER" check-driver
}

main() {
    while [ $# -gt 0 ]; do
        case $1 in
            --out)
                OUT=$2
                shift 2
                ;;
            --display-driver)
                [ -d "$2" ] || die "there's no folder called $2."
                DISPLAY_DRIVER=$(CDPATH='' cd -- "$2" && pwd)
                shift 2
                ;;
            --mcp-dir)
                [ -d "$2" ] || die "there's no folder called $2."
                MCP_DIR=$(CDPATH='' cd -- "$2" && pwd)
                shift 2
                ;;
            --tools)
                [ -d "$2" ] || die "there's no folder called $2."
                TOOLS=$2
                shift 2
                ;;
            *) break ;;
        esac
    done
    if [ -n "$MCP_DIR" ]; then
        MCP_DIR=$(CDPATH='' cd -- "$MCP_DIR" && pwd)
        [ -f "$MCP_DIR/ruxn-mcp" ] || die "$MCP_DIR has no ruxn-mcp binary."
    fi
    [ -z "$TOOLS" ] || TOOLS=$(CDPATH='' cd -- "$TOOLS" && pwd)
    # The bundled source has the install window's libraries' too, so it comes after them.
    [ $# -gt 0 ] || set -- qemu app window installer-libs bundled payload appimage source
    refuse_a_release_with_no_driver "$@"
    refuse_a_payload_with_no_app "$@"
    find_engine
    QEMU_IMAGE=$(make_image qemu Containerfile.qemu)
    APP_IMAGE=$(make_image app Containerfile)
    WINDOW_IMAGE=$(make_image window Containerfile.window)
    SHADERS_IMAGE=$(make_image shaders Containerfile.shaders)
    mkdir -p "$OUT/home"
    find_tree
    for stage in "$@"; do
        # The payload's window app for the guest takes GPUI's shaders compiled, which only this image does.
        [ "$stage" != payload ] || in_image "$SHADERS_IMAGE" guest-shaders
        in_image "$(image_for "$stage")" "$stage"
    done
    check_glibc_ceiling
    check_guest_window_app
    check_bundled_source
}

{ main "$@"; }
