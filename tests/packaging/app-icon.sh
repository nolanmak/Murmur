#!/usr/bin/env bash
# Verify the dashboard and macOS bundle carry the same artwork.
set -euo pipefail
cd "$(dirname "$0")/../.."
fixture=$(mktemp -d)
trap 'rm -rf "$fixture"' EXIT

for size in 16 512; do
    rsvg-convert -w "$size" -h "$size" packaging/AppIcon.svg > "$fixture/app-$size.png"
    rsvg-convert -w "$size" -h "$size" crates/fotw-web/ui/favicon.svg > "$fixture/web-$size.png"
    if ! cmp -s "$fixture/app-$size.png" "$fixture/web-$size.png"; then
        echo "Dashboard favicon and app icon differ at ${size}px" >&2
        exit 1
    fi
done

mkdir "$fixture/expected.iconset"
for size in 16 32 128 256 512; do
    rsvg-convert -w "$size" -h "$size" packaging/AppIcon.svg \
        > "$fixture/expected.iconset/icon_${size}x${size}.png"
    rsvg-convert -w "$((size * 2))" -h "$((size * 2))" packaging/AppIcon.svg \
        > "$fixture/expected.iconset/icon_${size}x${size}@2x.png"
done

iconutil -c icns "$fixture/expected.iconset" -o "$fixture/expected.icns"
iconutil -c iconset "$fixture/expected.icns" -o "$fixture/reference.iconset"
iconutil -c iconset packaging/AppIcon.icns -o "$fixture/bundled.iconset"
diff -qr "$fixture/reference.iconset" "$fixture/bundled.iconset"
