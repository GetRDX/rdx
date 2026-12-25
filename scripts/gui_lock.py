#!/usr/bin/env python3
"""mkdir-based locks that keep GUI work on the two Macs and the Windows PC, and the build Mac's shared webrtc checkout,
from overlapping.

A lock is a directory. Whoever creates it holds it and immediately writes `<dir>/owner` as
`<holder-key> <acquired-unix-seconds> <expires-unix-seconds>`, with the expiry at most an hour ahead; rewriting that
line renews the hold. Only the holder removes `owner` and then the directory. A waiter polls every 20 s and may break
a lock only when its expiry is more than 5 minutes past, and must report that. A missing or malformed owner line is
never grounds for a break. Build Mac locks are taken over SSH with the same shell script. See docs/latency.md.
"""
import argparse
import json
import os
import re
import secrets
import shlex
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
POLL_SECONDS = 20
BREAK_AFTER_EXPIRY_SECONDS = 300
MAX_HOLD_SECONDS = 3600
LONG_WAIT_SECONDS = 1800
COMMAND_TIMEOUT_SECONDS = 60
# Name -> (machine, directory name). Build Mac paths are relative to that account's home.
# pc-gui covers any window on the Windows PC; it is kept on this Mac, which drives every PC session (latency_windows.py).
LOCKS = {'viewer-gui': ('local', 'viewer-gui.d'), 'build-gui': ('build', 'gui.d'), 'webrtc': ('build', 'webrtc.d'),
         'pc-gui': ('local', 'pc-gui.d')}
DEFAULT_REMOTE_DIR = 'rdx-build/locks'
KEY = re.compile(r'[A-Za-z0-9_.:@+-]{1,64}')
DIRECTORY = re.compile(r'[A-Za-z0-9_./-]{1,512}')

# One script for both machines, so the local tests exercise exactly what runs on the build Mac.
# Exit 3: the lock directory or owner file could not be written. Exit 4: the caller is not the holder.
SCRIPT = r'''set -u
set -f
op=$1
dir=${2%/}
[ -n "$dir" ] || dir=$2
key=${3:-}
seconds=${4:-0}
case $dir in /*) ;; *) dir="$HOME/$dir" ;; esac
owner="$dir/owner"
now=$(date +%s)
current() { head -n 1 "$owner" 2>/dev/null; }
case $op in
acquire)
    mkdir -p "$(dirname "$dir")" || exit 3
    if mkdir "$dir" 2>/dev/null; then
        tmp="$dir.owner.$$"
        if printf '%s %s %s\n' "$key" "$now" "$((now + seconds))" > "$tmp" && mv -f "$tmp" "$owner"; then
            echo "acquired $now"; exit 0
        fi
        rm -f "$tmp" "$owner"; rmdir "$dir" 2>/dev/null; exit 3
    fi
    echo "held $now"
    echo "owner $(current)" ;;
renew)
    cd "$dir" 2>/dev/null || { echo "lost $now"; exit 4; }
    line=$(head -n 1 owner 2>/dev/null)
    set -- $line
    if [ "$#" -ne 3 ] || [ "$1" != "$key" ]; then echo "lost $now"; exit 4; fi
    # Written beside the lock directory and renamed over the owner line inside the pinned directory,
    # so a reader never sees it half written, the directory never holds anything but the owner file,
    # and a broken-and-reacquired lock at the same path is never overwritten.
    tmp="$dir.owner.$$"
    if printf '%s %s %s\n' "$key" "$2" "$((now + seconds))" > "$tmp" && mv -f "$tmp" owner 2>/dev/null; then
        if [ . -ef "$dir" ]; then echo "renewed $now"; exit 0; fi
        rm -f owner; echo "lost $now"; exit 4
    fi
    rm -f "$tmp"
    if ! [ . -ef "$dir" ]; then echo "lost $now"; exit 4; fi
    exit 3 ;;
release)
    cd "$dir" 2>/dev/null || { echo "lost $now"; exit 4; }
    line=$(head -n 1 owner 2>/dev/null)
    set -- $line
    if [ "$#" -lt 1 ] || [ "$1" != "$key" ]; then echo "lost $now"; exit 4; fi
    claim="owner.rel.$$"
    mv owner "$claim" 2>/dev/null || { echo "lost $now"; exit 4; }
    line=$(head -n 1 "$claim" 2>/dev/null)
    set -- $line
    if [ "$#" -lt 1 ] || [ "$1" != "$key" ]; then
        ln "$claim" owner 2>/dev/null; rm -f "$claim"; echo "lost $now"; exit 4
    fi
    if ! [ . -ef "$dir" ]; then rm -f "$claim"; echo "lost $now"; exit 4; fi
    trash=$(mktemp -d "$dir.rm.XXXXXX") || { ln "$claim" owner 2>/dev/null; rm -f "$claim"; exit 3; }
    if ! mv "$dir" "$trash/lock" 2>/dev/null; then
        rmdir "$trash" 2>/dev/null
        ln "$claim" owner 2>/dev/null; rm -f "$claim"; echo "lost $now"; exit 4
    fi
    cd "$(dirname "$dir")" 2>/dev/null || cd /
    rm -f "$trash/lock/owner" "$trash/lock/$claim" && rmdir "$trash/lock" && rmdir "$trash"
    echo "released $now" ;;
break)
    cd "$dir" 2>/dev/null || { echo "changed $now"; exit 0; }
    line=$(head -n 1 owner 2>/dev/null)
    if [ -z "$line" ] || [ "$line" != "$key" ]; then echo "changed $now"; exit 0; fi
    claim="owner.brk.$$"
    mv owner "$claim" 2>/dev/null || { echo "changed $now"; exit 0; }
    line=$(head -n 1 "$claim" 2>/dev/null)
    if [ "$line" != "$key" ]; then
        ln "$claim" owner 2>/dev/null; rm -f "$claim"; echo "changed $now"; exit 0
    fi
    if [ -e owner ] || ! [ . -ef "$dir" ]; then
        rm -f "$claim"; echo "changed $now"; exit 0
    fi
    trash=$(mktemp -d "$dir.rm.XXXXXX") || { ln "$claim" owner 2>/dev/null; rm -f "$claim"; exit 3; }
    if ! mv "$dir" "$trash/lock" 2>/dev/null; then
        rmdir "$trash" 2>/dev/null
        ln "$claim" owner 2>/dev/null; rm -f "$claim"; echo "changed $now"; exit 0
    fi
    cd "$(dirname "$dir")" 2>/dev/null || cd /
    rm -f "$trash/lock/owner" "$trash/lock/$claim" && rmdir "$trash/lock" && rmdir "$trash"
    echo "broken $now" ;;
status)
    echo "now $now"
    if [ -d "$dir" ]; then echo "owner $(current)"; else echo "free"; fi ;;
*) exit 2 ;;
esac
'''


class LockError(RuntimeError):
    pass


class LockTimeout(LockError):
    pass


def parse_owner(line):
    """(holder, acquired, expires) from an owner line, or None for a missing or malformed one."""
    fields = (line or '').split()
    if len(fields) != 3 or not all(re.fullmatch(r'-?\d{1,12}', field) for field in fields[1:]):
        return None
    return fields[0], int(fields[1]), int(fields[2])


def is_breakable(owner, *, now):
    return owner is not None and now - owner[2] > BREAK_AFTER_EXPIRY_SECONDS


def holder_key(prefix):
    return f'{prefix}-{os.getpid()}-{secrets.token_hex(3)}'


def shell_runner(env=None):
    """Runs the lock script on this Mac."""
    def run(arguments):
        return _run(['/bin/sh', '-s', '--', *arguments], env)
    return run


def ssh_command(host, arguments):
    return ['ssh', '-o', 'BatchMode=yes', '-o', 'ConnectTimeout=15', host,
            '/bin/sh -s -- ' + ' '.join(shlex.quote(argument) for argument in arguments)]


def ssh_runner(host):
    """Runs the lock script on the build Mac under /bin/sh, whatever the account's login shell."""
    def run(arguments):
        return _run(ssh_command(host, arguments), None)
    return run


def _run(command, env):
    try:
        result = subprocess.run(command, input=SCRIPT, capture_output=True, text=True, env=env,
                                timeout=COMMAND_TIMEOUT_SECONDS)
    except (OSError, subprocess.TimeoutExpired) as error:
        raise LockError(f'lock command did not run: {type(error).__name__}') from error
    if result.returncode not in (0, 4):
        raise LockError(f'lock command failed ({result.returncode}): {result.stderr.strip()[-200:]}')
    return result.stdout


def _lines(output):
    """{first word: rest of line} for the script's output."""
    parsed = {}
    for line in output.splitlines():
        word, _, rest = line.partition(' ')
        parsed.setdefault(word, rest)
    return parsed


class Lock:
    def __init__(self, name, directory, *, holder, runner=None):
        if not KEY.fullmatch(holder):
            raise ValueError('a holder key is one short token')
        if not DIRECTORY.fullmatch(directory) or '..' in directory.split('/'):
            raise ValueError('a lock directory is a plain path')
        self.name, self.directory, self.holder = name, directory, holder
        self.runner = runner or shell_runner()
        self.held = False

    def attempt(self, seconds, record, log):
        """One try: True once held. Breaks the lock first when its expiry is more than five minutes past."""
        for _ in range(2):
            output = _lines(self.runner(['acquire', self.directory, self.holder, str(seconds)]))
            if 'acquired' in output:
                self.held = True
                return True
            now, line = int(output.get('held') or time.time()), output.get('owner', '')
            owner = parse_owner(line)
            if not is_breakable(owner, now=now):
                log(waiting_line(self.name, owner, line, now))
                return False
            if 'broken' not in _lines(self.runner(['break', self.directory, line.strip()])):
                return False
            expired = now - owner[2]
            record['broken'].append({'lock': self.name, 'holder': owner[0], 'expired_s': expired})
            log(f'{self.name}: broke the lock held by {owner[0]}, whose expiry passed {expired} s ago.')
        return False

    def acquire(self, seconds, *, poll_seconds=POLL_SECONDS, max_wait=None, log=None):
        return acquire_all([self], seconds, poll_seconds=poll_seconds, max_wait=max_wait, log=log)

    def renew(self, seconds):
        check_seconds(seconds)
        if 'renewed' not in _lines(self.runner(['renew', self.directory, self.holder, str(seconds)])):
            self.held = False
            raise LockError(f'{self.name}: not held by {self.holder}')

    def release(self):
        output = _lines(self.runner(['release', self.directory, self.holder]))
        self.held = False
        if 'released' not in output:
            raise LockError(f'{self.name}: not held by {self.holder}')

    def status(self):
        output = _lines(self.runner(['status', self.directory]))
        return {'lock': self.name, 'free': 'free' in output, 'owner': parse_owner(output.get('owner')),
                'raw': output.get('owner'), 'now': int(output.get('now') or 0)}


def waiting_line(name, owner, line, now):
    if owner is None:
        return f'{name}: held with an unreadable owner line ({line.strip()[:80]!r}); waiting.'
    return f'{name}: held by {owner[0]} until {owner[2]} ({owner[2] - now:+d} s); waiting.'


def check_seconds(seconds):
    if not 1 <= seconds <= MAX_HOLD_SECONDS:
        raise ValueError(f'a hold lasts 1 to {MAX_HOLD_SECONDS} s; renew for longer')


def _stderr(line):
    print(line, file=sys.stderr, flush=True)


def acquire_all(locks, seconds, *, poll_seconds=POLL_SECONDS, max_wait=None, log=None):
    """Takes every lock or none: holding one while waiting for another could deadlock two agents that take them in
    a different order. Waits as long as it takes unless max_wait is given (tests). A failed lock command never counts
    as held. Returns {'waited_s', 'broken': [...]}, where 'broken' lists every expiry-based break."""
    check_seconds(seconds)
    log = log or _stderr
    started = time.monotonic()
    record = {'waited_s': 0.0, 'broken': []}
    noted_long_wait = False
    while True:
        try:
            if all_or_none(locks, seconds, record, log):
                record['waited_s'] = round(time.monotonic() - started, 1)
                return record
        except LockError as error:
            log(f'{error}; retrying.')
        waited = time.monotonic() - started
        if max_wait is not None and waited >= max_wait:
            raise LockTimeout(f'gave up after {waited:.1f} s')
        if waited >= LONG_WAIT_SECONDS and not noted_long_wait:
            noted_long_wait = True
            log('Still waiting after 30 minutes; retrying until the locks are free.')
        time.sleep(poll_seconds)


def all_or_none(locks, seconds, record, log):
    taken = []
    try:
        for lock in locks:
            if not lock.attempt(seconds, record, log):
                break
            taken.append(lock)
        else:
            return True
    except BaseException:
        release_all(taken, log=log)
        raise
    release_all(taken, log=log)
    return False


def release_all(locks, *, log=None):
    """Releases every held lock; returns the failures instead of raising, so a run's own error stays visible."""
    failures = []
    for lock in locks:
        if not lock.held:
            continue
        try:
            lock.release()
        except LockError as error:
            failures.append(str(error))
            (log or _stderr)(f'Could not release {lock.name}: {error}')
    return failures


def renew_all(locks, seconds):
    for lock in locks:
        lock.renew(seconds)


def default_ssh_host(key='ssh_host'):
    """`key` (default ssh_host) from .codex/verification.local.json in this checkout, or in the main checkout of a worktree."""
    candidates = [ROOT]
    common = subprocess.run(['git', '-C', str(ROOT), 'rev-parse', '--path-format=absolute', '--git-common-dir'],
                            capture_output=True, text=True)
    if common.returncode == 0 and common.stdout.strip():
        candidates.append(Path(common.stdout.strip()).parent)
    for directory in candidates:
        config = directory / '.codex/verification.local.json'
        if config.exists():
            return json.loads(config.read_text()).get(key)
    return None


def default_local_dir():
    return f'/private/tmp/claude-{os.getuid()}/rdx-work/locks'


def make_locks(names, *, holder, local_dir=None, remote_dir=DEFAULT_REMOTE_DIR, ssh_host=None):
    locks = []
    for name in names:
        machine, directory = LOCKS[name]
        if machine == 'local':
            locks.append(Lock(name, f'{local_dir or default_local_dir()}/{directory}', holder=holder))
            continue
        host = ssh_host or default_ssh_host()
        if not host:
            raise SystemExit('--ssh-host is required for build Mac locks (or set ssh_host in .codex/verification.local.json)')
        locks.append(Lock(name, f'{remote_dir}/{directory}', holder=holder, runner=ssh_runner(host)))
    return locks


class _Terminated(BaseException):
    def __init__(self, signum):
        self.signum = signum
        super().__init__(f'terminated by signal {signum}')


def _terminate_process_group(child, *, grace=5):
    if child.poll() is not None:
        return
    for sig in (signal.SIGTERM, signal.SIGKILL):
        try:
            os.killpg(child.pid, sig)
        except ProcessLookupError:
            break
        try:
            child.wait(timeout=grace)
            return
        except subprocess.TimeoutExpired:
            continue
    if child.poll() is None:
        child.wait()


class Renewer:
    """Keeps held locks from expiring while a long command runs: renews them for `seconds` whenever less than
    `margin` of the last hold is left, checking every `interval` seconds (always strictly below `seconds / 2`)."""

    def __init__(self, locks, seconds, *, margin=300, interval=30, log=None, on_error=None):
        check_seconds(seconds)
        self.locks, self.seconds, self.margin = locks, seconds, margin
        # Scale the poll interval strictly below half the hold length so short holds (e.g. --seconds <= 30)
        # always renew well before expiry.
        self.interval = min(interval, seconds / 4)
        self.log = log or _stderr
        self.on_error = on_error
        self.renewed_at = time.monotonic()
        self.stop = threading.Event()
        self.failed = threading.Event()
        self.error = None
        self.thread = threading.Thread(target=self._loop, daemon=True)

    def _loop(self):
        while not self.stop.wait(self.interval):
            if time.monotonic() - self.renewed_at < self.seconds - self.margin:
                continue
            try:
                renew_all(self.locks, self.seconds)
                self.renewed_at = time.monotonic()
            except LockError as error:
                self.error = error
                self.failed.set()
                self.log(f'Could not renew: {error}')
                if self.on_error is not None:
                    self.on_error(error)
                return

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, exc_type, exc, tb):
        self.stop.set()
        self.thread.join()
        if exc_type is None and self.error is not None:
            raise self.error


def main(argv=None):
    argv = list(sys.argv[1:] if argv is None else argv)
    command = []
    if '--' in argv:
        index = argv.index('--')
        argv, command = argv[:index], argv[index + 1:]
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('action', choices=('acquire', 'renew', 'release', 'status', 'run'),
                        help='run takes the locks, runs the command after --, and releases them')
    parser.add_argument('locks', nargs='+', choices=tuple(LOCKS))
    parser.add_argument('--holder', help='your holder key (one token); release and renew need the same key')
    parser.add_argument('--seconds', type=int, default=MAX_HOLD_SECONDS, help='hold length, at most 3600')
    parser.add_argument('--local-dir', help=f'this Mac\'s lock directory (default {default_local_dir()})')
    parser.add_argument('--remote-dir', default=DEFAULT_REMOTE_DIR, help='build Mac lock directory, relative to home')
    parser.add_argument('--ssh-host', help='build Mac SSH alias (default: ssh_host in .codex/verification.local.json)')
    args = parser.parse_args(argv)
    if args.action == 'run' and not command:
        parser.error('run needs a command after --')
    holder = args.holder or (holder_key('gui-lock') if args.action in ('acquire', 'run') else None)
    if args.action in ('renew', 'release') and not holder:
        parser.error(f'{args.action} needs --holder')
    locks = make_locks(args.locks, holder=holder or 'status', local_dir=args.local_dir, remote_dir=args.remote_dir,
                       ssh_host=args.ssh_host)
    if args.action == 'status':
        for lock in locks:
            state = lock.status()
            print(f'{state["lock"]}: ' + ('free' if state['free'] else waiting_line(lock.name, state['owner'],
                                                                                    state['raw'] or '', state['now'])))
        return 0
    if args.action == 'release':
        for lock in locks:
            lock.held = True
        return 1 if release_all(locks) else 0
    if args.action == 'renew':
        renew_all(locks, args.seconds)
        return 0
    if args.action == 'acquire':
        record = acquire_all(locks, args.seconds)
        print(json.dumps({'holder': holder, 'locks': args.locks, **record}))
        return 0
    previous_sigterm = signal.getsignal(signal.SIGTERM)

    def _handle_sigterm(signum, _frame):
        # Ignore a second SIGTERM so teardown finishes terminating the child and releasing locks.
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        raise _Terminated(signum)

    signal.signal(signal.SIGTERM, _handle_sigterm)
    child = None
    try:
        acquire_all(locks, args.seconds)
        _stderr(f'Holding {", ".join(args.locks)} as {holder}.')
        try:
            with Renewer(locks, args.seconds) as renewer:
                child = subprocess.Popen(command, start_new_session=True)
                while child.poll() is None:
                    if renewer.failed.wait(0.05):
                        _terminate_process_group(child)
                        break
                return child.returncode
        except LockError:
            return 1
    except _Terminated as exc:
        if child is not None:
            _terminate_process_group(child)
        return 128 + exc.signum
    except KeyboardInterrupt:
        if child is not None:
            _terminate_process_group(child)
        return 128 + signal.SIGINT
    finally:
        if child is not None and child.poll() is None:
            _terminate_process_group(child)
        release_all(locks)
        signal.signal(signal.SIGTERM, previous_sigterm)


if __name__ == '__main__':
    sys.exit(main())
