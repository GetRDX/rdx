import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().with_name('app_bindings.py')
GIT_ENV = {'GIT_AUTHOR_NAME': 'test', 'GIT_AUTHOR_EMAIL': 'test@example.invalid',
           'GIT_COMMITTER_NAME': 'test', 'GIT_COMMITTER_EMAIL': 'test@example.invalid',
           'GIT_CONFIG_GLOBAL': os.devnull, 'GIT_CONFIG_SYSTEM': os.devnull}

FAKE_CARGO = r'''
import json
import os
import pathlib
import sys

arguments = sys.argv[1:]
package = arguments[arguments.index('-p') + 1]
profile = arguments[arguments.index('--profile') + 1]
root = pathlib.Path.cwd()
with open('calls.jsonl', 'a') as log:
    log.write(json.dumps({'tool': package, 'args': arguments,
                          'deployment': os.environ.get('MACOSX_DEPLOYMENT_TARGET'),
                          'target': os.environ.get('CARGO_TARGET_DIR')}) + '\n')
print(root / 'private-build-output', file=sys.stderr)
print('cargo-diagnostic-text', file=sys.stderr)
if os.environ.get('FAIL_STAGE') == package:
    sys.exit(3)
output = root / 'target' / ('debug' if profile == 'dev' else profile)
output.mkdir(parents=True, exist_ok=True)
if package == 'rdx-bindgen':
    shutil_source = root / 'fake_generator.py'
    generator = output / 'rdx-bindgen'
    generator.write_text(shutil_source.read_text())
    generator.chmod(0o755)
'''

FAKE_GENERATOR = r'''
import json
import os
import pathlib
import sys

arguments = sys.argv[1:]
with open('calls.jsonl', 'a') as log:
    log.write(json.dumps({'tool': 'generate', 'args': arguments}) + '\n')
print(pathlib.Path.cwd() / 'private-generator-output')
print('generator-diagnostic-text')
if os.environ.get('FAIL_STAGE') == 'generate':
    sys.exit(4)
output = pathlib.Path(arguments[arguments.index('--out-dir') + 1])
output.mkdir(parents=True, exist_ok=True)
if os.environ.get('EMPTY_GENERATION') != '1':
    for name in ('rdx_app.swift', 'rdx_appFFI.h', 'rdx_viewer_core.swift', 'rdx_viewer_coreFFI.h'):
        (output / name).write_text('// generated\n')
    (output / 'rdx_appFFI.modulemap').write_text('module rdx_appFFI {}\n')
    (output / 'rdx_viewer_coreFFI.modulemap').write_text('module rdx_viewer_coreFFI {}\n')
'''

FAKE_PRIVACY = r'''
import json
import os
import pathlib
import sys

with open('calls.jsonl', 'a') as log:
    log.write(json.dumps({'tool': 'privacy', 'args': sys.argv[1:]}) + '\n')
print(pathlib.Path.cwd() / 'private-privacy-output')
sys.exit(5 if os.environ.get('FAIL_STAGE') == 'privacy' else 0)
'''


def write_tool(path, source):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(f'#!{sys.executable}\n' + source)
    path.chmod(0o755)


class AppBindingsCase(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name).resolve()
        self.work, self.bin = self.root / 'work', self.root / 'bin'
        (self.work / 'scripts').mkdir(parents=True)
        self.script = self.work / 'scripts/app_bindings.py'
        if SCRIPT.exists():
            shutil.copy(SCRIPT, self.script)
        self.env = {**os.environ, **GIT_ENV, 'PATH': f'{self.bin}:{os.environ["PATH"]}',
                    'CARGO_TARGET_DIR': str(self.root / 'external-target')}
        self.git('init', '--quiet', '-b', 'main')
        (self.work / '.gitignore').write_text('target/\ncalls.jsonl\n')
        # The real file: generated bindings are linked in beside it and must stay out of the index.
        core = self.work / 'apps/macos/Sources/RDXCore'
        core.mkdir(parents=True)
        (core / '.gitignore').write_text('/rdx_viewer_core.swift\n/FFI/module.modulemap\n'
                                         '/FFI/rdx_viewer_coreFFI.h\n')
        self.git('add', '.gitignore', 'apps/macos/Sources/RDXCore/.gitignore')
        self.git('commit', '--quiet', '-m', 'test fixture')
        write_tool(self.bin / 'cargo', FAKE_CARGO)
        write_tool(self.work / 'fake_generator.py', FAKE_GENERATOR)
        write_tool(self.work / 'scripts/privacy_check.py', FAKE_PRIVACY)

    def git(self, *arguments):
        return subprocess.run(['git', *arguments], cwd=self.work, env=self.env,
                              capture_output=True, text=True, check=True).stdout

    def run_bindings(self, *arguments, env=None):
        return subprocess.run([sys.executable, str(self.script), *arguments], cwd=self.work,
                              env={**self.env, **(env or {})}, capture_output=True, text=True)

    def calls(self):
        log = self.work / 'calls.jsonl'
        return [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []

    def assert_relative_output(self, result):
        self.assertNotIn(str(self.root), result.stdout + result.stderr)


class Commands(AppBindingsCase):
    def test_dry_run_prints_profile_specific_locked_swift_pipeline_without_running_tools(self):
        for arguments, cargo_profile, directory in (((), 'dev', 'debug'),
                                                     (('--profile', 'release'), 'release', 'release'),
                                                     (('--profile', 'dev'), 'dev', 'debug'),
                                                     (('--profile', 'shipping'), 'shipping', 'shipping')):
            with self.subTest(profile=cargo_profile):
                result = self.run_bindings(*arguments, '--dry-run')
                self.assertEqual(result.returncode, 0, result.stderr)
                output = result.stdout
                self.assertIn('MACOSX_DEPLOYMENT_TARGET=14.0', output)
                self.assertIn('CARGO_TARGET_DIR=target', output)
                self.assertIn(f'cargo build --locked -p rdx-app --features bindings,agent-mcp --profile {cargo_profile}', output)
                self.assertIn(f'cargo build --locked -p rdx-bindgen --profile {cargo_profile}', output)
                self.assertIn(f'target/{directory}/rdx-bindgen generate --library target/{directory}/librdx_app.a '
                              '--language swift --out-dir target/bindings/swift', output)
                self.assertIn('scripts/privacy_check.py --tree target/bindings/swift', output)
                self.assertIn('git status --porcelain', output)
                self.assertIn('git ls-files -- apps/macos/Sources/RDXCore', output)
                self.assertEqual(self.calls(), [])
                self.assertFalse((self.work / 'target').exists())
                self.assert_relative_output(result)

    def test_generation_uses_repository_target_and_scans_output_before_success(self):
        result = self.run_bindings('--profile', 'release')
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = self.calls()
        self.assertEqual([call['tool'] for call in calls], ['rdx-app', 'rdx-bindgen', 'generate', 'privacy'])
        for call in calls[:2]:
            self.assertIn('--locked', call['args'])
            self.assertEqual(call['deployment'], '14.0')
            self.assertEqual(call['target'], 'target')
            self.assertEqual(call['args'][-2:], ['--profile', 'release'])
        self.assertEqual(calls[2]['args'], ['generate', '--library', 'target/release/librdx_app.a',
                                          '--language', 'swift', '--out-dir', 'target/bindings/swift'])
        self.assertEqual(calls[3]['args'], ['--tree', 'target/bindings/swift'])
        self.assertTrue((self.work / 'target/bindings/swift/rdx_app.swift').is_file())
        self.assert_relative_output(result)


class Refusals(AppBindingsCase):
    def test_failed_prerequisite_stops_the_pipeline_and_reports_only_relative_paths(self):
        for stage, expected in (('rdx-app', ['rdx-app']),
                                ('rdx-bindgen', ['rdx-app', 'rdx-bindgen']),
                                ('generate', ['rdx-app', 'rdx-bindgen', 'generate']),
                                ('privacy', ['rdx-app', 'rdx-bindgen', 'generate', 'privacy'])):
            with self.subTest(stage=stage):
                log = self.work / 'calls.jsonl'
                if log.exists():
                    log.unlink()
                result = self.run_bindings(env={'FAIL_STAGE': stage})
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual([call['tool'] for call in self.calls()], expected)
                self.assert_relative_output(result)

    def test_a_failed_build_or_generation_shows_its_own_output_without_absolute_paths(self):
        for stage, text in (('rdx-app', 'cargo-diagnostic-text'), ('rdx-bindgen', 'cargo-diagnostic-text'),
                            ('generate', 'generator-diagnostic-text')):
            with self.subTest(stage=stage):
                result = self.run_bindings(env={'FAIL_STAGE': stage})
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(text, result.stdout + result.stderr)
                self.assertIn('private-', result.stdout + result.stderr)
                self.assert_relative_output(result)

    def test_empty_generator_output_is_refused_before_privacy_or_success(self):
        for stale in (False, True):
            with self.subTest(stale=stale):
                log = self.work / 'calls.jsonl'
                if log.exists():
                    log.unlink()
                if stale:
                    output = self.work / 'target/bindings/swift'
                    output.mkdir(parents=True, exist_ok=True)
                    (output / 'rdx_app.swift').write_text('// stale\n')
                result = self.run_bindings(env={'EMPTY_GENERATION': '1'})
                self.assertNotEqual(result.returncode, 0)
                self.assertIn('Swift', result.stdout + result.stderr)
                self.assertEqual([call['tool'] for call in self.calls()], ['rdx-app', 'rdx-bindgen', 'generate'])
                self.assert_relative_output(result)

    def test_untracked_generated_files_are_refused_even_when_unrelated_files_are_untracked(self):
        (self.work / '.gitignore').write_text('calls.jsonl\n')
        result = self.run_bindings()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('generated', result.stdout + result.stderr)
        self.assert_relative_output(result)

    def test_indexed_generated_files_are_refused_when_dirty_or_clean(self):
        output = self.work / 'target/bindings/swift'
        output.mkdir(parents=True)
        swift = output / 'rdx_app.swift'
        for contents in ('// old\n', '// generated\n'):
            with self.subTest(contents=contents):
                swift.write_text(contents)
                self.git('add', '-f', 'target/bindings/swift/rdx_app.swift')
                self.git('commit', '--quiet', '--allow-empty', '-m', 'indexed generated fixture')
                result = self.run_bindings()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn('generated', result.stdout + result.stderr)
                self.assert_relative_output(result)

    def test_unreadable_git_status_is_refused(self):
        write_tool(self.bin / 'git', 'import sys\nsys.exit(6)\n')
        result = self.run_bindings()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('git', result.stdout + result.stderr)
        self.assert_relative_output(result)


class Staging(AppBindingsCase):
    def test_swift_generation_stages_package_links_and_preserves_conflicts(self):
        links = [
            ('apps/macos/Sources/RDXCore/rdx_viewer_core.swift',
             '../../../../target/bindings/swift/rdx_viewer_core.swift'),
            ('apps/macos/Sources/RDXCore/FFI/rdx_viewer_coreFFI.h',
             '../../../../../target/bindings/swift/rdx_viewer_coreFFI.h'),
            ('apps/macos/Sources/RDXCore/FFI/module.modulemap',
             '../../../../../target/bindings/swift/rdx_viewer_coreFFI.modulemap'),
        ]
        for _ in range(2):
            result = self.run_bindings()
            self.assertEqual(result.returncode, 0, result.stderr)
            for link, target in links:
                path = self.work / link
                self.assertEqual(os.readlink(path), target)
                self.assertTrue(path.is_file(), 'package link must resolve to generated output')

        source = self.work / links[0][0]
        source.unlink()
        source.write_text('preserve this source\n')
        result = self.run_bindings()
        self.assertNotEqual(result.returncode, 0, 'an existing source must be refused')
        self.assertIn('not a binding link', result.stderr)
        self.assertEqual(source.read_text(), 'preserve this source\n')
        self.assertFalse(source.is_symlink())
        self.assert_relative_output(result)


class Previous(AppBindingsCase):
    def bindings_directory(self):
        directory = self.work / 'target/bindings'
        (directory / 'swift').mkdir(parents=True)
        (directory / 'swift/rdx_app.swift').write_text('// older\n')
        earlier = directory / 'swift-previous-abcd1234'
        (earlier / 'swift').mkdir(parents=True)
        (earlier / 'swift/rdx_app.swift').write_text('// oldest\n')
        return directory

    def test_a_successful_run_removes_only_the_previous_output_directories(self):
        directory = self.bindings_directory()
        (directory / 'keep-me').mkdir()
        (directory / 'swift-previous').mkdir()
        (directory / 'swift-previous-file').write_text('not a directory\n')
        elsewhere = self.root / 'elsewhere'
        elsewhere.mkdir()
        (directory / 'swift-previous-link').symlink_to(elsewhere)
        result = self.run_bindings()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(sorted(path.name for path in directory.iterdir()),
                         ['keep-me', 'swift', 'swift-previous', 'swift-previous-file', 'swift-previous-link'])
        self.assertTrue(elsewhere.is_dir())

    def test_a_failed_run_removes_nothing(self):
        for stage in ('generate', 'privacy'):
            with self.subTest(stage=stage):
                directory = self.bindings_directory()
                result = self.run_bindings(env={'FAIL_STAGE': stage})
                self.assertNotEqual(result.returncode, 0)
                self.assertTrue((directory / 'swift-previous-abcd1234/swift/rdx_app.swift').is_file())
                self.assertEqual(len(list(directory.glob('swift-previous-*'))), 2)
                shutil.rmtree(directory)


class Tracked(AppBindingsCase):
    def test_a_tracked_file_among_the_linked_sources_is_refused_before_anything_is_built(self):
        for name in ('rdx_viewer_core.swift', 'FFI/rdx_viewer_coreFFI.h'):
            with self.subTest(name=name):
                path = self.work / 'apps/macos/Sources/RDXCore' / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text('// generated\n')
                self.git('add', '-f', str(path.relative_to(self.work)))
                self.git('commit', '--quiet', '-m', 'tracked generated fixture')
                try:
                    result = self.run_bindings()
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn('RDXCore', result.stdout + result.stderr)
                    self.assertEqual(self.calls(), [])
                    self.assert_relative_output(result)
                finally:
                    # The next case must find only its own tracked file.
                    self.git('reset', '--quiet', '--hard', 'HEAD~1')


if __name__ == '__main__':
    unittest.main()
