#!/usr/bin/env bash
# Fail if anything sets the panic strategy to abort.
#
# Dictation runs inside the recorder's process and its entry points are
# wrapped in catch_unwind, so a bug there stops dictation instead of a
# meeting recording (docs/specs/MURMUR_MERGE.md D11). With panic=abort that
# containment silently stops working. Run by `just lint`.
set -euo pipefail
root="${1:-.}"
found=0
while IFS= read -r -d '' file; do
    # Comment lines do not count.
    if grep -nE "^[^#]*panic[[:space:]]*=[[:space:]]*[\"']?abort" "$file" >/dev/null; then
        echo "panic strategy is abort in ${file#"$root"/}; dictation's panic containment needs unwinding" >&2
        found=1
    fi
done < <(find "$root" \( -name target -o -name .git -o -name node_modules \) -prune -o \
    \( -name Cargo.toml -o -path '*/.cargo/config.toml' -o -path '*/.cargo/config' \) -type f -print0)
exit "$found"
