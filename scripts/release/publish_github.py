import argparse
import base64
import http.client
import json
import os
from pathlib import Path
import re
import ssl
import sys
import tempfile
import time
from urllib.parse import quote

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from common import (
    GITHUB_REPO_RE,
    ROOT,
    ReleaseError,
    SHA256_RE,
    run_checked,
    sha256_file,
    verify_tag_matches_version,
    workspace_version,
)

REQUIRED_TARGETS = ("linux-arm64", "linux-x64", "macos-arm64", "windows-x64")
ARCHIVE_NAME_RE = re.compile(r"^[A-Za-z0-9._-]+\Z")
COMPONENT_KEY_RE = re.compile(r"^components/archive-([0-9a-f]{64})\.tar\.gz\Z")
RESERVED_METADATA_NAMES = frozenset({"manifest.json", "manifest.json.sig", "latest.json", "sha256sums"})
GITHUB_API_HOST = "api.github.com"
GITHUB_UPLOAD_HOST = "uploads.github.com"
GITHUB_API_VERSION = "2022-11-28"


def content_type_for(name):
    if name.endswith(".json"):
        return "application/json"
    if name.endswith(".sig") or name == "SHA256SUMS":
        return "text/plain; charset=utf-8"
    if name.endswith(".zip"):
        return "application/zip"
    if name.endswith(".tar.gz"):
        return "application/gzip"
    return "application/octet-stream"


def github_api_request(*, method, path, token, payload=None, attempts=4):
    body_bytes = None if payload is None else json.dumps(payload).encode("utf-8")
    headers = {
        "Accept": "application/vnd.github+json",
        "Authorization": f"Bearer {token}",
        "User-Agent": "rdx-release",
        "X-GitHub-Api-Version": GITHUB_API_VERSION,
    }
    if body_bytes is not None:
        headers["Content-Type"] = "application/json"
        headers["Content-Length"] = str(len(body_bytes))
    context = ssl.create_default_context()

    last_error = None
    for attempt in range(1, attempts + 1):
        conn = http.client.HTTPSConnection(GITHUB_API_HOST, timeout=60, context=context)
        try:
            conn.request(method, path, body=body_bytes, headers=headers)
            response = conn.getresponse()
            raw = response.read()
            if 200 <= response.status < 300:
                if not raw:
                    return None
                return json.loads(raw.decode("utf-8"))
            if response.status == 404 and method == "DELETE":
                return None
            last_error = f"HTTP {response.status} on {method} {path}"
            if response.status < 500 and response.status != 429:
                raise ReleaseError(last_error)
        except (OSError, http.client.HTTPException, json.JSONDecodeError) as exc:
            last_error = f"transport error on {method} {path}: {type(exc).__name__}"
        finally:
            conn.close()
        if attempt < attempts:
            time.sleep(2 ** attempt)
    raise ReleaseError(last_error or f"GitHub API request failed: {method} {path}")


def upload_github_asset(*, repo, release_id, asset_name, file_path, token, api_request=github_api_request, attempts=4):
    file_path = Path(file_path)
    size = file_path.stat().st_size
    content_type = content_type_for(asset_name)
    upload_path = f"/repos/{repo}/releases/{release_id}/assets?name={quote(asset_name, safe='')}"
    context = ssl.create_default_context()

    last_error = None
    for attempt in range(1, attempts + 1):
        headers = {
            "Accept": "application/vnd.github+json",
            "Authorization": f"Bearer {token}",
            "Content-Length": str(size),
            "Content-Type": content_type,
            "User-Agent": "rdx-release",
            "X-GitHub-Api-Version": GITHUB_API_VERSION,
        }
        conn = http.client.HTTPSConnection(GITHUB_UPLOAD_HOST, timeout=180, context=context)
        try:
            conn.putrequest("POST", upload_path, skip_accept_encoding=True)
            for name, value in headers.items():
                conn.putheader(name, value)
            conn.endheaders()
            with file_path.open("rb") as handle:
                while True:
                    chunk = handle.read(1024 * 1024)
                    if not chunk:
                        break
                    conn.send(chunk)
            response = conn.getresponse()
            raw = response.read(4096)
            if 200 <= response.status < 300:
                return json.loads(raw.decode("utf-8")) if raw else {}
            last_error = f"HTTP {response.status} uploading asset {asset_name}"
            if response.status == 422 and attempt < attempts:
                delete_named_assets(repo=repo, release_id=release_id, names={asset_name.lower()}, token=token, api_request=api_request)
            elif response.status < 500 and response.status != 429:
                raise ReleaseError(last_error)
        except (OSError, http.client.HTTPException, json.JSONDecodeError) as exc:
            last_error = f"transport error uploading asset {asset_name}: {type(exc).__name__}"
        finally:
            conn.close()
        if attempt < attempts:
            time.sleep(2 ** attempt)
    raise ReleaseError(last_error or f"failed to upload asset {asset_name}")


def find_release_by_tag(*, repo, tag, token, api_request=github_api_request):
    for page in range(1, 11):
        items = api_request(
            method="GET",
            path=f"/repos/{repo}/releases?per_page=100&page={page}",
            token=token,
        )
        if not isinstance(items, list):
            raise ReleaseError("unexpected GitHub releases list response")
        for release in items:
            if isinstance(release, dict) and release.get("tag_name") == tag:
                return release
        if len(items) < 100:
            break
    return None


def delete_named_assets(*, repo, release_id, names, token, api_request=github_api_request):
    assets = api_request(
        method="GET",
        path=f"/repos/{repo}/releases/{release_id}/assets?per_page=100",
        token=token,
    )
    if not isinstance(assets, list):
        return
    for asset in assets:
        if not isinstance(asset, dict):
            continue
        name = asset.get("name")
        asset_id = asset.get("id")
        if isinstance(name, str) and name.lower() in names and isinstance(asset_id, int):
            api_request(
                method="DELETE",
                path=f"/repos/{repo}/releases/assets/{asset_id}",
                token=token,
            )


def verify_staged_file(base_dir, entry, *, is_component=False):
    rel = entry.get("file")
    expected_sha = entry.get("sha256")
    expected_size = entry.get("size")
    if not isinstance(rel, str) or not isinstance(expected_sha, str) or not isinstance(expected_size, int):
        raise ReleaseError("malformed target manifest entry")
    if not SHA256_RE.fullmatch(expected_sha) or expected_size <= 0:
        raise ReleaseError(f"invalid digest or size for {rel}")
    if is_component:
        match = COMPONENT_KEY_RE.fullmatch(rel)
        if not match or match.group(1) != expected_sha:
            raise ReleaseError(f"component archive path does not match digest: {rel}")
    else:
        if not ARCHIVE_NAME_RE.fullmatch(rel):
            raise ReleaseError(f"invalid archive filename: {rel}")
    path = (Path(base_dir) / rel).resolve()
    base_resolved = Path(base_dir).resolve()
    if base_resolved not in path.parents or not path.is_file() or path.is_symlink():
        raise ReleaseError(f"missing staged file: {rel}")
    actual_size = path.stat().st_size
    actual_sha = sha256_file(path)
    if actual_size != expected_size or actual_sha != expected_sha:
        raise ReleaseError(f"staged file digest or size mismatch: {rel}")
    return path, expected_sha, expected_size


def collect_release_plan(staged_dir, version, *, required_targets=REQUIRED_TARGETS):
    staged_dir = Path(staged_dir).resolve()
    manifests = sorted(staged_dir.rglob("target-manifest.json"))
    if not manifests:
        raise ReleaseError(f"no target-manifest.json files found under {staged_dir}")

    seen_targets = {}
    component_uploads = {}
    versioned_uploads = {}
    seen_lower_names = set(RESERVED_METADATA_NAMES)
    artifacts_map = {}
    apps_map = {}

    for manifest_path in manifests:
        target_dir = manifest_path.parent
        data = json.loads(manifest_path.read_text(encoding="utf-8"))
        if data.get("schema") != 1 or data.get("channel") != "release":
            raise ReleaseError(f"invalid target manifest header in {manifest_path}")
        if data.get("version") != version:
            raise ReleaseError(f"target manifest version mismatch: {data.get('version')} != {version}")
        target = data.get("target")
        if not isinstance(target, str) or target in seen_targets:
            raise ReleaseError(f"duplicate or invalid target: {target!r}")
        seen_targets[target] = manifest_path

        art_name = data["artifact"]["file"]
        art_path, art_sha, art_size = verify_staged_file(target_dir, data["artifact"])
        if art_name.lower() in seen_lower_names:
            raise ReleaseError(f"duplicate or colliding release asset name: {art_name}")
        seen_lower_names.add(art_name.lower())
        versioned_uploads[art_name] = (art_path, art_sha)
        artifacts_map[target] = {"url": f"download/v{version}/{art_name}", "sha256": art_sha, "size": art_size}

        app_name = data["app"]["file"]
        app_path, app_sha, app_size = verify_staged_file(target_dir, data["app"])
        if app_name.lower() in seen_lower_names:
            raise ReleaseError(f"duplicate or colliding release asset name: {app_name}")
        seen_lower_names.add(app_name.lower())
        versioned_uploads[app_name] = (app_path, app_sha)
        apps_map[target] = {"url": f"download/v{version}/{app_name}", "sha256": app_sha, "size": app_size}

        for comp_entry in data.get("components", []):
            comp_path, comp_sha, _ = verify_staged_file(target_dir, comp_entry, is_component=True)
            comp_name = f"update-component-{comp_sha}.tar.gz"
            existing = component_uploads.get(comp_name)
            if existing is not None:
                if existing[1] != comp_sha:
                    raise ReleaseError(f"conflicting digest for {comp_name}")
                continue
            if comp_name.lower() in seen_lower_names:
                raise ReleaseError(f"duplicate or colliding component asset name: {comp_name}")
            seen_lower_names.add(comp_name.lower())
            component_uploads[comp_name] = (comp_path, comp_sha)

    missing = sorted(set(required_targets) - set(seen_targets))
    extra = sorted(set(seen_targets) - set(required_targets))
    if missing or extra:
        raise ReleaseError(f"target set mismatch (missing={missing}, extra={extra})")

    manifest_doc = {
        "schema": 1,
        "version": version,
        "channel": "release",
        "artifacts": dict(sorted(artifacts_map.items())),
        "apps": dict(sorted(apps_map.items())),
    }
    return {
        "manifest": manifest_doc,
        "component_uploads": dict(sorted(component_uploads.items())),
        "versioned_uploads": dict(sorted(versioned_uploads.items())),
    }


def render_release_body(*, repo, tag, manifest, generated_notes=""):
    base = f"https://github.com/{repo}/releases/download/{tag}"
    rows = [
        ("macOS (Apple Silicon)", "macos-arm64"),
        ("Windows (x64)", "windows-x64"),
        ("Linux (x64)", "linux-x64"),
        ("Linux (arm64)", "linux-arm64"),
    ]
    lines = [
        "## Downloads",
        "",
        "| Platform | Desktop App | CLI |",
        "| --- | --- | --- |",
    ]
    for label, target in rows:
        app_file = Path(manifest["apps"][target]["url"]).name
        cli_file = Path(manifest["artifacts"][target]["url"]).name
        lines.append(f"| **{label}** | [{app_file}]({base}/{app_file}) | [{cli_file}]({base}/{cli_file}) |")
    lines.extend(
        [
            "",
            f"Checksums: [`SHA256SUMS`]({base}/SHA256SUMS) · Signed updater manifest: [`manifest.json`]({base}/manifest.json) + [`manifest.json.sig`]({base}/manifest.json.sig)",
            "",
            "> `update-component-*.tar.gz` assets are internal CLI component packages fetched and cryptographically verified automatically by `rdx`.",
        ]
    )
    notes = generated_notes.strip()
    if notes:
        lines.extend(["", "---", "", notes])
    return "\n".join(lines) + "\n"


def fetch_generated_notes(*, repo, tag, token, api_request=github_api_request):
    try:
        generated = api_request(
            method="POST",
            path=f"/repos/{repo}/releases/generate-notes",
            token=token,
            payload={"tag_name": tag},
        )
    except ReleaseError:
        return ""
    if isinstance(generated, dict) and isinstance(generated.get("body"), str):
        return generated["body"]
    return ""


def resolve_signer_binary(explicit_signer=None):
    if explicit_signer:
        signer = Path(explicit_signer).resolve()
        if not signer.is_file():
            raise ReleaseError(f"signer binary not found: {signer}")
        return signer
    run_checked(["cargo", "build", "--release", "--locked", "-p", "rdx-update-sign"], cwd=ROOT)
    target_dir = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")).resolve()
    name = "rdx-update-sign.exe" if os.name == "nt" else "rdx-update-sign"
    signer = target_dir / "release" / name
    if not signer.is_file():
        raise ReleaseError("rdx-update-sign binary was not built")
    return signer


def sign_manifest(manifest_bytes, *, signer, public_key_path, signing_key_bytes, scratch):
    public_key_path = Path(public_key_path).resolve()
    expected_pub = public_key_path.read_text(encoding="utf-8").strip()
    manifest_path = scratch / "manifest.json"
    sig_path = scratch / "manifest.json.sig"
    key_path = scratch / "update-signing.key"

    manifest_path.write_bytes(manifest_bytes)
    fd = os.open(key_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        with os.fdopen(fd, "wb") as handle:
            handle.write(signing_key_bytes)
        derived_pub = run_checked([signer, "public", "--key", key_path], capture=True).strip()
        if derived_pub != expected_pub:
            raise ReleaseError("RDX_UPDATE_SIGNING_KEY does not match crates/rdx-ops/update-keys/release.pub")
        run_checked([signer, "sign", "--key", key_path, manifest_path, "--out", sig_path])
        run_checked([signer, "verify", "--public", public_key_path, manifest_path, sig_path])
        return manifest_path, sig_path
    finally:
        key_path.unlink(missing_ok=True)


def publish(
    *,
    staged_dir,
    out_dir=None,
    dry_run=False,
    signer_path=None,
    public_key_path=None,
    signing_key_file=None,
    api_request=github_api_request,
    asset_uploader=upload_github_asset,
):
    version = workspace_version(ROOT)
    verify_tag_matches_version(version)
    tag = f"v{version}"
    is_prerelease = "-" in version.split("+", 1)[0]
    plan = collect_release_plan(staged_dir, version)
    manifest_bytes = (json.dumps(plan["manifest"], indent=2, sort_keys=True) + "\n").encode("utf-8")

    if signing_key_file:
        signing_key_bytes = Path(signing_key_file).read_bytes()
    else:
        raw_env = os.environ.get("RDX_UPDATE_SIGNING_KEY", "").strip()
        if not raw_env:
            raise ReleaseError("RDX_UPDATE_SIGNING_KEY is required")
        try:
            signing_key_bytes = base64.b64decode(raw_env, validate=True)
        except ValueError as exc:
            raise ReleaseError("RDX_UPDATE_SIGNING_KEY must be base64-encoded PKCS#8 key bytes") from exc
    if not signing_key_bytes:
        raise ReleaseError("RDX_UPDATE_SIGNING_KEY is empty")

    pub_path = (
        Path(public_key_path)
        if public_key_path
        else ROOT / "crates" / "rdx-ops" / "update-keys" / "release.pub"
    )
    signer = resolve_signer_binary(signer_path)

    with tempfile.TemporaryDirectory(prefix="rdx-publish-") as scratch_name:
        scratch = Path(scratch_name)
        manifest_path, sig_path = sign_manifest(
            manifest_bytes,
            signer=signer,
            public_key_path=pub_path,
            signing_key_bytes=signing_key_bytes,
            scratch=scratch,
        )
        manifest_sha = sha256_file(manifest_path)
        sig_sha = sha256_file(sig_path)

        base_assets = [
            *[(name, path, sha) for name, (path, sha) in plan["component_uploads"].items()],
            *[(name, path, sha) for name, (path, sha) in plan["versioned_uploads"].items()],
            ("manifest.json", manifest_path, manifest_sha),
            ("manifest.json.sig", sig_path, sig_sha),
            ("latest.json", manifest_path, manifest_sha),
        ]
        checksum_lines = [f"{sha}  {name}\n" for name, _, sha in sorted(base_assets, key=lambda item: item[0])]
        checksums_path = scratch / "SHA256SUMS"
        checksums_path.write_text("".join(checksum_lines), encoding="utf-8")
        checksums_sha = sha256_file(checksums_path)

        upload_sequence = [*base_assets, ("SHA256SUMS", checksums_path, checksums_sha)]

        if out_dir is not None:
            out_dir = Path(out_dir)
            out_dir.mkdir(parents=True, exist_ok=True)
            (out_dir / "manifest.json").write_bytes(manifest_path.read_bytes())
            (out_dir / "manifest.json.sig").write_bytes(sig_path.read_bytes())
            (out_dir / "SHA256SUMS").write_bytes(checksums_path.read_bytes())

        if dry_run:
            print(f"Dry run verified {tag} ({len(upload_sequence)} assets ready).")
            return upload_sequence

        repo = os.environ.get("GITHUB_REPOSITORY", "").strip()
        token = os.environ.get("GITHUB_TOKEN", "").strip()
        if not GITHUB_REPO_RE.fullmatch(repo):
            raise ReleaseError("GITHUB_REPOSITORY must be in owner/repo format")
        if not token:
            raise ReleaseError("GITHUB_TOKEN is required")

        generated_notes = fetch_generated_notes(repo=repo, tag=tag, token=token, api_request=api_request)
        release_body = render_release_body(
            repo=repo,
            tag=tag,
            manifest=plan["manifest"],
            generated_notes=generated_notes,
        )

        existing = find_release_by_tag(repo=repo, tag=tag, token=token, api_request=api_request)
        if existing is not None:
            if not existing.get("draft", False):
                raise ReleaseError(f"release {tag} is already published")
            release_id = existing.get("id")
            if not isinstance(release_id, int):
                raise ReleaseError(f"draft release {tag} has no numeric id")
            delete_named_assets(
                repo=repo,
                release_id=release_id,
                names={name.lower() for name, _, _ in upload_sequence},
                token=token,
                api_request=api_request,
            )
        else:
            created = api_request(
                method="POST",
                path=f"/repos/{repo}/releases",
                token=token,
                payload={
                    "tag_name": tag,
                    "name": f"RDX {tag}",
                    "body": release_body,
                    "draft": True,
                    "prerelease": is_prerelease,
                    "generate_release_notes": False,
                },
            )
            release_id = created.get("id") if isinstance(created, dict) else None
            if not isinstance(release_id, int):
                raise ReleaseError(f"GitHub did not return a release id for {tag}")

        for asset_name, path, _ in upload_sequence:
            print(f"Uploading {asset_name} ({path.stat().st_size} bytes)")
            asset_uploader(
                repo=repo,
                release_id=release_id,
                asset_name=asset_name,
                file_path=path,
                token=token,
                api_request=api_request,
            )

        api_request(
            method="PATCH",
            path=f"/repos/{repo}/releases/{release_id}",
            token=token,
            payload={
                "body": release_body,
                "draft": False,
                "prerelease": is_prerelease,
                "make_latest": "false" if is_prerelease else "true",
            },
        )
        print(f"Published RDX {tag} to GitHub Releases ({len(upload_sequence)} assets).")
        return upload_sequence


def main(argv=None):
    parser = argparse.ArgumentParser()
    parser.add_argument("--staged", type=Path, required=True)
    parser.add_argument("--out", type=Path)
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--signer", type=Path)
    parser.add_argument("--public-key", type=Path)
    parser.add_argument("--signing-key-file", type=Path)
    args = parser.parse_args(argv)
    publish(
        staged_dir=args.staged,
        out_dir=args.out,
        dry_run=args.dry_run,
        signer_path=args.signer,
        public_key_path=args.public_key,
        signing_key_file=args.signing_key_file,
    )
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, ReleaseError, ValueError, KeyError) as exc:
        print(f"publish_github failed: {exc}", file=sys.stderr)
        raise SystemExit(1)
