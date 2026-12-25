#!/usr/bin/env python3
"""Evaluates the round-7 Wi-Fi rule for the Direct media LAN default (docs/latency.md, "Round-7 Wi-Fi rule
(pre-registered)", definitions D1-D7) from A/B suite files written by `latency_suite.py --rule wifi-r7`.

Validity is D2 (run_validity, which latency_suite.py also uses to decide a rerun); the slot and rerun logic, the trial
values, the percentiles and the Direct fallback signs are latency_decide.py's own. Per mode it prints the counted
pairs, n per arm, both arms' p50/p90/p99, dp50, dp90, the fallback signs, each counted run's media socket kinds and
the mode's verdict, then the decision on its last line. Exits 0 keep, 1 restrict, 2 when the input is unusable (not a
wifi-r7 suite, another platform pair, unreadable). Standard library only.
"""
import argparse
import json
import sys
from pathlib import Path

import latency_decide as decide

RULE = 'wifi-r7'
PLATFORM_PAIR = 'macos-arm64/macos'  # D1
MODES = ('key/solid', 'click/solid', 'key/busy', 'key/text')  # D1
PAIRS = 2  # D1 and D6
RUN_TRIALS = 60  # D1 and D2(b)
WIFI_SHARE = 0.5  # D2(a): the host's Wi-Fi carries at least half of the host media socket's megabytes
DP50_MAX_MS = 5.0  # D6
DP90_MAX_MS = 20.0  # D6
QUANTILES = {'p50': 0.5, 'p90': 0.9, 'p99': 0.99}  # D4: p99 is reported, not judged
RESTRICTED_ENTRY = 'wired-lan'  # D6: the viewer table entry for macos-arm64/macos when the rule restricts


class Unusable(ValueError):
    """Input the rule cannot evaluate at all (exit 2), as opposed to data that does not meet it (restrict)."""


# ---- run validity (D2) ----

def armed_event(report):
    return next((event for event in report.get('events') or () if event.get('kind') == 'armed'), {})


def media_socket_mb(report):
    """Both directions of the host's media socket: its Direct socket in the Direct arm, its busiest WebRTC socket in
    the WebRTC arm; None without one."""
    socket = ((report.get('path_hygiene') or {}).get('host') or {}).get(
        'direct' if decide.report_arm(report) == 'direct' else 'webrtc') or {}
    sizes = [decide.number(socket.get(name)) for name in ('mb_in', 'mb_out')]
    return None if None in sizes else sum(sizes)


def media_kinds(report):
    return ((report or {}).get('path_hygiene') or {}).get('media_kinds') or {}


def path_reasons(report):
    """D2(a): Wi-Fi at the host, wired at the viewer, no tee, and the host's Wi-Fi carried the media."""
    hygiene = report.get('path_hygiene')
    if not hygiene:
        return ['no path_hygiene']
    reasons = [] if decide.path_class(report) == 'wifi-lan' else [f'path class {decide.path_class(report)}']
    kinds = media_kinds(report)
    for end, wanted in (('host', 'wifi'), ('viewer', 'wired')):
        if kinds.get(end) != wanted:
            reasons.append(f'{end} media socket {kinds.get(end) or decide.UNKNOWN}, not {wanted}')
    if armed_event(report).get('tee_presenter') is True:
        reasons.append('a native-presenter tee at arming')
    wifi_mb, socket_mb = decide.number((hygiene.get('host') or {}).get('wifi_mb')), media_socket_mb(report)
    if wifi_mb is None:
        reasons.append('no host Wi-Fi megabytes')
    elif socket_mb is None:
        reasons.append('no host media socket megabytes')
    elif wifi_mb < WIFI_SHARE * socket_mb:
        reasons.append(f'host Wi-Fi carried {wifi_mb:.2f} MB, under half the host media socket\'s {socket_mb:.2f} MB')
    return reasons


def completion_reasons(report, trials):
    """D2(b) and (c)."""
    done = decide.done_event(report)
    reasons = [] if done and done.get('reason') == 'completed' else \
        [f'run ended {done.get("reason") if done else "without done"}']
    run_trials = decide.trials(report)
    attempted = len(run_trials)
    if attempted != trials:
        reasons.append(f'{attempted} attempted trials, not {trials}')
    elif attempted and all(event.get('outcome') == 'not_sent' for event in run_trials):
        reasons.append('no trials were sent (all not_sent)')
    if report.get('host_stages') is None:
        reasons.append(f'no host stages ({report.get("host_stages_reason") or "not read"})')
    return reasons


def partner_reasons(report, partner):
    """D2(d): the surface, the path class and the viewer's media socket kind of the pair's earlier valid run."""
    reasons = decide.partner_reasons(report, partner)
    if partner is not None:
        mine, theirs = media_kinds(report).get('viewer'), media_kinds(partner).get('viewer')
        if mine != theirs:
            reasons.append(f'viewer media socket {mine} differs from the pair partner ({theirs})')
    return reasons


def run_validity(report, pair_partner=None, trials=RUN_TRIALS):
    """D2 for one run, from its path record, armed event, journal end, trial count and host stages, and the pair
    partner's (the pair's earlier run, only when that is valid). Host load and the desktop checks are covariates and
    never read. `trials` is the attempted count the run must have; the rule's is RUN_TRIALS."""
    reasons = path_reasons(report) + completion_reasons(report, trials) + partner_reasons(report, pair_partner)
    return {'valid': not reasons, 'reasons': reasons}


def attempt_validity(item, partner):
    if item['report'] is None:
        return {'valid': False, 'reasons': ['run failed before writing a report']}
    return run_validity(item['report'], partner)


# ---- inputs ----

def load_attempts(paths):
    """Every attempt of the suite files, refusing a file that is not a wifi-r7 suite of the rule's platform pair."""
    attempts = []
    for path in paths:
        try:
            suite = json.loads(Path(path).read_text())
        except (OSError, ValueError) as error:
            raise Unusable(f'cannot read {path}: {error}') from None
        if not isinstance(suite, dict) or suite.get('rule') != RULE:
            raise Unusable(f'{path} is not a {RULE} suite (latency_suite.py --rule {RULE})')
        try:
            found = decide.attempts_from_suite(path)
        except (OSError, ValueError) as error:
            raise Unusable(str(error)) from None
        platforms = {item['platform_pair'] for item in found} | {suite.get('platform_pair') or decide.UNKNOWN}
        if platforms != {PLATFORM_PAIR}:
            raise Unusable(f'{path} measured {", ".join(sorted(platforms))}; the rule covers {PLATFORM_PAIR} only')
        attempts += found
    return attempts


# ---- per mode (D3-D6) ----

def arm_stats(runs, arm):
    values = [value for item in runs for value in decide.trial_values(item['report'], arm)[0]]
    stats = {name: decide.percentile(values, q) for name, q in QUANTILES.items()} if values else \
        dict.fromkeys(QUANTILES)
    return stats, len(values)


def fallback_signs(items):
    """D5 over every attempted Direct run of the mode, valid or not."""
    return [f'{sign} ({item["slot"]} attempt {item["attempt"]})' for item in items
            if item['arm'] == 'direct' and item['report'] for sign in decide.direct_signs(item)]


def evaluate_mode(mode, items):
    items = sorted(items, key=lambda item: item['order'])
    judged, by_class = decide.judge_pairs(items, validity=attempt_validity)
    counted = sorted((pair for pairs in by_class.values() for pair in pairs), key=lambda pair: pair[0])
    entry = {'mode': mode, 'counted_pairs': len(counted), 'attempted': len(items),
             'invalid': sum(1 for item in items if not judged[id(item)]['valid'])}
    for arm in decide.ARMS:
        entry[arm], count = arm_stats([runs[arm] for _, runs in counted], arm)
        entry.setdefault('n', {})[arm] = count
    for name in ('p50', 'p90'):
        direct_val, webrtc_val = entry['direct'][name], entry['webrtc'][name]
        entry[f'd{name}'] = direct_val - webrtc_val if direct_val is not None and webrtc_val is not None else None
    entry['fallback_signs'] = fallback_signs(items)
    entry['media_sockets'] = [{'pair': pair, 'arm': arm, **{end: media_kinds(runs[arm]['report']).get(end)
                                                           for end in ('viewer', 'host')}}
                              for pair, runs in counted for arm in decide.ARMS]
    entry['attempts'] = [{'slot': item['slot'], 'attempt': item['attempt'], **judged[id(item)]} for item in items]
    entry['reasons'] = keep_failures(entry)
    entry['verdict'] = 'restrict' if entry['reasons'] else 'keep'
    return entry


def keep_failures(entry):
    """Why the mode fails D6's keep condition; none means keep."""
    reasons = [] if entry['counted_pairs'] >= PAIRS else [f'{entry["counted_pairs"]} counted pairs, not {PAIRS}']
    for name, limit in (('dp50', DP50_MAX_MS), ('dp90', DP90_MAX_MS)):
        value = entry[name]
        if value is None:
            reasons.append(f'{name} is missing (no measured trials)')
        elif not value <= limit:
            reasons.append(f'{name} {value:+.1f} ms is above +{limit:.1f}')
    if entry['fallback_signs']:
        reasons.append(f'{len(entry["fallback_signs"])} Direct fallback signs')
    return reasons


def evaluate(attempts):
    """D6 per mode of D1, then the decision: keep only when every mode keeps. A mode with no attempt restricts (D7)."""
    modes = {mode: evaluate_mode(mode, [item for item in attempts if item['mode'] == mode]) for mode in MODES}
    keep = all(entry['verdict'] == 'keep' for entry in modes.values())
    return {'rule': RULE, 'platform_pair': PLATFORM_PAIR, 'modes': modes, 'decision': 'keep' if keep else 'restrict',
            'table_entry': 'lan' if keep else RESTRICTED_ENTRY,
            'ignored_modes': sorted({item['mode'] for item in attempts} - set(MODES))}


# ---- output ----

def ms(value):
    return '-' if value is None else f'{value:.1f}'


def signed(value):
    return '-' if value is None else f'{value:+.1f}'


def mode_lines(entry):
    arms = '  '.join(f'{arm} p50/p90/p99 {"/".join(ms(entry[arm][name]) for name in QUANTILES)} (n {entry["n"][arm]})'
                     for arm in decide.ARMS)
    sockets = ', '.join(f'#{item["pair"]} {item["arm"]} {item["viewer"]}/{item["host"]}'
                        for item in entry['media_sockets'])
    lines = [f'{entry["mode"]}: {entry["verdict"].upper()}  {entry["counted_pairs"]} counted pairs, '
             f'{entry["attempted"]} attempts, {entry["invalid"]} invalid',
             f'  {arms}', f'  dp50 {signed(entry["dp50"])}  dp90 {signed(entry["dp90"])}',
             f'  fallback signs: {"; ".join(entry["fallback_signs"]) or "none"}',
             f'  media sockets (viewer/host): {sockets or "none counted"}']
    if entry['reasons']:
        lines.append(f'  restrict: {"; ".join(entry["reasons"])}')
    lines += [f'    {item["slot"]} #{item["attempt"]} invalid: {"; ".join(item["reasons"])}'
              for item in entry['attempts'] if not item['valid']]
    return lines


def render(result):
    lines = [f'Round-7 Wi-Fi rule ({RULE}, {PLATFORM_PAIR}; ms; Direct to the glass, WebRTC to Chromium\'s display '
             'estimate; dp = Direct - WebRTC)']
    for entry in result['modes'].values():
        lines += mode_lines(entry)
    if result['ignored_modes']:
        lines.append(f'not modes of the rule, ignored: {", ".join(result["ignored_modes"])}')
    decision = 'keep' if result['decision'] == 'keep' else f'restrict ({RESTRICTED_ENTRY})'
    lines.append(f'{RULE} decision: {decision}')
    return '\n'.join(lines)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--ab', action='append', required=True, metavar='SUITE.json',
                        help='an A/B suite file from latency_suite.py --rule wifi-r7 (repeat for a continued suite)')
    parser.add_argument('--json', metavar='OUT', help='also write the result as JSON')
    args = parser.parse_args(argv)
    try:
        attempts = load_attempts(args.ab)
    except Unusable as error:
        print(f'unusable input: {error}', file=sys.stderr)
        return 2
    result = evaluate(attempts)
    print(render(result))
    if args.json:
        Path(args.json).write_text(json.dumps(result, indent=1) + '\n')
    return 0 if result['decision'] == 'keep' else 1


if __name__ == '__main__':
    sys.exit(main())
