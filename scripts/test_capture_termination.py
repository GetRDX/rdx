#!/usr/bin/env python3
"""Opt-in AppKit termination regression. Run from .codex with --run."""

import argparse
from pathlib import Path
import subprocess
import sys
import tempfile


def build_command(source: Path, binary: Path) -> list[str]:
    command = ["xcrun", "clang", "-fobjc-arc", "-Wall", "-Wextra", "-Werror"]
    for framework in ["AppKit", "ScreenCaptureKit", "CoreGraphics", "CoreMedia", "CoreVideo"]:
        command.extend(["-framework", framework])
    command.extend([str(source), "-o", str(binary)])
    return command


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--compile-only", action="store_true", help="compile the AppKit probe without running it")
    parser.add_argument("--run", action="store_true", help="run the windowless AppKit lifecycle test")
    args = parser.parse_args()
    if args.compile_only and args.run:
        parser.error("choose one of --compile-only or --run")
    if not (args.compile_only or args.run):
        print("Skipped. Pass --compile-only for a non-GUI build or --run from a macOS graphical login session.")
        return 0
    if sys.platform != "darwin":
        print("Skipped. This test requires macOS AppKit.")
        return 0
    root = Path(__file__).resolve().parents[1]
    source = root / "scripts/native/capture_termination_probe.m"
    try:
        with tempfile.TemporaryDirectory(prefix="rdx-capture-termination-") as scratch:
            binary = Path(scratch) / "probe"
            subprocess.run(build_command(source, binary), check=True, timeout=30)
            if args.compile_only:
                print("PASS: Capture termination AppKit probe compiled without running AppKit.")
                return 0
            result = subprocess.run([str(binary)], capture_output=True, text=True, timeout=8)
            print(result.stdout, end="")
            expected = ["should_terminate_later", "deferred_cancel", "cleanup_completion cleanup_confirmed=0", "will_terminate"]
            if result.returncode != 0 or result.stdout.splitlines() != expected:
                print(result.stderr, file=sys.stderr, end="")
                print("FAIL: AppKit termination sequence did not complete.", file=sys.stderr)
                return 1
    except (OSError, subprocess.SubprocessError) as error:
        print(f"FAIL: {error}", file=sys.stderr)
        return 1
    print("PASS: Starting cancellation deadline completed through NSTerminateLater. No stream was started.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
