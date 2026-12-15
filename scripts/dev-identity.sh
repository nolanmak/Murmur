#!/usr/bin/env bash
# Print the name of the local code-signing identity `just dev-sign` uses.
#
# A new setup gets "Murmur Dev". A Mac whose dev keychain already holds the
# identity created before the rename, "FlyOnTheWall Dev", keeps it: macOS ties
# permissions (microphone, system audio, Accessibility, Input Monitoring) and
# keychain approvals to the signing certificate, so switching would make all
# of them be granted again.
#
#   dev-identity.sh <dev cert folder>
set -euo pipefail
dir="${1:?usage: dev-identity.sh <dev cert folder>}"
kc="$dir/fotw-dev.keychain-db"
legacy="FlyOnTheWall Dev"
if [[ -f "$kc" ]]; then
    # Captured before matching; see the pipefail note in verify-bundle.
    listing=$(security find-identity -p codesigning "$kc" 2>/dev/null || true)
    if [[ "$listing" == *"\"$legacy\""* ]]; then
        echo "$legacy"
        exit 0
    fi
fi
echo "Murmur Dev"
