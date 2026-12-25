import io
import json
from pathlib import Path
import shutil
import socket
import signal
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from contextlib import redirect_stdout
from unittest.mock import Mock, patch

import verify_public_host as verifier


class PublicHostVerifierTests(unittest.TestCase):
    READY_OUTPUTS = (
        "Hosting on 127.0.0.1:49001. Press Ctrl+C to stop.",
        "Host listener on 127.0.0.1:49001. Desktop access is checked when a viewer connects. Press Ctrl+C to stop.",
        "Hosting this Mac. Press Ctrl+C to stop.\n  This network:            rdx join 192.0.2.20",
    )

    def test_ready_output_accepts_listener_variants(self):
        for output in self.READY_OUTPUTS:
            with self.subTest(output=output):
                self.assertIsNotNone(verifier.READY.search(output))

    def test_permission_guide_output_does_not_claim_listener_readiness(self):
        outputs = (
            "Screen Recording permission is needed before desktop access.",
            "Accessibility permission is needed. Open System Settings.",
            "Hosting is stopping. Permission cleanup is unconfirmed.",
            "Hosting this Mac in the background until you sign out or restart.",
        )
        for output in outputs:
            with self.subTest(output=output):
                self.assertIsNone(verifier.READY.search(output))

    def test_saved_pty_output_excludes_private_invitation(self):
        code = "ABCD-2345"
        uri = "RDX://PAIR/1/SYNTHETIC"
        qrs = {
            "one colour run": "\x1b[30;107m▀▄█\n\x1b[0m\nHosting continues.\n",
            "truncated": "\x1b[30;107m▀▄█\n",
            # Each row sets and resets its colours on its own line, as hosts now draw it.
            "per-row colours": "\x1b[30;107m▀▄█\x1b[0m\n\x1b[30;107m█▀▄\x1b[0m\nHosting continues.\n",
        }
        for form, qr in qrs.items():
            continues = qr.endswith("Hosting continues.\n")
            with self.subTest(form=form), tempfile.TemporaryDirectory() as temporary:
                evidence = verifier.Evidence(Path(temporary), Path(sys.executable))
                output = f"Host listener active.\nPairing code: {code}\n{uri}\n{qr}"
                evidence.event("pty_output", output=output)
                saved = (Path(temporary) / "report.json").read_text()
                self.assertNotIn(code, saved)
                self.assertNotIn(uri, saved)
                rendered = json.loads(saved)["events"][-1]["output"]
                self.assertNotIn("▀", rendered)
                self.assertNotIn("▄", rendered)
                self.assertNotIn("█", rendered)
                self.assertIn("Host listener active.", rendered)
                self.assertIn("[redacted private QR]", rendered)
                if continues:
                    self.assertIn("Hosting continues.", rendered)

    def test_saved_output_redacts_initial_and_renewed_codes(self):
        output = (
            "  Pairing code:            ABCD-2345   (first LAN join only; expires in 2 min)\n"
            "  New pairing code:        EFGH-6789   (replaces the earlier code; expires in 2 min)\n"
        )
        rendered = verifier.redact_invitation_output(output)
        self.assertNotIn("ABCD-2345", rendered)
        self.assertNotIn("EFGH-6789", rendered)
        self.assertIn("Pairing code: [redacted]", rendered)
        self.assertIn("New pairing code: [redacted]", rendered)

    def test_frame_accepts_versioned_message(self):
        reader, writer = socket.socketpair()
        with reader, writer:
            reader.settimeout(1)
            body = json.dumps({"schema_version": 4, "kind": "host_state"}).encode()
            writer.sendall(struct.pack(">I", len(body)) + body)
            self.assertEqual(verifier.receive(reader)["kind"], "host_state")

    def test_frame_rejects_previous_control_protocol(self):
        for version in (2, 3, 4.0, True):
            with self.subTest(version=version):
                reader, writer = socket.socketpair()
                with reader, writer:
                    reader.settimeout(1)
                    body = json.dumps({"schema_version": version, "kind": "host_state"}).encode()
                    writer.sendall(struct.pack(">I", len(body)) + body)
                    with self.assertRaisesRegex(RuntimeError, "unsupported control frame"):
                        verifier.receive(reader)

    def test_frame_rejects_oversize_without_reading_body(self):
        reader, writer = socket.socketpair()
        with reader, writer:
            reader.settimeout(0.1)
            writer.sendall(struct.pack(">I", verifier.MAX_FRAME + 1))
            with self.assertRaisesRegex(RuntimeError, "length"):
                verifier.receive(reader)

    def test_partial_frame_eof_is_a_transport_closure(self):
        reader, writer = socket.socketpair()
        with reader, writer:
            reader.settimeout(1)
            writer.sendall(struct.pack(">I", 100))
            writer.shutdown(socket.SHUT_WR)
            with self.assertRaises(verifier.ControlClosedError):
                verifier.receive(reader)

    def test_partial_frame_has_total_deadline(self):
        reader, writer = socket.socketpair()
        with reader, writer:
            reader.settimeout(0.06)
            writer.sendall(struct.pack(">I", 100))

            def drip():
                for _ in range(5):
                    time.sleep(0.02)
                    writer.sendall(b" ")

            sender = threading.Thread(target=drip)
            sender.start()
            started = time.monotonic()
            try:
                with self.assertRaises((TimeoutError, socket.timeout)):
                    verifier.receive(reader)
                self.assertLess(time.monotonic() - started, 0.15)
            finally:
                sender.join()

    def test_unsafe_endpoint_is_never_contacted(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            directory.chmod(0o700)
            endpoint = directory / "host.sock"
            endpoint.write_text("do not remove")
            endpoint.chmod(0o600)
            with patch.object(verifier, "control_path", return_value=endpoint):
                with self.assertRaisesRegex(RuntimeError, "unsafe host endpoint"):
                    verifier.inspect()
            self.assertEqual(endpoint.read_text(), "do not remove")

    def test_runtime_symlink_is_rejected(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            (directory / "real").mkdir(mode=0o700)
            (directory / "link").symlink_to(directory / "real")
            with patch.object(verifier, "control_path", return_value=directory / "link/host.sock"):
                with self.assertRaisesRegex(RuntimeError, "unsafe runtime directory"):
                    verifier.inspect()

    def test_absent_endpoint_is_read_only(self):
        with tempfile.TemporaryDirectory() as temporary:
            missing = Path(temporary) / "missing/host.sock"
            with patch.object(verifier, "control_path", return_value=missing):
                self.assertIsNone(verifier.inspect())
            self.assertFalse(missing.parent.exists())

    def test_preexisting_host_skips_all_process_launches(self):
        with tempfile.TemporaryDirectory() as temporary:
            evidence = verifier.Evidence(Path(temporary), Path(sys.executable))
            with patch.object(verifier, "inspect", return_value={"instance": "a" * 64}), \
                    patch.object(verifier, "Foreground") as foreground:
                verifier.verify(Path(sys.executable), evidence)
            foreground.assert_not_called()
            self.assertEqual(evidence.report["result"], "skipped")
            self.assertEqual(json.loads((Path(temporary) / "report.json").read_text())["result"], "skipped")

    def test_changed_instance_cannot_be_claimed(self):
        with patch.object(verifier, "inspect", return_value={"instance": "b" * 64}):
            with self.assertRaisesRegex(RuntimeError, "ownership changed"):
                verifier.owned_state("a" * 64)

    def test_shutdown_wait_retries_transport_closure_until_endpoint_disappears(self):
        evidence = Mock()
        with tempfile.TemporaryDirectory() as temporary, \
                patch.object(verifier, "control_path", return_value=Path(temporary) / "host.sock"), \
                patch.object(verifier, "inspect", side_effect=[
                    verifier.ControlClosedError("closing"), ConnectionResetError(), None]):
            verifier.wait_absent("a" * 64, evidence, timeout=1)
        evidence.event.assert_called_once_with("owned_instance_absent", instance="a" * 64,
                                               transient_control_closures=2)

    def test_shutdown_transport_errors_alone_never_prove_absence(self):
        evidence = Mock()
        with patch.object(verifier, "inspect", side_effect=verifier.ControlClosedError("closing")):
            with self.assertRaisesRegex(RuntimeError, "disappearance was not confirmed"):
                verifier.wait_absent("a" * 64, evidence, timeout=0.02)
        evidence.event.assert_not_called()

    def test_shutdown_connection_refusal_with_existing_endpoint_is_unconfirmed(self):
        evidence = Mock()
        with tempfile.TemporaryDirectory() as temporary:
            endpoint = Path(temporary) / "host.sock"
            endpoint.touch()
            with patch.object(verifier, "control_path", return_value=endpoint), \
                    patch.object(verifier, "inspect", return_value=None):
                with self.assertRaisesRegex(RuntimeError, "disappearance was not confirmed"):
                    verifier.wait_absent("a" * 64, evidence, timeout=0.02)
            self.assertTrue(endpoint.exists())
        evidence.event.assert_not_called()

    def test_shutdown_wait_rejects_replacement_instance(self):
        evidence = Mock()
        with patch.object(verifier, "inspect", return_value={"instance": "b" * 64}):
            with self.assertRaisesRegex(RuntimeError, "another host replaced"):
                verifier.wait_absent("a" * 64, evidence, timeout=1)
        evidence.event.assert_not_called()

    def test_shutdown_wait_without_instance_waits_for_absence_instead_of_claiming_replacement(self):
        evidence = Mock()
        with tempfile.TemporaryDirectory() as temporary, \
                patch.object(verifier, "control_path", return_value=Path(temporary) / "host.sock"), \
                patch.object(verifier, "inspect", side_effect=[{"instance": "a" * 64}, None]):
            verifier.wait_absent(None, evidence, timeout=1)
        evidence.event.assert_called_once_with("owned_instance_absent", instance=None,
                                               transient_control_closures=0)
        with patch.object(verifier, "inspect", return_value={"instance": "a" * 64}):
            with self.assertRaisesRegex(RuntimeError, "disappearance was not confirmed"):
                verifier.wait_absent(None, Mock(), timeout=0.02)

    def test_pre_readiness_failure_stops_launched_host_and_confirms_absence(self):
        state = {"instance": "a" * 64, "snapshot": {
            "listener": "listening", "occupancy": "vacant", "desktop": "verification_pending"}}
        owner = Mock()
        owner.wait_ready.side_effect = RuntimeError("public host did not print listening state")
        with tempfile.TemporaryDirectory() as temporary:
            evidence = verifier.Evidence(Path(temporary), Path(sys.executable))
            missing_socket = Path(temporary) / "host.sock"
            with patch.object(verifier, "control_path", return_value=missing_socket), \
                    patch.object(verifier, "inspect", side_effect=[None, state, None]), \
                    patch.object(verifier, "Foreground", return_value=owner), \
                    patch.object(verifier, "control", return_value={"kind": "stopped"}) as stop:
                with self.assertRaisesRegex(RuntimeError, "did not print listening state"):
                    verifier.verify(Path(sys.executable), evidence)
            stop.assert_called_once_with({"kind": "stop", "instance": "a" * 64}, timeout=55)
            owner.dispose.assert_called_once()
            actions = [event["action"] for event in evidence.report["events"]]
            self.assertIn("owned_cleanup_stop", actions)
            self.assertIn("owned_instance_absent", actions)
            self.assertNotIn("cleanup_error", actions)

    def test_ssh_worker_source_runs_isolated_without_scripts_on_sys_path(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / ".codex/evidence").mkdir(parents=True)
            config = root / "verification.local.json"
            config.write_text(json.dumps({"ssh_host": "fixture-mac"}))
            isolated_cwd = root / "isolated"
            isolated_cwd.mkdir()
            missing_cli = root / "missing-rdx-cli"
            remote_evidence_dirs = []
            real_run = subprocess.run

            def fake_bounded(argv, timeout, data=None):
                if argv[-1] == "true":
                    result = subprocess.CompletedProcess(argv, 0, b"", b"")
                    result.failure = None
                    return result
                self.assertIsNotNone(data)
                completed = real_run(
                    [sys.executable, "-I", "-", "--worker", "--cli", str(missing_cli)],
                    input=data,
                    capture_output=True,
                    cwd=isolated_cwd,
                    timeout=10,
                )
                lines = completed.stdout.decode(errors="replace").splitlines()
                if lines:
                    first = json.loads(lines[0])
                    if "remote_evidence" in first:
                        remote_evidence_dirs.append(Path(first["remote_evidence"]))
                completed.failure = None
                return completed

            output = io.StringIO()
            try:
                with patch.object(verifier, "ROOT", root), \
                        patch.object(verifier, "bounded_command", side_effect=fake_bounded), \
                        patch.object(verifier.subprocess, "run",
                                     return_value=subprocess.CompletedProcess(["git"], 0, "deadbeef\n", "")), \
                        patch.object(sys, "argv", [
                            "verify_public_host.py", "--ssh", "--cli", str(missing_cli),
                            "--config", str(config),
                        ]), \
                        redirect_stdout(output):
                    code = verifier.main()
                self.assertEqual(code, 1)
                evidence = Path(json.loads(output.getvalue())["evidence"])
                stderr = (evidence / "ssh.stderr").read_text()
                self.assertEqual(stderr, "")
                report = json.loads((evidence / "report.json").read_text())
                self.assertEqual(report["result"], "failed")
                self.assertIn("CLI could not be read", report["error"])
                self.assertEqual(report["ssh_exit_code"], 1)
            finally:
                for directory in remote_evidence_dirs:
                    shutil.rmtree(directory, ignore_errors=True)

    def test_cleanup_failure_cannot_report_pass(self):
        state = {"instance": "a" * 64, "snapshot": {
            "listener": "listening", "occupancy": "vacant", "desktop": "verification_pending"}}
        owner = Mock()
        owner.poll.return_value = None
        owner.wait.return_value = 0
        duplicate = Mock()
        duplicate.wait.return_value = 1
        duplicate.output = b"RDX is already hosting"
        stopped = Mock(returncode=0, stdout=b"Cleanup confirmed.")
        with tempfile.TemporaryDirectory() as temporary, \
                patch.object(verifier, "inspect", side_effect=[None] + [state] * 6), \
                patch.object(verifier, "Foreground", side_effect=[owner, duplicate]), \
                patch.object(verifier, "command", return_value=stopped), \
                patch.object(verifier, "control", return_value={"kind": "stopped"}), \
                patch.object(verifier, "wait_absent", side_effect=[None, RuntimeError("still running")]):
            report = verifier.worker(Path(sys.executable), Path(temporary))
        self.assertEqual(report["result"], "failed")
        self.assertFalse(report["cleanup_confirmed"])
        self.assertIn("cleanup was not confirmed", report["error"])
        owner.dispose.assert_called_once()

    def test_terminal_close_rejects_panics_even_when_cleanup_succeeds(self):
        for exit_code in (0, 1, -signal.SIGHUP, 101, 7):
            with self.subTest(exit_code=exit_code), tempfile.TemporaryDirectory() as temporary:
                host_count = 0

                def foreground(command, evidence):
                    nonlocal host_count
                    child = Mock()
                    child.poll.return_value = None
                    if command[-1] == "up":
                        child.wait.return_value = 1
                        child.output = b"RDX is already hosting"
                    else:
                        host_count += 1
                        child.wait.return_value = exit_code if host_count == 3 else 0
                    return child

                def inspect():
                    if host_count == 0:
                        return None
                    return {"instance": str(host_count) * 64, "snapshot": {
                        "listener": "listening", "occupancy": "vacant", "desktop": "verification_pending"}}

                with patch.object(verifier, "Foreground", side_effect=foreground), \
                        patch.object(verifier, "inspect", side_effect=inspect), \
                        patch.object(verifier, "command", return_value=Mock(returncode=0, stdout=b"Cleanup confirmed.")), \
                        patch.object(verifier, "control", return_value={"kind": "stopped"}), \
                        patch.object(verifier, "wait_absent"):
                    report = verifier.worker(Path(sys.executable), Path(temporary))
                expected = "failed" if exit_code in (101, 7) else "passed"
                self.assertEqual(report["result"], expected)
                if expected == "failed":
                    self.assertFalse(report["cleanup_confirmed"])
                    self.assertIn(f"unexpected CLI exit after terminal closure: {exit_code}", report["error"])

    def test_bounded_command_records_nonzero_exit(self):
        result = verifier.bounded_command([sys.executable, "-c", "import sys; print('fixture'); sys.exit(7)"], 2)
        self.assertEqual(result.returncode, 7)
        self.assertEqual(result.stdout, b"fixture\n")
        self.assertIsNone(result.failure)

    def test_bounded_command_terminates_only_its_child(self):
        started = time.monotonic()
        result = verifier.bounded_command([sys.executable, "-c", "import time; time.sleep(10)"], 0.05)
        self.assertEqual(result.failure, "command deadline exceeded")
        self.assertNotEqual(result.returncode, 0)
        self.assertLess(time.monotonic() - started, 2)

    def test_bounded_command_detects_fast_excess_output(self):
        result = verifier.bounded_command([sys.executable, "-c", "print('x' * 2000000)"], 2)
        self.assertEqual(result.failure, "command output limit exceeded")
        self.assertLessEqual(len(result.stdout), verifier.MAX_OUTPUT)

    def test_pty_owns_a_controlling_terminal_and_reaps_child(self):
        with tempfile.TemporaryDirectory() as temporary:
            evidence = verifier.Evidence(Path(temporary), Path(sys.executable))
            child = verifier.Foreground([sys.executable, "-c", "import os; print(os.isatty(0)); print(os.open('/dev/tty', os.O_RDONLY) >= 0)"], evidence)
            try:
                self.assertEqual(child.wait(2), 0)
                self.assertIn(b"True\r\nTrue", child.output)
            finally:
                child.dispose()
            self.assertIsNone(child.fd)

    def test_dispose_preserves_natural_exit_and_final_output_before_terminal_closure(self):
        with tempfile.TemporaryDirectory() as temporary:
            evidence = verifier.Evidence(Path(temporary), Path(sys.executable))
            child = verifier.Foreground([sys.executable, "-c", "import sys,time; time.sleep(0.05); print('final fixture output'); sys.exit(7)"], evidence)
            child.dispose()
            self.assertEqual(child.exit_code, 7)
            self.assertIn(b"final fixture output", child.output)
            actions = [event["action"] for event in evidence.report["events"]]
            self.assertLess(actions.index("pty_exit"), actions.index("close_owning_terminal"))
            final_output = next(event for event in evidence.report["events"] if event["action"] == "pty_final_output")
            self.assertIn("final fixture output", final_output["output"])


if __name__ == "__main__":
    unittest.main()
