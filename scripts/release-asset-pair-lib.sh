# Shared release asset pair checks; sourced, not executed.

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{ print $1 }'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{ print $1 }'
    else
        echo "no SHA-256 tool available (need sha256sum or shasum)" >&2
        return 1
    fi
}

# asset_pair_is_internally_valid ARCHIVE CHECKSUM: CHECKSUM is exactly one
# "<sha256> <name>" line naming ARCHIVE's basename and matching its bytes.
# A missing SHA-256 tool is an error, not an invalid pair: callers run this
# as a condition, where `set -e` would not stop them, so it exits.
asset_pair_is_internally_valid() {
    pair_fields=$(awk 'END { if (NR == 1) print NF; else print 0 }' "$2")
    pair_declared_digest=$(awk 'NR == 1 { print $1 }' "$2")
    pair_declared_name=$(awk 'NR == 1 { print $2 }' "$2")
    pair_archive_digest=$(sha256_file "$1") || exit 1
    [ "$pair_fields" = 2 ] &&
        printf '%s\n' "$pair_declared_digest" | grep -Eq '^[0-9a-fA-F]{64}$' &&
        [ "$pair_declared_name" = "$(basename "$1")" ] &&
        [ "$pair_declared_digest" = "$pair_archive_digest" ]
}
