#!/bin/sh
# Tests what the packaging's app stage builds and puts in the stage folder, on a copy of what's
# committed. run.sh runs it. cargo, cc and readelf are stand-ins, so nothing is compiled.
#
# Usage: tests/install/stage-app.sh
set -u

HERE=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
REPO=$(CDPATH='' cd -- "$HERE/../.." && pwd)
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
failed=0

check() {
    if eval "$2"; then
        printf 'ok: %s\n' "$1"
    else
        printf 'FAILED: %s\n' "$1"
        failed=1
    fi
}

mkdir -p "$T/tree" "$T/bin" "$T/target/release"
if [ -e "$REPO/.git" ]; then
    git -C "$REPO" archive HEAD | tar -xC "$T/tree"
else
    cp -R "$REPO/." "$T/tree/"
fi

# Stand-in cargo: records the packages asked for, and puts stub executables only for those packages.
cat >"$T/bin/cargo" <<STAND_IN
#!/bin/sh
set -eu
printf '%s\n' "\$*" >>"$T/cargo-calls"
out=\${CARGO_TARGET_DIR:?}/release
mkdir -p "\$out"
make_bin() {
    for name in "\$@"; do
        printf '#!/bin/sh\necho %s\n' "\$name" >"\$out/\$name"
        chmod +x "\$out/\$name"
    done
}
while [ \$# -gt 0 ]; do
    if [ "\$1" = -p ] && [ \$# -ge 2 ]; then
        case \$2 in
            guesthouse-app-core)
                make_bin guesthouse-check guesthouse-jail guesthouse-share guesthouse-task guesthouse-vm \
                    guesthouse-partitions guesthouse-report guesthouse-remote-view guesthouse-plugin-host \
                    guesthouse-agent-broker
                ;;
            guesthouse-clock-helper) make_bin guesthouse-clock-helper ;;
            guesthouse-daemon) make_bin guesthouse-daemon ;;
            guesthouse-vmm) make_bin guesthouse-vmm ;;
            guesthouse-bus-host) make_bin guesthouse-bus-helper ;;
            guesthouse-nvfwd-worker) make_bin guesthouse-nvfwd-worker ;;
            guesthouse-virgl-worker) make_bin guesthouse-virgl-worker ;;
            guesthouse-exec-agent) make_bin guesthouse-exec-agent ;;
            guesthouse-backend-intel) make_bin intel-probe ;;
        esac
        shift 2
    else
        shift
    fi
done
STAND_IN

cat >"$T/bin/cc" <<'STAND_IN'
#!/bin/sh
set -eu
out=
while [ $# -gt 0 ]; do
    if [ "$1" = -o ] && [ $# -ge 2 ]; then
        out=$2
        shift 2
    else
        shift
    fi
done
[ -n "$out" ] || exit 1
printf '#!/bin/sh\necho fsd\n' >"$out"
chmod +x "$out"
STAND_IN

cat >"$T/bin/readelf" <<'STAND_IN'
#!/bin/sh
exit 0
STAND_IN

chmod +x "$T/bin/cargo" "$T/bin/cc" "$T/bin/readelf"

: >"$T/cargo-calls"
PATH=$T/bin:$PATH CARGO_TARGET_DIR=$T/target CC=$T/bin/cc \
    sh "$T/tree/packaging/build-release.sh" --out "$T/out" app >"$T/said" 2>&1
status=$?

check 'the app stage succeeds' '[ "$status" -eq 0 ]'
check 'cargo builds guesthouse-app-core' 'grep -q -- "-p guesthouse-app-core" "$T/cargo-calls"'
check 'cargo builds guesthouse-exec-agent' 'grep -q -- "-p guesthouse-exec-agent" "$T/cargo-calls"'

for program in guesthouse-check guesthouse-daemon guesthouse-jail guesthouse-share guesthouse-task \
    guesthouse-vm guesthouse-partitions guesthouse-report guesthouse-remote-view guesthouse-plugin-host \
    guesthouse-clock-helper guesthouse-vmm guesthouse-bus-helper guesthouse-nvfwd-worker guesthouse-virgl-worker guesthouse-fsd \
    guesthouse-agent-broker guesthouse-exec-agent; do
    check "the stage has $program" '[ -x "$T/out/stage/$program" ]'
done

# The Nix package's postFixup filter patches host programs (including guesthouse-agent-broker) and
# leaves guesthouse-exec-agent untouched so it keeps running inside non-NixOS Linux guests.
check 'the Nix package leaves guesthouse-exec-agent unpatched' \
    'grep -q "! -name guesthouse-exec-agent" "$T/tree/packaging/nix/package.nix"'
nix_host_files=$(find "$T/out/stage" -maxdepth 1 -type f -perm -u+x \
    \( -name 'guesthouse*' -o -name intel-probe \) ! -name guesthouse-exec-agent)
check 'the Nix filter includes guesthouse-agent-broker' \
    'printf "%s\n" "$nix_host_files" | grep -q "/guesthouse-agent-broker$"'
check 'the Nix filter excludes guesthouse-exec-agent' \
    '! printf "%s\n" "$nix_host_files" | grep -q "/guesthouse-exec-agent$"'

exit "$failed"
