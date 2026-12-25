"""Tests for latency_windows.py with synthetic PowerShell output. Addresses are documentation ranges, or Tailscale
addresses assembled from integers at run time, so no private or Tailscale literal sits in this file or a fixture."""
import argparse
import contextlib
import io
import ipaddress
import json
import re
import os
import signal
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import latency_bench as bench  # noqa: E402
import latency_path  # noqa: E402
import latency_windows as windows  # noqa: E402
import test_windows_work_root as work_root_fixtures  # noqa: E402

SCRIPTS = Path(__file__).resolve().parent
FIXTURES = SCRIPTS / 'latency/fixtures'
RUN = 'cd' * 16
WIRED_V4, OTHER_V4, PEER_V4 = '192.0.2.10', '198.51.100.7', '203.0.113.5'
WIRED_V6 = '2001:db8::10'
# A Tailscale address, built from Tailscale's own network so no literal sits here.
TAILNET_V4 = str(latency_path.TAILSCALE_NETWORKS[0].network_address + 77)


def lines(path):
    return (FIXTURES / path).read_text().splitlines()


def watch_lines(*, adapters, addresses, endpoints, start, end, cpu=(), busy=(20, 35)):
    """Watcher output: adapters and addresses once, counters at start, `cpu` samples, one path sample, counters at end."""
    out = [f'~a {index} {kind} {int(tailscale)} {media}' for index, kind, tailscale, media in adapters]
    out += [f'~ip {index} {address}' for index, address in addresses]
    out += [f'~busy start {busy[0]}'] + [f'~s start {index} {rx} {tx}' for index, (rx, tx) in start.items()]
    out.append('~ready')
    for stamp, rows in cpu:
        out += [f'c {pid} {ppid} {seconds} {role}' for pid, ppid, seconds, role in rows] + [f'@ {stamp}']
    out += ['~begin'] + [f'~u {tag} {address} {port}' for tag, address, port in endpoints] + ['~end']
    out += [f'~s end {index} {rx} {tx}' for index, (rx, tx) in end.items()] + [f'~busy end {busy[1]}', '~done']
    return out


ETHERNET = (4, 6, False, '802.3')
WIFI = (7, 71, False, 'Native 802.11')
TAILSCALE = (9, 53, True, 'Unspecified')
VIRTUAL = (12, 53, False, 'Unspecified')


class Idle(unittest.TestCase):
    def test_query_user_idle_times_in_minutes(self):
        for text, minutes in (('none', 0), ('.', 0), ('7', 7), ('1:05', 65), ('2+03:04', 2 * 1440 + 184)):
            self.assertEqual(windows.parse_idle_minutes(text), minutes, text)

    def test_anything_else_is_unknown(self):
        for text in (None, '', 'IDLE TIME', '1:5x', '+3', '-2'):
            self.assertIsNone(windows.parse_idle_minutes(text), text)


class Preflight(unittest.TestCase):
    def facts(self, **changes):
        facts = json.loads((FIXTURES / 'windows-preflight.json').read_text())
        facts.update(changes)
        return facts

    def test_the_fixture_passes(self):
        self.assertEqual(windows.preflight_reasons(self.facts(), component=COMPONENT), [])

    def test_each_check_names_its_failure_with_names_and_numbers_only(self):
        cases = {
            'foreign build tools running: cargo, cl': {'build_tools': ['cl', 'cargo']},
            'console session is Disconnected, not Active': {'console': {'state': 'Disconnected', 'idle': 'none'}},
            'no console session': {'console': None},
            'LogonUI.exe runs (the PC is locked)': {'logonui': True},
            '1.50 GB free on C:, under 2.0 GB': {'c_free_gb': 1.5},
            'the SSH user is not the console user, so %LOCALAPPDATA% differs': {'same_user': False},
        }
        for reason, change in cases.items():
            self.assertEqual(windows.preflight_reasons(self.facts(**change), component=COMPONENT), [reason], reason)

    def test_node_counts_as_build_load_only_while_it_computes(self):
        # Long-lived node apps (tray helpers, local servers) sit idle; a build's node keeps a core busy.
        self.assertEqual(windows.preflight_reasons(self.facts(node_cpu=[0.0, 1.5, 3.0]), component=COMPONENT), [])
        self.assertEqual(windows.preflight_reasons(self.facts(node_cpu=[0.0, 30.0]), component=COMPONENT),
                         ['foreign build tools running: node'])
        self.assertEqual(windows.preflight_reasons(self.facts(build_tools=['cargo'], node_cpu=[80.0]),
                                                   component=COMPONENT),
                         ['foreign build tools running: cargo, node'])
        # PowerShell writes a one-element array as a bare number.
        self.assertEqual(windows.preflight_reasons(self.facts(node_cpu=45.5), component=COMPONENT),
                         ['foreign build tools running: node'])

    def test_owner_idle_reads_the_console_session(self):
        self.assertEqual(windows.idle_minutes(self.facts()), 42)
        self.assertIsNone(windows.idle_minutes(self.facts(console=None)))

    def test_what_time_can_fix_is_waited_for_and_what_it_cannot_stops_the_run(self):
        def verdict(require_idle=True, **change):
            facts = self.facts(**change)
            reasons = windows.preflight_reasons(facts, component=COMPONENT)
            return windows.preflight_verdict(facts, reasons, require_idle=require_idle)
        self.assertEqual(verdict(), 'go')
        for change in ({'build_tools': ['node']}, {'logonui': True}, {'console': {'state': 'Disconnected', 'idle': '50'}},
                       {'console': {'state': 'Active', 'idle': '3'}}):
            self.assertEqual(verdict(**change), 'wait', change)
        self.assertEqual(verdict(require_idle=False, console={'state': 'Active', 'idle': 'none'}), 'go')
        for change in ({'c_free_gb': 1.0}, {'same_user': False}, {'firewall': []}, {'build_tools': ['node'], 'c_free_gb': 1}):
            self.assertEqual(verdict(**change), 'stop', change)

    def test_an_owner_window_skips_only_the_idle_requirement_while_it_is_open(self):
        clock = mock.Mock(return_value=1000.0)
        window = windows.OwnerWindow(30, clock=clock)
        busy = {'console': {'state': 'Active', 'idle': '2'}}

        def wait(owner_window, **change):
            facts = self.facts(**{**busy, **change})
            reasons = windows.preflight_reasons(facts, component=COMPONENT)
            with mock.patch.object(windows, 'pc_preflight', return_value=(facts, reasons)):
                return windows.wait_for_pc('pc', COMPONENT, require_idle=True, wait=0, sleep=lambda _: None,
                                           owner_window=owner_window)
        self.assertEqual(wait(window)['console']['idle'], '2')
        self.assertEqual(window.idle_seen, 2)
        # Every other reason still refuses inside the window.
        with self.assertRaisesRegex(RuntimeError, 'foreign build tools'):
            wait(window, build_tools=['node'])
        with self.assertRaisesRegex(RuntimeError, 'free on C:'):
            wait(window, c_free_gb=1.0)
        # Past the window, and without one, the idle requirement is back.
        clock.return_value = 1000.0 + 30 * 60
        with self.assertRaisesRegex(RuntimeError, 'not ready'):
            wait(window)
        with self.assertRaisesRegex(RuntimeError, 'not ready'):
            wait(None)

    def test_an_owner_window_is_recorded_in_the_report_with_the_idle_minutes_seen(self):
        window = windows.OwnerWindow(45, clock=lambda: 1_700_000_000.0)
        window.idle_seen = 3
        report = window.annotate({'error': None})
        self.assertEqual(report['owner_window'], {'started_at': '2023-11-14T22:13:20+00:00', 'minutes': 45,
                                                  'idle_minutes_seen': 3})
        self.assertEqual(window.annotate({'x': 1}).keys(), {'x', 'owner_window'})

    def test_a_persistent_direct_media_setting_is_reported_never_a_refusal(self):
        facts = self.facts(persistent_direct_media={'user': '0', 'machine': None})
        self.assertEqual(windows.preflight_reasons(facts, component=COMPONENT), [])
        self.assertEqual(windows.persistent_direct_media(facts), {'user': '0', 'machine': None})


COMPONENT = 'rdx-host-development-win32-x64-' + 'ab' * 32


def rule(protocol, port='49379', action='Allow', profile='Private', enabled=True, component=COMPONENT, direction='Inbound',
         scoped=False):
    return {'component': component, 'protocol': protocol, 'local_port': port, 'action': action, 'profile': profile,
            'enabled': enabled, 'direction': direction, 'scoped': scoped}


class Firewall(unittest.TestCase):
    def reasons(self, rules, component=COMPONENT, shielded=False):
        return windows.firewall_reasons(rules, component, shielded=shielded)

    def test_allow_rules_for_tcp_and_udp_on_the_exact_component_pass(self):
        self.assertEqual(self.reasons([rule('TCP'), rule('UDP')]), [])
        self.assertEqual(self.reasons([rule('Any', port='Any', profile='Any')]), [])

    def test_a_missing_protocol_is_named_with_the_owners_command(self):
        reasons = self.reasons([rule('TCP')])
        self.assertEqual(len(reasons), 1)
        self.assertIn('UDP', reasons[0])
        self.assertIn('rdx host allow-firewall', reasons[0])

    def test_rules_that_do_not_cover_the_host_do_not_count(self):
        for other in (rule('UDP', component=COMPONENT[:-2] + 'cd'), rule('UDP', port='8080'), rule('UDP', enabled=False),
                      rule('UDP', profile='Public'), rule('UDP', direction='Outbound'),
                      rule('UDP', component='rdx-host-development-win32-x64')):
            self.assertTrue(self.reasons([rule('TCP'), other]), other)

    def test_a_block_rule_for_the_host_wins_over_any_allow_rule(self):
        for block in (rule('UDP', action='Block', port='Any', profile='Any'),
                      rule('Any', action='Block', port='Any', profile='Any', component='any')):
            reasons = self.reasons([rule('TCP'), rule('UDP'), block])
            self.assertEqual(len(reasons), 1, block)
            self.assertIn('block', reasons[0])

    def test_narrowed_rules_neither_admit_nor_block_the_host(self):
        # Scoped as `rdx host` judges it: owner, package, service, addresses, remote ports, interfaces or authentication.
        self.assertTrue(self.reasons([rule('TCP'), rule('UDP', scoped=True)]))
        self.assertTrue(self.reasons([rule('TCP'), {key: value for key, value in rule('UDP').items() if key != 'scoped'}]))
        narrowed_block = rule('Any', action='Block', port='Any', profile='Any', component='any', scoped=True)
        self.assertEqual(self.reasons([rule('TCP'), rule('UDP'), narrowed_block]), [])

    def test_blocking_all_incoming_connections_stops_the_run_even_with_rules(self):
        reasons = self.reasons([rule('TCP'), rule('UDP')], shielded=True)
        self.assertEqual(len(reasons), 1)
        self.assertIn('blocks all incoming connections', reasons[0])

    def test_the_component_must_be_named_exactly(self):
        for component in (None, '', 'rdx-host-*', '..\\other', COMPONENT + '\\rdx-host.exe'):
            with self.assertRaises(ValueError):
                windows.check_component(component)
        self.assertEqual(windows.check_component(COMPONENT), COMPONENT)


class AdapterKinds(unittest.TestCase):
    def test_interface_type_media_and_tailscale_decide_the_kind(self):
        kind = windows.adapter_kind
        self.assertEqual(kind(6, '802.3', False), 'wired')
        self.assertEqual(kind(0, '802.3', False), 'wired')
        self.assertEqual(kind(71, 'Native 802.11', False), 'wifi')
        self.assertEqual(kind(0, 'Wireless LAN', False), 'wifi')
        self.assertEqual(kind(53, 'Unspecified', True), 'tailscale')
        self.assertEqual(kind(53, 'Unspecified', False), 'other')
        self.assertEqual(kind(24, 'Unspecified', False), 'other')


class HostEnd(unittest.TestCase):
    def samples(self, endpoints, *, start=None, end=None, adapters=(ETHERNET, WIFI, TAILSCALE)):
        start = start or {4: (1_000_000, 1_000_000), 7: (500, 500), 9: (100, 100)}
        end = end or {4: (2_000_000, 41_000_000), 7: (800, 700), 9: (300, 200)}
        text = watch_lines(adapters=adapters, addresses=[(4, WIRED_V4), (4, WIRED_V6), (7, OTHER_V4), (9, TAILNET_V4)],
                           endpoints=endpoints, start=start, end=end)
        return windows.parse_watch(text).samples

    def test_the_direct_socket_takes_the_kind_of_the_adapter_owning_its_address(self):
        samples = self.samples([('host', WIRED_V4, '49379'), ('host', WIRED_V4, '50100')])
        summary = latency_path.end_summary(samples, 'host')
        self.assertEqual(summary['direct']['kind'], 'wired')

    def test_webrtc_media_is_the_adapter_that_carried_ninety_percent_of_the_physical_delta(self):
        samples = self.samples([('host', WIRED_V4, '50100'), ('host', OTHER_V4, '50101'), ('host', TAILNET_V4, '50102')])
        summary = latency_path.end_summary(samples, 'host')
        self.assertEqual(summary['webrtc']['kind'], 'wired')
        self.assertEqual(summary['webrtc']['mb_out'], 40.0)
        self.assertIsNone(summary['direct'])

    def test_an_adapter_owning_no_endpoint_of_the_process_is_never_the_media_adapter(self):
        samples = self.samples([('host', OTHER_V4, '50101')])
        self.assertEqual(latency_path.end_summary(samples, 'host')['webrtc']['kind'], 'unknown')

    def test_without_a_ninety_percent_adapter_the_kind_is_unknown(self):
        samples = self.samples([('host', WIRED_V4, '50100'), ('host', OTHER_V4, '50101')],
                               end={4: (2_000_000, 21_000_000), 7: (10_000_000, 10_000_000), 9: (100, 100)})
        self.assertEqual(latency_path.end_summary(samples, 'host')['webrtc']['kind'], 'unknown')

    def test_tailscale_media_wins_although_its_bytes_also_cross_the_underlay(self):
        # The literal rule (90 % of wired + wifi + tailscale) reads this run as unknown: the tunnel's 40 MB also cross
        # the wired underlay, so neither adapter reaches 90 %. Shares are taken against the physical delta instead.
        samples = self.samples([('host', WIRED_V4, '50100'), ('host', TAILNET_V4, '50102')],
                               end={4: (3_000_000, 43_400_000), 7: (500, 500), 9: (1_000_100, 40_000_100)})
        self.assertEqual(latency_path.end_summary(samples, 'host')['webrtc']['kind'], 'tailscale')

    def test_wildcard_and_loopback_endpoints_name_no_adapter(self):
        samples = self.samples([('host', '0.0.0.0', '50100'), ('host', '::', '50101'), ('host', '127.0.0.1', '50102')])
        self.assertEqual(latency_path.end_summary(samples, 'host')['webrtc']['kind'], 'unknown')

    def test_wifi_megabytes_come_from_wifi_adapters_only(self):
        samples = self.samples([], start={4: (0, 0), 7: (0, 0), 9: (0, 0)},
                               end={4: (9_000_000, 0), 7: (1_500_000, 1_000_000), 9: (5_000_000, 0)})
        self.assertEqual(samples.wifi_mb(), 2.5)

    def test_missing_counters_leave_wifi_and_media_unknown(self):
        text = [line for line in watch_lines(adapters=(ETHERNET,), addresses=[(4, WIRED_V4)],
                                             endpoints=[('host', WIRED_V4, '50100')], start={4: (0, 0)},
                                             end={4: (0, 9_000_000)}) if not line.startswith('~s end')]
        samples = windows.parse_watch(text).samples
        self.assertIsNone(samples.wifi_mb())
        self.assertIsNone(latency_path.end_summary(samples, 'host')['webrtc'])

    def test_the_host_fixture_classifies_a_wired_direct_run(self):
        watched = windows.parse_watch(lines('windows-watch-host.txt'))
        summary = latency_path.end_summary(watched.samples, 'host')
        self.assertEqual(summary['direct']['kind'], 'wired')
        self.assertEqual(watched.busy, {'start': 12, 'end': 31})
        self.assertEqual(watched.lookup, 'executable_path')
        self.assertTrue(watched.done)


class Cpu(unittest.TestCase):
    def test_host_rows_become_the_host_role_timed_by_the_watchers_own_clock(self):
        text = watch_lines(adapters=(), addresses=[], endpoints=[], start={}, end={},
                           cpu=[(0, [(10, 4, '1.000', 'host')]), (1000, [(10, 4, '1.500', 'host'), (11, 10, '0.2', 'host')]),
                                (2000, [(10, 4, '2.250', 'host'), (11, 10, '0.4', 'host')])])
        watched = windows.parse_watch(text)
        usage = bench.cpu_usage(watched.cpu)
        self.assertEqual(usage['host']['p50'], 72.5)

    def test_unknown_roles_and_malformed_rows_are_dropped(self):
        text = ['c 1 0 1.0 shell', 'c x 0 1.0 host', 'c 2 0 soon host', '@ 0', 'c 1 0 2 host', '@ nope']
        watched = windows.parse_watch(text)
        self.assertEqual(watched.cpu, [(0.0, {})])


class Journal(unittest.TestCase):
    def test_only_complete_records_are_parsed_while_the_writer_writes(self):
        records = [{'schema_version': 1, 'run_id': RUN, 'sequence': 1, 'kind': 'journal_started'},
                   {'schema_version': 1, 'run_id': RUN, 'sequence': 2, 'kind': 'armed'}]
        text = ''.join(json.dumps(record) + '\n' for record in records) + '{"schema_version": 1, "run_'
        complete = windows.complete_records(text)
        self.assertEqual(bench.parse_journal(complete, RUN)['events'], [{'kind': 'armed'}])
        self.assertEqual(windows.complete_records('no newline yet'), '')

class Commands(unittest.TestCase):
    def test_ssh_and_scp_use_batch_mode_and_the_jump_host_when_given(self):
        pc = windows.Pc('pc', jump=None)
        # The system ssh with the user's config: the bench's ssh wrapper on PATH knows only the build Mac.
        self.assertEqual(pc.ssh_command('ver')[:4], ['/usr/bin/ssh', '-o', 'BatchMode=yes', '-o'])
        jumped = windows.Pc('pc', jump='buildmac')
        self.assertIn('ProxyJump=buildmac', ' '.join(jumped.ssh_command('ver')))
        scp = jumped.scp_command([Path('/tmp/a.ps1')], 'D:\\rdx-work\\latency\\run-1')
        self.assertEqual(scp[0], '/usr/bin/scp')
        self.assertIn('ProxyJump=buildmac', ' '.join(scp))
        self.assertEqual(scp[-1], 'pc:D:/rdx-work/latency/run-1/')

    def test_powershell_runs_an_uploaded_file_with_plain_token_arguments(self):
        command = windows.powershell('D:\\rdx-work\\latency\\run-1\\task.ps1', Action='start', Role='responder', Limit=60)
        self.assertEqual(command, 'powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File '
                                  'D:\\rdx-work\\latency\\run-1\\task.ps1 -Action start -Role responder -Limit 60')

    def test_a_parameter_the_script_does_not_declare_is_refused(self):
        with self.assertRaises(ValueError):
            windows.powershell('D:\\rdx-work\\latency\\run-1\\task.ps1', Action='start', Seconds=5)

    def test_ssh_errors_never_carry_an_address(self):
        failed = subprocess.CompletedProcess([], 255, b'', b'ssh: connect to host 192.0.2.4 port 22: Operation timed out\n'
                                                           b'via 2001:db8::4\n')
        with mock.patch.object(windows.subprocess, 'run', return_value=failed):
            with self.assertRaises(RuntimeError) as raised:
                windows.Pc('pc').run('ver')
        self.assertNotIn('192.0.2.4', str(raised.exception))
        self.assertNotIn('2001:db8::4', str(raised.exception))
        self.assertIn('<address>', str(raised.exception))

    def test_anything_cmd_exe_could_reinterpret_is_refused(self):
        for value in ('a b', 'a"b', 'a&b', 'a|b', 'a^b', '%TEMP%', 'a>b', '', 'a;b', "a'b"):
            with self.assertRaises(ValueError):
                windows.powershell('D:\\x\\watch.ps1', RunDir=value)


class Reports(unittest.TestCase):
    REQUIRED = ('schema_version', 'run_id', 'label', 'input', 'pattern', 'timeout_ms', 'trials', 'arm', 'pair', 'slot',
                'platform_pair', 'host_load', 'path_hygiene', 'settle_ms', 'require_direct', 'started_at', 'cli_version',
                'responder_ready', 'window_requested', 'surface', 'locks', 'host_stages', 'host_stages_reason', 'cpu',
                'summary', 'events', 'host_cpu_busy', 'desktop')

    def test_a_windows_host_report_carries_every_key_and_says_what_windows_cannot_measure(self):
        report = windows.failed_report(run_identity('host', 'direct', 1), error='the responder did not start')
        for key in self.REQUIRED:
            self.assertIn(key, report)
        self.assertEqual(report['platform_pair'], 'macos-arm64/windows')
        self.assertIsNone(report['host_load'])
        self.assertIsNone(report['host_stages'])
        self.assertEqual(report['host_stages_reason'], 'windows_host')
        self.assertTrue(report['diagnostic'])
        self.assertEqual(report['events'], [])

def run_identity(direction, arm, pair, mode='key/solid', trials=5):
    kind, pattern = mode.split('/')
    return windows.RunIdentity(direction=direction, label=f'w-{arm}-{kind}-{pattern}-{pair}',
                               input=kind, pattern=pattern, trials=trials, arm=arm, pair=pair, runtime_class='lan',
                               window={'width': 1280, 'height': 800}, settle_ms=5000, require_direct=arm == 'direct')


class FakePc(windows.Pc):
    """The PC as the driver sees it over SSH: canned replies per script and action, every command recorded. It keeps
    task.ps1's registry: a start is refused while any task is registered, and finish or clean delete the task. Calls
    listed in `failures` as (script, action) fail once each, as over a dropped SSH connection."""

    # The work root as the PC has it: already private, so a test about something else sees no change to it.
    acl = work_root_fixtures.PRIVATE
    # The owner (a SID) of what the test names, and whether the responder program is already on the PC.
    owners, cached = {}, False

    def __init__(self, journal, watch=(), failures=()):
        super().__init__('pc-under-test')
        self.journal, self.watch, self.commands, self.uploads = journal, list(watch), [], []
        self.failures = list(failures)
        self.tasks, self.roles = set(), {}

    def run(self, remote, *, timeout=120, check=True):
        self.commands.append(remote)
        if remote.startswith('whoami'):
            return work_root_fixtures.WHOAMI + '\r\n'
        if remote.startswith('icacls') and '/grant' in remote:
            self.acl = work_root_fixtures.PRIVATE
            return ''
        if remote.startswith('icacls'):
            return self.acl
        if 'GetOwner' in remote:
            return next((sid for needle, sid in self.owners.items() if needle in remote), 'S-1-5-32-544') + '\r\n'
        if remote.startswith('if exist') and self.cached:
            return 'cached\r\n'
        if '-Action read' in remote:
            return self.journal
        return 'rdx 0.0.0 (development test)\n' if remote.endswith('--version') else ''

    def json(self, remote, *, timeout=120):
        self.commands.append(remote)
        action = re.search(r'-Action (\w+)', remote).group(1)
        failure = (re.search(r'\\(\w+)\.ps1', remote).group(1), action)
        if failure in self.failures:
            self.failures.remove(failure)
            raise RuntimeError('PC command failed (255): Connection reset')
        if 'task.ps1' in remote:
            return self.task(action, re.search(r'-RunDir (\S+)(?: -Role (\w+))?', remote).groups(),
                             re.search(r'-Task (\S+)', remote))
        return {'clean': {'cleaned': True}}[action]

    def task(self, action, key, named):
        """`key` is (run directory, role): task.ps1 finds a run's task by its role's name file."""
        if action == 'start':
            # As task.ps1: the host owner's task runs beside the others.
            if any(not name.startswith('rdx-lat-hostowner-') for name in self.tasks):
                return {'started': False, 'reason': 'another_task', 'tasks': len(self.tasks)}
            self.roles[key] = f'rdx-lat-{key[1]}-{len(self.commands):08x}'
            self.tasks.add(self.roles[key])
            self.task_started(key[1])
            return {'started': True, 'task': self.roles[key]}
        name = named.group(1) if named else self.roles.pop(key, None)
        self.tasks.discard(name)
        if action == 'clean':
            return {'cleaned': name is not None, 'remaining': False}
        self.task_finished(key[1])
        return {'finished': True, 'exit_code': 0, 'result': {'join_exit': 0, 'ended': 'close', 'activated': True,
                                                             'viewers_signalled': 3, 'viewers_remaining': 0}}

    def task_started(self, role):
        pass

    def task_finished(self, role):
        pass

    def upload(self, files, remote_dir):
        self.uploads += [(Path(path).name, Path(path).read_bytes()) for path in files]

    def ssh_command(self, remote):
        self.commands.append(remote)
        return [sys.executable, '-c', 'import sys; sys.stdout.write(sys.argv[1])', ''.join(f'{line}\n' for line in self.watch)]


class HostPc(FakePc):
    """The PC for direction host: a fixed listener on TCP 49379 unless `starts`, when the host owner's task makes the
    expected host listen and the host task's `down` makes that host exit, which ends the owner's task. The responder is
    already built."""

    def __init__(self, listening, starts=False, failures=()):
        super().__init__(journal='', failures=failures)
        self.listening, self.starts, self.alive = listening, starts, True

    def run(self, remote, *, timeout=120, check=True):
        if remote.startswith('if exist'):
            self.commands.append(remote)
            return 'cached\r\n'
        return super().run(remote, timeout=timeout, check=check)

    def json(self, remote, *, timeout=120):
        script, action = re.search(r'\\(\w+)\.ps1', remote).group(1), re.search(r'-Action (\w+)', remote)
        if script == 'preflight':
            return json.loads((FIXTURES / 'windows-preflight.json').read_text())
        if script != 'process' or (script, action.group(1)) in self.failures:
            return super().json(remote, timeout=timeout)
        self.commands.append(remote)
        return {'listener': {'listening': self.listening, 'pid': 99, 'name': 'rdx-host.exe', 'component': COMPONENT},
                'alive': {'alive': self.alive}, 'stop': {'found': True, 'stopped': True}}[action.group(1)]

    def task_started(self, role):
        if self.starts and role == 'hostowner':
            self.listening = self.alive = True

    def task_finished(self, role):
        if self.starts and role == 'host':
            self.listening = self.alive = False


def host_verbs(pc):
    return [json.loads(data)['verb'] for name, data in pc.uploads if name in ('host-args.json', 'hostowner-args.json')]


class HostLifecycle(unittest.TestCase):
    def verbs(self, pc):
        return host_verbs(pc)

    def test_a_host_the_run_did_not_start_is_neither_used_nor_stopped(self):
        pc = HostPc(listening=True)
        host = windows.WindowsHost(pc, 'D:\\b', COMPONENT)
        with self.assertRaises(RuntimeError):
            host.up()
        self.assertEqual(host.down(), 'not_started')
        self.assertEqual(self.verbs(pc), [])

    def test_a_host_whose_exit_was_never_seen_is_reported_unconfirmed(self):
        pc = HostPc(listening=False)
        host = windows.WindowsHost(pc, 'D:\\b', COMPONENT)
        with mock.patch.object(windows.time, 'sleep'), mock.patch.object(windows.time, 'monotonic',
                                                                         side_effect=[0, 0, 100, 200]):
            with self.assertRaises(RuntimeError):
                host.up()
        self.assertEqual(host.down(), 'unconfirmed')
        self.assertEqual(self.verbs(pc), ['foreground', 'down'])
        self.assertEqual(host.down(), 'not_started')


class WorkRoot(unittest.TestCase):
    """D:\\rdx-work is private before anything is made in it, as scripts/windows_work_root.py decides."""

    RUN = 'run-0123456789abcdef'

    def made(self, pc):
        return [index for index, command in enumerate(pc.commands) if command.startswith('mkdir D:\\rdx-work\\latency')]

    def test_a_root_that_inherits_is_made_private_before_the_first_run_directory_and_only_once(self):
        pc = FakePc(journal='')
        pc.acl = work_root_fixtures.INHERITING
        windows.PcRun(pc, self.RUN, ['task.ps1'])
        windows.PcRun(pc, 'run-fedcba9876543210', ['task.ps1'])
        applied = [index for index, command in enumerate(pc.commands) if '/inheritance:r' in command]
        self.assertEqual(len(applied), 1)
        self.assertLess(applied[0], self.made(pc)[0])
        self.assertEqual(len(self.made(pc)), 2)

    def test_a_root_that_was_just_changed_says_that_what_was_in_it_is_not_judged_again(self):
        pc = FakePc(journal='')
        pc.acl = work_root_fixtures.INHERITING
        told = io.StringIO()
        with contextlib.redirect_stderr(told):
            pc.secure_work_root()
        self.assertEqual(len(told.getvalue().splitlines()), 1)
        self.assertIn('not judged again', told.getvalue())
        told = io.StringIO()
        with contextlib.redirect_stderr(told):
            FakePc(journal='').secure_work_root()
        self.assertEqual(told.getvalue(), '')

    def test_a_cached_responder_owned_by_another_account_is_not_run(self):
        pc = FakePc(journal='')
        pc.cached, pc.owners = True, {windows.RESPONDER_NAME: 'S-1-5-21-9-9-9-1002'}
        with self.assertRaisesRegex(RuntimeError, 'cached responder.*owned by an account other than'):
            windows.ensure_responder(pc)
        self.assertFalse([command for command in pc.commands if 'build_responder' in command])

    def test_a_cached_responder_owned_by_administrators_is_used(self):
        pc = FakePc(journal='')
        pc.cached = True
        self.assertTrue(windows.ensure_responder(pc).endswith('.exe'))

    def test_a_refusal_caused_by_a_failing_command_says_what_the_pc_answered(self):
        pc = FakePc(journal='')

        def run(remote, **_):
            raise RuntimeError('PC command failed (255): Connection reset')

        pc.run = run
        with self.assertRaisesRegex(RuntimeError, r'which account.*Connection reset'):
            pc.secure_work_root()

    def test_a_root_that_was_widened_stops_the_run_before_a_directory_is_made_or_a_cached_program_is_trusted(self):
        pc = FakePc(journal='')
        pc.acl = work_root_fixtures.PROTECTED_BUT_SHARED
        with self.assertRaisesRegex(RuntimeError, 'grants more than its owner, SYSTEM and Administrators'):
            windows.PcRun(pc, self.RUN, ['task.ps1'])
        with self.assertRaises(RuntimeError):
            windows.ensure_responder(pc)
        self.assertEqual(self.made(pc), [])
        self.assertFalse([command for command in pc.commands if command.startswith('if exist')])


def responder_task(pc):
    run = windows.PcRun(pc, 'run-0123456789abcdef', ['task.ps1', 'responder.ps1', 'process.ps1'])
    return run, windows.Task(run, 'responder', {'exe': 'responder.exe', 'arguments': []}, limit=60)


class ResponderStop(unittest.TestCase):
    def test_one_dropped_connection_while_stopping_the_responder_still_deletes_its_task(self):
        pc = HostPc(listening=False, failures=[('process', 'stop')])
        run, task = responder_task(pc)
        with self.assertRaises(RuntimeError):
            windows.stop_pc_responder(run, task, {'pid': 7})
        self.assertEqual(pc.tasks, set())




class SessionLifecycle(unittest.TestCase):
    """A direction-host session against a fake PC, with real local locks in a temporary directory."""

    def setUp(self):
        # A sentinel, so a session that installs no SIGTERM handler of its own fails the test instead of ending it.
        previous = signal.signal(signal.SIGTERM, self.sentinel)
        self.addCleanup(signal.signal, signal.SIGTERM, previous)
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.locks = directory.name

    @staticmethod
    def sentinel(signum, frame):
        raise AssertionError('the session left SIGTERM to the previous handler')

    def session(self, pc):
        args = argparse.Namespace(direction='host', label='wh-test', owner_window=None, lock_dir=self.locks, pc_target=pc,
                                  component=COMPONENT, pc_bin='D:\\b', desktop_check=False)
        return windows.Session(args, 120)

    def test_a_task_a_dropped_connection_left_registered_is_deleted_before_the_pc_host_stops(self):
        pc = HostPc(listening=False, starts=True)
        with self.session(pc) as session:
            run, task = responder_task(pc)
            # The responder's stop, its task's finish and the fallback clean all fail, so the task stays registered,
            # and task.ps1 refuses every new task while one is.
            pc.failures = [('process', 'stop'), ('task', 'finish'), ('task', 'clean')]
            with self.assertRaises(RuntimeError):
                windows.stop_pc_responder(run, task, {'pid': 7})
            self.assertEqual(len([name for name in pc.tasks if not name.startswith('rdx-lat-hostowner-')]), 1)
        self.assertEqual(session.host_state, 'exited')
        self.assertEqual(host_verbs(pc), ['foreground', 'down'])
        self.assertEqual(pc.tasks, set())

    def test_a_responder_task_runs_beside_the_host_owner_and_leaves_the_host_running(self):
        pc = HostPc(listening=False, starts=True)
        with self.session(pc) as session:
            owner = {name for name in pc.tasks if name.startswith('rdx-lat-hostowner-')}
            self.assertEqual(len(owner), 1)
            run, task = responder_task(pc)
            windows.stop_pc_responder(run, task, {'pid': 7})
            run, task = responder_task(pc)
            self.assertTrue(owner <= pc.tasks)
            self.assertTrue(pc.alive)
            windows.stop_pc_responder(run, task, {'pid': 7})
        self.assertEqual(session.host_state, 'exited')
        self.assertEqual(pc.tasks, set())

    def test_a_pc_host_that_could_not_be_stopped_is_reported_as_still_running(self):
        pc = HostPc(listening=False, starts=True)
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr), self.session(pc) as session:
            run, task = responder_task(pc)
            # As above, and the PC stays unreachable when the session deletes the leftover task to stop the host.
            pc.failures = [('process', 'stop'), ('task', 'finish'), ('task', 'clean'), ('task', 'clean')]
            with self.assertRaises(RuntimeError):
                windows.stop_pc_responder(run, task, {'pid': 7})
        self.assertEqual(session.host_state, 'running')
        self.assertTrue(pc.alive)
        self.assertEqual(host_verbs(pc), ['foreground'])
        message = stderr.getvalue()
        self.assertIn('PID 99', message)
        self.assertIn('may still be running', message)
        self.assertIn('D:\\b\\rdx.exe host down', message)
        self.assertIn(f'schtasks /Delete /TN {next(iter(pc.tasks))} /F', message)

    def test_sigterm_inside_a_session_releases_its_locks_and_stops_the_pc_host(self):
        pc = HostPc(listening=False, starts=True)
        with self.assertRaises(SystemExit):
            with self.session(pc):
                self.assertEqual(sorted(os.listdir(self.locks)), ['pc-gui.d', 'viewer-gui.d'])
                os.kill(os.getpid(), signal.SIGTERM)
        self.assertEqual(os.listdir(self.locks), [])
        self.assertEqual(host_verbs(pc), ['foreground', 'down'])
        self.assertFalse(pc.alive)
        self.assertEqual(pc.tasks, set())
        self.assertIs(signal.getsignal(signal.SIGTERM), self.sentinel)


class ConsolePc(FakePc):
    """The PC for the console role: task.ps1's registry from FakePc, the role's result file as `result`, and the two
    output files it leaves in the run directory."""

    def __init__(self, result, out='', err='', failures=()):
        super().__init__(journal='', failures=failures)
        self.result, self.out, self.err, self.during = result, out, err, None
        self.locks = None

    def run(self, remote, *, timeout=120, check=True):
        for name, text in (('console-out.txt', self.out), ('console-err.txt', self.err)):
            if remote.startswith('type ') and remote.endswith(name):
                self.commands.append(remote)
                return text
        return super().run(remote, timeout=timeout, check=check)

    def task(self, action, key, named):
        reply = super().task(action, key, named)
        return {**reply, 'result': self.result} if action == 'finish' else reply

    def task_started(self, role):
        self.during = sorted(os.listdir(self.locks)) if self.locks else None


OK_RESULT = {'exit_code': 0, 'timed_out': False, 'stdout_bytes': 12, 'stderr_bytes': 30}


class ConsoleRole(unittest.TestCase):
    """`console`: a program in the PC's console session through a disposable task, with the pc-gui lock held."""

    def setUp(self):
        locks, out = tempfile.TemporaryDirectory(), tempfile.TemporaryDirectory()
        self.addCleanup(locks.cleanup)
        self.addCleanup(out.cleanup)
        self.locks, self.out = locks.name, Path(out.name)

    def args(self, pc, program=('cargo', 'run', '--example', 'probe', '--', '--output', '1920x1080'), **overrides):
        values = dict(pc_target=pc, pc_bin='D:\\work', seconds=30, program=list(program), label=None, out=str(self.out),
                      lock_dir=self.locks)
        return argparse.Namespace(**{**values, **overrides})

    def run_console(self, pc, **overrides):
        pc.locks = self.locks
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(io.StringIO()):
            code = windows.console_command(self.args(pc, **overrides))
        return code, stdout.getvalue()

    def saved(self, suffix):
        [path] = self.out.glob(f'*{suffix}')
        return path.read_text()

    def test_the_program_runs_in_one_task_that_is_deleted_and_its_output_is_saved_locally(self):
        pc = ConsolePc(OK_RESULT, out='p50 4200 us\np99 9100 us\n', err='Finished release\n')
        code, printed = self.run_console(pc)
        self.assertEqual(code, 0)
        self.assertIn('p99 9100 us', printed)
        self.assertEqual(pc.tasks, set())
        self.assertEqual(self.saved('.out.txt'), 'p50 4200 us\np99 9100 us\n')
        self.assertEqual(self.saved('.err.txt'), 'Finished release\n')
        self.assertTrue(any(command.startswith('rmdir /s /q ') for command in pc.commands))
        self.assertEqual(os.listdir(self.locks), [])
        report = json.loads(self.saved('.json'))
        self.assertEqual((report['exit_code'], report['timed_out'], report['error']), (0, False, None))

    def test_the_program_and_its_arguments_travel_in_the_args_file_never_in_a_command(self):
        pc = ConsolePc(OK_RESULT)
        self.run_console(pc)
        [data] = [data for name, data in pc.uploads if name == 'console-args.json']
        arguments = json.loads(data)
        self.assertEqual(arguments, {'work_dir': 'D:\\work', 'program': 'cargo', 'seconds': 30,
                                     'arguments': ['run', '--example', 'probe', '--', '--output', '1920x1080']})
        self.assertFalse([command for command in pc.commands if '1920x1080' in command or 'cargo' in command])

    def test_the_pc_gui_lock_is_held_while_the_task_runs(self):
        pc = ConsolePc(OK_RESULT)
        self.run_console(pc)
        self.assertEqual(pc.during, ['pc-gui.d'])

    def test_a_failing_program_or_a_timeout_fails_the_run_and_still_saves_what_it_printed(self):
        for result, word in (({**OK_RESULT, 'exit_code': 3}, 'exit code 3'), ({**OK_RESULT, 'timed_out': True}, 'timed out')):
            with self.subTest(word=word):
                pc = ConsolePc(result, out='partial\n')
                code, _ = self.run_console(pc, label=word.replace(' ', '-'))
                self.assertEqual(code, 1)
                self.assertIn(word, json.loads(self.saved(f'{word.replace(" ", "-")}.json'))['error'])
                self.assertEqual(pc.tasks, set())

    def test_a_task_that_left_no_result_is_an_error_not_a_pass(self):
        pc = ConsolePc(None)
        code, _ = self.run_console(pc)
        self.assertEqual(code, 1)
        self.assertIn('no result', json.loads(self.saved('.json'))['error'])

    def test_a_dropped_connection_while_waiting_still_deletes_the_task_and_the_run_directory(self):
        pc = ConsolePc(OK_RESULT, failures=[('task', 'finish')])
        code, _ = self.run_console(pc)
        self.assertEqual(code, 1)
        self.assertEqual(pc.tasks, set())
        self.assertTrue(any(command.startswith('rmdir /s /q ') for command in pc.commands))
        self.assertEqual(os.listdir(self.locks), [])

    def test_another_registered_task_refuses_the_start_and_the_run_directory_still_goes(self):
        pc = ConsolePc(OK_RESULT)
        pc.tasks.add('rdx-lat-viewer-0123abcd')
        code, _ = self.run_console(pc)
        self.assertEqual(code, 1)
        self.assertIn('did not start', json.loads(self.saved('.json'))['error'])
        self.assertEqual(pc.tasks, {'rdx-lat-viewer-0123abcd'})
        self.assertTrue(any(command.startswith('rmdir /s /q ') for command in pc.commands))

    def test_the_owners_client_directory_is_never_used_as_the_programs_place_or_the_program(self):
        for place, program in (('D:\\rdx-client\\bin', ['cargo']), ('D:\\work', ['D:\\rdx-client\\bin\\rdx.exe'])):
            with self.subTest(place=place):
                with self.assertRaises(ValueError):
                    windows.console_arguments(bin_dir=place, program=program, seconds=30)

    def test_output_never_keeps_a_user_name_or_an_address(self):
        win_users = 'C:' + '\\Users\\'
        pc = ConsolePc(OK_RESULT, err=f'error at {win_users}someone\\.cargo\\x.rs from 192.0.2.7\n')
        self.run_console(pc)
        saved = self.saved('.err.txt')
        self.assertNotIn('someone', saved)
        self.assertNotIn('192.0.2.7', saved)
        self.assertIn(f'{win_users}<user>\\.cargo\\x.rs', saved)

    def test_a_user_name_with_a_space_is_scrubbed_whole(self):
        win_users = 'C:' + '\\Users\\'
        self.assertEqual(windows.scrub_output(f'at {win_users}Jane Doe\\.cargo\\x.rs'), f'at {win_users}<user>\\.cargo\\x.rs')

    def test_a_failure_message_that_names_the_pc_never_reaches_the_report_or_stderr(self):
        win_users = 'C:' + '\\Users\\'

        class Dropped(ConsolePc):
            def json(self, remote, *, timeout=120):
                if 'task.ps1' in remote and '-Action finish' in remote:
                    raise RuntimeError(f'timed out: ssh -J 192.0.2.9 pc cmd {win_users}Jane Doe\\x')
                return super().json(remote, timeout=timeout)
        pc = Dropped(OK_RESULT)
        pc.locks = self.locks
        stderr = io.StringIO()
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(stderr):
            self.assertEqual(windows.console_command(self.args(pc)), 1)
        for text in (self.saved('.json'), stderr.getvalue()):
            self.assertNotIn('192.0.2.9', text)
            self.assertNotIn('Doe', text)
        self.assertIn('<user>', json.loads(self.saved('.json'))['error'])

    def test_the_label_defaults_to_the_example_the_program_runs(self):
        pc = ConsolePc(OK_RESULT)
        self.run_console(pc)
        self.assertTrue(self.saved('-probe.json'))

    def test_the_command_line_after_double_dash_is_the_program_and_all_its_arguments(self):
        with mock.patch.object(windows, 'console_command', return_value=0) as command:
            windows.main(['console', '--pc', 'pc', '--seconds', '30', '--pc-bin', 'D:\\w', '--', 'cargo', 'run', '--', '--output', 'x'])
        self.assertEqual(command.call_args.args[0].program, ['cargo', 'run', '--', '--output', 'x'])
        with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
            windows.main(['console', '--pc', 'pc', '--seconds', '30', '--pc-bin', 'D:\\w'])

    def test_the_pc_defaults_to_the_local_config_and_is_required_without_it(self):
        with mock.patch.object(windows.gui_lock, 'default_ssh_host', return_value='pc') as read, \
                mock.patch.object(windows, 'ensure_responder', return_value='abc') as ensure, \
                contextlib.redirect_stdout(io.StringIO()):
            windows.main(['build-responder'])
        read.assert_called_once_with('windows_ssh_host')
        self.assertEqual(ensure.call_args.args[0].host, 'pc')
        with mock.patch.object(windows.gui_lock, 'default_ssh_host', return_value=None), \
                self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()) as err:
            windows.main(['build-responder'])
        self.assertIn('--pc is required', err.getvalue())


RESPONDER_M = SCRIPTS / 'latency/responder.m'
RESPONDER_WIN = SCRIPTS / 'latency/responder_win.cpp'
LITERAL = re.compile(r'"((?:[^"\\\n]|\\.)*)"')
KEY = re.compile(r'\\"(\w+)\\":')
EVENT = re.compile(r'\\"event\\":\\"(%@|%s|\w+)\\"')


def responder_interface(source, state_call):
    """(flags, {event: keys}) from a responder's source: every "--flag" literal, and every JSON format literal's event
    name and keys. A state literal (its event a format specifier) stands for each name passed to `state_call`, and the
    band literal's keys join the state events."""
    flags = set(re.findall(r'"--([a-z]+)"', source))
    states = set(re.findall(state_call, source))
    events, state_keys = {}, set()
    for literal in LITERAL.findall(source):
        keys = set(KEY.findall(literal)) - {'event'}
        name = EVENT.search(literal)
        if name and name.group(1).startswith('%'):
            state_keys |= keys
        elif name:
            events.setdefault(name.group(1), set()).update(keys)
        elif 'band_fraction' in keys:
            state_keys |= keys
    for state in states:
        events[state] = set(state_keys)
    return flags, events


class ResponderParity(unittest.TestCase):
    def test_the_windows_responder_takes_the_same_flags_and_logs_the_same_events_and_fields(self):
        mac_flags, mac_events = responder_interface(RESPONDER_M.read_text(), r'\[self state:@"(\w+)"\]')
        win_flags, win_events = responder_interface(RESPONDER_WIN.read_text(), r'\bstate\("(\w+)"\)')
        self.assertEqual(win_flags, mac_flags)
        self.assertEqual(set(win_events), set(mac_events))
        self.assertEqual(set(mac_events), {'toggle', 'click', 'move_repeat', 'band', 'ready', 'expired', 'became_key',
                                           'resigned_key'})
        for name, keys in mac_events.items():
            self.assertLessEqual(keys, win_events[name], name)
        self.assertLessEqual({'display_width', 'display_height', 'refresh_hz', 'dpi'}, win_events['ready'])

    def test_the_windows_responder_flips_on_the_viewers_probe_key(self):
        # The viewer core's probe presses an RDXI key code; the key tables name the one that is F13.
        core = (SCRIPTS.parent / 'crates/rdx-viewer-core/src/probe.rs').read_text()
        probe = re.search(r'const PROBE_KEY: u16 = (0x[0-9a-f]+);', core).group(1)
        tables = (SCRIPTS.parent / 'crates/rdx-input/src/viewer/key_tables.rs').read_text()
        self.assertRegex(tables, rf'\(0x[0-9a-f]+, {probe}\), // F13\n')
        self.assertIn('VK_F13', RESPONDER_WIN.read_text())

    def test_the_bench_layouts_pass_the_flags_the_responder_parses(self):
        for pattern in bench.PATTERNS:
            arguments = bench.responder_args('key', pattern)
            flags = {argument[2:] for argument in arguments if argument.startswith('--')}
            self.assertLessEqual(flags, responder_interface(RESPONDER_WIN.read_text(), r'x^')[0])


POWERSHELL = sorted((SCRIPTS / 'latency/windows').glob('*.ps1'))


class PowerShellFiles(unittest.TestCase):
    def test_every_script_is_ascii_because_powershell_5_reads_bomless_files_as_ansi(self):
        self.assertTrue(POWERSHELL)
        for path in POWERSHELL:
            path.read_bytes().decode('ascii')

    def test_every_parameter_the_driver_passes_is_declared_by_its_script(self):
        for script, names in windows.SCRIPT_PARAMETERS.items():
            text = (SCRIPTS / 'latency/windows' / script).read_text()
            block = re.search(r'param\(([^)]*)\)', text, re.IGNORECASE).group(1)
            declared = set(re.findall(r'\$(\w+)', block))
            self.assertLessEqual(set(names), declared, script)


class HostLatencyLog(unittest.TestCase):
    """The Windows host's host-latency.log: the lines of the run's window become host_stages (docs/latency-windows.md)."""
    FIRST = '5000000 dm_capture_to_encoded_us count=10 p50=3000 p90=6000 max=9000 dm_frames=10 dm_failures=0'
    SECOND = '5000000 dm_rk_frame_lost=1 dm_start_keys=2 dm_peerless=1'
    LATER = '9000000 dm_frames=77 dm_failures=1'

    def test_lines_are_read_by_their_stamp_in_the_latency_grammar_and_anything_else_is_dropped(self):
        text = '\n'.join([self.FIRST, 'no stamp dm_frames=1', '12 an_address=203', '13 session_us count=1 p50=1 p90=1 max=1',
                          self.SECOND]) + '\n7000000 dm_fra'
        found = windows.parse_host_latency_log(text)
        self.assertEqual([stamp for stamp, _ in found], [5.0, 5.0])
        self.assertEqual(found[0][1]['groups']['dm_capture_to_encoded_us']['p90'], 6000)
        self.assertEqual(found[1][1]['scalars'], {'dm_rk_frame_lost': 1, 'dm_start_keys': 2, 'dm_peerless': 1})

    def test_the_stages_are_the_last_burst_of_lines_merged_as_the_macos_bench_does(self):
        found = windows.parse_host_latency_log('\n'.join([self.FIRST, self.SECOND, self.LATER]) + '\n')
        later = windows.windows_host_stages(found)
        self.assertEqual((later['scalars'], later['groups'], later['lines']),
                         ({'dm_frames': 77, 'dm_failures': 1}, {}, 3))
        merged = windows.windows_host_stages(found[:2])
        self.assertEqual(merged['groups']['dm_capture_to_encoded_us']['count'], 10)
        self.assertEqual(merged['scalars']['dm_frames'], 10)
        self.assertEqual(merged['scalars']['dm_start_keys'], 2)
        self.assertIsNone(windows.windows_host_stages([]))
        self.assertTrue(merged['after_run'])

    def test_stages_from_the_log_render_with_the_benchs_own_table(self):
        found = windows.parse_host_latency_log(self.FIRST + '\n' + self.SECOND + '\n')
        text = bench.render_host_stages(windows.windows_host_stages(found))
        self.assertIn('direct media host stage (ms)', text)
        self.assertIn('dm scalars: dm_frames=10', text)

    def read(self, sizes, text=''):
        """read_host_stages against a PC whose log is `sizes[0]` bytes, then `sizes[1]`, and so on (the last repeats).
        `text` is what each read returns, or a list of what the first reads return (the last repeats)."""
        pc, queue = FakePc(journal=''), list(sizes)
        texts = list(text) if isinstance(text, list) else [text]
        run = mock.Mock(pc=pc)
        run.path = lambda name: f'D:\\run\\{name}'
        run.ps.side_effect = lambda script, **params: {'size': queue.pop(0) if len(queue) > 1 else queue[0]}
        reads = []

        def pc_run(remote, **kwargs):
            reads.append(remote)
            return texts.pop(0) if len(texts) > 1 else texts[0]
        pc.run = pc_run
        clock = iter(range(0, 1000, 5))
        sleeps = []
        result = windows.read_host_stages(run, 100, wait=30, sleep=sleeps.append, clock=lambda: next(clock))
        return result, reads, sleeps

    def test_only_the_bytes_after_the_runs_start_are_read_and_a_late_line_is_waited_for(self):
        (stages, reason), reads, sleeps = self.read([100, 100, 400], self.FIRST + '\n')
        self.assertIsNone(reason)
        self.assertEqual(stages['scalars']['dm_frames'], 10)
        self.assertIn('hostlog.ps1 -Action read -Offset 100', reads[0])
        self.assertTrue(sleeps)

    def test_a_poll_between_a_sessions_line_writes_is_completed_by_one_short_re_read(self):
        # The host writes a session's lines one after another: a poll that lands between two of them must not report
        # the first alone.
        (stages, reason), reads, sleeps = self.read([100, 400, 700], [self.FIRST + '\n', self.FIRST + '\n' + self.SECOND + '\n'])
        self.assertIsNone(reason)
        self.assertEqual(len(reads), 2)
        self.assertEqual(stages['lines'], 2)
        self.assertEqual(stages['groups']['dm_capture_to_encoded_us']['count'], 10)
        self.assertEqual(stages['scalars']['dm_start_keys'], 2)
        self.assertEqual(sleeps[-1], windows.HOST_LINE_RECHECK_SECONDS)

    def test_a_re_read_that_fails_is_log_read_failed_not_the_first_half(self):
        run = mock.Mock(pc=FakePc(journal=''))
        run.path = lambda name: name
        run.ps.side_effect = [{'size': 400}, {'size': 400}]
        replies = [self.FIRST + '\n', RuntimeError('PC command failed (255)')]

        def pc_run(remote, **kwargs):
            reply = replies.pop(0)
            if isinstance(reply, Exception):
                raise reply
            return reply
        run.pc.run = pc_run
        self.assertEqual(windows.read_host_stages(run, 100, wait=0, sleep=lambda seconds: None),
                         (None, 'log_read_failed'))

    def test_a_log_that_never_grows_is_no_line_and_one_that_shrank_is_a_rotation(self):
        (stages, reason), reads, _ = self.read([100])
        self.assertEqual((stages, reason, reads), (None, 'no_line', []))
        (stages, reason), reads, _ = self.read([40])
        self.assertEqual((stages, reason, reads), (None, 'log_rotated', []))

    def test_a_pc_that_cannot_be_asked_is_log_read_failed(self):
        run = mock.Mock()
        run.ps.side_effect = RuntimeError('PC command failed (255)')
        self.assertEqual(windows.read_host_stages(run, 0, wait=0), (None, 'log_read_failed'))

    def test_a_host_report_carries_the_stages_and_no_reason_while_a_missing_one_keeps_windows_host(self):
        identity = run_identity('host', 'direct', 1)
        stages = windows.windows_host_stages(windows.parse_host_latency_log(self.FIRST + '\n'))
        report = windows.build_report(identity, run_id='r', started='t', host_stages=stages)
        self.assertEqual((report['host_stages'], report['host_stages_reason']), (stages, None))
        report = windows.build_report(identity, run_id='r', started='t', host_stages_reason='no_line')
        self.assertEqual((report['host_stages'], report['host_stages_reason']), (None, 'no_line'))
        report = windows.build_report(identity, run_id='r', started='t')
        self.assertEqual((report['host_stages'], report['host_stages_reason']), (None, 'windows_host'))


class HostDirectionViewer(unittest.TestCase):
    """measure_host's viewer: the RDX app, started by its path."""

    def args(self, **overrides):
        values = dict(pc_target=mock.Mock(), wait_seconds=0, desktop_probe=None, cli=sys.executable, target='198.51.100.9',
                      pc_bin='D:\\b', window={'width': 1280, 'height': 800}, viewer='native',
                      viewer_bin=sys.executable)
        return argparse.Namespace(**{**values, **overrides})

    def measure(self, args, *, responder_error=None, stages=None):
        calls = {}
        host = mock.Mock(pid=None)
        viewer = mock.Mock(exit=None)
        viewer.text.return_value = 'rdx-viewer: stats path=wired\n'

        def collect(journal, run_id, join, deadline, launched, before, marker=None):
            calls['collect_marker'] = marker
            launched.add(55)
            return {'events': [], 'closed': None}

        def sampler(before, matches=None):
            calls['sampler_matches'] = matches
            return mock.Mock(pids=set(), stop=lambda: [])

        def start(kind, args):
            # The app is not launched here.
            calls['started'] = True
            return viewer

        patches = [mock.patch.object(windows, 'PcRun'), mock.patch.object(windows, 'Watcher', return_value=mock.Mock(finish=lambda: None)),
                   mock.patch.object(windows, 'host_log_size', return_value=0),
                   mock.patch.object(windows, 'start_pc_responder', return_value=('task', {'pid': 1}),
                                     side_effect=responder_error),
                   mock.patch.object(windows, 'stop_pc_responder', return_value=''),
                   mock.patch.object(windows, 'read_host_stages', return_value=(stages, None if stages else 'no_line')),
                   mock.patch.object(windows, 'pc_cli_version', return_value='pc-version'),
                   mock.patch.object(bench, 'wait_for_idle_viewer', side_effect=lambda *a, **k: calls.setdefault('idle', (a, k))),
                   mock.patch.object(bench, 'write_request', side_effect=lambda runtime, request: calls.update(request=request)),
                   mock.patch.object(bench, 'viewer_pids', return_value=set()),
                   mock.patch.object(bench, 'ViewerSampler', side_effect=sampler),
                   mock.patch.object(bench, 'collect', side_effect=collect),
                   mock.patch.object(bench, 'close_viewers', side_effect=lambda pids, kind=None: (
                       calls.update(closed_with=kind) or ([], []))),
                   mock.patch.object(bench.ViewerKind, 'start', autospec=True, side_effect=start),
                   mock.patch.object(latency_path, 'LocalSampler', return_value=mock.Mock(stop=lambda: ([], 'pgrep')))]
        with contextlib.ExitStack() as stack, contextlib.redirect_stdout(io.StringIO()):
            for patch in patches:
                stack.enter_context(patch)
            report = windows.measure_host(args, run_identity('host', 'direct', 1), {'waited_s': 0}, host, Path('responder.exe'))
        return report, calls

    def test_the_native_viewer_is_started_by_its_path_and_found_closed_and_sampled_by_it(self):
        report, calls = self.measure(self.args())
        self.assertTrue(calls['started'])
        self.assertEqual(calls['collect_marker'], sys.executable)
        self.assertEqual(calls['closed_with'].marker, sys.executable)
        self.assertTrue(calls['sampler_matches'](f'{sys.executable} --stats 198.51.100.9'))
        self.assertEqual(calls['idle'][0], (0, sys.executable))
        # The app takes its window size as an argument and knows no such key in the probe's request.
        self.assertNotIn('window', calls['request'])
        self.assertEqual((report['viewer'], report['selected_path']), ('native', 'wired'))
        self.assertTrue(report['viewer_version'])
        self.assertIsNone(report['cli_version'])
        self.assertEqual(report['viewers_signalled'], 0)
        self.assertEqual(report['host_stages_reason'], 'no_line')

    def test_a_run_that_dies_before_the_hosts_file_is_measured_still_says_the_stages_were_not_read(self):
        report, _ = self.measure(self.args(), responder_error=RuntimeError('PC command failed (255)'))
        self.assertIn('PC command failed', report['error'])
        self.assertEqual((report['host_stages'], report['host_stages_reason']), (None, 'windows_host'))

    def test_a_windows_host_that_switched_displays_makes_the_run_invalid(self):
        switched = bench.host_stages([(0.0, bench.parse_latency_line('dm_display_switches=2 dm_picture_gen=3'))], run_end=0.0)
        report, _ = self.measure(self.args(), stages=switched)
        self.assertIn('dm_display_switches=2', report['error'])
        quiet = bench.host_stages([(0.0, bench.parse_latency_line('dm_display_switches=0 dm_picture_gen=1'))], run_end=0.0)
        report, _ = self.measure(self.args(), stages=quiet)
        self.assertNotIn('dm_display_switches', report['error'] or '')

    def test_no_task_the_windows_bench_builds_asks_for_a_display(self):
        command = bench.native_command(sys.executable, 't', extra=bench.app_arguments(argparse.Namespace()))
        self.assertNotIn('--display', command)

    def test_measure_host_does_not_create_remote_pc_run_dir_if_pre_try_wait_or_probe_fails(self):
        pc_run = mock.Mock()
        args = self.args(desktop_probe=mock.Mock(check=mock.Mock(side_effect=RuntimeError('probe failed'))))
        with mock.patch.object(windows, 'PcRun', pc_run), \
                mock.patch.object(bench, 'wait_for_idle_viewer'):
            with self.assertRaisesRegex(RuntimeError, 'probe failed'):
                windows.measure_host(args, run_identity('host', 'direct', 1), {'waited_s': 0},
                                     mock.Mock(pid=None), Path('responder.exe'))
        pc_run.assert_not_called()

    def test_pc_run_removes_remote_dir_if_script_upload_fails(self):
        pc = mock.Mock()
        pc.upload.side_effect = RuntimeError('scp dropped')
        with self.assertRaisesRegex(RuntimeError, 'scp dropped'):
            windows.PcRun(pc, 'run-0123456789abcdef', ['task.ps1'])
        self.assertTrue(any('rmdir /s /q' in call.args[0] for call in pc.run.call_args_list), pc.run.call_args_list)

    def test_lock_holder_fits_gui_lock_limit_for_max_length_labels(self):
        import gui_lock
        for length in (1, 28, 32):
            label = 'a' * length
            self.assertTrue(windows.LABEL.fullmatch(label))
            for prefix in ('latency-windows', 'latency-windows-console'):
                holder = windows.lock_holder(prefix, label)
                self.assertLessEqual(len(holder), 64, (prefix, length, holder))
                self.assertTrue(gui_lock.KEY.fullmatch(holder), holder)
                # Constructing a real gui_lock.Lock must succeed for valid 28-32 char labels.
                lock = gui_lock.Lock('pc-gui', '/tmp/test-lock.d', holder=holder)
                self.assertEqual(lock.holder, holder)
        # Distinct 32-char labels sharing the same prefix hash to distinct holder prefixes.
        first = windows.lock_holder('latency-windows-console', 'x' * 31 + 'a').rsplit('-', 2)[0]
        second = windows.lock_holder('latency-windows-console', 'x' * 31 + 'b').rsplit('-', 2)[0]
        self.assertNotEqual(first, second)

class ViewerJoin(unittest.TestCase):
    """How a Windows run's viewer is told to join the PC, from the command line to the app's arguments."""

    def started(self, *extra, viewer_bin=sys.executable):
        parser = argparse.ArgumentParser()
        windows.add_run_arguments(parser)
        args = parser.parse_args(['--label', 'x', '--target', WIRED_V4, '--pc-bin', 'D:\\b', '--viewer-bin', viewer_bin,
                                  *extra])
        commands = []
        with mock.patch.object(bench, 'NativeViewer', side_effect=commands.append):
            bench.ViewerKind(args).start(args)
        return commands[0]

    def test_lan_reaches_the_app_as_a_lan_join_and_without_it_the_target_is_passed_bare(self):
        command = self.started('--lan')
        self.assertEqual(command[command.index('--lan'):], ['--lan', WIRED_V4])
        bare = self.started()
        self.assertNotIn('--lan', bare)
        self.assertEqual(bare[-1], WIRED_V4)

    def test_a_viewer_without_the_development_core_is_refused_at_the_command_line(self):
        parser = mock.Mock(error=mock.Mock(side_effect=SystemExit))
        args = argparse.Namespace(viewer='native', viewer_bin=sys.executable, lan=False, inside_tailscale=False,
                                  pc_bin='D:\\b')
        with self.assertRaises(SystemExit):
            windows.check_run_args(args, parser)
        self.assertIn('development', parser.error.call_args.args[0])


class RuleProgram(unittest.TestCase):
    def test_the_preflight_expands_the_same_machine_wide_variables_as_rdx_host(self):
        # A variable only one side expands makes the gate and `rdx host` disagree about which rules name the host.
        native = (SCRIPTS.parent / 'crates/rdx-win-desktop/native/firewall.cpp').read_text()
        block = re.search(r'kMachineVariables\[\] = \{(.*?)\};', native, re.DOTALL).group(1)
        preflight = (SCRIPTS / 'latency/windows/preflight.ps1').read_text()
        listed = re.search(r'\$MachineVariables = @\((.*?)\)\n', preflight, re.DOTALL).group(1)
        self.assertEqual(sorted(re.findall(r"'([^']+)'", listed)), sorted(re.findall(r'L"([^"]+)"', block)))


class RuleProperties(unittest.TestCase):
    def test_the_preflight_reads_the_same_rule_properties_as_rdx_host(self):
        # Both read the NetSecurity WMI classes. A property name the class does not define reads as nothing in
        # PowerShell, so a condition read under such a name silently never narrows a rule in the gate.
        native = (SCRIPTS.parent / 'crates/rdx-win-desktop/native/firewall.cpp').read_text()
        read = set(re.findall(r'\b(?:number|text|list)\(row(?:\.Get\(\))?, L"(\w+)"', native))
        preflight = (SCRIPTS / 'latency/windows/preflight.ps1').read_text()
        used = set(re.findall(r'\$(?:rule|row|security|filter\.\w+)\.(\w+)', preflight))
        self.assertIn('RemoteMachines', read)
        self.assertEqual(sorted(used), sorted(read))


ADDRESS_CANDIDATE = re.compile(
    r'(?<![\w.:])(?:\d{1,3}\.){3}\d{1,3}(?![\w.])'
    r'|(?<![0-9a-fA-F:])(?:[0-9a-fA-F]{0,4}:){2,7}[0-9a-fA-F]{0,4}(?:\.\d{1,3}){0,3}(?:%[^\s"\',\]}\)]+)?(?![0-9a-fA-F:])'
)
DOCUMENTATION_NETS = tuple(ipaddress.ip_network(network) for network in (
    '192.0.2.0/24', '198.51.100.0/24', '203.0.113.0/24', '2001:db8::/32',
))


def non_documentation_addresses(text):
    """Returns every IPv4/IPv6 address in `text` that is neither loopback, unspecified, nor IETF documentation."""
    leaked = []
    for raw in ADDRESS_CANDIDATE.findall(text):
        try:
            ip = ipaddress.ip_address(raw.split('%', 1)[0])
        except ValueError:
            continue
        if ip.is_loopback or ip.is_unspecified:
            continue
        if not any(ip.version == net.version and ip in net for net in DOCUMENTATION_NETS):
            leaked.append(raw)
    return leaked


class Fixtures(unittest.TestCase):
    def test_fixture_addresses_are_documentation_loopback_or_wildcard_addresses_only(self):
        for path in FIXTURES.glob('windows-*'):
            self.assertEqual(non_documentation_addresses(path.read_text()), [], path)

    def test_ipv6_privacy_check_catches_tailscale_ula_link_local_and_global_leaks(self):
        # Assemble addresses dynamically so no non-documentation IPv6 literal sits in this file.
        leaks = [
            ':'.join(('fd7a', '115c', 'a1e0', '', '1')),
            ':'.join(('fd12', '3456', '789a', '', '42')),
            ':'.join(('fe80', '', '1')) + '%12',
            ':'.join(('2606', '4700', '', '1111')),
            ':'.join(('', '', 'ffff', '.'.join(('10', '20', '30', '40')))),
        ]
        for leaked in leaks:
            self.assertEqual(non_documentation_addresses(f'~ip 4 {leaked}\n'), [leaked], leaked)
        # Benign timestamps, MACs, loopback, wildcard, and documentation addresses must not trigger.
        safe = 'time 12:34:56 mac 00:11:22:33:44:55 lo ::1 wild :: doc 2001:db8::10 v4 192.0.2.10'
        self.assertEqual(non_documentation_addresses(safe), [])


if __name__ == '__main__':
    unittest.main()
