#!/bin/sh
# Idempotently publish one release archive/checksum pair.
set -eu

repository=${1:?usage: upload-release-asset-pair.sh REPOSITORY TAG ARCHIVE CHECKSUM}
tag_name=${2:?usage: upload-release-asset-pair.sh REPOSITORY TAG ARCHIVE CHECKSUM}
archive=${3:?usage: upload-release-asset-pair.sh REPOSITORY TAG ARCHIVE CHECKSUM}
checksum=${4:?usage: upload-release-asset-pair.sh REPOSITORY TAG ARCHIVE CHECKSUM}

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
. "$script_dir/release-asset-pair-lib.sh"

if ! asset_pair_is_internally_valid "$archive" "$checksum"; then
    echo "prepared release archive/checksum pair is not internally exact" >&2
    exit 1
fi
local_archive_digest=$(sha256_file "$archive")

asset_names=$(gh release view "$tag_name" --repo "$repository" --json assets --jq '.assets[].name')

has_asset() {
    printf '%s\n' "$asset_names" | grep -Fxq "$(basename "$1")"
}

archive_exists=false
checksum_exists=false
has_asset "$archive" && archive_exists=true
has_asset "$checksum" && checksum_exists=true

remote_dir=$(mktemp -d)
trap 'rm -rf "$remote_dir"' EXIT HUP INT TERM

if [ "$archive_exists" = true ]; then
    gh release download "$tag_name" --repo "$repository" \
        --pattern "$(basename "$archive")" --dir "$remote_dir"
fi
if [ "$checksum_exists" = true ]; then
    gh release download "$tag_name" --repo "$repository" \
        --pattern "$(basename "$checksum")" --dir "$remote_dir"
fi

if [ "$archive_exists" = true ] && [ "$checksum_exists" = true ]; then
    remote_archive="$remote_dir/$(basename "$archive")"
    remote_checksum="$remote_dir/$(basename "$checksum")"
    if asset_pair_is_internally_valid "$remote_archive" "$remote_checksum"; then
        if cmp -s "$remote_archive" "$archive" && cmp -s "$remote_checksum" "$checksum"; then
            echo "Exact source-bound release asset pair already exists; preserving it"
            exit 0
        fi
        echo "existing release assets are internally valid but differ from the exact release build" >&2
        exit 1
    fi
    echo "existing release asset pair has an invalid checksum; refusing replacement" >&2
    exit 1
fi

if [ "$archive_exists" = true ]; then
    remote_archive="$remote_dir/$(basename "$archive")"
    repaired_checksum="$remote_dir/$(basename "$checksum")"
    remote_archive_digest=$(sha256_file "$remote_archive")
    if [ "$remote_archive_digest" != "$local_archive_digest" ]; then
        echo "existing archive differs from the exact release build; refusing checksum repair" >&2
        exit 1
    fi
    printf '%s  %s\n' "$remote_archive_digest" "$(basename "$archive")" > "$repaired_checksum"
    gh release upload "$tag_name" "$repaired_checksum" --repo "$repository"
    echo "Repaired missing checksum without replacing the existing archive"
    exit 0
fi

if [ "$checksum_exists" = true ]; then
    remote_checksum="$remote_dir/$(basename "$checksum")"
    if cmp -s "$remote_checksum" "$checksum"; then
        gh release upload "$tag_name" "$archive" --repo "$repository"
        echo "Repaired missing archive from its exact source-bound checksum"
        exit 0
    fi
    echo "release checksum exists without its exact source-bound archive; refusing repair" >&2
    exit 1
fi

gh release upload "$tag_name" "$archive" "$checksum" --repo "$repository"
