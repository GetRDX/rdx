#!/usr/bin/env python3
"""Replace a stopped certificate-signed host while retaining its previous bundle."""

import argparse
from contextlib import ExitStack, contextmanager
import ctypes
import hashlib
import json
import os
import plistlib
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile

from check_macos_continuity import check_continuity, codesign
from macos_startup_control import inspect_startup_for_update as inspect_startup
from rdx_runtime import legacy_runtime_directory, runtime_directory

ROOT = Path(__file__).resolve().parents[1]
CHANNELS = {
    # A development host is signed with Apple Development locally and with Developer ID when published.
    "development": ("RDX Host Development", ("Apple Development:", "Developer ID Application:")),
    "release": ("RDX Host", ("Developer ID Application:",)),
}


def tree_hash(bundle):
    if bundle.absolute() != bundle.resolve(strict=True):
        raise ValueError("Bundle path contains a symbolic link")
    digest = hashlib.sha256()
    for path in [bundle, *sorted(bundle.rglob("*"))]:
        info = path.lstat()
        if not (stat.S_ISREG(info.st_mode) or stat.S_ISDIR(info.st_mode)):
            raise ValueError("Bundle contains a symbolic link or special file")
        digest.update(str(path.relative_to(bundle)).encode() + b"\0")
        digest.update(str(stat.S_IMODE(info.st_mode)).encode() + b"\0")
        if path.is_file():
            digest.update(hashlib.sha256(path.read_bytes()).digest())
    return digest.hexdigest()


def running(executable):
    library = ctypes.CDLL("/usr/lib/libproc.dylib", use_errno=True)
    library.proc_listallpids.argtypes = [ctypes.c_void_p, ctypes.c_int]
    library.proc_pidpath.argtypes = [ctypes.c_int, ctypes.c_void_p, ctypes.c_uint32]
    count = library.proc_listallpids(None, 0)
    if count <= 0:
        raise RuntimeError("Process inventory unavailable")
    pids = (ctypes.c_int * (count + 256))()
    actual = library.proc_listallpids(pids, ctypes.sizeof(pids))
    if actual <= 0 or actual >= len(pids):
        raise RuntimeError("Process inventory incomplete")
    expected = os.fsencode(executable)
    for pid in pids[:actual]:
        path = ctypes.create_string_buffer(4096)
        if library.proc_pidpath(pid, path, len(path)) > 0 and path.value == expected:
            return True
    return False


def swap(left, right):
    library = ctypes.CDLL(None, use_errno=True)
    library.renamex_np.argtypes = [ctypes.c_char_p, ctypes.c_char_p, ctypes.c_uint]
    library.renamex_np.restype = ctypes.c_int
    if library.renamex_np(os.fsencode(left), os.fsencode(right), 2):
        raise OSError(ctypes.get_errno(), "Atomic bundle swap failed")


def certificate_channel(bundle, channel):
    with (bundle / "Contents/Info.plist").open("rb") as source:
        metadata = plistlib.load(source)
        if not isinstance(metadata, dict):
            raise ValueError("Bundle metadata must be a dictionary")
        if metadata.get("CFBundleIdentifier") != f"dev.panicisreal.rdx.host.{channel}":
            raise ValueError("Bundle identifier does not match requested channel")
        if metadata.get("CFBundleExecutable") != "rdx-host":
            raise ValueError("Bundle executable must be rdx-host")
    result = codesign("--display", "--verbose=4", str(bundle))
    if result.returncode or not any(
        line.startswith(tuple("Authority=" + prefix for prefix in CHANNELS[channel][1]))
        for line in result.stderr.decode(errors="replace").splitlines()
    ):
        raise ValueError("Certificate does not match requested channel")


def _legacy_fallback_error(error):
    if isinstance(error, OSError):
        return True
    message = str(error)
    return message == "startup_control_closed_mid_frame" or message.startswith("startup_control_process_failed:")


@contextmanager
def startup_update_guard(bundle, channel):
    if not (bundle / "Contents/Resources/rdx-startup.json").exists():
        yield
        return
    with ExitStack() as held:
        held.enter_context(_lifecycle_lock(runtime_directory(channel)))
        try:
            state = inspect_startup(bundle, channel)
        except (OSError, RuntimeError) as error:
            if not _legacy_fallback_error(error):
                raise
            # A host installed before the runtime directory left /tmp answers an inspection only through a socket
            # there, and its startup helper takes the lifecycle lock there: ask it there, holding both locks.
            legacy = legacy_runtime_directory(channel)
            held.enter_context(_lifecycle_lock(legacy))
            state = inspect_startup(bundle, channel, runtime=legacy)
        if state["registration"] not in {"not_registered", "not_found"}:
            raise ValueError("Run rdx host down --uninstall before replacing this host; re-enable startup after updating")
        if state["hosting"] != {"kind": "absent"}:
            raise ValueError("Stop the installed host before updating")
        yield


@contextmanager
def _lifecycle_lock(runtime):
    import fcntl
    runtime.mkdir(mode=0o700, exist_ok=True)
    info = runtime.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.geteuid() or stat.S_IMODE(info.st_mode) != 0o700:
        raise ValueError("Unsafe host lifecycle directory")
    descriptor = os.open(runtime / "lifecycle.lock", os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    with os.fdopen(descriptor, "r+b") as lock:
        info = os.fstat(lock.fileno())
        if (not stat.S_ISREG(info.st_mode) or info.st_uid != os.geteuid()
                or stat.S_IMODE(info.st_mode) != 0o600 or info.st_nlink != 1):
            raise ValueError("Unsafe host lifecycle lock")
        fcntl.flock(lock.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield


def update(candidate, channel):
    destination = Path.home() / "Applications" / (CHANNELS[channel][0] + ".app")
    previous_hash = tree_hash(destination)
    candidate_hash = tree_hash(candidate)
    certificate_channel(destination, channel)
    certificate_channel(candidate, channel)
    if not check_continuity(destination, candidate).compatible:
        raise ValueError("Candidate fails previous full designated requirement")
    if previous_hash == candidate_hash:
        return {"schema_version": 1, "state": "already_installed", "tcc_continuity": "not_verified"}
    transaction = Path(tempfile.mkdtemp(prefix=".rdx-update-", dir=destination.parent))
    staged = transaction / "retained.app"
    report = {"schema_version": 1, "state": "preparing", "channel": channel,
              "scope": "artifact_replacement", "previous_tree_sha256": previous_hash,
              "candidate_tree_sha256": candidate_hash, "tcc_continuity": "not_verified",
              "destination": str(destination), "retained_bundle": str(staged)}
    evidence = ROOT / ".codex/evidence" / transaction.name.lstrip(".")
    evidence.mkdir(parents=True, exist_ok=False)
    print(f"Update transaction retained at {transaction}", file=sys.stderr)

    def record():
        pending = transaction / "journal.pending.json"
        with pending.open("w") as output:
            json.dump(report, output, indent=2)
            output.flush()
            os.fsync(output.fileno())
        os.replace(pending, transaction / "journal.json")
        shutil.copy2(transaction / "journal.json", evidence / "journal.json")

    record()
    shutil.copytree(candidate, staged)
    if tree_hash(staged) != candidate_hash or not check_continuity(destination, staged).compatible:
        raise ValueError("Staged bundle verification failed; transaction retained")
    with startup_update_guard(destination, channel):
        if running(destination / "Contents/MacOS/rdx-host"):
            raise ValueError("Quit the installed host before updating; transaction retained")
        if tree_hash(destination) != previous_hash or tree_hash(staged) != candidate_hash:
            raise ValueError("Bundle changed during verification; transaction retained")
        report["state"] = "ready_to_swap"
        record()
        swap(destination, staged)
        report["state"] = "swapped"
        record()
        if tree_hash(destination) != candidate_hash or tree_hash(staged) != previous_hash:
            raise RuntimeError("Post-swap hashes differ; preserve both bundles for recovery")
        if codesign("--verify", "--strict", str(destination)).returncode:
            raise RuntimeError("Installed signature verification failed; backup retained")
        report["state"] = "installed_backup_retained"
        record()
    return report | {"transaction": str(transaction)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--channel", choices=CHANNELS, required=True)
    args = parser.parse_args()
    if sys.platform != "darwin" or Path.cwd().resolve() != ROOT / ".codex":
        parser.error("Run on macOS from the project's .codex directory")
    import fcntl
    try:
        lock = Path.home() / "Applications" / f".rdx-update-{args.channel}.lock"
        descriptor = os.open(lock, os.O_WRONLY | os.O_CREAT | os.O_NOFOLLOW, 0o600)
        with os.fdopen(descriptor, "a") as stream:
            info = os.fstat(stream.fileno())
            if info.st_uid != os.getuid() or not stat.S_ISREG(info.st_mode):
                raise ValueError("Update lock is not an owned regular file")
            fcntl.flock(stream.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            print(json.dumps(update(args.candidate.absolute(), args.channel)))
    except (OSError, ValueError, RuntimeError, subprocess.TimeoutExpired) as error:
        print(str(error) if isinstance(error, (ValueError, RuntimeError)) else type(error).__name__, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
