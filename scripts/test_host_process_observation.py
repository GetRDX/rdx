#!/usr/bin/env python3
"""Focused ownership checks plus a disposable Darwin peer-credential fixture."""
import json
import os
from pathlib import Path
import socket
import plistlib
import struct
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import Mock, patch

import host_process_observation as host

INSTANCE = 'a' * 64
OWNER = dict(pid=812, ppid=1, uid=501, started='Wed Sep  9 10:00:00 2026',
             executable='/Applications/Example.app/Contents/MacOS/Example', instance=INSTANCE)
PIN = {key: value for key, value in OWNER.items() if key != 'instance'}
STATE = {'schema_version': 4, 'kind': 'host_state', 'instance': INSTANCE, 'snapshot': {}}


class HostObservationTests(unittest.TestCase):
    def setUp(self):
        self.patches = [patch.object(host.sys, 'platform', 'darwin'),
                        patch.object(host.os, 'geteuid', return_value=501),
                        patch.object(host.os, 'getuid', return_value=501),
                        patch.object(host, 'installed_executable', return_value=OWNER['executable']),
                        patch.object(host, 'process_identity', return_value=PIN)]
        for item in self.patches:
            item.start()
            self.addCleanup(item.stop)

    def inspect(self, value=None, raw=None, endpoint=None):
        encoded = raw if raw is not None else json.dumps(STATE if value is None else value).encode()
        fake = Mock()
        fake.__enter__ = Mock(return_value=fake)
        fake.__exit__ = Mock(return_value=False)
        with patch.object(host.socket, 'socket', return_value=fake), \
                patch.object(host, 'peer_pid', return_value=812) as peer, \
                patch.object(host, 'endpoint_identity', side_effect=endpoint or [(), ()]), \
                patch.object(host, 'receive_exact', side_effect=[struct.pack('>I', len(encoded)), encoded]):
            result = host.inspect_host_process(INSTANCE)
            peer.assert_called_once_with(fake)
            self.assertEqual(fake.sendall.call_args.args[0], struct.pack('>I', 37) + b'{"schema_version":4,"kind":"inspect"}')
            return result

    def test_inspect_returns_only_pinned_identity(self):
        self.assertEqual(self.inspect(), OWNER)

    def test_instance_mismatch_and_invalid_state(self):
        for state in [{**STATE, 'instance': 'b' * 64}, {**STATE, 'schema_version': True},
                      {**STATE, 'schema_version': 2}, {**STATE, 'schema_version': 3}, {**STATE, 'schema_version': 4.0},
                      {**STATE, 'snapshot': []}, {**STATE, 'extra': 1}]:
            with self.subTest(state=state), self.assertRaises(RuntimeError):
                self.inspect(state)

    def test_duplicate_nested_fields_rejected(self):
        raw = json.dumps(STATE).replace('"snapshot": {}', '"snapshot": {"x":1,"x":2}').encode()
        with self.assertRaisesRegex(RuntimeError, '^duplicate_host_control_field$'):
            self.inspect(raw=raw)

    def test_non_json_and_nonfinite_rejected(self):
        for raw in [b'not json', b'NaN']:
            with self.subTest(raw=raw), self.assertRaises(RuntimeError):
                self.inspect(raw=raw)

    def test_changed_endpoint_and_process_rejected(self):
        with self.assertRaisesRegex(RuntimeError, '^host_control_endpoint_changed$'):
            self.inspect(endpoint=[(1,), (2,)])
        host.process_identity.side_effect = [PIN, {**PIN, 'started': 'changed'}]
        with self.assertRaisesRegex(RuntimeError, '^host_process_changed$'):
            self.inspect()

    def test_owner_replacement_still_rejects_after_one_shot_reply(self):
        for field, value in [('pid', 813), ('ppid', 2), ('started', 'changed'),
                             ('executable', '/Applications/Other'), ('uid', 502)]:
            host.process_identity.side_effect = [PIN, {**PIN, field: value}]
            with self.subTest(field=field), self.assertRaisesRegex(RuntimeError, '^host_process_changed$'):
                self.inspect()

    def test_root_and_bad_timeout_or_instance_rejected(self):
        for timeout in [True, 0, -1, 3.1, float('nan')]:
            with self.subTest(timeout=timeout), self.assertRaises(RuntimeError):
                host.inspect_host_process(INSTANCE, timeout)
        with patch.object(host.os, 'geteuid', return_value=0), self.assertRaisesRegex(RuntimeError, 'requires_user'):
            host.inspect_host_process(INSTANCE)
        for instance in ['a' * 63, 'A' * 64, None]:
            with self.subTest(instance=instance), self.assertRaisesRegex(RuntimeError, 'invalid_host_instance'):
                host.inspect_host_process(instance)

    def test_invalid_frame_lengths_are_rejected_before_body_read(self):
        fake = Mock()
        fake.__enter__ = Mock(return_value=fake)
        fake.__exit__ = Mock(return_value=False)
        for length in [0, 16385, 2**32 - 1]:
            with self.subTest(length=length), patch.object(host.socket, 'socket', return_value=fake), \
                    patch.object(host, 'peer_pid', return_value=812), \
                    patch.object(host, 'endpoint_identity', return_value=()), \
                    patch.object(host, 'receive_exact', return_value=struct.pack('>I', length)) as receive, \
                    self.assertRaisesRegex(RuntimeError, 'invalid_host_control_frame'):
                host.inspect_host_process(INSTANCE)
            self.assertEqual(receive.call_count, 1)

    def test_peer_pid_requires_native_length_and_positive_value(self):
        libc = Mock()
        def credentials(fd, uid, gid):
            uid._obj.value = 501
            return 0
        libc.getpeereid.side_effect = credentials
        fake = Mock()
        with patch.object(host.ctypes, 'CDLL', return_value=libc):
            for raw in [b'', b'12345678', struct.pack('@i', 0), struct.pack('@i', -1)]:
                fake.getsockopt.return_value = raw
                with self.subTest(raw=raw), self.assertRaisesRegex(RuntimeError, 'invalid_host_peer_pid'):
                    host.peer_pid(fake)
            fake.getsockopt.return_value = struct.pack('@i', 812)
            self.assertEqual(host.peer_pid(fake), 812)
            fake.getsockopt.assert_called_with(0, 2, 4)

    def test_peer_credentials_fail_closed(self):
        libc, fake = Mock(), Mock()
        with patch.object(host.ctypes, 'CDLL', return_value=libc):
            libc.getpeereid.return_value = -1
            with self.assertRaisesRegex(RuntimeError, 'credentials_unavailable'):
                host.peer_pid(fake)
            libc.getpeereid.return_value = 0
            with self.assertRaisesRegex(RuntimeError, 'uid_mismatch'):
                host.peer_pid(fake)


class BoundaryTests(unittest.TestCase):
    def test_endpoint_modes_and_no_symlinks(self):
        with tempfile.TemporaryDirectory(prefix='rdx-peer-test-') as directory:
            path = Path(directory) / 'host.sock'
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as server:
                server.bind(str(path))
                os.chmod(path, 0o600)
                self.assertEqual(host.endpoint_identity(path), host.endpoint_identity(path))
                alias = Path(directory) / 'alias'
                alias.symlink_to(path)
                with self.assertRaisesRegex(RuntimeError, 'unsafe_host_endpoint'):
                    host.endpoint_identity(alias)
                os.chmod(path, 0o666)
                with self.assertRaisesRegex(RuntimeError, 'unsafe_host_endpoint'):
                    host.endpoint_identity(path)

    def test_bundle_executable_is_bounded_canonical_and_safe(self):
        with tempfile.TemporaryDirectory(prefix='rdx-bundle-test-') as directory:
            home = Path(directory).resolve()
            contents = home / 'Applications/RDX Host Development.app/Contents'
            (contents / 'MacOS').mkdir(parents=True)
            binary = contents / 'MacOS/Example'
            binary.write_bytes(b'fixture')
            plist = contents / 'Info.plist'
            plist.write_bytes(plistlib.dumps({'CFBundleExecutable': 'Example'}))
            with patch.object(host.Path, 'home', return_value=home):
                self.assertEqual(host.installed_executable(), str(binary))
                for name in ['..', '../Example', 'Example/Other', 'Example\n']:
                    plist.write_bytes(plistlib.dumps({'CFBundleExecutable': name}))
                    with self.subTest(name=name), self.assertRaisesRegex(RuntimeError, 'invalid_host_bundle_executable'):
                        host.installed_executable()
                plist.write_bytes(b'x' * 65537)
                with self.assertRaisesRegex(RuntimeError, 'invalid_host_bundle_plist'):
                    host.installed_executable()

    def test_receive_fragmented_frames_and_closed_socket(self):
        fake = Mock()
        fake.recv.side_effect = [b'a', b'bc']
        self.assertEqual(host.receive_exact(fake, 3, time.monotonic() + 1), b'abc')
        fake.recv.side_effect = [b'']
        with self.assertRaisesRegex(RuntimeError, 'host_control_closed'):
            host.receive_exact(fake, 3, time.monotonic() + 1)

    def test_ps_metadata_uses_only_requested_pid(self):
        output = ' 812 1 501 Wed Sep  9 10:00:00 2026 S /Applications/Example.app/Contents/MacOS/Example\n'
        with patch.object(host, 'command', return_value=(0, output)) as command, \
                patch.object(host.os, 'geteuid', return_value=501):
            self.assertEqual(host.process_identity(812, OWNER['executable'], time.monotonic() + 1), PIN)
            self.assertEqual(command.call_args.args[0][2:4], ['-p', '812'])
        for bad in [output + output, output.replace('501', '502'), output.replace(' S ', ' Z '),
                    output.replace('/Applications/Example', '/Applications/Other')]:
            with self.subTest(bad=bad), patch.object(host, 'command', return_value=(0, bad)), \
                    patch.object(host.os, 'geteuid', return_value=501), self.assertRaises(RuntimeError):
                host.process_identity(812, OWNER['executable'], time.monotonic() + 1)

    def test_command_timeout_and_output_limit_reap_child(self):
        with self.assertRaises(RuntimeError):
            host.command([sys.executable, '-c', 'import time; time.sleep(10)'], time.monotonic() + 0.1, 1024)
        with self.assertRaisesRegex(RuntimeError, 'output_limit'):
            host.command([sys.executable, '-c', 'print("x" * 10000)'], time.monotonic() + 2, 1024)

    def test_command_hanging_reap_has_bounded_cleanup_and_closes_pipes(self):
        child = Mock()
        child.poll.return_value = None
        child.wait.side_effect = subprocess.TimeoutExpired('fixture', 0.1)
        selector = Mock()
        selector.__enter__ = Mock(return_value=selector)
        selector.__exit__ = Mock(return_value=False)
        selector.get_map.return_value = {}
        started = time.monotonic()
        with patch.object(host.subprocess, 'Popen', return_value=child), \
                patch.object(host.selectors, 'DefaultSelector', return_value=selector), \
                self.assertRaisesRegex(RuntimeError, '^host_command_cleanup_uncertain$'):
            host.command(['fixture'], started + 0.1, 1024)
        self.assertLess(time.monotonic() - started, 0.5)
        self.assertEqual(child.wait.call_count, 2)
        for call in child.wait.call_args_list:
            self.assertGreaterEqual(call.kwargs['timeout'], 0)
            self.assertLessEqual(call.kwargs['timeout'], 1)
        child.kill.assert_called_once_with()
        child.stdout.close.assert_called_once_with()
        child.stderr.close.assert_called_once_with()

    def test_command_preserves_original_error_after_successful_reap(self):
        child = Mock()
        child.poll.return_value = None
        child.wait.return_value = -9
        selector = Mock()
        selector.__enter__ = Mock(side_effect=RuntimeError('fixture_failure'))
        selector.__exit__ = Mock(return_value=False)
        with patch.object(host.subprocess, 'Popen', return_value=child), \
                patch.object(host.selectors, 'DefaultSelector', return_value=selector), \
                self.assertRaisesRegex(RuntimeError, '^fixture_failure$'):
            host.command(['fixture'], time.monotonic() + 1, 1024)
        self.assertLessEqual(child.wait.call_args.kwargs['timeout'], 1)
        child.stdout.close.assert_called_once_with()
        child.stderr.close.assert_called_once_with()

    @unittest.skipUnless(sys.platform == 'darwin' and os.geteuid() != 0, 'requires same-user Darwin Unix sockets')
    def test_real_unix_server_peer_pid_uid_and_inspect_frame(self):
        script = '''import json, os, select, socket, struct, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.bind(sys.argv[1]); os.chmod(sys.argv[1], 0o600); s.listen(1); s.settimeout(3)
print('ready', flush=True)
c, _ = s.accept()
c.settimeout(3)
def exact(n):
 b = b''
 while len(b) < n:
  p = c.recv(n-len(b))
  if not p: raise RuntimeError('closed')
  b += p
 return b
n = struct.unpack('>I', exact(4))[0]
assert json.loads(exact(n)) == {'schema_version':4,'kind':'inspect'}
b = json.dumps({'schema_version':4,'kind':'host_state','instance':'a'*64,'snapshot':{}}).encode()
c.sendall(struct.pack('>I',len(b))+b)
c.close()
print('reply_closed', flush=True)
assert select.select([sys.stdin], [], [], 8)[0]
assert sys.stdin.readline() == 'finish\\n'
s.close()
'''
        with tempfile.TemporaryDirectory(prefix='rdx-peer-test-', dir='/tmp') as directory:
            path = Path(directory) / 'host.sock'
            with subprocess.Popen([sys.executable, '-c', script, str(path)], stdout=subprocess.PIPE,
                                  stderr=subprocess.PIPE, stdin=subprocess.PIPE, text=True) as child:
                try:
                    import select
                    self.assertTrue(select.select([child.stdout], [], [], 3)[0])
                    self.assertEqual(child.stdout.readline(), 'ready\n')
                    result = subprocess.run(['/bin/ps', '-ww', '-p', str(child.pid), '-o', 'comm='],
                                            capture_output=True, text=True, timeout=2, check=True)
                    executable = result.stdout.rstrip('\n')
                    receive = host.receive_exact
                    def receive_after_server_close(sock, size, deadline):
                        value = receive(sock, size, deadline)
                        if size != 4:
                            self.assertTrue(select.select([child.stdout], [], [], host.remaining(deadline))[0])
                            self.assertEqual(child.stdout.readline(), 'reply_closed\n')
                            self.assertIsNone(child.poll())
                        return value
                    with patch.object(host, 'control_path', return_value=path), \
                            patch.object(host, 'installed_executable', return_value=executable), \
                            patch.object(host, 'receive_exact', side_effect=receive_after_server_close):
                        owner = host.inspect_host_process(INSTANCE)
                    self.assertEqual(owner['pid'], child.pid)
                    self.assertEqual(owner['ppid'], os.getpid())
                    self.assertEqual(owner['uid'], os.geteuid())
                    self.assertEqual(owner['instance'], INSTANCE)
                    child.stdin.write('finish\n')
                    child.stdin.flush()
                    self.assertEqual(child.wait(timeout=2), 0)
                finally:
                    if child.poll() is None:
                        child.kill()
                        child.wait(timeout=2)


if __name__ == '__main__':
    unittest.main()
