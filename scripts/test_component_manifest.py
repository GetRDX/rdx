from argparse import Namespace
from contextlib import redirect_stdout
import io
import json
import os
from pathlib import Path
import plistlib
import struct
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import package_macos_host as packaging
import verify_macos_signing as signing


def macho(cpu=0x100000c, kind=2):
    return struct.pack("<IIIIIIII", 0xfeedfacf, cpu, 0, kind, 0, 0, 0, 0)


def external_result(argv, **kwargs):
    if argv[0] == "/usr/bin/otool":
        output = b"library:\n@rpath/librdx_media.dylib\n"
    elif argv[0] == "/usr/bin/lipo":
        output = b"arm64\n"
    elif argv[0] == "codesign":
        output = b"designated => synthetic\n"
    elif argv[0] == "cargo":
        output = b""
    elif Path(argv[0]).name == "build.sh":
        channel = argv[argv.index("--channel") + 1]
        out_dir = Path(argv[argv.index("--out") + 1])
        driver = out_dir / packaging.VIRTMIC_DRIVERS[channel][0]
        (driver / "Contents/MacOS").mkdir(parents=True, exist_ok=True)
        output = b""
    elif argv[0] == "git":
        return subprocess.CompletedProcess(argv, 1, b"", b"")
    else:
        raise AssertionError(f"Unexpected external command {argv[0]}")
    return subprocess.CompletedProcess(argv, 0, output, b"")


class ComponentManifestTests(unittest.TestCase):
    def test_exact_permission_guide_capability(self):
        with tempfile.TemporaryDirectory() as directory:
            bundle = Path(directory) / "Host.app"
            path = packaging.stage_permission_guide_capability(bundle)
            self.assertEqual(path.relative_to(bundle).as_posix(), "Contents/Resources/rdx-permission-guide.json")
            self.assertEqual(json.loads(path.read_text()), {
                "schema_version": 1, "guide_api": 1,
                "restart_once": True, "control_protocol": 4,
            })

    def test_exact_startup_schema_and_agent_for_all_channels(self):
        with tempfile.TemporaryDirectory() as directory:
            for channel, (_, identifier, _) in packaging.CHANNELS.items():
                with self.subTest(channel=channel):
                    bundle = Path(directory) / channel / "Host.app"
                    capability_path, agent_path = packaging.stage_startup_capability(bundle, identifier)
                    self.assertEqual(json.loads(capability_path.read_text()), {
                        "schema_version": 1, "startup_api": 1,
                        "agent_plist": f"{identifier}.startup.plist",
                        "lifetime_transfer": True, "minimum_os": "13.0",
                    })
                    self.assertEqual(plistlib.loads(agent_path.read_bytes()), {
                        "Label": f"{identifier}.startup",
                        "BundleProgram": "Contents/MacOS/rdx-host",
                        "ProgramArguments": ["rdx-host", "startup-service"],
                        "LimitLoadToSessionType": "Aqua", "RunAtLoad": True,
                        "KeepAlive": False, "ExitTimeOut": 60,
                    })

    def test_startup_rejects_unknown_bundle_identifier_before_staging(self):
        with tempfile.TemporaryDirectory() as directory:
            bundle = Path(directory) / "Host.app"
            with self.assertRaisesRegex(ValueError, "Unsupported startup bundle identifier"):
                packaging.stage_startup_capability(bundle, "dev.example.invalid")
            self.assertFalse(bundle.exists())

    def test_exact_schema_for_all_channels_and_architectures(self):
        with tempfile.TemporaryDirectory() as directory:
            for channel in packaging.CHANNELS:
                for architecture in ("aarch64", "x86_64"):
                    with self.subTest(channel=channel, architecture=architecture):
                        bundle = Path(directory) / channel / architecture / "Host.app"
                        path = packaging.stage_component_manifest(bundle, "0.1.0", channel, architecture)
                        self.assertEqual(path.relative_to(bundle).as_posix(), "Contents/Resources/rdx-component.json")
                        self.assertEqual(json.loads(path.read_text()), {
                            "component": "host", "version": "0.1.0", "channel": channel,
                            "architecture": architecture, "control_protocol": 4,
                            "session_protocol": 4, "media_abi": 6,
                        })

    def test_bundle_versions_are_numeric_and_monotonic(self):
        ordered = ["0.1.0", "0.2.0-rc.1", "0.2.0-rc.2", "0.2.0-rc.10", "0.2.0", "0.2.1-rc.1", "0.10.0"]
        keys = []
        for version in ordered:
            short, build = packaging.bundle_versions(version)
            self.assertRegex(short, r"\A[0-9]+\.[0-9]+\.[0-9]+\Z")
            self.assertRegex(build, r"\A[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+\Z")
            keys.append(tuple(int(part) for part in build.split(".")))
        self.assertEqual(keys, sorted(keys))
        self.assertEqual(len(set(keys)), len(keys))
        self.assertEqual(packaging.bundle_versions("0.2.0-rc.1"), ("0.2.0", "0.2.0.1"))
        self.assertEqual(packaging.bundle_versions("0.2.0"), ("0.2.0", "0.2.0.10000"))
        self.assertEqual(packaging.bundle_versions("0.2.0+build.5"), ("0.2.0", "0.2.0.10000"))
        for invalid in ("", "0.2.0-beta.1", "0.2.0-rc.0", "0.2.0-rc.01", "0.2.0-rc.10000", "0.2.0-rc", "1.2", 2):
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                packaging.bundle_versions(invalid)

    def test_invalid_metadata_creates_no_advertisement(self):
        with tempfile.TemporaryDirectory() as directory:
            bundle = Path(directory) / "Host.app"
            for version, channel, architecture in (
                ("", "release", "aarch64"), ("01.2.3", "release", "aarch64"),
                ("0.1.0\n", "release", "aarch64"), (1, "release", "aarch64"),
                ("0.1.0-01", "release", "aarch64"), ("0.1.0+", "release", "aarch64"),
                ("0.1.0", "unknown", "aarch64"), ("0.1.0", "release", "arm64"),
                ("0.1.0", "release", "universal"),
            ):
                with self.subTest(version=version, channel=channel, architecture=architecture):
                    with self.assertRaises(ValueError):
                        packaging.stage_component_manifest(bundle, version, channel, architecture)
                    self.assertFalse(bundle.exists())

    def test_workspace_prerelease_and_build_metadata_are_preserved(self):
        with tempfile.TemporaryDirectory() as directory:
            path = packaging.stage_component_manifest(Path(directory), "0.2.0-alpha.1+build.02", "development", "aarch64")
            self.assertEqual(json.loads(path.read_text())["version"], "0.2.0-alpha.1+build.02")

    def test_architecture_comes_from_validated_executable(self):
        self.assertEqual(packaging.host_architecture(macho()), "aarch64")
        self.assertEqual(packaging.host_architecture(macho(cpu=0x1000007)), "x86_64")
        for binary in (b"", macho()[:20], macho(kind=6), macho(cpu=7), b"\xca\xfe\xba\xbe" + bytes(40)):
            with self.subTest(binary=binary), self.assertRaises(ValueError):
                packaging.host_architecture(binary)

    def test_both_routes_require_media_before_work(self):
        with patch.object(packaging, "run") as run, patch.object(signing.tempfile, "mkdtemp") as scratch:
            with self.assertRaisesRegex(ValueError, "requires --media-library"):
                packaging.package("adhoc", False, public_session=True)
            with self.assertRaisesRegex(ValueError, "requires --media-library"):
                signing.verify(Namespace(public_session=True, media_library=None))
            run.assert_not_called()
            scratch.assert_not_called()

    def test_signing_startup_attestation_requires_public_session_before_work(self):
        args = Namespace(startup=True, public_session=False, media_library=None)
        with patch.object(signing.tempfile, "mkdtemp") as scratch:
            with self.assertRaisesRegex(ValueError, "--startup requires --public-session"):
                signing.verify(args)
            scratch.assert_not_called()


class PackagingRouteTests(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.root = Path(self.scratch.name)
        (self.root / "Cargo.toml").write_text('[workspace.package]\nversion = "0.1.0"\n')
        binaries = self.root / "target/release"
        binaries.mkdir(parents=True)
        (binaries / "rdx-host").write_bytes(macho() + b"Usage: rdx-host previous")
        (binaries / "rdx-input-target").write_bytes(macho())
        self.library = self.root / "librdx_media.dylib"
        self.library.write_bytes(macho(kind=6))

    def test_build_opt_in_and_legacy_bundles(self):
        for public_session, with_media in ((False, False), (False, True), (True, True)):
            with self.subTest(public_session=public_session, with_media=with_media):
                signed = []

                def run(argv, **kwargs):
                    if argv[0] == "codesign" and "--sign" in argv and Path(argv[-1]).name == "RDX Host Ad Hoc.app":
                        manifest = Path(argv[-1]) / "Contents/Resources/rdx-component.json"
                        self.assertEqual(manifest.exists(), public_session)
                        guide = Path(argv[-1]) / "Contents/Resources/rdx-permission-guide.json"
                        self.assertEqual(guide.exists(), public_session)
                        startup = Path(argv[-1]) / "Contents/Resources/rdx-startup.json"
                        agents = (list((Path(argv[-1]) / "Contents/Library/LaunchAgents").glob("*.plist"))
                                  if public_session else [])
                        self.assertEqual(startup.exists(), public_session)
                        self.assertEqual(len(agents), 1 if public_session else 0)
                        signed.append(Path(argv[-1]))
                    return external_result(argv, **kwargs)

                with patch.object(packaging, "ROOT", self.root), \
                        patch.object(packaging, "run", side_effect=run) as commands, \
                        patch.dict(os.environ, {}, clear=True), redirect_stdout(io.StringIO()):
                    packaging.package("adhoc", False, self.library if with_media else None, public_session)
                self.assertEqual(len(signed), 1)
                cargo = commands.call_args_list[0]
                features = cargo.args[0]
                environment = cargo.kwargs["env"]
                if public_session:
                    self.assertIn("rdx-host/public-session", features)
                    self.assertEqual(environment["RDX_BUILD_CHANNEL"], "adhoc")
                else:
                    self.assertNotIn("rdx-host/public-session", features)
                    self.assertNotIn("RDX_BUILD_CHANNEL", environment)
                    self.assertEqual("rdx-host/development-session" in features, with_media)

    def test_release_bundle_omits_the_input_target_fixture_but_other_channels_keep_it(self):
        helper = "Contents/Helpers/RDX Input Target.app"
        source = self.root / "target/release/rdx-input-target"
        host = self.root / "target/release/rdx-host"
        for channel in packaging.CHANNELS:
            for given in (source, None):
                with self.subTest(channel=channel, given=given is not None):
                    build = Path(tempfile.mkdtemp(dir=self.root))
                    bundle = packaging.stage_host_bundle(build, channel, "0.1.0", host, given)
                    expected = channel != "release" and given is not None
                    self.assertEqual((bundle / helper).exists(), expected)
                    info = plistlib.loads((bundle / "Contents/Info.plist").read_bytes())
                    self.assertEqual(info.get("LSUIElement", False), channel == "release")

    def test_host_and_input_target_bundles_carry_the_icon_their_plist_names(self):
        # System Settings lists the host (and the helper that injects input) by this icon.
        icon = (Path(packaging.__file__).resolve().parents[1] / "assets/icon/rdx.icns").read_bytes()
        host = self.root / "target/release/rdx-host"
        target = self.root / "target/release/rdx-input-target"
        for channel in packaging.CHANNELS:
            with self.subTest(channel=channel):
                bundle = packaging.stage_host_bundle(Path(tempfile.mkdtemp(dir=self.root)), channel, "0.1.0", host, target)
                apps = [bundle] + ([bundle / "Contents/Helpers/RDX Input Target.app"] if channel != "release" else [])
                for app in apps:
                    name = plistlib.loads((app / "Contents/Info.plist").read_bytes())["CFBundleIconFile"]
                    self.assertEqual((app / "Contents/Resources" / name).read_bytes(), icon)

    def test_every_channel_declares_what_local_network_permission_needs(self):
        host = self.root / "target/release/rdx-host"
        for channel in packaging.CHANNELS:
            with self.subTest(channel=channel):
                bundle = packaging.stage_host_bundle(Path(tempfile.mkdtemp(dir=self.root)), channel, "0.1.0", host)
                self.assertEqual(packaging.local_network_failures(bundle), [])

    def test_only_hosts_that_may_tap_the_systems_sound_say_why_they_record_it(self):
        # macOS refuses, or ends, a process that uses a Core Audio process tap without this text; only
        # development hosts tap (issue 171), so a release host's Info.plist stays as it was.
        host = self.root / "target/release/rdx-host"
        for channel in packaging.CHANNELS:
            with self.subTest(channel=channel):
                bundle = packaging.stage_host_bundle(Path(tempfile.mkdtemp(dir=self.root)), channel, "0.1.0", host)
                info = plistlib.loads((bundle / "Contents/Info.plist").read_bytes())
                usage = info.get("NSAudioCaptureUsageDescription")
                if channel == "release":
                    self.assertIsNone(usage)
                else:
                    self.assertIsInstance(usage, str)
                    self.assertTrue(usage.strip())
                # RDX Host.app never requests Microphone TCC on any channel.
                self.assertIsNone(info.get("NSMicrophoneUsageDescription"))

    def test_local_network_check_names_each_missing_declaration(self):
        usage, services = "NSLocalNetworkUsageDescription", "NSBonjourServices"
        declared = {usage: "Synthetic reason.", services: ["_rdx._tcp", "_rdx-lncheck._tcp"]}
        both = ["bonjour_service_missing", "local_network_check_service_missing"]
        cases = (
            (declared, []),
            ({**declared, services: ["_other._tcp", "_rdx-lncheck._tcp", "_rdx._tcp"]}, []),
            ({usage: declared[usage]}, both),
            ({**declared, services: ["_other._tcp"]}, both),
            ({**declared, services: "_rdx._tcp _rdx-lncheck._tcp"}, both),
            # A bundle from before the Local Network check declares only the service hosts announce.
            ({**declared, services: ["_rdx._tcp"]}, ["local_network_check_service_missing"]),
            ({**declared, services: ["_rdx-lncheck._tcp"]}, ["bonjour_service_missing"]),
            ({services: declared[services]}, ["local_network_usage_description_missing"]),
            ({**declared, usage: " "}, ["local_network_usage_description_missing"]),
            ({}, ["local_network_usage_description_missing", *both]),
            (["synthetic"], ["info_plist_unreadable"]),
        )
        for index, (metadata, expected) in enumerate(cases):
            with self.subTest(metadata=metadata):
                bundle = self.root / f"declared-{index}.app"
                (bundle / "Contents").mkdir(parents=True)
                (bundle / "Contents/Info.plist").write_bytes(plistlib.dumps(metadata))
                self.assertEqual(packaging.local_network_failures(bundle), expected)
        self.assertEqual(packaging.local_network_failures(self.root / "absent.app"), ["info_plist_unreadable"])
        (self.root / "declared-0.app/Contents/Info.plist").write_bytes(b"not a property list")
        self.assertEqual(packaging.local_network_failures(self.root / "declared-0.app"), ["info_plist_unreadable"])

    def test_host_bundle_plist_uses_apple_numeric_versions(self):
        host = self.root / "target/release/rdx-host"
        build = Path(tempfile.mkdtemp(dir=self.root))
        bundle = packaging.stage_host_bundle(build, "release", "0.2.0-rc.1", host, None)
        info = plistlib.loads((bundle / "Contents/Info.plist").read_bytes())
        self.assertEqual(info["CFBundleShortVersionString"], "0.2.0")
        self.assertEqual(info["CFBundleVersion"], "0.2.0.1")

    def test_release_package_builds_and_signs_no_input_target(self):
        signed = []
        identity = "A" * 40
        team_id = "ABCDE12345"

        def run(argv, **kwargs):
            if argv[0] == "codesign" and "--sign" in argv:
                bundle = Path(argv[-1])
                while bundle.suffix != ".app" or bundle.parent.name == "Helpers":
                    bundle = bundle.parent
                self.assertFalse((bundle / "Contents/Helpers").exists())
                signed.append(Path(argv[-1]).name)
            return external_result(argv, **kwargs)

        with patch.object(packaging, "ROOT", self.root), patch.object(packaging, "run", side_effect=run) as commands, \
                patch.object(packaging, "signing_identity", return_value=identity), \
                patch.dict(os.environ, {"RDX_RELEASE_TEAM_ID": team_id}, clear=True), redirect_stdout(io.StringIO()):
            packaging.package("release", False, self.library, True)
        cargo = commands.call_args_list[0]
        self.assertNotIn("rdx-input-target", cargo.args[0])
        self.assertEqual(cargo.kwargs["env"]["RDX_BUILD_CHANNEL"], "release")
        virtmic_calls = [call.args[0] for call in commands.call_args_list if Path(call.args[0][0]).name == "build.sh"]
        self.assertEqual(len(virtmic_calls), 1)
        self.assertEqual(virtmic_calls[0][virtmic_calls[0].index("--channel") + 1], "release")
        self.assertEqual(virtmic_calls[0][virtmic_calls[0].index("--team-id") + 1], team_id)
        self.assertEqual(virtmic_calls[0][virtmic_calls[0].index("--sign") + 1], identity)
        self.assertEqual(signed, ["librdx_media.dylib", "RDXMicrophone.driver", "RDX Host.app"])

    def test_release_virtmic_refuses_adhoc_signing_or_missing_team_id(self):
        bundle = Path(tempfile.mkdtemp(dir=self.root)) / "RDX Host.app"
        with patch.object(packaging, "run") as run:
            for team_id, sign_identity in (
                (None, "A" * 40),
                ("lowercase1", "A" * 40),
                ("ABCDE12345", "-"),
                ("ABCDE12345", None),
            ):
                with self.subTest(team_id=team_id, sign_identity=sign_identity), self.assertRaises(ValueError):
                    packaging.stage_virtmic_driver(
                        bundle, "release", "0.2.0", "aarch64", team_id=team_id, sign_identity=sign_identity,
                    )
            with patch.object(packaging, "signing_identity", return_value="A" * 40), \
                    patch.dict(os.environ, {}, clear=True), \
                    self.assertRaisesRegex(ValueError, "RDX_RELEASE_TEAM_ID"):
                packaging.package("release", False, self.library, True)
            with patch.object(packaging, "signing_identity", return_value="-"), \
                    patch.dict(os.environ, {"RDX_RELEASE_TEAM_ID": "ABCDE12345"}, clear=True), \
                    self.assertRaisesRegex(ValueError, "refuses ad-hoc signing"):
                packaging.package("release", False, self.library, True)
            run.assert_not_called()

    def test_release_requires_the_public_session_build_before_work(self):
        with patch.object(packaging, "run") as run:
            with self.assertRaisesRegex(ValueError, "Release requires --public-session"):
                packaging.package("release", False, self.library, False)
            run.assert_not_called()

    def test_prebuilt_opt_in_and_legacy_staging(self):
        previous = self.root / "target/release/rdx-host"
        candidate = self.root / "candidate"
        candidate.write_bytes(macho() + b"Usage: rdx-host candidate")
        inventory = self.root / "inventory.json"
        inventory.write_text('{"ssh_host":"synthetic-host"}')
        for public_session, with_media, startup in (
            (False, False, False), (False, True, False), (True, True, False), (True, True, True),
        ):
            with self.subTest(public_session=public_session, with_media=with_media, startup=startup):
                args = Namespace(public_session=public_session, media_library=self.library if with_media else None,
                                 startup=startup,
                                 inventory=inventory, channel="development", previous_binary=previous,
                                 candidate_binary=candidate, previous_revision="synthetic-previous",
                                 candidate_revision="synthetic-candidate", input_target_binary=None)
                output = io.StringIO()
                previous_umask = os.umask(0o077)
                try:
                    with patch.object(signing, "ROOT", self.root), \
                            patch("subprocess.run", side_effect=external_result), redirect_stdout(output):
                        self.assertEqual(signing.verify(args), 1)
                finally:
                    os.umask(previous_umask)
                evidence = Path(json.loads(output.getvalue())["evidence"])
                report = json.loads((evidence / "report.json").read_text())
                self.assertEqual(report["error"], "checkout-revision_failed")
                for label in ("previous", "candidate"):
                    # A host signed by this route was installed without the Bonjour service declaration.
                    self.assertEqual(packaging.local_network_failures(evidence / "staged" / f"{label}.app"), [])
                    path = evidence / "staged" / f"{label}.app" / "Contents/Resources/rdx-component.json"
                    self.assertEqual(path.exists(), public_session)
                    guide = evidence / "staged" / f"{label}.app" / "Contents/Resources/rdx-permission-guide.json"
                    self.assertEqual(guide.exists(), public_session)
                    if public_session:
                        self.assertEqual(json.loads(path.read_text())["architecture"], "aarch64")
                    startup_path = evidence / "staged" / f"{label}.app" / "Contents/Resources/rdx-startup.json"
                    agents = evidence / "staged" / f"{label}.app" / "Contents/Library/LaunchAgents"
                    self.assertEqual(startup_path.exists(), args.startup)
                    self.assertEqual(len(list(agents.glob("*.plist"))) if agents.exists() else 0,
                                     1 if args.startup else 0)


if __name__ == "__main__":
    unittest.main()
