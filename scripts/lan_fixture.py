"""Native scratch and ACL fixtures shared by the LAN process verifiers."""

import argparse
import os
from pathlib import Path
import platform
import re
import stat
import struct
import subprocess
import sys


def scratch_parent(value):
    try:
        path = Path(value)
        if not path.is_absolute() or str(path.resolve(strict=True)) != str(value):
            raise ValueError("scratch parent must be an absolute canonical path")
        if not path.is_dir():
            raise ValueError("scratch parent must be an existing directory")
        return path
    except (OSError, ValueError, RuntimeError) as error:
        raise argparse.ArgumentTypeError(str(error)) from error


def add_scratch_argument(parser):
    if sys.platform not in {"darwin", "linux"}:
        parser.error("LAN process verification requires macOS or Linux")
    parser.add_argument(
        "--scratch-parent", type=scratch_parent,
        default="/private/tmp" if sys.platform == "darwin" else "/tmp",
        help="existing canonical directory for exact disposable roots",
    )


def linux_filesystem_stat(descriptor):
    argv = ["stat", "--file-system", "--format=%T\n%t", "--", f"/proc/self/fd/{descriptor}"]
    completed = subprocess.run(
        argv, pass_fds=(descriptor,), capture_output=True, timeout=5, check=True,
    )
    if len(completed.stdout) > 4096 or len(completed.stderr) > 4096:
        raise ValueError("native filesystem stat exceeded the output bound")
    filesystem, magic = completed.stdout.decode("ascii").strip().splitlines()
    return {"type": filesystem, "magic_hex": magic, "argv": argv}


def linux_proc_bytes(path, limit):
    descriptor = os.open(path, os.O_RDONLY | os.O_CLOEXEC | os.O_NOFOLLOW | os.O_NONBLOCK)
    try:
        if not stat.S_ISREG(os.fstat(descriptor).st_mode):
            raise ValueError("mount evidence must be a regular procfs file")
        if int(linux_filesystem_stat(descriptor)["magic_hex"], 16) != 0x9FA0:
            raise ValueError("mount evidence must come from genuine procfs")
        with os.fdopen(descriptor, "rb", closefd=False) as stream:
            data = stream.read(limit + 1)
        if len(data) > limit:
            raise ValueError("mount evidence exceeded the input bound")
        if not data or not data.endswith(b"\n"):
            raise ValueError("mount evidence is empty or truncated")
        return data
    finally:
        os.close(descriptor)


def linux_mount_evidence(descriptor, metadata, filesystem):
    fdinfo = linux_proc_bytes(f"/proc/thread-self/fdinfo/{descriptor}", 64 * 1024)
    ids = [line.split(b":", 1)[1].strip() for line in fdinfo.splitlines()
           if line.startswith(b"mnt_id:")]
    if len(ids) != 1 or not ids[0].isdigit() or len(ids[0]) > 20:
        raise ValueError("directory descriptor lacks one native mount ID")
    mount_id = int(ids[0])
    if mount_id > 2**64 - 1:
        raise ValueError("native mount ID exceeded the integer bound")
    device = (os.major(metadata.st_dev), os.minor(metadata.st_dev))
    matches = []
    data = linux_proc_bytes("/proc/thread-self/mountinfo", 1024 * 1024)
    for line in data.splitlines():
        sections = line.split(b" - ")
        if len(sections) != 2:
            raise ValueError("malformed native mount evidence")
        fields, native = (section.split() for section in sections)
        if len(fields) < 6 or len(native) != 3:
            raise ValueError("malformed native mount record")
        numbers = [fields[0], fields[1], *fields[2].split(b":")]
        if len(numbers) != 4 or not all(number.isdigit() and len(number) <= 20 for number in numbers):
            raise ValueError("malformed native mount identity")
        identity = [int(number) for number in numbers]
        if any(value > 2**bits - 1 for value, bits in zip(identity, (64, 64, 32, 32))):
            raise ValueError("native mount identity exceeded the integer bound")
        if identity[0] != mount_id:
            continue
        devices_match = tuple(identity[2:]) == device
        btrfs = native[0] == b"btrfs" and int(filesystem["magic_hex"], 16) == 0x9123683E
        # Btrfs getattr reports the subvolume's anon_dev; mountinfo reports sb->s_dev.
        if not devices_match and not btrfs:
            raise ValueError("descriptor and mount record devices differ")
        mount_path = re.sub(
            rb"\\([0-7]{3})", lambda match: bytes([int(match[1], 8)]), fields[4],
        )
        matches.append({
            "mount_id": mount_id, "device_major": device[0], "device_minor": device[1],
            "mount_device_major": identity[2], "mount_device_minor": identity[3],
            "devices_match": devices_match,
            "path": os.fsdecode(mount_path), "options": fields[5].decode("ascii"),
            "filesystem": native[0].decode("ascii"), "super_options": os.fsdecode(native[2]),
            "identity_source": "/proc/thread-self/fdinfo", "record_source": "/proc/thread-self/mountinfo",
        })
    if len(matches) != 1:
        raise ValueError("directory descriptor must match exactly one native mount record")
    return matches[0]


def runtime_evidence(parent):
    descriptor = None
    if sys.platform == "linux":
        descriptor = os.open(parent, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC)
    try:
        metadata = os.fstat(descriptor) if descriptor is not None else parent.stat()
        result = {
            "platform": sys.platform, "kernel_release": platform.release(),
            "machine": platform.machine(), "effective_uid": os.geteuid(),
            "scratch_parent": str(parent), "device": metadata.st_dev,
            "inode": metadata.st_ino, "uid": metadata.st_uid,
            "mode": stat.S_IMODE(metadata.st_mode),
            "mount_flags": (os.fstatvfs(descriptor) if descriptor is not None else os.statvfs(parent)).f_flag,
        }
        if sys.platform == "linux":
            result["filesystem"] = linux_filesystem_stat(descriptor)
            result["mount"] = linux_mount_evidence(descriptor, metadata, result["filesystem"])
        else:
            argv = ["df", "-P", str(parent)]
            completed = subprocess.run(argv, capture_output=True, timeout=5, check=True)
            if len(completed.stdout) > 4096 or len(completed.stderr) > 4096:
                raise ValueError("native mount evidence exceeded the output bound")
            result["mount"] = {"argv": argv, "stdout": completed.stdout.decode()}
        return result
    finally:
        if descriptor is not None:
            os.close(descriptor)


def linux_acl_snapshot(path, *, default=False):
    attribute = "system.posix_acl_default" if default else "system.posix_acl_access"
    descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC)
    try:
        metadata = os.fstat(descriptor)
        value = os.getxattr(descriptor, attribute)
        if not value:
            raise ValueError("synthetic ACL fixture has no ACL bytes")
        return {
            "path": str(path), "attribute": attribute, "xattr_hex": value.hex(),
            "device": metadata.st_dev, "inode": metadata.st_ino,
            "uid": metadata.st_uid, "mode": stat.S_IMODE(metadata.st_mode),
            "kind": stat.S_IFMT(metadata.st_mode), "nlink": metadata.st_nlink,
        }
    finally:
        os.close(descriptor)


def create_linux_acl(path, *, default=False):
    mode = 0o700 if default else 0o600
    attribute = "system.posix_acl_default" if default else "system.posix_acl_access"
    synthetic_uid = 424242 if os.geteuid() != 424242 else 424243
    entries = [(1, 7 if default else 6, 0xFFFFFFFF), (2, 4, synthetic_uid),
               (4, 0, 0xFFFFFFFF), (16, 0, 0xFFFFFFFF), (32, 0, 0xFFFFFFFF)]
    value = struct.pack("<I", 2) + b"".join(struct.pack("<HHI", *entry) for entry in entries)
    descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC)
    try:
        metadata = os.fstat(descriptor)
        expected_kind = stat.S_ISDIR if default else stat.S_ISREG
        if not (expected_kind(metadata.st_mode) and metadata.st_uid == os.geteuid()
                and stat.S_IMODE(metadata.st_mode) == mode):
            raise ValueError("ACL fixture lacks exact private ownership and mode")
        os.setxattr(descriptor, attribute, value, flags=os.XATTR_CREATE)
        if os.getxattr(descriptor, attribute) != value or stat.S_IMODE(os.fstat(descriptor).st_mode) != mode:
            raise ValueError("ACL fixture bytes or mode differ from the requested fixture")
    finally:
        os.close(descriptor)
    return linux_acl_snapshot(path, default=default)
