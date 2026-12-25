#!/usr/bin/env python3
"""Read the installed macOS host startup state through its authenticated control entry."""

import hashlib
import ctypes
import ipaddress
import json
import os
import platform
from pathlib import Path
import plistlib
import secrets
import socket
import stat
import struct
import subprocess
import time
import re
from enum import IntEnum

from rdx_runtime import runtime_directory


MAX_FRAME = 16 * 1024
CONTROL_PROTOCOL = 4
CURRENT_COMPONENT_VERSION = "0.3.0"


class _InspectionProtocol(IntEnum):
    V2 = 2
    V3 = 3
    CURRENT = CONTROL_PROTOCOL


# The last stable release, kept inspectable for replacement once CURRENT_COMPONENT_VERSION
# moves to a newer (pre)release.
PREVIOUS_COMPONENT_VERSION = "0.1.0"

# The one version that was also built with session protocol 3, before its protocol became 4.
SESSION_3_BUILD_VERSION = "0.2.0-rc.1"


def _profiles(current_version):
    current = (_InspectionProtocol.CURRENT, current_version, 4, 6)
    previous = PREVIOUS_COMPONENT_VERSION
    installed = (
        current,
        # Builds of 0.2.0-rc.1 from before session protocol 4 are installed on development
        # machines. Such a host speaks the current control protocol, so it can be inspected
        # for replacement but is never treated as current.
        (_InspectionProtocol.CURRENT, SESSION_3_BUILD_VERSION, 3, 6),
        (_InspectionProtocol.CURRENT, previous, 3, 6),
        # The media-ABI-5 host already speaks the current control protocol, so it
        # can be inspected for replacement but is never treated as current.
        (_InspectionProtocol.CURRENT, previous, 3, 5),
        (_InspectionProtocol.V3, previous, 2, 5),
        (_InspectionProtocol.V2, previous, 2, 5),
    )
    return current, installed


_CURRENT_PROFILE, _INSTALLED_PROFILES = _profiles(CURRENT_COMPONENT_VERSION)

CHANNELS = {
    # Apple Development locally, Developer ID when published (scripts/update_macos_host.py).
    "development": ("RDX Host Development.app", ("Apple Development:", "Developer ID Application:")),
    "release": ("RDX Host.app", "Developer ID Application:"),
}


def _run(argv, timeout=10):
    result = subprocess.run(argv, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, timeout=timeout, check=False)
    if result.returncode:
        raise RuntimeError(f"command_failed:{Path(argv[0]).name}:{result.returncode}")
    return result.stderr


def _validate_bundle(bundle, channel):
    if channel not in CHANNELS:
        raise ValueError("unsupported_channel")
    bundle = Path(bundle)
    expected = Path.home() / "Applications" / CHANNELS[channel][0]
    if bundle != expected or bundle.resolve(strict=True) != expected:
        raise RuntimeError("startup_control_requires_stable_installed_bundle")
    executable = bundle / "Contents/MacOS/rdx-host"
    if executable.resolve(strict=True) != executable or not executable.is_file():
        raise RuntimeError("invalid_startup_control_executable")
    with executable.open("rb") as source:
        header = source.read(32)
    cpu = {"arm64": 0x100000c, "x86_64": 0x1000007}.get(platform.machine())
    if (len(header) != 32 or header[:4] != b"\xcf\xfa\xed\xfe"
            or struct.unpack_from("<I", header, 4)[0] != cpu
            or struct.unpack_from("<I", header, 12)[0] != 2):
        raise RuntimeError("invalid_startup_control_executable_architecture")
    plist = bundle / "Contents/Info.plist"
    descriptor = os.open(plist, os.O_RDONLY | os.O_NOFOLLOW)
    with os.fdopen(descriptor, "rb") as source:
        metadata = os.fstat(source.fileno())
        if not stat.S_ISREG(metadata.st_mode) or not 0 < metadata.st_size <= 65536:
            raise RuntimeError("invalid_installed_startup_plist")
        info = plistlib.loads(source.read(65537))
    if (type(info) is not dict or info.get("CFBundleIdentifier") != f"dev.panicisreal.rdx.host.{channel}"
            or info.get("CFBundleExecutable") != "rdx-host"):
        raise RuntimeError("installed_startup_identity_mismatch")
    requirement = f'=identifier "dev.panicisreal.rdx.host.{channel}" and anchor apple generic'
    _run(["/usr/bin/codesign", "--verify", "--deep", "--strict", "-R", requirement, str(bundle)])
    details = _run(["/usr/bin/codesign", "--display", "--verbose=4", str(bundle)]).decode(errors="replace")
    authority = CHANNELS[channel][1]
    if authority is not None and not any(
            line.removeprefix("Authority=").startswith(authority)
            for line in details.splitlines() if line.startswith("Authority=")):
        raise RuntimeError("installed_startup_signing_channel_mismatch")
    capability_path = bundle / "Contents/Resources/rdx-startup.json"
    if capability_path.resolve(strict=True) != capability_path:
        raise RuntimeError("invalid_installed_startup_capability_path")
    descriptor = os.open(capability_path, os.O_RDONLY | os.O_NOFOLLOW)
    with os.fdopen(descriptor, "rb") as source:
        metadata = os.fstat(source.fileno())
        if not stat.S_ISREG(metadata.st_mode) or not 0 < metadata.st_size <= 4096:
            raise RuntimeError("invalid_installed_startup_capability")
        capability = _decode_json(source.read(4097))
    expected_capability = {
        "schema_version": 1,
        "startup_api": 1,
        "agent_plist": f"dev.panicisreal.rdx.host.{channel}.startup.plist",
        "lifetime_transfer": True,
        "minimum_os": "13.0",
    }
    if (type(capability) is not dict or set(capability) != set(expected_capability)
            or type(capability["schema_version"]) is not int
            or type(capability["startup_api"]) is not int
            or type(capability["agent_plist"]) is not str
            or type(capability["lifetime_transfer"]) is not bool
            or type(capability["minimum_os"]) is not str
            or capability != expected_capability):
        raise RuntimeError("installed_startup_capability_mismatch")
    return executable


def _component_protocol(bundle, channel):
    return _component_profile(bundle, channel)[0]


def _component_profile(bundle, channel):
    path = bundle / "Contents/Resources/rdx-component.json"
    if path.resolve(strict=True) != path:
        raise RuntimeError("invalid_installed_component_path")
    descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
    with os.fdopen(descriptor, "rb") as source:
        metadata = os.fstat(source.fileno())
        if not stat.S_ISREG(metadata.st_mode) or not 0 < metadata.st_size <= 16384:
            raise RuntimeError("invalid_installed_component_manifest")
        manifest = _decode_json(source.read(16385))
    architecture = {"arm64": "aarch64", "x86_64": "x86_64"}.get(platform.machine())
    for profile in _INSTALLED_PROFILES:
        protocol, version, session_protocol, media_abi = profile
        expected = {"component": "host", "version": version, "channel": channel,
                    "architecture": architecture, "control_protocol": int(protocol),
                    "session_protocol": session_protocol, "media_abi": media_abi}
        if (architecture is not None and type(manifest) is dict and set(manifest) == set(expected)
                and all(type(manifest[key]) is type(value) and manifest[key] == value
                        for key, value in expected.items())):
            return profile
    # A host of an earlier build that speaks today's protocols is inspectable whatever its
    # version, so a version bump never strands the previous build. It is never current.
    current_protocol, _, session_protocol, media_abi = _CURRENT_PROFILE
    expected = {"component": "host", "channel": channel, "architecture": architecture,
                "control_protocol": int(current_protocol),
                "session_protocol": session_protocol, "media_abi": media_abi}
    if (architecture is not None and type(manifest) is dict
            and set(manifest) == set(expected) | {"version"}
            and _is_version(manifest["version"])
            and all(type(manifest[key]) is type(value) and manifest[key] == value
                    for key, value in expected.items())):
        return (current_protocol, manifest["version"], session_protocol, media_abi)
    raise RuntimeError("unsupported_installed_component_profile")


def _is_version(value):
    return (type(value) is str
            and re.fullmatch(r"\d{1,4}\.\d{1,4}\.\d{1,4}(-[0-9A-Za-z.]{1,32})?", value) is not None)


def _unique_object(pairs):
    value = {}
    for key, item in pairs:
        if key in value:
            raise RuntimeError("duplicate_startup_control_field")
        value[key] = item
    return value


def _reject_constant(_):
    raise RuntimeError("invalid_startup_control_json")


def _decode_json(body):
    return json.loads(body, object_pairs_hook=_unique_object, parse_constant=_reject_constant)


def _remaining(deadline):
    value = deadline - time.monotonic()
    if value <= 0:
        raise TimeoutError("startup_control_deadline_exceeded")
    return value


def _receive(stream, deadline, protocol=_InspectionProtocol.CURRENT):
    def exact(size):
        value = bytearray()
        while len(value) < size:
            stream.settimeout(_remaining(deadline))
            part = stream.recv(size - len(value))
            if not part:
                raise RuntimeError("startup_control_closed_mid_frame")
            value.extend(part)
        return bytes(value)
    size = struct.unpack(">I", exact(4))[0]
    if not 0 < size <= MAX_FRAME:
        raise RuntimeError("invalid_startup_control_frame_length")
    value = _decode_json(exact(size))
    if type(value) is not dict or type(value.get("schema_version")) is not int or value.get("schema_version") != protocol:
        raise RuntimeError("invalid_startup_control_message")
    return value


def _send_inspect(stream, nonce, protocol):
    body = json.dumps({"schema_version": int(protocol), "kind": "startup_request",
                       "nonce": nonce, "action": "inspect"}, separators=(",", ":")).encode()
    if len(body) > MAX_FRAME:
        raise RuntimeError("startup_control_request_too_large")
    stream.sendall(struct.pack(">I", len(body)) + body)


def _validate_report(report, protocol=_InspectionProtocol.CURRENT):
    if type(report) is not dict or set(report) != {"registration", "hosting"}:
        raise RuntimeError("invalid_startup_report")
    if report["registration"] not in {
            "not_registered", "enabled", "requires_approval", "not_found", "unavailable"}:
        raise RuntimeError("invalid_startup_registration")
    hosting = report["hosting"]
    if type(hosting) is not dict or hosting.get("kind") not in {"absent", "live"}:
        raise RuntimeError("invalid_startup_hosting")
    if hosting["kind"] == "absent":
        if set(hosting) != {"kind"}:
            raise RuntimeError("invalid_absent_startup_hosting")
        return report
    if set(hosting) != {"kind", "instance", "lifetime", "snapshot"}:
        raise RuntimeError("invalid_live_startup_hosting")
    if type(hosting["instance"]) is not str or re.fullmatch(r"[a-f0-9]{64}", hosting["instance"]) is None:
        raise RuntimeError("invalid_startup_instance")
    lifetime = hosting["lifetime"]
    if type(lifetime) is not dict or lifetime.get("kind") not in {"terminal", "native", "stopping"}:
        raise RuntimeError("invalid_startup_lifetime")
    expected = {"kind", "transfer_ready"} if lifetime["kind"] == "terminal" else {"kind"}
    if set(lifetime) != expected or ("transfer_ready" in lifetime and type(lifetime["transfer_ready"]) is not bool):
        raise RuntimeError("invalid_startup_lifetime_fields")
    if protocol is _InspectionProtocol.V2:
        _validate_snapshot_v2(hosting["snapshot"])
    elif protocol is _InspectionProtocol.V3:
        _validate_snapshot_v3(hosting["snapshot"])
    else:
        _validate_snapshot(hosting["snapshot"])
    return report


def _validate_snapshot_v2(snapshot):
    if type(snapshot) is not dict or set(snapshot) != {
            "address", "listener", "screen_capture", "accessibility", "desktop", "occupancy"}:
        raise RuntimeError("invalid_startup_snapshot")
    address = snapshot["address"]
    if address is not None:
        if type(address) is not str:
            raise RuntimeError("invalid_startup_address")
        try:
            if address.startswith("["):
                host, port = address[1:].split("]:", 1)
            else:
                host, port = address.rsplit(":", 1)
            ipaddress.ip_address(host)
            if not 0 <= int(port) <= 65535 or str(int(port)) != port:
                raise ValueError
        except ValueError as error:
            raise RuntimeError("invalid_startup_address") from error
    allowed = {
        "listener": {"starting", "listening", "stopping", "stopped", "failed"},
        "screen_capture": {"unknown", "granted", "not_granted"},
        "accessibility": {"unknown", "granted", "not_granted"},
        "desktop": {"not_attempted", "verification_pending", "capture_observed",
                    "capture_observed_input_ready", "operation_failed"},
        "occupancy": {"vacant", "admitting", "in_use", "draining", "cleanup_uncertain"},
    }
    if any(type(snapshot[key]) is not str or snapshot[key] not in values for key, values in allowed.items()):
        raise RuntimeError("invalid_startup_snapshot_state")


def _validate_snapshot_v3(snapshot):
    extra = {"event_posting", "permission_phase"}
    if type(snapshot) is not dict or not extra <= snapshot.keys():
        raise RuntimeError("invalid_startup_snapshot")
    _validate_snapshot_v2({key: value for key, value in snapshot.items() if key not in extra})
    if (type(snapshot["event_posting"]) is not str
            or snapshot["event_posting"] not in {"unknown", "granted", "not_granted"}
            or type(snapshot["permission_phase"]) is not str
            or snapshot["permission_phase"] not in {"checking", "guiding", "ready", "restart_offered",
                "restarting", "restart_required", "stopping", "cleanup_uncertain"}):
        raise RuntimeError("invalid_startup_snapshot_state")


MAX_GUEST_LINKS = 16


def _validate_guest_links(guest_links):
    if guest_links is None:
        return
    if type(guest_links) is not dict or set(guest_links) != {"live", "guest"}:
        raise RuntimeError("invalid_startup_guest_links")
    live, guest = guest_links["live"], guest_links["guest"]
    if type(live) is not int or not 0 <= live <= MAX_GUEST_LINKS:
        raise RuntimeError("invalid_startup_guest_links")
    if guest is not None:
        if (live == 0 or type(guest) is not dict or set(guest) != {"input", "sound"}
                or type(guest["input"]) is not bool or type(guest["sound"]) is not bool):
            raise RuntimeError("invalid_startup_guest_links")


def _validate_session(session):
    if session is None:
        return
    if type(session) is not int or not 0 <= session <= (1 << 64) - 1:
        raise RuntimeError("invalid_startup_session")


def _validate_snapshot(snapshot):
    extra = {"endpoints", "pairing"}
    optional = {"guest_links", "session"}
    if type(snapshot) is not dict or not extra <= snapshot.keys():
        raise RuntimeError("invalid_startup_snapshot")
    _validate_snapshot_v3({key: value for key, value in snapshot.items() if key not in extra | optional})
    if "guest_links" in snapshot:
        _validate_guest_links(snapshot["guest_links"])
    if "session" in snapshot:
        _validate_session(snapshot["session"])
    if type(snapshot["pairing"]) is not str or snapshot["pairing"] not in {"unavailable", "closed", "open", "unsupported_storage", "unsafe_storage", "corrupt_storage", "storage_failed", "worker_failed"}:
        raise RuntimeError("invalid_startup_pairing_state")
    endpoints = snapshot["endpoints"]
    if type(endpoints) is not list or len(endpoints) > 32:
        raise RuntimeError("invalid_startup_endpoints")
    sample = {key: value for key, value in snapshot.items()
              if key not in extra | optional | {"event_posting", "permission_phase"}}
    for endpoint in endpoints:
        if type(endpoint) is not dict or set(endpoint) != {"transport", "address"} or endpoint["transport"] not in {"tailscale", "lan"}:
            raise RuntimeError("invalid_startup_endpoint")
        sample["address"] = endpoint["address"]
        if sample["address"] is None:
            raise RuntimeError("invalid_startup_endpoint")
        _validate_snapshot_v2(sample)


def _peer_pid(stream):
    libc = ctypes.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True)
    getpeereid = libc.getpeereid
    getpeereid.argtypes = [ctypes.c_int, ctypes.POINTER(ctypes.c_uint), ctypes.POINTER(ctypes.c_uint)]
    getpeereid.restype = ctypes.c_int
    uid, gid = ctypes.c_uint(), ctypes.c_uint()
    if getpeereid(stream.fileno(), ctypes.byref(uid), ctypes.byref(gid)) != 0:
        raise RuntimeError("startup_control_peer_credentials_unavailable")
    if uid.value != os.geteuid():
        raise RuntimeError("startup_control_peer_uid_mismatch")
    value = stream.getsockopt(0, 2, ctypes.sizeof(ctypes.c_int))
    if len(value) != ctypes.sizeof(ctypes.c_int):
        raise RuntimeError("invalid_startup_control_peer_pid")
    pid = struct.unpack("@i", value)[0]
    if not 0 < pid < 2**31:
        raise RuntimeError("invalid_startup_control_peer_pid")
    return pid


def _process_command(pid, executable, nonce, deadline):
    library = ctypes.CDLL("/usr/lib/libproc.dylib", use_errno=True)
    library.proc_pidpath.argtypes = [ctypes.c_int, ctypes.c_void_p, ctypes.c_uint32]
    path = ctypes.create_string_buffer(4096)
    if library.proc_pidpath(pid, path, len(path)) <= 0 or path.value != os.fsencode(executable):
        raise RuntimeError("startup_control_process_identity_mismatch")
    result = subprocess.run(["/bin/ps", "-ww", "-p", str(pid), "-o", "uid=,command="],
                            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, timeout=min(3, _remaining(deadline)),
                            check=False)
    line = result.stdout.decode(errors="strict").strip()
    match = re.fullmatch(r"(\d+)\s+(.+)", line)
    if result.returncode or match is None or int(match[1]) != os.geteuid():
        raise RuntimeError("startup_control_process_identity_mismatch")
    command = match[2]
    if "startup-control" not in command or str(executable) not in command or nonce not in command:
        raise RuntimeError("startup_control_process_arguments_mismatch")


def _wait_process_exit(pid, deadline):
    while time.monotonic() < deadline:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return
        time.sleep(0.02)
    raise TimeoutError("startup_control_peer_did_not_exit")


def inspect_startup(bundle: Path, channel: str, timeout=75) -> dict:
    digest = bundle_hash(bundle)
    executable = _validate_bundle(bundle, channel)
    if _component_profile(bundle, channel) != _CURRENT_PROFILE:
        raise RuntimeError("current_startup_control_required")
    return _inspect_startup(bundle, channel, executable, _InspectionProtocol.CURRENT, digest, timeout)


def inspect_startup_for_update(bundle: Path, channel: str, timeout=75, runtime=None) -> dict:
    """Inspects an installed host of this or an earlier build. `runtime` names the directory of the inspection's
    socket for a host from before the runtime directory's rule (`rdx_runtime.legacy_runtime_directory`)."""
    digest = bundle_hash(bundle)
    executable = _validate_bundle(bundle, channel)
    protocol = _component_protocol(bundle, channel)
    return _inspect_startup(bundle, channel, executable, protocol, digest, timeout, runtime)


def _inspect_startup(bundle, channel, executable, protocol, digest, timeout, runtime=None):
    deadline = time.monotonic() + timeout
    nonce = secrets.token_hex(32)
    runtime = runtime or runtime_directory(channel)
    try:
        runtime.mkdir(mode=0o700)
    except FileExistsError:
        pass
    metadata = runtime.lstat()
    if not stat.S_ISDIR(metadata.st_mode) or metadata.st_uid != os.geteuid() or stat.S_IMODE(metadata.st_mode) != 0o700:
        raise RuntimeError("unsafe_startup_runtime_directory")
    path = runtime / f"inspect-{nonce[:16]}.sock"
    listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    process = None
    endpoint_identity = None
    try:
        listener.bind(str(path))
        os.chmod(path, 0o600)
        endpoint = path.lstat()
        if not stat.S_ISSOCK(endpoint.st_mode) or endpoint.st_uid != os.geteuid() or stat.S_IMODE(endpoint.st_mode) != 0o600:
            raise RuntimeError("unsafe_startup_control_socket")
        endpoint_identity = (endpoint.st_dev, endpoint.st_ino, endpoint.st_mode, endpoint.st_uid)
        listener.listen(1)
        listener.settimeout(_remaining(deadline))
        if (_validate_bundle(bundle, channel) != executable
                or _component_protocol(bundle, channel) is not protocol or bundle_hash(bundle) != digest):
            raise RuntimeError("installed_startup_component_changed")
        process = subprocess.Popen(["/usr/bin/open", "-n", "-g", "-a", str(bundle), "--args",
                                    "startup-control", str(path), nonce],
                                   stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                   stderr=subprocess.PIPE)
        stream, _ = listener.accept()
        with stream:
            peer = _peer_pid(stream)
            _process_command(peer, executable, nonce, deadline)
            hello = _receive(stream, deadline, protocol)
            if hello != {"schema_version": int(protocol), "kind": "startup_hello", "nonce": nonce}:
                raise RuntimeError("startup_control_nonce_mismatch")
            _send_inspect(stream, nonce, protocol)
            result = _receive(stream, deadline, protocol)
            if set(result) != {"schema_version", "kind", "nonce", "report"} or result.get("kind") != "startup_result" or result.get("nonce") != nonce:
                raise RuntimeError("invalid_startup_control_result")
            report = _validate_report(result["report"], protocol)
        _wait_process_exit(peer, deadline)
        stdout, stderr = process.communicate(timeout=_remaining(deadline))
        if process.returncode or stdout or stderr:
            raise RuntimeError(f"startup_control_process_failed:{process.returncode}")
        return report
    except subprocess.TimeoutExpired as error:
        raise TimeoutError("startup_control_process_timeout") from error
    finally:
        if process is not None and process.poll() is None:
            process.terminate()
            try:
                process.wait(3)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(3)
        listener.close()
        try:
            endpoint = path.lstat()
            current_identity = (endpoint.st_dev, endpoint.st_ino, endpoint.st_mode, endpoint.st_uid)
            if endpoint_identity is not None and current_identity == endpoint_identity:
                path.unlink()
            else:
                raise RuntimeError("startup_control_socket_ownership_changed")
        except FileNotFoundError:
            pass


def bundle_hash(bundle: Path) -> str:
    if Path(bundle).absolute() != Path(bundle).resolve(strict=True):
        raise RuntimeError("installed_bundle_contains_symlink")
    digest = hashlib.sha256()
    for path in [Path(bundle), *sorted(Path(bundle).rglob("*"))]:
        metadata = path.lstat()
        if not (stat.S_ISREG(metadata.st_mode) or stat.S_ISDIR(metadata.st_mode)):
            raise RuntimeError("installed_bundle_contains_special_file")
        digest.update(str(path.relative_to(bundle)).encode() + b"\0")
        digest.update(str(stat.S_IMODE(metadata.st_mode)).encode() + b"\0")
        if stat.S_ISREG(metadata.st_mode):
            digest.update(hashlib.sha256(path.read_bytes()).digest())
    return digest.hexdigest()
