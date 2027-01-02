import argparse
import json
import os
from pathlib import Path
import shutil
import sys
import tempfile

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from common import (
    DEFAULT_RELEASE_BASE_URL,
    ROOT,
    ReleaseError,
    assert_no_test_marker,
    build_remap_env,
    component_archive_url,
    default_release_base_url,
    normalize_base_url,
    require_team_id,
    run_checked,
    verify_tag_matches_version,
    workspace_version,
    write_dir_zip,
    write_single_binary_zip,
    write_target_manifest,
)

TARGET_TRIPLE = "x86_64-pc-windows-msvc"
STUB_DLL_C = (
    "#include <windows.h>\n"
    "BOOL WINAPI DllMain(HINSTANCE h, DWORD reason, LPVOID reserved) {\n"
    "    (void)h;\n"
    "    (void)reason;\n"
    "    (void)reserved;\n"
    "    return TRUE;\n"
    "}\n"
)


def build_windows_host_catalog(report, base_url):
    archive_sha = report["hashes"]["archive"].lower()
    pkg = report["package"]
    comp = report["component"]
    return {
        "schema_version": 2,
        "channel": "release",
        "version": report["version"],
        "control_protocol": comp["control_protocol"],
        "session_protocol": comp["session_protocol"],
        "media_abi": comp["media_abi"],
        "url": component_archive_url(base_url, report["version"], archive_sha),
        "compressed_bytes": pkg["compressed_bytes"],
        "archive_sha256": archive_sha,
        "tree_sha256": pkg["tree_sha256"],
        "manifest_sha256": pkg["manifest_sha256"],
        "host_sha256": pkg["host_sha256"],
        "media_sha256": pkg["media_sha256"],
        "startup_sha256": pkg["startup_sha256"],
    }


def compile_stub_media_dll(scratch, env):
    src = scratch / "rdx_media.c"
    dll = scratch / "rdx_media.dll"
    src.write_text(STUB_DLL_C, encoding="utf-8")
    cl = shutil.which("cl.exe")
    if cl:
        run_checked([cl, "/nologo", "/LD", "/O2", "/MT", src, f"/Fe:{dll}"], cwd=scratch, env=env)
        return dll
    vswhere = Path(os.environ.get("ProgramFiles(x86)", r"C:\Program Files (x86)")) / (
        "Microsoft Visual Studio/Installer/vswhere.exe"
    )
    if not vswhere.is_file():
        raise ReleaseError("MSVC cl.exe not found on PATH and vswhere.exe is unavailable")
    install_dir = run_checked(
        [
            vswhere,
            "-latest",
            "-products",
            "*",
            "-requires",
            "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
            "-property",
            "installationPath",
        ],
        capture=True,
    )
    vcvars = Path(install_dir) / "VC" / "Auxiliary" / "Build" / "vcvars64.bat"
    if not vcvars.is_file():
        raise ReleaseError("vcvars64.bat not found")
    bat_path = scratch / "build_stub.bat"
    bat_path.write_text(
        "@echo off\r\n"
        f'call "{vcvars}" >nul || exit /b %errorlevel%\r\n'
        f'cl.exe /nologo /LD /O2 /MT "{src}" "/Fe:{dll}"\r\n',
        encoding="utf-8",
    )
    run_checked(["cmd.exe", "/c", str(bat_path)], cwd=scratch, env=env)
    return dll


def build_variant_envs(base_env, root=ROOT):
    target_dir = Path(base_env.get("CARGO_TARGET_DIR", root / "target")).resolve()
    dynamic_env = dict(base_env)
    dynamic_env["CARGO_TARGET_DIR"] = str(target_dir)

    crt_static_target_dir = target_dir / "crt-static"
    crt_static_env = build_remap_env(
        root,
        base_env=dynamic_env,
        extra_rustflags=("-C", "target-feature=+crt-static"),
        msvc_trim=True,
    )
    crt_static_env["CARGO_TARGET_DIR"] = str(crt_static_target_dir)

    interface_target_dir = target_dir / "interface-release"
    interface_env = dict(crt_static_env)
    interface_env["CARGO_TARGET_DIR"] = str(interface_target_dir)

    return {
        "dynamic": (dynamic_env, target_dir),
        "crt_static": (crt_static_env, crt_static_target_dir),
        "interface": (interface_env, interface_target_dir),
    }


def build_windows(*, out_dir, base_url):
    if sys.platform != "win32":
        raise ReleaseError("Windows release build requires Windows")
    out_dir = Path(out_dir).resolve()
    if out_dir.exists():
        raise ReleaseError(f"output directory already exists: {out_dir}")
    version = workspace_version(ROOT)
    verify_tag_matches_version(version)
    require_team_id()
    base = normalize_base_url(base_url or default_release_base_url())

    base_env = build_remap_env(ROOT, msvc_trim=True)
    base_env["RDX_BUILD_CHANNEL"] = "release"
    base_env["RDX_AUTO_UPDATE"] = "1"
    if base_url or base != DEFAULT_RELEASE_BASE_URL:
        base_env["RDX_UPDATE_BASE_URL"] = base

    variants = build_variant_envs(base_env, ROOT)
    env, target_dir = variants["dynamic"]
    crt_static_env, crt_static_target_dir = variants["crt_static"]
    interface_base_env, interface_target_dir = variants["interface"]

    with tempfile.TemporaryDirectory(prefix="rdx-release-windows-") as scratch_name:
        scratch = Path(scratch_name)

        run_checked(
            [
                "cargo",
                "build",
                "--release",
                "--locked",
                "-p",
                "rdx-host",
                "--no-default-features",
                "--features",
                "windows-owned-session,windows-direct-session,direct-audio,guest-links",
                "--target",
                TARGET_TRIPLE,
            ],
            cwd=ROOT,
            env=env,
        )
        run_checked(
            [
                "cargo",
                "build",
                "--release",
                "--locked",
                "-p",
                "rdx-host",
                "--no-default-features",
                "--features",
                "windows-startup-owner",
                "--bin",
                "rdx-startup",
                "--target",
                TARGET_TRIPLE,
            ],
            cwd=ROOT,
            env=env,
        )

        host_exe = target_dir / TARGET_TRIPLE / "release" / "rdx-host.exe"
        startup_exe = target_dir / TARGET_TRIPLE / "release" / "rdx-startup.exe"
        media_dll = compile_stub_media_dll(scratch, env)

        host_stages_root = ROOT / "target" / "windows" / "host" / "release"
        before_stages = set(host_stages_root.glob("stage-*")) if host_stages_root.is_dir() else set()
        codex_dir = ROOT / ".codex"
        created_codex = not codex_dir.exists()
        if created_codex:
            codex_dir.mkdir()
        try:
            run_checked(
                [
                    "node",
                    ROOT / "scripts" / "package_windows_host.mjs",
                    "--channel",
                    "release",
                    "--host",
                    host_exe,
                    "--media",
                    media_dll,
                    "--startup",
                    startup_exe,
                ],
                cwd=codex_dir,
                env=env,
            )
        finally:
            if created_codex:
                shutil.rmtree(codex_dir, ignore_errors=True)

        after_stages = set(host_stages_root.glob("stage-*")) if host_stages_root.is_dir() else set()
        new_stages = sorted(after_stages - before_stages, key=lambda p: p.stat().st_mtime, reverse=True)
        if not new_stages:
            raise ReleaseError("package_windows_host.mjs did not produce a host stage directory")
        host_stage = new_stages[0]
        host_report = json.loads((host_stage / "report.json").read_text(encoding="utf-8"))
        if host_report.get("outcome") != "staged_unauthenticated":
            raise ReleaseError(f"host staging failed: {host_report.get('outcome')}")

        host_catalog_obj = build_windows_host_catalog(host_report, base)
        host_catalog = scratch / "host-catalog.json"
        host_catalog.write_text(json.dumps(host_catalog_obj, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        host_sha = host_catalog_obj["archive_sha256"]
        host_archive_rel = f"components/archive-{host_sha}.tar.gz"

        run_checked(
            [
                "cargo",
                "build",
                "--release",
                "--locked",
                "-p",
                "rdx-app-windows",
                "--target",
                TARGET_TRIPLE,
            ],
            cwd=ROOT,
            env=crt_static_env,
        )
        app_exe = crt_static_target_dir / TARGET_TRIPLE / "release" / "rdx-app-windows.exe"

        interface_env = dict(interface_base_env)
        interface_env["RDX_WINDOWS_HOST_CATALOG"] = str(host_catalog)
        run_checked(
            [
                "cargo",
                "build",
                "--release",
                "--locked",
                "--manifest-path",
                ROOT / "apps" / "interface" / "Cargo.toml",
                "-p",
                "rdx-interface",
                "--features",
                "windows-host-catalog",
                "--target",
                TARGET_TRIPLE,
            ],
            cwd=ROOT,
            env=interface_env,
        )
        interface_exe = interface_target_dir / TARGET_TRIPLE / "release" / "rdx-interface.exe"

        app_stage = scratch / "app-stage"
        run_checked(
            [
                "node",
                ROOT / "scripts" / "package_windows_app.mjs",
                "--channel",
                "release",
                "--app",
                app_exe,
                "--with-interface",
                interface_exe,
                "--out",
                app_stage,
                "--base-url",
                base,
            ],
            cwd=ROOT,
            env=env,
        )
        app_catalog = app_stage / "app-catalog.json"
        app_pin = json.loads(app_catalog.read_text(encoding="utf-8"))["artifacts"][0]
        app_sha = app_pin["archive_sha256"]
        app_archive_rel = f"components/archive-{app_sha}.tar.gz"

        cli_env = dict(env)
        cli_env["RDX_WINDOWS_HOST_CATALOG"] = str(host_catalog)
        cli_env["RDX_WINDOWS_APP_CATALOG"] = str(app_catalog)
        run_checked(
            [
                "cargo",
                "build",
                "--release",
                "--locked",
                "-p",
                "rdx",
                "--bin",
                "rdx",
                "--features",
                "windows-host-catalog,windows-app-catalog",
                "--target",
                TARGET_TRIPLE,
            ],
            cwd=ROOT,
            env=cli_env,
        )
        cli_exe = target_dir / TARGET_TRIPLE / "release" / "rdx.exe"
        assert_no_test_marker(cli_exe)
        assert_no_test_marker(interface_exe)

        run_checked(
            [
                "node",
                ROOT / "scripts" / "package_windows_app.mjs",
                "--verify-cli",
                cli_exe,
                "--catalog",
                app_catalog,
            ],
            cwd=ROOT,
            env=env,
        )

        version_out = run_checked([cli_exe, "--version"], cwd=scratch, env=env, capture=True)
        if version_out != f"rdx {version}":
            raise ReleaseError(f"unexpected CLI --version output: {version_out!r}")

        out_dir.mkdir(parents=True)
        (out_dir / "components").mkdir()
        shutil.copy2(host_stage / "host.app.tar.gz", out_dir / host_archive_rel)
        shutil.copy2(app_stage / "app.app.tar.gz", out_dir / app_archive_rel)

        whole_app_dir = scratch / "whole-app"
        whole_app_dir.mkdir()
        for name in ("rdx-app-windows.exe", "rdx-interface.exe", "rdx-component.json"):
            shutil.copy2(app_stage / "bundle" / name, whole_app_dir / name)
        (whole_app_dir / "Components").mkdir()
        shutil.copy2(out_dir / host_archive_rel, whole_app_dir / "Components" / f"archive-{host_sha}.tar.gz")

        app_zip_name = "RDX-App-windows-x64.zip"
        cli_zip_name = "rdx-windows-x64.zip"
        write_dir_zip(whole_app_dir, out_dir / app_zip_name)
        write_single_binary_zip(cli_exe, "rdx.exe", out_dir / cli_zip_name)

        write_target_manifest(
            out_dir,
            target="windows-x64",
            version=version,
            artifact_file=cli_zip_name,
            app_file=app_zip_name,
            component_files=[host_archive_rel, app_archive_rel],
        )


def main(argv=None):
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--base-url", default=os.environ.get("RDX_UPDATE_BASE_URL", ""))
    args = parser.parse_args(argv)
    build_windows(out_dir=args.out, base_url=args.base_url or None)
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, ReleaseError, ValueError, KeyError) as exc:
        print(f"build_windows failed: {exc}", file=sys.stderr)
        raise SystemExit(1)
