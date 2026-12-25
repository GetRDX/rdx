#!/usr/bin/env python3
"""Verify authenticated listing from a second Mac against an owned local host."""

import argparse
import hashlib
import inspect as python_inspect
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import sys
import tempfile
import time

from verify_public_host import (
    TRANSIENT_CONTROL_ERRORS,
    Evidence,
    Foreground,
    bounded_command,
    control,
    inspect,
    owned_state,
    wait_absent,
)


ROOT = Path(__file__).resolve().parents[1]
SSH_OPTIONS = ["-o", "BatchMode=yes", "-o", "ConnectTimeout=10",
               "-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=3"]
REMOTE_RUNNER = """import json, os, subprocess, sys, tempfile, time
MAX_OUTPUT = 1024 * 1024
""" + python_inspect.getsource(bounded_command) + """
started = time.time()
result = bounded_command(sys.argv[1:], timeout=20)
print(json.dumps(dict(started_at=started, ended_at=time.time(),
    exit_code=result.returncode, failure=result.failure,
    stdout=result.stdout.decode(errors='replace'), stderr=result.stderr.decode(errors='replace'))))
"""


def run(argv, evidence, timeout=35, data=None):
    evidence.event("command_started", command=argv, timeout_seconds=timeout)
    started = time.time()
    result = bounded_command(argv, timeout=timeout, data=data)
    evidence.event("command_finished", command=argv, started_at=started, ended_at=time.time(),
                   exit_code=result.returncode, failure=result.failure,
                   stdout=result.stdout.decode(errors="replace"),
                   stderr=result.stderr.decode(errors="replace"))
    if result.failure or result.returncode != 0:
        raise RuntimeError(result.failure or f"command returned {result.returncode}")
    return result.stdout.decode()


class RemoteStage:
    def __init__(self, host, evidence, python):
        self.ssh = ["ssh", *SSH_OPTIONS, host]
        self.host = host
        self.evidence = evidence
        self.python = python
        self.directory = None
        self.identity = None

    def script(self, source, *arguments):
        return run([*self.ssh, shlex.join([self.python, "-", *arguments])],
                   self.evidence, data=source.encode())

    def stage(self, cli):
        response = self.script("""import json, os, tempfile
path = tempfile.mkdtemp(prefix='rdx-device-status-', dir='/tmp')
os.chmod(path, 0o700)
s = os.lstat(path)
print(json.dumps(dict(path=path, device=s.st_dev, inode=s.st_ino)))
""")
        created = json.loads(response)
        directory = created["path"]
        if not re.fullmatch(r"/tmp/rdx-device-status-[A-Za-z0-9_-]+", directory):
            raise RuntimeError("remote staging returned an unsafe path")
        self.directory = directory
        self.identity = [created["device"], created["inode"]]
        self.evidence.event("remote_directory_owned", directory=directory, identity=self.identity)
        run(["scp", *SSH_OPTIONS, str(cli), f"{self.host}:{directory}/rdx"], self.evidence)
        remote_hash = self.script("""import hashlib, os, pathlib, sys
p = pathlib.Path(sys.argv[1])
os.chmod(p, 0o700)
print(hashlib.sha256(p.read_bytes()).hexdigest())
""", directory + "/rdx").strip()
        if remote_hash != self.evidence.report["cli_sha256"]:
            raise RuntimeError("staged CLI hash differs from the local artifact")
        self.evidence.event("remote_cli_hash_verified", sha256=remote_hash)

    def cli(self, *arguments):
        result = json.loads(self.script(REMOTE_RUNNER, self.directory + "/rdx", *arguments))
        self.evidence.event("remote_cli_result", arguments=list(arguments), **result)
        if result["failure"] or result["exit_code"] != 0:
            raise RuntimeError(result["failure"] or "remote CLI returned failure")
        return result

    def cleanup(self):
        if self.directory is None:
            return
        self.script("""import json, os, pathlib, stat, sys
p = pathlib.Path(sys.argv[1])
s = p.lstat()
if (not stat.S_ISDIR(s.st_mode) or s.st_uid != os.geteuid()
        or stat.S_IMODE(s.st_mode) != 0o700
        or [s.st_dev, s.st_ino] != json.loads(sys.argv[2])):
    raise RuntimeError('remote directory ownership changed; cleanup refused')
binary = p / 'rdx'
if binary.exists() or binary.is_symlink():
    binary.unlink()
p.rmdir()
if p.exists() or p.is_symlink():
    raise RuntimeError('owned remote directory is still present')
print('owned staged CLI and directory absent')
""", self.directory, json.dumps(self.identity))
        self.evidence.event("remote_cleanup_confirmed", directory=self.directory)


def doctor(text):
    report = json.loads(text)
    if (report.get("schema_version") != 1 or report.get("platform", {}).get("os") != "macos"
            or any(report.get("capabilities", {}).get(key) != "available"
                   for key in ("diagnostics", "device_listing"))):
        raise RuntimeError("doctor did not confirm a supported Mac CLI")
    return report


def idle(instance, evidence, action):
    state = owned_state(instance)
    snapshot = state["snapshot"]
    evidence.event(action, state=state)
    if any(snapshot.get(key) != expected for key, expected in {
        "listener": "listening", "occupancy": "vacant", "desktop": "verification_pending",
    }.items()):
        raise RuntimeError("owned host did not remain vacant with desktop verification pending")


def available_row(result, node_id):
    report = json.loads(result["stdout"])
    if report.get("schema_version") != 2:
        raise RuntimeError("list JSON is not schema 2")
    rows = [row for row in report["devices"] if row.get("id") == "tailscale:" + node_id]
    if len(rows) != 1:
        raise RuntimeError("list did not return exactly one matching local daemon node")
    row = rows[0]
    expected = {"listener": "listening", "screen_capture": "granted", "accessibility": "granted",
                "occupancy": "vacant", "desktop": "verification_pending"}
    if row.get("status") != "available" or row.get("host_status") != expected:
        raise RuntimeError("matching node is not Available with desktop verification pending")
    observed = row.get("status_observed_at")
    if (type(observed) is not int
            or not int(result["started_at"]) <= observed <= int(result["ended_at"])):
        raise RuntimeError("authenticated observation is outside the remote probe window")
    return row


def available_text(result, row):
    lines = result["stdout"].splitlines()
    matching = [index for index, line in enumerate(lines)
                if row["name"] in line and row["join_target"] in line and "Available" in line]
    if len(matching) != 1:
        raise RuntimeError("text list did not show the matched Available host")
    following = lines[matching[0] + 1] if matching[0] + 1 < len(lines) else ""
    if "checked just now;" in following.lower():
        raise RuntimeError("text list printed a detail line for an idle Available host")


def verify(cli, remote, evidence, tailscale):
    initial = inspect()
    evidence.event("initial_inspect", state=initial)
    if initial is not None:
        raise RuntimeError("pre-existing host; no lifecycle action taken")
    local_doctor = doctor(run([str(cli), "doctor", "--json"], evidence, timeout=10))
    daemon = json.loads(run([tailscale, "status", "--json"], evidence, timeout=10))
    node_id = daemon.get("Self", {}).get("ID")
    if daemon.get("BackendState") != "Running" or not isinstance(node_id, str) or not node_id:
        raise RuntimeError("local daemon did not provide an authenticated running node identity")
    evidence.event("local_daemon_identity", node_id=node_id)
    foreground = None
    instance = None
    cleanup_errors = []
    try:
        remote.stage(cli)
        remote_doctor = doctor(remote.cli("doctor", "--json")["stdout"])
        if remote_doctor["version"] != local_doctor["version"] or remote_doctor["platform"] != local_doctor["platform"]:
            raise RuntimeError("local and remote doctor builds do not match")
        if inspect() is not None:
            raise RuntimeError("host appeared during preflight; no lifecycle action taken")
        foreground = Foreground([str(cli), "host"], evidence)
        foreground.wait_ready()
        state = inspect()
        if state is None or foreground.poll() is not None:
            raise RuntimeError("owned foreground CLI has no live host")
        instance = state["instance"]
        idle(instance, evidence, "before_json_list")
        result = remote.cli("--list", "--json")
        row = available_row(result, node_id)
        evidence.event("authenticated_available_row", row=row)
        idle(instance, evidence, "after_json_list")
        result = remote.cli("--list")
        available_text(result, row)
        idle(instance, evidence, "after_text_list")
        evidence.event("reported_idle_state_preserved", limitation="reported state only; no physical capture-start counter exists")
    except BaseException as error:
        evidence.event("verification_error", error=f"{type(error).__name__}: {error}")
        raise
    finally:
        if instance is not None:
            try:
                owned_state(instance)
                response = control({"kind": "stop", "instance": instance}, timeout=55)
                evidence.event("owned_cleanup_stop", response=response)
                wait_absent(instance, evidence)
                if foreground.wait() != 0:
                    raise RuntimeError("owned foreground CLI did not exit successfully")
            except Exception as error:
                cleanup_errors.append(str(error))
                evidence.event("host_cleanup_error", error=str(error))
        elif foreground is not None:
            try:
                try:
                    current = inspect()
                except TRANSIENT_CONTROL_ERRORS:
                    current = None
                if current is not None:
                    instance = current["instance"]
                    response = control({"kind": "stop", "instance": instance}, timeout=55)
                    evidence.event("owned_cleanup_stop", response=response)
                    wait_absent(instance, evidence)
            except Exception as error:
                cleanup_errors.append(str(error))
                evidence.event("host_cleanup_error", error=str(error))
        if foreground is not None:
            try:
                foreground.dispose()
                if instance is None:
                    try:
                        current = inspect()
                    except TRANSIENT_CONTROL_ERRORS:
                        current = None
                    if current is not None:
                        instance = current["instance"]
                        response = control({"kind": "stop", "instance": instance}, timeout=55)
                        evidence.event("owned_cleanup_stop", response=response)
                wait_absent(instance, evidence, timeout=5)
            except Exception as error:
                cleanup_errors.append(str(error))
                evidence.event("cli_cleanup_error", error=str(error))
        try:
            remote.cleanup()
        except Exception as error:
            cleanup_errors.append(str(error))
            evidence.event("remote_cleanup_error", error=str(error))
        evidence.report["cleanup_confirmed"] = not cleanup_errors
        evidence.save()
        if cleanup_errors:
            raise RuntimeError("verification cleanup was not confirmed")
    evidence.report["result"] = "passed"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", required=True, type=Path)
    parser.add_argument("--config", type=Path, default=Path("verification.local.json"))
    parser.add_argument("--remote-python", default="python3")
    parser.add_argument("--tailscale", default=shutil.which("tailscale") or "/Applications/Tailscale.app/Contents/MacOS/tailscale")
    args = parser.parse_args()
    if Path.cwd().resolve() != ROOT / ".codex":
        parser.error("run from the project's .codex directory")
    os.umask(0o077)
    evidence_root = ROOT / ".codex/evidence"
    evidence_root.mkdir(exist_ok=True)
    directory = Path(tempfile.mkdtemp(prefix="device-status-", dir=evidence_root))
    try:
        evidence = Evidence(directory, args.cli.resolve())
    except OSError as error:
        (directory / "report.json").write_text(json.dumps({
            "result": "failed", "cleanup_confirmed": False, "error": str(error), "events": [],
        }, indent=2) + "\n")
        print(json.dumps({"result": "failed", "evidence": str(directory)}))
        return 1
    evidence.report["scope"] = "two-Mac authenticated listing; idle state reported before and after; no desktop operation proof"
    try:
        evidence.report["checkout_revision"] = run(["git", "-C", str(ROOT), "rev-parse", "HEAD"], evidence, timeout=5).strip()
        evidence.report["verifier_sha256"] = hashlib.sha256(Path(__file__).read_bytes()).hexdigest()
        evidence.report["remote_runner_sha256"] = hashlib.sha256(REMOTE_RUNNER.encode()).hexdigest()
        host = json.loads(args.config.read_text())["ssh_host"]
        if not isinstance(host, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]*", host):
            raise RuntimeError("inventory ssh_host must be an SSH alias")
        verify(args.cli.resolve(), RemoteStage(host, evidence, args.remote_python), evidence, args.tailscale)
    except BaseException as error:
        evidence.report.update(result="failed", error=f"{type(error).__name__}: {error}")
    evidence.save()
    print(json.dumps({"result": evidence.report["result"], "evidence": str(directory)}))
    return 0 if evidence.report["result"] == "passed" else 1


if __name__ == "__main__":
    sys.exit(main())
