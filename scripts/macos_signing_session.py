#!/usr/bin/env python3
"""Run an owned signing script in the logged-in user's launchd session."""

import json
import os
from pathlib import Path
import plistlib
import re
import subprocess
import sys
import time
import uuid


def job_fields(output):
    return dict(re.findall(r"^\t(path|program|state|runs|last exit code) = (.+)$", output, re.MULTILINE))


def execute(root, channel, deadline_seconds=540, poll_seconds=0.5):
    root = root.resolve(strict=True)
    if not re.fullmatch(r"/private/tmp/rdx-signing\.[A-Za-z0-9]{8}", str(root)):
        raise ValueError("invalid_scratch")
    label = "dev.panicisreal.rdx.sign." + uuid.uuid4().hex
    domain = f"gui/{os.getuid()}"
    service = f"{domain}/{label}"
    plist = root / "signing.plist"
    program = str(Path(sys.executable).resolve())
    report = {"service": service, "plist": str(plist), "program": program,
              "state": "prepared", "cleanup": "not_needed", "passed": False}
    ledger = []
    deadline = time.monotonic() + deadline_seconds
    attempted = False

    def save():
        (root / "session.json").write_text(json.dumps(report, indent=2) + "\n")
        (root / "session-commands.json").write_text(json.dumps(ledger, indent=2) + "\n")

    def run(argv):
        result = subprocess.run(argv, capture_output=True, text=True, timeout=5)
        ledger.append({"argv": argv, "returncode": result.returncode,
                       "stdout": result.stdout, "stderr": result.stderr})
        save()
        return result

    def inspect():
        result = run(["/bin/launchctl", "print", service])
        if result.returncode:
            if "Could not find service" in result.stderr and label in result.stderr:
                return None
            raise RuntimeError("job_state_unknown")
        fields = job_fields(result.stdout)
        if fields.get("path") != str(plist) or fields.get("program") != program:
            raise RuntimeError("job_ownership_unverified")
        return fields

    try:
        if inspect() is not None:
            raise RuntimeError("job_exists")
        plist.write_bytes(plistlib.dumps({"Label": label,
            "ProgramArguments": [program, str(root / "sign.py"), str(root), channel],
            "RunAtLoad": False, "StandardOutPath": str(root / "signing.stdout"),
            "StandardErrorPath": str(root / "signing.stderr")}))
        report["state"] = "bootstrap_attempted"
        report["cleanup"] = "pending"
        save()
        attempted = True
        if run(["/bin/launchctl", "bootstrap", domain, str(plist)]).returncode:
            raise RuntimeError("bootstrap_failed")
        if inspect() is None:
            raise RuntimeError("job_missing")
        if run(["/bin/launchctl", "kickstart", "-p", service]).returncode:
            raise RuntimeError("kickstart_failed")
        report["state"] = "running"
        while time.monotonic() < deadline:
            fields = inspect()
            if fields is None:
                raise RuntimeError("job_disappeared")
            if fields.get("state") == "not running" and int(fields.get("runs", "0")) >= 1 and "last exit code" in fields:
                report["completion"] = fields
                report["signing"] = json.loads((root / "signing.stdout").read_text())
                report["passed"] = fields["last exit code"] == "0"
                break
            time.sleep(poll_seconds)
        else:
            raise RuntimeError("job_timeout")
    except Exception as error:
        report["error"] = str(error) if isinstance(error, RuntimeError) else type(error).__name__
    finally:
        if attempted:
            try:
                if inspect() is not None:
                    run(["/bin/launchctl", "bootout", service])
                if inspect() is not None:
                    raise RuntimeError("job_still_present")
                report["cleanup"] = "verified_absent"
            except Exception:
                report["cleanup"] = "uncertain"
        report["passed"] = report["passed"] and report["cleanup"] == "verified_absent" and "error" not in report
        save()
    print(json.dumps(report))
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    # A long-running job such as notarization passes its own bound and a slower poll (optional arguments 3 and 4).
    raise SystemExit(execute(Path(sys.argv[1]), sys.argv[2], *(float(value) for value in sys.argv[3:5])))
