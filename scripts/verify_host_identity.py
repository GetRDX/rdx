#!/usr/bin/env python3
"""Verify public host identity from a second Mac across an owned host restart."""

import argparse
import hashlib
import ipaddress
import json
import os
from pathlib import Path
import re
import shutil
import sys
import tempfile

from verify_device_status import REMOTE_RUNNER, SSH_OPTIONS, RemoteStage, doctor, idle, run
from verify_public_host import (
    TRANSIENT_CONTROL_ERRORS,
    Evidence,
    Foreground,
    control,
    inspect,
    owned_state,
    wait_absent,
)


ROOT = Path(__file__).resolve().parents[1]
STATUS_FIELDS = {
    "listener": "listening",
    "screen_capture": "granted",
    "accessibility": "granted",
    "desktop": "verification_pending",
    "occupancy": "vacant",
}
AVAILABILITY_KEYS = {"generation", "available_age_ms", "uncertainty_ms", "valid"}


def ssh_alias(value):
    if not isinstance(value, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]*", value):
        raise ValueError("inventory ssh_host must be an SSH alias")
    return value


class ProbeStage(RemoteStage):
    def __init__(self, host, evidence, python):
        super().__init__(ssh_alias(host), evidence, python)
        self.binary_identity = None

    def stage(self, probe):
        created = json.loads(self.script("""import json, os, tempfile
path = tempfile.mkdtemp(prefix='rdx-host-identity-', dir='/tmp')
os.chmod(path, 0o700)
directory = os.lstat(path)
fd = os.open(path + '/rdx', os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o700)
binary = os.fstat(fd)
os.close(fd)
print(json.dumps(dict(path=path, directory=[directory.st_dev, directory.st_ino],
                     binary=[binary.st_dev, binary.st_ino])))
"""))
        if not re.fullmatch(r"/tmp/rdx-host-identity-[A-Za-z0-9_-]+", created["path"]):
            raise RuntimeError("remote staging returned an unsafe path")
        self.directory = created["path"]
        self.identity = created["directory"]
        self.binary_identity = created["binary"]
        self.evidence.event("remote_probe_owned", directory=self.directory,
                            directory_identity=self.identity, binary_identity=self.binary_identity)
        run(["scp", *SSH_OPTIONS, str(probe), f"{self.host}:{self.directory}/rdx"], self.evidence)
        digest = self.script("""import hashlib, json, os, stat, sys
fd = os.open(sys.argv[1], os.O_RDONLY | os.O_NOFOLLOW)
s = os.fstat(fd)
if not stat.S_ISREG(s.st_mode) or [s.st_dev, s.st_ino] != json.loads(sys.argv[2]):
    raise RuntimeError('staged probe ownership changed')
os.fchmod(fd, 0o700)
with os.fdopen(fd, 'rb') as source:
    print(hashlib.file_digest(source, 'sha256').hexdigest())
""", self.directory + "/rdx", json.dumps(self.binary_identity)).strip()
        if digest != self.evidence.report["probe_sha256"]:
            raise RuntimeError("staged probe hash differs from local artifact")
        self.evidence.event("remote_probe_hash_verified", sha256=digest)

    def cleanup(self):
        if self.directory is None:
            return
        self.script("""import json, os, stat, sys
path = sys.argv[1]
fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
try:
    s = os.fstat(fd)
    if (s.st_uid != os.geteuid() or stat.S_IMODE(s.st_mode) != 0o700
            or [s.st_dev, s.st_ino] != json.loads(sys.argv[2])):
        raise RuntimeError('remote directory ownership changed; cleanup refused')
    try:
        binary = os.stat('rdx', dir_fd=fd, follow_symlinks=False)
    except FileNotFoundError:
        pass
    else:
        if (not stat.S_ISREG(binary.st_mode) or binary.st_uid != os.geteuid()
                or [binary.st_dev, binary.st_ino] != json.loads(sys.argv[3])):
            raise RuntimeError('remote probe ownership changed; cleanup refused')
        os.unlink('rdx', dir_fd=fd)
    current = os.lstat(path)
    if [current.st_dev, current.st_ino] != json.loads(sys.argv[2]):
        raise RuntimeError('remote directory replaced; cleanup refused')
    os.rmdir(path)
finally:
    os.close(fd)
if os.path.lexists(path):
    raise RuntimeError('owned remote directory is still present')
print('owned staged probe and directory absent')
""", self.directory, json.dumps(self.identity), json.dumps(self.binary_identity))
        self.evidence.event("remote_cleanup_confirmed", directory=self.directory)


def probe_report(result, expected):
    report = json.loads(result["stdout"])
    if (report.get("schema_version") != 1 or report.get("result") != expected
            or report.get("platform", {}).get("os") != "macos"):
        raise RuntimeError("remote probe did not confirm the expected Mac result")
    return report


def valid_u64(value):
    return type(value) is int and 0 <= value < 2**64


def valid_availability(value):
    if type(value) is not dict or set(value) != AVAILABILITY_KEYS:
        return False
    age = value["available_age_ms"]
    return (
        valid_u64(value["generation"])
        and (age is None or valid_u64(age))
        and valid_u64(value["uncertainty_ms"])
        and type(value["valid"]) is bool
    )


def valid_status(status):
    if type(status) is not dict or set(status) != set(STATUS_FIELDS) | {"availability"}:
        return False
    return (
        all(status[key] == expected for key, expected in STATUS_FIELDS.items())
        and valid_availability(status["availability"])
    )


def observation(result, node, instance):
    report = probe_report(result, "observed")
    host = report.get("host")
    if host != {"node": node, "instance": instance} or not valid_status(report.get("status")):
        raise RuntimeError("observation did not match the live node, instance, and vacant host status")
    return host


class OwnedHost:
    def __init__(self, cli, evidence):
        self.cli = cli
        self.evidence = evidence
        self.foreground = None
        self.instance = None

    def start(self):
        if inspect() is not None:
            raise RuntimeError("host appeared during preflight; no lifecycle action taken")
        self.foreground = Foreground([str(self.cli), "host"], self.evidence)
        self.foreground.wait_ready()
        state = inspect()
        if state is None or self.foreground.poll() is not None:
            raise RuntimeError("owned foreground CLI has no live host")
        self.instance = state["instance"]
        self.evidence.event("owned_host", state=state)
        idle(self.instance, self.evidence, "host_started")

    def stop(self):
        try:
            if self.instance is not None:
                owned_state(self.instance)
                response = control({"kind": "stop", "instance": self.instance}, timeout=55)
                self.evidence.event("owned_cleanup_stop", response=response)
                wait_absent(self.instance, self.evidence)
                if self.foreground.wait() != 0:
                    raise RuntimeError("owned foreground CLI did not exit successfully")
            elif self.foreground is not None:
                try:
                    current = inspect()
                except TRANSIENT_CONTROL_ERRORS:
                    current = None
                if current is not None:
                    self.instance = current["instance"]
                    response = control({"kind": "stop", "instance": self.instance}, timeout=55)
                    self.evidence.event("owned_cleanup_stop", response=response)
                    wait_absent(self.instance, self.evidence)
        finally:
            if self.foreground is not None:
                self.foreground.dispose()
                if self.instance is None:
                    try:
                        current = inspect()
                    except TRANSIENT_CONTROL_ERRORS:
                        current = None
                    if current is not None:
                        self.instance = current["instance"]
                        response = control({"kind": "stop", "instance": self.instance}, timeout=55)
                        self.evidence.event("owned_cleanup_stop", response=response)
                wait_absent(self.instance, self.evidence, timeout=5)


def verify(cli, probe, remote, evidence, tailscale):
    initial = inspect()
    evidence.event("initial_inspect", state=initial)
    if initial is not None:
        raise RuntimeError("pre-existing host; no lifecycle action taken")
    doctor(run([str(cli), "doctor", "--json"], evidence, timeout=10))
    daemon = json.loads(run([tailscale, "status", "--json"], evidence, timeout=10))
    node = daemon.get("Self", {}).get("ID")
    addresses = daemon.get("Self", {}).get("TailscaleIPs", [])
    if daemon.get("BackendState") != "Running" or not isinstance(node, str) or not node or not addresses:
        raise RuntimeError("local daemon did not provide a running node identity and address")
    address = ipaddress.ip_address(addresses[0])
    target = f"[{address}]:49379" if address.version == 6 else f"{address}:49379"
    evidence.event("local_daemon_identity", node=node, target=target)
    previous = None
    cleanup_errors = []
    try:
        remote.stage(probe)
        for cycle in range(2):
            host = OwnedHost(cli, evidence)
            try:
                host.start()
                if host.instance == previous:
                    raise RuntimeError("host restart reused its instance identity")
                for _ in range(2):
                    observed = observation(remote.cli("observe", target, node), node, host.instance)
                    evidence.event("authenticated_observation", cycle=cycle, host=observed)
                    idle(host.instance, evidence, "after_observation")
                if previous is not None:
                    for reason, expected_node, expected_instance in (
                        ("stale_instance", node, previous),
                        ("wrong_node", "rdx-verifier-wrong-node-" + node, host.instance),
                    ):
                        probe_report(remote.cli("reject", target, expected_node, expected_instance),
                                     "identity_rejected")
                        evidence.event("bound_identity_rejected", reason=reason,
                                       expected_node=expected_node, expected_instance=expected_instance)
                        idle(host.instance, evidence, "after_" + reason)
                    observation(remote.cli("observe", target, node), node, host.instance)
                    idle(host.instance, evidence, "after_final_observation")
                previous = host.instance
            except BaseException as error:
                evidence.event("host_verification_error", error=f"{type(error).__name__}: {error}")
                raise
            finally:
                try:
                    host.stop()
                except Exception as error:
                    cleanup_errors.append(str(error))
                    evidence.event("host_cleanup_error", error=str(error))
                    raise
    except BaseException as error:
        evidence.event("verification_error", error=f"{type(error).__name__}: {error}")
        raise
    finally:
        try:
            remote.cleanup()
        except Exception as error:
            cleanup_errors.append(str(error))
            evidence.event("remote_cleanup_error", error=str(error))
        evidence.report["cleanup_confirmed"] = not cleanup_errors
        evidence.save()
        if cleanup_errors:
            raise RuntimeError("verification cleanup was not confirmed")
    evidence.report["result"] = "passed"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", required=True, type=Path)
    parser.add_argument("--probe", required=True, type=Path)
    parser.add_argument("--config", type=Path, default=Path("verification.local.json"))
    parser.add_argument("--remote-python", default="python3")
    parser.add_argument("--tailscale", default=shutil.which("tailscale") or "/Applications/Tailscale.app/Contents/MacOS/tailscale")
    args = parser.parse_args()
    if Path.cwd().resolve() != ROOT / ".codex":
        parser.error("run from the project's .codex directory")
    os.umask(0o077)
    evidence_root = ROOT / ".codex/evidence"
    evidence_root.mkdir(exist_ok=True)
    directory = Path(tempfile.mkdtemp(prefix="host-identity-", dir=evidence_root))
    try:
        evidence = Evidence(directory, args.cli.resolve())
    except OSError as error:
        (directory / "report.json").write_text(json.dumps({
            "result": "failed", "cleanup_confirmed": False, "error": str(error), "events": [],
        }, indent=2) + "\n")
        print(json.dumps({"result": "failed", "evidence": str(directory)}))
        return 1
    evidence.report["scope"] = (
        "two-Mac public identity observations across restart and mismatched desktop admission rejection; "
        "reported vacant state only; no physical capture counter or valid desktop admission proof")
    try:
        evidence.report.update(
            probe=str(args.probe.resolve()), probe_sha256=hashlib.sha256(args.probe.read_bytes()).hexdigest(),
            verifier_sha256=hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
            remote_runner_sha256=hashlib.sha256(REMOTE_RUNNER.encode()).hexdigest(),
            checkout_revision=run(["git", "-C", str(ROOT), "rev-parse", "HEAD"], evidence, timeout=5).strip())
        evidence.save()
        alias = ssh_alias(json.loads(args.config.read_text())["ssh_host"])
        verify(args.cli.resolve(), args.probe.resolve(), ProbeStage(alias, evidence, args.remote_python),
               evidence, args.tailscale)
    except BaseException as error:
        evidence.report.update(result="failed", error=f"{type(error).__name__}: {error}")
    evidence.save()
    print(json.dumps({"result": evidence.report["result"], "evidence": str(directory)}))
    return 0 if evidence.report["result"] == "passed" else 1


if __name__ == "__main__":
    sys.exit(main())
