"""Tests for latency_decide.py, the pre-registered default-on evaluator (docs/latency.md). Fixtures are synthetic."""
import argparse
import contextlib
import copy
import io
import json
import random
import re
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import latency_decide as decide  # noqa: E402

PLATFORM = 'macos-arm64/macos'
RESAMPLES = 200
SPREAD = tuple(range(0, 20, 2))


def base_values(center, trials=100):
    """A run's headline values: a deterministic spread around `center`."""
    return [center + SPREAD[index % len(SPREAD)] for index in range(trials)]


def trial_event(index, arm, value):
    """One trial; `value` is a number (the arm's headline), 'timeout', 'not_sent' or 'unmeasured' (ok, no headline)."""
    outcome = value if value in ('timeout', 'not_sent') else 'ok'
    headline = value if isinstance(value, (int, float)) else None
    event = {'kind': 'trial', 'index': index, 'input': 'key', 'outcome': outcome, 'first': None}
    if arm == 'direct':
        matched = 'luma' if outcome == 'ok' else 'none'
        event['direct_media'] = {'matched': matched, 'glass_ms': headline, 'present_ms': headline}
    else:
        event['first'] = {'display_ms': headline} if outcome == 'ok' else None
    return event


def make_report(arm, pair, values, *, mode='key/solid', path_class='wifi-lan', runtime_class='lan', attempt=1,
                timeout_ms=2000, load=(1.5, 1.5), probe=(8.0, 8.0), host_stages=True, done='completed', surface=(1280, 800),
                dm_failures=0, fallbacks=0, slow_share=0.2, platform=PLATFORM, order=0, extension=False):
    kind, pattern = mode.split('/')
    events = [{'kind': 'armed', 'native_presenter': 'direct_media' if arm == 'direct' else 'disabled'}]
    events += [trial_event(index + 1, arm, value) for index, value in enumerate(values)]
    events += [{'kind': 'dm_fallback', 'fault_onset_ms': 1.0, 'terminal_ms': 2.0} for _ in range(fallbacks)]
    if done:
        events.append({'kind': 'done', 'reason': done, 'trials': len(values)})
    summary = {'surface': {'width': surface[0], 'height': surface[1], 'device_pixel_ratio': 1}, 'outcomes': {}}
    if arm == 'direct':
        summary['direct_media'] = {'desktop_load': {'frames_presented': 400, 'slow_share': slow_share}}
    check = lambda median: {'measured': 100, 'median_ms': median, 'p90_ms': median + 3, 'slow_share': 0.02,  # noqa: E731
                            'windowserver_cpu': 25.0, 'onscreen_normal_windows': 4}
    arm_word = 'on' if arm == 'direct' else 'off'
    return {
        'label': f'ab-{arm_word}-{kind}-{pattern}-{pair}', 'input': kind, 'pattern': pattern, 'timeout_ms': timeout_ms,
        'trials': len(values), 'started_at': f'2026-10-01T00:{order // 60:02d}:{order % 60:02d}+00:00',
        'arm': arm, 'pair': pair, 'attempt': attempt, 'slot': f'{mode}#{pair}/{arm}', 'runtime_class': runtime_class,
        'platform_pair': platform, 'extension': extension,
        'surface': summary['surface'],
        'host_load': {'start': load[0], 'end': load[1]},
        'path_hygiene': None if path_class is None else {
            'path_class': path_class, 'media_kinds': {'viewer': 'wired', 'host': 'wifi'}},
        'desktop': None if probe is None else {'before': check(probe[0]), 'after': check(probe[1])},
        'host_stages': {'groups': {}, 'scalars': {'dm_failures': dm_failures}} if host_stages else None,
        'host_stages_reason': None if host_stages else 'log_show_failed',
        'summary': summary, 'events': events,
    }


def class_reports(runtime_class, path_class, delta, *, modes=decide.MODES, pairs=3, center=60.0, run_offset=1.0, start=0,
                  first_pair=1):
    """A/B/A/B pairs in every mode: WebRTC around `center`, Direct `delta` ms away; runs differ by `run_offset`."""
    reports, order = [], start
    for mode_index, mode in enumerate(modes):
        arms = ('direct', 'webrtc') if mode_index % 2 == 0 else ('webrtc', 'direct')
        for pair in range(first_pair, first_pair + pairs):
            for arm in arms:
                offset = run_offset * (pair - first_pair - 1)
                values = base_values(center + offset + (delta if arm == 'direct' else 0))
                reports.append(make_report(arm, pair, values, mode=mode, path_class=path_class,
                                           runtime_class=runtime_class, order=order))
                order += 1
    return reports


def with_slow_tail(reports, extra_ms):
    """Every fifth Direct trial `extra_ms` slower: a tail difference with a clean median."""
    for report in reports:
        if report['arm'] == 'direct':
            for event in report['events']:
                if event.get('kind') == 'trial' and event['index'] % 5 == 0:
                    event['direct_media']['glass_ms'] += extra_ms
    return reports


PASSING_GATES = {'g1': {'passed': True, 'reasons': []}, 'g2': {'passed': True, 'reasons': []}}


def evaluate(reports, gates=PASSING_GATES, **options):
    return decide.evaluate(decide.attempts_from_reports(reports), gates=gates, resamples=RESAMPLES, **options)


def group(result, path_class, mode='key/solid'):
    return next(item for item in result['classes'] if item['path_class'] == path_class and item['mode'] == mode)


def accounting(result, runtime_class, mode='key/solid'):
    return next(item for item in result['groups'] if item['runtime_class'] == runtime_class and item['mode'] == mode)


class Statistics(unittest.TestCase):
    def test_percentiles_interpolate_linearly_at_n_minus_one_times_q(self):
        self.assertEqual(decide.percentile([1, 2, 3, 4], 0.5), 2.5)
        self.assertAlmostEqual(decide.percentile(list(range(101)), 0.99), 99.0)
        self.assertAlmostEqual(decide.percentile([10, 20], 0.9), 19.0)
        self.assertEqual(decide.percentile([7], 0.99), 7)

    def test_the_cluster_bootstrap_draws_direct_then_webrtc_runs_then_trials_in_order(self):
        direct = [[1.0, 2.0, 3.0], [4.0, 5.0]]
        webrtc = [[2.0, 2.5], [3.0, 3.5, 4.0]]
        rng = random.Random(decide.SEED)
        expected = {q: [] for q in decide.QUANTILES}
        for _ in range(50):
            pools = []
            for runs in (direct, webrtc):
                pooled = []
                for _run in runs:
                    run = runs[rng.randrange(len(runs))]
                    pooled.extend(run[rng.randrange(len(run))] for _value in run)
                pools.append(pooled)
            for q in decide.QUANTILES:
                expected[q].append(decide.percentile(pools[0], q) - decide.percentile(pools[1], q))
        intervals = decide.cluster_ci(random.Random(decide.SEED), direct, webrtc, 50)
        for q in decide.QUANTILES:
            self.assertEqual(intervals[q], (decide.percentile(expected[q], 0.025), decide.percentile(expected[q], 0.975)))

    def test_the_same_seed_gives_an_identical_interval(self):
        reports = class_reports('lan', 'wifi-lan', -8.0, modes=('key/solid',), run_offset=4.0)
        first = group(evaluate(reports), 'wifi-lan')['criteria']
        second = group(evaluate(copy.deepcopy(reports)), 'wifi-lan')['criteria']
        self.assertEqual(first['dp50'], second['dp50'])
        self.assertEqual(first['dp99'], second['dp99'])

    def test_spearman_is_a_rank_correlation_with_ties_averaged(self):
        self.assertAlmostEqual(decide.spearman([0.1, 0.2, 0.3], [5.0, 6.0, 9.0]), 1.0)
        self.assertAlmostEqual(decide.spearman([0.1, 0.2, 0.3], [9.0, 6.0, 5.0]), -1.0)
        self.assertIsNone(decide.spearman([0.1, 0.1, 0.1], [1.0, 2.0, 3.0]))
        self.assertIsNone(decide.spearman([0.1, 0.2], [1.0, 2.0]))


class TrialValues(unittest.TestCase):
    def test_each_arm_contributes_its_headline_and_a_timeout_counts_at_the_runs_timeout(self):
        direct = make_report('direct', 1, [40.0, 'timeout', 'not_sent', 'unmeasured'], timeout_ms=5000)
        values, counts = decide.trial_values(direct, 'direct')
        self.assertEqual(values, [40.0, 5000.0, 5000.0])
        self.assertEqual(counts, {'ok': 1, 'timeout': 1, 'unmeasured': 1, 'not_sent': 1})
        webrtc = make_report('webrtc', 1, [50.0, 'unmeasured', 'timeout'])
        self.assertEqual(decide.trial_values(webrtc, 'webrtc')[0], [50.0, 2000.0, 2000.0])

    def test_a_direct_trial_measured_through_video_has_no_headline(self):
        report = make_report('direct', 1, [40.0, 41.0])
        report['events'][2]['direct_media'] = None
        report['events'][2]['first'] = {'display_ms': 30.0}
        self.assertEqual(decide.trial_values(report, 'direct')[0], [40.0, 2000.0])

    def test_a_hidden_window_trial_counts_like_a_timeout_as_in_the_reference(self):
        report = make_report('webrtc', 1, [50.0, 60.0])
        report['events'][2]['outcome'] = 'invalid'
        self.assertEqual(decide.trial_values(report, 'webrtc')[0], [50.0, 2000.0])


class Validity(unittest.TestCase):
    def test_a_complete_run_is_valid(self):
        self.assertEqual(decide.run_validity(make_report('direct', 1, base_values(50))), {'valid': True, 'reasons': []})

    def test_each_criterion_names_its_reason(self):
        cases = {
            'no path_hygiene': dict(path_class=None),
            'path class unknown': dict(path_class='unknown'),
            'host load 4.50 at run end, over 4.0': dict(load=(1.0, 4.5)),
            'no desktop check': dict(probe=None),
            'desktop check before: median 12.5 ms, over 12 ms': dict(probe=(12.5, 8.0)),
            'run ended no_responder': dict(done='no_responder'),
            'no host stages (log_show_failed)': dict(host_stages=False),
        }
        for reason, change in cases.items():
            self.assertIn(reason, decide.run_validity(make_report('webrtc', 1, base_values(50), **change))['reasons'], reason)
        short = decide.run_validity(make_report('webrtc', 1, base_values(50, trials=60)))
        self.assertEqual(short['reasons'], ['60 attempted trials, not 100'])

    def test_a_probe_error_fails_the_desktop_check(self):
        report = make_report('webrtc', 1, base_values(50))
        report['desktop']['after'] = {'probe_error': 'build_failed'}
        self.assertIn('desktop check after: build_failed', decide.run_validity(report)['reasons'])

    def test_the_pair_partner_must_share_the_surface_and_the_path_class(self):
        first = make_report('direct', 1, base_values(50))
        self.assertTrue(decide.run_validity(make_report('webrtc', 1, base_values(50)), first)['valid'])
        other = decide.run_validity(make_report('webrtc', 1, base_values(50), surface=(1280, 768)), first)
        self.assertEqual(other['reasons'], ['surface differs from the pair partner'])
        wired = decide.run_validity(make_report('webrtc', 1, base_values(50), path_class='wired-lan'), first)
        self.assertEqual(wired['reasons'], ['path class wired-lan differs from the pair partner (wifi-lan)'])

    def test_validity_never_reads_latency_outcomes_or_covariates(self):
        fast = make_report('direct', 1, base_values(40))
        slow = make_report('direct', 1, ['timeout'] * 50 + ['unmeasured'] * 50, slow_share=0.9)
        slow['desktop']['before'].update(windowserver_cpu=90.0, onscreen_normal_windows=30, slow_share=0.8)
        self.assertEqual(decide.run_validity(fast), decide.run_validity(slow))
        invalid = [make_report('direct', 1, values, load=(5.0, 1.0)) for values in (base_values(40), ['timeout'] * 100)]
        self.assertEqual(decide.run_validity(invalid[0]), decide.run_validity(invalid[1]))


    def test_all_not_sent_run_is_invalid_and_evaluate_never_crashes_on_empty_values(self):
        all_not_sent = make_report('direct', 1, ['not_sent'] * decide.RUN_TRIALS)
        validity = decide.run_validity(all_not_sent)
        self.assertFalse(validity['valid'])
        self.assertTrue(any('not_sent' in reason for reason in validity['reasons']), validity)
        # 1 of 3 direct runs all-not_sent: marked invalid instead of crashing percentile([], q) in win/spearman.
        reports = class_reports('lan', 'wifi-lan', -10.0, modes=('key/solid',), pairs=3)
        reports[0] = make_report('direct', 1, ['not_sent'] * decide.RUN_TRIALS, mode='key/solid', path_class='wifi-lan')
        result = evaluate(reports)
        self.assertEqual(group(result, 'wifi-lan')['status'], 'UNEVALUATED')
        self.assertEqual(accounting(result, 'lan')['invalid'], 1)
        # All 3 direct runs all-not_sent: marked invalid, no IndexError.
        all_empty = class_reports('lan', 'wifi-lan', -10.0, modes=('key/solid',), pairs=3)
        for index, item in enumerate(all_empty):
            if item['arm'] == 'direct':
                all_empty[index] = make_report('direct', item['pair'], ['not_sent'] * decide.RUN_TRIALS,
                                               mode='key/solid', path_class='wifi-lan', order=index)
        empty_result = evaluate(all_empty)
        self.assertEqual(accounting(empty_result, 'lan')['status'], 'INVALID')
        self.assertEqual(group(empty_result, 'wifi-lan')['status'], 'INVALID')


class Accounting(unittest.TestCase):
    def test_zero_or_fewer_than_three_counted_pairs_leave_a_class_unevaluated(self):
        result = evaluate(class_reports('lan', 'wifi-lan', -10.0, modes=('key/solid',), pairs=2))
        self.assertEqual(group(result, 'wifi-lan')['status'], 'UNEVALUATED')
        self.assertIn('2 counted pairs, not 3', group(result, 'wifi-lan')['reasons'])
        self.assertIn('2 pairs, not 3', accounting(result, 'lan')['reasons'])
        none = evaluate(class_reports('lan', None, -10.0, modes=('key/solid',)))
        self.assertEqual(accounting(none, 'lan')['status'], 'INVALID')
        self.assertEqual(accounting(none, 'lan')['counted_pairs'], {})

    def test_a_pair_on_different_path_classes_counts_no_class_and_its_later_run_is_invalid(self):
        reports = class_reports('lan', 'wifi-lan', -10.0, modes=('key/solid',))
        later = next(report for report in reversed(reports) if report['pair'] == 3)
        later['path_hygiene']['path_class'] = 'wired-lan'
        result = evaluate(reports)
        self.assertEqual(accounting(result, 'lan')['counted_pairs'], {'wifi-lan': 2})
        attempt = next(item for item in accounting(result, 'lan')['attempts'] if item['slot'] == later['slot'])
        self.assertIn('path class wired-lan differs from the pair partner (wifi-lan)', attempt['reasons'])
        self.assertEqual(accounting(result, 'lan')['invalid'], 1)

    def rerun(self, slots):
        """Three valid pairs in key/solid, with the first attempt of each slot in `slots` invalid and rerun."""
        reports = class_reports('lan', 'wifi-lan', -10.0, modes=('key/solid',))
        for report in list(reports):
            if report['slot'] in slots:
                failed = copy.deepcopy(report)
                failed['host_load']['end'] = 6.0
                report['attempt'] = 2
                reports.append(failed)
        return evaluate(reports)

    def test_a_slot_counts_at_most_two_attempts_whatever_their_numbers(self):
        for third in (3, 2):
            reports = class_reports('lan', 'wifi-lan', -10.0, modes=('key/solid',), pairs=4)
            valid = reports[0]
            for attempt in (1, 2):
                failed = copy.deepcopy(valid)
                failed['attempt'] = attempt
                failed['desktop']['before']['median_ms'] = 20.0
                reports.append(failed)
            valid.update(attempt=third, started_at='2026-10-01T01:00:00+00:00')
            result = evaluate(reports)
            slot = [(item['attempt'], item['valid']) for item in accounting(result, 'lan')['attempts']
                    if item['slot'] == 'key/solid#1/direct']
            self.assertEqual(sorted(slot), sorted([(1, False), (2, False), (third, False)]), third)
            self.assertEqual((accounting(result, 'lan')['attempted'], accounting(result, 'lan')['invalid']), (10, 3))
            self.assertEqual(accounting(result, 'lan')['status'], 'INVALID')
            self.assertEqual(accounting(result, 'lan')['counted_pairs'], {'wifi-lan': 3}, 'pair 1 does not count')
            self.assertIn('beyond the 2 attempts a slot allows', accounting(result, 'lan')['reasons'])

    def test_a_rerun_of_a_valid_run_is_invalid_and_the_valid_run_stays_final(self):
        reports = class_reports('lan', 'wifi-lan', -10.0, modes=('key/solid',))
        rerun = make_report('direct', 1, base_values(200.0), attempt=2, order=99)
        result = evaluate(reports + [rerun])
        attempt = next(item for item in accounting(result, 'lan')['attempts'] if item['attempt'] == 2)
        self.assertEqual(attempt['reasons'], ['a rerun of a valid run in its slot'])
        self.assertEqual(accounting(result, 'lan')['counted_pairs'], {'wifi-lan': 3})
        self.assertAlmostEqual(group(result, 'wifi-lan')['criteria']['dp50']['value'], -10.0)

    def test_more_than_a_quarter_of_attempts_invalid_is_invalid_and_exactly_a_quarter_is_not(self):
        quarter = self.rerun({'key/solid#1/direct', 'key/solid#2/webrtc'})
        self.assertEqual((accounting(quarter, 'lan')['attempted'], accounting(quarter, 'lan')['invalid']), (8, 2))
        self.assertEqual(accounting(quarter, 'lan')['status'], 'EVALUATED')
        self.assertEqual(group(quarter, 'wifi-lan')['counted_pairs'], 3)
        over = self.rerun({'key/solid#1/direct', 'key/solid#2/webrtc', 'key/solid#3/direct'})
        self.assertEqual((accounting(over, 'lan')['attempted'], accounting(over, 'lan')['invalid']), (9, 3))
        self.assertEqual(accounting(over, 'lan')['status'], 'INVALID')
        self.assertEqual(group(over, 'wifi-lan')['status'], 'INVALID')


class Criteria(unittest.TestCase):
    def criteria(self, reports, path_class='wifi-lan'):
        return group(evaluate(reports), path_class)['criteria']

    def test_a_clear_gain_wins_and_is_not_worse(self):
        criteria = self.criteria(class_reports('lan', 'wifi-lan', -10.0, modes=('key/solid',)))
        self.assertAlmostEqual(criteria['dp50']['value'], -10.0)
        self.assertLess(criteria['dp50']['ci'][1], 0)
        for name in ('WIN', 'NOT_WORSE', 'TAILS', 'ROBUST'):
            self.assertEqual(criteria[name]['verdict'], 'PASS', name)

    def test_win_needs_every_pair_to_win(self):
        reports = class_reports('lan', 'wifi-lan', -10.0, modes=('key/solid',))
        slow = next(report for report in reports if report['arm'] == 'direct' and report['pair'] == 2)
        slow['events'] = [slow['events'][0]] + [trial_event(index + 1, 'direct', value)
                                                for index, value in enumerate(base_values(90))] + slow['events'][-1:]
        criteria = self.criteria(reports)
        self.assertEqual(criteria['WIN']['verdict'], 'FAIL')
        self.assertIn('pair 2', criteria['WIN']['reason'])

    def test_a_small_gain_is_not_a_win(self):
        self.assertEqual(self.criteria(class_reports('lan', 'wifi-lan', -4.0, modes=('key/solid',)))['WIN']['verdict'], 'FAIL')

    def test_not_worse_needs_its_interval_bound_as_well_as_the_estimate(self):
        tight = self.criteria(class_reports('lan', 'wifi-lan', 4.0, modes=('key/solid',)))
        self.assertEqual(tight['NOT_WORSE']['verdict'], 'PASS')
        # The same +4 ms estimate, but runs 12 ms apart: the upper bound passes +10 ms.
        loose = self.criteria(class_reports('lan', 'wifi-lan', 4.0, modes=('key/solid',), run_offset=12.0))
        self.assertAlmostEqual(loose['dp50']['value'], 4.0)
        self.assertGreater(loose['dp50']['ci'][1], 10.0)
        self.assertEqual(loose['NOT_WORSE']['verdict'], 'FAIL')
        self.assertIn('upper bound', loose['NOT_WORSE']['reason'])
        self.assertEqual(self.criteria(class_reports('lan', 'wifi-lan', 6.0, modes=('key/solid',)))['NOT_WORSE']['verdict'],
                         'FAIL')

    def test_tails_thresholds_follow_the_path_class(self):
        reports = with_slow_tail(class_reports('lan', 'wifi-lan', 0.0, modes=('key/solid',)), 20.0)
        wifi = self.criteria(reports)
        self.assertAlmostEqual(wifi['dp90']['value'], 12.8, places=6)
        self.assertEqual(wifi['TAILS']['verdict'], 'PASS', 'dp90 +12.8 is within wifi-lan\'s 20 ms')
        wired = copy.deepcopy(reports)
        for report in wired:
            report['path_hygiene']['path_class'] = 'wired-lan'
        self.assertEqual(self.criteria(wired, 'wired-lan')['TAILS']['verdict'], 'EXTEND', 'over wired-lan\'s 10 ms')
        clear = with_slow_tail(class_reports('lan', 'wired-lan', 0.0, modes=('key/solid',)), 40.0)
        tails = self.criteria(clear, 'wired-lan')['TAILS']
        self.assertEqual(tails['verdict'], 'FAIL', 'a threshold below the whole interval is final')
        self.assertIn('dp90', tails['reason'])

    def test_direct_does_not_look_better_because_its_worst_trials_timed_out(self):
        reports = class_reports('lan', 'wifi-lan', -10.0, modes=('key/solid',))
        for report in reports:
            for event in report['events']:
                if event.get('kind') != 'trial' or event['index'] % 25:
                    continue
                if report['arm'] == 'direct':
                    event.update(outcome='timeout', direct_media={'matched': 'none', 'glass_ms': None})
                else:
                    event['first']['display_ms'] = 400.0
        criteria = self.criteria(reports)
        self.assertGreater(criteria['dp99']['value'], 1000)
        self.assertEqual(criteria['TAILS']['verdict'], 'FAIL')
        self.assertEqual(criteria['ROBUST']['verdict'], 'FAIL')
        self.assertIn('timed-out share', criteria['ROBUST']['reason'])

    def test_an_ok_trial_without_its_headline_counts_as_timed_out_in_both_arms(self):
        for arm in ('direct', 'webrtc'):
            reports = class_reports('lan', 'wifi-lan', 0.0, modes=('key/solid',))
            for report in reports:
                if report['arm'] == arm:
                    for event in report['events'][1:6]:
                        if arm == 'direct':
                            event['direct_media']['glass_ms'] = None
                        else:
                            event['first']['display_ms'] = None
            robust = self.criteria(reports)['ROBUST']
            if arm == 'direct':
                self.assertEqual(robust['verdict'], 'FAIL')
                self.assertEqual(robust['timed_out_share'], {'direct': 0.05, 'webrtc': 0.0})
            else:
                self.assertEqual(robust['timed_out_share'], {'direct': 0.0, 'webrtc': 0.05})
                self.assertEqual(robust['verdict'], 'PASS')


class Robust(unittest.TestCase):
    def robust(self, reports):
        return group(evaluate(reports), 'wifi-lan')['criteria']['ROBUST']

    def reports_with(self, **change):
        reports = class_reports('lan', 'wifi-lan', -10.0, modes=('key/solid',))
        extra = make_report('direct', 1, base_values(50), attempt=2, order=99, **change)
        extra['attempt'] = 0
        return reports + [extra]

    def test_a_fallback_in_an_invalid_direct_run_still_fails(self):
        robust = self.robust(self.reports_with(fallbacks=1, load=(9.0, 9.0)))
        self.assertEqual(robust['verdict'], 'FAIL')
        self.assertIn('dm_fallback', robust['reason'])

    def test_a_run_without_host_stages_is_invalid_and_its_viewer_signs_still_count(self):
        reports = self.reports_with(host_stages=False, fallbacks=1)
        result = evaluate(reports)
        attempt = next(item for item in accounting(result, 'lan')['attempts'] if item['attempt'] == 0)
        self.assertIn('no host stages (log_show_failed)', attempt['reasons'])
        self.assertEqual(group(result, 'wifi-lan')['criteria']['ROBUST']['verdict'], 'FAIL')

    def test_host_failures_count_wherever_host_stages_were_read(self):
        self.assertIn('dm_failures', self.robust(self.reports_with(dm_failures=1))['reason'])

    def test_direct_media_that_never_presented_fails(self):
        reports = class_reports('lan', 'wifi-lan', -10.0, modes=('key/solid',))
        never = make_report('direct', 1, [], done='direct_media_never_presented', attempt=0, order=99)
        robust = self.robust(reports + [never])
        self.assertEqual(robust['verdict'], 'FAIL')
        self.assertIn('never presented', robust['reason'])

    def test_a_direct_run_that_started_trials_and_did_not_finish_fails(self):
        reports = class_reports('lan', 'wifi-lan', -10.0, modes=('key/solid',))
        cut = make_report('direct', 1, base_values(50, trials=40), done=None, attempt=0, order=99)
        robust = self.robust(reports + [cut])
        self.assertEqual(robust['verdict'], 'FAIL')
        self.assertIn('did not complete', robust['reason'])

    def test_a_trial_measured_through_video_after_direct_media_presented_fails(self):
        reports = class_reports('lan', 'wifi-lan', -10.0, modes=('key/solid',))
        direct = next(report for report in reports if report['arm'] == 'direct')
        direct['events'][50]['direct_media'] = None
        self.assertIn('<video>', self.robust(reports)['reason'])


def decision_reports(lan=None, wired=None, tailscale=None):
    reports = []
    if lan is not None:
        reports += class_reports('lan', 'wifi-lan', lan, start=0)
    if wired is not None:
        reports += class_reports('lan', 'wired-lan', wired, start=1000, first_pair=4)
    if tailscale is not None:
        reports += class_reports('tailscale', 'tailscale', tailscale, start=2000)
    return reports


class Decision(unittest.TestCase):
    def test_global_needs_the_lan_primary_to_win_and_tailscale_to_not_regress(self):
        result = evaluate(decision_reports(lan=-10.0, tailscale=0.0))
        self.assertEqual(result['decision'][PLATFORM]['decision'], 'global')
        self.assertIn('wired-lan: unmeasured', result['decision'][PLATFORM]['verdicts'])

    def test_while_wired_lan_is_unmeasured_lan_needs_tailscale_no_regression(self):
        result = evaluate(decision_reports(lan=-10.0, tailscale=20.0))
        verdict = result['decision'][PLATFORM]
        self.assertEqual(verdict['decision'], 'off')
        self.assertFalse(verdict['lan']['passed'])
        self.assertIn('Tailscale no-regression', verdict['lan']['reason'])
        self.assertIn('wired-lan: unmeasured', verdict['verdicts'])

    def test_lan_only_is_reachable_only_with_wired_lan_as_the_primary_class(self):
        result = evaluate(decision_reports(wired=-10.0, tailscale=20.0))
        verdict = result['decision'][PLATFORM]
        self.assertEqual(verdict['decision'], 'lan-only')
        self.assertEqual(verdict['lan']['primary'], 'wired-lan')
        self.assertNotIn('wired-lan: unmeasured', verdict['verdicts'])
        # Wired lan pairs measured and winning, the host-Wi-Fi class also measured: it only needs to be not worse.
        both = evaluate(decision_reports(lan=0.0, wired=-10.0, tailscale=20.0))
        self.assertEqual(both['decision'][PLATFORM]['decision'], 'lan-only')
        worse = evaluate(decision_reports(lan=15.0, wired=-10.0, tailscale=20.0))
        self.assertEqual(worse['decision'][PLATFORM]['decision'], 'off')

    def test_wired_lan_is_measured_by_its_counted_pairs_and_an_invalid_mode_keeps_lan_off(self):
        reports = decision_reports(wired=-10.0, tailscale=20.0)
        for pair in (4, 5, 6):
            reports.append(make_report('direct', pair, base_values(50), path_class='wired-lan', attempt=0, load=(9.0, 9.0),
                                       order=900 + pair))
        verdict = evaluate(reports)['decision'][PLATFORM]
        self.assertNotIn('wired-lan: unmeasured', verdict['verdicts'])
        self.assertEqual(verdict['lan']['primary'], 'wired-lan')
        self.assertEqual(verdict['decision'], 'off', 'more than a quarter invalid in key/solid keeps LAN off')

    def test_tailscale_only_needs_a_tailscale_win_and_a_lan_failure(self):
        result = evaluate(decision_reports(lan=0.0, tailscale=-10.0))
        self.assertEqual(result['decision'][PLATFORM]['decision'], 'tailscale-only')

    def test_off_when_nothing_wins(self):
        self.assertEqual(evaluate(decision_reports(lan=0.0, tailscale=0.0))['decision'][PLATFORM]['decision'], 'off')

    def test_both_gates_are_required(self):
        for failed in ('g1', 'g2'):
            gates = {**PASSING_GATES, failed: {'passed': False, 'reasons': ['missing']}}
            verdict = evaluate(decision_reports(lan=-10.0, tailscale=0.0), gates=gates)['decision'][PLATFORM]
            self.assertEqual(verdict['decision'], 'off', failed)
            self.assertIn(failed.upper(), verdict['reason'])


def extension(reports):
    for report in reports:
        report['extension'] = True
    return reports


class Extension(unittest.TestCase):
    """Section 6: only a TAILS failure whose threshold lies inside its interval asks for 2 more pairs, once."""

    def tails_reports(self, cls='tailscale', *, pairs=3, first_pair=1, start=0):
        runtime = 'tailscale' if cls == 'tailscale' else 'lan'
        return with_slow_tail(class_reports(runtime, cls, 0.0, modes=('key/solid',), run_offset=3.0, pairs=pairs,
                                            first_pair=first_pair, start=start), 20.0)

    def extension_pairs(self, count, cls='tailscale', first_pair=4):
        return extension(self.tails_reports(cls, pairs=count, first_pair=first_pair, start=500))

    def test_a_tails_failure_inside_its_interval_asks_for_two_more_pairs_once_and_that_result_is_final(self):
        design = self.tails_reports()
        self.assertEqual(group(evaluate(design), 'tailscale')['criteria']['TAILS']['verdict'], 'EXTEND')
        result = evaluate(design + self.extension_pairs(2))
        entry = group(result, 'tailscale')
        self.assertEqual(entry['counted_pairs'], 5)
        self.assertIn(entry['criteria']['TAILS']['verdict'], ('PASS', 'FAIL'))
        self.assertEqual(accounting(result, 'tailscale')['invalid'], 0)

    def test_pairs_that_tails_did_not_ask_for_are_invalid_and_never_count(self):
        design = class_reports('lan', 'wifi-lan', -6.0, modes=('key/solid',), run_offset=6.0)
        criteria = group(evaluate(design), 'wifi-lan')['criteria']
        self.assertEqual((criteria['TAILS']['verdict'], criteria['WIN']['verdict']), ('PASS', 'FAIL'))
        extra = extension(class_reports('lan', 'wifi-lan', -6.0, modes=('key/solid',), run_offset=0.5, pairs=2,
                                        first_pair=4, start=500))
        result = evaluate(design + extra)
        self.assertEqual((accounting(result, 'lan')['attempted'], accounting(result, 'lan')['invalid']), (10, 4))
        self.assertEqual(accounting(result, 'lan')['counted_pairs'], {'wifi-lan': 3})
        self.assertEqual(group(result, 'wifi-lan')['status'], 'INVALID')
        self.assertIn('an extension TAILS did not ask for', accounting(result, 'lan')['reasons'])

    def test_an_extension_of_other_than_two_new_pairs_is_refused_and_spends_the_extension(self):
        one = evaluate(self.tails_reports() + self.extension_pairs(1))
        self.assertEqual(accounting(one, 'tailscale')['invalid'], 2)
        self.assertIn('1 extension pair, not 2', accounting(one, 'tailscale')['reasons'])
        entry = group(one, 'tailscale')
        self.assertEqual((entry['counted_pairs'], entry['criteria']['TAILS']['verdict']), (3, 'FAIL'))
        three = evaluate(self.tails_reports() + self.extension_pairs(3))
        self.assertEqual(group(three, 'tailscale')['status'], 'INVALID')
        reused = evaluate(self.tails_reports() + self.extension_pairs(2, first_pair=3))
        self.assertIn('an extension pair reuses a pair number of the design',
                      accounting(reused, 'tailscale')['reasons'])
        self.assertEqual(accounting(reused, 'tailscale')['counted_pairs'], {'tailscale': 3})

    def test_an_extension_pair_on_a_class_that_did_not_ask_is_invalid_and_does_not_count(self):
        design = self.tails_reports('wired-lan')
        self.assertEqual(group(evaluate(design), 'wired-lan')['criteria']['TAILS']['verdict'], 'EXTEND')
        extra = self.extension_pairs(2, 'wired-lan')
        for report in extra:
            if report['pair'] == 5:
                report['path_hygiene']['path_class'] = 'wifi-lan'
        result = evaluate(design + extra)
        self.assertEqual(accounting(result, 'lan')['counted_pairs'], {'wired-lan': 4})
        self.assertEqual(accounting(result, 'lan')['invalid'], 2)
        self.assertIn('an extension pair on wifi-lan, which did not ask for one', accounting(result, 'lan')['reasons'])
        self.assertEqual(group(result, 'wifi-lan')['counted_pairs'], 0)
        self.assertEqual(group(result, 'wired-lan')['counted_pairs'], 4)
        self.assertNotEqual(group(result, 'wired-lan')['criteria']['TAILS']['verdict'], 'EXTEND')


class Gates(unittest.TestCase):
    QUALITY = {'encoder_settled_psnr_delta_db': {'1188x768': -0.05, '1920x1240': 0.02}, 'encoder_colour_max_delta': 1,
               'presenter_text_psnr_delta_db': 0.0, 'presenter_colour_max_delta': 2, 'webrtc_psnr_delta_db': None}

    @staticmethod
    def webrtc(*deltas):
        """The (iii) fields as latency_quality.py writes them: every size's delta and the largest |delta|, sign kept."""
        by_size = dict(zip(('1280x828', '1920x1240'), deltas))
        return {'webrtc_psnr_delta_db': max(deltas, key=abs), 'webrtc_psnr_delta_db_by_size': by_size}

    def test_quality_numbers_pass_within_their_tolerances(self):
        self.assertEqual(decide.quality_gate(self.QUALITY), {'passed': True, 'reasons': []})
        self.assertTrue(decide.quality_gate({**self.QUALITY, **self.webrtc(-0.4, 0.1)})['passed'])

    def test_direct_fails_against_webrtc_only_when_more_than_half_a_db_less_sharp_at_some_size(self):
        # Revision 3 (owner ruling 2026-10-01): G2(iii) is one-sided, per measured size.
        for deltas, passed in (((5.0, 5.0), True), ((3.83, 5.99), True), ((-0.4, 2.0), True), ((-0.5, 0.0), True),
                               ((-0.6, 0.0), False), ((5.0, -0.6), False)):
            gate = decide.quality_gate({**self.QUALITY, **self.webrtc(*deltas)})
            self.assertEqual(gate['passed'], passed, (deltas, gate))
        gate = decide.quality_gate({**self.QUALITY, **self.webrtc(5.0, -0.6)})
        self.assertEqual(gate['reasons'], ['Direct against WebRTC text PSNR at 1920x1240: -0.6 dB, more than 0.5 below'])
        unsized = decide.quality_gate({**self.QUALITY, 'webrtc_psnr_delta_db': 5.0})
        self.assertFalse(unsized['passed'], 'a single number without its sizes')
        null = {'webrtc_psnr_delta_db': None, 'webrtc_psnr_delta_db_by_size': {'1280x828': None, '1920x1240': None}}
        self.assertTrue(decide.quality_gate({**self.QUALITY, **null})['passed'], 'null where no probe exists, as before')

    def test_quality_numbers_outside_a_tolerance_or_missing_fail(self):
        cases = [({'encoder_settled_psnr_delta_db': {'1188x768': -0.2, '1920x1240': 0.0}}, 'encoder text PSNR at 1188x768'),
                 ({'encoder_settled_psnr_delta_db': {'1188x768': 0.0}}, 'encoder text PSNR at 1920x1240'),
                 ({'encoder_colour_max_delta': 3}, 'encoder colour'),
                 ({'presenter_text_psnr_delta_db': -0.11}, 'presenter text PSNR'),
                 ({'presenter_colour_max_delta': None}, 'presenter colour'),
                 (Gates.webrtc(-0.6, 0.2), 'Direct against WebRTC')]
        for change, reason in cases:
            gate = decide.quality_gate({**self.QUALITY, **change})
            self.assertFalse(gate['passed'], change)
            self.assertTrue(any(reason in text for text in gate['reasons']), (change, gate))
        missing = dict(self.QUALITY)
        del missing['webrtc_psnr_delta_db']
        self.assertFalse(decide.quality_gate(missing)['passed'])
        self.assertFalse(decide.quality_gate(None)['passed'])

    def fault_suite(self, directory, *, skip=None, total=500.0, done='completed', after_ok=True):
        runs = []
        for value, kind, param in (('drop_all:5000', 'drop_all', None), ('drop_ratio:5000:40', 'drop_ratio', 40),
                                   ('size_ceiling:5000:1000', 'size_ceiling', 1000), ('decode_error:5000', 'decode_error', None)):
            if kind == skip:
                continue
            events = [{'kind': 'trial', 'outcome': 'ok'}, {'kind': 'dm_fallback'},
                      {'kind': 'trial', 'outcome': 'ok' if after_ok else 'timeout'}]
            path = Path(directory) / f'{kind}.json'
            path.write_text(json.dumps({'events': events}))
            fallback = {'fault_onset_ms': 5000.0, 'webrtc_frame_ms': 5000.0 + total}
            runs.append({'key': f'fault/{kind}', 'report': str(path), 'dm_fault': {'kind': kind, 'param': param, 'value': value},
                         'summary': {'done': done, 'dm_fallback': [fallback]}})
        return {'kind': 'latency_suite', 'runs': runs}

    def test_fallback_gate_needs_every_fault_within_its_bound_with_the_session_and_input_intact(self):
        with tempfile.TemporaryDirectory() as directory:
            self.assertEqual(decide.fallback_gate(self.fault_suite(directory)), {'passed': True, 'reasons': []})
            for change, reason in ((dict(skip='decode_error'), 'decode_error: no run'),
                                   (dict(total=580.0), 'drop_ratio: 580 ms, over 550 ms'),
                                   (dict(done='no_responder'), 'session'),
                                   (dict(after_ok=False), 'input')):
                gate = decide.fallback_gate(self.fault_suite(directory, **change))
                self.assertFalse(gate['passed'], change)
                self.assertTrue(any(reason in text for text in gate['reasons']), (change, gate))
        self.assertFalse(decide.fallback_gate(None)['passed'])


G1_FIXTURE = Path(__file__).resolve().parent / 'latency/fixtures/g1-relative'


class FaultSuiteReports(unittest.TestCase):
    """Round 5's fault suites stored report paths relative to the directory the suite ran in, so G1 read no report
    from anywhere else. The fixture's paths name a directory that does not exist next to the suite file."""

    def gate_from_elsewhere(self, directory):
        [suite] = Path(directory).glob('*-suite.json')
        with tempfile.TemporaryDirectory() as elsewhere, contextlib.chdir(elsewhere):
            ab = write_suite(elsewhere, decision_reports(lan=-10.0))
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                decide.main(['--ab', str(ab), '--fallback', str(suite), '--resamples', str(RESAMPLES)])
        return next((line for line in out.getvalue().splitlines() if line.startswith('G1:')), out.getvalue())

    def test_a_fault_suite_reads_its_reports_from_any_working_directory(self):
        self.assertEqual(self.gate_from_elsewhere(G1_FIXTURE), 'G1: PASS')

    def test_reports_without_an_ok_trial_after_the_fallback_still_fail_for_that_reason(self):
        with tempfile.TemporaryDirectory() as directory:
            for path in G1_FIXTURE.iterdir():
                value = json.loads(path.read_text())
                for event in value.get('events', ()):
                    if event.get('kind') == 'trial' and event['index'] == 2:
                        event['outcome'] = 'timeout'
                Path(directory, path.name).write_text(json.dumps(value))
            line = self.gate_from_elsewhere(directory)
        self.assertTrue(line.startswith('G1: FAIL'), line)
        for kind in decide.FALLBACK_FAULTS:
            self.assertIn(f'{kind}: input: no ok trial after the fallback', line)
        self.assertNotIn('no fallback observed', line)


def write_suite(directory, reports, missing=(), **fields):
    """An A/B suite file listing `reports` as its attempts, then `missing` attempts that wrote no report."""
    attempts = []
    for index, report in enumerate(reports):
        path = Path(directory, f'{index:03d}.json')
        path.write_text(json.dumps(report))
        attempts.append({key: report[key] for key in ('slot', 'attempt', 'arm', 'pair', 'runtime_class')}
                        | {'mode': f'{report["input"]}/{report["pattern"]}', 'report': path.name,
                           'extension': False, 'validity': {'valid': True, 'reasons': []}})
    attempts += [{**attempt, 'report': None, 'validity': {'valid': False, 'reasons': ['run failed']}}
                 for attempt in missing]
    suite = Path(directory, 'suite.json')
    suite.write_text(json.dumps({'kind': 'latency_ab_suite', 'attempts': attempts, 'extensions': [], **fields}))
    return suite


class SuiteInput(unittest.TestCase):
    def test_an_attempt_without_a_report_stays_in_its_platform_pairs_accounting(self):
        reports = class_reports('lan', 'wifi-lan', -10.0, modes=('key/solid',), pairs=4)
        for report in reports[0], reports[3]:
            report['desktop']['before']['median_ms'] = 20.0
        rerun = next(report for report in reports if report['slot'] == 'key/solid#3/webrtc')
        rerun['attempt'] = 2
        missing = [{'slot': 'key/solid#3/webrtc', 'attempt': 1, 'arm': 'webrtc', 'pair': 3, 'mode': 'key/solid',
                    'runtime_class': 'lan', 'extension': False}]
        for fields in ({'platform_pair': PLATFORM}, {}):
            with tempfile.TemporaryDirectory() as directory:
                if not fields:
                    missing[0]['platform_pair'] = PLATFORM
                suite = write_suite(directory, reports, missing, **fields)
                result = decide.evaluate(decide.attempts_from_suite(suite), gates=PASSING_GATES, resamples=RESAMPLES)
            self.assertEqual([(group['platform_pair'], group['attempted'], group['invalid'], group['status'])
                              for group in result['groups']], [(PLATFORM, 9, 3, 'INVALID')], fields)
            self.assertEqual(list(result['decision']), [PLATFORM])

    def test_start_time_not_argument_order_decides_which_of_two_suites_runs_is_final(self):
        with tempfile.TemporaryDirectory() as first, tempfile.TemporaryDirectory() as second:
            earlier = write_suite(first, class_reports('lan', 'wifi-lan', -10.0, modes=('key/solid',)),
                                  started_at='2026-10-01T00:00:00+00:00', platform_pair=PLATFORM)
            later = write_suite(second, class_reports('lan', 'wifi-lan', 10.0, modes=('key/solid',), pairs=1),
                                started_at='2026-10-02T00:00:00+00:00', platform_pair=PLATFORM)
            results = [decide.evaluate(decide.gather(argparse.Namespace(ab=[str(path) for path in order], reports=[])),
                                       gates=PASSING_GATES, resamples=RESAMPLES)
                       for order in ((earlier, later), (later, earlier))]
        self.assertEqual(json.dumps(results[0], default=str), json.dumps(results[1], default=str))
        self.assertEqual((accounting(results[0], 'lan')['attempted'], accounting(results[0], 'lan')['invalid']), (8, 2))
        self.assertAlmostEqual(group(results[0], 'wifi-lan')['criteria']['dp50']['value'], -10.0)

    def test_the_suite_records_platform_pair_before_the_report_does(self):
        reports = class_reports('lan', 'wifi-lan', -10.0, modes=('key/solid',))
        for report in reports:
            report['platform_pair'] = 'macos-arm64/unknown'
        with tempfile.TemporaryDirectory() as directory:
            attempts = decide.attempts_from_suite(write_suite(directory, reports, platform_pair=PLATFORM))
        self.assertEqual({item['platform_pair'] for item in attempts}, {PLATFORM})


class Cli(unittest.TestCase):
    def run_cli(self, *args):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = decide.main([*args, '--resamples', str(RESAMPLES)])
        return code, out.getvalue()

    def write(self, directory, reports):
        for index, report in enumerate(reports):
            Path(directory, f'{index:03d}-{report["label"]}.json').write_text(json.dumps(report))

    def test_plain_reports_without_the_rule_records_are_invalid_with_their_reasons(self):
        with tempfile.TemporaryDirectory() as directory:
            reports = []
            for report in class_reports('lan', 'wifi-lan', 0.0, pairs=2):
                for name in ('path_hygiene', 'host_load', 'desktop', 'arm', 'pair', 'attempt', 'slot', 'runtime_class',
                             'platform_pair'):
                    report.pop(name)
                report['events'] = report['events'][:61] + [{'kind': 'done', 'reason': 'completed', 'trials': 60}]
                report['summary']['paths'] = {'unknown->private/v4 (host/host udp)': 60}
                reports.append(report)
            self.write(directory, reports)
            code, text = self.run_cli('--reports', directory)
        self.assertEqual(code, 2)
        for mode in decide.MODES:
            line = next(line for line in text.splitlines() if line.startswith(f'{mode} ') and 'INVALID' in line)
            self.assertIn('no path_hygiene; no desktop check; 60 attempted trials, not 100; 2 pairs, not 3', line)
        self.assertIn('wired-lan: unmeasured', text)
        self.assertNotRegex(text, r'\d+\.\d+\.\d+\.\d+')

    def test_diagnostic_mode_computes_the_criteria_without_a_decision(self):
        with tempfile.TemporaryDirectory() as directory:
            reports = class_reports('lan', 'wifi-lan', 5.0, pairs=2)
            for report in reports:
                report.pop('path_hygiene')
            self.write(directory, reports)
            code, text = self.run_cli('--reports', directory, '--diagnostic')
        self.assertEqual(code, 0)
        self.assertIn('DIAGNOSTIC', text)
        self.assertRegex(text, r'key/solid .*dp50 \+5\.0 \[')
        self.assertNotIn('decision:', text)

    def test_diagnostic_mode_skips_a_group_whose_runs_measured_no_trial(self):
        # A host that stopped answering leaves reports with no trials and no path class in both arms.
        with tempfile.TemporaryDirectory() as directory:
            reports = class_reports('lan', 'wifi-lan', 5.0, pairs=2)
            reports += [make_report(arm, 3, [], path_class=None, done=None, order=90 + index)
                        for index, arm in enumerate(('direct', 'webrtc'))]
            self.write(directory, reports)
            code, text = self.run_cli('--reports', directory, '--diagnostic')
        self.assertEqual(code, 0)
        self.assertRegex(text, r'key/solid .*wifi-lan.*dp50 \+5\.0 \[')

    def test_diagnostic_mode_leaves_out_a_run_without_trials_beside_measured_runs(self):
        # A host that stopped answering mid-suite: the run keeps its path class but measured no trial.
        with tempfile.TemporaryDirectory() as directory:
            reports = class_reports('lan', 'wifi-lan', 5.0, pairs=2)
            reports += [make_report(arm, 3, [], order=90 + index) for index, arm in enumerate(('direct', 'webrtc'))]
            self.write(directory, reports)
            code, text = self.run_cli('--reports', directory, '--diagnostic')
        self.assertEqual(code, 0)
        self.assertRegex(text, r'key/solid .*wifi-lan.*dp50 \+5\.0 \[')

    def test_a_suite_file_lists_its_attempts_and_writes_the_same_as_json(self):
        with tempfile.TemporaryDirectory() as directory:
            suite = write_suite(directory, decision_reports(lan=-10.0, tailscale=0.0))
            quality = Path(directory, 'quality.json')
            quality.write_text(json.dumps(Gates.QUALITY))
            with tempfile.TemporaryDirectory() as faults:
                fault = Path(directory, 'faults.json')
                fault.write_text(json.dumps(Gates().fault_suite(faults)))
                output = Path(directory, 'out.json')
                code, text = self.run_cli('--ab', str(suite), '--fallback', str(fault), '--quality', str(quality),
                                          '--json', str(output))
                written = json.loads(output.read_text())
        self.assertEqual(code, 0)
        self.assertIn('decision: global', text)
        self.assertEqual(written['decision'][PLATFORM]['decision'], 'global')
        self.assertIn('spearman', text)
        self.assertFalse(re.search(r'\d+\.\d+\.\d+\.\d+', text))

    def test_a_round_7_wifi_rule_suite_is_refused_and_pointed_to_its_own_evaluator(self):
        # Its 60-trial runs would all fail revision 2's validity and read as a decision of off.
        with tempfile.TemporaryDirectory() as directory:
            suite = write_suite(directory, decision_reports(lan=-10.0, tailscale=0.0), rule='wifi-r7')
            errors = io.StringIO()
            with contextlib.redirect_stderr(errors):
                code, text = self.run_cli('--ab', str(suite))
        self.assertEqual((code, text), (2, ''))
        self.assertIn('latency_wifi_rule.py', errors.getvalue())


if __name__ == '__main__':
    unittest.main()
