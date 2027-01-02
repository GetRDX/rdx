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
    default_release_base_url,
    normalize_base_url,
    require_team_id,
    run_checked,
    verify_tag_matches_version,
    workspace_version,
    write_dir_targz,
    write_single_binary_targz,
    write_target_manifest,
)

ARCHES = ("x64", "arm64")


def build_linux(*, arch, out_dir, base_url):
    if arch not in ARCHES:
        raise ReleaseError(f"unsupported Linux arch: {arch}")
    if sys.platform != "linux":
        raise ReleaseError("Linux release build requires Linux")
    out_dir = Path(out_dir).resolve()
    if out_dir.exists():
        raise ReleaseError(f"output directory already exists: {out_dir}")
    version = workspace_version(ROOT)
    verify_tag_matches_version(version)
    require_team_id()
    base = normalize_base_url(base_url or default_release_base_url())

    env = build_remap_env(ROOT)
    env["RDX_BUILD_CHANNEL"] = "release"
    env["RDX_AUTO_UPDATE"] = "1"
    if base_url or base != DEFAULT_RELEASE_BASE_URL:
        env["RDX_UPDATE_BASE_URL"] = base

    target_dir = Path(env.get("CARGO_TARGET_DIR", ROOT / "target")).resolve()
    env["CARGO_TARGET_DIR"] = str(target_dir)

    with tempfile.TemporaryDirectory(prefix=f"rdx-release-linux-{arch}-") as scratch_name:
        scratch = Path(scratch_name)

        run_checked(
            ["cargo", "build", "--release", "--locked", "-p", "rdx-host", "--features", "linux-direct-session,direct-audio"],
            cwd=ROOT,
            env=env,
        )
        host_bin = target_dir / "release" / "rdx-host"
        host_stage = scratch / "host-stage"
        run_checked(
            [
                sys.executable,
                ROOT / "scripts" / "package_linux_app.py",
                "--component",
                "host",
                "--channel",
                "release",
                "--arch",
                arch,
                "--app",
                host_bin,
                "--out",
                host_stage,
                "--base-url",
                base,
            ],
            cwd=ROOT,
            env=env,
        )
        host_catalog = host_stage / "host-catalog.json"
        host_pin = json.loads(host_catalog.read_text(encoding="utf-8"))["artifacts"][0]
        host_sha = host_pin["archive_sha256"]
        host_archive_rel = f"components/archive-{host_sha}.tar.gz"

        run_checked(["cargo", "build", "--release", "--locked", "-p", "rdx-app-linux"], cwd=ROOT, env=env)
        app_bin = target_dir / "release" / "rdx-app-linux"

        interface_env = dict(env)
        interface_env["RDX_LINUX_HOST_CATALOG"] = str(host_catalog)
        interface_target = target_dir / "interface-release"
        interface_env["CARGO_TARGET_DIR"] = str(interface_target)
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
                "linux-host-catalog",
            ],
            cwd=ROOT,
            env=interface_env,
        )
        interface_bin = interface_target / "release" / "rdx-interface"

        app_stage = scratch / "app-stage"
        run_checked(
            [
                sys.executable,
                ROOT / "scripts" / "package_linux_app.py",
                "--channel",
                "release",
                "--arch",
                arch,
                "--app",
                app_bin,
                "--interface",
                interface_bin,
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
        cli_env["RDX_LINUX_HOST_CATALOG"] = str(host_catalog)
        cli_env["RDX_LINUX_APP_CATALOG"] = str(app_catalog)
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
                "linux-host-catalog,linux-app-catalog",
            ],
            cwd=ROOT,
            env=cli_env,
        )
        cli_bin = target_dir / "release" / "rdx"
        assert_no_test_marker(cli_bin)
        assert_no_test_marker(interface_bin)

        for catalog in (host_catalog, app_catalog):
            run_checked(
                [sys.executable, ROOT / "scripts" / "package_linux_app.py", "--verify-cli", cli_bin, "--catalog", catalog],
                cwd=ROOT,
                env=env,
            )

        version_out = run_checked([cli_bin, "--version"], cwd=scratch, env=env, capture=True)
        if version_out != f"rdx {version}":
            raise ReleaseError(f"unexpected CLI --version output: {version_out!r}")

        out_dir.mkdir(parents=True)
        (out_dir / "components").mkdir()
        shutil.copy2(host_stage / "host.app.tar.gz", out_dir / host_archive_rel)
        shutil.copy2(app_stage / "app.app.tar.gz", out_dir / app_archive_rel)

        whole_app_dir = scratch / "whole-app"
        whole_app_dir.mkdir()
        staged_app_tree = app_stage / "bundle" / f"rdx-app-linux-{arch}"
        for name in ("rdx-app-linux", "rdx-interface", "rdx-component.json"):
            shutil.copy2(staged_app_tree / name, whole_app_dir / name)
        (whole_app_dir / "Components").mkdir()
        shutil.copy2(out_dir / host_archive_rel, whole_app_dir / "Components" / f"archive-{host_sha}.tar.gz")

        app_tarball = f"RDX-App-linux-{arch}.tar.gz"
        cli_tarball = f"rdx-linux-{arch}.tar.gz"
        write_dir_targz(whole_app_dir, "RDX", out_dir / app_tarball)
        write_single_binary_targz(cli_bin, "rdx", out_dir / cli_tarball)

        write_target_manifest(
            out_dir,
            target=f"linux-{arch}",
            version=version,
            artifact_file=cli_tarball,
            app_file=app_tarball,
            component_files=[host_archive_rel, app_archive_rel],
        )


def main(argv=None):
    parser = argparse.ArgumentParser()
    parser.add_argument("--arch", required=True, choices=ARCHES)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--base-url", default=os.environ.get("RDX_UPDATE_BASE_URL", ""))
    args = parser.parse_args(argv)
    build_linux(arch=args.arch, out_dir=args.out, base_url=args.base_url or None)
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, ReleaseError, ValueError, KeyError) as exc:
        print(f"build_linux failed: {exc}", file=sys.stderr)
        raise SystemExit(1)
