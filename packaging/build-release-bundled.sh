# Bundled open-source sources, for packaging/build-release.sh, which reads this file in. It isn't run
# on its own. build-release.sh sets the configuration variables and helpers (say, die, has_sha256,
# fetch_kept, fetch_virgl, release_version, pack) before reading this file.
# shellcheck shell=sh

# The files a .dsc lists with their sha256, one "SHA256 NAME" a line, from its Checksums-Sha256 block.
dsc_files() {
    awk '/^Checksums-Sha256:/ { block = 1; next } block && /^ / { print $1, $3; next } { block = 0 }' "$1"
}

# What the image's own apt lists say the .dsc's sha256 is. They come from the signed index, so a .dsc that
# matches can be trusted for the hashes it lists.
dsc_sha256() { # source package, version, .dsc file name
    apt-cache showsrc --only-source "$1" 2>/dev/null | awk -v version="$2" -v file="$3" '
        /^Package:/ { this = 0 } $1 == "Version:" { this = ($2 == version) }
        /^Checksums-Sha256:/ { block = this; next } block && /^ / { if ($3 == file) print $1; next } { block = 0 }' |
        head -n 1
}

# A source package that's already in the folder, from an earlier build, needs no download. Every file has
# to be there with the hash the archive gave it.
sources_present() { # folder, source package, version
    dsc=${2}_${3#*:}.dsc
    want=$(dsc_sha256 "$2" "$3" "$dsc")
    [ -n "$want" ] && has_sha256 "$1/$dsc" "$want" || return 1
    dsc_files "$1/$dsc" | {
        listed=0
        while read -r sha256 file; do
            has_sha256 "$1/$file" "$sha256" || exit 1
            listed=1
        done
        [ "$listed" = 1 ]
    }
}

# apt-get says why a download failed. If it couldn't get through, the version may well still be there.
download_source() { # folder, package=version
    said=$(mktemp)
    if (cd "$1" && apt-get source -q --download-only --only-source "$2") >"$said" 2>&1; then
        cat "$said"
        rm -f "$said"
        return 0
    fi
    cat "$said"
    if grep -qiE 'unable to connect|could not connect|connection failed|connection timed out|temporary failure resolving|could not resolve' "$said"; then
        rm -f "$said"
        die "couldn't reach the archive for $2. It may still have it, so try again when the archive answers."
    fi
    rm -f "$said"
    die "the archive has no $2 any more. Remove the qemu image and build again."
}

# The exact versions the bundled libraries were built from, with Ubuntu's patches and packaging. An
# archive stops listing an old version soon after a new one, and then a newer image is the answer. What's
# already in the folder with the right hashes is used as it is, and anything else there is removed, so
# the bundle holds exactly these.
fetch_library_sources() {
    kept=$(mktemp)
    lists=$OUT/stage/LIBRARIES.txt
    [ ! -f "$OUT/$INSTALLER_LIBS/LIBRARIES.txt" ] || lists="$lists $OUT/$INSTALLER_LIBS/LIBRARIES.txt"
    # shellcheck disable=SC2086 # one or two paths, with no spaces
    awk '$3 != "" && $4 == "source" { print $5 "=" $6 }' $lists | sort -u |
        while read -r wanted; do
            name=${wanted%%=*}
            version=${wanted#*=}
            dsc=${name}_${version#*:}.dsc
            if sources_present "$1" "$name" "$version"; then
                say "reusing $wanted, as it's here already with the right hashes"
            else
                download_source "$1" "$wanted"
            fi
            [ -f "$1/$dsc" ] || die "$wanted didn't arrive."
            printf '%s\n' "$dsc" >>"$kept"
            dsc_files "$1/$dsc" | cut -d ' ' -f 2 >>"$kept"
        done
    for file in "$1"/* "$1"/.[!.]*; do
        [ -e "$file" ] || continue
        grep -qxF "${file##*/}" "$kept" || rm -rf "$file"
    done
    rm -f "$kept"
}

# Only the libraries' sources, into bundled-source/libraries, where the bundled stage will find them.
stage_library_sources() {
    command -v apt-get >/dev/null 2>&1 || die "this stage runs in the image from Containerfile.qemu."
    [ -f "$OUT/stage/LIBRARIES.txt" ] || die "the qemu stage comes first."
    mkdir -p "$OUT/bundled-source/libraries"
    fetch_library_sources "$OUT/bundled-source/libraries"
}

fetch_appimage_runtime_source() {
    printf '%s\n' "$APPIMAGE_RUNTIME_SOURCES" | while read -r file url sha256; do
        fetch_kept "$file" "$url" "$sha256"
        cp "$OUT/downloads/$file" "$1/"
    done
}

fetch_firmware_source() {
    curl -fsSL -o "$1/qemu-${QEMU_TAG#v}.tar.xz" "$QEMU_RELEASE_URL"
    [ "$(sha256sum "$1/qemu-${QEMU_TAG#v}.tar.xz" | cut -d ' ' -f 1)" = "$QEMU_RELEASE_SHA256" ] ||
        die "$QEMU_RELEASE_URL isn't the file it should be."
}

write_sources_note() {
    cat <<EOF
The source of everything in a Guesthouse release that isn't mine and isn't in its source bundle.

libraries/  Ubuntu 24.04's source packages for the libraries in qemu/build/lib, and for the libraries
            and fonts the AppImage's install window carries (xkbcommon, XCB, Wayland's client, DejaVu),
            at the exact versions they were built from: each .dsc with its original source and Ubuntu's changes. debian/rules
            in each is how it was built. To unpack one: dpkg-source -x NAME_VERSION.dsc

virglrenderer/  Upstream's $VIRGL_TAG with $VIRGL_XE_PATCH on it, which libvirglrenderer.so.1 and
            virgl_render_server in qemu/build are built from, with the options in recipes/build-release.sh.

appimage-runtime/  The source of the runtime at the front of the AppImage: the AppImage project's
            type2-runtime at its tag $APPIMAGE_RUNTIME_TAG, unmodified, and the libfuse and squashfuse
            releases its scripts/common/install-dependencies.sh builds it with. libfuse gets the patch
            in the runtime's patches/libfuse. zstd, zlib, mimalloc and musl are Alpine 3.21's, as its
            scripts/docker/Dockerfile says.

firmware/   QEMU's own release of $QEMU_TAG, unmodified. Its pc-bios/ holds the firmware in qemu/pc-bios,
            and roms/ the source of it, with the recipes in roms/Makefile.

recipes/    How the libraries' image and QEMU itself were set up here.

Which library came from which source package:

EOF
    grep -v '^#' "$OUT/stage/LIBRARIES.txt"
}

# Separate from the source bundle, as it's large and building Guesthouse doesn't need it. It's a plain
# tar, as all it holds is packed already.
stage_bundled() {
    command -v apt-get >/dev/null 2>&1 || die "this stage runs in the image from Containerfile.qemu."
    [ -f "$OUT/stage/LIBRARIES.txt" ] || die "the qemu stage comes first."
    name=guesthouse-$(release_version)-bundled-source
    bundle=$OUT/bundled-source
    # The libraries' sources stay, as fetch_library_sources checks each one and reuses what's right.
    [ ! -d "$bundle" ] || find "$bundle" -mindepth 1 -maxdepth 1 ! -name libraries -exec rm -rf {} +
    mkdir -p "$bundle/libraries" "$bundle/firmware" "$bundle/appimage-runtime" "$bundle/recipes"
    fetch_library_sources "$bundle/libraries"
    fetch_firmware_source "$bundle/firmware"
    fetch_appimage_runtime_source "$bundle/appimage-runtime"
    fetch_virgl
    mkdir -p "$bundle/virglrenderer"
    tar -C "$VIRGL_TREE" --exclude=.git -cf - . | tar -C "$bundle/virglrenderer" -xf -
    cp "$REPO/packaging/Containerfile.qemu" "$REPO/packaging/qemu-configure-flags" \
        "$REPO/packaging/build-release.sh" "$REPO/packaging/build-release-bundled.sh" "$bundle/recipes/"
    write_sources_note >"$bundle/SOURCES.txt"
    pack "$bundle" "$name" "$OUT/$name.tar" -cf
    rm -rf "${bundle:?}"
    say "the bundled source is $OUT/$name.tar"
}
