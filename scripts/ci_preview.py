#!/usr/bin/env python3
"""Build an unsigned development CLI and test the executable inside the preview archive."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile
import tomllib
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo

from privacy_check import PATTERNS

CLI = "rdx.exe" if os.name == "nt" else "rdx"
NOTICES = ("LICENSE-MIT", "LICENSE-APACHE", "THIRD-PARTY-NOTICES.md")
METADATA = "BUILD-METADATA.json"
ARCHIVE_FILES = tuple("rdx-preview/" + name for name in (CLI, *NOTICES, METADATA))
CREDENTIAL = re.compile(PATTERNS["credential"].pattern.encode("ascii"))


class PreviewError(RuntimeError):
    pass


def run(*command, cwd=None, env=None):
    result = subprocess.run(command, cwd=cwd, env=env, text=True, capture_output=True)
    if result.returncode:
        raise PreviewError(f"{Path(command[0]).name} failed with exit code {result.returncode}")
    return result.stdout.strip()


def build_paths(source):
    home = Path.home()
    return {
        source: "/rdx/source",
        home: "/rdx/home",
        Path(os.getenv("CARGO_HOME", home / ".cargo")): "/rdx/cargo",
        Path(os.getenv("RUSTUP_HOME", home / ".rustup")): "/rdx/rustup",
    }


def binary_markers(binary, source):
    markers = set()
    for root in build_paths(source):
        for path in {str(root), str(root.resolve())}:
            for form in {path, path.replace("/", "\\"), path.replace("\\", "/")}:
                markers.update((form.encode(), form.encode("utf-16le")))
    data = binary.read_bytes()
    if any(marker in data for marker in markers):
        raise PreviewError("CLI contains an embedded local path")
    if CREDENTIAL.search(data) or b"BEGIN PRIVATE KEY" in data:
        raise PreviewError("CLI contains a credential marker")


def safe_archive_members(archive):
    with ZipFile(archive) as bundle:
        if tuple(bundle.namelist()) != ARCHIVE_FILES or any(
            not stat.S_ISREG(item.external_attr >> 16) for item in bundle.infolist()
        ):
            raise PreviewError("unexpected file or mode in preview archive")
        if bundle.testzip() is not None:
            raise PreviewError("damaged preview archive")
        return bundle.namelist()


def write_zip(archive, files):
    with ZipFile(archive, "x") as bundle:
        for name in ARCHIVE_FILES:
            path = files[name]
            if not stat.S_ISREG(path.lstat().st_mode):
                raise PreviewError("preview input must be a regular file")
            info = ZipInfo(name)
            info.create_system = 3
            info.external_attr = (stat.S_IFREG | (0o755 if name == ARCHIVE_FILES[0] else 0o644)) << 16
            bundle.writestr(info, path.read_bytes(), compress_type=ZIP_DEFLATED)


def package(output):
    source = Path.cwd()
    revision = run("git", "rev-parse", "HEAD")
    if not re.fullmatch("[0-9a-f]{40}", revision) or revision != os.getenv("GITHUB_SHA", revision):
        raise PreviewError("checkout does not match the selected commit")
    if run("git", "status", "--porcelain", "--untracked-files=all"):
        raise PreviewError("start from a clean checkout")
    if output.exists() or output.is_symlink():
        raise PreviewError("choose a new output directory")
    version = tomllib.loads(Path("Cargo.toml").read_text(encoding="utf-8"))["workspace"]["package"]["version"]
    flags = ["-C", "strip=symbols"]
    for path, label in build_paths(source).items():
        flags.extend(("--remap-path-prefix", f"{path.resolve()}={label}"))
    env = {k: v for k, v in os.environ.items() if not k.startswith(("RDX_", "ACTIONS_", "GH_", "GITHUB_"))}
    env.update(RDX_BUILD_CHANNEL="development", CARGO_ENCODED_RUSTFLAGS="\x1f".join(flags))
    subprocess.run(["cargo", "build", "--locked", "--release", "-p", "rdx", "--bin", "rdx"], env=env, check=True)
    binary = Path(env.get("CARGO_TARGET_DIR", "target")) / "release" / CLI
    if not stat.S_ISREG(binary.lstat().st_mode):
        raise PreviewError("CLI must be a regular file")
    binary_markers(binary, source)
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    with tempfile.TemporaryDirectory(prefix="rdx-preview-") as temp:
        scratch = Path(temp)
        metadata = {"source_commit": revision, "channel": "development", "version": version, "binary_sha256": digest}
        (scratch / METADATA).write_text(json.dumps(metadata, sort_keys=True, indent=2) + "\n", encoding="utf-8")
        archive = scratch / "rdx-preview.zip"
        inputs = (binary, *map(Path, NOTICES), scratch / METADATA)
        write_zip(archive, dict(zip(ARCHIVE_FILES, inputs, strict=True)))
        safe_archive_members(archive)
        with ZipFile(archive) as bundle:
            payload = bundle.read(ARCHIVE_FILES[0])
        if hashlib.sha256(payload).hexdigest() != digest:
            raise PreviewError("archive does not match the built executable")
        candidate = scratch / CLI
        candidate.write_bytes(payload)
        candidate.chmod(0o755)
        actual = run(candidate, "--version", cwd=scratch, env=env)
        if actual != f"rdx {version} (development {revision[:12]})":
            raise PreviewError("CLI version or source revision mismatch")
        if "Usage: rdx " not in run(candidate, "--help", cwd=scratch, env=env):
            raise PreviewError("CLI help check failed")
        output.mkdir(parents=True)
        data = archive.read_bytes()
        (output / archive.name).write_bytes(data)
        (output / "SHA256SUMS").write_bytes(f"{hashlib.sha256(data).hexdigest()}  {archive.name}\n".encode())


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    try:
        package(parser.parse_args().output)
    except (OSError, PreviewError, subprocess.CalledProcessError) as exc:
        print(f"Preview failed: {exc}", file=sys.stderr)
        sys.exit(1)
