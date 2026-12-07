#!/bin/bash
# Tests packaging/packages/proxmox-plan.sh against made-up repositories on file: URLs, and the patches'
# fingerprint of packaging/proxmox/build-pve-qemu-kvm.sh on changed copies of the patch. Checks that the
# nightly builds a new Proxmox release as +gpupv1, the same release again as the next +gpupvN when the
# patches changed, and nothing when the newest package has them, and that a run by hand refuses what's
# published.
#
# Usage: tests/packages/proxmox-plan.sh
set -u

HERE=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
REPO=$(CDPATH='' cd -- "$HERE/../.." && pwd)
PLAN=$REPO/packaging/packages/proxmox-plan.sh
BUILD=$REPO/packaging/proxmox/build-pve-qemu-kvm.sh
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
failed=0

fail() {
    printf 'FAILED: %s\n' "$*"
    failed=1
}

fingerprint_of() {
    sh "$1" --out "$WORK/out" --fingerprint 2>/dev/null
}

PATCHES=$(fingerprint_of "$BUILD")
case $PATCHES in
    [0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]) ;;
    *) fail "the fingerprint isn't 16 hex digits: $PATCHES" ;;
esac
[ "$(fingerprint_of "$BUILD")" = "$PATCHES" ] || fail "the fingerprint changed between two runs."

# Proxmox's index, with the versions given.
proxmox_has() {
    mkdir -p "$WORK/pve"
    for version in "$@"; do
        printf 'Package: pve-qemu-kvm\nVersion: %s\nArchitecture: amd64\n\n' "$version"
    done | gzip -c >"$WORK/pve/Packages.gz"
}

# Our repository's suites, each argument SUITE:VERSION[:FINGERPRINT]. A package with no fingerprint is
# one from before the field. A debug package of the same version comes along, as it would.
ours_has() {
    rm -rf "$WORK/ours"
    for suite in testing stable; do
        mkdir -p "$WORK/ours/dists/$suite/main/binary-amd64"
    done
    for entry in "$@"; do
        suite=${entry%%:*}
        rest=${entry#*:}
        version=${rest%%:*}
        patches=
        [ "$rest" = "$version" ] || patches=${rest#*:}
        index=$WORK/ours/dists/$suite/main/binary-amd64/Packages
        {
            printf 'Package: pve-qemu-kvm\nVersion: %s\n' "$version"
            [ -z "$patches" ] || printf 'Guesthouse-Patches: %s\n' "$patches"
            printf 'Architecture: amd64\n\n'
            printf 'Package: pve-qemu-kvm-dbgsym\nVersion: %s\nArchitecture: amd64\n\n' "$version"
        } >>"$index"
    done
}

# Runs the plan and keeps its output and what it said, and whether it ended with 0.
plan() {
    PROXMOX_PACKAGES_URL=file://$WORK/pve/Packages.gz PROXMOX_REPO_URL=file://$WORK/ours GITHUB_OUTPUT='' \
        sh "$PLAN" "$@" >"$WORK/plan.out" 2>"$WORK/plan.err"
    status=$?
}

expect() {
    name=$1
    shift
    [ "$status" -eq 0 ] || {
        fail "$name: the plan stopped: $(cat "$WORK/plan.err")"
        return
    }
    for line in "$@"; do
        grep -qxF "$line" "$WORK/plan.out" || fail "$name: no $line in: $(tr '\n' ' ' <"$WORK/plan.out")"
    done
}

expect_refused() {
    [ "$status" -ne 0 ] || fail "$1: the plan went ahead: $(tr '\n' ' ' <"$WORK/plan.out")"
}

proxmox_has 11.1.3-3 11.1.3-4

ours_has
plan schedule ''
expect 'a release with no package' ref=11.1.3-4 suffix=+gpupv1 version=11.1.3-4+gpupv1 "patches=$PATCHES" \
    build=true publish=true

ours_has testing:11.1.3-4+gpupv1
plan schedule ''
expect 'a package from before the field' suffix=+gpupv2 version=11.1.3-4+gpupv2 build=true publish=true

ours_has testing:11.1.3-4+gpupv1 "stable:11.1.3-4+gpupv2:$PATCHES" "testing:11.1.3-4+gpupv2:$PATCHES"
plan schedule ''
expect 'the newest has these patches' version=11.1.3-4+gpupv2 build=false publish=false

ours_has "testing:11.1.3-4+gpupv2:$PATCHES" testing:11.1.3-4+gpupv3:0123456789abcdef
plan schedule ''
expect 'the patches went back to an older package' version=11.1.3-4+gpupv4 build=true publish=true

ours_has testing:11.1.3-4+gpupv9:0123456789abcdef testing:11.1.3-4+gpupv10:fedcba9876543210
plan schedule ''
expect 'the count past nine' version=11.1.3-4+gpupv11 build=true

ours_has "testing:11.1.3-3+gpupv5:$PATCHES"
plan schedule ''
expect "another release's packages don't count" version=11.1.3-4+gpupv1 build=true

proxmox_has 11.1.3-4 11.1.3-5
ours_has "testing:11.1.3-4+gpupv2:$PATCHES"
plan schedule ''
expect 'a new release from Proxmox' ref=11.1.3-5 version=11.1.3-5+gpupv1 build=true publish=true
proxmox_has 11.1.3-3 11.1.3-4

ours_has "testing:11.1.3-4+gpupv2:$PATCHES"
plan workflow_dispatch ''
expect_refused 'by hand, with the patches published'

plan workflow_dispatch '' +gpupv2
expect_refused 'by hand, a suffix that is published'

plan workflow_dispatch '' +gpupv7
expect 'by hand, a new suffix' version=11.1.3-4+gpupv7 build=true publish=true

plan workflow_dispatch 11.1.3-3
expect 'by hand, an older release' version=11.1.3-3+gpupv1 build=true publish=true

plan pull_request ''
expect 'a pull request' version=11.1.3-4+gpupv3 build=true publish=false

plan push 5d2f1c0
expect 'a commit of pve-qemu.git' ref=5d2f1c0 suffix=+gpupv1 version= build=true publish=false

plan schedule '' gpupv2
expect_refused 'a suffix with no +'

# A repository that doesn't answer: the night stops rather than count from nothing, a pull request goes on.
unreachable() {
    PROXMOX_PACKAGES_URL=file://$WORK/pve/Packages.gz PROXMOX_REPO_URL=http://127.0.0.1:9 GITHUB_OUTPUT='' \
        sh "$PLAN" "$@" >"$WORK/plan.out" 2>"$WORK/plan.err"
    status=$?
}
unreachable schedule ''
expect_refused 'the night, with the repository not answering'
unreachable pull_request ''
expect 'a pull request, with the repository not answering' version=11.1.3-4+gpupv1 build=true publish=false

# The fingerprint, on copies of the patch. Writing the same code out again keeps it, and a change to a
# commit the package takes gives a new one. A change to a commit it leaves out doesn't count.
copy=$WORK/copy
mkdir -p "$copy/packaging/proxmox" "$copy/qemu"
cp "$BUILD" "$copy/packaging/proxmox/"
cp "$REPO/qemu/qemu-host-loopback.patch" "$copy/qemu/"
gpupv=$REPO/qemu/qemu-gpupv.patch

sed -e 's/^From [0-9a-f]\{40\} /From 0000000000000000000000000000000000000000 /' \
    -e 's/^Date: .*/Date: Thu, 1 Jan 2026 00:00:00 +0000/' \
    -e 's/^index [0-9a-f]*\.\.[0-9a-f]*/index 1111111..2222222/' "$gpupv" >"$copy/qemu/qemu-gpupv.patch"
[ "$(fingerprint_of "$copy/packaging/proxmox/build-pve-qemu-kvm.sh")" = "$PATCHES" ] ||
    fail "other commit ids, dates and index lines changed the fingerprint."

# The first added line under hw/hyperv, changed.
awk '/^diff --git a\/hw\/hyperv\// { hv = 1 } /^diff --git / && !/hw\/hyperv\// { hv = 0 }
     hv && !done && /^\+[^+]/ { print $0 " /* changed */"; done = 1; next } { print }' "$gpupv" >"$copy/qemu/qemu-gpupv.patch"
[ "$(fingerprint_of "$copy/packaging/proxmox/build-pve-qemu-kvm.sh")" != "$PATCHES" ] ||
    fail "a change under hw/hyperv kept the fingerprint."

# The first added line of a commit that touches no hw/hyperv file, changed.
awk '/^From [0-9a-f]+ Mon Sep 17/ { inside = 0 } /^diff --git a\/hw\/misc\// { inside = 1 }
     inside && !done && /^\+[^+]/ { print $0 " changed"; done = 1; next } { print }' "$gpupv" >"$copy/qemu/qemu-gpupv.patch"
if cmp -s "$gpupv" "$copy/qemu/qemu-gpupv.patch"; then
    echo "skipped: the patch has no commit outside hw/hyperv to change"
else
    [ "$(fingerprint_of "$copy/packaging/proxmox/build-pve-qemu-kvm.sh")" = "$PATCHES" ] ||
        fail "a change outside the package's commits changed the fingerprint."
fi

# A commit that changes hw/hyperv and another file stops the fingerprint, as it stops the build.
awk '/^From [0-9a-f]+ Mon Sep 17/ { if (hv && !done) { print "diff --git a/hw/misc/x.c b/hw/misc/x.c"; done = 1 } hv = 0 }
     /^diff --git a\/hw\/hyperv\// { hv = 1 } { print }' "$gpupv" >"$copy/qemu/qemu-gpupv.patch"
if sh "$copy/packaging/proxmox/build-pve-qemu-kvm.sh" --out "$WORK/out" --fingerprint >"$WORK/fp.out" 2>"$WORK/fp.err"; then
    fail "a commit that changes hw/hyperv and hw/misc/x.c gave a fingerprint: $(cat "$WORK/fp.out")"
else
    grep -q 'also changes hw/misc/x.c' "$WORK/fp.err" || fail "the refusal doesn't name hw/misc/x.c: $(cat "$WORK/fp.err")"
fi

cp "$gpupv" "$copy/qemu/qemu-gpupv.patch"
awk '!done && /^\+[^+]/ { print $0 " /* changed */"; done = 1; next } { print }' \
    "$REPO/qemu/qemu-host-loopback.patch" >"$copy/qemu/qemu-host-loopback.patch"
[ "$(fingerprint_of "$copy/packaging/proxmox/build-pve-qemu-kvm.sh")" != "$PATCHES" ] ||
    fail "a change to qemu-host-loopback.patch kept the fingerprint."

if [ "$failed" -eq 0 ]; then
    echo "proxmox-plan: all passed"
fi
exit "$failed"
