import json
from pathlib import Path
import plistlib
import socket
import struct
import tempfile
import time
import tomllib
import unittest
from unittest.mock import Mock, patch

import macos_startup_control as control


V2 = control._InspectionProtocol.V2
CURRENT = control._InspectionProtocol.CURRENT
SNAPSHOT_V2 = {
    "address": "127.0.0.1:49379", "listener": "listening",
    "screen_capture": "granted", "accessibility": "granted",
    "desktop": "verification_pending", "occupancy": "vacant",
}


class StartupControlTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name).resolve()
        self.bundle = self.root / "Applications/RDX Host Development.app"
        self.executable = self.bundle / "Contents/MacOS/rdx-host"
        self.executable.parent.mkdir(parents=True)
        self.executable.write_bytes(struct.pack("<IIIIIIII", 0xfeedfacf, 0x100000c, 0, 2, 0, 0, 0, 0))
        self.resources = self.bundle / "Contents/Resources"
        self.resources.mkdir()
        self.manifest = {
            "component": "host", "version": "0.1.0", "channel": "development",
            "architecture": "aarch64", "control_protocol": 2,
            "session_protocol": 2, "media_abi": 5,
        }
        self.manifest_path = self.resources / "rdx-component.json"
        self.manifest_path.write_text(json.dumps(self.manifest))
        (self.resources / "rdx-startup.json").write_text(json.dumps({
            "schema_version": 1, "startup_api": 1,
            "agent_plist": "dev.panicisreal.rdx.host.development.startup.plist",
            "lifetime_transfer": True, "minimum_os": "13.0",
        }))
        (self.bundle / "Contents/Info.plist").write_bytes(plistlib.dumps({
            "CFBundleIdentifier": "dev.panicisreal.rdx.host.development",
            "CFBundleExecutable": "rdx-host",
        }))
        for patcher in (
            patch.object(control.Path, "home", return_value=self.root),
            patch.object(control.platform, "machine", return_value="arm64"),
            patch.object(control, "_run", return_value=b"Authority=Apple Development: Synthetic\n"),
        ):
            patcher.start()
            self.addCleanup(patcher.stop)

    def test_current_component_version_matches_workspace(self):
        workspace = tomllib.loads((Path(__file__).resolve().parents[1] / "Cargo.toml").read_text())
        self.assertEqual(control.CURRENT_COMPONENT_VERSION, workspace["workspace"]["package"]["version"])

    def test_bumped_prerelease_is_current_and_the_previous_release_is_only_a_predecessor(self):
        current, installed = control._profiles("0.2.0-rc.1")
        self.assertEqual(current[1], "0.2.0-rc.1")
        self.assertIn((CURRENT, control.PREVIOUS_COMPONENT_VERSION, 3, 6), installed)
        protocols = {"control_protocol": 4, "session_protocol": 4, "media_abi": 6}
        with patch.object(control, "_CURRENT_PROFILE", current), \
                patch.object(control, "_INSTALLED_PROFILES", installed):
            # A build of 0.2.0-rc.1 from before session protocol 4 is a predecessor too.
            for version, session, is_current in (("0.2.0-rc.1", 4, True), ("0.2.0-rc.1", 3, False),
                                                 (control.PREVIOUS_COMPONENT_VERSION, 3, False)):
                with self.subTest(version=version, session=session):
                    self.manifest_path.write_text(json.dumps(
                        self.manifest | protocols | {"version": version, "session_protocol": session}))
                    with patch.object(control, "_inspect_startup", return_value={}) as launch:
                        control.inspect_startup_for_update(self.bundle, "development")
                        self.assertEqual(launch.call_args.args[2:4], (self.executable, CURRENT))
                    if is_current:
                        with patch.object(control, "_inspect_startup", return_value={}):
                            control.inspect_startup(self.bundle, "development")
                    else:
                        with patch.object(control, "_inspect_startup") as launch:
                            with self.assertRaisesRegex(RuntimeError, "current_startup_control_required"):
                                control.inspect_startup(self.bundle, "development")
                            launch.assert_not_called()
            for rejected in ("","rc.4", "0.2.0-rc.4 ", "0.2.0-" + "r" * 64):
                with self.subTest(rejected=rejected), patch.object(control, "_inspect_startup") as launch:
                    self.manifest_path.write_text(json.dumps(self.manifest | protocols | {"version": rejected}))
                    with self.assertRaisesRegex(RuntimeError, "unsupported_installed_component_profile"):
                        control.inspect_startup_for_update(self.bundle, "development")
                    launch.assert_not_called()

    def test_a_host_of_an_earlier_build_with_the_current_protocols_is_inspectable_but_not_current(self):
        protocols = {"control_protocol": 4, "session_protocol": 4, "media_abi": 6}
        self.manifest_path.write_text(json.dumps(self.manifest | protocols | {"version": "0.2.0-rc.4"}))
        with patch.object(control, "_inspect_startup", return_value={}) as launch:
            control.inspect_startup_for_update(self.bundle, "development")
        self.assertEqual(launch.call_args.args[2:4], (self.executable, CURRENT))
        with patch.object(control, "_inspect_startup") as launch:
            with self.assertRaisesRegex(RuntimeError, "current_startup_control_required"):
                control.inspect_startup(self.bundle, "development")
            launch.assert_not_called()

    def test_an_unknown_version_with_an_older_session_protocol_is_refused(self):
        self.manifest_path.write_text(json.dumps(self.manifest | {
            "control_protocol": 4, "session_protocol": 3, "media_abi": 6, "version": "0.2.0-rc.4"}))
        with patch.object(control, "_inspect_startup") as launch:
            with self.assertRaisesRegex(RuntimeError, "unsupported_installed_component_profile"):
                control.inspect_startup_for_update(self.bundle, "development")
            launch.assert_not_called()

    def test_only_the_version_that_had_session_protocol_3_has_a_predecessor_build(self):
        current, installed = control._profiles("0.2.0")
        self.assertNotIn((CURRENT, "0.2.0", 3, 6), installed)
        self.assertIn((CURRENT, control.SESSION_3_BUILD_VERSION, 3, 6), installed)

    def test_current_version_is_accepted_as_current_whatever_it_is(self):
        self.manifest_path.write_text(json.dumps(self.manifest | {
            "version": control.CURRENT_COMPONENT_VERSION, "control_protocol": 4,
            "session_protocol": 4, "media_abi": 6}))
        with patch.object(control, "_inspect_startup", return_value={}) as launch:
            control.inspect_startup(self.bundle, "development")
        self.assertEqual(launch.call_args.args[2:4], (self.executable, CURRENT))

    def test_current_inspector_rejects_legacy_before_launch(self):
        with patch.object(control, "_inspect_startup") as launch:
            with self.assertRaisesRegex(RuntimeError, "current_startup_control_required"):
                control.inspect_startup(self.bundle, "development")
            launch.assert_not_called()

    def test_missing_manifest_never_launches(self):
        self.manifest_path.rename(self.resources / "retained-component.json")
        with patch.object(control, "_inspect_startup") as launch:
            with self.assertRaises(FileNotFoundError):
                control.inspect_startup_for_update(self.bundle, "development")
            launch.assert_not_called()

    def test_a_development_host_signed_with_developer_id_is_inspected_and_other_kinds_are_not(self):
        for authority, accepted in (("Developer ID Application: Synthetic", True),
                                    ("Apple Distribution: Synthetic", False)):
            with self.subTest(authority=authority), \
                    patch.object(control, "_run", return_value=f"Authority={authority}\n".encode()), \
                    patch.object(control, "_inspect_startup", return_value={}) as launch:
                if accepted:
                    control.inspect_startup_for_update(self.bundle, "development")
                    launch.assert_called_once()
                else:
                    with self.assertRaisesRegex(RuntimeError, "installed_startup_signing_channel_mismatch"):
                        control.inspect_startup_for_update(self.bundle, "development")
                    launch.assert_not_called()

    def test_update_selects_verified_profile_before_launch(self):
        for version, session, media_abi, protocol in (
                (2, 2, 5, V2), (3, 2, 5, control._InspectionProtocol.V3),
                (4, 3, 6, CURRENT)):
            with self.subTest(version=version):
                self.manifest_path.write_text(json.dumps(
                    self.manifest | {"control_protocol": version, "session_protocol": session,
                                     "media_abi": media_abi}))
                with patch.object(control, "_inspect_startup", return_value={}) as launch:
                    control.inspect_startup_for_update(self.bundle, "development")
                self.assertEqual(launch.call_args.args[2:4], (self.executable, protocol))

    def test_update_accepts_media_abi_five_host_over_current_control(self):
        self.manifest_path.write_text(json.dumps(
            self.manifest | {"control_protocol": 4, "session_protocol": 3, "media_abi": 5}))
        with patch.object(control, "_inspect_startup", return_value={}) as launch:
            control.inspect_startup_for_update(self.bundle, "development")
        self.assertEqual(launch.call_args.args[2:4], (self.executable, CURRENT))

    def test_current_inspector_rejects_media_abi_five_host_before_launch(self):
        self.manifest_path.write_text(json.dumps(
            self.manifest | {"control_protocol": 4, "session_protocol": 3, "media_abi": 5}))
        with patch.object(control, "_inspect_startup") as launch:
            with self.assertRaisesRegex(RuntimeError, "current_startup_control_required"):
                control.inspect_startup(self.bundle, "development")
            launch.assert_not_called()

    def test_unknown_or_malformed_profile_never_launches(self):
        for changes in ({"control_protocol": 1}, {"control_protocol": True},
                        {"version": "0.0.9"}, {"session_protocol": 1}, {"media_abi": 4},
                        {"channel": "release"}, {"architecture": "x86_64"}, {"extra": 1}):
            with self.subTest(changes=changes), patch.object(control, "_inspect_startup") as launch:
                self.manifest_path.write_text(json.dumps(self.manifest | changes))
                with self.assertRaises(RuntimeError):
                    control.inspect_startup_for_update(self.bundle, "development")
                launch.assert_not_called()

    def test_session_protocol_is_exact_for_each_installed_profile(self):
        for control_protocol, session_protocol in ((2, 3), (3, 3), (4, 2)):
            with self.subTest(control_protocol=control_protocol, session_protocol=session_protocol), \
                    patch.object(control, "_inspect_startup") as launch:
                self.manifest_path.write_text(json.dumps(self.manifest | {
                    "control_protocol": control_protocol, "session_protocol": session_protocol}))
                with self.assertRaisesRegex(RuntimeError, "unsupported_installed_component_profile"):
                    control.inspect_startup_for_update(self.bundle, "development")
                launch.assert_not_called()

    def test_media_abi_is_exact_for_each_installed_profile(self):
        for control_protocol, session_protocol, media_abi in ((2, 2, 6), (3, 2, 6), (4, 3, 7)):
            with self.subTest(control_protocol=control_protocol), patch.object(control, "_inspect_startup") as launch:
                self.manifest_path.write_text(json.dumps(self.manifest | {
                    "control_protocol": control_protocol, "session_protocol": session_protocol,
                    "media_abi": media_abi}))
                with self.assertRaisesRegex(RuntimeError, "unsupported_installed_component_profile"):
                    control.inspect_startup_for_update(self.bundle, "development")
                launch.assert_not_called()

    def test_duplicate_and_oversized_manifest_fail_closed(self):
        for raw in ('{"control_protocol":2,"control_protocol":3}', ' ' * 16385):
            self.manifest_path.write_text(raw)
            with self.assertRaises(RuntimeError), patch.object(control, "_inspect_startup") as launch:
                control.inspect_startup_for_update(self.bundle, "development")
            launch.assert_not_called()

    def test_signature_failure_prevents_protocol_selection(self):
        with patch.object(control, "_run", side_effect=RuntimeError("bad_signature")), \
                patch.object(control, "_component_protocol") as profile:
            with self.assertRaisesRegex(RuntimeError, "bad_signature"):
                control.inspect_startup_for_update(self.bundle, "development")
            profile.assert_not_called()

    def test_manifest_symlink_and_malformed_capability_rejected(self):
        target = self.resources / "component-target.json"
        self.manifest_path.rename(target)
        self.manifest_path.symlink_to(target)
        with self.assertRaises(RuntimeError):
            control.inspect_startup_for_update(self.bundle, "development")
        self.manifest_path.unlink()
        target.rename(self.manifest_path)
        (self.resources / "rdx-startup.json").write_text("{}")
        with self.assertRaisesRegex(RuntimeError, "capability_mismatch"):
            control.inspect_startup_for_update(self.bundle, "development")

    def test_inspect_serializer_has_fixed_action_and_exact_v2_bytes(self):
        stream = Mock()
        control._send_inspect(stream, "a" * 64, V2)
        body = b'{"schema_version":2,"kind":"startup_request","nonce":"' + b"a" * 64 + b'","action":"inspect"}'
        stream.sendall.assert_called_once_with(struct.pack(">I", len(body)) + body)

    def test_frame_version_is_selected_once_without_fallback(self):
        for selected, wire in ((V2, 2), (V2, 3), (CURRENT, 2), (CURRENT, 3), (CURRENT, 4), (control._InspectionProtocol.V3, 3), (control._InspectionProtocol.V3, 4)):
            with self.subTest(selected=selected, wire=wire):
                reader, writer = socket.socketpair()
                with reader, writer:
                    body = json.dumps({"schema_version": wire, "kind": "startup_hello", "nonce": "a" * 64}).encode()
                    writer.sendall(struct.pack(">I", len(body)) + body)
                    if selected == wire:
                        self.assertEqual(control._receive(reader, time.monotonic() + 1, selected)["schema_version"], wire)
                    else:
                        with self.assertRaisesRegex(RuntimeError, "invalid_startup_control_message"):
                            control._receive(reader, time.monotonic() + 1, selected)

    def test_frozen_v2_and_current_snapshots_are_not_interchangeable(self):
        current = SNAPSHOT_V2 | {"event_posting": "not_granted", "permission_phase": "guiding", "endpoints": [], "pairing": "closed"}
        control._validate_snapshot_v2(SNAPSHOT_V2)
        control._validate_snapshot(current)
        for validator, snapshot in ((control._validate_snapshot_v2, current),
                                    (control._validate_snapshot, SNAPSHOT_V2),
                                    (control._validate_snapshot, current | {"event_posting": "ready"}),
                                    (control._validate_snapshot, current | {"permission_phase": "unknown"})):
            with self.assertRaises(RuntimeError):
                validator(snapshot)

    def test_current_snapshot_accepts_optional_guest_links_and_session_and_rejects_malformed(self):
        current = SNAPSHOT_V2 | {
            "event_posting": "granted", "permission_phase": "ready", "pairing": "closed",
            "endpoints": [{"transport": "lan", "address": "127.0.0.1:49379"}],
        }
        valid_extras = (
            {"guest_links": {"live": 1, "guest": None}},
            {"guest_links": {"live": 2, "guest": {"input": True, "sound": False}}},
            {"session": 7},
            {"occupancy": "in_use", "session": 99, "guest_links": {"live": 1, "guest": {"input": False, "sound": True}}},
        )
        for extra in valid_extras:
            with self.subTest(valid=extra):
                report = {
                    "registration": "not_registered",
                    "hosting": {
                        "kind": "live", "instance": "a" * 64,
                        "lifetime": {"kind": "native"}, "snapshot": current | extra,
                    },
                }
                self.assertEqual(control._validate_report(report, CURRENT), report)
        invalid_cases = (
            (control._validate_snapshot_v2, SNAPSHOT_V2 | {"session": 1}),
            (control._validate_snapshot_v2, SNAPSHOT_V2 | {"guest_links": {"live": 1, "guest": None}}),
            (control._validate_snapshot, current | {"guest_links": {"live": 17, "guest": None}}),
            (control._validate_snapshot, current | {"guest_links": {"live": 0, "guest": {"input": False, "sound": False}}}),
            (control._validate_snapshot, current | {"guest_links": {"live": 1, "guest": {"input": 1, "sound": False}}}),
            (control._validate_snapshot, current | {"guest_links": {"live": 1, "guest": None, "extra": True}}),
            (control._validate_snapshot, current | {"session": -1}),
            (control._validate_snapshot, current | {"session": True}),
            (control._validate_snapshot, current | {"session": "7"}),
            (control._validate_snapshot, current | {"session": 1 << 64}),
            (control._validate_snapshot, current | {"unexpected": 1}),
        )
        for validator, snapshot in invalid_cases:
            with self.subTest(invalid=snapshot):
                with self.assertRaises(RuntimeError):
                    validator(snapshot)


if __name__ == "__main__":
    unittest.main()
