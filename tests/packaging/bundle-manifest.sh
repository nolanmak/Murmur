#!/usr/bin/env bash
# Exercise the real assembly recipe with synthetic binaries and no signing tools.
set -euo pipefail
cd "$(dirname "$0")/../.."
fixture=$(mktemp -d)
trap 'rm -rf "$fixture"' EXIT
mkdir -p "$fixture/bin" "$fixture/packaging" "$fixture/scripts"
cp justfile THIRD_PARTY_NOTICES.md "$fixture/"
cp packaging/{Info.plist,AppIcon.icns} "$fixture/packaging/"
cp scripts/{dev-identity.sh,verify-bundle-manifest.sh} "$fixture/scripts/"

cat > "$fixture/bin/cargo" <<'MOCK'
#!/usr/bin/env bash
set -eu
[[ $1 == build && $2 == --locked ]]
shift 2
target="$CARGO_TARGET_DIR"
if [[ $1 == --target-dir ]]; then
    target="$2"
    shift 2
fi
[[ "$*" == '-p fotwd -p murmur --release' ]]
mkdir -p "$target/release"
for name in fotwd murmur; do
    printf '#!/bin/sh\nexit 0\n' > "$target/release/$name"
    chmod +x "$target/release/$name"
done
MOCK
cat > "$fixture/bin/cp" <<'MOCK'
#!/usr/bin/env bash
set -eu
/bin/cp "$@"
if [[ $1 == THIRD_PARTY_NOTICES.md ]]; then
    contents=${2%/Resources/*}
    case "${BUNDLE_FAULT:-}" in
        extra) printf 'synthetic fixture\n' > "$contents/Resources/.env" ;;
        symlink)
            rm "$2"
            ln -s "$PWD/THIRD_PARTY_NOTICES.md" "$2"
            ;;
        missing) rm "$contents/MacOS/murmur" ;;
        executable) chmod -x "$contents/MacOS/fotwd" ;;
    esac
fi
MOCK
cat > "$fixture/bin/codesign" <<'MOCK'
#!/usr/bin/env bash
touch signing-attempted
exit 1
MOCK
chmod +x "$fixture/bin/"*

cd "$fixture"
export PATH="$fixture/bin:$PATH" CARGO_TARGET_DIR="$fixture/other-target"
export FOTW_DEV_CERT_DIR="$fixture/dev-cert"
unset FOTW_SPEECHD
app=packaging/build/Murmur.app
mkdir -p "$app/Contents/Resources"
touch "$app/Contents/Resources/old-signing-material.p12"
just bundle
[[ ! -e "$app/Contents/Resources/old-signing-material.p12" ]]

# An extra file copied in after assembly must be rejected before signing.
touch "$app/Contents/Resources/handoff.p12"
if just release-sign fixture > "$fixture/result" 2>&1; then
    echo 'Signing accepted unexpected bundle contents' >&2
    exit 1
fi
if [[ -e signing-attempted ]]; then
    echo 'Signing started before validating the bundle' >&2
    exit 1
fi
grep -q 'bundle manifest: unexpected bundle contents' "$fixture/result"


for fault in extra symlink missing executable; do
    if BUNDLE_FAULT=$fault just bundle > "$fixture/result" 2>&1; then
        echo "Bundle assembly accepted $fault" >&2
        exit 1
    fi
    grep -q 'bundle manifest:' "$fixture/result"
done

just bundle
mkdir "$app/Contents/Helpers"
cp "$app/Contents/MacOS/fotwd" "$app/Contents/Helpers/fotw-speechd"
bash scripts/verify-bundle-manifest.sh "$app" com.flyonthewall.fotw 1
if bash scripts/verify-bundle-manifest.sh "$app" com.flyonthewall.fotw > "$fixture/result" 2>&1; then
    echo 'Default manifest accepted the optional helper' >&2
    exit 1
fi
grep -q 'bundle manifest: unexpected bundle contents' "$fixture/result"

/usr/libexec/PlistBuddy -c 'Set :CFBundleExecutable murmur' packaging/Info.plist
if just bundle > "$fixture/result" 2>&1; then
    echo 'Bundle assembly accepted a different launch executable' >&2
    exit 1
fi
grep -q 'bundle manifest:.*CFBundleExecutable' "$fixture/result"
