"""Socket and protocol checks only. This suite never invokes PF or SSH."""
import ipaddress
import json
from pathlib import Path
import socket
import tempfile
import time
import unittest
from unittest.mock import Mock, patch

import verify_pf_udp_outage as echo

V4 = ('192.0.2.1', '192.0.2.2')
V6 = ('2001:db8::1', '2001:db8::2')
RUN = '00000000-0000-4000-8000-000000000001'
PHASE = '00000000-0000-4000-8000-000000000002'


def channel(address, port, family):
    result = Mock()
    result.getsockname.return_value = echo.socket_address(address, port, family)
    result.recvfrom.side_effect = BlockingIOError
    return result


class EchoTests(unittest.TestCase):
    def test_explicit_destination_shapes(self):
        self.assertEqual(echo.socket_address(V4[1], 51000, 4), (V4[1], 51000))
        self.assertEqual(echo.socket_address(V6[1], 51000, 6), (V6[1], 51000, 0, 0))

    def test_received_identity_and_nonzero_flow(self):
        self.assertEqual(echo.received_endpoint((V4[1], 51000), 4), (V4[1], 51000))
        for flow in [0, 1, 0xffffffff]:
            self.assertEqual(echo.received_endpoint((V6[1], 51000, flow, 0), 6), (V6[1], 51000))

    def test_received_scopes_shapes_and_family_rejected(self):
        for value in [(V6[1], 51000), (V6[1], 51000, 0, 1), (V6[1] + '%en0', 51000, 0, 0),
                      (V6[1], 51000, True, 0), (V6[1], 51000, 0, False), (V6[1], 51000, -1, 0),
                      (V6[1], 51000, 2**32, 0), (V4[1], 51000, 0, 0),
                      ('::ffff:c000:202', 51000, 0, 0), ('2001:0db8::2', 51000, 0, 0),
                      [V6[1], 51000, 0, 0]]:
            with self.assertRaises(ValueError):
                echo.received_endpoint(value, 6)
        with self.assertRaises(ValueError):
            echo.received_endpoint((V4[1], 51000, 0, 0), 4)

    def test_high_ports_and_distinct_channels(self):
        self.assertEqual(echo.echo_ports(dict(target=49152, control=65535)), dict(target=49152, control=65535))
        for value in [dict(target=51000, control=51000), dict(target=51000),
                      dict(target=True, control=51000), dict(target=22, control=51000),
                      dict(target=41641, control=51000), dict(target=49379, control=51000),
                      dict(target=49151, control=51000), dict(target=65536, control=51000), None]:
            with self.assertRaises(ValueError):
                echo.echo_ports(value)
        for port in [22, 41641, 49379, True, 49151, 65536]:
            with self.assertRaises(ValueError):
                echo.received_endpoint((V6[1], port, 0, 0), 6)

    def test_bind_ipv6_sets_v6only_and_zero_fields(self):
        sock = channel(V6[0], 51000, 6)
        with patch.object(echo.socket, 'socket', return_value=sock) as constructor:
            self.assertIs(echo.bind_high(V6[0]), sock)
        constructor.assert_called_once_with(socket.AF_INET6, socket.SOCK_DGRAM)
        sock.setsockopt.assert_called_once_with(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
        sock.bind.assert_called_once_with((V6[0], 0, 0, 0))
        sock.setblocking.assert_called_once_with(False)
        sock.close.assert_not_called()

    def test_bind_ipv4_preserves_pair_shape(self):
        sock = channel(V4[0], 51000, 4)
        with patch.object(echo.socket, 'socket', return_value=sock) as constructor:
            echo.bind_high(V4[0])
        constructor.assert_called_once_with(socket.AF_INET, socket.SOCK_DGRAM)
        sock.bind.assert_called_once_with((V4[0], 0))
        sock.setsockopt.assert_not_called()

    def test_bind_closes_on_each_partial_setup_failure(self):
        for operation in ['setsockopt', 'bind', 'getsockname', 'setblocking']:
            sock = channel(V6[0], 51000, 6)
            getattr(sock, operation).side_effect = OSError('synthetic_setup_failure')
            with patch.object(echo.socket, 'socket', return_value=sock):
                with self.assertRaises(OSError):
                    echo.bind_high(V6[0])
            sock.close.assert_called_once()

    def test_bind_retries_and_closes_excluded_ports(self):
        invalid = [channel(V6[0], 49379, 6), channel(V6[0], 49151, 6)]
        valid = channel(V6[0], 51000, 6)
        with patch.object(echo.socket, 'socket', side_effect=[*invalid, valid]):
            self.assertIs(echo.bind_high(V6[0]), valid)
        for sock in invalid:
            sock.close.assert_called_once()
        valid.close.assert_not_called()

    def test_constructor_closes_first_socket_when_second_bind_fails(self):
        first = channel(V6[0], 51000, 6)
        with patch.object(echo, 'bind_high', side_effect=[first, OSError('synthetic_second_bind_failure')]):
            with self.assertRaises(OSError):
                echo.EchoEndpoint(*V6, RUN, 'local', lambda _: None)
        first.close.assert_called_once()

    def test_constructor_rejects_duplicate_bound_ports_and_closes_both(self):
        sockets = [channel(V6[0], 51000, 6), channel(V6[0], 51000, 6)]
        with patch.object(echo, 'bind_high', side_effect=sockets):
            with self.assertRaises(ValueError):
                echo.EchoEndpoint(*V6, RUN, 'local', lambda _: None)
        for sock in sockets:
            sock.close.assert_called_once()

    def test_bound_address_mismatch_closes_socket(self):
        sock = channel(V6[1], 51000, 6)
        with patch.object(echo.socket, 'socket', return_value=sock):
            with self.assertRaisesRegex(ValueError, 'unexpected_bound_endpoint'):
                echo.bind_high(V6[0])
        sock.close.assert_called_once()

    def test_peer_closes_after_bound_receipt_write_failure(self):
        endpoint = Mock()
        spec = dict(address=V6[0], peer_address=V6[1], run_id=RUN)
        with patch.object(echo, 'read_line', return_value=spec), patch.object(echo, 'EchoEndpoint', return_value=endpoint), patch.object(echo, 'emit', side_effect=BrokenPipeError):
            with self.assertRaises(BrokenPipeError):
                echo.peer_main()
        endpoint.close.assert_called_once()

    def test_pair_policy_runs_before_socket_creation(self):
        for pair in [(V4[0], V6[1]), (V6[0], V6[0]), ('::1', V6[1]), (str(ipaddress.IPv6Address((0xfe80 << 112) + 1)), V6[1]),
                     ('::ffff:c000:201', V6[1]), (V6[0] + '%en0', V6[1])]:
            with patch.object(echo, 'bind_high') as bind:
                with self.assertRaises(ValueError):
                    echo.EchoEndpoint(*pair, RUN, 'local', lambda _: None)
                bind.assert_not_called()

    def test_peer_boundary_uses_same_pair_policy(self):
        for family, pair in [(4, V4), (6, V6)]:
            self.assertEqual(echo.peer_config(dict(address=pair[0], peer_address=pair[1], run_id=RUN)), family)
        for spec in [dict(address=V6[0], peer_address=V4[1], run_id=RUN),
                     dict(address=V6[0], peer_address=V6[0], run_id=RUN),
                     dict(address=V6[0], peer_address=V6[1], run_id=RUN, extra=True), None]:
            with self.assertRaises(ValueError):
                echo.peer_config(spec)

    def test_config_boundary_accepts_both_families(self):
        with tempfile.TemporaryDirectory(prefix='rdx-echo-config-') as directory:
            path = Path(directory) / 'synthetic.json'
            for pair in [V4, V6]:
                value = dict(ssh_host='synthetic-peer', local_address=pair[0], remote_address=pair[1], remote_python='/usr/bin/python3')
                path.write_text(json.dumps(value))
                self.assertEqual(echo.config_read(path), value)
            for pair in [(V6[0], V4[1]), (V6[0], V6[0]), (V6[0], V6[1] + '%en0')]:
                path.write_text(json.dumps(dict(value, local_address=pair[0], remote_address=pair[1])))
                with self.assertRaises(ValueError):
                    echo.config_read(path)

    def test_real_disposable_loopback_socket_exchange_in_both_families(self):
        # Policy remains separately tested above; loopback exercises only socket framing.
        for family, address in [(4, '127.0.0.1'), (6, '::1')]:
            local = remote = None
            records = []
            with patch.object(echo, 'endpoint_pair_family', return_value=family), patch.object(
                    echo, 'endpoint_family', side_effect=lambda value: ipaddress.ip_address(value).version):
                try:
                    local = echo.EchoEndpoint(address, address, RUN, 'local', records.append)
                    remote = echo.EchoEndpoint(address, address, RUN, 'remote', records.append)
                    local.configure(remote.ports(), PHASE, True)
                    remote.configure(local.ports(), PHASE, True)
                    deadline = time.monotonic() + 2
                    expected = {(origin, channel) for origin in ('local', 'remote') for channel in ('target', 'control')}
                    observed = set()
                    while time.monotonic() < deadline and observed != expected:
                        local.tick()
                        remote.tick()
                        observed = {(row['origin'], row['channel']) for row in records if row['kind'] == 'reply'}
                        time.sleep(.005)
                    self.assertEqual(observed, expected)
                finally:
                    for endpoint in (local, remote):
                        if endpoint:
                            endpoint.close()
                            self.assertTrue(all(sock.fileno() == -1 for sock in endpoint.sockets.values()))


if __name__ == '__main__':
    unittest.main()
