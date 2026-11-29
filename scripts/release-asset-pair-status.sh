#!/bin/sh
# Decide whether a rerun may skip building one release target: its archive
# and checksum are both attached to the release, form an internally valid
# pair, and the remote tag still resolves to the release commit. A missing,
# half, or invalid pair reports attached=false, so the job builds and
# upload-release-asset-pair.sh decides as before. A moved tag or a failed
# lookup is fatal: neither proves the attached pair belongs to this release.
set -eu

usage='usage: release-asset-pair-status.sh REMOTE REPOSITORY TAG RELEASE_SHA DEFAULT_BRANCH ASSET'
remote=${1:?$usage}
repository=${2:?$usage}
tag_name=${3:?$usage}
release_sha=${4:?$usage}
default_branch=${5:?$usage}
asset=${6:?$usage}
output_file=${GITHUB_OUTPUT:?GITHUB_OUTPUT must name the workflow output file}
script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
. "$script_dir/release-asset-pair-lib.sh"

case "$asset" in
    */*)
        echo "invalid release asset name: $asset" >&2
        exit 1
        ;;
esac

# The release records no ref of its own beyond its tag, so the tag is what
# binds attached assets to the release commit. This step's only output is
# attached; keep the binding check's release_sha out of it.
GITHUB_OUTPUT='' "$script_dir/verify-remote-release-tag.sh" \
    "$remote" "$tag_name" "$release_sha" "$default_branch"

if ! asset_names=$(gh release view "$tag_name" --repo "$repository" --json assets --jq '.assets[].name'); then
    echo "release asset lookup failed for $tag_name" >&2
    exit 1
fi

has_asset() {
    printf '%s\n' "$asset_names" | grep -Fxq "$1"
}

if ! has_asset "$asset" || ! has_asset "$asset.sha256"; then
    echo "attached=false" >> "$output_file"
    echo "Release $tag_name lacks the $asset pair; building it"
    exit 0
fi

remote_dir=$(mktemp -d)
trap 'rm -rf "$remote_dir"' EXIT HUP INT TERM
for name in "$asset" "$asset.sha256"; do
    if ! gh release download "$tag_name" --repo "$repository" \
        --pattern "$name" --dir "$remote_dir"; then
        echo "release asset download failed for $name" >&2
        exit 1
    fi
done

if asset_pair_is_internally_valid "$remote_dir/$asset" "$remote_dir/$asset.sha256"; then
    echo "attached=true" >> "$output_file"
    echo "Release $tag_name already carries a valid $asset pair at $release_sha; skipping its build"
else
    echo "attached=false" >> "$output_file"
    echo "Release $tag_name carries an invalid $asset pair; building so the upload step decides"
fi
