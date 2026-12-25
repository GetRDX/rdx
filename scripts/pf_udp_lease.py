#!/usr/bin/env python3
"""Fixed ten-second, exact UDP tuple PF lease. No global PF mutation API."""
from dataclasses import asdict, dataclass
import errno
import hashlib
import ipaddress
import json
import os
from pathlib import Path
import re
import select
import selectors
import signal
import stat
import subprocess
import sys
import time
import uuid

COMMAND_LIMIT = 256 * 1024
EVIDENCE_LIMIT = 5 * 1024 * 1024
INPUT_LIMIT = 4096
PFCTL = '/sbin/pfctl'


def endpoint_family(value):
    if type(value) is not str or '%' in value:
        raise ValueError('invalid_endpoint')
    address = ipaddress.ip_address(value)
    if (str(address) != value or address.is_multicast or address.is_loopback
            or address.is_unspecified or address.is_link_local
            or getattr(address, 'ipv4_mapped', None) is not None
            or address.version == 4 and int(address) == 0xffffffff):
        raise ValueError('invalid_endpoint')
    return address.version


def endpoint_pair_family(local, remote):
    family = endpoint_family(local)
    if endpoint_family(remote) != family:
        raise ValueError('mixed_endpoint_families')
    if local == remote:
        raise ValueError('equal_endpoints')
    return family


def high_port(value):
    if type(value) is not int or not 49152 <= value <= 65535 or value in {22, 41641, 49379}:
        raise ValueError('invalid_high_port')
    return value


@dataclass(frozen=True)
class UdpTuple:
    local: str
    local_port: int
    remote: str
    remote_port: int

    def __post_init__(self):
        endpoint_pair_family(self.local, self.remote)
        high_port(self.local_port)
        high_port(self.remote_port)

    @property
    def family(self):
        return endpoint_pair_family(self.local, self.remote)


@dataclass(frozen=True)
class LeaseRequest:
    schema: int
    lease_id: str
    target: UdpTuple
    duration_ms: int = 10000

    def __post_init__(self):
        if type(self.schema) is not int or self.schema != 1 or type(self.duration_ms) is not int or self.duration_ms != 10000:
            raise ValueError('invalid_fixed_lease')
        if str(uuid.UUID(self.lease_id)) != self.lease_id:
            raise ValueError('invalid_lease_id')

    @classmethod
    def parse(cls, value):
        if not isinstance(value, dict) or set(value) != {'schema', 'lease_id', 'target', 'duration_ms'}:
            raise ValueError('invalid_lease_request')
        target = value['target']
        if not isinstance(target, dict) or set(target) != {'local', 'local_port', 'remote', 'remote_port'}:
            raise ValueError('invalid_tuple')
        return cls(value['schema'], value['lease_id'], UdpTuple(**target), value['duration_ms'])


def rules(target):
    family = 'inet' if target.family == 4 else 'inet6'
    return (f'block drop out quick {family} proto udp from {target.local} port = {target.local_port} to {target.remote} port = {target.remote_port} label "rdx-outage-out"\n'
            f'block drop in quick {family} proto udp from {target.remote} port = {target.remote_port} to {target.local} port = {target.local_port} label "rdx-outage-in"\n')


def normalized_rules(text):
    return [' '.join(line.split()).replace('/32 ', ' ') for line in text.splitlines() if line.strip()]


def verify_readback(text, target):
    mask = 32 if target.family == 4 else 128
    hosts = {f'{address}/{mask}': address for address in (target.local, target.remote)}
    actual = [' '.join(hosts.get(token, token) for token in line.split())
              for line in text.splitlines() if line.strip()]
    if actual != rules(target).splitlines():
        raise RuntimeError('scoped_rule_readback_mismatch')


def endpoint_on_interface(text, address):
    family = 'inet' if endpoint_family(address) == 4 else 'inet6'
    return address in re.findall(r'^\s*' + family + r'\s+(\S+)', text, re.M)


def anchor_inventory(text):
    anchors = [line.strip() for line in text.splitlines() if line.strip()]
    if any(not re.fullmatch(r'[A-Za-z0-9_.*/-]+', anchor) or '..' in anchor.split('/') for anchor in anchors):
        raise RuntimeError('unparseable_anchor_inventory')
    return set(anchors)


def owner_references(text):
    lines = text.splitlines()
    if len(lines) < 2 or lines[0].strip() != 'TOKENS:' or ' '.join(lines[1].split()) != 'PID Process Name TOKEN TIMESTAMP':
        raise RuntimeError('unparseable_pf_reference_header')
    references, tokens = {}, set()
    for line in lines[2:]:
        match = re.fullmatch(r'\s*([1-9][0-9]*)\s{2,}(\S(?:.*?\S)?)\s{2,}([0-9]+)\s{2,}([0-9]+) days ([0-9]{2}):([0-9]{2}):([0-9]{2})\s*', line)
        if not match:
            raise RuntimeError('unparseable_pf_reference')
        pid, name, token, days, hours, minutes, seconds = match.groups()
        if int(pid) > 0x7fffffff or int(token) > 0xffffffffffffffff or int(hours) > 23 or int(minutes) > 59 or int(seconds) > 59 or token in tokens:
            raise RuntimeError('invalid_pf_reference')
        tokens.add(token)
        references[(int(pid), name, token)] = int(days) * 86400 + int(hours) * 3600 + int(minutes) * 60 + int(seconds)
    return references


def same_owner_references(before, after):
    previous, current = owner_references(before), owner_references(after)
    return previous.keys() == current.keys() and all(current[owner] >= age for owner, age in previous.items())


def state_endpoint(text):
    if text.startswith('(') and text.endswith(')'):
        text = text[1:-1]
    match = re.fullmatch(r'([0-9.]+):(\d+)', text)
    family = 4
    if match is None:
        match = re.fullmatch(r'([0-9a-fA-F:]+)\[(\d+)\]', text)
        family = 6
    if not match:
        raise RuntimeError('unparseable_pf_state_endpoint')
    try:
        address, port = ipaddress.ip_address(match[1]), int(match[2])
    except ValueError:
        raise RuntimeError('unparseable_pf_state_endpoint') from None
    if address.version != family or not 1 <= port <= 65535:
        raise RuntimeError('unparseable_pf_state_endpoint')
    return str(address), port


def reject_conflicting_states(text, target):
    endpoints = {(target.local, target.local_port), (target.remote, target.remote_port)}
    for line in text.splitlines():
        match = re.fullmatch(r'\S+\s+(udp|tcp)\s+(.+?)\s+(?:->|<-)\s+(.+?)\s+\S+', line.strip())
        if not match:
            raise RuntimeError('unparseable_pf_state_inventory')
        parsed = {state_endpoint(value) for side in (match[2], match[3]) for value in side.split()}
        if match[1] == 'udp' and endpoints <= parsed:
            raise RuntimeError('preexisting_target_pf_state')


def packet_counts(text):
    found = {}
    for line in text.splitlines():
        fields = line.split()
        if len(fields) != 8 or fields[0] not in {'rdx-outage-out', 'rdx-outage-in'} or not all(value.isdecimal() for value in fields[1:]):
            raise RuntimeError('unparseable_owned_rule_counters')
        if fields[0] in found:
            raise RuntimeError('duplicate_rule_counter')
        found[fields[0]] = int(fields[2])
    if set(found) != {'rdx-outage-out', 'rdx-outage-in'}:
        raise RuntimeError('missing_rule_counters')
    return found


def without_empty_owned_anchor(text, anchor):
    name = re.escape(anchor.split('/')[-1])
    return re.sub(r'(?m)^[ \t]*anchor "(?:com\.apple/)?' + name + r'" all \{\n[ \t]*\}\n?', '', text)


def run_command(argv, timeout, check_cancel=None):
    child = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env={**os.environ, 'LC_ALL': 'C'})
    output = {'stdout': bytearray(), 'stderr': bytearray()}
    started = time.monotonic()
    error = None
    ready = None
    try:
        ready = selectors.DefaultSelector()
        for label, stream in [('stdout', child.stdout), ('stderr', child.stderr)]:
            os.set_blocking(stream.fileno(), False)
            ready.register(stream, selectors.EVENT_READ, label)
        while ready.get_map() or child.poll() is None:
            if check_cancel:
                check_cancel()
            if time.monotonic() - started >= timeout:
                raise TimeoutError('command_timeout')
            for key, _ in ready.select(.025):
                chunk = os.read(key.fileobj.fileno(), 16384)
                if not chunk:
                    ready.unregister(key.fileobj)
                else:
                    output[key.data].extend(chunk)
                    if sum(map(len, output.values())) > COMMAND_LIMIT:
                        raise RuntimeError('command_output_limit')
        child.wait(timeout=.5)
    except BaseException as failure:
        error = failure
    finally:
        try:
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=.25)
                except subprocess.TimeoutExpired:
                    child.kill()
                    try:
                        child.wait(timeout=1)
                    except subprocess.TimeoutExpired:
                        error = RuntimeError('owned_command_unreaped')
        except Exception as failure:
            error = RuntimeError('owned_command_cleanup_failed: ' + str(failure))
        for resource in (ready, child.stdout, child.stderr):
            if resource is not None:
                try:
                    resource.close()
                except Exception as failure:
                    error = error or failure
    result = {'argv': argv, 'pid': child.pid, 'exit': child.returncode, 'reaped': child.poll() is not None,
              'started': started, 'finished': time.monotonic(),
              **{name: bytes(value[:COMMAND_LIMIT]).decode('utf-8', errors='replace') for name, value in output.items()}}
    if error:
        result['error'] = str(error)
    return result


class LeaseEnded(Exception):
    pass


class LeaseOwner:
    def __init__(self, request, control_fd, output_fd):
        self.request, self.control_fd, self.output_fd = request, control_fd, output_fd
        self.anchor = 'com.apple/rdx-outage-' + uuid.uuid4().hex
        self.directory = Path('/private/tmp') / ('rdx-pf-lease.' + uuid.UUID(request.lease_id).hex)
        self.directory.mkdir(mode=0o700)
        self.report = {'schema': 1, 'request': asdict(request), 'anchor': self.anchor,
                       'request_sha256': hashlib.sha256(json.dumps(asdict(request), sort_keys=True).encode()).hexdigest(),
                       'artifact_sha256': hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
                       'pid': os.getpid(), 'session_id': os.getsid(0), 'evidence_directory': str(self.directory),
                       'receipts': [], 'commands': [], 'errors': [], 'cleanup': 'not_applied'}
        self.rule_file = self.directory / 'rules.pf'
        self.rule_file.write_text(rules(request.target))
        self.report['rules_sha256'] = hashlib.sha256(self.rule_file.read_bytes()).hexdigest()
        self.phase = 'PREFLIGHT'
        self.cause = None
        self.applied = False
        self.input = bytearray()
        self.hard_deadline = time.monotonic() + 20
        self.save()

    def save(self):
        data = json.dumps(self.report, indent=2).encode()
        if len(data) > EVIDENCE_LIMIT:
            raise RuntimeError('lease_evidence_limit')
        temporary = self.directory / 'report.tmp'
        temporary.write_bytes(data)
        temporary.replace(self.directory / 'report.json')

    def persist(self):
        try:
            self.save()
        except Exception as error:
            self.report['evidence_failed'] = True
            message = 'evidence: ' + str(error)
            if message not in self.report['errors']:
                self.report['errors'].append(message)
            self.cause = self.cause or 'failure'

    def emit(self, phase, **values):
        self.phase = phase
        receipt = {'sequence': len(self.report['receipts']) + 1, 'phase': phase, 'monotonic': time.monotonic(),
                   'lease_id': self.request.lease_id, 'request_sha256': self.report['request_sha256'],
                   'anchor': self.anchor, 'evidence_directory': str(self.directory), **values}
        self.report['receipts'].append(receipt)
        self.persist()
        try:
            os.write(self.output_fd, json.dumps(receipt).encode() + b'\n')
        except OSError:
            if self.cause is None:
                self.cause = 'owner_eof'

    def cancellation(self):
        if self.cause:
            raise LeaseEnded(self.cause)
        if time.monotonic() >= self.hard_deadline:
            self.cause = 'deadline'
            raise LeaseEnded(self.cause)
        if select.select([self.control_fd], [], [], 0)[0]:
            chunk = os.read(self.control_fd, INPUT_LIMIT + 1)
            if not chunk:
                self.cause = 'owner_eof'
                raise LeaseEnded(self.cause)
            self.input.extend(chunk)
            if len(self.input) > INPUT_LIMIT:
                raise ValueError('control_input_limit')
            while b'\n' in self.input:
                line, _, rest = self.input.partition(b'\n')
                self.input[:] = rest
                if json.loads(line) != {'operation': 'cancel', 'lease_id': self.request.lease_id}:
                    raise ValueError('invalid_cancel_request')
                self.cause = 'cancel'
                raise LeaseEnded(self.cause)

    def command(self, args, timeout=1, cancel=True):
        if '-f' in args and '-n' not in args:
            expected = ['-a', self.anchor, '-R', '-f', str(self.rule_file) if self.phase == 'APPLYING' else '/dev/null']
            if self.phase not in {'APPLYING', 'RELEASING'} or args != expected:
                raise RuntimeError('mutation_outside_owned_phase')
        result = run_command([PFCTL, *args], timeout, self.cancellation if cancel else None)
        self.report['commands'].append(result)
        if not result['reaped'] and self.phase == 'APPLYING' and '-f' in args and '-n' not in args:
            self.report['unreaped_apply_pid'] = result['pid']
        self.persist()
        if result.get('error') or result['exit'] != 0:
            raise RuntimeError('pfctl_failed: ' + (result.get('error') or str(result['exit'])))
        return result['stdout']

    def snapshot(self, cancel=True):
        return {name: self.command(args, cancel=cancel) for name, args in {
            'root_rules': ['-sr'], 'recursive_rules': ['-a', '*', '-sr'],
            'status': ['-s', 'info'], 'references': ['-s', 'References'],
            'anchors': ['-vs', 'Anchors'], 'states': ['-s', 'states'],
        }.items()}

    def preflight(self):
        result = run_command(['/sbin/ifconfig', '-a'], 2, self.cancellation)
        self.report['commands'].append(result)
        if result.get('error') or result['exit'] != 0 or not endpoint_on_interface(result['stdout'], self.request.target.local):
            raise RuntimeError('local_endpoint_not_on_interface')
        before = self.snapshot()
        self.report['before'] = before
        if not re.search(r'^Status: Enabled\b', before['status'], re.M):
            raise RuntimeError('pf_not_enabled')
        if normalized_rules(before['root_rules']) != [
                'scrub-anchor "com.apple/*" all fragment reassemble',
                'scrub-anchor "com.apple.internet-sharing" all fragment reassemble',
                'anchor "com.apple/*" all', 'anchor "com.apple.internet-sharing" all']:
            raise RuntimeError('unsupported_main_anchor_structure')
        if self.anchor in anchor_inventory(before['anchors']):
            raise RuntimeError('anchor_already_exists')
        owner_references(before['references'])
        if self.command(['-a', self.anchor, '-sr']).strip():
            raise RuntimeError('anchor_not_empty')
        reject_conflicting_states(before['states'], self.request.target)
        self.command(['-n', '-a', self.anchor, '-R', '-f', str(self.rule_file)])
        self.cancellation()

    def release(self):
        if self.phase == 'CLOSED':
            return
        if self.report.get('unreaped_apply_pid'):
            until = time.monotonic() + 1
            while time.monotonic() < until:
                try:
                    pid, status = os.waitpid(self.report['unreaped_apply_pid'], os.WNOHANG)
                    if pid:
                        self.report['apply_reaped_after_timeout'] = {'pid': pid, 'status': status}
                        self.report.pop('unreaped_apply_pid')
                        break
                except ChildProcessError:
                    break
                time.sleep(.025)
            if self.report.get('unreaped_apply_pid'):
                self.report['cleanup'] = 'unconfirmed'
                self.report['errors'].append('apply_child_not_confirmed_terminal')
        self.phase = 'RELEASING'
        try:
            self.emit('RELEASING', cause=self.cause or 'failure')
        except Exception as error:
            self.report['errors'].append('release_receipt: ' + str(error))
        if self.applied and not self.report.get('unreaped_apply_pid'):
            until = time.monotonic() + 6
            try:
                self.report['rule_counters'] = self.command(['-a', self.anchor, '-vvs', 'rules'], timeout=.75, cancel=False)
                self.report['packets'] = packet_counts(self.command(['-a', self.anchor, '-s', 'labels'], timeout=.75, cancel=False))
            except Exception as error:
                self.report['errors'].append('counter_read: ' + str(error))
            while time.monotonic() < until:
                try:
                    self.command(['-a', self.anchor, '-R', '-f', '/dev/null'], timeout=min(.75, until - time.monotonic()), cancel=False)
                    if self.command(['-a', self.anchor, '-sr'], timeout=min(.75, until - time.monotonic()), cancel=False).strip():
                        raise RuntimeError('owned_rules_remain')
                    self.report['cleanup'] = 'confirmed_empty'
                    self.report['confirmed_empty_at'] = time.monotonic()
                    break
                except Exception as error:
                    self.report['errors'].append('release: ' + str(error))
            else:
                self.report['cleanup'] = 'unconfirmed'
        try:
            self.report['after'] = self.snapshot(cancel=False)
            before, after = self.report.get('before'), self.report['after']
            self.report['unrelated_unchanged'] = bool(before and all([
                before['root_rules'] == after['root_rules'],
                before['recursive_rules'] == without_empty_owned_anchor(after['recursive_rules'], self.anchor),
                same_owner_references(before['references'], after['references']),
                anchor_inventory(before['anchors']) == anchor_inventory(after['anchors']) - {self.anchor},
                re.search(r'^Status: Enabled\b', after['status'], re.M) is not None,
            ]))
        except Exception as error:
            self.report['errors'].append('postflight: ' + str(error))
        self.phase = 'CLOSED'
        try:
            self.emit('CLOSED', cause=self.cause or 'failure', cleanup=self.report['cleanup'],
                      packets=self.report.get('packets'), unrelated_unchanged=self.report.get('unrelated_unchanged', False),
                      evidence_failed=self.report.get('evidence_failed', False))
        except Exception as error:
            self.report['errors'].append('closed_receipt: ' + str(error))

    def run(self):
        try:
            self.emit('PREFLIGHT', pid=os.getpid(), session_id=os.getsid(0))
            self.preflight()
            self.hard_deadline = time.monotonic() + 12
            self.emit('APPLYING', hard_deadline=self.hard_deadline)
            self.cancellation()
            self.applied = True
            self.command(['-a', self.anchor, '-R', '-f', str(self.rule_file)])
            verify_readback(self.command(['-a', self.anchor, '-sr']), self.request.target)
            self.report['initial_packets'] = packet_counts(self.command(['-a', self.anchor, '-s', 'labels']))
            activated = time.monotonic()
            if activated + 10 > self.hard_deadline:
                raise RuntimeError('insufficient_ten_second_lease_budget')
            self.hard_deadline = activated + 10
            self.emit('ACTIVE', deadline=self.hard_deadline, initial_packets=self.report['initial_packets'])
            while True:
                self.cancellation()
                time.sleep(.025)
        except LeaseEnded:
            pass
        except BaseException as error:
            self.report['errors'].append(str(error))
            self.cause = self.cause or 'failure'
        finally:
            self.release()
        return self.report


def read_request(fd):
    line = bytearray()
    until = time.monotonic() + 5
    while time.monotonic() < until:
        if not select.select([fd], [], [], .1)[0]:
            continue
        byte = os.read(fd, 1)
        if byte == b'\n':
            return LeaseRequest.parse(json.loads(line))
        if not byte:
            raise ValueError('request_eof')
        line.extend(byte)
        if len(line) > INPUT_LIMIT:
            raise ValueError('request_limit')
    raise TimeoutError('request_timeout')


def read_evidence(lease_id):
    canonical = str(uuid.UUID(lease_id))
    if canonical != lease_id:
        raise ValueError('invalid_lease_id')
    directory = Path('/private/tmp') / ('rdx-pf-lease.' + uuid.UUID(lease_id).hex)
    info = directory.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != 0 or stat.S_IMODE(info.st_mode) != 0o700:
        raise RuntimeError('invalid_lease_directory')
    path = directory / 'report.json'
    item = path.lstat()
    if not stat.S_ISREG(item.st_mode) or item.st_uid != 0 or item.st_size > EVIDENCE_LIMIT:
        raise RuntimeError('invalid_lease_report')
    report = json.loads(path.read_bytes())
    pid = report['pid']
    if type(pid) is not int or pid <= 1:
        raise RuntimeError('invalid_recorded_owner_pid')
    try:
        os.kill(pid, 0)
        present = True
    except ProcessLookupError:
        present = False
    return {**report, 'observation': {'owner_pid_present': present, 'monotonic': time.monotonic()}}


class PacketOutage:
    def __init__(self, request):
        self.request = request
        self.child = subprocess.Popen(['/usr/bin/sudo', '-n', sys.executable, str(Path(__file__).resolve()), '_lease'],
                                      stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True)
        self.child.stdin.write(json.dumps(asdict(self.request)).encode() + b'\n')
        self.child.stdin.flush()
        os.set_blocking(self.child.stdout.fileno(), False)
        self.buffer = bytearray()
        self.receipts = []
        self.cancelled = False
        self.request_hash = hashlib.sha256(json.dumps(asdict(self.request), sort_keys=True).encode()).hexdigest()

    def poll(self):
        while select.select([self.child.stdout], [], [], 0)[0]:
            chunk = os.read(self.child.stdout.fileno(), 16384)
            if not chunk:
                break
            self.buffer.extend(chunk)
            if len(self.buffer) > COMMAND_LIMIT:
                raise RuntimeError('receipt_limit')
            while b'\n' in self.buffer:
                line, _, rest = self.buffer.partition(b'\n')
                self.buffer[:] = rest
                receipt = json.loads(line)
                previous = self.receipts[-1]['phase'] if self.receipts else None
                allowed = {None: {'PREFLIGHT'}, 'PREFLIGHT': {'APPLYING', 'RELEASING'},
                           'APPLYING': {'ACTIVE', 'RELEASING'}, 'ACTIVE': {'RELEASING'}, 'RELEASING': {'CLOSED'}, 'CLOSED': set()}
                if (receipt['lease_id'] != self.request.lease_id or receipt['sequence'] != len(self.receipts) + 1 or
                        receipt.get('request_sha256') != self.request_hash or receipt.get('phase') not in allowed[previous] or
                        not re.fullmatch(r'com\.apple/rdx-outage-[0-9a-f]{32}', receipt.get('anchor', ''))):
                    raise RuntimeError('invalid_receipt_order')
                if receipt['phase'] == 'PREFLIGHT' and (receipt.get('pid') != receipt.get('session_id') or receipt.get('session_id') == os.getsid(0)):
                    raise RuntimeError('lease_not_detached_from_caller')
                self.receipts.append(receipt)
        return self.receipts

    def close(self):
        """Request cancellation once; the caller must await CLOSED and reap the child."""
        if not self.cancelled and self.child.poll() is None:
            try:
                self.child.stdin.write(json.dumps({'operation': 'cancel', 'lease_id': self.request.lease_id}).encode() + b'\n')
                self.child.stdin.flush()
            except (BrokenPipeError, OSError):
                pass
            self.cancelled = True
        return self.poll()


def main():
    os.umask(0o077)
    if len(sys.argv) == 3 and sys.argv[1] == '_read' and os.geteuid() == 0:
        print(json.dumps(read_evidence(sys.argv[2])), flush=True)
        return
    if sys.argv[1:] != ['_lease'] or os.geteuid() != 0:
        raise SystemExit('Use PacketOutage from the authorized verifier; _lease and _read require sudo -n.')
    try:
        os.setsid()
    except OSError as error:
        if error.errno != errno.EPERM or os.getsid(0) != os.getpid():
            raise
    if os.getsid(0) != os.getpid():
        raise RuntimeError('lease_not_detached')
    request = read_request(sys.stdin.fileno())
    owner = LeaseOwner(request, sys.stdin.fileno(), sys.stdout.fileno())
    for sig in (signal.SIGHUP, signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, lambda *_: setattr(owner, 'cause', owner.cause or 'cancel'))
    owner.run()


if __name__ == '__main__':
    main()
