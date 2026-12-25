#!/usr/bin/env python3
"""Verify native component acquisition against a staged local native fixture."""

import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import signal
import socketserver
import stat
import subprocess
import sys
import tempfile
import threading
import time
import uuid

from stage_component_fixture import project_codex, sha256, tree_hash


MAX_OUTPUT = 1024 * 1024


def require(value, code):
    if not value:
        raise RuntimeError(code)


def object_json(path):
    value = json.loads(path.read_text())
    require(type(value) is dict, "json_object_required")
    return value


class Server:
    def __init__(self, port, archives):
        self.archives = archives
        self.mode = "online"
        self.requests = []
        self.lock = threading.Lock()
        self.active_handlers = 0
        owner = self

        class Handler(BaseHTTPRequestHandler):
            def handle(self):
                with owner.lock:
                    owner.active_handlers += 1
                try:
                    super().handle()
                finally:
                    with owner.lock:
                        owner.active_handlers -= 1

            def do_GET(self):
                self.connection.settimeout(5)
                with owner.lock:
                    owner.requests.append({"method": "GET", "path": self.path, "mode": owner.mode})
                component = {"/host.app.tar.gz": "host"}.get(self.path)
                if component not in owner.archives or owner.mode == "offline":
                    self.send_error(404 if component not in owner.archives else 503)
                    return
                body = owner.archives[component].read_bytes()
                self.send_response(200)
                self.send_header("Content-Type", "application/gzip")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                end = max(1, len(body) // 2) if owner.mode == "interrupted" else len(body)
                for offset in range(0, end, 65536):
                    self.wfile.write(body[offset:min(offset + 65536, end)])
                    self.wfile.flush()
                    if owner.mode == "slow":
                        time.sleep(0.02)
                if owner.mode == "interrupted":
                    self.close_connection = True
                    self.connection.shutdown(2)
                    self.connection.close()

            def log_message(self, *_):
                pass

        class Http(ThreadingHTTPServer):
            daemon_threads = True
            block_on_close = False

            def server_bind(self):
                socketserver.TCPServer.server_bind(self)
                self.server_name, self.server_port = self.server_address
        self.http = Http(("127.0.0.1", port), Handler)
        self.thread = threading.Thread(target=self.http.serve_forever, daemon=True)

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *_):
        self.http.shutdown()
        self.http.server_close()
        self.thread.join(5)
        require(not self.thread.is_alive(), "fixture_server_remained")
        deadline = time.monotonic() + 6
        while time.monotonic() < deadline:
            with self.lock:
                if self.active_handlers == 0:
                    return
            time.sleep(0.05)
        raise RuntimeError("fixture_request_handler_remained")


def bounded(argv, timeout=90):
    with tempfile.TemporaryFile() as stdout, tempfile.TemporaryFile() as stderr:
        process = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=stdout, stderr=stderr,
                                   start_new_session=True, env={**os.environ, "LC_ALL": "C"})
        failure = None
        deadline = time.monotonic() + timeout
        while process.poll() is None:
            if stdout.seek(0, os.SEEK_END) + stderr.seek(0, os.SEEK_END) > MAX_OUTPUT:
                failure = "output_limit"
                break
            if time.monotonic() >= deadline:
                failure = "deadline"
                break
            time.sleep(0.05)
        if process.poll() is None:
            os.killpg(process.pid, signal.SIGTERM)
            try:
                process.wait(3)
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait(3)
        try:
            os.killpg(process.pid, 0)
        except ProcessLookupError:
            group_absent = True
        else:
            failure = failure or "owned_process_group_remained"
            group_absent = False
            try:
                os.killpg(process.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            deadline = time.monotonic() + 3
            while time.monotonic() < deadline:
                try:
                    os.killpg(process.pid, 0)
                except ProcessLookupError:
                    group_absent = True
                    break
                time.sleep(0.05)
            if not group_absent:
                try:
                    os.killpg(process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                deadline = time.monotonic() + 3
                while time.monotonic() < deadline:
                    try:
                        os.killpg(process.pid, 0)
                    except ProcessLookupError:
                        group_absent = True
                        break
                    time.sleep(0.05)
                if not group_absent:
                    failure = "owned_process_group_cleanup_unconfirmed"
        stdout.seek(0); stderr.seek(0)
        result = subprocess.CompletedProcess(argv, process.returncode, stdout.read(MAX_OUTPUT + 1),
                                             stderr.read(MAX_OUTPUT + 1))
        result.failure = failure
        result.cleanup_confirmed = group_absent
        return result


class Evidence:
    def __init__(self, directory, receipt):
        self.directory = directory
        self.report = {"schemaVersion": 1, "result": "running", "stageReceiptSha256": sha256(receipt),
                       "phases": [], "requests": [], "cleanup": "pending",
                       "limitations": ["Loopback HTTP does not prove production HTTPS distribution.",
                                       "Development fixtures fail Gatekeeper and have no stapled ticket."]}
        self.save()

    def save(self):
        temporary = self.directory / "report.next.json"
        temporary.write_text(json.dumps(self.report, indent=2) + "\n")
        os.replace(temporary, self.directory / "report.json")

    def phase(self, name, result, expected):
        stdout_name, stderr_name = f"{name}.stdout", f"{name}.stderr"
        (self.directory / stdout_name).write_bytes(result.stdout)
        (self.directory / stderr_name).write_bytes(result.stderr)
        try:
            value = json.loads(result.stdout) if result.stdout else None
        except json.JSONDecodeError:
            value = None
        self.report["phases"].append({"name": name, "exitCode": result.returncode, "result": value,
                                      "stdout": stdout_name, "stderr": stderr_name,
                                      "failure": result.failure,
                                      "cleanupConfirmed": result.cleanup_confirmed})
        self.save()
        require(result.failure is None and result.cleanup_confirmed
                and len(result.stdout) + len(result.stderr) <= MAX_OUTPUT
                and result.returncode == expected[0] and value == expected[1], f"unexpected_result:{name}")
        return value

    def killed_phase(self, name, result):
        stdout_name, stderr_name = f"{name}.stdout", f"{name}.stderr"
        (self.directory / stdout_name).write_bytes(result.stdout)
        (self.directory / stderr_name).write_bytes(result.stderr)
        self.report["phases"].append({"name": name, "exitCode": result.returncode,
                                      "result": "driver_process_group_killed_during_download",
                                      "stdout": stdout_name, "stderr": stderr_name,
                                      "failure": result.failure,
                                      "cleanupConfirmed": result.cleanup_confirmed})
        self.save()
        require(result.failure is None and result.cleanup_confirmed
                and len(result.stdout) + len(result.stderr) <= MAX_OUTPUT, "killed_driver_cleanup_unconfirmed")


def kill_during_download(binary, component, server, timeout=20):
    with tempfile.TemporaryFile() as stdout, tempfile.TemporaryFile() as stderr:
        with server.lock:
            request_count = len(server.requests)
        process = subprocess.Popen([str(binary), component], stdin=subprocess.DEVNULL,
                                   stdout=stdout, stderr=stderr, start_new_session=True,
                                   env={**os.environ, "LC_ALL": "C"})
        failure = None
        started = False
        try:
            deadline = time.monotonic() + timeout
            while time.monotonic() < deadline:
                with server.lock:
                    started = len(server.requests) > request_count
                if started:
                    break
                if process.poll() is not None:
                    failure = "driver_exited_before_download_kill"
                    break
                if os.fstat(stdout.fileno()).st_size + os.fstat(stderr.fileno()).st_size > MAX_OUTPUT:
                    failure = "output_limit"
                    break
                time.sleep(0.02)
            if not started:
                failure = failure or "download_did_not_start"
        finally:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            process.wait(5)
        deadline = time.monotonic() + 3
        group_absent = False
        while time.monotonic() < deadline:
            try:
                os.killpg(process.pid, 0)
            except ProcessLookupError:
                group_absent = True
                break
            time.sleep(0.05)
        stdout.seek(0)
        stderr.seek(0)
        result = subprocess.CompletedProcess([str(binary), component], process.returncode,
                                             stdout.read(MAX_OUTPUT + 1), stderr.read(MAX_OUTPUT + 1))
        result.cleanup_confirmed = group_absent
        result.failure = failure if group_absent else "owned_process_group_remained"
        return result


def expected_ok(component, outcome, source, tree):
    return {"schema_version": 1, "ok": True, "component": component, "outcome": outcome,
            "archive_source": source, "tree_sha256": tree}


def expected_error(component, error):
    return {"schema_version": 1, "ok": False, "component": component, "error": error}


def retain(path, retained, name):
    require(path.exists() and not path.is_symlink(), "fixture_destination_missing")
    target = retained / name
    os.rename(path, target)
    return target


def verify(stage):
    stage = stage.absolute()
    evidence_root = (project_codex() / "evidence").resolve(strict=True)
    require(stage.resolve(strict=True) == stage and stage.parent == evidence_root
            and stage.name.startswith("component-fixture-"), "invalid_fixture_stage")
    receipt_path = stage / "receipt.json"
    receipt, catalog = object_json(receipt_path), object_json(stage / "catalog.json")
    require(receipt.get("result") == "staged" and receipt.get("catalogSha256") == sha256(stage / "catalog.json"),
            "invalid_fixture_receipt")
    require(catalog.get("schema_version") == 1, "unsupported_fixture_schema")
    components = ("host",)
    primary = "host"
    binary = Path(receipt["binary"])
    require(binary.resolve(strict=True) == binary and sha256(binary) == receipt["binarySha256"]
            and stat.S_IMODE(binary.stat().st_mode) & 0o111, "fixture_binary_changed")
    isolated, cache = Path(catalog["isolated_root"]), Path(catalog["cache_root"])
    require(isolated == stage / "isolated" and cache == isolated / "cache", "fixture_roots_changed")
    evidence_dir = stage / f"verification-{uuid.uuid4().hex}"
    evidence_dir.mkdir(mode=0o700)
    evidence = Evidence(evidence_dir, receipt_path)
    retained = evidence_dir / "retained"
    retained.mkdir(mode=0o700)
    entries = {item["component"]: item for item in catalog["artifacts"]}
    archives = {name: Path(receipt["archives"][name]["path"]) for name in components}
    require(set(entries) == set(components), "unexpected_fixture_components")
    for name, item in entries.items():
        require(sha256(archives[name]) == item["archive_sha256"], "fixture_archive_changed")
    destinations = {name: isolated / item["app_name"] for name, item in entries.items()}
    require(all(not path.exists() for path in destinations.values()), "fixture_destination_not_absent")
    source_before = {name: tree_hash(Path(receipt["sourceApps"][name]), entries[name]["app_name"])
                     for name in components}
    require(source_before == receipt["sourceTreeSha256"], "source_bundle_changed_before_verification")

    def invoke(name, component, expected):
        return evidence.phase(name, bounded([str(binary), component]), expected)

    server = None
    try:
        with Server(receipt["port"], archives) as server:
            for component in components:
                item = entries[component]
                request_start = len(server.requests)
                invoke(f"cold-{component}", component,
                       (0, expected_ok(component, "installed", "downloaded", item["tree_sha256"])))
                require(tree_hash(destinations[component]) == item["tree_sha256"], "cold_tree_mismatch")
                require(server.requests[request_start:] == [{"method": "GET",
                        "path": f"/{component}.app.tar.gz", "mode": "online"}], "cold_request_mismatch")
                retain(destinations[component], retained, f"cold-{component}.app")

            server.mode = "offline"
            primary_pin = entries[primary]
            request_start = len(server.requests)
            invoke(f"offline-cache-{primary}", primary,
                   (0, expected_ok(primary, "installed", "cached", primary_pin["tree_sha256"])))
            require(tree_hash(destinations[primary]) == primary_pin["tree_sha256"], "cached_tree_mismatch")
            require(len(server.requests) == request_start, "offline_cache_used_server")
            retain(destinations[primary], retained, f"cached-{primary}.app")

            cache_files = [path for path in cache.rglob("*") if path.is_file() and not path.is_symlink()]
            require(cache_files, "cache_archive_missing")
            cached = next((path for path in cache_files if path.stat().st_size == primary_pin["compressed_bytes"]), None)
            require(cached is not None, "host_cache_archive_missing")
            corrupted = cached.read_bytes()
            cached.write_bytes(bytes([corrupted[0] ^ 1]) + corrupted[1:])
            invoke("corrupt-cache-offline", primary, (1, expected_error(primary, "transport")))
            require(not destinations[primary].exists(), "corrupt_cache_published")
            require(len(server.requests) == request_start + 1, "corrupt_cache_offline_request_count")
            server.mode = "online"
            request_start = len(server.requests)
            invoke("corrupt-cache-online", primary,
                   (0, expected_ok(primary, "installed", "downloaded", primary_pin["tree_sha256"])))
            require(tree_hash(destinations[primary]) == primary_pin["tree_sha256"], "redownload_tree_mismatch")
            require(len(server.requests) == request_start + 1, "corrupt_cache_redownload_count")
            request_start = len(server.requests)
            invoke(f"existing-{primary}", primary,
                   (0, expected_ok(primary, "existing", "not_needed", primary_pin["tree_sha256"])))
            require(len(server.requests) == request_start, "existing_component_used_server")
            retain(destinations[primary], retained, f"redownloaded-{primary}.app")

            barrier = threading.Barrier(3)
            concurrent = []
            thread_errors = []
            request_start = len(server.requests)
            def caller():
                try:
                    barrier.wait()
                    concurrent.append(bounded([str(binary), primary]))
                except BaseException as error:
                    thread_errors.append(f"{type(error).__name__}:{error}")
            threads = [threading.Thread(target=caller) for _ in range(2)]
            for thread in threads: thread.start()
            barrier.wait()
            for thread in threads: thread.join(120)
            require(all(not thread.is_alive() for thread in threads), "concurrent_driver_remained")
            require(not thread_errors and len(concurrent) == 2, "concurrent_driver_failed")
            values = [json.loads(item.stdout) for item in concurrent]
            require(sorted(value["outcome"] for value in values) == ["existing", "installed"]
                    and all(item.returncode == 0 and item.failure is None for item in concurrent)
                    and all(value["schema_version"] == 1 and value["ok"] is True
                            and value["component"] == primary and value["tree_sha256"] == primary_pin["tree_sha256"]
                            and value["archive_source"] in {"cached", "not_needed"} for value in values),
                    "concurrency_result_mismatch")
            require(sorted(value["archive_source"] for value in values) == ["cached", "not_needed"],
                    "concurrency_archive_source_mismatch")
            require(len(server.requests) == request_start, "concurrent_cached_install_used_server")
            for index, result in enumerate(concurrent):
                evidence.phase(f"concurrent-{primary}-{index}", result, (0, json.loads(result.stdout)))
            require(tree_hash(destinations[primary]) == primary_pin["tree_sha256"], "concurrent_tree_mismatch")
            retain(destinations[primary], retained, f"concurrent-{primary}.app")

            previous_cache = retain(cache, retained, "cache-before-truncated-http")
            cache.mkdir(mode=0o700)
            server.mode = "interrupted"
            invoke(f"truncated-http-{primary}", primary, (1, expected_error(primary, "transport")))
            require(not destinations[primary].exists(), "interrupted_attempt_published")
            server.mode = "online"
            invoke(f"truncated-http-retry-{primary}", primary,
                   (0, expected_ok(primary, "installed", "downloaded", primary_pin["tree_sha256"])))
            retain(destinations[primary], retained, f"truncated-http-retry-{primary}.app")

            retain(cache, retained, "cache-before-driver-kill")
            cache.mkdir(mode=0o700)
            server.mode = "slow"
            killed = kill_during_download(binary, primary, server)
            evidence.killed_phase("driver-killed-during-download", killed)
            require(not destinations[primary].exists(), "killed_driver_published")
            server.mode = "online"
            invoke(f"driver-kill-retry-{primary}", primary,
                   (0, expected_ok(primary, "installed", "downloaded", primary_pin["tree_sha256"])))
            retain(destinations[primary], retained, f"driver-kill-retry-{primary}.app")

            conflict = destinations[primary]
            conflict.mkdir(mode=0o700)
            marker = conflict / "preserve.txt"
            marker.write_text("fixture conflict\n")
            before = sha256(marker)
            invoke("destination-conflict", primary, (1, expected_error(primary, "destination_conflict")))
            require(marker.is_file() and sha256(marker) == before, "conflicting_destination_changed")
            retain(conflict, retained, f"conflicting-{primary}.app")
            require(previous_cache.is_dir(), "retained_cache_missing")
            evidence.report["requests"] = server.requests

        require(all(not path.exists() for path in destinations.values()), "fixture_destination_remained")
        source_after = {name: tree_hash(Path(receipt["sourceApps"][name]), entries[name]["app_name"])
                        for name in components}
        require(source_after == source_before, "source_bundle_changed_during_verification")
        evidence.report.update(result="passed", cleanup="drivers_and_server_absent; artifacts_retained")
    except BaseException as error:
        if server is not None:
            with server.lock:
                evidence.report["requests"] = list(server.requests)
        evidence.report.update(result="failed", error=f"{type(error).__name__}:{error}",
                               cleanup="artifacts_retained")
        raise
    finally:
        evidence.save()
    return evidence_dir


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--stage", required=True, type=Path)
    arguments = parser.parse_args()
    require(Path.cwd().resolve() == project_codex(), "run_from_project_codex")
    result = verify(arguments.stage)
    print(json.dumps({"result": "passed", "evidence": str(result)}))


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as error:
        print(str(error), file=sys.stderr)
        raise SystemExit(1)
