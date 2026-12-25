#!/usr/bin/env python3
"""Verify the experimental durable LAN store through exact test subprocesses."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import selectors
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import time

from lan_fixture import add_scratch_argument, create_linux_acl, linux_acl_snapshot, runtime_evidence


ROOT = Path(__file__).resolve().parents[1]
PREFIX = b"RDX_STORE "
OUTPUT_LIMIT = 65536
PROCESS_SECONDS = 15.0
EVENT_LIMIT = 110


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
            raise ValueError("duplicate event field")
        result[key] = value
    return result


def bounded_text(data, text=None):
    return {
        "bytes": len(data),
        "sha256": hashlib.sha256(data).hexdigest(),
        "text": data.decode(errors="replace") if text is None else text,
    }


def fixture_command(argv):
    completed = subprocess.run(argv, capture_output=True, timeout=5)
    if len(completed.stdout) > OUTPUT_LIMIT or len(completed.stderr) > OUTPUT_LIMIT:
        raise ValueError("fixture command output exceeded the limit")
    return {
        "argv": argv,
        "exit_code": completed.returncode,
        "stdout": bounded_text(completed.stdout),
        "stderr": bounded_text(completed.stderr),
    }


def save(path, report):
    temporary = path.with_suffix(".next")
    with temporary.open("w", encoding="utf-8") as stream:
        os.chmod(temporary, 0o600)
        json.dump(report, stream, indent=2)
        stream.write("\n")
    temporary.replace(path)


def require_bytes(event, name, length):
    value = event.get(name)
    if not isinstance(value, list) or len(value) != length:
        raise ValueError(f"{name} must contain {length} public bytes")
    if any(type(item) is not int or not 0 <= item <= 255 for item in value):
        raise ValueError(f"{name} contains a non-byte value")
    return value


def require_counter(event, name):
    value = event.get(name)
    if type(value) is not int or value < 0:
        raise ValueError(f"{name} must be a non-negative integer")
    return value


def validate_event(event):
    if not isinstance(event, dict):
        raise ValueError("store event must be an object")
    kind = event.get("event")
    if kind not in {"opened", "debit", "error", "phase"}:
        raise ValueError("unknown store event")
    status = event.get("status")
    if kind == "opened":
        if status != "ok":
            raise ValueError("opened event did not report ok")
        require_bytes(event, "public_key", 44)
        require_bytes(event, "instance", 16)
        require_counter(event, "count")
        require_counter(event, "revision")
    elif kind == "debit":
        if not isinstance(status, str) or not status:
            raise ValueError("debit event lacks status")
        require_counter(event, "count")
        require_counter(event, "revision")
    elif kind == "error":
        if not isinstance(status, str) or not status:
            raise ValueError("error event lacks status")
    elif event.get("phase") not in {"before_publish", "after_rename"}:
        raise ValueError("unknown store fault phase")


def evidence_event(event):
    result = dict(event)
    for name in ("public_key", "instance", "operation"):
        value = result.get(name)
        if isinstance(value, list) and all(type(item) is int and 0 <= item <= 255 for item in value):
            result[name] = {
                "length": len(value),
                "sha256": hashlib.sha256(bytes(value)).hexdigest(),
            }
    return result


def evidence_stdout(data):
    lines = []
    for line in data.splitlines(keepends=True):
        ending = "\n" if line.endswith(b"\n") else ""
        content = line[:-1] if ending else line
        if content.startswith(PREFIX):
            raw = content[len(PREFIX):]
            try:
                event = json.loads(raw, object_pairs_hook=unique_object)
                if not isinstance(event, dict):
                    raise ValueError("store event must be an object")
            except (json.JSONDecodeError, ValueError, UnicodeDecodeError) as error:
                placeholder = {
                    "malformed_event": True,
                    "error": type(error).__name__,
                    "bytes": len(raw),
                    "sha256": hashlib.sha256(raw).hexdigest(),
                }
                content = PREFIX + json.dumps(placeholder, separators=(",", ":")).encode()
            else:
                content = PREFIX + json.dumps(evidence_event(event), separators=(",", ":")).encode()
        lines.append(content.decode(errors="replace") + ending)
    return "".join(lines)


class Role:
    def __init__(self, binary, request, selector):
        self.argv = [
            str(binary),
            "--ignored",
            "--exact",
            "lan::store::tests::durable_process_role",
            "--nocapture",
            "--test-threads=1",
            "--format=terse",
        ]
        self.request = request
        self.process = subprocess.Popen(
            self.argv,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            start_new_session=True,
        )
        self.output = {"stdout": bytearray(), "stderr": bytearray()}
        self.pending = bytearray()
        self.events = []
        self.eof = set()
        self.cleanup = "pending"
        self.signal_sent = None
        try:
            for name in self.output:
                selector.register(getattr(self.process, name), selectors.EVENT_READ, (self, name))
            self.process.stdin.write(json.dumps(request, separators=(",", ":")).encode() + b"\n")
            self.process.stdin.flush()
        except Exception:
            if self.process.poll() is None:
                self.process.terminate()
                try:
                    self.process.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    self.process.kill()
                    self.process.wait(timeout=2)
            for name in self.output:
                stream = getattr(self.process, name)
                try:
                    selector.unregister(stream)
                except (KeyError, ValueError):
                    pass
                stream.close()
            self.process.stdin.close()
            raise

    def read(self, stream, name, selector):
        data = os.read(stream.fileno(), 8192)
        if not data:
            selector.unregister(stream)
            self.eof.add(name)
            stream.close()
            if name == "stdout" and self.pending:
                raise ValueError("unterminated child stdout")
            return
        target = self.output[name]
        if len(target) + len(data) > OUTPUT_LIMIT:
            raise ValueError("child output exceeded the limit")
        target.extend(data)
        if name != "stdout":
            return
        self.pending.extend(data)
        while b"\n" in self.pending:
            line, _, rest = self.pending.partition(b"\n")
            self.pending = bytearray(rest)
            if not line.startswith(PREFIX):
                continue
            event = json.loads(line[len(PREFIX):], object_pairs_hook=unique_object)
            validate_event(event)
            self.events.append(event)
            if len(self.events) > EVENT_LIMIT:
                raise ValueError("child emitted too many events")

    def send_release(self):
        if self.process.poll() is not None:
            raise ValueError("cannot release an exited child")
        self.process.stdin.write(b"release\n")
        self.process.stdin.flush()
        self.process.stdin.close()

    def close_input(self):
        if not self.process.stdin.closed:
            self.process.stdin.close()

    def kill_owned(self):
        if self.process.poll() is not None:
            raise ValueError("fault child exited before the owned kill")
        os.kill(self.process.pid, signal.SIGKILL)
        self.signal_sent = "SIGKILL"
        self.close_input()

    def complete(self):
        return self.process.poll() is not None and len(self.eof) == 2

    def reap(self, selector, deadline):
        while not self.complete():
            pump(selector, deadline)
        self.process.wait(timeout=0)
        self.cleanup = "exited_and_reaped"

    def stop(self, selector):
        self.close_input()
        if self.process.poll() is None:
            self.process.terminate()
            self.signal_sent = self.signal_sent or "SIGTERM"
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
            "argv": self.argv,
            "request": self.request,
            "pid": self.process.pid,
            "exit_code": self.process.returncode,
            "signal_sent": self.signal_sent,
            "events": [evidence_event(event) for event in self.events],
            "stdout": bounded_text(bytes(self.output["stdout"]), evidence_stdout(bytes(self.output["stdout"]))),
            "stderr": bounded_text(bytes(self.output["stderr"])),
            "cleanup": self.cleanup,
        }


def pump(selector, deadline):
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise TimeoutError("store subprocess deadline exceeded")
    for key, _ in selector.select(min(remaining, 0.1)):
        role, name = key.data
        role.read(key.fileobj, name, selector)


def wait_for(role, selector, predicate, deadline):
    checked = 0
    while True:
        while checked < len(role.events):
            event = role.events[checked]
            checked += 1
            if predicate(event):
                return event
        if role.complete():
            raise ValueError("child exited before the required event")
        pump(selector, deadline)


def run_role(binary, request, expected, roles, selector, timeout=PROCESS_SECONDS):
    role = Role(binary, request, selector)
    roles.append(role)
    role.close_input()
    deadline = time.monotonic() + timeout
    role.reap(selector, deadline)
    if role.process.returncode != 0:
        raise ValueError(f"store role exited {role.process.returncode}")
    matches = [event for event in role.events if event.get("event") == expected]
    if not matches:
        raise ValueError(f"store role emitted no {expected} event")
    return role, matches[-1]


def opened(events):
    matches = [event for event in events if event.get("event") == "opened"]
    if len(matches) != 1:
        raise ValueError("role must emit exactly one opened event")
    return matches[0]


def assert_rejected(event):
    if event.get("event") != "error":
        raise ValueError("unsafe store fixture was accepted")


def snapshot(root):
    result = {}
    for path in sorted(root.rglob("*")):
        relative = str(path.relative_to(root))
        metadata = path.lstat()
        entry = {
            "kind": stat.S_IFMT(metadata.st_mode),
            "mode": stat.S_IMODE(metadata.st_mode),
            "uid": metadata.st_uid,
            "nlink": metadata.st_nlink,
        }
        if stat.S_ISREG(metadata.st_mode):
            entry.update(size=metadata.st_size, sha256=digest(path))
        elif stat.S_ISLNK(metadata.st_mode):
            entry["link_target_sha256"] = hashlib.sha256(os.readlink(path).encode()).hexdigest()
        result[relative] = entry
    return result


def copy_store(source, destination):
    shutil.copytree(source, destination, dirs_exist_ok=True)
    os.chmod(destination, 0o700)


class ScratchPool:
    def __init__(self, parent):
        self.parent = parent
        self.roots = []

    def new(self, label):
        path = Path(tempfile.mkdtemp(prefix=f"rdx-lan-store-{label}-", dir=self.parent)).resolve(strict=True)
        if path.parent != self.parent:
            raise ValueError("scratch root did not resolve beneath the selected parent")
        os.chmod(path, 0o700)
        metadata = path.lstat()
        if not (stat.S_ISDIR(metadata.st_mode) and metadata.st_uid == os.geteuid()
                and stat.S_IMODE(metadata.st_mode) == 0o700):
            raise ValueError("scratch root lacks exact private ownership")
        record = {
            "path": str(path),
            "device": metadata.st_dev,
            "inode": metadata.st_ino,
            "uid": metadata.st_uid,
            "mode": stat.S_IMODE(metadata.st_mode),
            "cleanup": "pending",
        }
        self.roots.append((path, metadata, record))
        return path

    def cleanup(self):
        errors = []
        for path, original, record in reversed(self.roots):
            try:
                current = path.lstat()
                owned = (
                    stat.S_ISDIR(current.st_mode)
                    and current.st_dev == original.st_dev
                    and current.st_ino == original.st_ino
                    and current.st_uid == os.geteuid()
                )
                if not owned:
                    raise ValueError("scratch identity changed; refusing recursive cleanup")
                shutil.rmtree(path)
                record["cleanup"] = "removed_exact_owned_tree"
            except Exception as error:
                record["cleanup"] = "failed"
                record["cleanup_error"] = str(error)
                errors.append(str(error))
        return errors

    def report(self):
        return [record for _, _, record in self.roots]


def scenario(binary, pool, report, name, operation, checkpoint):
    case = {"name": name, "outcome": "running", "roles": []}
    report["scenarios"].append(case)
    checkpoint()
    roles = []
    started = time.monotonic()
    with selectors.DefaultSelector() as selector:
        try:
            details = operation(binary, pool, roles, selector)
            case.update(outcome="passed", details=details)
        except Exception as error:
            case.update(outcome="failed", error=str(error), error_type=type(error).__name__)
        finally:
            for role in roles:
                try:
                    role.stop(selector)
                except Exception as error:
                    role.cleanup = "cleanup_failed"
                    case.update(outcome="failed", cleanup_error=str(error))
            case["roles"] = [role.report() for role in roles]
            case["elapsed_seconds"] = round(time.monotonic() - started, 3)
            checkpoint()


def identity_race(binary, pool, roles, selector):
    root = pool.new("identity-race")
    pending = []
    deadline = time.monotonic() + PROCESS_SECONDS
    for _ in range(6):
        role = Role(binary, {"root": str(root), "action": "inspect", "timeout_ms": 5000}, selector)
        role.close_input()
        roles.append(role)
        pending.append(role)
    while not all(role.complete() for role in pending):
        pump(selector, deadline)
    for role in pending:
        role.process.wait(timeout=0)
        role.cleanup = "exited_and_reaped"
        if role.process.returncode != 0:
            raise ValueError("first-open child failed")
    observations = [opened(role.events) for role in pending]
    keys = {tuple(require_bytes(event, "public_key", 44)) for event in observations}
    if len(keys) != 1:
        raise ValueError("concurrent first callers observed different identities")
    return {"callers": len(pending), "public_key_sha256": hashlib.sha256(bytes(next(iter(keys)))).hexdigest()}


def lease_contention(binary, pool, roles, selector):
    root = pool.new("lease")
    holder = Role(binary, {"root": str(root), "action": "hold", "timeout_ms": 5000}, selector)
    roles.append(holder)
    deadline = time.monotonic() + PROCESS_SECONDS
    wait_for(holder, selector, lambda event: event.get("event") == "opened", deadline)
    _, denied = run_role(
        binary,
        {"root": str(root), "action": "inspect", "timeout_ms": 150},
        "error",
        roles,
        selector,
    )
    assert_rejected(denied)
    if denied.get("status") != "timeout":
        raise ValueError("lease contention returned an unexpected error status")
    holder.send_release()
    holder.reap(selector, deadline)
    _, reopened = run_role(binary, {"root": str(root), "action": "inspect"}, "opened", roles, selector)
    return {"contention_status": denied["status"], "released_count": reopened["count"]}


def debit_restart(binary, pool, roles, selector):
    root = pool.new("restart")
    _, initial = run_role(binary, {"root": str(root), "action": "inspect"}, "opened", roles, selector)
    role, debit = run_role(binary, {"root": str(root), "action": "debit", "count": 1}, "debit", roles, selector)
    if debit.get("status") != "ok" or debit["count"] != initial["count"] + 1:
        raise ValueError("debit did not advance the durable count")
    _, restarted = run_role(binary, {"root": str(root), "action": "inspect"}, "opened", roles, selector)
    if restarted["count"] != debit["count"] or restarted["revision"] != debit["revision"]:
        raise ValueError("restart did not recover the committed debit")
    if require_bytes(initial, "instance", 16) == require_bytes(restarted, "instance", 16):
        raise ValueError("restart reused a process instance")
    if require_bytes(initial, "public_key", 44) != require_bytes(restarted, "public_key", 44):
        raise ValueError("restart changed the durable identity")
    return {"before": initial["count"], "after": restarted["count"], "debit_events": len([e for e in role.events if e.get("event") == "debit"])}


def budget(binary, pool, roles, selector):
    root = pool.new("budget")
    role, last = run_role(binary, {"root": str(root), "action": "debit", "count": 100}, "debit", roles, selector)
    debits = [event for event in role.events if event.get("event") == "debit"]
    if len(debits) != 100 or any(event.get("status") != "ok" for event in debits):
        raise ValueError("the first 100 durable debits did not succeed")
    _, denied = run_role(binary, {"root": str(root), "action": "debit", "count": 1}, "debit", roles, selector)
    if denied.get("status") != "exhausted" or denied["count"] != 100:
        raise ValueError("a new process reset the durable 100-attempt budget")
    return {"accepted": last["count"], "next_status": denied["status"]}


def killed_fault(binary, pool, roles, selector, phase, expected_delta):
    root = pool.new(f"kill-{phase}")
    _, baseline = run_role(binary, {"root": str(root), "action": "inspect"}, "opened", roles, selector)
    role = Role(binary, {"root": str(root), "action": "debit", "count": 1, "fault": phase}, selector)
    roles.append(role)
    event = wait_for(role, selector, lambda item: item.get("event") == "phase", time.monotonic() + PROCESS_SECONDS)
    if event.get("phase") != phase:
        raise ValueError("fault stopped at the wrong commit boundary")
    role.kill_owned()
    role.reap(selector, time.monotonic() + PROCESS_SECONDS)
    if role.process.returncode != -signal.SIGKILL:
        raise ValueError("fault child did not exit from the exact owned SIGKILL")
    _, recovered = run_role(binary, {"root": str(root), "action": "inspect"}, "opened", roles, selector)
    if recovered["count"] != baseline["count"] + expected_delta:
        raise ValueError("fault recovery returned an unsafe debit count")
    return {"phase": phase, "before": baseline["count"], "after": recovered["count"], "claim": "process kill only; no power-loss claim"}


def flush_retry(binary, pool, roles, selector):
    root = pool.new("flush-retry")
    _, baseline = run_role(binary, {"root": str(root), "action": "inspect"}, "opened", roles, selector)
    role, failed = run_role(
        binary,
        {"root": str(root), "action": "debit", "count": 2, "fault": "fail_after_rename"},
        "debit",
        roles,
        selector,
    )
    debits = [event for event in role.events if event.get("event") == "debit"]
    if not any(event.get("status") == "io" for event in debits):
        raise ValueError("injected post-rename flush failure was not observed")
    _, recovered = run_role(binary, {"root": str(root), "action": "inspect"}, "opened", roles, selector)
    if recovered["count"] < baseline["count"] + 1:
        raise ValueError("retry refunded a debit visible before flush failure")
    if recovered["count"] > baseline["count"] + 2:
        raise ValueError("flush retry charged more than the requested operations")
    return {"before": baseline["count"], "after": recovered["count"], "statuses": [event["status"] for event in debits], "last_status": failed["status"]}


def hostile_fixtures(binary, pool, roles, selector):
    baseline = pool.new("hostile-baseline")
    run_role(binary, {"root": str(baseline), "action": "debit", "count": 1}, "debit", roles, selector)
    original = snapshot(baseline)
    if "identity.json" not in original or "inbound.json" not in original:
        raise ValueError("store layout lacks identity.json or inbound.json")

    def prepare(name):
        fixture = pool.new(name.replace("_", "-"))
        copy_store(baseline, fixture)
        return fixture

    fixtures = []
    fixture_commands = []
    linux_acls = {}
    missing = prepare("missing_identity")
    (missing / "identity.json").unlink()
    fixtures.append(("missing_identity", missing, "corrupt"))
    corrupt = prepare("corrupt_identity")
    corrupt_identity = corrupt / "identity.json"
    corrupt_identity.write_bytes(b"{\"schema\":")
    os.chmod(corrupt_identity, 0o600)
    fixtures.append(("corrupt_identity", corrupt, "corrupt"))
    symlink = prepare("symlink_identity")
    symlink_identity = symlink / "identity.json"
    symlink_identity.unlink()
    symlink_identity.symlink_to(baseline / "identity.json")
    fixtures.append(("symlink", symlink, "io"))
    hardlink = prepare("hardlink_identity")
    hardlink_identity = hardlink / "identity.json"
    hardlink_identity.unlink()
    os.link(hardlink / "inbound.json", hardlink_identity)
    fixtures.append(("hardlink", hardlink, "unsafe_path"))
    fifo = prepare("fifo_identity")
    fifo_identity = fifo / "identity.json"
    fifo_identity.unlink()
    os.mkfifo(fifo_identity, 0o600)
    fixtures.append(("fifo", fifo, "unsafe_path"))
    weak = prepare("weak_mode")
    os.chmod(weak / "identity.json", 0o644)
    fixtures.append(("weak_mode", weak, "unsafe_path"))
    acl = prepare("acl_grant")
    acl_identity = acl / "identity.json"
    if sys.platform == "linux":
        linux_acls["acl_grant"] = create_linux_acl(acl_identity)
        default_acl = prepare("acl_default")
        linux_acls["acl_default"] = create_linux_acl(default_acl, default=True)
        fixtures.append(("acl_default", default_acl, "unsafe_path"))
    else:
        acl_change = fixture_command(["chmod", "+a", "everyone allow read", str(acl_identity)])
        fixture_commands.append(acl_change)
        if acl_change["exit_code"] != 0:
            raise ValueError("could not create the disposable ACL grant fixture")
        acl_before = fixture_command(["ls", "-lde", str(acl_identity)])
        if acl_before["exit_code"] != 0:
            raise ValueError("could not inspect the disposable ACL grant fixture")
        fixture_commands.append(acl_before)
    fixtures.append(("acl_grant", acl, "unsafe_path"))

    outcomes = []
    for name, fixture, expected_status in fixtures:
        before = snapshot(fixture)
        _, rejection = run_role(
            binary,
            {"root": str(fixture), "action": "inspect", "timeout_ms": 500},
            "error",
            roles,
            selector,
        )
        assert_rejected(rejection)
        if rejection.get("status") != expected_status:
            raise ValueError(f"{name} returned {rejection.get('status')}, expected {expected_status}")
        after = snapshot(fixture)
        if after != before:
            raise ValueError(f"rejected {name} fixture changed its metadata or bytes")
        acl_evidence = {}
        if name in linux_acls:
            acl_after = linux_acl_snapshot(
                fixture if name == "acl_default" else fixture / "identity.json",
                default=name == "acl_default",
            )
            if acl_after != linux_acls[name]:
                raise ValueError("rejected Linux ACL fixture changed its ACL or metadata")
            acl_evidence = {"acl_before": linux_acls[name], "acl_after": acl_after}
        elif name == "acl_grant":
            acl_after = fixture_command(["ls", "-lde", str(fixture / "identity.json")])
            if acl_after["exit_code"] != 0 or acl_after["stdout"]["sha256"] != acl_before["stdout"]["sha256"]:
                raise ValueError("rejected ACL fixture changed its ACL")
            fixture_commands.append(acl_after)
        outcomes.append({"fixture": name, "status": rejection["status"], "expected_status": expected_status, **acl_evidence})
    if snapshot(baseline) != original:
        raise ValueError("a rejected hostile fixture changed original store metadata or bytes")
    return {
        "rejections": outcomes,
        "fixture_commands": fixture_commands,
        "acl_fixture_scope": "synthetic disposable identity and private directory with no RDX session authority",
        "original_snapshot_sha256": hashlib.sha256(json.dumps(original, sort_keys=True).encode()).hexdigest(),
    }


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
    evidence = Path(tempfile.mkdtemp(prefix="lan-store-", dir=evidence_root))
    report_path = evidence / "report.json"
    revision = subprocess.run(
        ["git", "rev-parse", "HEAD"], cwd=ROOT, capture_output=True, text=True,
        check=True, timeout=5,
    ).stdout.strip()
    report = {
        "schema_version": 1,
        "result": "running",
        "scope": "experimental durable LAN identity and inbound attempt storage only; no TLS, OPAQUE, pairing approval, public CLI, power-loss, or full LAN session claim",
        "artifact_provenance": "the caller supplies an exact Cargo compiler artifact; this driver hashes it but does not prove which source tree produced it",
        "revision": revision,
        "runtime": runtime_evidence(args.scratch_parent),
        "binary": {"path": str(binary), "sha256_before": digest(binary)},
        "source_sha256_before": source_hashes(),
        "scratch_roots": [],
        "scenarios": [],
    }
    save(report_path, report)
    cases = [
        ("identity_concurrent_first_open", identity_race),
        ("lease_contention_and_release", lease_contention),
        ("debit_survives_restart", debit_restart),
        ("budget_100_cannot_reset", budget),
        ("kill_before_publish_preserves_old", lambda *a: killed_fault(*a, "before_publish", 0)),
        ("kill_after_rename_retains_debit", lambda *a: killed_fault(*a, "after_rename", 1)),
        ("flush_failure_retry_cannot_refund", flush_retry),
        ("hostile_filesystem_rejection", hostile_fixtures),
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
