#!/usr/bin/env python3
"""Runs a sequence of latency_bench.py runs under one label prefix and compares whole suites.

Holds both GUI locks for the whole suite, waits for each run's viewer to exit before the next, and writes one suite
JSON (per-run report paths, summaries, host stages, and CPU) next to the reports. With --compare BASE_SUITE.json it
applies latency_compare.py's rules run by run: exit 1 on any regression, 2 on a setup mismatch unless --force.
`--compare BASE --against NEW` compares two saved suites without running. Suites on different media paths compare
only their headlines, and only with --cross-path. The target is never recorded. See docs/latency.md.

`--rule quality-auto` runs the quality controls' rule for auto (section 14 of
docs/superpowers/specs/2026-10-07-quality-controls-design.md) with the native viewer: six impaired-link cases, two A/F pairs each, three runs a slot (key/busy and key/text
at 60 trials, one 120 s sustained run), every option of its arms set by the suite; latency_quality_rule.py evaluates the
file.
"""
import argparse
import copy
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path

import gui_lock
import latency_bench as bench
import latency_compare as compare
import latency_decide as decide
import latency_quality_rule as quality_rule

DEFAULT_PLAN = (('key', 'solid', 100), ('click', 'solid', 100), ('key', 'text', 60), ('key', 'busy', 60),
                ('move', 'solid', 60))
LABEL_MAX = 32
# Room for the longest '-<input>-<pattern>' suffix and a '-N' for a repeated entry.
PREFIX_MAX = LABEL_MAX - max(len(f'-{kind}-{pattern}') for kind in bench.INPUTS for pattern in bench.PATTERNS) - 2
# Each fault's bound from its onset to a live WebRTC picture (docs/direct.md section 12.4): detection plus the 300 ms
# resume budget. Retained for latency_decide.py when reading saved G1 fault suites.
FAULT_BOUNDS_MS = {'drop_all': 900, 'size_ceiling': 900, 'decode_error': 600}
LOSS_STORM_BOUNDS_MS = ((30, 550), (15, 800))
RUN_FIELDS = ('input', 'pattern', 'trials', 'surface', 'window_requested', 'host_stages', 'host_stages_reason', 'cpu',
              'responder_ready', 'error',
              # What latency_compare holds two runs' viewers, audio settings and paths to.
              'viewer', 'viewer_app', 'viewer_route', 'selected_path', 'selected_codec', 'path_hygiene', 'quality_setup',
              'host_audio')


def parse_plan(text):
    """'input/pattern:trials,...', or the default plan for None."""
    if text is None:
        return list(DEFAULT_PLAN)
    plan = []
    for entry in text.split(','):
        shape, _, trials = entry.partition(':')
        kind, _, pattern = shape.partition('/')
        if kind not in bench.INPUTS or pattern not in bench.PATTERNS or not trials.isdigit() or not 1 <= int(trials) <= 500:
            raise ValueError(f'plan entries are input/pattern:trials (1-500), not {entry!r}')
        plan.append((kind, pattern, int(trials)))
    return plan


def check_prefix(prefix):
    if not re.fullmatch(rf'[A-Za-z0-9_.-]{{1,{PREFIX_MAX}}}', prefix):
        raise ValueError(f'--label must be a token of at most {PREFIX_MAX} characters')


def run_keys(plan):
    """'input/pattern' per run, with '#N' for a repeat, so two suites pair their runs."""
    keys, seen = [], {}
    for kind, pattern, _ in plan:
        key = f'{kind}/{pattern}'
        seen[key] = seen.get(key, 0) + 1
        keys.append(key if seen[key] == 1 else f'{key}#{seen[key]}')
    return keys


def run_labels(prefix, plan):
    return [f'{prefix}-{key.replace("/", "-").replace("#", "-")}' for key in run_keys(plan)]


def fault_bound(fault):
    """The fault's bound in ms from onset to a live WebRTC picture, or None when it triggers no fallback."""
    if fault['kind'] != 'drop_ratio':
        return FAULT_BOUNDS_MS[fault['kind']]
    return next((bound for ratio, bound in LOSS_STORM_BOUNDS_MS if fault['param'] >= ratio), None)


def run_entry(key, label, plan_entry, outcome):
    """One run of the suite as a mini-report that latency_compare's functions accept."""
    kind, pattern, trials = plan_entry
    entry = {'key': key, 'label': label, 'input': kind, 'pattern': pattern, 'trials': trials}
    if isinstance(outcome, Exception):
        return {**entry, 'exit': 1, 'report': None, 'summary': None, 'error': bench.redact_ssh_text(str(outcome))}
    code, report, path = outcome
    entry.update({name: report.get(name) for name in RUN_FIELDS if name in report})
    return {**entry, 'exit': code, 'report': str(Path(path).resolve()), 'summary': report['summary']}


def run_one(args, out, key, label, entry, *, runner, locks):
    run_args = copy.copy(args)
    run_args.label, run_args.out_dir = label, str(out)
    run_args.input, run_args.pattern, run_args.trials = entry
    print(f'== {label}', flush=True)
    try:
        outcome = runner(run_args, locks)
    except (RuntimeError, subprocess.SubprocessError, OSError) as error:
        safe = bench.redact_ssh_text(str(error), getattr(args, 'ssh_host', None))
        print(f'{label} failed: {safe}', file=sys.stderr)
        outcome = RuntimeError(safe)
    return run_entry(key, label, entry, outcome)


def run_suite(args, plan, *, runner, locks, lock_record, wait_idle, setup=None):
    """Runs the plan in order under the held locks; returns (suite, path). With --quiet a run waits for a quiet host
    first, and a host that does not get quiet stops the suite before that run; the file is written whatever happened."""
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    started = datetime.now(timezone.utc).isoformat(timespec='seconds')
    result = {'schema_version': 1, 'kind': 'latency_suite', 'label': args.label, 'started_at': started,
              'window_requested': args.window, 'locks': lock_record,
              'setup': setup or {}, 'runs': []}
    path = out / f'{started.replace(":", "")}-{args.label}-suite.json'
    runs, label = result['runs'], None
    try:
        for key, label, entry in zip(run_keys(plan), run_labels(args.label, plan), plan):
            wait_idle()
            runs.append(run_one(args, out, key, label, entry, runner=runner, locks=locks))
    except bench.SuiteStop as stop:
        result['stopped'] = {'before': label, 'reason': stop.reason, 'record': stop.record}
        print(f'Suite stopped before {label}: {stop.reason}', file=sys.stderr)
    finally:
        result['finished_at'] = datetime.now(timezone.utc).isoformat(timespec='seconds')
        save_json(result, path)
    return result, path


def exit_code(result):
    """3 when the suite stopped before a run, 1 when a run failed, else 0."""
    if result.get('stopped'):
        return 3
    return 1 if any(run['exit'] for run in result['runs']) else 0


def ms(value, key='p50'):
    return f'{value[key]:>7.1f}' if value else f'{"-":>7}'


def latency_row(run):
    summary = run.get('summary')
    if not summary:
        return f'{run["label"]:<26}  failed: {run.get("error")}'
    latency, receiver = summary['latency_ms'], summary['receiver']
    outcomes = summary.get('outcomes') or {}
    native = latency.get('input_to_native_present')
    path = bench.media_path(summary)
    headline = latency.get(bench.HEADLINES[path])
    return (f'{run["label"]:<26}{outcomes.get("ok", 0):>4}/{sum(outcomes.values()):<4}'
            + ''.join(ms(latency.get('input_to_display'), key) for key in ('p50', 'p90', 'p99'))
            + ms(latency.get('input_to_receive')) + ms(latency.get('receive_to_display')) + ms(native)
            + ms(receiver.get('fps_decoded')) + f'  {path:<13}' + ms(headline) + ms(headline, 'p90'))


def stage_row(run):
    stages = run.get('host_stages')
    if not stages:
        return f'{run["label"]:<26}  unavailable ({run.get("host_stages_reason") or "no_line"})'
    groups = '  '.join(f'{name[:-3]} n={group["count"]} p50={group["p50"] / 1000:.1f} p90={group["p90"] / 1000:.1f}'
                       for name, group in stages['groups'].items())
    scalars = ' '.join(f'{name}={value}' for name, value in stages['scalars'].items())
    return f'{run["label"]:<26}  {groups}  {scalars}'.rstrip()


def cpu_row(run):
    roles = (run.get('cpu') or {}).get('roles') or {}
    if not roles:
        return f'{run["label"]:<26}  unavailable'
    return f'{run["label"]:<26}  ' + '  '.join(f'{role} {value["p50"]:.0f}/{value["max"]:.0f}'
                                                for role, value in roles.items())


def fixed(value):
    return f'{value:>9.1f}' if value is not None else f'{"-":>9}'


def fallback_rows(run):
    """One row per fallback the fault run observed: detection, recovery, their sum from onset, and its bound."""
    fault = run['dm_fault']
    summary = run.get('summary')
    if not summary:
        return [f'{run["label"]:<26}{fault["kind"]:<14}failed: {run.get("error")}']
    fallbacks = summary.get('dm_fallback') or []
    if not fallbacks:
        return [f'{run["label"]:<26}{fault["kind"]:<14}no fallback observed']
    bound = fault_bound(fault)
    rows = []
    for fallback in fallbacks:
        total = bench.difference(fallback.get('webrtc_frame_ms'), fallback.get('fault_onset_ms'))
        within = '-' if total is None or bound is None else 'yes' if total <= bound else 'no'
        rows.append(f'{run["label"]:<26}{fault["kind"]:<14}' + fixed(fallback.get('detection_ms'))
                    + fixed(fallback.get('recovery_ms')) + fixed(total) + f'{bound if bound else "-":>7}  {within}')
    return rows


def render_suite(result):
    header = (f'{"run":<26}{"ok/n":<9}{"disp50":>7}{"disp90":>7}{"disp99":>7}{"recv50":>7}{"r2d50":>7}'
              f'{"native":>7}{"fps":>7}  {"path":<13}{"head50":>7}{"head90":>7}')
    lines = [f'Latency suite: {result["label"]} (ms; native = input_to_native_present p50; head = the path\'s headline: '
             'input_to_display for chromium, input_to_native_present for tee, input_to_dm_glass for direct_media)',
             header]
    plain = [run for run in result['runs'] if 'dm_fault' not in run]
    faults = [run for run in result['runs'] if 'dm_fault' in run]
    lines += [latency_row(run) for run in plain]
    if faults:
        # A fault run's trials straddle the fallback, so its latency percentiles mix both paths and are not listed.
        lines += ['Fallback timing (ms; detection = failure - fault onset, recovery = first WebRTC frame - failure, '
                  'total = both, bound from docs/direct.md section 12.4)',
                  f'{"run":<26}{"fault":<14}{"detect":>9}{"recover":>9}{"total":>9}{"bound":>7}  within']
        for run in faults:
            lines += fallback_rows(run)
    lines += ['Host stages (ms)'] + [stage_row(run) for run in result['runs']]
    lines += ['CPU % p50/max (100 = one core)'] + [cpu_row(run) for run in result['runs']]
    return '\n'.join(lines)


def compare_suites(base, new, *, threshold_ms, threshold_pct, force, cross_path=None, cross_viewer=False):
    """(exit code, text): latency_compare's rules for every run the suites share. Runs on different media paths, and
    runs of different viewers, are a mismatch that --force does not lift; `cross_path` (base path, new path) compares
    the headlines of the first, and `cross_viewer` allows the second."""
    first, second = ({run['key']: run for run in suite['runs']} for suite in (base, new))
    lines, mismatched, regressed, path_mismatched = [], False, False, False
    for key in list(first) + [key for key in second if key not in first]:
        before, after = first.get(key), second.get(key)
        if not (before or {}).get('summary') or not (after or {}).get('summary'):
            side = 'base' if not (before or {}).get('summary') else 'new'
            lines.append(f'MISMATCH {key}: missing or failed in {side}')
            mismatched = True
            continue
        refusal = compare.viewer_refusal(before, after, cross_viewer) or compare.path_refusal(before, after, cross_path)
        if refusal:
            lines.append(f'MISMATCH {key}: {refusal}')
            mismatched = path_mismatched = True
            continue
        different = compare.mismatches(before, after)
        if different:
            mismatched = True
            first_setup, second_setup = compare.identities(before, after)
            lines.append(f'MISMATCH {key}: {", ".join(different)} (base {first_setup}, new {second_setup})')
            if not force:
                continue
        cross = cross_path is not None
        lines += [f'== {key}', compare.render(before, after, cross)]
        for line in compare.regressions(before, after, threshold_ms=threshold_ms, threshold_pct=threshold_pct,
                                        cross_path=cross):
            lines.append(f'REGRESSION {key}: {line}')
            regressed = True
    code = 2 if path_mismatched or (mismatched and not force) else 1 if regressed else 0
    return code, '\n'.join(lines)


def load(path):
    value = json.loads(Path(path).read_text())
    if value.get('kind') != 'latency_suite':
        raise SystemExit(f'{path} is not a latency suite')
    return value


def prepare_responder(args, host):
    """Prepares the responder once, before the suite's first run and first quiet wait; every run then uses it."""
    app, built = bench.prepare_responder(host, f'$HOME/{args.remote_dir}')
    args.responder_app = app
    return 'built' if built else 'cached'


def wait_idle(args):
    """The suite's wait between runs: for no viewer to be running, the native viewer's own binary included."""
    return lambda: bench.wait_until_idle(args)


def run_live(args, plan):
    """Runs a suite under both GUI locks."""
    _, host = bench.check_args(args)
    # Renewed for the longest run's hold, which also covers each wait for an idle viewer between runs.
    hold = bench.lock_seconds(max(bench.run_seconds(trials, timeout_ms=bench.LAYOUTS[pattern]['timeout_ms'])
                                  for _, pattern, trials in plan))
    wait_idle(args)()
    locks = bench.run_locks(args, host)
    with bench.interruptions_raise():
        lock_record = gui_lock.acquire_all(locks, hold)
        try:
            with gui_lock.Renewer(locks, hold):
                setup = {'responder': prepare_responder(args, host)}
                return run_suite(args, plan, runner=bench.run_once, locks=locks, lock_record=lock_record,
                                 wait_idle=wait_idle(args), setup=setup)
        finally:
            gui_lock.release_all(locks)


# ---- desktop present probe (used by scripts/latency_windows.py) and suite helpers ----

AB_SETTLE_MS = 5000
PROBE_SOURCE = bench.ROOT / 'scripts/latency/desktop_present_probe.m'
PROBE_FIELDS = ('measured', 'median_ms', 'p90_ms', 'slow_share')
PROBE_TIMEOUT_S = 60
BUILD_TIMEOUT_S = 300
# Two probe checks of about 10 s each, WindowServer CPU over 3 s each, and the waits for the viewer to exit.
AB_CHECK_SECONDS = 120


def run_command(command, timeout):
    """(exit code, stdout); a command that cannot run or times out fails."""
    try:
        completed = subprocess.run(command, capture_output=True, text=True, timeout=timeout)
    except (OSError, subprocess.SubprocessError):
        return 1, ''
    return completed.returncode, completed.stdout


def parse_probe(text):
    """The probe's JSON line, or {'probe_error': why}."""
    try:
        value = json.loads(text.strip().splitlines()[-1])
    except (IndexError, json.JSONDecodeError):
        return {'probe_error': 'no_output'}
    if not isinstance(value, dict):
        return {'probe_error': 'no_output'}
    if 'error' in value:
        error = str(value['error'])
        return {'probe_error': error if re.fullmatch(r'[a-z_]{1,40}', error) else 'probe_failed'}
    if not all(decide.number(value.get(name)) is not None for name in PROBE_FIELDS) or value['measured'] < 1:
        return {'probe_error': 'malformed_output'}
    return {name: value[name] for name in PROBE_FIELDS}


def parse_window_count(text):
    try:
        value = json.loads(text.strip().splitlines()[-1]).get('onscreen_normal_windows')
    except (IndexError, AttributeError, json.JSONDecodeError):
        return None
    return value if isinstance(value, int) and not isinstance(value, bool) else None


def parse_top_cpu(text):
    """The last sample's %CPU from `top -l 2 -s 3 -pid PID -stats cpu`: the first sample covers no interval."""
    values = []
    for line in text.splitlines():
        try:
            values.append(float(line.strip()))
        except ValueError:
            continue
    return values[-1] if values else None


class DesktopProbe:
    """The desktop present check (the rule's section 4(c)): builds scripts/latency/desktop_present_probe.m once into a
    temporary directory, and per check runs it, reads WindowServer's CPU over 3 s and counts on-screen normal windows.
    close() deletes the directory. Run it only with the viewer-gui lock held and no RDX viewer running."""

    def __init__(self, run=run_command):
        self.run = run
        self.directory = tempfile.mkdtemp(prefix='rdx-desktop-probe-')
        self.binary = str(Path(self.directory) / 'desktop_present_probe')
        self.error = self.build()

    def build(self):
        code, sdk = self.run(['/usr/bin/xcrun', '--sdk', 'macosx', '--show-sdk-path'], PROBE_TIMEOUT_S)
        sysroot = ['-isysroot', sdk.strip()] if code == 0 and sdk.strip() else []
        code, _ = self.run(['/usr/bin/clang', *sysroot, '-fobjc-arc', '-O2', '-Wall', '-Wextra', '-Werror',
                            '-mmacosx-version-min=13.0', '-framework', 'AppKit', '-framework', 'Metal', '-framework',
                            'QuartzCore', '-framework', 'CoreGraphics', str(PROBE_SOURCE), '-o', self.binary],
                           BUILD_TIMEOUT_S)
        return None if code == 0 and Path(self.binary).exists() else 'build_failed'

    def check(self):
        result = self.present()
        result['windowserver_cpu'] = self.windowserver_cpu()
        result['onscreen_normal_windows'] = None if self.error else \
            parse_window_count(self.run([self.binary, '--windows'], PROBE_TIMEOUT_S)[1])
        return result

    def present(self):
        """The probe's present delays alone, for the preflight."""
        return {'probe_error': self.error} if self.error else parse_probe(self.run([self.binary], PROBE_TIMEOUT_S)[1])

    def windowserver_cpu(self):
        code, pids = self.run(['/usr/bin/pgrep', '-x', 'WindowServer'], PROBE_TIMEOUT_S)
        pid = next((value for value in pids.split() if value.isdigit()), None)
        if code or not pid:
            return None
        return parse_top_cpu(self.run(['/usr/bin/top', '-l', '2', '-s', '3', '-pid', pid, '-stats', 'cpu'],
                                      PROBE_TIMEOUT_S)[1])

    def close(self):
        shutil.rmtree(self.directory, ignore_errors=True)


# ---- the dead-host check (docs/latency.md, "Dead host"): procedure between attempts, never validity ----

HEALTH_WAIT_S = 60  # a sign-in host restarts itself about 15-25 s after a wedged session stops
HEALTH_POLL_S = 5
STATUS_TIMEOUT_S = 25
HOST_APP = 'RDX Host Development.app/Contents/MacOS'
# One reading of the host, sent on stdin so no command line names the host app: the rdx-host processes whose
# executable lies in the host app, the session watchdog lines of the last 5 minutes (a count), the host's Tailscale
# IPv4 address (kept in memory for `rdx host status`, never printed or recorded) and the newest replayd crash report.
HEALTH_SCRIPT = f"""alive=''
for pid in $(pgrep -x rdx-host); do
    if lsof -a -p "$pid" -d txt -Fn 2>/dev/null | grep -qF '{HOST_APP}'; then alive="$alive $pid"; fi
done
echo "alive $alive"
echo "watchdog $(/usr/bin/log show --last 5m --style compact --predicate 'subsystem == "{bench.HOST_SUBSYSTEM}" AND category == "lifecycle"' 2>/dev/null | grep -cF '[{bench.HOST_SUBSYSTEM}:lifecycle] session_watchdog')"
echo "address $(TAILSCALE_BE_CLI=1 /Applications/Tailscale.app/Contents/MacOS/Tailscale ip -4 2>/dev/null | head -n 1)"
echo "replayd $(ls -t "$HOME/Library/Logs/DiagnosticReports" 2>/dev/null | grep '^replayd-.*[.]ips$' | head -n 1)"
echo end
"""
REPLAYD_NAME = re.compile(r'replayd-[A-Za-z0-9_.-]{1,64}\.ips')
STATE_TOKEN = re.compile(r'[a-z_]{1,32}')


class HostUnhealthy(bench.SuiteStop):
    def __init__(self, reason, record=None, hints=()):
        super().__init__(reason, record)
        self.hints = list(hints)


def ssh_script(host, script, timeout=90):
    """A script's output from the host's /bin/sh, or '' when SSH fails; nothing from the failure is kept, because
    SSH's own messages can name the host."""
    try:
        completed = subprocess.run(['ssh', '-o', 'BatchMode=yes', '-o', 'ConnectTimeout=15', host, '/bin/sh -s'],
                                   input=script, capture_output=True, text=True, timeout=timeout)
    except (OSError, subprocess.SubprocessError):
        return ''
    return completed.stdout if completed.returncode == 0 else ''


def parse_health(text):
    """{alive: [pids], watchdog: n, address, replayd} from HEALTH_SCRIPT's output, or None when it did not finish."""
    lines = dict(line.partition(' ')[::2] for line in text.splitlines() if line.strip())
    if 'end' not in lines:
        return None
    watchdog = lines.get('watchdog', '').strip()
    replayd = lines.get('replayd', '').strip()
    return {'alive': [int(pid) for pid in lines.get('alive', '').split() if pid.isdigit()],
            'watchdog': int(watchdog) if watchdog.isdigit() else None,
            'address': lines.get('address', '').strip() or None,
            'replayd': replayd if REPLAYD_NAME.fullmatch(replayd) else None}


def status_problem(code, text):
    """None when `rdx host status` answered listening and vacant, else a fixed token naming what it answered."""
    if code:
        return 'status did not answer'
    try:
        status = json.loads(text.strip().splitlines()[-1])
    except (IndexError, json.JSONDecodeError):
        return 'status unreadable'
    if not isinstance(status, dict):
        return 'status unreadable'
    token = lambda value: value if isinstance(value, str) and STATE_TOKEN.fullmatch(value) else 'other'  # noqa: E731
    if status.get('listener') != 'listening' or status.get('occupancy') != 'vacant':
        return f'listener {token(status.get("listener"))}, occupancy {token(status.get("occupancy"))}'
    return None


class HostHealth:
    """Checks the host after a run that may have met a dead host: SSH reaches it, the host app runs, and `rdx host
    status` over Tailscale answers listening and vacant within 25 s. A failing check is polled again every 5 s for
    up to 60 s, because a sign-in host restarts itself after a capture wedge. Returns the covariates
    {host_recovered, session_watchdog}; raises HostUnhealthy with evidence hints when the host stays down. It never
    restarts, signals or kills the host."""

    def __init__(self, cli, *, remote, local=run_command, sleep=time.sleep, clock=time.monotonic):
        self.cli, self.remote, self.local, self.sleep, self.clock = cli, remote, local, sleep, clock

    def __call__(self):
        deadline, failed, reading = self.clock() + HEALTH_WAIT_S, False, None
        while True:
            reading, problem = self.probe(reading)
            if problem is None:
                return {'host_recovered': failed, 'session_watchdog': (reading or {}).get('watchdog')}
            failed = True
            if self.clock() >= deadline:
                raise self.unhealthy(problem, reading)
            print(f'Host check: {problem}; checking again in {HEALTH_POLL_S} s.', flush=True)
            self.sleep(HEALTH_POLL_S)

    def probe(self, previous):
        reading = parse_health(self.remote(HEALTH_SCRIPT))
        if reading is None:
            return previous, 'ssh did not reach the host'
        if not reading['alive']:
            return reading, 'the host app is not running'
        if not reading['address']:
            return reading, 'the host has no Tailscale address'
        return reading, status_problem(*self.local([self.cli, 'host', 'status', reading['address']], STATUS_TIMEOUT_S))

    def unhealthy(self, problem, reading):
        reading = reading or {}
        hints = ['evidence, on the host:']
        if reading.get('alive'):
            hints.append(f'sample {reading["alive"][0]} 5')
        hints.append(f"log show --last 10m --predicate 'subsystem == \"{bench.HOST_SUBSYSTEM}\"'")
        if reading.get('replayd'):
            hints.append(f'newest replayd report: ~/Library/Logs/DiagnosticReports/{reading["replayd"]}')
        hints += ['then recover the host: rdx host --daemon-remove, then rdx host --daemon']
        return HostUnhealthy(f'the host did not recover within {HEALTH_WAIT_S} s ({problem})',
                             {'host_recovered': False, 'session_watchdog': reading.get('watchdog')}, hints)


def needs_health_check(report):
    """A run that measured nothing, failed to join, or found no host latency line may have met a dead host."""
    if report is None:
        return True
    events = report.get('events') or ()
    if not any(event.get('kind') == 'trial' for event in events):
        return True
    if str(report.get('error') or '').startswith('rdx join exited'):
        return True
    return report.get('host_stages') is None and report.get('host_stages_reason') == 'no_line'


def run_stoppable(context, steps):
    """Runs `steps`, recording where the suite stopped when the host was not quiet or not healthy, and printing the
    stop's evidence and recovery hints."""
    try:
        steps()
    except bench.SuiteStop as stop:
        context.suite['stopped'] = {'reason': stop.reason, **getattr(stop, 'where', {}), 'record': stop.record,
                                    'at': datetime.now(timezone.utc).isoformat(timespec='seconds')}
        print(f'Suite stopped: {stop.reason}', file=sys.stderr)
        for hint in getattr(stop, 'hints', ()):
            print(f'  {hint}', file=sys.stderr)


def save_json(result, path):
    """Writes a suite JSON file whole or not at all, so an interruption never leaves half of one."""
    partial = Path(f'{path}.part')
    partial.write_text(json.dumps(result, indent=1) + '\n')
    os.replace(partial, path)


def read_platform_pair(host, read=bench.ssh_text):
    """The suite's platform pair, read once: every attempt carries it, with or without a report. A host whose platform
    cannot be read refuses the suite, because a decision covers only a named platform pair."""
    pair = bench.platform_pair(platform.system(), platform.machine(), read(host, 'uname -sm'))
    if pair.endswith(f'/{decide.UNKNOWN}'):
        raise RuntimeError('could not read the host platform (uname -sm), so the suite does not start')
    return pair


# ---- the quality controls' rule for auto (section 14 of docs/superpowers/specs/2026-10-07-quality-controls-design.md) ----

QUALITY_ATTEMPTS = quality_rule.SLOT_ATTEMPTS  # an invalid run is rerun once in its slot, never a third time
# The words of a run in its label, and the room they leave for the prefix: '<prefix>-<case>-<arm><pair>-<run>'.
MEASURE_WORDS = {'key/busy': 'key-busy', 'key/text': 'key-text', 'sustain/busy': 'sustain'}
QUALITY_PREFIX_MAX = LABEL_MAX - max(len(f'-{case}-A1-{word}') for case in quality_rule.CASES
                                     for word in MEASURE_WORDS.values())
QUALITY_OPTIONS = (('--quality', 'quality'), ('--impair', 'impair'), ('--route', 'route'), ('--plan', 'plan'),
                   ('--compare', 'compare'), ('--against', 'against'))


def quality_slots():
    """The rule's runs in suite order: per case, pairs 1 and 2, arm A then F, and the three runs of each slot."""
    return [(case, arm, pair, measure) for case in quality_rule.CASES for pair in range(1, quality_rule.PAIRS + 1)
            for arm in quality_rule.ARMS for measure in quality_rule.MEASURES]


def quality_label(prefix, slot):
    case, arm, pair, measure = slot
    return f'{prefix}-{case}-{arm}{pair}-{MEASURE_WORDS[measure]}'


def check_quality_prefix(prefix):
    if not re.fullmatch(rf'[A-Za-z0-9_.-]{{1,{QUALITY_PREFIX_MAX}}}', prefix):
        raise ValueError(f'--label must be a token of at most {QUALITY_PREFIX_MAX} characters for the quality rule')


def quality_run_args(args, out, slot, label):
    """The bench's options for one run: the arm's quality flags, the case's impairment and route, the rule's window, and
    either 60 key trials on a pattern or a sustained run on the busy pattern. The suite takes the quiet guard itself."""
    case, arm, _, measure = slot
    impair, route = quality_rule.CASE_LINKS[case]
    run_args = copy.copy(args)
    run_args.label, run_args.out_dir = label, str(out)
    run_args.quality = bench.parse_quality(quality_rule.ARM_QUALITY[arm])
    run_args.impair = bench.parse_impair(impair) if impair else None
    run_args.route = route
    run_args.window = dict(quality_rule.WINDOW)
    run_args.trials = quality_rule.RUN_TRIALS
    if measure == quality_rule.SUSTAIN_MEASURE:
        run_args.input, run_args.pattern, run_args.sustain = 'key', measure.partition('/')[2], quality_rule.SUSTAIN_S
    else:
        (run_args.input, run_args.pattern), run_args.sustain = measure.split('/'), None
    run_args.settle_ms, run_args.require_direct = AB_SETTLE_MS, True
    run_args.path_sample, run_args.quiet = True, False
    return run_args


class QualityContext:
    """What every attempt of the quality rule needs: the options, the runner and locks, the quiet and health hooks, and
    the suite with its file, which lists every attempt as soon as its run starts."""

    def __init__(self, args, out, *, runner, locks, suite, path, quiet=None, health=None):
        self.args, self.out, self.runner, self.locks = args, out, runner, locks
        self.quiet = quiet or (lambda: None)
        self.health = health or (lambda: None)
        self.suite, self.path = suite, Path(path)

    def record(self, attempt):
        self.suite['attempts'].append(attempt)
        self.save()

    def save(self):
        save_json(self.suite, self.path)

    def report(self, record):
        return decide.load_attempt_report(self.path.parent, record.get('report'))


def quality_needs_health_check(report, measure):
    """A run that measured nothing may have met a dead host: no report, no presented frame of a sustained run, or, of a
    trial run, what the A/B suites look for."""
    if report is None:
        return True
    if measure == quality_rule.SUSTAIN_MEASURE:
        return not ((report.get('summary') or {}).get('frames') or {}).get('presented')
    return needs_health_check(report)


def run_quality_attempt(context, slot, attempt):
    """One attempt of a slot: quiet guard, run, validity by the rule. A host that does not get quiet stops the suite
    before anything of the attempt is recorded. The suite file lists the attempt as interrupted just before its run
    starts; an interruption or an unexpected error is stamped on it and re-raised."""
    case, arm, pair, measure = slot
    name = quality_rule.slot_name(*slot)
    label = quality_label(context.args.label, slot)
    identity = {'slot': name, 'case': case, 'arm': arm, 'pair': pair, 'measure': measure, 'attempt': attempt}
    try:
        quiet = context.quiet()
    except bench.SuiteStop as stop:
        stop.where = {'slot': name, 'attempt': attempt}
        raise
    record = {**identity, 'label': label, 'exit': None, 'report': None,
              'validity': {'valid': False, 'reasons': ['interrupted']}, 'quiet': quiet}
    context.record(record)
    print(f'== {label} (attempt {attempt})', flush=True)
    code, report, path, error = 1, None, None, None
    try:
        code, report, path = context.runner(quality_run_args(context.args, context.out, slot, label), context.locks)
    except (RuntimeError, subprocess.SubprocessError, OSError) as failure:
        error = bench.redact_ssh_text(str(failure), getattr(context.args, 'ssh_host', None))
        print(f'{label} failed: {error}', file=sys.stderr)
    except BaseException as failure:
        record['validity']['reasons'] = [f'interrupted ({type(failure).__name__})']
        raise
    record.update(exit=code, report=str(Path(path).resolve()) if path else None)
    if report is None:
        record['validity'] = {'valid': False, 'reasons': [f'run failed: {error}']}
    else:
        report.update(**identity, quiet=quiet)
        save_json(report, Path(path))
        record['validity'] = quality_rule.run_validity(report, case, arm, measure)
        record['path_class'] = decide.path_class(report)
    context.save()
    return record, report


def run_quality_slot(context, slot, earlier=()):
    """Runs a slot's remaining attempts after `earlier` ((record, report) pairs from the suite file): none when one is
    valid or both are used, else until one is valid. A run that may have met a dead host checks the host first; the
    check records whether it recovered and stops the suite when it did not."""
    attempts = list(earlier)
    while len(attempts) < QUALITY_ATTEMPTS and not (attempts and attempts[-1][0]['validity']['valid']):
        record, report = run_quality_attempt(context, slot, len(attempts) + 1)
        attempts.append((record, report))
        if quality_needs_health_check(report, slot[3]):
            try:
                record['health'] = context.health()
            except HostUnhealthy as stop:
                record['health'] = stop.record
                stop.where = {'after_slot': record['slot'], 'attempt': record['attempt']}
                raise
            finally:
                context.save()


def run_quality_design(context):
    """Every slot in design order, continuing the attempts the suite file already holds."""
    for slot in quality_slots():
        name = quality_rule.slot_name(*slot)
        earlier = [(item, context.report(item)) for item in context.suite['attempts'] if item.get('slot') == name]
        run_quality_slot(context, slot, earlier)


def finish_quality(result, path):
    result['finished_at'] = datetime.now(timezone.utc).isoformat(timespec='seconds')
    save_json(result, path)


def quality_platform_refusal(platform_pair):
    if platform_pair != quality_rule.PLATFORM_PAIR:
        raise RuntimeError(f'the quality rule covers {quality_rule.PLATFORM_PAIR} only, not {platform_pair}')


def run_quality(args, *, runner, locks, lock_record, platform_pair, quiet=None, health=None, setup=None):
    """The quality rule's runs in design order; returns (suite, path). A host that does not get quiet or does not
    recover stops the suite cleanly: the file says where, and --resume continues it."""
    quality_platform_refusal(platform_pair)
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    started = datetime.now(timezone.utc).isoformat(timespec='seconds')
    result = {'schema_version': 1, 'kind': quality_rule.SUITE_KIND, 'rule': quality_rule.RULE, 'label': args.label,
              'platform_pair': platform_pair, 'pairs': quality_rule.PAIRS, 'window_requested': dict(quality_rule.WINDOW),
              'locks': lock_record, 'started_at': started, 'setup': setup or {}, 'attempts': []}
    path = out / f'{started.replace(":", "")}-{args.label}-quality-suite.json'
    context = QualityContext(args, out, runner=runner, locks=locks, suite=result, path=path, quiet=quiet, health=health)
    print(f'Quality suite file: {path}', flush=True)
    try:
        run_stoppable(context, lambda: run_quality_design(context))
    finally:
        finish_quality(result, path)
    return result, path


def quality_resume_refusal(suite_file):
    if suite_file.get('kind') != quality_rule.SUITE_KIND or suite_file.get('rule') != quality_rule.RULE:
        return f'it is not a {quality_rule.RULE} suite'
    if suite_file.get('window_requested') != quality_rule.WINDOW:
        return f'its window {suite_file.get("window_requested")} is not the rule\'s'
    return None


def resume_quality(args, path, *, runner, locks, lock_record, platform_pair, quiet=None, health=None, setup=None):
    """Continues an interrupted or stopped quality suite file in place, in design order: a slot with a valid attempt or
    two attempts is done, one whose only attempt is invalid gets its one rerun, and slots never attempted run. New
    attempts are appended; the start time stays the suite's."""
    path = Path(path)
    suite_file = json.loads(path.read_text())
    refusal = quality_resume_refusal(suite_file)
    if refusal:
        raise ValueError(f'{path} is not resumed: {refusal}')
    quality_platform_refusal(platform_pair)
    if suite_file.get('platform_pair') != platform_pair:
        raise RuntimeError(f'the suite measured platform pair {suite_file.get("platform_pair")}, not {platform_pair}, '
                           'so it is not resumed')
    if 'stopped' in suite_file:
        suite_file.setdefault('stops', []).append(suite_file.pop('stopped'))
    suite_file.pop('finished_at', None)
    suite_file.setdefault('resumes', []).append({'at': datetime.now(timezone.utc).isoformat(timespec='seconds'),
                                                 'locks': lock_record, 'setup': setup or {}})
    run_args = copy.copy(args)
    run_args.label = suite_file['label']
    context = QualityContext(run_args, path.parent, runner=runner, locks=locks, suite=suite_file, path=path,
                             quiet=quiet, health=health)
    try:
        context.save()
        run_stoppable(context, lambda: run_quality_design(context))
    finally:
        finish_quality(suite_file, path)
    return suite_file, path


def quality_resume_command(result, path):
    """The command that continues a stopped quality suite file; the target is never recorded, so it is a placeholder."""
    return ('python3 scripts/latency_suite.py --target <target> --viewer native --viewer-bin <app> '
            f'[--lan | --inside-tailscale] --rule {quality_rule.RULE} --resume {path}')


def quality_stop_text(result, path):
    stopped = result['stopped']
    where = (f'before {stopped["slot"]} attempt {stopped["attempt"]}' if 'slot' in stopped else
             f'after {stopped.get("after_slot")} attempt {stopped.get("attempt")}')
    return f'Quality suite stopped {where}: {stopped["reason"]}\nTo continue it: {quality_resume_command(result, path)}'


def render_quality(result):
    """One row per attempt: validity, path class, and why a run was invalid."""
    lines = [f'Quality suite: {result["label"]} (rule {quality_rule.RULE}; evaluate it with latency_quality_rule.py)',
             f'{"slot":<28}{"#":>2}  {"valid":<8}{"path":<10}']
    for item in result['attempts']:
        lines.append(f'{item["slot"]:<28}{item["attempt"]:>2}  {"valid" if item["validity"]["valid"] else "invalid":<8}'
                     f'{item.get("path_class") or "-":<10}')
        if not item['validity']['valid']:
            lines.append(f'    invalid: {"; ".join(item["validity"]["reasons"])}')
    return '\n'.join(lines)


def quality_hold_seconds():
    timeouts = [bench.LAYOUTS[measure.partition('/')[2]]['timeout_ms'] for measure in quality_rule.TRIAL_MEASURES]
    runs = [bench.run_seconds(quality_rule.RUN_TRIALS, timeout_ms=timeout, settle_ms=AB_SETTLE_MS, require_direct=True)
            for timeout in timeouts]
    return bench.lock_seconds(max(runs + [quality_rule.SUSTAIN_S + bench.SUSTAIN_ARM_SECONDS]))


def run_quality_live(args, resume=None):
    """Runs the quality rule's suite, or with `resume` (a suite path) the rest of an interrupted one, under both GUI
    locks, after preparing the responder."""
    _, host = bench.check_args(args)
    pair = read_platform_pair(host)
    hold = quality_hold_seconds()
    wait_idle(args)()
    locks = bench.run_locks(args, host)
    with bench.interruptions_raise():
        lock_record = gui_lock.acquire_all(locks, hold)
        try:
            with gui_lock.Renewer(locks, hold):
                hooks = dict(runner=bench.run_once, locks=locks, lock_record=lock_record, platform_pair=pair,
                             quiet=lambda: bench.host_quiet_guard(host),
                             health=HostHealth(args.cli, remote=lambda script: ssh_script(host, script)),
                             setup={'responder': prepare_responder(args, host)})
                if resume:
                    return resume_quality(args, resume, **hooks)
                return run_quality(args, **hooks)
        finally:
            gui_lock.release_all(locks)


def run_quality_or_report(args, resume=None):
    """The suite, or (None, None) after printing why it could not run or stopped."""
    try:
        return run_quality_live(args, resume)
    except (RuntimeError, ValueError) as error:
        print(f'Quality suite stopped: {error}', file=sys.stderr)
        return None, None


def quality_main(args, parser):
    if not bench.ViewerKind(args).bin:
        parser.error(f'--rule {quality_rule.RULE} measures the RDX app: it needs --viewer-bin PATH')
    given = [flag for flag, name in QUALITY_OPTIONS if getattr(args, name, None)]
    if given:
        parser.error(f'--rule {quality_rule.RULE} sets {", ".join(given)} itself')
    if args.window not in (None, quality_rule.WINDOW):
        width, height = quality_rule.WINDOW['width'], quality_rule.WINDOW['height']
        parser.error(f'--rule {quality_rule.RULE} runs in a {width}x{height} window')
    args.window = dict(quality_rule.WINDOW)
    if args.resume and not args.label:
        try:
            args.label = json.loads(Path(args.resume).read_text()).get('label')
        except (OSError, ValueError, AttributeError) as error:
            parser.error(f'cannot read --resume {args.resume}: {error}')
    if not args.target or not args.label:
        parser.error(f'--rule {quality_rule.RULE} needs --target and --label')
    try:
        check_quality_prefix(args.label)
    except ValueError as error:
        parser.error(str(error))
    bench.check_remote_dir(args.remote_dir)
    result, path = run_quality_or_report(args, resume=args.resume)
    if result is None:
        return 2
    print(render_quality(result))
    print(f'Quality suite: {path}')
    if result.get('stopped'):
        print(quality_stop_text(result, path))
        return 3
    return 1 if any(item['exit'] for item in result['attempts']) else 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--label', help=f'label prefix, a token of at most {PREFIX_MAX} characters')
    parser.add_argument('--plan', help='input/pattern:trials,... (default: ' +
                        ','.join(f'{kind}/{pattern}:{trials}' for kind, pattern, trials in DEFAULT_PLAN) + ')')
    parser.add_argument('--out', default=str(bench.ROOT / '.codex/evidence/latency'),
                        help='directory for the reports and the suite JSON')
    parser.add_argument('--compare', type=Path, metavar='BASE_SUITE.json', help='compare against this suite')
    parser.add_argument('--against', type=Path, metavar='NEW_SUITE.json',
                        help='with --compare: compare this saved suite instead of running one')
    parser.add_argument('--force', action='store_true', help='compare runs whose setups differ')
    parser.add_argument('--cross-path', type=compare.parse_cross_path, metavar='BASE,NEW',
                        help='compare the headlines of suites on different media paths, e.g. chromium,direct_media')
    parser.add_argument('--cross-viewer', action='store_true',
                        help='compare a suite of the Electron viewer with a suite of the native viewer')
    parser.add_argument('--threshold-ms', type=float, default=5.0)
    parser.add_argument('--threshold-pct', type=float, default=10.0)
    parser.add_argument('--resume', type=Path, metavar='SUITE.json',
                        help='with --rule quality-auto: continue this interrupted or stopped quality suite file in place')
    parser.add_argument('--rule', choices=(quality_rule.RULE,),
                        help=f'{quality_rule.RULE}: run the quality controls\' rule for auto with the native viewer '
                             '(--resume continues a suite) and evaluate the file with latency_quality_rule.py')
    bench.add_common_arguments(parser, target_required=False)
    args = parser.parse_args(argv)
    if args.rule == quality_rule.RULE:
        return quality_main(args, parser)
    if args.resume:
        parser.error(f'--resume requires --rule {quality_rule.RULE}')
    if args.against:
        if not args.compare:
            parser.error('--against needs --compare')
        code, text = compare_suites(load(args.compare), load(args.against), threshold_ms=args.threshold_ms,
                                    threshold_pct=args.threshold_pct, force=args.force, cross_path=args.cross_path,
                                    cross_viewer=args.cross_viewer)
        print(text)
        return code
    if not args.target or not args.label:
        parser.error('running a suite needs --target and --label')
    try:
        check_prefix(args.label)
        plan = parse_plan(args.plan)
    except ValueError as error:
        parser.error(str(error))
    bench.check_remote_dir(args.remote_dir)
    base = load(args.compare) if args.compare else None
    try:
        result, path = run_live(args, plan)
    except RuntimeError as error:
        print(f'Suite did not run: {error}', file=sys.stderr)
        return 2
    print(render_suite(result))
    print(f'Suite: {path}')
    code = exit_code(result)
    if base:
        compared, text = compare_suites(base, result, threshold_ms=args.threshold_ms,
                                        threshold_pct=args.threshold_pct, force=args.force, cross_path=args.cross_path,
                                        cross_viewer=args.cross_viewer)
        print(text)
        code = max(code, compared)
    return code


if __name__ == '__main__':
    sys.exit(main())
