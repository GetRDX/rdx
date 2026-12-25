import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

import verify_host_identity as verifier


NODE = "fixture-node"
FIRST = "a" * 64
SECOND = "b" * 64
# Matches crates/rdx-session/src/admission.rs (`HostStatus`) and availability.rs (`AvailabilityTiming`).
HOST_STATUS = {
    "availability": {
        "generation": 2,
        "available_age_ms": 150,
        "uncertainty_ms": 250,
        "valid": True,
    },
    "listener": "listening",
    "screen_capture": "granted",
    "accessibility": "granted",
    "desktop": "verification_pending",
    "occupancy": "vacant",
}


def result(instance=FIRST, outcome="observed", status=None):
    return {"stdout": json.dumps({
        "schema_version": 1, "platform": {"os": "macos"}, "result": outcome,
        "host": {"node": NODE, "instance": instance},
        "status": HOST_STATUS if status is None else status,
    })}


class HostIdentityVerifierTests(unittest.TestCase):
    def evidence(self, directory):
        evidence = verifier.Evidence(Path(directory), Path(sys.executable))
        evidence.report["probe_sha256"] = evidence.report["cli_sha256"]
        return evidence

    def test_alias_rejects_options_and_shell_destinations(self):
        self.assertEqual(verifier.ssh_alias("fixture-mac"), "fixture-mac")
        for alias in ("-oProxyCommand=id", "user@host", "host:22", "host;id", "host\n", None):
            with self.subTest(alias=alias), self.assertRaises(ValueError):
                verifier.ssh_alias(alias)

    def test_preexisting_host_refuses_commands_and_cleanup(self):
        with tempfile.TemporaryDirectory() as directory:
            evidence = self.evidence(directory)
            remote = Mock()
            with patch.object(verifier, "inspect", return_value={"instance": FIRST}), \
                    patch.object(verifier, "run") as run, patch.object(verifier, "OwnedHost") as host:
                with self.assertRaisesRegex(RuntimeError, "pre-existing"):
                    verifier.verify(Path(sys.executable), Path(sys.executable), remote, evidence, "tailscale")
            run.assert_not_called()
            host.assert_not_called()
            self.assertEqual(remote.mock_calls, [])

    def test_observation_requires_exact_node_instance_status_and_result(self):
        self.assertEqual(verifier.observation(result(), NODE, FIRST), {"node": NODE, "instance": FIRST})
        none_age = {**HOST_STATUS, "availability": {**HOST_STATUS["availability"], "available_age_ms": None}}
        self.assertEqual(verifier.observation(result(status=none_age), NODE, FIRST), {"node": NODE, "instance": FIRST})
        for node, instance in (("other", FIRST), (NODE, SECOND)):
            with self.assertRaisesRegex(RuntimeError, "did not match"):
                verifier.observation(result(), node, instance)
        legacy_five_key = {key: value for key, value in HOST_STATUS.items() if key != "availability"}
        invalid_statuses = (
            {**HOST_STATUS, "occupancy": "occupied"},
            {**HOST_STATUS, "extra": 1},
            legacy_five_key,
            {**HOST_STATUS, "availability": None},
            {**HOST_STATUS, "availability": {**HOST_STATUS["availability"], "extra": 1}},
            {**HOST_STATUS, "availability": {k: v for k, v in HOST_STATUS["availability"].items() if k != "valid"}},
            {**HOST_STATUS, "availability": {**HOST_STATUS["availability"], "generation": True}},
            {**HOST_STATUS, "availability": {**HOST_STATUS["availability"], "available_age_ms": -1}},
            {**HOST_STATUS, "availability": {**HOST_STATUS["availability"], "uncertainty_ms": "250"}},
            {**HOST_STATUS, "availability": {**HOST_STATUS["availability"], "valid": "true"}},
        )
        for bad_status in invalid_statuses:
            with self.subTest(status=bad_status), self.assertRaisesRegex(RuntimeError, "did not match"):
                verifier.observation(result(status=bad_status), NODE, FIRST)
        for outcome in ("accepted", "unauthorized", "timeout", "observed"):
            with self.assertRaisesRegex(RuntimeError, "expected Mac result"):
                verifier.probe_report(result(outcome=outcome), "identity_rejected")

    def test_two_instances_observed_and_only_mismatches_probed(self):
        local_doctor = json.dumps({"schema_version": 1, "platform": {"os": "macos"},
                                  "capabilities": {"diagnostics": "available", "device_listing": "available"}})
        daemon = json.dumps({"BackendState": "Running", "Self": {"ID": NODE, "TailscaleIPs": ["192.0.2.1"]}})
        hosts = [Mock(instance=FIRST), Mock(instance=SECOND)]
        remote = Mock()
        remote.cli.side_effect = [result(), result(), result(SECOND), result(SECOND),
                                  result(outcome="identity_rejected"), result(outcome="identity_rejected"), result(SECOND)]
        with tempfile.TemporaryDirectory() as directory:
            evidence = self.evidence(directory)
            with patch.object(verifier, "inspect", return_value=None), \
                    patch.object(verifier, "run", side_effect=[local_doctor, daemon]), \
                    patch.object(verifier, "OwnedHost", side_effect=hosts), patch.object(verifier, "idle"):
                verifier.verify(Path(sys.executable), Path(sys.executable), remote, evidence, "tailscale")
            self.assertEqual(evidence.report["result"], "passed")
            self.assertTrue(evidence.report["cleanup_confirmed"])
            calls = [call.args for call in remote.cli.call_args_list if call.args[0] == "reject"]
            self.assertEqual(calls, [("reject", "192.0.2.1:49379", NODE, FIRST),
                                     ("reject", "192.0.2.1:49379", "rdx-verifier-wrong-node-" + NODE, SECOND)])
            for host in hosts:
                host.stop.assert_called_once()
            remote.cleanup.assert_called_once()

    def test_host_replacement_refuses_stop_and_disposes_owned_cli(self):
        with tempfile.TemporaryDirectory() as directory:
            host = verifier.OwnedHost(Path(sys.executable), self.evidence(directory))
            host.instance = FIRST
            host.foreground = Mock()
            with patch.object(verifier, "owned_state", side_effect=RuntimeError("ownership changed")), \
                    patch.object(verifier, "control") as stop, patch.object(verifier, "wait_absent"):
                with self.assertRaisesRegex(RuntimeError, "ownership changed"):
                    host.stop()
            stop.assert_not_called()
            host.foreground.dispose.assert_called_once()

    def test_pre_readiness_failure_stops_launched_host_without_replacement_error(self):
        import verify_public_host as public_host

        for inspect_sequence, expect_stop in (
            ([None, {"instance": FIRST}, None, None], True),
            ([None, None, None, {"instance": FIRST}, None], False),
        ):
            with self.subTest(expect_stop=expect_stop), tempfile.TemporaryDirectory() as directory:
                evidence = self.evidence(directory)
                host = verifier.OwnedHost(Path(sys.executable), evidence)
                foreground = Mock()
                foreground.wait_ready.side_effect = RuntimeError("public host did not print listening state")
                missing_socket = Path(directory) / "host.sock"
                inspect_mock = Mock(side_effect=inspect_sequence)
                with patch.object(verifier, "Foreground", return_value=foreground), \
                        patch.object(verifier, "inspect", inspect_mock), \
                        patch.object(public_host, "inspect", inspect_mock), \
                        patch.object(public_host, "control_path", return_value=missing_socket), \
                        patch.object(verifier, "control", return_value={"kind": "stopped"}) as stop:
                    with self.assertRaisesRegex(RuntimeError, "did not print listening state"):
                        host.start()
                    host.stop()
                foreground.dispose.assert_called_once()
                if expect_stop:
                    stop.assert_called_once_with({"kind": "stop", "instance": FIRST}, timeout=55)
                else:
                    stop.assert_not_called()

    def test_remote_copy_failure_retains_exact_file_and_directory_ownership(self):
        with tempfile.TemporaryDirectory() as directory:
            remote = verifier.ProbeStage("fixture-mac", self.evidence(directory), "python3")
            created = {"path": "/tmp/rdx-host-identity-fixture", "directory": [1, 2], "binary": [1, 3]}
            with patch.object(remote, "script", return_value=json.dumps(created)) as script, \
                    patch.object(verifier, "run", side_effect=RuntimeError("copy failed")):
                with self.assertRaisesRegex(RuntimeError, "copy failed"):
                    remote.stage(Path(sys.executable))
                remote.cleanup()
            self.assertEqual(script.call_args.args[1:], (created["path"], "[1, 2]", "[1, 3]"))

    def test_cleanup_checks_inodes_and_preserves_unexpected_files(self):
        for changed in ("none", "directory", "binary", "unexpected"):
            with self.subTest(changed=changed), tempfile.TemporaryDirectory() as directory:
                evidence_dir = Path(directory) / "evidence"
                evidence_dir.mkdir()
                staged = Path(directory) / "stage"
                staged.mkdir(mode=0o700)
                binary = staged / "rdx"
                binary.write_bytes(b"fixture")
                remote = verifier.ProbeStage("fixture-mac", self.evidence(evidence_dir), "python3")
                remote.directory = str(staged)
                remote.identity = [staged.stat().st_dev, staged.stat().st_ino]
                remote.binary_identity = [binary.stat().st_dev, binary.stat().st_ino]
                if changed == "directory":
                    remote.identity[1] += 1
                elif changed == "binary":
                    remote.binary_identity[1] += 1
                elif changed == "unexpected":
                    (staged / "unrelated").write_bytes(b"keep")

                def locally_execute(source, *arguments):
                    return verifier.run([sys.executable, "-", *arguments], remote.evidence,
                                        timeout=2, data=source.encode())

                with patch.object(remote, "script", side_effect=locally_execute):
                    if changed == "none":
                        remote.cleanup()
                        self.assertFalse(staged.exists())
                    else:
                        with self.assertRaises(RuntimeError):
                            remote.cleanup()
                        self.assertTrue(staged.exists())
                        if changed == "unexpected":
                            self.assertEqual((staged / "unrelated").read_bytes(), b"keep")
                        else:
                            self.assertEqual(binary.read_bytes(), b"fixture")
                self.assertTrue((evidence_dir / "report.json").exists())

    def test_remote_timeout_is_failure_with_output_retained(self):
        with tempfile.TemporaryDirectory() as directory:
            evidence = self.evidence(directory)
            remote = verifier.ProbeStage("fixture-mac", evidence, "python3")
            remote.directory = "/tmp/rdx-host-identity-fixture"
            failed = dict(started_at=1, ended_at=21, exit_code=-15, failure="command deadline exceeded",
                          stdout="partial", stderr="timeout")
            with patch.object(remote, "script", return_value=json.dumps(failed)):
                with self.assertRaisesRegex(RuntimeError, "deadline"):
                    remote.cli("reject", "192.0.2.1:49379", NODE, FIRST)
            self.assertEqual(evidence.report["events"][-1]["exit_code"], -15)
            self.assertEqual(evidence.report["events"][-1]["stdout"], "partial")


if __name__ == "__main__":
    unittest.main()
