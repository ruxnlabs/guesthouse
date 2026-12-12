#!/bin/bash
# Tests bucket.sh's push with a stand-in for the aws command: that an index goes up with the short
# cache, that nothing is removed by sync, and that only what the folder no longer has is removed when
# the bucket lists its keys the way R2 does, a key after the keys it begins. Needs no network and no
# bucket.
#
# Usage: tests/packages/bucket.sh
set -u

HERE=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
REPO=$(CDPATH='' cd -- "$HERE/../.." && pwd)
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
failed=0

fail() {
    printf 'FAILED: %s\n' "$*"
    failed=1
}

# The stand-in writes each call to a file and lists the keys in $WORK/listed.
mkdir "$WORK/bin"
cat >"$WORK/bin/aws" <<'AWS'
#!/bin/sh
printf '%s\n' "$*" >>"$CALLS"
case "$*" in
    *"s3api list-objects-v2"*) cat "$LISTED" ;;
esac
AWS
chmod +x "$WORK/bin/aws"

push() {
    : >"$WORK/calls"
    PATH=$WORK/bin:$PATH CALLS=$WORK/calls LISTED=$WORK/listed R2_ENDPOINT=https://example.test \
        sh "$REPO/packaging/packages/bucket.sh" push "$1" "$2"
}

removed() {
    sed -n 's|.* s3 rm s3://ruxn-pkg/\([^ ]*\) .*|\1|p' "$WORK/calls" | sort | tr '\n' ' '
}

folder=$WORK/arch/x86_64
mkdir -p "$folder"
for name in guesthouse-2-1-x86_64.pkg.tar.zst guesthouse-2-1-x86_64.pkg.tar.zst.sig guesthouse.db \
    guesthouse.db.sig guesthouse.db.tar.gz guesthouse.db.tar.gz.sig guesthouse.files guesthouse.files.sig; do
    : >"$folder/$name"
done

# R2's order, with a package and its signature the folder no longer has.
cat >"$WORK/listed" <<'KEYS'
guesthouse/arch/x86_64/guesthouse-1-1-x86_64.pkg.tar.zst.sig
guesthouse/arch/x86_64/guesthouse-1-1-x86_64.pkg.tar.zst
guesthouse/arch/x86_64/guesthouse-2-1-x86_64.pkg.tar.zst.sig
guesthouse/arch/x86_64/guesthouse-2-1-x86_64.pkg.tar.zst
guesthouse/arch/x86_64/guesthouse.db.sig
guesthouse/arch/x86_64/guesthouse.db.tar.gz.sig
guesthouse/arch/x86_64/guesthouse.db.tar.gz
guesthouse/arch/x86_64/guesthouse.db
guesthouse/arch/x86_64/guesthouse.files.sig
guesthouse/arch/x86_64/guesthouse.files
KEYS
push "$WORK/arch" guesthouse/arch || fail "the push failed"
grep -q -- '--delete' "$WORK/calls" && fail "sync was asked to remove, which loses a key that begins another"
[ "$(grep -c ' s3 sync ' "$WORK/calls")" = 2 ] || fail "the push isn't two syncs"
sed -n '1p' "$WORK/calls" | grep -q -- '--exclude \*.db .*max-age=604800' || fail "the first sync isn't the packages"
sed -n '2p' "$WORK/calls" | grep -q -- '--include \*.db .*max-age=60 --only' || fail "the second sync isn't the indexes with the short cache"
want='guesthouse/arch/x86_64/guesthouse-1-1-x86_64.pkg.tar.zst guesthouse/arch/x86_64/guesthouse-1-1-x86_64.pkg.tar.zst.sig '
[ "$(removed)" = "$want" ] || fail "removed '$(removed)' and not the old package and its signature"

# A bucket with nothing under the prefix is listed as None.
printf 'None\n' >"$WORK/listed"
push "$WORK/arch" guesthouse/arch || fail "the push to an empty prefix failed"
[ -z "$(removed)" ] || fail "removed '$(removed)' from an empty prefix"

# A key of another prefix that only begins the same is left.
printf 'guesthouse/arch/x86_64/guesthouse.db\nguesthouse/archive/old\n' >"$WORK/listed"
push "$WORK/arch" guesthouse/arch || fail "the push failed"
[ -z "$(removed)" ] || fail "removed '$(removed)', which is another prefix's"

# An empty folder removes nothing and fails.
mkdir "$WORK/empty"
push "$WORK/empty" guesthouse/arch 2>/dev/null && fail "a push of an empty folder passed"
[ -z "$(removed)" ] || fail "an empty folder removed '$(removed)'"

[ "$failed" = 0 ] && echo "bucket.sh: passed"
exit "$failed"
