#!/bin/sh
# Says what the Proxmox workflow builds, and whether it publishes it, before the two-hour build. A
# version that's in the testing or stable suite already is never built again for them: what's
# published never changes, and apt would find different files under one version.
#
# Usage: packaging/packages/proxmox-plan.sh EVENT REF [SUFFIX]
#
# EVENT is the workflow's event. REF is what to build of pve-qemu.git, empty for the newest Proxmox
# has, and SUFFIX is what goes after Proxmox's version. It writes ref, suffix, version, patches, build
# and publish to $GITHUB_OUTPUT, or prints them with no GITHUB_OUTPUT. version is empty when REF is a
# commit or a branch, and the publish job checks the package's own version then.
#
# With no SUFFIX it counts: +gpupv1 for a version of Proxmox's that has no package here yet, and one
# more than the newest published for it when that one's patches aren't this checkout's. Each package
# carries its patches' fingerprint in its field Guesthouse-Patches, which the index shows, and one
# from before the field counts as other patches. When the newest has these patches, the nightly has
# nothing to build, so a change to the patches reaches testing the night after it's merged, and
# Proxmox's version stays the same.
set -eu

PROXMOX_PACKAGES=${PROXMOX_PACKAGES_URL:-http://download.proxmox.com/debian/pve/dists/trixie/pve-no-subscription/binary-amd64/Packages.gz}
OURS=${PROXMOX_REPO_URL:-https://pkg.ruxn.com/proxmox}
SUITES='testing stable'
REPO=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)

die() {
    printf 'proxmox-plan: %s\n' "$*" >&2
    exit 1
}

# The newest pve-qemu-kvm in an index. Proxmox's isn't signed this way round, but it only picks what
# to build: the build itself checks Proxmox's key.
newest_in() {
    awk '/^Package: / { name = $2 } /^Version: / && name == "pve-qemu-kvm" { print $2 }' | sort -V | tail -n 1
}

# Fetches both suites' indexes into $work, once. A suite that isn't there, 404, is empty. Any other
# answer stops a run that would publish, as counting from an index it couldn't read would build a
# version that's published already, or none when one is due. A pull request goes on without them.
fetch_published() {
    for suite in $SUITES; do
        url=$OURS/dists/$suite/main/binary-amd64/Packages
        : >"$work/$suite"
        case $url in
            file://*)
                [ ! -f "${url#file://}" ] || cp "${url#file://}" "$work/$suite"
                continue
                ;;
        esac
        code=$(curl -sSL --max-time 30 -o "$work/$suite" -w '%{http_code}' "$url") || code=
        case $code in
            200) ;;
            404) : >"$work/$suite" ;;
            *)
                : >"$work/$suite"
                [ "$publish" = false ] || die "$url gave ${code:-no answer}, so what's published isn't known."
                echo "$url gave ${code:-no answer}, so this plan counts as if nothing were published."
                ;;
        esac
    done
}

# Each published pve-qemu-kvm as its version and its patches' fingerprint, - for one without.
published() {
    for suite in $SUITES; do
        awk '
            function flush() {
                if (name == "pve-qemu-kvm" && version != "")
                    print version, (patches == "" ? "-" : patches)
                name = version = patches = ""
            }
            /^$/ { flush() }
            /^Package: / { name = $2 }
            /^Version: / { version = $2 }
            /^Guesthouse-Patches: / { patches = $2 }
            END { flush() }
        ' "$work/$suite"
    done
}

event=${1:?name the event}
ref=${2:-}
suffix=${3:-}
case $suffix in
    '' | +[a-z0-9]*) ;;
    *) die "the suffix has to start with + and a letter or a digit, as $suffix doesn't." ;;
esac

publish=false
case $event in
    schedule | workflow_dispatch) publish=true ;;
esac

if [ -z "$ref" ]; then
    ref=$(curl -fsSL --max-time 60 "$PROXMOX_PACKAGES" | gzip -dc | newest_in)
    case $ref in
        [0-9]*.*-*) ;;
        *) die "Proxmox's repository names no pve-qemu-kvm." ;;
    esac
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
# What it took goes to the log, and why it stopped, such as a commit that changes more than hw/hyperv.
patches=$(sh "$REPO/packaging/proxmox/build-pve-qemu-kvm.sh" --out "$work/build" --fingerprint) ||
    die "the patches couldn't be taken from qemu/qemu-gpupv.patch."
fetch_published
echo "the patches' fingerprint is $patches"

build=true
version=
case $ref in
    [0-9]*.*-*)
        if [ -z "$suffix" ]; then
            # The newest published +gpupvN of this version of Proxmox's, as N and its fingerprint.
            newest=$(published | awk -v base="$ref+gpupv" '
                index($1, base) == 1 {
                    n = substr($1, length(base) + 1)
                    if (n ~ /^[0-9]+$/ && n + 0 > top) { top = n + 0; patches = $2 }
                }
                END { if (top > 0) print top, patches }
            ')
            top=${newest%% *}
            suffix=+gpupv$((${top:-0} + 1))
            if [ -n "$newest" ] && [ "${newest#* }" = "$patches" ]; then
                case $event in
                    schedule)
                        echo "$ref+gpupv$top is published with these patches, so there's nothing to build tonight."
                        suffix=+gpupv$top
                        build=false
                        publish=false
                        ;;
                    workflow_dispatch)
                        die "$ref+gpupv$top is published with these patches already. Name a suffix to build them again."
                        ;;
                esac
            fi
        fi
        version=$ref$suffix
        ;;
    *) suffix=${suffix:-+gpupv1} ;;
esac

if [ "$publish" = true ] && [ -n "$version" ] && published | cut -d ' ' -f 1 | grep -qxF "$version"; then
    case $event in
        schedule)
            echo "$version is published already, so there's nothing to build tonight."
            build=false
            publish=false
            ;;
        *) die "$version is published already, and what's published never changes. Run it again with another suffix." ;;
    esac
fi

out=${GITHUB_OUTPUT:-/dev/stdout}
{
    echo "ref=$ref"
    echo "suffix=$suffix"
    echo "version=$version"
    echo "patches=$patches"
    echo "build=$build"
    echo "publish=$publish"
} >>"$out"
