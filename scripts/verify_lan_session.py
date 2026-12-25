#!/usr/bin/env python3
"""Verify paired LAN status and Session behavior in isolated test processes."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import selectors
import shutil
import stat
import subprocess
import tempfile
import time

from lan_fixture import add_scratch_argument, runtime_evidence


ROOT = Path(__file__).resolve().parents[1]
PREFIX = b"RDX_SESSION "
OUTPUT_LIMIT = 128 * 1024
LINE_LIMIT = 16 * 1024
EVENT_LIMIT = 256
OPERATION_SECONDS = 30.0
RUN_SECONDS = 15 * 60.0
CODE = "2345-6789"
SECRET_PATTERN = re.compile(re.escape(CODE) + "|" + re.escape(CODE.replace("-", "")), re.I)
HEX_64 = re.compile(r"[0-9a-f]{64}")
SIGNAL_KINDS = {"offer", "answer", "ice", "clipboard"}
AUTHORIZATION_FAILURE_SECONDS = 3.0
ERROR_CODES = {
    "busy", "closed", "connection_timeout", "daemon_unavailable", "exchange_authentication",
    "exchange_busy", "exchange_consumed", "exchange_crypto", "exchange_exhausted",
    "exchange_expired", "exchange_invalid_code", "exchange_protocol", "exchange_timeout",
    "exchange_transport", "handshake_timeout", "identity_timeout",
    "invalid_protocol", "io", "limit_exceeded", "storage_busy", "storage_corrupt",
    "storage_exhausted", "storage_io", "storage_rejected", "storage_timeout",
    "storage_unsafe_path", "storage_unsupported", "target_mismatch", "timeout", "unauthorized",
}
EVENT_FIELDS = {
    "invited": {"event"},
    "paired": {"event", "current"},
    "loaded": {"event"},
    "status": {"event", "instance", "occupancy", "peer_digest", "sessions_created"},
    "status_served": {"event", "sessions_created"},
    "pending": {"event", "operation"},
    "connected": {"event", "peer_kind", "peer_digest", "sessions_created"},
    "busy": {"event"},
    "denied": {"event"},
    "sent": {"event", "kind", "sequence"},
    "received": {"event", "kind", "sequence"},
    "idle": {"event"},
    "revoked": {"event", "generation"},
    "owner_dropped": {"event"},
    "closed": {"event"},
    "inspected": {
        "event", "sessions_created", "debit_count", "generations", "has_session",
        "has_pending", "owner_present",
    },
    "stopped": {"event"},
    "error": {"event", "op", "code"},
}


def digest(path):
    checksum = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            checksum.update(block)
    return checksum.hexdigest()


def source_hashes():
    paths = [
        ROOT / "Cargo.toml",
        ROOT / "Cargo.lock",
        ROOT / "crates/rdx-session/Cargo.toml",
        Path(__file__).resolve(),
        ROOT / "scripts/lan_fixture.py",
    ]
    paths.extend(sorted(path for path in (ROOT / "crates/rdx-session/src").rglob("*") if path.is_file()))
    result = {}
    for path in paths:
        metadata = path.lstat()
        if not stat.S_ISREG(metadata.st_mode):
            raise ValueError(f"source artifact is not a regular file: {path}")
        result[str(path.relative_to(ROOT))] = {"bytes": metadata.st_size, "sha256": digest(path)}
    return result


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate JSON field")
        result[key] = value
    return result


def reject_constant(value):
    raise ValueError(f"non-finite JSON number {value}")


def counter(event, field):
    value = event.get(field)
    if type(value) is not int or value < 0:
        raise ValueError(f"{field} must be a non-negative integer")
    return value


def validate_event(event):
    if not isinstance(event, dict) or not isinstance(event.get("event"), str):
        raise ValueError("session event must be an object with an event name")
    kind = event["event"]
    expected = EVENT_FIELDS.get(kind)
    if expected is None:
        raise ValueError(f"unknown session event {kind}")
    if set(event) != expected:
        raise ValueError(f"{kind} event has unexpected fields")
    if kind == "ready":
        raise AssertionError("ready uses role-specific validation")
    if kind == "paired" and event["current"] is not True:
        raise ValueError("paired event is not current")
    if kind == "status":
        if not isinstance(event["instance"], str) or HEX_64.fullmatch(event["instance"]) is None:
            raise ValueError("status instance is not lowercase 64-character hex")
        if event["occupancy"] not in {"idle", "active"}:
            raise ValueError("status occupancy is outside the closed vocabulary")
        if not isinstance(event["peer_digest"], str) or HEX_64.fullmatch(event["peer_digest"]) is None:
            raise ValueError("status peer digest is not lowercase SHA-256 hex")
        counter(event, "sessions_created")
    elif kind in {"status_served", "connected", "inspected"}:
        counter(event, "sessions_created")
    if kind == "pending" and event["operation"] != "desktop":
        raise ValueError("pending event has an unexpected operation")
    if kind == "connected" and event["peer_kind"] != "lan":
        raise ValueError("connected event has an unexpected peer kind")
    if kind == "connected" and (
        not isinstance(event["peer_digest"], str) or HEX_64.fullmatch(event["peer_digest"]) is None
    ):
        raise ValueError("connected peer digest is not lowercase SHA-256 hex")
    if kind in {"sent", "received"}:
        if event["kind"] not in SIGNAL_KINDS:
            raise ValueError(f"{kind} event has an unexpected signal kind")
        counter(event, "sequence")
    if kind == "revoked":
        counter(event, "generation")
    if kind == "inspected":
        counter(event, "debit_count")
        if (not isinstance(event["generations"], list) or len(event["generations"]) > 16
                or any(type(value) is not int or value < 0 for value in event["generations"])):
            raise ValueError("inspected generations are not a bounded integer list")
        for field in ("has_session", "has_pending", "owner_present"):
            if type(event[field]) is not bool:
                raise ValueError(f"{field} must be a boolean")
    if kind == "error":
        if not isinstance(event["op"], str) or re.fullmatch(r"[a-z_]+", event["op"]) is None:
            raise ValueError("error op is not fixed snake case")
        if event["code"] not in ERROR_CODES:
            raise ValueError("error code is outside the closed vocabulary")


def validate_ready(event, role):
    host_fields = {"event", "role", "pairing_port", "session_port", "key_digest"}
    helper_fields = {"event", "role", "key_digest"}
    if not isinstance(event, dict) or event.get("event") != "ready" or event.get("role") != role:
        raise ValueError(f"{role} did not emit its ready event")
    if set(event) != (host_fields if role == "host" else helper_fields):
        raise ValueError(f"{role} ready event has unexpected fields")
    if not isinstance(event["key_digest"], str) or HEX_64.fullmatch(event["key_digest"]) is None:
        raise ValueError("ready key digest is not lowercase SHA-256 hex")
    if role == "host":
        for field in ("pairing_port", "session_port"):
            if type(event[field]) is not int or not 1 <= event[field] <= 65535:
                raise ValueError(f"host {field} is not a valid port")
        if event["pairing_port"] != event["session_port"]:
            raise ValueError("pairing and remembered sessions must use the same LAN listener")


def evidence_value(value):
    if isinstance(value, dict):
        return {key: evidence_value(item) for key, item in value.items()}
    if isinstance(value, list):
        return [evidence_value(item) for item in value]
    if isinstance(value, str):
        return SECRET_PATTERN.sub("[redacted synthetic code]", value)
    return value


def bounded_text(data, stdout=False):
    rendered = data.decode(errors="replace")
    if stdout:
        lines = []
        for line in rendered.splitlines(keepends=True):
            ending = "\n" if line.endswith("\n") else ""
            body = line[:-1] if ending else line
            if body.startswith(PREFIX.decode()):
                body = "[session event retained in parsed evidence]"
            lines.append(body + ending)
        rendered = "".join(lines)
    rendered = SECRET_PATTERN.sub("[redacted synthetic code]", rendered)
    return {"bytes": len(data), "sha256": hashlib.sha256(data).hexdigest(), "text": rendered}


def save(path, report):
    temporary = path.with_suffix(".next")
    with temporary.open("w", encoding="utf-8") as stream:
        os.chmod(temporary, 0o600)
        json.dump(evidence_value(report), stream, indent=2, allow_nan=False)
        stream.write("\n")
        stream.flush()
        os.fsync(stream.fileno())
    temporary.replace(path)


class Role:
    def __init__(self, binary, role, root, selector, instance=None):
        self.role = role
        self.root = root
        self.argv = [
            str(binary), "--exact", "lan::session::process_tests::session_process_role",
            "--ignored", "--nocapture", "--test-threads=1", "--format=terse",
        ]
        environment = os.environ.copy()
        for name in ("RDX_SESSION_ROLE", "RDX_SESSION_ROOT", "RDX_SESSION_INSTANCE"):
            environment.pop(name, None)
        environment.update(RDX_SESSION_ROLE=role, RDX_SESSION_ROOT=str(root))
        if instance is not None:
            if HEX_64.fullmatch(instance) is None:
                raise ValueError("selected instance is not lowercase 64-character hex")
            environment["RDX_SESSION_INSTANCE"] = instance
        self.process = subprocess.Popen(
            self.argv,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=environment,
            start_new_session=True,
        )
        self.output = {"stdout": bytearray(), "stderr": bytearray()}
        self.pending_line = bytearray()
        self.events = []
        self.cursor = 0
        self.eof = set()
        self.commands = []
        self.cleanup = "pending"
        self.signal_sent = None
        try:
            for name in self.output:
                selector.register(getattr(self.process, name), selectors.EVENT_READ, (self, name))
        except Exception:
            self.stop(selector)
            raise

    def read(self, stream, name, selector, observation):
        data = os.read(stream.fileno(), 8192)
        if not data:
            selector.unregister(stream)
            self.eof.add(name)
            stream.close()
            if name == "stdout" and self.pending_line:
                raise ValueError("unterminated session stdout line")
            return
        if sum(len(value) for value in self.output.values()) + len(data) > OUTPUT_LIMIT:
            raise ValueError("session child combined output exceeded 128 KiB")
        self.output[name].extend(data)
        if SECRET_PATTERN.search(b"".join(bytes(value) for value in self.output.values()).decode(errors="replace")):
            raise ValueError("session child disclosed its synthetic code")
        if name != "stdout":
            return
        self.pending_line.extend(data)
        if len(self.pending_line) > LINE_LIMIT and b"\n" not in self.pending_line:
            raise ValueError("session child emitted an overlong stdout line")
        while b"\n" in self.pending_line:
            line, _, rest = self.pending_line.partition(b"\n")
            self.pending_line = bytearray(rest)
            if len(line) > LINE_LIMIT:
                raise ValueError("session child emitted an overlong stdout line")
            if not line.startswith(PREFIX):
                continue
            event = json.loads(
                line[len(PREFIX):], object_pairs_hook=unique_object, parse_constant=reject_constant,
            )
            if event.get("event") == "ready":
                validate_ready(event, self.role)
            else:
                validate_event(event)
            observation[0] += 1
            event["_observed"] = observation[0]
            self.events.append(event)
            if len(self.events) > EVENT_LIMIT:
                raise ValueError("session child emitted too many events")

    def send(self, command):
        if self.process.poll() is not None or self.process.stdin.closed:
            raise ValueError(f"cannot send {command.get('op')} to exited {self.role}")
        payload = json.dumps(command, separators=(",", ":"), allow_nan=False).encode() + b"\n"
        if len(payload) > 4096:
            raise ValueError("session command exceeded 4096 bytes")
        self.process.stdin.write(payload)
        self.process.stdin.flush()
        self.commands.append(evidence_value(command))

    def close_input(self):
        if not self.process.stdin.closed:
            self.process.stdin.close()

    def reap(self, selector, observation):
        deadline = time.monotonic() + OPERATION_SECONDS
        while self.process.poll() is None or len(self.eof) != 2:
            pump(selector, deadline, observation)
        self.process.wait(timeout=0)
        self.cleanup = "gracefully_exited_and_reaped"

    def stop(self, selector):
        self.close_input()
        if self.process.poll() is None:
            self.process.terminate()
            self.signal_sent = "SIGTERM"
            try:
                self.process.wait(timeout=2)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.signal_sent = "SIGKILL_after_SIGTERM"
                self.process.wait(timeout=2)
            self.cleanup = "terminated_exact_owned_pid_and_reaped"
        else:
            self.process.wait()
            self.cleanup = "exited_and_reaped"
        for name in ("stdout", "stderr"):
            stream = getattr(self.process, name)
            try:
                selector.unregister(stream)
            except (KeyError, ValueError):
                pass
            if not stream.closed:
                stream.close()

    def report(self):
        return {
            "role": self.role,
            "root": str(self.root),
            "argv": self.argv,
            "pid": self.process.pid,
            "exit_code": self.process.returncode,
            "signal_sent": self.signal_sent,
            "commands": self.commands,
            "events": [evidence_value(event) for event in self.events],
            "stdout": bounded_text(bytes(self.output["stdout"]), stdout=True),
            "stderr": bounded_text(bytes(self.output["stderr"])),
            "cleanup": self.cleanup,
        }


class ScratchPool:
    def __init__(self, parent):
        self.parent = parent
        self.roots = []

    def new(self, label):
        path = Path(tempfile.mkdtemp(prefix=f"rdx-lan-session-{label}-", dir=self.parent)).resolve(strict=True)
        if path.parent != self.parent:
            raise ValueError("scratch root did not resolve beneath the selected parent")
        os.chmod(path, 0o700)
        metadata = path.lstat()
        if not (stat.S_ISDIR(metadata.st_mode) and metadata.st_uid == os.geteuid()
                and stat.S_IMODE(metadata.st_mode) == 0o700):
            raise ValueError("scratch root lacks exact private ownership")
        record = {
            "path": str(path), "device": metadata.st_dev, "inode": metadata.st_ino,
            "uid": metadata.st_uid, "mode": stat.S_IMODE(metadata.st_mode), "cleanup": "pending",
        }
        self.roots.append((path, metadata, record))
        return path

    def cleanup_all(self):
        errors = []
        for path, original, record in reversed(self.roots):
            try:
                current = path.lstat()
                if not (stat.S_ISDIR(current.st_mode) and current.st_dev == original.st_dev
                        and current.st_ino == original.st_ino and current.st_uid == os.geteuid()
                        and stat.S_IMODE(current.st_mode) == 0o700):
                    raise ValueError("scratch identity changed; refusing recursive cleanup")
                shutil.rmtree(path)
                record["cleanup"] = "removed_exact_owned_tree"
            except Exception as error:
                record.update(cleanup="failed", cleanup_error=str(error))
                errors.append(str(error))
        return errors

    def report(self):
        return [record for _, _, record in self.roots]


def pump(selector, deadline, observation):
    remaining = min(deadline, observation[1]) - time.monotonic()
    if remaining <= 0:
        raise TimeoutError("session subprocess operation exceeded 30 seconds")
    for key, _ in selector.select(min(remaining, 0.1)):
        role, name = key.data
        role.read(key.fileobj, name, selector, observation)


def wait_event(role, selector, observation, predicate, timeout=OPERATION_SECONDS, permit_errors=False):
    deadline = time.monotonic() + min(timeout, OPERATION_SECONDS)
    while True:
        while role.cursor < len(role.events):
            event = role.events[role.cursor]
            role.cursor += 1
            if predicate(event):
                return event
            if event["event"] == "error" and not permit_errors:
                raise ValueError(f"unexpected {role.role} error for {event['op']}: {event['code']}")
        if role.process.poll() is not None:
            raise ValueError(f"{role.role} exited before required event")
        pump(selector, deadline, observation)


def expect(role, selector, observation, kind):
    return wait_event(role, selector, observation, lambda event: event["event"] == kind)


def expect_error(role, selector, observation, op, codes):
    event = wait_event(
        role, selector, observation,
        lambda item: item["event"] == "error" and item["op"] == op,
        permit_errors=True,
    )
    if event["code"] not in codes:
        raise ValueError(f"{op} returned unexpected error code {event['code']}")
    return event


def expect_unordered(role, selector, observation, predicates, timeout=OPERATION_SECONDS):
    matches = [None] * len(predicates)
    deadline = time.monotonic() + min(timeout, OPERATION_SECONDS)
    while any(event is None for event in matches):
        while role.cursor < len(role.events):
            event = role.events[role.cursor]
            role.cursor += 1
            for index, predicate in enumerate(predicates):
                if matches[index] is None and predicate(event):
                    matches[index] = event
                    break
            else:
                if event["event"] == "error":
                    raise ValueError(f"unexpected {role.role} error for {event['op']}: {event['code']}")
        if any(event is None for event in matches):
            if role.process.poll() is not None:
                raise ValueError(f"{role.role} exited before required unordered events")
            pump(selector, deadline, observation)
    return matches


def inspect(role, selector, observation):
    role.send({"op": "inspect"})
    return expect(role, selector, observation, "inspected")


def start_role(binary, role_name, root, roles, selector, observation, instance=None):
    role = Role(binary, role_name, root, selector, instance)
    roles.append(role)
    ready = expect(role, selector, observation, "ready")
    role.ready = ready
    return role, ready


def stop_role(role, selector, observation):
    if role.cleanup != "pending":
        return
    role.send({"op": "stop"})
    expect(role, selector, observation, "stopped")
    role.close_input()
    role.reap(selector, observation)
    if role.process.returncode != 0:
        raise ValueError(f"{role.role} graceful stop exited {role.process.returncode}")


def paired_roles(binary, pool, roles, selector, observation, label, host_instance=None):
    host_root = pool.new(f"{label}-host")
    helper_root = pool.new(f"{label}-helper")
    host, ready = start_role(binary, "host", host_root, roles, selector, observation, host_instance)
    helper, _ = start_role(binary, "helper", helper_root, roles, selector, observation)
    host.send({"op": "invite", "code": CODE})
    expect(host, selector, observation, "invited")
    helper.send({"op": "pair", "target": f"127.0.0.1:{ready['pairing_port']}", "code": CODE})
    expect(helper, selector, observation, "paired")
    return host, helper, ready, host_root, helper_root


def connect_and_accept(host, helper, target, selector, observation, observed=False):
    helper.send({"op": "connect", "target": target, "observed": observed})
    pending = expect(host, selector, observation, "pending")
    host.send({"op": "accept"})
    host_connected = expect(host, selector, observation, "connected")
    helper_connected = expect(helper, selector, observation, "connected")
    if pending["operation"] != "desktop":
        raise ValueError("host did not observe a desktop intent")
    if host_connected["sessions_created"] != 1 or helper_connected["sessions_created"] != 1:
        raise ValueError("accepted connection did not create exactly one Session per role")
    if host_connected["peer_digest"] != helper.ready["key_digest"]:
        raise ValueError("host Session identity did not match the helper key")
    if helper_connected["peer_digest"] != host.ready["key_digest"]:
        raise ValueError("helper Session identity did not match the host key")
    return host_connected, helper_connected


def status_and_signaling(binary, pool, roles, selector, observation):
    host, helper, ready, _, _ = paired_roles(binary, pool, roles, selector, observation, "traffic")
    target = f"127.0.0.1:{ready['session_port']}"
    initial_host, initial_helper = inspect(host, selector, observation), inspect(helper, selector, observation)
    if initial_host["sessions_created"] != 0 or initial_helper["sessions_created"] != 0:
        raise ValueError("fresh paired roles already report a Session")
    helper.send({"op": "load"})
    expect(helper, selector, observation, "loaded")
    helper.send({"op": "status", "target": target})
    served = expect(host, selector, observation, "status_served")
    status_event = expect(helper, selector, observation, "status")
    if served["sessions_created"] != 0 or status_event["sessions_created"] != 0:
        raise ValueError("status constructed a Session")
    if status_event["occupancy"] != "idle":
        raise ValueError("idle paired host did not report idle")
    if status_event["peer_digest"] != host.ready["key_digest"]:
        raise ValueError("status observation did not match the host key")
    after_status_host, after_status_helper = inspect(host, selector, observation), inspect(helper, selector, observation)
    if after_status_host["sessions_created"] != 0 or after_status_helper["sessions_created"] != 0:
        raise ValueError("status changed a per-role Session counter")
    connect_and_accept(host, helper, target, selector, observation, observed=True)
    # A host runs only `direct` sessions (issue 402), which carry no WebRTC signals, so every
    # synthetic signal is a clipboard chunk of the session's settled `clipboard` feature.
    transcript = [
        (host, helper, "clipboard", 1),
        (helper, host, "clipboard", 2),
        (host, helper, "clipboard", 3),
        (helper, host, "clipboard", 4),
        (host, helper, "clipboard", 5),
        (helper, host, "clipboard", 6),
    ]
    for sender, receiver, kind, sequence in transcript:
        sender.send({"op": "send", "kind": kind, "sequence": sequence})
        sent = expect(sender, selector, observation, "sent")
        receiver.send({"op": "receive"})
        received = expect(receiver, selector, observation, "received")
        if (sent["kind"], sent["sequence"]) != (kind, sequence):
            raise ValueError("send receipt did not identify the enqueued signal")
        if (received["kind"], received["sequence"]) != (kind, sequence):
            raise ValueError("receiver did not observe the ordered signal")
    helper.send({"op": "close"})
    expect(helper, selector, observation, "closed")
    host.send({"op": "receive", "timeout_ms": 5000})
    expect_error(host, selector, observation, "receive", {"closed", "io"})
    if inspect(host, selector, observation)["has_session"] or inspect(helper, selector, observation)["has_session"]:
        raise ValueError("clean close retained a Session")
    return {"status": evidence_value(status_event), "signals": 6}


def admission_decision(binary, pool, roles, selector, observation, decision):
    host, helper, ready, _, _ = paired_roles(binary, pool, roles, selector, observation, decision)
    target = f"127.0.0.1:{ready['session_port']}"
    helper.send({"op": "connect", "target": target})
    expect(host, selector, observation, "pending")
    host.send({"op": decision})
    expect(host, selector, observation, decision if decision == "busy" else "denied")
    if decision == "busy":
        expect_error(helper, selector, observation, "connect", {"busy"})
    else:
        expect_error(helper, selector, observation, "connect", {"io"})
    host_state, helper_state = inspect(host, selector, observation), inspect(helper, selector, observation)
    if (host_state["has_session"] or helper_state["has_session"]
            or host_state["sessions_created"] != 0 or helper_state["sessions_created"] != 0):
        raise ValueError(f"{decision} created a Session")
    if host_state["has_pending"]:
        raise ValueError(f"{decision} left a pending request")
    return {"host": evidence_value(host_state), "helper": evidence_value(helper_state)}


def invalid_generation(binary, pool, roles, selector, observation):
    host, helper, ready, _, _ = paired_roles(binary, pool, roles, selector, observation, "invalid-generation")
    target = f"127.0.0.1:{ready['session_port']}"
    connect_and_accept(host, helper, target, selector, observation)
    helper.send({"op": "revoke", "expected_generation": 1})
    expect_error(helper, selector, observation, "revoke", {"storage_rejected"})
    for sender, receiver, sequence in ((helper, host, 41), (host, helper, 42)):
        sender.send({"op": "send", "kind": "clipboard", "sequence": sequence})
        expect(sender, selector, observation, "sent")
        receiver.send({"op": "receive"})
        event = expect(receiver, selector, observation, "received")
        if event["sequence"] != sequence:
            raise ValueError("invalid generation disrupted the valid Session")
    if not inspect(host, selector, observation)["has_session"] or not inspect(helper, selector, observation)["has_session"]:
        raise ValueError("invalid generation removed the valid Session")
    return {"preserved_bidirectional_session": True}


def authorization_loss(binary, pool, roles, selector, observation, action, side, phase):
    label = f"{action}-{side}-{phase}"
    host, helper, ready, _, _ = paired_roles(binary, pool, roles, selector, observation, label)
    target = f"127.0.0.1:{ready['session_port']}"
    helper.send({"op": "connect", "target": target})
    expect(host, selector, observation, "pending")
    actor = host if side == "host" else helper
    action_started = time.monotonic()
    actor.send({"op": action})
    action_event = "revoked" if action == "revoke" else "owner_dropped"
    if phase == "active":
        raise AssertionError("active authorization loss must connect before acting")
    if actor is helper:
        changed, connection_error = expect_unordered(
            helper, selector, observation,
            [
                lambda event: event["event"] == action_event,
                lambda event: event["event"] == "error" and event["op"] == "connect",
            ],
        )
        if connection_error["code"] not in {"closed", "io", "unauthorized"}:
            raise ValueError(f"connect returned unexpected error code {connection_error['code']}")
    else:
        changed = expect(actor, selector, observation, action_event)
        expect_error(helper, selector, observation, "connect", {"closed", "io", "unauthorized"})
    failure_seconds = time.monotonic() - action_started
    if failure_seconds > AUTHORIZATION_FAILURE_SECONDS:
        raise ValueError(f"{side} {action} pending failure exceeded 3 seconds")
    actor_state = inspect(actor, selector, observation)
    if action == "revoke":
        if changed["generation"] != 1 or 1 not in actor_state["generations"]:
            raise ValueError(f"{side} pending revoke did not persist generation 1")
    retained = inspect(host, selector, observation)
    if not retained["has_pending"] or retained["has_session"] or retained["sessions_created"] != 0:
        raise ValueError(f"{side} {action} did not retain only the invalid pending request")
    host.send({"op": "accept"})
    expect_error(host, selector, observation, "accept", {"closed", "io", "unauthorized"})
    host_state = inspect(host, selector, observation)
    if host_state["has_pending"] or host_state["has_session"] or host_state["sessions_created"] != 0:
        raise ValueError(f"{side} {action} pending admission did not fail closed")
    return {
        "action_event": evidence_value(changed),
        "actor": evidence_value(actor_state),
        "retained_pending": evidence_value(retained),
        "host": evidence_value(host_state),
        "failure_seconds": round(failure_seconds, 3),
    }


def active_authorization_loss(binary, pool, roles, selector, observation, action, side):
    label = f"{action}-{side}-active"
    host, helper, ready, _, _ = paired_roles(binary, pool, roles, selector, observation, label)
    target = f"127.0.0.1:{ready['session_port']}"
    connect_and_accept(host, helper, target, selector, observation)
    actor = host if side == "host" else helper
    observer = helper if side == "host" else host
    action_started = time.monotonic()
    actor.send({"op": action})
    changed = expect(actor, selector, observation, "revoked" if action == "revoke" else "owner_dropped")
    observer.send({"op": "receive", "timeout_ms": 5000})
    expect_error(observer, selector, observation, "receive", {"closed", "io", "unauthorized"})
    failure_seconds = time.monotonic() - action_started
    if failure_seconds > AUTHORIZATION_FAILURE_SECONDS:
        raise ValueError(f"{side} {action} active failure exceeded 3 seconds")
    actor.send({"op": "send", "kind": "clipboard", "sequence": 99})
    expect_error(actor, selector, observation, "send", {"closed", "io", "unauthorized"})
    actor_state = inspect(actor, selector, observation)
    if action == "revoke":
        if changed["generation"] != 1 or 1 not in actor_state["generations"]:
            raise ValueError(f"{side} active revoke did not persist generation 1")
    return {
        "action_event": evidence_value(changed),
        "actor": evidence_value(actor_state),
        "peer_observed_failure": True,
        "failure_seconds": round(failure_seconds, 3),
    }


def saved_reconnect(binary, pool, roles, selector, observation):
    first_instance = "a" * 64
    second_instance = "b" * 64
    host, helper, ready, host_root, _ = paired_roles(
        binary, pool, roles, selector, observation, "reconnect", first_instance,
    )
    before = inspect(host, selector, observation)
    if before["debit_count"] == 0:
        raise ValueError("paired reconnect fixture recorded no pairing debit")
    stop_role(host, selector, observation)
    host2, ready2 = start_role(binary, "host", host_root, roles, selector, observation, second_instance)
    target = f"127.0.0.1:{ready2['session_port']}"
    helper.send({"op": "status", "target": target})
    expect(host2, selector, observation, "status_served")
    status_event = expect(helper, selector, observation, "status")
    if status_event["instance"] != second_instance:
        raise ValueError("saved status did not observe the restarted HostInstance")
    if status_event["peer_digest"] != host2.ready["key_digest"]:
        raise ValueError("restarted status did not match the saved host key")
    connect_and_accept(host2, helper, target, selector, observation, observed=True)
    after = inspect(host2, selector, observation)
    if after["debit_count"] != before["debit_count"]:
        raise ValueError("saved reconnect consumed another pairing debit")
    return {
        "previous_instance": first_instance,
        "current_instance": second_instance,
        "debit_count": after["debit_count"],
    }


def stale_instance(binary, pool, roles, selector, observation):
    first_instance = "c" * 64
    second_instance = "d" * 64
    host, helper, ready, host_root, _ = paired_roles(
        binary, pool, roles, selector, observation, "stale", first_instance,
    )
    first_target = f"127.0.0.1:{ready['session_port']}"
    helper.send({"op": "status", "target": first_target})
    expect(host, selector, observation, "status_served")
    observed = expect(helper, selector, observation, "status")
    if observed["instance"] != first_instance:
        raise ValueError("helper did not save the selected HostInstance")
    if observed["peer_digest"] != host.ready["key_digest"]:
        raise ValueError("stale fixture status did not match the paired host key")
    stop_role(host, selector, observation)
    host2, ready2 = start_role(binary, "host", host_root, roles, selector, observation, second_instance)
    helper.send({"op": "connect", "target": f"127.0.0.1:{ready2['session_port']}", "observed": True})
    expect_error(helper, selector, observation, "connect", {"target_mismatch"})
    expect_error(host2, selector, observation, "admit", {"io"})
    host_state, helper_state = inspect(host2, selector, observation), inspect(helper, selector, observation)
    if host_state["has_pending"] or host_state["has_session"] or host_state["sessions_created"] != 0:
        raise ValueError("stale observed instance reached Desktop admission")
    if helper_state["has_session"] or helper_state["sessions_created"] != 0:
        raise ValueError("stale observed instance created a helper Session")
    return {
        "stale_instance": first_instance,
        "live_instance": second_instance,
        "host": evidence_value(host_state),
        "helper": evidence_value(helper_state),
    }


def scenario(binary, pool, case, operation, checkpoint, run_deadline):
    case["outcome"] = "running"
    checkpoint()
    roles = []
    observation = [0, run_deadline]
    started = time.monotonic()
    with selectors.DefaultSelector() as selector:
        try:
            details = operation(binary, pool, roles, selector, observation)
            case.update(outcome="passed", details=details)
        except Exception as error:
            case.update(outcome="failed", error=str(error), error_type=type(error).__name__)
        finally:
            for role in roles:
                try:
                    if role.cleanup != "pending":
                        continue
                    if case["outcome"] == "passed" and role.process.poll() is None:
                        stop_role(role, selector, observation)
                    else:
                        role.stop(selector)
                except Exception as error:
                    role.cleanup = "cleanup_failed"
                    case.update(outcome="failed", cleanup_error=str(error))
            case["roles"] = [role.report() for role in roles]
            case["elapsed_seconds"] = round(time.monotonic() - started, 3)
            checkpoint()


def parse_args():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--test-binary", type=Path, required=True)
    add_scratch_argument(parser)
    args = parser.parse_args()
    if Path.cwd().resolve() != (ROOT / ".codex").resolve():
        parser.error("run this verifier from the project .codex directory")
    if not args.test_binary.is_absolute():
        parser.error("--test-binary must be an absolute path from Cargo JSON")
    binary = args.test_binary.resolve(strict=True)
    metadata = binary.lstat()
    if not (stat.S_ISREG(metadata.st_mode) and metadata.st_uid == os.geteuid()
            and metadata.st_nlink == 1 and os.access(binary, os.X_OK)):
        parser.error("test binary must be one owned, linked executable regular file")
    return binary, args.scratch_parent


def main():
    binary, scratch_parent = parse_args()
    evidence_parent = ROOT / ".codex/evidence"
    evidence_parent.mkdir(mode=0o700, exist_ok=True)
    evidence = Path(tempfile.mkdtemp(prefix="lan-session-", dir=evidence_parent))
    os.chmod(evidence, 0o700)
    report_path = evidence / "report.json"
    cases = [
        ("status_and_bidirectional_signaling", status_and_signaling),
        ("host_busy_creates_no_session", lambda *args: admission_decision(*args, "busy")),
        ("host_deny_creates_no_session", lambda *args: admission_decision(*args, "deny")),
        ("invalid_generation_preserves_session", invalid_generation),
        ("host_revoke_pending", lambda *args: authorization_loss(*args, "revoke", "host", "pending")),
        ("helper_revoke_pending", lambda *args: authorization_loss(*args, "revoke", "helper", "pending")),
        ("host_revoke_active", lambda *args: active_authorization_loss(*args, "revoke", "host")),
        ("helper_revoke_active", lambda *args: active_authorization_loss(*args, "revoke", "helper")),
        ("host_owner_drop_retains_but_closes_pending", lambda *args: authorization_loss(*args, "drop_owner", "host", "pending")),
        ("helper_owner_drop_aborts_pending_connect", lambda *args: authorization_loss(*args, "drop_owner", "helper", "pending")),
        ("host_owner_drop_active_weak_owner", lambda *args: active_authorization_loss(*args, "drop_owner", "host")),
        ("helper_owner_drop_active_weak_owner", lambda *args: active_authorization_loss(*args, "drop_owner", "helper")),
        ("saved_reconnect", saved_reconnect),
        ("stale_observed_instance", stale_instance),
    ]
    revision = subprocess.run(
        ["git", "rev-parse", "HEAD"], cwd=ROOT, capture_output=True, text=True,
        check=True, timeout=5,
    ).stdout.strip()
    report = {
        "schema_version": 1,
        "result": "running",
        "scope": "paired LAN status and real Session signaling in disposable loopback processes; no installed host, mixed public occupancy, media, external network, or cross-platform coverage beyond the recorded runtime",
        "artifact_provenance": "caller supplied exact Cargo compiler artifact",
        "revision": revision,
        "runtime": runtime_evidence(scratch_parent),
        "binary": {"path": str(binary), "sha256_before": digest(binary)},
        "source_before": source_hashes(),
        "scratch_roots": [],
        "scenarios": [
            {"name": name, "outcome": "not_run", "roles": []}
            for name, _ in cases
        ],
    }
    save(report_path, report)
    pool = ScratchPool(scratch_parent)

    def checkpoint():
        report["scratch_roots"] = pool.report()
        save(report_path, report)

    run_deadline = time.monotonic() + RUN_SECONDS
    try:
        for case, (_, operation) in zip(report["scenarios"], cases):
            if time.monotonic() >= run_deadline:
                raise TimeoutError("LAN Session verification exceeded its 15 minute total bound")
            scenario(binary, pool, case, operation, checkpoint, run_deadline)
            if case["outcome"] != "passed":
                break
        report["result"] = "passed" if all(item["outcome"] == "passed" for item in report["scenarios"]) else "failed"
    except Exception as error:
        report.update(result="failed", error=str(error), error_type=type(error).__name__)
    finally:
        cleanup_errors = pool.cleanup_all()
        report["scratch_roots"] = pool.report()
        if cleanup_errors:
            report["cleanup_errors"] = cleanup_errors
            report["result"] = "failed"
        report["source_after"] = source_hashes()
        report["binary"]["sha256_after"] = digest(binary)
        report["artifacts_unchanged"] = (
            report["source_before"] == report["source_after"]
            and report["binary"]["sha256_before"] == report["binary"]["sha256_after"]
        )
        if not report["artifacts_unchanged"]:
            report["result"] = "failed"
        save(report_path, report)
    print(report_path)
    return 0 if report["result"] == "passed" else 1


if __name__ == "__main__":
    raise SystemExit(main())
