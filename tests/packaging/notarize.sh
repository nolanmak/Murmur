#!/usr/bin/env bash
# Exercise the release recipe without Apple services or signing credentials.
set -euo pipefail
cd "$(dirname "$0")/../.."
fixture=$(mktemp -d)
trap 'rm -rf "$fixture"' EXIT
mkdir -p "$fixture/bin" "$fixture/packaging/build"
# Replace the absolute ditto path only in the fixture.
sed 's|/usr/bin/ditto|ditto|g' justfile > "$fixture/justfile"

cat > "$fixture/bin/ditto" <<'MOCK'
#!/usr/bin/env bash
set -eu
[[ $# == 5 && $1 == -c && $2 == -k && $3 == --keepParent ]]
[[ $4 == packaging/build/FlyOnTheWall.app ]]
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
        [[ $(cat "$3") == unstapled ]]
        [[ $(cat packaging/build/FlyOnTheWall.zip) == previous ]]
        ;;
    'stapler staple') touch stapled ;;
    'stapler validate') [[ -f stapled ]] ;;
    *) exit 1 ;;
esac
MOCK
cat > "$fixture/bin/codesign" <<'MOCK'
#!/usr/bin/env bash
[[ -f stapled && "$*" == "--verify --deep --strict packaging/build/FlyOnTheWall.app" ]]
MOCK
cat > "$fixture/bin/spctl" <<'MOCK'
#!/usr/bin/env bash
touch assessed
[[ -f stapled && ${FAIL_ASSESSMENT:-0} == 0 ]]
MOCK
chmod +x "$fixture/bin/"*
cd "$fixture"
export PATH="$fixture/bin:$PATH"
zip=packaging/build/FlyOnTheWall.zip
printf 'previous\n' > "$zip"

if FAIL_ASSESSMENT=1 just notarize fixture; then
    echo "assessment failure must fail the recipe" >&2
    exit 1
fi
[[ -f assessed ]]
[[ $(cat "$zip") == previous ]]
[[ $(find packaging/build -mindepth 1 -print) == "$zip" ]]

rm stapled assessed
just notarize fixture
[[ $(cat "$zip") == stapled ]]
[[ $(find packaging/build -mindepth 1 -print) == "$zip" ]]
