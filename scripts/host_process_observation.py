"""Bind an installed development host instance to its same-user native process."""
from __future__ import annotations

import ctypes
import json
import math
import os
from pathlib import Path
import plistlib
import re
import selectors
import socket
import stat
import struct
import subprocess
import sys
import time

from verify_public_host import control_path


def require(condition, code):
    if not condition:
        raise RuntimeError(code)


def deadline_for(timeout):
    require(type(timeout) in (int, float) and math.isfinite(timeout) and 0 < timeout <= 3,
            'invalid_host_observation_timeout')
    require(sys.platform == 'darwin', 'unsupported_host_observation_platform')
    require(os.geteuid() != 0 and os.getuid() == os.geteuid(), 'host_observation_requires_user')
    return time.monotonic() + timeout


def remaining(deadline):
    value = deadline - time.monotonic()
    require(value > 0, 'host_observation_timeout')
    return value


def command(argv, deadline, limit):
    child = subprocess.Popen(argv, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                             env={**os.environ, 'LC_ALL': 'C'})
    chunks = {child.stdout: bytearray(), child.stderr: bytearray()}
    try:
        with selectors.DefaultSelector() as selector:
            for stream in chunks:
                selector.register(stream, selectors.EVENT_READ)
            while selector.get_map():
                for key, _ in selector.select(remaining(deadline)):
                    part = os.read(key.fileobj.fileno(), 8192)
                    if not part:
                        selector.unregister(key.fileobj)
                        continue
                    chunks[key.fileobj].extend(part)
                    require(sum(map(len, chunks.values())) <= limit, 'host_command_output_limit')
        code = child.wait(timeout=remaining(deadline))
        require(not chunks[child.stderr], 'host_command_stderr')
        return code, chunks[child.stdout].decode('utf-8', errors='strict')
    finally:
        cleanup_deadline = time.monotonic() + 1.0
        cleanup_uncertain = False
        try:
            if child.poll() is None:
                try:
                    child.kill()
                except ProcessLookupError:
                    pass
                child.wait(timeout=max(0.0, cleanup_deadline - time.monotonic()))
        except (OSError, subprocess.SubprocessError):
            cleanup_uncertain = True
        finally:
            for stream in chunks:
                try:
                    stream.close()
                except OSError:
                    cleanup_uncertain = True
        require(not cleanup_uncertain, 'host_command_cleanup_uncertain')


def installed_executable():
    bundle = Path.home() / 'Applications/RDX Host Development.app'
    descriptor = os.open(bundle / 'Contents/Info.plist', os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(descriptor, 'rb') as source:
        metadata = os.fstat(source.fileno())
        require(stat.S_ISREG(metadata.st_mode) and 0 < metadata.st_size <= 65536,
                'invalid_host_bundle_plist')
        content = source.read(65537)
        require(len(content) <= 65536, 'invalid_host_bundle_plist')
        info = plistlib.loads(content)
    name = info.get('CFBundleExecutable') if type(info) is dict else None
    require(type(name) is str and 0 < len(name) <= 255 and name.strip() == name
            and name not in {'.', '..'}
            and not any(char in '/\\:' or ord(char) < 32 or ord(char) == 127 for char in name),
            'invalid_host_bundle_executable')
    expected = bundle / 'Contents/MacOS' / name
    require(expected.resolve(strict=True) == expected, 'noncanonical_host_executable')
    return str(expected)


def process_identity(pid, executable, deadline):
    code, output = command(['/bin/ps', '-ww', '-p', str(pid), '-o',
                            'pid=,ppid=,uid=,lstart=,stat=,comm='], deadline, 16384)
    require(code == 0 and len(output.splitlines()) == 1, 'host_process_missing')
    match = re.fullmatch(r'\s*(\d+)\s+(\d+)\s+(\d+)\s+(.{24})\s+(\S+)\s+([^\r\n]+)\n?', output)
    require(match is not None, 'invalid_host_process_metadata')
    found, parent, uid = map(int, (match[1], match[2], match[3]))
    require(found == pid and 0 <= parent < 2**31 and uid == os.geteuid()
            and 'Z' not in match[5] and match[6] == executable, 'host_process_identity_mismatch')
    return {'pid': found, 'ppid': parent, 'started': match[4], 'executable': match[6], 'uid': uid}


def endpoint_identity(path):
    directory, endpoint = path.parent.lstat(), path.lstat()
    require(stat.S_ISDIR(directory.st_mode) and directory.st_uid == os.geteuid()
            and stat.S_IMODE(directory.st_mode) == 0o700, 'unsafe_host_runtime')
    require(stat.S_ISSOCK(endpoint.st_mode) and endpoint.st_uid == os.geteuid()
            and stat.S_IMODE(endpoint.st_mode) == 0o600, 'unsafe_host_endpoint')
    return tuple((item.st_dev, item.st_ino, item.st_mode, item.st_uid) for item in (directory, endpoint))


def peer_pid(sock):
    libc = ctypes.CDLL('/usr/lib/libSystem.B.dylib', use_errno=True)
    getpeereid = libc.getpeereid
    getpeereid.argtypes = [ctypes.c_int, ctypes.POINTER(ctypes.c_uint), ctypes.POINTER(ctypes.c_uint)]
    getpeereid.restype = ctypes.c_int
    uid, gid = ctypes.c_uint(), ctypes.c_uint()
    require(getpeereid(sock.fileno(), ctypes.byref(uid), ctypes.byref(gid)) == 0,
            'host_peer_credentials_unavailable')
    require(uid.value == os.geteuid(), 'host_peer_uid_mismatch')
    # Darwin sys/un.h defines SOL_LOCAL=0 and LOCAL_PEERPID=2, distinct from PEEREPID=3.
    value = sock.getsockopt(0, 2, ctypes.sizeof(ctypes.c_int))
    require(len(value) == ctypes.sizeof(ctypes.c_int), 'invalid_host_peer_pid')
    pid = struct.unpack('@i', value)[0]
    require(0 < pid < 2**31, 'invalid_host_peer_pid')
    return pid


def receive_exact(sock, size, deadline):
    data = bytearray()
    while len(data) < size:
        sock.settimeout(remaining(deadline))
        part = sock.recv(size - len(data))
        require(part, 'host_control_closed')
        data.extend(part)
    return bytes(data)


def reject_json_constant(_):
    raise RuntimeError('invalid_host_control_json')


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        require(key not in result, 'duplicate_host_control_field')
        result[key] = value
    return result


def inspect_host_process(expected_instance, timeout=3.0):
    try:
        deadline = deadline_for(timeout)
        require(type(expected_instance) is str and re.fullmatch(r'[a-f0-9]{64}', expected_instance),
                'invalid_host_instance')
        executable, path = installed_executable(), control_path()
        endpoint = endpoint_identity(path)
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
            sock.settimeout(remaining(deadline))
            sock.connect(str(path))
            pid = peer_pid(sock)
            before = process_identity(pid, executable, deadline)
            body = b'{"schema_version":4,"kind":"inspect"}'
            sock.settimeout(remaining(deadline))
            sock.sendall(struct.pack('>I', len(body)) + body)
            size = struct.unpack('>I', receive_exact(sock, 4, deadline))[0]
            require(0 < size <= 16384, 'invalid_host_control_frame')
            state = json.loads(receive_exact(sock, size, deadline), object_pairs_hook=unique_object,
                               parse_constant=reject_json_constant)
            require(type(state) is dict and set(state) == {'schema_version', 'kind', 'instance', 'snapshot'}
                    and type(state['schema_version']) is int and state['schema_version'] == 4
                    and state['kind'] == 'host_state' and state['instance'] == expected_instance
                    and type(state['snapshot']) is dict, 'host_control_instance_mismatch')
            require(process_identity(pid, executable, deadline) == before,
                    'host_process_changed')
            require(endpoint_identity(path) == endpoint, 'host_control_endpoint_changed')
            remaining(deadline)
            return {**before, 'instance': expected_instance}
    except (OSError, ValueError, TypeError, KeyError, OverflowError, RecursionError, subprocess.SubprocessError,
            plistlib.InvalidFileException):
        raise RuntimeError('host_inspection_failed') from None
