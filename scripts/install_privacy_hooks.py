#!/usr/bin/env python3
"""Install a reviewed privacy scanner snapshot outside the worktree."""

import argparse
import hashlib
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys


SHA = re.compile(r"[0-9a-f]{40}")
HOOKS = {"pre-commit": "--staged", "commit-msg": '--message "$1"', "pre-push": '--outgoing --remote "$2"'}
RUN_SCANNER = """import hashlib, pathlib, sys
sys.argv.pop(0)
__file__ = sys.argv[0]
data = pathlib.Path(__file__).read_bytes()
if hashlib.sha256(data).hexdigest() != sys.argv.pop(1):
    raise SystemExit("Reviewed privacy scanner changed. Check the installed hooks.")
exec(compile(data, __file__, "exec"))
"""


def git(*args, optional=False):
    result = subprocess.run(("git", "--no-replace-objects", *args), capture_output=True)
    if optional and result.returncode == 1:
        return None
    if result.returncode:
        raise RuntimeError("git inspection failed")
    return result.stdout


def install_file(path, content, mode):
    if path.is_symlink():
        raise RuntimeError("refusing a symlink in the hook bundle")
    if path.exists():
        if (not path.is_file() or path.read_bytes() != content
                or (mode == 0o700 and not os.access(path, os.X_OK))):
            raise RuntimeError(f"refusing a modified {path.name}")
        return
    with path.open("xb") as stream:
        stream.write(content)
    path.chmod(mode)


def install(reviewed):
    if not SHA.fullmatch(reviewed) or git("rev-parse", "HEAD").strip().decode() != reviewed:
        raise RuntimeError("--reviewed must match the full commit SHA at HEAD")
    common = Path(os.fsdecode(git("rev-parse", "--path-format=absolute", "--git-common-dir").rstrip(b"\n")))
    root = common / "rdx-privacy-hooks"
    bundle = root / reviewed
    if common.is_symlink() or not common.is_dir() or root.is_symlink() or bundle.is_symlink():
        raise RuntimeError("unsafe hook directory")
    configured = git("config", "--get", "core.hooksPath", optional=True)
    if configured is not None:
        current = Path(os.fsdecode(configured.rstrip(b"\n")))
        if (current.parent != root or not SHA.fullmatch(current.name) or current.is_symlink()
                or configured != git("config", "--local", "--get", "core.hooksPath", optional=True)):
            raise RuntimeError("core.hooksPath already configured outside this installer")
    else:
        hooks = common / "hooks"
        if hooks.is_symlink() or (hooks.exists() and any(
                not item.name.endswith(".sample") and os.access(item, os.X_OK) for item in hooks.iterdir())):
            raise RuntimeError("refusing to shadow existing Git hooks")

    snapshot = git("cat-file", "blob", f"{reviewed}:scripts/privacy_check.py")
    compile(snapshot, "privacy_check.py", "exec")
    digest = hashlib.sha256(snapshot).hexdigest()
    root.mkdir(mode=0o700, exist_ok=True)
    bundle.mkdir(mode=0o700, exist_ok=True)
    if any(entry.name not in {"privacy_check.py", *HOOKS} for entry in bundle.iterdir()):
        raise RuntimeError("reviewed privacy hook bundle contains unrelated files")
    install_file(bundle / "privacy_check.py", snapshot, 0o600)
    prefix = '#!/bin/sh\nset -eu\ncd "$(git rev-parse --show-toplevel)"\n'
    command = f'exec python3 -I -c {shlex.quote(RUN_SCANNER)} "$(dirname "$0")/privacy_check.py" {digest}'
    for hook, args in HOOKS.items():
        install_file(bundle / hook, f"{prefix}{command} {args}\n".encode(), 0o700)
    git("config", "--local", "core.hooksPath", str(bundle))
    return digest


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reviewed", required=True)
    args = parser.parse_args()
    try:
        digest = install(args.reviewed)
    except (RuntimeError, OSError, SyntaxError) as exc:
        print(f"Privacy hook installation stopped: {exc}", file=sys.stderr)
        return 2
    print(f"Privacy hooks installed for reviewed commit {args.reviewed[:12]} (SHA-256 {digest})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
