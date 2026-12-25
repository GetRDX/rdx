"""Tests for latency_path.py with synthetic command output. Addresses are assembled from octets at run time, so no
private or Tailscale literal sits in this file, and every output is checked for address literals."""
import contextlib
import io
import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import latency_path as path  # noqa: E402

ADDRESS_LITERAL = re.compile(r'\d{1,3}(?:\.\d{1,3}){3}|[0-9a-f]{1,4}(?::[0-9a-f]{0,4}){2,}', re.IGNORECASE)


def dotted(*octets):
    return '.'.join(str(octet) for octet in octets)


def v6(*groups):
    return ':'.join(groups)


WIRED_V4 = dotted(192, 0, 2, 5)
WIFI_V4 = dotted(192, 0, 2, 6)
TAILNET_V4 = dotted(100, 101, 102, 103)
TAILNET_V6 = v6('fd7a', '115c', 'a1e0', '', '1')
PEER_V4 = dotted(198, 51, 100, 9)
PEER_TAILNET = dotted(100, 90, 1, 2)
DOC_V4 = dotted(192, 0, 2, 44)

PORTS = """
Hardware Port: Ethernet
Device: en0
Ethernet Address: 00:00:00:00:00:01

Hardware Port: Wi-Fi
Device: en1
Ethernet Address: 00:00:00:00:00:02

Hardware Port: USB 10/100/1G/2.5G LAN
Device: en9
Ethernet Address: 00:00:00:00:00:03

Hardware Port: Thunderbolt Bridge
Device: bridge0
Ethernet Address: 00:00:00:00:00:04

Hardware Port: Thunderbolt Ethernet Slot 1
Device: en5
Ethernet Address: 00:00:00:00:00:05
"""


def ifconfig():
    return '\n'.join([
        'lo0: flags=8049<UP,LOOPBACK,RUNNING,MULTICAST> mtu 16384', f'\tinet {dotted(127, 0, 0, 1)} netmask 0xff000000',
        'en0: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500', f'\tinet {WIRED_V4} netmask 0xffffff00',
        f'\tinet6 {v6("fe80", "", "1")}%en0 prefixlen 64 scopeid 0x4',
        'en1: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500', f'\tinet {WIFI_V4} netmask 0xffffff00',
        'utun3: flags=8051<UP,POINTOPOINT,RUNNING,MULTICAST> mtu 1380', f'\tinet6 {v6("fe80", "", "9")}%utun3 prefixlen 64',
        'utun4: flags=8051<UP,POINTOPOINT,RUNNING,MULTICAST> mtu 1280', f'\tinet {TAILNET_V4} --> {TAILNET_V4} netmask 0xffffffff',
        f'\tinet6 {TAILNET_V6} prefixlen 48',
    ])


def nettop(rows):
    """nettop -L 1 -m udp -n -x CSV: a process line, then its sockets."""
    lines = ['time,,interface,type,bytes_in,bytes_out,rcvsize,tc_class,arch,']
    for pid, sockets in rows:
        lines.append(f'12:00:00.000001,RDX Viewer Deve.{pid},,,0,0,,,,')
        for protocol, local, remote, interface, received, sent in sockets:
            lines.append(f'12:00:00.000002,{protocol} {local}<->{remote},{interface},Wired,{received},{sent},786896,BE,so,')
    return '\n'.join(lines)


NETSTAT_START = '\n'.join([
    'Name       Mtu   Network       Address            Ipkts Ierrs     Ibytes    Opkts Oerrs     Obytes  Coll',
    'en0        1500  <Link#4>    00:00:00:00:00:01 100     0   1000000    100     0    2000000     0',
    'en1        1500  <Link#5>    00:00:00:00:00:02 100     0   5000000    100     0    1000000     0',
    f'en1        1500  192.0.2/24    {WIFI_V4}         100     -   5000000    100     -    1000000     -'])
NETSTAT_END = NETSTAT_START.replace('5000000', '8000000').replace('2000000', '9000000')


class Parsers(unittest.TestCase):
    def test_hardware_ports_map_devices_to_their_port(self):
        self.assertEqual(path.parse_hardware_ports(PORTS), {'en0': 'Ethernet', 'en1': 'Wi-Fi', 'en9': 'USB 10/100/1G/2.5G LAN',
                                                            'bridge0': 'Thunderbolt Bridge', 'en5': 'Thunderbolt Ethernet Slot 1'})

    def test_ifconfig_maps_addresses_and_finds_the_tailscale_tunnel(self):
        owners, tailscale = path.parse_ifconfig(ifconfig())
        self.assertEqual((owners[WIRED_V4], owners[WIFI_V4], owners[TAILNET_V4], owners[TAILNET_V6]), ('en0', 'en1', 'utun4', 'utun4'))
        self.assertEqual(tailscale, {'utun4'})

    def test_interfaces_are_classified_by_their_hardware_port(self):
        ports = path.parse_hardware_ports(PORTS)
        kinds = {name: path.interface_kind(name, ports, {'utun4'}) for name in
                 ('en0', 'en1', 'en9', 'en5', 'bridge0', 'bridge100', 'utun4', 'utun3', 'lo0', None)}
        self.assertEqual(kinds, {'en0': 'wired', 'en1': 'wifi', 'en9': 'wired', 'en5': 'wired', 'bridge0': 'other',
                                 'bridge100': 'other', 'utun4': 'tailscale', 'utun3': 'other', 'lo0': 'other', None: 'other'})

    def test_nettop_sockets_of_the_named_processes_only(self):
        text = nettop([(41, [('udp4', '*:*', '*:*', '', 0, 0), ('udp4', f'{WIFI_V4}:{path.DIRECT_PORT}', f'{PEER_V4}:50000',
                                                                'en1', 1200, 900000)]),
                       (42, [('udp6', '*.5353', '*.*', 'en0', 9, 9)])])
        sockets = path.parse_nettop(text, {41})
        self.assertEqual(len(sockets), 2)
        self.assertEqual({key: sockets[1][key] for key in ('pid', 'protocol', 'local_port', 'remote_port', 'interface', 'bytes_out')},
                         {'pid': 41, 'protocol': 'udp4', 'local_port': path.DIRECT_PORT, 'remote_port': '50000',
                          'interface': 'en1', 'bytes_out': 900000})
        six = path.parse_nettop(text, {42})
        self.assertEqual((six[0]['local'], six[0]['local_port']), ('*', '5353'))

    def test_netstat_reads_link_rows_only(self):
        self.assertEqual(path.parse_netstat(NETSTAT_START), {'en0': (1000000, 2000000), 'en1': (5000000, 1000000)})

    def test_the_host_samplers_tagged_lines_become_samples(self):
        lines = ['@', '~begin', '~pids 41 43', *(f'~n {line}' for line in nettop([(41, [])]).splitlines()),
                 '~i en0: flags=8863<UP> mtu 1500', '~h Hardware Port: Ethernet', '~h Device: en0', '~end', '12 0:01.00',
                 '~begin', '~pids 41']
        blocks = path.host_blocks(lines)
        self.assertEqual(len(blocks), 1, 'an unfinished block is dropped')
        pids, texts = blocks[0]
        self.assertEqual(pids, {41, 43})
        self.assertIn('RDX Viewer Deve.41', texts['nettop'])
        self.assertEqual(path.parse_hardware_ports(texts['ports']), {'en0': 'Ethernet'})


def viewer_samples(interface='en0', direct=True, webrtc_bytes=4_000_000):
    """The viewer's wildcard WebRTC socket and connected Direct socket; nettop names the interface for both."""
    samples = path.EndSamples()
    sockets = [('udp4', '*:52000', '*:*', interface, webrtc_bytes, 90_000), ('udp4', '*:52001', '*:*', interface, 1_200, 1_600)]
    if direct:
        sockets.append(('udp4', '*:52002', f'{PEER_V4}:{path.DIRECT_PORT}', interface, 30_000_000, 400_000))
    samples.add(nettop([(41, sockets)]), ifconfig(), PORTS, {41})
    return samples


def host_samples(local=WIFI_V4, direct=True, tailnet=False):
    """The host's sockets bound to one address each: the owning interface decides, whatever nettop says."""
    samples = path.EndSamples()
    remote = PEER_TAILNET if tailnet else PEER_V4
    sockets = [('udp4', f'{local}:62000', f'{remote}:61000', 'en0', 90_000, 4_000_000),
               ('udp4', f'{WIRED_V4}:62001', f'{remote}:61001', 'en0', 1_200, 1_600)]
    if direct:
        sockets.append(('udp4', f'{local}:{path.DIRECT_PORT}', f'{remote}:61002', 'en0', 400_000, 30_000_000))
    samples.add(nettop([(7, sockets)]), ifconfig(), PORTS, {7})
    samples.counters = {'start': path.parse_netstat(NETSTAT_START), 'end': path.parse_netstat(NETSTAT_END)}
    return samples


class Classification(unittest.TestCase):
    def test_a_direct_run_is_classified_by_its_direct_socket_at_both_ends(self):
        hygiene = path.path_hygiene(viewer_samples(), host_samples(), 'direct')
        self.assertEqual(hygiene['media_kinds'], {'viewer': 'wired', 'host': 'wifi'})
        self.assertEqual(hygiene['path_class'], 'wifi-lan')
        self.assertEqual(hygiene['viewer']['direct'], {'kind': 'wired', 'mb_in': 30.0, 'mb_out': 0.4})
        self.assertEqual(hygiene['host']['webrtc']['sockets'], 1, 'a candidate that only answered checks is not media')
        self.assertEqual(hygiene['host']['wifi_mb'], 3.0)
        self.assertIsNone(hygiene['viewer']['wifi_mb'], 'no counters were read for this end')

    def test_a_webrtc_run_is_classified_by_its_busiest_webrtc_socket(self):
        hygiene = path.path_hygiene(viewer_samples(direct=False), host_samples(local=WIRED_V4, direct=False), 'webrtc')
        self.assertEqual(hygiene['media_kinds'], {'viewer': 'wired', 'host': 'wired'})
        self.assertEqual(hygiene['path_class'], 'wired-lan')
        self.assertIsNone(hygiene['viewer']['direct'])

    def test_the_tailscale_tunnel_at_both_ends_is_tailscale(self):
        hygiene = path.path_hygiene(viewer_samples(interface='utun4'), host_samples(local=TAILNET_V4, tailnet=True), 'direct')
        self.assertEqual(hygiene['path_class'], 'tailscale')

    def test_path_classes(self):
        cases = {('wired', 'wired'): 'wired-lan', ('wired', 'wifi'): 'wifi-lan', ('wifi', 'other'): 'wifi-lan',
                 ('tailscale', 'tailscale'): 'tailscale', ('tailscale', 'wifi'): 'unknown', ('wired', 'other'): 'unknown',
                 ('wired', None): 'unknown', (None, None): 'unknown'}
        for kinds, expected in cases.items():
            self.assertEqual(path.path_class(kinds), expected, kinds)

    def test_a_missing_media_socket_is_unknown(self):
        hygiene = path.path_hygiene(viewer_samples(direct=False), host_samples(), 'direct')
        self.assertEqual((hygiene['media_kinds']['viewer'], hygiene['path_class']), (None, 'unknown'))

    def test_no_address_reaches_the_record_or_the_description(self):
        viewer, host = viewer_samples(), host_samples()
        text = json.dumps(path.path_hygiene(viewer, host, 'direct')) + path.describe(viewer) + path.describe(host)
        self.assertIsNone(ADDRESS_LITERAL.search(text), text)
        self.assertNotIn(DOC_V4, text)


def snapshot(local_type='ethernet', cost=0, remote_class='private', family=4, local_class='unknown'):
    """A trial's selected-pair snapshot as the viewer reports it; older viewers lack the two network fields."""
    path_ = {'local_class': local_class, 'remote_class': remote_class, 'remote_family': family, 'local_type': 'host',
             'remote_type': 'host', 'protocol': 'udp', 'rtt_ms': 1.0}
    if local_type != 'absent':
        path_.update(local_network_type=local_type, remote_network_cost=cost)
    return path_


def trials(*snapshots):
    return [{'kind': 'trial', 'index': index + 1, 'stats': {'path': value} if value != 'no-stats' else None}
            for index, value in enumerate(snapshots)]


class IcePath(unittest.TestCase):
    """The in-band cross-check: the interface kinds ICE itself reported, beside the kinds the sockets showed."""

    def test_network_types_and_costs_map_to_interface_kinds(self):
        cases = [(('ethernet', 0, 'private'), {'viewer': 'wired', 'host': 'wired'}),
                 (('wifi', 10, 'public'), {'viewer': 'wifi', 'host': 'wifi'}),
                 (('vpn', 50, 'tailscale'), {'viewer': 'tailscale', 'host': 'tailscale'}),
                 (('vpn', 50, 'private'), {'viewer': 'other', 'host': 'other'}),
                 (('cellular', 999, 'private'), {'viewer': 'other', 'host': 'other'}),
                 (('unknown', 20, 'tailscale'), {'viewer': 'other', 'host': 'other'}),
                 ((None, None, 'private'), {'viewer': None, 'host': None}),
                 (('ethernet', 10, 'private'), {'viewer': 'wired', 'host': 'wifi'})]
        for arguments, kinds in cases:
            self.assertEqual(path.ice_kinds(*arguments), kinds, arguments)

    def test_the_runs_most_common_snapshot_names_the_ice_path_and_is_checked_against_the_sockets(self):
        events = trials(snapshot(), snapshot('wifi', 10), snapshot(), 'no-stats', snapshot())
        record = path.ice_record(events, {'media_kinds': {'viewer': 'wired', 'host': 'wired'}})
        self.assertEqual(record['ice_path'], {'viewer': 'wired', 'host': 'wired', 'local_network_type': 'ethernet',
                                              'remote_network_cost': 0, 'remote_family': 4})
        self.assertIs(record['path_agreement'], True)
        record = path.ice_record(events, {'media_kinds': {'viewer': 'wired', 'host': 'wifi'}})
        self.assertIs(record['path_agreement'], False)

    def test_agreement_is_unknown_without_either_side(self):
        old_viewer = trials(snapshot('absent'), snapshot('absent'))
        for events, hygiene in ((old_viewer, {'media_kinds': {'viewer': 'wired', 'host': 'wired'}}),
                                (trials(snapshot()), None), (trials(snapshot()), {'media_kinds': {'viewer': None, 'host': 'wired'}}),
                                ([], {'media_kinds': {'viewer': 'wired', 'host': 'wired'}})):
            self.assertIsNone(path.ice_record(events, hygiene)['path_agreement'])
        self.assertEqual(path.ice_record(old_viewer, None)['ice_path']['viewer'], None)
        self.assertIsNone(path.ice_record([], None)['ice_path'])

    def test_path_changes_count_switches_of_the_selected_pair_between_windows(self):
        events = trials(snapshot(local_class='unknown'), snapshot(), 'no-stats', snapshot('wifi', 10), snapshot('wifi', 10),
                        snapshot('wifi', 10, family=6), snapshot('wifi', 10, family=6, remote_class='public'),
                        snapshot('wifi', 10, family=6, remote_class='public'))
        self.assertEqual(path.ice_record(events, None)['path_changes'], 3)
        self.assertEqual(path.ice_record(trials(snapshot()), None)['path_changes'], 0)


# A macOS host keeps an unconnected listener on the Direct port beside the connected socket of a validated viewer,
# both bound to the same address and port (documentation addresses).
TWO_SOCKETS = Path(__file__).resolve().parent / 'latency/fixtures/host-direct-two-sockets.txt'


class TwoDirectSockets(unittest.TestCase):
    def test_the_direct_record_and_the_path_class_ignore_the_extra_listener(self):
        lines = TWO_SOCKETS.read_text().splitlines()
        without = [line for line in lines if '<->*:*' not in line]
        self.assertEqual(len(lines) - len(without), 1)
        both, single = (path.host_end(text, '', '') for text in (lines, without))
        self.assertEqual(path.end_summary(both, 'host'), path.end_summary(single, 'host'))
        self.assertEqual(path.end_summary(both, 'host')['direct'], {'kind': 'wired', 'mb_in': 0.4, 'mb_out': 30.0})
        viewer = viewer_samples('en0')
        self.assertEqual(path.path_hygiene(viewer, both, 'direct'), path.path_hygiene(viewer, single, 'direct'))
        self.assertEqual(path.path_hygiene(viewer, both, 'direct')['path_class'], 'wired-lan')


class Sampler(unittest.TestCase):
    def test_the_local_sampler_reads_counters_at_start_and_end_and_samples_the_named_processes(self):
        calls = []
        outputs = {'nettop': nettop([(41, [('udp4', '*:*', f'{PEER_V4}:{path.DIRECT_PORT}', 'en0', 5_000_000, 1)])]),
                   'ifconfig': ifconfig(), 'networksetup': PORTS}
        counters = iter((NETSTAT_START, NETSTAT_END))

        def run(command):
            calls.append(command[0])
            return next(counters) if command[0] == 'netstat' else outputs[command[0]]
        sampler = path.LocalSampler(lambda: {41}, run=run, interval=3600)
        samples = sampler.stop()
        self.assertEqual(calls[0], 'netstat')
        self.assertEqual(calls[-1], 'netstat')
        self.assertIn('nettop', calls)
        summary = path.end_summary(samples, 'viewer')
        self.assertEqual(summary['direct']['kind'], 'wired')
        self.assertEqual(summary['wifi_mb'], 3.0)

    def test_without_processes_nothing_is_sampled(self):
        calls = []
        sampler = path.LocalSampler(lambda: set(), run=lambda command: calls.append(command[0]) or '', interval=3600)
        sampler.stop()
        self.assertEqual(calls, ['netstat', 'netstat'])

    def test_the_host_script_tags_every_line_and_never_writes_a_file(self):
        script = path.HOST_SAMPLE_SCRIPT
        for tag in ('~begin', '~pids', "sed 's/^/~n /'", "sed 's/^/~i /'", "sed 's/^/~h /'", '~end'):
            self.assertIn(tag, script)
        self.assertNotRegex(script, r'>\s*[^&/ ]')

    def test_multi_pid_pgrep_output_stays_on_one_pids_line_and_never_self_matches(self):
        # Simulate pgrep -f returning multiple newline-separated PIDs including the shell's own PID.
        with tempfile.TemporaryDirectory() as bin_dir:
            for name, body in (
                ('pgrep', '#!/bin/sh\necho "$SELF_PID"\necho 41\necho 43\n'),
                ('nettop', '#!/bin/sh\nexit 0\n'),
                ('ifconfig', '#!/bin/sh\nexit 0\n'),
                ('networksetup', '#!/bin/sh\nexit 0\n'),
            ):
                tool = Path(bin_dir) / name
                tool.write_text(body)
                os.chmod(tool, 0o755)
            env = {**os.environ, 'PATH': f'{bin_dir}:{os.environ.get("PATH", "")}'}
            script = 'SELF_PID=$$; export SELF_PID\n' + path.HOST_SAMPLE_SCRIPT + 'path_sample\n'
            completed = subprocess.run(['/bin/sh', '-c', script], capture_output=True, text=True, env=env, check=True)
        lines = completed.stdout.splitlines()
        self.assertIn('~pids 41 43', lines)
        blocks = path.host_blocks(lines)
        self.assertEqual(len(blocks), 1)
        self.assertEqual(blocks[0][0], {41, 43})
        # Even if an older producer emits newline-split PIDs after ~pids, host_blocks still captures all of them.
        split_blocks = path.host_blocks(['~begin', '~pids 41', '43', '~n header', '~end'])
        self.assertEqual(split_blocks[0][0], {41, 43})
        # Running HOST_SAMPLE_SCRIPT via sh -c against the real pgrep must not self-match the shell's own command line.
        probe = path.HOST_SAMPLE_SCRIPT + 'host_pids; echo "ME=$$"; echo "PIDS=$pids"\n'
        real = subprocess.run(['/bin/sh', '-c', probe], capture_output=True, text=True, check=True)
        kv = dict(line.split('=', 1) for line in real.stdout.splitlines() if '=' in line)
        self.assertNotIn(kv['ME'], kv['PIDS'].split())

    def test_main_sends_host_script_on_stdin_not_command_line(self):
        calls = []

        def fake_ssh(host, command, timeout=60, *, stdin=None):
            calls.append((host, command, stdin))
            return '~begin\n~pids 41 43\n~end\n'

        with mock.patch.object(path, 'run_local', return_value=''), \
                mock.patch.object(path, 'ssh', side_effect=fake_ssh), \
                contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(path.main(['--ssh-host', 'example-host']), 0)
        self.assertEqual(calls[0][1], '/bin/sh -s')
        self.assertIn('path_sample', calls[0][2])


if __name__ == '__main__':
    unittest.main()
