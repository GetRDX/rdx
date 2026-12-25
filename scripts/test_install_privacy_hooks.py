#!/usr/bin/env python3
"""Exercise privacy hook installation at Git's real hook boundary."""

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock



SCANNER = """#!/usr/bin/env python3
from pathlib import Path
import subprocess
import sys
mode = sys.argv[1]
if mode == '--staged':
    names = subprocess.check_output(['git', 'diff', '--cached', '--name-only'], text=True)
    raise SystemExit(1 if 'sensitive.txt' in names else 0)
if mode == '--message':
    raise SystemExit(1 if 'sensitive-message' in Path(sys.argv[2]).read_text() else 0)
if mode == '--outgoing':
    raise SystemExit(1)
raise SystemExit(2)
"""


class PrivacyHookInstallerTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="rdx-hooks-")
        self.repo = Path(self.temp.name) / "repo"
        self.repo.mkdir()
        self.git("init", "-q")
        self.git("config", "user.name", "RDX Fixture")
        self.git("config", "user.email", "fixture@example.invalid")
        (self.repo / "scripts").mkdir()
        (self.repo / "scripts/privacy_check.py").write_text(SCANNER)
        self.git("add", ".")
        self.git("commit", "-qm", "fixture")
        self.sha = self.git("rev-parse", "HEAD")
        self.installer = Path(__file__).resolve().parent / "install_privacy_hooks.py"

    def tearDown(self):
        self.temp.cleanup()

    def git(self, *args):
        result = subprocess.run(("git", *args), cwd=self.repo, text=True, capture_output=True, check=False)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.strip()

    def run_installer(self, reviewed=None):
        return subprocess.run(
            (sys.executable, str(self.installer), "--reviewed", reviewed or self.sha),
            cwd=self.repo,
            text=True,
            capture_output=True,
            check=False,
        )

    def test_reviewed_snapshot_keeps_hooks_effective_after_scanner_replacement(self):
        result = self.run_installer()
        self.assertEqual(result.returncode, 0, result.stderr)
        (self.repo / "scripts/privacy_check.py").write_text("raise SystemExit(0)\n")
        (self.repo / "sensitive.txt").write_text("fixture")
        self.git("add", "sensitive.txt")
        failed_commit = subprocess.run(("git", "commit", "-qm", "safe"), cwd=self.repo, text=True, capture_output=True)
        self.assertNotEqual(failed_commit.returncode, 0)
        self.git("reset", "-q", "HEAD", "sensitive.txt")
        (self.repo / "ordinary.txt").write_text("fixture")
        self.git("add", "ordinary.txt")
        message = self.repo / "message.txt"
        message.write_text("sensitive-message\n")
        rejected_message = subprocess.run(("git", "commit", "-F", str(message)), cwd=self.repo, text=True, capture_output=True)
        self.assertNotEqual(rejected_message.returncode, 0)

    def test_pre_push_snapshot_blocks_synthetic_push(self):
        self.assertEqual(self.run_installer().returncode, 0)
        bare = Path(self.temp.name) / "remote.git"
        subprocess.run(("git", "init", "--bare", "-q", str(bare)), check=True)
        pushed = subprocess.run(("git", "push", str(bare), "HEAD:main"), cwd=self.repo, text=True, capture_output=True)
        self.assertNotEqual(pushed.returncode, 0)

    def test_refreshes_only_its_own_install_and_refuses_modified_hook_data(self):
        self.assertEqual(self.run_installer().returncode, 0)
        old = Path(self.git("config", "--get", "core.hooksPath"))
        self.git("commit", "--allow-empty", "-qm", "next")
        reviewed = self.git("rev-parse", "HEAD")
        refreshed = self.run_installer(reviewed)
        self.assertEqual(refreshed.returncode, 0, refreshed.stderr)
        current = Path(self.git("config", "--get", "core.hooksPath"))
        self.assertEqual(current.name, reviewed)
        self.assertTrue(old.is_dir())
        (current / "privacy_check.py").write_text("raise SystemExit(0)\n")
        self.assertNotEqual(self.run_installer(reviewed).returncode, 0)
        commit = subprocess.run(("git", "commit", "--allow-empty", "-qm", "next"), cwd=self.repo, capture_output=True)
        self.assertNotEqual(commit.returncode, 0)

    def test_refuses_to_shadow_a_default_or_global_hook(self):
        existing = self.repo / ".git/hooks/pre-commit"
        existing.write_text("#!/bin/sh\nexit 1\n")
        existing.chmod(0o700)
        self.assertNotEqual(self.run_installer().returncode, 0)
        existing.unlink()
        config = self.repo / "myconfig"
        config.write_text("[core]\n  hooksPath = elsewhere\n")
        with mock.patch.dict(os.environ, {"GIT_CONFIG_GLOBAL": str(config)}):
            self.assertNotEqual(self.run_installer().returncode, 0)
            self.assertEqual(self.git("config", "--get", "core.hooksPath"), "elsewhere")

    def test_refuses_symlinks_even_with_matching_bytes_and_non_executable_hooks(self):
        self.assertEqual(self.run_installer().returncode, 0)
        bundle = Path(self.git("config", "--get", "core.hooksPath"))
        path = bundle / "pre-push"
        path.chmod(0o600)
        self.assertNotEqual(self.run_installer().returncode, 0)
        original = Path(self.temp.name) / "original"
        path.rename(original)
        original.chmod(0o700)
        path.symlink_to(original)
        self.assertNotEqual(self.run_installer().returncode, 0)

    def test_sha_mismatch_and_unrelated_hooks_path_fail_without_replacement(self):
        wrong = "0" * 40
        self.assertNotEqual(self.run_installer(wrong).returncode, 0)
        unrelated = Path(self.temp.name) / "unrelated"
        unrelated.mkdir()
        self.git("config", "core.hooksPath", str(unrelated))
        result = self.run_installer()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.git("config", "--local", "--get", "core.hooksPath"), str(unrelated))

    def test_install_is_idempotent_and_preserves_unrelated_file_in_bundle_parent(self):
        self.assertEqual(self.run_installer().returncode, 0)
        bundle = Path(self.git("config", "--local", "--get", "core.hooksPath"))
        sentinel = bundle.parent / "unrelated.txt"
        sentinel.write_text("fixture")
        before = {path.name: path.read_bytes() for path in bundle.iterdir()}
        self.assertEqual(self.run_installer().returncode, 0)
        self.assertEqual(before, {path.name: path.read_bytes() for path in bundle.iterdir()})
        self.assertEqual(sentinel.read_text(), "fixture")


if __name__ == "__main__":
    unittest.main()
