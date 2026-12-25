"""No two executables of the workspace may share an output file.

On Windows (MSVC) Cargo writes an example without a hash, under its crate name (the target name with `-` read as
`_`), and hard-links the target's own name to that file. Two examples whose names differ only in `-` and `_`, in two
packages, therefore share one file in `target/<profile>/examples/`: building the second one rewrote the first. That is
how a release build of rdx-host's macOS-only `direct_encoder_probe` (an empty `main` on Windows) once replaced the
Windows encoder probe, which then exited 0 and printed nothing. Cargo only notices such a collision when both are built
in one invocation, so this reads every member's manifest and target files instead.
"""

import tomllib
import unittest
from collections import defaultdict
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def manifest(path):
    with open(path, 'rb') as file:
        return tomllib.load(file)


def discovered(directory):
    """The targets Cargo finds by itself in `directory`: each `<name>.rs` and each `<name>/main.rs`."""
    if not directory.is_dir():
        return set()
    names = {path.stem for path in directory.glob('*.rs')}
    return names | {path.parent.name for path in directory.glob('*/main.rs')}


def executables(package_dir):
    """(kind, target name) of every bin and example of one package, explicit or discovered."""
    package = manifest(package_dir / 'Cargo.toml')
    settings = package['package']
    bins = {entry['name'] for entry in package.get('bin', [])}
    if settings.get('autobins', True):
        bins |= discovered(package_dir / 'src' / 'bin')
        if (package_dir / 'src' / 'main.rs').is_file():
            bins.add(settings['name'])
    examples = {entry['name'] for entry in package.get('example', [])}
    if settings.get('autoexamples', True):
        examples |= discovered(package_dir / 'examples')
    return [('bin', name) for name in bins] + [('example', name) for name in examples]


class WorkspaceTargets(unittest.TestCase):
    def test_no_two_executables_of_a_kind_share_a_crate_name(self):
        owners = defaultdict(list)
        for member in manifest(ROOT / 'Cargo.toml')['workspace']['members']:
            for kind, name in executables(ROOT / member):
                owners[kind, name.replace('-', '_')].append(f'{member}: {name}')
        shared = {key: places for key, places in owners.items() if len(places) > 1}
        self.assertEqual(shared, {}, 'each pair writes one file in the same target directory on Windows')


if __name__ == '__main__':
    unittest.main()
