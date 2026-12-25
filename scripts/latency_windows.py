#!/usr/bin/env python3
"""Windows ends for the latency bench (docs/latency-windows.md). DIAGNOSTIC ONLY: no Windows pair can be decided.

Direction host: this Mac's RDX app against the development host on the Windows PC, whose Media Foundation hardware
encoder sends H.264. It is the one direction: the PC as the viewer ran the retired Electron viewer, and the Windows app
has no latency probe. Reports carry latency_bench's keys, so `latency_decide.py --reports DIR --diagnostic` and
latency_compare.py read them. The pre-registered rule's validity
checks (b) (the host's vm.loadavg) and (c) (the macOS desktop present probe on the viewer) cannot be met with a Windows
end as written, so every report and every printed table says DIAGNOSTIC, and latency_decide.py is not changed.

The driver runs here; Python on the PC is only a Store stub. PowerShell scripts from scripts/latency/windows are
uploaded over SSH into a per-run directory on the PC and removed with it. Anything that needs the PC's display (the
responder, starting and stopping the host) runs in the console session through a disposable scheduled task that is
always deleted. Sampling and file work run in session 0 over SSH and are read-only. The target is never recorded;
addresses are parsed in memory only.

Commands: preflight, build-responder, check-samplers, run (one run, e.g. a smoke) and console (one program in the
console session, for the hardware probes of the Windows Direct host design). The app has one arm, Direct, so there are
no A/B pairs.
"""
import argparse
import contextlib
import dataclasses
import hashlib
import ipaddress
import json
import math
import os
import re
import secrets
import subprocess
import sys
import tempfile
import threading
import time
from datetime import datetime, timezone
from pathlib import Path

import gui_lock
import latency_bench as bench
import latency_decide as decide
import latency_path
import latency_suite as suite
import windows_work_root

ROOT = bench.ROOT
WINDOWS_SCRIPTS = ROOT / 'scripts/latency/windows'
RESPONDER_SOURCE = ROOT / 'scripts/latency/responder_win.cpp'
WORK_ROOT = 'D:\\rdx-work'
PC_ROOT = WORK_ROOT + '\\latency'
PLATFORM_PAIRS = {'host': 'macos-arm64/windows'}
# The arm every run records: the RDX app's one.
ARM = bench.ARM
DIAGNOSTIC = ('DIAGNOSTIC: a Windows pair cannot be decided (the rule\'s validity checks (b) and (c) need the macOS host '
              'load average and the macOS desktop present probe); numbers only, no decision')
MIN_FREE_GB = 2.0
MIN_IDLE_MINUTES = 10
# A node process counts as build load only above this share of one core over preflight.ps1's sample: the PC also runs
# long-lived node apps (tray helpers, local servers) that sit idle, while a build's node keeps a core busy.
NODE_BUSY_PERCENT = 20.0
IDLE_WAIT_SECONDS = 1800
IDLE_POLL_SECONDS = 60
# The share of the physical (wired + Wi-Fi) byte delta an adapter must carry to be named the WebRTC media adapter.
MEDIA_SHARE = 0.9
SAMPLE_EVERY_S = int(latency_path.SAMPLE_INTERVAL_S)
DIRECT_PORT = latency_path.DIRECT_PORT
TOKEN = re.compile(r'[A-Za-z0-9_.:\\-]+')
COMPONENT = re.compile(r'rdx-host-[a-z0-9-]{1,120}')
# The parameters the driver passes to each script (the task roles get theirs from task.ps1).
SCRIPT_PARAMETERS = {
    'task.ps1': ('Action', 'RunDir', 'Role', 'Limit', 'Task'),
    'watch.ps1': ('Role', 'Seconds', 'PathEvery', 'RunDir'),
    'preflight.ps1': ('Firewall',),
    'process.ps1': ('Action', 'Id', 'Name'),
    'hostlog.ps1': ('Action', 'Offset'),
    'build_responder.ps1': ('RunDir', 'Hash'),
    'responder.ps1': ('ArgsFile', 'ResultFile'),
    'host.ps1': ('ArgsFile', 'ResultFile'),
    'console.ps1': ('ArgsFile', 'ResultFile'),
}
# watch.ps1's role, as latency_bench's CPU role.
CPU_ROLES = {'host': 'host'}
RESPONDER_NAME = 'rdx-latency-responder'
# The host owner's task outlives a whole session, waits for an idle PC included; the host gets this long to listen.
HOST_OWNER_LIMIT_S = 6 * 3600
HOST_START_S = 120
# The console role: the task outlives its program by this long (killing the process tree, writing the result), and a
# probe may include a compile, so the limit is generous. The owner's client directory is never a place to run in.
CONSOLE_MARGIN_S = 90
CONSOLE_MAX_SECONDS = 7200
OWNER_CLIENT = 'rdx-client'
PROBE_EVIDENCE = ROOT / '.codex/evidence/s5-probes'
LABEL = re.compile(r'[A-Za-z0-9_.-]{1,32}')
USER_DIRECTORY = re.compile(r'(?i)\b([A-Z]:\\Users\\)[^\\\r\n"\']+')
# What a call to the PC raises when SSH drops, a script prints no result, or a local file step fails.
FAILURES = (RuntimeError, ValueError, subprocess.SubprocessError, OSError)


# ---- preflight (pure) ----

def parse_idle_minutes(text):
    """`query user`'s IDLE TIME in minutes: none or . (under a minute), N, H:MM or D+H:MM; None otherwise."""
    if text in ('none', '.'):
        return 0
    match = re.fullmatch(r'(?:(\d+)\+)?(?:(\d+):)?(\d+)', text or '')
    if not match:
        return None
    days, hours, minutes = (int(group or 0) for group in match.groups())
    return days * 1440 + hours * 60 + minutes


def idle_minutes(facts):
    console = facts.get('console')
    return parse_idle_minutes(console.get('idle')) if isinstance(console, dict) else None


def names(value):
    """PowerShell writes a one-element array as a bare string; both mean a list of names."""
    if value is None:
        return []
    return [value] if isinstance(value, str) else list(value)


def preflight_reasons(facts, *, component=None):
    """Why the PC may not run a session now, from preflight.ps1's facts: names and numbers only. The owner-idle check is
    separate (idle_minutes), because it is polled. The host also needs its firewall rules."""
    reasons = []
    tools = set(names(facts.get('build_tools')))
    node_cpu = facts.get('node_cpu')
    node_cpu = node_cpu if isinstance(node_cpu, list) else [node_cpu]
    if any((decide.number(cpu) or 0) >= NODE_BUSY_PERCENT for cpu in node_cpu):
        tools.add('node')
    tools = sorted(tools)
    if tools:
        reasons.append(f'foreign build tools running: {", ".join(tools)}')
    console = facts.get('console')
    if not isinstance(console, dict):
        reasons.append('no console session')
    elif console.get('state') != 'Active':
        reasons.append(f'console session is {console.get("state")}, not Active')
    if facts.get('logonui'):
        reasons.append('LogonUI.exe runs (the PC is locked)')
    free = decide.number(facts.get('c_free_gb'))
    if free is None or free < MIN_FREE_GB:
        reasons.append(f'{free if free is None else f"{free:.2f}"} GB free on C:, under {MIN_FREE_GB:.1f} GB')
    if facts.get('same_user') is not True:
        reasons.append('the SSH user is not the console user, so %LOCALAPPDATA% differs')
    reasons += firewall_reasons(facts.get('firewall') or [], component,
                                shielded=facts.get('firewall_shielded') is not False)
    return reasons


# Preflight failures that pass by themselves: another build, a locked or disconnected console. Anything else (C: space,
# the SSH user, the firewall) needs someone to act.
TRANSIENT_REASONS = ('foreign build tools', 'console session', 'no console session', 'LogonUI')


def preflight_verdict(facts, reasons, *, require_idle):
    """'go', 'wait' (only transient reasons, or the owner not idle long enough) or 'stop'."""
    if any(not reason.startswith(TRANSIENT_REASONS) for reason in reasons):
        return 'stop'
    if reasons:
        return 'wait'
    idle = idle_minutes(facts)
    if require_idle and (idle is None or idle < MIN_IDLE_MINUTES):
        return 'wait'
    return 'go'


def persistent_direct_media(facts):
    """A persistent RDX_DIRECT_MEDIA (user or machine). The viewer task sets or removes it in its own environment, so it
    never decides an arm; it is reported and never changed."""
    value = facts.get('persistent_direct_media') or {}
    return {'user': value.get('user'), 'machine': value.get('machine')}


def check_component(name):
    """The host component directory under %LOCALAPPDATA%\\RDX\\development\\components, named exactly."""
    if not isinstance(name, str) or not COMPONENT.fullmatch(name):
        raise ValueError('--component must name the host component directory exactly, e.g. '
                         'rdx-host-development-win32-x64-<archive_sha256 from host-catalog.json>')
    return name


def covers_port(text):
    for part in (text or '').split(','):
        part = part.strip()
        if part == 'Any' or part == DIRECT_PORT:
            return True
        low, _, high = part.partition('-')
        if high and low.isdigit() and high.isdigit() and int(low) <= int(DIRECT_PORT) <= int(high):
            return True
    return False


def covers(rule, components, protocol):
    """Whether an enabled inbound rule for one of `components` applies to `protocol` on port 49379 on Private
    networks. A narrowed rule (`scoped`, judged as `rdx host` judges it, docs/cli.md) or one without the field never
    applies."""
    profile = rule.get('profile') or ''
    return (rule.get('component') in components and rule.get('enabled') is True and rule.get('direction') == 'Inbound'
            and rule.get('scoped') is False and rule.get('protocol') in (protocol, 'Any')
            and covers_port(rule.get('local_port')) and ('Any' in profile or 'Private' in profile))


def firewall_reasons(rules, component, *, shielded=False):
    """Gate 0 for direction host: enabled inbound allow rules for the exact host component, for TCP and for UDP on port
    49379 (or Any) and the Private profile, no block rule for it or for any program (a block rule wins), and the
    Private profile not blocking all incoming connections. Agents never change the firewall; the owner runs
    `rdx host allow-firewall`."""
    command = 'the owner runs `rdx host allow-firewall` with the measured rdx.exe (UAC approval)'
    if shielded:
        return ['Windows Defender Firewall blocks all incoming connections on Private networks, so no rule admits the '
                'host until the owner turns that off']
    blocks = [rule for rule in rules if rule.get('action') == 'Block'
              and any(covers(rule, (component, 'any'), protocol) for protocol in ('TCP', 'UDP'))]
    if blocks:
        return [f'a firewall block rule applies to the host; it wins over any allow rule, so {command} cannot help '
                'until the owner removes it']
    allows = [rule for rule in rules if rule.get('action') == 'Allow']
    missing = [protocol for protocol in ('TCP', 'UDP') if not any(covers(rule, (component,), protocol) for rule in allows)]
    if missing:
        return [f'no inbound allow rule for the host component on {" and ".join(missing)} {DIRECT_PORT}; '
                f'do not start the host: {command}']
    return []


# ---- the Windows end's path classes (pure) ----

def adapter_kind(interface_type, media, tailscale):
    """Tailscale's adapter is tailscale; IfType 71 or 802.11 / wireless media is wifi; IfType 6 or 802.3 is wired;
    anything else (other tunnels, loopback, virtual switches without 802.3) is other."""
    if tailscale:
        return 'tailscale'
    media = (media or '').lower()
    if interface_type == 71 or '802.11' in media or 'wireless' in media:
        return 'wifi'
    if interface_type == 6 or '802.3' in media:
        return 'wired'
    return 'other'


def usable_address(text):
    """The address as a canonical string, or None for a wildcard, loopback or unparsable one."""
    try:
        address = ipaddress.ip_address((text or '').split('%', 1)[0])
    except ValueError:
        return None
    return None if address.is_unspecified or address.is_loopback else str(address)


class WindowsEndSamples:
    """The Windows host's end of a run, in memory only, in the shape latency_path.path_hygiene reads: summarized() and
    wifi_mb(). Windows reports no per-socket bytes, so:
    - the host's Direct socket (local port 49379) is bound to the exact target address, so it takes the kind of the
      adapter owning that address, with that adapter's byte delta;
    - the WebRTC media adapter is the adapter, among those owning an address of the process's UDP endpoints, that
      carried at least 90 % of the physical byte delta.
    Tailscale is tested first: its bytes cross a physical underlay too, so a share of wired + Wi-Fi + Tailscale would
    never reach 90 % for a Tailscale run. Without such an adapter the kind is unknown, with the physical delta."""

    def __init__(self):
        self.adapters, self.owners, self.endpoints = {}, {}, {}
        self.counters = {'start': {}, 'end': {}}

    def kind_of(self, address):
        address = usable_address(address)
        if address is None:
            return None, None
        index = self.owners.get(address)
        if latency_path.tailscale_address(address):
            return 'tailscale', index
        return (self.adapters.get(index), index) if index is not None else (None, None)

    def delta(self, index):
        start, end = self.counters['start'].get(index), self.counters['end'].get(index)
        if start is None or end is None:
            return None
        return max(end[0] - start[0], 0), max(end[1] - start[1], 0)

    def kind_delta(self, kinds):
        """(bytes in, bytes out) over every adapter of these kinds, or None without both counter sets."""
        if not self.counters['start'] or not self.counters['end']:
            return None
        total = [0, 0]
        for index, kind in self.adapters.items():
            moved = self.delta(index) if kind in kinds else None
            if moved:
                total[0] += moved[0]
                total[1] += moved[1]
        return tuple(total)

    def share(self, candidates):
        """(kind, (bytes in, bytes out)) of the candidate adapter ({index: kind}) that carried at least MEDIA_SHARE of
        the physical byte delta, Tailscale's first; ('unknown', the physical delta) when none did, and ('unknown',
        (0, 0)) without both counter sets."""
        physical = self.kind_delta(('wired', 'wifi'))
        if physical is None:
            return 'unknown', (0, 0)
        for index, kind in sorted(candidates.items(), key=lambda item: item[1] != 'tailscale'):
            moved = self.delta(index)
            if moved and sum(physical) and sum(moved) >= MEDIA_SHARE * sum(physical):
                return kind, moved
        return 'unknown', physical

    def direct(self):
        found = [(seen, address, port) for (_, address, port), seen in self.endpoints.items()
                 if port == DIRECT_PORT and usable_address(address)]
        if not found:
            return None
        kind, index = self.kind_of(max(found)[1])
        moved = self.delta(index) if index is not None else None
        return (DIRECT_PORT, '*', kind or 'other', *(moved or (0, 0)))

    def webrtc(self):
        candidates = {}
        for _, address, port in self.endpoints:
            if port == DIRECT_PORT:
                continue
            kind, index = self.kind_of(address)
            if kind and index is not None:
                candidates[index] = kind
        kind, moved = self.share(candidates)
        return ('*', '*', kind, *moved)

    def summarized(self):
        """[(local port, remote port, kind, bytes in, bytes out)], busiest first; no address leaves this object."""
        found = [item for item in (self.direct(), self.webrtc()) if item]
        return sorted(found, key=lambda item: -(item[3] + item[4]))

    def wifi_mb(self):
        moved = self.kind_delta(('wifi',))
        return None if moved is None else round(sum(moved) / 1e6, 2)


@dataclasses.dataclass
class Watched:
    cpu: list
    lookup: str
    samples: WindowsEndSamples
    busy: dict
    done: bool


def parse_cpu_row(fields):
    """(pid, role, cpu seconds) from 'c <pid> <ppid> <seconds> <role>', or None."""
    if len(fields) != 5 or not fields[1].isdigit() or not fields[2].isdigit() or fields[4] not in CPU_ROLES:
        return None
    try:
        seconds = float(fields[3])
    except ValueError:
        return None
    return (int(fields[1]), CPU_ROLES[fields[4]], seconds) if math.isfinite(seconds) and seconds >= 0 else None


def parse_watch(lines):
    """watch.ps1's output: CPU samples stamped by the watcher's own clock (SSH may deliver them in bursts), the host's
    path samples, and the CPU busy share at start and end."""
    samples, cpu, current = WindowsEndSamples(), [], {}
    busy, lookup, done = {'start': None, 'end': None}, None, False
    for line in lines:
        head, _, rest = line.partition(' ')
        fields = line.split()
        if head == 'c':
            row = parse_cpu_row(fields)
            if row:
                current[row[0]] = (row[1], row[2])
        elif head == '@':
            if rest.isdigit():
                cpu.append((int(rest) / 1000, current))
            current = {}
        elif head == 'lookup' and len(fields) == 2:
            lookup = lookup or fields[1]
        elif head == '~done':
            done = True
        else:
            parse_path_line(samples, busy, fields)
    return Watched(cpu, lookup, samples, busy, done)


def parse_path_line(samples, busy, fields):
    head = fields[0] if fields else ''
    if head == '~a' and len(fields) >= 4 and fields[1].isdigit() and fields[2].isdigit():
        samples.adapters[int(fields[1])] = adapter_kind(int(fields[2]), ' '.join(fields[4:]), fields[3] == '1')
    elif head == '~ip' and len(fields) == 3 and fields[1].isdigit():
        address = usable_address(fields[2])
        if address:
            samples.owners[address] = int(fields[1])
    elif head == '~u' and len(fields) == 4 and fields[3].isdigit():
        key = (fields[1], fields[2], fields[3])
        samples.endpoints[key] = samples.endpoints.get(key, 0) + 1
    elif head == '~s' and len(fields) == 5 and fields[1] in samples.counters and all(map(str.isdigit, fields[2:])):
        samples.counters[fields[1]][int(fields[2])] = (int(fields[3]), int(fields[4]))
    elif head == '~busy' and len(fields) == 3 and fields[1] in busy and fields[2].isdigit():
        busy[fields[1]] = int(fields[2])


def complete_records(text):
    """The text up to its last newline: the writer may be writing the next line."""
    cut = text.rfind('\n')
    return text[:cut + 1] if cut >= 0 else ''


# ---- commands (pure) ----

class Pc:
    """The Windows PC over SSH (its OpenSSH shell is cmd.exe), optionally through a jump host. It runs the system ssh
    and scp with the user's own config, because a wrapper put first on PATH to reach the build Mac's wired address
    (see docs/latency-windows.md) reads a config that knows only the build Mac."""

    def __init__(self, host, jump=None):
        self.host, self.jump = host, jump
        # The session-1 tasks this driver started and the PC has not yet confirmed deleted (see Task).
        self.registered = set()
        self.work_root_is_private = False

    def options(self):
        return ['-o', 'BatchMode=yes', '-o', 'ConnectTimeout=15'] + (['-o', f'ProxyJump={self.jump}'] if self.jump else [])

    def ssh_command(self, remote):
        return ['/usr/bin/ssh', *self.options(), self.host, remote]

    def scp_command(self, files, remote_dir):
        return ['/usr/bin/scp', '-q', *self.options(), *map(str, files), f'{self.host}:{remote_dir.replace(chr(92), "/")}/']

    def run(self, remote, *, timeout=120, check=True):
        result = subprocess.run(self.ssh_command(remote), capture_output=True, timeout=timeout)
        if check and result.returncode:
            raise RuntimeError(f'PC command failed ({result.returncode}): '
                               f'{mask_addresses(result.stderr.decode(errors="replace")).strip()[-300:]}')
        return result.stdout.decode(errors='replace')

    def json(self, remote, *, timeout=120):
        """The last line of a script's output as JSON; a script that exits non-zero still prints why."""
        text = self.run(remote, timeout=timeout, check=False)
        for line in reversed(text.splitlines()):
            if line.strip().startswith('{'):
                return json.loads(line)
        raise RuntimeError('PC script printed no result')

    def secure_work_root(self):
        """Makes the work root private to its owner, SYSTEM and Administrators, or raises. Everything this driver
        keeps on the PC lies under it, and a root that inherits the drive's grants lets any account on the PC change
        the responder program that is trusted by its name. Done before anything is made there, once per PC."""
        if self.work_root_is_private:
            return
        answers = []
        try:
            changed = windows_work_root.secure_root(self.sender(answers), WORK_ROOT)
        except windows_work_root.RootRefused as refusal:
            # A command that failed may be a dropped connection, which the refusal alone would not say.
            raise RuntimeError(f'{refusal}' + (f' ({answers[-1]})' if answers else '')) from None
        self.work_root_is_private = True
        if changed:
            print(f'made {WORK_ROOT} on the PC private to its owner, SYSTEM and Administrators; what was in it before '
                  'is not judged again, so a program or folder you do not trust there is better removed',
                  file=sys.stderr)

    def sender(self, answers):
        """`run` as windows_work_root sends its lines: (exit status, output lines), a failure kept in `answers`."""
        def send(line):
            try:
                return 0, self.run(line).splitlines()
            except RuntimeError as failure:
                answers.append(str(failure))
                return 1, []

        return send

    def owns_trusted(self, path):
        """Whether a file on the PC is owned by SYSTEM, Administrators or the account this driver runs as."""
        return windows_work_root.path_owner_is_trusted(self.sender([]), path)

    def upload(self, files, remote_dir):
        result = subprocess.run(self.scp_command(files, remote_dir), capture_output=True, timeout=120)
        if result.returncode:
            raise RuntimeError(f'upload to the PC failed ({result.returncode})')


ADDRESS = re.compile(r'\b\d{1,3}(?:\.\d{1,3}){3}\b|\b[0-9a-fA-F]{0,4}(?::[0-9a-fA-F]{0,4}){2,}\b')


def mask_addresses(text):
    """ssh names the address it failed to reach; errors end up in reports, which never hold one."""
    return ADDRESS.sub('<address>', text)


def powershell(script, **params):
    """Runs an uploaded .ps1 with -File, passing only parameters its param block declares (SCRIPT_PARAMETERS, which a
    test checks against the scripts). Every value must be a plain token, because cmd.exe parses the line first."""
    words = ['powershell', '-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', script]
    declared = SCRIPT_PARAMETERS.get(script.rpartition('\\')[2], ())
    for name, value in params.items():
        text = str(value)
        if name not in declared:
            raise ValueError(f'{script.rpartition(chr(92))[2]} declares no -{name}')
        if not TOKEN.fullmatch(text):
            raise ValueError(f'{name} must be a plain token for the PC')
        words += [f'-{name}', text]
    if not TOKEN.fullmatch(script):
        raise ValueError('the script path must be a plain token for the PC')
    return ' '.join(words)


def responder_hash(source):
    return hashlib.sha256(source).hexdigest()[:16]


# ---- reports (pure) ----

@dataclasses.dataclass(frozen=True)
class RunIdentity:
    direction: str
    label: str
    input: str
    pattern: str
    trials: int
    arm: str
    pair: int
    runtime_class: str
    window: dict = None
    settle_ms: int = 0
    require_direct: bool = False
    attempt: int = 1

    @property
    def mode(self):
        return f'{self.input}/{self.pattern}'

    @property
    def slot(self):
        return f'{self.mode}#{self.pair}/{self.arm}'

    @property
    def timeout_ms(self):
        return bench.LAYOUTS[self.pattern]['timeout_ms']


def build_report(identity, *, run_id, started, cli_version=None, responder_ready=None, summary=None, events=(),
                 locks=None, cpu=None, hygiene=None, host_load=None, host_cpu_busy=None, host_stages=None,
                 host_stages_reason=None, desktop=None, error=None, journal_closed=None, cleanup_errors=(),
                 extra=None):
    """A run report with latency_bench's keys and the A/B identity, so latency_decide.py and latency_compare.py read it
    unchanged. A Windows host has no load average and no desktop check of its own; its stages come from its latency file
    (`read_host_stages`), and `windows_host` says they were not read."""
    windows_host = identity.direction == 'host'
    events = list(events)
    report = {
        'schema_version': 1, 'diagnostic': True, 'direction': identity.direction, 'run_id': run_id,
        'label': identity.label, 'input': identity.input, 'pattern': identity.pattern,
        'timeout_ms': identity.timeout_ms, 'trials': identity.trials, 'arm': identity.arm, 'pair': identity.pair,
        'slot': identity.slot, 'attempt': identity.attempt, 'runtime_class': identity.runtime_class,
        'extension': False, 'platform_pair': PLATFORM_PAIRS[identity.direction],
        'host_load': None if windows_host else host_load, 'host_cpu_busy': host_cpu_busy,
        'path_hygiene': hygiene, 'settle_ms': identity.settle_ms, 'require_direct': identity.require_direct,
        'started_at': started, 'cli_version': cli_version, 'responder_ready': responder_ready,
        'window_requested': identity.window, 'surface': (summary or {}).get('surface'), 'locks': locks,
        'host_stages': host_stages,
        'host_stages_reason': host_stages_reason or ('windows_host' if windows_host and not host_stages else None),
        'cpu': cpu, 'desktop': desktop or ({'not_run': 'diagnostic'} if windows_host else {'unsupported': 'windows-viewer'}),
        'journal_closed': journal_closed, 'error': error, 'cleanup_errors': list(cleanup_errors),
        'summary': summary or bench.summarize(events, []), 'events': events,
    }
    report.update(extra or {})
    return report


# ---- the Windows host's latency file (docs/superpowers/specs/2026-10-11-windows-direct-host-design.md, section 4.11) ----

def parse_host_latency_log(text):
    """[(seconds on the host's clock, parsed line)] for each complete line `<now_us> <dm_ stages>`. A line that is
    not stamped, or holds anything but dm_ stages, is dropped: the file holds numbers only."""
    found = []
    for line in complete_records(text).splitlines():
        stamp, _, message = line.partition(' ')
        parsed = bench.parse_latency_line(message)
        if stamp.isdigit() and bench.is_dm_line(parsed):
            found.append((int(stamp) / 1e6, parsed))
    return found


def windows_host_stages(lines):
    """The host's stages from the file's lines, or None. A session writes its lines together when it ends, all with
    one stamp, so the last burst (lines within DM_LINE_GAP_S of each other) is merged, oldest first. `after_run` is
    true: the caller reads only what was written after the run began."""
    if not lines:
        return None
    burst = [lines[-1]]
    for earlier in reversed(lines[:-1]):
        if burst[0][0] - earlier[0] > bench.DM_LINE_GAP_S:
            break
        burst.insert(0, earlier)
    parsed = [line for _, line in burst]
    return {'groups': {name: group for line in parsed for name, group in line['groups'].items()},
            'scalars': {name: value for line in parsed for name, value in line['scalars'].items()},
            'ignored_tokens': sum(line['ignored_tokens'] for line in parsed), 'lines': len(lines), 'after_run': True}


def host_log_size(run):
    return int(run.ps('hostlog.ps1', Action='size')['size'])


# A session's lines are written one after another: after the first poll that finds any, the file is read once more.
HOST_LINE_RECHECK_SECONDS = 1


def read_host_stages(run, offset, *, wait=bench.HOST_LINE_WAIT_SECONDS, sleep=time.sleep, clock=time.monotonic):
    """(stages, reason): the host's stages from the bytes its latency file gained after `offset`, waiting up to `wait`
    seconds for the session's lines. A poll between two of a session's line writes would merge a partial set, so the
    first hit is followed by one short re-read. Reasons: log_read_failed (the PC did not answer), log_rotated (the file
    shrank: its older half is not read), no_line."""
    deadline = clock() + wait
    while True:
        try:
            stages, reason = host_stages_since(run, offset)
            if stages:
                sleep(HOST_LINE_RECHECK_SECONDS)
                stages, reason = host_stages_since(run, offset)
        except FAILURES:
            return None, 'log_read_failed'
        if stages or reason == 'log_rotated':
            return stages, reason
        if clock() >= deadline:
            return None, 'no_line'
        sleep(3)


def host_stages_since(run, offset):
    """(stages, reason) from what the file holds after `offset` now: reason is log_rotated when it shrank, else None."""
    size = host_log_size(run)
    if size < offset:
        return None, 'log_rotated'
    if size == offset:
        return None, None
    text = run.pc.run(powershell(run.path('hostlog.ps1'), Action='read', Offset=offset), timeout=180)
    return windows_host_stages(parse_host_latency_log(text)), None


def failed_report(identity, error):
    """A run that measured nothing: recorded with its identity and the error, with no events."""
    return build_report(identity, run_id=secrets.token_hex(16),
                        started=datetime.now(timezone.utc).isoformat(timespec='seconds'), error=error)


def cpu_report(lookup, *sample_sets):
    roles = {}
    for samples in sample_sets:
        roles.update(bench.cpu_usage(samples))
    return {'interval_s': bench.CPU_INTERVAL_SECONDS, 'host_lookup': lookup, 'roles': roles}


# ---- the PC: run directories, tasks, the watcher, the responder, the host (hardware; not unit tested) ----

class PcRun:
    """A directory on the PC holding this run's scripts and files; removed whole when the run ends."""

    def __init__(self, pc, name, scripts):
        self.pc, self.dir = pc, f'{PC_ROOT}\\{name}'
        if not TOKEN.fullmatch(self.dir):
            raise ValueError('a PC run directory is a plain token')
        pc.secure_work_root()
        pc.run(f'mkdir {self.dir}')
        try:
            pc.upload([WINDOWS_SCRIPTS / script for script in scripts], self.dir)
        except BaseException:
            with contextlib.suppress(*FAILURES):
                self.remove()
            raise

    def path(self, name):
        return f'{self.dir}\\{name}'

    def ps(self, script, *, timeout=120, **params):
        return self.pc.json(powershell(self.path(script), **params), timeout=timeout)

    def put(self, name, data):
        """Uploads bytes as `name`; the local copy lives only in a temporary directory deleted at once."""
        with tempfile.TemporaryDirectory(prefix='rdx-latency-windows-') as directory:
            path = Path(directory) / name
            path.write_bytes(data)
            self.pc.upload([path], self.dir)

    def touch(self, name):
        self.pc.run(f'type nul > {self.path(name)}', check=False)

    def remove(self):
        self.pc.run(f'rmdir /s /q {self.dir}', check=False)


class Task:
    """A disposable session-1 task (task.ps1) running <role>.ps1 from the run directory.

    task.ps1 refuses to start while any rdx-lat-* task is registered, so a task that a dropped SSH connection left
    registered would refuse every later run and the host's stop. The PC object therefore keeps the name of every task
    this driver started until the PC confirms it deleted, and each start first deletes those leftovers by name."""

    def __init__(self, run, role, arguments, limit, *, owner=False):
        """An `owner` task (the host owner's) runs for the whole session beside the others, so it is never counted
        as a leftover that a later start deletes."""
        self.run, self.role, self.name = run, role, None
        delete_leftover_tasks(run)
        run.put(f'{role}-args.json', json.dumps(arguments).encode())
        reply = run.ps('task.ps1', Action='start', RunDir=run.dir, Role=role, Limit=int(limit))
        if not reply.get('started'):
            raise RuntimeError(f'the session-1 {role} task did not start ({reply.get("reason")}); another rdx-lat-* task '
                               'may be registered')
        self.name = reply.get('task')
        if self.name and not owner:
            run.pc.registered.add(self.name)

    def finish(self, wait):
        """Waits up to `wait` seconds, then stops it; always deletes it. Returns task.ps1's reply. When the call fails,
        the task is deleted by name instead, and the failure is raised."""
        try:
            reply = self.run.ps('task.ps1', timeout=wait + 120, Action='finish', RunDir=self.run.dir, Role=self.role,
                                Limit=int(wait))
        except FAILURES:
            with contextlib.suppress(*FAILURES):
                delete_task(self.run, self.name, role=self.role)
            raise
        self.run.pc.registered.discard(self.name)
        return reply


def delete_task(run, name, *, role=None):
    """Stops and deletes this driver's task `name` (or the run's task for `role`) through the run's task.ps1, and
    forgets it once the PC reports it gone."""
    params = {'Task': name} if name else {'Role': role}
    reply = run.ps('task.ps1', Action='clean', RunDir=run.dir, **params)
    if reply.get('remaining') is False:
        run.pc.registered.discard(name)
    return reply


def delete_leftover_tasks(run):
    """Deletes every task this driver started that the PC has not confirmed deleted; raises when one stays."""
    for name in sorted(run.pc.registered):
        if delete_task(run, name).get('remaining') is not False:
            raise RuntimeError(f'the PC task {name}, which this driver started, is still registered')


class Watcher:
    """watch.ps1 over one SSH connection, read on a thread. Its lines hold addresses, so they stay in memory."""

    def __init__(self, run, seconds):
        self.run, self.lines = run, []
        command = powershell(run.path('watch.ps1'), Role='host', Seconds=int(seconds), PathEvery=SAMPLE_EVERY_S,
                             RunDir=run.dir)
        self.process = subprocess.Popen(run.pc.ssh_command(command), stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                        text=True)
        self.thread = threading.Thread(target=self._read, daemon=True)
        self.thread.start()

    def _read(self):
        for line in self.process.stdout:
            self.lines.append(line.rstrip('\r\n'))

    def ended(self):
        """Whether the watcher's process ended; once it has, every line it printed has been read, so a check made
        after this sees its last lines."""
        if self.process.poll() is None:
            return False
        self.thread.join(timeout=10)
        return True

    def wait_ready(self, seconds=60):
        """Until the watcher noted the processes already running, so the run's own count as new."""
        deadline = time.monotonic() + seconds
        while '~ready' not in self.lines:
            if (self.ended() and '~ready' not in self.lines) or time.monotonic() > deadline:
                raise RuntimeError('the PC sampler did not start')
            time.sleep(0.5)

    def finish(self, timeout=90):
        """Asks the watcher to take its last samples (unless it already ended) and returns what it saw."""
        if '~done' not in self.lines:
            self.run.touch('stop')
        try:
            self.process.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            self.process.terminate()
            self.process.wait(timeout=10)
        self.thread.join(timeout=10)
        self.process.stdout.close()
        return parse_watch(list(self.lines))


def ensure_responder(pc):
    """The responder's executable on the PC, built once per source hash with cl /W4 /WX."""
    source = RESPONDER_SOURCE.read_bytes()
    digest = responder_hash(source)
    exe = f'{PC_ROOT}\\{RESPONDER_NAME}-{digest}.exe'
    pc.secure_work_root()
    if 'cached' in pc.run(f'if exist {exe} echo cached', check=False):
        # A file another account owns can rewrite its own access list, whatever the root grants now.
        if not pc.owns_trusted(exe):
            raise RuntimeError(f'the cached responder {exe} is owned by an account other than this one, SYSTEM and '
                               'Administrators; delete it from an elevated prompt and run again')
        return exe
    run = PcRun(pc, f'build-{digest}', ['build_responder.ps1'])
    try:
        run.put('responder_win.cpp', source)
        reply = run.ps('build_responder.ps1', timeout=900, RunDir=run.dir, Hash=digest)
    finally:
        run.remove()
    if not (reply.get('built') or reply.get('cached')):
        diagnostics = '\n'.join(reply.get('diagnostics') or [])
        raise RuntimeError(f'the responder did not build ({reply.get("reason") or reply.get("exit_code")}):\n{diagnostics}')
    return exe


def start_pc_responder(run, exe, identity, seconds):
    """Starts the responder in a session-1 task; returns (task, ready event)."""
    log = run.path('responder.jsonl')
    arguments = {'exe': exe, 'arguments': ['--log', log, '--seconds', str(int(seconds)),
                                           *bench.responder_args(identity.input, identity.pattern)]}
    task = Task(run, 'responder', arguments, limit=int(seconds) + 120)
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        ready = [event for event in bench.responder_events(run.pc.run(f'type {log}', check=False))
                 if event.get('event') == 'ready']
        if ready:
            return task, ready[0]
        time.sleep(1)
    with contextlib.suppress(RuntimeError, subprocess.SubprocessError):
        task.finish(5)
    raise RuntimeError('the latency responder did not start on the PC')


def stop_pc_responder(run, task, ready):
    """Stops the responder by the PID it reported (only when that process is the responder), ends its task and returns
    its log. The task is ended even when the stop failed: a task left registered refuses every later task."""
    try:
        if ready and isinstance(ready.get('pid'), int):
            run.ps('process.ps1', Action='stop', Id=ready['pid'], Name=RESPONDER_NAME)
    finally:
        task.finish(30)
    return run.pc.run(f'type {run.path("responder.jsonl")}', check=False)


class WindowsHost:
    """The development host on the PC for direction host: rdx host (never --daemon) in a session-1 task that lives as
    long as the host, confirmed by its listener on TCP 49379 running from the expected component; rdx host down in
    another task, confirmed by that PID exiting. rdx host --detach cannot start from a scheduled task (the task's job
    refuses the breakaway it asks for), so the owner's task holds the host instead. Only a host this run started is
    ever stopped, and nothing is killed by name."""

    def __init__(self, pc, bin_dir, component):
        self.pc, self.bin_dir, self.component = pc, bin_dir, component
        self.pid, self.started, self.owner = None, False, None
        self.run = PcRun(pc, f'host-{secrets.token_hex(8)}', ['task.ps1', 'host.ps1', 'process.ps1'])

    def listener(self):
        return self.run.ps('process.ps1', Action='listener')

    def owner_task(self):
        """The name of the owner's task while it may still be registered, else None."""
        return self.owner.name if self.owner else None

    def up(self):
        if self.listener().get('listening'):
            raise RuntimeError('something already listens on TCP 49379 on the PC; it is not this run\'s host, so the '
                               'run neither uses nor stops it')
        self.started = True
        self.owner = Task(self.run, 'hostowner', {'bin_dir': self.bin_dir, 'verb': 'foreground'},
                          limit=HOST_OWNER_LIMIT_S, owner=True)
        deadline = time.monotonic() + HOST_START_S
        while time.monotonic() < deadline:
            listener = self.listener()
            if listener.get('listening'):
                self.pid = listener.get('pid')
                if listener.get('name') != 'rdx-host.exe' or listener.get('component') != self.component:
                    raise RuntimeError('the started host is not the expected component; it is stopped')
                return listener
            time.sleep(1)
        raise RuntimeError(f'the host did not listen on TCP 49379 within {HOST_START_S} s of rdx host starting')

    def down(self):
        """'exited' once the recorded PID exited after rdx host down, 'unconfirmed' when no PID was seen, it did not
        exit, or the owner's task had to be stopped (which ends the host with the task's job), 'not_started' when this
        run started no host (then nothing is stopped). Always ends and deletes the owner's task, and removes the
        lifecycle directory."""
        try:
            if not self.started:
                return 'not_started'
            self.started = False
            try:
                Task(self.run, 'host', {'bin_dir': self.bin_dir, 'verb': 'down'}, limit=150).finish(150)
                state, deadline = 'unconfirmed', time.monotonic() + 30
                while self.pid and time.monotonic() < deadline:
                    if not self.run.ps('process.ps1', Action='alive', Id=self.pid).get('alive'):
                        state = 'exited'
                        break
                    time.sleep(1)
            finally:
                owner_reply = self.owner.finish(30) if self.owner else {}
                self.owner = None
            return 'unconfirmed' if owner_reply.get('timed_out') else state
        finally:
            self.run.remove()


def pc_cli_version(pc, bin_dir):
    """The measured rdx.exe's version, or None when the PC did not answer: a run's report never fails for it."""
    try:
        return pc.run(f'{bin_dir}\\rdx.exe --version', check=False).strip()
    except FAILURES:
        return None


def ps_once(pc, script, **params):
    """Runs one script from a throwaway run directory."""
    run = PcRun(pc, f'once-{secrets.token_hex(8)}', [script])
    try:
        return run.ps(script, timeout=300, **params)
    finally:
        run.remove()


def pc_preflight(pc, component=None):
    facts = ps_once(pc, 'preflight.ps1', Firewall='yes')
    return facts, preflight_reasons(facts, component=component)


class OwnerWindow:
    """The owner's explicit override of the idle requirement: a window of `minutes` starting when the flag is parsed.
    Software KVM input keeps the console from ever idling, so the owner approves a window instead. Only the idle
    requirement is skipped; every other preflight reason still applies, and reports record the window."""

    def __init__(self, minutes, clock=time.time):
        self.minutes, self.clock = minutes, clock
        self.started = clock()
        self.idle_seen = None

    def is_open(self):
        return self.clock() < self.started + self.minutes * 60

    def annotate(self, report):
        report['owner_window'] = {'started_at': datetime.fromtimestamp(self.started, timezone.utc).isoformat(timespec='seconds'),
                                  'minutes': self.minutes, 'idle_minutes_seen': self.idle_seen}
        return report


def wait_for_pc(pc, component, *, require_idle, wait=IDLE_WAIT_SECONDS, sleep=time.sleep, owner_window=None):
    """Polls the preflight for up to `wait` seconds until it passes, with the owner idle for MIN_IDLE_MINUTES when
    `require_idle` (the runs inject input and cover the PC's primary display). Only the first check of a session asks
    for idleness: a Windows host's injected input resets the idle time itself. Raises on what waiting cannot fix."""
    deadline = time.monotonic() + wait
    while True:
        facts, reasons = pc_preflight(pc, component)
        overridden = owner_window is not None and owner_window.is_open()
        if overridden:
            owner_window.idle_seen = idle_minutes(facts)
        verdict = preflight_verdict(facts, reasons, require_idle=require_idle and not overridden)
        if verdict == 'go':
            return facts
        idle = idle_minutes(facts)
        if verdict == 'stop':
            raise RuntimeError('PC preflight: ' + '; '.join(reasons))
        if time.monotonic() >= deadline:
            raise RuntimeError(f'the PC was not ready within {wait // 60} minutes (idle {idle} min; '
                               f'{"; ".join(reasons) or "owner not idle"}); ask the owner for a time window')
        print(f'PC not ready (idle {idle} min, need {MIN_IDLE_MINUTES}; {"; ".join(reasons) or "owner active"}); '
              'waiting.', flush=True)
        sleep(IDLE_POLL_SECONDS)


# ---- one run ----

def run_seconds(identity):
    return bench.run_seconds(identity.trials, timeout_ms=identity.timeout_ms, settle_ms=identity.settle_ms,
                             require_direct=identity.require_direct)


def started_now():
    return datetime.now(timezone.utc).isoformat(timespec='seconds')


class Cleanup:
    """Runs every cleanup step of a run even when an earlier one failed, so one dropped SSH connection cannot leave a
    task registered, a responder running, a request in place or a run directory behind. The failures go into the
    report's cleanup_errors, apart from `error`: a hiccup after the trials completed does not void them."""

    def __init__(self):
        self.errors = []

    def __call__(self, step, *args, default=None, **kwargs):
        try:
            return step(*args, **kwargs)
        except FAILURES as failure:
            self.errors.append(f'{getattr(step, "__name__", "step")}: {failure}')
            return default


READY_KEYS = ('key', 'active', 'band_fraction', 'band_period_s', 'band_fps', 'display_width', 'display_height',
              'refresh_hz', 'dpi')


def ready_fields(ready):
    """The responder's ready event as the report keeps it; the Windows responder adds its monitor's numbers."""
    return {key: ready.get(key) for key in READY_KEYS if key in ready} if ready else None


def measure_host(args, identity, lock_record, windows_host, responder_exe):
    """This Mac's RDX app against the PC's host. Returns the report."""
    pc = args.pc_target
    runtime = bench.runtime_directory()
    run_id, seconds = secrets.token_hex(16), run_seconds(identity)
    kind = bench.ViewerKind(args)
    bench.wait_for_idle_viewer(args.wait_seconds, kind.idle_marker())
    desktop = {'before': args.desktop_probe.check()} if args.desktop_probe else None
    run = responder_task = ready = watcher = viewer_sampler = local = join = None
    error, parsed, launched, responder_log = None, {'events': [], 'closed': None}, set(), ''
    log_offset, stages, stages_reason = None, None, None
    journal_path = runtime / f'latency-probe-{run_id}.jsonl'
    started = started_now()
    try:
        run = PcRun(pc, f'run-{run_id[:16]}', ['task.ps1', 'responder.ps1', 'watch.ps1', 'process.ps1', 'hostlog.ps1'])
        responder_task, ready = start_pc_responder(run, responder_exe, identity, seconds + 60)
        watcher = Watcher(run, seconds + 60)
        watcher.wait_ready()
        # The host's latency file grows only when its session ends; the run reads what it gained.
        log_offset = host_log_size(run)
        bench.write_request(runtime, bench.build_request(
            run_id, int(time.time() * 1000), trials=identity.trials, input_kind=identity.input, duration_s=seconds,
            timeout_ms=identity.timeout_ms, settle_ms=identity.settle_ms, require_direct=identity.require_direct))
        before = bench.viewer_pids(kind.marker)
        viewer_sampler = bench.ViewerSampler(before, kind.is_viewer)
        local = latency_path.LocalSampler(viewer_sampler.pids)
        join = kind.start(args)
        print(f'Joining the PC; {identity.trials} {identity.input} trials on {identity.pattern} '
              f'(up to {int(seconds)} s).', flush=True)
        parsed = bench.collect(journal_path, run_id, join, time.monotonic() + seconds + 30, launched, before, kind.marker)
    except FAILURES as failure:
        error = str(failure)
    finally:
        step = Cleanup()
        viewer_samples = step(local.stop) if local else None
        viewer_cpu = step(viewer_sampler.stop, default=[]) if viewer_sampler else []
        watched = step(watcher.finish) if watcher else None
        if join:
            step(join.interrupt)
        signalled, remaining = step(bench.close_viewers, launched, kind, default=(sorted(launched), sorted(launched)))
        if run is not None and log_offset is not None:
            stages, stages_reason = step(read_host_stages, run, log_offset, default=(None, 'log_read_failed'))
        if run is not None and responder_task:
            responder_log = step(stop_pc_responder, run, responder_task, ready, default='')
        step((runtime / bench.REQUEST).unlink, missing_ok=True)
        journal_text = step(read_and_remove, journal_path, default='')
        if run is not None:
            step(run.remove)
    error = error or bench.display_switch_error(stages)
    if journal_text and not parsed['closed']:
        parsed = bench.parse_journal(journal_text, run_id, ignore_partial=True)
    if args.desktop_probe:
        bench.wait_for_idle_viewer(args.wait_seconds, kind.idle_marker())
        desktop['after'] = args.desktop_probe.check()
    summary = bench.summarize(parsed['events'], bench.responder_events(responder_log))
    hygiene = latency_path.path_hygiene(viewer_samples, watched.samples, identity.arm) \
        if watched and viewer_samples else None
    versions = kind.versions(args)
    viewer_record = {**kind.record(join.text() if join else ''), 'viewer_version': versions['viewer_version']}
    return build_report(
        identity, run_id=run_id, started=started,
        cli_version=versions.get('cli_version'),
        responder_ready=ready_fields(ready),
        summary=summary, events=parsed['events'], locks=lock_record,
        cpu=cpu_report((watched.lookup if watched else None) or 'not_found', watched.cpu if watched else [], viewer_cpu),
        hygiene=hygiene, host_cpu_busy=watched.busy if watched else None, host_stages=stages,
        host_stages_reason=stages_reason, desktop=desktop, error=error,
        journal_closed=parsed['closed'], cleanup_errors=step.errors,
        extra={**viewer_record, 'join_exit': join.exit if join else None, 'viewers_signalled': len(signalled),
               'viewers_remaining': len(remaining), 'host_cli_version': pc_cli_version(pc, args.pc_bin),
               'host_pid_listening': windows_host.pid is not None, 'host_start': 'foreground_task',
               'responder': [event for event in bench.responder_events(responder_log) if event.get('event') != 'toggle']})


def read_and_remove(path):
    """The local probe journal's text ('' when the viewer wrote none); the file is removed."""
    text = path.read_text() if path.exists() else ''
    path.unlink(missing_ok=True)
    return text


def write_report(out, report):
    out = Path(out)
    out.mkdir(parents=True, exist_ok=True)
    path = out / f'{report["started_at"].replace(":", "")}-{report["label"]}.json'
    path.write_text(json.dumps(report, indent=1) + '\n')
    return path


def print_run(report, path):
    print(DIAGNOSTIC)
    print(bench.render_table(report['label'], report['summary']))
    print(bench.render_host_stages(report['host_stages'], report['host_stages_reason']))
    print(f'host CPU busy {report["host_cpu_busy"]}')
    print(bench.render_run_record(report))
    print(bench.render_cpu(report['cpu']))
    print(f'Report: {path}')
    if report.get('error'):
        print(f'Run ended early: {report["error"]}', file=sys.stderr)
    for failure in report.get('cleanup_errors') or ():
        print(f'Cleanup step failed: {failure}', file=sys.stderr)


# ---- sessions: locks, preflight, the host's lifecycle ----

LOCK_NAMES = ('viewer-gui', 'pc-gui')
LOCK_KEY_LIMIT = 64


def lock_holder(prefix, label):
    """A gui_lock holder key for `prefix` and `label` bounded within gui_lock.KEY's 64-char limit."""
    raw = f'{prefix}-{label}'
    # gui_lock.holder_key appends '-<pid>-<6 hex chars>'.
    max_prefix = min(48, LOCK_KEY_LIMIT - len(f'-{os.getpid()}-') - 6)
    if len(raw) <= max_prefix:
        bounded = raw
    else:
        digest = hashlib.sha256(raw.encode()).hexdigest()[:8]
        keep = max(1, max_prefix - len(digest) - 1)
        bounded = f'{raw[:keep]}-{digest}'
    return gui_lock.holder_key(bounded)


def interruptions_raise():
    """SIGTERM (and on the bench-decide branch also a SIGINT ignored at start) raises, so a session releases its locks
    and stops the PC host on the way out. bench-decide replaced latency_suite.terminate_raises with
    latency_bench.interruptions_raise; r6-base has only the former."""
    raising = getattr(bench, 'interruptions_raise', None) or suite.terminate_raises
    return raising()


class Session:
    """What one invocation holds around its runs: the locks (renewed), the PC preflight, the responder build and host,
    and the desktop probe when asked."""

    def __init__(self, args, hold):
        self.args, self.hold = args, hold
        self.locks = gui_lock.make_locks(LOCK_NAMES, holder=lock_holder('latency-windows', args.label),
                                         local_dir=args.lock_dir)
        self.stack = contextlib.ExitStack()
        self.lock_record = None
        self.windows_host = self.responder_exe = None
        # The PC host's state after the session: None (no host), or WindowsHost.down's state, or 'running'.
        self.host_state = None

    def __enter__(self):
        try:
            return self.enter()
        except BaseException:
            self.stack.close()
            raise

    def enter(self):
        args = self.args
        self.stack.enter_context(interruptions_raise())
        wait_for_pc(args.pc_target, args.component, require_idle=True, owner_window=args.owner_window)
        self.lock_record = gui_lock.acquire_all(self.locks, self.hold)
        self.stack.callback(gui_lock.release_all, self.locks)
        self.stack.enter_context(gui_lock.Renewer(self.locks, self.hold))
        args.desktop_probe = None
        self.responder_exe = ensure_responder(args.pc_target)
        if args.desktop_check:
            args.desktop_probe = suite.DesktopProbe()
            self.stack.callback(args.desktop_probe.close)
        self.windows_host = WindowsHost(args.pc_target, args.pc_bin, args.component)
        self.stack.callback(self.stop_host)
        self.windows_host.up()
        return self

    def stop_host(self):
        """Stops the PC host this session started. A failure is reported with what to do by hand, not raised, so the
        rest of the session's cleanup still runs; run and ab then exit non-zero (host_left_up)."""
        host = self.windows_host
        try:
            self.host_state = host.down()
        except FAILURES as failure:
            self.host_state = 'running'
            names = set(self.args.pc_target.registered) | ({host.owner_task()} if host.owner_task() else set())
            leftovers = ''.join(f'; schtasks /Delete /TN {name} /F' for name in sorted(names))
            print(f'The PC host this session started (PID {host.pid}) may still be running: rdx host down could not '
                  f'run ({failure}). In the PC\'s console session run {self.args.pc_bin}\\rdx.exe host down'
                  f'{leftovers}. Never stop it by name.', file=sys.stderr)
        if self.host_state == 'unconfirmed':
            print(f'The PC host (PID {host.pid}) was not confirmed to exit after rdx host down; check it by hand '
                  '(never by name).', file=sys.stderr)

    def host_left_up(self):
        return self.host_state in ('running', 'unconfirmed')

    def __exit__(self, *exc):
        return self.stack.__exit__(*exc)

    def measure(self, identity):
        """One run's report; a failure before anything was measured is a failed report, never a rerun."""
        args = self.args
        try:
            wait_for_pc(args.pc_target, args.component, require_idle=False, owner_window=args.owner_window)
        except RuntimeError as refusal:
            return self.with_owner_window(failed_report(identity, str(refusal)))
        print(f'== {identity.label} ({DIAGNOSTIC.split(":")[0]})', flush=True)
        try:
            report = measure_host(args, identity, self.lock_record, self.windows_host, self.responder_exe)
        except FAILURES as failure:
            report = failed_report(identity, str(failure))
        return self.with_owner_window(report)

    def with_owner_window(self, report):
        window = self.args.owner_window
        return window.annotate(report) if window else report


def hold_seconds(identities):
    return bench.lock_seconds(suite.AB_CHECK_SECONDS + max(run_seconds(identity) for identity in identities))


def run_single(args):
    identity = RunIdentity(direction=args.direction, label=args.label, input=args.input, pattern=args.pattern,
                           trials=args.trials, arm=ARM, pair=1, runtime_class=args.runtime_class,
                           window=args.window, settle_ms=args.settle_ms, require_direct=args.require_direct)
    with Session(args, hold_seconds([identity])) as session:
        report = session.measure(identity)
    path = write_report(args.out, report)
    print_run(report, path)
    return 1 if report.get('error') or session.host_left_up() else 0


# ---- the console role: one program in the PC's console session ----

def console_arguments(*, bin_dir, program, seconds):
    """The console task's arguments (a file in the run directory, like every task's): the place the program runs in,
    the program and its arguments, and how long it may run. `program` is the program and then its arguments."""
    if not program:
        raise ValueError('console needs a program after --')
    if not TOKEN.fullmatch(bin_dir):
        raise ValueError('--pc-bin must be a PC path without spaces, e.g. D:\\rdx-work\\agent-s5-u0')
    if not 1 <= seconds <= CONSOLE_MAX_SECONDS:
        raise ValueError(f'--seconds is 1 to {CONSOLE_MAX_SECONDS}')
    if any(OWNER_CLIENT in word.lower() for word in (bin_dir, program[0])):
        raise ValueError(f'the owner\'s client ({OWNER_CLIENT}) is never a place to run in or a program to run; '
                         'the round\'s integration step is the only thing that updates it')
    return {'work_dir': bin_dir, 'program': program[0], 'arguments': list(program[1:]), 'seconds': int(seconds)}


def console_label(program):
    """The cargo example the program runs, else the program's own file name."""
    if '--example' in program[1:]:
        index = program.index('--example') + 1
        if index < len(program):
            return program[index]
    return re.split(r'[\\/]', program[0])[-1].removesuffix('.exe')


def scrub_output(text):
    """What a program printed, without the Windows user's name (a cargo path names it) or an address."""
    return mask_addresses(USER_DIRECTORY.sub(r'\1<user>', text))


def console_report(arguments, *, label, started, reply):
    """The run's record: numbers, flags and the masked command line; `error` says why the run failed, or is None."""
    result = reply.get('result') or {}
    if reply.get('timed_out'):
        error = 'the console task was stopped at its limit'
    elif not result:
        error = 'the console task left no result'
    elif result.get('error'):
        error = f'the console task refused: {result["error"]}'
    elif result.get('timed_out'):
        error = f'the program timed out after {arguments["seconds"]} s and its process tree was ended'
    elif result.get('exit_code') != 0:
        error = f'the program ended with exit code {result.get("exit_code")}'
    else:
        error = None
    return {'label': label, 'started_at': started, 'seconds': arguments['seconds'],
            'command': scrub_output(' '.join([arguments['program'], *arguments['arguments']])),
            'exit_code': result.get('exit_code'), 'timed_out': bool(result.get('timed_out')),
            'stdout_bytes': result.get('stdout_bytes'), 'stderr_bytes': result.get('stderr_bytes'), 'error': error}


def measure_console(pc, arguments, *, label):
    """Runs the program in a disposable console task and returns (report, stdout, stderr). Every cleanup step runs
    even when an earlier one failed; the task is always deleted and the run directory removed."""
    started = started_now()
    cleanup, reply, out, err, error = Cleanup(), {}, '', '', None
    run = None
    try:
        run = PcRun(pc, f'console-{secrets.token_hex(8)}', ['task.ps1', 'console.ps1'])
        wait = arguments['seconds'] + CONSOLE_MARGIN_S
        reply = Task(run, 'console', arguments, limit=wait).finish(wait)
        out = pc.run(f'type {run.path("console-out.txt")}', check=False)
        err = pc.run(f'type {run.path("console-err.txt")}', check=False)
    except FAILURES as failure:
        error = str(failure)
    finally:
        if run is not None:
            cleanup(delete_leftover_tasks, run)
            cleanup(run.remove)
    report = console_report(arguments, label=label, started=started, reply=reply)
    report['error'] = scrub_output(error) if error else report['error']
    report['cleanup_errors'] = [scrub_output(failure) for failure in cleanup.errors]
    return report, scrub_output(out), scrub_output(err)


def write_console_output(out_dir, report, stdout, stderr):
    """The program's output and the run's record, side by side in the evidence directory; returns the record's path."""
    out_dir = Path(out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    stem = f'{report["started_at"].replace(":", "")}-{report["label"]}'
    (out_dir / f'{stem}.out.txt').write_text(stdout)
    (out_dir / f'{stem}.err.txt').write_text(stderr)
    path = out_dir / f'{stem}.json'
    path.write_text(json.dumps(report, indent=1) + '\n')
    return path


def console_command(args):
    """`console`: under the pc-gui lock, one program in the PC's console session for up to --seconds."""
    arguments = console_arguments(bin_dir=args.pc_bin, program=args.program, seconds=args.seconds)
    label = args.label or console_label(args.program)
    if not LABEL.fullmatch(label):
        raise ValueError('--label must be a short token')
    hold = bench.lock_seconds(args.seconds + CONSOLE_MARGIN_S)
    with contextlib.ExitStack() as stack:
        stack.enter_context(interruptions_raise())
        locks = gui_lock.make_locks(('pc-gui',), holder=lock_holder('latency-windows-console', label),
                                    local_dir=args.lock_dir)
        gui_lock.acquire_all(locks, hold)
        stack.callback(gui_lock.release_all, locks)
        stack.enter_context(gui_lock.Renewer(locks, hold))
        print(f'Running {label} in the PC\'s console session (up to {args.seconds} s).', flush=True)
        report, stdout, stderr = measure_console(args.pc_target, arguments, label=label)
    path = write_console_output(args.out, report, stdout, stderr)
    print(stdout, end='' if stdout.endswith('\n') else '\n')
    print(f'stderr: {len(stderr.splitlines())} lines (saved)')
    if report['error']:
        print(f'Run failed: {report["error"]}', file=sys.stderr)
    for failure in report['cleanup_errors']:
        print(f'Cleanup step failed: {failure}', file=sys.stderr)
    print(f'Report: {path}')
    return 1 if report['error'] or report['cleanup_errors'] else 0


# ---- component checks ----

def describe_watch(watched):
    """Kinds and counts only."""
    kinds = {}
    for kind in watched.samples.adapters.values():
        kinds[kind] = kinds.get(kind, 0) + 1
    endpoints = len(watched.samples.endpoints)
    return (f'  adapters by kind: {dict(sorted(kinds.items()))}; endpoints sampled: {endpoints}; '
            f'CPU samples: {len(watched.cpu)} ({sum(len(rows) for _, rows in watched.cpu)} rows); '
            f'lookup: {watched.lookup or "not_found"}; busy: {watched.busy}; done: {watched.done}; '
            f'media: {[item[2] for item in watched.samples.summarized()]}')


def check_samplers(args):
    """Runs the read-only samplers once in session 0 (no session needed) and prints kinds and counts."""
    pc = args.pc_target
    facts, reasons = pc_preflight(pc, 'rdx-host-none')
    print(f'preflight: tools={sorted(names(facts.get("build_tools")))} console={(facts.get("console") or {}).get("state")} '
          f'idle_min={idle_minutes(facts)} logonui={facts.get("logonui")} c_free_gb={facts.get("c_free_gb")} '
          f'same_user={facts.get("same_user")} persistent_direct_media={persistent_direct_media(facts)} '
          f'host_rules={len(facts.get("firewall") or [])}')
    print(f'preflight reasons (no component): {reasons}')
    run = PcRun(pc, f'check-{secrets.token_hex(8)}', ['watch.ps1'])
    try:
        text = pc.run(powershell(run.path('watch.ps1'), Role='host', Seconds=args.seconds, PathEvery=SAMPLE_EVERY_S,
                                 RunDir=run.dir), timeout=args.seconds + 120)
        print('host watcher:')
        print(describe_watch(parse_watch(text.splitlines())))
    finally:
        run.remove()
    return 0


def preflight_command(args):
    facts, reasons = pc_preflight(args.pc_target, args.component)
    print(json.dumps({'direction': 'host', 'reasons': reasons, 'idle_minutes': idle_minutes(facts),
                      'persistent_direct_media': persistent_direct_media(facts)}, indent=1))
    return 1 if reasons else 0


# ---- the command line ----

def add_pc_arguments(parser):
    parser.add_argument('--pc', help='the PC\'s SSH alias (default: windows_ssh_host in .codex/verification.local.json)')
    parser.add_argument('--pc-jump', help='reach the PC through this SSH host (when the PC\'s VPN breaks LAN routing)')


def add_direction_argument(parser):
    # Accepted so that commands written when the PC could also be the viewer still run; host is the one direction.
    parser.add_argument('--direction', choices=tuple(PLATFORM_PAIRS), default='host',
                        help='host: this Mac\'s RDX app to the PC\'s host (the only direction)')


def add_run_arguments(parser):
    add_pc_arguments(parser)
    add_direction_argument(parser)
    parser.add_argument('--label', required=True, help='a short token for the run; the target is never recorded')
    parser.add_argument('--target', required=True, help='the PC host\'s address or name, resolved by the caller; never '
                                                        'recorded')
    parser.add_argument('--lan', action='store_true',
                        help='join the target as this Mac\'s saved LAN pairing with the PC\'s host (the target is its '
                             'LAN address); without it the target is joined over Tailscale')
    parser.add_argument('--pc-bin', required=True, help='the PC directory holding the measured rdx.exe (no spaces)')
    parser.add_argument('--component', help='the host component directory the measured rdx.exe pins (from the build '
                                            'record), checked against the firewall rules')
    parser.add_argument('--runtime-class', choices=tuple(decide.RUNTIME_CLASSES), default='lan',
                        help='label the run\'s runtime class')
    parser.add_argument('--window', type=bench.window_arg, metavar='WxH')
    parser.add_argument('--out', default=str(ROOT / '.codex/evidence/latency-windows'))
    parser.add_argument('--viewer', choices=bench.VIEWERS, default='native',
                        help='this Mac\'s viewer: the RDX app, the only one since the Electron viewer was retired')
    parser.add_argument('--viewer-bin', metavar='PATH', help='the absolute path of the RDX app\'s executable')
    parser.add_argument('--wait-seconds', type=int, default=1200, help='wait this long for another Mac viewer to exit')
    parser.add_argument('--lock-dir', help="this Mac's lock directory (default: see scripts/gui_lock.py)")
    parser.add_argument('--owner-window', type=int, metavar='MINUTES', choices=range(1, 481),
                        help='the owner approved a window of this many minutes starting now: the console-idle '
                             'requirement is skipped for runs starting inside it (every other preflight reason still '
                             'refuses) and each report records owner_window')
    parser.add_argument('--desktop-check', action='store_true',
                        help='run the macOS desktop present check before and after every run (a covariate; Windows '
                             'pairs stay diagnostic)')


def check_run_args(args, parser):
    refusal = bench.ViewerKind(args).refusal()
    if refusal:
        parser.error(refusal)
    if not TOKEN.fullmatch(args.pc_bin):
        parser.error('--pc-bin must be a PC path without spaces, e.g. D:\\rdx-work\\r6-win\\bin')
    try:
        check_component(args.component)
    except ValueError as error:
        parser.error(str(error))
    if not bench.runtime_directory().is_dir():
        parser.error('this Mac\'s development runtime directory does not exist; run the development rdx CLI once')


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest='command', required=True)
    preflight = commands.add_parser('preflight', help='read-only PC checks; names and numbers only')
    add_pc_arguments(preflight)
    add_direction_argument(preflight)
    preflight.add_argument('--component', help='the host component directory to check rules for')
    build = commands.add_parser('build-responder', help='build responder_win.cpp on the PC (cached by source hash)')
    add_pc_arguments(build)
    check = commands.add_parser('check-samplers', help='run the read-only samplers once in session 0')
    add_pc_arguments(check)
    check.add_argument('--seconds', type=int, default=5, choices=range(2, 61), metavar='2-60')
    one = commands.add_parser('run', help='one diagnostic run, e.g. a 5-trial smoke')
    add_run_arguments(one)
    one.add_argument('--input', choices=bench.INPUTS, default='key')
    one.add_argument('--pattern', choices=bench.PATTERNS, default='solid')
    one.add_argument('--trials', type=int, default=5, choices=range(1, 501), metavar='1-500')
    one.add_argument('--settle-ms', type=int, default=0, choices=range(0, 60_001), metavar='0-60000')
    one.add_argument('--require-direct', action='store_true')
    console = commands.add_parser('console', help='run a program in the PC\'s console session: console --seconds N '
                                                  '--pc-bin DIR -- PROGRAM ARGS')
    add_pc_arguments(console)
    console.add_argument('--seconds', type=int, required=True, choices=range(1, CONSOLE_MAX_SECONDS + 1),
                         metavar=f'1-{CONSOLE_MAX_SECONDS}', help='how long the program may run, a compile included')
    console.add_argument('--pc-bin', required=True, help='the PC directory the program runs in (no spaces): a '
                                                         'checkout for cargo, or a bin directory holding the program')
    console.add_argument('--label', help='names the saved files (default: the cargo example, else the program)')
    console.add_argument('--out', default=str(PROBE_EVIDENCE))
    console.add_argument('--lock-dir', help="this Mac's lock directory (default: see scripts/gui_lock.py)")
    argv = list(sys.argv[1:] if argv is None else argv)
    program = []
    if 'console' in argv and '--' in argv:
        split = argv.index('--')
        argv, program = argv[:split], argv[split + 1:]
    args = parser.parse_args(argv)
    args.pc = args.pc or gui_lock.default_ssh_host('windows_ssh_host')
    if not args.pc:
        parser.error('--pc is required (or set windows_ssh_host in .codex/verification.local.json)')
    args.pc_target = Pc(args.pc, args.pc_jump)
    if getattr(args, 'owner_window', None):
        args.owner_window = OwnerWindow(args.owner_window)
    if args.command == 'console':
        if not program:
            parser.error('console needs the program after --, e.g. console --seconds 60 --pc-bin D:\\w -- cargo run')
        args.program = program
        try:
            return console_command(args)
        except ValueError as error:
            parser.error(str(error))
    if args.command == 'preflight':
        try:
            check_component(args.component)
        except ValueError as error:
            parser.error(str(error))
        return preflight_command(args)
    if args.command == 'build-responder':
        print(f'responder: {ensure_responder(args.pc_target)}')
        return 0
    if args.command == 'check-samplers':
        return check_samplers(args)
    check_run_args(args, parser)
    if not re.fullmatch(r'[A-Za-z0-9_.-]{1,32}', args.label):
        parser.error('--label must be a short token')
    return run_single(args)


if __name__ == '__main__':
    sys.exit(main())
