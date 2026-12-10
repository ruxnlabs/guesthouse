#!/bin/sh
# Puts Guesthouse's own packages in a local copy of pkg.ruxn.com/proxmox beside the GPU-PV pve-qemu-kvm,
# and moves a set of them from testing to stable, for the workflows. They copy the repository down
# first, and sign it with publish-repo.sh and copy it up again after.
#
# Usage: packaging/packages/proxmox-set.sh release TREE KEYRING OUT [VERSION]
#        packaging/packages/proxmox-set.sh promote TREE KEYRING NAME=VERSION...
#
# TREE is the repository's folder, and KEYRING the public key, dearmored, that pkg.ruxn.com's indexes are
# signed with.
#
# release fetches the debs of Guesthouse's release VERSION, guesthouse and guesthouse-pve, from Guesthouse's
# apt repository into the folder OUT, and prints the path of each that testing hasn't got yet, one on each
# line. Each is the file that repository has, checked against its signed index, so the attestation of the
# release's packages is this file's too. A release from before guesthouse-pve has guesthouse alone. Without
# VERSION it's the release that guesthouse/latest.json names. packages.yml runs it for each release, and
# proxmox-refresh.yml each day, which brings a release that's missing, as when its job was cancelled.
#
# promote copies one set from testing to stable, once that set has run with a GPU-PV VM on a real card.
# Each NAME=VERSION is a package of the set as testing's index has it, such as guesthouse=0.18.0-1 or
# pve-qemu-kvm=11.1.3-4+gpupv2. The set names each package testing has, so stable never mixes a Guesthouse
# with a QEMU it didn't run with, and guesthouse and guesthouse-pve are of the same release. A package that
# stable has in that version already stays as it is, and after the copy each named version is the newest of
# its package in stable. Everything is checked before anything is copied.
#
# GUESTHOUSE_URL is where Guesthouse's part of pkg.ruxn.com is, for the tests.
set -eu

PKG=${GUESTHOUSE_URL:-https://pkg.ruxn.com/guesthouse}
# The packages a set can hold. Debug symbols aren't published.
NAMES='guesthouse guesthouse-pve pve-qemu-kvm'

say() {
    printf '%s\n' "$*" >&2
}

die() {
    printf 'proxmox-set: %s\n' "$*" >&2
    exit 1
}

# Checks a suite's Packages against its InRelease, given its dists/SUITE folder and what to call it. Only
# what gpgv says the key signed is read, as gpgv takes text around the signed part without a word. A
# Packages that isn't the one InRelease signs stops it, or with a third argument, returns 1.
check_index() {
    what=$1
    dist=$2
    rm -f "$work/Release"
    gpgv --keyring "$keyring" --output "$work/Release" "$dist/InRelease" 2>/dev/null ||
        die "$what's InRelease isn't signed with the key in $keyring."
    hash=$(sha256sum "$dist/main/binary-amd64/Packages" | cut -d ' ' -f 1)
    awk -v hash="$hash" '
        /^[^ ]/ { section = $1 }
        section == "SHA256:" && $1 == hash && $3 == "main/binary-amd64/Packages" { found = 1 }
        END { exit !found }
    ' "$work/Release" && return
    [ $# -lt 3 ] || return 1
    die "$what's Packages isn't the one its InRelease signs."
}

# Each package in an index as NAME VERSION FILENAME SHA256, one on each line.
entries() {
    awk '
        function flush() {
            if (name != "") print name, version, file, sum
            name = version = file = sum = ""
        }
        /^$/ { flush() }
        /^Package: / { name = $2 }
        /^Version: / { version = $2 }
        /^Filename: / { file = $2 }
        /^SHA256: / { sum = $2 }
        END { flush() }
    ' "$1"
}

# The file an index names, as a name with no way out of the pool it has to be in.
file_in() {
    pool=$1
    file=$2
    case $file in
        "$pool"/*.deb) ;;
        *) die "an index puts a package at $file, outside $pool." ;;
    esac
    base=${file#"$pool"/}
    case $base in
        */* | *[!A-Za-z0-9._+~-]*) die "an index names $file, which isn't a package's file name." ;;
    esac
    printf '%s\n' "$base"
}

fetch() {
    curl -fsSL --retry 3 --max-time "$1" -o "$2" "$3" || die "couldn't fetch $3."
}

# The newest build of the release of a package in an index, as guesthouse_0.18.0-2 would follow
# guesthouse_0.18.0-1, as NAME VERSION FILENAME SHA256.
newest_build() {
    entries "$1" | awk -v n="$2" -v v="$3" '
        $1 == n && index($2, v "-") == 1 && substr($2, length(v) + 2) ~ /^[0-9]+$/ {
            print substr($2, length(v) + 2), $0
        }
    ' | sort -n | tail -n 1 | cut -d ' ' -f 2-
}

release() {
    [ $# -ge 3 ] && [ $# -le 4 ] || die "usage: proxmox-set.sh release TREE KEYRING OUT [VERSION]"
    tree=$1
    keyring=$2
    out=$3
    version=${4:-}
    if [ -z "$version" ]; then
        fetch 60 "$work/latest.json" "$PKG/latest.json"
        version=$(sed -n 's/^ *"version": *"\([^"]*\)".*/\1/p' "$work/latest.json")
    fi
    case $version in
        *[!0-9.]* | .* | *. | *..* | '') die "${version:-nothing} isn't a release's version." ;;
    esac
    [ "$(printf '%s' "$version" | tr -cd . | wc -c)" = 2 ] || die "$version isn't a release's version."
    apt=$work/apt/dists/stable
    index=$apt/main/binary-amd64/Packages
    mkdir -p "$apt/main/binary-amd64" "$out"
    # pkg.ruxn.com's cache keeps an index a minute, so right after a release it can still be the one
    # before, or InRelease and Packages from two publishes. It's asked again then, for a few minutes.
    # guesthouse and guesthouse-pve go into the index together, so one is asked for.
    tries=${RELEASE_TRIES:-6}
    while :; do
        fetch 60 "$apt/InRelease" "$PKG/apt/dists/stable/InRelease"
        fetch 60 "$index" "$PKG/apt/dists/stable/main/binary-amd64/Packages"
        line=
        if check_index "Guesthouse's apt repository" "$apt" soft; then
            line=$(newest_build "$index" guesthouse "$version")
        fi
        [ -z "$line" ] || break
        tries=$((tries - 1))
        [ "$tries" -gt 0 ] || break
        say "Guesthouse's apt repository has no guesthouse $version yet, or its index is changing. Asking again in a while."
        sleep "${RELEASE_WAIT:-30}"
    done
    check_index "Guesthouse's apt repository" "$apt"
    [ -n "$line" ] || die "Guesthouse's apt repository has no guesthouse $version."
    # Each is checked before any is named, so a file that isn't right names none.
    taken=
    for name in guesthouse guesthouse-pve; do
        line=$(newest_build "$index" "$name" "$version")
        if [ -z "$line" ]; then
            say "Guesthouse's apt repository has no guesthouse-pve $version, as $version is from before it."
            continue
        fi
        # shellcheck disable=SC2086 # the four words of an entry
        set -f
        set -- $line
        set +f
        base=$(file_in pool/stable "$3")
        if [ -e "$tree/pool/testing/$base" ]; then
            say "testing has $base already."
            continue
        fi
        fetch 1800 "$work/$base" "$PKG/apt/$3"
        echo "$4  $work/$base" | sha256sum -c --quiet >/dev/null 2>&1 || die "$base isn't the file Guesthouse's apt repository names."
        mv "$work/$base" "$out/$base"
        say "$base is Guesthouse's release $version, for testing."
        taken="$taken$out/$base
"
    done
    printf '%s' "$taken"
}

promote() {
    [ $# -ge 3 ] || die "usage: proxmox-set.sh promote TREE KEYRING NAME=VERSION..."
    tree=$1
    keyring=$2
    shift 2
    testing=$tree/dists/testing
    [ -f "$testing/InRelease" ] && [ -f "$testing/main/binary-amd64/Packages" ] || die "$tree has no testing suite."
    check_index testing "$testing"
    entries "$testing/main/binary-amd64/Packages" >"$work/testing"

    # What the set names, checked against testing.
    : >"$work/set"
    for entry in "$@"; do
        name=${entry%%=*}
        version=${entry#*=}
        [ "$name" != "$entry" ] && [ -n "$version" ] || die "$entry isn't NAME=VERSION."
        case " $NAMES " in
            *" $name "*) ;;
            *) die "$name isn't a package of this repository. A set holds $NAMES." ;;
        esac
        case $version in
            *[!0-9A-Za-z.+~:-]* | [!0-9]*) die "$version doesn't look like a version of a package." ;;
        esac
        ! awk -v n="$name" '$1 == n { found = 1 } END { exit !found }' "$work/set" || die "the set names $name twice."
        line=$(awk -v n="$name" -v v="$version" '$1 == n && $2 == v' "$work/testing")
        [ -n "$line" ] || die "testing has no $name $version."
        printf '%s\n' "$line" >>"$work/set"
    done
    # guesthouse-pve's scripts go with the Guesthouse of their release, so the two are of one release.
    gh=$(awk '$1 == "guesthouse" { print $2 }' "$work/set")
    pve=$(awk '$1 == "guesthouse-pve" { print $2 }' "$work/set")
    [ -z "$gh" ] || [ -z "$pve" ] || [ "${gh%-*}" = "${pve%-*}" ] ||
        die "the set has guesthouse $gh and guesthouse-pve $pve, and the two go together from one release."
    awk '$1 !~ /-dbgsym$/ { print $1 }' "$work/testing" | sort -u >"$work/names"
    while read -r name; do
        awk -v n="$name" '$1 == n { found = 1 } END { exit !found }' "$work/set" ||
            die "testing has $name too, and a set names each package testing has, as they go to stable together."
    done <"$work/names"

    new=0
    while read -r name version file sum; do
        base=$(file_in pool/testing "$file")
        [ -f "$tree/$file" ] || die "testing has no $base."
        echo "$sum  $tree/$file" | sha256sum -c --quiet >/dev/null 2>&1 || die "$base isn't the file testing's index names."
        if [ -e "$tree/pool/stable/$base" ]; then
            cmp -s "$tree/$file" "$tree/pool/stable/$base" ||
                die "stable has a $base that isn't testing's, and what's published never changes."
        else
            new=$((new + 1))
        fi
        # Nothing newer of the package may be in stable, or apt there would still take that one.
        for there in "$tree/pool/stable/${name}_"*.deb; do
            [ -f "$there" ] || continue
            other=$(dpkg-deb -f "$there" Version)
            ! dpkg --compare-versions "$other" gt "$version" ||
                die "stable has $name $other, newer than $version, and apt there would keep taking that one."
        done
    done <"$work/set"
    [ "$new" -gt 0 ] || die "stable has each package of this set already."

    mkdir -p "$tree/pool/stable"
    while read -r name version file _; do
        base=${file#pool/testing/}
        if [ -e "$tree/pool/stable/$base" ]; then
            say "$name $version is in stable already, and stays."
            continue
        fi
        cp "$tree/$file" "$tree/pool/stable/$base.new"
        mv "$tree/pool/stable/$base.new" "$tree/pool/stable/$base"
        say "$name $version goes to stable."
    done <"$work/set"
}

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
command=${1:-}
[ $# -gt 0 ] && shift
case $command in
    release) release "$@" ;;
    promote) promote "$@" ;;
    *) die "usage: proxmox-set.sh release TREE KEYRING OUT [VERSION] | promote TREE KEYRING NAME=VERSION..." ;;
esac
