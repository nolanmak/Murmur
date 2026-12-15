#!/usr/bin/env bash
# Check that the app bundle ships the `murmur` CLI, signed under the app's
# own code identifier (docs/specs/MURMUR_MERGE.md D12).
#
# macOS keys a keychain item's access to the caller's designated requirement,
# which pins the identifier. codesign derives the identifier from the file
# name unless told otherwise, so a CLI signed without `-i` is a different
# principal than the app and asks for approval. Run by `just verify-bundle`.
#
#   verify-bundle-cli.sh <App.app> <bundle identifier>
set -euo pipefail
app="${1:?usage: verify-bundle-cli.sh <App.app> <bundle identifier>}"
want="${2:?usage: verify-bundle-cli.sh <App.app> <bundle identifier>}"
cli="$app/Contents/MacOS/murmur"
if [[ ! -x "$cli" ]]; then
    echo "✗ bundle lacks Contents/MacOS/murmur" >&2
    exit 1
fi
# Captured before matching: `codesign | grep -q` under pipefail reports a
# match as a failure when grep exits first.
if ! info=$(codesign -d --verbose=2 "$cli" 2>&1); then
    echo "✗ $cli is not signed" >&2
    exit 1
fi
have=$(sed -n 's/^Identifier=//p' <<<"$info" | head -n 1)
if [[ "$have" != "$want" ]]; then
    echo "✗ $cli is signed as '$have', not '$want'" >&2
    exit 1
fi
echo "✓ murmur CLI is signed as $want"
