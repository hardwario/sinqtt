#!/usr/bin/env bash
# Prints the image tags for a release. The tags that move (latest, 1 and 1.3) are included
# only if no newer release belongs to them, so that publishing the image of an older release
# again does not take users back to it.
#
#   gh release list ... --jq '.[].tagName' | image-tags.sh v1.3.0
#
# Standard input: the tags of all releases, without prereleases.
set -euo pipefail

tag=$1
version=${tag#v}
if ! [[ $tag =~ ^v([0-9]+)\.([0-9]+)\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
    echo "Not a release tag: $tag" >&2
    exit 1
fi
major=${BASH_REMATCH[1]}
minor=${BASH_REMATCH[2]}
releases=$(grep -E '^v[0-9]+\.[0-9]+\.[0-9]+$' || true)

echo "$version"
[[ $version != *-* ]] || exit 0

# Whether no release that starts with $1 is newer.
is_newest() {
    local newest
    newest=$(printf '%s\n' "$tag" "$releases" | grep -F "$1" | sort -V | tail -n 1)
    [[ $newest == "$tag" ]]
}
if is_newest "v$major.$minor."; then echo "$major.$minor"; fi
if is_newest "v$major."; then echo "$major"; fi
if is_newest "v"; then echo latest; fi
