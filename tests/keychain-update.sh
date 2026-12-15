#!/usr/bin/env bash
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
fixture=$(mktemp -d)
trap 'rm -rf "$fixture"' EXIT
export PATH="$fixture:$PATH"
old="$fixture/old release.app"
new="$fixture/new release.app"
mkdir -p "$old/Contents/MacOS" "$new/Contents/MacOS"
touch "$old/Contents/MacOS/fotwd" "$new/Contents/MacOS/fotwd"
chmod +x "$old/Contents/MacOS/fotwd" "$new/Contents/MacOS/fotwd"

cat > "$fixture/codesign" <<'MOCK'
#!/usr/bin/env bash
set -eu
case "$*" in
    *'/Contents/MacOS/fotwd') ;;
    *) exit 2 ;;
esac
case "$1 $2" in
    '-d -r-')
        echo 'designated => identifier "com.flyonthewall.fotw" and anchor apple generic' >&2
        ;;
    '-d --verbose=4')
        case "$3" in
            *'old release.app'*) echo 'CDHash=abc123' >&2 ;;
            *) echo "CDHash=${NEW_HASH:-def456}" >&2 ;;
        esac
        ;;
    '--verify --strict')
        [[ "$#" == 4 &&
           "$3" == '-R=identifier "com.flyonthewall.fotw" and anchor apple generic' &&
           "$4" == *'new release.app/Contents/MacOS/fotwd' ]]
        [[ "${INCOMPATIBLE:-0}" == 0 ]]
        ;;
    *) exit 2 ;;
esac
MOCK
chmod +x "$fixture/codesign"

check() {
    bash "$repo/scripts/check-keychain-update.sh" "$old" "$new"
}

check | grep -F 'satisfies the previous designated requirement'
if output=$(NEW_HASH=abc123 check 2>&1); then
    echo 'Accepted an update with an identical CDHash' >&2
    exit 1
fi
[[ "$output" == *'same CDHash'* ]]
if output=$(INCOMPATIBLE=1 check 2>&1); then
    echo 'Accepted an update that fails the previous requirement' >&2
    exit 1
fi
[[ "$output" == *'fails the previous designated requirement'* ]]
