#!/usr/bin/env python3
"""Verify experimental enrollment between disposable local test processes."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import selectors
import subprocess
import tempfile
import time


ROOT = Path(__file__).resolve().parents[1]
PREFIX = b"RDX_LAN_EVENT "
OUTPUT_LIMIT = 65536
DEADLINE_SECONDS = 30
HOST_CODE = "2345-6789"
WRONG_CODE = "ABCD-EFGH"
SECRET_PATTERN = re.compile(
    "|".join(re.escape(code) for code in (
        HOST_CODE, HOST_CODE.replace("-", ""), WRONG_CODE, WRONG_CODE.replace("-", "")
    )), re.IGNORECASE
)


def digest(path):
    checksum = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            checksum.update(block)
    return checksum.hexdigest()


def source_hashes():
    paths = [ROOT / "Cargo.lock", ROOT / "crates/rdx-session/Cargo.toml",
             ROOT / "crates/rdx-session/src/lib.rs", Path(__file__).resolve()]
    paths.extend(sorted((ROOT / "crates/rdx-session/src/lan").rglob("*.rs")))
    return {str(path.relative_to(ROOT)): digest(path) for path in paths}


def redact(value):
    if isinstance(value, str):
        return SECRET_PATTERN.sub("[redacted synthetic code]", value)
    if isinstance(value, dict):
        return {key: redact(item) for key, item in value.items()}
    if isinstance(value, list):
        return [redact(item) for item in value]
    return value


def save(path, report):
    temporary = path.with_suffix(".next")
    with temporary.open("w") as stream:
        os.chmod(temporary, 0o600)
        json.dump(redact(report), stream, indent=2)
        stream.write("\n")
    temporary.replace(path)


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate event field")
        result[key] = value
    return result


class Role:
    def __init__(self, binary, role, request, selector):
        self.role = role
        self.argv = [str(binary), "--ignored", "--exact",
                     f"lan::tests::process_{role}", "--nocapture", "--test-threads=1",
                     "--format=terse"]
        self.process = subprocess.Popen(self.argv, stdin=subprocess.PIPE,
                                        stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.output = {"stdout": bytearray(), "stderr": bytearray()}
        self.pending_line = bytearray()
        self.events = []
        self.eof = set()
        self.leaked_code = False
        self.cleanup = "pending"
        try:
            for name in self.output:
                selector.register(getattr(self.process, name), selectors.EVENT_READ, (self, name))
            self.process.stdin.write(json.dumps(request).encode() + b"\n")
            self.process.stdin.close()
        except Exception:
            self.stop()
            raise

    def read(self, stream, name, selector):
        data = os.read(stream.fileno(), 8192)
        if not data:
            selector.unregister(stream)
            self.eof.add(name)
            stream.close()
            if name == "stdout" and self.pending_line:
                raise ValueError("unterminated role output")
            return
        output = self.output[name]
        if len(output) + len(data) > OUTPUT_LIMIT:
            raise ValueError("role output exceeded the limit")
        output.extend(data)
        if SECRET_PATTERN.search(output.decode(errors="replace")):
            self.leaked_code = True
        if name != "stdout":
            return
        self.pending_line.extend(data)
        while b"\n" in self.pending_line:
            line, _, rest = self.pending_line.partition(b"\n")
            self.pending_line = bytearray(rest)
            if line.startswith(PREFIX):
                event = json.loads(line[len(PREFIX):], object_pairs_hook=unique_object)
                if not isinstance(event, dict) or event.get("event") not in {"listening", "result"}:
                    raise ValueError("invalid role event")
                self.events.append(event)
                if len(self.events) > 2:
                    raise ValueError("unexpected additional role event")

    def complete(self):
        return self.process.poll() is not None and len(self.eof) == 2

    def stop(self):
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=2)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait(timeout=2)
            self.cleanup = "terminated_owned_child"
        else:
            self.process.wait()
            self.cleanup = "exited_and_reaped"
        for name in ("stdin", "stdout", "stderr"):
            getattr(self.process, name).close()

    def result(self):
        results = [event for event in self.events if event["event"] == "result"]
        if len(results) != 1:
            raise ValueError("role did not produce exactly one result")
        if self.process.returncode != 0 or self.leaked_code:
            raise ValueError("role failed or disclosed its synthetic code")
        return results[0]

    def report(self):
        return {
            "role": self.role, "argv": self.argv, "pid": self.process.pid,
            "exit_code": self.process.returncode, "events": self.events,
            "code_disclosed": self.leaked_code, "cleanup": self.cleanup,
            **{name: data.decode(errors="replace") for name, data in self.output.items()},
        }


def pump(selector, deadline):
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise TimeoutError("local enrollment deadline exceeded")
    for key, _ in selector.select(min(remaining, 0.1)):
        role, name = key.data
        role.read(key.fileobj, name, selector)


def require_public_hex(result, name):
    value = result.get(name)
    if not isinstance(value, str) or re.fullmatch(r"[0-9a-f]{16,128}", value) is None:
        raise ValueError("missing or malformed public enrollment evidence")
    return value


def verify_confirmed(host, client):
    if host.get("outcome") != "confirmed" or client.get("outcome") != "confirmed":
        raise ValueError("correct-code enrollment was not confirmed by both roles")
    for field in ("local_key", "peer_key", "pairing_id", "transaction_id", "host_instance",
                  "context_digest"):
        require_public_hex(host, field)
        require_public_hex(client, field)
    if host["local_key"] == client["local_key"]:
        raise ValueError("roles did not use independent identities")
    if host["local_key"] != client["peer_key"] or client["local_key"] != host["peer_key"]:
        raise ValueError("roles confirmed different peer identities")
    for field in ("pairing_id", "transaction_id", "host_instance", "context_digest"):
        if host[field] != client[field]:
            raise ValueError("roles confirmed different enrollment contexts")


def scenario(binary, name, client_code, result, checkpoint):
    roles = []
    deadline = time.monotonic() + DEADLINE_SECONDS
    started = time.monotonic()
    result.update(name=name, outcome="running", roles=[])
    checkpoint()
    with selectors.DefaultSelector() as selector:
        try:
            host = Role(binary, "host", {"code": HOST_CODE}, selector)
            roles.append(host)
            while not host.events:
                pump(selector, deadline)
                if host.complete():
                    raise ValueError("host exited before listening")
            ready = host.events[0]
            if (ready.get("event") != "listening" or type(ready.get("port")) is not int
                    or not 1 <= ready["port"] <= 65535):
                raise ValueError("host did not report a valid loopback port")
            client = Role(binary, "client", {"port": ready["port"], "code": client_code}, selector)
            roles.append(client)
            while not all(role.complete() for role in roles):
                pump(selector, deadline)
            host_result, client_result = host.result(), client.result()
            if name == "correct_code":
                verify_confirmed(host_result, client_result)
                if ready.get("local_key") != host_result["local_key"]:
                    raise ValueError("host identity changed during enrollment")
            elif (client_result.get("outcome") != "authentication_failed"
                  or client_result.get("error") != "authentication"
                  or host_result.get("outcome") != "authentication_failed"
                  or host_result.get("error") != "transport"):
                raise ValueError("wrong code did not fail OPAQUE confirmation")
            result["outcome"] = "passed"
        except Exception as error:
            result.update(outcome="failed", error=str(error), error_type=type(error).__name__)
            raise
        finally:
            for role in roles:
                try:
                    role.stop()
                except Exception as error:
                    role.cleanup = "failed"
                    result.update(outcome="failed", cleanup_error=str(error))
            result["roles"] = [role.report() for role in roles]
            result["elapsed_seconds"] = round(time.monotonic() - started, 3)
            checkpoint()
        if result["outcome"] != "passed":
            raise RuntimeError("owned role cleanup failed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--test-binary", type=Path, required=True)
    args = parser.parse_args()
    if Path.cwd().resolve() != (ROOT / ".codex").resolve():
        parser.error("run this verifier from the project .codex directory")
    binary = args.test_binary.resolve(strict=True)
    if not binary.is_file() or not os.access(binary, os.X_OK):
        parser.error("test binary must be an executable file")
    evidence = ROOT / ".codex/evidence"
    evidence.mkdir(exist_ok=True)
    run = Path(tempfile.mkdtemp(prefix="lan-pairing-", dir=evidence))
    report_path = run / "report.json"
    revision = subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT,
                              capture_output=True, text=True, check=True, timeout=5).stdout.strip()
    report = {
        "schema_version": 1, "result": "running", "revision": revision,
        "scope": "experimental local enrollment only; no durable pairing or desktop admission",
        "binary": {"path": str(binary), "sha256_before": digest(binary)},
        "source_sha256_before": source_hashes(), "scenarios": [],
    }
    save(report_path, report)
    try:
        for name, code in (("correct_code", HOST_CODE), ("wrong_code", WRONG_CODE)):
            case = {}
            report["scenarios"].append(case)
            scenario(binary, name, code, case, lambda: save(report_path, report))
        report["result"] = "passed"
    except Exception as error:
        report.update(result="failed", error=str(error), error_type=type(error).__name__)
    finally:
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
