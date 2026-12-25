#!/usr/bin/env python3
"""Check code identity continuity without installing apps or requesting permissions.

A compatible result does not prove TCC authorization, protected operations,
notarization, or Gatekeeper acceptance. Keep both bundles unchanged during checks.
"""

from __future__ import annotations

import argparse
from dataclasses import asdict, dataclass, field
import json
from pathlib import Path
import plistlib
import re
import subprocess
import sys
import tempfile
from xml.parsers.expat import ExpatError


IDENTITIES = {
    "dev.panicisreal.rdx.host.adhoc": ("host", "adhoc"),
    "dev.panicisreal.rdx.host.development": ("host", "development"),
    "dev.panicisreal.rdx.host.release": ("host", "release"),
    "dev.panicisreal.rdx.viewer.development": ("viewer", "development"),
    "dev.panicisreal.rdx.viewer.release": ("viewer", "release"),
}


@dataclass
class ContinuityReport:
    schema_version: int = 1
    scope: str = "code_identity_only"
    previous_signature: str = "invalid"
    candidate_signature: str = "invalid"
    same_channel: bool = False
    same_native_architecture: bool = False
    requirement_satisfied: bool | str = "unknown"
    errors: list[str] = field(default_factory=list)

    @property
    def compatible(self):
        return (
            not self.errors
            and self.previous_signature == "valid"
            and self.candidate_signature == "valid"
            and self.same_channel
            and self.same_native_architecture
            and self.requirement_satisfied is True
        )


def codesign(*arguments):
    return subprocess.run(
        ["/usr/bin/codesign", *arguments],
        capture_output=True,
        timeout=60,
        check=False,
    )


def check_continuity(previous, candidate):
    report = ContinuityReport()
    if sys.platform != "darwin":
        report.errors.append("macos_required")
        return report

    channels = []
    components = []
    architectures = []
    for label, bundle in (("previous", previous), ("candidate", candidate)):
        try:
            valid = codesign("--verify", "--strict", str(bundle)).returncode == 0
            if valid:
                setattr(report, f"{label}_signature", "valid")
            else:
                report.errors.append(f"{label}_signature_invalid")
        except (OSError, subprocess.TimeoutExpired):
            report.errors.append(f"{label}_signature_check_unavailable")

        channel = None
        component = None
        native_architecture = None
        try:
            with (bundle / "Contents" / "Info.plist").open("rb") as source:
                metadata = plistlib.load(source)
            identifier = metadata.get("CFBundleIdentifier") if isinstance(metadata, dict) else None
            identity = IDENTITIES.get(identifier) if isinstance(identifier, str) else None
            if identity is not None:
                component, channel = identity
            if channel is None:
                report.errors.append(f"{label}_channel_unrecognized")
            executable = metadata.get("CFBundleExecutable") if isinstance(metadata, dict) else None
            if not isinstance(executable, str) or not re.fullmatch(r"[A-Za-z0-9_-](?:[A-Za-z0-9_ -]*[A-Za-z0-9_-])?", executable):
                report.errors.append(f"{label}_executable_invalid")
            else:
                architecture = subprocess.run(
                    ["/usr/bin/lipo", "-archs", str(bundle / "Contents" / "MacOS" / executable)],
                    capture_output=True, timeout=60, check=False,
                )
                value = architecture.stdout.strip()
                if architecture.returncode or value not in (b"arm64", b"x86_64"):
                    report.errors.append(f"{label}_architecture_unsupported")
                else:
                    native_architecture = value
        except (OSError, ValueError, TypeError, OverflowError, ExpatError, subprocess.TimeoutExpired):
            report.errors.append(f"{label}_metadata_invalid")
        channels.append(channel)
        components.append(component)
        architectures.append(native_architecture)

    if all(components) and components[0] != components[1]:
        report.errors.append("component_mismatch")
    report.same_channel = channels[0] is not None and channels[0] == channels[1]
    if all(channels) and not report.same_channel:
        report.errors.append("channel_mismatch")
    report.same_native_architecture = architectures[0] is not None and architectures[0] == architectures[1]
    if all(architectures) and not report.same_native_architecture:
        report.errors.append("architecture_mismatch")
    if report.errors:
        return report

    try:
        result = codesign("--display", "-r-", str(previous))
        if result.returncode:
            report.errors.append("previous_requirement_unavailable")
            return report
        requirements = re.findall(
            rb"^(?:# )?designated => (.+)$", result.stdout, flags=re.MULTILINE
        )
        if len(requirements) != 1 or not requirements[0].strip():
            report.errors.append("previous_requirement_unavailable")
            return report
        with tempfile.NamedTemporaryFile(prefix="rdx-requirement-", suffix=".txt") as requirement:
            requirement.write(requirements[0] + b"\n")
            requirement.flush()
            result = codesign(
                "--verify", "--strict", "-R", requirement.name, str(candidate)
            )
        report.requirement_satisfied = result.returncode == 0
        if not report.requirement_satisfied:
            report.errors.append("candidate_requirement_rejected")
    except (OSError, subprocess.TimeoutExpired):
        report.errors.append("requirement_check_unavailable")
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("previous", type=Path, help="Previous signed .app bundle")
    parser.add_argument("candidate", type=Path, help="Candidate signed .app bundle")
    parser.add_argument("--json", action="store_true", help="Print the versioned report")
    args = parser.parse_args()
    try:
        report = check_continuity(args.previous.absolute(), args.candidate.absolute())
    except OSError:
        report = ContinuityReport(errors=["bundle_path_unavailable"])
    output = asdict(report) | {"compatible": report.compatible}
    if args.json:
        print(json.dumps(output, indent=2))
    else:
        print("Code identity compatible." if report.compatible else "Code identity compatibility not established.")
        for key, value in output.items():
            if key != "errors":
                print(f"{key}: {json.dumps(value)}")
        for error in report.errors:
            print(f"error: {error}")
        print("TCC authorization, protected operations, notarization, and Gatekeeper remain separate checks.")
    return 0 if report.compatible else 1


if __name__ == "__main__":
    raise SystemExit(main())
