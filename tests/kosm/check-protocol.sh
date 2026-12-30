#!/bin/sh
# SPDX-License-Identifier: MIT
# Checks both guest drivers' copies of the Kosmodrom headers against the Mac host's Mesa pin.
# Usage: sh tests/kosm/check-protocol.sh [MESA_GIT_REPO]
# Without a local Mesa repository, fetches the pinned commit and tree.
set -eu

root=$(cd "$(dirname "$0")/../.." && pwd)
host=$root/mac/build-kosm-host.sh
commit=$(sed -n 's/^MESA_COMMIT=\([0-9a-f]\{40\}\)$/\1/p' "$host")
tree=$(sed -n 's/^MESA_TREE=\([0-9a-f]\{40\}\)$/\1/p' "$host")
windows_commit=$(sed -n 's/^  MESA_COMMIT: \([0-9a-f]\{40\}\)$/\1/p' "$root/.github/workflows/windows-pvg.yml")

if [ -z "$commit" ] || [ -z "$tree" ]; then
	echo 'FAIL: missing Mesa commit or tree pin in mac/build-kosm-host.sh' >&2
	exit 1
fi
if [ "$commit" != "$windows_commit" ]; then
	echo "FAIL: .github/workflows/windows-pvg.yml must use the Mac host's Mesa commit $commit" >&2
	exit 1
fi

mesa=${1:-}
if [ -z "$mesa" ]; then
	url=$(sed -n 's/^MESA_URL=//p' "$host")
	mesa=$(mktemp -d)
	trap 'rm -rf "$mesa"' EXIT
	git -C "$mesa" init -q
	git -C "$mesa" remote add origin "$url"
	git -C "$mesa" config remote.origin.promisor true
	git -C "$mesa" config remote.origin.partialCloneFilter blob:none
	git -C "$mesa" fetch -q --depth 1 --filter=blob:none origin "$commit"
fi
effective=$(sh "$host" --source-tree "$mesa")

check_header() {
	canonical=src/kosmickrisp/bridge/remote/${1##*/}
	expected=$(git -C "$mesa" rev-parse --verify "$effective:$canonical") || return 1
	actual=$(git -C "$mesa" hash-object --no-filters "$root/$1") || return 1
	if [ "$actual" != "$expected" ]; then
		echo "FAIL: $1 differs from $canonical in pinned Mesa tree $effective" >&2
		return 1
	fi
}

fail=0
for header in \
	guest/drivers/linux-pvg/driver/kosm_protocol.h \
	guest/drivers/linux-pvg/driver/kosm_kernel_records.h \
	guest/drivers/linux-pvg/uapi/kosm_drm.h \
	guest/drivers/windows-pvg/ruxnwddm/kosm_protocol.h \
	guest/drivers/windows-pvg/ruxnwddm/kosm_kernel_records.h \
	guest/drivers/windows-pvg/dxmt-win/kosm_records.h \
	guest/drivers/windows-pvg/dxmt-win/kosm_records_mesh.h; do
	check_header "$header" || fail=1
done
[ "$fail" = 0 ] && echo "Kosmodrom header copies match pinned Mesa tree $effective (base $commit)"
exit "$fail"
