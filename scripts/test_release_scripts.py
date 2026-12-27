from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import sys
import tarfile
import tempfile
import unittest
from zipfile import ZipFile

SCRIPTS_DIR = Path(__file__).resolve().parent
RELEASE_DIR = SCRIPTS_DIR / "release"
for extra in (SCRIPTS_DIR, RELEASE_DIR):
    if str(extra) not in sys.path:
        sys.path.insert(0, str(extra))

import build_macos
import build_windows
import common
import publish_r2


class ReleaseCommonTests(unittest.TestCase):
    def test_version_and_tag_validation(self):
        version = common.workspace_version()
        common.verify_tag_matches_version(version, f"refs/tags/v{version}")
        common.verify_tag_matches_version(version, "refs/heads/main")
        with self.assertRaises(common.ReleaseError):
            common.verify_tag_matches_version(version, "refs/tags/v9.9.9")

    def test_base_url_and_team_id_validation(self):
        self.assertEqual(common.normalize_base_url(None), "https://dl.getrdx.io")
        self.assertEqual(common.normalize_base_url("https://dl.example.com/"), "https://dl.example.com")
        for bad in (
            "http://dl.example.com",
            "https://user:pass@dl.example.com",
            "https://dl.example.com?a=1",
            "https://dl.example.com#frag",
            "https://dl.example.com/with space",
        ):
            with self.assertRaises(common.ReleaseError):
                common.normalize_base_url(bad)

        self.assertEqual(common.require_team_id({"RDX_RELEASE_TEAM_ID": "ABCDE12345"}), "ABCDE12345")
        for bad_team in ("", "abcde12345", "SHORT123", "TOO_LONG_123"):
            with self.assertRaises(common.ReleaseError):
                common.require_team_id({"RDX_RELEASE_TEAM_ID": bad_team})

        remapped = common.build_remap_env(
            base_env={
                "RDX_WEB_GRANT_KEY": "",
                "RDX_UPDATE_BASE_URL": "   ",
                "RDX_RELEASE_RELAY": "relay.example.com",
            }
        )
        self.assertNotIn("RDX_WEB_GRANT_KEY", remapped)
        self.assertNotIn("RDX_UPDATE_BASE_URL", remapped)
        self.assertEqual(remapped["RDX_RELEASE_RELAY"], "relay.example.com")

    def test_archive_builders_and_test_marker_guard(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            binary = root / "rdx"
            binary.write_bytes(b"binary-bytes")

            tar_out = root / "rdx.tar.gz"
            common.write_single_binary_targz(binary, "rdx", tar_out)
            with tarfile.open(tar_out, "r:gz") as archive:
                members = archive.getmembers()
                self.assertEqual([m.name for m in members], ["rdx"])
                self.assertEqual(members[0].mode, 0o755)
                self.assertEqual(archive.extractfile(members[0]).read(), b"binary-bytes")

            zip_out = root / "rdx.zip"
            common.write_single_binary_zip(binary, "rdx.exe", zip_out)
            with ZipFile(zip_out) as bundle:
                self.assertEqual(bundle.namelist(), ["rdx.exe"])
                self.assertEqual(bundle.read("rdx.exe"), b"binary-bytes")

            app_dir = root / "app"
            (app_dir / "Components").mkdir(parents=True)
            (app_dir / "rdx-app-linux").write_bytes(b"app")
            (app_dir / "Components" / "archive-abc.tar.gz").write_bytes(b"comp")

            dir_tar = root / "app.tar.gz"
            common.write_dir_targz(app_dir, "RDX", dir_tar)
            with tarfile.open(dir_tar, "r:gz") as archive:
                names = archive.getnames()
                self.assertIn("RDX/rdx-app-linux", names)
                self.assertIn("RDX/Components/archive-abc.tar.gz", names)

            dir_zip = root / "app.zip"
            common.write_dir_zip(app_dir, dir_zip)
            with ZipFile(dir_zip) as bundle:
                self.assertEqual(sorted(bundle.namelist()), ["Components/archive-abc.tar.gz", "rdx-app-linux"])

            bad_bin = root / "bad-rdx"
            bad_bin.write_bytes(b"prefix-" + common.TEST_BUILD_MARKER + b"-suffix")
            with self.assertRaises(common.ReleaseError):
                common.assert_no_test_marker(bad_bin)

    def test_platform_pin_helpers(self):
        req = build_macos.developer_id_requirement("dev.panicisreal.rdx.host.release", "ABCDE12345")
        self.assertTrue(req.startswith('=identifier "dev.panicisreal.rdx.host.release"'))
        self.assertIn("anchor apple generic", req)
        self.assertIn('subject.OU] = "ABCDE12345"', req)

        with tempfile.TemporaryDirectory() as tmp:
            pins_path = Path(tmp) / "pins.json"
            digest = build_macos.write_pins_file(pins_path, [{"component": "host"}])
            self.assertEqual(digest, common.sha256_file(pins_path))
            doc = json.loads(pins_path.read_text(encoding="utf-8"))
            self.assertEqual(doc["schema_version"], 1)
            self.assertEqual(doc["channel"], "release")

        sha = "a" * 64
        catalog = build_windows.build_windows_host_catalog(
            {
                "version": "0.3.0",
                "hashes": {"archive": sha},
                "component": {"control_protocol": 4, "session_protocol": 4, "media_abi": 6},
                "package": {
                    "compressed_bytes": 1234,
                    "tree_sha256": "b" * 64,
                    "manifest_sha256": "c" * 64,
                    "host_sha256": "d" * 64,
                    "media_sha256": "e" * 64,
                    "startup_sha256": "f" * 64,
                },
            },
            "https://dl.example.com",
        )
        self.assertEqual(catalog["schema_version"], 2)
        self.assertEqual(catalog["url"], f"https://dl.example.com/components/archive-{sha}.tar.gz")
        self.assertEqual(catalog["startup_sha256"], "f" * 64)


class PublishR2Tests(unittest.TestCase):
    def _stage_all_targets(self, root, version):
        specs = {
            "macos-arm64": ("rdx-macos-arm64.tar.gz", "RDX-macos-arm64.zip"),
            "windows-x64": ("rdx-windows-x64.zip", "RDX-App-windows-x64.zip"),
            "linux-x64": ("rdx-linux-x64.tar.gz", "RDX-linux-x64.tar.gz"),
            "linux-arm64": ("rdx-linux-arm64.tar.gz", "RDX-linux-arm64.tar.gz"),
        }
        for target, (cli_name, app_name) in specs.items():
            tdir = root / f"release-{target}"
            (tdir / "components").mkdir(parents=True)
            (tdir / cli_name).write_bytes(f"cli-{target}".encode())
            (tdir / app_name).write_bytes(f"app-{target}".encode())
            comp_bytes = f"comp-{target}".encode()
            comp_sha = hashlib.sha256(comp_bytes).hexdigest()
            comp_rel = f"components/archive-{comp_sha}.tar.gz"
            (tdir / comp_rel).write_bytes(comp_bytes)
            common.write_target_manifest(
                tdir,
                target=target,
                version=version,
                artifact_file=cli_name,
                app_file=app_name,
                component_files=[comp_rel],
            )

    def _make_fake_signer(self, directory, expected_pub):
        script = directory / "fake-signer.py"
        script.write_text(
            "import hashlib, sys\n"
            "from pathlib import Path\n"
            "cmd = sys.argv[1]\n"
            "if cmd == 'public':\n"
            "    key = Path(sys.argv[3]).read_bytes()\n"
            "    print(hashlib.sha256(key).hexdigest())\n"
            "elif cmd == 'sign':\n"
            "    key = Path(sys.argv[3]).read_bytes()\n"
            "    data = Path(sys.argv[4]).read_bytes()\n"
            "    out = Path(sys.argv[6])\n"
            "    sig = hashlib.sha256(key + data).hexdigest() * 2\n"
            "    out.write_text(sig + '\\n')\n"
            "elif cmd == 'verify':\n"
            "    pub = Path(sys.argv[3]).read_text().strip()\n"
            "    sig = Path(sys.argv[5]).read_text().strip()\n"
            f"    if pub != {expected_pub!r} or len(sig) != 128:\n"
            "        sys.exit(1)\n",
            encoding="utf-8",
        )
        wrapper = directory / "fake-signer.sh"
        wrapper.write_text(f"#!/usr/bin/env bash\nexec {sys.executable} {script} \"$@\"\n", encoding="utf-8")
        os.chmod(wrapper, 0o755)
        return wrapper

    def test_sigv4_headers_format(self):
        headers = publish_r2.sigv4_headers(
            method="PUT",
            host="0123456789abcdef0123456789abcdef.r2.cloudflarestorage.com",
            uri_path="/rdx-releases/latest.json",
            payload_sha256="a" * 64,
            content_length=42,
            content_type="application/json",
            cache_control=publish_r2.LATEST_CACHE_CONTROL,
            access_key="SYNTHETICACCESSKEY",
            secret_key="SYNTHETICSECRETKEY",
            now=datetime(2026, 1, 2, 3, 4, 5, tzinfo=timezone.utc),
        )
        self.assertEqual(headers["x-amz-date"], "20260102T030405Z")
        self.assertEqual(headers["x-amz-content-sha256"], "a" * 64)
        self.assertEqual(headers["Cache-Control"], publish_r2.LATEST_CACHE_CONTROL)
        self.assertIn(
            "AWS4-HMAC-SHA256 Credential=SYNTHETICACCESSKEY/20260102/auto/s3/aws4_request, "
            "SignedHeaders=cache-control;content-length;content-type;host;x-amz-content-sha256;x-amz-date, "
            "Signature=",
            headers["Authorization"],
        )

    def test_collect_release_plan_requires_all_targets_and_valid_digests(self):
        version = common.workspace_version()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self._stage_all_targets(root, version)
            plan = publish_r2.collect_release_plan(root, version)
            self.assertEqual(plan["manifest"]["schema"], 1)
            self.assertEqual(plan["manifest"]["channel"], "release")
            self.assertEqual(plan["manifest"]["version"], version)
            self.assertNotIn("revision", plan["manifest"])
            self.assertNotIn("committed", plan["manifest"])
            self.assertEqual(sorted(plan["manifest"]["artifacts"]), sorted(publish_r2.REQUIRED_TARGETS))
            self.assertEqual(sorted(plan["manifest"]["apps"]), sorted(publish_r2.REQUIRED_TARGETS))
            self.assertEqual(len(plan["component_uploads"]), 4)

            (root / "release-linux-x64" / "rdx-linux-x64.tar.gz").write_bytes(b"tampered")
            with self.assertRaises(common.ReleaseError):
                publish_r2.collect_release_plan(root, version)

    def test_publish_verifies_key_and_uploads_latest_last(self):
        import base64

        version = common.workspace_version()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            staged = root / "staged"
            staged.mkdir()
            self._stage_all_targets(staged, version)
            key_bytes = b"\x30\x53\x02\x01\x01\xe9\xffsynthetic-pkcs8-key-bytes"
            expected_pub = hashlib.sha256(key_bytes).hexdigest()
            pub_file = root / "release.pub"
            pub_file.write_text(expected_pub + "\n", encoding="utf-8")
            signer = self._make_fake_signer(root, expected_pub)

            uploaded = []

            def fake_uploader(**kwargs):
                uploaded.append((kwargs["key"], kwargs["cache_control"], kwargs["payload_sha256"]))

            env_keys = (
                "R2_ACCOUNT_ID",
                "R2_BUCKET",
                "R2_ACCESS_KEY_ID",
                "R2_SECRET_ACCESS_KEY",
                "RDX_UPDATE_SIGNING_KEY",
            )
            old_env = {k: os.environ.get(k) for k in env_keys}
            os.environ["R2_ACCOUNT_ID"] = "0123456789abcdef0123456789abcdef"
            os.environ["R2_BUCKET"] = "rdx-release-test"
            os.environ["R2_ACCESS_KEY_ID"] = "SYNTHETICACCESSKEY"
            os.environ["R2_SECRET_ACCESS_KEY"] = "SYNTHETICSECRETKEY"
            os.environ["RDX_UPDATE_SIGNING_KEY"] = base64.b64encode(key_bytes).decode("ascii")
            try:
                out_dir = root / "out"
                publish_r2.publish(
                    staged_dir=staged,
                    out_dir=out_dir,
                    dry_run=False,
                    signer_path=signer,
                    public_key_path=pub_file,
                    uploader=fake_uploader,
                )
                keys = [item[0] for item in uploaded]
                self.assertEqual(keys[-3:], [f"v{version}/manifest.json", f"v{version}/manifest.json.sig", "latest.json"])
                self.assertTrue(all(k.startswith("components/") for k in keys[:4]))
                self.assertEqual(uploaded[-1][1], publish_r2.LATEST_CACHE_CONTROL)
                self.assertTrue(all(item[1] == publish_r2.IMMUTABLE_CACHE_CONTROL for item in uploaded[:-1]))
                self.assertTrue((out_dir / "manifest.json").is_file())
                self.assertTrue((out_dir / "manifest.json.sig").is_file())

                uploaded.clear()
                os.environ["RDX_UPDATE_SIGNING_KEY"] = base64.b64encode(b"different-key").decode("ascii")
                with self.assertRaises(common.ReleaseError):
                    publish_r2.publish(
                        staged_dir=staged,
                        dry_run=False,
                        signer_path=signer,
                        public_key_path=pub_file,
                        uploader=fake_uploader,
                    )
                self.assertEqual(uploaded, [])
            finally:
                for k, v in old_env.items():
                    if v is None:
                        os.environ.pop(k, None)
                    else:
                        os.environ[k] = v


if __name__ == "__main__":
    unittest.main()
