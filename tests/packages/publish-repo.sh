#!/bin/bash
# Tests packaging/packages/publish-repo.sh without a container engine: a stand-in podman records how it is
# called, and stand-in apt-ftparchive and gpg stand for the tools in the signing container. Checks that the
# images are named by digest, that the tools go into an image made with no key, that the container that holds
# the key has no network and installs nothing, and that a Proxmox suite's Release file says how long it's valid.
#
# Usage: tests/packages/publish-repo.sh
set -u

HERE=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
REPO=$(CDPATH='' cd -- "$HERE/../.." && pwd)
SCRIPT=${PUBLISH_REPO:-$REPO/packaging/packages/publish-repo.sh}
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
failed=0

fail() {
    printf 'FAILED: %s\n' "$*"
    failed=1
}

mkdir -p "$WORK/bin" "$WORK/tree"
printf 'fake key\n' >"$WORK/key.asc"

# The engine: records each call, and keeps the Containerfile of a build.
cat >"$WORK/bin/podman" <<'STUB'
#!/bin/sh
printf '%s\n' "$*" >>"$CALLS"
case $1 in
    build)
        while [ $# -gt 0 ]; do
            [ "$1" = -f ] && cp "$2" "$CALLS.containerfile.$(wc -l <"$CALLS")"
            shift
        done
        ;;
esac
exit 0
STUB
chmod +x "$WORK/bin/podman"

run_kind() {
    kind=$1
    shift
    CALLS=$WORK/calls.$kind
    : >"$CALLS"
    export CALLS
    PATH=$WORK/bin:$PATH SIGNING_KEY=0123456789ABCDEF0123456789ABCDEF01234567 SIGNING_KEY_FILE=$WORK/key.asc \
        sh "$SCRIPT" "$kind" "$WORK/tree" "$@" >"$WORK/out.$kind" 2>&1 || {
        fail "$kind: the script stopped: $(cat "$WORK/out.$kind")"
        return
    }
}

check_kind() {
    kind=$1
    calls=$WORK/calls.$kind
    build_line=$(grep -n '^build ' "$calls" | head -n 1 | cut -d: -f1)
    run_line=$(grep -n '^run ' "$calls" | head -n 1 | cut -d: -f1)
    [ -n "$build_line" ] || fail "$kind: no image was built for the tools."
    [ -n "$run_line" ] || fail "$kind: nothing was run."
    [ -n "$build_line" ] && [ -n "$run_line" ] && [ "$build_line" -lt "$run_line" ] || fail "$kind: the tools aren't installed before the signing container runs."
    grep -q key.asc <(sed -n "${build_line}p" "$calls") && fail "$kind: the key is near the build of the tools' image."
    grep -Eq '^FROM .*@sha256:[0-9a-f]{64}$' "$calls.containerfile.$build_line" || fail "$kind: the base image isn't named by digest."
    run=$(sed -n "${run_line}p" "$calls")
    case $run in *key.asc*) ;; *) fail "$kind: the signing container has no key." ;; esac
    case $run in *"--network none"*) ;; *) fail "$kind: the container with the key has a network." ;; esac
    grep -q 'apt-get\|dnf\|pacman -S' <(tr ' ' '\n' <<<"$run") && fail "$kind: the container with the key installs packages."
    grep -q -- '--prepare' <<<"$run" && fail "$kind: the tools are installed in the container with the key."
    [ "$(grep -c '^run ' "$calls")" = 1 ] || fail "$kind: more than one container ran."
    image=$(sed -n "${build_line}p" "$calls" | sed 's/.* -t \([^ ]*\) .*/\1/')
    case $run in *" $image "*) ;; *) fail "$kind: the container that signs isn't from the image the tools went into." ;; esac
}

for kind in apt rpm pacman; do
    suite=
    [ "$kind" = apt ] && suite=stable
    run_kind "$kind" $suite
    check_kind "$kind"
done
run_kind proxmox testing
check_kind proxmox

# Valid-Until is for Proxmox's suites, and the Release file carries it after Date.
grep -q 'VALID_UNTIL=[A-Z][a-z][a-z], [0-9][0-9] [A-Z][a-z][a-z] 20[0-9][0-9] [0-9:]* UTC' "$WORK/calls.proxmox" || fail "proxmox: the run isn't given a Valid-Until date."
grep -q 'VALID_UNTIL= ' "$WORK/calls.apt" || fail "apt: the run is given a Valid-Until date."

# Inside the signing container: stand-ins for the tools, and the Release file they make.
mkdir -p "$WORK/inside/bin" "$WORK/inside/tree/pool/testing"
cat >"$WORK/inside/bin/apt-ftparchive" <<'STUB'
#!/bin/sh
case " $* " in
    *" release "*) printf 'Origin: ruxn labs\nDate: Mon, 01 Jan 2029 00:00:00 UTC\nSHA256:\n' ;;
esac
exit 0
STUB
cat >"$WORK/inside/bin/gpg" <<'STUB'
#!/bin/sh
case $* in
    *--list-secret-keys*) echo sec ;;
    *-o*) while [ $# -gt 0 ]; do [ "$1" = -o ] && { shift; cp "$2" "$1"; break; }; shift; done ;;
esac
exit 0
STUB
cat >"$WORK/inside/bin/xz" <<'STUB'
#!/bin/sh
exit 0
STUB
chmod +x "$WORK/inside/bin/"*
inside() {
    PATH=$WORK/inside/bin:$PATH TREE=$WORK/inside/tree SIGNING_KEY=0123456789ABCDEF0123456789ABCDEF01234567 \
        SUITE=testing "$@" sh "$SCRIPT" --inside proxmox
}
inside env VALID_UNTIL='Mon, 15 Jan 2029 00:00:00 UTC' >"$WORK/inside.out" 2>&1 || fail "the signing run stopped: $(cat "$WORK/inside.out")"
release=$WORK/inside/tree/dists/testing/Release
[ "$(sed -n '/^Date: /{n;p}' "$release")" = 'Valid-Until: Mon, 15 Jan 2029 00:00:00 UTC' ] || fail "the Release file doesn't have Valid-Until after Date."
inside env VALID_UNTIL= >"$WORK/inside.out" 2>&1 || fail "the signing run without a date stopped"
! grep -q Valid-Until "$release" || fail "a Release file has Valid-Until when none was asked for."

# Proxmox's repository takes the GPU-PV QEMU and the Guesthouse packages that go with it, and nothing else.
cat >"$WORK/inside/bin/dpkg-deb" <<'STUB'
#!/bin/sh
name=${2##*/}
printf '%s\n' "${name%%_*}"
STUB
chmod +x "$WORK/inside/bin/dpkg-deb"
take() {
    PATH=$WORK/inside/bin:$PATH TREE=$WORK/inside/tree SIGNING_KEY=0123456789ABCDEF0123456789ABCDEF01234567 \
        SUITE=testing VALID_UNTIL='' sh "$SCRIPT" --inside proxmox "$WORK/debs/${1}_1.0-1_amd64.deb"
}
mkdir -p "$WORK/debs"
for name in pve-qemu-kvm pve-qemu-kvm-dbgsym guesthouse guesthouse-pve bash pve-qemu-kvm-extra; do
    : >"$WORK/debs/${name}_1.0-1_amd64.deb"
done
for name in pve-qemu-kvm pve-qemu-kvm-dbgsym guesthouse guesthouse-pve; do
    take "$name" >"$WORK/inside.out" 2>&1 ||
        fail "proxmox: $name isn't taken: $(cat "$WORK/inside.out")"
done
for name in bash pve-qemu-kvm-extra; do
    if take "$name" >"$WORK/inside.out" 2>&1; then
        fail "proxmox: $name is taken."
    else
        grep -q "isn't a package of this repository" "$WORK/inside.out" || fail "proxmox: $name stopped, but not for its name: $(cat "$WORK/inside.out")"
    fi
done

# Guesthouse's apt repository takes guesthouse and guesthouse-pve, and nothing else.
apt_take() {
    PATH=$WORK/inside/bin:$PATH TREE=$WORK/inside/apt SIGNING_KEY=0123456789ABCDEF0123456789ABCDEF01234567 \
        SUITE=stable VALID_UNTIL='' sh "$SCRIPT" --inside apt "$WORK/debs/${1}_1.0-1_amd64.deb"
}
for name in guesthouse guesthouse-pve; do
    apt_take "$name" >"$WORK/inside.out" 2>&1 || fail "apt: $name isn't taken: $(cat "$WORK/inside.out")"
done
for name in pve-qemu-kvm bash; do
    if apt_take "$name" >"$WORK/inside.out" 2>&1; then
        fail "apt: $name is taken."
    else
        grep -q "isn't a package of this repository" "$WORK/inside.out" || fail "apt: $name stopped, but not for its name: $(cat "$WORK/inside.out")"
    fi
done

# testing keeps the newest three of each package, and what stable has too. stable keeps its newest three.
rm -rf "$WORK/inside/tree"
mkdir -p "$WORK/inside/tree/pool/testing" "$WORK/inside/tree/pool/stable"
for v in 1 2 3 4 5; do
    : >"$WORK/inside/tree/pool/testing/guesthouse_0.$v.0-1_amd64.deb"
    : >"$WORK/inside/tree/pool/stable/guesthouse_0.$v.0-1_amd64.deb"
done
rm -f "$WORK/inside/tree/pool/stable/guesthouse_0.2.0-1_amd64.deb" "$WORK/inside/tree/pool/stable/guesthouse_0.4.0-1_amd64.deb"
inside env VALID_UNTIL='' >"$WORK/inside.out" 2>&1 || fail "testing's pruning run stopped: $(cat "$WORK/inside.out")"
[ "$(cd "$WORK/inside/tree/pool/testing" && ls | tr '\n' ' ')" = 'guesthouse_0.1.0-1_amd64.deb guesthouse_0.3.0-1_amd64.deb guesthouse_0.4.0-1_amd64.deb guesthouse_0.5.0-1_amd64.deb ' ] ||
    fail "testing kept $(cd "$WORK/inside/tree/pool/testing" && ls | tr '\n' ' ')"
: >"$WORK/inside/tree/pool/stable/guesthouse_0.6.0-1_amd64.deb"
PATH=$WORK/inside/bin:$PATH TREE=$WORK/inside/tree SIGNING_KEY=0123456789ABCDEF0123456789ABCDEF01234567 \
    SUITE=stable VALID_UNTIL='' sh "$SCRIPT" --inside proxmox >"$WORK/inside.out" 2>&1 || fail "stable's pruning run stopped: $(cat "$WORK/inside.out")"
[ "$(cd "$WORK/inside/tree/pool/stable" && ls | tr '\n' ' ')" = 'guesthouse_0.3.0-1_amd64.deb guesthouse_0.5.0-1_amd64.deb guesthouse_0.6.0-1_amd64.deb ' ] ||
    fail "stable kept $(cd "$WORK/inside/tree/pool/stable" && ls | tr '\n' ' ')"

# The images come from packaging/images/Dockerfile, each by digest.
for name in debian fedora archlinux; do
    image=$(sh "$REPO/packaging/images/image-of.sh" "$name") || fail "image-of.sh has no $name."
    printf '%s' "$image" | grep -Eq '@sha256:[0-9a-f]{64}$' || fail "the $name image isn't named by digest: $image"
    cat "$WORK"/calls.*.containerfile.* | grep -qF "FROM $image" || fail "no image was made from the $name image"
done
sh "$REPO/packaging/images/image-of.sh" nothing >/dev/null 2>&1 && fail "image-of.sh gave an image for a name it hasn't got."

# In the container a script is alone in /script, with no repository around it, so it can't look for an
# image there. Each script's --inside run, from a folder of its own, must get past its top.
for script in packaging/proxmox/build-pve-qemu-kvm.sh packaging/packages/build-packages.sh packaging/packages/publish-repo.sh; do
    mkdir -p "$WORK/alone"
    cp "$REPO/$script" "$WORK/alone/${script##*/}"
    said=$(sh "$WORK/alone/${script##*/}" --inside nothing 2>&1 </dev/null)
    case $said in *image-of*) fail "${script##*/} looks for an image when it runs inside a container: $said" ;; esac
done

[ "$failed" = 0 ] && echo "publish-repo: all checks passed"
exit "$failed"
