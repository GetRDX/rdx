import hashlib
import json
from pathlib import Path
import signal
import sys
import tarfile
import tempfile
import tomllib
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import verify_npm_preview
from verify_npm_preview import CLI_VERSION, NATIVE_FILES, NATIVE_NAME, ROOT, VERSION, WRAPPER_FILES, inspect_tarball, validate_packages, validate_receipt


class NpmPreviewTests(unittest.TestCase):
    def test_prebuilt_receipt_requires_truthful_relationship_and_exact_signature(self):
        with tempfile.TemporaryDirectory() as temporary:
            stage = Path(temporary).resolve() / 'npm-preview-fixture'
            native = stage / 'packages/rdx-darwin-arm64'
            wrapper = stage / 'packages/rdx'
            (native / 'bin').mkdir(parents=True)
            wrapper.mkdir()
            binary = native / 'bin/rdx'
            binary.write_bytes(b'signed fixture')
            binary.chmod(0o755)
            sha = hashlib.sha256(binary.read_bytes()).hexdigest()
            signature = {'kind': 'ad_hoc', 'cdhash': 'a' * 40, 'strictVerified': True}
            receipt = {'schemaVersion': 1, 'result': 'staged', 'source': {'treeSha256': 'b' * 64},
                       'commands': [], 'artifactsSha256': {},
                       'build': {'kind': 'signed_prebuilt', 'channel': 'development', 'profile': 'prebuilt',
                                 'target': 'aarch64-apple-darwin',
                                 'sourceRelationship': 'prebuilt_source_attribution_unverified',
                                 'prebuilt': {'sha256': sha, 'size': binary.stat().st_size,
                                              'cliVersion': CLI_VERSION, 'signature': signature}},
                       'packages': {'wrapper': str(wrapper), 'native': str(native)},
                       'binary': {'path': str(binary), 'sha256': sha, 'size': binary.stat().st_size,
                                  'cliVersion': CLI_VERSION}}
            def save():
                (stage / 'receipt.json').write_text(json.dumps(receipt))
            with mock.patch.object(verify_npm_preview, 'inspect_prebuilt_signature', return_value=signature):
                save()
                self.assertEqual(validate_receipt(stage)[0], receipt)
                receipt['build']['sourceRelationship'] = 'built_from_recorded_checkout'
                save()
                with self.assertRaisesRegex(RuntimeError, 'invalid_prebuilt_provenance'):
                    validate_receipt(stage)
                receipt['build']['sourceRelationship'] = 'prebuilt_source_attribution_unverified'
                receipt['build']['prebuilt']['sha256'] = '0' * 64
                save()
                with self.assertRaisesRegex(RuntimeError, 'prebuilt_provenance_mismatch'):
                    validate_receipt(stage)
            with mock.patch.object(verify_npm_preview, 'inspect_prebuilt_signature',
                                   return_value={**signature, 'cdhash': 'c' * 40}):
                receipt['build']['prebuilt']['sha256'] = sha
                save()
                with self.assertRaisesRegex(RuntimeError, 'prebuilt_provenance_mismatch'):
                    validate_receipt(stage)
            receipt['build'] = {'kind': 'cargo_source', 'channel': 'development', 'profile': 'release',
                                'target': 'aarch64-apple-darwin',
                                'sourceRelationship': 'built_from_recorded_checkout'}
            save()
            with mock.patch.object(verify_npm_preview, 'inspect_prebuilt_signature',
                                   side_effect=AssertionError('source builds do not inspect prebuilt signatures')):
                self.assertEqual(validate_receipt(stage)[0], receipt)

    def test_only_canonical_owned_evidence_is_accepted(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            evidence = root / '.codex/evidence'
            evidence.mkdir(parents=True)
            good = evidence / 'npm-preview-good'
            good.mkdir(mode=0o700)
            outside = root / 'npm-preview-outside'
            outside.mkdir(mode=0o700)
            with mock.patch.object(verify_npm_preview, 'project_codex', return_value=root / '.codex'):
                self.assertEqual(verify_npm_preview.owned_stage(good), good)
                with self.assertRaisesRegex(RuntimeError, 'stage_must_be_new_ignored_evidence'):
                    verify_npm_preview.owned_stage(outside)
                link = evidence / 'npm-preview-link'
                link.symlink_to(good)
                with self.assertRaisesRegex(RuntimeError, 'stage_path_must_not_be_symlinked'):
                    verify_npm_preview.owned_stage(link)

    def test_process_pin_stays_present_after_reparent_and_unknown_is_not_absent(self):
        pin = {"pid": 42, "ppid": 41, "uid": 501, "started": "fixture-start-identity--", "executable": "/fixture/node"}
        reparented = {**pin, "ppid": 1}
        with mock.patch.object(verify_npm_preview, "process_pin", return_value=reparented):
            self.assertEqual(verify_npm_preview.pin_state(pin), "present")
        with (mock.patch.object(verify_npm_preview, "process_pin", side_effect=RuntimeError("transient")),
              mock.patch.object(verify_npm_preview.os, "kill", return_value=None)):
            with self.assertRaisesRegex(RuntimeError, "owned_process_state_unknown"):
                verify_npm_preview.pin_state(pin)

    def test_success_path_does_not_recover_host(self):
        with mock.patch.object(verify_npm_preview, "recover_owned_host") as recover:
            verify_npm_preview.recover_after_failure(True, "a" * 64)
            recover.assert_not_called()

    def test_absence_wait_retries_unknown_process_observation(self):
        with (mock.patch.object(verify_npm_preview, "pin_state",
                                side_effect=[RuntimeError("owned_process_state_unknown"), "absent"]),
              mock.patch.object(verify_npm_preview.time, "sleep")):
            verify_npm_preview.wait_pin_absent({"pid": 42}, timeout=1)

    def stage(self, root):
        wrapper, native = root / "rdx", root / "rdx-darwin-arm64"
        (wrapper / "bin").mkdir(parents=True)
        (native / "bin").mkdir(parents=True)
        (wrapper / "bin/rdx.mjs").write_text("fixture")
        binary = native / "bin/rdx"
        binary.write_bytes(b"native fixture")
        binary.chmod(0o755)
        identity = {"size": binary.stat().st_size, "sha256": hashlib.sha256(binary.read_bytes()).hexdigest()}
        wrapper_package = {
            "name": "@getrdx/rdx", "version": VERSION, "private": True, "license": "MIT OR Apache-2.0",
            "type": "module", "bin": {"rdx": "bin/rdx.mjs"}, "files": ["bin/rdx.mjs", "native-manifest.json"],
            "engines": {"node": ">=22"}, "optionalDependencies": {NATIVE_NAME: VERSION},
        }
        native_package = {
            "name": NATIVE_NAME, "version": VERSION, "private": True, "license": "MIT OR Apache-2.0",
            "files": ["bin/rdx"], "os": ["darwin"], "cpu": ["arm64"],
        }
        manifest = {"schemaVersion": 1, "packageVersion": VERSION, "launcherOwnerProtocol": 1,
                    "targets": {"darwin-arm64": {"package": NATIVE_NAME, "packageVersion": VERSION,
                    "binary": "bin/rdx", **identity, "cliVersion": CLI_VERSION, "channel": "development"}}}
        (wrapper / "package.json").write_text(json.dumps(wrapper_package))
        (native / "package.json").write_text(json.dumps(native_package))
        (wrapper / "native-manifest.json").write_text(json.dumps(manifest))
        return wrapper, native, {"binary": {**identity, "cliVersion": CLI_VERSION}}

    def test_cli_version_matches_workspace_and_rejects_stale_version(self):
        expected = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
        self.assertEqual(CLI_VERSION, expected)
        with tempfile.TemporaryDirectory() as temporary:
            wrapper, native, receipt = self.stage(Path(temporary))
            manifest = json.loads((wrapper / "native-manifest.json").read_text())
            manifest["targets"]["darwin-arm64"]["cliVersion"] = "0.2.0-rc.1"
            (wrapper / "native-manifest.json").write_text(json.dumps(manifest))
            with self.assertRaisesRegex(RuntimeError, "native_manifest_identity_mismatch"):
                validate_packages(wrapper, native, receipt)

    def test_live_pty_dispose_ignores_process_lookup_error_on_term_and_kill(self):
        live = verify_npm_preview.LivePty.__new__(verify_npm_preview.LivePty)
        live.fd = None
        live.exit_code = 0
        pins = [{"pid": 1001}, {"pid": 1002}]
        signaled = []

        def fake_kill(pid, sig):
            signaled.append((pid, sig))
            raise ProcessLookupError

        wait_calls = {"1002": 0}

        def fake_wait(pin, _timeout, _live):
            if pin["pid"] == 1002 and wait_calls["1002"] == 0:
                wait_calls["1002"] += 1
                raise RuntimeError("owned_process_remained")

        with (mock.patch.object(verify_npm_preview, "pin_state", return_value="present"),
              mock.patch.object(verify_npm_preview, "wait_pin_absent", side_effect=fake_wait),
              mock.patch.object(verify_npm_preview.os, "kill", side_effect=fake_kill)):
            live.dispose(pins)
        self.assertEqual(signaled, [(1002, signal.SIGTERM), (1001, signal.SIGTERM), (1002, signal.SIGKILL)])

    def test_manifest_requires_exact_optional_native_version(self):
        with tempfile.TemporaryDirectory() as temporary:
            wrapper, native, receipt = self.stage(Path(temporary))
            validate_packages(wrapper, native, receipt)
            package = json.loads((wrapper / "package.json").read_text())
            package["optionalDependencies"][NATIVE_NAME] = "*"
            (wrapper / "package.json").write_text(json.dumps(package))
            with self.assertRaisesRegex(RuntimeError, "invalid_wrapper_package"):
                validate_packages(wrapper, native, receipt)

    def test_tarball_rejects_symlink_members_and_missing_files(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            source = root / "source"
            (source / "package/bin").mkdir(parents=True)
            (source / "package/package.json").write_text("{}")
            (source / "package/native-manifest.json").write_text("{}")
            (source / "package/bin/rdx.mjs").symlink_to("../package.json")
            archive = root / "wrapper.tgz"
            with tarfile.open(archive, "w:gz") as output:
                output.add(source / "package/package.json", arcname="package/package.json")
                output.add(source / "package/native-manifest.json", arcname="package/native-manifest.json")
                output.add(source / "package/bin/rdx.mjs", arcname="package/bin/rdx.mjs", recursive=False)
            with self.assertRaisesRegex(RuntimeError, "tarball_nonregular_member"):
                inspect_tarball(archive, WRAPPER_FILES, "package/bin/rdx.mjs", source)
            (source / "package/bin/rdx.mjs").unlink()
            (source / "package/bin/rdx.mjs").write_text("fixture")
            archive = root / "native.tgz"
            with tarfile.open(archive, "w:gz") as output:
                output.add(source / "package/package.json", arcname="package/package.json")
            with self.assertRaisesRegex(RuntimeError, "tarball_file_allowlist_mismatch"):
                inspect_tarball(archive, NATIVE_FILES, "package/bin/rdx", source)


if __name__ == "__main__":
    unittest.main()
