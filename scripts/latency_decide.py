#!/usr/bin/env python3
"""Evaluates the pre-registered default-on rule for RDX Direct (docs/latency.md, "Default-on decision
(pre-registered)", revision 2) from A/B suite files or plain run reports.

Validity is decided here from recorded non-latency fields only (run_validity, which latency_suite.py also uses to
decide a rerun). Each trial contributes its arm's headline, or the run's timeout_ms when it timed out or lacks the
headline; not_sent trials are left out and counted. Confidence intervals come from a two-stage cluster bootstrap with
a fixed seed and draw order, so a result is reproducible. Standard library only. `--diagnostic` computes the criteria
while ignoring validity, attempt accounting and sample size, for the baseline, and never decides. Exits 0 when
evaluated, 2 on insufficient or invalid input.
"""
import argparse
import json
import random
import re
import sys
from pathlib import Path

# ---- the rule's constants (section numbers refer to the rule) ----

RUN_TRIALS = 100  # section 3: each run attempts 100 trials
MIN_PAIRS = 3  # sections 3 and 8: a class is evaluated in a mode only with 3 counted pairs
EXTEND_PAIRS = 2  # section 6: the one-time extension adds 2 A/B pairs
SLOT_ATTEMPTS = 2  # section 4: only an invalid run is rerun, once, in its slot
INVALID_SHARE = (1, 4)  # section 4: more than 1/4 of attempted runs invalid makes a class and mode INVALID
MAX_HOST_LOAD = 4.0  # section 4(b)
MAX_PROBE_MEDIAN_MS = 12.0  # section 4(c)
SEED = 20261001  # section 5
RESAMPLES = 10_000  # section 5
CI_BOUNDS = (0.025, 0.975)  # section 5
QUANTILES = (0.5, 0.9, 0.99)
WIN_X_MS = 5.0  # section 6: X
NOT_WORSE_Z_MS = 5.0  # section 6: Z, with the interval's upper bound at most 2Z
TAILS_MS = {'wired-lan': (10.0, 25.0), 'tailscale': (10.0, 25.0), 'wifi-lan': (20.0, 50.0)}  # section 6: (Y90, Y99)
TIMEOUT_SHARE_MARGIN = 0.01  # section 6, ROBUST: one percentage point
MODES = ('key/solid', 'click/solid', 'key/text', 'key/busy', 'move/solid')  # section 3
PATH_CLASSES = ('wired-lan', 'wifi-lan', 'tailscale')
RUNTIME_CLASSES = {'lan': ('wired-lan', 'wifi-lan'), 'tailscale': ('tailscale',)}  # section 1
ARMS = ('direct', 'webrtc')
# Section 7, G1: the viewer faults and the parameter each is run with.
FALLBACK_FAULTS = {'drop_all': None, 'drop_ratio': 40, 'size_ceiling': 1000, 'decode_error': None}
# Section 7, G2 tolerances: text PSNR in dB, colour patches in code values.
TEXT_PSNR_TOLERANCE_DB = 0.1
COLOUR_TOLERANCE = 2
WEBRTC_PSNR_TOLERANCE_DB = 0.5
ENCODER_SIZES = ('1188x768', '1920x1240')
WEBRTC_SIZES = ('1280x828', '1920x1240')
UNKNOWN = 'unknown'


def number(value):
    return value if isinstance(value, (int, float)) and not isinstance(value, bool) else None


def percentile(values, q):
    """Linear interpolation at (n - 1) * q, numpy's default."""
    if not values:
        raise ValueError('percentile requires at least one value')
    ordered = sorted(values)
    position = (len(ordered) - 1) * q
    lower = int(position)
    upper = min(lower + 1, len(ordered) - 1)
    return ordered[lower] + (ordered[upper] - ordered[lower]) * (position - lower)


# ---- per-trial values (section 2) ----

def headline(event, arm):
    if arm == 'direct':
        direct = event.get('direct_media')
        if isinstance(direct, dict) and direct.get('matched') == 'luma':
            return number(direct.get('glass_ms'))
        return None
    return number((event.get('first') or {}).get('display_ms'))


def trials(report):
    return [event for event in report.get('events') or () if event.get('kind') == 'trial']


def trial_values(report, arm):
    """(values, counts): each trial's headline for `arm`, or the run's timeout_ms when it timed out or has no headline;
    a not_sent trial adds nothing. A trial marked invalid (hidden window) counts like a timeout, as the reference does."""
    timeout = float(report['timeout_ms'])
    values, counts = [], {'ok': 0, 'timeout': 0, 'unmeasured': 0, 'not_sent': 0}
    for event in trials(report):
        outcome = event.get('outcome')
        if outcome == 'not_sent':
            counts['not_sent'] += 1
            continue
        value = headline(event, arm) if outcome == 'ok' else None
        if outcome != 'ok':
            counts['timeout'] += 1
        else:
            counts['ok' if value is not None else 'unmeasured'] += 1
        values.append(value if value is not None else timeout)
    return values, counts


def timed_out(item):
    """(timed out, counted) trials of a run: a trial without its arm's headline counts as timed out."""
    _, counts = trial_values(item['report'], item['arm'])
    return counts['timeout'] + counts['unmeasured'], counts['timeout'] + counts['unmeasured'] + counts['ok']


# ---- cluster bootstrap (section 5) ----

def draw(rng, runs):
    """As many runs as there are, with replacement, then as many trials as each drawn run has, pooled."""
    pooled = []
    for _ in runs:
        run = runs[rng.randrange(len(runs))]
        pooled.extend(run[rng.randrange(len(run))] for _ in run)
    return pooled


def cluster_ci(rng, direct_runs, webrtc_runs, resamples):
    """{q: (low, high)} of Direct q - WebRTC q; per replicate the Direct arm is drawn first, then WebRTC."""
    differences = {q: [] for q in QUANTILES}
    for _ in range(resamples):
        direct, webrtc = draw(rng, direct_runs), draw(rng, webrtc_runs)
        for q in QUANTILES:
            differences[q].append(percentile(direct, q) - percentile(webrtc, q))
    return {q: tuple(percentile(differences[q], bound) for bound in CI_BOUNDS) for q in QUANTILES}


def ranks(values):
    ordered = sorted(range(len(values)), key=lambda index: values[index])
    result = [0.0] * len(values)
    start = 0
    while start < len(ordered):
        end = start
        while end + 1 < len(ordered) and values[ordered[end + 1]] == values[ordered[start]]:
            end += 1
        for index in ordered[start:end + 1]:
            result[index] = (start + end) / 2 + 1
        start = end + 1
    return result


def spearman(xs, ys):
    """Spearman's rank correlation, ties averaged; None below 3 points or without variance. Reported only."""
    if len(xs) < 3:
        return None
    rx, ry = ranks(xs), ranks(ys)
    mx, my = sum(rx) / len(rx), sum(ry) / len(ry)
    sxy = sum((a - mx) * (b - my) for a, b in zip(rx, ry))
    sxx, syy = sum((a - mx) ** 2 for a in rx), sum((b - my) ** 2 for b in ry)
    return None if not sxx or not syy else sxy / (sxx * syy) ** 0.5


# ---- run validity (section 4), from non-latency fields only ----

def surface_key(report):
    surface = report.get('surface') or (report.get('summary') or {}).get('surface') or {}
    return (surface.get('width'), surface.get('height')) if surface else None


def path_class(report):
    return ((report or {}).get('path_hygiene') or {}).get('path_class') or UNKNOWN


def done_event(report):
    return next((event for event in report.get('events') or () if event.get('kind') == 'done'), None)


def path_reasons(report):
    hygiene = report.get('path_hygiene')
    if not hygiene:
        return ['no path_hygiene']
    reasons = [] if hygiene.get('path_class') in PATH_CLASSES else [f'path class {hygiene.get("path_class") or UNKNOWN}']
    load = report.get('host_load') or {}
    for when in ('start', 'end'):
        value = number(load.get(when))
        if value is None:
            reasons.append(f'no host load at run {when}')
        elif value > MAX_HOST_LOAD:
            reasons.append(f'host load {value:.2f} at run {when}, over {MAX_HOST_LOAD:.1f}')
    return reasons


def desktop_reasons(report):
    desktop = report.get('desktop')
    if not desktop:
        return ['no desktop check']
    reasons = []
    for when in ('before', 'after'):
        check = desktop.get(when) or {}
        median = number(check.get('median_ms'))
        if check.get('probe_error'):
            reasons.append(f'desktop check {when}: {check["probe_error"]}')
        elif median is None:
            reasons.append(f'no desktop check {when}')
        elif median > MAX_PROBE_MEDIAN_MS:
            reasons.append(f'desktop check {when}: median {median:.1f} ms, over {MAX_PROBE_MEDIAN_MS:.0f} ms')
    return reasons


def completion_reasons(report):
    reasons = []
    done = done_event(report)
    if not done or done.get('reason') != 'completed':
        reasons.append(f'run ended {done.get("reason") if done else "without done"}')
    run_trials = trials(report)
    attempted = len(run_trials)
    if attempted != RUN_TRIALS:
        reasons.append(f'{attempted} attempted trials, not {RUN_TRIALS}')
    elif attempted and all(event.get('outcome') == 'not_sent' for event in run_trials):
        reasons.append('no trials were sent (all not_sent)')
    if report.get('host_stages') is None:
        reasons.append(f'no host stages ({report.get("host_stages_reason") or "not read"})')
    return reasons


def partner_reasons(report, partner):
    if partner is None:
        return []
    reasons = [] if surface_key(report) == surface_key(partner) else ['surface differs from the pair partner']
    if path_class(report) != path_class(partner):
        reasons.append(f'path class {path_class(report)} differs from the pair partner ({path_class(partner)})')
    return reasons


def run_validity(report, pair_partner=None):
    """Section 4 (a)-(d) for one run. It reads the path record, host load, desktop checks, how the journal ended, how
    many trials were attempted, whether host stages were read and the partner's surface and path class; never a
    latency value, a trial outcome or a covariate. Pass `pair_partner` (the pair's earlier run) only when it is valid."""
    reasons = (path_reasons(report) + desktop_reasons(report) + completion_reasons(report)
               + partner_reasons(report, pair_partner))
    return {'valid': not reasons, 'reasons': reasons}


# ---- inputs ----

def infer_runtime_class(report):
    """The runtime class the viewer observed: the remote class of the WebRTC pair most trials used."""
    paths = (report.get('summary') or {}).get('paths') or {}
    if not paths:
        return UNKNOWN
    remote = max(paths, key=paths.get).split('->', 1)[-1].split('/', 1)[0].split(' ', 1)[0]
    return 'tailscale' if remote == 'tailscale' else 'lan' if remote not in ('', UNKNOWN) else UNKNOWN


def report_arm(report):
    if report.get('arm') in ARMS:
        return report['arm']
    label = report.get('label') or ''
    return 'direct' if '-on-' in label else 'webrtc' if '-off-' in label else None


def report_pair(report):
    if isinstance(report.get('pair'), int):
        return report['pair']
    match = re.search(r'-(\d+)$', report.get('label') or '')
    return int(match.group(1)) if match else None


def attempt_number(value):
    """A plain report without one is its slot's first attempt."""
    if value is None:
        return 1
    if isinstance(value, int) and not isinstance(value, bool):
        return value
    raise ValueError(f'attempt {value!r} is not a whole number')


def attempt_record(report, *, order, arm=None, pair=None, attempt=None, runtime_class=None, mode=None, extension=None):
    arm, pair = arm or report_arm(report), pair if pair is not None else report_pair(report)
    mode = mode or f'{report.get("input")}/{report.get("pattern")}'
    attempt = attempt_number(attempt if attempt is not None else report.get('attempt'))
    return {'report': report, 'arm': arm, 'pair': pair, 'attempt': attempt, 'mode': mode,
            'slot': report.get('slot') or f'{mode}#{pair}/{arm}',
            'runtime_class': runtime_class or report.get('runtime_class') or infer_runtime_class(report),
            'platform_pair': report.get('platform_pair') or UNKNOWN,
            'extension': bool(report.get('extension') if extension is None else extension),
            'order': (report.get('started_at') or '', order)}


def attempts_from_reports(reports):
    """One attempt per report that names its arm and pair; anything else is not a run of an A/B design."""
    found = []
    for order, report in enumerate(reports):
        if isinstance(report, dict) and 'events' in report and report_arm(report) and report_pair(report) is not None:
            found.append(attempt_record(report, order=order))
    return found


def load_reports(directory):
    reports = []
    for path in sorted(Path(directory).glob('*.json')):
        try:
            reports.append(json.loads(path.read_text()))
        except (OSError, json.JSONDecodeError):
            continue
    return reports


def attempts_from_suite(path):
    """The suite's attempt list, every attempt with its report; a run that failed before writing one has none. The
    platform pair is the suite's (one viewer, one host), so an attempt without a report stays in its group. Attempts
    are ordered by the suite's start time, then their place in its list, so when two suite files share a slot the
    earlier suite's runs come first whatever the order of the arguments."""
    suite = json.loads(Path(path).read_text())
    if suite.get('kind') != 'latency_ab_suite':
        raise ValueError(f'{path} is not an A/B suite')
    found = []
    for index, item in enumerate(suite.get('attempts') or ()):
        if item.get('arm') not in ARMS or not isinstance(item.get('pair'), int) or not item.get('mode'):
            raise ValueError(f'{path}: attempt {index + 1} does not name its arm, pair and mode')
        report = load_attempt_report(Path(path).parent, item.get('report'))
        record = attempt_record(report or {}, order=index, arm=item['arm'], pair=item['pair'],
                                attempt=item.get('attempt'), runtime_class=item.get('runtime_class'), mode=item['mode'],
                                extension=item.get('extension'))
        record['report'] = report
        record['slot'] = item.get('slot') or record['slot']
        record['platform_pair'] = item.get('platform_pair') or suite.get('platform_pair') or record['platform_pair']
        record['order'] = (suite.get('started_at') or '', index)
        found.append(record)
    return found


def report_path(directory, name):
    """A report path as a suite file recorded it: absolute, relative to the suite file's directory, or, for suites
    that stored it relative to the directory they ran in, the file of that name next to the suite file."""
    path = Path(name) if Path(name).is_absolute() else Path(directory) / name
    return path if path.exists() else Path(directory) / Path(name).name


def load_attempt_report(directory, name):
    if not name:
        return None
    path = report_path(directory, name)
    try:
        return json.loads(path.read_text())
    except (OSError, json.JSONDecodeError):
        return None


# ---- attempt accounting (sections 4 and 8) ----

def judge_pair(attempts, validity=None):
    """Validity of every attempt of one pair index, and the counted pair or None. The arm that started first is
    judged alone; the other arm's attempts against its final run when that is valid. `validity(item, partner)` judges
    one attempt (attempt_validity by default; latency_wifi_rule.py passes the round-7 rule's)."""
    first = min(attempts, key=lambda item: item['order'])['arm']
    second = 'webrtc' if first == 'direct' else 'direct'
    judged = {}
    anchor = judge_slot([item for item in attempts if item['arm'] == first], None, judged, validity)
    partner = anchor['report'] if anchor and judged[id(anchor)]['valid'] else None
    finals = {first: anchor,
              second: judge_slot([item for item in attempts if item['arm'] == second], partner, judged, validity)}
    counted = None
    if all(finals[arm] and judged[id(finals[arm])]['valid'] for arm in ARMS):
        counted = {arm: finals[arm] for arm in ARMS}
    return judged, counted


def judge_slot(items, partner, judged, validity=None):
    """Judges one slot's attempts, in attempt order, into `judged` and returns its final attempt, or None. Only an
    invalid run is rerun, once: the final attempt is the first valid one, or else the second. A rerun of a valid run,
    and any attempt past the second by number or by position, is invalid and never final."""
    final, judge = None, validity or attempt_validity
    for position, item in enumerate(sorted(items, key=lambda item: (item['attempt'], item['order']))):
        result = judge(item, partner)
        if position >= SLOT_ATTEMPTS or item['attempt'] > SLOT_ATTEMPTS:
            result = demoted(result, f'beyond the {SLOT_ATTEMPTS} attempts a slot allows')
        elif final is not None and judged[id(final)]['valid']:
            result = demoted(result, 'a rerun of a valid run in its slot')
        else:
            final = item
        judged[id(item)] = result
    return final


def demoted(validity, reason):
    return {'valid': False, 'reasons': validity['reasons'] + [reason]}


def attempt_validity(item, partner):
    if item['report'] is None:
        return {'valid': False, 'reasons': ['run failed before writing a report']}
    return run_validity(item['report'], partner)


def judge_pairs(attempts, validity=None):
    """Validity per attempt, and the counted pairs per path class in pair order."""
    judged, counted = {}, {}
    for pair in sorted({item['pair'] for item in attempts}):
        verdicts, runs = judge_pair([item for item in attempts if item['pair'] == pair], validity)
        judged.update(verdicts)
        if runs:
            counted.setdefault(path_class(runs['direct']['report']), []).append((pair, runs))
    return judged, counted


def account(attempts, judged, counted, design_pairs):
    """Attempt accounting for one (platform pair, runtime class, mode) from its judged attempts: INVALID when more
    than a quarter of the attempted runs were invalid."""
    invalid = sum(1 for item in attempts if not judged[id(item)]['valid'])
    reasons = []
    for item in attempts:
        reasons += [reason for reason in judged[id(item)]['reasons'] if reason not in reasons]
    if design_pairs < MIN_PAIRS:
        reasons.append(f'{design_pairs} pairs, not {MIN_PAIRS}')
    status = 'INVALID' if invalid * INVALID_SHARE[1] > len(attempts) * INVALID_SHARE[0] else 'EVALUATED'
    return {'status': status, 'attempted': len(attempts), 'invalid': invalid, 'pairs': design_pairs,
            'counted': counted, 'reasons': reasons, 'judged': judged}


# ---- criteria per mode (section 6) ----

def run_p50(item):
    values = trial_values(item['report'], item['arm'])[0]
    return percentile(values, 0.5) if values else None


def dq_block(value, interval):
    return {'value': value, 'ci': list(interval)}


DQ_NAMES = {0.5: 'dp50', 0.9: 'dp90', 0.99: 'dp99'}


def statistics(runs, resamples):
    """{arm: attempts in draw order}: the pooled per-trial values, the point differences and their cluster intervals,
    from a fresh generator seeded for this (platform pair, path class, mode)."""
    values = {arm: [trial_values(item['report'], arm)[0] for item in runs[arm]] for arm in ARMS}
    values = {arm: [run for run in arm_runs if run] for arm, arm_runs in values.items()}
    if not all(values.values()):
        raise ValueError('cannot compute statistics: an arm has no measured trials')
    pooled = {arm: [value for run in arm_runs for value in run] for arm, arm_runs in values.items()}
    intervals = cluster_ci(random.Random(SEED), values['direct'], values['webrtc'], resamples)
    result = {DQ_NAMES[q]: dq_block(percentile(pooled['direct'], q) - percentile(pooled['webrtc'], q), intervals[q])
              for q in QUANTILES}
    result['n'] = {arm: len(arm_values) for arm, arm_values in pooled.items()}
    return result


def win(stats, counted):
    dp50 = stats['dp50']
    losing = []
    for pair, runs in counted:
        direct, webrtc = run_p50(runs['direct']), run_p50(runs['webrtc'])
        if direct is None or webrtc is None or not direct < webrtc:
            losing.append(pair)
    reasons = []
    if not dp50['value'] <= -WIN_X_MS:
        reasons.append(f'dp50 {dp50["value"]:+.1f} is above -{WIN_X_MS:.0f}')
    if not dp50['ci'][1] < 0:
        reasons.append(f'the upper bound {dp50["ci"][1]:+.1f} is not below 0')
    if losing:
        reasons.append('Direct p50 not below WebRTC in pair ' + ', '.join(str(pair) for pair in losing))
    return verdict(reasons)


def not_worse(stats):
    dp50, reasons = stats['dp50'], []
    if not dp50['value'] <= NOT_WORSE_Z_MS:
        reasons.append(f'dp50 {dp50["value"]:+.1f} is above +{NOT_WORSE_Z_MS:.0f}')
    if not dp50['ci'][1] <= 2 * NOT_WORSE_Z_MS:
        reasons.append(f'the upper bound {dp50["ci"][1]:+.1f} is above +{2 * NOT_WORSE_Z_MS:.0f}')
    return verdict(reasons)


def tails(stats, cls, was_extended):
    """TAILS, or EXTEND when every failing statistic's threshold lies inside its interval and the class and mode have
    not been extended yet."""
    limits = dict(zip(('dp90', 'dp99'), TAILS_MS[cls]))
    failing = [name for name, limit in limits.items() if not stats[name]['value'] <= limit]
    reasons = [f'{name} {stats[name]["value"]:+.1f} is above +{limits[name]:.0f}' for name in failing]
    borderline = failing and all(stats[name]['ci'][0] <= limits[name] <= stats[name]['ci'][1] for name in failing)
    if borderline and not was_extended:
        return {'verdict': 'EXTEND', 'reason': '; '.join(reasons) + f'; run {EXTEND_PAIRS} more A/B pairs once'}
    return verdict(reasons)


def verdict(reasons):
    return {'verdict': 'FAIL' if reasons else 'PASS', 'reason': '; '.join(reasons)}


def direct_signs(item):
    """Why one attempted Direct run shows a Direct failure or fallback, from its host and viewer records."""
    report, signs = item['report'], []
    stages = report.get('host_stages')
    if stages is not None and (number((stages.get('scalars') or {}).get('dm_failures')) or 0) > 0:
        signs.append('host dm_failures')
    if any(event.get('kind') == 'dm_fallback' for event in report.get('events') or ()):
        signs.append('dm_fallback')
    done = done_event(report)
    if done and done.get('reason') == 'direct_media_never_presented':
        signs.append('Direct media never presented')
    run_trials = trials(report)
    if any(not isinstance(event.get('direct_media'), dict) for event in run_trials):
        signs.append('a trial measured through <video>')
    if run_trials and (not done or done.get('reason') != 'completed'):
        signs.append('a Direct run that started trials did not complete')
    return signs


def robust(attempts):
    """ROBUST over every attempted run of the runtime class and mode, valid or not."""
    reported = [item for item in attempts if item['report']]
    reasons = []
    for item in reported:
        if item['arm'] == 'direct':
            reasons += [f'{sign} ({item["slot"]} attempt {item["attempt"]})' for sign in direct_signs(item)]
    shares = {}
    for arm in ARMS:
        counts = [timed_out(item) for item in reported if item['arm'] == arm]
        total = sum(counted for _, counted in counts)
        shares[arm] = sum(out for out, _ in counts) / total if total else 0.0
    if shares['direct'] > shares['webrtc'] + TIMEOUT_SHARE_MARGIN + 1e-12:
        reasons.append(f'timed-out share {shares["direct"]:.1%} against WebRTC {shares["webrtc"]:.1%}')
    return {**verdict(reasons), 'timed_out_share': {arm: round(share, 6) for arm, share in shares.items()}}


def covariates(item):
    report = item['report'] or {}
    desktop = report.get('desktop') or {}
    load = ((report.get('summary') or {}).get('direct_media') or {}).get('desktop_load') or {}
    check = lambda when, key: (desktop.get(when) or {}).get(key)  # noqa: E731
    return {'probe_median_ms': [check('before', 'median_ms'), check('after', 'median_ms')],
            'windowserver_cpu': [check('before', 'windowserver_cpu'), check('after', 'windowserver_cpu')],
            'onscreen_normal_windows': [check('before', 'onscreen_normal_windows'), check('after', 'onscreen_normal_windows')],
            'dm_slow_share': load.get('slow_share')}


def evaluate_class(cls, counted, attempts, accounting, resamples, platform, mode, was_extended):
    """The criteria for one (platform pair, path class, mode), or why it is not evaluated."""
    entry = {'platform_pair': platform, 'path_class': cls, 'mode': mode, 'counted_pairs': len(counted), 'reasons': []}
    if accounting['status'] == 'INVALID':
        return {**entry, 'status': 'INVALID', 'reasons': ['more than a quarter of the attempted runs are invalid']}
    if len(counted) < MIN_PAIRS or cls not in TAILS_MS:
        return {**entry, 'status': 'UNEVALUATED', 'reasons': [f'{len(counted)} counted pairs, not {MIN_PAIRS}']}
    stats = statistics({arm: [pair[arm] for _, pair in counted] for arm in ARMS}, resamples)
    criteria = {**stats, 'WIN': win(stats, counted), 'NOT_WORSE': not_worse(stats),
                'TAILS': tails(stats, cls, was_extended), 'ROBUST': robust(attempts)}
    directs = [pair['direct'] for _, pair in counted]
    shares = [covariates(item)['dm_slow_share'] for item in directs]
    usable = [(share, p50) for share, item in zip(shares, directs)
              if number(share) is not None and (p50 := run_p50(item)) is not None]
    rho = spearman([share for share, _ in usable], [p50 for _, p50 in usable])
    return {**entry, 'status': 'EVALUATED', 'criteria': criteria, 'spearman_slow_share_p50': rho}


# ---- decision (section 8) ----

def meets(classes, cls, mode, names):
    entry = classes.get((cls, mode))
    return bool(entry and entry['status'] == 'EVALUATED'
                and all(entry['criteria'][name]['verdict'] == 'PASS' for name in names))


def evaluable(classes, cls, mode):
    entry = classes.get((cls, mode))
    return bool(entry and entry['status'] == 'EVALUATED')


def lan_verdict(classes, wired_measured, tailscale_no_regression):
    primary = 'wired-lan' if wired_measured else 'wifi-lan'
    reasons = []
    for mode in MODES:
        if not meets(classes, primary, mode, ('WIN', 'TAILS', 'ROBUST')):
            reasons.append(f'{primary} does not meet WIN, TAILS and ROBUST in {mode}')
        for other in RUNTIME_CLASSES['lan']:
            if other != primary and evaluable(classes, other, mode) and \
                    not meets(classes, other, mode, ('NOT_WORSE', 'TAILS', 'ROBUST')):
                reasons.append(f'{other} does not meet NOT-WORSE, TAILS and ROBUST in {mode}')
    if not wired_measured and not tailscale_no_regression:
        reasons.append('wired-lan is unmeasured and Tailscale no-regression does not pass')
    return {'passed': not reasons, 'primary': primary, 'reason': '; '.join(reasons)}


def counted_pairs(classes, cls, mode):
    entry = classes.get((cls, mode))
    return entry['counted_pairs'] if entry else 0


def decide_platform(classes, gates):
    # Section 8: wired-lan is the LAN primary class once every mode has 3 counted wired-lan pairs.
    wired_measured = all(counted_pairs(classes, 'wired-lan', mode) >= MIN_PAIRS for mode in MODES)
    no_regression = all(meets(classes, 'tailscale', mode, ('NOT_WORSE', 'TAILS', 'ROBUST')) for mode in MODES)
    tailscale_wins = all(meets(classes, 'tailscale', mode, ('WIN', 'TAILS', 'ROBUST')) for mode in MODES)
    lan = lan_verdict(classes, wired_measured, no_regression)
    measured = {runtime: any(cls in RUNTIME_CLASSES[runtime] for cls, _ in classes) for runtime in RUNTIME_CLASSES}
    state = lambda passed, runtime: 'PASS' if passed else 'FAIL' if measured[runtime] else 'not measured'  # noqa: E731
    verdicts = [f'lan: {state(lan["passed"], "lan")} (primary {lan["primary"]})',
                f'tailscale no-regression: {state(no_regression, "tailscale")}',
                f'tailscale win: {state(tailscale_wins, "tailscale")}']
    if not wired_measured:
        verdicts.append('wired-lan: unmeasured')
    failed_gates = [name.upper() for name in ('g1', 'g2') if not gates[name]['passed']]
    if failed_gates:
        decision, reason = 'off', ' and '.join(failed_gates) + ' did not pass'
    elif lan['passed'] and no_regression:
        decision, reason = 'global', 'LAN passes and Tailscale no-regression passes'
    elif lan['passed'] and lan['primary'] == 'wired-lan':
        decision, reason = 'lan-only', 'LAN passes on wired-lan; Tailscale no-regression fails or was not measured'
    elif tailscale_wins and not lan['passed']:
        decision, reason = 'tailscale-only', 'Tailscale wins and LAN fails'
    else:
        decision, reason = 'off', 'no enabling outcome'
    return {'decision': decision, 'reason': reason, 'verdicts': verdicts, 'lan': lan,
            'tailscale_no_regression': no_regression, 'tailscale_wins': tailscale_wins}


# ---- the design's pairs, then the one-time extension (sections 4 and 6) ----

def evaluate_design(platform, runtime, mode, attempts, resamples, was_extended):
    """(accounting, {path class: entry}) for one (platform pair, runtime class, mode) from `attempts`."""
    judged, counted = judge_pairs(attempts)
    accounting = account(attempts, judged, counted, len({item['pair'] for item in attempts}))
    return accounting, {cls: evaluate_class(cls, counted.get(cls, []), attempts, accounting, resamples, platform, mode,
                                            was_extended)
                        for cls in RUNTIME_CLASSES.get(runtime, ())}


def asks_extension(entry):
    return entry['status'] == 'EVALUATED' and entry['criteria']['TAILS']['verdict'] == 'EXTEND'


def evaluate_group(platform, runtime, mode, items, resamples):
    """The design's pairs are evaluated first. Extension pairs are admitted only for the path classes whose TAILS
    asked for them there; then every criterion is evaluated again on all pairs, and the accounting and ROBUST cover
    every attempt. Any extension attempt spends the extension, so TAILS never asks twice."""
    design = [item for item in items if not item['extension']]
    extension = [item for item in items if item['extension']]
    accounting, entries = evaluate_design(platform, runtime, mode, design, resamples, False)
    if not extension:
        return accounting, entries
    asked = [cls for cls, entry in entries.items() if asks_extension(entry)]
    judged, added = admit_extension(extension, asked, {item['pair'] for item in design})
    counted = {cls: sorted(accounting['counted'].get(cls, []) + added.get(cls, []), key=lambda pair: pair[0])
               for cls in {**accounting['counted'], **added}}
    final = account(items, {**accounting['judged'], **judged}, counted, accounting['pairs'])
    return final, {cls: evaluate_class(cls, counted.get(cls, []), items, final, resamples, platform, mode, True)
                   for cls in RUNTIME_CLASSES.get(runtime, ())}


def admit_extension(extension, asked, design_pairs):
    """(judged, counted) for the extension's attempts. A refused extension leaves every attempt invalid and adds no
    pair; an admitted one counts only its pairs on a class that asked, and a pair on another class is invalid."""
    judged, counted = judge_pairs(extension)
    refusal = extension_refusal(asked, {item['pair'] for item in extension}, design_pairs)
    if refusal:
        return {id(item): demoted(judged[id(item)], refusal) for item in extension}, {}
    for cls in [cls for cls in counted if cls not in asked]:
        for _, runs in counted.pop(cls):
            for item in runs.values():
                judged[id(item)] = demoted(judged[id(item)], f'an extension pair on {cls}, which did not ask for one')
    return judged, counted


def extension_refusal(asked, pairs, design_pairs):
    if not asked:
        return 'an extension TAILS did not ask for'
    if len(pairs) != EXTEND_PAIRS:
        return f'{len(pairs)} extension pair{"" if len(pairs) == 1 else "s"}, not {EXTEND_PAIRS}'
    if pairs & design_pairs:
        return 'an extension pair reuses a pair number of the design'
    return None


def extension_requests(attempts, runtime, mode, resamples=RESAMPLES):
    """The (platform pair, path class) entries of `runtime` and `mode` whose TAILS, from the design's pairs alone,
    asks for the one-time extension. latency_suite.py asks before it extends."""
    asked = []
    for (platform, group_runtime, group_mode), items in sorted(grouped(attempts).items()):
        if (group_runtime, group_mode) == (runtime, mode):
            design = [item for item in items if not item['extension']]
            _, entries = evaluate_design(platform, runtime, mode, design, resamples, False)
            asked += [(platform, cls) for cls, entry in entries.items() if asks_extension(entry)]
    return asked


def grouped(attempts):
    groups = {}
    for item in attempts:
        groups.setdefault((item['platform_pair'], item['runtime_class'], item['mode']), []).append(item)
    return groups


def evaluate(attempts, *, gates, resamples=RESAMPLES):
    """Every (platform pair, runtime class, mode) with its accounting, every path class with its criteria, and the
    decision per platform pair."""
    groups_out, classes_out, per_platform = [], [], {}
    for (platform, runtime, mode), items in sorted(grouped(sorted(attempts, key=lambda item: item['order'])).items()):
        accounting, entries = evaluate_group(platform, runtime, mode, items, resamples)
        groups_out.append(group_summary(platform, runtime, mode, accounting, items))
        for cls, entry in entries.items():
            classes_out.append(entry)
            per_platform.setdefault(platform, {})[(cls, mode)] = entry
    decisions = {platform: decide_platform(classes, gates) for platform, classes in per_platform.items()}
    return {'groups': groups_out, 'classes': classes_out, 'gates': gates, 'decision': decisions}


def group_summary(platform, runtime, mode, accounting, items):
    attempts = [{'slot': item['slot'], 'attempt': item['attempt'], 'arm': item['arm'], 'pair': item['pair'],
                 'path_class': path_class(item['report']), 'valid': accounting['judged'][id(item)]['valid'],
                 'reasons': accounting['judged'][id(item)]['reasons'], 'covariates': covariates(item)}
                for item in sorted(items, key=lambda item: (item['pair'], item['arm'], item['attempt']))]
    return {'platform_pair': platform, 'runtime_class': runtime, 'mode': mode, 'status': accounting['status'],
            'attempted': accounting['attempted'], 'invalid': accounting['invalid'], 'pairs': accounting['pairs'],
            'counted_pairs': {cls: len(pairs) for cls, pairs in accounting['counted'].items()},
            'reasons': accounting['reasons'], 'attempts': attempts}


def diagnose(attempts, resamples=RESAMPLES):
    """The criteria for every (platform pair, runtime class, path class, mode) from every attempt, ignoring validity,
    attempt accounting and sample size. Never a decision."""
    groups = {}
    # A run that measured no trial (a host that stopped answering) has no statistics to contribute.
    for item in attempts:
        if item['report'] and trial_values(item['report'], item['arm'])[0]:
            key = (item['platform_pair'], item['runtime_class'], path_class(item['report']), item['mode'])
            groups.setdefault(key, []).append(item)
    out = []
    for (platform, runtime, cls, mode), items in sorted(groups.items()):
        runs = {arm: sorted((item for item in items if item['arm'] == arm), key=lambda item: (item['pair'], item['attempt']))
                for arm in ARMS}
        if not all(runs.values()):
            continue
        counted = [(index + 1, {'direct': direct, 'webrtc': webrtc})
                   for index, (direct, webrtc) in enumerate(zip(runs['direct'], runs['webrtc']))]
        stats = statistics(runs, resamples)
        entry = {'platform_pair': platform, 'runtime_class': runtime, 'path_class': cls, 'mode': mode,
                 'runs': {arm: len(items) for arm, items in runs.items()}, 'criteria': stats,
                 'per_run_p50': {arm: [round(run_p50(item), 1) for item in items] for arm, items in runs.items()}}
        entry['criteria']['NOT_WORSE'] = not_worse(stats)
        entry['criteria']['WIN'] = win(stats, counted) if len(runs['direct']) == len(runs['webrtc']) else None
        entry['criteria']['ROBUST'] = robust(items)
        if cls in TAILS_MS:
            entry['criteria']['TAILS'] = tails(stats, cls, True)
        out.append(entry)
    return out



# ---- gates (section 7) ----

def quality_gate(quality):
    """G2 from the instruments' numbers: every field present, each within its tolerance (|delta|). G2(iii) is
    one-sided per size (revision 3, a post-hoc owner amendment of 2026-10-01): Direct fails only where its settled text
    PSNR is more than the tolerance below WebRTC's. The WebRTC comparison may be null where the build Mac has no
    video_quality_probe."""
    if not isinstance(quality, dict):
        return {'passed': False, 'reasons': ['no quality numbers']}
    reasons = []
    encoder = quality.get('encoder_settled_psnr_delta_db')
    for size in ENCODER_SIZES:
        check_delta(reasons, f'encoder text PSNR at {size}', (encoder or {}).get(size), TEXT_PSNR_TOLERANCE_DB, 'dB')
    check_delta(reasons, 'encoder colour', quality.get('encoder_colour_max_delta'), COLOUR_TOLERANCE, 'code values')
    check_delta(reasons, 'presenter text PSNR', quality.get('presenter_text_psnr_delta_db'), TEXT_PSNR_TOLERANCE_DB, 'dB')
    check_delta(reasons, 'presenter colour', quality.get('presenter_colour_max_delta'), COLOUR_TOLERANCE, 'code values')
    if 'webrtc_psnr_delta_db' not in quality:
        reasons.append('Direct against WebRTC: missing (null where the probe is unavailable)')
    elif quality['webrtc_psnr_delta_db'] is not None:
        by_size = quality.get('webrtc_psnr_delta_db_by_size')
        for size in WEBRTC_SIZES:
            check_not_below(reasons, f'Direct against WebRTC text PSNR at {size}', (by_size or {}).get(size),
                            WEBRTC_PSNR_TOLERANCE_DB)
    return {'passed': not reasons, 'reasons': reasons}


def check_not_below(reasons, name, value, tolerance):
    value = number(value)
    if value is None:
        reasons.append(f'{name}: missing')
    elif value < -tolerance:
        reasons.append(f'{name}: {value:+g} dB, more than {tolerance:g} below')


def check_delta(reasons, name, value, tolerance, unit):
    value = number(value)
    if value is None:
        reasons.append(f'{name}: missing')
    elif abs(value) > tolerance:
        reasons.append(f'{name}: {value:+g} {unit}, outside {tolerance:g}')


def fallback_gate(suite, suite_path=None):
    """G1 from a fault suite: each section 12.4 fault fell back within its bound, and the run completed (session
    intact) with an ok trial after its last fallback (input intact). A relative report path is resolved against the
    directory of the suite file at `suite_path`, as an A/B suite's are."""
    if not isinstance(suite, dict):
        return {'passed': False, 'reasons': ['no fault suite']}
    import latency_suite  # A deferred import: the suite imports this module for run_validity.
    reasons = []
    runs = [resolved_report(run, suite_path) for run in suite.get('runs') or () if run.get('dm_fault')]
    for kind, param in FALLBACK_FAULTS.items():
        matching = [run for run in runs if run['dm_fault'].get('kind') == kind and run['dm_fault'].get('param') == param]
        if not matching:
            reasons.append(f'{kind}: no run' + (f' with {param}' if param is not None else ''))
        for run in matching:
            reasons += [f'{kind}: {text}' for text in fault_run_reasons(run, latency_suite.fault_bound(run['dm_fault']))]
    return {'passed': not reasons, 'reasons': reasons}


def resolved_report(run, suite_path):
    if suite_path is None or not run.get('report'):
        return run
    return {**run, 'report': str(report_path(Path(suite_path).parent, run['report']))}


def fault_run_reasons(run, bound):
    summary = run.get('summary') or {}
    fallbacks = summary.get('dm_fallback') or []
    if not fallbacks:
        return ['no fallback observed']
    reasons = []
    for fallback in fallbacks:
        onset, frame = number(fallback.get('fault_onset_ms')), number(fallback.get('webrtc_frame_ms'))
        total = None if onset is None or frame is None else frame - onset
        if total is None:
            reasons.append('fallback without a WebRTC frame')
        elif total > bound:
            reasons.append(f'{total:.0f} ms, over {bound} ms')
    if summary.get('done') != 'completed':
        reasons.append(f'session ended {summary.get("done")}')
    if not ok_after_fallback(run.get('report')):
        reasons.append('input: no ok trial after the fallback')
    return reasons


def ok_after_fallback(path):
    try:
        events = json.loads(Path(path).read_text()).get('events') or []
    except (OSError, TypeError, json.JSONDecodeError):
        return False
    last = max((index for index, event in enumerate(events) if event.get('kind') == 'dm_fallback'), default=None)
    return last is not None and any(event.get('kind') == 'trial' and event.get('outcome') == 'ok' for event in events[last:])


# ---- output ----

def fmt(value, digits=1):
    return '-' if value is None else f'{value:+.{digits}f}'


def criteria_lines(criteria):
    lines = []
    for name in ('dp50', 'dp90', 'dp99'):
        block = criteria[name]
        lines.append(f'  {name} {fmt(block["value"])} [{fmt(block["ci"][0])}, {fmt(block["ci"][1])}]')
    for name in ('WIN', 'NOT_WORSE', 'TAILS', 'ROBUST'):
        result = criteria.get(name)
        if result:
            lines.append(f'  {name.replace("_", "-"):<10}{result["verdict"]:<8}{result["reason"]}')
    return lines


def covariate_line(attempt):
    values = attempt['covariates']
    show = lambda pair, digits=1: '/'.join('-' if value is None else f'{value:.{digits}f}' for value in pair)  # noqa: E731
    share = values['dm_slow_share']
    return (f'    {attempt["slot"]:<24} #{attempt["attempt"]} {"valid" if attempt["valid"] else "invalid":<8}'
            f'{attempt["path_class"]:<10} probe {show(values["probe_median_ms"])} ms  ws_cpu {show(values["windowserver_cpu"], 0)}%'
            f'  windows {show(values["onscreen_normal_windows"], 0)}  dm_slow {"-" if share is None else f"{share:.0%}"}')


def render(result):
    lines, heading = ['Attempt accounting per (platform pair, runtime class, mode)'], None
    for group in result['groups']:
        if heading != (group['platform_pair'], group['runtime_class']):
            heading = (group['platform_pair'], group['runtime_class'])
            lines.append(f'== {group["platform_pair"]} {group["runtime_class"]}')
        counted = ', '.join(f'{cls} {n}' for cls, n in group['counted_pairs'].items()) or 'none'
        lines.append(f'{group["mode"]} {group["status"]}  {group["attempted"]} attempts, {group["invalid"]} invalid, '
                     f'{group["pairs"]} pairs, counted: {counted}' + (f': {"; ".join(group["reasons"])}' if group['status'] == 'INVALID' else ''))
        if group['status'] != 'INVALID' and group['reasons']:
            lines.append(f'  reasons: {"; ".join(group["reasons"])}')
        lines += [covariate_line(attempt) for attempt in group['attempts']]
    lines.append('Criteria per (platform pair, path class, mode)')
    for entry in result['classes']:
        lines.append(f'{entry["platform_pair"]} {entry["path_class"]} {entry["mode"]}: {entry["status"]} '
                     f'({entry["counted_pairs"]} counted pairs)' + (f': {"; ".join(entry["reasons"])}' if entry['reasons'] else ''))
        if entry['status'] == 'EVALUATED':
            lines += criteria_lines(entry['criteria'])
            lines.append(f'  spearman(slow_share, p50) = {fmt(entry["spearman_slow_share_p50"], 2)} (reported only)')
    for name, gate in result['gates'].items():
        lines.append(f'{name.upper()}: {"PASS" if gate["passed"] else "FAIL"}' + (f' ({"; ".join(gate["reasons"])})' if gate['reasons'] else ''))
    for platform, verdict_ in result['decision'].items():
        lines.append(f'Verdicts for {platform}: ' + '; '.join(verdict_['verdicts']))
        lines.append(f'decision: {verdict_["decision"]} ({verdict_["reason"]})')
    if not result['decision']:
        lines.append('wired-lan: unmeasured')
        lines.append('decision: off (nothing evaluated)')
    return '\n'.join(lines)


def render_diagnostic(entries):
    lines = ['DIAGNOSTIC: validity, attempt accounting and sample size ignored; no decision']
    for entry in entries:
        criteria = entry['criteria']
        stats = '  '.join(f'{name} {fmt(criteria[name]["value"])} [{fmt(criteria[name]["ci"][0])}, {fmt(criteria[name]["ci"][1])}]'
                          for name in ('dp50', 'dp90', 'dp99'))
        lines.append(f'{entry["mode"]} {entry["platform_pair"]} {entry["runtime_class"]} {entry["path_class"]} '
                     f'runs {entry["runs"]["direct"]}/{entry["runs"]["webrtc"]}: {stats}')
        lines.append(f'  per-run p50 direct {entry["per_run_p50"]["direct"]} webrtc {entry["per_run_p50"]["webrtc"]}')
        for name in ('WIN', 'NOT_WORSE', 'TAILS', 'ROBUST'):
            if criteria.get(name):
                lines.append(f'  {name.replace("_", "-"):<10}{criteria[name]["verdict"]:<8}{criteria[name]["reason"]}')
    return '\n'.join(lines)


def load_json(path):
    if not path:
        return None
    try:
        return json.loads(Path(path).read_text())
    except (OSError, json.JSONDecodeError):
        return None


# A round-7 Wi-Fi rule suite (latency_suite.py --rule wifi-r7) has its own definitions (docs/latency.md, "Round-7
# Wi-Fi rule (pre-registered)") and its own evaluator; revision 2 would read its 60-trial runs as invalid.
OWN_RULE_EVALUATORS = {'wifi-r7': 'scripts/latency_wifi_rule.py', 'quality-auto': 'scripts/latency_quality_rule.py'}


def gather(args):
    attempts = []
    for path in args.ab:
        rule = json.loads(Path(path).read_text()).get('rule')
        if rule is not None:
            raise ValueError(f'{path} is a {rule} suite, which this rule does not evaluate; evaluate it with '
                             f'{OWN_RULE_EVALUATORS.get(rule, "the evaluator of its rule")}')
        attempts += attempts_from_suite(path)
    for directory in args.reports:
        found = attempts_from_reports(load_reports(directory))
        for index, item in enumerate(found):
            item['order'] = (item['order'][0], len(attempts) + index)
        attempts += found
    return attempts


def json_ready(result):
    return json.loads(json.dumps(result, default=str))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--ab', action='append', default=[], metavar='SUITE.json', help='an A/B suite file from latency_suite.py --ab')
    parser.add_argument('--reports', action='append', default=[], metavar='DIR', help='a directory of plain run reports')
    parser.add_argument('--fallback', metavar='FAULT-SUITE.json', help='G1: a fault suite (latency_suite.py --dm-fault)')
    parser.add_argument('--quality', metavar='QUALITY.json', help='G2: the quality instruments\' numbers')
    parser.add_argument('--resamples', type=int, default=RESAMPLES, help=f'bootstrap replicates (default {RESAMPLES})')
    parser.add_argument('--diagnostic', action='store_true', help='ignore validity, accounting and sample size; no decision')
    parser.add_argument('--json', metavar='OUT', help='also write the result as JSON')
    args = parser.parse_args(argv)
    try:
        attempts = gather(args)
    except (OSError, ValueError, json.JSONDecodeError) as error:
        print(f'cannot read the input: {error}', file=sys.stderr)
        return 2
    if not attempts:
        print('no A/B runs found', file=sys.stderr)
        return 2
    if args.diagnostic:
        entries = diagnose(attempts, args.resamples)
        print(render_diagnostic(entries))
        write_json(args.json, {'diagnostic': entries})
        return 0 if entries else 2
    gates = {'g1': fallback_gate(load_json(args.fallback), args.fallback), 'g2': quality_gate(load_json(args.quality))}
    result = evaluate(attempts, gates=gates, resamples=args.resamples)
    print(render(result))
    write_json(args.json, {key: value for key, value in result.items()})
    evaluated = any(entry['status'] == 'EVALUATED' for entry in result['classes'])
    return 0 if evaluated else 2


def write_json(path, value):
    if path:
        Path(path).write_text(json.dumps(json_ready(value), indent=1) + '\n')


if __name__ == '__main__':
    sys.exit(main())
