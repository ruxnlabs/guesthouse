#!/bin/bash
# Tests packaging/packages/proxmox-set.sh on made-up repositories, with tiny packages and a key made for the
# test. For release: that it takes a release's newest build of guesthouse and guesthouse-pve from Guesthouse's
# apt repository on a file: URL, of the release latest.json names when it's given none, guesthouse alone for a
# release from before guesthouse-pve, nothing that testing has, and nothing that the signed index doesn't name. For promote: that a set goes to stable whole, that it has to name each package testing
# has, that a package stable has already stays, and that nothing is copied when testing's signature, its
# index or a file isn't what it should be, or when stable has something newer.
#
# Usage: tests/packages/proxmox-set.sh
set -u

HERE=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
REPO=$(CDPATH='' cd -- "$HERE/../.." && pwd)
SCRIPT=$REPO/packaging/packages/proxmox-set.sh
WORK=$(mktemp -d)
trap 'gpgconf --homedir "$WORK/gnupg" --kill all 2>/dev/null; rm -rf "$WORK"' EXIT
failed=0

fail() {
    printf 'FAILED: %s\n' "$*"
    failed=1
}

# A key for the indexes, and another one that isn't it.
export GNUPGHOME=$WORK/gnupg
mkdir -m 700 "$GNUPGHOME"
make_key() {
    gpg --batch --quiet --passphrase '' --quick-gen-key "$1 <$1@example.invalid>" ed25519 sign never 2>/dev/null
    gpg --batch --quiet --export "$1@example.invalid" >"$WORK/$1.gpg"
}
make_key right
make_key wrong

# A package of NAME and VERSION, with something of its own in it so no two are the same file.
deb() {
    name=$1
    version=$2
    arch=amd64
    [ "$name" = guesthouse-pve ] && arch=all
    dir=$WORK/debs/$name-$version
    mkdir -p "$dir/DEBIAN" "$dir/usr/share/doc/$name"
    printf 'Package: %s\nVersion: %s\nArchitecture: %s\nMaintainer: test <test@example.invalid>\nDescription: test\n' \
        "$name" "$version" "$arch" >"$dir/DEBIAN/control"
    printf '%s %s %s\n' "$name" "$version" "${3:-}" >"$dir/usr/share/doc/$name/what"
    out=$WORK/debs/${name}_${version#*:}_$arch.deb
    dpkg-deb --root-owner-group --build "$dir" "$out" >/dev/null
    printf '%s\n' "$out"
}

# A suite of a repository at ROOT with the packages NAME=VERSION given, in pool/SUITE, its index signed
# with the right key.
suite() {
    root=$1
    name=$2
    shift 2
    mkdir -p "$root/pool/$name" "$root/dists/$name/main/binary-amd64"
    index=$root/dists/$name/main/binary-amd64/Packages
    : >"$index"
    for entry in "$@"; do
        file=$(deb "${entry%%=*}" "${entry#*=}")
        cp "$file" "$root/pool/$name/"
        base=${file##*/}
        printf 'Package: %s\nVersion: %s\nFilename: pool/%s/%s\nSize: %s\nSHA256: %s\n\n' \
            "${entry%%=*}" "${entry#*=}" "$name" "$base" "$(stat -c %s "$file")" "$(sha256sum "$file" | cut -d ' ' -f 1)" >>"$index"
    done
    sign "$root/dists/$name" right
}

sign() {
    index=$1/main/binary-amd64/Packages
    printf 'Origin: ruxn labs\nSuite: %s\nSHA256:\n %s %s main/binary-amd64/Packages\n' \
        "${1##*/}" "$(sha256sum "$index" | cut -d ' ' -f 1)" "$(stat -c %s "$index")" >"$1/Release"
    gpg --batch --yes --quiet --local-user "$2@example.invalid" --clearsign -o "$1/InRelease" "$1/Release"
}

# Proxmox's repository, whose testing has the packages given.
tree() {
    rm -rf "$WORK/tree" "$WORK/debs"
    suite "$WORK/tree" testing "$@"
    mkdir -p "$WORK/tree/pool/stable"
}

# A package that stable has already, as testing's file or one of its own.
in_stable() {
    if [ "${3:-}" = other ]; then
        cp "$(deb "$1" "$2" other)" "$WORK/tree/pool/stable/"
    else
        cp "$WORK/tree/pool/testing/${1}_${2#*:}_"*.deb "$WORK/tree/pool/stable/"
    fi
}

promote() {
    sh "$SCRIPT" promote "$WORK/tree" "$WORK/right.gpg" "$@" >"$WORK/out" 2>&1
}

stable_has() {
    (cd "$WORK/tree/pool/stable" && ls) | sort | tr '\n' ' ' | sed 's/ $//'
}

# Promotes and expects it to stop with WORDS in what it says, and stable as it was.
refuses() {
    words=$1
    shift
    before=$(stable_has)
    if promote "$@"; then
        fail "promote $* went through: $(cat "$WORK/out")"
    elif ! grep -qF "$words" "$WORK/out"; then
        fail "promote $* stopped, but not because $words: $(cat "$WORK/out")"
    fi
    [ "$(stable_has)" = "$before" ] || fail "promote $* stopped, but changed stable: $(stable_has)"
}

# Text before and after the signed part of an InRelease that names other Packages. gpgv takes both.
smuggle() {
    index=$1/main/binary-amd64/Packages
    printf 'Package: guesthouse\nVersion: 0.18.0-1\nFilename: pool/x/guesthouse_0.18.0-1_amd64.deb\nSHA256: 00\n\n' >>"$index"
    line=$(printf ' %s %s main/binary-amd64/Packages' "$(sha256sum "$index" | cut -d ' ' -f 1)" "$(stat -c %s "$index")")
    { printf 'SHA256:\n%s\n' "$line"; cat "$1/InRelease"; printf 'SHA256:\n%s\n' "$line"; } >"$WORK/smuggled"
    mv "$WORK/smuggled" "$1/InRelease"
    gpgv --keyring "$WORK/right.gpg" "$1/InRelease" 2>/dev/null || fail "gpgv doesn't take text around the signed part, so the test shows nothing."
}

set_now='guesthouse=0.18.0-1 pve-qemu-kvm=11.1.3-4+gpupv2'

# promote: the whole set goes, and a debug package or an older build in testing needn't be named.
tree guesthouse=0.18.0-1 pve-qemu-kvm=11.1.3-4+gpupv1 pve-qemu-kvm=11.1.3-4+gpupv2 pve-qemu-kvm-dbgsym=11.1.3-4+gpupv2
# shellcheck disable=SC2086 # the set is words
promote $set_now || fail "the set didn't go: $(cat "$WORK/out")"
[ "$(stable_has)" = 'guesthouse_0.18.0-1_amd64.deb pve-qemu-kvm_11.1.3-4+gpupv2_amd64.deb' ] ||
    fail "stable has $(stable_has) after the set went."
cmp -s "$WORK/tree/pool/testing/pve-qemu-kvm_11.1.3-4+gpupv2_amd64.deb" "$WORK/tree/pool/stable/pve-qemu-kvm_11.1.3-4+gpupv2_amd64.deb" ||
    fail "stable's file isn't testing's."
# shellcheck disable=SC2086
refuses 'stable has each package of this set already' $set_now

# A set names each package testing has, and only those.
tree guesthouse=0.18.0-1 guesthouse-pve=0.18.0-1 pve-qemu-kvm=11.1.3-4+gpupv2
# shellcheck disable=SC2086
refuses 'testing has guesthouse-pve too' $set_now
refuses 'testing has guesthouse too' pve-qemu-kvm=11.1.3-4+gpupv2
refuses 'testing has no pve-qemu-kvm 11.1.3-4+gpupv3' guesthouse=0.18.0-1 guesthouse-pve=0.18.0-1 pve-qemu-kvm=11.1.3-4+gpupv3
refuses "isn't a package of this repository" guesthouse=0.18.0-1 guesthouse-pve=0.18.0-1 pve-qemu-kvm=11.1.3-4+gpupv2 bash=5.2
refuses 'names guesthouse twice' guesthouse=0.18.0-1 guesthouse=0.18.0-1 guesthouse-pve=0.18.0-1 pve-qemu-kvm=11.1.3-4+gpupv2
refuses "isn't NAME=VERSION" guesthouse guesthouse-pve=0.18.0-1 pve-qemu-kvm=11.1.3-4+gpupv2
refuses "doesn't look like a version" 'guesthouse=0.18.0-1;x' guesthouse-pve=0.18.0-1 pve-qemu-kvm=11.1.3-4+gpupv2
refuses "doesn't look like a version" "guesthouse=0.18.0-1
x" guesthouse-pve=0.18.0-1 pve-qemu-kvm=11.1.3-4+gpupv2
# guesthouse and guesthouse-pve go together from one release.
tree guesthouse=0.18.0-1 guesthouse-pve=0.17.0-1 guesthouse-pve=0.18.0-1 pve-qemu-kvm=11.1.3-4+gpupv2
refuses 'the set has guesthouse 0.18.0-1 and guesthouse-pve 0.17.0-1' guesthouse=0.18.0-1 guesthouse-pve=0.17.0-1 pve-qemu-kvm=11.1.3-4+gpupv2
promote guesthouse=0.18.0-1 guesthouse-pve=0.18.0-1 pve-qemu-kvm=11.1.3-4+gpupv2 || fail "the set of three didn't go: $(cat "$WORK/out")"
grep -q '^guesthouse-pve_0.18.0-1_all.deb$' <(cd "$WORK/tree/pool/stable" && ls) || fail "guesthouse-pve, for all architectures, isn't in stable."

# A package stable has in that version stays, and the rest of the set goes.
tree guesthouse=0.18.0-1 pve-qemu-kvm=11.1.3-4+gpupv3
in_stable guesthouse 0.18.0-1
promote guesthouse=0.18.0-1 pve-qemu-kvm=11.1.3-4+gpupv3 || fail "a set with a package stable has didn't go: $(cat "$WORK/out")"
grep -q 'guesthouse 0.18.0-1 is in stable already' "$WORK/out" || fail "it doesn't say guesthouse stays: $(cat "$WORK/out")"
[ "$(stable_has)" = 'guesthouse_0.18.0-1_amd64.deb pve-qemu-kvm_11.1.3-4+gpupv3_amd64.deb' ] || fail "stable has $(stable_has)."

# What stable has under the same name but other content, or newer, stops it. An epoch counts.
tree guesthouse=0.18.0-1 pve-qemu-kvm=11.1.3-4+gpupv2
in_stable guesthouse 0.18.0-1 other
# shellcheck disable=SC2086
refuses "stable has a guesthouse_0.18.0-1_amd64.deb that isn't testing's" $set_now
tree guesthouse=0.18.0-1 pve-qemu-kvm=11.1.3-4+gpupv2
in_stable pve-qemu-kvm 11.1.3-4+gpupv10 other
# shellcheck disable=SC2086
refuses 'stable has pve-qemu-kvm 11.1.3-4+gpupv10, newer than 11.1.3-4+gpupv2' $set_now
tree guesthouse=0.18.0-1 pve-qemu-kvm=1:11.1.3-4+gpupv2
in_stable pve-qemu-kvm 11.1.3-4+gpupv9 other
promote guesthouse=0.18.0-1 pve-qemu-kvm=1:11.1.3-4+gpupv2 || fail "a version with an epoch didn't go: $(cat "$WORK/out")"
tree guesthouse=0.18.0-1 pve-qemu-kvm=11.1.3-4+gpupv9
in_stable pve-qemu-kvm 1:11.1.3-4+gpupv1 other
refuses 'stable has pve-qemu-kvm 1:11.1.3-4+gpupv1, newer than 11.1.3-4+gpupv9' guesthouse=0.18.0-1 pve-qemu-kvm=11.1.3-4+gpupv9

# testing's signature, its index and its files are checked before anything is copied.
tree guesthouse=0.18.0-1 pve-qemu-kvm=11.1.3-4+gpupv2
sign "$WORK/tree/dists/testing" wrong
# shellcheck disable=SC2086
refuses "testing's InRelease isn't signed with the key" $set_now
tree guesthouse=0.18.0-1 pve-qemu-kvm=11.1.3-4+gpupv2
printf '\n' >>"$WORK/tree/dists/testing/main/binary-amd64/Packages"
# shellcheck disable=SC2086
refuses "testing's Packages isn't the one its InRelease signs" $set_now
tree guesthouse=0.18.0-1 pve-qemu-kvm=11.1.3-4+gpupv2
smuggle "$WORK/tree/dists/testing"
# shellcheck disable=SC2086
refuses "testing's Packages isn't the one its InRelease signs" $set_now
tree guesthouse=0.18.0-1 pve-qemu-kvm=11.1.3-4+gpupv2
cp "$(deb pve-qemu-kvm 11.1.3-4+gpupv2 other)" "$WORK/tree/pool/testing/"
# shellcheck disable=SC2086
refuses "pve-qemu-kvm_11.1.3-4+gpupv2_amd64.deb isn't the file testing's index names" $set_now
for odd in pool/stable/../testing/guesthouse_0.18.0-1_amd64.deb pool/testing/../stable/guesthouse_0.18.0-1_amd64.deb; do
    tree guesthouse=0.18.0-1 pve-qemu-kvm=11.1.3-4+gpupv2
    sed -i "s|Filename: pool/testing/guesthouse_0.18.0-1_amd64.deb|Filename: $odd|" "$WORK/tree/dists/testing/main/binary-amd64/Packages"
    sign "$WORK/tree/dists/testing" right
    # shellcheck disable=SC2086
    refuses "$odd" $set_now
done

# release: Guesthouse's apt repository on a file: URL, with two builds of 0.18.0 and an older release, and
# no guesthouse-pve, as before it was made.
apt_has() {
    rm -rf "$WORK/pkg" "$WORK/new"
    suite "$WORK/pkg/apt" stable "$@"
    printf '{\n  "version": "0.18.0",\n  "notes": "x"\n}\n' >"$WORK/pkg/latest.json"
}
release() {
    GUESTHOUSE_URL=file://$WORK/pkg RELEASE_TRIES=2 RELEASE_WAIT=0 sh "$SCRIPT" release "$WORK/tree" "$WORK/right.gpg" "$WORK/new" "$@" 2>"$WORK/out"
}
tree pve-qemu-kvm=11.1.3-4+gpupv2
apt_has guesthouse=0.17.0-1 guesthouse=0.18.0-1 guesthouse=0.18.0-2 guesthouse=0.18.10-1
took=$(release) || fail "release stopped: $(cat "$WORK/out")"
[ "$took" = "$WORK/new/guesthouse_0.18.0-2_amd64.deb" ] || fail "release took ${took:-nothing} for latest.json's 0.18.0."
cmp -s "$took" "$WORK/pkg/apt/pool/stable/guesthouse_0.18.0-2_amd64.deb" || fail "release's file isn't the apt repository's."
took=$(release 0.17.0) || fail "release 0.17.0 stopped: $(cat "$WORK/out")"
[ "$took" = "$WORK/new/guesthouse_0.17.0-1_amd64.deb" ] || fail "release 0.17.0 took ${took:-nothing}."
cp "$WORK/pkg/apt/pool/stable/guesthouse_0.18.0-2_amd64.deb" "$WORK/tree/pool/testing/"
took=$(release) || fail "release with testing having it stopped: $(cat "$WORK/out")"
[ -z "$took" ] || fail "release took $took, which testing has."
grep -q 'testing has guesthouse_0.18.0-2_amd64.deb already' "$WORK/out" || fail "release doesn't say testing has it: $(cat "$WORK/out")"
release 0.19.0 >/dev/null && fail "release took 0.19.0, which the apt repository hasn't got."
grep -q 'has no guesthouse 0.19.0' "$WORK/out" || fail "release 0.19.0 stopped, but not for that: $(cat "$WORK/out")"
[ "$(grep -c 'Asking again' "$WORK/out")" = 1 ] || fail "release 0.19.0 didn't ask the repository again once: $(cat "$WORK/out")"
release '0.18.0-1' >/dev/null && fail "release took a version with a build number."
rm -f "$WORK/tree/pool/testing/guesthouse_"*

# guesthouse-pve comes with its release, each package as testing hasn't got it, and none from another release.
tree pve-qemu-kvm=11.1.3-4+gpupv2
apt_has guesthouse=0.18.0-1 guesthouse-pve=0.17.0-1 guesthouse-pve=0.18.0-1 guesthouse-pve=0.18.0-2
took=$(release) || fail "release with guesthouse-pve stopped: $(cat "$WORK/out")"
[ "$took" = "$(printf '%s\n' "$WORK/new/guesthouse_0.18.0-1_amd64.deb" "$WORK/new/guesthouse-pve_0.18.0-2_all.deb")" ] ||
    fail "release took $took, not guesthouse and guesthouse-pve's newest build of 0.18.0."
cmp -s "$WORK/new/guesthouse-pve_0.18.0-2_all.deb" "$WORK/pkg/apt/pool/stable/guesthouse-pve_0.18.0-2_all.deb" ||
    fail "release's guesthouse-pve isn't the apt repository's."
cp "$WORK/pkg/apt/pool/stable/guesthouse_0.18.0-1_amd64.deb" "$WORK/tree/pool/testing/"
took=$(release) || fail "release with testing having guesthouse stopped: $(cat "$WORK/out")"
[ "$took" = "$WORK/new/guesthouse-pve_0.18.0-2_all.deb" ] || fail "release took ${took:-nothing} with testing having guesthouse, not guesthouse-pve alone."
rm -f "$WORK/tree/pool/testing/guesthouse_"*
# A release from before guesthouse-pve has guesthouse alone, and says so.
apt_has guesthouse=0.18.0-1 guesthouse-pve=0.17.0-1
took=$(release) || fail "release of a release without guesthouse-pve stopped: $(cat "$WORK/out")"
[ "$took" = "$WORK/new/guesthouse_0.18.0-1_amd64.deb" ] || fail "release took $took for a release without guesthouse-pve."
grep -q 'has no guesthouse-pve 0.18.0, as 0.18.0 is from before it' "$WORK/out" || fail "release doesn't say there's no guesthouse-pve: $(cat "$WORK/out")"
# A guesthouse-pve that isn't the index's names neither.
apt_has guesthouse=0.18.0-1 guesthouse-pve=0.18.0-1
cp "$(deb guesthouse-pve 0.18.0-1 other)" "$WORK/pkg/apt/pool/stable/"
took=$(release) && fail "release took a guesthouse-pve the index doesn't name."
[ -z "$took" ] || fail "release named $took, with a guesthouse-pve that isn't the index's."
grep -q "guesthouse-pve_0.18.0-1_all.deb isn't the file Guesthouse's apt repository names" "$WORK/out" || fail "release stopped, but not for guesthouse-pve: $(cat "$WORK/out")"

# What isn't the signed index's stops it.
apt_has guesthouse=0.18.0-1
cp "$(deb guesthouse 0.18.0-1 other)" "$WORK/pkg/apt/pool/stable/"
release >/dev/null && fail "release took a file the index doesn't name."
grep -q "isn't the file Guesthouse's apt repository names" "$WORK/out" || fail "release stopped, but not for the file: $(cat "$WORK/out")"
apt_has guesthouse=0.18.0-1
smuggle "$WORK/pkg/apt/dists/stable"
release >/dev/null && fail "release took an index named outside the signed part of InRelease."
grep -q "Guesthouse's apt repository's Packages isn't the one" "$WORK/out" || fail "release stopped, but not for the index: $(cat "$WORK/out")"
apt_has guesthouse=0.18.0-1
sign "$WORK/pkg/apt/dists/stable" wrong
release >/dev/null && fail "release took an index signed with another key."
apt_has guesthouse=0.18.0-1
printf '{ "version": "../0.18.0" }\n' >"$WORK/pkg/latest.json"
release >/dev/null && fail "release took what latest.json names, though it isn't a version."
[ ! -e "$WORK/new" ] || [ -z "$(ls "$WORK/new")" ] || fail "a release that stopped left $(ls "$WORK/new")."

[ "$failed" = 0 ] && echo "proxmox-set: all checks passed"
exit "$failed"
