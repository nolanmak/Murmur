#!/usr/bin/env bash
# Run before Cargo starts the bundled WebRTC dependency build.
set -euo pipefail

rustc_bin=${RUSTC:-rustc}
sysroot=$("$rustc_bin" --print sysroot)
host=$("$rustc_bin" -vV | sed -n 's/^host: //p')
objcopy="$sysroot/lib/rustlib/$host/bin/rust-objcopy"
if [[ ! -x "$objcopy" ]]; then
    echo "WebRTC build requires $objcopy. Run rustup component add llvm-tools-preview for the active toolchain." >&2
    exit 1
fi

for tool in meson ninja pkg-config; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "WebRTC build requires $tool on PATH. On macOS, run brew install meson ninja pkg-config." >&2
        exit 1
    fi
done
