"""scripts/interface_vendor.py against fixture trees built here: the tree hash, the offline `check` that ties the
vendored copies to the manifest, the interface's lock and its patch table, and `verify-upstream` that compares
them with the published .crate files. Nothing here reads the network or the real ~/.cargo."""

import contextlib
import hashlib
import io
import json
import os
import shutil
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import interface_vendor  # noqa: E402

CRATE_FILES = {
    'Cargo.toml': b'[package]\nname = "x"\n',
    'src/lib.rs': b'pub fn a() {}\n',
    'assets/big.gif': b'GIF89a-not-really',
}
REGISTRY = 'registry+https://github.com/rust-lang/crates.io-index'


def reference_tree_hash(files):
    digest = hashlib.sha256()
    for relative in sorted(files, key=lambda r: r.encode()):
        digest.update(relative.encode() + b'\0' + hashlib.sha256(files[relative]).hexdigest().encode() + b'\n')
    return digest.hexdigest()


def crate_archive(name, version, files, extra_members=()):
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode='w:gz') as archive:
        for relative, content in files.items():
            info = tarfile.TarInfo(f'{name}-{version}/{relative}')
            info.size = len(content)
            archive.addfile(info, io.BytesIO(content))
        for info in extra_members:
            archive.addfile(info, io.BytesIO(b'x' * info.size))
    return buffer.getvalue()


def toml_value(value):
    return json.dumps(value)


class Fixture:
    """A repository root holding vendor/, apps/interface/ and a Cargo home with the published crates."""

    def __init__(self, base):
        self.root = Path(base) / 'repo'
        self.cargo_home = Path(base) / 'cargo-home'
        self.crates = []
        self.lock_packages = []
        self.patch = {}
        self.must_vendor = ['gpui-pre', 'gpui-pre-*']
        self.add_crate('gpui-pre', '0.3.11')
        self.add_crate('accesskit', '0.21.0', family='accesskit')
        self.lock_packages.append({'name': 'serde', 'version': '1.0.0', 'source': REGISTRY})
        self.patch['opaque-ke'] = '../../vendor/opaque-ke'

    def add_crate(self, name, version, family='gpui', published=None, vendored=None, **declared):
        published = CRATE_FILES if published is None else published
        vendored = published if vendored is None else vendored
        archive = crate_archive(name, version, published)
        cache = self.cargo_home / 'registry' / 'cache' / 'index.crates.io-test'
        cache.mkdir(parents=True, exist_ok=True)
        (cache / f'{name}-{version}.crate').write_bytes(archive)
        path = f'{family}/{name}-{version}'
        shutil.rmtree(self.root / 'vendor' / path, ignore_errors=True)
        self.write_files(self.root / 'vendor' / path, vendored)
        self.crates.append({'name': name, 'version': version, 'path': path,
                            'crate_sha256': hashlib.sha256(archive).hexdigest(),
                            'tree_sha256': reference_tree_hash(vendored), **declared})
        self.lock_packages.append({'name': name, 'version': version})
        self.patch[name] = f'../../vendor/{path}'

    @staticmethod
    def write_files(folder, files):
        for relative, content in files.items():
            target = folder / relative
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(content)

    def entry(self, name):
        return next(crate for crate in self.crates if crate['name'] == name)

    def folder(self, name):
        return self.root / 'vendor' / self.entry(name)['path']

    def cached_crate(self, name):
        entry = self.entry(name)
        return next(self.cargo_home.glob(f'registry/cache/*/{name}-{entry["version"]}.crate'))

    def write(self):
        vendor = self.root / 'vendor'
        interface = self.root / 'apps' / 'interface'
        interface.mkdir(parents=True, exist_ok=True)
        lines = ['# fixture', f'must_vendor = {toml_value(self.must_vendor)}']
        for crate in self.crates:
            lines.append('\n[[crate]]')
            lines.extend(f'{key} = {toml_value(value)}' for key, value in crate.items())
        (vendor / 'interface-crates.toml').write_text('\n'.join(lines) + '\n')
        lock = ['version = 4']
        for package in self.lock_packages:
            lock.append('\n[[package]]')
            lock.extend(f'{key} = {toml_value(value)}' for key, value in package.items())
        (interface / 'Cargo.lock').write_text('\n'.join(lock) + '\n')
        patch = ['[package]', 'name = "interface"', '\n[patch.crates-io]']
        patch.extend(f'{name} = {{ path = {toml_value(path)} }}' for name, path in self.patch.items())
        (interface / 'Cargo.toml').write_text('\n'.join(patch) + '\n')
        return self


def run(*args):
    out, err = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        code = interface_vendor.main(list(args))
    return code, out.getvalue(), err.getvalue()


class TempCase(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.tmp = Path(directory.name)
        self.counter = 0

    def fixture(self):
        self.counter += 1
        return Fixture(self.tmp / f'case{self.counter}')


class TreeHashTests(TempCase):
    def make(self, files):
        folder = self.tmp / f'tree{self.counter}'
        self.counter += 1
        Fixture.write_files(folder, files)
        return folder

    def test_it_matches_the_documented_definition_whatever_order_the_files_were_made_in(self):
        files = {'b/z.rs': b'1', 'a.rs': b'2', 'b/a.rs': b'3'}
        first = self.make(files)
        second = self.make(dict(reversed(files.items())))
        expected = reference_tree_hash(files)
        self.assertEqual((interface_vendor.tree_hash(first), interface_vendor.tree_hash(second)),
                         (expected, expected))

    def test_paths_sort_by_utf8_bytes_not_by_directory_nesting(self):
        files = {'a/b': b'1', 'a.b': b'2', 'a-b': b'3', 'é': b'4'}
        self.assertEqual(interface_vendor.tree_hash(self.make(files)), reference_tree_hash(files))

    def test_one_changed_byte_a_new_file_and_a_rename_each_change_it(self):
        base = {'a.rs': b'one', 'b.rs': b'two'}
        variants = {'byte': {'a.rs': b'onE', 'b.rs': b'two'},
                    'new file': {**base, 'c.rs': b''},
                    'rename': {'a.rs': b'one', 'c.rs': b'two'}}
        original = interface_vendor.tree_hash(self.make(base))
        for label, files in variants.items():
            self.assertNotEqual(interface_vendor.tree_hash(self.make(files)), original, label)

    def test_a_symlink_to_a_file_or_a_folder_is_refused_not_followed(self):
        for target_is_dir in (False, True):
            folder = self.make({'a.rs': b'1'})
            target = self.tmp / f'outside{self.counter}'
            self.counter += 1
            target.mkdir() if target_is_dir else target.write_bytes(b'x')
            os.symlink(target, folder / 'sneaky')
            with self.assertRaisesRegex(interface_vendor.VendorError, 'sneaky: symbolic link'):
                interface_vendor.tree_hash(folder)

    def test_the_hash_command_prints_the_hash(self):
        files = {'a.rs': b'1'}
        code, out, _ = run('hash', str(self.make(files)))
        self.assertEqual((code, out), (0, reference_tree_hash(files) + '\n'))


class CheckTests(TempCase):
    def check(self, fixture):
        return run('check', '--root', str(fixture.root))

    def assertFails(self, fixture, *needles):
        code, out, err = self.check(fixture)
        self.assertEqual(code, 1, out + err)
        for needle in needles:
            self.assertIn(needle, err)
        return err

    def test_a_consistent_tree_passes_and_says_how_many_crates_declare_changes(self):
        fixture = self.fixture()
        fixture.entry('accesskit')['changed'] = ['Cargo.toml']
        code, out, err = self.check(fixture.write())
        self.assertEqual((code, err), (0, ''))
        self.assertEqual(out, 'interface vendor: 2 crates, 1 with declared changes\n')

    def test_an_edited_file_fails_with_the_crate_named(self):
        fixture = self.fixture().write()
        (fixture.folder('gpui-pre') / 'src/lib.rs').write_bytes(b'pub fn sneaky() {}\n')
        self.assertFails(fixture, 'gpui-pre 0.3.11', 'tree hash')

    def test_a_symlink_inside_a_vendored_folder_fails(self):
        fixture = self.fixture().write()
        os.symlink('/etc/hosts', fixture.folder('gpui-pre') / 'sneaky')
        self.assertFails(fixture, 'gpui-pre 0.3.11', 'sneaky: symbolic link')

    def test_a_folder_that_the_manifest_does_not_list_fails_in_either_family(self):
        for family in ('gpui', 'accesskit'):
            fixture = self.fixture().write()
            (fixture.root / 'vendor' / family / 'extra-1.0.0').mkdir()
            self.assertFails(fixture, f'vendor/{family}/extra-1.0.0')

    def test_a_plain_file_directly_in_a_family_folder_is_allowed(self):
        fixture = self.fixture().write()
        (fixture.root / 'vendor' / 'gpui' / 'README.md').write_text('notes\n')
        self.assertEqual(self.check(fixture)[0], 0)

    def test_a_listed_folder_that_is_missing_fails(self):
        fixture = self.fixture().write()
        for path in sorted(fixture.folder('accesskit').rglob('*'), reverse=True):
            path.rmdir() if path.is_dir() else path.unlink()
        fixture.folder('accesskit').rmdir()
        self.assertFails(fixture, 'accesskit 0.21.0', 'does not exist')

    def test_a_vendored_name_the_lock_takes_from_a_registry_fails(self):
        fixture = self.fixture()
        fixture.lock_packages.append({'name': 'gpui-pre-macros', 'version': '0.1.0', 'source': REGISTRY})
        self.assertFails(fixture.write(), 'gpui-pre-macros 0.1.0')

    def test_a_manifest_crate_whose_lock_entry_has_a_source_fails(self):
        fixture = self.fixture()
        fixture.lock_packages[0]['source'] = REGISTRY
        self.assertFails(fixture.write(), 'gpui-pre 0.3.11', 'source')

    def test_a_manifest_crate_missing_from_the_lock_fails(self):
        fixture = self.fixture()
        del fixture.lock_packages[1]
        self.assertFails(fixture.write(), 'accesskit 0.21.0', 'Cargo.lock')

    def test_a_manifest_crate_locked_at_another_version_fails_for_both_versions(self):
        fixture = self.fixture()
        fixture.lock_packages[0]['version'] = '0.3.12'
        self.assertFails(fixture.write(), 'gpui-pre 0.3.11', 'gpui-pre 0.3.12')

    def test_a_patch_entry_with_the_wrong_path_or_none_at_all_fails(self):
        fixture = self.fixture()
        fixture.patch['gpui-pre'] = '../../vendor/gpui/gpui-pre-0.3.10'
        del fixture.patch['accesskit']
        self.assertFails(fixture.write(), 'gpui-pre', 'gpui-pre-0.3.10', 'accesskit')

    def test_a_patch_entry_into_a_family_folder_that_is_not_a_manifest_crate_fails(self):
        for family in ('gpui', 'accesskit'):
            fixture = self.fixture()
            fixture.patch['stray'] = f'../../vendor/{family}/stray-1.0.0'
            self.assertFails(fixture.write(), 'stray')

    def test_a_malformed_manifest_lists_every_entry_problem(self):
        fixture = self.fixture()
        fixture.entry('gpui-pre')['tree_sha256'] = 'ABC'
        fixture.entry('accesskit')['path'] = 'accesskit/accesskit-0.20.0'
        fixture.crates.append(dict(fixture.entry('gpui-pre'), tree_sha256='0' * 64))
        err = self.assertFails(fixture.write(), 'tree_sha256', 'accesskit-0.21.0', 'duplicate')
        self.assertIn('gpui-pre', err)

    def test_a_manifest_path_outside_the_two_families_fails(self):
        fixture = self.fixture()
        fixture.entry('gpui-pre')['path'] = 'other/gpui-pre-0.3.11'
        self.assertFails(fixture.write(), 'gpui-pre', 'family')


class VerifyUpstreamTests(TempCase):
    def verify(self, fixture, *extra):
        return run('verify-upstream', '--root', str(fixture.root), '--cargo-home', str(fixture.cargo_home),
                   '--offline', *extra)

    def single(self, **kwargs):
        fixture = self.fixture()
        fixture.crates.clear()
        fixture.lock_packages.clear()
        fixture.add_crate('gpui-pre', '0.3.11', **kwargs)
        return fixture.write()

    def test_an_identical_crate_passes(self):
        code, out, err = self.verify(self.single())
        self.assertEqual((code, out, err), (0, 'gpui-pre 0.3.11: identical\n', ''))

    def test_a_change_an_addition_or_a_removal_that_the_manifest_does_not_declare_fails(self):
        edited = {**CRATE_FILES, 'src/lib.rs': b'pub fn b() {}\n'}
        added = {**CRATE_FILES, 'src/new.rs': b''}
        removed = {k: v for k, v in CRATE_FILES.items() if k != 'assets/big.gif'}
        for vendored, file in ((edited, 'src/lib.rs'), (added, 'src/new.rs'), (removed, 'assets/big.gif')):
            code, _, err = self.verify(self.single(vendored=vendored))
            self.assertEqual(code, 1, file)
            self.assertIn(f'gpui-pre 0.3.11: undeclared difference: {file}', err)

    def test_declared_differences_pass_and_are_counted(self):
        vendored = {'Cargo.toml': b'[package]\nname = "y"\n', 'src/new.rs': b''}
        fixture = self.single(vendored={**vendored, 'src/lib.rs': CRATE_FILES['src/lib.rs']},
                              changed=['Cargo.toml'], added=['src/new.rs'], removed=['assets/big.gif'])
        code, out, err = self.verify(fixture)
        self.assertEqual((code, err), (0, ''))
        self.assertEqual(out, 'gpui-pre 0.3.11: differs as declared: 1 changed, 1 added, 1 removed\n')

    def test_a_declared_difference_that_is_not_there_fails(self):
        fixture = self.single(changed=['src/lib.rs'], added=['src/new.rs'], removed=['assets/big.gif'])
        code, _, err = self.verify(fixture)
        self.assertEqual(code, 1)
        for file in ('src/lib.rs', 'src/new.rs', 'assets/big.gif'):
            self.assertIn(f'gpui-pre 0.3.11: declared but absent: {file}', err)

    def test_a_declared_change_to_a_file_that_was_actually_added_fails_as_wrong_kind(self):
        vendored = {**CRATE_FILES, 'src/new.rs': b''}
        code, _, err = self.verify(self.single(vendored=vendored, changed=['src/new.rs']))
        self.assertEqual(code, 1)
        self.assertIn('src/new.rs', err)

    def test_a_cached_crate_with_another_checksum_fails(self):
        fixture = self.single()
        fixture.cached_crate('gpui-pre').write_bytes(crate_archive('gpui-pre', '0.3.11', {'a': b'other'}))
        code, _, err = self.verify(fixture)
        self.assertEqual(code, 1)
        self.assertIn('gpui-pre 0.3.11: sha256', err)

    def test_offline_with_no_cached_crate_fails_instead_of_downloading(self):
        fixture = self.single()
        fixture.cached_crate('gpui-pre').unlink()
        code, _, err = self.verify(fixture)
        self.assertEqual(code, 1)
        self.assertIn('gpui-pre 0.3.11: not in the Cargo cache', err)

    def test_an_archive_member_that_escapes_the_crate_folder_is_refused(self):
        links = tarfile.TarInfo('gpui-pre-0.3.11/link')
        links.type, links.linkname = tarfile.SYMTYPE, '/etc/hosts'
        traversal = tarfile.TarInfo('gpui-pre-0.3.11/../evil')
        traversal.size = 1
        for label, member in (('symlink', links), ('traversal', traversal)):
            fixture = self.single()
            archive = crate_archive('gpui-pre', '0.3.11', CRATE_FILES, extra_members=[member])
            fixture.cached_crate('gpui-pre').write_bytes(archive)
            fixture.entry('gpui-pre')['crate_sha256'] = hashlib.sha256(archive).hexdigest()
            code, _, err = self.verify(fixture.write())
            self.assertEqual(code, 1, label)
            self.assertIn('gpui-pre 0.3.11: unsafe archive member', err, label)

    def test_only_the_named_crates_are_verified(self):
        fixture = self.fixture()
        (fixture.folder('accesskit') / 'src').mkdir(parents=True, exist_ok=True)
        (fixture.folder('accesskit') / 'src/lib.rs').write_bytes(b'changed')
        code, out, err = self.verify(fixture.write(), '--crate', 'gpui-pre')
        self.assertEqual((code, out, err), (0, 'gpui-pre 0.3.11: identical\n', ''))

    def test_a_named_crate_that_is_not_in_the_manifest_fails(self):
        code, _, err = self.verify(self.single(), '--crate', 'nope')
        self.assertEqual(code, 1)
        self.assertIn('nope', err)

    def test_every_crate_is_reported_even_after_a_failure(self):
        fixture = self.fixture()
        (fixture.folder('gpui-pre') / 'src/lib.rs').write_bytes(b'changed')
        code, out, err = self.verify(fixture.write())
        self.assertEqual(code, 1)
        self.assertIn('accesskit 0.21.0: identical', out)
        self.assertIn('gpui-pre 0.3.11: undeclared difference: src/lib.rs', err)


if __name__ == '__main__':
    unittest.main()
