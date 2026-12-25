"""Tests for latency_wifi_rule.py, the round-7 Wi-Fi rule's evaluator (docs/latency.md, "Round-7 Wi-Fi rule
(pre-registered)"). Reports are synthetic, built from the fixtures in latency/fixtures/wifi-r7."""
import contextlib
import copy
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import latency_decide as decide  # noqa: E402
import latency_wifi_rule as wifi  # noqa: E402

FIXTURES = Path(__file__).resolve().parent / 'latency/fixtures/wifi-r7'
BASE = {arm: json.loads((FIXTURES / f'{arm}-run.json').read_text()) for arm in decide.ARMS}
PLATFORM = 'macos-arm64/macos'
# Five levels, so two pooled 60-trial runs hold 24 trials per level and every percentile the rule reads lands on a tie:
# the expected differences are exact.
LEVELS = (0, 4, 8, 12, 16)


def values(center, trials=wifi.RUN_TRIALS):
    return [center + LEVELS[index % len(LEVELS)] for index in range(trials)]


def trial(index, arm, value):
    """One trial; `value` is the arm's headline, 'timeout' or 'not_sent'."""
    outcome = value if value in ('timeout', 'not_sent') else 'ok'
    headline = value if outcome == 'ok' else None
    event = {'kind': 'trial', 'index': index, 'outcome': outcome, 'first': None}
    if arm == 'direct':
        event['direct_media'] = {'matched': 'luma' if headline is not None else 'none', 'glass_ms': headline}
    elif headline is not None:
        event['first'] = {'display_ms': headline}
    return event


def run(arm, pair, trial_values, mode='key/solid', attempt=1, edit=None):
    """A run report from the arm's fixture with these trials; `edit(report)` changes its records."""
    report = copy.deepcopy(BASE[arm])
    kind, pattern = mode.split('/')
    events = report['events']
    report.update(label=f'r7-wifi-{"on" if arm == "direct" else "off"}-{kind}-{pattern}-{pair}', input=kind,
                  pattern=pattern, pair=pair, attempt=attempt, slot=f'{mode}#{pair}/{arm}', trials=len(trial_values),
                  events=[events[0], *(trial(index + 1, arm, value) for index, value in enumerate(trial_values)),
                          {**events[-1], 'trials': len(trial_values)}])
    if edit:
        edit(report)
    return report


def design(delta=-10.0, modes=wifi.MODES, edits=None, reruns=None):
    """The rule's design in suite order: per mode, 2 pairs A/B/A/B with the first arm alternating between modes;
    WebRTC around 60 ms and Direct `delta` away. `edits` maps a slot to an edit of its first attempt, and `reruns`
    maps a slot to the edit of a second attempt that follows it."""
    edits, reruns, reports = edits or {}, reruns or {}, []
    for index, mode in enumerate(modes):
        arms = decide.ARMS if index % 2 == 0 else tuple(reversed(decide.ARMS))
        for pair in range(1, wifi.PAIRS + 1):
            for arm in arms:
                slot = f'{mode}#{pair}/{arm}'
                center = 60.0 + (delta if arm == 'direct' else 0.0)
                reports.append(run(arm, pair, values(center), mode, edit=edits.get(slot)))
                if slot in reruns:
                    reports.append(run(arm, pair, values(center), mode, attempt=2, edit=reruns[slot]))
    return reports


def write_suite(directory, reports, **fields):
    """An A/B suite file of the rule listing `reports` as its attempts, in order."""
    attempts = []
    for index, report in enumerate(reports):
        path = Path(directory, f'{index:03d}.json')
        path.write_text(json.dumps(report))
        attempts.append({key: report[key] for key in ('slot', 'attempt', 'arm', 'pair', 'runtime_class')}
                        | {'mode': f'{report["input"]}/{report["pattern"]}', 'report': path.name, 'extension': False})
    suite = Path(directory, 'suite.json')
    suite.write_text(json.dumps({'kind': 'latency_ab_suite', 'rule': 'wifi-r7', 'platform_pair': PLATFORM,
                                 'started_at': '2026-10-03T00:00:00+00:00', 'attempts': attempts, **fields}))
    return suite


def evaluate(reports):
    with tempfile.TemporaryDirectory() as directory:
        return wifi.evaluate(decide.attempts_from_suite(write_suite(directory, reports)))


def set_path(**changes):
    def edit(report):
        hygiene = report['path_hygiene']
        for name, value in changes.items():
            if name in ('viewer', 'host'):
                hygiene['media_kinds'][name] = value
            elif name == 'host_wifi_mb':
                hygiene['host']['wifi_mb'] = value
            else:
                hygiene[name] = value
    return edit


def add_event(event):
    return lambda report: report['events'].insert(-1, event)


class RunValidity(unittest.TestCase):
    def check(self, arm, edit, trial_values=None):
        return wifi.run_validity(run(arm, 1, trial_values or values(60.0), edit=edit))

    def test_a_wifi_lan_run_with_the_host_on_wifi_and_the_viewer_wired_is_valid_whatever_the_host_load(self):
        def loaded(report):
            report['host_load'] = {'start': 1.0, 'end': 6.0}
            report['desktop']['after']['median_ms'] = 30.0
        for arm in decide.ARMS:
            self.assertEqual(self.check(arm, loaded), {'valid': True, 'reasons': []})

    def test_each_invalid_record_names_its_reason(self):
        def armed_tee(report):
            report['events'][0]['tee_presenter'] = True

        def done(reason):
            return lambda report: report['events'][-1].update(reason=reason)
        cases = [
            ('direct', set_path(path_class='wired-lan', host='wired'), None, 'path class wired-lan'),
            ('webrtc', set_path(host='wired', viewer='wifi'), None, 'host media socket wired, not wifi'),
            ('direct', set_path(viewer='wifi'), None, 'viewer media socket wifi, not wired'),
            ('webrtc', armed_tee, None, 'a native-presenter tee at arming'),
            ('direct', set_path(host_wifi_mb=None), None, 'no host Wi-Fi megabytes'),
            ('direct', done('direct_media_never_presented'), None, 'run ended direct_media_never_presented'),
            ('webrtc', None, values(60.0, 59), '59 attempted trials, not 60'),
            ('direct', lambda report: report.update(host_stages=None, host_stages_reason='no_line'), None,
             'no host stages (no_line)'),
        ]
        for arm, edit, trial_values, reason in cases:
            validity = self.check(arm, edit, trial_values)
            self.assertFalse(validity['valid'], reason)
            self.assertTrue(any(reason in text for text in validity['reasons']), (reason, validity))

    def test_the_host_wifi_must_carry_half_of_the_host_media_sockets_megabytes(self):
        # A socket bound to the Wi-Fi address whose traffic left over another interface is not a Wi-Fi run.
        for arm, socket in (('direct', 'direct'), ('webrtc', 'webrtc')):
            report = run(arm, 1, values(60.0))
            host = report['path_hygiene']['host']
            half = (host[socket]['mb_in'] + host[socket]['mb_out']) / 2
            host['wifi_mb'] = half
            self.assertTrue(wifi.run_validity(report)['valid'], arm)
            host['wifi_mb'] = round(half - 0.01, 2)
            reasons = wifi.run_validity(report)['reasons']
            self.assertTrue(any('under half' in reason for reason in reasons), (arm, reasons))

    def test_the_pair_partner_must_share_surface_path_class_and_viewer_media_socket(self):
        partner = run('direct', 1, values(60.0))
        report = run('webrtc', 1, values(60.0), edit=set_path(viewer='wifi'))
        self.assertIn('viewer media socket wifi differs from the pair partner (wired)',
                      wifi.run_validity(report, partner)['reasons'])
        report = run('webrtc', 1, values(60.0), edit=lambda value: value.update(surface={'width': 1920, 'height': 1240}))
        self.assertIn('surface differs from the pair partner', wifi.run_validity(report, partner)['reasons'])


class Verdict(unittest.TestCase):
    def test_keep_when_every_mode_has_two_pairs_within_both_limits_and_no_fallback(self):
        result = evaluate(design(delta=wifi.DP50_MAX_MS))
        self.assertEqual(result['decision'], 'keep')
        for mode in wifi.MODES:
            entry = result['modes'][mode]
            self.assertEqual((entry['verdict'], entry['counted_pairs'], entry['n']),
                             ('keep', 2, {'direct': 120, 'webrtc': 120}), mode)
            self.assertEqual((entry['dp50'], entry['dp90']), (5.0, 5.0))
            self.assertEqual(entry['webrtc'], {'p50': 68.0, 'p90': 76.0, 'p99': 76.0})
            self.assertEqual(entry['fallback_signs'], [])
            self.assertEqual({(item['viewer'], item['host']) for item in entry['media_sockets']}, {('wired', 'wifi')})

    def test_a_p50_over_five_ms_worse_restricts(self):
        result = evaluate(design(delta=5.1))
        self.assertEqual(result['decision'], 'restrict')
        entry = result['modes']['key/solid']
        self.assertEqual(entry['verdict'], 'restrict')
        self.assertIn('dp50 +5.1 ms is above +5.0', entry['reasons'])

    def test_a_p90_over_twenty_ms_worse_restricts_with_the_p50_within_its_limit(self):
        def slow_top(report):
            # Direct's top level 20.1 ms slower: p50 unchanged, p90 20.1 ms worse.
            for event in report['events']:
                if event.get('kind') == 'trial' and event['direct_media']['glass_ms'] == 76.0:
                    event['direct_media']['glass_ms'] = 96.1
        reports = design(delta=0.0, modes=('key/busy',), edits={'key/busy#1/direct': slow_top,
                                                                 'key/busy#2/direct': slow_top})
        entry = evaluate(reports)['modes']['key/busy']
        self.assertEqual(entry['dp50'], 0.0)
        self.assertAlmostEqual(entry['dp90'], 20.1)
        self.assertEqual(entry['verdict'], 'restrict')
        self.assertTrue(any(reason.startswith('dp90 +20.1 ms is above +20.0') for reason in entry['reasons']))

    def test_one_fallback_in_an_invalid_direct_attempt_restricts_although_its_rerun_counts(self):
        def wired_with_fallback(report):
            set_path(path_class='wired-lan', host='wired')(report)
            add_event({'kind': 'dm_fallback', 'fault_onset_ms': 1.0, 'terminal_ms': 2.0})(report)
        reports = design(edits={'key/text#2/direct': wired_with_fallback}, reruns={'key/text#2/direct': None})
        result = evaluate(reports)
        entry = result['modes']['key/text']
        self.assertEqual(entry['counted_pairs'], 2)
        self.assertEqual(entry['fallback_signs'], ['dm_fallback (key/text#2/direct attempt 1)'])
        self.assertEqual((entry['verdict'], result['decision']), ('restrict', 'restrict'))

    def test_a_mode_with_one_counted_pair_restricts(self):
        never = {'click/solid#2/webrtc': set_path(path_class='wired-lan', host='wired')}
        reports = design(edits=never, reruns={'click/solid#2/webrtc': set_path(path_class='wired-lan', host='wired')})
        entry = evaluate(reports)['modes']['click/solid']
        self.assertEqual((entry['counted_pairs'], entry['verdict']), (1, 'restrict'))
        self.assertIn('1 counted pairs, not 2', entry['reasons'])

    def test_a_mode_with_no_data_restricts(self):
        result = evaluate(design(modes=wifi.MODES[:3]))
        self.assertEqual(result['modes']['key/text']['counted_pairs'], 0)
        self.assertEqual(result['decision'], 'restrict')


    def test_all_not_sent_runs_and_missing_deltas_restrict_rather_than_keep(self):
        reports = design(delta=-10.0)
        for index, item in enumerate(reports):
            if item['input'] == 'key' and item['pattern'] == 'solid' and item['arm'] == 'direct':
                reports[index] = run('direct', item['pair'], ['not_sent'] * wifi.RUN_TRIALS, 'key/solid')
        validity = wifi.run_validity(reports[0])
        self.assertFalse(validity['valid'])
        self.assertTrue(any('not_sent' in reason for reason in validity['reasons']), validity)
        result = evaluate(reports)
        self.assertEqual(result['decision'], 'restrict')
        self.assertEqual(result['modes']['key/solid']['verdict'], 'restrict')
        # Even if keep_failures receives a mode entry with 2 counted pairs but missing deltas, it must restrict.
        missing_deltas = {'counted_pairs': wifi.PAIRS, 'dp50': None, 'dp90': None, 'fallback_signs': []}
        reasons = wifi.keep_failures(missing_deltas)
        self.assertTrue(any('dp50' in reason for reason in reasons), reasons)
        self.assertTrue(any('dp90' in reason for reason in reasons), reasons)
        with tempfile.TemporaryDirectory() as directory:
            suite = write_suite(directory, reports)
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                code = wifi.main(['--ab', str(suite)])
        self.assertEqual(code, 1)


class TrialValues(unittest.TestCase):
    def test_a_timeout_counts_at_the_runs_timeout_and_moves_the_p90(self):
        timeouts = values(50.0)
        for index in range(0, 60, 4):  # 15 of 60, a quarter
            timeouts[index] = 'timeout'
        reports = design(modes=('key/solid',))
        reports[0] = run('direct', 1, timeouts)
        entry = evaluate(reports)['modes']['key/solid']
        self.assertEqual(entry['n']['direct'], 120)
        self.assertEqual(entry['direct']['p90'], float(BASE['direct']['timeout_ms']))
        self.assertEqual(entry['verdict'], 'restrict')

    def test_a_not_sent_trial_adds_nothing(self):
        sparse = values(50.0)
        sparse[:3] = ['not_sent'] * 3
        reports = design(modes=('key/solid',))
        reports[0] = run('direct', 1, sparse)
        entry = evaluate(reports)['modes']['key/solid']
        self.assertEqual(entry['n'], {'direct': 117, 'webrtc': 120})
        self.assertNotEqual(entry['direct']['p90'], float(BASE['direct']['timeout_ms']))


class Reruns(unittest.TestCase):
    def test_a_wired_lan_run_is_invalid_and_its_rerun_counts(self):
        wired = set_path(path_class='wired-lan', host='wired')
        reports = design(edits={'key/solid#1/webrtc': wired}, reruns={'key/solid#1/webrtc': None})
        entry = evaluate(reports)['modes']['key/solid']
        self.assertEqual((entry['counted_pairs'], entry['attempted'], entry['invalid']), (2, 5, 1))
        invalid = next(item for item in entry['attempts'] if not item['valid'])
        self.assertEqual((invalid['slot'], invalid['attempt']), ('key/solid#1/webrtc', 1))

    def test_a_webrtc_run_with_a_wifi_viewer_beside_a_wired_viewer_direct_run_counts_only_after_a_valid_rerun(self):
        viewer_wifi = set_path(viewer='wifi')
        reports = design(modes=('key/solid',), edits={'key/solid#2/webrtc': viewer_wifi})
        self.assertEqual(evaluate(reports)['modes']['key/solid']['counted_pairs'], 1)
        reports = design(modes=('key/solid',), edits={'key/solid#2/webrtc': viewer_wifi},
                         reruns={'key/solid#2/webrtc': None})
        entry = evaluate(reports)['modes']['key/solid']
        self.assertEqual(entry['counted_pairs'], 2)
        first = next(item for item in entry['attempts'] if item['slot'] == 'key/solid#2/webrtc' and item['attempt'] == 1)
        self.assertIn('viewer media socket wifi differs from the pair partner (wired)', first['reasons'])

    def test_a_run_armed_with_a_tee_is_invalid(self):
        tee = lambda report: report['events'][0].update(tee_presenter=True)  # noqa: E731
        entry = evaluate(design(modes=('key/solid',), edits={'key/solid#1/direct': tee}))['modes']['key/solid']
        self.assertEqual(entry['counted_pairs'], 1)


class Cli(unittest.TestCase):
    def main(self, *argv):
        out, errors = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(errors):
            code = wifi.main(list(argv))
        return code, out.getvalue(), errors.getvalue()

    def test_the_last_line_is_the_decision_and_the_json_says_the_same(self):
        for delta, code, last in ((-10.0, 0, 'wifi-r7 decision: keep'),
                                  (10.0, 1, 'wifi-r7 decision: restrict (wired-lan)')):
            with tempfile.TemporaryDirectory() as directory:
                suite, out = write_suite(directory, design(delta=delta)), Path(directory, 'out.json')
                result = self.main('--ab', str(suite), '--json', str(out))
                written = json.loads(out.read_text())
            self.assertEqual((result[0], result[1].rstrip().splitlines()[-1]), (code, last))
            self.assertEqual(written['decision'], last.split(': ', 1)[1].split()[0])
            for mode in wifi.MODES:
                self.assertIn(f'{mode}: {written["modes"][mode]["verdict"].upper()}', result[1])
            self.assertIn('media sockets (viewer/host)', result[1])

    def test_files_without_the_rule_or_of_another_platform_pair_are_unusable(self):
        with tempfile.TemporaryDirectory() as directory:
            for fields, reason in (({'rule': None}, 'not a wifi-r7 suite'),
                                   ({'platform_pair': 'windows-x86_64/macos'}, 'windows-x86_64/macos')):
                suite = write_suite(directory, design(), **fields)
                code, out, errors = self.main('--ab', str(suite))
                self.assertEqual((code, out), (2, ''), fields)
                self.assertIn(reason, errors)
            code, _, errors = self.main('--ab', str(Path(directory, 'missing.json')))
            self.assertEqual(code, 2)

    def test_a_resumed_suite_in_two_files_evaluates_its_slots_together(self):
        reports = design(edits={'key/solid#1/direct': set_path(path_class='wired-lan', host='wired')})
        with tempfile.TemporaryDirectory() as first, tempfile.TemporaryDirectory() as second:
            earlier = write_suite(first, reports)
            later = write_suite(second, [run('direct', 1, values(50.0), attempt=2)],
                                started_at='2026-10-04T00:00:00+00:00')
            code, out, _ = self.main('--ab', str(later), '--ab', str(earlier))
        self.assertEqual(code, 0, out)


if __name__ == '__main__':
    unittest.main()
