#!/usr/bin/env python3
"""Path classes for latency runs (docs/latency.md, "Path classes"): which interface carried a run's media at each end.

Both Macs are dual-homed, so ICE and Direct media can pick Wi-Fi at either end. During a run, both ends are sampled
every few seconds with `nettop -L 1 -m udp -n -x`, `ifconfig` and `networksetup -listallhardwareports`, and
`netstat -ib` at start and end. Each UDP socket of the run's processes is mapped to the interface that owns its local
address (or, for a wildcard socket, the interface nettop reports) and that interface to its hardware port. Addresses
are parsed here and kept in memory only: they are never written, logged or passed on. The result names interface
kinds (wired, wifi, tailscale, other) and the run's path class (wired-lan, wifi-lan, tailscale, unknown).

As a command, it samples once, with no session needed, and prints only interface kinds.
"""
import argparse
import collections
import ipaddress
import re
import shlex
import subprocess
import sys
import threading

# Direct media's UDP port: the host's local port and the viewer's remote port (docs/direct.md section 5.3).
DIRECT_PORT = '49379'
# A WebRTC socket must have carried this much to count as media rather than a candidate that only answered checks.
MIN_WEBRTC_BYTES = 200_000
SAMPLE_INTERVAL_S = 3.0
COMMAND_TIMEOUT_S = 20
# Tailscale's ranges, built from integers so no range literal sits in this file: 100.64/10 and the fd7a:115c:a1e0 /48.
TAILSCALE_NETWORKS = (ipaddress.ip_network((int.from_bytes(bytes((100, 64, 0, 0)), 'big'), 10)),
                      ipaddress.ip_network((0xFD7A_115C_A1E0 << 80, 48)))
KINDS = ('wired', 'wifi', 'tailscale', 'other')
PATH_CLASSES = ('wired-lan', 'wifi-lan', 'tailscale', 'unknown')
VIEWER_COMMANDS = {'nettop': ['nettop', '-L', '1', '-m', 'udp', '-n', '-x'], 'ifconfig': ['ifconfig'],
                   'ports': ['networksetup', '-listallhardwareports']}
NETSTAT = ['netstat', '-ib']
# The host's side, for one sample: the host app's processes, found as latency_bench's CPU sampler finds them, then the
# three commands, each line tagged so the lines can share one SSH connection with other output.
HOST_SAMPLE_SCRIPT = r"""# Sets pids to the host app's processes and lookup to how they were found. A host started at sign-in runs as
# 'rdx-host startup-service', which the pattern misses, so its executable path is matched instead.
host_pids() {
    pattern='RDX Host ''Development.app/Contents/MacOS'
    regex='[R]DX Host Development\.app/Contents/MacOS'
    raw=$(pgrep -f "$regex" 2>/dev/null)
    pids=''
    for pid in $raw; do
        [ "$pid" = "$$" ] && continue
        pids="${pids:+$pids }$pid"
    done
    lookup=pgrep
    if [ -z "$pids" ]; then
        lookup=executable_path
        for pid in $(pgrep -x rdx-host 2>/dev/null); do
            if lsof -a -p "$pid" -d txt -Fn 2>/dev/null | grep -qF "$pattern"; then pids="${pids:+$pids }$pid"; fi
        done
    fi
}
path_sample() {
    host_pids
    echo "~begin"
    echo "~pids" $pids
    nettop -L 1 -m udp -n -x 2>/dev/null | sed 's/^/~n /'
    ifconfig 2>/dev/null | sed 's/^/~i /'
    networksetup -listallhardwareports 2>/dev/null | sed 's/^/~h /'
    echo "~end"
}
"""
TAGS = {'~n': 'nettop', '~i': 'ifconfig', '~h': 'ports'}


def tailscale_address(address):
    try:
        ip = ipaddress.ip_address(address.split('%', 1)[0])
    except ValueError:
        return False
    return any(ip.version == network.version and ip in network for network in TAILSCALE_NETWORKS)


def parse_hardware_ports(text):
    """{device: hardware port name} from `networksetup -listallhardwareports`."""
    ports, port = {}, None
    for line in text.splitlines():
        if line.startswith('Hardware Port:'):
            port = line.split(':', 1)[1].strip()
        elif line.startswith('Device:') and port:
            ports[line.split(':', 1)[1].strip()] = port
            port = None
    return ports


def parse_ifconfig(text):
    """({address: interface}, {interfaces holding a Tailscale address}) from `ifconfig`; addresses stay in memory."""
    owners, tailscale, current = {}, set(), None
    for line in text.splitlines():
        header = re.match(r'^(\S+?):\s+flags=', line)
        if header:
            current = header.group(1)
            continue
        fields = line.split()
        if current and len(fields) >= 2 and fields[0] in ('inet', 'inet6'):
            address = fields[1].split('%', 1)[0]
            owners[address] = current
            if current.startswith('utun') and tailscale_address(address):
                tailscale.add(current)
    return owners, tailscale


def interface_kind(interface, ports, tailscale):
    """Ethernet and USB or Thunderbolt LAN ports are wired, the Wi-Fi port is wifi, a utun holding a Tailscale address
    is tailscale, and anything else (bridges, loopback, other tunnels) is other."""
    if not interface:
        return 'other'
    port = (ports.get(interface) or '').lower()
    if 'wi-fi' in port:
        return 'wifi'
    if interface in tailscale:
        return 'tailscale'
    if interface.startswith('bridge') or 'bridge' in port:
        return 'other'
    if 'ethernet' in port or re.search(r'\blan\b', port):
        return 'wired'
    return 'other'


def split_endpoint(protocol, text):
    """(address, port) of a nettop endpoint: udp4 writes address:port, udp6 address.port; '*' is a wildcard."""
    address, _, port = text.rpartition(':' if protocol == 'udp4' else '.')
    return address, port


def parse_nettop(text, pids):
    """The UDP sockets of processes in `pids` from `nettop -L 1 -m udp -n -x` CSV, with cumulative bytes."""
    sockets, owner = [], None
    for line in text.splitlines()[1:]:
        fields = line.split(',')
        if len(fields) < 6:
            continue
        name = fields[1]
        if not name.startswith(('udp4 ', 'udp6 ')):
            _, _, pid = name.rpartition('.')
            owner = int(pid) if pid.isdigit() and int(pid) in pids else None
            continue
        if owner is None:
            continue
        protocol, _, pair = name.partition(' ')
        local, _, remote = pair.partition('<->')
        local_address, local_port = split_endpoint(protocol, local)
        remote_address, remote_port = split_endpoint(protocol, remote)
        try:
            received, sent = int(fields[4] or 0), int(fields[5] or 0)
        except ValueError:
            continue
        sockets.append({'pid': owner, 'protocol': protocol, 'local': local_address, 'local_port': local_port,
                        'remote': remote_address, 'remote_port': remote_port, 'interface': fields[2] or None,
                        'bytes_in': received, 'bytes_out': sent})
    return sockets


def parse_netstat(text):
    """{interface: (bytes in, bytes out)} from the link rows of `netstat -ib`."""
    counters = {}
    for line in text.splitlines()[1:]:
        fields = line.split()
        if len(fields) >= 10 and fields[2].startswith('<Link'):
            try:
                counters[fields[0]] = (int(fields[-5]), int(fields[-2]))
            except ValueError:
                continue
    return counters


class EndSamples:
    """Everything sampled at one end of a run, in memory only: each socket's latest byte counts and which interface
    each sample put it on, the latest hardware ports and Tailscale interfaces, and the interface counters."""

    def __init__(self):
        self.sockets = {}
        self.ports, self.tailscale = {}, set()
        self.counters = {'start': None, 'end': None}

    def add(self, nettop, ifconfig, ports, pids):
        owners, tailscale = parse_ifconfig(ifconfig)
        self.ports, self.tailscale = parse_hardware_ports(ports) or self.ports, tailscale or self.tailscale
        for socket in parse_nettop(nettop, set(pids)):
            key = (socket['pid'], socket['protocol'], socket['local'], socket['local_port'], socket['remote'],
                   socket['remote_port'])
            entry = self.sockets.setdefault(key, {'socket': socket, 'votes': collections.Counter()})
            entry['socket'] = socket
            interface = owners.get(socket['local']) or socket['interface']
            if interface:
                entry['votes'][interface] += 1

    def summarized(self):
        """[(local port, remote port, kind, bytes in, bytes out)], busiest first; no address leaves this object."""
        found = []
        for entry in self.sockets.values():
            socket, votes = entry['socket'], entry['votes']
            interface = votes.most_common(1)[0][0] if votes else None
            found.append((socket['local_port'], socket['remote_port'], interface_kind(interface, self.ports, self.tailscale),
                          socket['bytes_in'], socket['bytes_out']))
        return sorted(found, key=lambda item: -(item[3] + item[4]))

    def wifi_mb(self):
        start, end = self.counters['start'], self.counters['end']
        if start is None or end is None:
            return None
        total = sum(sum(end[name]) - sum(start[name]) for name in end
                    if name in start and interface_kind(name, self.ports, self.tailscale) == 'wifi')
        return round(total / 1e6, 2)


def socket_record(item):
    return {'kind': item[2], 'mb_in': round(item[3] / 1e6, 2), 'mb_out': round(item[4] / 1e6, 2)}


def end_summary(samples, end):
    """The end's Direct socket (the one on port 49379), its busiest WebRTC socket, and the megabytes its Wi-Fi carried."""
    sockets = samples.summarized()
    direct_side = 0 if end == 'host' else 1
    direct = [item for item in sockets if item[direct_side] == DIRECT_PORT]
    webrtc = [item for item in sockets if item[direct_side] != DIRECT_PORT and item[3] + item[4] >= MIN_WEBRTC_BYTES]
    return {'direct': socket_record(direct[0]) if direct else None,
            'webrtc': {**socket_record(webrtc[0]), 'sockets': len(webrtc), 'kinds': sorted({item[2] for item in webrtc})}
            if webrtc else None,
            'wifi_mb': samples.wifi_mb()}


def path_class(kinds):
    """wired-lan: wired at both ends; tailscale: Tailscale at both ends; wifi-lan: Wi-Fi at either end and no
    Tailscale; anything else, including an end with no media socket, is unknown."""
    if any(kind is None for kind in kinds):
        return 'unknown'
    if all(kind == 'tailscale' for kind in kinds):
        return 'tailscale'
    if all(kind == 'wired' for kind in kinds):
        return 'wired-lan'
    if 'wifi' in kinds and 'tailscale' not in kinds:
        return 'wifi-lan'
    return 'unknown'


def path_hygiene(viewer, host, arm):
    """The run's record: each end's sockets, the media socket's kind at each end (the Direct socket for the Direct arm,
    the busiest WebRTC socket for WebRTC) and the path class."""
    ends = {'viewer': end_summary(viewer, 'viewer'), 'host': end_summary(host, 'host')}
    media = 'direct' if arm == 'direct' else 'webrtc'
    kinds = {end: (summary[media] or {}).get('kind') for end, summary in ends.items()}
    return {**ends, 'media_kinds': kinds, 'path_class': path_class((kinds['viewer'], kinds['host']))}


# ---- the in-band cross-check: the interface kinds ICE reported for the selected pair (recorded, never validity) ----

VIEWER_NETWORK_TYPES = {'ethernet': 'wired', 'wifi': 'wifi'}
# The network-cost a host signals on its candidate line: none (0) for wired, 10 for Wi-Fi, 50 for Tailscale (utun).
HOST_NETWORK_COSTS = {0: 'wired', 10: 'wifi'}
PATH_KEYS = ('local_class', 'remote_class', 'remote_family', 'local_network_type', 'remote_network_cost')


def ice_kinds(local_network_type, remote_network_cost, remote_class):
    """{viewer, host}: the selected pair's interface kinds as ICE knows them. The viewer's from Chromium's local
    candidate networkType, the host's from the network-cost of the host candidate line the viewer received; None when
    the viewer did not report it (older viewers)."""
    if local_network_type is None:
        viewer = None
    elif local_network_type == 'vpn' and remote_class == 'tailscale':
        viewer = 'tailscale'
    else:
        viewer = VIEWER_NETWORK_TYPES.get(local_network_type, 'other')
    if remote_network_cost is None:
        host = None
    elif remote_network_cost == 50 and remote_class == 'tailscale':
        host = 'tailscale'
    else:
        host = HOST_NETWORK_COSTS.get(remote_network_cost, 'other')
    return {'viewer': viewer, 'host': host}


def path_snapshots(events):
    """Each trial's selected-pair snapshot in trial order, as a tuple of PATH_KEYS; trials without one are skipped."""
    found = []
    for event in sorted((event for event in events if event.get('kind') == 'trial'), key=lambda event: event.get('index', 0)):
        snapshot = (event.get('stats') or {}).get('path')
        if isinstance(snapshot, dict):
            found.append(tuple(snapshot.get(key) for key in PATH_KEYS))
    return found


def ice_record(events, hygiene):
    """{ice_path, path_agreement, path_changes} for a run: the ICE kinds of its most common selected pair, whether
    they agree with the media socket kinds path_hygiene found (None when either is unknown), and how many times the
    selected pair changed between consecutive trials' stats windows."""
    snapshots = path_snapshots(events)
    changes = sum(1 for before, after in zip(snapshots, snapshots[1:]) if before != after)
    if not snapshots:
        return {'ice_path': None, 'path_agreement': None, 'path_changes': changes}
    common = dict(zip(PATH_KEYS, collections.Counter(snapshots).most_common(1)[0][0]))
    kinds = ice_kinds(common['local_network_type'], common['remote_network_cost'], common['remote_class'])
    ice_path = {**kinds, 'local_network_type': common['local_network_type'],
                'remote_network_cost': common['remote_network_cost'], 'remote_family': common['remote_family']}
    media = (hygiene or {}).get('media_kinds') or {}
    sides = [(kinds[end], media.get(end)) for end in ('viewer', 'host')]
    agreement = None if any(None in side for side in sides) else all(ice == socket for ice, socket in sides)
    return {'ice_path': ice_path, 'path_agreement': agreement, 'path_changes': changes}


def host_blocks(lines):
    """(pids, {command: text}) for each complete tagged sample in the host sampler's output lines."""
    blocks, current, reading_pids = [], None, False
    for line in lines:
        if line == '~begin':
            current = {'pids': set(), 'nettop': [], 'ifconfig': [], 'ports': []}
            reading_pids = False
        elif current is None:
            continue
        elif line == '~end':
            blocks.append((current.pop('pids'), {name: '\n'.join(text) for name, text in current.items()}))
            current = None
            reading_pids = False
        elif line.startswith('~pids'):
            current['pids'].update(int(pid) for pid in line.split()[1:] if pid.isdigit())
            reading_pids = True
        elif line[:2] in TAGS:
            reading_pids = False
            current[TAGS[line[:2]]].append(line[3:])
        elif reading_pids and line.strip().isdigit():
            current['pids'].add(int(line.strip()))
    return blocks


def run_local(command):
    try:
        return subprocess.run(command, capture_output=True, text=True, timeout=COMMAND_TIMEOUT_S).stdout
    except (OSError, subprocess.SubprocessError):
        return ''


class LocalSampler:
    """Samples this Mac every SAMPLE_INTERVAL_S for the processes `pids()` names, until stopped."""

    def __init__(self, pids, run=run_local, interval=SAMPLE_INTERVAL_S):
        self.pids, self.run, self.interval = pids, run, interval
        self.samples = EndSamples()
        self.samples.counters['start'] = parse_netstat(run(NETSTAT))
        self.stopping = threading.Event()
        self.thread = threading.Thread(target=self._loop, daemon=True)
        self.thread.start()

    def sample(self):
        pids = set(self.pids())
        if pids:
            outputs = {name: self.run(command) for name, command in VIEWER_COMMANDS.items()}
            self.samples.add(outputs['nettop'], outputs['ifconfig'], outputs['ports'], pids)

    def _loop(self):
        while not self.stopping.wait(self.interval):
            self.sample()

    def stop(self):
        self.stopping.set()
        self.thread.join(timeout=COMMAND_TIMEOUT_S * 3)
        self.sample()
        self.samples.counters['end'] = parse_netstat(self.run(NETSTAT))
        return self.samples


def host_end(lines, counters_start, counters_end):
    """The host's samples from the tagged lines its sampler sent over SSH, with the interface counters."""
    samples = EndSamples()
    for pids, texts in host_blocks(lines):
        samples.add(texts['nettop'], texts['ifconfig'], texts['ports'], pids)
    samples.counters = {'start': parse_netstat(counters_start), 'end': parse_netstat(counters_end)}
    return samples


def ssh(host, command, timeout=60, *, stdin=None):
    result = subprocess.run(['ssh', '-o', 'BatchMode=yes', '-o', 'ConnectTimeout=15', host, command],
                            input=stdin, capture_output=True, text=True, timeout=timeout)
    if result.returncode:
        raise RuntimeError(f'remote command failed ({result.returncode})')
    return result.stdout


def describe(samples):
    """Kinds only: each active interface's kind, and each sampled socket's kind and bytes."""
    lines = []
    for local_port, remote_port, kind, received, sent in samples.summarized():
        role = 'direct' if DIRECT_PORT in (local_port, remote_port) else 'udp'
        lines.append(f'  {role:<7}{kind:<10}{received / 1e6:>9.2f} MB in {sent / 1e6:>9.2f} MB out')
    kinds = collections.Counter(interface_kind(name, samples.ports, samples.tailscale) for name in samples.ports)
    lines.insert(0, f'  hardware ports by kind: {dict(sorted(kinds.items()))}; tailscale interfaces: {len(samples.tailscale)}')
    return '\n'.join(lines)


# The development RDX app's processes, by executable. A command line that merely names the bundle, such as a shell's,
# is not a viewer.
APP_BUNDLE = 'RDX Development.app/Contents/'


def executables(text):
    """{pid: executable} from `ps -axo pid=,comm=`."""
    found = {}
    for line in text.splitlines():
        fields = line.strip().split(None, 1)
        if len(fields) == 2 and fields[0].isdigit():
            found[int(fields[0])] = fields[1]
    return found


def runs_binary(command, binary):
    """Whether `command` (an executable path, or a full command line) is the program at `binary`: the path itself, or
    the path followed by a space. A path that merely begins with it, such as `<binary>-old`, is another program."""
    return command == binary or command.startswith(binary + ' ')


def viewer_pids(marker=APP_BUNDLE, run=run_local):
    """The processes whose executable lies under `marker` (the app's bundle by default). A marker that is an absolute
    path is a binary, the app's: its process is the one that runs exactly that program."""
    def is_viewer(executable):
        return runs_binary(executable, marker) if marker.startswith('/') else marker in executable
    return {pid for pid, executable in executables(run(['ps', '-axo', 'pid=,comm='])).items() if is_viewer(executable)}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--ssh-host', help='the host Mac (default: ssh_host in .codex/verification.local.json)')
    parser.add_argument('--viewer-pattern', default=APP_BUNDLE,
                        help="this Mac's viewer processes: those whose executable path contains this text, or, for an "
                             "absolute path (the native viewer's binary), that program exactly")
    parser.add_argument('--process', metavar='NAME',
                        help='sample the processes with this exact name at both ends instead, to check the parsing '
                             'while no session runs (for example mDNSResponder)')
    args = parser.parse_args(argv)
    if args.process and not re.fullmatch(r'[A-Za-z0-9_.][A-Za-z0-9_.-]{0,63}', args.process):
        parser.error('--process takes a plain process name')
    import gui_lock  # Only the command needs the configured host.
    host = args.ssh_host or gui_lock.default_ssh_host()
    viewer = EndSamples()
    outputs = {name: run_local(command) for name, command in VIEWER_COMMANDS.items()}
    local = ({int(pid) for pid in run_local(['pgrep', '-x', '--', args.process]).split() if pid.isdigit()} if args.process
             else viewer_pids(args.viewer_pattern))
    viewer.add(outputs['nettop'], outputs['ifconfig'], outputs['ports'], local)
    print('viewer (this Mac):')
    print(describe(viewer))
    if not host:
        print('host: no --ssh-host and none configured', file=sys.stderr)
        return 2
    override = f'host_pids() {{ pids=$(pgrep -x -- {shlex.quote(args.process)}); }}\n' if args.process else ''
    text = ssh(host, '/bin/sh -s', stdin=HOST_SAMPLE_SCRIPT + override + 'path_sample\n')
    samples = host_end(text.splitlines(), '', '')
    print(f'host: {sum(len(pids) for pids, _ in host_blocks(text.splitlines()))} host process(es) sampled')
    print(describe(samples))
    return 0


if __name__ == '__main__':
    sys.exit(main())
