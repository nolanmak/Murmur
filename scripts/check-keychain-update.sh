#!/usr/bin/env bash
set -euo pipefail

fail() {
    echo "$*" >&2
    exit 1
}

[[ $# == 2 ]] || fail "Usage: bash $0 OLD.app NEW.app"
old="${1%/}/Contents/MacOS/fotwd"
new="${2%/}/Contents/MacOS/fotwd"
for binary in "$old" "$new"; do
    [[ -f "$binary" && -x "$binary" ]] || fail "Missing executable: $binary"
done

cdhash() {
    local info hash
    info=$(codesign -d --verbose=4 "$1" 2>&1) || fail "$info"
    hash=$(sed -n 's/^CDHash=\([[:xdigit:]]\{1,\}\)$/\1/p' <<< "$info")
    [[ -n "$hash" ]] || fail "No CDHash found for $1"
    printf '%s\n' "$hash"
}

old_hash=$(cdhash "$old")
new_hash=$(cdhash "$new")
[[ "$old_hash" != "$new_hash" ]] || fail "Both builds have the same CDHash. Use distinct release builds."

requirements=$(codesign -d -r- "$old" 2>&1) || fail "$requirements"
requirement=$(sed -n 's/^designated => //p' <<< "$requirements")
[[ -n "$requirement" ]] || fail "No designated requirement found for $old"

codesign --verify --strict "-R=$requirement" "$new" ||
    fail "The update fails the previous designated requirement."

echo "The update has a different CDHash and satisfies the previous designated requirement."
echo "Run the Keychain update test in CONTRIBUTING.md to verify library access."
