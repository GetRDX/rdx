#!/usr/bin/env python3
"""Run the native LAN discovery probe with bounded retained evidence."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import selectors
import shutil
import signal
import stat
import subprocess
import tempfile
import time


ROOT = Path(__file__).resolve().parents[1]
OUTPUT_LIMIT = 64 * 1024
BUILD_OUTPUT_LIMIT = 2 * 1024 * 1024
WATCHDOG_SECONDS = 75.0
PUBLIC_PORT = 49379


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def unique_object(pairs):
    value = {}
    for key, item in pairs:
        if key in value:
            raise ValueError(f"duplicate JSON field {key}")
        value[key] = item
    return value


def save(path, report):
    temporary = path.with_suffix(".next")
    with temporary.open("x", encoding="utf-8") as stream:
        os.chmod(temporary, 0o600)
        json.dump(report, stream, indent=2)
        stream.write("\n")
    temporary.replace(path)


def command(argv, timeout=5):
    completed = subprocess.run(argv, capture_output=True, timeout=timeout)
    if len(completed.stdout) > OUTPUT_LIMIT or len(completed.stderr) > OUTPUT_LIMIT:
        raise ValueError("command output exceeded limit")
    return {
        "argv": [str(item) for item in argv],
        "exit_code": completed.returncode,
        "stdout": completed.stdout.decode(errors="replace"),
        "stderr": completed.stderr.decode(errors="replace"),
    }


def build_probe():
    argv = [
        "cargo",
        "build",
        "--manifest-path",
        str(ROOT / "Cargo.toml"),
        "--locked",
        "-p",
        "rdx-session",
        "--features",
        "experimental-lan",
        "--example",
        "lan_discovery",
        "--message-format=json-render-diagnostics",
    ]
    environment = os.environ.copy()
    environment.pop("LIBRARY_PATH", None)
    environment.pop("CPATH", None)
    try:
        completed = subprocess.run(
            argv,
            cwd=ROOT / ".codex",
            env=environment,
            capture_output=True,
            timeout=180,
        )
        exit_code = completed.returncode
        raw_stdout = completed.stdout
        raw_stderr = completed.stderr
        error = None
    except subprocess.TimeoutExpired as timeout:
        exit_code = None
        raw_stdout = timeout.stdout or b""
        raw_stderr = timeout.stderr or b""
        error = "Cargo build exceeded 180 seconds"
    stdout = raw_stdout[:BUILD_OUTPUT_LIMIT]
    stderr = raw_stderr[:BUILD_OUTPUT_LIMIT]
    result = {
        "argv": argv,
        "cwd": str(ROOT / ".codex"),
        "exit_code": exit_code,
        "error": error,
        "stdout": stdout.decode(errors="replace"),
        "stderr": stderr.decode(errors="replace"),
        "stdout_bytes": len(raw_stdout),
        "stderr_bytes": len(raw_stderr),
    }
    if len(raw_stdout) > BUILD_OUTPUT_LIMIT or len(raw_stderr) > BUILD_OUTPUT_LIMIT:
        result["error"] = "Cargo build output exceeded limit"
    if exit_code != 0 or result["error"]:
        return result, None
    executable = None
    for line in raw_stdout.splitlines():
        message = json.loads(line, object_pairs_hook=unique_object)
        if (
            message.get("reason") == "compiler-artifact"
            and message.get("target", {}).get("name") == "lan_discovery"
            and message.get("executable")
        ):
            executable = Path(message["executable"]).resolve(strict=True)
    return result, executable


def require_file(path, label):
    resolved = path.expanduser().resolve(strict=True)
    metadata = resolved.stat()
    if not stat.S_ISREG(metadata.st_mode):
        raise ValueError(f"{label} must be a regular file")
    return resolved


def load_config(path):
    resolved = require_file(path, "config")
    metadata = resolved.stat()
    if metadata.st_uid != os.geteuid() or stat.S_IMODE(metadata.st_mode) & 0o077:
        raise ValueError("config must be owned by the current user and private")
    with resolved.open(encoding="utf-8") as stream:
        config = json.load(stream, object_pairs_hook=unique_object)
    if not isinstance(config, dict) or set(config) - {"address", "port"}:
        raise ValueError("config must contain only address and optional port")
    address = config.get("address")
    port = config.get("port", PUBLIC_PORT)
    if not isinstance(address, str) or not address:
        raise ValueError("config address must be a string")
    if type(port) is not int or port != PUBLIC_PORT:
        raise ValueError(f"config port must be {PUBLIC_PORT}")
    return resolved, address, port


def source_hashes():
    paths = [
        ROOT / "Cargo.toml",
        ROOT / "Cargo.lock",
        ROOT / "crates/rdx-session/Cargo.toml",
        ROOT / "crates/rdx-session/examples/lan_discovery.rs",
        ROOT / "crates/rdx-session/src/lib.rs",
        ROOT / "crates/rdx-session/src/listeners.rs",
        Path(__file__).resolve(),
    ]
    paths.extend(sorted((ROOT / "crates/rdx-session/src/lan").rglob("*.rs")))
    return {str(path.relative_to(ROOT)): sha256(path) for path in paths}


def run_probe(argv):
    streams = {"stdout": bytearray(), "stderr": bytearray()}
    result = {
        "pid": None,
        "argv": argv,
        "watchdog": "natural_exit",
        "error": None,
        "reaped": False,
    }
    child = None
    selector = None
    terminated = False
    drain_only = False

    def kill_and_reap():
        result["watchdog"] = "sigkill"
        try:
            child.kill()
        except ProcessLookupError:
            pass
        child.wait(timeout=2)

    def terminate_and_reap():
        nonlocal terminated
        if child.poll() is not None:
            return
        if not terminated:
            result["watchdog"] = "sigterm"
            terminated = True
            try:
                child.send_signal(signal.SIGTERM)
            except ProcessLookupError:
                child.wait(timeout=2)
                return
            try:
                child.wait(timeout=2)
                return
            except subprocess.TimeoutExpired:
                pass
        kill_and_reap()

    try:
        child = subprocess.Popen(
            argv,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            start_new_session=True,
        )
        result["pid"] = child.pid
        selector = selectors.DefaultSelector()
        for name in streams:
            selector.register(getattr(child, name), selectors.EVENT_READ, name)
        deadline = time.monotonic() + WATCHDOG_SECONDS
        while selector.get_map():
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                if child.poll() is None:
                    if not terminated:
                        result["error"] = result["error"] or "watchdog deadline exceeded"
                    terminate_and_reap()
                    drain_only = True
                    deadline = time.monotonic() + 2
                    if not selector.get_map():
                        break
                elif drain_only:
                    if result["error"] is not None:
                        result["error"] += "; pipe drain deadline exceeded"
                    else:
                        result["error"] = "pipe drain deadline exceeded"
                    for key in list(selector.get_map().values()):
                        selector.unregister(key.fileobj)
                        key.fileobj.close()
                    break
                else:
                    drain_only = True
                    deadline = time.monotonic() + 2
            ready = selector.select(min(max(0.0, deadline - time.monotonic()), 0.25))
            for key, _ in ready:
                data = os.read(key.fileobj.fileno(), 8192)
                if not data:
                    selector.unregister(key.fileobj)
                    key.fileobj.close()
                    continue
                target = streams[key.data]
                if len(target) + len(data) > OUTPUT_LIMIT:
                    keep = max(0, OUTPUT_LIMIT - len(target))
                    target.extend(data[:keep])
                    if result["error"] is None:
                        result["error"] = f"probe {key.data} exceeded limit"
                    if not terminated and child.poll() is None:
                        result["watchdog"] = "sigterm"
                        terminated = True
                        try:
                            child.send_signal(signal.SIGTERM)
                        except ProcessLookupError:
                            pass
                        deadline = min(deadline, time.monotonic() + 2)
                    continue
                target.extend(data)
            if child.poll() is not None and not ready:
                continue
        if child.poll() is None:
            wait_budget = max(0.0, deadline - time.monotonic())
            try:
                child.wait(timeout=wait_budget)
            except subprocess.TimeoutExpired:
                if not terminated:
                    result["error"] = result["error"] or "watchdog deadline exceeded"
                terminate_and_reap()
        result["reaped"] = child.poll() is not None
    except BaseException as error:
        result["error"] = result["error"] or f"{type(error).__name__}: {error}"
        if child is not None and child.poll() is None:
            terminate_and_reap()
        result["reaped"] = child is None or child.poll() is not None
    finally:
        if selector is not None:
            for key in list(selector.get_map().values()):
                selector.unregister(key.fileobj)
                key.fileobj.close()
            selector.close()
        if child is not None:
            for name in streams:
                stream = getattr(child, name)
                if stream is not None and not stream.closed:
                    stream.close()
    result["exit_code"] = child.returncode if child is not None else None
    result["streams"] = {key: bytes(value) for key, value in streams.items()}
    return result


def parse_events(stdout):
    events = []
    for line in stdout.splitlines():
        event = json.loads(line, object_pairs_hook=unique_object)
        if not isinstance(event, dict) or event.get("event") not in {"phase", "final"}:
            raise ValueError("probe emitted an invalid event")
        events.append(event)
    if not events or events[-1].get("event") != "final":
        raise ValueError("probe emitted no final event")
    if any(event.get("event") == "final" for event in events[:-1]):
        raise ValueError("probe emitted an early final event")
    expected = [
        "browser_started",
        "store_opened",
        "publication_available",
        "record_available",
        "withdrawn",
        "record_removed",
        "record_remained_absent",
        "publication_available",
        "record_republished",
        "final_withdrawn",
        "final_record_removed",
        "endpoint_rebound",
    ]
    phases = [event.get("phase") for event in events[:-1]]
    if phases != expected:
        raise ValueError(f"unexpected lifecycle phases {phases}")
    report = events[-1].get("report")
    if (
        not isinstance(report, dict)
        or report.get("schema_version") != 1
        or report.get("result") != "passed"
        or report.get("port") != PUBLIC_PORT
        or report.get("scope") != "same_mac_native_lan_discovery"
    ):
        raise ValueError("probe final report did not pass schema 1")
    return events


def cleanup_scratch(path, original):
    current = path.lstat()
    if not (
        stat.S_ISDIR(current.st_mode)
        and current.st_dev == original.st_dev
        and current.st_ino == original.st_ino
        and current.st_uid == original.st_uid == os.geteuid()
        and stat.S_IMODE(current.st_mode) == 0o700
    ):
        raise ValueError("scratch identity changed; refusing cleanup")
    shutil.rmtree(path)
    if path.exists():
        raise ValueError("scratch cleanup did not remove owned root")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--probe", required=True, type=Path)
    parser.add_argument("--config", required=True, type=Path)
    parser.add_argument("--evidence", required=True, type=Path)
    args = parser.parse_args()
    if platform.system() != "Darwin":
        raise SystemExit("LAN discovery verification requires macOS")

    probe = require_file(args.probe, "probe")
    if not os.access(probe, os.X_OK):
        raise SystemExit("probe must be executable")
    config, address, port = load_config(args.config)
    evidence = args.evidence.expanduser().resolve()
    evidence_root = (ROOT / ".codex/evidence").resolve(strict=True)
    if evidence.parent != evidence_root or evidence == evidence_root:
        raise SystemExit("evidence must be a new direct child of .codex/evidence")
    evidence.mkdir(mode=0o700, parents=False, exist_ok=False)
    report_path = evidence / "report.json"
    started = time.monotonic()
    report = {
        "schema_version": 1,
        "result": "running",
        "platform": {"system": platform.system(), "machine": platform.machine()},
        "probe": str(probe),
        "probe_sha256_before": sha256(probe),
        "config": str(config),
        "source_revision": None,
        "source_hashes_before": source_hashes(),
        "build": None,
        "command": None,
        "events": [],
        "cleanup": {"child_reaped": False, "scratch": "not_created"},
        "scope": {
            "covered": "same-Mac native Browser and LanListener publication lifecycle",
            "excluded": "two-device LAN, installed host, TCC, protocol liveness, and desktop sessions",
        },
    }
    scratch = original = None
    try:
        revision = command(["/usr/bin/git", "-C", str(ROOT), "rev-parse", "HEAD"])
        report["source_revision_command"] = revision
        if revision["exit_code"] != 0:
            raise ValueError("could not read source revision")
        report["source_revision"] = revision["stdout"].strip()
        build, built_probe = build_probe()
        report["build"] = build
        if built_probe is None:
            raise ValueError("Cargo did not produce the lan_discovery executable")
        if built_probe != probe:
            raise ValueError("provided probe does not match the Cargo compiler artifact")
        report["source_hashes_after_build"] = source_hashes()
        if report["source_hashes_after_build"] != report["source_hashes_before"]:
            raise ValueError("source changed during Cargo build")
        report["probe_sha256_after_build"] = sha256(probe)
        scratch = Path(
            tempfile.mkdtemp(prefix="rdx-lan-discovery-", dir="/private/tmp")
        ).resolve(strict=True)
        os.chmod(scratch, 0o700)
        original = scratch.stat()
        report["scratch"] = {
            "path": str(scratch),
            "device": original.st_dev,
            "inode": original.st_ino,
            "uid": original.st_uid,
            "mode": stat.S_IMODE(original.st_mode),
        }
        if original.st_uid != os.geteuid() or stat.S_IMODE(original.st_mode) != 0o700:
            raise ValueError("scratch root ownership or mode is invalid")
        argv = [str(probe), str(scratch), address, str(port)]
        report["command"] = {"argv": argv, "state": "not_started"}
        save(report_path, report)
        child_started = time.monotonic()
        child = run_probe(argv)
        streams = child.pop("streams")
        report["command"] = {
            **child,
            "elapsed_seconds": round(time.monotonic() - child_started, 3),
            "stdout": {
                "bytes": len(streams["stdout"]),
                "sha256": hashlib.sha256(streams["stdout"]).hexdigest(),
                "text": streams["stdout"].decode(errors="replace"),
            },
            "stderr": {
                "bytes": len(streams["stderr"]),
                "sha256": hashlib.sha256(streams["stderr"]).hexdigest(),
                "text": streams["stderr"].decode(errors="replace"),
            },
        }
        report["cleanup"]["child_reaped"] = child["reaped"]
        if child["exit_code"] != 0 or child["watchdog"] != "natural_exit" or child["error"]:
            raise ValueError(
                f"probe failed with exit {child['exit_code']}, {child['watchdog']}, {child['error']}"
            )
        report["events"] = parse_events(streams["stdout"].decode())
        after = sha256(probe)
        report["probe_sha256_after"] = after
        if after != report["probe_sha256_after_build"]:
            raise ValueError("probe changed during verification")
        report["result"] = "passed"
    except BaseException as error:
        report["result"] = "failed"
        report["error"] = f"{type(error).__name__}: {error}"
    finally:
        if scratch is not None and original is not None:
            try:
                cleanup_scratch(scratch, original)
                report["cleanup"]["scratch"] = "removed_exact_owned_tree"
            except Exception as error:
                report["cleanup"]["scratch"] = "failed"
                report["cleanup"]["scratch_error"] = str(error)
                report["result"] = "failed"
        try:
            report["probe_sha256_after"] = sha256(probe)
            report["source_hashes_after"] = source_hashes()
            expected_probe = report.get(
                "probe_sha256_after_build", report["probe_sha256_before"]
            )
            if report["probe_sha256_after"] != expected_probe:
                report["result"] = "failed"
                report["error"] = "probe changed during verification"
            if report["source_hashes_after"] != report["source_hashes_before"]:
                report["result"] = "failed"
                report["error"] = "source changed during verification"
        except Exception as error:
            report["result"] = "failed"
            report["hash_error"] = str(error)
        report["elapsed_seconds"] = round(time.monotonic() - started, 3)
        save(report_path, report)
    print(json.dumps({"result": report["result"], "evidence": str(evidence)}))
    raise SystemExit(0 if report["result"] == "passed" else 1)


if __name__ == "__main__":
    main()
