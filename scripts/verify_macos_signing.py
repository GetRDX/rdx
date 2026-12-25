#!/usr/bin/env python3
"""Sign two RDX host builds remotely and check code identity without launching them.

Public-session and startup flags attest capabilities of both supplied prebuilt binaries.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import plistlib
import re
import subprocess
import sys
import tempfile
import tomllib
from xml.parsers.expat import ExpatError

from package_macos_host import (
    CHANNELS,
    host_metadata,
    stage_component_manifest,
    stage_icon,
    stage_input_target,
    stage_media_library,
    stage_permission_guide_capability,
    stage_startup_capability,
)

ROOT = Path(__file__).resolve().parents[1]
SSH_OPTIONS = ["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-o", "StrictHostKeyChecking=yes"]
REMOTE_SCRIPT = r'''
import hashlib, json, pathlib, re, shutil, subprocess, sys, time
root = pathlib.Path(sys.argv[1])
channel = sys.argv[2]
report = {"identity_counts": {}, "previous_signature_valid": False, "candidate_signature_valid": False}
def run(label, args, timeout=30):
    metadata = {"argv": args, "timeout_seconds": timeout, "returncode": None, "timed_out": False}
    try:
        result = subprocess.run(args, capture_output=True, timeout=timeout)
        metadata["returncode"] = result.returncode
    except subprocess.TimeoutExpired as error:
        metadata["timed_out"] = True
        (root / (label + ".stdout")).write_bytes(error.stdout or b"")
        (root / (label + ".stderr")).write_bytes(error.stderr or b"")
        raise RuntimeError("command_timeout") from None
    except OSError as error:
        metadata["error"] = type(error).__name__
        raise
    finally:
        (root / (label + ".command.json")).write_text(json.dumps(metadata, indent=2) + "\n")
    (root / (label + ".stdout")).write_bytes(result.stdout)
    (root / (label + ".stderr")).write_bytes(result.stderr)
    if result.returncode:
        raise RuntimeError("command_failed")
    return result.stdout
def sign_bundle(label, bundle, identity, timeout=120):
    args = ["/usr/bin/codesign", "--force", "--sign", identity, "--options", "runtime"]
    if channel == "release":
        args += ["--timestamp"]
    library = bundle / "Contents/Frameworks/librdx_media.dylib"
    if library.exists():
        run(label + "-media-sign", args + [str(library)], timeout)
        run(label + "-media-verify", ["/usr/bin/codesign", "--verify", "--strict", str(library)])
    nested = bundle / "Contents/Helpers/RDX Input Target.app"
    if nested.exists():
        run(label + "-target-sign", args + [str(nested)], timeout)
        run(label + "-target-verify", ["/usr/bin/codesign", "--verify", "--strict", str(nested)])
    run(label + "-sign", args + [str(bundle)], timeout)

try:
    policy = json.loads((root / "signing-policy.json").read_text())
    requirement_hash = policy["continuity_requirement_sha256"]
    requirement = None
    if requirement_hash is not None:
        requirement = root / "continuity-requirement.txt"
        if not isinstance(requirement_hash, str) or hashlib.sha256(requirement.read_bytes()).hexdigest() != requirement_hash:
            raise RuntimeError("continuity_requirement_invalid")
    report["continuity_required"] = requirement is not None
    identities = run("identities", ["/usr/bin/security", "find-identity", "-v", "-p", "codesigning"]).decode()
    matches = re.findall(r'\b([A-Fa-f0-9]{40})\s+"([^"\n]+)"', identities)
    prefixes = {"development": "Apple Development:", "release": "Developer ID Application:"}
    available = {key: sorted({fingerprint for fingerprint, subject in matches if subject.startswith(prefix)}) for key, prefix in prefixes.items()}
    report["identity_counts"] = {key: len(values) for key, values in available.items()}
    if not available[channel]:
        raise RuntimeError("channel_identity_unavailable")
    identity = None
    report["identity_attempts"] = []
    selection_deadline = time.monotonic() + 240
    for index, candidate in enumerate(available[channel]):
        if time.monotonic() >= selection_deadline:
            raise RuntimeError("identity_selection_timeout")
        probe = root / ("identity-probe-" + str(index) + ".app")
        shutil.copytree(root / "previous.app", probe)
        attempt = {"index": index, "valid": False}
        report["identity_attempts"].append(attempt)
        try:
            sign_bundle("identity-" + str(index), probe, candidate, min(60, max(1, selection_deadline - time.monotonic())))
            run("identity-" + str(index) + "-verify", ["/usr/bin/codesign", "--verify", "--strict", str(probe)])
            if requirement is not None:
                try:
                    run("identity-" + str(index) + "-continuity", ["/usr/bin/codesign", "--verify", "--strict", "-R", str(requirement), str(probe)])
                except RuntimeError as error:
                    raise RuntimeError("continuity_requirement_rejected" if str(error) == "command_failed" else str(error)) from None
        except RuntimeError as error:
            attempt["error"] = str(error)
            continue
        attempt["valid"] = True
        identity = candidate
        break
    if identity is None:
        raise RuntimeError("no_verified_channel_identity")
    for label in ("previous", "candidate"):
        bundle = root / (label + ".app")
        sign_bundle(label, bundle, identity)
        run(label + "-verify", ["/usr/bin/codesign", "--verify", "--strict", str(bundle)])
        if requirement is not None:
            run(label + "-continuity", ["/usr/bin/codesign", "--verify", "--strict", "-R", str(requirement), str(bundle)])
        report[label + "_signature_valid"] = True
except Exception as error:
    report["error"] = str(error) if isinstance(error, RuntimeError) else type(error).__name__
print(json.dumps(report))
sys.exit(0 if all(report[key + "_signature_valid"] for key in ("previous", "candidate")) else 1)
'''


def stage_continuity_requirement(bundle, channel, architecture, destination, require):
    bundle = bundle.resolve(strict=True)
    require("installed-signature", ["/usr/bin/codesign", "--verify", "--strict", str(bundle)])
    try:
        metadata = plistlib.loads((bundle / "Contents/Info.plist").read_bytes())
    except (ValueError, ExpatError, plistlib.InvalidFileException):
        raise RuntimeError("installed_metadata_invalid") from None
    if not isinstance(metadata, dict) or metadata.get("CFBundleIdentifier") != CHANNELS[channel][1]:
        raise RuntimeError("installed_channel_mismatch")
    executable = metadata.get("CFBundleExecutable")
    if not isinstance(executable, str) or not re.fullmatch(r"[A-Za-z0-9_-]+", executable):
        raise RuntimeError("installed_executable_invalid")
    installed_architecture = require("installed-architecture", ["/usr/bin/lipo", "-archs", str(bundle / "Contents/MacOS" / executable)]).strip().decode()
    if installed_architecture not in ("arm64", "x86_64") or installed_architecture != architecture:
        raise RuntimeError("installed_architecture_mismatch")
    output = require("installed-requirement", ["/usr/bin/codesign", "--display", "-r-", str(bundle)])
    requirements = re.findall(rb"^(?:# )?designated => (.+)$", output, flags=re.MULTILINE)
    if len(requirements) != 1 or not requirements[0].strip():
        raise RuntimeError("installed_requirement_unavailable")
    payload = requirements[0] + b"\n"
    with destination.open("xb") as output:
        output.write(payload)
    destination.chmod(0o600)
    require("installed-requirement-verify", ["/usr/bin/codesign", "--verify", "--strict", "-R", str(destination), str(bundle)])
    return hashlib.sha256(payload).hexdigest()


def verify(args):
    if args.public_session and args.media_library is None:
        raise ValueError("--public-session requires --media-library")
    startup = getattr(args, "startup", False)
    if startup and not args.public_session:
        raise ValueError("--startup requires --public-session")
    os.umask(0o077)
    evidence_root = ROOT / ".codex" / "evidence"
    evidence_root.mkdir(parents=True, exist_ok=True)
    evidence = Path(tempfile.mkdtemp(prefix=f"certificate-{args.channel}-", dir=evidence_root))
    report = {"schema_version": 1, "channel": args.channel, "scope": "code_identity_only",
              "sources": {}, "tcc_continuity": "not_verified", "notarization": "not_performed",
              "gatekeeper": "not_checked", "launched": False, "remote_cleanup": "not_needed",
              "passed": False}
    remote = None
    host = None
    remote_safe_to_remove = True
    checks_passed = False

    def run(label, command, timeout=30, **kwargs):
        metadata = {"argv": command, "timeout_seconds": timeout, "returncode": None, "timed_out": False}
        try:
            result = subprocess.run(command, capture_output=True, timeout=timeout, **kwargs)
            metadata["returncode"] = result.returncode
        except subprocess.TimeoutExpired as error:
            metadata["timed_out"] = True
            (evidence / f"{label}.stdout").write_bytes(error.stdout or b"")
            (evidence / f"{label}.stderr").write_bytes(error.stderr or b"")
            raise RuntimeError(f"{label}_timeout") from None
        except OSError as error:
            metadata["error"] = type(error).__name__
            raise
        finally:
            (evidence / f"{label}.command.json").write_text(json.dumps(metadata, indent=2) + "\n")
        (evidence / f"{label}.stdout").write_bytes(result.stdout)
        (evidence / f"{label}.stderr").write_bytes(result.stderr)
        return result

    def require(label, command, **kwargs):
        result = run(label, command, **kwargs)
        if result.returncode:
            raise RuntimeError(f"{label}_failed")
        return result.stdout

    try:
        inventory = json.loads(args.inventory.read_text())
        host = inventory.get("ssh_host")
        if not isinstance(host, str) or not re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9_.@-]*", host):
            raise ValueError("invalid_ssh_host")
        identifier = CHANNELS[args.channel][1]
        version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
        staged = evidence / "staged"
        staged.mkdir()
        architectures = []
        for label, source, revision in (("previous", args.previous_binary, args.previous_revision),
                                        ("candidate", args.candidate_binary, args.candidate_revision)):
            source = source.resolve(strict=True)
            binary = source.read_bytes()
            if b"Usage: rdx-host" not in binary or binary[:4] != b"\xcf\xfa\xed\xfe":
                raise ValueError(f"{label}_native_rdx_host_required")
            architecture = require(label + "-architecture", ["/usr/bin/lipo", "-archs", str(source)]).strip().decode()
            if architecture not in ("arm64", "x86_64"):
                raise ValueError(f"{label}_single_architecture_required")
            architectures.append(architecture)
            report["sources"][label] = {"path": str(source), "sha256": hashlib.sha256(binary).hexdigest(),
                                         "build_revision": revision, "architecture": architecture}
            bundle = staged / f"{label}.app"
            executable = bundle / "Contents" / "MacOS" / "rdx-host"
            executable.parent.mkdir(parents=True)
            executable.write_bytes(binary)
            executable.chmod(0o755)
            (bundle / "Contents" / "Info.plist").write_bytes(plistlib.dumps(host_metadata(args.channel, version)))
            stage_icon(bundle)
            if args.media_library is not None:
                library = stage_media_library(bundle, args.media_library, executable)
                report["sources"][label]["media_library_sha256"] = hashlib.sha256(library.read_bytes()).hexdigest()
            if args.public_session:
                stage_component_manifest(bundle, version, args.channel, {"arm64": "aarch64", "x86_64": "x86_64"}[architecture])
                stage_permission_guide_capability(bundle)
            if startup:
                stage_startup_capability(bundle, identifier)
            if args.input_target_binary is not None:
                target_source = args.input_target_binary.resolve(strict=True)
                target_arch = require(label + "-target-architecture", ["/usr/bin/lipo", "-archs", str(target_source)]).strip().decode()
                if target_arch != architecture:
                    raise ValueError("input_target_architecture_mismatch")
                stage_input_target(bundle, target_source)
                report["sources"][label]["input_target_sha256"] = hashlib.sha256(target_source.read_bytes()).hexdigest()
        if architectures[0] != architectures[1]:
            raise ValueError("source_architecture_mismatch")
        if report["sources"]["previous"]["sha256"] == report["sources"]["candidate"]["sha256"]:
            raise ValueError("different_source_builds_required")
        continuity_from = getattr(args, "continuity_from", None)
        requirement_hash = None
        requirement = evidence / "continuity-requirement.txt"
        if continuity_from is not None:
            requirement_hash = stage_continuity_requirement(continuity_from, args.channel, architectures[0], requirement, require)
        report["continuity_requirement_sha256"] = requirement_hash
        policy = evidence / "signing-policy.json"
        policy.write_text(json.dumps({"continuity_requirement_sha256": requirement_hash}) + "\n")
        revision = require("checkout-revision", ["git", "-C", str(ROOT), "rev-parse", "HEAD"]).decode().strip()
        report["verifier_checkout_revision"] = revision
        remote = require("remote-create", ["ssh", *SSH_OPTIONS, host, "umask 077; mktemp -d /tmp/rdx-signing.XXXXXXXX"]).decode().strip()
        if not re.fullmatch(r"/tmp/rdx-signing\.[A-Za-z0-9]{8}", remote):
            remote = None
            raise ValueError("remote_scratch_path_invalid")
        report["remote_scratch"] = remote
        report["remote_cleanup"] = "pending"
        require("upload", ["scp", *SSH_OPTIONS, "-r", str(staged / "previous.app"), str(staged / "candidate.app"), f"{host}:{remote}/"], timeout=120)
        script = evidence / "sign.py"
        script.write_text(REMOTE_SCRIPT)
        payloads = [str(script), str(ROOT / "scripts/macos_signing_session.py"), str(policy)]
        if requirement_hash is not None:
            payloads.append(str(requirement))
        require("upload-runner", ["scp", *SSH_OPTIONS, *payloads, f"{host}:{remote}/"], timeout=30)
        report["execution"] = args.execution
        if args.execution == "gui-session":
            remote_safe_to_remove = False
            signed = run("remote-sign", ["ssh", *SSH_OPTIONS, host, f"python3 {remote}/macos_signing_session.py {remote} {args.channel}"], timeout=580)
            session = json.loads(signed.stdout)
            report["remote_session"] = session
            remote_safe_to_remove = session.get("cleanup") == "verified_absent"
            report["remote_signing"] = session.get("signing", {})
        else:
            remote_safe_to_remove = False
            signed = run("remote-sign", ["ssh", *SSH_OPTIONS, host, f"python3 {remote}/sign.py {remote} {args.channel}"], timeout=540)
            report["remote_signing"] = json.loads(signed.stdout)
            remote_safe_to_remove = True
        if signed.returncode:
            raise RuntimeError("remote_signing_failed")
        downloaded = evidence / "signed"
        downloaded.mkdir()
        require("download", ["scp", *SSH_OPTIONS, "-r", f"{host}:{remote}/previous.app", f"{host}:{remote}/candidate.app", str(downloaded)], timeout=120)
        result = run("continuity", [sys.executable, str(ROOT / "scripts/check_macos_continuity.py"), str(downloaded / "previous.app"), str(downloaded / "candidate.app"), "--json"], timeout=300)
        report["continuity"] = json.loads(result.stdout)
        if result.returncode or not report["continuity"].get("compatible"):
            raise RuntimeError("continuity_failed")
        if continuity_from is not None:
            result = run("installed-continuity", [sys.executable, str(ROOT / "scripts/check_macos_continuity.py"), str(continuity_from.resolve()), str(downloaded / "candidate.app"), "--json"], timeout=300)
            report["installed_continuity"] = json.loads(result.stdout)
            if result.returncode or not report["installed_continuity"].get("compatible"):
                raise RuntimeError("installed_continuity_failed")
        checks_passed = True
    except (OSError, ValueError, RuntimeError, subprocess.TimeoutExpired) as error:
        report["error"] = str(error) if isinstance(error, RuntimeError) else type(error).__name__
    except BaseException as error:
        report.setdefault("error", type(error).__name__)
        raise
    finally:
        if remote is not None:
            try:
                require("remote-evidence", ["scp", *SSH_OPTIONS, "-r", f"{host}:{remote}", str(evidence / "remote")], timeout=120)
            except (OSError, RuntimeError):
                report.setdefault("error", "remote_evidence_download_failed")
                report["cleanup_error"] = "remote_evidence_download_failed"
                report["remote_cleanup"] = "retained"
            else:
                try:
                    if not remote_safe_to_remove:
                        raise RuntimeError("remote_job_cleanup_unverified")
                    require("remote-cleanup", ["ssh", *SSH_OPTIONS, host, f"rm -rf -- {remote} && test ! -e {remote}"])
                    report["remote_cleanup"] = "removed"
                except (OSError, RuntimeError) as error:
                    report["remote_cleanup"] = "retained"
                    report["cleanup_error"] = type(error).__name__
        report["passed"] = (
            checks_passed
            and "error" not in report
            and "cleanup_error" not in report
            and report["remote_cleanup"] == "removed"
        )
        (evidence / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps({"passed": report["passed"], "evidence": str(evidence), "remote_cleanup": report["remote_cleanup"]}))
    return 0 if report["passed"] else 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--previous-binary", required=True, type=Path)
    parser.add_argument("--candidate-binary", required=True, type=Path)
    parser.add_argument("--media-library", type=Path, help="Embed and sign the same reviewed native media dylib in both builds")
    parser.add_argument("--public-session", action="store_true", help="Attest both prebuilt hosts implement public sessions and advertise their component manifests; requires --media-library")
    parser.add_argument("--startup", action="store_true", help="Attest both prebuilt hosts implement startup-control and startup-service, then include startup metadata; requires --public-session")
    parser.add_argument("--input-target-binary", type=Path, help="Include and sign the native synthetic input target")
    parser.add_argument("--continuity-from", type=Path, help="Require the selected signing identity and builds to satisfy this installed host's full designated requirement")
    parser.add_argument("--previous-revision", default="unknown")
    parser.add_argument("--candidate-revision", default="unknown")
    parser.add_argument("--channel", required=True, choices=("development", "release"))
    parser.add_argument("--execution", choices=("gui-session", "ssh"), default="gui-session")
    parser.add_argument("--inventory", type=Path, default=ROOT / ".codex/verification.local.json")
    args = parser.parse_args()
    if args.public_session and args.media_library is None:
        parser.error("--public-session requires --media-library")
    if args.startup and not args.public_session:
        parser.error("--startup requires --public-session")
    if sys.platform != "darwin" or Path.cwd().resolve() != ROOT / ".codex":
        parser.error("Run on macOS from this project's .codex directory")
    return verify(args)


if __name__ == "__main__":
    raise SystemExit(main())
