#!/usr/bin/env python3
"""Evaluates the pre-registered rule for auto quality (docs/superpowers/specs/2026-10-07-quality-controls-design.md,
section 14) from a suite file written by `latency_suite.py --rule quality-auto`.

The rule compares arm A (auto at priority 2) with arm F (manual at the window fit, priority 2, no limits: step 1's
behaviour) in six cases of the viewer's impaired link. Each slot of a case, arm and pair makes three runs: key/busy and
key/text at 60 trials (headline `input_to_dm_glass`, read as latency_decide.py reads it: a timed-out trial counts as the
timeout) and one sustained run of 120 s on the busy pattern, whose session journal gives the frame intervals, the sizes
on screen, the changes auto made and how attempts ended. A run is valid when the report names the setup its slot asks
for, the path class is wired-lan, the quiet guard ran and the run finished; an invalid run is rerun once in its slot
and never counted. The clauses are the rule's numbered ones:

1. clean: pooled p50 within 2 ms of F's and p90 within 5 ms; at least 99 % of presenting time at the fit (F's size on
   screen); no auto size change.
2. rate8, ratestep, relay: in both key modes pooled p90 at least 20 % below F's, or, where F's is under 50 ms, not more
   than 5 ms above it; the sustained frame-interval p90 and p99 not above F's.
3. bursty3, jitter30: pooled p50 and p90 not more than 5 ms above F's; jitter30 shows no auto step-down.
4. every case: attempts that ended by loss_storm, no_video or liveness_timeout not more than F's; at most 6 auto size
   changes in any 60 s.
5. ratestep: the picture is back at the fit 60 s after the link returns.

Readings the rule leaves open, fixed here: "both modes" are the two key modes, each judged on its own (a pooled value is
the trials of both pairs); a sustained interval percentile is the mean of the two runs' own; the fit is the size F was
on screen longest in the case; an auto size change is a size_down or size_up the host reports for a reason other than a
request or a window change, dated by the host's age of it; the link of ratestep (clocked once for the session,
`impair:0:ratestep:session`) returns 40 s after the session's first attempt was offered, whatever attempts follow; a
step-down is a size_down or fps_down. Sound reduction is not a setting of the hand form and the sound path is inert in
this step, so arm A does not turn it off. Cases are judged apart: a case with fewer than 2 counted pairs of a measure it
needs is incomplete, and the decision is accept only when every case accepts; a failing clause rejects, and a rule that
is not accepted leaves the default mode manual at the window fit (auto stays opt-in).

Exits 0 accept, 1 reject, 2 when the input is unusable (not a quality-auto suite, another platform pair, unreadable), 3
incomplete. Standard library only.
"""
import argparse
import json
import sys
from pathlib import Path

import latency_decide as decide

RULE = 'quality-auto'
SUITE_KIND = 'latency_quality_suite'
PLATFORM_PAIR = 'macos-arm64/macos'
CASES = ('clean', 'rate8', 'ratestep', 'bursty3', 'jitter30', 'relay')
ARMS = ('A', 'F')
PAIRS = 2
SLOT_ATTEMPTS = decide.SLOT_ATTEMPTS
RUN_TRIALS = 60
SUSTAIN_S = 120
TRIAL_MEASURES = ('key/busy', 'key/text')
SUSTAIN_MEASURE = 'sustain/busy'
MEASURES = TRIAL_MEASURES + (SUSTAIN_MEASURE,)
WINDOW = {'width': 1280, 'height': 800}
PATH_CLASS = 'wired-lan'
# The setup a slot asks of the app, in latency_bench.py's canonical words: A is auto at priority 2, F manual at the
# window fit (scale 100 % of native is capped by the window box) at priority 2; a case is an impairment and a route.
ARM_QUALITY = {'A': 'auto,priority=2', 'F': 'manual,scale=100,priority=2'}
CASE_LINKS = {'clean': (None, None), 'rate8': ('rate8:0', None), 'ratestep': ('ratestep:0:session', None),
              'bursty3': ('bursty3:0', None), 'jitter30': ('jitter30:0', None), 'relay': ('relay:0', 'relayed')}
QUANTILES = {'p50': 0.5, 'p90': 0.9}
CLEAN_P50_MS, CLEAN_P90_MS = 2.0, 5.0  # clause 1
FIT_SHARE = 0.99  # clause 1
SLOW_P90_SHARE = 0.8  # clause 2: at least 20 % below F's
SMALL_P90_MS, NEAR_MS = 50.0, 5.0  # clause 2: where F's p90 is under 50 ms, at most 5 ms above it
NOT_WORSE_MS = 5.0  # clause 3
MAX_SIZE_CHANGES, CHANGE_WINDOW_MS = 6, 60_000  # clause 4
HARMFUL_ENDS = ('loss_storm', 'no_video', 'liveness_timeout')  # clause 4, as the poor-connection notice counts them
RATESTEP_RETURN_MS, RATESTEP_RECOVERY_MS = 40_000, 60_000  # clause 5: the profile's 8 Mbps ends at 40 s of its clock
SIZE_CHANGES, STEP_DOWNS = ('size_down', 'size_up'), ('size_down', 'fps_down')
REQUESTED_REASONS = ('requested', 'window')  # a change the viewer or its window asked for is not auto's
SLOT_KEYS = {'case', 'arm', 'pair', 'measure'}


class Unusable(ValueError):
    """Input the rule cannot evaluate at all (exit 2), as opposed to data that does not meet it."""


def expected_setup(case, arm):
    """The quality_setup a report of this slot must carry (latency_bench.py's ViewerKind.record)."""
    impair, route = CASE_LINKS[case]
    return {'quality': ARM_QUALITY[arm], 'impair': impair, 'route': route}


def slot_name(case, arm, pair, measure):
    return f'{case}/{arm}#{pair}/{measure.replace("/", "-")}'


# ---- run validity ----

def setup_reasons(report, case, arm):
    wanted = expected_setup(case, arm)
    found = report.get('quality_setup')
    reasons = [] if found == wanted else [f'ran under {found}, not {wanted}']
    if report.get('window_requested') != WINDOW:
        reasons.append(f'window {report.get("window_requested")}, not {WINDOW}')
    if report.get('viewer') != 'native':
        reasons.append(f'viewer {report.get("viewer")}, not native')
    return reasons


def path_reasons(report):
    """Wired at both ends (the rule's path class), and a quiet guard that ran."""
    hygiene = report.get('path_hygiene')
    if not hygiene:
        return ['no path_hygiene']
    # latency_path.path_class: wired-lan is wired media sockets at both ends.
    reasons = [] if decide.path_class(report) == PATH_CLASS else [f'path class {decide.path_class(report)}']
    if not report.get('quiet'):
        reasons.append('no quiet-guard record')
    return reasons


def trial_reasons(report):
    done = decide.done_event(report)
    reasons = [] if done and done.get('reason') == 'completed' else \
        [f'run ended {done.get("reason") if done else "without done"}']
    attempted = len(decide.trials(report))
    if attempted != RUN_TRIALS:
        reasons.append(f'{attempted} attempted trials, not {RUN_TRIALS}')
    elif not decide.trial_values(report, 'direct')[0]:
        reasons.append('every trial was not sent, so none measured anything')
    return reasons


def sustain_reasons(report):
    summary = report.get('summary') or {}
    reasons = [] if report.get('kind') == 'sustain' and report.get('sustain_s') == SUSTAIN_S else \
        [f'not a {SUSTAIN_S} s sustained run']
    if not report.get('journal_closed'):
        reasons.append('the session journal did not close')
    if not (summary.get('frames') or {}).get('presented'):
        reasons.append('no presented frame in the session journal')
    if summary.get('quality') is None:
        reasons.append('no quality summary')
    return reasons


def run_validity(report, case, arm, measure):
    """Why a run does not count, from its setup, path, guard, how it ended and its trials or journal; never from a
    latency value or an outcome of a trial."""
    reasons = setup_reasons(report, case, arm) + path_reasons(report)
    if report.get('error'):
        reasons.append(f'run ended early: {report["error"]}')
    reasons += sustain_reasons(report) if measure == SUSTAIN_MEASURE else trial_reasons(report)
    return {'valid': not reasons, 'reasons': reasons}


def attempt_validity(item):
    if item['report'] is None:
        return {'valid': False, 'reasons': ['run failed before writing a report']}
    return run_validity(item['report'], item['case'], item['arm'], item['measure'])


def judge_slot(items):
    """(validity per item id, the slot's final item or None): the first valid attempt, else the second; a rerun of a
    valid run and a third attempt are invalid and never final."""
    judged, final = {}, None
    for position, item in enumerate(sorted(items, key=lambda item: (item['attempt'], item['order']))):
        result = attempt_validity(item)
        if position >= SLOT_ATTEMPTS or item['attempt'] > SLOT_ATTEMPTS:
            result = decide.demoted(result, f'beyond the {SLOT_ATTEMPTS} attempts a slot allows')
        elif final is not None and judged[id(final)]['valid']:
            result = decide.demoted(result, 'a rerun of a valid run in its slot')
        else:
            final = item
        judged[id(item)] = result
    return judged, final


def judge(attempts):
    """(validity per attempt id, the counted final run per (case, arm, pair, measure))."""
    judged, finals = {}, {}
    slots = {}
    for item in attempts:
        slots.setdefault((item['case'], item['arm'], item['pair'], item['measure']), []).append(item)
    for slot, items in slots.items():
        verdicts, final = judge_slot(items)
        judged.update(verdicts)
        if final is not None and verdicts[id(final)]['valid']:
            finals[slot] = final['report']
    return judged, finals


# ---- inputs ----

def load_attempts(paths):
    """Every attempt of the suite files, with its report, refusing a file that is not a quality-auto suite of the
    rule's platform pair."""
    attempts = []
    for path in paths:
        try:
            suite = json.loads(Path(path).read_text())
        except (OSError, ValueError) as error:
            raise Unusable(f'cannot read {path}: {error}') from None
        if not isinstance(suite, dict) or suite.get('kind') != SUITE_KIND or suite.get('rule') != RULE:
            raise Unusable(f'{path} is not a {RULE} suite (latency_suite.py --rule {RULE})')
        if suite.get('platform_pair') != PLATFORM_PAIR:
            raise Unusable(f'{path} measured {suite.get("platform_pair")}; the rule covers {PLATFORM_PAIR} only')
        for index, item in enumerate(suite.get('attempts') or ()):
            if not SLOT_KEYS <= item.keys() or item['case'] not in CASES or item['arm'] not in ARMS \
                    or item['measure'] not in MEASURES or not isinstance(item['pair'], int):
                raise Unusable(f'{path}: attempt {index + 1} does not name its case, arm, pair and measure')
            report = decide.load_attempt_report(Path(path).parent, item.get('report'))
            attempts.append({**{key: item[key] for key in SLOT_KEYS}, 'attempt': item.get('attempt') or 1,
                             'order': (suite.get('started_at') or '', len(attempts)), 'report': report})
    return attempts


# ---- statistics ----

def pooled(runs):
    """{p50, p90} of the trials of `runs` (reports), None where there are none."""
    values = [value for report in runs for value in decide.trial_values(report, 'direct')[0]]
    return {name: decide.percentile(values, q) if values else None for name, q in QUANTILES.items()}


def counted_pairs(finals, case, measure):
    """The pair numbers whose two arms both have a counted run of this measure."""
    return sorted(pair for pair in {key[2] for key in finals if key[0] == case and key[3] == measure}
                  if all((case, arm, pair, measure) in finals for arm in ARMS))


def runs_of(finals, case, arm, measure, pairs):
    return [finals[(case, arm, pair, measure)] for pair in pairs]


def quality_of(report):
    return (report.get('summary') or {}).get('quality') or {}


def fit_size(reports):
    """The size F was on screen longest: the sum of its runs' presenting time by size."""
    totals = {}
    for report in reports:
        for size, ms in (quality_of(report).get('presenting_ms_by_size') or {}).items():
            totals[size] = totals.get(size, 0.0) + ms
    return max(totals, key=totals.get) if totals else None


def share_at(reports, size):
    totals = {}
    for report in reports:
        for name, ms in (quality_of(report).get('presenting_ms_by_size') or {}).items():
            totals[name] = totals.get(name, 0.0) + ms
    whole = sum(totals.values())
    return totals.get(size, 0.0) / whole if whole else None


def auto_size_changes(report):
    """The times of the size changes auto made in a sustained run."""
    return [change['at_ms'] for change in quality_of(report).get('changes') or ()
            if change.get('change') in SIZE_CHANGES and change.get('reason') not in REQUESTED_REASONS]


def most_in_window(times):
    """The most of `times` within any CHANGE_WINDOW_MS (starting at one of them)."""
    ordered = sorted(times)
    return max((sum(1 for other in ordered if start <= other < start + CHANGE_WINDOW_MS) for start in ordered), default=0)


def harmful_ends(report):
    ends = quality_of(report).get('attempt_ends') or {}
    return sum(ends.get(reason, 0) for reason in HARMFUL_ENDS)


def interval_mean(reports, name):
    values = [((report.get('summary') or {}).get('presented_interval_ms') or {}).get(name) for report in reports]
    return None if not values or None in values else sum(values) / len(values)


def size_at(report, at_ms):
    """The size on screen at `at_ms` of the journal's clock, or None before the first frame."""
    shown = None
    for entry in quality_of(report).get('size_timeline') or ():
        if entry['at_ms'] <= at_ms:
            shown = entry['size']
    return shown


# ---- clauses: each gives (status, text) with status pass, fail or missing ----

def clause(ok, text):
    return ('pass' if ok else 'fail', text)


def missing(text):
    return ('missing', text)


def compare_tails(measure, case, finals, pairs, limits):
    """Clauses 1 and 3 for one key mode: A's pooled percentile less F's must not pass its limit."""
    arms = {arm: pooled(runs_of(finals, case, arm, measure, pairs)) for arm in ARMS}
    results = []
    for name, limit in limits.items():
        delta = arms['A'][name] - arms['F'][name]
        results.append(clause(delta <= limit, f'{measure} {name} A {arms["A"][name]:.1f} F {arms["F"][name]:.1f} '
                                              f'({delta:+.1f}, at most +{limit:.1f})'))
    return results


def slow_link_tail(measure, case, finals, pairs):
    """Clause 2 for one key mode."""
    p90 = {arm: pooled(runs_of(finals, case, arm, measure, pairs))['p90'] for arm in ARMS}
    a, f = p90['A'], p90['F']
    is_lower = a <= SLOW_P90_SHARE * f
    is_near = f < SMALL_P90_MS and a <= f + NEAR_MS
    return clause(is_lower or is_near, f'{measure} p90 A {a:.1f} F {f:.1f} (at least 20 % below, or within '
                                       f'+{NEAR_MS:.0f} where F is under {SMALL_P90_MS:.0f})')


def intervals_not_above(case, finals, pairs):
    """Clause 2's sustained frame intervals."""
    results = []
    for name in ('p90', 'p99'):
        a, f = (interval_mean(runs_of(finals, case, arm, SUSTAIN_MEASURE, pairs), name) for arm in ARMS)
        if a is None or f is None:
            results.append(missing(f'sustained interval {name} unknown'))
        else:
            results.append(clause(a <= f, f'sustained interval {name} A {a:.1f} F {f:.1f}'))
    return results


def clean_picture(finals, pairs):
    """Clause 1's picture: presenting time at the fit and no auto size change."""
    a_runs = runs_of(finals, 'clean', 'A', SUSTAIN_MEASURE, pairs)
    fit = fit_size(runs_of(finals, 'clean', 'F', SUSTAIN_MEASURE, pairs))
    share = share_at(a_runs, fit) if fit else None
    results = [missing('F was never on screen in the sustained runs') if share is None else
               clause(share >= FIT_SHARE, f'{share:.1%} of presenting time at the fit {fit} (at least {FIT_SHARE:.0%})')]
    changes = sum(len(auto_size_changes(report)) for report in a_runs)
    results.append(clause(changes == 0, f'{changes} auto size changes (none allowed)'))
    return results


def no_step_down(finals, pairs, case):
    downs = [change for pair in pairs
             for change in quality_of(finals[(case, 'A', pair, SUSTAIN_MEASURE)]).get('changes') or ()
             if change.get('change') in STEP_DOWNS and change.get('reason') not in REQUESTED_REASONS]
    return clause(not downs, f'{len(downs)} auto step-downs (none allowed)')


def every_case(case, finals, pairs):
    """Clause 4."""
    ends = {arm: sum(harmful_ends(report) for report in runs_of(finals, case, arm, SUSTAIN_MEASURE, pairs))
            for arm in ARMS}
    most = max((most_in_window(auto_size_changes(report))
                for report in runs_of(finals, case, 'A', SUSTAIN_MEASURE, pairs)), default=0)
    return [clause(ends['A'] <= ends['F'], f'attempts ended by loss_storm, no_video or liveness_timeout A {ends["A"]} '
                                           f'F {ends["F"]}'),
            clause(most <= MAX_SIZE_CHANGES, f'at most {most} auto size changes in 60 s (at most {MAX_SIZE_CHANGES})')]


def back_at_fit(finals, pairs):
    """Clause 5: at the fit 60 s after the link returned, on every A run."""
    fit = fit_size(runs_of(finals, 'ratestep', 'F', SUSTAIN_MEASURE, pairs))
    results = []
    for pair in pairs:
        report = finals[('ratestep', 'A', pair, SUSTAIN_MEASURE)]
        quality, starts = quality_of(report), quality_of(report).get('attempt_starts_ms') or ()
        span = quality.get('frames_span_ms') or {}
        if not starts or not span or not fit:
            results.append(missing(f'pair {pair}: no attempt start, frames or fit to date the link\'s return by'))
            continue
        # The profile's clock began with the first attempt (the fault's session clock) and no later attempt restarts it.
        at = min(starts) + RATESTEP_RETURN_MS + RATESTEP_RECOVERY_MS
        seconds = RATESTEP_RECOVERY_MS // 1000
        if span['last'] < at:
            # The run's fixed 120 s can end before the moment when the session's first attempt came late: no data,
            # not a failure.
            results.append(missing(f'pair {pair}: the run ended at {span["last"]:.0f} ms, before the judged moment '
                                   f'{at:.0f} ms ({seconds} s after the link returned)'))
            continue
        shown = size_at(report, at)
        results.append(clause(shown == fit, f'pair {pair}: {shown} on screen {seconds} s after the link returned, '
                                            f'fit {fit}'))
    return results


def case_clauses(case, finals):
    """(clauses by number, the counted pairs per measure): a clause whose measures lack their PAIRS counted pairs is
    missing."""
    pairs = {measure: counted_pairs(finals, case, measure) for measure in MEASURES}
    results = {}

    def need(number, measures, build):
        short = [measure for measure in measures if len(pairs[measure]) < PAIRS]
        if short:
            found = len(pairs[short[0]])
            results.setdefault(number, []).append(missing(f'{found} counted pairs of {short[0]}, not {PAIRS}'))
        else:
            results.setdefault(number, []).extend(build())

    if case == 'clean':
        for measure in TRIAL_MEASURES:
            need(1, [measure], lambda measure=measure: compare_tails(
                measure, case, finals, pairs[measure], {'p50': CLEAN_P50_MS, 'p90': CLEAN_P90_MS}))
        need(1, [SUSTAIN_MEASURE], lambda: clean_picture(finals, pairs[SUSTAIN_MEASURE]))
    if case in ('rate8', 'ratestep', 'relay'):
        for measure in TRIAL_MEASURES:
            need(2, [measure], lambda measure=measure: [slow_link_tail(measure, case, finals, pairs[measure])])
        need(2, [SUSTAIN_MEASURE], lambda: intervals_not_above(case, finals, pairs[SUSTAIN_MEASURE]))
    if case in ('bursty3', 'jitter30'):
        for measure in TRIAL_MEASURES:
            need(3, [measure], lambda measure=measure: compare_tails(
                measure, case, finals, pairs[measure], {'p50': NOT_WORSE_MS, 'p90': NOT_WORSE_MS}))
    if case == 'jitter30':
        need(3, [SUSTAIN_MEASURE], lambda: [no_step_down(finals, pairs[SUSTAIN_MEASURE], case)])
    need(4, [SUSTAIN_MEASURE], lambda: every_case(case, finals, pairs[SUSTAIN_MEASURE]))
    if case == 'ratestep':
        need(5, [SUSTAIN_MEASURE], lambda: back_at_fit(finals, pairs[SUSTAIN_MEASURE]))
    return results, pairs


def verdict(results):
    statuses = {status for found in results.values() for status, _ in found}
    return 'reject' if 'fail' in statuses else 'incomplete' if 'missing' in statuses else 'accept'


def evaluate(attempts):
    """Each case's clauses over the counted runs, then the decision: accept only when every case accepts, reject when
    a clause fails, else incomplete (no decision)."""
    judged, finals = judge(attempts)
    cases = {}
    for case in CASES:
        results, pairs = case_clauses(case, finals)
        cases[case] = {'case': case, 'clauses': {str(number): [{'status': status, 'text': text} for status, text in found]
                                                 for number, found in sorted(results.items())},
                       'counted_pairs': {measure: pairs[measure] for measure in MEASURES},
                       'attempted': sum(1 for item in attempts if item['case'] == case),
                       'invalid': sum(1 for item in attempts if item['case'] == case and not judged[id(item)]['valid']),
                       'verdict': verdict(results)}
    verdicts = {entry['verdict'] for entry in cases.values()}
    decision = 'reject' if 'reject' in verdicts else 'incomplete' if 'incomplete' in verdicts else 'accept'
    return {'rule': RULE, 'platform_pair': PLATFORM_PAIR, 'cases': cases, 'decision': decision,
            'default_mode': 'auto' if decision == 'accept' else 'manual',
            'attempts': [{'slot': slot_name(item['case'], item['arm'], item['pair'], item['measure']),
                          'attempt': item['attempt'], **judged[id(item)]} for item in attempts]}


# ---- output ----

def case_lines(entry):
    lines = [f'{entry["case"]}: {entry["verdict"].upper()}  {entry["attempted"]} attempts, {entry["invalid"]} invalid; '
             f'counted pairs {", ".join(f"{measure} {pairs}" for measure, pairs in entry["counted_pairs"].items())}']
    for number, found in entry['clauses'].items():
        lines += [f'  {number}. {item["status"]}: {item["text"]}' for item in found]
    return lines


def render(result):
    lines = [f'Auto quality rule ({RULE}, {PLATFORM_PAIR}; ms; A auto priority 2, F manual at the fit priority 2)']
    for entry in result['cases'].values():
        lines += case_lines(entry)
    lines += [f'    {item["slot"]} #{item["attempt"]} invalid: {"; ".join(item["reasons"])}'
              for item in result['attempts'] if not item['valid']]
    lines.append(f'{RULE} decision: {result["decision"]} (default mode: {result["default_mode"]}'
                 f'{"" if result["decision"] == "accept" else ", auto stays opt-in"})')
    return '\n'.join(lines)


EXIT_CODES = {'accept': 0, 'reject': 1, 'incomplete': 3}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--suite', action='append', required=True, metavar='SUITE.json',
                        help=f'a suite file from latency_suite.py --rule {RULE} (repeat for a continued suite)')
    parser.add_argument('--json', metavar='OUT', help='also write the result as JSON')
    args = parser.parse_args(argv)
    try:
        attempts = load_attempts(args.suite)
    except Unusable as error:
        print(f'unusable input: {error}', file=sys.stderr)
        return 2
    result = evaluate(attempts)
    print(render(result))
    if args.json:
        Path(args.json).write_text(json.dumps(result, indent=1) + '\n')
    return EXIT_CODES[result['decision']]


if __name__ == '__main__':
    sys.exit(main())
