"""Tests for latency_quality_rule.py, the evaluator of the pre-registered rule for auto quality (docs/superpowers/specs/
2026-10-07-quality-controls-design.md, section 14). Suites are synthetic: every run is built from the numbers the
rule reads, in the shapes latency_bench.py reports them."""
import contextlib
import copy
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import latency_quality_rule as rule  # noqa: E402

FIT = '2560x1600'
SMALL = '1920x1200'
# Five levels, so two pooled 60-trial runs hold 24 trials per level and every percentile lands on a tie.
LEVELS = (0, 4, 8, 12, 16)
#: The slow links, where auto must be better than F, and the ones where it must not be worse.
SLOW = ('rate8', 'ratestep', 'relay')


def trial(index, glass):
    return {'kind': 'trial', 'index': index, 'outcome': 'ok', 'first': None,
            'direct_media': {'matched': 'luma', 'glass_ms': glass}}


def base_report(case, arm):
    return {'viewer': 'native', 'quality_setup': rule.expected_setup(case, arm), 'window_requested': dict(rule.WINDOW),
            'path_hygiene': {'media_kinds': {'viewer': 'wired', 'host': 'wired'}, 'path_class': 'wired-lan'},
            'quiet': {'quiet_wait_s': 0.0}, 'error': None, 'timeout_ms': 2000}


def trial_report(case, arm, centre):
    values = [centre + LEVELS[index % len(LEVELS)] for index in range(rule.RUN_TRIALS)]
    return {**base_report(case, arm), 'trials': rule.RUN_TRIALS,
            'events': [{'kind': 'armed'}, *(trial(index + 1, value) for index, value in enumerate(values)),
                       {'kind': 'done', 'reason': 'completed', 'trials': rule.RUN_TRIALS}]}


def sustain_report(case, arm, *, p90=20.0, p99=40.0, sizes=None, changes=(), ends=None, starts=(500,),
                   timeline=None, last=119_000):
    quality = {'records': 3, 'changes': [{'at_ms': at, 'change': change, 'reason': reason}
                                         for at, change, reason in changes],
               'attempt_ends': dict(ends or {}), 'attempt_starts_ms': list(starts),
               'presenting_ms_by_size': sizes or {FIT: 119_000.0},
               'size_timeline': timeline if timeline is not None else [{'at_ms': 1000, 'size': FIT}],
               'frames_span_ms': {'first': 1000, 'last': last}}
    summary = {'frames': {'delivered': 7000, 'presented': 7000}, 'quality': quality,
               'presented_interval_ms': {'n': 7000, 'p50': 16.6, 'p90': p90, 'p99': p99}}
    return {**base_report(case, arm), 'kind': 'sustain', 'sustain_s': rule.SUSTAIN_S, 'journal_closed': 'expired',
            'summary': summary}


def frame_record(at_ms, presented, size):
    """A session journal `frame` record as the bench's sustain_summary reads it."""
    return {'kind': 'frame', 'observed_at_ms': at_ms, 'attempt': 1, 'presented_ms': presented, 'width': size[0],
            'height': size[1], 'outcome': 'presented'}


def edit(report, **changes):
    """A copy of `report` with its top-level fields replaced, and `summary_quality` merged into the quality summary."""
    report = copy.deepcopy(report)
    quality = changes.pop('summary_quality', None)
    report.update(changes)
    if quality:
        report['summary']['quality'].update(quality)
    return report


def slot_reports(case, arm, measure, delta):
    """The numbers of a passing world. F is slow on the slow links; A is far better there and level elsewhere."""
    f_centre = 200.0 if case in SLOW else 60.0
    centre = f_centre if arm == 'F' else f_centre + (delta if case not in SLOW else -140.0)
    if measure == rule.SUSTAIN_MEASURE:
        kwargs = {'ends': {'loss_storm': 1}} if arm == 'F' else {}
        if case == 'ratestep':
            kwargs['starts'] = (500,)
            if arm == 'A':
                kwargs.update(timeline=[{'at_ms': 1000, 'size': FIT}, {'at_ms': 22_000, 'size': SMALL},
                                        {'at_ms': 70_000, 'size': FIT}],
                              sizes={FIT: 100_000.0, SMALL: 19_000.0},
                              changes=[(21_000, 'size_down', 'bandwidth'), (69_000, 'size_up', 'recovered')])
        return sustain_report(case, arm, **kwargs)
    return trial_report(case, arm, centre)


def design(delta=1.0, edits=None, reruns=None, cases=rule.CASES):
    """The rule's slots in suite order: per case, pairs 1 and 2, A then F, three measures. `edits` maps a slot name to
    a function of its first attempt's report; `reruns` maps a slot name to a second attempt's report function."""
    edits, reruns, attempts = edits or {}, reruns or {}, []
    for case in cases:
        for pair in (1, 2):
            for arm in rule.ARMS:
                for measure in rule.MEASURES:
                    name = rule.slot_name(case, arm, pair, measure)
                    report = slot_reports(case, arm, measure, delta)
                    reports = [edits[name](report) if name in edits else report]
                    if name in reruns:
                        reports.append(reruns[name](slot_reports(case, arm, measure, delta)))
                    for number, found in enumerate(reports, 1):
                        attempts.append({'case': case, 'arm': arm, 'pair': pair, 'measure': measure, 'attempt': number,
                                         'order': ('2026-10-10', len(attempts)), 'report': found})
    return attempts


def clause_statuses(case, number):
    return [item['status'] for item in case['clauses'][str(number)]]


def clause_status(result, case, number):
    return [item['status'] for item in result['cases'][case]['clauses'][str(number)]]


class Accept(unittest.TestCase):
    def test_a_world_that_meets_every_clause_is_accepted_and_auto_becomes_the_default(self):
        result = rule.evaluate(design())
        self.assertEqual({case: entry['verdict'] for case, entry in result['cases'].items()},
                         dict.fromkeys(rule.CASES, 'accept'))
        self.assertEqual((result['decision'], result['default_mode']), ('accept', 'auto'))
        self.assertEqual(clause_status(result, 'ratestep', 5), ['pass', 'pass'])
        self.assertIn('quality-auto decision: accept (default mode: auto)', rule.render(result))

    def test_a_case_that_is_missing_is_no_acceptance(self):
        result = rule.evaluate(design(cases=rule.CASES[:-1]))
        self.assertEqual((result['cases']['relay']['verdict'], result['decision'], result['default_mode']),
                         ('incomplete', 'incomplete', 'manual'))


class Clean(unittest.TestCase):
    """Clause 1."""

    def verdict_with(self, delta=1.0, **edits):
        return rule.evaluate(design(delta=delta, edits=edits))['cases']['clean']

    def test_latency_must_stay_within_2_ms_at_p50_and_5_ms_at_p90(self):
        # A is F plus the same offset at every level, so p50 and p90 differ by exactly the offset.
        self.assertEqual(self.verdict_with(delta=2.0)['verdict'], 'accept')
        self.assertEqual(self.verdict_with(delta=2.5)['verdict'], 'reject')
        self.assertEqual(self.verdict_with(delta=-30.0)['verdict'], 'accept')

    def test_p90_alone_can_fail_the_case(self):
        def slow_tail(report):
            report = copy.deepcopy(report)
            for event in report['events']:
                if event['kind'] == 'trial' and event['index'] % 5 == 0:
                    event['direct_media']['glass_ms'] += 6.0
            return report

        edits = {rule.slot_name('clean', 'A', pair, 'key/busy'): slow_tail for pair in (1, 2)}
        case = self.verdict_with(**edits)
        self.assertEqual(case['verdict'], 'reject')
        self.assertIn('p90', json.dumps(case['clauses']['1']))

    def test_both_key_modes_are_judged_on_their_own(self):
        def slower(report):
            report = copy.deepcopy(report)
            for event in report['events']:
                if event['kind'] == 'trial':
                    event['direct_media']['glass_ms'] += 3.0
            return report

        edits = {rule.slot_name('clean', 'A', pair, 'key/text'): slower for pair in (1, 2)}
        self.assertEqual(self.verdict_with(**edits)['verdict'], 'reject')

    def test_the_picture_must_be_at_the_fit_for_99_percent_of_presenting_time(self):
        def at(share):
            sizes = {FIT: share * 100_000.0, SMALL: (1 - share) * 100_000.0}
            return lambda report: edit(report, summary_quality={'presenting_ms_by_size': sizes})

        def edits(share):
            return {rule.slot_name('clean', 'A', pair, rule.SUSTAIN_MEASURE): at(share) for pair in (1, 2)}

        self.assertEqual(self.verdict_with(**edits(0.995))['verdict'], 'accept')
        failing = self.verdict_with(**edits(0.98))
        self.assertEqual(failing['verdict'], 'reject')
        self.assertIn('98.0 % of presenting time'.replace(' %', '%'), json.dumps(failing['clauses']['1']))

    def test_any_auto_size_change_fails_and_a_requested_one_does_not(self):
        def changed(reason):
            return lambda report: edit(report, summary_quality={'changes': [
                {'at_ms': 30_000, 'change': 'size_down', 'reason': reason}]})

        for reason, wanted in (('bandwidth', 'reject'), ('requested', 'accept'), ('window', 'accept')):
            edits = {rule.slot_name('clean', 'A', 1, rule.SUSTAIN_MEASURE): changed(reason)}
            self.assertEqual(self.verdict_with(**edits)['verdict'], wanted, reason)


class SlowLinks(unittest.TestCase):
    """Clause 2."""

    def tail(self, case, a_centre, f_centre, measure='key/busy'):
        edits = {}
        for pair in (1, 2):
            edits[rule.slot_name(case, 'A', pair, measure)] = lambda report: trial_report(case, 'A', a_centre)
            edits[rule.slot_name(case, 'F', pair, measure)] = lambda report: trial_report(case, 'F', f_centre)
        return rule.evaluate(design(edits=edits))['cases'][case]

    def test_p90_must_be_20_percent_below_f(self):
        # p90 of a centre is centre + 16.
        self.assertEqual(self.tail('rate8', 84.0, 200.0)['verdict'], 'accept')  # 100 against 216: 54 % below
        self.assertEqual(self.tail('rate8', 156.0, 200.0)['verdict'], 'accept')  # 172 against 216: 20.4 % below
        case = self.tail('rate8', 160.0, 200.0)  # 176 against 216: 18.5 % below
        self.assertEqual(case['verdict'], 'reject')
        self.assertIn('key/busy p90 A 176.0 F 216.0', json.dumps(case['clauses']['2']))

    def test_where_f_is_fast_within_5_ms_of_it_is_enough(self):
        self.assertEqual(self.tail('relay', 34.0, 30.0)['verdict'], 'accept')  # 50 against 46: within 5, F under 50
        self.assertEqual(self.tail('relay', 40.0, 30.0)['verdict'], 'reject')  # 56 against 46: 10 above
        # F's p90 of 56 is not under 50 ms, so only the 20 % margin counts.
        self.assertEqual(self.tail('relay', 40.0, 40.0)['verdict'], 'reject')

    def test_each_slow_link_and_each_key_mode_is_judged(self):
        for case in SLOW:
            self.assertEqual(self.tail(case, 190.0, 200.0, 'key/text')['verdict'], 'reject', case)

    def test_sustained_frame_intervals_must_not_be_above_f_at_p90_or_p99(self):
        def edits_for(**a_numbers):
            return {rule.slot_name('rate8', 'A', pair, rule.SUSTAIN_MEASURE):
                    (lambda report: sustain_report('rate8', 'A', **a_numbers)) for pair in (1, 2)}

        for numbers, wanted in (({'p90': 20.0, 'p99': 40.0}, 'accept'), ({'p90': 21.0}, 'reject'),
                                ({'p99': 41.0}, 'reject'), ({'p90': 10.0, 'p99': 30.0}, 'accept')):
            case = rule.evaluate(design(edits=edits_for(**numbers)))['cases']['rate8']
            self.assertEqual(case['verdict'], wanted, numbers)

    def test_a_sustained_interval_is_the_mean_of_the_two_runs(self):
        edits = {rule.slot_name('rate8', 'A', pair, rule.SUSTAIN_MEASURE):
                 (lambda report, p90=p90: sustain_report('rate8', 'A', p90=p90)) for pair, p90 in ((1, 24.0), (2, 14.0))}
        self.assertEqual(rule.evaluate(design(edits=edits))['cases']['rate8']['verdict'], 'accept')


class Bursts(unittest.TestCase):
    """Clause 3."""

    def test_p50_and_p90_may_be_at_most_5_ms_above_f(self):
        for case in ('bursty3', 'jitter30'):
            self.assertEqual(rule.evaluate(design(delta=5.0))['cases'][case]['verdict'], 'accept', case)
            self.assertEqual(rule.evaluate(design(delta=5.5))['cases'][case]['verdict'], 'reject', case)

    def test_jitter30_shows_no_step_down_and_bursty3_may_step_down(self):
        down = [(20_000, 'fps_down', 'bandwidth')]
        for case, wanted in (('jitter30', 'reject'), ('bursty3', 'accept')):
            edits = {rule.slot_name(case, 'A', 1, rule.SUSTAIN_MEASURE):
                     lambda report, case=case: sustain_report(case, 'A', changes=down)}
            self.assertEqual(rule.evaluate(design(edits=edits))['cases'][case]['verdict'], wanted, case)
        up = {rule.slot_name('jitter30', 'A', 1, rule.SUSTAIN_MEASURE):
              lambda report: sustain_report('jitter30', 'A', changes=[(20_000, 'size_up', 'recovered')])}
        self.assertEqual(rule.evaluate(design(edits=up))['cases']['jitter30']['verdict'], 'accept')


class EveryCase(unittest.TestCase):
    """Clause 4."""

    def with_a_run(self, case, **numbers):
        edits = {rule.slot_name(case, 'A', 1, rule.SUSTAIN_MEASURE): lambda report: sustain_report(case, 'A', **numbers)}
        return rule.evaluate(design(edits=edits))['cases'][case]

    def test_a_attempts_ended_by_harm_must_not_exceed_fs(self):
        # F's two runs ended one attempt each by loss_storm.
        self.assertEqual(self.with_a_run('bursty3', ends={'loss_storm': 1, 'no_video': 1})['verdict'], 'accept')
        self.assertEqual(self.with_a_run('bursty3', ends={'loss_storm': 2, 'liveness_timeout': 1})['verdict'], 'reject')
        # An attempt a person ended is no harm.
        self.assertEqual(self.with_a_run('bursty3', ends={'user_stopped': 9})['verdict'], 'accept')

    def test_at_most_6_auto_size_changes_in_any_60_seconds(self):
        def changes(times):
            return [(at, 'size_down' if index % 2 == 0 else 'size_up', 'bandwidth') for index, at in enumerate(times)]

        six = changes([1000 + 10_000 * index for index in range(6)])
        seven = changes([1000 + 8_000 * index for index in range(7)])
        spread = changes([1000 + 10_000 * index for index in range(7)])
        self.assertEqual(self.with_a_run('rate8', changes=six, sizes={FIT: 100_000.0})['verdict'], 'accept')
        failing = self.with_a_run('rate8', changes=seven)
        self.assertEqual(failing['verdict'], 'reject')
        self.assertIn('at most 7 auto size changes in 60 s', json.dumps(failing['clauses']['4']))
        # Seven changes in 61 s are never 7 in one 60 s window.
        self.assertEqual(self.with_a_run('rate8', changes=spread)['verdict'], 'accept')

    def test_a_requested_size_change_is_not_counted(self):
        requested = [(1000 + 1000 * index, 'size_down', 'requested') for index in range(9)]
        self.assertEqual(self.with_a_run('rate8', changes=requested)['verdict'], 'accept')


class Ratestep(unittest.TestCase):
    """Clause 5: the link returns 40 s into the attempt, and the picture is at the fit 60 s later."""

    def with_a_run(self, **numbers):
        edits = {rule.slot_name('ratestep', 'A', 1, rule.SUSTAIN_MEASURE):
                 lambda report: sustain_report('ratestep', 'A', **numbers)}
        return rule.evaluate(design(edits=edits))['cases']['ratestep']

    def test_the_picture_must_be_back_at_the_fit_60_seconds_after_the_link_returned(self):
        small_until = lambda at: [{'at_ms': 1000, 'size': FIT}, {'at_ms': 22_000, 'size': SMALL},  # noqa: E731
                                  {'at_ms': at, 'size': FIT}]
        # The attempt started at 500 ms, so the link returned at 40 500 and the picture is judged at 100 500.
        self.assertEqual(self.with_a_run(timeline=small_until(100_500))['verdict'], 'accept')
        late = self.with_a_run(timeline=small_until(100_501))
        self.assertEqual(late['verdict'], 'reject')
        self.assertIn(f'{SMALL} on screen 60 s after the link returned', json.dumps(late['clauses']['5']))

    def test_the_clock_is_the_sessions_and_an_attempt_that_starts_later_does_not_move_it(self):
        # The profile is clocked once for the session (impair ..:session): the link returned at 40 500 ms, the time of
        # the first attempt's offer plus 40 s, whatever attempts started after it. Judged at 100 500, not at 110 500.
        def fit_from(at):
            return self.with_a_run(starts=(500, 10_500), timeline=[{'at_ms': 1000, 'size': SMALL},
                                                                   {'at_ms': at, 'size': FIT}])['verdict']

        self.assertEqual(fit_from(100_500), 'accept')
        self.assertEqual(fit_from(100_501), 'reject')

    def test_attempts_that_end_in_the_slow_window_do_not_push_the_judged_moment_past_the_run(self):
        # The 2026-10-10 runs restarted the clock with every attempt, judged 60 s after a last start at about 144 s and
        # ended at 120 s: no clause 5. Clocked by the session, the same attempts leave it at 100 500 ms.
        case = self.with_a_run(starts=(500, 21_000, 42_000, 63_000, 84_000, 105_000), last=119_990,
                               timeline=[{'at_ms': 1000, 'size': FIT}])
        self.assertEqual(clause_statuses(case, 5), ['pass', 'pass'])

    def test_a_run_that_ended_before_the_judged_moment_is_no_data_not_a_failure(self):
        # The judged moment is 100 500 ms; a run that ended at 100 000 ms says nothing of it, whatever size it showed.
        case = self.with_a_run(last=100_000, timeline=[{'at_ms': 1000, 'size': SMALL}])
        self.assertEqual(case['verdict'], 'incomplete')
        self.assertEqual(clause_statuses(case, 5), ['missing', 'pass'])
        self.assertIn('ended at 100000 ms, before the judged moment 100500 ms', json.dumps(case['clauses']['5']))
        self.assertEqual(self.with_a_run(last=100_500, timeline=[{'at_ms': 1000, 'size': SMALL}])['verdict'], 'reject')


class RatestepSetup(unittest.TestCase):
    def test_a_ratestep_run_on_the_per_attempt_clock_is_not_the_rules_case(self):
        # The link of the case is clocked once for the session; a run whose profile restarted with each attempt (the
        # setup of the records before this clock) never held 8 Mbps for 20 s and is not counted.
        name = rule.slot_name('ratestep', 'A', 1, rule.SUSTAIN_MEASURE)

        def per_attempt(report):
            return {**report, 'quality_setup': {**report['quality_setup'], 'impair': 'ratestep:0'}}

        result = rule.evaluate(design(edits={name: per_attempt}))
        invalid = [item for item in result['attempts'] if not item['valid']]
        self.assertEqual([item['slot'] for item in invalid], ['ratestep/A#1/sustain-busy'])
        self.assertIn("'impair': 'ratestep:0:session'", invalid[0]['reasons'][0])


class Validity(unittest.TestCase):
    """A run is invalid, and rerun once, when its path is not wired-lan or the quiet guard failed; it is never counted."""

    def verdict_of(self, edits=None, reruns=None):
        return rule.evaluate(design(edits=edits, reruns=reruns))

    def test_an_invalid_run_is_not_counted_and_its_rerun_is_(self):
        name = rule.slot_name('clean', 'A', 1, 'key/busy')

        def wifi_and_awful(report):
            report = trial_report('clean', 'A', 900.0)
            report['path_hygiene'] = {'media_kinds': {'viewer': 'wired', 'host': 'wifi'}, 'path_class': 'wifi-lan'}
            return report

        result = self.verdict_of({name: wifi_and_awful}, {name: lambda report: report})
        self.assertEqual(result['cases']['clean']['verdict'], 'accept')
        self.assertEqual((result['cases']['clean']['attempted'], result['cases']['clean']['invalid']), (13, 1))
        invalid = [item for item in result['attempts'] if not item['valid']]
        self.assertEqual([item['slot'] for item in invalid], ['clean/A#1/key-busy'])
        self.assertIn('path class wifi-lan', invalid[0]['reasons'])

    def test_a_slot_that_is_invalid_twice_leaves_the_case_incomplete_not_failed_or_accepted(self):
        name = rule.slot_name('clean', 'A', 1, 'key/busy')

        def wifi(report):
            report = copy.deepcopy(report)
            report['path_hygiene'] = {'media_kinds': {'viewer': 'wired', 'host': 'wifi'}, 'path_class': 'wifi-lan'}
            return report

        result = self.verdict_of({name: wifi}, {name: wifi})
        self.assertEqual((result['cases']['clean']['verdict'], result['decision']), ('incomplete', 'incomplete'))
        self.assertEqual(result['cases']['clean']['counted_pairs']['key/busy'], [2])
        self.assertEqual(result['default_mode'], 'manual')

    def test_a_rerun_of_a_valid_run_and_a_third_attempt_are_never_counted(self):
        name = rule.slot_name('clean', 'A', 1, 'key/busy')
        result = self.verdict_of(reruns={name: lambda report: trial_report('clean', 'A', 900.0)})
        self.assertEqual(result['cases']['clean']['verdict'], 'accept')
        self.assertIn('a rerun of a valid run in its slot', json.dumps(result['attempts']))

    def test_each_requirement_of_a_valid_run_is_checked(self):
        name = rule.slot_name('clean', 'A', 1, 'key/busy')
        breaks = {
            'a missing quiet guard': lambda report: edit(report, quiet=None),
            'a path with no record': lambda report: edit(report, path_hygiene=None),
            'a run that ended early': lambda report: edit(report, error='the native viewer exited'),
            'trials missing': lambda report: edit(report, events=report['events'][:-5]),
            'another window': lambda report: edit(report, window_requested={'width': 1600, 'height': 1000}),
            'the other arm\'s setup': lambda report: edit(report, quality_setup=rule.expected_setup('clean', 'F')),
            'another impairment': lambda report: edit(report, quality_setup=rule.expected_setup('rate8', 'A')),
            'no setup at all': lambda report: edit(report, quality_setup=None),
            'the Electron viewer': lambda report: edit(report, viewer='electron'),
        }
        for label, change in breaks.items():
            result = self.verdict_of({name: change})
            self.assertEqual(result['cases']['clean']['invalid'], 1, label)
            self.assertEqual(result['cases']['clean']['verdict'], 'incomplete', label)

    def test_a_run_whose_trials_were_all_not_sent_measured_nothing_and_is_invalid(self):
        name = rule.slot_name('clean', 'A', 1, 'key/busy')

        def unsent(report):
            report = copy.deepcopy(report)
            for event in report['events']:
                if event['kind'] == 'trial':
                    event['outcome'] = 'not_sent'
            return report

        result = self.verdict_of({name: unsent})
        self.assertEqual(result['cases']['clean']['invalid'], 1)
        self.assertEqual(result['cases']['clean']['verdict'], 'incomplete')

    def test_a_sustained_run_must_be_a_full_run_with_a_closed_journal_and_presented_frames(self):
        name = rule.slot_name('clean', 'F', 1, rule.SUSTAIN_MEASURE)
        breaks = {
            'a short run': lambda report: edit(report, sustain_s=60),
            'an unclosed journal': lambda report: edit(report, journal_closed=None),
            'no presented frame': lambda report: edit(report, summary={**report['summary'], 'frames': {'presented': 0}}),
        }
        for label, change in breaks.items():
            self.assertEqual(self.verdict_of({name: change})['cases']['clean']['invalid'], 1, label)


class Inputs(unittest.TestCase):
    def suite(self, directory, world=None, **changes):
        attempts = []
        for index, item in enumerate(world or design(cases=('clean',))):
            path = Path(directory) / f'report-{index}.json'
            path.write_text(json.dumps(item['report']))
            slot = {key: item[key] for key in ('case', 'arm', 'pair', 'measure', 'attempt')}
            attempts.append({**slot, 'report': path.name})
        suite = {'kind': rule.SUITE_KIND, 'rule': rule.RULE, 'platform_pair': rule.PLATFORM_PAIR,
                 'started_at': '2026-10-10T00:00:00+00:00', 'attempts': attempts, **changes}
        path = Path(directory) / 'suite.json'
        path.write_text(json.dumps(suite))
        return str(path)

    def run_main(self, *argv):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = rule.main(list(argv))
        return code, out.getvalue(), err.getvalue()

    def test_a_suite_file_is_evaluated_and_the_exit_code_is_the_decision(self):
        with tempfile.TemporaryDirectory() as directory:
            code, out, _ = self.run_main('--suite', self.suite(directory), '--json', str(Path(directory) / 'out.json'))
            # Only the clean case was run: it accepts, the five others are missing.
            self.assertEqual(code, 3)
            self.assertIn('clean: ACCEPT', out)
            self.assertIn('rate8: INCOMPLETE', out)
            self.assertEqual(json.loads((Path(directory) / 'out.json').read_text())['decision'], 'incomplete')

    def test_the_exit_code_is_the_decision_accept_reject_or_incomplete(self):
        with tempfile.TemporaryDirectory() as directory:
            for world, code in ((design(), 0), (design(delta=10.0), 1), (design(cases=rule.CASES[:2]), 3)):
                self.assertEqual(self.run_main('--suite', self.suite(directory, world))[0], code)

    def test_what_the_bench_keeps_of_a_sustained_journal_is_what_the_rule_reads(self):
        import latency_bench as bench

        def frames(size, first, count):
            return [frame_record(first + index * 16, 100.0 + (first + index * 16), size) for index in range(count)]

        def sustained(arm, down):
            events = [{'kind': 'attempt', 'observed_at_ms': 100, 'attempt': 1, 'phase': 'offered'},
                      *frames((2560, 1600), 1000, 250), *frames((1920, 1200), 5000, 3)]
            if down:
                events.append({'kind': 'quality', 'observed_at_ms': 5200, 'change': 'size_down', 'reason': 'bandwidth',
                               'age_ms': 100, 'capture': [1920, 1200]})
            report = sustain_report('clean', arm)
            report['summary'] = bench.sustain_summary(events, {})
            report['summary']['presented_interval_ms'] = {'p90': 20.0, 'p99': 40.0}
            return report

        def verdict(a_down):
            edits = {rule.slot_name('clean', arm, pair, rule.SUSTAIN_MEASURE):
                     (lambda report, arm=arm: sustained(arm, a_down and arm == 'A'))
                     for arm in rule.ARMS for pair in (1, 2)}
            return rule.evaluate(design(edits=edits))['cases']['clean']

        steady = verdict(False)
        self.assertEqual(clause_statuses(steady, 1)[-2:], ['pass', 'pass'])
        lowered = verdict(True)
        self.assertEqual(lowered['verdict'], 'reject')
        self.assertIn('2 auto size changes', json.dumps(lowered['clauses']['1']))

    def test_a_file_that_is_not_the_rules_suite_is_unusable(self):
        with tempfile.TemporaryDirectory() as directory:
            for changes in ({'rule': 'wifi-r7'}, {'kind': 'latency_ab_suite'}, {'platform_pair': 'macos-arm64/linux'}):
                code, _, err = self.run_main('--suite', self.suite(directory, **changes))
                self.assertEqual(code, 2, changes)
                self.assertIn('unusable input', err)
            missing = Path(directory) / 'none.json'
            self.assertEqual(self.run_main('--suite', str(missing))[0], 2)

    def test_an_attempt_that_names_no_slot_is_unusable(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(self.suite(directory))
            suite = json.loads(path.read_text())
            suite['attempts'][0].pop('measure')
            path.write_text(json.dumps(suite))
            code, _, err = self.run_main('--suite', str(path))
            self.assertEqual(code, 2)
            self.assertIn('attempt 1 does not name its case, arm, pair and measure', err)

    def test_a_run_that_failed_before_writing_its_report_is_an_invalid_attempt(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(self.suite(directory))
            suite = json.loads(path.read_text())
            suite['attempts'][0]['report'] = None
            path.write_text(json.dumps(suite))
            attempts = rule.load_attempts([str(path)])
            result = rule.evaluate(attempts)
            self.assertIn('run failed before writing a report', json.dumps(result['attempts']))


if __name__ == '__main__':
    unittest.main()
