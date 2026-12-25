import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

import verify_device_status as verifier


class DeviceStatusVerifierTests(unittest.TestCase):
    def evidence(self, directory):
        return verifier.Evidence(Path(directory), Path(sys.executable))

    def test_preexisting_host_refuses_all_commands_and_cleanup(self):
        with tempfile.TemporaryDirectory() as directory:
            evidence = self.evidence(directory)
            remote = Mock()
            with patch.object(verifier, "inspect", return_value={"instance": "a" * 64}), \
                    patch.object(verifier, "run") as command, \
                    patch.object(verifier, "Foreground") as foreground:
                with self.assertRaisesRegex(RuntimeError, "pre-existing host"):
                    verifier.verify(Path(sys.executable), remote, evidence, "tailscale")
            command.assert_not_called()
            foreground.assert_not_called()
            self.assertEqual(remote.mock_calls, [])
            self.assertTrue((Path(directory) / "report.json").is_file())

    def test_command_failure_keeps_output_exit_and_bound_in_evidence(self):
        with tempfile.TemporaryDirectory() as directory:
            evidence = self.evidence(directory)
            with self.assertRaisesRegex(RuntimeError, "returned 7"):
                verifier.run([sys.executable, "-c", "print('fixture failure'); raise SystemExit(7)"], evidence, timeout=2)
            saved = json.loads((Path(directory) / "report.json").read_text())
            self.assertEqual(saved["events"][0]["timeout_seconds"], 2)
            self.assertEqual(saved["events"][-1]["exit_code"], 7)
            self.assertIn("fixture failure", saved["events"][-1]["stdout"])

    def test_remote_copy_failure_still_owns_exact_directory_for_cleanup(self):
        with tempfile.TemporaryDirectory() as directory:
            remote = verifier.RemoteStage("fixture-mac", self.evidence(directory), "python3")
            created = {"path": "/tmp/rdx-device-status-fixture", "device": 1, "inode": 2}
            with patch.object(remote, "script", return_value=json.dumps(created)) as script, \
                    patch.object(verifier, "run", side_effect=RuntimeError("copy failed")):
                with self.assertRaisesRegex(RuntimeError, "copy failed"):
                    remote.stage(Path(sys.executable))
                remote.cleanup()
            cleanup_source, cleanup_path, cleanup_identity = script.call_args.args
            self.assertEqual(cleanup_path, created["path"])
            self.assertEqual(json.loads(cleanup_identity), [1, 2])
            self.assertNotIn("rmtree", cleanup_source)
            self.assertIn("p.rmdir()", cleanup_source)

    def test_cleanup_removes_only_owned_binary_and_preserves_unexpected_contents(self):
        with tempfile.TemporaryDirectory() as directory:
            evidence_dir = Path(directory) / "evidence"
            evidence_dir.mkdir()
            remote = verifier.RemoteStage("fixture-mac", self.evidence(evidence_dir), "python3")
            staged = Path(directory) / "stage"
            staged.mkdir(mode=0o700)
            (staged / "rdx").write_bytes(b"fixture")
            (staged / "unrelated").write_bytes(b"keep")
            identity = staged.stat()
            remote.directory = str(staged)
            remote.identity = [identity.st_dev, identity.st_ino]

            def locally_execute(source, *arguments):
                return verifier.run([sys.executable, "-", *arguments], remote.evidence, timeout=2,
                                    data=source.encode())

            with patch.object(remote, "script", side_effect=locally_execute):
                with self.assertRaises(RuntimeError):
                    remote.cleanup()
            self.assertEqual((staged / "unrelated").read_bytes(), b"keep")
            self.assertFalse((staged / "rdx").exists())
            self.assertTrue((evidence_dir / "report.json").is_file())

    def test_cleanup_refuses_replaced_directory(self):
        with tempfile.TemporaryDirectory() as directory:
            evidence_dir = Path(directory) / "evidence"
            evidence_dir.mkdir()
            remote = verifier.RemoteStage("fixture-mac", self.evidence(evidence_dir), "python3")
            staged = Path(directory) / "stage"
            staged.mkdir(mode=0o700)
            (staged / "rdx").write_bytes(b"keep")
            identity = staged.stat()
            remote.directory = str(staged)
            remote.identity = [identity.st_dev, identity.st_ino + 1]

            def locally_execute(source, *arguments):
                return verifier.run([sys.executable, "-", *arguments], remote.evidence, timeout=2,
                                    data=source.encode())

            with patch.object(remote, "script", side_effect=locally_execute):
                with self.assertRaises(RuntimeError):
                    remote.cleanup()
            self.assertEqual((staged / "rdx").read_bytes(), b"keep")

    def test_remote_cli_uses_bounded_helper_and_records_failure(self):
        with tempfile.TemporaryDirectory() as directory:
            remote = verifier.RemoteStage("fixture-mac", self.evidence(directory), "python3")
            remote.directory = "/tmp/rdx-device-status-fixture"
            result = dict(started_at=1, ended_at=21, exit_code=-15,
                          failure="command deadline exceeded", stdout="partial", stderr="")
            with patch.object(remote, "script", return_value=json.dumps(result)) as script:
                with self.assertRaisesRegex(RuntimeError, "deadline"):
                    remote.cli("--list", "--json")
            self.assertIn("bounded_command(sys.argv[1:], timeout=20)", script.call_args.args[0])
            saved = json.loads((Path(directory) / "report.json").read_text())
            self.assertEqual(saved["events"][-1]["stdout"], "partial")

    def test_json_requires_identity_authenticated_snapshot_and_current_observation(self):
        row = {"id": "tailscale:fixture", "status": "available", "status_observed_at": 10,
               "host_status": {"listener": "listening", "screen_capture": "granted", "accessibility": "granted",
                               "occupancy": "vacant", "desktop": "verification_pending"}}
        result = {"started_at": 10.2, "ended_at": 11.3}
        result["stdout"] = json.dumps({"schema_version": 2, "devices": [row]})
        self.assertEqual(verifier.available_row(result, "fixture"), row)
        with self.assertRaisesRegex(RuntimeError, "matching"):
            verifier.available_row(result, "other")
        row["status_observed_at"] = 9
        result["stdout"] = json.dumps({"schema_version": 2, "devices": [row]})
        with self.assertRaisesRegex(RuntimeError, "probe window"):
            verifier.available_row(result, "fixture")

    def test_text_row_for_an_idle_host_has_no_detail_line(self):
        row = {"name": "fixture", "join_target": "198.51.100.1"}
        header = "NAME STATUS ADDRESS LAST SEEN"
        idle = "fixture Available 198.51.100.1 Online"
        verifier.available_text({"stdout": "\n".join([header, idle])}, row)
        verifier.available_text({"stdout": "\n".join([header, idle, "other Offline"])}, row)
        pending = "\n".join([header, idle, "    Checked just now; desktop verification pending"])
        with self.assertRaisesRegex(RuntimeError, "detail"):
            verifier.available_text({"stdout": pending}, row)
        with self.assertRaisesRegex(RuntimeError, "matched Available"):
            verifier.available_text({"stdout": header}, row)

    def test_host_replacement_refuses_stop_but_disposes_cli_and_remote_stage(self):
        state = {"instance": "a" * 64, "snapshot": {
            "listener": "listening", "occupancy": "vacant", "desktop": "verification_pending"}}
        doctor = json.dumps({"schema_version": 1, "version": "fixture", "platform": {"os": "macos"},
                             "capabilities": {"diagnostics": "available", "device_listing": "available"}})
        daemon = json.dumps({"BackendState": "Running", "Self": {"ID": "fixture"}})
        remote = Mock()
        remote.cli.side_effect = [{"stdout": doctor}, RuntimeError("probe failed")]
        foreground = Mock()
        foreground.poll.return_value = None
        with tempfile.TemporaryDirectory() as directory:
            evidence = self.evidence(directory)
            with patch.object(verifier, "inspect", side_effect=[None, None, state]), \
                    patch.object(verifier, "run", side_effect=[doctor, daemon]), \
                    patch.object(verifier, "Foreground", return_value=foreground), \
                    patch.object(verifier, "owned_state", side_effect=[state, RuntimeError("ownership changed")]), \
                    patch.object(verifier, "control") as stop, \
                    patch.object(verifier, "wait_absent", side_effect=RuntimeError("replacement present")):
                with self.assertRaisesRegex(RuntimeError, "cleanup was not confirmed"):
                    verifier.verify(Path(sys.executable), remote, evidence, "tailscale")
            stop.assert_not_called()
            foreground.dispose.assert_called_once()
            remote.cleanup.assert_called_once()
            report = json.loads((Path(directory) / "report.json").read_text())
            self.assertFalse(report["cleanup_confirmed"])
            self.assertTrue(any(event.get("error") == "RuntimeError: probe failed" for event in report["events"]))

    def test_pre_readiness_failure_stops_launched_host_without_replacement_error(self):
        import verify_public_host as public_host

        state = {"instance": "a" * 64, "snapshot": {
            "listener": "listening", "occupancy": "vacant", "desktop": "verification_pending"}}
        doctor = json.dumps({"schema_version": 1, "version": "fixture", "platform": {"os": "macos"},
                             "capabilities": {"diagnostics": "available", "device_listing": "available"}})
        daemon = json.dumps({"BackendState": "Running", "Self": {"ID": "fixture"}})
        for inspect_sequence, expect_stop in (
            ([None, None, state, None, None], True),
            ([None, None, None, None, state, None], False),
        ):
            with self.subTest(expect_stop=expect_stop), tempfile.TemporaryDirectory() as directory:
                evidence = self.evidence(directory)
                remote = Mock()
                remote.cli.return_value = {"stdout": doctor}
                foreground = Mock()
                foreground.wait_ready.side_effect = RuntimeError("public host did not print listening state")
                missing_socket = Path(directory) / "host.sock"
                inspect_mock = Mock(side_effect=inspect_sequence)
                with patch.object(verifier, "inspect", inspect_mock), \
                        patch.object(public_host, "inspect", inspect_mock), \
                        patch.object(public_host, "control_path", return_value=missing_socket), \
                        patch.object(verifier, "run", side_effect=[doctor, daemon]), \
                        patch.object(verifier, "Foreground", return_value=foreground), \
                        patch.object(verifier, "control", return_value={"kind": "stopped"}) as stop:
                    with self.assertRaisesRegex(RuntimeError, "did not print listening state"):
                        verifier.verify(Path(sys.executable), remote, evidence, "tailscale")
                foreground.dispose.assert_called_once()
                remote.cleanup.assert_called_once()
                if expect_stop:
                    stop.assert_called_once_with({"kind": "stop", "instance": "a" * 64}, timeout=55)
                else:
                    stop.assert_not_called()
                report = json.loads((Path(directory) / "report.json").read_text())
                self.assertTrue(report["cleanup_confirmed"])
                self.assertFalse(any(event.get("action") == "cli_cleanup_error" for event in report["events"]))


if __name__ == "__main__":
    unittest.main()
