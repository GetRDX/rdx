import argparse
import contextlib
import copy
import io
import json
import os
import signal
import sys
import time
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import gui_lock  # noqa: E402
import latency_bench as bench  # noqa: E402
import latency_suite as suite  # noqa: E402
from test_latency_compare import cpu, report, stages, with_direct_media, with_native  # noqa: E402

TARGET = 'target.example.test'


def args(directory, **overrides):
    values = {'label': 'r3b', 'target': TARGET, 'out': directory, 'window': None, 'ssh_host': 'build', 'remote_dir': 'x',
              'cli': 'rdx', 'wait_seconds': 1, 'lock_dir': None, 'quiet': False}
    values.update(overrides)
    return argparse.Namespace(**values)


def fake_report(run_args, display=(60.0, 70.0, 80.0)):
    value = report(display=display, receive=40.0, input_kind=run_args.input, pattern=run_args.pattern)
    value.update(label=run_args.label, host_stages=stages(), host_stages_reason=None, cpu=cpu(),
                 surface=value['summary']['surface'], error=None)
    return value


class Runner:
    """Stands in for latency_bench.run_once and records what the suite asked for."""

    def __init__(self, fail=(), display=(60.0, 70.0, 80.0), direct=False, extra=None, fail_message=None):
        self.calls, self.fail, self.display, self.direct = [], set(fail), display, direct
        self.extra = extra or {}
        self.fail_message = fail_message or 'latency responder did not start on the host'

    def __call__(self, run_args, locks):
        self.calls.append((copy.copy(run_args), locks))
        if run_args.label in self.fail:
            raise RuntimeError(self.fail_message)
        value = fake_report(run_args, self.display)
        if self.direct:
            with_direct_media(value)
        value.update(self.extra)
        path = Path(run_args.out_dir) / f'{run_args.label}.json'
        path.write_text(json.dumps(value))
        return 0, value, path


class Plan(unittest.TestCase):
    def test_default_plan(self):
        self.assertEqual(suite.DEFAULT_PLAN, (('key', 'solid', 100), ('click', 'solid', 100), ('key', 'text', 60),
                                              ('key', 'busy', 60), ('move', 'solid', 60)))
        self.assertEqual(suite.parse_plan(None), list(suite.DEFAULT_PLAN))

    def test_custom_plans_are_validated(self):
        self.assertEqual(suite.parse_plan('key/busy:20,move/text:5'), [('key', 'busy', 20), ('move', 'text', 5)])
        for text in ('key/solid', 'tap/solid:10', 'key/plaid:10', 'key/solid:0', 'key/solid:501', ''):
            with self.assertRaises(ValueError, msg=text):
                suite.parse_plan(text)

    def test_labels_fit_the_drivers_label_rule(self):
        prefix = 'p' * suite.PREFIX_MAX
        labels = suite.run_labels(prefix, [(i, p, 1) for i in bench.INPUTS for p in bench.PATTERNS] + [('key', 'solid', 1)])
        for label in labels:
            self.assertRegex(label, r'^[A-Za-z0-9_.-]{1,32}$')
        self.assertEqual(len(set(labels)), len(labels))
        self.assertEqual(suite.run_labels('lan', [('key', 'solid', 1), ('key', 'solid', 1)]), ['lan-key-solid', 'lan-key-solid-2'])
        with self.assertRaises(ValueError):
            suite.check_prefix('p' * (suite.PREFIX_MAX + 1))
        with self.assertRaises(ValueError):
            suite.check_prefix('bad label')


class RunSuite(unittest.TestCase):
    def test_runs_the_plan_in_order_under_one_set_of_locks_and_never_records_the_target(self):
        with tempfile.TemporaryDirectory() as directory:
            runner, waits, locks = Runner(), [], ['lock-a', 'lock-b']
            result, path = suite.run_suite(args(directory), suite.parse_plan(None), runner=runner, locks=locks,
                                           lock_record={'waited_s': 3.0, 'broken': []}, wait_idle=lambda: waits.append(1))
            self.assertEqual([(call.input, call.pattern, call.trials) for call, _ in runner.calls], list(suite.DEFAULT_PLAN))
            self.assertTrue(all(passed is locks for _, passed in runner.calls))
            self.assertEqual({call.out_dir for call, _ in runner.calls}, {directory})
            self.assertGreaterEqual(len(waits), len(suite.DEFAULT_PLAN))
            saved = json.loads(path.read_text())
            self.assertEqual(saved, json.loads(json.dumps(result)))
            self.assertNotIn(TARGET, path.read_text())
            self.assertEqual(saved['kind'], 'latency_suite')
            self.assertEqual(saved['locks'], {'waited_s': 3.0, 'broken': []})
            first = saved['runs'][0]
            self.assertEqual((first['key'], first['label'], first['exit']), ('key/solid', 'r3b-key-solid', 0))
            self.assertTrue(first['report'].endswith('r3b-key-solid.json'))
            for name in ('summary', 'host_stages', 'cpu', 'input', 'pattern', 'surface'):
                self.assertIn(name, first)
            self.assertNotIn('events', first)

    def test_report_paths_are_absolute_so_the_suite_file_is_readable_from_any_directory(self):
        with tempfile.TemporaryDirectory() as directory, contextlib.chdir(directory):
            result, _ = suite.run_suite(args('out'), suite.parse_plan('key/solid:5'), runner=Runner(), locks=[],
                                        lock_record={}, wait_idle=lambda: None)
            [run] = result['runs']
            self.assertTrue(Path(run['report']).is_absolute())
            self.assertTrue(Path(run['report']).exists())

    def test_a_failed_run_is_recorded_and_the_suite_continues(self):
        with tempfile.TemporaryDirectory() as directory:
            runner = Runner(fail={'r3b-click-solid'})
            result, _ = suite.run_suite(args(directory), suite.parse_plan(None), runner=runner, locks=[],
                                        lock_record={'waited_s': 0, 'broken': []}, wait_idle=lambda: None)
            self.assertEqual(len(runner.calls), len(suite.DEFAULT_PLAN))
            failed = result['runs'][1]
            self.assertEqual((failed['exit'], failed['summary']), (1, None))
            self.assertIn('responder', failed['error'])
            self.assertEqual(suite.exit_code(result), 1)

    def test_a_failed_run_redacts_ssh_hostnames_and_ips_before_saving_suite_json(self):
        user_at_ip = '@'.join(('operator', '198.51.100.7'))
        secret_err = (f'remote command failed (255): ssh: connect to host secret-box.example.test '
                      f'{user_at_ip} [2001:db8::9] port 22: Operation timed out')
        with tempfile.TemporaryDirectory() as directory, contextlib.redirect_stderr(io.StringIO()):
            runner = Runner(fail={'r3b-key-solid'}, fail_message=secret_err)
            _, path = suite.run_suite(args(directory, ssh_host='secret-box.example.test'),
                                      suite.parse_plan('key/solid:5'), runner=runner, locks=[],
                                      lock_record={'waited_s': 0, 'broken': []}, wait_idle=lambda: None)
            saved_text = path.read_text()
        for secret in ('secret-box.example.test', 'operator', '198.51.100.7', '2001:db8::9'):
            self.assertNotIn(secret, saved_text)

    def test_table_names_every_run_with_host_stages_and_cpu(self):
        with tempfile.TemporaryDirectory() as directory:
            result, _ = suite.run_suite(args(directory), suite.parse_plan('key/solid:5,key/busy:5'), runner=Runner(),
                                        locks=[], lock_record={'waited_s': 0, 'broken': []}, wait_idle=lambda: None)
            result['runs'][1]['summary'] = with_native({'summary': result['runs'][1]['summary']})['summary']
            table = suite.render_suite(result)
            for text in ('r3b-key-solid', 'r3b-key-busy', 'capture_delivery', 'host', 'viewer_total', '60.0', 'native'):
                self.assertIn(text, table)


class RunLive(unittest.TestCase):
    def test_the_suite_keeps_its_locks_renewed_for_every_run_and_every_wait_between_runs(self):
        from test_latency_bench import RecordingRenewer
        events, held = [], ['viewer-lock', 'build-lock']
        plan = suite.parse_plan('key/solid:5,key/busy:60,move/solid:5')
        longest = max(bench.run_seconds(trials, timeout_ms=bench.LAYOUTS[pattern]['timeout_ms'])
                      for _, pattern, trials in plan)
        with contextlib.ExitStack() as stack:
            patch = lambda *target, **kw: stack.enter_context(mock.patch.object(*target, **kw))  # noqa: E731
            patch(bench, 'check_args', return_value=('runtime', 'build'))
            patch(bench, 'run_locks', return_value=held)
            patch(bench, 'wait_for_idle_viewer', side_effect=lambda *a: events.append('idle-wait'))
            patch(gui_lock, 'acquire_all', side_effect=lambda l, s: events.append(('acquire', s)) or {'broken': []})
            patch(gui_lock, 'release_all', side_effect=lambda l: events.append('release'))
            patch(gui_lock, 'Renewer', new=RecordingRenewer(events))
            patch(bench, 'prepare_responder', side_effect=lambda *a: events.append('prepare') or ('app', False))
            patch(suite, 'run_suite', side_effect=lambda *a, **kw: events.append('suite') or ({}, None))
            suite.run_live(args('unused'), plan)
        hold = bench.lock_seconds(longest)
        self.assertEqual(events, ['idle-wait', ('acquire', hold), ('renewer', held, hold), 'renewing', 'prepare',
                                  'suite', 'stopped', 'release'])

    def test_sigint_reaches_a_suite_started_with_it_ignored_and_releases_the_locks(self):
        from test_latency_bench import RecordingRenewer
        events = []

        def signalled(run_args, plan, **kw):
            events.append('suite')
            os.kill(os.getpid(), signal.SIGINT)
            time.sleep(1)
            events.append('not interrupted')
            return {}, None

        previous = signal.signal(signal.SIGINT, signal.SIG_IGN)
        try:
            with contextlib.ExitStack() as stack:
                patch = lambda *target, **kw: stack.enter_context(mock.patch.object(*target, **kw))  # noqa: E731
                patch(bench, 'check_args', return_value=('runtime', 'build'))
                patch(bench, 'run_locks', return_value=[])
                patch(bench, 'wait_for_idle_viewer')
                patch(bench, 'prepare_responder', return_value=('app', False))
                patch(gui_lock, 'acquire_all', return_value={'broken': []})
                patch(gui_lock, 'release_all', side_effect=lambda l: events.append('release'))
                patch(gui_lock, 'Renewer', new=RecordingRenewer([]))
                patch(suite, 'run_suite', side_effect=signalled)
                try:
                    suite.run_live(args('unused'), suite.parse_plan('key/solid:5'))
                except KeyboardInterrupt:
                    events.append('interrupted')
        finally:
            signal.signal(signal.SIGINT, previous)
        self.assertEqual(events, ['suite', 'release', 'interrupted'])


class CompareSuites(unittest.TestCase):
    def suite_result(self, directory, runner, plan='key/solid:5,key/text:5'):
        result, path = suite.run_suite(args(directory), suite.parse_plan(plan), runner=runner, locks=[],
                                       lock_record={'waited_s': 0, 'broken': []}, wait_idle=lambda: None)
        return result

    def test_matching_suites_compare_run_by_run(self):
        with tempfile.TemporaryDirectory() as directory:
            base, new = self.suite_result(directory, Runner()), self.suite_result(directory, Runner(display=(50.0, 60.0, 70.0)))
            code, text = suite.compare_suites(base, new, threshold_ms=5, threshold_pct=10, force=False)
            self.assertEqual(code, 0)
            self.assertIn('key/solid', text)
            self.assertIn('key/text', text)
            self.assertIn('host.capture_delivery p50', text)

    def test_a_regression_in_any_run_exits_one_and_thresholds_pass_through(self):
        with tempfile.TemporaryDirectory() as directory:
            base, new = self.suite_result(directory, Runner()), self.suite_result(directory, Runner(display=(90.0, 70.0, 80.0)))
            code, text = suite.compare_suites(base, new, threshold_ms=5, threshold_pct=10, force=False)
            self.assertEqual(code, 1)
            self.assertIn('REGRESSION key/solid: input_to_display p50 60.0 -> 90.0 ms', text)
            code, _ = suite.compare_suites(base, new, threshold_ms=50, threshold_pct=10, force=False)
            self.assertEqual(code, 0)

    def test_a_setup_mismatch_exits_two_unless_forced(self):
        with tempfile.TemporaryDirectory() as directory:
            base = self.suite_result(directory, Runner())
            new = self.suite_result(directory, Runner(), plan='key/solid:5,key/busy:5')
            code, text = suite.compare_suites(base, new, threshold_ms=5, threshold_pct=10, force=False)
            self.assertEqual(code, 2)
            self.assertIn('key/text', text)
            self.assertIn('key/busy', text)
            code, text = suite.compare_suites(base, new, threshold_ms=5, threshold_pct=10, force=True)
            self.assertEqual(code, 0)
            resized = self.suite_result(directory, Runner())
            resized['runs'][0]['summary']['surface'] = {'width': 1, 'height': 1, 'device_pixel_ratio': 1}
            code, text = suite.compare_suites(base, resized, threshold_ms=5, threshold_pct=10, force=False)
            self.assertEqual(code, 2)
            self.assertIn('surface', text)

    def test_a_failed_run_is_a_mismatch(self):
        with tempfile.TemporaryDirectory() as directory:
            base = self.suite_result(directory, Runner())
            new = self.suite_result(directory, Runner(fail={'r3b-key-text'}))
            code, text = suite.compare_suites(base, new, threshold_ms=5, threshold_pct=10, force=False)
            self.assertEqual(code, 2)
            self.assertIn('key/text', text)

    def test_different_host_audio_settings_are_kept_and_refused_unless_forced(self):
        with tempfile.TemporaryDirectory() as directory:
            on = self.suite_result(directory, Runner(extra={'host_audio': 'on'}), plan='key/solid:5')
            off = self.suite_result(directory, Runner(extra={'host_audio': 'off'}), plan='key/solid:5')
            unknown = self.suite_result(directory, Runner(extra={'host_audio': None}), plan='key/solid:5')
            legacy = self.suite_result(directory, Runner(), plan='key/solid:5')
            self.assertEqual(on['runs'][0]['host_audio'], 'on')
            self.assertEqual(off['runs'][0]['host_audio'], 'off')
            self.assertNotIn('host_audio', legacy['runs'][0])
            self.assertEqual(suite.compare_suites(on, on, threshold_ms=5, threshold_pct=10, force=False)[0], 0)
            for first, second in ((on, off), (on, unknown), (unknown, unknown), (on, legacy)):
                code, text = suite.compare_suites(first, second, threshold_ms=5, threshold_pct=10, force=False)
                self.assertEqual(code, 2, text)
                self.assertIn('host_audio', text)
            self.assertEqual(suite.compare_suites(on, off, threshold_ms=5, threshold_pct=10, force=True)[0], 0)

    def test_the_cli_compares_two_saved_suites_without_running(self):
        with tempfile.TemporaryDirectory() as directory:
            base, new = self.suite_result(directory, Runner()), self.suite_result(directory, Runner(display=(90.0, 70.0, 80.0)))
            paths = []
            for name, value in (('base.json', base), ('new.json', new)):
                paths.append(Path(directory) / name)
                paths[-1].write_text(json.dumps(value))
            out = io.StringIO()
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
                code = suite.main(['--compare', str(paths[0]), '--against', str(paths[1])])
            self.assertEqual(code, 1)
            self.assertIn('REGRESSION', out.getvalue())
            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(suite.main(['--compare', str(paths[0]), '--against', str(paths[0])]), 0)


class DirectMediaSuites(unittest.TestCase):
    def test_the_latency_table_names_each_runs_path_and_glass_headline(self):
        with tempfile.TemporaryDirectory() as directory:
            result, _ = suite.run_suite(args(directory), suite.parse_plan('key/solid:5'), runner=Runner(direct=True),
                                        locks=[], lock_record={'waited_s': 0, 'broken': []}, wait_idle=lambda: None)
            row = next(line for line in suite.render_suite(result).splitlines() if line.startswith('r3b-key-solid'))
            self.assertIn('direct_media', row)
            self.assertIn('40.0', row)
            self.assertIn('glass', suite.render_suite(result))
            self.assertEqual(result['runs'][0]['summary']['media_path'], 'direct_media')

    def test_suites_on_different_paths_compare_headlines_only_when_named(self):
        with tempfile.TemporaryDirectory() as directory:
            plan = suite.parse_plan('key/solid:5')
            run = lambda runner: suite.run_suite(args(directory), plan, runner=runner, locks=[],  # noqa: E731
                                                 lock_record={'waited_s': 0, 'broken': []}, wait_idle=lambda: None)[0]
            base, new = run(Runner(display=(64.0, 70.0, 80.0))), run(Runner(direct=True))
            code, text = suite.compare_suites(base, new, threshold_ms=5, threshold_pct=10, force=True)
            self.assertEqual(code, 2)
            self.assertIn('--cross-path chromium,direct_media', text)
            code, text = suite.compare_suites(base, new, threshold_ms=5, threshold_pct=10, force=False,
                                              cross_path=('chromium', 'direct_media'))
            self.assertEqual(code, 0)
            self.assertIn('headline p50', text)


    def test_a_cross_path_compare_without_a_headline_exits_two(self):
        with tempfile.TemporaryDirectory() as directory:
            plan = suite.parse_plan('key/solid:5')
            run = lambda runner: suite.run_suite(args(directory), plan, runner=runner, locks=[],  # noqa: E731
                                                 lock_record={'waited_s': 0, 'broken': []}, wait_idle=lambda: None)[0]
            base, new = run(Runner(display=(64.0, 70.0, 80.0))), run(Runner(direct=True))
            new['runs'][0]['summary']['latency_ms']['input_to_dm_glass'] = None
            code, text = suite.compare_suites(base, new, threshold_ms=5, threshold_pct=10, force=True,
                                              cross_path=('chromium', 'direct_media'))
            self.assertEqual(code, 2)
            self.assertIn('new has no input_to_dm_glass', text)


PLATFORM = 'macos-arm64/macos'


def headline_trial(index, arm, value):
    trial = {'kind': 'trial', 'index': index, 'outcome': 'ok', 'first': {'display_ms': value}}
    if arm == 'direct':
        trial['direct_media'] = {'matched': 'luma', 'glass_ms': value}
    return trial


class QuietAfter:
    """A quiet guard that lets `starts` attempts through, then reaches its cap."""

    def __init__(self, starts):
        self.starts = starts

    def __call__(self):
        if self.starts == 0:
            raise bench.HostNotQuiet('the host load stayed above 2.5 for 5 minutes (last 4.4)', {'quiet_wait_s': 300.0})
        self.starts -= 1
        return {'quiet_wait_s': 12.5, 'foreign_tools': {'cargo': 1}, 'load_trace': [[0.0, 3.0], [10.0, 2.0]]}


class PlatformPair(unittest.TestCase):
    def test_the_platform_pair_is_read_once_and_a_host_it_cannot_name_refuses_the_suite(self):
        commands = []

        def read(host, command):
            commands.append((host, command))
            return 'Darwin arm64\n'
        with mock.patch.object(suite.platform, 'system', return_value='Darwin'), \
                mock.patch.object(suite.platform, 'machine', return_value='arm64'):
            self.assertEqual(suite.read_platform_pair('build', read=read), PLATFORM)
            self.assertEqual(commands, [('build', 'uname -sm')])
            with self.assertRaises(RuntimeError) as raised:
                suite.read_platform_pair('build', read=lambda host, command: '')
        self.assertIn('host platform', str(raised.exception))


TAILNET = '.'.join(str(octet) for octet in (100, 101, 102, 103))


class FakeHost:
    """The host as the health check sees it: one SSH reading per poll, then `rdx host status` from this Mac. Each
    entry of `states` is (host pids, status JSON or None for no answer); the last one repeats."""

    def __init__(self, states, watchdog=0):
        self.states, self.watchdog, self.polls, self.status_calls = list(states), watchdog, 0, []
        self.now = 0.0

    def remote(self, script):
        self.state = self.states[min(self.polls, len(self.states) - 1)]
        self.polls += 1
        pids, _ = self.state
        return (f'alive {" ".join(map(str, pids))}\nwatchdog {self.watchdog}\naddress {TAILNET}\n'
                'replayd replayd-2026-10-01-070000.ips\nend\n')

    def local(self, command, timeout):
        self.status_calls.append((command, timeout))
        _, status = self.state
        return (0, json.dumps(status) + '\n') if status else (1, '')

    def sleep(self, seconds):
        self.now += seconds

    def check(self):
        health = suite.HostHealth('rdx', remote=self.remote, local=self.local, sleep=self.sleep, clock=lambda: self.now)
        return health()


VACANT = {'listener': 'listening', 'occupancy': 'vacant', 'desktop': 'ready'}


class HostHealth(unittest.TestCase):
    def test_a_healthy_host_passes_at_once_and_its_address_stays_in_memory(self):
        host = FakeHost([((812,), VACANT)])
        self.assertEqual(host.check(), {'host_recovered': False, 'session_watchdog': 0})
        [(command, timeout)] = host.status_calls
        self.assertEqual((command, timeout), (['rdx', 'host', 'status', TAILNET], 25))

    def test_a_host_that_restarts_itself_within_a_minute_lets_the_suite_go_on(self):
        stuck = {'listener': 'listening', 'occupancy': 'cleanup_uncertain'}
        host = FakeHost([((812,), stuck), ((), None), ((), None), ((907,), VACANT)], watchdog=1)
        self.assertEqual(host.check(), {'host_recovered': True, 'session_watchdog': 1})
        self.assertEqual(host.now, 3 * suite.HEALTH_POLL_S)

    def test_a_host_that_stays_down_for_a_minute_stops_the_suite_with_evidence_hints(self):
        for states in ([((812,), {'listener': 'closed', 'occupancy': 'draining'})], [((), None)], [((812,), None)]):
            host = FakeHost(states, watchdog=2)
            with self.assertRaises(suite.HostUnhealthy) as raised:
                host.check()
            stop = raised.exception
            self.assertNotIsInstance(stop, RuntimeError)
            self.assertGreaterEqual(host.now, suite.HEALTH_WAIT_S)
            self.assertEqual(stop.record['session_watchdog'], 2)
            text = '\n'.join([stop.reason, *stop.hints])
            for hint in ('rdx host --daemon-remove', 'rdx host --daemon', 'replayd-2026-10-01-070000.ips', 'log show'):
                self.assertIn(hint, text)
            if states[0][0]:
                self.assertIn('sample 812 5', text)
            self.assertNotIn(TAILNET, text + json.dumps(stop.record))

    def test_an_unreachable_host_is_unhealthy(self):
        host = FakeHost([((812,), VACANT)])
        host.remote = lambda script: ''
        with self.assertRaises(suite.HostUnhealthy) as raised:
            host.check()
        self.assertIn('ssh', raised.exception.reason)
        self.assertEqual(host.status_calls, [])


class DesktopProbe(unittest.TestCase):
    def test_probe_output_parses_one_json_line(self):
        self.assertEqual(suite.parse_probe('{"measured": 100, "median_ms": 7.25, "p90_ms": 12.5, "slow_share": 0.03}\n'),
                         {'measured': 100, 'median_ms': 7.25, 'p90_ms': 12.5, 'slow_share': 0.03})
        self.assertEqual(suite.parse_probe('{"error": "nothing_presented"}'), {'probe_error': 'nothing_presented'})
        for text in ('', 'garbage', '{"measured": 0}', '{"median_ms": "x", "measured": 1, "p90_ms": 1, "slow_share": 0}'):
            self.assertIn('probe_error', suite.parse_probe(text), text)

    def test_window_count_and_windowserver_cpu_parse(self):
        self.assertEqual(suite.parse_window_count('{"onscreen_normal_windows": 5}'), 5)
        self.assertIsNone(suite.parse_window_count('{"error": "no_window_list"}'))
        top = 'Processes: 1 total\n\nPID COMMAND %CPU\n%CPU\n12.0\n%CPU\n24.5\n'
        self.assertEqual(suite.parse_top_cpu(top), 24.5)
        self.assertIsNone(suite.parse_top_cpu('nothing'))

    def test_the_probe_is_built_once_checked_per_run_and_deleted_at_exit(self):
        commands = []

        def run(command, timeout):
            commands.append(command)
            if command[0] == '/usr/bin/xcrun':
                return 0, '/sdk\n'
            if command[0] == '/usr/bin/clang':
                Path(command[command.index('-o') + 1]).write_text('binary')
                return 0, ''
            if command[0] == '/usr/bin/pgrep':
                return 0, '91\n'
            if command[0] == '/usr/bin/top':
                return 0, '%CPU\n10.0\n%CPU\n26.0\n'
            if command[-1] == '--windows':
                return 0, '{"onscreen_normal_windows": 3}\n'
            return 0, '{"measured": 100, "median_ms": 7.0, "p90_ms": 10.0, "slow_share": 0.01}\n'
        probe = suite.DesktopProbe(run=run)
        directory = probe.directory
        first, second = probe.check(), probe.check()
        probe.close()
        self.assertEqual(first, {'measured': 100, 'median_ms': 7.0, 'p90_ms': 10.0, 'slow_share': 0.01,
                                 'windowserver_cpu': 26.0, 'onscreen_normal_windows': 3})
        self.assertEqual(first, second)
        self.assertEqual(sum(1 for command in commands if command[0] == '/usr/bin/clang'), 1)
        self.assertFalse(Path(directory).exists())
        self.assertIn(['/usr/bin/top', '-l', '2', '-s', '3', '-pid', '91', '-stats', 'cpu'], commands)

    def test_a_probe_that_does_not_build_reports_an_error_at_every_check(self):
        def run(command, timeout):
            if command[0] == '/usr/bin/clang':
                return 1, ''
            return 0, '/sdk' if command[0] == '/usr/bin/xcrun' else ''
        probe = suite.DesktopProbe(run=run)
        check = probe.check()
        probe.close()
        self.assertEqual(check['probe_error'], 'build_failed')

    def test_the_probe_never_reads_window_names(self):
        source = (bench.ROOT / 'scripts/latency/desktop_present_probe.m').read_text()
        for name in ('kCGWindowName', 'kCGWindowOwnerName', 'kCGWindowOwnerPID'):
            self.assertNotIn(name, source)
        for setting in ('displaySyncEnabled = NO', 'maximumDrawableCount = 2', 'opaque = YES', 'presentsWithTransaction = NO',
                        'kCGColorSpaceSRGB', 'NSApplicationActivationPolicyRegular', 'framebufferOnly = YES'):
            self.assertIn(setting, source)


NATIVE_FIELDS = {'viewer': 'native', 'viewer_app': 'rdx-app', 'viewer_route': {'join': 'tailscale', 'inside_tailscale': False},
                 'selected_path': 'wired', 'path_hygiene': {'path_class': 'wired'}}


class NativeViewerSuites(unittest.TestCase):
    def suite_result(self, directory, fields):
        """A one-run suite whose run's report also holds `fields`, as a bench run of that viewer writes them."""
        inner = Runner()

        def runner(run_args, locks):
            code, report, path = inner(run_args, locks)
            return code, {**report, **fields}, path
        result, _ = suite.run_suite(args(directory), suite.parse_plan('key/solid:5'), runner=runner, locks=[],
                                    lock_record={'waited_s': 0, 'broken': []}, wait_idle=lambda: None)
        return result

    def test_a_suite_keeps_what_tells_one_viewers_run_from_anothers(self):
        with tempfile.TemporaryDirectory() as directory:
            [run] = self.suite_result(directory, NATIVE_FIELDS)['runs']
            self.assertEqual({name: run.get(name) for name in NATIVE_FIELDS}, NATIVE_FIELDS)

    def test_suites_of_different_viewers_compare_only_when_asked(self):
        with tempfile.TemporaryDirectory() as directory:
            base = self.suite_result(directory, {'path_hygiene': {'path_class': 'wired'}})
            new = self.suite_result(directory, NATIVE_FIELDS)
            for force in (False, True):
                code, text = suite.compare_suites(base, new, threshold_ms=5, threshold_pct=10, force=force)
                self.assertEqual(code, 2, force)
                self.assertIn('different viewers', text)
            code, text = suite.compare_suites(base, new, threshold_ms=5, threshold_pct=10, force=False, cross_viewer=True)
            self.assertEqual(code, 0, text)
            self.assertIn('== key/solid', text)

    def test_retired_electron_flags_are_refused(self):
        native = ['--target', 'x', '--label', 'lan', '--viewer', 'native', '--viewer-bin', NATIVE_BIN]
        for extra in (['--ab', '2', '--runtime-class', 'lan'], ['--dm-fault', 'drop_all:5000'], ['--arm-direct'],
                      ['--preflight'], ['--rule', 'wifi-r7']):
            err = io.StringIO()
            with contextlib.redirect_stderr(err), self.assertRaises(SystemExit) as refused, \
                    mock.patch.object(suite, 'run_live', side_effect=AssertionError('the suite ran')):
                suite.main(native + extra)
            self.assertEqual(refused.exception.code, 2, extra)

    def test_a_native_suite_waits_for_its_own_viewer_too(self):
        run_args = argparse.Namespace(viewer='native', viewer_bin='/opt/rdx-app/RDX Development.app/Contents/MacOS/RDX Development', wait_seconds=30)
        waits = []
        with mock.patch.object(bench, 'wait_for_idle_viewer', side_effect=lambda *a: waits.append(a)):
            suite.wait_idle(run_args)()
        self.assertEqual(waits, [(30, '/opt/rdx-app/RDX Development.app/Contents/MacOS/RDX Development')])


# ---- the quality controls' rule for auto (docs/superpowers/specs/2026-10-07-quality-controls-design.md, section 14) ----

import latency_quality_rule as quality_rule  # noqa: E402

NATIVE_BIN = '/opt/rdx-app/RDX Development.app/Contents/MacOS/RDX Development'


def quality_args(directory, **overrides):
    values = {'label': 'q', 'target': TARGET, 'out': directory, 'window': dict(quality_rule.WINDOW), 'ssh_host': 'build',
              'remote_dir': 'x', 'cli': 'rdx', 'wait_seconds': 1, 'lock_dir': None, 'viewer': 'native',
              'viewer_bin': NATIVE_BIN, 'lan': True, 'inside_tailscale': False, 'quality': None, 'impair': None,
              'route': None, 'rule': quality_rule.RULE, 'quiet': False, 'path_sample': False}
    return argparse.Namespace(**{**values, **overrides})


class QualityRunner:
    """Stands in for latency_bench.run_once: a finished run of the slot's setup, as the bench reports it. `classes` maps
    (label, attempt) to a path class other than wired-lan; `fail` names labels whose run raises."""

    def __init__(self, classes=None, fail=(), fail_message=None):
        self.calls, self.classes, self.fail, self.seen = [], classes or {}, set(fail), {}
        self.fail_message = fail_message or 'latency responder did not start on the host'

    def __call__(self, run_args, locks):
        self.calls.append(copy.copy(run_args))
        self.seen[run_args.label] = self.seen.get(run_args.label, 0) + 1
        attempt = self.seen[run_args.label]
        if run_args.label in self.fail:
            raise RuntimeError(self.fail_message)
        path_class = self.classes.get((run_args.label, attempt), 'wired-lan')
        report = {**bench.ViewerKind(run_args).record(''), 'label': run_args.label, 'window_requested': run_args.window,
                  'path_hygiene': {'path_class': path_class}, 'error': None, 'timeout_ms': 2000}
        if run_args.sustain:
            report.update(kind='sustain', sustain_s=run_args.sustain, journal_closed='expired',
                          summary={'frames': {'presented': 7000}, 'quality': {}})
        else:
            report.update(trials=run_args.trials,
                          events=[headline_trial(index + 1, 'direct', 60.0) for index in range(run_args.trials)]
                          + [{'kind': 'done', 'reason': 'completed', 'trials': run_args.trials}])
        path = Path(run_args.out_dir) / f'{run_args.label}-{attempt}.json'
        path.write_text(json.dumps(report))
        return 0, report, path


def quality_hooks(log, quiet=None, health=None):
    return dict(locks=[], lock_record={'waited_s': 0, 'broken': []}, platform_pair=PLATFORM,
                quiet=quiet or (lambda: log.append('quiet') or {'quiet_wait_s': 0.0}),
                health=health or (lambda: log.append('health') or {'host_recovered': False, 'session_watchdog': 0}))


def run_quality(directory, runner, log, **overrides):
    return suite.run_quality(quality_args(directory, **overrides), runner=runner, **quality_hooks(log))


class QualitySuite(unittest.TestCase):
    def test_the_design_is_six_cases_of_two_pairs_a_then_f_with_three_runs_each(self):
        slots = suite.quality_slots()
        self.assertEqual(len(slots), 72)
        self.assertEqual(slots[:7], [('clean', 'A', 1, 'key/busy'), ('clean', 'A', 1, 'key/text'),
                                     ('clean', 'A', 1, 'sustain/busy'), ('clean', 'F', 1, 'key/busy'),
                                     ('clean', 'F', 1, 'key/text'), ('clean', 'F', 1, 'sustain/busy'),
                                     ('clean', 'A', 2, 'key/busy')])
        self.assertEqual([case for case, *_ in slots][::12], list(quality_rule.CASES))

    def test_every_slot_has_a_label_the_bench_takes(self):
        prefix = 'p' * suite.QUALITY_PREFIX_MAX
        labels = [suite.quality_label(prefix, slot) for slot in suite.quality_slots()]
        self.assertEqual(len(set(labels)), 72)
        self.assertLessEqual(max(len(label) for label in labels), suite.LABEL_MAX)
        suite.check_quality_prefix(prefix)
        with self.assertRaises(ValueError):
            suite.check_quality_prefix(prefix + 'p')

    def test_a_slot_starts_the_app_with_its_arms_quality_its_cases_link_and_the_rules_window(self):
        with tempfile.TemporaryDirectory() as directory:
            args = quality_args(directory)
            cases = {('rate8', 'A', 1, 'key/busy'): ('auto,priority=2', 'rate8:0', None, 'key', 'busy', 60, None),
                     ('relay', 'F', 2, 'key/text'): ('manual,scale=100,priority=2', 'relay:0', 'relayed', 'key', 'text',
                                                     60, None),
                     ('clean', 'A', 1, 'sustain/busy'): ('auto,priority=2', None, None, 'key', 'busy', 60, 120)}
            for slot, wanted in cases.items():
                run_args = suite.quality_run_args(args, directory, slot, 'label')
                found = (run_args.quality['text'], (run_args.impair or {}).get('text'), run_args.route, run_args.input,
                         run_args.pattern, run_args.trials, run_args.sustain)
                self.assertEqual(found, wanted, slot)
                self.assertEqual((run_args.window, run_args.path_sample, run_args.quiet, run_args.settle_ms),
                                 (quality_rule.WINDOW, True, False, suite.AB_SETTLE_MS), slot)
            relay = suite.quality_run_args(args, directory, ('relay', 'F', 2, 'key/text'), 'label')
            self.assertEqual(bench.app_arguments(relay),
                             ['--quality', 'manual', '--scale', '100', '--priority', '2', '--no-remember',
                              '--fault', 'impair:0:relay', '--fault', 'route:relayed'])
            self.assertEqual(bench.app_arguments(suite.quality_run_args(args, directory, ('clean', 'A', 1, 'key/busy'), 'l')),
                             ['--quality', 'auto', '--priority', '2', '--no-remember'])

    def test_a_suite_runs_every_slot_once_in_order_and_the_evaluator_reads_it(self):
        with tempfile.TemporaryDirectory() as directory:
            log, runner = [], QualityRunner()
            result, path = run_quality(directory, runner, log)
            saved = json.loads(path.read_text())
            attempts = quality_rule.load_attempts([str(path)])
            # The report is stamped with the slot it measured, and the guard's record.
            report = json.loads(Path(saved['attempts'][0]['report']).read_text())
        self.assertEqual((saved['kind'], saved['rule'], saved['platform_pair']),
                         (quality_rule.SUITE_KIND, 'quality-auto', PLATFORM))
        self.assertEqual(len(runner.calls), 72)
        self.assertTrue(all(item['validity']['valid'] and item['exit'] == 0 for item in saved['attempts']))
        self.assertEqual([item['slot'] for item in saved['attempts'][:3]],
                         ['clean/A#1/key-busy', 'clean/A#1/key-text', 'clean/A#1/sustain-busy'])
        self.assertEqual(log.count('quiet'), 72)
        self.assertIn('finished_at', saved)
        self.assertEqual(saved['window_requested'], quality_rule.WINDOW)
        evaluated = quality_rule.evaluate(attempts)
        self.assertEqual(evaluated['cases']['clean']['counted_pairs'],
                         {measure: [1, 2] for measure in quality_rule.MEASURES})
        self.assertEqual((report['case'], report['arm'], report['pair'], report['measure']),
                         ('clean', 'A', 1, 'key/busy'))
        self.assertEqual(report['quiet'], {'quiet_wait_s': 0.0})

    def test_a_run_off_the_wired_path_is_rerun_once_and_never_a_third_time(self):
        with tempfile.TemporaryDirectory() as directory:
            log = []
            wifi = {('q-clean-A1-key-busy', 1): 'wifi-lan', ('q-clean-A1-key-text', 1): 'wifi-lan',
                    ('q-clean-A1-key-text', 2): 'wifi-lan'}
            runner = QualityRunner(classes=wifi)
            _, path = run_quality(directory, runner, log)
            saved = json.loads(path.read_text())
        named = [(item['slot'], item['attempt'], item['validity']['valid']) for item in saved['attempts'][:5]]
        self.assertEqual(named, [('clean/A#1/key-busy', 1, False), ('clean/A#1/key-busy', 2, True),
                                 ('clean/A#1/key-text', 1, False), ('clean/A#1/key-text', 2, False),
                                 ('clean/A#1/sustain-busy', 1, True)])
        self.assertEqual(len(saved['attempts']), 74)

    def test_a_run_that_fails_is_recorded_invalid_and_rerun(self):
        user_at_host = '@'.join(('operator', 'lab-mac.example.test'))
        secret_err = f'remote command failed (255): {user_at_host} 192.0.2.8 [2001:db8::5]: timeout'
        with tempfile.TemporaryDirectory() as directory, contextlib.redirect_stderr(io.StringIO()):
            log = []
            _, path = run_quality(directory, QualityRunner(fail={'q-clean-A1-key-busy'}, fail_message=secret_err), log)
            saved_text = path.read_text()
            saved = json.loads(saved_text)
        first = saved['attempts'][0]
        self.assertEqual((first['slot'], first['attempt'], first['validity']['valid']), ('clean/A#1/key-busy', 1, False))
        self.assertIn('run failed', first['validity']['reasons'][0])
        for secret in ('operator', 'lab-mac.example.test', '192.0.2.8', '2001:db8::5'):
            self.assertNotIn(secret, saved_text)
        self.assertEqual(saved['attempts'][1]['attempt'], 2)
        self.assertIn('health', log)

    def test_a_host_that_does_not_get_quiet_stops_the_suite_before_the_run_and_resume_continues_it(self):
        with tempfile.TemporaryDirectory() as directory:
            log, runner = [], QualityRunner()
            hooks_ = quality_hooks(log, quiet=QuietAfter(4))
            stopped, path = suite.run_quality(quality_args(directory), runner=runner, **hooks_)
            self.assertEqual(len(runner.calls), 4)
            self.assertEqual(stopped['stopped']['slot'], 'clean/F#1/key-text')
            self.assertEqual(len(stopped['attempts']), 4)
            self.assertIn('--rule quality-auto --resume ' + str(path), suite.quality_stop_text(stopped, path))
            self.assertNotIn(TARGET, suite.quality_stop_text(stopped, path))
            resumed_runner = QualityRunner()
            resumed, _ = suite.resume_quality(quality_args(directory), path, runner=resumed_runner, **quality_hooks(log))
        self.assertEqual(len(resumed_runner.calls), 68)
        self.assertEqual(len(resumed['attempts']), 72)
        self.assertEqual([stop['slot'] for stop in resumed['stops']], ['clean/F#1/key-text'])
        self.assertNotIn('stopped', resumed)

    def test_resume_continues_a_slot_whose_only_attempt_was_invalid(self):
        with tempfile.TemporaryDirectory() as directory:
            log = []
            wifi = {('q-clean-A1-key-busy', 1): 'wifi-lan'}
            stopped, path = suite.run_quality(quality_args(directory), runner=QualityRunner(classes=wifi),
                                              **quality_hooks(log, quiet=QuietAfter(1)))
            self.assertEqual([(item['attempt'], item['validity']['valid']) for item in stopped['attempts']],
                             [(1, False)])
            runner = QualityRunner()
            resumed, _ = suite.resume_quality(quality_args(directory), path, runner=runner, **quality_hooks(log))
        self.assertEqual(runner.calls[0].label, 'q-clean-A1-key-busy')
        self.assertEqual(len(resumed['attempts']), 73)

    def test_resume_refuses_another_suite(self):
        with tempfile.TemporaryDirectory() as directory:
            log = []
            _, path = suite.run_quality(quality_args(directory), runner=QualityRunner(),
                                        **quality_hooks(log, quiet=QuietAfter(1)))
            saved = json.loads(path.read_text())
            for change in ({'rule': 'wifi-r7'}, {'kind': 'latency_ab_suite'}, {'window_requested': {'width': 1, 'height': 2}}):
                path.write_text(json.dumps({**saved, **change}))
                with self.assertRaises(ValueError, msg=change):
                    suite.resume_quality(quality_args(directory), path, runner=QualityRunner(), **quality_hooks(log))
            path.write_text(json.dumps({**saved, 'platform_pair': 'macos-arm64/linux'}))
            with self.assertRaises(RuntimeError):
                suite.resume_quality(quality_args(directory), path, runner=QualityRunner(), **quality_hooks(log))


class QualityCli(unittest.TestCase):
    def main(self, *argv):
        with mock.patch.object(suite, 'run_quality_live', return_value=({'label': 'q', 'attempts': []}, Path('x'))) as live, \
                mock.patch.object(suite, 'run_live', side_effect=AssertionError('a plain suite would run')), \
                mock.patch.object(bench.os.path, 'isfile', return_value=True), \
                contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            try:
                code = suite.main(list(argv))
            except SystemExit as exit_:
                code = exit_.code
        return code, live

    BASE = ('--target', TARGET, '--label', 'q', '--rule', 'quality-auto', '--viewer', 'native', '--viewer-bin', NATIVE_BIN,
            '--lan')

    def test_the_rule_runs_with_the_native_viewer_in_the_rules_window(self):
        code, live = self.main(*self.BASE)
        self.assertEqual(code, 0)
        run_args = live.call_args.args[0]
        self.assertEqual((run_args.rule, run_args.window), ('quality-auto', quality_rule.WINDOW))
        self.assertIsNone(live.call_args.args[1])
        code, live = self.main(*self.BASE, '--window', '1280x800', '--resume', 'suite.json')
        self.assertEqual((code, live.call_args.args[1]), (0, Path('suite.json')))

    def test_the_rule_sets_every_option_of_its_arms_itself(self):
        for extra in (['--window', '1600x1000'], ['--quality', 'auto'], ['--impair', 'rate8'], ['--route', 'relayed'],
                      ['--plan', 'key/solid:60'], ['--compare', 'base.json'],
                      ['--label', 'p' * (suite.QUALITY_PREFIX_MAX + 1)]):
            args = [item for item in self.BASE]
            if '--label' in extra:
                args = args[:2] + args[4:]
            code, live = self.main(*args, *extra)
            self.assertEqual(code, 2, extra)
            live.assert_not_called()

    def test_the_rule_needs_the_apps_path_and_a_target_and_a_label(self):
        for base in (('--target', TARGET, '--label', 'q', '--rule', 'quality-auto'),
                     ('--label', 'q', '--rule', 'quality-auto', '--viewer', 'native', '--viewer-bin', NATIVE_BIN),
                     ('--target', TARGET, '--rule', 'quality-auto', '--viewer', 'native', '--viewer-bin', NATIVE_BIN)):
            code, live = self.main(*base)
            self.assertEqual(code, 2, base)
            live.assert_not_called()

    def test_a_resume_file_that_cannot_be_read_is_a_usage_error(self):
        with tempfile.TemporaryDirectory() as directory:
            broken = Path(directory) / 'broken.json'
            broken.write_text('not json')
            for resume in (Path(directory) / 'none.json', broken):
                base = [item for item in self.BASE if item not in ('--label', 'q')]
                code, live = self.main(*base, '--resume', str(resume))
                self.assertEqual(code, 2, resume)
                live.assert_not_called()



if __name__ == '__main__':
    unittest.main()
