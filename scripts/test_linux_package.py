"""Synthetic package and per-user lifecycle coverage."""
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import unittest

import linux_package


class LinuxPackageTests(unittest.TestCase):
    def test_manifest_and_user_lifecycle(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root / "murmur"
            binary.write_text("#!/bin/sh\nprintf 'first build\\n'\n")
            archive = linux_package.package(binary, root)
            digest = hashlib.sha256(archive.read_bytes()).hexdigest()
            self.assertEqual(
                archive.with_suffix(".gz.sha256").read_text(),
                f"{digest}  {archive.name}\n",
            )
            linux_package.package(binary, root)
            self.assertEqual(hashlib.sha256(archive.read_bytes()).hexdigest(), digest)
            with tarfile.open(archive) as package:
                self.assertEqual(set(package.getnames()), {
                    "murmur", "install.py", "murmur.desktop", "LICENSE",
                    "NOTICE", "THIRD_PARTY_NOTICES.md", "linux.md",
                })
                payload = root / "payload"
                package.extractall(payload, filter="data")

            home = root / "test home"
            config = root / "config"
            data = root / "data"
            env = {"HOME": str(home), "XDG_CONFIG_HOME": str(config),
                   "XDG_DATA_HOME": str(data), "PATH": os.defpath}

            def install(*args):
                subprocess.run(
                    [sys.executable, payload / "install.py", *args],
                    env=env, check=True, capture_output=True,
                )

            launcher = data / "applications/murmur.desktop"
            autostart = config / "autostart/murmur.desktop"
            credentials = config / "murmur/.env"
            credentials.parent.mkdir(parents=True)
            credentials.write_text("DEEPGRAM_API_KEY=synthetic\n")
            credentials.chmod(0o600)
            install("install")
            self.assertIn('murmur" doctor deepgram', launcher.read_text())
            self.assertFalse(autostart.exists())
            installed = home / ".local/bin/murmur"
            self.assertEqual(subprocess.check_output([installed]), b"first build\n")
            (payload / "murmur").write_text("#!/bin/sh\nprintf 'upgrade\\n'\n")
            install("install", "--autostart")
            self.assertEqual(subprocess.check_output([installed]), b"upgrade\n")
            self.assertIn("Terminal=false", autostart.read_text())
            install("install")
            self.assertTrue(autostart.exists())
            install("uninstall")
            self.assertFalse(installed.exists())
            self.assertFalse(launcher.exists())
            self.assertFalse(autostart.exists())
            self.assertEqual(credentials.stat().st_mode & 0o777, 0o600)
            self.assertEqual(credentials.read_text(), "DEEPGRAM_API_KEY=synthetic\n")
            install("uninstall", "--purge-config")
            self.assertFalse(credentials.parent.exists())
