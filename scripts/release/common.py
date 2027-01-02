import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import tarfile
import tomllib
from urllib.parse import urlsplit
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo

ROOT = Path(__file__).resolve().parents[2]
DEFAULT_RELEASE_BASE_URL = "https://github.com/GetRDX/rdx/releases"
GITHUB_REPO_RE = re.compile(r"^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+\Z")
GITHUB_RELEASES_BASE_RE = re.compile(r"^https://github\.com/[A-Za-z0-9._-]+/[A-Za-z0-9._-]+/releases\Z")
TEAM_ID_RE = re.compile(r"^[A-Z0-9]{10}\Z")
SHA256_RE = re.compile(r"^[0-9a-f]{64}\Z")
SEMVER_RE = re.compile(
    r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
    r"(?:-(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
    r"(?:\.(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*))*)?"
    r"(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?\Z"
)
TEST_BUILD_MARKER = b"rdx-update-test-feed"


class ReleaseError(RuntimeError):
    pass


def workspace_version(root=ROOT):
    root_version = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]["package"]["version"]
    interface_version = tomllib.loads(
        (root / "apps" / "interface" / "Cargo.toml").read_text(encoding="utf-8")
    )["workspace"]["package"]["version"]
    if root_version != interface_version:
        raise ReleaseError(f"workspace version mismatch: {root_version} vs {interface_version}")
    if not SEMVER_RE.fullmatch(root_version):
        raise ReleaseError(f"invalid workspace version: {root_version}")
    return root_version


def verify_tag_matches_version(version, github_ref=None):
    ref = os.environ.get("GITHUB_REF", "") if github_ref is None else github_ref
    if not ref.startswith("refs/tags/"):
        return
    tag = ref.removeprefix("refs/tags/")
    expected = f"v{version}"
    if tag != expected:
        raise ReleaseError(f"release tag {tag!r} does not match workspace version {expected!r}")


def is_github_releases_base(base_url):
    return bool(GITHUB_RELEASES_BASE_RE.fullmatch(base_url.rstrip("/")))


def default_release_base_url(env=None):
    source = os.environ if env is None else env
    repo = source.get("GITHUB_REPOSITORY", "").strip()
    if repo and GITHUB_REPO_RE.fullmatch(repo):
        return f"https://github.com/{repo}/releases"
    return DEFAULT_RELEASE_BASE_URL


def component_archive_url(base_url, version, archive_sha):
    trimmed = base_url.rstrip("/")
    if is_github_releases_base(trimmed):
        return f"{trimmed}/download/v{version}/update-component-{archive_sha}.tar.gz"
    return f"{trimmed}/components/archive-{archive_sha}.tar.gz"


def normalize_base_url(raw=None):
    value = DEFAULT_RELEASE_BASE_URL if not raw else raw.strip()
    parts = urlsplit(value)
    if (
        parts.scheme != "https"
        or not parts.hostname
        or parts.username
        or parts.password
        or parts.query
        or parts.fragment
        or any(ch.isspace() for ch in value)
    ):
        raise ReleaseError("RDX_UPDATE_BASE_URL must be an https URL without credentials, query, or fragment")
    return value.rstrip("/")


def require_team_id(env=None):
    source = os.environ if env is None else env
    team_id = source.get("RDX_RELEASE_TEAM_ID", "").strip()
    if not TEAM_ID_RE.fullmatch(team_id):
        raise ReleaseError("RDX_RELEASE_TEAM_ID must be a 10-character uppercase alphanumeric Apple Team ID")
    return team_id


def sha256_file(path):
    digest = hashlib.sha256()
    with Path(path).open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def assert_no_test_marker(path):
    if TEST_BUILD_MARKER in Path(path).read_bytes():
        raise ReleaseError(f"{Path(path).name} contains the test update feed marker")


def build_remap_env(root=ROOT, base_env=None, *, extra_rustflags=(), msvc_trim=False):
    env = dict(os.environ if base_env is None else base_env)
    for key in (
        "RUSTFLAGS",
        "CARGO_BUILD_RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
    ):
        env.pop(key, None)
    for key in (
        "RDX_ACCOUNT_URL",
        "RDX_ACCOUNT_ANON_KEY",
        "RDX_GUEST_PLAN_KEY",
        "RDX_WEB_GRANT_KEY",
        "RDX_RELEASE_RELAY",
        "RDX_UPDATE_BASE_URL",
    ):
        trimmed = env.get(key, "").strip()
        if trimmed:
            env[key] = trimmed
        else:
            env.pop(key, None)
    for key in list(env):
        if key.startswith("CARGO_TARGET_") and key.endswith("_RUSTFLAGS"):
            env.pop(key, None)
    home = Path.home().resolve()
    cargo_home = Path(env.get("CARGO_HOME", home / ".cargo")).resolve()
    rustup_home = Path(env.get("RUSTUP_HOME", home / ".rustup")).resolve()
    root_resolved = Path(root).resolve()
    remaps = [
        (home, "/rdx-home"),
        (cargo_home / "registry", "/rdx-registry"),
        (rustup_home, "/rdx-rustup"),
        (root_resolved, "/rdx-source"),
    ]
    rustflags = [f"--remap-path-prefix={old}={new}" for old, new in remaps]
    rustflags.extend(extra_rustflags)
    env["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join(rustflags)
    if msvc_trim:
        c_trims = [f"/d1trimfile:{old}" for old, _ in remaps if not any(ch.isspace() for ch in str(old))]
    else:
        c_trims = [f"-ffile-prefix-map={old}={new}" for old, new in remaps]
    for flag_key in ("CFLAGS", "CXXFLAGS"):
        existing = env.get(flag_key, "").strip()
        env[flag_key] = " ".join([existing, *c_trims]).strip()
    return env


def run_checked(argv, *, cwd=ROOT, env=None, capture=False):
    result = subprocess.run(
        [str(arg) for arg in argv],
        cwd=str(cwd),
        env=env,
        text=True,
        capture_output=capture,
    )
    if result.returncode != 0:
        raise ReleaseError(f"{Path(str(argv[0])).name} failed with exit code {result.returncode}")
    return result.stdout.strip() if capture else ""


def write_single_binary_targz(binary_path, member_name, out_path):
    data = Path(binary_path).read_bytes()
    out_path = Path(out_path)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    with out_path.open("wb") as raw:
        with gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=0) as gz:
            with tarfile.open(fileobj=gz, mode="w", format=tarfile.USTAR_FORMAT) as archive:
                info = tarfile.TarInfo(name=member_name)
                info.size = len(data)
                info.mode = 0o755
                info.mtime = 0
                info.uid = 0
                info.gid = 0
                info.uname = ""
                info.gname = ""
                archive.addfile(info, io.BytesIO(data))
    return out_path


def write_single_binary_zip(binary_path, member_name, out_path):
    data = Path(binary_path).read_bytes()
    out_path = Path(out_path)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    with ZipFile(out_path, "w") as bundle:
        info = ZipInfo(member_name, date_time=(1980, 1, 1, 0, 0, 0))
        info.create_system = 3
        info.external_attr = (stat.S_IFREG | 0o755) << 16
        bundle.writestr(info, data, compress_type=ZIP_DEFLATED)
    return out_path


def write_dir_targz(source_dir, root_name, out_path):
    source_dir = Path(source_dir)
    out_path = Path(out_path)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    items = sorted(source_dir.rglob("*"), key=lambda p: p.relative_to(source_dir).as_posix())
    with out_path.open("wb") as raw:
        with gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=0) as gz:
            with tarfile.open(fileobj=gz, mode="w", format=tarfile.USTAR_FORMAT) as archive:
                root_info = tarfile.TarInfo(name=root_name)
                root_info.type = tarfile.DIRTYPE
                root_info.mode = 0o755
                root_info.mtime = 0
                root_info.uid = 0
                root_info.gid = 0
                root_info.uname = ""
                root_info.gname = ""
                archive.addfile(root_info)
                for path in items:
                    rel = path.relative_to(source_dir).as_posix()
                    meta = path.lstat()
                    if stat.S_ISLNK(meta.st_mode):
                        raise ReleaseError(f"refusing symlink in archive: {rel}")
                    info = tarfile.TarInfo(name=f"{root_name}/{rel}")
                    info.mtime = 0
                    info.uid = 0
                    info.gid = 0
                    info.uname = ""
                    info.gname = ""
                    if stat.S_ISDIR(meta.st_mode):
                        info.type = tarfile.DIRTYPE
                        info.mode = 0o755
                        archive.addfile(info)
                    elif stat.S_ISREG(meta.st_mode):
                        data = path.read_bytes()
                        info.type = tarfile.REGTYPE
                        info.size = len(data)
                        info.mode = 0o755 if (meta.st_mode & 0o111) else 0o644
                        archive.addfile(info, io.BytesIO(data))
                    else:
                        raise ReleaseError(f"refusing special file in archive: {rel}")
    return out_path


def write_dir_zip(source_dir, out_path):
    source_dir = Path(source_dir)
    out_path = Path(out_path)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    items = sorted(source_dir.rglob("*"), key=lambda p: p.relative_to(source_dir).as_posix())
    with ZipFile(out_path, "w") as bundle:
        for path in items:
            meta = path.lstat()
            rel = path.relative_to(source_dir).as_posix()
            if stat.S_ISLNK(meta.st_mode):
                raise ReleaseError(f"refusing symlink in zip: {rel}")
            if stat.S_ISDIR(meta.st_mode):
                continue
            if not stat.S_ISREG(meta.st_mode):
                raise ReleaseError(f"refusing special file in zip: {rel}")
            info = ZipInfo(rel, date_time=(1980, 1, 1, 0, 0, 0))
            info.create_system = 3
            mode = 0o755 if (meta.st_mode & 0o111) else 0o644
            info.external_attr = (stat.S_IFREG | mode) << 16
            bundle.writestr(info, path.read_bytes(), compress_type=ZIP_DEFLATED)
    return out_path


def file_entry(path, rel_name):
    path = Path(path)
    return {
        "file": rel_name,
        "sha256": sha256_file(path),
        "size": path.stat().st_size,
    }


def write_target_manifest(out_dir, *, target, version, artifact_file, app_file, component_files):
    out_dir = Path(out_dir)
    manifest = {
        "schema": 1,
        "target": target,
        "version": version,
        "channel": "release",
        "artifact": file_entry(out_dir / artifact_file, artifact_file),
        "app": file_entry(out_dir / app_file, app_file),
        "components": [file_entry(out_dir / rel, rel) for rel in sorted(component_files)],
    }
    target_path = out_dir / "target-manifest.json"
    target_path.write_text(json.dumps(manifest, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    return target_path
