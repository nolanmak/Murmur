#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."

python3 - <<'PY'
import pathlib
import plistlib
import re
import subprocess

with open("packaging/Info.plist", "rb") as file:
    info = plistlib.load(file)
assert info["CFBundleName"] == info["CFBundleDisplayName"] == "Murmur"
assert info["CFBundleIdentifier"] == "com.flyonthewall.fotw"
assert info["CFBundleExecutable"] == "fotwd"
usage_keys = {
    "NSAudioCaptureUsageDescription",
    "NSMicrophoneUsageDescription",
    "NSAppleEventsUsageDescription",
    "NSCalendarsFullAccessUsageDescription",
}
assert {key for key in info if key.endswith("UsageDescription")} == usage_keys
assert all("Murmur" in info[key] for key in usage_keys)
assert all(word in info["NSMicrophoneUsageDescription"] for word in ("meetings", "dictation"))

justfile = pathlib.Path("justfile").read_text()
for variable, value in {
    "app_name": "Murmur",
    "bundle_id": "com.flyonthewall.fotw",
    "dev_ident": "FlyOn" + "TheWall Dev",
}.items():
    assert re.search(rf'^{variable}\s*:=\s*"{re.escape(value)}"$', justfile, re.MULTILINE)

allowlist = set()
for line in pathlib.Path("docs/rename-allowlist.txt").read_text().splitlines():
    if line and not line.startswith("#"):
        path, reason = line.split("\t", 1)
        assert reason.strip(), path
        allowlist.add(path)

former_name = b"FlyOn" + b"TheWall"
files = subprocess.check_output(["git", "ls-files", "--cached", "--others", "--exclude-standard", "-z"])
matches = set()
for name in filter(None, files.decode().split("\0")):
    path = pathlib.Path(name)
    if path.is_file() and not path.is_symlink() and former_name in path.read_bytes():
        matches.add(name)
assert matches == allowlist, (f"Unexpected: {sorted(matches - allowlist)}; "
                             f"Stale: {sorted(allowlist - matches)}")
PY
