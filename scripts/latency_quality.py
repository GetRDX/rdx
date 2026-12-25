#!/usr/bin/env python3
"""Assembles QUALITY.json for latency_decide.py --quality (the pre-registered rule's G2) from the quality instruments'
raw outputs, with the measurement choices of docs/latency.md, "G2 instruments". It computes the numbers only: it
applies no threshold and gives no verdict; latency_decide.py does both. Standard library only.

  (i)   direct_encoder_probe measure --sizes 1188x768,1920x1240 --rc ll --qp 36, from the decided tree and from
        r5-base, twice per build (--encoder-decided, --encoder-base). Runs of one build can differ (round 6: r5-base
        read 53.49, then 53.55 dB at 1920x1240), so each delta is the worst over every pairing of a decided run with an
        r5-base run.
  (ii)  the presenter harness at --width=1236 --height=800 --mode=run --measure=10 --a3=0, two runs per build on one
        Mac and display (--presenter-decided, --presenter-base, --presenter-mac names the Mac's role).
  (iii) video_quality_probe --offer=chromium --size=1280x828 and --size=1920x1240 (--webrtc SIZE=FILE), against
        direct_encoder_probe measure --sizes 1280x828,1920x1240 --rc ll --qp 36 from the decided tree
        (--direct-encoder). --video-quality-probe names the binary used. A null comparison is written only with
        --webrtc-unavailable and an SSH check that finds the binary at neither build Mac path.
"""
import argparse
import hashlib
import json
import os
import re
import shlex
import subprocess
import sys
from pathlib import Path

ENCODER_SIZES = ('1188x768', '1920x1240')
WEBRTC_SIZES = ('1280x828', '1920x1240')
PRESENTER_BOX = (1236, 800)
RATE_CONTROL, MAX_QP = 'low_latency', 36
WEBRTC_PHASE = 'static_after_scroll'
# Where the build Mac's webrtc output keeps video_quality_probe, relative to the home directory.
PROBE_PATHS = ('~/rdx-build/webrtc/src/out/rdx-arm64/video_quality_probe',
               '~/rdx-build/webrtc/src/out/rdx-arm64-r6-wired/video_quality_probe')
# Deltas are rounded only to remove binary floating-point noise (52.86 - 52.76 is 0.10000000000000142).
DIGITS = 6
MAC_LABEL = re.compile(r'[A-Za-z0-9_-]{1,32}')


class QualityError(Exception):
    pass


def number(value):
    return value if isinstance(value, (int, float)) and not isinstance(value, bool) else None


def delta(a, b):
    return round(a - b, DIGITS)


def sha256(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def json_lines(path):
    """The JSON objects among a file's lines; instruments also print plain text."""
    found = []
    for line in Path(path).read_text().splitlines():
        try:
            value = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(value, dict):
            found.append(value)
    return found


# ---- (i) and (iii): direct_encoder_probe measure ----

def encoder_run(path, sizes):
    """{size: {text_psnr_db_settled, colour_patch_max_error}} from one `measure` run, which must hold every size once,
    at the low-latency rate control and max QP 36."""
    run = {}
    for line in json_lines(path):
        if line.get('direct_encoder_probe') != 'measure':
            continue
        size = f'{line.get("width")}x{line.get("height")}'
        if size not in sizes:
            raise QualityError(f'{Path(path).name}: a {size} line; this instrument runs at {", ".join(sizes)}')
        if size in run:
            raise QualityError(f'{Path(path).name}: {size} twice')
        if line.get('rate_control') != RATE_CONTROL or line.get('max_qp') != MAX_QP:
            raise QualityError(f'{Path(path).name}: {size} ran with rate_control {line.get("rate_control")} and max_qp '
                               f'{line.get("max_qp")}, not {RATE_CONTROL} and {MAX_QP}')
        psnr, patches = number(line.get('text_psnr_db_settled')), line.get('colour_patch_max_error')
        if psnr is None:
            raise QualityError(f'{Path(path).name}: {size} has no text_psnr_db_settled')
        if not isinstance(patches, list) or not patches or any(number(value) is None for value in patches):
            raise QualityError(f'{Path(path).name}: {size} has no colour_patch_max_error')
        run[size] = {'text_psnr_db_settled': psnr, 'colour_patch_max_error': patches}
    missing = [size for size in sizes if size not in run]
    if missing:
        raise QualityError(f'{Path(path).name}: no measure line at {", ".join(missing)}')
    return run


def encoder_build(paths, sizes, build):
    """One build's encoder numbers from runs that must agree: the Direct side of (iii)."""
    runs = [encoder_run(path, sizes) for path in paths]
    for path, run in zip(paths[1:], runs[1:]):
        for size in sizes:
            if run[size] != runs[0][size]:
                raise QualityError(f'{build} encoder runs differ at {size}: {Path(paths[0]).name} {runs[0][size]} '
                                   f'against {Path(path).name} {run[size]}')
    return runs[0]


def worst(values):
    """The value with the largest absolute value, sign kept (the first on a tie)."""
    return max(values, key=abs)


def encoder_numbers(decided, base):
    """Per size the decided-minus-r5-base settled text PSNR, and the colour patches' largest |difference|, each the
    worst over every pairing of a decided run with an r5-base run, so run-to-run variation counts against the build."""
    pairs = [(ours, theirs) for ours in decided for theirs in base]
    settled = {size: worst([delta(ours[size]['text_psnr_db_settled'], theirs[size]['text_psnr_db_settled'])
                            for ours, theirs in pairs]) for size in ENCODER_SIZES}
    colour = 0
    for ours, theirs in pairs:
        for size in ENCODER_SIZES:
            mine, other = ours[size]['colour_patch_max_error'], theirs[size]['colour_patch_max_error']
            if len(mine) != len(other):
                raise QualityError(f'{size}: {len(mine)} colour patches against {len(other)}')
            colour = max(colour, *(abs(a - b) for a, b in zip(mine, other)))
    return settled, colour


# ---- (ii): the presenter harness ----

def presenter_run(path):
    """{text_psnr_native, native_capture: {colour: [r, g, b]}, display} from one harness run at 1236x800."""
    name = Path(path).name
    try:
        value = json.loads(Path(path).read_text())
    except json.JSONDecodeError as error:
        raise QualityError(f'{name}: not JSON ({error.msg})') from None
    finals = [report for report in value.get('reports') or () if isinstance(report, dict) and report.get('final')]
    if value.get('mode') != 'run' or not finals:
        raise QualityError(f'{name}: no final report of a --mode=run harness run')
    report = finals[-1]
    if tuple(report.get('box') or ()) != PRESENTER_BOX:
        raise QualityError(f'{name}: box {report.get("box")}, not {PRESENTER_BOX[0]}x{PRESENTER_BOX[1]}')
    measured = report.get('quality') or {}
    text = number(measured.get('text_psnr_native'))
    if text is None:
        raise QualityError(f'{name}: text_psnr_native is {measured.get("text_psnr_native")!r}, not a number')
    captures = {}
    for patch in measured.get('patches') or ():
        capture = patch.get('native_capture')
        if not isinstance(capture, list) or len(capture) != 3 or any(number(channel) is None for channel in capture):
            raise QualityError(f'{name}: patch {patch.get("color")} has no native_capture')
        captures[patch.get('color')] = capture
    if not captures:
        raise QualityError(f'{name}: no colour patches')
    return {'text_psnr_native': text, 'native_capture': captures, 'display': value.get('display')}


def presenter_numbers(decided, base):
    """Text: mean decided (NV12) minus mean r5-base (BGRA). Colour: the largest |difference| over patches and
    channels, over every pairing of a decided run with an r5-base run."""
    displays = {json.dumps(run['display'], sort_keys=True) for run in decided + base}
    if len(displays) != 1:
        raise QualityError('the presenter runs did not all use the same display')
    mean = lambda runs: sum(run['text_psnr_native'] for run in runs) / len(runs)  # noqa: E731
    colour = 0
    for ours in decided:
        for theirs in base:
            if set(ours['native_capture']) != set(theirs['native_capture']):
                raise QualityError('the presenter runs measured different colour patches')
            for name, capture in ours['native_capture'].items():
                colour = max(colour, *(abs(a - b) for a, b in zip(capture, theirs['native_capture'][name])))
    return delta(mean(decided), mean(base)), round(colour, DIGITS)


# ---- (iii): video_quality_probe ----

def webrtc_run(path, size):
    """The WebRTC path's text PSNR at `size`: text_psnr_db of the last static_after_scroll line."""
    lines = [line for line in json_lines(path) if line.get('phase') == WEBRTC_PHASE and number(line.get('text_psnr_db')) is not None]
    if not lines:
        raise QualityError(f'{Path(path).name}: no {WEBRTC_PHASE} line with text_psnr_db')
    last = lines[-1]
    decoded = f'{last.get("width")}x{last.get("height")}'
    if decoded != size:
        raise QualityError(f'{Path(path).name}: the last {WEBRTC_PHASE} line decoded {decoded}, not {size}')
    return {'text_psnr_db': last['text_psnr_db'], 'codec': last.get('codec')}


def webrtc_numbers(direct, webrtc):
    """Per size Direct settled text PSNR minus WebRTC's, and the single number: the per-size difference with the
    largest absolute value, sign kept (the first size on a tie)."""
    by_size = {size: delta(direct[size]['text_psnr_db_settled'], webrtc[size]['text_psnr_db']) for size in WEBRTC_SIZES}
    return worst(by_size[size] for size in WEBRTC_SIZES), by_size


# ---- the build Mac ----

def ssh_output(host, command):
    """A command's output on the build Mac, or None when SSH fails; SSH's own messages are dropped (they can name it)."""
    try:
        completed = subprocess.run(['ssh', '-o', 'BatchMode=yes', '-o', 'ConnectTimeout=15', host, command],
                                   capture_output=True, text=True, timeout=120)
    except (OSError, subprocess.SubprocessError):
        return None
    return completed.stdout if completed.returncode == 0 else None


def remote_path(path):
    if path == '~':
        return '"$HOME"'
    if path.startswith('~/'):
        return '"$HOME"/' + shlex.quote(path[2:])
    return shlex.quote(path)


def probes_on_build_mac(host):
    """The PROBE_PATHS that exist on the build Mac, or None when it could not be checked."""
    tests = '; '.join(f'if [ -f {remote_path(path)} ]; then printf %s\\\\n {shlex.quote(path)}; fi' for path in PROBE_PATHS)
    text = ssh_output(host, f'{tests}; echo end')
    if text is None or 'end' not in text.split():
        return None
    return [line for line in text.split() if line in PROBE_PATHS]


def shown_path(path):
    """A binary's path as recorded: under the home directory as ~/..."""
    home = str(Path.home())
    return '~' + path[len(home):] if path.startswith(home + '/') else path


def binary_source(role, path, host):
    """{role, path, sha256, mtime} of a probe binary, read here, or on the build Mac when it is not here."""
    local = Path(os.path.expanduser(path))
    if local.is_file():
        return {'role': role, 'path': shown_path(str(local)), 'sha256': sha256(local), 'mtime': int(local.stat().st_mtime)}
    if not host:
        raise QualityError(f'{role} {path} is not on this Mac; give --ssh-host to read it on the build Mac')
    quoted = remote_path(path)
    text = ssh_output(host, f'shasum -a 256 -- {quoted} && stat -f %m -- {quoted}')
    fields = (text or '').split()
    if len(fields) < 3 or not re.fullmatch(r'[0-9a-f]{64}', fields[0]) or not fields[-1].isdigit():
        raise QualityError(f'could not read {role} {path} on the build Mac')
    return {'role': role, 'path': path, 'sha256': fields[0], 'mtime': int(fields[-1])}


def webrtc_side(args):
    """(WebRTC numbers per size or None, the unavailability record or None). The outputs are required whenever a
    probe binary is named or found; null needs --webrtc-unavailable and a check that finds none."""
    if args.webrtc_unavailable:
        if args.video_quality_probe or args.webrtc:
            raise QualityError('--webrtc-unavailable takes no --video-quality-probe and no --webrtc outputs')
        if not args.ssh_host:
            raise QualityError('--webrtc-unavailable needs --ssh-host, so the build Mac is checked for the probe')
        found = probes_on_build_mac(args.ssh_host)
        if found is None:
            raise QualityError('could not check the build Mac for video_quality_probe, so null is not written')
        if found:
            raise QualityError(f'video_quality_probe exists on the build Mac ({", ".join(found)}): run it at '
                               f'{" and ".join(WEBRTC_SIZES)} and pass --webrtc')
        return None, {'checked': list(PROBE_PATHS), 'found': []}
    outputs = dict(args.webrtc)
    missing = [size for size in WEBRTC_SIZES if size not in outputs]
    if missing:
        named = args.video_quality_probe or (args.ssh_host and probes_on_build_mac(args.ssh_host))
        why = 'video_quality_probe exists' if named else 'null needs --webrtc-unavailable with --ssh-host'
        raise QualityError(f'the WebRTC outputs at {", ".join(missing)} are required ({why})')
    if not args.video_quality_probe:
        raise QualityError('--webrtc outputs need --video-quality-probe, the binary that wrote them')
    return {size: webrtc_run(outputs[size], size) for size in WEBRTC_SIZES}, None


# ---- assembly ----

def need_runs(paths, at_least, name):
    if len(paths) < at_least:
        raise QualityError(f'{name} needs at least {at_least} runs, got {len(paths)}')


def assemble(args):
    for paths, name in ((args.encoder_decided, '--encoder-decided'), (args.encoder_base, '--encoder-base'),
                        (args.presenter_decided, '--presenter-decided'), (args.presenter_base, '--presenter-base')):
        need_runs(paths, 2, name)
    need_runs(args.direct_encoder, 1, '--direct-encoder')
    encoder = {'decided': [encoder_run(path, ENCODER_SIZES) for path in args.encoder_decided],
               'base': [encoder_run(path, ENCODER_SIZES) for path in args.encoder_base]}
    presenter = {'decided': [presenter_run(path) for path in args.presenter_decided],
                 'base': [presenter_run(path) for path in args.presenter_base]}
    direct = encoder_build(args.direct_encoder, WEBRTC_SIZES, 'Direct (iii)')
    webrtc, unavailable = webrtc_side(args)
    settled, colour = encoder_numbers(encoder['decided'], encoder['base'])
    text, presenter_colour = presenter_numbers(presenter['decided'], presenter['base'])
    if webrtc is None:
        single, by_size = None, dict.fromkeys(WEBRTC_SIZES)
    else:
        single, by_size = webrtc_numbers(direct, webrtc)
    binaries = [binary_source('video_quality_probe', args.video_quality_probe, args.ssh_host)] if webrtc else []
    binaries += [binary_source(f'direct_encoder_probe {build}', path, args.ssh_host)
                 for build, path in (('decided', args.encoder_probe_decided), ('r5-base', args.encoder_probe_base)) if path]
    inputs = [(role, path) for role, paths in (('encoder-decided', args.encoder_decided), ('encoder-base', args.encoder_base),
                                               ('presenter-decided', args.presenter_decided),
                                               ('presenter-base', args.presenter_base),
                                               ('direct-encoder', args.direct_encoder)) for path in paths]
    inputs += [(f'webrtc {size}', path) for size, path in args.webrtc]
    return {'schema_version': 1, 'kind': 'latency_quality',
            'encoder_settled_psnr_delta_db': settled, 'encoder_colour_max_delta': colour,
            'presenter_text_psnr_delta_db': text, 'presenter_colour_max_delta': presenter_colour,
            'webrtc_psnr_delta_db': single, 'webrtc_psnr_delta_db_by_size': by_size,
            'absolute': {'encoder': encoder,
                         'presenter': {build: [{key: run[key] for key in ('text_psnr_native', 'native_capture')}
                                               for run in runs] for build, runs in presenter.items()},
                         'direct_against_webrtc': {size: {'direct': direct[size]['text_psnr_db_settled'],
                                                          'webrtc': (webrtc or {}).get(size)} for size in WEBRTC_SIZES}},
            'sources': {'inputs': [{'role': role, 'file': Path(path).name, 'sha256': sha256(path)} for role, path in inputs],
                        'binaries': binaries,
                        'runs': {'encoder': {build: len(paths) for build, paths in (('decided', args.encoder_decided),
                                                                                     ('base', args.encoder_base))},
                                 'presenter': {build: len(paths) for build, paths in (('decided', args.presenter_decided),
                                                                                       ('base', args.presenter_base))},
                                 'direct_encoder': len(args.direct_encoder)},
                        'sizes': {'encoder': list(ENCODER_SIZES), 'webrtc': list(WEBRTC_SIZES),
                                  'presenter': f'{PRESENTER_BOX[0]}x{PRESENTER_BOX[1]}'},
                        'presenter_mac': args.presenter_mac, 'presenter_display': presenter['decided'][0]['display'],
                        'webrtc_unavailable': unavailable}}


def size_output(text):
    size, _, path = text.partition('=')
    if size not in WEBRTC_SIZES or not path:
        raise argparse.ArgumentTypeError(f'--webrtc takes SIZE=FILE with SIZE one of {", ".join(WEBRTC_SIZES)}')
    return size, path


def mac_label(text):
    if not MAC_LABEL.fullmatch(text):
        raise argparse.ArgumentTypeError('--presenter-mac takes a role label such as build-mac, never a host name')
    return text


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    files = dict(action='append', default=[], metavar='FILE')
    parser.add_argument('--encoder-decided', **files, help='(i) a measure run of the decided tree (twice)')
    parser.add_argument('--encoder-base', **files, help='(i) a measure run of r5-base (twice)')
    parser.add_argument('--presenter-decided', **files, help='(ii) a harness --out file of the decided tree (twice)')
    parser.add_argument('--presenter-base', **files, help='(ii) a harness --out file of r5-base (twice)')
    parser.add_argument('--presenter-mac', type=mac_label, required=True, help='(ii) the role of the Mac the harness ran on')
    parser.add_argument('--direct-encoder', **files, help='(iii) a measure run at 1280x828,1920x1240 of the decided tree')
    parser.add_argument('--webrtc', type=size_output, action='append', default=[], metavar='SIZE=FILE',
                        help='(iii) video_quality_probe --offer=chromium output at SIZE')
    parser.add_argument('--video-quality-probe', metavar='PATH', help='(iii) the probe binary that wrote --webrtc')
    parser.add_argument('--webrtc-unavailable', action='store_true',
                        help='(iii) write null; refused unless the build Mac (--ssh-host) has the probe at neither path')
    parser.add_argument('--encoder-probe-decided', metavar='PATH', help='the decided direct_encoder_probe binary')
    parser.add_argument('--encoder-probe-base', metavar='PATH', help="r5-base's direct_encoder_probe binary")
    parser.add_argument('--ssh-host', help='the build Mac, to check for the probe and read binaries that are not here')
    parser.add_argument('--out', required=True, metavar='QUALITY.json')
    args = parser.parse_args(argv)
    try:
        result = assemble(args)
    except (QualityError, OSError) as error:
        print(f'QUALITY.json not written: {error}', file=sys.stderr)
        return 2
    Path(args.out).write_text(json.dumps(result, indent=1) + '\n')
    print(json.dumps({key: result[key] for key in result if key not in ('absolute', 'sources')}, indent=1))
    print(f'QUALITY.json: {args.out}')
    return 0


if __name__ == '__main__':
    sys.exit(main())
