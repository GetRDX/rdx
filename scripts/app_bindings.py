#!/usr/bin/env python3
"""Generate the macOS app's Swift bindings on the build machine."""

import argparse
import os
import re
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OUTPUT = 'target/bindings/swift'
CORE_SOURCES = 'apps/macos/Sources/RDXCore'
# (link in the package, what it points to relative to the link, the generated file it must resolve to)
LINKS = (
    (f'{CORE_SOURCES}/rdx_viewer_core.swift',
     '../../../../target/bindings/swift/rdx_viewer_core.swift',
     f'{OUTPUT}/rdx_viewer_core.swift'),
    (f'{CORE_SOURCES}/FFI/rdx_viewer_coreFFI.h',
     '../../../../../target/bindings/swift/rdx_viewer_coreFFI.h',
     f'{OUTPUT}/rdx_viewer_coreFFI.h'),
    (f'{CORE_SOURCES}/FFI/module.modulemap',
     '../../../../../target/bindings/swift/rdx_viewer_coreFFI.modulemap',
     f'{OUTPUT}/rdx_viewer_coreFFI.modulemap'),
)
LINK_DIRECTORIES = ('apps', 'apps/macos', 'apps/macos/Sources', CORE_SOURCES, f'{CORE_SOURCES}/FFI')


def profile_name(value):
    if not re.fullmatch(r'[A-Za-z0-9_-]+', value):
        raise argparse.ArgumentTypeError('expected a Cargo profile name')
    return value


def display(command):
    executable = 'python3' if command[0] == sys.executable else command[0]
    return shlex.join([executable, *command[1:]])


def redact(text):
    """Name the checkout and the home directory by '.' and '~' so diagnostics carry no account paths."""
    return text.replace(str(ROOT), '.').replace(str(Path.home()), '~')


def run(command, environment, show_output_on_failure=False):
    print(f'+ {display(command)}', flush=True)
    try:
        result = subprocess.run(command, cwd=ROOT, env=environment, capture_output=True,
                                text=True, errors='replace')
    except OSError:
        raise RuntimeError(f'could not start {display(command)}') from None
    if result.returncode:
        # Build tools can include account paths and identifiers in diagnostics; only the build and
        # the generator are shown, and only with the checkout and home paths replaced.
        if show_output_on_failure:
            print(redact(result.stdout + result.stderr), file=sys.stderr, end='', flush=True)
        raise RuntimeError(f'{display(command)} failed with exit {result.returncode}')
    return result.stdout


def entry(path):
    """The lstat of a path inside the repository, or None when it is absent."""
    try:
        return os.lstat(ROOT / path)
    except FileNotFoundError:
        return None


def stage_package_links():
    """Link the core's generated Swift into the package's ignored source paths.

    Writes nothing when a path is in the way: a link made by something else, or a file that is
    not a link.
    """
    for directory in LINK_DIRECTORIES:
        found = entry(directory)
        if found is not None and not stat.S_ISDIR(found.st_mode):
            raise RuntimeError(f'{directory} must be a directory, not a file or link')
    missing = []
    for destination, target, generated in LINKS:
        if not (ROOT / generated).is_file():
            raise RuntimeError(f'{generated} was not generated')
        found = entry(destination)
        if found is None:
            missing.append((destination, target))
        elif not stat.S_ISLNK(found.st_mode):
            raise RuntimeError(f'{destination} already exists and is not a binding link')
        elif os.readlink(ROOT / destination) != target:
            raise RuntimeError(f'{destination} has a different link target')
    for destination, target in missing:
        (ROOT / destination).parent.mkdir(parents=True, exist_ok=True)
        os.symlink(target, ROOT / destination)


def remove_previous_outputs(parent):
    """Delete the swift-previous-* directories this script leaves beside the output, and nothing else."""
    for path in parent.glob('swift-previous-*'):
        if path.is_dir() and not path.is_symlink():
            shutil.rmtree(path)


def stage_static_library(source, destination):
    """Copy `librdx_app.a` from an external Cargo target into `target/<profile>/` for Package.swift."""
    for path in (ROOT / 'target', destination.parent, destination):
        if path.is_symlink():
            raise RuntimeError(f'symlink refused at {path.relative_to(ROOT)}')
    if not source.is_file():
        raise RuntimeError(f'built static library missing for {destination.relative_to(ROOT)}')
    destination.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(dir=destination.parent, prefix='.librdx_app-')
    os.close(fd)
    tmp_path = Path(tmp_name)
    try:
        shutil.copyfile(source, tmp_path)
        os.replace(tmp_path, destination)
    except BaseException:
        tmp_path.unlink(missing_ok=True)
        raise


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--profile', default='debug', type=profile_name,
                        help='Rust build profile, default debug; debug maps to Cargo dev')
    parser.add_argument('--cargo-target-dir', default=None,
                        help='Optional Cargo target directory (default: target inside the checkout); '
                             'librdx_app.a is still staged into target/<profile>/ for Package.swift')
    parser.add_argument('--dry-run', action='store_true', help='print commands without building or writing')
    arguments = parser.parse_args()
    profile = 'dev' if arguments.profile == 'debug' else arguments.profile
    directory = 'debug' if profile == 'dev' else profile
    cargo_target = arguments.cargo_target_dir or 'target'
    cargo_target_path = Path(cargo_target) if Path(cargo_target).is_absolute() else ROOT / cargo_target
    builds = [
        ['cargo', 'build', '--locked', '-p', 'rdx-app', '--features', 'bindings,agent-mcp', '--profile', profile],
        ['cargo', 'build', '--locked', '-p', 'rdx-bindgen', '--profile', profile],
    ]
    bindgen_bin = f'{cargo_target}/{directory}/rdx-bindgen'
    library_path = f'{cargo_target}/{directory}/librdx_app.a'
    generate = [bindgen_bin, 'generate', '--library', library_path, '--language', 'swift', '--out-dir', OUTPUT]
    privacy = [sys.executable, 'scripts/privacy_check.py', '--tree', OUTPUT]
    status = ['git', 'status', '--porcelain', '--untracked-files=all', '--', OUTPUT]
    indexed = ['git', 'ls-files', '--', OUTPUT]
    core_tracked = ['git', 'ls-files', '--', CORE_SOURCES]
    environment = {**os.environ, 'MACOSX_DEPLOYMENT_TARGET': '14.0', 'CARGO_TARGET_DIR': cargo_target}
    if arguments.dry_run:
        print(f'+ {display(core_tracked)}')
        for command in builds:
            print(f'MACOSX_DEPLOYMENT_TARGET=14.0 CARGO_TARGET_DIR={cargo_target} {display(command)}')
        print(f'+ {display(generate)}')
        if arguments.cargo_target_dir:
            print(f'stage librdx_app.a into target/{directory}/librdx_app.a')
        print(f'require a Swift file under {OUTPUT}')
        for command in (privacy, status, indexed):
            print(f'+ {display(command)}')
        print(f'link the generated files into {CORE_SOURCES}')
        print('remove target/bindings/swift-previous-*')
        return 0
    try:
        output = ROOT / OUTPUT
        for path in (ROOT / 'target', output.parent, output):
            if path.is_symlink():
                raise RuntimeError(f'symlink refused at {path.relative_to(ROOT)}')
        # Generated bindings reach the package only through links to the ignored target directory.
        tracked = [line for line in run(core_tracked, environment).splitlines()
                   if line != f'{CORE_SOURCES}/.gitignore']
        if tracked:
            raise RuntimeError(f'files other than .gitignore are tracked under {CORE_SOURCES}')
        for command in builds:
            run(command, environment, show_output_on_failure=True)
        if output.exists():
            previous = Path(tempfile.mkdtemp(dir=output.parent, prefix='swift-previous-'))
            output.rename(previous / 'swift')
        run(generate, environment, show_output_on_failure=True)
        if not any(path.is_file() for path in output.rglob('*.swift')):
            raise RuntimeError(f'no Swift file generated under {OUTPUT}')
        staged_library = ROOT / 'target' / directory / 'librdx_app.a'
        built_library = cargo_target_path / directory / 'librdx_app.a'
        if built_library.resolve() != staged_library.resolve():
            stage_static_library(built_library, staged_library)
        run(privacy, environment)
        if run(status, environment).strip():
            raise RuntimeError(f'generated files appear in git status under {OUTPUT}')
        # A clean indexed file is absent from porcelain output but still forbidden.
        if run(indexed, environment).strip():
            raise RuntimeError(f'generated files are indexed under {OUTPUT}')
        stage_package_links()
        remove_previous_outputs(output.parent)
    except RuntimeError as error:
        print(f'app-bindings: {error}', file=sys.stderr)
        return 1
    except OSError:
        print(f'app-bindings: filesystem operation failed under {OUTPUT} or {CORE_SOURCES}', file=sys.stderr)
        return 1
    print(f'app-bindings: generated Swift in {OUTPUT}')
    return 0


if __name__ == '__main__':
    sys.exit(main())
