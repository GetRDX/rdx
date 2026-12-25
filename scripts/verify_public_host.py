#!/usr/bin/env python3
"""Exercise an installed development host through its public foreground CLI."""

import argparse
import errno
import hashlib
import json
import os
from pathlib import Path
import pty
import re
import select
import shlex
import signal
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import time

from rdx_runtime import runtime_directory


ROOT = Path(__file__).resolve().parents[1] if "__file__" in globals() else None
MAX_FRAME = 16 * 1024
CONTROL_PROTOCOL = 4
MAX_OUTPUT = 1024 * 1024
READY_LISTENING = r"Hosting on [^\r\n]+\. Press Ctrl\+C to stop\."
READY_PERMISSION_AWARE = r"Host listener on [^\r\n]+\. Desktop access is checked when a viewer connects\. Press Ctrl\+C to stop\."
# Printed once the listener is up, above the join commands.
READY_BANNER = r"Hosting this Mac\. Press Ctrl\+C to stop\."
READY = re.compile(
    r"(?:^|\n)(?:"
    f"{READY_LISTENING}"
    r"|"
    f"{READY_PERMISSION_AWARE}"
    r"|"
    f"{READY_BANNER}"
    r")(?:\r?$|\r?\n)"
)


class ControlClosedError(ConnectionError):
    pass


TRANSIENT_CONTROL_ERRORS = (
    ControlClosedError,
    ConnectionResetError,
    ConnectionAbortedError,
    BrokenPipeError,
)


def remote_worker_source():
    runtime_source = Path(__file__).with_name("rdx_runtime.py").read_text(encoding="utf-8")
    verifier_source = Path(__file__).read_text(encoding="utf-8")
    bootstrap = (
        "import sys, types\n"
        "_runtime = types.ModuleType('rdx_runtime')\n"
        "_runtime.__file__ = 'rdx_runtime.py'\n"
        f"exec(compile({runtime_source!r}, 'rdx_runtime.py', 'exec'), _runtime.__dict__)\n"
        "sys.modules['rdx_runtime'] = _runtime\n"
        "del _runtime, types\n"
        "__name__ = '__main__'\n"
        f"exec(compile({verifier_source!r}, 'verify_public_host.py', 'exec'), globals())\n"
    )
    return bootstrap.encode("utf-8")


def exact(sock, size, deadline):
    value = bytearray()
    while len(value) < size:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError("control frame deadline exceeded")
        sock.settimeout(remaining)
        part = sock.recv(size - len(value))
        if not part:
            raise ControlClosedError("control socket closed mid-frame")
        value.extend(part)
    return bytes(value)


def receive(sock):
    deadline = time.monotonic() + sock.gettimeout()
    size = struct.unpack(">I", exact(sock, 4, deadline))[0]
    if not 0 < size <= MAX_FRAME:
        raise RuntimeError("invalid control frame length")
    value = json.loads(exact(sock, size, deadline))
    if (type(value) is not dict or type(value.get("schema_version")) is not int
            or value.get("schema_version") != CONTROL_PROTOCOL):
        raise RuntimeError("unsupported control frame")
    return value


def control_path():
    return runtime_directory("development") / "host.sock"


def control(message, timeout=5):
    path = control_path()
    try:
        directory = path.parent.lstat()
    except FileNotFoundError:
        return None
    if (not stat.S_ISDIR(directory.st_mode) or directory.st_uid != os.geteuid()
            or stat.S_IMODE(directory.st_mode) != 0o700):
        raise RuntimeError("unsafe runtime directory; no host action taken")
    try:
        endpoint = path.lstat()
    except FileNotFoundError:
        return None
    if (not stat.S_ISSOCK(endpoint.st_mode) or endpoint.st_uid != os.geteuid()
            or stat.S_IMODE(endpoint.st_mode) != 0o600):
        raise RuntimeError("unsafe host endpoint; no host action taken")
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(timeout)
        try:
            sock.connect(str(path))
        except (FileNotFoundError, ConnectionRefusedError):
            return None
        body = json.dumps({"schema_version": CONTROL_PROTOCOL, **message}).encode()
        sock.sendall(struct.pack(">I", len(body)) + body)
        return receive(sock)


def inspect():
    state = control({"kind": "inspect"})
    if state is not None:
        if (state.get("kind") != "host_state"
                or not re.fullmatch(r"[a-f0-9]{64}", state.get("instance", ""))
                or not isinstance(state.get("snapshot"), dict)):
            raise RuntimeError("unexpected host state; refusing lifecycle actions")
    return state


def redact_invitation_output(output):
    output = re.sub(r"\x1b\[30;107m.*?(?:\x1b\[0m|\Z)",
                    "[redacted private QR]", output, flags=re.DOTALL)
    output = re.sub(r"([Pp]airing code[^:\r\n]*): [^\r\n]*", r"\1: [redacted]", output)
    return re.sub(r"RDX://PAIR/[^\s]*", "[redacted private invitation]", output)


class Evidence:
    def __init__(self, directory, cli):
        self.directory = directory
        self.report = {
            "schema_version": 1, "result": "running", "cli": str(cli),
            "cli_sha256": hashlib.sha256(cli.read_bytes()).hexdigest(),
            "events": [], "cleanup_confirmed": False,
            "scope": "foreground lifecycle and local status; no desktop or remote admission proof",
        }
        self.save()

    def save(self):
        temporary = self.directory / "report.next.json"
        temporary.write_text(json.dumps(self.report, indent=2) + "\n")
        temporary.replace(self.directory / "report.json")

    def event(self, action, **values):
        if isinstance(values.get("output"), str):
            values["output"] = redact_invitation_output(values["output"])
        self.report["events"].append({"action": action, "time": time.time(), **values})
        self.save()


class Foreground:
    def __init__(self, command, evidence):
        self.command = command
        self.evidence = evidence
        self.output = bytearray()
        self.exit_code = None
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            try:
                os.execv(command[0], command)
            except BaseException:
                os._exit(127)
        evidence.event("start_pty", command=command, pid=self.pid)

    def poll(self):
        if self.exit_code is None:
            pid, status = os.waitpid(self.pid, os.WNOHANG)
            if pid:
                self.exit_code = os.waitstatus_to_exitcode(status)
                self.evidence.event("pty_exit", pid=self.pid, exit_code=self.exit_code)
        return self.exit_code

    def pump(self, seconds=0.1):
        if self.fd is None:
            time.sleep(seconds)
            return False
        if select.select([self.fd], [], [], seconds)[0]:
            try:
                chunk = os.read(self.fd, 8192)
            except OSError as error:
                if error.errno != errno.EIO:
                    raise
                chunk = b""
            self.output.extend(chunk)
            if len(self.output) > MAX_OUTPUT:
                raise RuntimeError("PTY output limit exceeded")
            return bool(chunk)
        return False

    def wait_ready(self, seconds=55):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            self.pump()
            if READY.search(self.output.decode(errors="replace")):
                if self.poll() is not None:
                    raise RuntimeError("host owner exited after readiness")
                self.evidence.event("cli_listening_output", output=self.output.decode(errors="replace"))
                return
            if self.poll() is not None:
                break
        raise RuntimeError("public host did not print listening state")

    def close_terminal(self):
        if self.fd is not None:
            os.close(self.fd)
            self.fd = None
            self.evidence.event("close_owning_terminal", pid=self.pid)

    def wait(self, seconds=65):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            self.pump()
            if self.poll() is not None:
                self.evidence.event("pty_output", output=self.output.decode(errors="replace"))
                return self.exit_code
        raise TimeoutError("owned CLI did not exit before deadline")

    def dispose(self):
        output_failure = None
        try:
            if self.poll() is None:
                try:
                    self.wait(8)
                except TimeoutError:
                    pass
                except RuntimeError as error:
                    output_failure = error
            if self.poll() is None:
                self.close_terminal()
                try:
                    self.wait(8)
                except TimeoutError:
                    os.kill(self.pid, signal.SIGTERM)
                    try:
                        self.wait(3)
                    except TimeoutError:
                        os.kill(self.pid, signal.SIGKILL)
                        self.wait(3)
            if output_failure is None:
                while self.pump(0):
                    pass
        finally:
            self.evidence.event("pty_final_output", pid=self.pid, output=self.output.decode(errors="replace"))
            self.close_terminal()
        if output_failure is not None:
            raise output_failure


def command(cli, arguments, evidence, timeout=65):
    argv = [str(cli), *arguments]
    result = bounded_command(argv, timeout=timeout)
    evidence.event("command", command=argv, exit_code=result.returncode,
                   stdout=result.stdout.decode(errors="replace"),
                   stderr=result.stderr.decode(errors="replace"), failure=result.failure)
    if result.failure:
        raise RuntimeError(result.failure)
    return result


def bounded_command(argv, timeout, data=None):
    with tempfile.TemporaryFile() as source, tempfile.TemporaryFile() as output, tempfile.TemporaryFile() as errors:
        if data is not None:
            source.write(data)
            source.seek(0)
        process = subprocess.Popen(argv, stdin=source, stdout=output, stderr=errors)
        failure = None
        try:
            deadline = time.monotonic() + timeout
            while process.poll() is None:
                if os.fstat(output.fileno()).st_size + os.fstat(errors.fileno()).st_size > MAX_OUTPUT:
                    failure = "command output limit exceeded"
                    break
                if time.monotonic() >= deadline:
                    failure = "command deadline exceeded"
                    break
                time.sleep(0.05)
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(3)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(3)
        output.seek(0)
        errors.seek(0)
        if os.fstat(output.fileno()).st_size + os.fstat(errors.fileno()).st_size > MAX_OUTPUT:
            failure = "command output limit exceeded"
        result = subprocess.CompletedProcess(argv, process.returncode, output.read(MAX_OUTPUT), errors.read(MAX_OUTPUT))
        result.failure = failure
        return result


def owned_state(instance):
    state = inspect()
    if state is None or state["instance"] != instance:
        raise RuntimeError("host ownership changed; refusing to stop another instance")
    return state


def wait_absent(instance, evidence, timeout=65):
    deadline = time.monotonic() + timeout
    transient_count = 0
    while time.monotonic() < deadline:
        try:
            state = inspect()
        except TRANSIENT_CONTROL_ERRORS:
            transient_count += 1
            time.sleep(min(0.2, max(0, deadline - time.monotonic())))
            continue
        if state is None:
            try:
                control_path().lstat()
            except FileNotFoundError:
                evidence.event("owned_instance_absent", instance=instance,
                               transient_control_closures=transient_count)
                return
        elif instance is not None and state["instance"] != instance:
            raise RuntimeError("another host replaced the test instance")
        time.sleep(min(0.2, max(0, deadline - time.monotonic())))
    raise RuntimeError("owned host endpoint disappearance was not confirmed before shutdown deadline")


def verify(cli, evidence):
    initial = inspect()
    evidence.event("initial_inspect", state=initial)
    if initial is not None:
        evidence.report.update(result="skipped", reason="pre-existing host; no lifecycle action taken")
        evidence.save()
        return
    previous = None
    for scenario in ("host_down", "repeat_host_down", "terminal_close"):
        foreground = None
        instance = None
        try:
            foreground = Foreground([str(cli), "host"], evidence)
            foreground.wait_ready()
            state = inspect()
            if state is None:
                raise RuntimeError("listening CLI has no host control endpoint")
            instance = state["instance"]
            if instance == previous:
                raise RuntimeError("host restart reused its instance identity")
            previous = instance
            evidence.event("owned_host", scenario=scenario, state=state)
            idle_desktop = state["snapshot"].get("desktop")
            if idle_desktop not in {"not_attempted", "verification_pending"}:
                raise RuntimeError("new host does not report an idle desktop state")
            for _ in range(3):
                snapshot = owned_state(instance)["snapshot"]
                if (snapshot.get("listener") != "listening"
                        or snapshot.get("occupancy") != "vacant"
                        or snapshot.get("desktop") != idle_desktop):
                    raise RuntimeError("idle status inspection changed reported desktop or occupancy")
            evidence.event("idle_status_stable", count=3, desktop=idle_desktop, occupancy="vacant",
                           limitation="reported state only; no capture-start counter is exposed")
            if scenario == "terminal_close":
                foreground.close_terminal()
                exit_code = foreground.wait()
                if exit_code not in {0, 1, -signal.SIGHUP}:
                    raise RuntimeError(f"unexpected CLI exit after terminal closure: {exit_code}")
            else:
                duplicate = Foreground([str(cli), "host", "up"], evidence)
                try:
                    if duplicate.wait(20) != 1 or b"already hosting" not in duplicate.output:
                        raise RuntimeError("duplicate public host was not rejected")
                finally:
                    duplicate.dispose()
                owned_state(instance)
                if foreground.poll() is not None:
                    raise RuntimeError("original host owner exited before host down")
                result = command(cli, ["host", "down"], evidence)
                if result.returncode != 0 or b"Cleanup confirmed." not in result.stdout:
                    raise RuntimeError("public host down did not confirm cleanup")
                if foreground.wait() != 0:
                    raise RuntimeError("foreground host returned failure after host down")
            wait_absent(instance, evidence)
            evidence.event("scenario_passed", scenario=scenario)
        finally:
            failed_before_cleanup = sys.exc_info()[0] is not None
            cleanup_error = None
            if instance is not None:
                try:
                    current = inspect()
                    if current is not None and current["instance"] == instance:
                        result = control({"kind": "stop", "instance": instance}, timeout=55)
                        evidence.event("owned_cleanup_stop", response=result)
                    wait_absent(instance, evidence)
                except Exception as error:
                    cleanup_error = error
                    evidence.event("cleanup_error", error=str(error))
            elif foreground is not None:
                try:
                    try:
                        current = inspect()
                    except TRANSIENT_CONTROL_ERRORS:
                        current = None
                    if current is not None:
                        instance = current["instance"]
                        result = control({"kind": "stop", "instance": instance}, timeout=55)
                        evidence.event("owned_cleanup_stop", response=result)
                        wait_absent(instance, evidence)
                except Exception as error:
                    cleanup_error = error
                    evidence.event("cleanup_error", error=str(error))
            if foreground is not None:
                try:
                    foreground.dispose()
                except Exception as error:
                    cleanup_error = error
                    evidence.event("cli_cleanup_error", error=str(error))
                if instance is None:
                    try:
                        try:
                            current = inspect()
                        except TRANSIENT_CONTROL_ERRORS:
                            current = None
                        if current is not None:
                            instance = current["instance"]
                            result = control({"kind": "stop", "instance": instance}, timeout=55)
                            evidence.event("owned_cleanup_stop", response=result)
                        wait_absent(instance, evidence, timeout=5)
                    except Exception as error:
                        cleanup_error = error
                        evidence.event("cleanup_error", error=str(error))
            if cleanup_error is not None and not failed_before_cleanup:
                raise RuntimeError("verification cleanup was not confirmed") from cleanup_error
    evidence.report.update(result="passed", cleanup_confirmed=True)
    evidence.save()


def worker(cli, directory):
    try:
        evidence = Evidence(directory, cli)
    except OSError as error:
        report = {"schema_version": 1, "result": "failed", "cleanup_confirmed": False,
                  "error": f"CLI could not be read: {error}", "events": []}
        (directory / "report.json").write_text(json.dumps(report, indent=2) + "\n")
        return report
    try:
        verify(cli, evidence)
    except BaseException as error:
        evidence.report.update(result="failed", error=f"{type(error).__name__}: {error}")
    evidence.save()
    return evidence.report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", required=True, type=Path, help="absolute development CLI path on the selected machine")
    parser.add_argument("--ssh", action="store_true", help="use ssh_host from ignored local inventory")
    parser.add_argument("--config", type=Path, default=Path("verification.local.json"))
    parser.add_argument("--remote-python", default="python3")
    parser.add_argument("--worker", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if not args.cli.is_absolute():
        parser.error("--cli must be absolute")
    os.umask(0o077)
    if args.worker:
        directory = Path(tempfile.mkdtemp(prefix="rdx-public-host-evidence-"))
        print(json.dumps({"remote_evidence": str(directory)}), flush=True)
        report = worker(args.cli, directory)
        print(json.dumps(report), flush=True)
        return 0 if report["result"] == "passed" else 1
    evidence_root = ROOT / ".codex/evidence"
    evidence_root.mkdir(parents=True, exist_ok=True)
    directory = Path(tempfile.mkdtemp(prefix="public-host-", dir=evidence_root))
    revision = subprocess.run(["git", "-C", str(ROOT), "rev-parse", "HEAD"],
                              capture_output=True, text=True, timeout=5)
    metadata = {"schema_version": 1, "checkout_revision": revision.stdout.strip(),
                "verifier_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
                "runtime_sha256": hashlib.sha256(Path(__file__).with_name("rdx_runtime.py").read_bytes()).hexdigest()}
    (directory / "build.json").write_text(json.dumps(metadata, indent=2) + "\n")
    if args.ssh:
        host = json.loads(args.config.read_text())["ssh_host"]
        if not isinstance(host, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]*", host):
            parser.error("inventory ssh_host must be an SSH alias")
        argv = ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10",
                "-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=3", host,
                shlex.join([args.remote_python, "-", "--worker", "--cli", str(args.cli)])]
        (directory / "command.json").write_text(json.dumps(argv) + "\n")
        try:
            probes = []
            for _ in range(3):
                probe = bounded_command([*argv[:-1], "true"], timeout=15)
                probes.append({"exit_code": probe.returncode, "failure": probe.failure,
                               "stderr": probe.stderr.decode(errors="replace")})
                if probe.returncode == 0:
                    break
            (directory / "ssh-preflight.json").write_text(json.dumps(probes, indent=2) + "\n")
            if probe.returncode != 0:
                raise RuntimeError("SSH preflight failed after three bounded attempts")
            result = bounded_command(argv, data=remote_worker_source(), timeout=600)
            (directory / "ssh.stdout").write_bytes(result.stdout)
            (directory / "ssh.stderr").write_bytes(result.stderr)
            if result.failure:
                raise RuntimeError(result.failure)
            lines = result.stdout.decode().splitlines()
            report = json.loads(lines[-1])
            if report.get("schema_version") != 1 or "result" not in report:
                raise RuntimeError("remote verification report missing")
            report["ssh_exit_code"] = result.returncode
            (directory / "report.json").write_text(json.dumps(report, indent=2) + "\n")
        except (subprocess.TimeoutExpired, ValueError, IndexError, RuntimeError) as error:
            if isinstance(error, subprocess.TimeoutExpired):
                (directory / "ssh.stdout").write_bytes(error.stdout or b"")
                (directory / "ssh.stderr").write_bytes(error.stderr or b"")
            report = {"schema_version": 1, "result": "failed", "cleanup_confirmed": False,
                      "error": str(error), "remote_evidence": "retained remotely if the worker started"}
            (directory / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    else:
        report = worker(args.cli, directory)
    print(json.dumps({"result": report["result"], "evidence": str(directory)}))
    return 0 if report["result"] == "passed" else 1


if __name__ == "__main__":
    sys.exit(main())
