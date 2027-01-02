import base64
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
import publish_github


class ReleaseCommonTests(unittest.TestCase):
    def test_version_and_tag_validation(self):
        version = common.workspace_version()
        common.verify_tag_matches_version(version, f"refs/tags/v{version}")
        common.verify_tag_matches_version(version, "refs/heads/main")
        with self.assertRaises(common.ReleaseError):
            common.verify_tag_matches_version(version, "refs/tags/v9.9.9")

    def test_base_url_and_team_id_validation(self):
        self.assertEqual(common.normalize_base_url(None), "https://github.com/GetRDX/rdx/releases")
        self.assertEqual(
            common.default_release_base_url({"GITHUB_REPOSITORY": "example-org/rdx"}),
            "https://github.com/example-org/rdx/releases",
        )
        self.assertEqual(common.default_release_base_url({}), "https://github.com/GetRDX/rdx/releases")
        self.assertEqual(common.normalize_base_url("https://dl.example.com/"), "https://dl.example.com")
        self.assertTrue(common.is_github_releases_base("https://github.com/GetRDX/rdx/releases"))
        self.assertFalse(common.is_github_releases_base("https://dl.example.com"))
        sha = "a" * 64
        self.assertEqual(
            common.component_archive_url("https://github.com/GetRDX/rdx/releases", "0.3.0", sha),
            f"https://github.com/GetRDX/rdx/releases/download/v0.3.0/update-component-{sha}.tar.gz",
        )
        self.assertEqual(
            common.component_archive_url("https://dl.example.com", "0.3.0", sha),
            f"https://dl.example.com/components/archive-{sha}.tar.gz",
        )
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
        report = {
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
        }
        gh_catalog = build_windows.build_windows_host_catalog(report, "https://github.com/GetRDX/rdx/releases")
        self.assertEqual(gh_catalog["schema_version"], 2)
        self.assertEqual(
            gh_catalog["url"],
            f"https://github.com/GetRDX/rdx/releases/download/v0.3.0/update-component-{sha}.tar.gz",
        )
        self.assertEqual(gh_catalog["startup_sha256"], "f" * 64)

        custom_catalog = build_windows.build_windows_host_catalog(report, "https://dl.example.com")
        self.assertEqual(custom_catalog["url"], f"https://dl.example.com/components/archive-{sha}.tar.gz")

    def test_windows_variant_target_dirs_are_isolated(self):
        with tempfile.TemporaryDirectory() as tmp:
            custom_target = Path(tmp) / "cargo-target"
            base_env = common.build_remap_env(
                base_env={"CARGO_TARGET_DIR": str(custom_target)},
                msvc_trim=True,
            )
            variants = build_windows.build_variant_envs(base_env)
            dynamic_env, dynamic_dir = variants["dynamic"]
            crt_env, crt_dir = variants["crt_static"]
            interface_env, interface_dir = variants["interface"]

            self.assertEqual(dynamic_dir, custom_target.resolve())
            self.assertEqual(crt_dir, custom_target.resolve() / "crt-static")
            self.assertEqual(interface_dir, custom_target.resolve() / "interface-release")
            self.assertEqual(len({dynamic_dir, crt_dir, interface_dir}), 3)

            self.assertEqual(dynamic_env["CARGO_TARGET_DIR"], str(dynamic_dir))
            self.assertEqual(crt_env["CARGO_TARGET_DIR"], str(crt_dir))
            self.assertEqual(interface_env["CARGO_TARGET_DIR"], str(interface_dir))

            self.assertNotIn("+crt-static", dynamic_env.get("CARGO_ENCODED_RUSTFLAGS", ""))
            self.assertIn("+crt-static", crt_env.get("CARGO_ENCODED_RUSTFLAGS", ""))
            self.assertIn("+crt-static", interface_env.get("CARGO_ENCODED_RUSTFLAGS", ""))
            self.assertEqual(
                crt_env["CARGO_ENCODED_RUSTFLAGS"],
                interface_env["CARGO_ENCODED_RUSTFLAGS"],
            )


class PublishGithubTests(unittest.TestCase):
    def _stage_all_targets(self, root, version, *, linux_app_prefix="RDX-App-linux"):
        specs = {
            "macos-arm64": ("rdx-macos-arm64.tar.gz", "RDX-macos-arm64.zip"),
            "windows-x64": ("rdx-windows-x64.zip", "RDX-App-windows-x64.zip"),
            "linux-x64": ("rdx-linux-x64.tar.gz", f"{linux_app_prefix}-x64.tar.gz"),
            "linux-arm64": ("rdx-linux-arm64.tar.gz", f"{linux_app_prefix}-arm64.tar.gz"),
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

    def test_collect_release_plan_requires_all_targets_valid_digests_and_unique_names(self):
        version = common.workspace_version()
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self._stage_all_targets(root, version)
            plan = publish_github.collect_release_plan(root, version)
            self.assertEqual(plan["manifest"]["schema"], 1)
            self.assertEqual(plan["manifest"]["channel"], "release")
            self.assertEqual(plan["manifest"]["version"], version)
            self.assertNotIn("revision", plan["manifest"])
            self.assertNotIn("committed", plan["manifest"])
            self.assertEqual(sorted(plan["manifest"]["artifacts"]), sorted(publish_github.REQUIRED_TARGETS))
            self.assertEqual(sorted(plan["manifest"]["apps"]), sorted(publish_github.REQUIRED_TARGETS))
            self.assertEqual(
                plan["manifest"]["artifacts"]["macos-arm64"]["url"],
                f"download/v{version}/rdx-macos-arm64.tar.gz",
            )
            self.assertEqual(
                plan["manifest"]["apps"]["linux-x64"]["url"],
                f"download/v{version}/RDX-App-linux-x64.tar.gz",
            )
            self.assertEqual(len(plan["component_uploads"]), 4)
            self.assertTrue(all(name.startswith("update-component-") for name in plan["component_uploads"]))

            (root / "release-linux-x64" / "rdx-linux-x64.tar.gz").write_bytes(b"tampered")
            with self.assertRaises(common.ReleaseError):
                publish_github.collect_release_plan(root, version)

        with tempfile.TemporaryDirectory() as tmp:
            colliding = Path(tmp)
            self._stage_all_targets(colliding, version, linux_app_prefix="RDX-linux")
            with self.assertRaises(common.ReleaseError):
                publish_github.collect_release_plan(colliding, version)

    def test_publish_creates_draft_uploads_assets_and_publishes_atomically(self):
        version = common.workspace_version()
        tag = f"v{version}"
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

            events = []
            existing_releases = []

            def fake_api(*, method, path, token, payload=None, attempts=4):
                events.append((method, path, payload))
                if method == "POST" and path.endswith("/releases/generate-notes"):
                    return {"body": "## What's Changed\n* Example change"}
                if method == "GET" and path.endswith("/releases?per_page=100&page=1"):
                    return list(existing_releases)
                if method == "POST" and path.endswith("/releases"):
                    return {"id": 42, "tag_name": payload["tag_name"], "draft": True}
                if method == "GET" and path.endswith("/releases/99/assets?per_page=100"):
                    return [{"id": 7, "name": "manifest.json"}]
                if method == "DELETE":
                    return None
                if method == "PATCH":
                    return {"id": 42, "draft": False}
                raise AssertionError(f"unexpected API call: {method} {path}")

            def fake_uploader(*, repo, release_id, asset_name, file_path, token, api_request, attempts=4):
                events.append(("UPLOAD", release_id, asset_name))
                return {"name": asset_name}

            env_keys = ("GITHUB_REPOSITORY", "GITHUB_TOKEN", "RDX_UPDATE_SIGNING_KEY")
            old_env = {k: os.environ.get(k) for k in env_keys}
            os.environ["GITHUB_REPOSITORY"] = "GetRDX/rdx"
            os.environ["GITHUB_TOKEN"] = "synthetic-github-token"
            os.environ["RDX_UPDATE_SIGNING_KEY"] = base64.b64encode(key_bytes).decode("ascii")
            try:
                out_dir = root / "out"
                publish_github.publish(
                    staged_dir=staged,
                    out_dir=out_dir,
                    dry_run=False,
                    signer_path=signer,
                    public_key_path=pub_file,
                    api_request=fake_api,
                    asset_uploader=fake_uploader,
                )
                self.assertEqual(events[0][0], "POST")
                self.assertTrue(events[0][1].endswith("/releases/generate-notes"))
                self.assertEqual(events[1], ("GET", "/repos/GetRDX/rdx/releases?per_page=100&page=1", None))
                self.assertEqual(events[2][0], "POST")
                self.assertTrue(events[2][2]["draft"])
                self.assertEqual(events[2][2]["tag_name"], tag)
                self.assertIn("## Downloads", events[2][2]["body"])
                self.assertIn("RDX-macos-arm64.zip", events[2][2]["body"])
                self.assertIn("RDX-App-windows-x64.zip", events[2][2]["body"])
                self.assertIn("RDX-App-linux-x64.tar.gz", events[2][2]["body"])
                self.assertIn("update-component-*.tar.gz", events[2][2]["body"])
                self.assertIn("## What's Changed", events[2][2]["body"])
                uploaded_names = [e[2] for e in events if e[0] == "UPLOAD"]
                self.assertTrue(any(name.startswith("update-component-") for name in uploaded_names))
                self.assertIn("manifest.json", uploaded_names)
                self.assertIn("manifest.json.sig", uploaded_names)
                self.assertIn("latest.json", uploaded_names)
                self.assertIn("SHA256SUMS", uploaded_names)
                self.assertIn("RDX-App-linux-x64.tar.gz", uploaded_names)
                self.assertEqual(events[-1][0], "PATCH")
                self.assertEqual(events[-1][1], "/repos/GetRDX/rdx/releases/42")
                self.assertFalse(events[-1][2]["draft"])
                self.assertTrue((out_dir / "manifest.json").is_file())
                self.assertTrue((out_dir / "manifest.json.sig").is_file())
                self.assertTrue((out_dir / "SHA256SUMS").is_file())

                events.clear()
                existing_releases[:] = [{"id": 99, "tag_name": tag, "draft": True}]
                publish_github.publish(
                    staged_dir=staged,
                    dry_run=False,
                    signer_path=signer,
                    public_key_path=pub_file,
                    api_request=fake_api,
                    asset_uploader=fake_uploader,
                )
                self.assertIn(("DELETE", "/repos/GetRDX/rdx/releases/assets/7", None), events)
                self.assertEqual(events[-1][1], "/repos/GetRDX/rdx/releases/99")

                events.clear()
                existing_releases[:] = [{"id": 100, "tag_name": tag, "draft": False}]
                with self.assertRaises(common.ReleaseError):
                    publish_github.publish(
                        staged_dir=staged,
                        dry_run=False,
                        signer_path=signer,
                        public_key_path=pub_file,
                        api_request=fake_api,
                        asset_uploader=fake_uploader,
                    )
                self.assertFalse(any(e[0] in ("UPLOAD", "PATCH") for e in events))
                self.assertFalse(any(e[0] == "POST" and e[1].endswith("/releases") for e in events))

                events.clear()
                existing_releases.clear()
                os.environ["RDX_UPDATE_SIGNING_KEY"] = base64.b64encode(b"different-key").decode("ascii")
                with self.assertRaises(common.ReleaseError):
                    publish_github.publish(
                        staged_dir=staged,
                        dry_run=False,
                        signer_path=signer,
                        public_key_path=pub_file,
                        api_request=fake_api,
                        asset_uploader=fake_uploader,
                    )
                self.assertEqual(events, [])
            finally:
                for k, v in old_env.items():
                    if v is None:
                        os.environ.pop(k, None)
                    else:
                        os.environ[k] = v


if __name__ == "__main__":
    unittest.main()
