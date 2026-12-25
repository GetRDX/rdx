#!/usr/bin/env python3
"""Build and stage private local npm preview packages. Never publishes or installs."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import signal
import stat
import struct
import subprocess
import sys
import time
import tomllib


ROOT = Path(__file__).resolve().parents[1]
VERSION = '0.2.0-preview.0'
SEMVER = re.compile(
    r'(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)'
    r'(?:-(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)'
    r'(?:\.(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*))*)?'
)


def workspace_version(root=ROOT):
    version = tomllib.loads((root / 'Cargo.toml').read_text())['workspace']['package']['version']
    if not isinstance(version, str) or not SEMVER.fullmatch(version):
        raise RuntimeError('preview_cli_version_invalid')
    return version


CLI_VERSION = workspace_version()
TARGET = 'aarch64-apple-darwin'
MAX_BINARY = 128 * 1024 * 1024


def digest(path):
    value = hashlib.sha256()
    with path.open('rb') as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b''):
            value.update(chunk)
    return value.hexdigest()


def source_snapshot(root=ROOT):
    revision = subprocess.check_output(['git', '-C', str(root), 'rev-parse', 'HEAD'], timeout=10).decode().strip()
    if not re.fullmatch(r'[a-f0-9]{40}', revision):
        raise RuntimeError('invalid_source_revision')
    dirty = bool(subprocess.check_output(['git', '-C', str(root), 'status', '--porcelain', '-z'], timeout=10))
    names = subprocess.check_output(['git', '-C', str(root), 'ls-files', '-z', '--cached', '--others', '--exclude-standard'], timeout=10)
    tree = hashlib.sha256()
    for name in sorted(set(names.split(b'\0')) - {b''}):
        path = root / os.fsdecode(name)
        tree.update(len(name).to_bytes(8, 'big') + name)
        try:
            metadata = path.lstat()
        except FileNotFoundError:
            tree.update(b'absent\0')
            continue
        tree.update(str(stat.S_IMODE(metadata.st_mode)).encode() + b'\0')
        if stat.S_ISLNK(metadata.st_mode):
            tree.update(b'link\0' + os.fsencode(os.readlink(path)))
        elif stat.S_ISREG(metadata.st_mode):
            tree.update(b'file\0' + bytes.fromhex(digest(path)))
        else:
            raise RuntimeError('unsupported_source_file')
    return {'revision': revision, 'dirty': dirty, 'treeSha256': tree.hexdigest(),
            'cargoLockSha256': digest(root / 'Cargo.lock')}


def validate_binary(path, cli_version=None):
    metadata = path.lstat()
    if not stat.S_ISREG(metadata.st_mode) or path.is_symlink() or not metadata.st_mode & 0o111 or not 1 <= metadata.st_size <= MAX_BINARY:
        raise RuntimeError('unsafe_native_binary')
    with path.open('rb') as source:
        header = source.read(32)
    if len(header) != 32 or struct.unpack('<III', header[:12]) != (0xfeedfacf, 0x0100000c, 0):
        raise RuntimeError('expected_thin_arm64_macho')
    return {'sha256': digest(path), 'size': metadata.st_size,
            'cliVersion': CLI_VERSION if cli_version is None else cli_version}


def project_codex():
    common = Path(subprocess.check_output(
        ['git', '-C', str(ROOT), 'rev-parse', '--path-format=absolute', '--git-common-dir'],
        timeout=10).decode().strip()).resolve(strict=True)
    if common.name != '.git' or not common.is_dir():
        raise RuntimeError('invalid_project_git_directory')
    project = common.parent
    if Path(subprocess.check_output(
            ['git', '-C', str(project), 'rev-parse', '--show-toplevel'], timeout=10
    ).decode().strip()).resolve(strict=True) != project:
        raise RuntimeError('invalid_project_root')
    return (project / '.codex').resolve(strict=True)


def inspect_prebuilt_signature(path):
    if path.lstat().st_uid != os.geteuid():
        raise RuntimeError('prebuilt_cli_not_owned')
    verified = subprocess.run(['/usr/bin/codesign', '--verify', '--strict', str(path)],
                              capture_output=True, timeout=15, check=False)
    if verified.returncode != 0:
        raise RuntimeError('prebuilt_cli_signature_invalid')
    displayed = subprocess.run(['/usr/bin/codesign', '--display', '--verbose=4', str(path)],
                               capture_output=True, timeout=15, check=False)
    details = displayed.stderr.decode('utf-8', 'replace')
    cdhash = re.search(r'^CDHash=([a-fA-F0-9]{40})$', details, re.MULTILINE)
    if displayed.returncode != 0 or not cdhash:
        raise RuntimeError('prebuilt_cli_signature_unrecognized')
    if re.search(r'^Signature=adhoc$', details, re.MULTILINE):
        kind = 'ad_hoc'
    elif re.search(r'^Authority=Apple Development:', details, re.MULTILINE):
        kind = 'apple_development'
    else:
        raise RuntimeError('prebuilt_cli_signature_unrecognized')
    return {'kind': kind, 'cdhash': cdhash.group(1).lower(),
            'strictVerified': True}


def stage(output, prebuilt_cli=None):
    codex = project_codex()
    if Path.cwd().resolve() != codex:
        raise RuntimeError('run_from_project_codex')
    if sys.platform != 'darwin' or platform.machine() != 'arm64':
        raise RuntimeError('preview_build_requires_apple_silicon_macos')
    if not output.is_absolute() or output.parent != (codex / 'evidence').resolve(strict=True) or not re.fullmatch(r'npm-preview-[A-Za-z0-9_-]+', output.name):
        raise RuntimeError('output_must_be_new_codex_evidence_npm_preview_directory')
    if prebuilt_cli is not None:
        if not prebuilt_cli.is_absolute() or prebuilt_cli != prebuilt_cli.resolve(strict=True):
            raise RuntimeError('prebuilt_cli_must_be_absolute_regular_file')
        validate_binary(prebuilt_cli)
    output.mkdir(mode=0o700, parents=False, exist_ok=False)
    receipt_path = output / 'receipt.json'
    receipt = {'schemaVersion': 1, 'result': 'building', 'commands': [], 'artifactsSha256': {}}

    def save():
        temporary = output / 'receipt.next.json'
        temporary.write_text(json.dumps(receipt, indent=2) + '\n')
        temporary.replace(receipt_path)

    def command(label, argv, *, environment=None, timeout=30, expected_exit=0):
        row = {'label': label, 'argv': list(map(str, argv)), 'cwd': str(codex), 'startedAt': time.time()}
        receipt['commands'].append(row)
        save()
        with (output / f'{label}.stdout').open('xb') as stdout, (output / f'{label}.stderr').open('xb') as stderr:
            child = None
            try:
                child = subprocess.Popen(row['argv'], cwd=codex, env=environment, stdin=subprocess.DEVNULL,
                                         stdout=stdout, stderr=stderr, start_new_session=True)
                row['pid'] = child.pid
                deadline = time.monotonic() + timeout
                while child.poll() is None:
                    if time.monotonic() >= deadline:
                        row['failure'] = 'deadline'
                        raise RuntimeError(f'{label}_deadline')
                    if os.fstat(stdout.fileno()).st_size + os.fstat(stderr.fileno()).st_size > 32 * 1024 * 1024:
                        row['failure'] = 'output_limit'
                        raise RuntimeError(f'{label}_output_limit')
                    time.sleep(.1)
                row['exitCode'] = child.returncode
            finally:
                if child is not None and child.poll() is None:
                    try:
                        if os.getpgid(child.pid) != child.pid:
                            raise RuntimeError('owned_build_process_group_changed')
                        os.killpg(child.pid, signal.SIGTERM)
                        try:
                            child.wait(timeout=5)
                        except subprocess.TimeoutExpired:
                            if os.getpgid(child.pid) != child.pid:
                                raise RuntimeError('owned_build_process_group_changed')
                            os.killpg(child.pid, signal.SIGKILL)
                            child.wait(timeout=5)
                    except ProcessLookupError:
                        child.wait(timeout=5)
                    row['exitCode'] = child.returncode
                if child is not None:
                    try:
                        os.killpg(child.pid, 0)
                    except ProcessLookupError:
                        row['cleanupConfirmed'] = True
                    else:
                        row['failure'] = row.get('failure') or 'owned_process_group_remained'
                        try:
                            os.killpg(child.pid, signal.SIGTERM)
                        except ProcessLookupError:
                            pass
                        deadline = time.monotonic() + 3
                        while time.monotonic() < deadline:
                            try:
                                os.killpg(child.pid, 0)
                            except ProcessLookupError:
                                break
                            time.sleep(.05)
                        try:
                            os.killpg(child.pid, 0)
                        except ProcessLookupError:
                            pass
                        else:
                            try:
                                os.killpg(child.pid, signal.SIGKILL)
                            except ProcessLookupError:
                                pass
                        deadline = time.monotonic() + 3
                        while time.monotonic() < deadline:
                            try:
                                os.killpg(child.pid, 0)
                            except ProcessLookupError:
                                row['cleanupConfirmed'] = True
                                break
                            time.sleep(.05)
                        else:
                            row['cleanupConfirmed'] = False
                else:
                    row['cleanupConfirmed'] = True
                save()
        row['finishedAt'] = time.time()
        save()
        if row.get('failure') or not row['cleanupConfirmed'] or child.returncode != expected_exit:
            raise RuntimeError(f'{label}_failed')
        return (output / f'{label}.stdout').read_text().strip()

    try:
        cli_version = workspace_version(ROOT)
        wrapper_source = ROOT / 'npm/rdx'
        package = json.loads((wrapper_source / 'package.json').read_text())
        if package['version'] != VERSION or package.get('private') is not True:
            raise RuntimeError('preview_wrapper_metadata_mismatch')
        receipt['source'] = source_snapshot()
        receipt['artifactsSha256']['stager'] = digest(Path(__file__).resolve())
        environment = dict(os.environ)
        for key in ['RUSTFLAGS', 'CARGO_BUILD_RUSTFLAGS', 'CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS',
                    'RUSTC_WRAPPER', 'RUSTC_WORKSPACE_WRAPPER', 'RDX_LAUNCHER_OWNER_FD']:
            environment.pop(key, None)
        environment.update(RDX_BUILD_CHANNEL='development', MACOSX_DEPLOYMENT_TARGET='13.0')
        if prebuilt_cli is None:
            cargo, rustc = shutil.which('cargo'), shutil.which('rustc')
            if not cargo or not rustc:
                raise RuntimeError('rust_toolchain_not_found')
            receipt['build'] = {'kind': 'cargo_source', 'channel': 'development', 'profile': 'release',
                                'target': TARGET, 'sourceRelationship': 'built_from_recorded_checkout',
                                'rustcVersion': command('rustc-version', [rustc, '--version', '--verbose'])}
            cargo_home = Path(os.environ.get('CARGO_HOME', Path.home() / '.cargo')).resolve()
            remaps = [(ROOT, '/rdx-source'), (output, '/rdx-build'), (cargo_home, '/rdx-cargo'), (Path.home(), '/rdx-home')]
            environment.update(CARGO_TARGET_DIR=str(output / 'target'),
                               CARGO_ENCODED_RUSTFLAGS='\x1f'.join(f'--remap-path-prefix={old}={new}' for old, new in remaps))
            receipt['build']['pathRemaps'] = [{'from': str(old), 'to': new} for old, new in remaps]
            command('cargo-build', [cargo, 'build', '--manifest-path', ROOT / 'Cargo.toml', '--locked', '--release',
                                    '--target', TARGET, '-p', 'rdx'], environment=environment, timeout=1800)
            binary = output / 'target' / TARGET / 'release/rdx'
        else:
            signature = inspect_prebuilt_signature(prebuilt_cli)
            binary = prebuilt_cli
            receipt['build'] = {'kind': 'signed_prebuilt', 'channel': 'development', 'profile': 'prebuilt',
                                'target': TARGET, 'sourceRelationship': 'prebuilt_source_attribution_unverified',
                                'prebuilt': {**validate_binary(binary, cli_version), 'signature': signature}}
        if source_snapshot() != receipt['source']:
            raise RuntimeError('source_changed_during_staging')
        native = validate_binary(binary, cli_version)
        # A development build from a Git checkout appends ` (development <12 hex>)` to its version.
        if not re.fullmatch(rf'rdx {re.escape(cli_version)}( \(development [0-9a-f]{{12,40}}\))?',
                            command('native-version', [binary, '--version'], environment=environment)):
            raise RuntimeError('native_version_mismatch')
        protocol_env = {**environment, 'RDX_LAUNCHER_OWNER_FD': 'invalid'}
        if command('owner-protocol', [binary, '--version'], environment=protocol_env, expected_exit=1):
            raise RuntimeError('native_owner_protocol_unconfirmed')
        expected_error = 'The npm launcher owner channel is invalid or closed. Run RDX again from its matching launcher.'
        if (output / 'owner-protocol.stderr').read_text().strip() != expected_error:
            raise RuntimeError('native_owner_protocol_unconfirmed')
        packages = output / 'packages'
        wrapper, platform_package = packages / 'rdx', packages / 'rdx-darwin-arm64'
        for directory in [wrapper / 'bin', platform_package / 'bin']:
            directory.mkdir(parents=True)
        for name in ['package.json', 'bin/rdx.mjs']:
            shutil.copyfile(wrapper_source / name, wrapper / name)
        (wrapper / 'bin/rdx.mjs').chmod(0o755)
        destination = platform_package / 'bin/rdx'
        shutil.copyfile(binary, destination)
        destination.chmod(0o755)
        if validate_binary(destination, cli_version) != native:
            raise RuntimeError('staged_native_binary_changed')
        if prebuilt_cli is not None and inspect_prebuilt_signature(destination) != receipt['build']['prebuilt']['signature']:
            raise RuntimeError('staged_prebuilt_signature_changed')
        native_package = {'name': '@getrdx/rdx-darwin-arm64', 'version': VERSION, 'private': True,
                          'license': 'MIT OR Apache-2.0', 'os': ['darwin'], 'cpu': ['arm64'], 'files': ['bin/rdx']}
        manifest = {'schemaVersion': 1, 'packageVersion': VERSION, 'launcherOwnerProtocol': 1,
                    'targets': {'darwin-arm64': {'package': native_package['name'], 'packageVersion': VERSION,
                        'binary': 'bin/rdx', 'size': native['size'], 'sha256': native['sha256'],
                        'cliVersion': cli_version, 'channel': 'development'}}}
        (platform_package / 'package.json').write_text(json.dumps(native_package, indent=2) + '\n')
        (wrapper / 'native-manifest.json').write_text(json.dumps(manifest, indent=2) + '\n')
        receipt['packages'] = {'wrapper': str(wrapper), 'native': str(platform_package)}
        receipt['binary'] = {'path': str(destination), **native}
        receipt['artifactsSha256']['launcher'] = digest(wrapper / 'bin/rdx.mjs')
        receipt['result'] = 'staged'
        save()
        return receipt
    except Exception as error:
        receipt.update(result='failed', error=str(error))
        save()
        raise


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--prebuilt-cli', type=Path)
    args = parser.parse_args()
    os.umask(0o077)
    try:
        result = stage(args.output, args.prebuilt_cli)
    except (OSError, RuntimeError, ValueError, KeyError, subprocess.SubprocessError) as error:
        print(f'RDX npm preview staging failed: {error}', file=sys.stderr)
        return 1
    print(json.dumps({'result': result['result'], 'receipt': str(args.output / 'receipt.json'), 'packages': result['packages']}))
    return 0


if __name__ == '__main__':
    sys.exit(main())
