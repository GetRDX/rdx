import argparse
import base64
from contextlib import contextmanager
import gzip
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import subprocess
import sys
import tempfile

SCRIPT_DIR = Path(__file__).resolve().parent
SCRIPTS_DIR = SCRIPT_DIR.parent
for extra in (SCRIPT_DIR, SCRIPTS_DIR):
    if str(extra) not in sys.path:
        sys.path.insert(0, str(extra))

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
    sha256_file,
    verify_tag_matches_version,
    workspace_version,
    write_single_binary_targz,
    write_target_manifest,
)

SHA1_RE = re.compile(r"^[0-9A-Fa-f]{40}\Z")
RELEASE_CLI_ID = "dev.panicisreal.rdx.cli.release"
HOST_BUNDLE_ID = "dev.panicisreal.rdx.host.release"
APP_BUNDLE_ID = "dev.panicisreal.rdx.app.release"


def developer_id_requirement(identifier, team_id):
    return (
        f'=identifier "{identifier}" and anchor apple generic '
        f"and certificate 1[field.1.2.840.113635.100.6.2.6] "
        f"and certificate leaf[field.1.2.840.113635.100.6.1.13] "
        f'and certificate leaf[subject.OU] = "{team_id}"'
    )


def build_macos_pin(bundle, archive, *, component, bundle_id, team_id, base_url):
    from stage_component_fixture import entries, tree_hash

    comp_manifest = json.loads((bundle / "Contents" / "Resources" / "rdx-component.json").read_text(encoding="utf-8"))
    archive_sha = sha256_file(archive)
    archive_bytes = archive.read_bytes()
    listed = entries(bundle)
    pin = {
        "app_name": bundle.name,
        "archive_sha256": archive_sha,
        "codesign_requirement": developer_id_requirement(bundle_id, team_id),
        "component": component,
        "component_architecture": comp_manifest["architecture"],
        "compressed_bytes": len(archive_bytes),
        "control_protocol": comp_manifest["control_protocol"],
        "max_depth": 64,
        "max_entries": max(len(listed), 8),
        "max_expanded_bytes": len(gzip.decompress(archive_bytes)),
        "max_file_bytes": 1073741824,
        "max_path_bytes": 1024,
        "rust_target": "aarch64-apple-darwin",
        "session_protocol": comp_manifest["session_protocol"],
        "team_identifier": team_id,
        "tree_sha256": tree_hash(bundle, bundle.name),
        "url": component_archive_url(base_url, comp_manifest["version"], archive_sha),
        "version": comp_manifest["version"],
    }
    if component == "host":
        pin["media_abi"] = comp_manifest["media_abi"]
    else:
        pin["owner_wire"] = comp_manifest["owner_wire"]
        pin["direct_version"] = comp_manifest["direct_version"]
    return pin


def write_pins_file(path, artifacts):
    document = {
        "artifacts": artifacts,
        "channel": "release",
        "schema_version": 1,
    }
    payload = (json.dumps(document, indent=2, sort_keys=True) + "\n").encode("utf-8")
    Path(path).write_bytes(payload)
    return hashlib.sha256(payload).hexdigest()


@contextmanager
def ephemeral_signing_session(scratch, env):
    p12_b64 = env.get("MACOS_CERT_P12_BASE64", "").strip()
    p12_pw = env.get("MACOS_CERT_PASSWORD", "")
    identity = env.get("MACOS_SIGNING_IDENTITY", "").strip()
    api_key_b64 = env.get("APPLE_API_KEY_P8_BASE64", "").strip()
    api_key_id = env.get("APPLE_API_KEY_ID", "").strip()
    api_issuer_id = env.get("APPLE_API_ISSUER_ID", "").strip()
    if not all((p12_b64, p12_pw, identity, api_key_b64, api_key_id, api_issuer_id)):
        raise ReleaseError("missing macOS signing or notarization environment variables")
    if not SHA1_RE.fullmatch(identity):
        raise ReleaseError("MACOS_SIGNING_IDENTITY must be a 40-character SHA-1 fingerprint")

    keychain = Path(scratch).resolve() / "rdx-release.keychain-db"
    keychain_pw = secrets.token_hex(24)
    p12_path = Path(scratch).resolve() / "cert.p12"
    p8_path = Path(scratch).resolve() / "AuthKey.p8"
    original_keychains = []
    original_default_keychain = ""
    try:
        listed = run_checked(["security", "list-keychains", "-d", "user"], capture=True)
        for line in listed.splitlines():
            cleaned = line.strip().strip('"')
            if cleaned:
                original_keychains.append(cleaned)
        default_proc = subprocess.run(
            ["security", "default-keychain", "-d", "user"],
            check=False,
            text=True,
            capture_output=True,
        )
        if default_proc.returncode == 0:
            original_default_keychain = default_proc.stdout.strip().strip('"')

        p12_path.write_bytes(base64.b64decode(p12_b64))
        os.chmod(p12_path, 0o600)
        p8_path.write_bytes(base64.b64decode(api_key_b64))
        os.chmod(p8_path, 0o600)

        run_checked(["security", "create-keychain", "-p", keychain_pw, keychain])
        run_checked(["security", "set-keychain-settings", "-lut", "3600", keychain])
        run_checked(["security", "unlock-keychain", "-p", keychain_pw, keychain])
        run_checked(
            [
                "security",
                "import",
                p12_path,
                "-k",
                keychain,
                "-P",
                p12_pw,
                "-f",
                "pkcs12",
                "-A",
                "-T",
                "/usr/bin/codesign",
                "-T",
                "/usr/bin/security",
            ]
        )
        run_checked(
            [
                "security",
                "set-key-partition-list",
                "-S",
                "apple-tool:,apple:,codesign:",
                "-s",
                "-k",
                keychain_pw,
                keychain,
            ]
        )
        run_checked(["security", "list-keychains", "-d", "user", "-s", keychain, *original_keychains])
        run_checked(["security", "default-keychain", "-d", "user", "-s", keychain])

        found = run_checked(["security", "find-identity", "-v", "-p", "codesigning", keychain], capture=True)
        matches = re.findall(r'\b([A-Fa-f0-9]{40})\s+"([^"\n]+)"', found)
        if not any(
            fp.lower() == identity.lower() and label.startswith("Developer ID Application:")
            for fp, label in matches
        ):
            raise ReleaseError("MACOS_SIGNING_IDENTITY does not match a Developer ID Application certificate")

        yield {
            "keychain": keychain,
            "identity": identity,
            "p8_path": p8_path,
            "api_key_id": api_key_id,
            "api_issuer_id": api_issuer_id,
        }
    finally:
        p12_path.unlink(missing_ok=True)
        p8_path.unlink(missing_ok=True)
        if original_default_keychain:
            subprocess.run(
                ["security", "default-keychain", "-d", "user", "-s", original_default_keychain],
                check=False,
                capture_output=True,
            )
        if original_keychains:
            subprocess.run(
                ["security", "list-keychains", "-d", "user", "-s", *original_keychains],
                check=False,
                capture_output=True,
            )
        if keychain.exists():
            subprocess.run(["security", "delete-keychain", str(keychain)], check=False, capture_output=True)


def notarize_zip(zip_path, session):
    run_checked(
        [
            "xcrun",
            "notarytool",
            "submit",
            zip_path,
            "--key",
            session["p8_path"],
            "--key-id",
            session["api_key_id"],
            "--issuer",
            session["api_issuer_id"],
            "--wait",
        ]
    )


def sign_path(path, session, *, entitlements=None, identifier=None):
    argv = [
        "/usr/bin/codesign",
        "--force",
        "--sign",
        session["identity"],
        "--keychain",
        session["keychain"],
        "--options",
        "runtime",
        "--timestamp",
    ]
    if entitlements is not None:
        argv.extend(["--entitlements", entitlements])
    if identifier is not None:
        argv.extend(["--identifier", identifier])
    argv.append(path)
    run_checked(argv)
    run_checked(["/usr/bin/codesign", "--verify", "--deep", "--strict", path])


def build_macos(*, out_dir, base_url):
    if sys.platform != "darwin":
        raise ReleaseError("macOS release build requires macOS")
    out_dir = Path(out_dir).resolve()
    if out_dir.exists():
        raise ReleaseError(f"output directory already exists: {out_dir}")
    version = workspace_version(ROOT)
    verify_tag_matches_version(version)
    team_id = require_team_id()
    base = normalize_base_url(base_url or default_release_base_url())

    from package_macos_host import VIRTMIC_HAL_DIR, bundle_versions, host_architecture, stage_host_bundle
    from stage_component_fixture import archive_bundle

    env = build_remap_env(ROOT)
    env["RDX_BUILD_CHANNEL"] = "release"
    env["RDX_RELEASE_TEAM_ID"] = team_id
    env["RDX_AUTO_UPDATE"] = "1"
    env["MACOSX_DEPLOYMENT_TARGET"] = "14.0"
    if base_url or base != DEFAULT_RELEASE_BASE_URL:
        env["RDX_UPDATE_BASE_URL"] = base

    target_dir = Path(env.get("CARGO_TARGET_DIR", ROOT / "target")).resolve()
    env["CARGO_TARGET_DIR"] = str(target_dir)

    with tempfile.TemporaryDirectory(prefix="rdx-release-macos-") as scratch_name:
        scratch = Path(scratch_name).resolve()
        with ephemeral_signing_session(scratch, env) as session:
            run_checked(
                [
                    "cargo",
                    "build",
                    "--release",
                    "--locked",
                    "-p",
                    "rdx-host",
                    "--features",
                    "public-session,direct-audio,guest-links",
                ],
                cwd=ROOT,
                env=env,
            )
            host_bin = target_dir / "release" / "rdx-host"
            host_stage = scratch / "host-stage"
            host_stage.mkdir()
            host_bundle = stage_host_bundle(
                host_stage,
                "release",
                version,
                host_bin,
                public_session=True,
                virtmic=False,
                team_id=team_id,
                sign_identity=session["identity"],
            )
            arch_name = {"aarch64": "arm64", "x86_64": "x86_64"}[host_architecture(host_bin.read_bytes())]
            short_version, bundle_version = bundle_versions(version)
            virtmic_env = dict(env)
            virtmic_env.pop("MACOSX_DEPLOYMENT_TARGET", None)
            run_checked(
                [
                    ROOT / "native" / "macos" / "virtmic" / "build.sh",
                    "--channel",
                    "release",
                    "--out",
                    host_bundle / VIRTMIC_HAL_DIR,
                    "--arch",
                    arch_name,
                    "--short-version",
                    short_version,
                    "--bundle-version",
                    bundle_version,
                    "--team-id",
                    team_id,
                    "--sign",
                    session["identity"],
                ],
                cwd=ROOT,
                env=virtmic_env,
            )
            sign_path(host_bundle, session)
            host_submit_zip = scratch / "host-notary.zip"
            run_checked(["/usr/bin/ditto", "-c", "-k", "--sequesterRsrc", "--keepParent", host_bundle, host_submit_zip])
            notarize_zip(host_submit_zip, session)
            run_checked(["xcrun", "stapler", "staple", host_bundle])
            run_checked(["/usr/bin/codesign", "--verify", "--deep", "--strict", host_bundle])

            host_archive = scratch / "host.app.tar.gz"
            archive_bundle(host_bundle, host_archive, host_bundle.name)
            host_pin = build_macos_pin(
                host_bundle,
                host_archive,
                component="host",
                bundle_id=HOST_BUNDLE_ID,
                team_id=team_id,
                base_url=base,
            )
            host_sha = host_pin["archive_sha256"]
            host_archive_rel = f"components/archive-{host_sha}.tar.gz"

            host_pins_path = scratch / "host-pins.json"
            host_pins_sha = write_pins_file(host_pins_path, [host_pin])

            app_env = dict(env)
            app_env["RDX_RELEASE_PINS"] = str(host_pins_path)
            app_env["RDX_RELEASE_PINS_SHA256"] = host_pins_sha
            run_checked(["cargo", "fetch", "--locked"], cwd=ROOT, env=app_env)
            run_checked(["cargo", "fetch", "--locked", "--manifest-path", ROOT / "apps" / "interface" / "Cargo.toml"], cwd=ROOT, env=app_env)
            app_stage = scratch / "app-stage"
            run_checked(
                [
                    sys.executable,
                    ROOT / "scripts" / "app" / "bundle.py",
                    "--build",
                    "--channel",
                    "release",
                    "--skip-signing",
                    "--features",
                    "macos-release-catalog",
                    "--out",
                    app_stage,
                ],
                cwd=ROOT,
                env=app_env,
            )
            app_bundle = app_stage / "RDX.app"
            components_dir = app_bundle / "Contents" / "Resources" / "Components"
            components_dir.mkdir(parents=True, exist_ok=True)
            shutil.copy2(host_archive, components_dir / f"archive-{host_sha}.tar.gz")

            nested_interface = app_bundle / "Contents" / "Helpers" / "RDX Interface.app"
            sign_path(nested_interface, session)
            sign_path(app_bundle, session, entitlements=ROOT / "apps" / "macos" / "Bundle" / "Entitlements.plist")

            app_submit_zip = scratch / "app-notary.zip"
            run_checked(["/usr/bin/ditto", "-c", "-k", "--sequesterRsrc", "--keepParent", app_bundle, app_submit_zip])
            notarize_zip(app_submit_zip, session)
            run_checked(["xcrun", "stapler", "staple", app_bundle])
            run_checked(["/usr/bin/codesign", "--verify", "--deep", "--strict", app_bundle])

            app_archive = scratch / "app.app.tar.gz"
            archive_bundle(app_bundle, app_archive, app_bundle.name)
            app_pin = build_macos_pin(
                app_bundle,
                app_archive,
                component="app",
                bundle_id=APP_BUNDLE_ID,
                team_id=team_id,
                base_url=base,
            )
            app_sha = app_pin["archive_sha256"]
            app_archive_rel = f"components/archive-{app_sha}.tar.gz"

            release_pins_path = scratch / "release-pins.json"
            release_pins_sha = write_pins_file(release_pins_path, [host_pin, app_pin])

            cli_env = dict(env)
            cli_env["RDX_RELEASE_PINS"] = str(release_pins_path)
            cli_env["RDX_RELEASE_PINS_SHA256"] = release_pins_sha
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
                    "macos-release-catalog",
                ],
                cwd=ROOT,
                env=cli_env,
            )
            cli_bin = scratch / "rdx"
            shutil.copy2(target_dir / "release" / "rdx", cli_bin)
            assert_no_test_marker(cli_bin)
            sign_path(cli_bin, session, identifier=RELEASE_CLI_ID)

            cli_submit_zip = scratch / "cli-notary.zip"
            run_checked(["/usr/bin/ditto", "-c", "-k", cli_bin, cli_submit_zip])
            notarize_zip(cli_submit_zip, session)

            version_out = run_checked([cli_bin, "--version"], cwd=scratch, env=env, capture=True)
            if version_out != f"rdx {version}":
                raise ReleaseError(f"unexpected CLI --version output: {version_out!r}")

            out_dir.mkdir(parents=True)
            (out_dir / "components").mkdir()
            shutil.copy2(host_archive, out_dir / host_archive_rel)
            shutil.copy2(app_archive, out_dir / app_archive_rel)

            app_zip_name = "RDX-macos-arm64.zip"
            cli_tar_name = "rdx-macos-arm64.tar.gz"
            run_checked(
                ["/usr/bin/ditto", "-c", "-k", "--sequesterRsrc", "--keepParent", app_bundle, out_dir / app_zip_name]
            )
            write_single_binary_targz(cli_bin, "rdx", out_dir / cli_tar_name)

            write_target_manifest(
                out_dir,
                target="macos-arm64",
                version=version,
                artifact_file=cli_tar_name,
                app_file=app_zip_name,
                component_files=[host_archive_rel, app_archive_rel],
            )


def main(argv=None):
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--base-url", default=os.environ.get("RDX_UPDATE_BASE_URL", ""))
    args = parser.parse_args(argv)
    build_macos(out_dir=args.out, base_url=args.base_url or None)
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, ReleaseError, ValueError, KeyError) as exc:
        print(f"build_macos failed: {exc}", file=sys.stderr)
        raise SystemExit(1)
