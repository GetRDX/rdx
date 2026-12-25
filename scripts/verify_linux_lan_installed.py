#!/usr/bin/env python3
"""Verify Linux installed LAN identity under a fresh disposable passwd home."""

import argparse
import errno
import hashlib
import os
from pathlib import Path
import pwd
import re
import selectors
import shlex
import stat
import subprocess
import sys
import tempfile

from lan_fixture import add_scratch_argument, runtime_evidence, scratch_parent
import verify_lan_activation as activation


ROOT = Path(__file__).resolve().parents[1]
DIRECTORY_FLAGS = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
FILE_LIMIT = 1024 * 1024
STORE_FILES = {"identity.json", "inbound.json", "outbound.json",
               "identity.lock", "inbound.lock", "outbound.lock"}


def metadata(value):
    return {"device": value.st_dev, "inode": value.st_ino, "uid": value.st_uid,
            "mode": stat.S_IMODE(value.st_mode), "kind": stat.S_IFMT(value.st_mode),
            "nlink": value.st_nlink}


def same_identity(current, expected):
    return all(current[key] == expected[key] for key in ("device", "inode", "uid", "kind"))


def no_acl(descriptor, directory):
    names = ["system.posix_acl_access"]
    if directory:
        names.append("system.posix_acl_default")
    for name in names:
        try:
            os.getxattr(descriptor, name)
        except OSError as error:
            if error.errno == errno.ENODATA:
                continue
            raise
        raise ValueError("installed fixture acquired a POSIX ACL")
    return {name: "absent_ENODATA" for name in names}


class InstalledTree:
    def __init__(self, home, channel):
        self.home = home
        self.home_identity = metadata(home.lstat())
        self.suffix = (".local", "share", "rdx", channel, "LAN")
        self.root = home.joinpath(*self.suffix)
        self.identities = {}

    def open_directories(self):
        descriptors = []
        try:
            descriptors.append(os.open(self.home, DIRECTORY_FLAGS))
            if not same_identity(metadata(os.fstat(descriptors[0])), self.home_identity):
                raise ValueError("disposable home identity changed")
            for index, name in enumerate(self.suffix):
                try:
                    descriptor = os.open(name, DIRECTORY_FLAGS, dir_fd=descriptors[-1])
                except FileNotFoundError:
                    break
                descriptors.append(descriptor)
                current = metadata(os.fstat(descriptor))
                if current["uid"] != os.geteuid() or current["mode"] != 0o700:
                    raise ValueError("created installed directory lacks exact private ownership")
                relative = str(Path(*self.suffix[:index + 1]))
                if relative in self.identities and not same_identity(current, self.identities[relative]):
                    raise ValueError("created installed directory identity changed")
                self.identities.setdefault(relative, current)
            return descriptors
        except Exception:
            for descriptor in reversed(descriptors):
                os.close(descriptor)
            raise

    def inventory(self):
        descriptors = self.open_directories()
        result = {"root": str(self.root), "directories": {}, "files": {}}
        try:
            for index, descriptor in enumerate(descriptors[1:], start=1):
                relative = str(Path(*self.suffix[:index]))
                result["directories"][relative] = {
                    **metadata(os.fstat(descriptor)), "acl": no_acl(descriptor, True),
                }
                if index < len(self.suffix):
                    expected = {self.suffix[index]} if index + 1 < len(descriptors) else set()
                    if set(os.listdir(descriptor)) != expected:
                        raise ValueError("unexpected data beside the created installed suffix")
            if len(descriptors) != len(self.suffix) + 1:
                return result
            for name in sorted(os.listdir(descriptors[-1])):
                if name not in STORE_FILES and re.fullmatch(r"\.pending-(?:(?:identity|inbound|outbound)-)?[0-9a-f]{32}", name) is None:
                    raise ValueError("unexpected entry inside the disposable installed store")
                descriptor = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC | os.O_NONBLOCK,
                                     dir_fd=descriptors[-1])
                try:
                    current = os.fstat(descriptor)
                    if not (stat.S_ISREG(current.st_mode) and current.st_uid == os.geteuid()
                            and stat.S_IMODE(current.st_mode) == 0o600 and current.st_nlink == 1
                            and current.st_size <= FILE_LIMIT):
                        raise ValueError("installed file lacks exact private ownership or bounds")
                    with os.fdopen(os.dup(descriptor), "rb") as stream:
                        data = stream.read(FILE_LIMIT + 1)
                    if len(data) > FILE_LIMIT:
                        raise ValueError("installed file exceeded the read bound")
                    result["files"][name] = {
                        **metadata(current), "bytes": len(data),
                        "sha256": hashlib.sha256(data).hexdigest(),
                        "acl": no_acl(descriptor, False),
                    }
                finally:
                    os.close(descriptor)
            return result
        finally:
            for descriptor in reversed(descriptors):
                os.close(descriptor)

    def cleanup(self, inventory):
        descriptors = self.open_directories()
        removed = []
        try:
            if len(descriptors) == len(self.suffix) + 1:
                if set(os.listdir(descriptors[-1])) != set(inventory["files"]):
                    raise ValueError("installed entries changed before cleanup")
                for name, expected in inventory["files"].items():
                    current = metadata(os.stat(name, dir_fd=descriptors[-1], follow_symlinks=False))
                    if not same_identity(current, expected) or current["mode"] != 0o600 or current["nlink"] != 1:
                        raise ValueError("installed file identity changed before cleanup")
                for name in inventory["files"]:
                    os.unlink(name, dir_fd=descriptors[-1])
                    removed.append(str(self.root / name))
            for index in reversed(range(1, len(descriptors))):
                name = self.suffix[index - 1]
                relative = str(Path(*self.suffix[:index]))
                current = metadata(os.stat(name, dir_fd=descriptors[index - 1], follow_symlinks=False))
                if not same_identity(current, self.identities[relative]) or current["mode"] != 0o700:
                    raise ValueError("installed directory identity changed before cleanup")
                os.rmdir(name, dir_fd=descriptors[index - 1])
                removed.append(str(self.home / relative))
            return {"result": "removed_exact_created_suffix", "removed": removed,
                    "home_retained": self.home.is_dir()}
        finally:
            for descriptor in reversed(descriptors):
                os.close(descriptor)


def source_hashes():
    result = activation.source_hashes()
    paths = [Path(__file__).resolve(), ROOT / "crates/rdx-control/Cargo.toml"]
    paths.extend(sorted((ROOT / "crates/rdx-control/src").rglob("*.rs")))
    result.update({str(path.relative_to(ROOT)): activation.digest(path) for path in paths})
    return result


def parse_args():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--test-binary", type=Path, required=True)
    parser.add_argument("--disposable-home", type=scratch_parent, required=True)
    parser.add_argument("--channel", choices=("development", "release"), default="development")
    add_scratch_argument(parser)
    args = parser.parse_args()
    if sys.platform != "linux" or os.geteuid() == 0:
        parser.error("run as a disposable nonroot Linux account")
    if Path.cwd().resolve() != (ROOT / ".codex").resolve():
        parser.error("run this verifier from the project .codex directory")
    if not args.test_binary.is_absolute():
        parser.error("--test-binary must be the absolute compiler artifact path")
    binary = args.test_binary.resolve(strict=True)
    value = binary.lstat()
    if not (stat.S_ISREG(value.st_mode) and value.st_nlink == 1
            and os.access(binary, os.X_OK) and not value.st_mode & 0o022):
        parser.error("test binary must be one executable regular artifact without shared write access")
    args.test_binary = binary
    home = args.disposable_home
    if re.fullmatch(r"rdx-lan-installed-[a-z0-9]{8,32}", home.name) is None:
        parser.error("disposable home basename must match rdx-lan-installed-[a-z0-9]{8,32}")
    if pwd.getpwuid(os.geteuid()).pw_dir != str(home):
        parser.error("--disposable-home must exactly match the effective account's passwd home")
    value = home.lstat()
    if not (stat.S_ISDIR(value.st_mode) and value.st_uid == os.geteuid()
            and stat.S_IMODE(value.st_mode) == 0o700):
        parser.error("disposable passwd home must have exact effective-UID ownership and mode 0700")
    if os.path.lexists(home / ".local"):
        parser.error("disposable home already contains .local; existing installed data is never reset")
    return args


def launcher(directory, binary, attempt):
    environment = {name: str(directory / f"decoy-{attempt}-{name.lower()}") for name in
                   ("HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME")}
    if any(os.path.lexists(path) for path in environment.values()):
        raise ValueError("environment decoy unexpectedly exists")
    argv = ["/usr/bin/env", *(f"{name}={value}" for name, value in environment.items()), str(binary)]
    path = directory / f"installed-helper-{attempt}"
    script = "#!/bin/sh\nexec " + " ".join(shlex.quote(value) for value in argv) + ' "$@"\n'
    with path.open("x", encoding="utf-8") as stream:
        stream.write(script)
    os.chmod(path, 0o700)
    return path, {"path": str(path), "sha256": activation.digest(path), "script": script,
                  "exec_prefix": argv, "environment_overrides": environment}


def exercise(binary, tree, pool, report, checkpoint, roles, selector, observation):
    host_root = pool.new("installed-host")
    launch_root = pool.new("installed-launchers")

    def start_helper(attempt):
        executable, evidence = launcher(launch_root, binary, attempt)
        report["launchers"].append(evidence)
        checkpoint()
        helper, ready = activation.start_role(
            executable, "installed_helper", tree.root, roles, selector, observation,
        )
        evidence["child_argv"] = evidence["exec_prefix"] + helper.argv[1:]
        evidence["role_environment"] = {"RDX_ACTIVATION_ROLE": "installed_helper",
                                        "RDX_ACTIVATION_ROOT": str(tree.root)}
        report["installed_snapshots"].append(tree.inventory())
        checkpoint()
        return helper, ready

    host, host_ready = activation.start_role(binary, "host", host_root, roles, selector, observation)
    helper, helper_ready = start_helper(1)
    host_key = activation.identity_key(host_root, host_ready["key_digest"])
    helper_key = activation.identity_key(tree.root, helper_ready["key_digest"])
    activation.invite(host, selector, observation)
    first = activation.pair(helper, f"127.0.0.1:{host_ready['port']}", selector, observation)
    saved = activation.saved_entry(helper, selector, observation, "approved")
    before = activation.inspect(host, selector, observation)
    if saved["handle"] != first["handle"] or saved["peer_key"] != host_key:
        raise ValueError("installed saved approval does not match the authenticated host")
    if not activation.check(host, selector, observation) or not activation.check(helper, selector, observation):
        raise ValueError("fresh installed approval is not current on both roles")
    activation.assert_boundaries(host, ["prepared_saved", "host_approved"])
    activation.assert_boundaries(helper, ["intent_saved", "receipt_saved", "activation_dial", "helper_approved"])
    report["phases"].append({"name": "installed_pair", "result": "passed", "saved": saved,
                             "host": before, "helper": activation.inspect(helper, selector, observation)})
    report["installed_snapshots"].append(tree.inventory())
    checkpoint()
    activation.stop_role(helper, selector, observation)
    activation.stop_role(host, selector, observation)

    host, restarted_host = activation.start_role(binary, "host", host_root, roles, selector, observation)
    helper, restarted_helper = start_helper(2)
    if restarted_host["key_digest"] != host_ready["key_digest"] or restarted_helper["key_digest"] != helper_ready["key_digest"]:
        raise ValueError("restart changed a durable identity")
    if activation.saved_entry(helper, selector, observation, "approved") != saved:
        raise ValueError("restart changed the durable saved approval")
    recovered = activation.resume(helper, saved["handle"], f"127.0.0.1:{restarted_host['port']}", selector, observation)
    after = activation.inspect(host, selector, observation)
    if after["debit_count"] != before["debit_count"]:
        raise ValueError("installed approval recovery charged another enrollment debit")
    if recovered["receipt_digest"] != first["receipt_digest"] or recovered["handle"] != first["handle"]:
        raise ValueError("installed approval recovery changed the saved receipt or handle")
    if not activation.check(host, selector, observation) or not activation.check(helper, selector, observation):
        raise ValueError("recovered installed approvals are not both current")
    report["phases"].append({"name": "installed_restart_and_recovery", "result": "passed",
                             "helper_key_digest": restarted_helper["key_digest"],
                             "receipt_digest": recovered["receipt_digest"], "host": after})
    checkpoint()

    helper.send({"op": "revoke", "peer_key": host_key, "expected_generation": saved["generation"] + 1})
    activation.expect_error(helper, selector, observation, "revoke", {"rejected"})
    if not activation.check(helper, selector, observation):
        raise ValueError("invalid generation cancelled installed approval")
    host.send({"op": "revoke", "peer_key": helper_key, "expected_generation": 0})
    revoked_host = activation.expect(host, selector, observation, "revoked")
    if revoked_host["generation"] != 1 or activation.check(host, selector, observation):
        raise ValueError("host revocation retained current authority")
    if not activation.check(helper, selector, observation):
        raise ValueError("host-local revocation mutated disconnected installed authority")
    helper.send({"op": "revoke", "peer_key": host_key, "expected_generation": saved["generation"]})
    revoked_helper = activation.expect(helper, selector, observation, "revoked")
    if revoked_helper["generation"] != saved["generation"] + 1 or activation.check(helper, selector, observation):
        raise ValueError("installed helper revocation retained current authority")
    helper.send({"op": "resume", "handle": saved["handle"], "target": f"127.0.0.1:{restarted_host['port']}"})
    activation.expect_error(helper, selector, observation, "resume", {"rejected"})
    report["phases"].append({"name": "installed_generation_and_revocation", "result": "passed",
                             "host": activation.inspect(host, selector, observation),
                             "helper": activation.inspect(helper, selector, observation)})
    report["installed_snapshots"].append(tree.inventory())
    checkpoint()
    activation.stop_role(helper, selector, observation)
    activation.stop_role(host, selector, observation)


def main():
    args = parse_args()
    evidence_parent = ROOT / ".codex/evidence"
    evidence_parent.mkdir(mode=0o700, exist_ok=True)
    evidence = Path(tempfile.mkdtemp(prefix="linux-lan-installed-", dir=evidence_parent))
    os.chmod(evidence, 0o700)
    report_path = evidence / "report.json"
    tree = InstalledTree(args.disposable_home, args.channel)
    pool = activation.ScratchPool(args.scratch_parent)
    roles = []
    report = {
        "schema_version": 1, "result": "running",
        "scope": "real installed LAN helper storage, loopback activation, restart, and local authority under a disposable Linux passwd home; no packaged Electron, graphical viewer, public CLI, cross-machine LAN, or power-loss claim",
        "artifact_provenance": "caller supplied exact compiler artifact; hashes bind observed files but do not independently prove compilation provenance",
        "argv": sys.argv, "binary": {"path": str(args.test_binary), "sha256_before": activation.digest(args.test_binary)},
        "source_sha256_before": source_hashes(), "channel": args.channel,
        "home_before": {"path": str(tree.home), **tree.home_identity,
                        "entries": sorted(path.name for path in tree.home.iterdir()), "local_absent": True},
        "phases": [], "launchers": [], "installed_snapshots": [], "roles": [], "scratch_roots": [],
    }

    def checkpoint():
        report["roles"] = [
            {**role.report(), "role_environment": {
                "RDX_ACTIVATION_ROLE": role.role, "RDX_ACTIVATION_ROOT": str(role.root),
            }} for role in roles
        ]
        report["scratch_roots"] = pool.report()
        activation.save(report_path, report)

    checkpoint()
    with selectors.DefaultSelector() as selector:
        try:
            report["revision"] = subprocess.run(
                ["git", "rev-parse", "HEAD"], cwd=ROOT, capture_output=True,
                text=True, check=True, timeout=5,
            ).stdout.strip()
            report["runtime"] = runtime_evidence(args.scratch_parent)
            report["passwd_home_runtime"] = runtime_evidence(tree.home)
            admitted = {"btrfs": 0x9123683E, "ext4": 0xEF53, "xfs": 0x58465342}
            scratch_filesystem = report["runtime"]["mount"]["filesystem"]
            scratch_device = report["runtime"]["device"]
            for runtime in (report["runtime"], report["passwd_home_runtime"]):
                filesystem = runtime["mount"]["filesystem"]
                magic = int(runtime["filesystem"]["magic_hex"], 16)
                if (admitted.get(filesystem) != magic or filesystem != scratch_filesystem
                        or runtime["device"] != scratch_device):
                    raise ValueError("installed proof requires matching Btrfs, ext4, or XFS scratch and passwd home evidence")
                if runtime["mount_flags"] & os.ST_RDONLY:
                    raise ValueError("installed proof requires writable scratch and passwd home mounts")
            report["passwd_home"] = pwd.getpwuid(os.geteuid()).pw_dir
            checkpoint()
            exercise(args.test_binary, tree, pool, report, checkpoint, roles, selector, [0])
            report["result"] = "passed"
        except Exception as error:
            report.update(result="failed", error=str(error), error_type=type(error).__name__)
        finally:
            errors = []
            for role in roles:
                try:
                    if role.cleanup == "pending":
                        role.stop(selector)
                except Exception as error:
                    errors.append(str(error))
            children_exited = all(role.process.poll() is not None for role in roles)
            try:
                if not children_exited:
                    raise ValueError("a child is still running; retaining all owned state")
                if any(role.role == "installed_helper" for role in roles):
                    final_inventory = tree.inventory()
                    report["installed_snapshots"].append(final_inventory)
                    checkpoint()
                    report["installed_cleanup"] = tree.cleanup(final_inventory)
                else:
                    report["installed_cleanup"] = {"result": "no_installed_child_started"}
            except Exception as error:
                report["installed_cleanup"] = {"result": "retained_after_failure", "error": str(error)}
                errors.append(str(error))
            for item in report["launchers"]:
                try:
                    item["sha256_after"] = activation.digest(Path(item["path"]))
                    item["decoys_absent"] = all(not os.path.lexists(path) for path in item["environment_overrides"].values())
                    if item["sha256_after"] != item["sha256"] or not item["decoys_absent"]:
                        errors.append("launcher changed or an environment decoy was created")
                except Exception as error:
                    errors.append(str(error))
            if children_exited:
                errors.extend(pool.cleanup())
            try:
                report["home_after"] = {"path": str(tree.home), **metadata(tree.home.lstat()),
                                        "entries": sorted(path.name for path in tree.home.iterdir())}
                if not same_identity(report["home_after"], tree.home_identity) or report["home_after"]["entries"] != report["home_before"]["entries"]:
                    errors.append("disposable home identity or original entries changed")
                report["source_sha256_after"] = source_hashes()
                report["binary"]["sha256_after"] = activation.digest(args.test_binary)
                report["artifacts_unchanged"] = report["source_sha256_before"] == report["source_sha256_after"] and report["binary"]["sha256_before"] == report["binary"]["sha256_after"]
                if not report["artifacts_unchanged"]:
                    errors.append("source or binary changed during installed verification")
            except Exception as error:
                errors.append(str(error))
            if errors:
                report.update(result="failed", cleanup_errors=errors)
            checkpoint()
    print(report_path)
    return 0 if report["result"] == "passed" else 1


if __name__ == "__main__":
    raise SystemExit(main())
