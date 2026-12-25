#!/usr/bin/env python3
"""Verify a client owner over its terminal wire.

`--bridge` runs the bridge's owner without opening pairings or a remote desktop.
`--app` drives the app's in-process owner as the CLI does: it answers the app's
bootstrap, then speaks owner wire 2 (rdx-control client_owner) for the browse watch, a
managed join and a Direct join on a second connection. Output names results by role;
addresses, host instances, device names and nonces are never printed or recorded.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import select
import socket
import stat
import struct
import subprocess
import time

from rdx_runtime import runtime_directory


TERMINAL_WIRE_VERSION = 2
PARENT_WIRE_VERSION = 4
# rdx_control::viewer::CONTROL_PROTOCOL, the schema_version of the bootstrap frames (not the
# crate-level constant of the same name, which versions the host's control protocol).
CONTROL_PROTOCOL = 5
TERMINAL_EVENT = 4
RESULT_QUERY = 18
READY_TO_TRANSFER = 19
MAX_TERMINAL_FRAME = 16 * 1024
TRANSFER_BYTES = 136
READY_BYTES = TRANSFER_BYTES + 32 + 8


def wire_version(tag):
    return PARENT_WIRE_VERSION if tag in (1, 2) else TERMINAL_WIRE_VERSION


def packet(tag, value):
    body = bytes([wire_version(tag), tag]) + json.dumps(value, separators=(",", ":")).encode()
    return struct.pack(">I", len(body)) + body


def exact(fd, size, deadline):
    result = bytearray()
    while len(result) < size:
        remaining = deadline - time.monotonic()
        if remaining <= 0 or not select.select([fd], [], [], remaining)[0]:
            raise TimeoutError("owner response deadline")
        chunk = os.read(fd, size - len(result))
        if not chunk:
            raise EOFError("owner response closed")
        result.extend(chunk)
    return bytes(result)


def receive(fd, tag):
    deadline = time.monotonic() + 8
    size = struct.unpack(">I", exact(fd, 4, deadline))[0]
    if not 2 <= size <= 512 * 1024:
        raise AssertionError("invalid response length")
    body = exact(fd, size, deadline)
    if body[:2] != bytes([wire_version(tag), tag]):
        raise AssertionError("response used wrong authority channel")
    return json.loads(body[2:])


class Run:
    def __init__(self, binary, channel, evidence, runtime_dir=None):
        self.binary = binary
        self.channel = channel
        self.evidence = evidence
        self.runtime_dir = runtime_dir or runtime_directory(channel)
        self.endpoint = self.runtime_dir / "client-owner.sock"
        self.children = []
        self.stderr_files = {}
        self.created_evidence = []
        self.cases = []
        self.events = []

    def launch(self):
        stderr_path = self.evidence / f"child-{len(self.children) + 1}-stderr.log"
        stderr = os.fdopen(
            os.open(stderr_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "wb"
        )
        self.created_evidence.append(stderr_path)
        try:
            child = subprocess.Popen(
                [str(self.binary), "--owner"], stdin=subprocess.PIPE,
                stdout=subprocess.PIPE, stderr=stderr, bufsize=0,
            )
        except BaseException:
            stderr.close()
            raise
        self.children.append(child)
        self.stderr_files[child] = (stderr_path, stderr)
        self.events.append({
            "action": "launch", "pid": child.pid,
            "argv": [str(self.binary), "--owner"], "stderr": str(stderr_path),
        })
        return child

    def send(self, child, message):
        data = packet(1, message)
        while data:
            count = os.write(child.stdin.fileno(), data)
            if count <= 0:
                raise EOFError("owner input closed")
            data = data[count:]
        self.events.append({"action": "parent_command", "pid": child.pid, "message": message})

    def event(self, child):
        result = receive(child.stdout.fileno(), 2)
        self.events.append({"action": "parent_event", "pid": child.pid, "message": result})
        return result

    def start(self):
        child = self.launch()
        self.send(child, {"kind": "initialize", "channel": self.channel})
        ready = self.event(child)
        assert ready["kind"] == "owner_ready"
        assert len(ready["owner"]) == 64
        return child, ready["owner"]

    def wait(self, child, expected):
        status = child.wait(timeout=10)
        self.events.append({"action": "reaped", "pid": child.pid, "exit_code": status})
        assert (status == 0) == expected

    def close(self, child):
        self.send(child, {"kind": "shutdown"})
        assert self.event(child)["kind"] == "owner_closed"
        self.wait(child, True)
        assert not self.endpoint.exists()

    def case(self, name, action):
        started = time.monotonic()
        entry = {"name": name, "passed": False}
        self.cases.append(entry)
        action()
        entry.update(passed=True, duration_seconds=time.monotonic() - started)

    def verify(self):
        if self.endpoint.exists() or self.endpoint.is_symlink():
            raise RuntimeError("existing owner endpoint; no process started")

        def missing_initialize():
            child = self.launch()
            child.stdin.close()
            self.wait(child, False)
            assert not self.endpoint.exists()
        self.case("EOF before initialize fails without publishing a socket", missing_initialize)

        def legacy_initialize(version):
            child = self.launch()
            message = {"kind": "initialize", "channel": self.channel}
            body = bytes([version, 1]) + json.dumps(message, separators=(",", ":")).encode()
            data = struct.pack(">I", len(body)) + body
            while data:
                count = os.write(child.stdin.fileno(), data)
                if count <= 0:
                    raise EOFError("owner input closed")
                data = data[count:]
            self.events.append({"action": "legacy_parent_command", "pid": child.pid, "version": version, "message": message})
            self.wait(child, False)
            assert not self.endpoint.exists()
        for version in (1, 2):
            self.case(f"parent wire {version} initialize fails without publishing a socket",
                      lambda version=version: legacy_initialize(version))

        def wrong_channel():
            child = self.launch()
            self.send(child, {"kind": "initialize", "channel": "release" if self.channel == "development" else "development"})
            self.wait(child, False)
            assert not self.endpoint.exists()
        self.case("different signing channel is rejected", wrong_channel)

        def singleton():
            child, _ = self.start()
            inode = self.endpoint.lstat().st_ino
            duplicate = self.launch()
            self.send(duplicate, {"kind": "initialize", "channel": self.channel})
            self.wait(duplicate, False)
            assert self.endpoint.lstat().st_ino == inode
            self.close(child)
        self.case("duplicate owner preserves the live socket", singleton)

        self.case("terminal socket cannot use the inherited controller role",
                  lambda: self.close(self.terminal_cannot_control(self.start)))
        self.case("synthetic result token cannot create or adopt a session",
                  lambda: self.close(self.query_cannot_adopt(self.start)))

        def parent_eof():
            child, _ = self.start()
            child.stdin.close()
            self.wait(child, True)
            assert not self.endpoint.exists()
        self.case("parent EOF drains idle owner and removes its endpoint", parent_eof)

    def terminal_cannot_control(self, start):
        child, owner = start()
        with socket.socket(socket.AF_UNIX) as terminal:
            terminal.settimeout(8)
            terminal.connect(str(self.endpoint))
            assert receive(terminal.fileno(), 4) == {"kind": "hello", "owner": owner}
            terminal.sendall(packet(1, {"kind": "shutdown"}))
            assert terminal.recv(1) == b""
        assert child.poll() is None
        return child

    def query_cannot_adopt(self, start):
        child, owner = start()
        owner_bytes = bytes.fromhex(owner)
        attempt = owner_bytes + bytes([7]) * 32 + struct.pack(">Q", 1)
        key = owner_bytes + attempt + bytes([8]) * 32
        query = bytes([TERMINAL_WIRE_VERSION, RESULT_QUERY]) + key + bytes([9]) * 32
        with socket.socket(socket.AF_UNIX) as terminal:
            terminal.settimeout(8)
            terminal.connect(str(self.endpoint))
            assert receive(terminal.fileno(), 4) == {"kind": "hello", "owner": owner}
            terminal.sendall(struct.pack(">I", len(query)) + query)
            result = receive(terminal.fileno(), 4)
            assert result["kind"] == "transfer_result" and result["result"] == "unknown"
        self.events.append({"action": "synthetic_result_query", "result": "unknown"})
        assert child.poll() is None
        return child

    def cleanup(self):
        clean = True
        for child in self.children:
            forced = child.poll() is None
            if forced:
                child.kill()
            try:
                code = child.wait(timeout=10)
                self.events.append({"action": "cleanup", "pid": child.pid, "forced": forced, "exit_code": code})
            except subprocess.TimeoutExpired:
                clean = False
            stderr = self.stderr_files[child][1]
            for stream in (child.stdin, child.stdout, stderr):
                if stream and not stream.closed:
                    stream.close()
        return clean

    def evidence_files(self):
        return self.created_evidence


def hex_id():
    return os.urandom(32).hex()


def attempt_bytes(key):
    return bytes.fromhex(key["owner"]) + bytes.fromhex(key["request"]) + struct.pack(">Q", key["number"])


def transfer_bytes(key):
    return bytes.fromhex(key["owner"]) + attempt_bytes(key["attempt"]) + bytes.fromhex(key["transfer"])


def parse_transfer(blob):
    return {
        "owner": blob[:32].hex(),
        "attempt": {
            "owner": blob[32:64].hex(),
            "request": blob[64:96].hex(),
            "number": struct.unpack(">Q", blob[96:104])[0],
        },
        "transfer": blob[104:136].hex(),
    }


def parse_ready(payload):
    """The `ready_to_transfer` event: transfer key, result token, release_in_ms."""
    if len(payload) != READY_BYTES:
        raise AssertionError("owner sent a malformed transfer frame")
    return {
        "key": parse_transfer(payload[:TRANSFER_BYTES]),
        "token": payload[TRANSFER_BYTES:TRANSFER_BYTES + 32],
        "release_in_ms": struct.unpack(">Q", payload[TRANSFER_BYTES + 32:])[0],
    }


def result_query(key, token):
    body = bytes([TERMINAL_WIRE_VERSION, RESULT_QUERY]) + transfer_bytes(key) + token
    return struct.pack(">I", len(body)) + body


def check_private(path, is_directory):
    status = path.lstat()
    mode = 0o700 if is_directory else 0o600
    kind = stat.S_ISDIR if is_directory else stat.S_ISSOCK
    if not kind(status.st_mode) or status.st_uid != os.geteuid() or stat.S_IMODE(status.st_mode) != mode:
        raise AssertionError("unsafe owner endpoint")


class Terminal:
    """One terminal connection to an owner, as the CLI's `Connection` frames it."""

    def __init__(self, endpoint, role, events):
        check_private(endpoint.parent, True)
        check_private(endpoint, False)
        self.role = role
        self.events = events
        self.buffer = bytearray()
        self.socket = socket.socket(socket.AF_UNIX)
        try:
            self.socket.connect(str(endpoint))
            hello = self.next(8)
            if hello["kind"] != "hello":
                raise AssertionError("owner did not greet the terminal")
        except BaseException:
            self.socket.close()
            raise
        self.owner = hello["owner"]

    def send(self, command):
        body = bytes([TERMINAL_WIRE_VERSION, 3]) + json.dumps(command, separators=(",", ":")).encode()
        self.socket.sendall(struct.pack(">I", len(body)) + body)
        label = command["kind"] + (f"_{command['mode']}" if command["kind"] == "open" else "")
        self.events.append({"action": "terminal_command", "connection": self.role, "kind": label})

    def send_query(self, key, token):
        self.socket.sendall(result_query(key, token))
        self.events.append({"action": "terminal_command", "connection": self.role, "kind": "result_query"})

    def parse(self):
        if len(self.buffer) < 4:
            return None
        size = struct.unpack(">I", self.buffer[:4])[0]
        if not 2 <= size <= MAX_TERMINAL_FRAME:
            raise AssertionError("invalid owner frame length")
        if len(self.buffer) < 4 + size:
            return None
        body = bytes(self.buffer[4:4 + size])
        del self.buffer[:4 + size]
        if body[0] != TERMINAL_WIRE_VERSION or body[1] not in (TERMINAL_EVENT, READY_TO_TRANSFER):
            raise AssertionError("owner answered on the wrong wire")
        if body[1] == READY_TO_TRANSFER:
            return {"kind": "ready_to_transfer", **parse_ready(body[2:])}
        return json.loads(body[2:])

    def poll(self, timeout):
        deadline = time.monotonic() + timeout
        while True:
            event = self.parse()
            if event is not None:
                entry = {"action": "terminal_event", "connection": self.role, "kind": event["kind"]}
                if event["kind"] == "error":
                    entry["code"] = event["code"]
                self.events.append(entry)
                return event
            remaining = max(deadline - time.monotonic(), 0)
            if not select.select([self.socket], [], [], remaining)[0]:
                return None
            chunk = self.socket.recv(4096)
            if not chunk:
                raise EOFError(f"{self.role} connection closed")
            self.buffer.extend(chunk)

    def next(self, timeout):
        event = self.poll(timeout)
        if event is None:
            raise TimeoutError("owner response deadline")
        return event

    def close(self):
        self.socket.close()


class Watch:
    """A browse watch on one connection, kept alive by polling it."""

    ROW_FIELDS = {"selection", "name", "trust", "saved"}
    TRUSTS = {"saved", "unverified", "silent"}

    def __init__(self, terminal):
        self.terminal = terminal
        self.outstanding = 0
        self.last = None
        terminal.send({"kind": "discover_start", "mode": "browse", "detail": "steps", "list": "explained"})
        self.id = self.snapshot(terminal.next(8))["watch"]

    def snapshot(self, event):
        if event["kind"] == "error":
            raise AssertionError(f"the owner answered error {event['code']} to the browse watch")
        if event["kind"] != "discovery_snapshot":
            raise AssertionError("the browse watch got a response that is not a snapshot")
        if len(event["watch"]) != 64 or not isinstance(event["partial"], bool):
            raise AssertionError("malformed discovery snapshot")
        for row in event["rows"]:
            if not set(row) <= self.ROW_FIELDS or row["trust"] not in self.TRUSTS:
                raise AssertionError("malformed discovery row")
        return event

    def poll(self):
        self.terminal.send({"kind": "discover_poll", "watch": self.id})
        self.outstanding += 1
        self.last = time.monotonic()

    def take(self, event):
        # Steps are best effort and may arrive between snapshots, as in the CLI's own poll.
        if event["kind"] == "step":
            return
        if self.snapshot(event)["watch"] != self.id:
            raise AssertionError("the watch changed identity")
        self.outstanding -= 1

    def service(self):
        if self.last is None or time.monotonic() - self.last >= 1:
            self.poll()
        while (event := self.terminal.poll(0)) is not None:
            self.take(event)

    def settle(self):
        while self.outstanding > 0:
            self.take(self.terminal.next(5))


class AppRun(Run):
    """Drives the app's owner as the CLI does: its bootstrap, then the terminal wire."""

    def __init__(self, binary, channel, evidence, runtime_dir=None, target=None):
        super().__init__(binary, channel, evidence, runtime_dir)
        self.target = target
        self.skipped = []
        self.terminals = []
        self.app = None
        self.owner = None

    def connect(self, role):
        terminal = Terminal(self.endpoint, role, self.events)
        self.terminals.append(terminal)
        return terminal

    def launch_app(self, launch_socket, nonce):
        stderr_path = self.evidence / "app-stderr.log"
        stderr = os.fdopen(os.open(stderr_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "wb")
        self.created_evidence.append(stderr_path)
        try:
            child = subprocess.Popen(
                [str(self.binary), "--rdx-public", str(launch_socket), nonce],
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=stderr,
            )
        except BaseException:
            stderr.close()
            raise
        self.children.append(child)
        self.stderr_files[child] = (stderr_path, stderr)
        self.events.append({"action": "launch", "role": "the app"})
        return child

    @staticmethod
    def read_plain(stream):
        size = struct.unpack(">I", exact(stream.fileno(), 4, time.monotonic() + 8))[0]
        if not 1 <= size <= MAX_TERMINAL_FRAME:
            raise AssertionError("invalid bootstrap frame length")
        return json.loads(exact(stream.fileno(), size, time.monotonic() + 8))

    def bootstrap(self):
        """Answers like the CLI: accepts the app's hello on a launch socket, reaches the owner
        it names, and confirms. The greeted connection stays as the watch connection."""
        self.runtime_dir.mkdir(mode=0o700, exist_ok=True)
        check_private(self.runtime_dir, True)
        nonce = hex_id()
        path = self.runtime_dir / f"launch-{nonce[:16]}.sock"
        listener = socket.socket(socket.AF_UNIX)
        try:
            listener.bind(str(path))
            os.chmod(path, 0o600)
            listener.listen(1)
            self.app = self.launch_app(path, nonce)
            with self.accept(listener) as stream:
                hello = self.read_plain(stream)
                if (hello.get("kind"), hello.get("schema_version"), hello.get("nonce")) != (
                    "viewer_hello", CONTROL_PROTOCOL, nonce,
                ):
                    raise AssertionError("the app answered another launch")
                terminal = self.connect("watch")
                if terminal.owner != hello["owner"]:
                    raise AssertionError("the app named another owner than the one that greeted")
                attached = {"kind": "viewer_attached", "schema_version": CONTROL_PROTOCOL, "nonce": nonce}
                body = json.dumps(attached, separators=(",", ":")).encode()
                stream.sendall(struct.pack(">I", len(body)) + body)
        finally:
            listener.close()
            path.unlink(missing_ok=True)
        self.owner = terminal.owner

    def accept(self, listener):
        deadline = time.monotonic() + 15
        listener.settimeout(0.2)
        while time.monotonic() < deadline:
            try:
                stream, _ = listener.accept()
            except socket.timeout:
                if self.app.poll() is not None:
                    raise AssertionError("the app exited before it answered the launch")
                continue
            stream.settimeout(8)
            return stream
        raise TimeoutError("the app did not answer the launch")

    def drive(self, terminal, request, goal, watch=None):
        """Follows one attempt until `goal`: `active` (a managed session) or `ready` (a
        Direct session offered for transfer). Renews its lease as the CLI does."""
        deadline = time.monotonic() + 90
        key, sequence, renewed = None, 0, time.monotonic()
        while time.monotonic() < deadline:
            if key and time.monotonic() - renewed >= 1:
                sequence += 1
                terminal.send({"kind": "renew", "attempt": key, "sequence": sequence})
                renewed = time.monotonic()
            if watch:
                watch.service()
            event = terminal.poll(0.1)
            if event is None:
                continue
            kind = event["kind"]
            if kind == "bound":
                attempt = event["attempt"]
                if (key or event["owner"] != terminal.owner or attempt["owner"] != terminal.owner
                        or attempt["request"] != request):
                    raise AssertionError("the owner bound another request")
                key = attempt
            elif kind == "progress" and goal == "active":
                if key and event["attempt"] == key and event["phase"] == "active":
                    return key
            elif kind == "ready_to_transfer" and goal == "ready":
                if key and event["key"]["attempt"] == key and event["key"]["owner"] == terminal.owner:
                    return event
                raise AssertionError("the owner offered a transfer of another attempt")
            elif kind in ("progress", "step", "discovery_snapshot"):
                continue
            elif kind == "need_code":
                raise AssertionError("the host asked for a pairing code; pair it before this check")
            elif kind == "error":
                raise AssertionError(f"the owner answered error {event['code']}")
            elif kind == "ended":
                raise AssertionError(f"the attempt ended ({event['outcome']}) before it was {goal}")
            else:
                raise AssertionError("unexpected owner response")
        raise TimeoutError("the attempt did not finish within its deadline")

    @staticmethod
    def expect(terminal, kind, timeout=5):
        while (event := terminal.next(timeout))["kind"] in ("progress", "step", "discovery_snapshot"):
            pass
        if event["kind"] != kind:
            raise AssertionError(f"expected {kind} from the owner, got {event['kind']}")
        return event

    def browse(self):
        watch = Watch(self.terminals[0])
        watch.poll()
        watch.settle()

    def managed(self):
        terminal = self.terminals[0]
        request = hex_id()
        terminal.send({"kind": "open", "request": request, "mode": "managed", "target": self.target})
        key = self.drive(terminal, request, "active")
        terminal.send({"kind": "cancel", "attempt": key})
        assert self.expect(terminal, "ended", 20)["attempt"] == key

    def direct(self):
        watch = Watch(self.connect("watch"))
        terminal = self.connect("direct")
        request = hex_id()
        terminal.send({"kind": "open", "request": request, "mode": "direct", "target": self.target})
        ready = self.drive(terminal, request, "ready", watch)
        watch.settle()
        key, token = ready["key"], ready["token"]
        terminal.send({"kind": "release", "attempt": key["attempt"], "transfer": key["transfer"]})
        assert self.expect(terminal, "transferred")["key"] == key
        receipt = self.connect("result")
        receipt.send_query(key, token)
        result = self.expect(receipt, "transfer_result")
        assert result["key"] == key and result["result"] == "committed"

    def verify(self):
        if self.endpoint.exists() or self.endpoint.is_symlink():
            raise RuntimeError("existing owner endpoint; no process started")
        self.case("bootstrap names the owner and the owner greets the CLI", self.bootstrap)
        self.case("browse watch answers with a snapshot and again on poll", self.browse)
        running = lambda: (self.app, self.owner)
        self.case("terminal socket cannot use the inherited controller role",
                  lambda: self.terminal_cannot_control(running))
        self.case("synthetic result token cannot create or adopt a session",
                  lambda: self.query_cannot_adopt(running))
        for name, action in (("managed join", self.managed), ("Direct join on a second connection", self.direct)):
            if self.target is None:
                self.skipped.append(name)
            else:
                self.case(name, action)

    def cleanup(self):
        for terminal in self.terminals:
            terminal.close()
        for child in self.children:
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    pass
        return super().cleanup()


def load_target(path):
    """The host's owner wire target. Every failure is the same sentence: the file names a
    host, so nothing of its content may reach an error."""
    try:
        target = json.loads(path.read_text())
        valid = (isinstance(target, dict) and target.get("kind") in ("tailscale", "lan")
                 and "expected_instance" in target)
    except (OSError, ValueError):
        valid = False
    if not valid:
        raise ValueError("the target file is not an owner wire target")
    return target


def failure_record(error):
    return {"type": type(error).__name__, "message": str(error)}


def write_private(path, text):
    with os.fdopen(
        os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w"
    ) as output:
        output.write(text)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    which = parser.add_mutually_exclusive_group(required=True)
    which.add_argument("--bridge", type=Path, help="the bridge executable")
    which.add_argument("--app", type=Path, help="the executable inside the app bundle")
    parser.add_argument("--channel", choices=["development", "release"], required=True)
    parser.add_argument("--evidence", type=Path, required=True)
    parser.add_argument("--target-file", type=Path,
                        help="a private JSON file holding the host's owner wire target; without "
                             "it the managed and Direct join cases are reported skipped (--app)")
    parser.add_argument("--runtime-dir", type=Path,
                        help="the owner's runtime directory when it is not the channel's own (--app)")
    args = parser.parse_args()
    if args.bridge and (args.target_file or args.runtime_dir):
        parser.error("--target-file and --runtime-dir are for --app")
    binary = (args.bridge or args.app).resolve(strict=True)
    if not binary.is_file():
        parser.error("the executable is not a file")
    try:
        target = load_target(args.target_file) if args.target_file else None
    except ValueError as error:
        parser.error(str(error))
    repository = Path(__file__).resolve().parents[1]
    args.evidence.mkdir(parents=True, exist_ok=False)
    before = hashlib.sha256(binary.read_bytes()).hexdigest()
    if args.app:
        run = AppRun(binary, args.channel, args.evidence, args.runtime_dir, target)
    else:
        run = Run(binary, args.channel, args.evidence)
    failure = None
    interrupted = False
    try:
        run.verify()
    except KeyboardInterrupt as error:
        interrupted = True
        failure = failure_record(error)
    except Exception as error:
        failure = failure_record(error)
    finally:
        clean = run.cleanup()
    try:
        build_revision = subprocess.check_output(
            ["git", "-C", str(repository), "rev-parse", "HEAD"],
            stderr=subprocess.STDOUT,
            text=True,
        ).strip()
    except Exception as error:
        build_revision = None
        if failure is None:
            failure = failure_record(error)
    report_path = args.evidence / "report.json"
    report = {
        "schema_version": 1, "binary_sha256": before,
        "binary_unchanged": before == hashlib.sha256(binary.read_bytes()).hexdigest(),
        "build_revision": build_revision,
        "cases": run.cases, "events": run.events, "failure": failure,
        "all_children_reaped": clean,
        "evidence_files": [str(report_path), *map(str, run.evidence_files())],
        "scope": "local owner process and IPC only; no LAN store, protected operations, or remote session",
    }
    if args.app:
        report["skipped"] = run.skipped
        report["scope"] = ("the app's in-process owner over the terminal wire; the managed and Direct "
                           "joins ran only against the host a target file named")
    passed = failure is None and clean and report["binary_unchanged"]
    report["passed"] = passed
    write_private(report_path, json.dumps(report, indent=2) + "\n")
    summary = {"passed": passed, "cases": len(run.cases), "report": str(report_path)}
    if args.app:
        summary["skipped"] = len(run.skipped)
    print(json.dumps(summary))
    if interrupted:
        return 130
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
