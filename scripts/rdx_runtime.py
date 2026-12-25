"""The channel's private runtime directory of this account, by the rule of `rdx_control::runtime_dir`.

It holds the host's, the client owner's, the app's and every bootstrap's socket, their locks, the startup fences and
the development viewer's measurement requests and journals. It is in a folder no other account may write to: on macOS
`rdx-<channel>` in the account's own temporary folder (`getconf DARWIN_USER_TEMP_DIR`, never `TMPDIR`), on Linux
`rdx-<channel>` in `/run/user/<euid>` where that is a real directory of the account with mode 0700, and otherwise
`/tmp/rdx-<euid>-<channel>`. Only RDX makes it; a caller checks it is a real 0700 directory of its own before use.

Scripts that are copied to another computer to run there are copied with this file beside them.
"""
import os
from pathlib import Path
import stat
import subprocess
import sys


def runtime_directory(channel):
    _check_channel(channel)
    euid = os.geteuid()
    if sys.platform == 'darwin':
        return _account_temporary_folder() / f'rdx-{channel}'
    session = Path(f'/run/user/{euid}')
    if sys.platform.startswith('linux') and _is_private(session):
        return session / f'rdx-{channel}'
    return legacy_runtime_directory(channel)


def legacy_runtime_directory(channel):
    """`/tmp/rdx-<euid>-<channel>`: the runtime directory on Linux without a session folder of the account's own, and
    on every system for builds from before the rule above. Only the update of a host installed before it asks there on
    macOS (update_macos_host.py)."""
    _check_channel(channel)
    return Path(f'/tmp/rdx-{os.geteuid()}-{channel}')


def _check_channel(channel):
    if channel not in ('development', 'release'):
        raise ValueError('unsupported RDX build channel')


def _account_temporary_folder():
    """The account's own temporary folder; one another account may write to is refused, as rdx_control refuses it."""
    output = subprocess.run(['/usr/bin/getconf', 'DARWIN_USER_TEMP_DIR'], check=True, capture_output=True,
                            text=True, timeout=5).stdout.strip()
    folder = Path(output)
    if not folder.is_absolute():
        raise RuntimeError('account temporary folder unavailable')
    info = folder.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.geteuid() or info.st_mode & 0o022:
        raise RuntimeError('unsafe RDX runtime directory')
    return folder


def _is_private(path):
    try:
        info = path.lstat()
    except OSError:
        return False
    return stat.S_ISDIR(info.st_mode) and info.st_uid == os.geteuid() and stat.S_IMODE(info.st_mode) == 0o700


if __name__ == '__main__':
    # For a script in another language: `python3 rdx_runtime.py <channel>` prints the directory.
    if len(sys.argv) != 2:
        raise SystemExit('usage: rdx_runtime.py development|release')
    print(runtime_directory(sys.argv[1]))
