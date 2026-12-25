from contextlib import redirect_stdout
import hashlib
import io
import json
from pathlib import Path
import plistlib
import struct
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from verify_macos_signing import REMOTE_SCRIPT, stage_continuity_requirement
from package_macos_host import CHANNELS, stage_media_library

from macos_signing_session import execute, job_fields
import inspect


class SessionBoundTests(unittest.TestCase):
    def test_default_bound_is_unchanged_and_overridable(self):
        parameters = inspect.signature(execute).parameters
        self.assertEqual((parameters["deadline_seconds"].default, parameters["poll_seconds"].default), (540, 0.5))


class JobFieldsTests(unittest.TestCase):
    def test_nested_active_state_cannot_hide_completion(self):
        output = '\tstate = not running\n\truns = 1\n\tlast exit code = 0\n\tresource = {\n\t\tstate = active\n\t}\n'
        self.assertEqual(job_fields(output), {'state': 'not running', 'runs': '1', 'last exit code': '0'})

    def test_nested_program_cannot_establish_ownership(self):
        output = '\tpath = /private/tmp/example/job.plist\n\tprogram = /usr/bin/python3\n\tchild = {\n\t\tprogram = /unowned\n\t}\n'
        self.assertEqual(job_fields(output)['program'], '/usr/bin/python3')


class IdentitySelectionTests(unittest.TestCase):
    identities = ("A" * 40, "B" * 40)

    def run_signer(self, rejected, nested=False, media=False, continuity_rejected=None, corrupt_requirement=False):
        commands = []
        identities = self.identities

        def run(argv, **kwargs):
            commands.append(argv)
            if argv[0] == "/usr/bin/security":
                output = "\n".join(
                    f'{index}) {identity} "Apple Development: Synthetic {index}"'
                    for index, identity in enumerate(identities)
                ).encode()
                return subprocess.CompletedProcess(argv, 0, output, b"")
            invalid = "--verify" in argv and Path(argv[-1]).name in rejected
            if "-R" in argv:
                invalid = invalid or Path(argv[-1]).name in continuity_rejected
            return subprocess.CompletedProcess(argv, int(invalid), b"", b"")

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            requirement_hash = None
            if continuity_rejected is not None:
                requirement = b'identifier "dev.panicisreal.rdx.host.development" and certificate leaf[subject.CN] = "Synthetic Required Identity"\n'
                (root / "continuity-requirement.txt").write_bytes(requirement)
                requirement_hash = "0" * 64 if corrupt_requirement else hashlib.sha256(requirement).hexdigest()
            (root / "signing-policy.json").write_text(json.dumps({"continuity_requirement_sha256": requirement_hash}))
            for label in ("previous", "candidate"):
                bundle = root / (label + ".app")
                bundle.mkdir()
                if media:
                    library = bundle / "Contents/Frameworks/librdx_media.dylib"
                    library.parent.mkdir(parents=True)
                    library.write_bytes(b"synthetic")
                if nested:
                    (bundle / "Contents/Helpers/RDX Input Target.app").mkdir(parents=True)
            output = io.StringIO()
            with patch("sys.argv", ["sign.py", str(root), "development"]), \
                    patch("subprocess.run", side_effect=run), redirect_stdout(output):
                with self.assertRaises(SystemExit) as exited:
                    exec(compile(REMOTE_SCRIPT, "sign.py", "exec"), {})
            return exited.exception.code, json.loads(output.getvalue()), commands

    def test_invalid_first_identity_uses_verified_second_for_both_builds(self):
        code, report, commands = self.run_signer({"identity-probe-0.app"})
        self.assertEqual(code, 0)
        self.assertEqual([attempt["valid"] for attempt in report["identity_attempts"]], [False, True])
        self.assertTrue(report["previous_signature_valid"])
        self.assertTrue(report["candidate_signature_valid"])
        signatures = [argv[argv.index("--sign") + 1] for argv in commands if "--sign" in argv]
        self.assertEqual(signatures, [self.identities[0], self.identities[1], self.identities[1], self.identities[1]])

    def test_no_verified_identity_never_signs_the_build_pair(self):
        code, report, commands = self.run_signer({"identity-probe-0.app", "identity-probe-1.app"})
        self.assertEqual(code, 1)
        self.assertEqual(report["error"], "no_verified_channel_identity")
        self.assertFalse(report["previous_signature_valid"])
        self.assertFalse(report["candidate_signature_valid"])
        signatures = [Path(argv[-1]).name for argv in commands if "--sign" in argv]
        self.assertEqual(signatures, ["identity-probe-0.app", "identity-probe-1.app"])

    def test_strict_valid_but_incompatible_identity_is_skipped(self):
        code, report, commands = self.run_signer(set(), continuity_rejected={"identity-probe-0.app"})
        self.assertEqual(code, 0)
        self.assertTrue(report["continuity_required"])
        self.assertEqual(report["identity_attempts"], [
            {"index": 0, "valid": False, "error": "continuity_requirement_rejected"},
            {"index": 1, "valid": True},
        ])
        signatures = [argv[argv.index("--sign") + 1] for argv in commands if "--sign" in argv]
        self.assertEqual(signatures, [self.identities[0], self.identities[1], self.identities[1], self.identities[1]])
        checks = [Path(argv[-1]).name for argv in commands if "-R" in argv]
        self.assertEqual(checks, ["identity-probe-0.app", "identity-probe-1.app", "previous.app", "candidate.app"])
        self.assertNotIn("Synthetic Required Identity", json.dumps(report))

    def test_no_compatible_identity_never_signs_build_pair(self):
        code, report, commands = self.run_signer(set(), continuity_rejected={"identity-probe-0.app", "identity-probe-1.app"})
        self.assertEqual(code, 1)
        self.assertEqual(report["error"], "no_verified_channel_identity")
        self.assertFalse(report["candidate_signature_valid"])
        self.assertEqual([Path(argv[-1]).name for argv in commands if "--sign" in argv], ["identity-probe-0.app", "identity-probe-1.app"])

    def test_changed_requirement_fails_before_certificate_selection(self):
        code, report, commands = self.run_signer(set(), continuity_rejected=set(), corrupt_requirement=True)
        self.assertEqual(code, 1)
        self.assertEqual(report["error"], "continuity_requirement_invalid")
        self.assertEqual(commands, [])

    def test_final_candidate_must_satisfy_installed_requirement(self):
        code, report, _ = self.run_signer(set(), continuity_rejected={"candidate.app"})
        self.assertEqual(code, 1)
        self.assertFalse(report["candidate_signature_valid"])

    def test_nested_target_is_signed_and_verified_before_each_outer_bundle(self):
        code, report, commands = self.run_signer(set(), nested=True)
        self.assertEqual(code, 0)
        self.assertTrue(report["previous_signature_valid"])
        self.assertTrue(report["candidate_signature_valid"])
        outer_signatures = [
            (index, argv) for index, argv in enumerate(commands)
            if "--sign" in argv and Path(argv[-1]).name != "RDX Input Target.app"
        ]
        self.assertEqual(len(outer_signatures), 3)
        for index, argv in outer_signatures:
            target = str(Path(argv[-1]) / "Contents/Helpers/RDX Input Target.app")
            inner_sign, inner_verify = commands[index - 2:index]
            self.assertEqual(inner_sign[:-1], argv[:-1])
            self.assertEqual(inner_sign[-1], target)
            self.assertEqual(inner_verify, ["/usr/bin/codesign", "--verify", "--strict", target])

    def test_invalid_nested_target_prevents_signing_outer_bundles(self):
        code, report, commands = self.run_signer({"RDX Input Target.app"}, nested=True)
        self.assertEqual(code, 1)
        self.assertEqual(report["error"], "no_verified_channel_identity")
        self.assertFalse(report["previous_signature_valid"])
        self.assertFalse(report["candidate_signature_valid"])
        signatures = [Path(argv[-1]).name for argv in commands if "--sign" in argv]
        self.assertEqual(signatures, ["RDX Input Target.app", "RDX Input Target.app"])

    def test_media_is_verified_before_helper_and_outer_bundle(self):
        code, report, commands = self.run_signer(set(), nested=True, media=True)
        self.assertEqual(code, 0)
        outer = [(index, argv) for index, argv in enumerate(commands)
                 if "--sign" in argv and Path(argv[-1]).name not in ("RDX Input Target.app", "librdx_media.dylib")]
        self.assertEqual(len(outer), 3)
        for index, argv in outer:
            library = str(Path(argv[-1]) / "Contents/Frameworks/librdx_media.dylib")
            self.assertEqual(commands[index - 4], [*argv[:-1], library])
            self.assertEqual(commands[index - 3], ["/usr/bin/codesign", "--verify", "--strict", library])

    def test_invalid_media_never_signs_helper_or_outer_bundle(self):
        code, report, commands = self.run_signer({"librdx_media.dylib"}, nested=True, media=True)
        self.assertEqual(code, 1)
        self.assertFalse(report["previous_signature_valid"])
        self.assertFalse(report["candidate_signature_valid"])
        self.assertEqual([Path(argv[-1]).name for argv in commands if "--sign" in argv],
                         ["librdx_media.dylib", "librdx_media.dylib"])


class InstalledRequirementTests(unittest.TestCase):
    def stage(self, *, identifier=CHANNELS["development"][1], architecture=b"arm64", output=None, invalid_signature=False):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            bundle = root / "Installed.app"
            (bundle / "Contents").mkdir(parents=True)
            (bundle / "Contents/Info.plist").write_bytes(plistlib.dumps({
                "CFBundleIdentifier": identifier, "CFBundleExecutable": "rdx-host",
            }))
            requirement = b'identifier "dev.panicisreal.rdx.host.development" and anchor apple generic and certificate leaf[subject.CN] = "Synthetic Identity"'
            commands = []

            def require(label, argv):
                commands.append(argv)
                if label == "installed-signature" and invalid_signature:
                    raise RuntimeError("installed-signature_failed")
                if argv[0] == "/usr/bin/lipo":
                    return architecture
                if "--display" in argv:
                    return output if output is not None else b"designated => " + requirement + b"\n"
                return b""

            destination = root / "continuity-requirement.txt"
            result = stage_continuity_requirement(bundle, "development", "arm64", destination, require)
            self.assertEqual(destination.read_bytes(), requirement + b"\n")
            self.assertEqual(result, hashlib.sha256(requirement + b"\n").hexdigest())
            self.assertEqual(destination.stat().st_mode & 0o777, 0o600)
            self.assertEqual(commands[-1], ["/usr/bin/codesign", "--verify", "--strict", "-R", str(destination), str(bundle.resolve())])

    def test_preserves_full_requirement_in_private_file(self):
        self.stage()

    def test_invalid_installed_bundle_fails_closed(self):
        for options, error in (
            ({"invalid_signature": True}, "installed-signature_failed"),
            ({"identifier": CHANNELS["release"][1]}, "installed_channel_mismatch"),
            ({"architecture": b"x86_64"}, "installed_architecture_mismatch"),
            ({"architecture": b"arm64 x86_64"}, "installed_architecture_mismatch"),
            ({"output": b""}, "installed_requirement_unavailable"),
            ({"output": b"designated => one\ndesignated => two\n"}, "installed_requirement_unavailable"),
        ):
            with self.subTest(options=options), self.assertRaisesRegex(RuntimeError, error):
                self.stage(**options)


class MediaLibraryTests(unittest.TestCase):
    def stage(self, *, kind=6, cpu=0x100000c, dependency="/usr/lib/libSystem.B.dylib", identity="@rpath/librdx_media.dylib"):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            library = root / "librdx_media.dylib"
            library.write_bytes(struct.pack("<IIIIIIII", 0xfeedfacf, cpu, 0, kind, 0, 0, 0, 0))
            host = root / "host"
            host.write_bytes(struct.pack("<IIIIIIII", 0xfeedfacf, 0x100000c, 0, 2, 0, 0, 0, 0))
            def run(argv):
                lines = [str(library) + ":", identity]
                if "-L" in argv:
                    lines.append(dependency + " (compatibility version 1.0.0, current version 1.0.0)")
                return subprocess.CompletedProcess(argv, 0, ("\n".join(lines) + "\n").encode(), b"")
            with patch("package_macos_host.run", side_effect=run):
                result = stage_media_library(root / "host.app", library, host)
            self.assertEqual(result.read_bytes(), library.read_bytes())
            self.assertEqual(result.relative_to(root).as_posix(), "host.app/Contents/Frameworks/librdx_media.dylib")

    def test_native_library_stages_exact_bytes(self):
        self.stage()

    def test_invalid_library_contract_is_rejected(self):
        for change in ({"kind": 2}, {"cpu": 0x1000007}, {"identity": "/tmp/library.dylib"},
                       {"dependency": "@rpath/other.dylib"}, {"dependency": "/usr/lib/../../tmp/other.dylib"}):
            with self.subTest(change=change), self.assertRaises(ValueError):
                self.stage(**change)


if __name__ == '__main__':
    unittest.main()
