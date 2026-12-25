#!/usr/bin/env python3
"""Exercise continuity with real signatures on disposable macOS bundles."""

import json
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
import tempfile
import unittest

from check_macos_continuity import check_continuity


@unittest.skipUnless(sys.platform == "darwin", "requires macOS codesign and clang")
class MacOSContinuityTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="rdx-continuity-test-")
        self.root = Path(temporary.name)
        self.addCleanup(lambda: self.assertFalse(self.root.exists()))
        self.addCleanup(temporary.cleanup)
        self.previous = self.build_app("previous")

    def build_app(self, name, channel="adhoc", exit_code=0):
        bundle = self.root / f"{name}.app"
        executable = bundle / "Contents" / "MacOS" / "fixture"
        executable.parent.mkdir(parents=True, exist_ok=True)
        with (bundle / "Contents" / "Info.plist").open("wb") as target:
            plistlib.dump({
                "CFBundleIdentifier": f"dev.panicisreal.rdx.host.{channel}",
                "CFBundleExecutable": "fixture",
                "CFBundlePackageType": "APPL",
                "CFBundleVersion": "1",
            }, target)
        source = self.root / f"{name}.c"
        source.write_text(f"int main(void) {{ return {exit_code}; }}\n")
        subprocess.run(
            ["/usr/bin/xcrun", "clang", str(source), "-o", str(executable)],
            check=True, capture_output=True, timeout=60,
        )
        subprocess.run(
            ["/usr/bin/codesign", "--force", "--sign", "-", str(bundle)],
            check=True, capture_output=True, timeout=60,
        )
        return bundle

    def test_identical_copy_passes_and_cli_reports_scope(self):
        candidate = self.root / "copied.app"
        shutil.copytree(self.previous, candidate)
        result = subprocess.run(
            [sys.executable, str(Path(__file__).with_name("check_macos_continuity.py")),
             str(self.previous), str(candidate), "--json"],
            capture_output=True, text=True, timeout=60, check=False,
        )
        self.assertEqual(result.returncode, 0, result.stdout)
        report = json.loads(result.stdout)
        self.assertEqual(report["schema_version"], 1)
        self.assertEqual(report["scope"], "code_identity_only")
        self.assertTrue(report["compatible"])
        self.assertTrue(report["same_native_architecture"])
        self.assertIs(report["requirement_satisfied"], True)
        self.assertEqual(report["errors"], [])

    def test_changed_resigned_same_channel_rejects_prior_requirement(self):
        candidate = self.build_app("changed", exit_code=1)
        report = check_continuity(self.previous, candidate)
        self.assertEqual(report.previous_signature, "valid")
        self.assertEqual(report.candidate_signature, "valid")
        self.assertTrue(report.same_channel)
        self.assertIs(report.requirement_satisfied, False)
        self.assertFalse(report.compatible)
        self.assertEqual(report.errors, ["candidate_requirement_rejected"])

    def test_invalid_signature_is_rejected(self):
        candidate = self.root / "tampered.app"
        shutil.copytree(self.previous, candidate)
        with (candidate / "Contents" / "MacOS" / "fixture").open("ab") as target:
            target.write(b"tampered")
        report = check_continuity(self.previous, candidate)
        self.assertEqual(report.candidate_signature, "invalid")
        self.assertIn("candidate_signature_invalid", report.errors)
        self.assertEqual(report.requirement_satisfied, "unknown")
        self.assertFalse(report.compatible)

    def test_different_recognized_channel_is_rejected(self):
        candidate = self.build_app("development", channel="development")
        report = check_continuity(self.previous, candidate)
        self.assertEqual(report.candidate_signature, "valid")
        self.assertFalse(report.same_channel)
        self.assertEqual(report.errors, ["channel_mismatch"])
        self.assertEqual(report.requirement_satisfied, "unknown")
        self.assertFalse(report.compatible)

    def test_missing_executable_metadata_is_rejected(self):
        candidate = self.root / "missing-executable.app"
        shutil.copytree(self.previous, candidate)
        metadata_path = candidate / "Contents" / "Info.plist"
        with metadata_path.open("rb") as source:
            metadata = plistlib.load(source)
        del metadata["CFBundleExecutable"]
        with metadata_path.open("wb") as target:
            plistlib.dump(metadata, target)
        report = check_continuity(self.previous, candidate)
        self.assertIn("candidate_executable_invalid", report.errors)
        self.assertFalse(report.same_native_architecture)
        self.assertFalse(report.compatible)


if __name__ == "__main__":
    unittest.main()
