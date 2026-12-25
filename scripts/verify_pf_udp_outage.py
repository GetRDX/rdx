#!/usr/bin/env python3
"""Two-Mac disposable UDP outage proof. Run from project .codex; evidence stays private."""
from dataclasses import asdict
import argparse
import hashlib
import json
import os
import re
from pathlib import Path
import select
import shlex
import signal
import socket
import subprocess
import sys
import time
import uuid

from pf_udp_lease import endpoint_family, endpoint_pair_family, high_port

LIMIT = 5 * 1024 * 1024
ROOT = Path(__file__).resolve().parent.parent


def emit(value):
    print(json.dumps(value, separators=(',', ':')), flush=True)


def socket_address(address, port, family):
    return (address, port) if family == 4 else (address, port, 0, 0)


def received_endpoint(value, family):
    if type(value) is not tuple or len(value) != (2 if family == 4 else 4):
        raise ValueError('invalid_received_endpoint')
    address, port = value[:2]
    if endpoint_family(address) != family:
        raise ValueError('invalid_received_family')
    high_port(port)
    if family == 6 and (type(value[2]) is not int or not 0 <= value[2] <= 0xffffffff
                        or type(value[3]) is not int or value[3] != 0):
        raise ValueError('invalid_received_scope')
    return address, port


def echo_ports(value):
    if type(value) is not dict or set(value) != {'target', 'control'}:
        raise ValueError('invalid_echo_ports')
    for port in value.values():
        high_port(port)
    if value['target'] == value['control']:
        raise ValueError('invalid_echo_ports')
    return dict(value)


def bind_high(address):
    family = endpoint_family(address)
    for _ in range(20):
        channel = socket.socket(socket.AF_INET if family == 4 else socket.AF_INET6, socket.SOCK_DGRAM)
        try:
            if family == 6:
                channel.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
            channel.bind(socket_address(address, 0, family))
            bound = channel.getsockname()
            if bound[1] != 49379 and 49152 <= bound[1] <= 65535:
                if received_endpoint(bound, family) != (address, bound[1]):
                    raise ValueError('unexpected_bound_endpoint')
                channel.setblocking(False)
                return channel
        except BaseException:
            channel.close()
            raise
        channel.close()
    raise RuntimeError('high_port_bind_failed')


class EchoEndpoint:
    def __init__(self, address, peer_address, run_id, origin, record):
        self.address, self.peer_address, self.run_id, self.origin, self.record = address, peer_address, run_id, origin, record
        self.family = endpoint_pair_family(address, peer_address)
        self.sockets = {}
        try:
            for name in ('target', 'control'):
                self.sockets[name] = bind_high(address)
            echo_ports(self.ports())
        except BaseException:
            self.close()
            raise
        self.peers = None
        self.phase = None
        self.enabled = False
        self.seq = 0
        self.sent = {}
        self.next_send = 0

    def configure(self, peers, phase, enabled):
        if type(enabled) is not bool or str(uuid.UUID(phase)) != phase:
            raise ValueError('invalid_echo_phase')
        self.peers, self.phase, self.enabled = echo_ports(peers), phase, enabled
        self.sent = {}
        while True:
            try:
                self.sockets['target'].recvfrom(2048)
            except BlockingIOError:
                break

    def ports(self):
        return {name: channel.getsockname()[1] for name, channel in self.sockets.items()}

    def tick(self):
        now = time.monotonic()
        if self.peers and now >= self.next_send:
            self.next_send = now + .1
            for name, channel in self.sockets.items():
                if name == 'target' and not self.enabled:
                    continue
                phase = self.phase if name == 'target' else self.run_id
                self.seq += 1
                packet = {'schema': 1, 'run': self.run_id, 'channel': name, 'phase': phase,
                          'origin': self.origin, 'seq': self.seq, 'kind': 'request'}
                channel.sendto(json.dumps(packet).encode(), socket_address(self.peer_address, self.peers[name], self.family))
                self.sent[(name, phase, self.seq)] = now
                self.record({'kind': 'sent', 'origin': self.origin, 'channel': name, 'phase': phase, 'seq': self.seq, 'monotonic': now})
        for name, channel in self.sockets.items():
            for _ in range(50):
                try:
                    data, source = channel.recvfrom(2048)
                except BlockingIOError:
                    break
                try:
                    endpoint = received_endpoint(source, self.family)
                except ValueError:
                    continue
                if not self.peers or endpoint != (self.peer_address, self.peers[name]) or (name == 'target' and not self.enabled):
                    continue
                try:
                    packet = json.loads(data)
                except (ValueError, UnicodeDecodeError):
                    continue
                phase = self.phase if name == 'target' else self.run_id
                if (not isinstance(packet, dict) or set(packet) != {'schema', 'run', 'channel', 'phase', 'origin', 'seq', 'kind'} or
                        packet['schema'] != 1 or packet['run'] != self.run_id or packet['channel'] != name or packet['phase'] != phase or
                        type(packet['seq']) is not int or packet['origin'] not in {'local', 'remote'}):
                    continue
                if packet['kind'] == 'request' and packet['origin'] != self.origin:
                    self.record({'kind': 'received_request', 'origin': self.origin, 'sender': packet['origin'],
                                 'channel': name, 'phase': phase, 'seq': packet['seq'], 'monotonic': time.monotonic()})
                    channel.sendto(json.dumps({**packet, 'kind': 'reply'}).encode(),
                                   socket_address(endpoint[0], endpoint[1], self.family))
                elif packet['kind'] == 'reply' and packet['origin'] == self.origin:
                    sent = self.sent.pop((name, phase, packet['seq']), None)
                    if sent is not None:
                        self.record({'kind': 'reply', 'origin': self.origin, 'channel': name, 'phase': phase,
                                     'seq': packet['seq'], 'sent_at': sent, 'monotonic': time.monotonic()})
        cutoff = now - 15
        self.sent = {key: sent for key, sent in self.sent.items() if sent > cutoff}

    def close(self):
        for channel in self.sockets.values():
            channel.close()


class JsonChild:
    def __init__(self, argv, record, cwd=None):
        self.child = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, cwd=cwd)
        self.record, self.buffer, self.errors, self.messages = record, bytearray(), bytearray(), []
        for stream in (self.child.stdout, self.child.stderr):
            os.set_blocking(stream.fileno(), False)

    def send(self, value):
        self.child.stdin.write(json.dumps(value).encode() + b'\n')
        self.child.stdin.flush()

    def poll(self):
        for stream, storage in [(self.child.stdout, self.buffer), (self.child.stderr, self.errors)]:
            while select.select([stream], [], [], 0)[0]:
                data = os.read(stream.fileno(), 16384)
                if not data:
                    break
                storage.extend(data)
                if len(storage) > 256 * 1024:
                    raise RuntimeError('child_output_limit')
        while b'\n' in self.buffer:
            line, _, rest = self.buffer.partition(b'\n')
            self.buffer[:] = rest
            value = json.loads(line)
            self.messages.append(value)
            self.record(value)
        return self.messages

    def close(self, timeout=3, terminate_timeout=2):
        try:
            self.child.stdin.close()
        except OSError:
            pass
        try:
            self.child.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            self.child.terminate()
            try:
                self.child.wait(timeout=terminate_timeout)
            except subprocess.TimeoutExpired:
                self.child.kill()
                self.child.wait(timeout=2)
        try:
            self.poll()
        finally:
            self.child.stdout.close()
            self.child.stderr.close()
        return self.child.returncode


def read_line(fd, timeout=5):
    data = bytearray()
    until = time.monotonic() + timeout
    while time.monotonic() < until:
        if not select.select([fd], [], [], .05)[0]:
            continue
        byte = os.read(fd, 1)
        if not byte:
            raise EOFError()
        if byte == b'\n':
            return json.loads(data)
        data.extend(byte)
        if len(data) > 4096:
            raise ValueError('input_limit')
    raise TimeoutError('input_timeout')


def peer_config(spec):
    if type(spec) is not dict or set(spec) != {'address', 'peer_address', 'run_id'}:
        raise ValueError('invalid_peer_config')
    family = endpoint_pair_family(spec['address'], spec['peer_address'])
    if type(spec['run_id']) is not str or str(uuid.UUID(spec['run_id'])) != spec['run_id']:
        raise ValueError('invalid_run_id')
    return family


def peer_main():
    spec = read_line(sys.stdin.fileno())
    family = peer_config(spec)
    peer = EchoEndpoint(spec['address'], spec['peer_address'], spec['run_id'], 'remote', emit)
    try:
        emit({'kind': 'bound', 'run': spec['run_id'], 'pid': os.getpid(), 'ports': peer.ports(),
              'address': spec['address'], 'address_family': family})
        until = time.monotonic() + 90
        while time.monotonic() < until:
            peer.tick()
            if select.select([sys.stdin], [], [], .01)[0]:
                try:
                    request = read_line(sys.stdin.fileno())
                except EOFError:
                    break
                if set(request) == {'op', 'nonce'} and request['op'] == 'ping':
                    emit({'kind': 'pong', 'nonce': request['nonce']})
                elif set(request) == {'op', 'ports', 'phase', 'enabled'} and request['op'] == 'configure':
                    peer.configure(request['ports'], request['phase'], request['enabled'])
                    emit({'kind': 'configured', 'phase': request['phase'], 'enabled': request['enabled']})
                elif request == {'op': 'stop'}:
                    break
                else:
                    raise ValueError('invalid_peer_operation')
    finally:
        peer.close()
        emit({'kind': 'peer_closed', 'run': spec['run_id']})


def coordinator_main():
    from pf_udp_lease import LeaseRequest, PacketOutage
    request = LeaseRequest.parse(read_line(sys.stdin.fileno()))
    outage = PacketOutage(request)
    emit({'kind': 'lease_started', 'lease_id': outage.request.lease_id, 'coordinator_pid': os.getpid()})
    forwarded = 0
    try:
        until = time.monotonic() + 40
        while time.monotonic() < until:
            receipts = outage.poll()
            for receipt in receipts[forwarded:]:
                emit({'kind': 'lease_receipt', 'receipt': receipt})
            forwarded = len(receipts)
            if receipts and receipts[-1]['phase'] == 'CLOSED':
                outage.child.wait(timeout=3)
                return
            if outage.child.poll() is not None:
                raise RuntimeError('lease_exited_without_closed_receipt')
            if select.select([sys.stdin], [], [], .025)[0]:
                try:
                    value = read_line(sys.stdin.fileno())
                except EOFError:
                    value = {'op': 'cancel'}
                if value != {'op': 'cancel'}:
                    raise ValueError('invalid_coordinator_operation')
                outage.close()
        raise TimeoutError('coordinator_deadline')
    finally:
        outage.close()
        try:
            outage.child.stdin.close()
        except OSError:
            pass
        outage.child.wait(timeout=25)


def config_read(path):
    value = json.loads(path.read_text())
    if type(value) is not dict or set(value) != {'ssh_host', 'local_address', 'remote_address', 'remote_python'}:
        raise ValueError('invalid_config_fields')
    if not isinstance(value['ssh_host'], str) or not re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9_.-]*', value['ssh_host']):
        raise ValueError('invalid_ssh_alias')
    endpoint_pair_family(value['local_address'], value['remote_address'])
    if type(value['remote_python']) is not str or not Path(value['remote_python']).is_absolute() or any(character in value['remote_python'] for character in '\n\r\0'):
        raise ValueError('invalid_remote_python')
    return value


def max_gap(events, start, end):
    times = sorted(event['observed_at'] for event in events if start <= event['observed_at'] <= end)
    return max(b - a for a, b in zip([start, *times], [*times, end]))


def persist_report(report, path, cleaning):
    try:
        payload = json.dumps(report, indent=2).encode()
        if len(payload) > LIMIT:
            raise RuntimeError('evidence_limit')
        path.write_bytes(payload)
    except Exception as error:
        report['evidence_failed'] = str(error)
        report['passed'] = False
        if not cleaning:
            raise


def verify(config_path, mode):
    from pf_udp_lease import LeaseRequest, UdpTuple, run_command
    if Path.cwd().resolve() != ROOT / '.codex':
        raise RuntimeError('run_from_project_codex')
    os.umask(0o077)
    config = config_read(config_path)
    run_id = str(uuid.uuid4())
    evidence = ROOT / '.codex/evidence' / ('pf-udp-' + uuid.uuid4().hex)
    evidence.mkdir(parents=True, mode=0o700)
    report = {'schema': 1, 'scope': 'disposable_exact_udp_pf_outage', 'passed': False, 'run_id': run_id,
              'address_family': endpoint_pair_family(config['local_address'], config['remote_address']),
              'config': config, 'config_sha256': hashlib.sha256(config_path.read_bytes()).hexdigest(),
              'artifacts_sha256': {name: hashlib.sha256((ROOT / 'scripts' / name).read_bytes()).hexdigest()
                                   for name in ('pf_udp_lease.py', 'verify_pf_udp_outage.py')},
              'events': [], 'commands': [], 'trials': [], 'cleanup': {},
              'limitations': ['No RDX media recovery proof.', 'PF has no kernel TTL; a stalled kernel or killed lease can defeat cleanup.',
                              'Unknown PF state or rule formatting refuses the lease. No state flush or global rule change is allowed.']}
    cleaning = False
    def save():
        persist_report(report, evidence / 'report.json', cleaning)
    def record(value):
        report['events'].append({'observed_at': time.monotonic(), **value})
        save()
    def command(argv, timeout=10):
        result = run_command(argv, timeout)
        report['commands'].append(result)
        save()
        if result.get('error') or result['exit'] != 0:
            raise RuntimeError('command_failed')
        return result['stdout']
    ssh_options = ['-o', 'BatchMode=yes', '-o', 'ConnectTimeout=8', '-o', 'StrictHostKeyChecking=yes', '-o', 'ServerAliveInterval=2', '-o', 'ServerAliveCountMax=2']
    def ssh(argv):
        return ['/usr/bin/ssh', *ssh_options, config['ssh_host'], shlex.join(argv)]
    peer = coordinator = endpoint = None
    pending_pings = set()
    next_ping = 0
    overall = time.monotonic() + 85
    def pump(seconds=.02):
        nonlocal next_ping
        until = time.monotonic() + seconds
        while time.monotonic() < until:
            if time.monotonic() >= overall:
                raise TimeoutError('verifier_deadline')
            endpoint.tick()
            peer.poll()
            if coordinator:
                coordinator.poll()
            if time.monotonic() >= next_ping:
                nonce = str(uuid.uuid4())
                pending_pings.add(nonce)
                peer.send({'op': 'ping', 'nonce': nonce})
                next_ping = time.monotonic() + .25
            time.sleep(.005)
    def wait(predicate, timeout=8):
        until = time.monotonic() + timeout
        while time.monotonic() < until:
            value = predicate()
            if value:
                return value
            pump()
        raise TimeoutError('probe_observation_deadline')
    def configure(enabled):
        phase = str(uuid.uuid4())
        offset = len(peer.messages)
        endpoint.configure(peer_ports, phase, enabled)
        peer.send({'op': 'configure', 'ports': endpoint.ports(), 'phase': phase, 'enabled': enabled})
        wait(lambda: any(value.get('kind') == 'configured' and value.get('phase') == phase and value.get('enabled') is enabled for value in peer.messages[offset:]))
        return phase
    def replies(phase, origin):
        return [event for event in report['events'] if event.get('kind') == 'reply' and event.get('channel') == 'target' and event.get('phase') == phase and event.get('origin') == origin]
    def snapshot_lease(lease_id):
        return json.loads(command(['/usr/bin/sudo', '-n', sys.executable, str(ROOT / 'scripts/pf_udp_lease.py'), '_read', lease_id], 3))
    def await_lease_closed(lease_id):
        until = time.monotonic() + 25
        while time.monotonic() < until:
            value = snapshot_lease(lease_id)
            receipts = value.get('receipts') or []
            if receipts and receipts[-1].get('phase') == 'CLOSED' and value.get('observation', {}).get('owner_pid_present') is False:
                return value
            pump(.1)
        raise TimeoutError('lease_owner_not_terminal')
    try:
        endpoint = EchoEndpoint(config['local_address'], config['remote_address'], run_id, 'local', record)
        remote_dir = command(ssh(['/usr/bin/mktemp', '-d', '/tmp/rdx-outage-echo.XXXXXXXX'])).strip()
        if not re.fullmatch(r'/tmp/rdx-outage-echo\.[A-Za-z0-9]+', remote_dir):
            raise RuntimeError('invalid_remote_scratch')
        report['remote_scratch'] = remote_dir
        remote_script = remote_dir + '/verify_pf_udp_outage.py'
        for name in ('verify_pf_udp_outage.py', 'pf_udp_lease.py'):
            remote_file = remote_dir + '/' + name
            command(['/usr/bin/scp', *ssh_options, str(ROOT / 'scripts' / name), config['ssh_host'] + ':' + remote_file])
            remote_hash = command(ssh(['/usr/bin/shasum', '-a', '256', remote_file])).split()[0]
            if remote_hash != report['artifacts_sha256'][name]:
                raise RuntimeError('remote_script_hash_mismatch')
        def remote_record(value):
            if value.get('kind') == 'pong':
                if value.get('nonce') not in pending_pings:
                    raise RuntimeError('unrecognized_ssh_nonce')
                pending_pings.remove(value['nonce'])
            record(value)
        peer = JsonChild(ssh([config['remote_python'], '-u', remote_script, '_peer']), remote_record)
        peer.send({'address': config['remote_address'], 'peer_address': config['local_address'], 'run_id': run_id})
        bound = wait(lambda: next((value for value in peer.messages if value.get('kind') == 'bound'), None))
        if (set(bound) != {'kind', 'run', 'address', 'address_family', 'pid', 'ports'}
                or bound['run'] != run_id or bound['address'] != config['remote_address']
                or type(bound['address_family']) is not int or bound['address_family'] != endpoint.family
                or type(bound['pid']) is not int or bound['pid'] <= 0):
            raise RuntimeError('invalid_remote_bind_ack')
        peer_ports = echo_ports(bound['ports'])
        report['socket_ownership'] = {'local': {'pid': os.getpid(), 'address': config['local_address'], 'address_family': endpoint.family, 'ports': endpoint.ports()}, 'remote': bound}
        target = UdpTuple(config['local_address'], endpoint.ports()['target'], config['remote_address'], peer_ports['target'])
        for trial_mode in (['deadline', 'parent-loss'] if mode == 'both' else [mode]):
            trial = {'mode': trial_mode, 'target': asdict(target)}
            report['trials'].append(trial)
            phase = configure(True)
            wait(lambda: all(len(replies(phase, origin)) >= 5 for origin in ('local', 'remote')), 6)
            trial['baseline_phase'] = phase
            configure(False)
            pump(.3)
            if overall - time.monotonic() < 45:
                raise RuntimeError('insufficient_probe_cleanup_budget')
            request = LeaseRequest(1, str(uuid.uuid4()), target)
            trial['lease_request'] = asdict(request)
            save()
            coordinator = JsonChild([sys.executable, '-u', str(Path(__file__).resolve()), '_coordinator'], record)
            trial['lease_id'] = request.lease_id
            save()
            coordinator.send(asdict(request))
            started = wait(lambda: next((value for value in coordinator.messages if value.get('kind') == 'lease_started'), None), 5)
            if started['lease_id'] != request.lease_id:
                raise RuntimeError('coordinator_lease_identity_mismatch')
            active = wait(lambda: next((value['receipt'] for value in coordinator.messages if value.get('kind') == 'lease_receipt' and value['receipt'].get('phase') == 'ACTIVE'), None), 25)
            lease_id = started['lease_id']
            trial['lease_id'], trial['active'] = lease_id, active
            if not re.fullmatch(r'com\.apple/rdx-outage-[0-9a-f]{32}', active['anchor']):
                raise RuntimeError('invalid_owned_anchor_receipt')
            phase = configure(True)
            trial['outage_phase'] = phase
            pump(8 if trial_mode == 'deadline' else .75)
            configure(False)
            trial['target_pause_acknowledged_at'] = time.monotonic()
            if trial['target_pause_acknowledged_at'] >= active['deadline']:
                raise RuntimeError('target_phase_not_drained_before_release')
            if trial_mode == 'parent-loss':
                coordinator.child.kill()
                coordinator.child.wait(timeout=2)
                trial['coordinator_killed'] = {'pid': coordinator.child.pid, 'exit': coordinator.child.returncode, 'observed_at': time.monotonic()}
                closed_report = await_lease_closed(lease_id)
            else:
                wait(lambda: any(value.get('kind') == 'lease_receipt' and value['receipt'].get('phase') == 'CLOSED' for value in coordinator.messages), 18)
                closed_report = await_lease_closed(lease_id)
            trial['lease_report'] = closed_report
            closed = closed_report['receipts'][-1]
            release = next(value for value in closed_report['receipts'] if value['phase'] == 'RELEASING')
            start, end = active['monotonic'], release['monotonic']
            trial['active_seconds'] = end - start
            trial['target_activity'] = {}
            for origin in ('local', 'remote'):
                events = [event for event in report['events'] if event.get('channel') == 'target' and event.get('origin') == origin and event.get('phase') == phase]
                trial['target_activity'][origin] = {kind: sum(event.get('kind') == kind for event in events) for kind in ('sent', 'reply', 'received_request')}
            trial['control_max_gap'] = {origin: max_gap([event for event in report['events'] if event.get('kind') == 'reply' and event.get('channel') == 'control' and event.get('origin') == origin], start, end) for origin in ('local', 'remote')}
            trial['ssh_max_gap'] = max_gap([event for event in report['events'] if event.get('kind') == 'pong'], start, end)
            trial['isolation_sample_counts'] = {origin: sum(event.get('kind') == 'reply' and event.get('channel') == 'control' and
                event.get('origin') == origin and start <= event['observed_at'] <= end for event in report['events']) for origin in ('local', 'remote')}
            trial['isolation_sample_counts']['ssh'] = sum(event.get('kind') == 'pong' and start <= event['observed_at'] <= end for event in report['events'])
            configure(False)
            if closed.get('phase') != 'CLOSED' or closed.get('cleanup') != 'confirmed_empty':
                raise RuntimeError('lease_cleanup_unconfirmed')
            restored = configure(True)
            wait(lambda: all(len(replies(restored, origin)) >= 5 for origin in ('local', 'remote')), 6)
            trial['restored_phase'] = restored
            counts, initial_counts = closed_report.get('packets', {}), closed_report.get('initial_packets', {})
            trial['passed'] = (closed.get('cause') == ('deadline' if trial_mode == 'deadline' else 'owner_eof') and
                (trial_mode != 'deadline' or trial['active_seconds'] >= 10) and
                all(counts.get(label, 0) > initial_counts.get(label, 0) for label in ('rdx-outage-out', 'rdx-outage-in')) and
                all(value['sent'] >= (20 if trial_mode == 'deadline' else 1) and value['reply'] == 0 and value['received_request'] == 0 for value in trial['target_activity'].values()) and
                all(count > 0 for count in trial['isolation_sample_counts'].values()) and max(trial['control_max_gap'].values()) <= 1 and trial['ssh_max_gap'] <= 1 and
                closed_report.get('unrelated_unchanged') is True and not closed_report.get('errors') and not closed_report.get('evidence_failed'))
            trial['coordinator_exit'] = coordinator.close(timeout=30, terminate_timeout=5)
            trial['passed'] = trial['passed'] and trial['coordinator_exit'] == (0 if trial_mode == 'deadline' else -signal.SIGKILL)
            coordinator = None
            save()
            if not trial['passed']:
                raise RuntimeError('outage_or_isolation_proof_failed')
        report['proof_complete'] = True
    except Exception as error:
        report['error'] = str(error)
    finally:
        cleaning = True
        if coordinator:
            try:
                if coordinator.child.poll() is None:
                    try:
                        coordinator.send({'op': 'cancel'})
                    except BrokenPipeError:
                        pass
                report['cleanup']['coordinator_exit'] = coordinator.close(timeout=30, terminate_timeout=5)
                if coordinator.errors:
                    report['cleanup']['coordinator_stderr'] = coordinator.errors.decode(errors='replace')
            except Exception as error:
                report['cleanup']['coordinator_error'] = str(error)
        for trial in report['trials']:
            if trial.get('lease_id'):
                try:
                    until = time.monotonic() + 30
                    while True:
                        final = snapshot_lease(trial['lease_id'])
                        trial['final_lease_report'] = final
                        receipts = final.get('receipts') or []
                        if receipts and receipts[-1].get('phase') == 'CLOSED' and final.get('observation', {}).get('owner_pid_present') is False:
                            break
                        if time.monotonic() >= until:
                            raise RuntimeError('lease_did_not_close')
                        if endpoint and peer and peer.child.poll() is None:
                            endpoint.tick()
                            peer.poll()
                        time.sleep(.1)
                    accepted_cleanup = {'confirmed_empty'} if trial.get('active') else {'confirmed_empty', 'not_applied'}
                    if final.get('cleanup') not in accepted_cleanup:
                        raise RuntimeError('lease_not_confirmed_empty')
                except Exception as error:
                    trial['lease_error'] = str(error)
                    errors = report['cleanup'].setdefault('lease_errors', [])
                    errors.append({'mode': trial.get('mode'), 'lease_id': trial['lease_id'], 'error': str(error)})
                    report['cleanup']['lease_error'] = '; '.join(item['error'] for item in errors)
        if peer:
            try:
                if peer.child.poll() is None:
                    peer.send({'op': 'stop'})
                report['cleanup']['peer_exit'] = peer.close()
                report['cleanup']['peer_closed'] = any(value.get('kind') == 'peer_closed' and value.get('run') == run_id for value in peer.messages)
                if peer.errors:
                    report['cleanup']['peer_stderr'] = peer.errors.decode(errors='replace')
            except Exception as error:
                report['cleanup']['peer_error'] = str(error)
        if endpoint:
            endpoint.close()
            report['cleanup']['local_sockets_closed'] = True
        report['passed'] = bool(report.get('proof_complete') and not report.get('evidence_failed') and report['cleanup'].get('peer_exit') == 0 and report['cleanup'].get('peer_closed') and report['cleanup'].get('local_sockets_closed') and not any(key.endswith(('_error', '_errors')) for key in report['cleanup']))
        save()
        emit({'passed': report['passed'], 'evidence': str(evidence), 'error': report.get('error')})
    return report


if __name__ == '__main__':
    import re
    if sys.argv[1:] == ['_peer']:
        peer_main()
    elif sys.argv[1:] == ['_coordinator']:
        coordinator_main()
    else:
        parser = argparse.ArgumentParser(description=__doc__)
        parser.add_argument('--config', type=Path, required=True)
        parser.add_argument('--mode', choices=['both', 'deadline', 'parent-loss'], default='both')
        args = parser.parse_args()
        sys.exit(0 if verify(args.config.resolve(), args.mode)['passed'] else 1)
