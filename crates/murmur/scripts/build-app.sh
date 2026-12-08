#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
cargo build --locked -p murmur
# Murmur is a workspace member, so Cargo's target directory is the
# workspace's, not ./target.
TTS_TARGET=${CARGO_TARGET_DIR:-$(cargo metadata --locked --no-deps --format-version 1 |
    python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')}
TTS_APP="$PWD/Murmur.app"
# Assemble under the target directory so a failed signature never touches the
# installed app.
TTS_STAGE="$TTS_TARGET/stage/Murmur.app"
rm -rf "$TTS_STAGE"
mkdir -p "$TTS_STAGE/Contents/MacOS" "$TTS_STAGE/Contents/Resources"
cp "$TTS_TARGET/debug/murmur" "$TTS_STAGE/Contents/MacOS/murmur"
cp packaging/Info.plist "$TTS_STAGE/Contents/Info.plist"
cp README.md "$TTS_STAGE/Contents/Resources/README.md"
cp LICENSE "$TTS_STAGE/Contents/Resources/LICENSE"
cp NOTICE "$TTS_STAGE/Contents/Resources/NOTICE"
cp THIRD_PARTY_NOTICES.md "$TTS_STAGE/Contents/Resources/THIRD_PARTY_NOTICES.md"
# Opt-in: MURMUR_SPEECHD=1 bundles the fotw-speechd helper that runs Local
# Parakeet (nolanmak/murmur-deprecated#101), built from this workspace's helpers/fotw-speechd by
# scripts/build-speechd.sh. Without it no Swift is needed and Local Parakeet
# reports that this build lacks the helper.
if [ "${MURMUR_SPEECHD:-}" = 1 ]; then
    helper=$(./scripts/build-speechd.sh)
    mkdir -p "$TTS_STAGE/Contents/Helpers"
    cp "$helper" "$TTS_STAGE/Contents/Helpers/fotw-speechd"
fi
exec ./scripts/sign-app.sh "$TTS_STAGE" "$TTS_APP"
