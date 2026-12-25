#!/usr/bin/env python3
"""Fails when the GPUI interface's version is not the root workspace's.

    scripts/check_interface_version.py [--root DIR]

The components are versioned as a set, and the interface ships inside the RDX app's tree, so its workspace version
(apps/interface/Cargo.toml) and the versions its own lock (apps/interface/Cargo.lock) holds for its crates must equal
the root workspace's version. A release bump moves all three together.
"""

import argparse
import sys
import tomllib
from pathlib import Path

OWN_CRATE_PREFIX = 'rdx-interface'


def read_toml(path):
    with open(path, 'rb') as handle:
        return tomllib.load(handle)


def mismatches(root):
    expected = read_toml(root / 'Cargo.toml')['workspace']['package']['version']
    interface = root / 'apps' / 'interface'
    found = {'apps/interface/Cargo.toml': read_toml(interface / 'Cargo.toml')['workspace']['package']['version']}
    for package in read_toml(interface / 'Cargo.lock').get('package', []):
        if package['name'].startswith(OWN_CRATE_PREFIX):
            found[f"apps/interface/Cargo.lock ({package['name']})"] = package['version']
    return expected, [(where, version) for where, version in found.items() if version != expected]


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--root', type=Path, default=Path(__file__).resolve().parent.parent)
    expected, wrong = mismatches(parser.parse_args().root)
    for where, version in wrong:
        print(f'{where} says version {version} but the root workspace says {expected}; '
              'the interface must carry the same version as the rest of the set.', file=sys.stderr)
    return 1 if wrong else 0


if __name__ == '__main__':
    sys.exit(main())
