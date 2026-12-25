#!/usr/bin/env python3
"""Tests for the app side of verify_client_owner.py.

The stand-in app below is a separate process that answers a CLI's bootstrap and then
speaks the owner's terminal wire (owner wire 2) on a socket in a runtime directory of
its own, as crates/rdx-control/src/client_owner/wire/codec.rs frames it. It stands in
for the real app only; nothing here starts a real app, a host or a network.
"""

import importlib.util
import json
import os
from pathlib import Path
import shutil
import socket
import stat
import struct
import sys
import tempfile
import threading
import time
import unittest


SCRIPTS = Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location(
    "verify_client_owner", SCRIPTS / "verify_client_owner.py"
)
verifier = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(verifier)

OWNER = "ab" * 32
WATCH = "cd" * 32
TRANSFER = "ef" * 32
TOKEN = bytes(range(32))
HOST_ADDRESS = "192.0.2.9:49379"
HOST_INSTANCE = "12" * 32
TARGET = {
    "kind": "tailscale",
    "target": {"kind": "literal", "address": HOST_ADDRESS},
    "expected_instance": HOST_INSTANCE,
}


def frame(tag, payload):
    body = bytes([2, tag]) + payload
    return struct.pack(">I", len(body)) + body


def event(value):
    return frame(4, json.dumps(value, separators=(",", ":")).encode())


def attempt_blob(key):
    return bytes.fromhex(key["owner"]) + bytes.fromhex(key["request"]) + struct.pack(">Q", key["number"])


def transfer_blob(key):
    return bytes.fromhex(key["owner"]) + attempt_blob(key["attempt"]) + bytes.fromhex(key["transfer"])


def read_frame(connection):
    head = b""
    while len(head) < 4:
        chunk = connection.recv(4 - len(head))
        if not chunk:
            return None
        head += chunk
    size = struct.unpack(">I", head)[0]
    body = b""
    while len(body) < size:
        chunk = connection.recv(size - len(body))
        if not chunk:
            return None
        body += chunk
    return body[0], body[1], body[2:]


class StandIn:
    """What the app's owner does, per mode, for the commands the verifier sends."""

    def __init__(self, runtime, mode, log):
        self.runtime = Path(runtime)
        self.mode = mode
        self.log = log
        self.attempts = {}

    def serve(self, nonce, launch_socket):
        path = self.runtime / "client-owner.sock"
        listener = socket.socket(socket.AF_UNIX)
        listener.bind(str(path))
        os.chmod(path, 0o600)
        listener.listen(8)
        answer = nonce if self.mode != "wrong_nonce" else "00" * 32
        threading.Thread(target=self.accept_all, args=(listener,), daemon=True).start()
        with socket.socket(socket.AF_UNIX) as launch:
            launch.connect(launch_socket)
            hello = {"kind": "viewer_hello", "schema_version": 5, "nonce": answer, "owner": OWNER}
            payload = json.dumps(hello).encode()
            launch.sendall(struct.pack(">I", len(payload)) + payload)
            attached = read_frame_plain(launch)
            if mode_accepts(self.mode) and attached != {
                "kind": "viewer_attached", "schema_version": 5, "nonce": nonce,
            }:
                self.note("bad_attached")
                os._exit(3)
        time.sleep(60)

    def accept_all(self, listener):
        while True:
            connection, _ = listener.accept()
            threading.Thread(target=self.talk, args=(connection,), daemon=True).start()

    def note(self, what):
        with open(self.log, "a") as output:
            output.write(what + "\n")

    def talk(self, connection):
        connection.sendall(event({"kind": "hello", "owner": OWNER}))
        while True:
            received = read_frame(connection)
            if received is None:
                return
            version, tag, payload = received
            if version != 2 or tag not in (3, 18):
                self.note("refused_frame")
                connection.close()
                return
            if tag == 18:
                self.query(connection, payload)
            else:
                self.command(connection, json.loads(payload))

    def query(self, connection, payload):
        token = payload[136:]
        key = payload[:136]
        known = self.attempts.get("token") == token
        self.note("result_query_known" if known else "result_query_unknown")
        result = "committed" if known else "unknown"
        reply = {"kind": "transfer_result", "key": self.attempts.get("key") if known else None, "result": result}
        if not known:
            reply["key"] = decode_transfer(key)
        connection.sendall(event(reply))

    def command(self, connection, message):
        kind = message["kind"]
        self.note(kind if kind != "open" else f"open_{message['mode']}")
        if kind in ("discover_start", "discover_poll"):
            connection.sendall(event({
                "kind": "discovery_snapshot", "watch": WATCH, "rows": [], "partial": False,
            }))
        elif kind == "open":
            self.open(connection, message)
        elif kind == "cancel":
            connection.sendall(event({
                "kind": "ended", "attempt": message["attempt"], "outcome": "intentional_disconnect",
            }))
        elif kind == "release":
            key = self.attempts["key"]
            connection.sendall(event({"kind": "transferred", "key": key}))

    def open(self, connection, message):
        key = {"owner": OWNER, "request": message["request"], "number": 1}
        connection.sendall(event({"kind": "bound", "owner": OWNER, "attempt": key}))
        if message["mode"] == "managed" and self.mode == "needs_code":
            connection.sendall(event({
                "kind": "need_code", "attempt": key, "prompt": "99" * 32, "expires_in_ms": 60000,
            }))
        elif message["mode"] == "managed":
            connection.sendall(event({"kind": "progress", "attempt": key, "phase": "connecting"}))
            connection.sendall(event({"kind": "progress", "attempt": key, "phase": "active"}))
        elif self.mode == "direct_unavailable":
            connection.sendall(event({"kind": "error", "code": "direct_unavailable"}))
        else:
            transfer = {"owner": OWNER, "attempt": key, "transfer": TRANSFER}
            self.attempts.update(key=transfer, token=TOKEN)
            connection.sendall(event({"kind": "progress", "attempt": key, "phase": "negotiating"}))
            connection.sendall(frame(19, transfer_blob(transfer) + TOKEN + struct.pack(">Q", 5000)))


def decode_transfer(blob):
    owner = blob[:32].hex()
    attempt = {"owner": blob[32:64].hex(), "request": blob[64:96].hex(),
               "number": struct.unpack(">Q", blob[96:104])[0]}
    return {"owner": owner, "attempt": attempt, "transfer": blob[104:136].hex()}


def mode_accepts(mode):
    return mode != "wrong_nonce"


def read_frame_plain(connection):
    head = connection.recv(4)
    if len(head) == 4:
        return json.loads(connection.recv(struct.unpack(">I", head)[0]))
    return None


def stand_in_main(mode, log, arguments):
    flag, launch_socket, nonce = arguments
    assert flag == "--rdx-public"
    StandIn(Path(launch_socket).parent, mode, log).serve(nonce, launch_socket)


def make_app(directory, mode, log):
    path = Path(directory) / f"app-{mode}"
    path.write_text(
        "#!/bin/sh\n"
        f'exec "{sys.executable}" -c "import sys; sys.path.insert(0, \'{SCRIPTS}\'); '
        f"import test_verify_client_owner as t; t.stand_in_main('{mode}', '{log}', sys.argv[1:])\" \"$@\"\n"
    )
    path.chmod(0o700)
    return path


class AppRunTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(tempfile.mkdtemp(dir="/tmp", prefix="rdx-vco-"))
        self.addCleanup(shutil.rmtree, self.root, True)
        self.runtime = self.root / "runtime"
        self.log = self.root / "owner.log"
        self.evidence = self.root / "evidence"
        self.evidence.mkdir(mode=0o700)

    def run_app(self, mode, target=TARGET):
        app = make_app(self.root, mode, self.log)
        run = verifier.AppRun(app, "development", self.evidence, self.runtime, target)
        try:
            run.verify()
            failure = None
        except Exception as error:
            failure = error
        finally:
            run.cleanup()
        return run, failure

    def commands(self):
        return self.log.read_text().split() if self.log.exists() else []

    def test_every_case_passes_against_an_owner_that_answers_as_the_bridge_does(self):
        run, failure = self.run_app("ok")
        self.assertIsNone(failure)
        self.assertEqual([case["passed"] for case in run.cases], [True] * len(run.cases))
        self.assertEqual(run.skipped, [])
        sent = self.commands()
        order = [sent.index(name) for name in (
            "discover_start", "open_managed", "cancel", "open_direct", "release")]
        self.assertEqual(order, sorted(order))
        self.assertIn("result_query_known", sent)

    def test_the_owner_keeps_the_browse_watch_polled_across_the_direct_join(self):
        _, failure = self.run_app("ok")
        self.assertIsNone(failure)
        sent = self.commands()
        self.assertGreater(sent.count("discover_poll"), 1)

    def test_without_a_host_only_the_owner_checks_run_and_the_rest_is_reported_skipped(self):
        run, failure = self.run_app("ok", target=None)
        self.assertIsNone(failure)
        self.assertEqual(sorted(run.skipped), ["Direct join on a second connection", "managed join"])
        self.assertNotIn("open_managed", self.commands())
        self.assertNotIn("open_direct", self.commands())

    def test_a_synthetic_result_token_and_a_parent_role_frame_get_no_authority(self):
        _, failure = self.run_app("ok", target=None)
        self.assertIsNone(failure)
        sent = self.commands()
        self.assertIn("result_query_unknown", sent)
        self.assertIn("refused_frame", sent)

    def test_a_bootstrap_answered_with_another_nonce_is_rejected(self):
        _, failure = self.run_app("wrong_nonce")
        self.assertIsInstance(failure, AssertionError)
        self.assertEqual(self.commands(), [])

    def test_a_host_that_wants_a_pairing_code_fails_the_managed_join_and_says_why(self):
        run, failure = self.run_app("needs_code")
        self.assertIsInstance(failure, AssertionError)
        self.assertIn("pairing code", str(failure))
        self.assertFalse(run.cases[-1]["passed"])

    def test_a_refused_direct_join_is_a_failure_that_names_the_code(self):
        _, failure = self.run_app("direct_unavailable")
        self.assertIsInstance(failure, AssertionError)
        self.assertIn("direct_unavailable", str(failure))

    def test_an_existing_owner_endpoint_stops_the_run_before_anything_starts(self):
        self.runtime.mkdir(mode=0o700)
        (self.runtime / "client-owner.sock").touch()
        _, failure = self.run_app("ok")
        self.assertIsInstance(failure, RuntimeError)
        self.assertEqual(self.commands(), [])

    def test_the_report_names_roles_and_carries_no_address_instance_or_nonce(self):
        run, failure = self.run_app("ok")
        self.assertIsNone(failure)
        text = json.dumps({"cases": run.cases, "events": run.events, "skipped": run.skipped})
        for secret in (HOST_ADDRESS, HOST_INSTANCE, OWNER, WATCH, TRANSFER, TOKEN.hex()):
            self.assertNotIn(secret, text)
        self.assertNotIn("launch-", text)
        for path in run.evidence_files():
            self.assertEqual(stat.S_IMODE(Path(path).stat().st_mode), 0o600)


class TargetFileTests(unittest.TestCase):
    def test_a_file_that_is_not_a_target_is_refused_without_quoting_it(self):
        with tempfile.TemporaryDirectory(dir="/tmp") as directory:
            path = Path(directory) / "target.json"
            path.write_text('{"kind": "tailscale", "secret-looking-key": 1')
            with self.assertRaises(ValueError) as caught:
                verifier.load_target(path)
            self.assertNotIn("secret-looking-key", str(caught.exception))
            path.write_text(json.dumps({"kind": "lan", "route": "x"}))
            with self.assertRaises(ValueError):
                verifier.load_target(path)
            path.write_text(json.dumps(TARGET))
            self.assertEqual(verifier.load_target(path), TARGET)


class WireTests(unittest.TestCase):
    def test_ready_to_transfer_is_read_by_the_rust_layout(self):
        transfer = {
            "owner": "01" * 32,
            "attempt": {"owner": "01" * 32, "request": "02" * 32, "number": 7},
            "transfer": "03" * 32,
        }
        payload = (
            bytes([1]) * 32 + bytes([1]) * 32 + bytes([2]) * 32 + struct.pack(">Q", 7)
            + bytes([3]) * 32 + bytes([4]) * 32 + struct.pack(">Q", 1500)
        )
        parsed = verifier.parse_ready(payload)
        self.assertEqual(parsed["key"], transfer)
        self.assertEqual(parsed["token"], bytes([4]) * 32)
        self.assertEqual(parsed["release_in_ms"], 1500)

    def test_a_ready_frame_of_the_wrong_length_is_refused(self):
        with self.assertRaises(AssertionError):
            verifier.parse_ready(bytes(200))

    def test_a_result_query_is_the_transfer_key_then_the_token(self):
        key = {
            "owner": "01" * 32,
            "attempt": {"owner": "01" * 32, "request": "02" * 32, "number": 7},
            "transfer": "03" * 32,
        }
        frame_bytes = verifier.result_query(key, bytes([4]) * 32)
        body = frame_bytes[4:]
        self.assertEqual(struct.unpack(">I", frame_bytes[:4])[0], len(body))
        self.assertEqual(body[:2], bytes([2, 18]))
        self.assertEqual(body[2:], transfer_blob(key) + bytes([4]) * 32)


if __name__ == "__main__":
    unittest.main()
