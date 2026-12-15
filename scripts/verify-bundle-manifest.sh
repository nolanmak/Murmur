#!/usr/bin/env bash
# Validate the unsigned payload before codesign adds its own metadata.
set -euo pipefail
app="${1:?expected app path}"
bundle_id="${2:?expected bundle identifier}"
speechd="${3:-}"

fail() {
    echo "bundle manifest: $*" >&2
    exit 1
}

directories=(Contents Contents/MacOS Contents/Resources)
executables=(Contents/MacOS/fotwd Contents/MacOS/murmur)
resources=(
    Contents/Info.plist
    Contents/PkgInfo
    Contents/Resources/AppIcon.icns
    Contents/Resources/THIRD_PARTY_NOTICES.md
)
if [[ -n "$speechd" ]]; then
    directories+=(Contents/Helpers)
    executables+=(Contents/Helpers/fotw-speechd)
fi

[[ -d "$app" && ! -L "$app" ]] || fail 'expected an app directory'
cd "$app"
for path in "${directories[@]}"; do
    [[ -d "$path" && ! -L "$path" ]] || fail "expected directory $path"
done
for path in "${executables[@]}" "${resources[@]}"; do
    [[ -f "$path" && -s "$path" && ! -L "$path" ]] || fail "expected nonempty regular file $path"
done
for path in "${executables[@]}"; do
    [[ -x "$path" ]] || fail "expected executable $path"
done

export LC_ALL=C
actual=$(find . -mindepth 1 -print | sort)
expected=$(printf './%s\n' "${directories[@]}" "${executables[@]}" "${resources[@]}" | sort)
[[ "$actual" == "$expected" ]] || fail 'unexpected bundle contents'
[[ $(cat Contents/PkgInfo) == 'APPL????' ]] || fail 'incorrect PkgInfo'

plist=Contents/Info.plist
plutil -lint "$plist"
check_plist() {
    local key="$1" expected_value="$2" value
    value=$(/usr/libexec/PlistBuddy -c "Print :$key" "$plist") ||
        fail "missing $key"
    [[ "$value" == "$expected_value" ]] || fail "incorrect $key"
}
check_plist CFBundleIdentifier "$bundle_id"
check_plist CFBundleExecutable fotwd
check_plist CFBundlePackageType APPL
check_plist CFBundleIconFile AppIcon
check_plist LSUIElement true
for key in NSAudioCaptureUsageDescription NSMicrophoneUsageDescription; do
    value=$(/usr/libexec/PlistBuddy -c "Print :$key" "$plist") ||
        fail "missing $key"
    [[ -n "$value" ]] || fail "empty $key"
done
