#!/usr/bin/env python3
"""Verify locally staged unpublished npm preview packages."""

import argparse
import ctypes
import errno
import hashlib
import json
import os
from pathlib import Path
import platform
import pty
import re
import select
import shutil
import signal
import stat
import subprocess
import sys
import tarfile
import tempfile
import time
import uuid

from stage_npm_preview import inspect_prebuilt_signature, project_codex, workspace_version


ROOT = Path(__file__).resolve().parents[1]
VERSION = "0.2.0-preview.0"
CLI_VERSION = workspace_version(ROOT)
WRAPPER_NAME = "@getrdx/rdx"
NATIVE_NAME = "@getrdx/rdx-darwin-arm64"
WRAPPER_FILES = {"package/package.json", "package/bin/rdx.mjs", "package/native-manifest.json"}
NATIVE_FILES = {"package/package.json", "package/bin/rdx"}
MAX_OUTPUT = 1024 * 1024
HOST_BUNDLE = Path.home() / "Applications/RDX Host Development.app"


def require(condition, code):
    if not condition:
        raise RuntimeError(code)


def digest(path):
    value = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(65536), b""):
            value.update(block)
    return value.hexdigest()


def regular(path, executable=False):
    metadata = path.lstat()
    require(stat.S_ISREG(metadata.st_mode) and metadata.st_uid == os.geteuid(), "unowned_or_nonregular_file")
    if executable:
        require(stat.S_IMODE(metadata.st_mode) & 0o111 != 0, "native_binary_not_executable")
    return metadata


def object_json(path, limit=65536):
    metadata = regular(path)
    require(0 < metadata.st_size <= limit, "invalid_json_size")
    value = json.loads(path.read_bytes(), object_pairs_hook=unique_object, parse_constant=reject_constant)
    require(type(value) is dict, "json_object_required")
    return value


def unique_object(pairs):
    value = {}
    for key, item in pairs:
        require(key not in value, "duplicate_json_field")
        value[key] = item
    return value


def reject_constant(_):
    raise RuntimeError("invalid_json_constant")


def owned_stage(path):
    supplied = path.absolute()
    path = path.resolve(strict=True)
    evidence = (project_codex() / "evidence").resolve(strict=True)
    require(supplied == path, "stage_path_must_not_be_symlinked")
    require(path.parent == evidence and re.fullmatch(r"npm-preview-[A-Za-z0-9_-]+", path.name),
            "stage_must_be_new_ignored_evidence")
    metadata = path.lstat()
    require(stat.S_ISDIR(metadata.st_mode) and metadata.st_uid == os.geteuid()
            and stat.S_IMODE(metadata.st_mode) == 0o700, "unsafe_stage_directory")
    return path


def validate_receipt(stage, cli_version=None):
    expected_cli = workspace_version(ROOT) if cli_version is None else cli_version
    receipt = object_json(stage / "receipt.json")
    required = {"schemaVersion", "result", "source", "build", "packages", "binary", "commands", "artifactsSha256"}
    require(required <= set(receipt), "invalid_stage_receipt_fields")
    require(receipt["schemaVersion"] == 1 and receipt["result"] == "staged", "invalid_stage_result")
    build = receipt["build"]
    require(type(build) is dict and build.get("channel") == "development"
            and build.get("target") == "aarch64-apple-darwin", "invalid_stage_build")
    if build.get("kind") == "cargo_source":
        require(build.get("profile") == "release"
                and build.get("sourceRelationship") == "built_from_recorded_checkout"
                and "prebuilt" not in build, "invalid_source_build_provenance")
    elif build.get("kind") == "signed_prebuilt":
        require(build.get("profile") == "prebuilt"
                and build.get("sourceRelationship") == "prebuilt_source_attribution_unverified",
                "invalid_prebuilt_provenance")
    else:
        raise RuntimeError("unknown_stage_build_kind")
    packages = receipt["packages"]
    require(type(packages) is dict and set(packages) == {"wrapper", "native"}
            and all(type(packages[key]) is str for key in packages), "invalid_stage_packages")
    wrapper, native = Path(packages["wrapper"]), Path(packages["native"])
    require(wrapper == stage / "packages/rdx" and native == stage / "packages/rdx-darwin-arm64",
            "stage_package_path_mismatch")
    for package in (wrapper, native):
        require(package.resolve(strict=True) == package and package.is_dir(), "invalid_stage_package_directory")
    binary = receipt["binary"]
    require(type(binary) is dict and {"path", "sha256", "size", "cliVersion"} <= set(binary)
            and type(binary.get("path")) is str and type(binary.get("sha256")) is str
            and type(binary.get("size")) is int, "invalid_stage_binary")
    binary_path = Path(binary["path"])
    require(binary_path == native / "bin/rdx", "stage_binary_path_mismatch")
    metadata = regular(binary_path, executable=True)
    require(binary_path.is_absolute() and binary_path.resolve(strict=True) == binary_path,
            "invalid_stage_binary_path")
    require(binary["cliVersion"] == expected_cli and binary["size"] == metadata.st_size
            and binary["sha256"] == digest(binary_path), "stage_binary_identity_mismatch")
    if build["kind"] == "signed_prebuilt":
        require(build.get("prebuilt") == {"sha256": binary["sha256"], "size": binary["size"],
                                             "cliVersion": binary["cliVersion"],
                                             "signature": inspect_prebuilt_signature(binary_path)},
                "prebuilt_provenance_mismatch")
    return receipt, wrapper, native, binary_path


def validate_packages(wrapper, native, receipt, cli_version=None):
    expected_cli = workspace_version(ROOT) if cli_version is None else cli_version
    wrapper_json, native_json = object_json(wrapper / "package.json"), object_json(native / "package.json")
    require(wrapper_json == {
        "name": WRAPPER_NAME, "version": VERSION, "private": True, "license": "MIT OR Apache-2.0",
        "type": "module", "bin": {"rdx": "bin/rdx.mjs"}, "files": ["bin/rdx.mjs", "native-manifest.json"],
        "engines": {"node": ">=22"}, "optionalDependencies": {NATIVE_NAME: VERSION},
    }, "invalid_wrapper_package")
    require(native_json == {
        "name": NATIVE_NAME, "version": VERSION, "private": True, "license": "MIT OR Apache-2.0",
        "files": ["bin/rdx"], "os": ["darwin"], "cpu": ["arm64"],
    }, "invalid_native_package")
    manifest = object_json(wrapper / "native-manifest.json", 16384)
    require(set(manifest) == {"schemaVersion", "packageVersion", "launcherOwnerProtocol", "targets"}
            and manifest["schemaVersion"] == 1 and manifest["packageVersion"] == VERSION
            and manifest["launcherOwnerProtocol"] == 1, "invalid_native_manifest")
    require(set(manifest["targets"]) == {"darwin-arm64"}, "unsupported_manifest_targets")
    target = manifest["targets"]["darwin-arm64"]
    expected = {"package": NATIVE_NAME, "packageVersion": VERSION, "binary": "bin/rdx",
                "size": receipt["binary"]["size"], "sha256": receipt["binary"]["sha256"],
                "cliVersion": expected_cli, "channel": "development"}
    require(target == expected, "native_manifest_identity_mismatch")
    native_binary = native / "bin/rdx"
    metadata = regular(native_binary, executable=True)
    require(metadata.st_size == target["size"] and digest(native_binary) == target["sha256"],
            "staged_native_binary_mismatch")
    return manifest


class Evidence:
    def __init__(self, directory, receipt):
        self.directory = directory
        self.report = {"schemaVersion": 1, "result": "running", "scope": "local_unpublished_npm_preview",
                       "stageReceiptSha256": digest(receipt), "commands": [], "checks": {},
                       "cleanup": "pending", "limitations": [
                           "Local package integrity is not publisher authentication.",
                           "No public npm availability, notarization, or non-macOS target is established.",
                       ]}
        self.save()

    def save(self):
        temporary = self.directory / "report.next.json"
        temporary.write_text(json.dumps(self.report, indent=2) + "\n")
        os.replace(temporary, self.directory / "report.json")

    def command(self, name, argv, result):
        stdout, stderr = f"{name}.stdout", f"{name}.stderr"
        (self.directory / stdout).write_bytes(result.stdout)
        (self.directory / stderr).write_bytes(result.stderr)
        self.report["commands"].append({"name": name, "argv": [str(item) for item in argv],
                                         "exitCode": result.returncode, "stdout": stdout, "stderr": stderr,
                                         "failure": result.failure})
        self.save()

    def event(self, action, **values):
        self.report.setdefault("events", []).append({"action": action, **values})
        self.save()

    def pty_output(self, scenario, output):
        name = f"live-{scenario}.pty"
        (self.directory / name).write_bytes(output)
        self.event("live_pty_output", scenario=scenario, file=name, bytes=len(output),
                   sha256=hashlib.sha256(output).hexdigest())


def command(evidence, name, argv, environment, timeout=60, accept=(0,)):
    with tempfile.TemporaryFile() as output, tempfile.TemporaryFile() as errors:
        process = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=output, stderr=errors,
                                   env=environment, start_new_session=True)
        failure = None
        deadline = time.monotonic() + timeout
        while process.poll() is None:
            if output.seek(0, os.SEEK_END) + errors.seek(0, os.SEEK_END) > MAX_OUTPUT:
                failure = "output_limit"
                break
            if time.monotonic() >= deadline:
                failure = "deadline_exceeded"
                break
            time.sleep(0.05)
        if process.poll() is None:
            os.killpg(process.pid, signal.SIGTERM)
            try:
                process.wait(3)
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait(3)
        group_remaining = False
        try:
            os.killpg(process.pid, 0)
            group_remaining = True
        except ProcessLookupError:
            pass
        if group_remaining:
            failure = failure or "owned_process_group_remained"
            try:
                os.killpg(process.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            deadline = time.monotonic() + 3
            while time.monotonic() < deadline:
                try:
                    os.killpg(process.pid, 0)
                except ProcessLookupError:
                    break
                time.sleep(0.05)
            try:
                os.killpg(process.pid, 0)
            except ProcessLookupError:
                pass
            else:
                try:
                    os.killpg(process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            deadline = time.monotonic() + 3
            while time.monotonic() < deadline:
                try:
                    os.killpg(process.pid, 0)
                except ProcessLookupError:
                    break
                time.sleep(0.05)
            else:
                failure = "owned_process_group_cleanup_unconfirmed"
        output.seek(0)
        errors.seek(0)
        stdout, stderr = output.read(MAX_OUTPUT + 1), errors.read(MAX_OUTPUT + 1)
    require(len(stdout) + len(stderr) <= MAX_OUTPUT, "command_output_limit")
    result = subprocess.CompletedProcess(argv, process.returncode, stdout, stderr)
    result.failure = failure
    evidence.command(name, argv, result)
    require(failure is None and result.returncode in accept, f"command_failed:{name}")
    return result


def inspect_tarball(path, allowlist, executable, source_root, expected_hash=None):
    regular(path)
    with tarfile.open(path, "r:gz") as archive:
        members = archive.getmembers()
        names = [member.name for member in members]
        require(len(names) == len(allowlist) and set(names) == allowlist,
                "tarball_file_allowlist_mismatch")
        require(all(member.isfile() and not member.issym() and not member.islnk() for member in members),
                "tarball_nonregular_member")
        extracted = {}
        for member in members:
            body = archive.extractfile(member).read()
            relative = Path(member.name).relative_to("package")
            require(hashlib.sha256(body).hexdigest() == digest(source_root / relative),
                    "tarball_runtime_file_mismatch")
            extracted[member.name] = body
        binary = next(member for member in members if member.name == executable)
        require(binary.mode & 0o111 != 0, "tarball_binary_not_executable")
        body = extracted[executable]
        if expected_hash:
            require(hashlib.sha256(body).hexdigest() == expected_hash, "tarball_binary_hash_mismatch")
            require(b"/Users/" not in body, "native_binary_contains_home_path")
    return {"sha256": digest(path), "files": sorted(allowlist), "binaryMode": oct(binary.mode & 0o777)}


def npm_environment(stage, cache, prefix):
    userconfig, globalconfig = stage / "empty-user.npmrc", stage / "empty-global.npmrc"
    userconfig.touch(mode=0o600, exist_ok=False)
    globalconfig.touch(mode=0o600, exist_ok=False)
    return os.environ | {
        "NPM_CONFIG_CACHE": str(cache), "NPM_CONFIG_PREFIX": str(prefix),
        "NPM_CONFIG_USERCONFIG": str(userconfig), "NPM_CONFIG_GLOBALCONFIG": str(globalconfig),
        "NPM_CONFIG_OFFLINE": "true", "NPM_CONFIG_AUDIT": "false", "NPM_CONFIG_FUND": "false",
        "NPM_CONFIG_UPDATE_NOTIFIER": "false", "NPM_CONFIG_IGNORE_SCRIPTS": "true",
    }


def npm_command(environment, *arguments):
    return ["npm", "--userconfig", environment["NPM_CONFIG_USERCONFIG"],
            "--globalconfig", environment["NPM_CONFIG_GLOBALCONFIG"],
            "--cache", environment["NPM_CONFIG_CACHE"], "--offline", "--ignore-scripts",
            *arguments]


def compare_cli(evidence, environment, native, prefix, cli_version=None):
    expected_cli = workspace_version(ROOT) if cli_version is None else cli_version
    cases = [("version", ["--version"]), ("help", ["--help"]),
             ("doctor-json", ["doctor", "--json"]), ("invalid", ["invalid-preview-command"])]
    results = {}
    for name, arguments in cases:
        direct_argv = [str(native), *arguments]
        npm_argv = npm_command(environment, "--prefix", str(prefix), "exec", "--yes=false", "--", "rdx",
                               *arguments)
        direct = command(evidence, f"direct-{name}", direct_argv, environment, accept=range(-255, 256))
        wrapped = command(evidence, f"npm-{name}", npm_argv, environment, accept=range(-255, 256))
        require((direct.returncode, direct.stdout, direct.stderr) ==
                (wrapped.returncode, wrapped.stdout, wrapped.stderr), f"npm_cli_mismatch:{name}")
        expected_exit = 2 if name == "invalid" else 0
        require(direct.returncode == expected_exit, f"unexpected_cli_exit:{name}")
        if name == "version":
            require(direct.stdout.strip() and expected_cli.encode() in direct.stdout, "invalid_cli_version")
        if name == "help":
            require(b"Usage: rdx" in direct.stdout, "invalid_cli_help")
        if name == "doctor-json":
            report = json.loads(direct.stdout)
            require(type(report) is dict and report.get("schema_version") == 1
                    and report.get("version") == expected_cli
                    and report.get("platform") == {"os": "macos", "arch": "aarch64"},
                    "invalid_doctor_json")
        results[name] = {"exitCode": direct.returncode, "stdoutSha256": hashlib.sha256(direct.stdout).hexdigest(),
                         "stderrSha256": hashlib.sha256(direct.stderr).hexdigest()}
    return results


def verify_negative_hash(evidence, environment, prefix):
    negative = evidence.directory / "negative-prefix"
    shutil.copytree(prefix, negative, symlinks=True)
    binary = negative / "node_modules/@getrdx/rdx-darwin-arm64/bin/rdx"
    regular(binary, executable=True)
    with binary.open("r+b") as output:
        output.seek(-1, os.SEEK_END)
        original = output.read(1)
        require(len(original) == 1, "empty_native_binary")
        output.seek(-1, os.SEEK_END)
        output.write(bytes([original[0] ^ 1]))
    argv = npm_command(environment, "--prefix", str(negative), "exec", "--yes=false", "--", "rdx", "--version")
    result = command(evidence, "negative-native-hash", argv, environment, accept=range(-255, 256))
    require(result.returncode != 0 and b"native RDX executable failed its integrity check" in result.stderr,
            "mutated_native_hash_not_rejected")
    return {"exitCode": result.returncode, "reason": "native_integrity_check_failed"}


def host_lifecycle_plan(evidence, prefix):
    plan = {
        "preconditions": ["public host absent", "startup registration not_registered or not_found",
                          "installed development host bundle hash pinned"],
        "commandPrefix": ["npm", "exec", "--offline", "--yes=false", "--prefix", str(prefix), "--", "rdx"],
        "serializedScenarios": [
            "Ctrl+C through owned PTY, then exact host-instance cleanup",
            "PTY master close, then native CLI and exact host-instance cleanup",
            "SIGKILL exact outer npm PID with PTY open; JS parent-continuity monitor must close fd3 and reap native CLI",
            "SIGKILL exact JS launcher PID with PTY open; fd3 EOF must stop native CLI and exact host instance",
            "idle join --listen exact JS launcher death; native listener exits without opening a session",
        ],
        "identity": "Record npm, exact JS launcher, native CLI, installed host instance, executable path, and start identity. Signal only a still-matching owned PID.",
        "limits": ["Outer npm and exact JS launcher are separate failure cases.",
                   "No claim covers killing an ancestor above npm or an active remote listener session."],
    }
    (evidence.directory / "host-lifecycle-plan.json").write_text(json.dumps(plan, indent=2) + "\n")
    evidence.report["hostLifecyclePlan"] = "host-lifecycle-plan.json"
    evidence.save()
    return plan


def proc_path(pid):
    libc = ctypes.CDLL("/usr/lib/libproc.dylib", use_errno=True)
    buffer = ctypes.create_string_buffer(4096)
    size = libc.proc_pidpath(pid, buffer, len(buffer))
    require(size > 0, "owned_process_path_unavailable")
    return buffer.value.decode()


def process_pin(pid, expected_path=None):
    result = subprocess.run(["/bin/ps", "-ww", "-p", str(pid), "-o", "pid=,ppid=,uid=,lstart="],
                            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            env={**os.environ, "LC_ALL": "C"}, timeout=3, check=False)
    match = re.fullmatch(rb"\s*(\d+)\s+(\d+)\s+(\d+)\s+(.{24})\s*\n?", result.stdout)
    require(result.returncode == 0 and not result.stderr and match is not None,
            "owned_process_identity_unavailable")
    path = proc_path(pid)
    require(int(match[1]) == pid and int(match[3]) == os.geteuid()
            and (expected_path is None or path == str(expected_path)), "owned_process_identity_mismatch")
    return {"pid": pid, "ppid": int(match[2]), "uid": int(match[3]),
            "started": match[4].decode(), "executable": path}


def pin_state(pin):
    try:
        current = process_pin(pin["pid"], pin["executable"])
    except ProcessLookupError:
        return "absent"
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        try:
            os.kill(pin["pid"], 0)
        except ProcessLookupError:
            return "absent"
        raise RuntimeError("owned_process_state_unknown") from error
    stable = ("pid", "uid", "started", "executable")
    return "present" if all(current[key] == pin[key] for key in stable) else "absent"


def direct_child(parent, expected_path=None, timeout=10):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        result = subprocess.run(["/usr/bin/pgrep", "-P", str(parent["pid"])],
                                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                timeout=3, check=False)
        pids = [int(value) for value in result.stdout.split() if value.isdigit()]
        matches = []
        for pid in pids:
            try:
                pin = process_pin(pid, expected_path)
                if pin["ppid"] == parent["pid"]:
                    matches.append(pin)
            except (OSError, RuntimeError, subprocess.SubprocessError):
                pass
        if len(matches) == 1:
            return matches[0]
        require(len(matches) < 2, "ambiguous_owned_child")
        time.sleep(0.05)
    raise RuntimeError("owned_child_not_found")


def signal_pin(pin, value):
    require(pin_state(pin) == "present", "owned_process_changed_before_signal")
    os.kill(pin["pid"], value)


def wait_pin_absent(pin, timeout=20, live=None):
    deadline = time.monotonic() + timeout
    unknown = False
    while time.monotonic() < deadline:
        if live is not None:
            live.pump()
            live.poll()
        try:
            if pin_state(pin) == "absent":
                return
        except RuntimeError as error:
            if str(error) != "owned_process_state_unknown":
                raise
            unknown = True
        time.sleep(0.05)
    raise RuntimeError("owned_process_state_unknown" if unknown else "owned_process_remained")


class LivePty:
    def __init__(self, argv, environment, evidence, scenario):
        executable = shutil.which(argv[0], path=environment.get("PATH"))
        require(executable is not None, "live_executable_not_found")
        argv = [executable, *argv[1:]]
        self.output = bytearray()
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            try:
                os.execve(executable, argv, environment)
            except BaseException:
                os._exit(127)
        self.exit_code = None
        try:
            evidence.event("live_pty_created", scenario=scenario, pid=self.pid)
            deadline = time.monotonic() + 5
            while True:
                try:
                    candidate = process_pin(self.pid)
                    if "node" in Path(candidate["executable"]).name.lower():
                        self.pin = candidate
                        break
                except (OSError, RuntimeError, subprocess.SubprocessError):
                    pass
                require(time.monotonic() < deadline, "npm_owner_exec_not_observed")
                time.sleep(0.02)
            evidence.event("live_npm_pinned", scenario=scenario, process=self.pin)
        except BaseException:
            try:
                os.killpg(self.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            self.close()
            try:
                os.waitpid(self.pid, 0)
            except ChildProcessError:
                pass
            raise

    def poll(self):
        if self.exit_code is None:
            try:
                pid, status = os.waitpid(self.pid, os.WNOHANG)
            except ChildProcessError:
                self.exit_code = "not_available"
                return self.exit_code
            if pid:
                self.exit_code = os.waitstatus_to_exitcode(status)
        return self.exit_code

    def pump(self, seconds=0.05):
        if self.fd is None:
            time.sleep(seconds)
            return
        if select.select([self.fd], [], [], seconds)[0]:
            try:
                part = os.read(self.fd, 8192)
            except OSError as error:
                if error.errno != errno.EIO:
                    raise
                part = b""
            self.output.extend(part)
            require(len(self.output) <= MAX_OUTPUT, "live_output_limit")

    def close(self):
        if self.fd is not None:
            os.close(self.fd)
            self.fd = None

    def dispose(self, pins):
        self.close()
        self.poll()
        for pin in reversed(pins):
            try:
                present = pin_state(pin) == "present"
            except RuntimeError as error:
                if str(error) != "owned_process_state_unknown":
                    raise
                present = False
            if present:
                try:
                    os.kill(pin["pid"], signal.SIGTERM)
                except ProcessLookupError:
                    pass
        for pin in reversed(pins):
            try:
                wait_pin_absent(pin, 3, self)
            except RuntimeError:
                try:
                    present = pin_state(pin) == "present"
                except RuntimeError as error:
                    if str(error) != "owned_process_state_unknown":
                        raise
                    present = False
                if present:
                    try:
                        os.kill(pin["pid"], signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                wait_pin_absent(pin, 3, self)
        self.poll()


def wait_output(live, marker, timeout):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        live.pump()
        if marker in live.output:
            return
        if pin_state(live.pin) == "absent":
            break
    raise RuntimeError("expected_live_output_not_observed")


def wait_host(live, previous=None, timeout=55):
    from verify_public_host import inspect
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        live.pump()
        state = inspect()
        if (state is not None and state["instance"] != previous
                and b"Press Ctrl+C to stop." in live.output):
            return state
        time.sleep(0.1)
    raise RuntimeError("owned_host_not_ready")


def wait_host_absent(instance, host_process=None, timeout=65):
    from verify_public_host import inspect
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        current = inspect()
        if current is None:
            if host_process is not None:
                wait_pin_absent(host_process, min(3, max(0.1, deadline - time.monotonic())))
            return
        require(current["instance"] == instance, "host_instance_changed")
        time.sleep(0.1)
    raise RuntimeError("owned_host_remained")


def recover_owned_host(instance):
    from verify_public_host import control, inspect
    current = inspect()
    if current is not None:
        require(current["instance"] == instance, "host_instance_changed")
        control({"kind": "stop", "instance": instance}, timeout=55)
    wait_host_absent(instance)


def recover_after_failure(passed, instance):
    if instance is not None and not passed:
        recover_owned_host(instance)


def lifecycle_chain(live, native, pins, evidence, scenario):
    js = direct_child(live.pin)
    require(js["ppid"] == live.pin["pid"] and "node" in Path(js["executable"]).name,
            "unexpected_js_launcher")
    pins.append(js)
    evidence.event("live_js_pinned", scenario=scenario, process=js)
    cli = direct_child(js, native)
    pins.append(cli)
    evidence.event("live_cli_pinned", scenario=scenario, process=cli)


def verify_host_lifecycle(evidence, environment, prefix, native):
    from host_process_observation import inspect_host_process
    from macos_startup_control import bundle_hash, inspect_startup
    from verify_public_host import inspect
    host_lifecycle_plan(evidence, prefix)
    require(inspect() is None, "preexisting_host")
    startup = inspect_startup(HOST_BUNDLE, "development")
    require(startup["registration"] in {"not_registered", "not_found"}
            and startup["hosting"] == {"kind": "absent"}, "preexisting_startup_or_host")
    installed_hash = bundle_hash(HOST_BUNDLE)
    base = npm_command(environment, "--prefix", str(prefix), "exec", "--yes=false", "--", "rdx")
    outcomes = []
    for scenario in ("ctrl_c", "terminal_close", "kill_outer_npm", "kill_js_launcher"):
        require(inspect() is None and bundle_hash(HOST_BUNDLE) == installed_hash, "lifecycle_precondition_changed")
        live, pins, instance, passed = None, [], None, False
        failed_before_cleanup = False
        try:
            live = LivePty([*base, "host"], environment, evidence, scenario)
            pins.append(live.pin)
            lifecycle_chain(live, native, pins, evidence, scenario)
            state = wait_host(live)
            instance = state["instance"]
            host_process = inspect_host_process(instance)
            startup_live = inspect_startup(HOST_BUNDLE, "development")
            require(startup_live["hosting"].get("instance") == instance, "startup_host_identity_mismatch")
            evidence.event("live_host_ready", scenario=scenario, hostProcess=host_process,
                           outputSha256=hashlib.sha256(live.output).hexdigest())
            if scenario == "ctrl_c":
                os.write(live.fd, b"\x03")
            elif scenario == "terminal_close":
                live.close()
            elif scenario == "kill_outer_npm":
                signal_pin(pins[0], signal.SIGKILL)
            else:
                signal_pin(pins[1], signal.SIGKILL)
            for pin in pins:
                wait_pin_absent(pin, live=live)
            wait_host_absent(instance, host_process)
            outcomes.append({"scenario": scenario, "result": "passed",
                             "processes": [{key: pin[key] for key in ("pid", "ppid", "started", "executable")}
                                           for pin in pins], "hostInstanceSha256": hashlib.sha256(instance.encode()).hexdigest()})
            evidence.event("live_scenario_passed", scenario=scenario,
                           outputSha256=hashlib.sha256(live.output).hexdigest())
            passed = True
        finally:
            failed_before_cleanup = sys.exc_info()[0] is not None
            cleanup_error = None
            try:
                recover_after_failure(passed, instance)
            except BaseException as error:
                cleanup_error = error
                evidence.event("live_host_cleanup_failed", scenario=scenario, error=type(error).__name__)
            finally:
                if live is not None:
                    try:
                        live.dispose(pins or [live.pin])
                    finally:
                        evidence.pty_output(scenario, live.output)
            if cleanup_error is not None and not failed_before_cleanup:
                raise RuntimeError("live_cleanup_unconfirmed") from cleanup_error
    require(inspect() is None, "host_present_before_listener_owner_death")
    live, pins = None, []
    try:
        live = LivePty([*base, "join", "--listen"], environment, evidence,
                       "idle_listener_kill_js_launcher")
        pins.append(live.pin)
        lifecycle_chain(live, native, pins, evidence, "idle_listener_kill_js_launcher")
        wait_output(live, b"Listening for newly available hosts.", 55)
        result = subprocess.run(["/usr/bin/pgrep", "-P", str(pins[2]["pid"])],
                                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                timeout=3, check=False)
        require(not result.stdout.split(), "listener_opened_managed_child")
        evidence.event("listener_baseline_ready", outputSha256=hashlib.sha256(live.output).hexdigest())
        signal_pin(pins[1], signal.SIGKILL)
        for pin in pins:
            wait_pin_absent(pin, live=live)
        require(inspect() is None, "listener_started_host")
        outcomes.append({"scenario": "idle_listener_kill_js_launcher", "result": "passed",
                         "processes": [{key: pin[key] for key in ("pid", "ppid", "started", "executable")}
                                       for pin in pins]})
    finally:
        if live is not None:
            try:
                live.dispose(pins or [live.pin])
            finally:
                evidence.pty_output("idle_listener_kill_js_launcher", live.output)
    final_startup = inspect_startup(HOST_BUNDLE, "development")
    require(final_startup == startup and inspect() is None and bundle_hash(HOST_BUNDLE) == installed_hash,
            "final_lifecycle_state_changed")
    evidence.report["checks"]["hostLifecycle"] = outcomes
    evidence.report["limitations"].append(
        "Owner-death coverage ends at outer npm and the direct JS launcher; deeper ancestor death is untested.")


def verify(stage, host_lifecycle):
    stage = owned_stage(stage)
    receipt, wrapper, native_package, native = validate_receipt(stage)
    manifest = validate_packages(wrapper, native_package, receipt)
    evidence_dir = stage / f"verification-{uuid.uuid4().hex}"
    evidence_dir.mkdir(mode=0o700)
    evidence = Evidence(evidence_dir, stage / "receipt.json")
    evidence.report["identity"] = {
        "verifierSha256": digest(Path(__file__)),
        "stageSourceTreeSha256": receipt["source"]["treeSha256"],
        "stagedBinarySha256": receipt["binary"]["sha256"],
        "buildKind": receipt["build"]["kind"],
        "sourceRelationship": receipt["build"]["sourceRelationship"],
    }
    if receipt["build"]["kind"] == "signed_prebuilt":
        evidence.report["limitations"].append(
            "The signed prebuilt CLI has no verified source attribution to the recorded checkout; this run proves local wrapper behavior only.")
        if receipt["build"]["prebuilt"]["signature"]["kind"] == "ad_hoc":
            evidence.report["limitations"].append(
                "The prebuilt CLI has an ad-hoc signature; it does not establish a stable TCC identity or release authenticity.")
    evidence.save()
    work = evidence_dir / "work"
    tarballs, cache, prefix = work / "tarballs", work / "cache", work / "prefix"
    for directory in (work, tarballs, cache, prefix):
        directory.mkdir(mode=0o700)
    environment = npm_environment(work, cache, prefix)
    try:
        packed = {}
        for name, package in (("wrapper", wrapper), ("native", native_package)):
            result = command(evidence, f"pack-{name}", npm_command(
                environment, "pack", str(package), "--json", "--pack-destination", str(tarballs)), environment)
            value = json.loads(result.stdout)
            require(type(value) is list and len(value) == 1 and type(value[0]) is dict, "invalid_npm_pack_json")
            packed[name] = tarballs / value[0]["filename"]
        require(packed["wrapper"].name == "panicisreal-rdx-0.2.0-preview.0.tgz"
                and packed["native"].name == "panicisreal-rdx-darwin-arm64-0.2.0-preview.0.tgz",
                "unexpected_tarball_name")
        evidence.report["checks"]["tarballs"] = {
            "wrapper": inspect_tarball(packed["wrapper"], WRAPPER_FILES, "package/bin/rdx.mjs", wrapper),
            "native": inspect_tarball(packed["native"], NATIVE_FILES, "package/bin/rdx", native_package,
                                      receipt["binary"]["sha256"]),
        }
        install = npm_command(environment, "--prefix", str(prefix), "install", "--no-audit", "--no-fund",
                              str(packed["native"]), str(packed["wrapper"]))
        command(evidence, "install", install, environment)
        installed = prefix / "node_modules/@getrdx/rdx-darwin-arm64/bin/rdx"
        metadata = regular(installed, executable=True)
        target = manifest["targets"]["darwin-arm64"]
        require(metadata.st_size == target["size"] and digest(installed) == target["sha256"],
                "installed_native_binary_mismatch")
        evidence.report["checks"]["cliParity"] = compare_cli(evidence, environment, native, prefix)
        evidence.report["checks"]["mutatedNative"] = verify_negative_hash(evidence, environment, prefix)
        evidence.report["checks"]["platform"] = {"system": platform.system(), "machine": platform.machine(),
                                                     "supported": platform.system() == "Darwin" and platform.machine() == "arm64"}
        if host_lifecycle:
            verify_host_lifecycle(evidence, environment, prefix, installed)
        evidence.report.update(result="passed", cleanup="command_process_groups_absent; artifacts_retained")
    except BaseException as error:
        evidence.report.update(result="failed", error=f"{type(error).__name__}:{error}", cleanup="artifacts_retained")
        raise
    finally:
        evidence.save()
    return evidence_dir


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--stage", type=Path, required=True)
    parser.add_argument("--host-lifecycle", action="store_true")
    arguments = parser.parse_args()
    require(Path.cwd().resolve() == project_codex(), "run_from_project_codex")
    require(sys.platform == "darwin" and platform.machine() == "arm64", "unsupported_preview_platform")
    evidence = verify(arguments.stage, arguments.host_lifecycle)
    print(json.dumps({"result": "passed", "evidence": str(evidence)}))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError, json.JSONDecodeError) as error:
        print(str(error), file=sys.stderr)
        raise SystemExit(1)
