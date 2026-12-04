import os
from pathlib import Path
import re
import subprocess
import tomllib

ROOT = Path(__file__).resolve().parents[1]
PROVENANCE = "docs/PROVENANCE.md"
UPSTREAM = "https://github.com/nolanmak/FlyOnTheWall"
DEPENDENCY_SECTIONS = ("dependencies", "dev-dependencies", "build-dependencies")
PRIVATE_SUFFIXES = {
    ".aac", ".flac", ".key", ".m4a", ".mp3", ".ogg", ".opus", ".p12",
    ".pcm", ".pem", ".pfx", ".wav", ".webm",
}


def forbidden(name):
    path = Path(name)
    basename = path.name.lower()
    return (
        (basename.startswith(".env") and name != ".env.example")
        or path.suffix.lower() in PRIVATE_SUFFIXES
        or any(part in {"target", ".local", ".aws"} or part.endswith(".app")
               for part in path.parts)
        or path.parts[:2] == ("packaging", "build")
        or basename in {"murmur-macos-preview.zip", "murmur-macos-preview.zip.sha256"}
    )


def dependency_tables(manifest):
    for scope in (manifest, manifest.get("workspace", {}),
                  *manifest.get("target", {}).values()):
        for section in DEPENDENCY_SECTIONS:
            yield scope.get(section, {})
    yield from manifest.get("patch", {}).values()
    yield manifest.get("replace", {})


def main():
    files = {
        os.fsdecode(name)
        for name in subprocess.check_output(["git", "ls-files", "-z"], cwd=ROOT).split(b"\0")
        if name
    }
    for name in sorted(files):
        if forbidden(name):
            raise SystemExit(f"Forbidden tracked path: {name}")
    for name in ("Cargo.toml", "Cargo.lock", "LICENSE", "NOTICE", PROVENANCE, "CONTRIBUTING.md"):
        if name not in files or not (ROOT / name).is_file():
            raise SystemExit(f"Required tracked file missing: {name}")

    manifest = tomllib.loads((ROOT / "Cargo.toml").read_text())
    lock = tomllib.loads((ROOT / "Cargo.lock").read_text())
    provenance = (ROOT / PROVENANCE).read_text()
    if manifest["workspace"]["package"]["license"] != "Apache-2.0":
        raise SystemExit("Workspace license must be Apache-2.0")
    revisions = set()
    for dependencies in dependency_tables(manifest):
        for name, spec in dependencies.items():
            if not isinstance(spec, dict):
                continue
            if "path" in spec and not (ROOT / spec["path"]).resolve().is_relative_to(ROOT):
                raise SystemExit(f"Dependency path leaves the workspace: {name}")
            if spec.get("git") == UPSTREAM:
                revision = spec.get("rev", "")
                if not re.fullmatch(r"[0-9a-f]{40}", revision):
                    raise SystemExit(f"Shared dependency requires a full revision: {name}")
                revisions.add(revision)

    if len(revisions) != 1:
        raise SystemExit("Use one FlyOnTheWall revision across the manifest")
    revision = revisions.pop()
    source = f"git+{UPSTREAM}?rev={revision}#{revision}"
    locked_sources = {
        package["source"] for package in lock["package"]
        if package.get("source", "").startswith(f"git+{UPSTREAM}")
    }
    if locked_sources != {source}:
        raise SystemExit("FlyOnTheWall lockfile sources must match the manifest revision")
    for line in (f"Source: {UPSTREAM}", f"Pinned revision: `{revision}`",
                 "License: Apache-2.0; root LICENSE and NOTICE retained."):
        if line not in provenance.splitlines():
            raise SystemExit(f"{PROVENANCE} must record {line}")
    print("Repository boundaries verified")


if __name__ == "__main__":
    main()
