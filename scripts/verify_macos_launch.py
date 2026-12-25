#!/usr/bin/env python3
"""Verify a temporary launchd diagnostic job for an installed macOS host."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import subprocess
import sys
import tempfile
import time
import uuid

from package_macos_host import CHANNELS

ROOT = Path(__file__).resolve().parents[1]


class VerificationError(Exception):
    pass


def job_fields(output):
    return dict(re.findall(r"^\t(path|program|state|runs|last exit code) = (.+)$", output, re.MULTILINE))


DOCTOR_IDENTITY = (
    ("schema_version", 1),
    ("platform", "macos"),
    ("attribution", "bundle_identity_recognized_attribution_unverified"),
)
DOCTOR_SCOPE_KEYS = ("capture_operation", "input_operation", "remote_sessions")
DOCTOR_SCOPE = frozenset(("not_implemented", "not_attempted"))
DOCTOR_PERMISSIONS = frozenset(("granted", "not_granted"))
DOCTOR_PERMISSION_KEYS = ("screen_capture", "accessibility")


def validate_doctor(doctor):
    if not isinstance(doctor, dict):
        raise VerificationError("doctor_identity_invalid")
    if any(doctor.get(key) != value for key, value in DOCTOR_IDENTITY):
        raise VerificationError("doctor_identity_invalid")
    for key in DOCTOR_SCOPE_KEYS:
        if doctor.get(key) not in DOCTOR_SCOPE:
            raise VerificationError("doctor_scope_invalid")
    for key in DOCTOR_PERMISSION_KEYS:
        if doctor.get(key) not in DOCTOR_PERMISSIONS:
            raise VerificationError("doctor_permissions_invalid")


def verify(channel):
    if sys.platform != "darwin":
        print(json.dumps({"passed": False, "error": "macos_required"}))
        return 1
    if Path.cwd().resolve() != (ROOT / ".codex").resolve():
        print(json.dumps({"passed": False, "error": "project_codex_directory_required"}))
        return 1
    os.umask(0o077)
    evidence_root = ROOT / ".codex" / "evidence"
    evidence_root.mkdir(parents=True, exist_ok=True)
    evidence = Path(tempfile.mkdtemp(prefix=f"launch-{channel}-", dir=evidence_root))
    temporary = Path(tempfile.mkdtemp(prefix="rdx-launch-", dir="/tmp")).resolve()
    label = "dev.panicisreal.rdx.verify." + uuid.uuid4().hex
    domain = f"gui/{os.getuid()}"
    service = f"{domain}/{label}"
    name, identifier, _ = CHANNELS[channel]
    bundle = Path.home() / "Applications" / f"{name}.app"
    executable = bundle / "Contents" / "MacOS" / "rdx-host"
    plist = temporary / "job.plist"
    report = {"schema_version": 1, "channel": channel, "scope": "launchd_doctor_only",
              "state": "prepared", "label": label, "domain": domain,
              "temporary_path": str(temporary), "plist": str(plist), "bundle": str(bundle), "passed": False,
              "host_build_revision": "unknown",
              "protected_operations": "not_verified", "cleanup": "not_needed"}
    ledger = []
    deadline = time.monotonic() + 15
    work_deadline = deadline - 5
    attempted = False
    absent = False

    def run(argv, cleanup=False):
        remaining = (deadline if cleanup else work_deadline) - time.monotonic()
        if remaining <= 0:
            raise VerificationError("deadline_exceeded")
        entry = {"argv": argv, "started_unix": time.time(), "returncode": None,
                 "timeout_seconds": min(3, remaining)}
        ledger.append(entry)
        try:
            result = subprocess.run(argv, capture_output=True, timeout=entry["timeout_seconds"])
            entry.update(returncode=result.returncode,
                         stdout=result.stdout.decode(errors="replace"),
                         stderr=result.stderr.decode(errors="replace"))
            return result
        except subprocess.TimeoutExpired as error:
            entry.update(timed_out=True, stdout=(error.stdout or b"").decode(errors="replace"),
                         stderr=(error.stderr or b"").decode(errors="replace"))
            raise VerificationError("command_timeout") from None
        except OSError as error:
            entry["error"] = repr(error)
            raise VerificationError("command_unavailable") from None
        finally:
            entry["finished_unix"] = time.time()
            (evidence / "commands.json").write_text(json.dumps(ledger, indent=2) + "\n")

    def require(argv):
        result = run(argv)
        if result.returncode:
            raise VerificationError("command_failed")
        return result.stdout

    def inspect(cleanup=False):
        result = run(["/bin/launchctl", "print", service], cleanup=cleanup)
        output = result.stdout.decode(errors="replace")
        if result.returncode:
            error = result.stderr.decode(errors="replace")
            if "Could not find service" in error and label in error:
                return None
            raise VerificationError("job_state_unknown")
        return output

    def owned(output):
        fields = job_fields(output)
        return fields.get("path") == str(plist) and fields.get("program") == str(executable)

    try:
        report["verifier_revision"] = require(["/usr/bin/git", "-C", str(ROOT), "rev-parse", "HEAD"]).decode().strip()
        report["verifier_worktree_dirty"] = bool(require(["/usr/bin/git", "-C", str(ROOT), "status", "--porcelain"]))
        info = plistlib.loads((bundle / "Contents" / "Info.plist").read_bytes())
        if info.get("CFBundleIdentifier") != identifier or info.get("CFBundleExecutable") != "rdx-host":
            raise VerificationError("bundle_identity_mismatch")
        if executable.resolve() != executable or bundle.resolve() != bundle or not executable.is_file():
            raise VerificationError("native_executable_invalid")
        if executable.read_bytes()[:4] not in (b"\xcf\xfa\xed\xfe", b"\xfe\xed\xfa\xcf", b"\xca\xfe\xba\xbe", b"\xbe\xba\xfe\xca", b"\xca\xfe\xba\xbf"):
            raise VerificationError("native_executable_invalid")
        require(["/usr/bin/codesign", "--verify", "--strict", str(bundle)])
        signature = run(["/usr/bin/codesign", "-d", "--verbose=4", str(bundle)])
        if signature.returncode or f"Identifier={identifier}" not in signature.stderr.decode().splitlines():
            raise VerificationError("signature_identity_mismatch")
        report["executable_sha256"] = hashlib.sha256(executable.read_bytes()).hexdigest()
        require(["/bin/launchctl", "print", domain])
        if inspect() is not None:
            raise VerificationError("job_label_exists")
        definition = {"Label": label, "ProgramArguments": [str(executable), "doctor", "--json"],
                      "AssociatedBundleIdentifiers": [identifier], "RunAtLoad": False,
                      "StandardOutPath": str(temporary / "doctor.stdout"),
                      "StandardErrorPath": str(temporary / "doctor.stderr")}
        plist.write_bytes(plistlib.dumps(definition))
        (evidence / "report.json").write_text(json.dumps(report, indent=2) + "\n")
        attempted = True
        report["state"] = "bootstrap_attempted"
        require(["/bin/launchctl", "bootstrap", domain, str(plist)])
        report["state"] = "registered"
        before = inspect()
        if before is None or not owned(before):
            raise VerificationError("job_ownership_unverified")
        pid = require(["/bin/launchctl", "kickstart", "-p", service]).decode().strip()
        if not pid.isdecimal() or int(pid) <= 0:
            raise VerificationError("job_pid_invalid")
        report["pid"] = int(pid)
        while True:
            state = inspect()
            if state is None or not owned(state):
                raise VerificationError("job_ownership_unverified")
            fields = job_fields(state)
            if fields.get("state") == "not running" and fields.get("runs", "").isdigit() and int(fields["runs"]) >= 1 and "last exit code" in fields:
                report["completion"] = fields
                if fields["last exit code"] != "0":
                    raise VerificationError("doctor_exit_failed")
                break
            remaining = work_deadline - time.monotonic()
            if remaining <= 0:
                raise VerificationError("job_timeout")
            time.sleep(min(0.2, remaining))
        doctor = json.loads((temporary / "doctor.stdout").read_text())
        report["doctor"] = doctor
        validate_doctor(doctor)
        if hashlib.sha256(executable.read_bytes()).hexdigest() != report["executable_sha256"]:
            raise VerificationError("executable_changed")
        report["state"] = "completed"
        report["diagnostics_passed"] = True
    except Exception as error:
        report["error"] = str(error) if isinstance(error, VerificationError) else "evidence_or_parse_error"
        report["private_error"] = repr(error)
    finally:
        if attempted:
            try:
                current = inspect(cleanup=True)
                if current is not None:
                    if not owned(current):
                        raise VerificationError("cleanup_ownership_unverified")
                    result = run(["/bin/launchctl", "bootout", service], cleanup=True)
                    report["bootout_returncode"] = result.returncode
                    report["state"] = "unloaded"
                absent = inspect(cleanup=True) is None
                if not absent:
                    raise VerificationError("cleanup_job_still_present")
                report["state"] = "absence_verified"
                report["cleanup"] = "verified_absent"
            except Exception as error:
                report["cleanup"] = "uncertain"
                report["cleanup_error"] = str(error) if isinstance(error, VerificationError) else "cleanup_failed"
        else:
            absent = True
        try:
            shutil.copytree(temporary, evidence / "temporary")
            if absent:
                shutil.rmtree(temporary)
                report["temporary_removed"] = True
        except OSError as error:
            report["evidence_error"] = "retention_or_cleanup_failed"
            report["private_evidence_error"] = repr(error)
        report["passed"] = bool(report.get("diagnostics_passed") and absent and report.get("temporary_removed") and not report.get("error") and not report.get("evidence_error"))
        (evidence / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps({"passed": report["passed"], "evidence": str(evidence),
                      "error": report.get("error"), "cleanup": report["cleanup"]}))
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--channel", required=True, choices=CHANNELS)
    sys.exit(verify(parser.parse_args().channel))
