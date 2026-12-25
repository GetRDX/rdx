import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import latency_compare as compare  # noqa: E402

PATH = 'private->private/v4 (host/host udp)'
LEGACY = json.loads((Path(__file__).resolve().parent / 'latency/fixtures/legacy.json').read_text())['compare']


def stages(capture=(1000, 8000), extra=None, scalars=None):
    groups = {'capture_delivery_us': {'count': 230, 'p50': capture[0], 'p90': capture[1], 'max': 11059}}
    groups.update(extra or {})
    return {'groups': groups, 'scalars': {'unmatched': 0, **(scalars or {})}, 'ignored_tokens': 0, 'lines': 1,
            'after_run': True}


def cpu(host=40.0, renderer=20.0):
    return {'interval_s': 1.0, 'host_lookup': 'pgrep',
            'roles': {'host': spread(host), 'viewer_renderer': spread(renderer), 'viewer_total': spread(renderer + 30)}}


def with_native(value, present=(30.0, 40.0, 50.0), gain=20.0):
    value['summary']['latency_ms']['input_to_native_present'] = spread(*present)
    value['summary']['latency_ms']['native_gain'] = spread(gain)
    value['summary']['native'] = {'presenter': 'active', 'matched': {'luma': 100}, 'clock_error_ms': spread(0.5)}
    return value


def with_direct_media(value, glass=(40.0, 50.0, 60.0), present=(35.0, 45.0, 55.0)):
    """A Direct media run: Chromium's estimate is null because its video element was paused."""
    latency = value['summary']['latency_ms']
    latency.update(input_to_display=None, input_to_receive=None, receive_to_display=None,
                   input_to_dm_glass=spread(*glass), input_to_dm_present=spread(*present),
                   dm_present_to_glass=spread(5.0))
    value['summary']['media_path'] = 'direct_media'
    value['summary']['direct_media'] = {'matched': {'luma': 100}, 'key_frames': 0, 'glass_unknown': 0,
                                        'bytes': spread(9000.0), 'clock_error_ms': spread(0.3)}
    return value


def spread(p50, p90=None, p99=None):
    p90 = p50 if p90 is None else p90
    p99 = p90 if p99 is None else p99
    return {'n': 100, 'min': p50, 'p50': p50, 'p90': p90, 'p99': p99, 'max': p99, 'mean': p50}


def report(display=(180.0, 350.0, 400.0), receive=110.0, jitter=34.0, outcomes=None, paths=None, surface=True,
           pattern='solid', input_kind='key'):
    """A synthetic latency_bench report; `pattern=None` and `surface=False` give the shape of reports from before the modes."""
    summary = {
        'outcomes': outcomes or {'ok': 100},
        'done': 'completed',
        'latency_ms': {'input_to_display': spread(*display), 'input_to_receive': spread(receive),
                       'receive_to_display': spread(display[0] - receive), 'frame_processing': spread(3.0)},
        'receiver': {'jitter_buffer_ms': spread(jitter), 'decode_ms': spread(3.0), 'fps_decoded': spread(6.0),
                     'bitrate_kbps': spread(110.0), 'rtt_ms': spread(4.5), 'codecs': {'video/H264': 100},
                     'frame_sizes': {'3456x2234': 100}},
        'paths': {PATH: 100} if paths is None else paths,
        'host': {'toggles': 100, 'event_dispatch_ms': spread(0.2)},
    }
    if surface:
        summary['surface'] = {'width': 2400, 'height': 1552, 'device_pixel_ratio': 2}
    value = {'schema_version': 1, 'label': 'lan', 'input': input_kind, 'trials': 100, 'summary': summary}
    if pattern is not None:
        value['pattern'] = pattern
    return value


class Identity(unittest.TestCase):
    def test_reports_from_before_the_modes_default_to_solid_with_an_unknown_surface(self):
        identity = compare.identity(report(pattern=None, surface=False))
        self.assertEqual(identity, {'input': 'key', 'pattern': 'solid', 'path': 'private->private/v4', 'surface': None})

    def test_path_class_is_the_dominant_path_without_candidate_details(self):
        paths = {PATH: 30, 'tailscale->tailscale/v4 (host/host udp)': 70}
        self.assertEqual(compare.identity(report(paths=paths))['path'], 'tailscale->tailscale/v4')
        self.assertIsNone(compare.identity(report(paths={}))['path'])

    def test_matching_runs_have_no_mismatch(self):
        self.assertEqual(compare.mismatches(report(), report(display=(90.0, 120.0, 150.0))), [])

    def test_different_setups_do_not_compare_and_unknown_fails_closed(self):
        self.assertEqual(compare.mismatches(report(), report(input_kind='move')), ['input'])
        self.assertEqual(compare.mismatches(report(), report(pattern='text')), ['pattern'])
        self.assertEqual(compare.mismatches(report(), report(paths={'tailscale->tailscale/v4 (host/host udp)': 5})), ['path'])
        self.assertEqual(compare.mismatches(report(surface=False), report()), ['surface'])
        self.assertEqual(compare.mismatches(report(paths={}), report(paths={})), ['path'])
        resized = report()
        resized['summary']['surface'] = {'width': 1200, 'height': 776, 'device_pixel_ratio': 2}
        self.assertEqual(compare.mismatches(report(), resized), ['surface'])


class Regressions(unittest.TestCase):
    def test_flags_timings_that_worsen_past_both_thresholds(self):
        base, new = report(display=(180.0, 350.0, 400.0)), report(display=(181.0, 420.0, 400.0))
        flagged = compare.regressions(base, new, threshold_ms=5, threshold_pct=10)
        self.assertEqual(flagged, ['input_to_display p90 350.0 -> 420.0 ms'])

    def test_small_or_relative_only_changes_are_not_regressions(self):
        self.assertEqual(compare.regressions(report(display=(10.0, 12.0, 14.0), receive=5.0),
                                             report(display=(13.0, 15.0, 17.0), receive=5.0), threshold_ms=5, threshold_pct=10), [])
        self.assertEqual(compare.regressions(report(), report(display=(90.0, 120.0, 150.0), receive=60.0),
                                             threshold_ms=5, threshold_pct=10), [])

    def test_more_timeouts_are_a_regression_even_when_percentiles_improve(self):
        # Timed-out trials are left out of the percentiles, so a faster p99 can hide a worse tail.
        new = report(display=(90.0, 120.0, 150.0), receive=60.0, outcomes={'ok': 90, 'timeout': 10})
        self.assertEqual(compare.regressions(report(), new, threshold_ms=5, threshold_pct=10),
                         ['timeouts 0.0% -> 10.0% of trials'])

    def test_missing_metrics_are_skipped(self):
        base = report()
        base['summary']['latency_ms']['input_to_receive'] = None
        self.assertEqual(compare.regressions(base, report(), threshold_ms=5, threshold_pct=10), [])

    def test_failed_or_empty_new_runs_are_regressions_not_passes(self):
        base = report()
        for label, outcomes in (('all_not_sent', {'not_sent': 100}),
                                ('all_invalid', {'invalid': 100}),
                                ('empty', {})):
            new = report(outcomes=outcomes)
            new['summary']['outcomes'] = outcomes
            for metric in ('input_to_display', 'input_to_receive', 'receive_to_display'):
                new['summary']['latency_ms'][metric] = None
            flagged = compare.regressions(base, new, threshold_ms=5, threshold_pct=10)
            self.assertTrue(flagged, label)
            self.assertTrue(any('missing in new' in item for item in flagged), (label, flagged))
        # A new run that loses a judged metric that base measured regresses even with ok outcomes.
        dropped = report()
        dropped['summary']['latency_ms']['input_to_display'] = None
        self.assertIn('input_to_display missing in new',
                      compare.regressions(base, dropped, threshold_ms=5, threshold_pct=10))


class Table(unittest.TestCase):
    def test_lists_percentiles_stats_and_deltas_for_both_runs(self):
        text = compare.render(report(), report(display=(90.0, 120.0, 150.0), receive=60.0, jitter=2.0))
        for name in ('input_to_display', 'input_to_receive', 'receive_to_display', 'rx.jitter_buffer_ms', 'rx.decode_ms',
                     'host.event_dispatch', 'p50', 'p99', '-90.0', '-32.0', 'outcomes'):
            self.assertIn(name, text)


class Main(unittest.TestCase):
    def run_main(self, base, new, *extra):
        with tempfile.TemporaryDirectory() as directory:
            paths = []
            for name, value in (('base.json', base), ('new.json', new)):
                path = Path(directory) / name
                path.write_text(json.dumps(value))
                paths.append(str(path))
            out, err = io.StringIO(), io.StringIO()
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                code = compare.main([*paths, *extra])
            return code, out.getvalue(), err.getvalue()

    def test_an_improvement_exits_zero(self):
        code, out, _ = self.run_main(report(), report(display=(90.0, 120.0, 150.0), receive=60.0))
        self.assertEqual(code, 0)
        self.assertIn('input_to_display', out)

    def test_a_regression_exits_one_and_names_it(self):
        code, out, _ = self.run_main(report(), report(display=(260.0, 350.0, 400.0)))
        self.assertEqual(code, 1)
        self.assertIn('REGRESSION input_to_display p50', out)

    def test_a_failed_new_run_with_not_sent_trials_exits_one(self):
        failed = report()
        failed['summary']['outcomes'] = {'not_sent': 100}
        for metric in ('input_to_display', 'input_to_receive', 'receive_to_display'):
            failed['summary']['latency_ms'][metric] = None
        code, out, _ = self.run_main(report(), failed)
        self.assertEqual(code, 1)
        self.assertIn('REGRESSION', out)

    def test_a_mismatched_setup_exits_two_unless_forced(self):
        code, out, err = self.run_main(report(pattern=None, surface=False), report())
        self.assertEqual(code, 2)
        self.assertIn('surface', err)
        self.assertEqual(out, '')
        code, out, _ = self.run_main(report(pattern=None, surface=False), report(), '--force')
        self.assertEqual(code, 0)
        self.assertIn('input_to_display', out)



class Legacy(unittest.TestCase):
    def test_reports_without_the_new_sections_render_as_before(self):
        self.assertEqual(compare.render(LEGACY['base'], LEGACY['new']), LEGACY['render'])


class HostStagesAndCpu(unittest.TestCase):
    def test_prints_deltas_for_groups_both_reports_share_and_for_scalars(self):
        base, new = report(), report()
        base['host_stages'] = stages(extra={'encode_us': {'count': 1, 'p50': 1, 'p90': 1, 'max': 1}})
        new['host_stages'] = stages(capture=(500, 2000), extra={'frame_pickup_us': {'count': 1, 'p50': 1, 'p90': 1, 'max': 1}},
                                    scalars={'capture_fps': 120})
        text = compare.render(base, new)
        self.assertIn('host.capture_delivery p50', text)
        self.assertIn('-6.0', text)
        self.assertNotIn('host.encode', text)
        self.assertNotIn('host.frame_pickup', text)
        self.assertIn('host.unmatched', text)
        self.assertNotIn('capture_fps', text)

    def test_prints_cpu_deltas_per_role(self):
        base, new = report(), report()
        base['cpu'], new['cpu'] = cpu(), cpu(host=55.0)
        text = compare.render(base, new)
        self.assertIn('cpu.host p50 %', text)
        self.assertIn('+15.0', text)
        self.assertIn('cpu.viewer_renderer max %', text)

    def test_a_missing_or_failed_section_is_skipped(self):
        base, new = report(), report()
        base['host_stages'], new['host_stages'] = None, stages()
        base['cpu'] = None
        self.assertNotIn('host.capture_delivery', compare.render(base, new))


class Native(unittest.TestCase):
    def test_native_rows_appear_next_to_chromiums(self):
        text = compare.render(report(), with_native(report()))
        self.assertIn('input_to_native_present p50', text)
        self.assertIn('native_gain p50', text)
        self.assertIn('presenter', text)

    def test_the_native_headline_regresses_only_when_both_runs_have_it(self):
        base, new = with_native(report()), with_native(report(), present=(60.0, 70.0, 80.0), gain=1.0)
        flagged = compare.regressions(base, new, threshold_ms=5, threshold_pct=10)
        self.assertIn('input_to_native_present p50 30.0 -> 60.0 ms', flagged)
        # A smaller gain is not itself a latency regression.
        self.assertFalse(any('native_gain' in line for line in flagged))
        self.assertEqual(compare.regressions(report(), with_native(report(), present=(900.0, 900.0, 900.0)),
                                             threshold_ms=5, threshold_pct=10), [])


class DirectMedia(unittest.TestCase):
    def test_paths_default_to_chromium_and_headlines_match_the_driver(self):
        import latency_bench as bench
        self.assertEqual(compare.media_path(report()), 'chromium')
        self.assertEqual(compare.media_path(with_direct_media(report())), 'direct_media')
        self.assertEqual(compare.HEADLINES, bench.HEADLINES)

    def test_round_three_tee_reports_take_their_path_from_the_presenter(self):
        # Round-3 reports have the native section but no media_path; their presenter state names the path.
        old, current = with_native(report()), with_native(report())
        current['summary']['media_path'] = 'tee'
        self.assertEqual(compare.media_path(old), 'tee')
        self.assertIsNone(compare.path_refusal(old, current, None))
        inactive = with_native(report())
        inactive['summary']['native']['presenter'] = 'inactive'
        self.assertEqual(compare.media_path(inactive), 'tee')
        for presenter in ('unavailable', 'disabled', None):
            unattached = with_native(report())
            unattached['summary']['native']['presenter'] = presenter
            self.assertEqual(compare.media_path(unattached), 'chromium', presenter)
        # Both are tee runs, so their tee headlines are judged, not Chromium's against the tee's.
        slower = with_native(report(), present=(60.0, 40.0, 50.0))
        slower['summary']['media_path'] = 'tee'
        self.assertIn('input_to_native_present p50 30.0 -> 60.0 ms',
                      compare.regressions(old, slower, threshold_ms=5, threshold_pct=10))

    def test_the_glass_headline_is_judged_like_the_native_one(self):
        base, new = with_direct_media(report()), with_direct_media(report(), glass=(60.0, 50.0, 60.0))
        self.assertEqual(compare.regressions(base, new, threshold_ms=5, threshold_pct=10),
                         ['input_to_dm_glass p50 40.0 -> 60.0 ms'])
        worse_present = with_direct_media(report(), present=(35.0, 65.0, 55.0))
        self.assertEqual(compare.regressions(base, worse_present, threshold_ms=5, threshold_pct=10),
                         ['input_to_dm_present p90 45.0 -> 65.0 ms'])
        self.assertEqual(compare.regressions(base, with_direct_media(report()), threshold_ms=5, threshold_pct=10), [])

    def test_chromiums_estimate_is_never_judged_from_a_direct_media_run(self):
        base, new = with_direct_media(report()), with_direct_media(report())
        # A fault run that fell back part way carries WebRTC trials too; their estimate still does not count.
        base['summary']['latency_ms']['input_to_display'] = spread(40.0)
        new['summary']['latency_ms']['input_to_display'] = spread(400.0)
        self.assertEqual(compare.regressions(base, new, threshold_ms=5, threshold_pct=10), [])

    def test_different_paths_are_refused_without_the_flag_even_when_forced(self):
        base, new = report(), with_direct_media(report())
        self.assertIn('--cross-path chromium,direct_media', compare.path_refusal(base, new, None))
        self.assertIsNone(compare.path_refusal(base, new, ('chromium', 'direct_media')))
        # The flag names both setups exactly; a wrong or same-path flag is refused.
        self.assertIsNotNone(compare.path_refusal(base, new, ('tee', 'direct_media')))
        self.assertIsNotNone(compare.path_refusal(report(), report(), ('chromium', 'chromium')))
        self.assertIsNone(compare.path_refusal(report(), report(), None))

    def test_across_paths_only_the_headlines_are_judged(self):
        base, new = report(display=(64.0, 80.0, 90.0)), with_direct_media(report(), glass=(50.0, 95.0, 99.0))
        flagged = compare.regressions(base, new, threshold_ms=5, threshold_pct=10, cross_path=True)
        self.assertEqual(flagged, ['input_to_display -> input_to_dm_glass p90 80.0 -> 95.0 ms'])
        text = compare.render(base, new, cross_path=True)
        self.assertIn('headline p50', text)
        self.assertIn('-14.0', text)
        self.assertIn('headline: base chromium input_to_display, new direct_media input_to_dm_glass', text)

    def test_across_paths_a_missing_headline_is_refused_rather_than_passed(self):
        # A presenter that answered 'inactive' without a tee, or a Direct media run whose trials all timed out.
        silent_tee = report()
        silent_tee['summary']['media_path'] = 'tee'
        refusal = compare.path_refusal(report(), silent_tee, ('chromium', 'tee'))
        self.assertIn('new has no input_to_native_present', refusal)
        timed_out = with_direct_media(report())
        timed_out['summary']['latency_ms']['input_to_dm_glass'] = None
        refusal = compare.path_refusal(timed_out, report(), ('direct_media', 'chromium'))
        self.assertIn('base has no input_to_dm_glass', refusal)
        # Within one path a missing headline is not refused: the path's other timings are still judged.
        self.assertIsNone(compare.path_refusal(timed_out, with_direct_media(report()), None))

    def test_direct_media_rows_appear_when_either_run_has_them(self):
        text = compare.render(with_direct_media(report()), with_direct_media(report()))
        for name in ('input_to_dm_glass p50', 'input_to_dm_present p90', 'dm_present_to_glass p50', 'path: base direct_media'):
            self.assertIn(name, text)
        self.assertNotIn('input_to_dm_glass', compare.render(report(), report()))


    def test_present_path_splits_are_shown_when_either_run_has_them_and_never_judged(self):
        base, new = with_direct_media(report()), with_direct_media(report())
        new['summary']['latency_ms'].update(dm_decoded_to_render=spread(0.4), dm_render_to_drawable=spread(9.0),
                                            dm_drawable_to_gpu_done=spread(0.6), dm_gpu_done_to_present=spread(30.0))
        text = compare.render(base, new)
        for name in ('dm_decoded_to_render p50', 'dm_render_to_drawable p90', 'dm_drawable_to_gpu_done p99',
                     'dm_gpu_done_to_present p50'):
            self.assertIn(name, text)
        base['summary']['latency_ms']['dm_gpu_done_to_present'] = spread(1.0)
        self.assertEqual(compare.regressions(base, new, threshold_ms=5, threshold_pct=10), [])
        self.assertNotIn('dm_render_to_drawable', compare.render(with_direct_media(report()), with_direct_media(report())))

class CrossPathMain(unittest.TestCase):
    run_main = Main.run_main

    def test_the_cli_compares_a_round_three_tee_report_with_a_new_tee_report(self):
        old, current = with_native(report()), with_native(report())
        current['summary']['media_path'] = 'tee'
        code, out, err = self.run_main(old, current)
        self.assertEqual((code, err), (0, ''))
        self.assertIn('input_to_native_present p50', out)

    def test_a_direct_media_presenter_that_never_presented_compares_with_chromium_without_the_flag(self):
        # latency_bench names such a run chromium although its presenter armed inactive (no tee was attached).
        base, current = report(), report()
        current['summary']['media_path'] = 'chromium'
        current['summary']['native'] = {'presenter': 'inactive', 'matched': {'unreported': 5}, 'clock_error_ms': None}
        code, out, err = self.run_main(base, current)
        self.assertEqual((code, err), (0, ''))
        self.assertIn('input_to_display p50', out)

    def test_the_cli_exits_two_when_a_cross_path_headline_is_missing(self):
        silent_tee = report()
        silent_tee['summary']['media_path'] = 'tee'
        code, out, err = self.run_main(report(), silent_tee, '--cross-path', 'chromium,tee')
        self.assertEqual((code, out), (2, ''))
        self.assertIn('input_to_native_present', err)

    def test_the_cli_refuses_across_paths_unless_named(self):
        base, new = report(), with_direct_media(report())
        code, out, err = self.run_main(base, new, '--force')
        self.assertEqual((code, out), (2, ''))
        self.assertIn('--cross-path chromium,direct_media', err)
        code, out, _ = self.run_main(base, new, '--cross-path', 'chromium,direct_media')
        self.assertEqual(code, 0)
        self.assertIn('headline p50', out)
        with self.assertRaises(SystemExit) as raised:
            self.run_main(base, new, '--cross-path', 'chromium')
        self.assertEqual(raised.exception.code, 2)
        code, _, err = self.run_main(base, new, '--cross-path', 'tee,direct_media')
        self.assertEqual(code, 2)
        self.assertIn('does not name', err)



def native(value=None, join='tailscale', inside=False, media_class='wired', sampled=None, app='rdx-app'):
    """A native viewer's run: always Direct media, with how it joined, its route setting and its path class. `app`
    is the marker of the RDX app; the removed step-1 shell's reports have none."""
    value = with_direct_media(value or report())
    value.update(viewer='native', viewer_route={'join': join, 'inside_tailscale': inside}, selected_path=media_class)
    if app:
        value['viewer_app'] = app
    if sampled:
        value['path_hygiene'] = {'path_class': sampled}
    return value


def sampled(value, path_class):
    value['path_hygiene'] = {'path_class': path_class}
    return value


class Viewers(Main):
    def test_runs_of_different_viewers_are_refused_unless_asked_even_when_forced(self):
        electron = sampled(with_direct_media(report()), 'wired')
        for extra in ((), ('--force',)):
            code, out, err = self.run_main(electron, native(sampled='wired'), *extra)
            self.assertEqual((code, out), (2, ''), extra)
            self.assertIn('--cross-viewer', err)
        code, out, _ = self.run_main(electron, native(sampled='wired'), '--cross-viewer')
        self.assertEqual(code, 0)
        self.assertIn('input_to_dm_glass', out)

    def test_cross_viewer_is_refused_for_two_runs_of_one_viewer(self):
        # Asked for by habit, it would let two native runs skip the checks of their own setup.
        code, _, err = self.run_main(native(), native(), '--cross-viewer')
        self.assertEqual(code, 2)
        self.assertIn('both runs used the native viewer', err)

    def test_a_report_from_before_the_native_viewer_is_an_electron_run(self):
        self.assertIsNone(compare.viewer_refusal(report(), report(), False))
        self.assertIn('base electron, new native', compare.viewer_refusal(report(), native(), False))

    def test_native_runs_compare_only_with_the_same_join_route_and_path_class(self):
        self.assertEqual(compare.mismatches(native(), native()), [])
        self.assertEqual(compare.mismatches(native(), native(join='lan')), ['join'])
        self.assertEqual(compare.mismatches(native(), native(inside=True, media_class='tailscale')), ['route', 'media_class'])
        self.assertEqual(compare.mismatches(native(), native(media_class='wifi')), ['media_class'])

    def test_a_run_of_the_removed_step_1_shell_is_not_comparable_with_a_run_of_the_app(self):
        # Both say `viewer: native`; only the app's reports carry `viewer_app`, and an unknown value matches nothing.
        self.assertEqual(compare.mismatches(native(), native(app=None)), ['app'])
        self.assertEqual(compare.mismatches(native(app=None), native(app=None)), ['app'])

    def test_a_native_run_whose_path_class_is_unknown_or_changed_matches_nothing(self):
        for unclear in (None, 'mixed'):
            self.assertEqual(compare.mismatches(native(media_class=unclear), native(media_class=unclear)), ['media_class'])
        unrecorded = native()
        del unrecorded['viewer_route']
        self.assertEqual(compare.mismatches(unrecorded, unrecorded), ['join', 'route'])

    def test_native_runs_compare_only_under_the_same_quality_and_impairment_setup(self):
        def under(**setup):
            value = native()
            value['quality_setup'] = {'quality': None, 'impair': None, 'route': None, **setup}
            return value

        self.assertEqual(compare.mismatches(under(quality='auto,priority=2'), under(quality='auto,priority=2')), [])
        self.assertEqual(compare.mismatches(under(quality='auto,priority=2'), under(quality='manual,scale=100')), ['quality'])
        self.assertEqual(compare.mismatches(under(impair='rate8:0'), under(impair='rate3:0')), ['quality'])
        self.assertEqual(compare.mismatches(under(route='relayed'), under()), ['quality'])
        # A run with no setup under the app's remembered settings is not one of a named setup, and a run before the
        # options existed is the same as one without.
        self.assertEqual(compare.mismatches(native(), under(quality='auto')), ['quality'])
        self.assertEqual(compare.mismatches(native(), native()), [])

    def test_across_viewers_the_sampled_path_class_must_be_known_and_equal(self):
        electron = with_direct_media(report())
        # Each viewer names its path in its own words; only the sampled sockets say one thing for both.
        self.assertEqual(compare.mismatches(electron, native()), ['path_class'])
        self.assertEqual(compare.mismatches(sampled(electron, 'wired'), native(sampled='wifi')), ['path_class'])
        self.assertEqual(compare.mismatches(sampled(electron, 'wired'), native(sampled='wired')), [])
        self.assertEqual(compare.mismatches(sampled(electron, 'wired'), native(report(pattern='text'), sampled='wired')),
                         ['pattern'])


def under_sound(value, setting):
    """A report that recorded the host's sound-sharing setting (latency_bench.py reports `host_audio`)."""
    value['host_audio'] = setting
    return value


class HostAudio(Main):
    """App sessions ask for the host's sound, so a host that shares it carries more than a host that does not: runs of
    different sound settings measure different things (the Direct audio design, section 11)."""

    def test_runs_that_measured_under_different_sound_settings_do_not_compare(self):
        self.assertEqual(compare.mismatches(under_sound(native(), 'on'), under_sound(native(), 'off')), ['host_audio'])
        self.assertEqual(compare.mismatches(under_sound(native(), 'on'), under_sound(native(), 'on')), [])
        self.assertEqual(compare.mismatches(under_sound(report(), 'off'), under_sound(report(), 'on')), ['host_audio'])

    def test_a_run_that_could_not_read_its_setting_matches_nothing_not_even_itself(self):
        unknown = under_sound(native(), None)
        self.assertEqual(compare.mismatches(unknown, under_sound(native(), 'on')), ['host_audio'])
        self.assertEqual(compare.mismatches(unknown, under_sound(native(), None)), ['host_audio'])

    def test_a_report_from_before_the_setting_was_recorded_compares_with_its_own_kind_and_not_with_a_newer_one(self):
        self.assertEqual(compare.mismatches(native(), native()), [])
        self.assertEqual(compare.mismatches(native(), under_sound(native(), 'on')), ['host_audio'])
        self.assertEqual(compare.mismatches(under_sound(native(), 'off'), native()), ['host_audio'])

    def test_runs_of_different_viewers_are_held_to_it_as_well(self):
        electron = sampled(under_sound(with_direct_media(report()), 'on'), 'wired')
        app = under_sound(native(sampled='wired'), 'off')
        shared = [compare.shared_identity(value) for value in (electron, app)]
        self.assertEqual([identity['host_audio'] for identity in shared], ['on', 'off'])
        self.assertEqual(compare.mismatches(electron, app), ['host_audio'])

    def test_the_command_refuses_runs_of_different_sound_settings_unless_forced(self):
        base, new = under_sound(native(), 'off'), under_sound(native(), 'on')
        code, out, err = self.run_main(base, new)
        self.assertEqual((code, out), (2, ''))
        self.assertIn('host_audio', err)
        self.assertEqual(self.run_main(base, new, '--force')[0], 0)


def under_codec(value, codec):
    """A native run that recorded the codec the host chose (latency_bench.py reports `selected_codec`)."""
    value['selected_codec'] = codec
    return value


class Codec(Main):
    """Each codec costs the host and the presenter a different time, so runs in different codecs measure different
    things: comparing AV1 with HEVC is a choice made with --force."""

    def test_runs_in_different_codecs_do_not_compare_and_a_codec_that_changed_matches_nothing(self):
        self.assertEqual(compare.mismatches(under_codec(native(), 'av1'), under_codec(native(), 'hevc')), ['codec'])
        self.assertEqual(compare.mismatches(under_codec(native(), 'av1'), under_codec(native(), 'av1')), [])
        self.assertEqual(compare.mismatches(under_codec(native(), 'mixed'), under_codec(native(), 'mixed')), ['codec'])

    def test_a_report_from_before_the_codec_was_recorded_compares_with_its_own_kind_and_not_with_a_newer_one(self):
        self.assertEqual(compare.mismatches(native(), native()), [])
        self.assertEqual(compare.mismatches(native(), under_codec(native(), 'h264')), ['codec'])


if __name__ == '__main__':
    unittest.main()
