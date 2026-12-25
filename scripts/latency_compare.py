#!/usr/bin/env python3
"""Compares two latency_bench.py reports: percentiles, receiver statistics, native presenter timings, host stages,
CPU, and their deltas.

Refuses (exit 2) when the runs measured different setups: input, pattern, path class, or the viewer's video size in
device pixels; for the native viewer also how it joined, its route setting, the path class its media used and
its quality and impairment setup (latency_bench.py --quality, --impair, --route); and the host's sound-sharing setting
the run measured under (latency_bench.py --host-audio): the app asks for the host's sound, so a host that shares it
carries more. A run that could not read the setting, and a report from before it was recorded set against one that
recorded it, match nothing.
--force compares them anyway. Runs of different media paths (chromium, tee, direct_media) compare only their
headlines, and only with --cross-path naming both paths. Runs of different viewers (electron, native) compare only
with --cross-viewer, and then only when both sampled their path (latency_bench.py --path-sample) and found the same
class. Exits 1 when NEW regressed past the thresholds.
See docs/latency.md.
"""
import argparse
import json
import sys
from pathlib import Path

import latency_bench as bench

TIMINGS = ('input_to_display', 'input_to_receive', 'receive_to_display')
# The native presenter's timings, shown when either run has them. native_gain is higher-is-better, so it is shown but
# never judged; the others regress like Chromium's.
NATIVE_TIMINGS = ('input_to_native_present', 'native_receive_to_present', 'native_gain')
JUDGED_TIMINGS = TIMINGS + ('input_to_native_present', 'native_receive_to_present')
# Direct media timings (docs/direct.md section 11.5): the glass and presented times are judged like the native
# presenter's; the stage splits are shown. Chromium's estimate from a Direct media run is never judged.
DM_TIMINGS = ('input_to_dm_glass', 'input_to_dm_present', 'input_to_dm_capture', 'dm_sent_last_to_recv_last',
              'dm_decoded_to_present', 'dm_present_to_glass', 'dm_decoded_to_render', 'dm_render_to_drawable',
              'dm_drawable_to_gpu_done', 'dm_gpu_done_to_present')
DM_JUDGED = ('input_to_dm_glass', 'input_to_dm_present')
HEADLINES = bench.HEADLINES
PERCENTILES = ('p50', 'p90', 'p99')
STATS = ('jitter_buffer_ms', 'jitter_target_ms', 'decode_ms', 'processing_ms', 'assembly_ms', 'fps_decoded',
         'bitrate_kbps', 'frames_dropped', 'rtt_ms')
# One timed-out trial in a hundred.
TIMEOUT_TOLERANCE = 0.01


def dominant_path(summary):
    """The path class (address classes and family) most trials measured, without candidate details."""
    paths = summary.get('paths') or {}
    if not paths:
        return None
    label = max(paths, key=paths.get)
    return label.split(' (')[0]


def viewer_of(report):
    """'electron' or 'native'; a report from before the native viewer is an Electron run."""
    return report.get('viewer') or 'electron'


def native_setup(report):
    """Which native program ran (the RDX app marks its reports; the removed step-1 shell's have no mark, which is unknown
    and matches nothing), how a native run joined, its route setting and the one path class its media used. A class that changed during
    the run ('mixed') is as good as unknown: it is no one setup."""
    route = report.get('viewer_route') or {}
    inside = route.get('inside_tailscale')
    media_class = report.get('selected_path')
    return {'app': report.get('viewer_app'), 'join': route.get('join'),
            'route': None if inside is None else 'inside_tailscale' if inside else 'any',
            'media_class': None if media_class == 'mixed' else media_class, 'quality': quality_setup(report)}


def quality_setup(report):
    """The quality flags, the impairment and the route a native run was started with, or 'remembered' when it named
    none (the app then used the host's remembered settings, unimpaired). Runs of different quality or impairment
    measure different things."""
    setup = report.get('quality_setup')
    if not setup:
        return 'remembered'
    return ' '.join(f'{name}={setup.get(name) or "-"}' for name in ('quality', 'impair', 'route'))


def codec_setup(report):
    """The codec a native run's host chose. Only a report that recorded it has the key, as with sound_setup; a codec
    that changed during the run ('mixed') is as good as unknown."""
    if 'selected_codec' not in report:
        return {}
    codec = report['selected_codec']
    return {'codec': None if codec == 'mixed' else codec}


def sound_setup(report):
    """The host's sound-sharing setting the run measured under. Only a report that recorded it has the key: two reports
    from before it was recorded are of one kind, and set against one that recorded it they differ."""
    return {'host_audio': report['host_audio']} if 'host_audio' in report else {}


def identity(report):
    summary = report['summary']
    size = summary.get('surface')
    setup = ({**native_setup(report), **codec_setup(report)} if viewer_of(report) == 'native'
             else {'path': dominant_path(summary)})
    return {'input': report.get('input'), 'pattern': report.get('pattern', 'solid'), **setup,
            'surface': f"{size['width']}x{size['height']}" if size else None, **sound_setup(report)}


def shared_identity(report):
    """What two runs of different viewers can be held to: each viewer names its path in its own words, so the path is
    the class both ends' sockets showed when the run sampled them."""
    own = identity(report)
    return {'input': own['input'], 'pattern': own['pattern'],
            'path_class': (report.get('path_hygiene') or {}).get('path_class'), 'surface': own['surface'],
            **sound_setup(report)}


def identities(base, new):
    if viewer_of(base) == viewer_of(new):
        return identity(base), identity(new)
    return shared_identity(base), shared_identity(new)


def mismatches(base, new):
    """Setup fields that differ; an unknown value never matches, so a run without it needs --force."""
    first, second = identities(base, new)
    # A setup only one of them recorded is unknown in the other.
    names = [*first, *(name for name in second if name not in first)]
    return [name for name in names
            if first.get(name) is None or second.get(name) is None or first[name] != second[name]]


def viewer_refusal(base, new, cross_viewer):
    """Why two runs' viewers may not be compared, or None. --force does not lift it."""
    viewers = (viewer_of(base), viewer_of(new))
    if viewers[0] == viewers[1]:
        return f'--cross-viewer names no difference: both runs used the {viewers[0]} viewer.' if cross_viewer else None
    if cross_viewer:
        return None
    return (f'The runs used different viewers (base {viewers[0]}, new {viewers[1]}). To compare them, pass '
            '--cross-viewer.')


def media_path(report):
    """The path a run measured, as latency_bench.py reads it from the summary."""
    return bench.media_path(report['summary'])


def path_refusal(base, new, cross_path):
    """Why two runs' paths may not be compared, or None. `cross_path` must name both paths, base first."""
    paths = (media_path(base), media_path(new))
    if cross_path is None:
        if paths[0] == paths[1]:
            return None
        return (f'The runs measured different media paths (base {paths[0]}, new {paths[1]}). To compare their headlines, '
                f'pass --cross-path {paths[0]},{paths[1]}.')
    if tuple(cross_path) != paths or paths[0] == paths[1]:
        return f'--cross-path {",".join(cross_path)} does not name these runs\' different paths (base {paths[0]}, new {paths[1]}).'
    return missing_headline(base, new)


def missing_headline(base, new):
    """Across paths the headlines are the only timings judged, so a run without its headline would pass unjudged."""
    for side, report in (('base', base), ('new', new)):
        headline = HEADLINES[media_path(report)]
        if percentile_of(report, headline, 'p50') is None:
            return (f'{side} has no {headline}, the headline of its {media_path(report)} run, so --cross-path has '
                    'nothing to judge.')
    return None


def parse_cross_path(text):
    paths = tuple(text.split(','))
    if len(paths) != 2 or not all(path in HEADLINES for path in paths):
        raise argparse.ArgumentTypeError(f'--cross-path takes BASE,NEW from {", ".join(HEADLINES)}')
    return paths


def judged_pairs(base, new, cross_path):
    """(base metric, new metric) pairs to judge: the two headlines across paths, else the path's own timings."""
    if cross_path:
        return [(HEADLINES[media_path(base)], HEADLINES[media_path(new)])]
    if 'direct_media' in (media_path(base), media_path(new)):
        return [(metric, metric) for metric in DM_JUDGED]
    return [(metric, metric) for metric in JUDGED_TIMINGS]


def percentile_of(report, metric, key):
    value = report['summary']['latency_ms'].get(metric)
    return value[key] if value else None


def stat_median(report, name):
    value = report['summary']['receiver'].get(name)
    return value['p50'] if isinstance(value, dict) and 'p50' in value else None


def dispatch_median(report):
    value = report['summary'].get('host', {}).get('event_dispatch_ms')
    return value['p50'] if value else None


def timeout_rate(report):
    outcomes = report['summary'].get('outcomes') or {}
    total = sum(outcomes.values())
    return outcomes.get('timeout', 0) / total if total else 0.0


def failure_rate(report):
    """Share of non-ok, non-timeout trials (such as not_sent or invalid)."""
    outcomes = report['summary'].get('outcomes') or {}
    total = sum(outcomes.values())
    failed = sum(count for name, count in outcomes.items() if name not in ('ok', 'timeout'))
    return failed / total if total else 0.0


def regressions(base, new, *, threshold_ms, threshold_pct, cross_path=False):
    """Timing percentiles that worsened by more than both thresholds, judged metrics missing in new,
    and a rise in timed-out or failed trials (or a new run with no measured trials), which the percentiles leave out."""
    found = []
    for first, second in judged_pairs(base, new, cross_path):
        name = first if first == second else f'{first} -> {second}'
        missing = False
        for key in PERCENTILES:
            before, after = percentile_of(base, first, key), percentile_of(new, second, key)
            if before is None:
                continue
            if after is None:
                missing = True
                continue
            if after - before > threshold_ms and after - before > before * threshold_pct / 100:
                found.append(f'{name} {key} {before:.1f} -> {after:.1f} ms')
        if missing:
            found.append(f'{name} missing in new')
    before_to, after_to = timeout_rate(base), timeout_rate(new)
    if after_to - before_to > TIMEOUT_TOLERANCE:
        found.append(f'timeouts {before_to:.1%} -> {after_to:.1%} of trials')
    before_fail, after_fail = failure_rate(base), failure_rate(new)
    if after_fail - before_fail > TIMEOUT_TOLERANCE:
        found.append(f'failed trials {before_fail:.1%} -> {after_fail:.1%} of trials')
    elif (after_to - before_to <= TIMEOUT_TOLERANCE
          and (after_to + after_fail) - (before_to + before_fail) > TIMEOUT_TOLERANCE):
        found.append(f'non-ok trials {before_to + before_fail:.1%} -> {after_to + after_fail:.1%} of trials')
    new_outcomes = new['summary'].get('outcomes') or {}
    new_total = sum(new_outcomes.values())
    if new_total == 0:
        found.append('new recorded no trials')
    elif new_outcomes.get('ok', 0) == 0 and not found:
        found.append('new recorded no ok trials')
    return found


def cell(value):
    return f'{value:>9.1f}' if value is not None else f'{"-":>9}'


def delta(before, after):
    return f'{after - before:>+9.1f}' if before is not None and after is not None else f'{"-":>9}'


def row(name, before, after, width=24):
    return f'{name:<{width}}{cell(before)}{cell(after)}{delta(before, after)}'


def native_rows(base, new):
    rows = []
    for metric in NATIVE_TIMINGS:
        if percentile_of(base, metric, 'p50') is None and percentile_of(new, metric, 'p50') is None:
            continue
        rows += [row(f'{metric} {key}', percentile_of(base, metric, key), percentile_of(new, metric, key), 30)
                 for key in PERCENTILES]
    if rows:
        presenters = [(report['summary'].get('native') or {}).get('presenter') for report in (base, new)]
        rows.append(f'presenter: base {presenters[0]}, new {presenters[1]}')
    return rows


def dm_rows(base, new):
    rows = []
    for metric in DM_TIMINGS:
        if percentile_of(base, metric, 'p50') is None and percentile_of(new, metric, 'p50') is None:
            continue
        rows += [row(f'{metric} {key}', percentile_of(base, metric, key), percentile_of(new, metric, key), 30)
                 for key in PERCENTILES]
    if rows:
        rows.append(f'path: base {media_path(base)}, new {media_path(new)}')
    return rows


def headline_rows(base, new):
    first, second = HEADLINES[media_path(base)], HEADLINES[media_path(new)]
    rows = [row(f'headline {key}', percentile_of(base, first, key), percentile_of(new, second, key))
            for key in PERCENTILES]
    return rows + [f'headline: base {media_path(base)} {first}, new {media_path(new)} {second}']


def host_stage_rows(base, new):
    """p50/p90 deltas, in ms, for the host stage groups both runs logged, then their shared scalars."""
    first, second = base.get('host_stages'), new.get('host_stages')
    if not first or not second:
        return []
    rows = []
    for name, group in first['groups'].items():
        other = second['groups'].get(name)
        if other:
            rows += [row(f'host.{name[:-3]} {key}', group[key] / 1000, other[key] / 1000, 30) for key in ('p50', 'p90')]
    rows += [row(f'host.{name}', value, second['scalars'][name], 30) for name, value in first['scalars'].items()
             if name in second['scalars']]
    return rows


def cpu_rows(base, new):
    first, second = ((report.get('cpu') or {}).get('roles') or {} for report in (base, new))
    return [row(f'cpu.{role} {key} %', value[key], second[role][key], 30)
            for role, value in first.items() if role in second for key in ('p50', 'max')]


def render(base, new, cross_path=False):
    header = f'{"metric (ms)":<24}' + ''.join(f'{name:>9}' for name in ('base', 'new', 'delta'))
    lines = [header] + (headline_rows(base, new) if cross_path else [])
    for metric in TIMINGS:
        for key in PERCENTILES:
            lines.append(row(f'{metric} {key}', percentile_of(base, metric, key), percentile_of(new, metric, key)))
    lines.append(f'{"medians":<24}')
    rows = [(f'rx.{name}', stat_median(base, name), stat_median(new, name)) for name in STATS]
    rows.append(('host.event_dispatch', dispatch_median(base), dispatch_median(new)))
    lines += [row(name, before, after) for name, before, after in rows]
    lines += native_rows(base, new) + dm_rows(base, new) + host_stage_rows(base, new) + cpu_rows(base, new)
    for label, report in (('base', base), ('new', new)):
        summary = report['summary']
        lines.append(f'{label}: {identity(report)}  outcomes={summary.get("outcomes")}  '
                     f'frames={summary["receiver"].get("frame_sizes")}  decoders={summary["receiver"].get("decoders")}')
    return '\n'.join(lines)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('base', type=Path, help='the earlier report')
    parser.add_argument('new', type=Path, help='the report to judge against it')
    parser.add_argument('--force', action='store_true', help='compare runs whose setups differ')
    parser.add_argument('--cross-path', type=parse_cross_path, metavar='BASE,NEW',
                        help='compare the headlines of runs on different media paths, e.g. chromium,direct_media')
    parser.add_argument('--cross-viewer', action='store_true',
                        help='compare a run of the Electron viewer with a run of the native viewer')
    parser.add_argument('--threshold-ms', type=float, default=5.0, help='a regression worsens by more than this')
    parser.add_argument('--threshold-pct', type=float, default=10.0, help='...and by more than this percentage')
    args = parser.parse_args(argv)
    base, new = (json.loads(path.read_text()) for path in (args.base, args.new))
    refusal = viewer_refusal(base, new, args.cross_viewer) or path_refusal(base, new, args.cross_path)
    if refusal:
        print(refusal, file=sys.stderr)
        return 2
    different = mismatches(base, new)
    if different:
        first, second = identities(base, new)
        print(f'The runs measured different setups ({", ".join(different)}): base {first}, new {second}.',
              file=sys.stderr)
        if not args.force:
            print('Rerun with a matching setup, or pass --force.', file=sys.stderr)
            return 2
    cross = args.cross_path is not None
    print(render(base, new, cross))
    found = regressions(base, new, threshold_ms=args.threshold_ms, threshold_pct=args.threshold_pct, cross_path=cross)
    for line in found:
        print(f'REGRESSION {line}')
    return 1 if found else 0


if __name__ == '__main__':
    sys.exit(main())
