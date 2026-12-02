"""Build a Murmur Linux preview archive from a locked native release build."""
import argparse
import gzip
import hashlib
import io
from pathlib import Path
import platform
import subprocess
import tarfile

ROOT = Path(__file__).resolve().parents[1]
NAME = "Murmur-linux-x86_64-preview.tar.gz"
FILES = {
    "install.py": "packaging/linux/install.py",
    "murmur.desktop": "packaging/linux/murmur.desktop",
    "LICENSE": "LICENSE",
    "NOTICE": "NOTICE",
    "THIRD_PARTY_NOTICES.md": "THIRD_PARTY_NOTICES.md",
    "linux.md": "docs/linux.md",
}


def package(binary, output):
    output.mkdir(parents=True, exist_ok=True)
    archive = output / NAME
    with archive.open("wb") as raw:
        with gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=0) as compressed:
            with tarfile.open(fileobj=compressed, mode="w", format=tarfile.USTAR_FORMAT) as tar:
                for name, source in {"murmur": binary, **FILES}.items():
                    contents = (ROOT / source).read_bytes()
                    entry = tarfile.TarInfo(name)
                    entry.size = len(contents)
                    entry.mode = 0o755 if name == "murmur" else 0o644
                    tar.addfile(entry, io.BytesIO(contents))
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    archive.with_suffix(".gz.sha256").write_text(f"{digest}  {archive.name}\n")
    return archive


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=ROOT / "target/linux-package")
    args = parser.parse_args()
    if platform.system() != "Linux" or platform.machine() != "x86_64":
        parser.error("Build on Ubuntu 24.04 LTS (x86_64)")
    release = platform.freedesktop_os_release()
    if (release.get("ID"), release.get("VERSION_ID")) != ("ubuntu", "24.04"):
        parser.error("Build on Ubuntu 24.04 LTS (x86_64)")

    target_dir = ROOT / "target/linux-package-build"
    target = "x86_64-unknown-linux-gnu"
    subprocess.run(
        ["cargo", "build", "--locked", "--release", "--bin", "murmur",
         "--target-dir", str(target_dir), "--target", target],
        cwd=ROOT, check=True,
    )
    print(package(target_dir / target / "release/murmur", args.output))


if __name__ == "__main__":
    main()
