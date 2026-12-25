#!/usr/bin/env python3
"""Build and optionally run the native permission-guide controller fixture."""

import argparse
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import uuid


REQUIRED_CASES = {
    "existing_grants", "capture_missing", "input_missing", "both_missing",
    "unknown", "click_scoped_dedup", "refresh", "grant_recovery",
    "automatic_quiet", "menu_presentation", "defer", "nested_stop",
    "cleanup_uncertain", "settings", "restart_guidance", "local_network",
}
FINAL_RECORD = {
    "kind": "final",
    "passed": True,
    "scope": "native_permission_guide_controller",
}
OUTPUT_LIMIT = 64 * 1024


def parse_records(stdout: str) -> list[dict]:
    return [json.loads(line) for line in stdout.splitlines()]


def build_command(root: Path, output: Path) -> list[str]:
    return [
        "xcrun", "clang", "-fobjc-arc", "-fblocks", "-Wall", "-Wextra", "-Werror",
        "-mmacosx-version-min=13.0",
        str(root / "scripts/native/permission_guide_fixture.m"),
        str(root / "crates/rdx-host/native/permission_guide.m"),
        str(root / "crates/rdx-host/native/permission_drag_panel.m"),
        "-framework", "AppKit", "-framework", "Foundation", "-framework", "ApplicationServices",
        "-framework", "CoreGraphics", "-o", str(output),
    ]


def drag_panel_build_command(root: Path, output: Path) -> list[str]:
    return [
        "xcrun", "clang", "-fobjc-arc", "-fblocks", "-Wall", "-Wextra", "-Werror",
        "-mmacosx-version-min=13.0",
        str(root / "scripts/native/permission_drag_panel_fixture.m"),
        str(root / "crates/rdx-host/native/permission_drag_panel.m"),
        "-framework", "AppKit", "-framework", "ApplicationServices", "-framework", "CoreGraphics",
        "-o", str(output),
    ]


DRAG_PANEL_INFO = """<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>permission-drag-panel-fixture</string>
<key>CFBundleIconFile</key><string>rdx</string>
<key>CFBundleIdentifier</key><string>dev.panicisreal.rdx.drag-panel-fixture</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>
"""


def drag_panel_layout(root: Path, out_dir: Path) -> int:
    """Checks the drag panel's layout offscreen and writes it in light and dark appearance. The fixture runs from
    an app bundle so the panel's icon is an app's icon, as the host's is."""
    out_dir.mkdir(parents=True, exist_ok=True)
    light, dark = out_dir / "panel.png", out_dir / "panel-dark.png"
    try:
        with tempfile.TemporaryDirectory(prefix="rdx-drag-panel-") as scratch:
            contents = Path(scratch) / "DragPanelFixture.app" / "Contents"
            (contents / "MacOS").mkdir(parents=True)
            (contents / "Resources").mkdir()
            shutil.copyfile(root / "assets/icon/rdx.icns", contents / "Resources" / "rdx.icns")
            (contents / "Info.plist").write_text(DRAG_PANEL_INFO)
            binary = contents / "MacOS" / "permission-drag-panel-fixture"
            subprocess.run(drag_panel_build_command(root, binary), check=True, timeout=30)
            result = subprocess.run([str(binary), str(light), str(dark)], capture_output=True, text=True,
                                    timeout=12)
    except (OSError, subprocess.SubprocessError) as error:
        print(f"FAIL: {error}", file=sys.stderr)
        return 1
    print(result.stdout, end="")
    try:
        records = parse_records(result.stdout)
    except json.JSONDecodeError as error:
        print(result.stderr, file=sys.stderr, end="")
        print(f"FAIL: drag panel layout output is not valid JSON: {error}", file=sys.stderr)
        return 1
    if result.returncode or not records or records[-1].get("passed") is not True:
        print(result.stderr, file=sys.stderr, end="")
        print("FAIL: drag panel layout", file=sys.stderr)
        return 1
    print(f"PASS: Drag panel layout. Wrote {light} and {dark}; no window was shown.")
    return 0


def bounded(value) -> tuple[str, bool]:
    encoded = value if isinstance(value, bytes) else value.encode(errors="replace")
    return encoded[:OUTPUT_LIMIT].decode(errors="replace"), len(encoded) > OUTPUT_LIMIT


def execute(command: list[str], timeout: int, report: dict, name: str) -> subprocess.CompletedProcess:
    started = time.monotonic()
    record = {"name": name, "argv": command, "timeout_seconds": timeout}
    report["commands"].append(record)
    try:
        result = subprocess.run(command, capture_output=True, text=True, timeout=timeout)
    except subprocess.TimeoutExpired as error:
        stdout, stdout_truncated = bounded(error.stdout or "")
        stderr, stderr_truncated = bounded(error.stderr or "")
        record.update(returncode=None, timed_out=True, stdout=stdout, stderr=stderr,
                      stdout_truncated=stdout_truncated, stderr_truncated=stderr_truncated,
                      elapsed_seconds=time.monotonic() - started)
        raise ValueError(f"{name}_timeout") from None
    stdout, stdout_truncated = bounded(result.stdout)
    stderr, stderr_truncated = bounded(result.stderr)
    record.update(returncode=result.returncode, timed_out=False, stdout=stdout, stderr=stderr,
                  stdout_truncated=stdout_truncated, stderr_truncated=stderr_truncated,
                  elapsed_seconds=time.monotonic() - started)
    return result


def source_hashes(paths: list[Path]) -> dict[str, str]:
    return {str(path): hashlib.sha256(path.read_bytes()).hexdigest() for path in paths}


def validate(stdout: str) -> None:
    records = parse_records(stdout)
    observed = {record.get("case") for record in records if record.get("kind") == "case"}
    final = records[-1] if records else {}
    if observed != REQUIRED_CASES or any(not record.get("passed") for record in records):
        raise ValueError("fixture_case_failed")
    if final != FINAL_RECORD:
        raise ValueError("fixture_final_invalid")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--compile-only", action="store_true")
    parser.add_argument("--run", action="store_true")
    parser.add_argument("--drag-panel-layout", type=Path, metavar="OUT_DIR",
                        help="check the drag panel's layout offscreen and write panel.png and panel-dark.png")
    args = parser.parse_args()
    if sum(map(bool, (args.compile_only, args.run, args.drag_panel_layout))) > 1:
        parser.error("choose one of --compile-only, --run or --drag-panel-layout")
    if not (args.compile_only or args.run or args.drag_panel_layout):
        print("Skipped. Pass --compile-only for a non-GUI build or --run from a serialized macOS graphical session.")
        return 0
    if sys.platform != "darwin":
        print("Skipped. This fixture requires macOS AppKit.")
        return 0
    root = Path(__file__).resolve().parents[1]
    if args.drag_panel_layout:
        return drag_panel_layout(root, args.drag_panel_layout.resolve())
    if args.compile_only:
        try:
            with tempfile.TemporaryDirectory(prefix="rdx-permission-guide-") as scratch:
                subprocess.run(build_command(root, Path(scratch) / "permission-guide-fixture"),
                               check=True, timeout=30)
                subprocess.run(drag_panel_build_command(root, Path(scratch) / "permission-drag-panel-fixture"),
                               check=True, timeout=30)
        except (OSError, subprocess.SubprocessError) as error:
            print(f"FAIL: {error}", file=sys.stderr)
            return 1
        print("PASS: Native permission-guide and drag panel fixtures compiled without running AppKit.")
        return 0

    evidence = root / ".codex" / "evidence" / f"permission-guide-{int(time.time())}-{uuid.uuid4().hex[:8]}"
    evidence.mkdir(parents=True, exist_ok=False)
    run_started = time.monotonic()
    report_path = evidence / "report.json"
    png = evidence / "permission-guide.png"
    sources = [Path(__file__).resolve(), root / "scripts/native/permission_guide_fixture.m",
               root / "crates/rdx-host/native/permission_guide.h",
               root / "crates/rdx-host/native/permission_guide.m",
               root / "crates/rdx-host/native/permission_drag_panel.h",
               root / "crates/rdx-host/native/permission_drag_panel.m",
               root / "crates/rdx-host/native/permission_drag_rules.h"]
    report = {
        "schema_version": 1,
        "scope": "native_permission_guide_controller",
        "passed": False,
        "state": "evidence_created",
        "evidence": str(evidence),
        "png": str(png),
        "commands": [],
        "source_hashes_before": source_hashes(sources),
        "source_hashes_after": None,
        "revision": None,
        "resulting_cases": [],
        "scratch": None,
        "scratch_executable": None,
        "scratch_cleanup": "not_attempted",
        "scratch_executable_cleanup": "not_attempted",
        "evidence_retained": False,
        "limits": [
            "no_tcc_request", "no_settings_launch", "no_display_capture",
            "no_installation", "no_signing", "no_listener", "no_protected_operation",
            "no_rust_or_app_lifecycle_proof",
        ],
    }
    report_path.write_text(json.dumps(report, indent=2) + "\n")
    scratch_path = None
    failure = None
    try:
        revision = execute(["/usr/bin/git", "-C", str(root), "rev-parse", "HEAD"], 5, report, "revision")
        if revision.returncode:
            raise ValueError("revision_failed")
        report["revision"] = revision.stdout.strip()
        with tempfile.TemporaryDirectory(prefix="rdx-permission-guide-") as scratch:
            scratch_path = Path(scratch)
            report["scratch"] = str(scratch_path)
            binary = scratch_path / "permission-guide-fixture"
            report["scratch_executable"] = str(binary)
            compiled = execute(build_command(root, binary), 30, report, "build")
            if compiled.returncode:
                raise ValueError("build_failed")
            report["state"] = "built"
            result = execute([str(binary), str(png)], 12, report, "fixture")
            if result.returncode:
                print(result.stdout, end="")
                print(result.stderr, file=sys.stderr, end="")
                raise ValueError("fixture_process_failed")
            records = parse_records(result.stdout)
            report["resulting_cases"] = [record for record in records if record.get("kind") == "case"]
            validate(result.stdout)
            if not png.is_file() or png.stat().st_size == 0:
                raise ValueError("fixture_png_missing")
            report["state"] = "fixture_passed"
            report["passed"] = True
            print(result.stdout, end="")
    except (OSError, subprocess.SubprocessError, ValueError, json.JSONDecodeError) as error:
        failure = str(error)
        report["error"] = failure
        print(f"FAIL: {error}", file=sys.stderr)
    finally:
        report["source_hashes_after"] = source_hashes(sources)
        report["sources_unchanged"] = report["source_hashes_before"] == report["source_hashes_after"]
        if scratch_path is not None:
            report["scratch_cleanup"] = "verified_absent" if not scratch_path.exists() else "uncertain_still_present"
            report["scratch_executable_cleanup"] = "verified_absent" if not binary.exists() else "uncertain_still_present"
        report["elapsed_seconds"] = time.monotonic() - run_started
        if (report["scratch_cleanup"] != "verified_absent"
                or report["scratch_executable_cleanup"] != "verified_absent"
                or not report["sources_unchanged"]):
            report["passed"] = False
        report_path.write_text(json.dumps(report, indent=2) + "\n")
        report["evidence_retained"] = evidence.is_dir() and report_path.is_file()
        if not report["evidence_retained"]:
            report["passed"] = False
        report_path.write_text(json.dumps(report, indent=2) + "\n")
    print(f"Evidence report: {report_path}")
    if failure is not None or not report["passed"]:
        return 1
    print(f"Evidence PNG: {evidence / 'permission-guide.png'}")
    print("PASS: Native permission-guide controller fixture. No TCC request, Settings launch, display capture, installation, signing, listener, or protected operation ran.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
