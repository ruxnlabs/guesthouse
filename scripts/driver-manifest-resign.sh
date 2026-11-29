#!/usr/bin/env bash
# Signs a guest driver package's manifest that's up on files.ruxn.com already, for the version that's
# up, when the release key hasn't signed it. The first manifests went up before the Mac app took only
# signed ones, and a workflow never publishes a version twice, so without this they stay unsigned and
# the app turns the package down.
#
# Usage: scripts/driver-manifest-resign.sh PROJECT MANIFEST VERSION SIGNER OUT
#
# PROJECT is the file site's project (guesthouse-windows-driver or guesthouse-linux-driver), MANIFEST
# the manifest's name, VERSION the version the workflow built, SIGNER the built release_key example
# and OUT a folder that doesn't exist yet.
#
# It fetches the manifest that's up. If the release key signed it, it says so and leaves OUT empty.
# If not, it checks the manifest is for VERSION and that every file it names is up, under this
# project and version, with the SHA-256 and size it gives. Then it signs the manifest as it is and
# leaves it in OUT, for the publish step to put up with `files-publish.sh --replace`. The signature
# covers what's up, so no file of the package changes. Signing needs GUESTHOUSE_RELEASE_KEY.
set -euo pipefail

SITE=${FILES_SITE:-https://files.ruxn.com}

die() {
    printf 'driver-manifest-resign: %s\n' "$*" >&2
    exit 1
}

sha256() {
    if command -v sha256sum > /dev/null; then
        sha256sum "$1" | cut -d ' ' -f 1
    else
        shasum -a 256 "$1" | cut -d ' ' -f 1
    fi
}

[ "$#" -eq 5 ] || die "give PROJECT MANIFEST VERSION SIGNER OUT."
project=$1 manifest=$2 version=$3 signer=$4 out=$5
mkdir "$out"
up="$out/$manifest"

curl -fsSL --max-time 30 -o "$up" "$SITE/p/$project/$manifest" ||
    die "there's no $manifest up in $project."
if "$signer" verify-driver "$up"; then
    echo "The $manifest that's up is signed already."
    rm "$up"
    exit 0
fi

[ "$(jq -r .version "$up")" = "$version" ] ||
    die "the $manifest that's up isn't for $version, so it isn't this step's to sign."

file="$out/file"
count=0
while IFS=$'\t' read -r name sha size; do
    printf '%s\n' "$name" | grep -Eq "^$project-$version-[A-Za-z0-9._+-]+\$" ||
        die "$manifest names $name, which isn't a file of $project $version."
    curl -fsSL -o "$file" "$SITE/p/$project/$name" || die "$name, which $manifest names, isn't up."
    [ "$(sha256 "$file")" = "$sha" ] || die "$name that's up doesn't have the SHA-256 $manifest gives."
    if [ -n "$size" ]; then
        [ "$(wc -c < "$file" | tr -d ' ')" = "$size" ] || die "$name that's up isn't the size $manifest gives."
    fi
    echo "$name is up as $manifest says."
    count=$((count + 1))
done < <(jq -r '.files[] | [.name, .sha256, (.size // "" | tostring)] | @tsv' "$up")
rm -f "$file"
[ "$count" -gt 0 ] || die "$manifest names no files."

"$signer" sign-driver "$up"
echo "Signed the $manifest that's up, for $version, with its $count files as they are."
