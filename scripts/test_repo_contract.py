from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]


class RepositoryContractTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        for name in (
            ".env.example", ".gitignore", "Cargo.toml", "Cargo.lock",
            "CONTRIBUTING.md", "LICENSE", "NOTICE", "docs/PROVENANCE.md",
            "scripts/check-repo.py",
        ):
            destination = self.root / name
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / name, destination)
        self.git("init", "--quiet", "--template=")
        self.git("add", "--all")

    def git(self, *args):
        return subprocess.run(
            ["git", *args], cwd=self.root, check=True, capture_output=True
        )

    def check(self):
        return subprocess.run(
            [sys.executable, "scripts/check-repo.py"],
            cwd=self.root, capture_output=True, text=True,
        )

    def assert_rejected(self, diagnostic):
        result = self.check()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(diagnostic, result.stderr)

    def test_accepts_the_workspace_and_public_environment_template(self):
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_rejects_a_force_added_environment_file(self):
        name = "nested/.env"
        (self.root / name).parent.mkdir()
        (self.root / name).write_text("FIXTURE=placeholder\n")
        self.git("add", "--force", "--", name)
        self.assert_rejected("Forbidden tracked path: nested/.env")

    def test_rejects_missing_provenance(self):
        self.git("rm", "--force", "--", "docs/PROVENANCE.md")
        self.assert_rejected("Required tracked file missing: docs/PROVENANCE.md")

    def test_rejects_stale_provenance(self):
        (self.root / "docs/PROVENANCE.md").write_text("# Shared sources\n")
        self.assert_rejected("docs/PROVENANCE.md must record")

    def test_rejects_untracked_provenance(self):
        self.git("rm", "--cached", "--force", "--", "docs/PROVENANCE.md")
        self.assert_rejected("Required tracked file missing: docs/PROVENANCE.md")

    def test_rejects_local_dependency_paths(self):
        with (self.root / "Cargo.toml").open("a") as manifest:
            manifest.write('\n[dependencies.local-core]\npath = "../FlyOnTheWall"\n')
        self.assert_rejected("Dependency path leaves the workspace")

    def test_ignores_local_payloads_and_rejects_them_if_force_added(self):
        for name in ("cert.pem", "recording.m4a", "Murmur-macOS-preview.zip",
                     "packaging/build/binary"):
            with self.subTest(name=name):
                path = self.root / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.touch()
                self.git("check-ignore", "--quiet", "--", name)
                self.git("add", "--force", "--", name)
                self.assert_rejected(f"Forbidden tracked path: {name}")
                self.git("rm", "--cached", "--force", "--", name)
