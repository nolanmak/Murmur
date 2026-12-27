"""Install, upgrade and uninstall into a temporary home. Nothing here touches
the real one, and the "binary" is a script."""
import os
from pathlib import Path
import shutil
import stat
import subprocess
import tempfile
import unittest

CRATE = Path(__file__).resolve().parents[1]
SCRIPT = CRATE / "packaging/linux-install.sh"


class LinuxInstall(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        # A space, because homes can have one.
        self.home = Path(temporary.name) / "home of fixture"
        self.home.mkdir()
        self.binary = Path(temporary.name) / "built-murmur"
        self.binary.write_text("#!/bin/sh\necho \"fixture 1 $*\"\n")
        self.binary.chmod(0o755)
        self.config = self.home / ".config/murmur"
        self.prefix = self.home / ".local"

    def run_script(self, *args, ok=True, **extra):
        result = subprocess.run(
            ["sh", str(SCRIPT), *args], capture_output=True, text=True,
            env={"HOME": str(self.home), "PATH": "/usr/bin:/bin", **extra})
        self.assertEqual(result.returncode == 0, ok, result.stdout + result.stderr)
        return result.stdout + result.stderr

    def install(self, *args, **extra):
        return self.run_script("install", "--binary", str(self.binary), *args, **extra)

    def files(self):
        return sorted(str(p.relative_to(self.home))
                      for p in self.home.rglob("*") if not p.is_dir())

    def test_a_clean_install_runs_and_uninstalls_completely(self):
        self.install()
        self.assertEqual(self.files(), [
            ".local/bin/murmur",
            ".local/share/applications/murmur.desktop",
            ".local/share/doc/murmur/LICENSE",
            ".local/share/doc/murmur/NOTICE",
            ".local/share/doc/murmur/THIRD_PARTY_NOTICES.md",
        ])
        installed = self.prefix / "bin/murmur"
        self.assertEqual(stat.S_IMODE(installed.stat().st_mode), 0o755)
        self.assertEqual(subprocess.check_output([installed, "run"], text=True), "fixture 1 run\n")
        self.run_script("uninstall")
        self.assertEqual(self.files(), [])
        # Uninstalling twice is not an error.
        self.run_script("uninstall")

    def test_the_launcher_starts_the_installed_copy_without_a_path(self):
        self.install()
        entry = (self.prefix / "share/applications/murmur.desktop").read_text()
        self.assertIn(f'Exec="{self.prefix}/bin/murmur" run\n', entry)
        if checker := shutil.which("desktop-file-validate"):
            subprocess.run([checker, self.prefix / "share/applications/murmur.desktop"],
                           check=True)

    def test_startup_is_opt_in_and_goes_with_the_app(self):
        startup = self.home / ".config/autostart/murmur.desktop"
        self.install()
        self.assertFalse(startup.exists())
        self.install("--autostart")
        self.assertIn("/bin/murmur\" run", startup.read_text())
        # An upgrade keeps the choice.
        self.install()
        self.assertTrue(startup.exists())
        self.run_script("uninstall")
        self.assertFalse(startup.exists())

    def test_an_upgrade_replaces_the_binary_even_while_it_runs(self):
        self.install()
        installed = self.prefix / "bin/murmur"
        with open(installed) as running:
            before = os.fstat(running.fileno()).st_ino
            self.binary.write_text("#!/bin/sh\necho \"fixture 2 $*\"\n")
            self.install()
            self.assertNotEqual(installed.stat().st_ino, before)
            self.assertIn("fixture 1", running.read())
        self.assertIn("fixture 2", installed.read_text())

    def test_settings_and_keys_stay_unless_asked_for(self):
        self.install()
        self.config.mkdir(parents=True)
        (self.config / "murmur.env").write_text("DEEPGRAM_API_KEY=synthetic\n")
        output = self.run_script("uninstall")
        self.assertTrue((self.config / "murmur.env").exists())
        self.assertIn(str(self.config), output)
        self.assertNotIn("synthetic", output)
        self.run_script("uninstall", "--purge")
        self.assertFalse(self.config.exists())
        self.assertTrue(self.config.parent.exists())

    def test_xdg_locations_are_used(self):
        elsewhere = {"XDG_CONFIG_HOME": str(self.home / "c"), "XDG_DATA_HOME": str(self.home / "d")}
        self.install("--autostart", **elsewhere)
        self.assertTrue((self.home / "c/autostart/murmur.desktop").is_file())
        self.assertTrue((self.home / "d/applications/murmur.desktop").is_file())
        (self.home / "c/murmur").mkdir()
        self.run_script("uninstall", "--purge", **elsewhere)
        self.assertEqual(self.files(), [])
        self.assertFalse((self.home / "c/murmur").exists())

    def test_a_system_prefix_installs_no_personal_files(self):
        prefix = self.home / "opt/murmur"
        self.install("--prefix", str(prefix))
        self.assertTrue((prefix / "share/applications/murmur.desktop").is_file())
        self.assertFalse(self.prefix.exists())
        self.run_script("uninstall", "--prefix", str(prefix))
        self.assertEqual(self.files(), [])

    def test_mistakes_change_nothing(self):
        for args in ([], ["remove"], ["install", "--binary"], ["install", "--unknown"],
                     ["install", "--prefix", "relative"],
                     ["install", "--binary", str(self.home / "missing")]):
            with self.subTest(args=args):
                self.run_script(*args, ok=False)
                self.assertEqual(self.files(), [])


if __name__ == "__main__":
    unittest.main()
