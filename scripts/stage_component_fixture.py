#!/usr/bin/env python3
"""Stage the macOS host's local component archive and compile the isolated native fixture."""

import argparse
import gzip
import hashlib
import json
import os
from pathlib import Path
import signal
import stat
import struct
import subprocess
import sys
import tarfile
import time

from stage_npm_preview import project_codex, source_snapshot


ROOT = Path(__file__).resolve().parents[1]


def require(value, code):
    if not value:
        raise RuntimeError(code)


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def ascii_bytes(value, code="non_ascii_fixture_path"):
    try:
        return value.encode("ascii")
    except UnicodeEncodeError as error:
        raise RuntimeError(code) from error


def entries(bundle, logical_root=None):
    bundle = bundle.resolve(strict=True)
    require(bundle.is_dir() and not bundle.is_symlink(), "invalid_source_bundle")
    root_name = logical_root or bundle.name
    ascii_bytes(root_name)
    result = [(root_name, bundle)]
    result.extend((f"{root_name}/{path.relative_to(bundle).as_posix()}", path)
                  for path in sorted(bundle.rglob("*"), key=lambda item: ascii_bytes(item.relative_to(bundle).as_posix())))
    return result


def tree_hash(bundle, logical_root=None):
    bundle = bundle.resolve(strict=True)
    digest = hashlib.sha256()
    for relative, path in entries(bundle, logical_root):
        metadata = path.lstat()
        path_bytes = ascii_bytes(relative)
        if stat.S_ISDIR(metadata.st_mode):
            kind, body = b"D", b""
        elif stat.S_ISREG(metadata.st_mode):
            content = path.read_bytes()
            kind, body = b"F", struct.pack(">Q", len(content)) + content
        elif stat.S_ISLNK(metadata.st_mode):
            target = os.readlink(path)
            target_bytes = ascii_bytes(target, "non_ascii_fixture_link")
            require(not Path(target).is_absolute(), "absolute_fixture_link")
            resolved = path.resolve(strict=True)
            require(resolved == bundle or bundle in resolved.parents, "escaping_fixture_link")
            kind, body = b"L", struct.pack(">I", len(target_bytes)) + target_bytes
        else:
            raise RuntimeError("special_fixture_entry")
        digest.update(kind + struct.pack(">I", len(path_bytes)) + path_bytes
                      + struct.pack(">I", stat.S_IMODE(metadata.st_mode) & 0o777) + body)
    return digest.hexdigest()


def archive_bundle(bundle, output, logical_root=None):
    bundle = bundle.resolve(strict=True)
    with output.open("xb") as raw:
        with gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=0) as compressed:
            with tarfile.open(fileobj=compressed, mode="w", format=tarfile.USTAR_FORMAT) as archive:
                for relative, path in entries(bundle, logical_root):
                    metadata = path.lstat()
                    info = tarfile.TarInfo(relative)
                    info.mode = stat.S_IMODE(metadata.st_mode) & 0o777
                    info.uid = info.gid = 0
                    info.uname = info.gname = ""
                    info.mtime = 0
                    if stat.S_ISDIR(metadata.st_mode):
                        info.type = tarfile.DIRTYPE
                        archive.addfile(info)
                    elif stat.S_ISLNK(metadata.st_mode):
                        info.type = tarfile.SYMTYPE
                        info.linkname = os.readlink(path)
                        archive.addfile(info)
                    else:
                        info.size = metadata.st_size
                        with path.open("rb") as source:
                            archive.addfile(info, source)


def signing_identity(bundle):
    verify = subprocess.run(["/usr/bin/codesign", "--verify", "--deep", "--strict", str(bundle)],
                            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            timeout=60, check=False)
    require(verify.returncode == 0, "fixture_signature_invalid")
    detail = subprocess.run(["/usr/bin/codesign", "-d", "--verbose=4", "-r-", str(bundle)],
                            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            timeout=60, check=False)
    require(detail.returncode == 0, "fixture_signature_detail_failed")
    team = requirement = None
    for line in detail.stderr.decode(errors="strict").splitlines():
        if line.startswith("TeamIdentifier="):
            team = line.partition("=")[2]
    for line in detail.stdout.decode(errors="strict").splitlines():
        if line.startswith("designated => "):
            requirement = "=" + line.removeprefix("designated => ")
    require(team and requirement and requirement.startswith("=")
            and "\0" not in requirement and "\n" not in requirement,
            "fixture_signing_identity_missing")
    return team, requirement


def run_recorded(output, receipt, label, argv, environment, timeout):
    row = {"label": label, "argv": [str(item) for item in argv], "startedAt": time.time()}
    receipt["commands"].append(row)
    save_receipt(output, receipt)
    with (output / f"{label}.stdout").open("xb") as stdout, (output / f"{label}.stderr").open("xb") as stderr:
        child = subprocess.Popen(row["argv"], cwd=project_codex(), env=environment,
                                 stdin=subprocess.DEVNULL, stdout=stdout, stderr=stderr,
                                 start_new_session=True)
        row["pid"] = child.pid
        deadline = time.monotonic() + timeout
        while child.poll() is None:
            if os.fstat(stdout.fileno()).st_size + os.fstat(stderr.fileno()).st_size > 32 * 1024 * 1024:
                row["failure"] = "output_limit"
                break
            if time.monotonic() >= deadline:
                row["failure"] = "deadline"
                break
            time.sleep(0.1)
        if child.poll() is None:
            os.killpg(child.pid, signal.SIGTERM)
            try:
                child.wait(5)
            except subprocess.TimeoutExpired:
                os.killpg(child.pid, signal.SIGKILL)
                child.wait(5)
        row["exitCode"] = child.returncode
        try:
            os.killpg(child.pid, 0)
        except ProcessLookupError:
            row["cleanupConfirmed"] = True
        else:
            row["failure"] = row.get("failure") or "owned_process_group_remained"
            row["cleanupConfirmed"] = False
            try:
                os.killpg(child.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            deadline = time.monotonic() + 3
            while time.monotonic() < deadline:
                try:
                    os.killpg(child.pid, 0)
                except ProcessLookupError:
                    row["cleanupConfirmed"] = True
                    break
                time.sleep(0.05)
        row["finishedAt"] = time.time()
    save_receipt(output, receipt)
    require(child.returncode == 0 and row["cleanupConfirmed"] and "failure" not in row,
            f"{label}_failed")


def save_receipt(output, receipt):
    temporary = output / "receipt.next.json"
    temporary.write_text(json.dumps(receipt, indent=2) + "\n")
    os.replace(temporary, output / "receipt.json")


def stage(output, port, host):
    """Archives the signed macOS host at `host` and compiles the fixture CLI that pins it at a loopback source."""
    require(sys.platform == "darwin", "fixture_requires_native_platform")
    output = output.absolute()
    evidence = (project_codex() / "evidence").resolve(strict=True)
    require(output.parent.resolve(strict=True) == evidence and output.name.startswith("component-fixture-"),
            "output_must_be_new_ignored_evidence")
    output.mkdir(mode=0o700)
    receipt = {"schemaVersion": 1, "result": "building", "commands": []}
    try:
        metadata = output.lstat()
        require(stat.S_IMODE(metadata.st_mode) == 0o700 and metadata.st_uid == os.geteuid(), "unsafe_output")
        save_receipt(output, receipt)
        app_name = "RDX Host Development.app"
        archives = output / "archives"
        archives.mkdir(mode=0o700)
        supplied = host.absolute()
        metadata = supplied.lstat()
        require(stat.S_ISDIR(metadata.st_mode) and not stat.S_ISLNK(metadata.st_mode)
                and supplied.resolve(strict=True) == supplied, "invalid_source_bundle")
        before = tree_hash(host, app_name)
        archive = archives / "host.app.tar.gz"
        archive_bundle(host, archive, app_name)
        require(tree_hash(host, app_name) == before, "source_bundle_changed")
        manifest = json.loads((host / "Contents/Resources/rdx-component.json").read_text())
        team, requirement = signing_identity(host)
        pin = {
            "component": "host", "version": manifest["version"],
            "rust_target": "aarch64-apple-darwin", "component_architecture": manifest["architecture"],
            "control_protocol": manifest["control_protocol"], "session_protocol": manifest["session_protocol"],
            "media_abi": manifest["media_abi"], "app_name": app_name,
            "url": f"http://127.0.0.1:{port}/host.app.tar.gz",
            "compressed_bytes": archive.stat().st_size, "archive_sha256": sha256(archive),
            "tree_sha256": before, "max_expanded_bytes": len(gzip.decompress(archive.read_bytes())),
            "max_entries": len(entries(host, app_name)),
            "max_file_bytes": max(path.lstat().st_size for _, path in entries(host, app_name)
                                  if path.is_file() and not path.is_symlink()),
            "max_path_bytes": 512, "max_depth": 32,
            "codesign_requirement": requirement, "team_identifier": team,
        }
        isolated = output / "isolated"
        for path in (isolated, isolated / "cache", isolated / "attempts"):
            path.mkdir(mode=0o700)
        catalog = {"schema_version": 1, "channel": "development", "isolated_root": str(isolated),
                   "cache_root": str(isolated / "cache"), "attempt_root": str(isolated / "attempts"),
                   "artifacts": [pin]}
        catalog_path = output / "catalog.json"
        catalog_path.write_text(json.dumps(catalog, separators=(",", ":")) + "\n")
        target = output / "target"
        environment = dict(os.environ)
        for key in ("RUSTFLAGS", "CARGO_BUILD_RUSTFLAGS", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"):
            environment.pop(key, None)
        environment.update(RDX_DISTRIBUTION_FIXTURE=str(catalog_path), RDX_BUILD_CHANNEL="development",
                           CARGO_TARGET_DIR=str(target))
        command = ["cargo", "build", "--locked", "--manifest-path", str(ROOT / "Cargo.toml"),
                   "--target-dir", str(target), "-p", "rdx", "--bin", "rdx-component-fixture",
                   "--features", "distribution-fixture"]
        snapshot = source_snapshot()
        receipt["source"] = snapshot
        run_recorded(output, receipt, "cargo-build", command, environment, 1200)
        require(source_snapshot() == snapshot, "source_changed_during_build")
        binary = target / "debug/rdx-component-fixture"
        require(binary.is_file() and os.access(binary, os.X_OK), "fixture_binary_missing")
        receipt.update({"result": "staged", "port": port, "catalog": str(catalog_path),
                        "catalogSha256": sha256(catalog_path), "binary": str(binary), "binarySha256": sha256(binary),
                        "archives": {"host": {"path": str(archive), "sha256": pin["archive_sha256"],
                                              "bytes": pin["compressed_bytes"], "treeSha256": before}},
                        "sourceTreeSha256": {"host": before}, "platform": "macos", "samePublisher": True,
                        "sourceApps": {"host": str(host)}})
        save_receipt(output, receipt)
        return output / "receipt.json"
    except BaseException as error:
        receipt_path = output / "receipt.json"
        if receipt_path.is_file():
            receipt.update(result="failed", error=f"{type(error).__name__}:{error}")
            save_receipt(output, receipt)
        raise


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--port", required=True, type=int)
    parser.add_argument("--host-app", required=True, type=Path)
    arguments = parser.parse_args()
    require(Path.cwd().resolve() == project_codex(), "run_from_project_codex")
    require(1024 <= arguments.port <= 65535, "invalid_loopback_port")
    receipt = stage(arguments.output, arguments.port, arguments.host_app)
    print(json.dumps({"result": "staged", "receipt": str(receipt)}))


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as error:
        print(str(error), file=sys.stderr)
        raise SystemExit(1)
