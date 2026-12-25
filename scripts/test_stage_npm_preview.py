import json
from pathlib import Path
import struct
import subprocess
import tempfile
import tomllib
import unittest
from unittest import mock

import stage_npm_preview
from stage_npm_preview import CLI_VERSION, MAX_BINARY, ROOT, VERSION, validate_binary, workspace_version


class PreviewStageTests(unittest.TestCase):
    @unittest.skipUnless((ROOT / ".codex").is_dir(), "private .codex directory excluded from public export")
    def test_worktree_uses_canonical_project_codex(self):
        codex = stage_npm_preview.project_codex()
        self.assertTrue((codex.parent / '.git').is_dir())
        if (ROOT / '.git').is_file():
            self.assertNotEqual(codex, ROOT / '.codex')

    def test_stage_rejects_other_evidence_roots_before_creation(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary).resolve()
            codex = root / '.codex'
            (codex / 'evidence').mkdir(parents=True)
            output = root / 'npm-preview-not-project'
            with (mock.patch.object(stage_npm_preview, 'project_codex', return_value=codex),
                  mock.patch.object(stage_npm_preview.Path, 'cwd', return_value=codex),
                  mock.patch.object(stage_npm_preview.sys, 'platform', 'darwin'),
                  mock.patch.object(stage_npm_preview.platform, 'machine', return_value='arm64')):
                with self.assertRaisesRegex(RuntimeError, 'output_must_be_new_codex_evidence'):
                    stage_npm_preview.stage(output)
            self.assertFalse(output.exists())

    def test_prebuilt_signature_records_ad_hoc_or_development_and_rejects_other_channels(self):
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / 'owned-cli'
            path.write_bytes(b'fixture')
            good = subprocess.CompletedProcess([], 0, b'', b'')
            details = subprocess.CompletedProcess([], 0, b'',
                b'Identifier=dev.panicisreal.rdx\nAuthority=Apple Development: fixture\n'
                b'CDHash=abcdef0123456789abcdef0123456789abcdef01\n')
            with mock.patch.object(stage_npm_preview.subprocess, 'run', side_effect=[good, details]):
                signature = stage_npm_preview.inspect_prebuilt_signature(path)
            self.assertEqual(signature, {'kind': 'apple_development',
                                         'cdhash': 'abcdef0123456789abcdef0123456789abcdef01',
                                         'strictVerified': True})
            adhoc = subprocess.CompletedProcess([], 0, b'',
                b'Signature=adhoc\nCDHash=abcdef0123456789abcdef0123456789abcdef01\n')
            with mock.patch.object(stage_npm_preview.subprocess, 'run', side_effect=[good, adhoc]):
                self.assertEqual(stage_npm_preview.inspect_prebuilt_signature(path)['kind'], 'ad_hoc')
            other = subprocess.CompletedProcess([], 0, b'',
                b'Authority=Developer ID Application: fixture\nCDHash=abcdef0123456789abcdef0123456789abcdef01\n')
            with mock.patch.object(stage_npm_preview.subprocess, 'run', side_effect=[good, other]):
                with self.assertRaisesRegex(RuntimeError, 'prebuilt_cli_signature_unrecognized'):
                    stage_npm_preview.inspect_prebuilt_signature(path)
            invalid = subprocess.CompletedProcess([], 1, b'', b'invalid')
            with mock.patch.object(stage_npm_preview.subprocess, 'run', return_value=invalid):
                with self.assertRaisesRegex(RuntimeError, 'prebuilt_cli_signature_invalid'):
                    stage_npm_preview.inspect_prebuilt_signature(path)

    def test_cli_version_tracks_workspace_cargo_toml(self):
        expected = tomllib.loads((ROOT / 'Cargo.toml').read_text())['workspace']['package']['version']
        self.assertEqual(CLI_VERSION, expected)
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            (root / 'Cargo.toml').write_text('[workspace.package]\nversion = "1.2.3-rc.4"\n')
            self.assertEqual(workspace_version(root), '1.2.3-rc.4')
            (root / 'Cargo.toml').write_text('[workspace.package]\nversion = "not-semver"\n')
            with self.assertRaisesRegex(RuntimeError, 'preview_cli_version_invalid'):
                workspace_version(root)

    def test_source_package_is_private_and_only_lists_runtime_files(self):
        value = json.loads((ROOT / 'npm/rdx/package.json').read_text())
        self.assertEqual(value['version'], VERSION)
        self.assertIs(value['private'], True)
        self.assertEqual(value['files'], ['bin/rdx.mjs', 'native-manifest.json'])
        self.assertEqual(value['optionalDependencies'], {'@getrdx/rdx-darwin-arm64': VERSION})
        self.assertFalse({'scripts', 'author', 'contributors', 'repository'} & value.keys())

    def test_only_bounded_executable_regular_arm64_macho_is_stageable(self):
        with tempfile.TemporaryDirectory(prefix='rdx-stage-test-') as directory:
            path = Path(directory) / 'synthetic'
            header = struct.pack('<III', 0xfeedfacf, 0x0100000c, 0) + bytes(20)
            path.write_bytes(header)
            path.chmod(0o755)
            result = validate_binary(path)
            self.assertEqual(result['cliVersion'], CLI_VERSION)
            self.assertEqual(result['size'], 32)
            self.assertEqual(len(result['sha256']), 64)
            link = Path(directory) / 'link'
            link.symlink_to(path)
            with self.assertRaisesRegex(RuntimeError, 'unsafe_native_binary'):
                validate_binary(link)
            path.chmod(0o644)
            with self.assertRaisesRegex(RuntimeError, 'unsafe_native_binary'):
                validate_binary(path)
            path.chmod(0o755)
            path.write_bytes(b'not a native executable')
            with self.assertRaisesRegex(RuntimeError, 'expected_thin_arm64_macho'):
                validate_binary(path)
            with path.open('wb') as output:
                output.truncate(MAX_BINARY + 1)
            with self.assertRaisesRegex(RuntimeError, 'unsafe_native_binary'):
                validate_binary(path)


if __name__ == '__main__':
    unittest.main()
