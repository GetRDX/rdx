#!/usr/bin/env python3
"""Verify durable LAN activation through bounded, disposable test processes."""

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
PREFIX = b"RDX_ACTIVATION "
OUTPUT_LIMIT = 128 * 1024
EVENT_LIMIT = 160
PROCESS_SECONDS = 30.0
CODE = "2345-6789"
SECRET_PATTERN = re.compile(re.escape(CODE) + "|" + re.escape(CODE.replace("-", "")), re.I)
EVENTS = {
    "ready", "invited", "boundary", "fault", "pending", "paired", "handled",
    "inspect", "checked", "revoked", "repair_authorized", "saved", "stopped", "error",
}
BYTE_FIELDS = {"peer_key": 44, "local_key": 44, "public_key": 44, "handle": 16}


def digest(path):
    checksum = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            checksum.update(block)
    return checksum.hexdigest()


def source_hashes():
    paths = [
        ROOT / "Cargo.lock",
        ROOT / "crates/rdx-session/Cargo.toml",
        ROOT / "crates/rdx-session/src/lib.rs",
        Path(__file__).resolve(),
        ROOT / "scripts/lan_fixture.py",
    ]
    paths.extend(sorted((ROOT / "crates/rdx-session/src/lan").rglob("*.rs")))
    return {str(path.relative_to(ROOT)): digest(path) for path in paths}


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate activation event field")
        result[key] = value
    return result


def require_bytes(value, length, label):
    if not isinstance(value, list) or len(value) != length:
        raise ValueError(f"{label} must contain {length} bytes")
    if any(type(item) is not int or not 0 <= item <= 255 for item in value):
        raise ValueError(f"{label} contains a non-byte value")
    return value


def require_digest(event, field):
    value = event.get(field)
    if not isinstance(value, str) or re.fullmatch(r"[0-9a-f]{64}", value) is None:
        raise ValueError(f"{field} must be a SHA-256 digest")
    return value


def require_counter(event, field):
    value = event.get(field)
    if type(value) is not int or value < 0:
        raise ValueError(f"{field} must be a non-negative integer")
    return value


def validate_event(event):
    if not isinstance(event, dict) or event.get("event") not in EVENTS:
        raise ValueError("unknown activation event")
    kind = event["event"]
    exact = {
        "invited": {"event"}, "boundary": {"event", "point"}, "fault": {"event", "point"},
        "pending": {"event", "pending"},
        "saved": {"event", "saved"},
        "paired": {"event", "handle", "receipt_digest", "current"},
        "handled": {"event", "outcome"},
        "inspect": {"event", "revision", "debit_count", "runtime_seconds", "peer_count", "record_count", "state_kinds", "generations"},
        "checked": {"event", "current"}, "revoked": {"event", "generation"},
        "repair_authorized": {"event", "generation"}, "stopped": {"event"},
        "error": {"event", "op", "error"},
    }
    expected = exact.get(kind)
    if expected is not None and set(event) != expected:
        raise ValueError(f"{kind} event has unexpected fields")
    if kind == "ready":
        if event.get("role") not in {"host", "helper"}:
            raise ValueError("ready event has invalid role")
        ready_fields = {"event", "role", "key_digest", "port"} if event["role"] == "host" else {"event", "role", "key_digest"}
        if set(event) != ready_fields:
            raise ValueError("ready event has unexpected fields")
        require_digest(event, "key_digest")
        if event["role"] == "host" and not (type(event.get("port")) is int and 1 <= event["port"] <= 65535):
            raise ValueError("host ready event has invalid port")
    elif kind in {"boundary", "fault"}:
        allowed = {
            "intent_saved", "prepared_saved", "receipt_saved", "host_approved",
            "helper_approved", "activation_dial", "ke3_verified", "intent_before_publish",
            "intent_after_rename", "prepared_before_publish", "prepared_after_rename",
            "host_approval_before_publish", "host_approval_after_rename",
            "helper_approval_before_publish", "helper_approval_after_rename",
            "receipt_ack", "activation_ack",
        }
        if event.get("point") not in allowed:
            raise ValueError("activation boundary has an unknown point")
    elif kind in {"pending", "saved"}:
        field = kind
        entries = event.get(field)
        if not isinstance(entries, list) or len(entries) > 256:
            raise ValueError(f"{field} event has invalid entries")
        if kind == "pending" and len(entries) > 32:
            raise ValueError("pending event exceeds its active-record limit")
        fields = {"handle", "route_hint", "peer_key", "generation"}
        if kind == "saved":
            fields.add("state")
        for index, entry in enumerate(entries):
            if not isinstance(entry, dict) or set(entry) != fields:
                raise ValueError(f"{field} entry has unexpected fields")
            require_bytes(entry.get("handle"), 16, f"{field}[{index}].handle")
            require_bytes(entry.get("peer_key"), 44, f"{field}[{index}].peer_key")
            require_counter(entry, "generation")
            if not isinstance(entry.get("route_hint"), str):
                raise ValueError(f"{field} route hint must be a string")
            if kind == "saved" and entry.get("state") not in {"intent", "receipt", "approved"}:
                raise ValueError("saved entry has invalid state")
    elif kind == "paired":
        require_bytes(event.get("handle"), 16, "paired handle")
        require_digest(event, "receipt_digest")
        if event.get("current") is not True:
            raise ValueError("paired event is not current")
    elif kind == "handled":
        if event.get("outcome") not in {"prepared", "recovered", "approved"}:
            raise ValueError("handled event has invalid outcome")
    elif kind == "inspect":
        for field in ("revision", "debit_count", "runtime_seconds"):
            require_counter(event, field)
        for field in ("peer_count", "record_count"):
            require_counter(event, field)
        if not isinstance(event.get("state_kinds"), list) or not isinstance(event.get("generations"), list):
            raise ValueError("inspect event lacks bounded state summary")
        if (len(event["state_kinds"]) > 256
                or any(item not in {"intent", "receipt", "prepared", "approved"} for item in event["state_kinds"])):
            raise ValueError("inspect state summary is invalid")
        if len(event["generations"]) > 256:
            raise ValueError("inspect generation summary is too large")
        for generation in event["generations"]:
            if type(generation) is not int or generation < 0:
                raise ValueError("inspect generation summary is invalid")
        if len(event["state_kinds"]) != event["record_count"] or len(event["generations"]) != event["peer_count"]:
            raise ValueError("inspect counts do not match their summaries")
    elif kind in {"revoked", "repair_authorized"}:
        require_counter(event, "generation")
    elif kind == "checked" and type(event.get("current")) is not bool:
        raise ValueError("checked event lacks current boolean")
    elif kind == "error":
        if not isinstance(event.get("op"), str) or not isinstance(event.get("error"), str):
            raise ValueError("error event lacks op or fixed category")
        if re.fullmatch(r"[a-z_]+", event["error"]) is None:
            raise ValueError("error event category is not fixed snake case")


def hash_bytes(value):
    return {"length": len(value), "sha256": hashlib.sha256(bytes(value)).hexdigest()}


def evidence_value(value, field=None):
    if field in BYTE_FIELDS and isinstance(value, list):
        require_bytes(value, BYTE_FIELDS[field], field)
        return hash_bytes(value)
    if field == "handles" and isinstance(value, list):
        return [
            {**{key: evidence_value(item, key) for key, item in entry.items()}}
            if isinstance(entry, dict) else hash_bytes(entry)
            for entry in value
        ]
    if field == "code":
        return "[redacted synthetic code]"
    if isinstance(value, dict):
        return {key: evidence_value(item, key) for key, item in value.items()}
    if isinstance(value, list):
        return [evidence_value(item) for item in value]
    if isinstance(value, str):
        return SECRET_PATTERN.sub("[redacted synthetic code]", value)
    return value


def bounded_text(data, activation_stdout=False):
    text = data.decode(errors="replace")
    if activation_stdout:
        lines = []
        for line in text.splitlines(keepends=True):
            ending = "\n" if line.endswith("\n") else ""
            body = line[:-1] if ending else line
            if body.startswith(PREFIX.decode()):
                body = "[activation event retained in parsed evidence]"
            lines.append(body + ending)
        text = "".join(lines)
    text = SECRET_PATTERN.sub("[redacted synthetic code]", text)
    return {"bytes": len(data), "sha256": hashlib.sha256(data).hexdigest(), "text": text}


def save(path, report):
    temporary = path.with_suffix(".next")
    with temporary.open("w", encoding="utf-8") as stream:
        os.chmod(temporary, 0o600)
        json.dump(evidence_value(report), stream, indent=2)
        stream.write("\n")
    temporary.replace(path)


class Role:
    def __init__(self, binary, role, root, selector, fault=None, fault_action=None):
        self.role = role
        self.root = root
        self.argv = [
            str(binary), "--ignored", "--exact",
            "lan::activation::process_tests::activation_process_role",
            "--nocapture", "--test-threads=1", "--format=terse",
        ]
        environment = os.environ.copy()
        environment.pop("RDX_ACTIVATION_FAULT", None)
        environment.pop("RDX_ACTIVATION_FAULT_ACTION", None)
        environment.update(RDX_ACTIVATION_ROLE=role, RDX_ACTIVATION_ROOT=str(root))
        if fault:
            environment["RDX_ACTIVATION_FAULT"] = fault
        if fault_action:
            environment["RDX_ACTIVATION_FAULT_ACTION"] = fault_action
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
        self.eof = set()
        self.cleanup = "pending"
        self.signal_sent = None
        self.event_cursor = 0
        self.commands = []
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
                raise ValueError("unterminated activation stdout")
            return
        target = self.output[name]
        if len(target) + len(data) > OUTPUT_LIMIT:
            raise ValueError("activation child output exceeded the limit")
        target.extend(data)
        if SECRET_PATTERN.search(target.decode(errors="replace")):
            raise ValueError("activation child disclosed its synthetic code")
        if name != "stdout":
            return
        self.pending_line.extend(data)
        while b"\n" in self.pending_line:
            line, _, rest = self.pending_line.partition(b"\n")
            self.pending_line = bytearray(rest)
            if not line.startswith(PREFIX):
                continue
            event = json.loads(line[len(PREFIX):], object_pairs_hook=unique_object)
            validate_event(event)
            observation[0] += 1
            event["_observed"] = observation[0]
            self.events.append(event)
            if len(self.events) > EVENT_LIMIT:
                raise ValueError("activation child emitted too many events")

    def send(self, command):
        if self.process.poll() is not None or self.process.stdin.closed:
            raise ValueError(f"cannot send {command.get('op')} to exited {self.role}")
        payload = json.dumps(command, separators=(",", ":")).encode() + b"\n"
        if len(payload) > 4096:
            raise ValueError("activation command exceeded 4096 bytes")
        self.process.stdin.write(payload)
        self.process.stdin.flush()
        self.commands.append(evidence_value(command))

    def close_input(self):
        if not self.process.stdin.closed:
            self.process.stdin.close()

    def reap(self, selector, observation, timeout=PROCESS_SECONDS):
        deadline = time.monotonic() + timeout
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
            "argv": self.argv,
            "pid": self.process.pid,
            "exit_code": self.process.returncode,
            "signal_sent": self.signal_sent,
            "commands": self.commands,
            "events": [evidence_value(event) for event in self.events],
            "stdout": bounded_text(bytes(self.output["stdout"]), activation_stdout=True),
            "stderr": bounded_text(bytes(self.output["stderr"])),
            "cleanup": self.cleanup,
        }


class ScratchPool:
    def __init__(self, parent):
        self.parent = parent
        self.roots = []

    def new(self, label):
        path = Path(tempfile.mkdtemp(prefix=f"rdx-lan-activation-{label}-", dir=self.parent)).resolve(strict=True)
        if path.parent != self.parent:
            raise ValueError("scratch root did not resolve beneath the selected parent")
        os.chmod(path, 0o700)
        metadata = path.lstat()
        if metadata.st_uid != os.geteuid() or stat.S_IMODE(metadata.st_mode) != 0o700:
            raise ValueError("scratch root lacks exact private ownership")
        record = {
            "path": str(path), "device": metadata.st_dev, "inode": metadata.st_ino,
            "uid": metadata.st_uid, "mode": stat.S_IMODE(metadata.st_mode), "cleanup": "pending",
        }
        self.roots.append((path, metadata, record))
        return path

    def cleanup(self):
        errors = []
        for path, original, record in reversed(self.roots):
            try:
                current = path.lstat()
                if not (stat.S_ISDIR(current.st_mode) and current.st_dev == original.st_dev
                        and current.st_ino == original.st_ino and current.st_uid == os.geteuid()):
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
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise TimeoutError("activation subprocess deadline exceeded")
    for key, _ in selector.select(min(remaining, 0.1)):
        role, name = key.data
        role.read(key.fileobj, name, selector, observation)


def wait_event(role, selector, observation, predicate, timeout=PROCESS_SECONDS):
    deadline = time.monotonic() + timeout
    while True:
        while role.event_cursor < len(role.events):
            event = role.events[role.event_cursor]
            role.event_cursor += 1
            if predicate(event):
                return event
            if event["event"] == "error":
                raise ValueError(f"unexpected {role.role} error for {event.get('op')}: {event.get('error')}")
        if role.process.poll() is not None:
            raise ValueError(f"{role.role} exited before required event")
        pump(selector, deadline, observation)


def expect(role, selector, observation, kind, op=None):
    return wait_event(
        role, selector, observation,
        lambda event: event["event"] == kind and (op is None or event.get("op") == op),
    )


def expect_error(role, selector, observation, op, categories=None):
    event = wait_event(
        role, selector, observation,
        lambda item: item["event"] == "error" and item.get("op") == op,
    )
    if categories is not None and event["error"] not in categories:
        raise ValueError(f"{op} returned unexpected error category {event['error']}")
    return event


def command(role, selector, observation, payload, result):
    role.send(payload)
    return expect(role, selector, observation, result)


def inspect(role, selector, observation):
    role.send({"op": "inspect"})
    return expect(role, selector, observation, "inspect")


def check(role, selector, observation):
    role.send({"op": "check"})
    event = expect(role, selector, observation, "checked")
    return event["current"]


def start_role(binary, role_name, root, roles, selector, observation, fault=None, fault_action=None):
    role = Role(binary, role_name, root, selector, fault, fault_action)
    roles.append(role)
    ready = expect(role, selector, observation, "ready")
    return role, ready


def pending_handle(role, selector, observation):
    role.send({"op": "pending"})
    event = expect(role, selector, observation, "pending")
    if len(event["pending"]) != 1:
        raise ValueError("expected exactly one durable pending activation")
    return event["pending"][0]


def stop_role(role, selector, observation):
    if role.cleanup != "pending":
        return
    role.send({"op": "stop"})
    expect(role, selector, observation, "stopped")
    role.close_input()
    role.reap(selector, observation)
    if role.process.returncode != 0:
        raise ValueError(f"{role.role} graceful stop exited {role.process.returncode}")


def state_count(event, name):
    return event["state_kinds"].count(name)


def identity_key(root, expected_digest):
    path = root / "identity.json"
    metadata = path.lstat()
    if not (stat.S_ISREG(metadata.st_mode) and metadata.st_uid == os.geteuid()
            and metadata.st_nlink == 1 and stat.S_IMODE(metadata.st_mode) == 0o600
            and metadata.st_size <= 1024 * 1024):
        raise ValueError("identity file is not an exact private regular file")
    with path.open("rb") as stream:
        document = json.load(stream, object_pairs_hook=unique_object)
    key = require_bytes(document.get("public_key"), 44, "identity public_key")
    if hashlib.sha256(bytes(key)).hexdigest() != expected_digest:
        raise ValueError("ready key digest does not match durable identity")
    return key


def read_document(path):
    metadata = path.lstat()
    if not (stat.S_ISREG(metadata.st_mode) and metadata.st_uid == os.geteuid()
            and metadata.st_nlink == 1 and metadata.st_size <= 1024 * 1024):
        raise ValueError("role document is not a bounded owned regular file")
    with path.open("rb") as stream:
        return json.load(stream, object_pairs_hook=unique_object)


def write_document(path, document):
    temporary = path.with_name(f".{path.name}.driver-next")
    with temporary.open("w", encoding="utf-8") as stream:
        os.chmod(temporary, 0o600)
        json.dump(document, stream, separators=(",", ":"))
        stream.write("\n")
        stream.flush()
        os.fsync(stream.fileno())
    os.replace(temporary, path)


def copy_root(source, destination):
    for path in source.iterdir():
        target = destination / path.name
        if path.is_file():
            shutil.copy2(path, target)
        elif path.is_dir():
            shutil.copytree(path, target)
        else:
            raise ValueError("migration source contains a non-file entry")


def saved_entry(role, selector, observation, expected_state):
    role.send({"op": "saved"})
    event = expect(role, selector, observation, "saved")
    matches = [entry for entry in event["saved"] if entry["state"] == expected_state]
    if len(matches) != 1:
        raise ValueError(f"expected exactly one saved {expected_state} activation")
    return matches[0]


def assert_boundaries(role, points):
    positions = []
    for point in points:
        matches = [event["_observed"] for event in role.events if event.get("event") == "boundary" and event.get("point") == point]
        if len(matches) != 1:
            raise ValueError(f"{role.role} did not emit exactly one {point} boundary")
        positions.append(matches[0])
    if positions != sorted(positions) or len(set(positions)) != len(positions):
        raise ValueError(f"{role.role} durability boundaries were out of order")


def invite(host, selector, observation, lifetime_ms=None):
    payload = {"op": "invite", "code": CODE}
    if lifetime_ms is not None:
        payload["lifetime_ms"] = lifetime_ms
    return command(host, selector, observation, payload, "invited")


def pair(helper, target, selector, observation):
    helper.send({"op": "pair", "target": target, "code": CODE})
    return expect(helper, selector, observation, "paired")


def resume(helper, handle, target, selector, observation):
    helper.send({"op": "resume", "handle": handle, "target": target})
    return expect(helper, selector, observation, "paired")


def ordinary_pair(binary, pool, roles, selector, observation):
    host, host_ready = start_role(binary, "host", pool.new("ordinary-host"), roles, selector, observation)
    helper, _ = start_role(binary, "helper", pool.new("ordinary-helper"), roles, selector, observation)
    invite(host, selector, observation)
    paired = pair(helper, f"127.0.0.1:{host_ready['port']}", selector, observation)
    host_state = inspect(host, selector, observation)
    helper_state = inspect(helper, selector, observation)
    assert_boundaries(host, ["prepared_saved", "host_approved"])
    assert_boundaries(helper, ["intent_saved", "receipt_saved", "activation_dial", "helper_approved"])
    if not check(host, selector, observation) or not check(helper, selector, observation):
        raise ValueError("ordinary returned approvals were not both current")
    if state_count(host_state, "approved") != 1 or state_count(helper_state, "approved") != 1:
        raise ValueError("ordinary pair did not persist one approval per role")
    return {"receipt_digest": require_digest(paired, "receipt_digest"), "host": evidence_value(host_state), "helper": evidence_value(helper_state)}


def dropped_receipt_ack(binary, pool, roles, selector, observation):
    host_root, helper_root = pool.new("receipt-ack-host"), pool.new("receipt-ack-helper")
    host, ready = start_role(binary, "host", host_root, roles, selector, observation, fault="receipt_ack")
    helper, _ = start_role(binary, "helper", helper_root, roles, selector, observation)
    invite(host, selector, observation)
    helper.send({"op": "pair", "target": f"127.0.0.1:{ready['port']}", "code": CODE})
    expect(host, selector, observation, "fault")
    expect_error(host, selector, observation, "accept", {"io"})
    expect_error(helper, selector, observation, "pair")
    before = inspect(host, selector, observation)
    stop_role(helper, selector, observation)
    restarted, _ = start_role(binary, "helper", helper_root, roles, selector, observation)
    pending = pending_handle(restarted, selector, observation)
    paired = resume(restarted, pending["handle"], f"127.0.0.1:{ready['port']}", selector, observation)
    after = inspect(host, selector, observation)
    if after["debit_count"] != before["debit_count"]:
        raise ValueError("receipt ACK recovery charged another OPAQUE debit")
    if state_count(after, "approved") != 1 or not check(restarted, selector, observation):
        raise ValueError("receipt ACK recovery did not approve")
    return {"receipt_digest": require_digest(paired, "receipt_digest"), "debit_count": after["debit_count"]}


def dropped_activation_ack(binary, pool, roles, selector, observation):
    host_root, helper_root = pool.new("activation-ack-host"), pool.new("activation-ack-helper")
    host, ready = start_role(binary, "host", host_root, roles, selector, observation, fault="activation_ack")
    helper, _ = start_role(binary, "helper", helper_root, roles, selector, observation)
    invite(host, selector, observation)
    helper.send({"op": "pair", "target": f"127.0.0.1:{ready['port']}", "code": CODE})
    expect(host, selector, observation, "fault")
    expect_error(host, selector, observation, "accept", {"io"})
    expect_error(helper, selector, observation, "pair")
    host_before, helper_before = inspect(host, selector, observation), inspect(helper, selector, observation)
    if state_count(host_before, "approved") != 1 or state_count(helper_before, "receipt") != 1:
        raise ValueError("activation ACK loss did not retain host Approved and helper Receipt")
    debit_count = host_before["debit_count"]
    stop_role(host, selector, observation)
    stop_role(helper, selector, observation)
    host2, ready2 = start_role(binary, "host", host_root, roles, selector, observation)
    helper2, _ = start_role(binary, "helper", helper_root, roles, selector, observation)
    pending = pending_handle(helper2, selector, observation)
    paired = resume(helper2, pending["handle"], f"127.0.0.1:{ready2['port']}", selector, observation)
    if inspect(host2, selector, observation)["debit_count"] != debit_count:
        raise ValueError("activation ACK recovery charged another OPAQUE debit")
    if not check(host2, selector, observation) or not check(helper2, selector, observation):
        raise ValueError("activation ACK recovery did not return current approvals")
    return {"receipt_digest": require_digest(paired, "receipt_digest"), "debit_count": debit_count}


def revocation_and_repair(binary, pool, roles, selector, observation):
    host_root, helper_root = pool.new("revocation-host"), pool.new("revocation-helper")
    host, host_ready = start_role(binary, "host", host_root, roles, selector, observation)
    helper, helper_ready = start_role(binary, "helper", helper_root, roles, selector, observation)
    host_key = identity_key(host_root, host_ready["key_digest"])
    helper_key = identity_key(helper_root, helper_ready["key_digest"])
    invite(host, selector, observation)
    first = pair(helper, f"127.0.0.1:{host_ready['port']}", selector, observation)
    first_handle = first["handle"]
    host.send({"op": "revoke", "peer_key": helper_key, "expected_generation": 0})
    host_revoked = expect(host, selector, observation, "revoked")
    if host_revoked["generation"] != 1 or check(host, selector, observation):
        raise ValueError("host revocation did not invalidate its returned approval")
    if not check(helper, selector, observation):
        raise ValueError("host-local revocation incorrectly changed disconnected helper authority")
    helper.send({"op": "revoke", "peer_key": host_key, "expected_generation": 0})
    helper_revoked = expect(helper, selector, observation, "revoked")
    if helper_revoked["generation"] != 1 or check(helper, selector, observation):
        raise ValueError("helper revocation did not invalidate its returned approval")
    helper.send({"op": "resume", "handle": first_handle, "target": f"127.0.0.1:{host_ready['port']}"})
    expect_error(helper, selector, observation, "resume", {"rejected"})
    invite(host, selector, observation)
    helper.send({"op": "pair", "target": f"127.0.0.1:{host_ready['port']}", "code": CODE})
    expect_error(host, selector, observation, "accept", {"rejected"})
    expect_error(helper, selector, observation, "pair", {"transport"})
    host.send({"op": "repair", "peer_key": helper_key, "expected_generation": 1})
    host_repair = expect(host, selector, observation, "repair_authorized")
    helper.send({"op": "repair", "peer_key": host_key, "expected_generation": 1})
    helper_repair = expect(helper, selector, observation, "repair_authorized")
    if host_repair["generation"] != 2 or helper_repair["generation"] != 2:
        raise ValueError("repair did not advance both checked generations")
    invite(host, selector, observation)
    repaired = pair(helper, f"127.0.0.1:{host_ready['port']}", selector, observation)
    if repaired["receipt_digest"] == first["receipt_digest"]:
        raise ValueError("repair reused the revoked receipt")
    if not check(host, selector, observation) or not check(helper, selector, observation):
        raise ValueError("explicit repair did not produce current approvals")
    return {
        "host_key": hash_bytes(host_key), "helper_key": hash_bytes(helper_key),
        "revoked_generation": 1, "repaired_generation": 2,
        "old_receipt_digest": first["receipt_digest"], "new_receipt_digest": repaired["receipt_digest"],
    }


def original_deadline(binary, pool, roles, selector, observation):
    lifetime_ms = 8000
    host_root, helper_root = pool.new("deadline-host"), pool.new("deadline-helper")
    host, ready = start_role(binary, "host", host_root, roles, selector, observation, fault="receipt_ack")
    helper, _ = start_role(binary, "helper", helper_root, roles, selector, observation)
    invite(host, selector, observation, lifetime_ms=lifetime_ms)
    invitation_ready = time.monotonic()
    helper.send({"op": "pair", "target": f"127.0.0.1:{ready['port']}", "code": CODE})
    expect(host, selector, observation, "fault")
    expect_error(host, selector, observation, "accept", {"io"})
    expect_error(helper, selector, observation, "pair")
    if "prepared" not in inspect(host, selector, observation)["state_kinds"]:
        raise ValueError("deadline scenario did not retain Prepared")
    remaining = invitation_ready + lifetime_ms / 1000 + 0.05 - time.monotonic()
    if remaining > 0:
        time.sleep(remaining)
    pending = pending_handle(helper, selector, observation)
    for _ in range(2):
        helper.send({"op": "resume", "handle": pending["handle"], "target": f"127.0.0.1:{ready['port']}"})
        expect_error(host, selector, observation, "accept", {"rejected"})
        expect_error(helper, selector, observation, "resume", {"transport"})

    approved_host, approved_ready = start_role(
        binary, "host", pool.new("approved-expiry-host"), roles, selector, observation,
    )
    approved_helper, _ = start_role(
        binary, "helper", pool.new("approved-expiry-helper"), roles, selector, observation,
    )
    invite(approved_host, selector, observation, lifetime_ms=lifetime_ms)
    approved_invitation_ready = time.monotonic()
    pair(approved_helper, f"127.0.0.1:{approved_ready['port']}", selector, observation)
    remaining = approved_invitation_ready + lifetime_ms / 1000 + 0.05 - time.monotonic()
    if remaining > 0:
        time.sleep(remaining)
    if not check(approved_host, selector, observation) or not check(approved_helper, selector, observation):
        raise ValueError("durable Approved did not survive invitation expiry")
    return {"lifetime_ms": lifetime_ms, "expired_resume_attempts": 2, "approved_current_after_expiry": True}


def migration_role_independence(binary, pool, roles, selector, observation):
    base = pool.new("migration-base")
    host, ready = start_role(binary, "host", base, roles, selector, observation)
    helper, _ = start_role(binary, "helper", base, roles, selector, observation)
    invite(host, selector, observation)
    pair(helper, f"127.0.0.1:{ready['port']}", selector, observation)
    inbound_before = inspect(host, selector, observation)
    if inbound_before["debit_count"] == 0:
        raise ValueError("migration fixture lacks retained budget history")
    stop_role(host, selector, observation)
    stop_role(helper, selector, observation)
    identity_before = digest(base / "identity.json")
    inbound = read_document(base / "inbound.json")
    outbound = read_document(base / "outbound.json")
    legacy_inbound = {
        field: inbound[field]
        for field in (
            "channel", "public_key", "runtime_seconds", "revision", "debits", "latest_operation",
        )
    }
    legacy_inbound["schema"] = 1
    legacy_outbound = {
        "schema": 1,
        "channel": outbound["channel"],
        "public_key": outbound["public_key"],
        "reserved_empty": True,
    }
    fixtures = []
    for label, order in (("host-first", ("host", "helper")), ("helper-first", ("helper", "host"))):
        fixture = pool.new(f"migration-{label}")
        copy_root(base, fixture)
        write_document(fixture / "inbound.json", legacy_inbound)
        write_document(fixture / "outbound.json", legacy_outbound)
        observations = {}
        for role_name in order:
            owner, _ = start_role(binary, role_name, fixture, roles, selector, observation)
            observations[role_name] = inspect(owner, selector, observation)
            stop_role(owner, selector, observation)
        host_state, helper_state = observations["host"], observations["helper"]
        if host_state["revision"] != legacy_inbound["revision"] + 1:
            raise ValueError("inbound migration did not increment revision exactly once")
        if (host_state["runtime_seconds"] != legacy_inbound["runtime_seconds"]
                or host_state["debit_count"] != len(legacy_inbound["debits"])):
            raise ValueError("inbound migration changed runtime or debit history")
        if helper_state["revision"] != 1:
            raise ValueError("outbound schema1 migration did not start at revision 1")
        migrated_inbound = read_document(fixture / "inbound.json")
        if (migrated_inbound.get("debits") != legacy_inbound["debits"]
                or migrated_inbound.get("latest_operation") != legacy_inbound["latest_operation"]):
            raise ValueError("inbound migration changed debit operations or latest operation")
        if digest(fixture / "identity.json") != identity_before:
            raise ValueError("mixed-role migration changed identity bytes")
        fixtures.append({"order": list(order), "host": evidence_value(host_state), "helper": evidence_value(helper_state)})
    return {
        "identity_sha256": identity_before,
        "legacy_revision": legacy_inbound["revision"],
        "legacy_runtime_seconds": legacy_inbound["runtime_seconds"],
        "legacy_debit_count": len(legacy_inbound["debits"]),
        "legacy_debits_sha256": hashlib.sha256(json.dumps(legacy_inbound["debits"], sort_keys=True).encode()).hexdigest(),
        "legacy_latest_operation_sha256": hashlib.sha256(json.dumps(legacy_inbound["latest_operation"]).encode()).hexdigest(),
        "mixed_orders": fixtures,
    }


def publication_fault(binary, pool, roles, selector, observation, fault, expected_role, expect_state):
    host_root, helper_root = pool.new(f"{fault}-host"), pool.new(f"{fault}-helper")
    host_fault = fault if expected_role == "host" else None
    helper_fault = fault if expected_role == "helper" else None
    host, ready = start_role(binary, "host", host_root, roles, selector, observation, fault=host_fault, fault_action="crash")
    helper, _ = start_role(binary, "helper", helper_root, roles, selector, observation, fault=helper_fault, fault_action="crash")
    invite(host, selector, observation)
    helper.send({"op": "pair", "target": f"127.0.0.1:{ready['port']}", "code": CODE})
    fault_role = host if expected_role == "host" else helper
    event = expect(fault_role, selector, observation, "fault")
    if event.get("point") != fault:
        raise ValueError("fault stopped at the wrong publication boundary")
    deadline = time.monotonic() + PROCESS_SECONDS
    while fault_role.process.poll() is None:
        pump(selector, deadline, observation)
    if fault_role.process.wait() != 86:
        raise ValueError("publication crash did not exit at code 86")
    if expected_role == "host":
        expect_error(helper, selector, observation, "pair")
    root = host_root if expected_role == "host" else helper_root
    restarted, restarted_ready = start_role(binary, expected_role, root, roles, selector, observation)
    state = inspect(restarted, selector, observation)
    if expect_state != "empty" and expect_state not in state["state_kinds"]:
        raise ValueError(f"{fault} recovery did not expose {expect_state}")
    if expect_state == "empty" and state["state_kinds"]:
        raise ValueError(f"{fault} recovery unexpectedly retained durable state")
    if expected_role == "helper" and fault.startswith("intent_"):
        expect_error(host, selector, observation, "accept", {"transport"})
        host_state = inspect(host, selector, observation)
        if "prepared" in host_state["state_kinds"] or "approved" in host_state["state_kinds"]:
            raise ValueError("failed intent publication reached host durable authority")
    details = {"fault": fault, "retained_state": expect_state, "claim": "process crash only; no power-loss claim"}
    if expected_role == "host" and expect_state == "prepared":
        helper.send({"op": "pending"})
        pending = expect(helper, selector, observation, "pending")
        if pending["pending"]:
            handle = pending["pending"][0]["handle"]
            helper.send({"op": "resume", "handle": handle, "target": f"127.0.0.1:{restarted_ready['port']}"})
            expect_error(restarted, selector, observation, "accept", {"rejected"})
            expect_error(helper, selector, observation, "resume", {"transport"})
    if expected_role == "host" and expect_state == "approved":
        pending = pending_handle(helper, selector, observation)
        resume(helper, pending["handle"], f"127.0.0.1:{restarted_ready['port']}", selector, observation)
        if not check(restarted, selector, observation) or not check(helper, selector, observation):
            raise ValueError("committed host Approved did not resume after restart")
    if expected_role == "helper" and expect_state in {"receipt", "approved"}:
        saved = saved_entry(restarted, selector, observation, expect_state)
        resume(restarted, saved["handle"], f"127.0.0.1:{ready['port']}", selector, observation)
        if not check(host, selector, observation) or not check(restarted, selector, observation):
            raise ValueError("helper approval publication recovery did not converge")
    return details


def role_independence(binary, pool, roles, selector, observation):
    root = pool.new("role-independence")
    host, ready = start_role(binary, "host", root, roles, selector, observation)
    baseline = inspect(host, selector, observation)
    helper, _ = start_role(binary, "helper", root, roles, selector, observation)
    helper_state = inspect(helper, selector, observation)
    after = inspect(host, selector, observation)
    for field in ("revision", "debit_count", "runtime_seconds"):
        if after[field] != baseline[field]:
            raise ValueError(f"helper open changed host {field}")
    second = Role(binary, "host", root, selector)
    roles.append(second)
    expect_error(second, selector, observation, "open", {"timeout"})
    return {"port": ready["port"], "host": evidence_value(after), "helper": evidence_value(helper_state)}


def scenario(binary, pool, report, name, operation, checkpoint):
    case = {"name": name, "outcome": "running", "roles": []}
    report["scenarios"].append(case)
    checkpoint()
    roles = []
    observation = [0]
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--test-binary", type=Path, required=True)
    add_scratch_argument(parser)
    args = parser.parse_args()
    if Path.cwd().resolve() != (ROOT / ".codex").resolve():
        parser.error("run this verifier from the project .codex directory")
    binary = args.test_binary.resolve(strict=True)
    if not binary.is_file() or not os.access(binary, os.X_OK):
        parser.error("test binary must be an executable file")
    evidence_root = ROOT / ".codex/evidence"
    evidence_root.mkdir(exist_ok=True)
    evidence = Path(tempfile.mkdtemp(prefix="lan-activation-", dir=evidence_root))
    report_path = evidence / "report.json"
    revision = subprocess.run(
        ["git", "rev-parse", "HEAD"], cwd=ROOT, capture_output=True, text=True, check=True, timeout=5,
    ).stdout.strip()
    report = {
        "schema_version": 1,
        "result": "running",
        "scope": "experimental durable LAN activation in disposable loopback test processes; no installed host, desktop admission, SSH, power-loss, or cross-platform coverage beyond the recorded runtime",
        "artifact_provenance": "the caller supplies the exact Cargo compiler artifact; this driver hashes it before and after",
        "revision": revision,
        "runtime": runtime_evidence(args.scratch_parent),
        "binary": {"path": str(binary), "sha256_before": digest(binary)},
        "source_sha256_before": source_hashes(),
        "scratch_roots": [],
        "scenarios": [],
    }
    save(report_path, report)
    cases = [
        ("ordinary_pair", ordinary_pair),
        ("lost_receipt_ack_helper_restart", dropped_receipt_ack),
        ("lost_activation_ack_both_restart", dropped_activation_ack),
        ("revocation_and_expected_generation_repair", revocation_and_repair),
        ("original_deadline_and_approved_expiry", original_deadline),
        ("intent_before_publish", lambda *a: publication_fault(*a, "intent_before_publish", "helper", "empty")),
        ("intent_after_rename", lambda *a: publication_fault(*a, "intent_after_rename", "helper", "intent")),
        ("prepared_before_publish", lambda *a: publication_fault(*a, "prepared_before_publish", "host", "empty")),
        ("prepared_after_rename_host_restart", lambda *a: publication_fault(*a, "prepared_after_rename", "host", "prepared")),
        ("host_approval_before_publish", lambda *a: publication_fault(*a, "host_approval_before_publish", "host", "prepared")),
        ("host_approval_after_rename", lambda *a: publication_fault(*a, "host_approval_after_rename", "host", "approved")),
        ("helper_approval_before_publish", lambda *a: publication_fault(*a, "helper_approval_before_publish", "helper", "receipt")),
        ("helper_approval_after_rename", lambda *a: publication_fault(*a, "helper_approval_after_rename", "helper", "approved")),
        ("role_independence", role_independence),
        ("migration_mixed_role_orders", migration_role_independence),
    ]
    pool = ScratchPool(args.scratch_parent)

    def checkpoint():
        report["scratch_roots"] = pool.report()
        save(report_path, report)

    try:
        for name, operation in cases:
            scenario(binary, pool, report, name, operation, checkpoint)
        report["result"] = "passed" if all(case["outcome"] == "passed" for case in report["scenarios"]) else "failed"
    except Exception as error:
        report.update(result="failed", error=str(error), error_type=type(error).__name__)
    finally:
        cleanup_errors = pool.cleanup()
        report["scratch_roots"] = pool.report()
        if cleanup_errors:
            report["cleanup_errors"] = cleanup_errors
            report["result"] = "failed"
        report["source_sha256_after"] = source_hashes()
        report["binary"]["sha256_after"] = digest(binary)
        report["artifacts_unchanged"] = (
            report["source_sha256_before"] == report["source_sha256_after"]
            and report["binary"]["sha256_before"] == report["binary"]["sha256_after"]
        )
        if not report["artifacts_unchanged"]:
            report["result"] = "failed"
        save(report_path, report)
    print(report_path)
    return 0 if report["result"] == "passed" else 1


if __name__ == "__main__":
    raise SystemExit(main())
