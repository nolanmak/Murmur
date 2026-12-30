#!/usr/bin/env bash
# Exercise the release recipe without Apple services or signing credentials.
set -euo pipefail
cd "$(dirname "$0")/../.."
fixture=$(mktemp -d)
trap 'rm -rf "$fixture"' EXIT
mkdir -p "$fixture/bin" "$fixture/packaging/build" "$fixture/scripts"
cp scripts/dev-identity.sh "$fixture/scripts/"
# Replace the absolute ditto path only in the fixture.
sed 's|/usr/bin/ditto|ditto|g' justfile > "$fixture/justfile"

cat > "$fixture/bin/ditto" <<'MOCK'
#!/usr/bin/env bash
set -eu
[[ $# == 5 && $1 == -c && $2 == -k && $3 == --keepParent ]]
[[ $4 == packaging/build/Murmur.app ]]
if [[ -f stapled ]]; then
    session=stapled
else
    session=unstapled
fi
printf '%s\n' "$session" > "${@: -1}"
MOCK
cat > "$fixture/bin/xcrun" <<'MOCK'
#!/usr/bin/env bash
set -eu
case "$1 $2" in
    'notarytool submit')
        touch submitted
        [[ -f verified-before-submission ]]
        [[ $(cat "$3") == unstapled ]]
        [[ $(cat packaging/build/Murmur.zip) == previous ]]
        ;;
    'stapler staple') touch stapled ;;
    'stapler validate') [[ -f stapled ]] ;;
    *) exit 1 ;;
esac
MOCK
cat > "$fixture/bin/codesign" <<'MOCK'
#!/usr/bin/env bash
set -eu
[[ "$*" == "--verify --deep --strict packaging/build/Murmur.app" ]]
[[ ${BAD_SIGNATURE:-0} == 0 ]]
if [[ -f stapled ]]; then
    touch verified-after-stapling
else
    touch verified-before-submission
fi
MOCK
cat > "$fixture/bin/spctl" <<'MOCK'
#!/usr/bin/env bash
touch assessed
[[ -f verified-after-stapling && ${FAIL_ASSESSMENT:-0} == 0 ]]
MOCK
chmod +x "$fixture/bin/"*
cd "$fixture"
export PATH="$fixture/bin:$PATH"
export FOTW_DEV_CERT_DIR="$fixture/dev-cert"
zip=packaging/build/Murmur.zip
printf 'previous\n' > "$zip"

if BAD_SIGNATURE=1 just notarize fixture; then
    echo "invalid signature must fail the recipe" >&2
    exit 1
fi
if [[ -e submitted ]]; then
    echo "invalid signature reached notarization submission" >&2
    exit 1
fi
[[ $(cat "$zip") == previous ]]
[[ $(find packaging/build -mindepth 1 -print) == "$zip" ]]

if FAIL_ASSESSMENT=1 just notarize fixture; then
    echo "assessment failure must fail the recipe" >&2
    exit 1
fi
[[ -f assessed ]]
[[ $(cat "$zip") == previous ]]
[[ $(find packaging/build -mindepth 1 -print) == "$zip" ]]

rm stapled assessed submitted verified-before-submission verified-after-stapling
just notarize fixture
[[ $(cat "$zip") == stapled ]]
[[ $(find packaging/build -mindepth 1 -print) == "$zip" ]]
