#!/usr/bin/env python3
"""Check continuity metadata and requirement boundaries without invoking signing tools."""

from dataclasses import asdict
from pathlib import Path
import plistlib
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import check_macos_continuity as checker


class ContinuityBoundaryTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="rdx-continuity-boundary-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.calls = []
        self.requirements = []
        self.requirement = (
            b'identifier "dev.panicisreal.rdx.viewer.development" and anchor apple generic '
            b'and certificate leaf[subject.OU] = "SYNTHETIC_TEAM"'
        )
        self.display_output = b"designated => " + self.requirement + b"\n"
        self.requirement_returncode = 0
        self.architectures = {}
        self.signature_failures = set()
        self.addCleanup(patch.stopall)
        patch.object(checker.sys, "platform", "darwin").start()
        patch.object(checker.subprocess, "run", side_effect=self.run_tool).start()

    def bundle(self, name, identifier="dev.panicisreal.rdx.viewer.development", executable="RDX Viewer Development"):
        bundle = self.root / f"{name}.app"
        contents = bundle / "Contents"
        contents.mkdir(parents=True, exist_ok=True)
        with (contents / "Info.plist").open("wb") as target:
            plistlib.dump({"CFBundleIdentifier": identifier, "CFBundleExecutable": executable}, target, fmt=plistlib.FMT_BINARY)
        return bundle

    def run_tool(self, arguments, **kwargs):
        self.calls.append(arguments)
        self.assertEqual(kwargs, {"capture_output": True, "timeout": 60, "check": False})
        if arguments[0] == "/usr/bin/lipo":
            self.assertEqual(arguments[1], "-archs")
            return subprocess.CompletedProcess(arguments, 0, self.architectures.get(arguments[-1], b"arm64"), b"")
        self.assertEqual(arguments[0], "/usr/bin/codesign")
        if arguments[1:3] == ["--display", "-r-"]:
            return subprocess.CompletedProcess(arguments, 0, self.display_output, b"Authority=not a trust input\n")
        self.assertEqual(arguments[1:3], ["--verify", "--strict"])
        if "-R" in arguments:
            self.assertEqual(arguments[3], "-R")
            self.requirements.append(Path(arguments[4]).read_bytes())
            return subprocess.CompletedProcess(arguments, self.requirement_returncode, b"", b"")
        self.assertEqual(len(arguments), 4)
        return subprocess.CompletedProcess(arguments, int(arguments[-1] in self.signature_failures), b"", b"")

    def test_viewer_channels_and_spaced_executables_preserve_full_requirement(self):
        for channel, executable in (("development", "RDX Viewer Development"), ("release", "RDX Viewer")):
            with self.subTest(channel=channel):
                previous = self.bundle(f"previous-{channel}", f"dev.panicisreal.rdx.viewer.{channel}", executable)
                candidate = self.bundle(f"candidate-{channel}", f"dev.panicisreal.rdx.viewer.{channel}", executable)
                report = checker.check_continuity(previous, candidate)
                self.assertTrue(report.compatible, report.errors)
                self.assertEqual(self.requirements[-1], self.requirement + b"\n")
                self.assertIn(["/usr/bin/lipo", "-archs", str(candidate / "Contents" / "MacOS" / executable)], self.calls)
                self.assertIn(["/usr/bin/codesign", "--display", "-r-", str(previous)], self.calls)
                self.assertEqual(self.calls[-1][-1], str(candidate))
        self.assertEqual(set(asdict(report)), {
            "schema_version", "scope", "previous_signature", "candidate_signature",
            "same_channel", "same_native_architecture", "requirement_satisfied", "errors",
        })
        self.assertEqual(report.schema_version, 1)
        self.assertEqual(report.scope, "code_identity_only")

    def test_existing_host_channels_remain_supported(self):
        for channel in ("adhoc", "development", "release"):
            with self.subTest(channel=channel):
                identifier = f"dev.panicisreal.rdx.host.{channel}"
                previous = self.bundle(f"host-previous-{channel}", identifier, "fixture")
                candidate = self.bundle(f"host-candidate-{channel}", identifier, "rdx-host")
                report = checker.check_continuity(previous, candidate)
                self.assertTrue(report.compatible, report.errors)

    def test_component_and_channel_mismatches_stop_before_requirement_evaluation(self):
        for previous_id, candidate_id, expected in (
            ("host.development", "viewer.development", ["component_mismatch"]),
            ("viewer.development", "host.development", ["component_mismatch"]),
            ("viewer.development", "viewer.release", ["channel_mismatch"]),
            ("host.release", "viewer.development", ["component_mismatch", "channel_mismatch"]),
        ):
            with self.subTest(previous=previous_id, candidate=candidate_id):
                self.calls.clear()
                previous = self.bundle("previous", "dev.panicisreal.rdx." + previous_id)
                candidate = self.bundle("candidate", "dev.panicisreal.rdx." + candidate_id)
                report = checker.check_continuity(previous, candidate)
                self.assertEqual(report.errors, expected)
                self.assertFalse(report.compatible)
                self.assertEqual(report.requirement_satisfied, "unknown")
                self.assertFalse(any("--display" in call or "-R" in call for call in self.calls))

    def test_unknown_viewer_identity_is_rejected(self):
        previous = self.bundle("previous")
        for identifier in ("dev.panicisreal.rdx.viewer.adhoc", "dev.panicisreal.rdx.viewer.Development", "dev.panicisreal.rdx.viewer.development.extra"):
            with self.subTest(identifier=identifier):
                candidate = self.bundle("candidate", identifier)
                report = checker.check_continuity(previous, candidate)
                self.assertIn("candidate_channel_unrecognized", report.errors)
                self.assertFalse(report.compatible)
                self.assertEqual(report.requirement_satisfied, "unknown")

    def test_executable_is_a_safe_single_basename(self):
        previous = self.bundle("previous")
        for executable in ("", ".", "..", "../RDX Viewer", "/tmp/RDX Viewer", "nested/RDX Viewer", "nested\\RDX Viewer", "RDX\nViewer", "RDX\tViewer", " RDX Viewer", "RDX Viewer ", "RDX:Viewer", "RDX\x00Viewer", 17):
            with self.subTest(executable=executable):
                self.calls.clear()
                candidate = self.bundle("candidate", executable=executable)
                report = checker.check_continuity(previous, candidate)
                self.assertIn("candidate_executable_invalid", report.errors)
                self.assertFalse(report.compatible)
                self.assertFalse(any(call[0] == "/usr/bin/lipo" and str(candidate) in call[-1] for call in self.calls))
                self.assertFalse(any("-R" in call for call in self.calls))

    def test_requirement_rejection_is_not_replaced_with_identifier_matching(self):
        previous = self.bundle("previous")
        candidate = self.bundle("candidate")
        self.requirement_returncode = 1
        report = checker.check_continuity(previous, candidate)
        self.assertEqual(report.previous_signature, "valid")
        self.assertEqual(report.candidate_signature, "valid")
        self.assertTrue(report.same_channel)
        self.assertFalse(report.requirement_satisfied)
        self.assertFalse(report.compatible)
        self.assertEqual(report.errors, ["candidate_requirement_rejected"])
        self.assertEqual(self.requirements, [self.requirement + b"\n"])

    def test_ambiguous_or_missing_designated_requirement_is_rejected(self):
        previous = self.bundle("previous")
        candidate = self.bundle("candidate")
        for output in (b"", b"designated => \n", self.display_output * 2):
            with self.subTest(output=output):
                self.display_output = output
                self.requirements.clear()
                report = checker.check_continuity(previous, candidate)
                self.assertEqual(report.errors, ["previous_requirement_unavailable"])
                self.assertFalse(report.compatible)
                self.assertEqual(self.requirements, [])

    def test_signature_and_native_architecture_gates_remain_required(self):
        previous = self.bundle("previous")
        candidate = self.bundle("candidate")
        self.signature_failures.add(str(candidate))
        report = checker.check_continuity(previous, candidate)
        self.assertIn("candidate_signature_invalid", report.errors)
        self.assertFalse(report.compatible)
        self.assertEqual(self.requirements, [])
        self.signature_failures.clear()
        executable = str(candidate / "Contents" / "MacOS" / "RDX Viewer Development")
        for architecture, expected in ((b"x86_64", "architecture_mismatch"), (b"arm64 x86_64", "candidate_architecture_unsupported"), (b"unknown", "candidate_architecture_unsupported")):
            with self.subTest(architecture=architecture):
                self.architectures[executable] = architecture
                report = checker.check_continuity(previous, candidate)
                self.assertIn(expected, report.errors)
                self.assertFalse(report.compatible)
                self.assertEqual(self.requirements, [])


if __name__ == "__main__":
    unittest.main()
