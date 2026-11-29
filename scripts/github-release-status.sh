#!/bin/sh
# Decide whether the exact GitHub release already exists for a rerun.
set -eu

repository=${1:?usage: github-release-status.sh OWNER/REPO TAG_NAME [RELEASE_SHA]}
tag_name=${2:?usage: github-release-status.sh OWNER/REPO TAG_NAME [RELEASE_SHA]}
release_sha=${3:-}
output_file=${GITHUB_OUTPUT:?GITHUB_OUTPUT must name the workflow output file}
: "${GH_TOKEN:?GH_TOKEN is required for the GitHub release lookup}"

if ! printf '%s\n' "$repository" | grep -Eq '^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$'; then
    echo "invalid GitHub repository: $repository" >&2
    exit 1
fi
if [ -n "$release_sha" ] && ! printf '%s\n' "$release_sha" | grep -Eq '^[0-9a-f]{40}$'; then
    echo "invalid release commit: $release_sha" >&2
    exit 1
fi
script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
"$script_dir/validate-release-tag.sh" "$tag_name"

response_file=$(mktemp)
matches_file=$(mktemp)
trap 'rm -f "$response_file" "$matches_file"' EXIT HUP INT TERM

# Prints the HTTP status; the body lands in $response_file.
github_get() {
    curl --silent --show-error \
        --connect-timeout 10 \
        --max-time 30 \
        --header "Authorization: Bearer $GH_TOKEN" \
        --header 'Accept: application/vnd.github+json' \
        --header 'X-GitHub-Api-Version: 2022-11-28' \
        --output "$response_file" \
        --write-out '%{http_code}' \
        "$1"
}

status=$(github_get "https://api.github.com/repos/${repository}/releases/tags/${tag_name}")

case "$status" in
    200)
        echo "exists=true" >> "$output_file"
        echo "GitHub release $tag_name already exists; reusing it"
        exit 0
        ;;
    404)
        ;;
    *)
        echo "GitHub release lookup returned HTTP $status" >&2
        exit 1
        ;;
esac

# The by-tag endpoint returns only published releases, so a rerun before the
# publish job undrafts would see 404 here and create a second draft. Only the
# listing includes drafts; search all of it for drafts carrying this tag.
# GitHub lists drafts only to a token with push access: a read-only token gets
# a 200 listing without them and this script would then report absence. The
# calling job must keep `contents: write` on this step, not only on create.
page=1
while :; do
    status=$(github_get "https://api.github.com/repos/${repository}/releases?per_page=100&page=${page}")
    if [ "$status" != 200 ]; then
        echo "GitHub release listing returned HTTP $status" >&2
        exit 1
    fi
    if ! page_size=$(jq -e 'if type == "array" then length else error("not an array") end' "$response_file"); then
        echo "GitHub release listing page $page is malformed" >&2
        exit 1
    fi
    jq -r --arg tag "$tag_name" \
        '.[] | select(.draft == true and .tag_name == $tag) | "\(.id) \(.target_commitish)"' \
        "$response_file" >> "$matches_file"
    [ "$page_size" -ge 100 ] || break
    page=$((page + 1))
    if [ "$page" -gt 100 ]; then
        echo "GitHub release listing exceeds 100 pages; refusing to guess" >&2
        exit 1
    fi
done

match_count=$(wc -l < "$matches_file" | tr -d ' ')
case "$match_count" in
    0)
        echo "exists=false" >> "$output_file"
        echo "GitHub release $tag_name does not exist; creation is required"
        exit 0
        ;;
    1)
        ;;
    *)
        draft_ids=$(awk '{ print $1 }' "$matches_file" | tr '\n' ' ' | sed 's/ $//')
        echo "multiple draft releases carry tag $tag_name (ids: $draft_ids); resolve by hand" >&2
        exit 1
        ;;
esac

read -r draft_id draft_target < "$matches_file"
if printf '%s\n' "$draft_target" | grep -Eq '^[0-9a-f]{40}$'; then
    if [ "$draft_target" != "$release_sha" ]; then
        echo "draft release $draft_id targets $draft_target, not release commit ${release_sha:-(unknown)}" >&2
        exit 1
    fi
fi
# Any other target_commitish, normally a branch name, is only where GitHub
# would create the tag if it were missing. The tag already exists (create uses
# --verify-tag) and verify-remote-release-tag.sh has bound it to the
# checked-out commit, so the draft resolves to that commit through its tag; the
# target is inert. The full-sha comparison above refuses a draft visibly made
# for another commit; it is not what binds the release to its commit.

echo "exists=true" >> "$output_file"
echo "GitHub release $tag_name exists as draft $draft_id; reusing draft $draft_id"
