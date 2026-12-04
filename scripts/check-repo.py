from pathlib import Path
import os
import subprocess

root = Path(__file__).resolve().parents[1]
files = subprocess.check_output(["git", "ls-files", "-z"], cwd=root).split(b"\0")
excluded_suffixes = {
    ".pcm", ".wav", ".p12", ".pem", ".pfx", ".p8", ".key",
    ".keychain", ".keychain-db", ".mobileprovision", ".provisionprofile",
}
for name in filter(None, map(os.fsdecode, files)):
    path = Path(name)
    if (
        (path.name.lower().startswith(".env") and path.name != ".env.example")
        or path.suffix.lower() in excluded_suffixes
        or any(p in {"target", ".local"} or p.lower().endswith(".app") for p in path.parts)
    ):
        raise SystemExit(f"Excluded file is tracked: {name!r}")

for name in ["LICENSE", "NOTICE", "THIRD_PARTY_NOTICES.md", "docs/PROVENANCE.md", "CONTRIBUTING.md"]:
    if not (root / name).is_file():
        raise SystemExit(f"Required file is missing: {name}")

print("Repository boundaries verified")
