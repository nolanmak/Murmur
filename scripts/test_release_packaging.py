"""Exercise packaging and tracked-file policy without Cargo, keychains or network."""

import os
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]


class ReleasePackaging(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name)
        for directory in ("scripts", "bin", "packaging"):
            (self.root / directory).mkdir()
        self.env = {"PATH": f"{self.root / 'bin'}:/usr/bin:/bin", "HOME": work.name}

    def copy(self, name):
        shutil.copy2(ROOT / name, self.root / name)

    def script(self, name, body):
        path = self.root / name
        path.write_text("#!/bin/sh\nset -eu\n" + body)
        path.chmod(0o755)

    def test_release_build_installs_only_the_declared_bundle_files(self):
        resources = {"README.md", "LICENSE", "NOTICE", "THIRD_PARTY_NOTICES.md"}
        for name in resources | {"scripts/build-app.sh", "packaging/Info.plist"}:
            self.copy(name)
        for name in (".env", "signing.p12", "packaging/local.keychain-db"):
            (self.root / name).write_text("synthetic fixture")
        self.script(
            "bin/cargo",
            'test "$1" = build && test "$2" = --locked && test "$3" = --target-dir || exit 2\n'
            'profile=debug\n'
            'if [ "${5-}" = --release ]; then profile=release; fi\n'
            'mkdir -p "$4/$profile"\n'
            'printf "%s" "$profile" > "$4/$profile/murmur"\n'
            'chmod +x "$4/$profile/murmur"\n',
        )
        self.script("scripts/sign-app.sh", 'mv "$1" "$2"\n')
        subprocess.run(
            ["sh", self.root / "scripts/build-app.sh", "--release"],
            env=self.env,
            check=True,
        )
        contents = self.root / "Murmur.app/Contents"
        self.assertEqual(
            {p.relative_to(contents).as_posix() for p in contents.rglob("*") if p.is_file()},
            {"Info.plist", "MacOS/murmur"} | {f"Resources/{name}" for name in resources},
        )
        info = plistlib.loads((contents / "Info.plist").read_bytes())
        self.assertEqual(info["CFBundleIdentifier"], "com.shipsystems.texttospeech")
        self.assertEqual(info["CFBundlePackageType"], "APPL")
        self.assertTrue(info["LSUIElement"])
        self.assertTrue(info["NSMicrophoneUsageDescription"].strip())
        executable = contents / "MacOS" / info["CFBundleExecutable"]
        self.assertTrue(os.access(executable, os.X_OK))
        self.assertEqual(executable.read_text(), "release")
        for name in resources:
            self.assertEqual((contents / "Resources" / name).read_bytes(), (ROOT / name).read_bytes())

    def test_tracked_signing_material_is_rejected(self):
        self.copy("scripts/check-repo.py")
        for name in ("LICENSE", "NOTICE", "CONTRIBUTING.md", "THIRD_PARTY_NOTICES.md",
                     "packaging/Info.plist", "docs/PROVENANCE.md"):
            path = self.root / name
            path.parent.mkdir(exist_ok=True)
            path.touch()
        self.script("bin/git", 'printf "%s\\0" "$FIXTURE_TRACKED"\n')
        for name in (".env.example", "packaging/identity.P12", "packaging/dev.keychain-db",
                     "packaging/AuthKey_TEST.p8", "packaging/cert.pfx"):
            with self.subTest(name=name):
                output = subprocess.run(
                    [sys.executable, self.root / "scripts/check-repo.py"],
                    env={**self.env, "FIXTURE_TRACKED": name},
                    capture_output=True,
                    text=True,
                )
                if name == ".env.example":
                    self.assertEqual(output.returncode, 0, output.stderr)
                else:
                    self.assertNotEqual(output.returncode, 0)
                    self.assertIn(name, output.stderr)


if __name__ == "__main__":
    unittest.main()
