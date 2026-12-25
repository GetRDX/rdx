#!/usr/bin/env python3
"""Ties the crates vendored for the GPUI interface (apps/interface/) to their published sources.

    scripts/interface_vendor.py check [--root DIR]
    scripts/interface_vendor.py verify-upstream [--root DIR] [--crate NAME ...] [--cargo-home DIR] [--offline]
    scripts/interface_vendor.py hash DIR

The interface builds crates.io crates from copies under vendor/gpui/ and vendor/accesskit/ through
[patch.crates-io]. A path dependency has no checksum in Cargo.lock, so these checks stand in for it, against
vendor/interface-crates.toml (the manifest: each crate's name, version, path under vendor/, the sha256 of the
published .crate file, the tree hash of the committed folder, and the files that differ from the published crate).

`check` is offline and runs in the release gate: every manifest folder exists and still has its tree hash, the two
family folders hold nothing the manifest does not list, apps/interface/Cargo.toml patches exactly those folders,
and apps/interface/Cargo.lock holds them as path packages (and no package named by `must_vendor` from a registry).

`verify-upstream` needs the published crates (the local Cargo cache, else static.crates.io) and runs when vendoring
or bumping: the .crate file must have the manifest's sha256, and the files that differ from the vendored folder
(changed, added, removed) must be exactly the ones the manifest declares.

Tree hash: sha256 over the concatenation, for every regular file under the folder in ascending order of its
relative POSIX path (compared as UTF-8 bytes), of the path's UTF-8 bytes, a NUL byte, the file's sha256 as lowercase
hex in ASCII, and a newline. Directories count only through their files and file modes are ignored. A symbolic link
or any other file that is not regular, anywhere in the folder, is an error and is never followed.
"""

import argparse
import fnmatch
import hashlib
import http.client
import io
import os
import posixpath
import re
import sys
import tarfile
import tomllib
import urllib.error
import urllib.request
from dataclasses import dataclass
from pathlib import Path, PurePosixPath

FAMILIES = ('gpui', 'accesskit')
MANIFEST = Path('vendor/interface-crates.toml')
INTERFACE_MANIFEST = Path('apps/interface/Cargo.toml')
INTERFACE_LOCK = Path('apps/interface/Cargo.lock')
PATCH_PREFIX = '../../vendor/'
CRATE_URL = 'https://static.crates.io/crates/{name}/{name}-{version}.crate'
USER_AGENT = 'rdx-interface-vendor'
DOWNLOAD_TIMEOUT_SECONDS = 60
HEX64 = re.compile(r'[0-9a-f]{64}')
NAME_PATTERN = re.compile(r'[A-Za-z0-9_-]+')
VERSION_PATTERN = re.compile(r'[0-9A-Za-z.+-]+')
TEXT_FIELDS = ('name', 'version', 'path', 'crate_sha256', 'tree_sha256')
LIST_FIELDS = ('changed', 'added', 'removed')
TOP_LEVEL_KEYS = ('must_vendor', 'crate')


class VendorError(Exception):
    """A condition the script reports as one line instead of a stack trace."""


@dataclass(frozen=True)
class Crate:
    name: str
    version: str
    path: str
    crate_sha256: str
    tree_sha256: str
    changed: frozenset
    added: frozenset
    removed: frozenset

    @property
    def label(self):
        return f'{self.name} {self.version}'

    @property
    def has_declared_changes(self):
        return bool(self.changed or self.added or self.removed)


def regular_files(folder):
    """Yield (relative POSIX path, Path) for every regular file under folder; refuse anything else."""
    yield from _walk(str(folder), '')


def _walk(directory, prefix):
    with os.scandir(directory) as entries:
        for entry in sorted(entries, key=lambda e: e.name):
            relative = prefix + entry.name
            if entry.is_symlink():
                raise VendorError(f'{relative}: symbolic link')
            if entry.is_dir(follow_symlinks=False):
                yield from _walk(entry.path, relative + '/')
            elif entry.is_file(follow_symlinks=False):
                yield relative, Path(entry.path)
            else:
                raise VendorError(f'{relative}: not a regular file')


def tree_hash(folder):
    lines = sorted((relative.encode(), hashlib.sha256(path.read_bytes()).hexdigest().encode())
                   for relative, path in regular_files(folder))
    digest = hashlib.sha256()
    for relative, file_digest in lines:
        digest.update(relative + b'\0' + file_digest + b'\n')
    return digest.hexdigest()


def read_toml(path, display):
    try:
        return tomllib.loads(path.read_text(encoding='utf-8')), []
    except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError) as error:
        return None, [f'{display}: cannot be read: {error}']


def parse_crate(entry, position):
    """One [[crate]] table into a Crate, or the problems that keep it from being one."""
    name = entry.get('name')
    label = name if isinstance(name, str) else f'crate #{position}'
    problems = [f'{label}: unknown key {key}' for key in entry if key not in TEXT_FIELDS + LIST_FIELDS]
    for key in TEXT_FIELDS:
        if not isinstance(entry.get(key), str):
            problems.append(f'{label}: {key} must be a string')
    for key in LIST_FIELDS:
        value = entry.get(key, [])
        if not (isinstance(value, list) and all(isinstance(item, str) for item in value)):
            problems.append(f'{label}: {key} must be a list of strings')
    if problems:
        return None, problems
    problems = validate_crate_text(label, entry)
    if problems:
        return None, problems
    return Crate(**{key: entry[key] for key in TEXT_FIELDS},
                 **{key: frozenset(entry.get(key, [])) for key in LIST_FIELDS}), []


def validate_crate_text(label, entry):
    problems = []
    if not NAME_PATTERN.fullmatch(entry['name']):
        problems.append(f'{label}: name has characters a crate name cannot')
    if not VERSION_PATTERN.fullmatch(entry['version']):
        problems.append(f'{label}: version has characters a version cannot')
    for key in ('crate_sha256', 'tree_sha256'):
        if not HEX64.fullmatch(entry[key]):
            problems.append(f'{label}: {key} must be 64 lowercase hex digits')
    parts = PurePosixPath(entry['path']).parts
    if not (len(parts) == 2 and parts[0] in FAMILIES and parts[1] == f'{entry["name"]}-{entry["version"]}'):
        problems.append(f'{label}: path {entry["path"]!r} must be <family>/{entry["name"]}-{entry["version"]}, '
                        f'family being {" or ".join(FAMILIES)}')
    return problems


def load_manifest(root):
    """Return (must_vendor patterns, crates, problems)."""
    data, problems = read_toml(root / MANIFEST, str(MANIFEST))
    if data is None:
        return [], [], problems
    problems += [f'{MANIFEST}: unknown top-level key {key}' for key in data if key not in TOP_LEVEL_KEYS]
    must_vendor = data.get('must_vendor', [])
    if not (isinstance(must_vendor, list) and all(isinstance(item, str) for item in must_vendor)):
        problems.append(f'{MANIFEST}: must_vendor must be a list of strings')
        must_vendor = []
    entries = data.get('crate', [])
    if not (isinstance(entries, list) and all(isinstance(entry, dict) for entry in entries)):
        return must_vendor, [], problems + [f'{MANIFEST}: crate must be an array of tables']
    crates, seen = [], set()
    for position, entry in enumerate(entries, start=1):
        if entry.get('name') in seen:
            problems.append(f'{entry["name"]}: duplicate crate name')
        seen.add(entry.get('name'))
        crate, entry_problems = parse_crate(entry, position)
        problems += entry_problems
        if crate:
            crates.append(crate)
    return must_vendor, crates, problems


def check_folders(root, crates):
    problems = []
    for crate in crates:
        folder = root / 'vendor' / crate.path
        if not folder.is_dir():
            problems.append(f'{crate.label}: folder vendor/{crate.path} does not exist')
            continue
        try:
            actual = tree_hash(folder)
        except VendorError as error:
            problems.append(f'{crate.label}: {error}')
            continue
        if actual != crate.tree_sha256:
            problems.append(f'{crate.label}: tree hash of vendor/{crate.path} is {actual}, '
                            f'the manifest says {crate.tree_sha256}')
    return problems


def check_family_contents(root, crates):
    listed = {crate.path for crate in crates}
    problems = []
    for family in FAMILIES:
        directory = root / 'vendor' / family
        if not directory.is_dir():
            continue
        with os.scandir(directory) as entries:
            for entry in sorted(entries, key=lambda e: e.name):
                relative = f'vendor/{family}/{entry.name}'
                if entry.is_symlink():
                    problems.append(f'{relative}: symbolic link')
                elif entry.is_dir() and f'{family}/{entry.name}' not in listed:
                    problems.append(f'{relative}: folder is not in the manifest')
    return problems


def check_patch(root, crates):
    data, problems = read_toml(root / INTERFACE_MANIFEST, str(INTERFACE_MANIFEST))
    if data is None:
        return problems
    patch = data.get('patch', {}).get('crates-io', {})
    for crate in crates:
        expected = f'{PATCH_PREFIX}{crate.path}'
        actual = patch.get(crate.name)
        if actual is None:
            problems.append(f'{crate.label}: no [patch.crates-io] entry in {INTERFACE_MANIFEST}')
        elif patch_path(actual) != expected:
            problems.append(f'{crate.label}: [patch.crates-io] path is {patch_path(actual)!r}, expected {expected!r}')
    names = {crate.name for crate in crates}
    for key, entry in patch.items():
        if key not in names and points_into_family(patch_path(entry)):
            problems.append(f'[patch.crates-io] {key}: path {patch_path(entry)!r} is inside a vendored family '
                            f'folder but {key} is not in the manifest')
    return problems


def patch_path(entry):
    path = entry.get('path') if isinstance(entry, dict) else None
    return posixpath.normpath(path) if isinstance(path, str) else None


def points_into_family(path):
    if path is None:
        return False
    return any(path == f'{PATCH_PREFIX}{family}' or path.startswith(f'{PATCH_PREFIX}{family}/')
               for family in FAMILIES)


def check_lock(root, must_vendor, crates):
    data, problems = read_toml(root / INTERFACE_LOCK, str(INTERFACE_LOCK))
    if data is None:
        return problems
    packages = data.get('package', [])
    for crate in crates:
        matching = [p for p in packages if (p.get('name'), p.get('version')) == (crate.name, crate.version)]
        if not matching:
            problems.append(f'{crate.label}: {INTERFACE_LOCK} has no such package')
        elif all('source' in p for p in matching):
            problems.append(f'{crate.label}: {INTERFACE_LOCK} has it with source {matching[0]["source"]}, '
                            f'it must be a path dependency without one')
    listed = {(crate.name, crate.version) for crate in crates}
    for package in packages:
        name, version = package.get('name'), package.get('version')
        if not any(fnmatch.fnmatchcase(name, pattern) for pattern in must_vendor):
            continue
        if 'source' in package:
            problems.append(f'{INTERFACE_LOCK}: {name} {version} comes from {package["source"]} '
                            f'but its name must be vendored')
        if (name, version) not in listed:
            problems.append(f'{INTERFACE_LOCK}: {name} {version} matches must_vendor '
                            f'but is not in the manifest at that version')
    return problems


def check(root):
    must_vendor, crates, problems = load_manifest(root)
    if problems:
        return crates, problems
    problems = (check_folders(root, crates) + check_family_contents(root, crates)
                + check_patch(root, crates) + check_lock(root, must_vendor, crates))
    return crates, problems


def cached_crate(crate, cargo_home):
    pattern = f'registry/cache/*/{crate.name}-{crate.version}.crate'
    for path in sorted(cargo_home.glob(pattern)):
        return path.read_bytes()
    return None


def download_crate(crate):
    request = urllib.request.Request(CRATE_URL.format(name=crate.name, version=crate.version),
                                     headers={'User-Agent': USER_AGENT})
    try:
        with urllib.request.urlopen(request, timeout=DOWNLOAD_TIMEOUT_SECONDS) as response:
            return response.read()
    except (OSError, http.client.HTTPException) as error:
        raise VendorError(f'download failed: {error}') from None


def obtain_crate(crate, cargo_home, offline):
    data = cached_crate(crate, cargo_home)
    if data is not None:
        return data
    if offline:
        raise VendorError(f'not in the Cargo cache under {cargo_home} (--offline)')
    return download_crate(crate)


def published_files(crate, data):
    """The regular files of a .crate archive by path inside the crate folder; refuse anything unsafe."""
    top = f'{crate.name}-{crate.version}'
    files = {}
    try:
        with tarfile.open(fileobj=io.BytesIO(data), mode='r:gz') as archive:
            for member in archive:
                relative = member_path(member, top)
                if member.isfile():
                    if relative in files:
                        raise VendorError(f'unsafe archive member {member.name!r}: listed twice')
                    files[relative] = archive.extractfile(member).read()
    except (tarfile.TarError, EOFError, OSError) as error:
        raise VendorError(f'unreadable archive: {error}') from None
    return files


def member_path(member, top):
    parts = PurePosixPath(member.name).parts
    is_inside = bool(parts) and parts[0] == top and '..' not in parts and not member.name.startswith('/')
    if not is_inside or not (member.isfile() or member.isdir()):
        raise VendorError(f'unsafe archive member {member.name!r}')
    return '/'.join(parts[1:])


def differences(published, vendored):
    both = published.keys() & vendored.keys()
    return {'changed': {r for r in both if published[r] != vendored[r]},
            'added': set(vendored) - set(published),
            'removed': set(published) - set(vendored)}


def verify_crate(root, crate, cargo_home, offline):
    """Return (the line to print, problems) for one crate."""
    folder = root / 'vendor' / crate.path
    try:
        if not folder.is_dir():
            raise VendorError(f'folder vendor/{crate.path} does not exist')
        data = obtain_crate(crate, cargo_home, offline)
        actual = hashlib.sha256(data).hexdigest()
        if actual != crate.crate_sha256:
            raise VendorError(f'sha256 of the published crate is {actual}, the manifest says {crate.crate_sha256}')
        published = published_files(crate, data)
        vendored = {relative: path.read_bytes() for relative, path in regular_files(folder)}
    except VendorError as error:
        return None, [f'{crate.label}: {error}']
    found = differences(published, vendored)
    problems = []
    for kind in LIST_FIELDS:
        declared = getattr(crate, kind)
        problems += [f'{crate.label}: undeclared difference: {f} ({kind})' for f in sorted(found[kind] - declared)]
        problems += [f'{crate.label}: declared but absent: {f} ({kind})' for f in sorted(declared - found[kind])]
    if any(found.values()):
        counts = ', '.join(f'{len(found[kind])} {kind}' for kind in LIST_FIELDS)
        return f'{crate.label}: differs as declared: {counts}', problems
    return f'{crate.label}: identical', problems


def verify_upstream(root, names, cargo_home, offline):
    _, crates, problems = load_manifest(root)
    if problems:
        return problems
    unknown = [name for name in names if name not in {crate.name for crate in crates}]
    problems = [f'{name}: not in the manifest' for name in unknown]
    for crate in crates:
        if names and crate.name not in names:
            continue
        line, crate_problems = verify_crate(root, crate, cargo_home, offline)
        if line and not crate_problems:
            print(line)
        problems += crate_problems
    return problems


def report(problems):
    for problem in problems:
        print(problem, file=sys.stderr)
    return 1 if problems else 0


def run_check(args):
    crates, problems = check(args.root)
    if not problems:
        declared = sum(crate.has_declared_changes for crate in crates)
        print(f'interface vendor: {len(crates)} crates, {declared} with declared changes')
    return report(problems)


def run_verify_upstream(args):
    cargo_home = args.cargo_home or Path(os.environ.get('CARGO_HOME') or Path.home() / '.cargo')
    return report(verify_upstream(args.root, args.crate or [], cargo_home, args.offline))


def run_hash(args):
    if not args.directory.is_dir():
        return report([f'{args.directory}: not a folder'])
    try:
        print(tree_hash(args.directory))
    except VendorError as error:
        return report([f'{args.directory}: {error}'])
    return 0


def build_parser():
    parser = argparse.ArgumentParser(description='Check the crates vendored for the GPUI interface.')
    commands = parser.add_subparsers(dest='command', required=True)
    rooted = argparse.ArgumentParser(add_help=False)
    rooted.add_argument('--root', type=Path, default=Path(__file__).resolve().parent.parent,
                        help='repository root (default: this script\'s)')
    check_parser = commands.add_parser('check', parents=[rooted], help='offline checks against the manifest')
    check_parser.set_defaults(run=run_check)
    upstream = commands.add_parser('verify-upstream', parents=[rooted],
                                   help='compare the folders with the published .crate files')
    upstream.add_argument('--crate', action='append', metavar='NAME', help='verify only this crate (repeatable)')
    upstream.add_argument('--cargo-home', type=Path, help='Cargo home (default: $CARGO_HOME or ~/.cargo)')
    upstream.add_argument('--offline', action='store_true', help='never download a crate missing from the cache')
    upstream.set_defaults(run=run_verify_upstream)
    hash_parser = commands.add_parser('hash', help='print the tree hash of a folder')
    hash_parser.add_argument('directory', type=Path)
    hash_parser.set_defaults(run=run_hash)
    return parser


def main(argv=None):
    args = build_parser().parse_args(argv)
    return args.run(args)


if __name__ == '__main__':
    sys.exit(main())
