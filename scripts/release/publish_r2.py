import argparse
import base64
from datetime import datetime, timezone
import hashlib
import hmac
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
    ROOT,
    ReleaseError,
    SHA256_RE,
    run_checked,
    sha256_file,
    verify_tag_matches_version,
    workspace_version,
)

REQUIRED_TARGETS = ("linux-arm64", "linux-x64", "macos-arm64", "windows-x64")
IMMUTABLE_CACHE_CONTROL = "public, max-age=31536000, immutable"
LATEST_CACHE_CONTROL = "no-cache, max-age=0, must-revalidate"
BUCKET_RE = re.compile(r"^[a-z0-9][a-z0-9.-]{1,61}[a-z0-9]\Z")
ACCOUNT_RE = re.compile(r"^[a-fA-F0-9]{32}\Z")
ARCHIVE_NAME_RE = re.compile(r"^[A-Za-z0-9._-]+\Z")
COMPONENT_KEY_RE = re.compile(r"^components/archive-([0-9a-f]{64})\.tar\.gz\Z")


def content_type_for(key):
    if key.endswith(".json"):
        return "application/json"
    if key.endswith(".sig"):
        return "text/plain; charset=utf-8"
    if key.endswith(".zip"):
        return "application/zip"
    if key.endswith(".tar.gz"):
        return "application/gzip"
    return "application/octet-stream"


def _hmac_sha256(key, msg):
    return hmac.new(key, msg.encode("utf-8"), hashlib.sha256).digest()


def sigv4_headers(*, method, host, uri_path, payload_sha256, content_length, content_type, cache_control, access_key, secret_key, now=None):
    ts = datetime.now(timezone.utc) if now is None else now.astimezone(timezone.utc)
    amz_date = ts.strftime("%Y%m%dT%H%M%SZ")
    date_stamp = ts.strftime("%Y%m%d")
    region = "auto"
    service = "s3"

    canonical_headers_map = {
        "cache-control": cache_control,
        "content-length": str(content_length),
        "content-type": content_type,
        "host": host,
        "x-amz-content-sha256": payload_sha256,
        "x-amz-date": amz_date,
    }
    sorted_keys = sorted(canonical_headers_map)
    canonical_headers = "".join(f"{k}:{canonical_headers_map[k]}\n" for k in sorted_keys)
    signed_headers = ";".join(sorted_keys)
    canonical_request = "\n".join(
        [
            method,
            uri_path,
            "",
            canonical_headers,
            signed_headers,
            payload_sha256,
        ]
    )
    credential_scope = f"{date_stamp}/{region}/{service}/aws4_request"
    string_to_sign = "\n".join(
        [
            "AWS4-HMAC-SHA256",
            amz_date,
            credential_scope,
            hashlib.sha256(canonical_request.encode("utf-8")).hexdigest(),
        ]
    )
    k_date = _hmac_sha256(("AWS4" + secret_key).encode("utf-8"), date_stamp)
    k_region = _hmac_sha256(k_date, region)
    k_service = _hmac_sha256(k_region, service)
    k_signing = _hmac_sha256(k_service, "aws4_request")
    signature = hmac.new(k_signing, string_to_sign.encode("utf-8"), hashlib.sha256).hexdigest()

    authorization = (
        f"AWS4-HMAC-SHA256 Credential={access_key}/{credential_scope}, "
        f"SignedHeaders={signed_headers}, Signature={signature}"
    )
    return {
        "Host": host,
        "Content-Type": content_type,
        "Content-Length": str(content_length),
        "Cache-Control": cache_control,
        "x-amz-content-sha256": payload_sha256,
        "x-amz-date": amz_date,
        "Authorization": authorization,
    }


def upload_r2_object(*, account_id, bucket, key, file_path, payload_sha256, cache_control, access_key, secret_key, attempts=4):
    host = f"{account_id}.r2.cloudflarestorage.com"
    uri_path = "/" + quote(f"{bucket}/{key}", safe="/")
    file_path = Path(file_path)
    size = file_path.stat().st_size
    content_type = content_type_for(key)
    context = ssl.create_default_context()

    last_error = None
    for attempt in range(1, attempts + 1):
        headers = sigv4_headers(
            method="PUT",
            host=host,
            uri_path=uri_path,
            payload_sha256=payload_sha256,
            content_length=size,
            content_type=content_type,
            cache_control=cache_control,
            access_key=access_key,
            secret_key=secret_key,
        )
        conn = http.client.HTTPSConnection(host, timeout=120, context=context)
        try:
            conn.putrequest("PUT", uri_path, skip_host=True, skip_accept_encoding=True)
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
            body = response.read(4096)
            if 200 <= response.status < 300:
                return
            last_error = f"HTTP {response.status} uploading {key}"
            if response.status < 500 and response.status != 429:
                raise ReleaseError(last_error)
        except (OSError, http.client.HTTPException) as exc:
            last_error = f"transport error uploading {key}: {type(exc).__name__}"
        finally:
            conn.close()
        if attempt < attempts:
            time.sleep(2 ** attempt)
    raise ReleaseError(last_error or f"failed to upload {key}")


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

        art_path, art_sha, art_size = verify_staged_file(target_dir, data["artifact"])
        art_key = f"v{version}/{data['artifact']['file']}"
        if art_key in versioned_uploads:
            raise ReleaseError(f"duplicate versioned artifact key: {art_key}")
        versioned_uploads[art_key] = (art_path, art_sha)
        artifacts_map[target] = {"url": art_key, "sha256": art_sha, "size": art_size}

        app_path, app_sha, app_size = verify_staged_file(target_dir, data["app"])
        app_key = f"v{version}/{data['app']['file']}"
        if app_key in versioned_uploads:
            raise ReleaseError(f"duplicate versioned app key: {app_key}")
        versioned_uploads[app_key] = (app_path, app_sha)
        apps_map[target] = {"url": app_key, "sha256": app_sha, "size": app_size}

        for comp_entry in data.get("components", []):
            comp_path, comp_sha, _ = verify_staged_file(target_dir, comp_entry, is_component=True)
            comp_key = comp_entry["file"]
            existing = component_uploads.get(comp_key)
            if existing is not None and existing[1] != comp_sha:
                raise ReleaseError(f"conflicting digest for {comp_key}")
            component_uploads[comp_key] = (comp_path, comp_sha)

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
    uploader=upload_r2_object,
):
    version = workspace_version(ROOT)
    verify_tag_matches_version(version)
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

        if out_dir is not None:
            out_dir = Path(out_dir)
            out_dir.mkdir(parents=True, exist_ok=True)
            (out_dir / "manifest.json").write_bytes(manifest_path.read_bytes())
            (out_dir / "manifest.json.sig").write_bytes(sig_path.read_bytes())

        upload_sequence = [
            *[(key, path, sha, IMMUTABLE_CACHE_CONTROL) for key, (path, sha) in plan["component_uploads"].items()],
            *[(key, path, sha, IMMUTABLE_CACHE_CONTROL) for key, (path, sha) in plan["versioned_uploads"].items()],
            (f"v{version}/manifest.json", manifest_path, manifest_sha, IMMUTABLE_CACHE_CONTROL),
            (f"v{version}/manifest.json.sig", sig_path, sig_sha, IMMUTABLE_CACHE_CONTROL),
            ("latest.json", manifest_path, manifest_sha, LATEST_CACHE_CONTROL),
        ]

        if dry_run:
            print(f"Dry run verified v{version} ({len(upload_sequence)} objects ready).")
            return upload_sequence

        account_id = os.environ.get("R2_ACCOUNT_ID", "").strip()
        bucket = os.environ.get("R2_BUCKET", "").strip()
        access_key = os.environ.get("R2_ACCESS_KEY_ID", "").strip()
        secret_key = os.environ.get("R2_SECRET_ACCESS_KEY", "").strip()
        if not ACCOUNT_RE.fullmatch(account_id):
            raise ReleaseError("R2_ACCOUNT_ID must be a 32-character Cloudflare account ID")
        if not BUCKET_RE.fullmatch(bucket):
            raise ReleaseError("R2_BUCKET is missing or invalid")
        if not access_key or not secret_key:
            raise ReleaseError("R2_ACCESS_KEY_ID and R2_SECRET_ACCESS_KEY are required")

        for key, path, sha, cache_control in upload_sequence:
            print(f"Uploading {key} ({path.stat().st_size} bytes)")
            uploader(
                account_id=account_id,
                bucket=bucket,
                key=key,
                file_path=path,
                payload_sha256=sha,
                cache_control=cache_control,
                access_key=access_key,
                secret_key=secret_key,
            )
        print(f"Published RDX v{version} to R2 ({len(upload_sequence)} objects).")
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
        print(f"publish_r2 failed: {exc}", file=sys.stderr)
        raise SystemExit(1)
