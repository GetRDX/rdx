#!/usr/bin/env python3
"""Synthetic boundary checks only. These tests do not invoke PF or SSH."""
from dataclasses import FrozenInstanceError, asdict
import json
import ipaddress
import ipaddress
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import Mock, patch
import uuid

from pf_udp_lease import (
    EVIDENCE_LIMIT, LeaseEnded, LeaseOwner, LeaseRequest, PacketOutage, UdpTuple,
    anchor_inventory, owner_references, packet_counts, reject_conflicting_states, rules, run_command, same_owner_references,
    verify_readback, without_empty_owned_anchor, endpoint_family, endpoint_pair_family, endpoint_on_interface,
    normalized_rules, state_endpoint,
)
from verify_pf_udp_outage import config_read, max_gap, persist_report


class LeaseTests(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory(prefix='rdx-pf-boundary-')
        self.addCleanup(self.scratch.cleanup)
        self.target = UdpTuple('192.0.2.1', 55001, '198.51.100.2', 55002)
        self.owner = LeaseOwner.__new__(LeaseOwner)
        self.owner.request = LeaseRequest(1, str(uuid.uuid4()), self.target)
        self.owner.anchor = 'com.apple/rdx-outage-' + 'a' * 32
        self.owner.directory = Path(self.scratch.name)
        self.owner.rule_file = self.owner.directory / 'rules.pf'
        self.owner.rule_file.write_text(rules(self.target))
        self.owner.report = {'receipts': [], 'commands': [], 'errors': [], 'request_sha256': 'synthetic', 'cleanup': 'not_applied'}
        self.owner.phase, self.owner.applied, self.owner.cause = 'PREFLIGHT', False, None
        self.owner.input = bytearray()
        self.owner.hard_deadline = time.monotonic() + 20
        self.owner.control_fd, self.control_writer = os.pipe()
        self.output_reader, self.owner.output_fd = os.pipe()
        for fd in [self.owner.control_fd, self.control_writer, self.output_reader, self.owner.output_fd]:
            self.addCleanup(self.close_fd, fd)
        self.invocations = []

    @staticmethod
    def close_fd(fd):
        try:
            os.close(fd)
        except OSError:
            pass

    def fake_command(self, argv, timeout, cancel=None):
        self.invocations.append(argv)
        if cancel:
            cancel()
        stdout = ''
        if argv[-2:] == ['-s', 'labels']:
            stdout = 'rdx-outage-out 3 2 40 0 0 2 40\nrdx-outage-in 3 2 40 2 40 0 0\n'
        return {'argv': argv, 'pid': 999, 'exit': 0, 'reaped': True, 'stdout': stdout, 'stderr': ''}

    def test_fixed_request_and_rules_reject_broadening(self):
        request = self.owner.request
        self.assertEqual(LeaseRequest.parse(asdict(request)), request)
        with self.assertRaises(FrozenInstanceError):
            request.target.local_port = 55003
        for patch_value in [dict(duration_ms=11000), dict(duration_ms=True), dict(schema=True), dict(lease_id='../bad'), dict(extra='rule')]:
            with self.assertRaises((ValueError, TypeError)):
                LeaseRequest.parse({**asdict(request), **patch_value})
        for value in ['127.0.0.1', '0.0.0.0', '224.0.0.1', '255.255.255.255', '192.00.2.1']:
            with self.assertRaises(ValueError):
                UdpTuple(value, 55001, '198.51.100.2', 55002)
        for port in [22, 41641, 49379, 49151, 65536, True, '55001']:
            with self.assertRaises(ValueError):
                UdpTuple('192.0.2.1', port, '198.51.100.2', 55002)
        with self.assertRaises(ValueError):
            UdpTuple('192.0.2.1', 55001, '192.0.2.1', 55002)
        generated = rules(self.target)
        self.assertEqual(len(generated.splitlines()), 2)
        self.assertIn('out quick inet proto udp from 192.0.2.1 port = 55001 to 198.51.100.2 port = 55002', generated)
        self.assertIn('in quick inet proto udp from 198.51.100.2 port = 55002 to 192.0.2.1 port = 55001', generated)
        verify_readback(generated, self.target)
        verify_readback(generated.replace('192.0.2.1 ', '192.0.2.1/32 '), self.target)
        for bad in [generated.replace('udp', 'tcp'), generated.replace('55001', '55003'), generated + 'pass all\n', generated.splitlines()[0]]:
            with self.assertRaises(RuntimeError):
                verify_readback(bad, self.target)

    def test_ipv6_endpoints_derive_family_without_changing_wire_shape(self):
        target = UdpTuple('2001:db8::1', 55001, '2001:db8::2', 55002)
        self.assertEqual(target.family, 6)
        self.assertEqual(self.target.family, 4)
        self.assertEqual(set(asdict(target)), {'local', 'local_port', 'remote', 'remote_port'})
        self.assertEqual(endpoint_pair_family(target.local, target.remote), 6)
        self.assertEqual(endpoint_family(str(ipaddress.IPv6Address((0xfd << 120) | 1))), 6)
        request = LeaseRequest(1, str(uuid.uuid4()), target)
        self.assertEqual(LeaseRequest.parse(asdict(request)), request)
        with self.assertRaises(FrozenInstanceError):
            target.local = '2001:db8::3'
        for local, remote in [(target.local, '192.0.2.2'), ('192.0.2.1', target.remote),
                              (target.local, target.local)]:
            with self.subTest(local=local, remote=remote), self.assertRaises(ValueError):
                endpoint_pair_family(local, remote)
        for port in [22, 41641, 49379, 49151, 65536, True]:
            with self.subTest(port=port), self.assertRaises(ValueError):
                UdpTuple(target.local, port, target.remote, 55002)

    def test_endpoint_validator_rejects_noncanonical_or_unsupported_literals(self):
        for value in [None, True, 1, b'192.0.2.1', 'example.invalid', '192.0.2.1/32',
                      '2001:db8::1/128', '[2001:db8::1]', '2001:0db8::1', '2001:DB8::1',
                      '2001:db8::1%fixture', str(ipaddress.IPv6Address((0xfe80 << 112) + 1)), '::', '::1', 'ff02::1',
                      '::ffff:192.0.2.1', '::ffff:c000:201', str(ipaddress.IPv4Address((0xa9fe << 16) + 257)), '127.0.0.1',
                      '0.0.0.0', '255.255.255.255', '224.0.0.1', '192.00.2.1']:
            with self.subTest(value=value), self.assertRaises(ValueError):
                endpoint_family(value)

    def test_ipv6_rules_allow_only_exact_family_host_masks(self):
        target = UdpTuple('2001:db8::1', 55001, '2001:db8::2', 55002)
        generated = rules(target)
        self.assertEqual(generated.splitlines(), [
            'block drop out quick inet6 proto udp from 2001:db8::1 port = 55001 to 2001:db8::2 port = 55002 label "rdx-outage-out"',
            'block drop in quick inet6 proto udp from 2001:db8::2 port = 55002 to 2001:db8::1 port = 55001 label "rdx-outage-in"',
        ])
        verify_readback(generated, target)
        masked = generated.replace('2001:db8::1 ', '2001:db8::1/128 ').replace('2001:db8::2 ', '2001:db8::2/128 ')
        verify_readback(masked, target)
        verify_readback(masked.replace(' ', '  '), target)
        for bad in [masked.replace('/128', '/64'), masked.replace('/128', '/32'),
                    masked.replace('/128', '/129'), generated.replace('inet6', 'inet'),
                    generated.replace('2001:db8::1 ', '2001:db8::/64 '),
                    generated.replace('55001', '55003'), generated.replace('udp', 'tcp'),
                    generated.replace('quick ', ''), generated + 'pass all\n',
                    generated.splitlines()[0], generated + generated, masked.replace('/128', '/128/128')]:
            with self.subTest(bad=bad), self.assertRaises(RuntimeError):
                verify_readback(bad, target)
        for mask in [24, 64, 128]:
            with self.subTest(mask=mask), self.assertRaises(RuntimeError):
                verify_readback(rules(self.target).replace('192.0.2.1 ', f'192.0.2.1/{mask} '), self.target)
        root = 'anchor "com.apple/*" all\n'
        self.assertEqual(normalized_rules(root), ['anchor "com.apple/*" all'])
        self.assertEqual(normalized_rules(root + 'pass all\n'), ['anchor "com.apple/*" all', 'pass all'])

    def test_interface_requires_exact_unscoped_family_token(self):
        output = ('fixture: flags=synthetic\n  inet 192.0.2.1 netmask synthetic\n'
                  '  inet6 2001:db8::1 prefixlen 64\n')
        self.assertTrue(endpoint_on_interface(output, '192.0.2.1'))
        self.assertTrue(endpoint_on_interface(output, '2001:db8::1'))
        for text in [output.replace('2001:db8::1 ', '2001:db8::1%fixture '),
                     output.replace('inet6', 'inet'), output.replace('2001:db8::1', '2001:db8::10'),
                     output.replace('2001:db8::1', '2001:0db8::1'),
                     output.replace('  inet6', 'description inet6')]:
            with self.subTest(text=text):
                self.assertFalse(endpoint_on_interface(text, '2001:db8::1'))
        self.assertFalse(endpoint_on_interface('inet 192.0.2.1.invalid netmask synthetic', '192.0.2.1'))

    def test_ipv6_state_grammar_and_exact_conflicts(self):
        target = UdpTuple('2001:db8::1', 55001, '2001:db8::2', 55002)
        self.assertEqual(state_endpoint('2001:db8::1[55001]'), (target.local, target.local_port))
        self.assertEqual(state_endpoint('(2001:0DB8::1[55001])'), (target.local, target.local_port))
        for text in ['all udp 2001:db8::1[55001] -> 2001:db8::2[55002] SINGLE:SINGLE',
                     'all udp 2001:db8::2[55002] <- 2001:db8::1[55001] SINGLE:SINGLE',
                     'all udp (2001:db8::1[55001]) -> 2001:db8::2[55002] SINGLE:SINGLE']:
            with self.subTest(text=text), self.assertRaisesRegex(RuntimeError, 'preexisting_target_pf_state'):
                reject_conflicting_states(text, target)
        for text in ['all udp 2001:db8::1[55003] -> 2001:db8::2[55002] SINGLE:SINGLE',
                     'all tcp 2001:db8::1[55001] -> 2001:db8::2[55002] ESTABLISHED:ESTABLISHED',
                     'all udp 192.0.2.1:55001 -> 198.51.100.2:55002 SINGLE:SINGLE']:
            reject_conflicting_states(text, target)
        for value in ['[2001:db8::1]:55001', '2001:db8::1%fixture[55001]', '2001:db8::1[0]',
                      '2001:db8::1[65536]', '((2001:db8::1[55001]))', '2001:db8::1[55001])',
                      '192.0.2.1[55001]', '2001:db8::1:55001', 'hostname[55001]']:
            with self.subTest(value=value), self.assertRaises(RuntimeError):
                state_endpoint(value)

    def test_ipv6_preflight_requires_assigned_endpoint_before_pf_queries(self):
        target = UdpTuple('2001:db8::1', 55001, '2001:db8::2', 55002)
        self.owner.request = LeaseRequest(1, str(uuid.uuid4()), target)
        self.owner.snapshot = Mock(side_effect=RuntimeError('reached_pf_snapshot'))
        for text in ['inet6 2001:db8::1%fixture prefixlen 64', 'inet 192.0.2.1 netmask synthetic']:
            with patch('pf_udp_lease.run_command', return_value={'stdout': text, 'exit': 0}), \
                    self.assertRaisesRegex(RuntimeError, 'local_endpoint_not_on_interface'):
                self.owner.preflight()
        self.owner.snapshot.assert_not_called()
        with patch('pf_udp_lease.run_command', return_value={'stdout': 'inet6 2001:db8::1 prefixlen 64', 'exit': 0}), \
                self.assertRaisesRegex(RuntimeError, 'reached_pf_snapshot'):
            self.owner.preflight()

    def test_anchor_and_state_boundaries(self):
        self.assertEqual(anchor_inventory('com.apple\n com.apple/fixture\n'), {'com.apple', 'com.apple/fixture'})
        with self.assertRaises(RuntimeError):
            anchor_inventory('com.apple/../other')
        reject_conflicting_states('', self.target)
        reject_conflicting_states('all tcp 192.0.2.1:55001 -> 198.51.100.2:55002 ESTABLISHED:ESTABLISHED\n', self.target)
        reject_conflicting_states('all udp 192.0.2.1:55003 -> 198.51.100.2:55002 SINGLE:SINGLE\n', self.target)
        for text in ['all udp 192.0.2.1:55001 -> 198.51.100.2:55002 SINGLE:SINGLE\n',
                     'all udp 198.51.100.2:55002 <- 192.0.2.1:55001 SINGLE:SINGLE\n', 'unexpected state format\n']:
            with self.assertRaises(RuntimeError):
                reject_conflicting_states(text, self.target)
        self.assertEqual(packet_counts('rdx-outage-out 3 2 40 0 0 2 40\nrdx-outage-in 3 4 40 4 40 0 0\n')['rdx-outage-in'], 4)
        with self.assertRaises(RuntimeError):
            packet_counts('rdx-outage-out unknown')
        text = f'anchor "{self.owner.anchor.split("/")[-1]}" all {{\n}}\n'
        self.assertEqual(without_empty_owned_anchor(text, self.owner.anchor), '')
        nonempty = text.replace('\n}', '\npass all\n}')
        self.assertEqual(without_empty_owned_anchor(nonempty, self.owner.anchor), nonempty)

    def test_preflight_refuses_existing_empty_anchor(self):
        before = {'root_rules': 'scrub-anchor "com.apple/*" all fragment reassemble\nscrub-anchor "com.apple.internet-sharing" all fragment reassemble\nanchor "com.apple/*" all\nanchor "com.apple.internet-sharing" all\n',
                  'status': 'Status: Enabled\n', 'anchors': self.owner.anchor, 'states': ''}
        self.owner.snapshot = Mock(return_value=before)
        self.owner.command = Mock(return_value='')
        interface = {'stdout': 'inet 192.0.2.1 netmask synthetic\n', 'stderr': '', 'exit': 0}
        with patch('pf_udp_lease.run_command', return_value=interface), self.assertRaisesRegex(RuntimeError, 'anchor_already_exists'):
            self.owner.preflight()
        self.owner.command.assert_not_called()

    def test_pf_reference_age_may_advance_without_changing_owner_or_token(self):
        header = 'TOKENS:\nPID      Process Name                 TOKEN                    TIMESTAMP\n'
        before = header + '12345    fixture daemon               12345678901234567890      0 days 00:04:24\n'
        after = before.replace('00:04:24', '00:04:34')
        self.assertTrue(same_owner_references(before, before))
        self.assertTrue(same_owner_references(before, after))
        self.assertTrue(same_owner_references(before, after.replace('0 days 00:04:34', '1 days 00:00:01')))
        for changed in [after.replace('12345    ', '12346    '), after.replace('fixture daemon', 'other daemon'),
                        after.replace('12345678901234567890', '12345678901234567891'), header,
                        after.replace('00:04:34', '00:04:23')]:
            self.assertFalse(same_owner_references(before, changed))
        for malformed in ['', before.replace('TIMESTAMP', 'AGE'), before.replace('0 days', 'yesterday'),
                          before.replace('00:04:24', '24:04:24'), before.replace('00:04:24', '00:60:24'),
                          before.replace('00:04:24', '00:04:60'), before + before.splitlines()[-1] + '\n',
                          before.replace('12345678901234567890', '18446744073709551616')]:
            with self.assertRaises(RuntimeError):
                owner_references(malformed)

    def test_timeout_and_output_overflow_reap_only_owned_subprocess(self):
        timed = run_command([sys.executable, '-c', 'import time; time.sleep(5)'], .05)
        self.assertEqual(timed['error'], 'command_timeout')
        self.assertTrue(timed['reaped'])
        self.assertIsNotNone(timed['exit'])
        overflow = run_command([sys.executable, '-c', 'import sys; sys.stdout.write("x" * 400000)'], 2)
        self.assertEqual(overflow['error'], 'command_output_limit')
        self.assertTrue(overflow['reaped'])

    def test_command_setup_failure_still_reaps_spawned_child(self):
        with patch('pf_udp_lease.selectors.DefaultSelector', side_effect=RuntimeError('synthetic selector setup failure')):
            result = run_command([sys.executable, '-c', 'import time; time.sleep(5)'], 1)
        self.assertEqual(result['error'], 'synthetic selector setup failure')
        self.assertTrue(result['reaped'])
        self.assertIsNotNone(result['exit'])

    def test_eof_and_duplicate_cancel_never_authorize_apply(self):
        os.close(self.control_writer)
        with self.assertRaises(LeaseEnded):
            self.owner.cancellation()
        self.assertEqual(self.owner.cause, 'owner_eof')
        self.owner.cause = None
        self.owner.control_fd, self.control_writer = os.pipe()
        self.addCleanup(self.close_fd, self.owner.control_fd)
        self.addCleanup(self.close_fd, self.control_writer)
        data = json.dumps({'operation': 'cancel', 'lease_id': self.owner.request.lease_id}).encode() + b'\n'
        os.write(self.control_writer, data * 2)
        with self.assertRaises(LeaseEnded):
            self.owner.cancellation()
        self.assertEqual(self.owner.cause, 'cancel')
        with self.assertRaises(LeaseEnded):
            self.owner.cancellation()
        self.owner.phase = 'RELEASING'
        with patch('pf_udp_lease.run_command') as runner, self.assertRaisesRegex(RuntimeError, 'mutation_outside_owned_phase'):
            self.owner.command(['-a', self.owner.anchor, '-R', '-f', str(self.owner.rule_file)])
        runner.assert_not_called()

    def test_persistence_or_receipt_failure_cannot_skip_cleanup(self):
        self.owner.applied, self.owner.phase = True, 'ACTIVE'
        self.owner.cause = 'deadline'
        self.owner.snapshot = Mock(return_value={})
        self.owner.save = Mock(side_effect=OSError('synthetic full disk'))
        self.owner.emit = Mock(side_effect=RuntimeError('synthetic receipt failure'))
        with patch('pf_udp_lease.run_command', side_effect=self.fake_command):
            self.owner.release()
        self.assertIn(['/sbin/pfctl', '-a', self.owner.anchor, '-R', '-f', '/dev/null'], self.invocations)
        self.assertEqual(self.owner.report['cleanup'], 'confirmed_empty')
        self.assertTrue(self.owner.report['evidence_failed'])
        self.assertTrue(self.owner.report['errors'])
        count = len(self.invocations)
        self.owner.release()
        self.assertEqual(len(self.invocations), count)

    def test_evidence_overflow_and_broken_stdout_preserve_release(self):
        self.owner.applied, self.owner.phase, self.owner.cause = True, 'ACTIVE', 'deadline'
        self.owner.snapshot = Mock(return_value={})
        self.owner.report['oversized'] = 'x' * EVIDENCE_LIMIT
        os.close(self.output_reader)
        with patch('pf_udp_lease.run_command', side_effect=self.fake_command):
            self.owner.release()
        self.assertEqual(self.owner.report['cleanup'], 'confirmed_empty')
        self.assertTrue(self.owner.report['evidence_failed'])

    def test_unreaped_apply_refuses_cleanup_confirmation(self):
        self.owner.applied, self.owner.phase = True, 'APPLYING'
        self.owner.report['unreaped_apply_pid'] = 999
        self.owner.snapshot = Mock(return_value={})
        with patch('pf_udp_lease.os.waitpid', return_value=(0, 0)), patch('pf_udp_lease.run_command') as command:
            self.owner.release()
        command.assert_not_called()
        self.assertEqual(self.owner.report['cleanup'], 'unconfirmed')
        self.assertIn('apply_child_not_confirmed_terminal', self.owner.report['errors'])

    def test_apply_timeout_is_reaped_before_release_load(self):
        self.owner.applied, self.owner.phase = True, 'APPLYING'
        self.owner.snapshot = Mock(return_value={})
        calls = []
        def runner(argv, timeout, cancel=None):
            calls.append(argv)
            if argv[-1] == str(self.owner.rule_file):
                return {'argv': argv, 'pid': 999, 'exit': -signal.SIGKILL, 'reaped': True, 'stdout': '', 'stderr': '', 'error': 'command_timeout'}
            return self.fake_command(argv, timeout, cancel)
        with patch('pf_udp_lease.run_command', side_effect=runner):
            with self.assertRaises(RuntimeError):
                self.owner.command(['-a', self.owner.anchor, '-R', '-f', str(self.owner.rule_file)])
            self.owner.release()
        self.assertEqual(calls[0][-1], str(self.owner.rule_file))
        self.assertIn(['/sbin/pfctl', '-a', self.owner.anchor, '-R', '-f', '/dev/null'], calls[1:])
        self.assertEqual(self.owner.report['cleanup'], 'confirmed_empty')

    def test_packet_client_keeps_preallocated_request_before_receipt_delivery(self):
        request = self.owner.request
        child = Mock()
        with patch('pf_udp_lease.subprocess.Popen', return_value=child), patch('pf_udp_lease.os.set_blocking'):
            client = PacketOutage(request)
        self.assertIs(client.request, request)
        sent = child.stdin.write.call_args.args[0]
        self.assertEqual(LeaseRequest.parse(json.loads(sent)), request)
        child.stdin.flush.assert_called_once()

    def test_cleanup_persistence_failure_preserves_control_flow_and_invalidates_pass(self):
        path = Mock()
        path.write_bytes.side_effect = OSError('synthetic full disk')
        report = {'passed': True}
        persist_report(report, path, cleaning=True)
        self.assertFalse(report['passed'])
        self.assertEqual(report['evidence_failed'], 'synthetic full disk')
        with self.assertRaisesRegex(OSError, 'synthetic full disk'):
            persist_report(report, path, cleaning=False)
        oversized = {'passed': True, 'oversized': 'x' * EVIDENCE_LIMIT}
        persist_report(oversized, path, cleaning=True)
        self.assertFalse(oversized['passed'])
        self.assertEqual(oversized['evidence_failed'], 'evidence_limit')

    def test_config_is_importable_and_rejects_shell_injection(self):
        path = Path(self.scratch.name) / 'config.json'
        value = {'ssh_host': 'fixture', 'local_address': '192.0.2.1', 'remote_address': '198.51.100.2', 'remote_python': '/fixture/python'}
        path.write_text(json.dumps(value))
        self.assertEqual(config_read(path), value)
        for patch_value in [{'ssh_host': '-oProxyCommand=bad'}, {'extra': True}, {'remote_python': '/fixture/python\ncommand'}]:
            path.write_text(json.dumps({**value, **patch_value}))
            with self.assertRaises(ValueError):
                config_read(path)
        self.assertEqual(max_gap([{'observed_at': .5}, {'observed_at': 1.5}], 0, 2), 1)


if __name__ == '__main__':
    unittest.main()
