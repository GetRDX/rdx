#!/usr/bin/env python3
"""From .codex, run ../scripts/verify_clipboard_worker.py --binary /absolute/rdx-host.

Exercises only worker-owned unique pasteboards. It never accesses the general clipboard.
"""

from __future__ import annotations

import argparse
import ctypes
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import selectors
import subprocess
import sys
import tempfile
import time


ROOT = Path(__file__).resolve().parents[1]
MAX_TEXT = 256 * 1024
MAX_PIPE = MAX_TEXT * 6 + 1024
OUTPUT_LIMIT = 4096
CASE_TIMEOUT = 12
WORKER_LIFETIME_NS = 10_000_000_000


@dataclass(frozen=True)
class Case:
    name: str
    request: bytes
    expected: dict
    input_text_bytes: int | None = None


def clock():
    library = ctypes.CDLL("/usr/lib/libSystem.B.dylib")
    gettime = library.clock_gettime_nsec_np
    gettime.argtypes = [ctypes.c_int]
    gettime.restype = ctypes.c_uint64
    return lambda: gettime(4)


def cases(now):
    def request(text="", deadline=None, **extra):
        value = {
            "deadline_ns": str(now() + WORKER_LIFETIME_NS) if deadline is None else deadline,
            "operation": {"kind": "verify_unique", "text": text},
            **extra,
        }
        return json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode()

    for name, text in (
        ("empty_text", ""),
        ("unicode_text", "RDX\n\u03bb\u6f22\U0001f642\u0000e\u0301\r\n"),
        ("maximum_ascii", "x" * MAX_TEXT),
        ("maximum_unicode", "\U0001f642" * (MAX_TEXT // 4)),
        ("maximum_escaped_text", "\u0000" * MAX_TEXT),
    ):
        size = len(text.encode())
        yield Case(name, request(text), {"kind": "verified", "bytes": size}, size)
    yield Case("too_large_text", request("x" * (MAX_TEXT + 1)), {"kind": "too_large"}, MAX_TEXT + 1)
    yield Case("expired_deadline", request("synthetic", "0"), {"kind": "expired"}, 9)
    for name, deadline in (
        ("leading_zero_deadline", "00"),
        ("signed_deadline", "+1"),
        ("overflow_deadline", "18446744073709551616"),
        ("numeric_deadline", 0),
    ):
        yield Case(name, request(deadline=deadline), {"kind": "failed"})
    yield Case("unknown_request_field", request(unexpected=True), {"kind": "failed"})
    encoded = request().replace(b'"text":""', b'"text":"","unexpected":true')
    yield Case("unknown_operation_field", encoded, {"kind": "failed"})
    for kind in ("read", "request_setup"):
        invalid = json.dumps({
            "deadline_ns": "0",
            "operation": {"kind": kind, "unexpected": True},
        }, separators=(",", ":")).encode()
        yield Case(f"unknown_{kind}_operation_field", invalid, {"kind": "failed"})
    yield Case("malformed_json", b"{", {"kind": "failed"})
    yield Case("empty_pipe", b"", {"kind": "failed"})
    yield Case("invalid_utf8", b"\xff", {"kind": "failed"})
    yield Case("trailing_request", request() + b"{}", {"kind": "failed"})
    yield Case("oversized_pipe", b" " * (MAX_PIPE + 1), {"kind": "failed"})


def supervise(argv, request):
    started = time.monotonic()
    result = {
        "argv": argv,
        "started_unix": time.time(),
        "request_bytes": len(request),
        "request_bytes_sent": 0,
        "stdout_bytes": 0,
        "stderr_bytes": 0,
        "returncode": None,
        "termination": "not_started",
        "child_reaped": False,
        "pipes_closed": False,
    }
    output = bytearray()
    child = None
    pipes = []
    try:
        child = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        result["termination"] = "normal"
        pipes = [child.stdin, child.stdout, child.stderr]
        with selectors.DefaultSelector() as selector:
            for pipe in pipes:
                os.set_blocking(pipe.fileno(), False)
            if request:
                selector.register(child.stdin, selectors.EVENT_WRITE, "stdin")
            else:
                child.stdin.close()
            selector.register(child.stdout, selectors.EVENT_READ, "stdout")
            selector.register(child.stderr, selectors.EVENT_READ, "stderr")
            while selector.get_map():
                remaining = started + CASE_TIMEOUT - time.monotonic()
                if remaining <= 0:
                    result["termination"] = "timeout"
                    break
                for key, _ in selector.select(min(remaining, 0.1)):
                    pipe, name = key.fileobj, key.data
                    try:
                        if name == "stdin":
                            offset = result["request_bytes_sent"]
                            sent = os.write(pipe.fileno(), request[offset:offset + 8192])
                            result["request_bytes_sent"] += sent
                            if result["request_bytes_sent"] == len(request):
                                selector.unregister(pipe)
                                pipe.close()
                        else:
                            chunk = os.read(pipe.fileno(), 8192)
                            if not chunk:
                                selector.unregister(pipe)
                                pipe.close()
                                continue
                            result[name + "_bytes"] += len(chunk)
                            if result[name + "_bytes"] > OUTPUT_LIMIT:
                                result["termination"] = "output_limit"
                                break
                            if name == "stdout":
                                output.extend(chunk)
                    except BlockingIOError:
                        continue
                    except BrokenPipeError:
                        selector.unregister(pipe)
                        pipe.close()
                if result["termination"] != "normal":
                    break
            if result["termination"] == "normal":
                try:
                    child.wait(timeout=max(0, started + CASE_TIMEOUT - time.monotonic()))
                except subprocess.TimeoutExpired:
                    result["termination"] = "timeout"
    except OSError:
        result["termination"] = "process_io_error"
    finally:
        if child is not None:
            if child.poll() is None:
                child.kill()
            try:
                result["returncode"] = child.wait(timeout=2)
                result["child_reaped"] = True
            except subprocess.TimeoutExpired:
                result["termination"] = "reap_timeout"
            for pipe in pipes:
                pipe.close()
            result["pipes_closed"] = all(pipe.closed for pipe in pipes)
        result["duration_ms"] = round((time.monotonic() - started) * 1000, 3)
    return result, bytes(output)


def metadata_reply(raw):
    def unique_fields(pairs):
        fields = {}
        for name, value in pairs:
            if name in fields:
                raise ValueError("duplicate_field")
            fields[name] = value
        return fields

    try:
        reply = json.loads(raw, object_pairs_hook=unique_fields)
    except (ValueError, UnicodeError):
        return None
    if not isinstance(reply, dict):
        return None
    if set(reply) == {"kind"} and reply["kind"] in ("too_large", "expired", "failed"):
        return reply
    if (
        set(reply) == {"kind", "bytes"}
        and reply["kind"] == "verified"
        and type(reply["bytes"]) is int
        and 0 <= reply["bytes"] <= MAX_TEXT
    ):
        return reply
    return None


def verify(binary, source_revision=None):
    os.umask(0o077)
    evidence_root = ROOT / ".codex" / "evidence"
    evidence_root.mkdir(parents=True, exist_ok=True)
    evidence = Path(tempfile.mkdtemp(prefix="clipboard-worker-", dir=evidence_root))
    report = {
        "schema_version": 1,
        "scope": "macos_worker_private_pipe_and_owned_unique_pasteboard",
        "general_clipboard_operations_requested": False,
        "native_cleanup_verification": "releaseGlobally_in_native_verify_unique_source_contract",
        "passed": False,
        "cases": [],
    }
    try:
        digest = hashlib.sha256()
        with binary.open("rb") as executable:
            for chunk in iter(lambda: executable.read(65536), b""):
                digest.update(chunk)
        report["binary_sha256"] = digest.hexdigest()
        report["verifier_sha256"] = hashlib.sha256(Path(__file__).read_bytes()).hexdigest()
        report["revision_origin"] = "provided" if source_revision is not None else "repository"
        report["source_worktree_dirty"] = None
        if source_revision is None:
            source_revision = revision_value(subprocess.run(
                ["git", "-C", str(ROOT), "rev-parse", "HEAD"], capture_output=True, timeout=5, check=True
            ).stdout.decode().strip())
            report["source_worktree_dirty"] = bool(subprocess.run(
                ["git", "-C", str(ROOT), "status", "--porcelain"], capture_output=True, timeout=5, check=True
            ).stdout)
        report["source_revision"] = source_revision
        now = clock()
        for case in cases(now):
            result, raw = supervise([str(binary), "clipboard-worker"], case.request)
            reply = metadata_reply(raw)
            result.update(name=case.name, expected=case.expected, reply=reply, input_text_bytes=case.input_text_bytes)
            result["assertions"] = {
                "expected_metadata_reply": reply == case.expected,
                "exit_zero": result["returncode"] == 0,
                "normal_termination": result["termination"] == "normal",
                "no_stderr": result["stderr_bytes"] == 0,
                "child_reaped": result["child_reaped"],
                "pipes_closed": result["pipes_closed"],
            }
            result["passed"] = all(result["assertions"].values())
            report["cases"].append(result)
            (evidence / "report.json").write_text(json.dumps(report, indent=2) + "\n")
            if not result["child_reaped"]:
                break
        report["passed"] = len(report["cases"]) == 20 and all(case["passed"] for case in report["cases"])
    except (OSError, ValueError, subprocess.SubprocessError, AttributeError, argparse.ArgumentTypeError):
        report["error"] = "verification_setup_failed"
    finally:
        (evidence / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps({"passed": report["passed"], "evidence": str(evidence), "case_count": len(report["cases"])}))
    return 0 if report["passed"] else 1


def revision_value(value):
    if len(value) != 40 or any(character not in "0123456789abcdef" for character in value):
        raise argparse.ArgumentTypeError("source revision must contain exactly 40 lowercase hexadecimal characters")
    return value


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--source-revision", type=revision_value,
                        help="declare the source revision for an externally staged binary; does not verify its provenance")
    args = parser.parse_args()
    if sys.platform != "darwin":
        parser.error("macOS is required")
    if Path.cwd().resolve() != (ROOT / ".codex").resolve():
        parser.error("run from the project's .codex directory")
    if not args.binary.is_absolute() or not args.binary.is_file() or not os.access(args.binary, os.X_OK):
        parser.error("--binary must be an absolute executable file path")
    return verify(args.binary.resolve(), args.source_revision)


if __name__ == "__main__":
    sys.exit(main())
