import argparse
import contextlib
import io
import json
import os
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import gui_lock  # noqa: E402
import latency_bench as bench  # noqa: E402

RUN = 'ab' * 16
LEGACY = json.loads((Path(__file__).resolve().parent / 'latency/fixtures/legacy.json').read_text())
DIRECT = json.loads((Path(__file__).resolve().parent / 'latency/fixtures/direct_media.json').read_text())
TODAY = ('capture_delivery_us count=230 p50=1000 p90=8000 max=11059 '
         'input_post_to_presentation_us count=1 p50=1251 p90=1251 max=1251 unmatched=0')


def timing(display, receive=None, callback=None):
    return {'callback_ms': callback if callback is not None else display - 8, 'display_ms': display,
            'presentation_ms': display - 10, 'receive_ms': receive, 'processing_ms': 2.5,
            'presented_frames': 1, 'mean': 250}


def trial(index, outcome='ok', display=60.0, receive=40.0, path='private', stats=True):
    first = timing(display, receive) if outcome in ('ok', 'invalid') else None
    return {'kind': 'trial', 'index': index, 'input': 'key', 'outcome': outcome, 'expected': 'white', 'gap_ms': 300,
            'first': first, 'settled': first, 'frames': 1, 'readback_ms_max': 0.3, 'visible': True, 'focused': True,
            'stats': {'elapsed_ms': 800, 'codec': 'video/H264', 'width': 3024, 'height': 1964, 'fps_reported': 30,
                      'fps_decoded': 2.5, 'bitrate_kbps': 900.0, 'decode_ms': 3.0, 'jitter_buffer_ms': 12.0,
                      'jitter_target_ms': 10.0, 'jitter_minimum_ms': 5.0, 'processing_ms': 20.0, 'assembly_ms': 1.0,
                      'packets_lost': 0, 'frames_dropped': 0, 'nacks': 1, 'plis': 0, 'freezes': 0,
                      'decoder': 'VideoToolboxVideoDecoder', 'power_efficient_decoder': True,
                      'path': {'local_class': path, 'remote_class': path, 'local_type': 'host', 'remote_type': 'host',
                               'protocol': 'udp', 'rtt_ms': 4.0, 'remote_family': 4}} if stats else None}


def journal(events, run=RUN, closed='done'):
    records = [{'kind': 'journal_started', 'viewer_pid': 7, 'config': {'run_id': run}}, *events,
               {'kind': 'journal_closed', 'reason': closed}]
    return '\n'.join(json.dumps({'schema_version': 1, 'run_id': run, 'sequence': index + 1, 'observed_at_ms': index, **record})
                     for index, record in enumerate(records)) + '\n'


class Distribution(unittest.TestCase):
    def test_percentiles_interpolate_between_ranks(self):
        values = list(range(1, 101))
        self.assertEqual(bench.percentile(values, 50), 50.5)
        self.assertAlmostEqual(bench.percentile(values, 90), 90.1)
        self.assertEqual(bench.percentile([5], 99), 5)
        summary = bench.distribution([3.0, 1.0, 2.0])
        self.assertEqual((summary['n'], summary['min'], summary['p50'], summary['max'], summary['mean']), (3, 1.0, 2.0, 3.0, 2.0))
        self.assertIsNone(bench.distribution([]))


class Request(unittest.TestCase):
    def test_request_matches_the_viewer_schema(self):
        request = bench.build_request(RUN, 1_000, trials=100, input_kind='key', duration_s=600)
        self.assertEqual(request['schema_version'], 1)
        self.assertEqual(request['expires_at_ms'], 601_000)
        self.assertEqual(request['trials'], 100)
        self.assertEqual(request['timeout_ms'], bench.TIMEOUT_MS)
        self.assertEqual(set(request), {'schema_version', 'expires_at_ms', 'run_id', 'trials', 'input', 'region', 'click',
                                        'gap_min_ms', 'gap_max_ms', 'timeout_ms'})

    def test_the_settle_time_and_direct_requirement_are_sent_only_when_set(self):
        plain = bench.build_request(RUN, 1_000, trials=10, input_kind='key', duration_s=60, settle_ms=0, require_direct=False)
        self.assertNotIn('settle_ms', plain)
        self.assertNotIn('require_direct', plain)
        request = bench.build_request(RUN, 1_000, trials=10, input_kind='key', duration_s=60, settle_ms=5000, require_direct=True)
        self.assertEqual((request['settle_ms'], request['require_direct']), (5000, True))

    def test_the_run_budget_covers_the_settle_time_and_the_wait_for_direct_media(self):
        base = bench.run_seconds(100)
        self.assertEqual(bench.run_seconds(100, settle_ms=5000), min(1800, base + 5))
        self.assertEqual(bench.run_seconds(100, settle_ms=5000, require_direct=True),
                         min(1800, base + 5 + bench.DM_REQUIRED_WAIT_S))

    def test_move_requests_keep_the_same_schema(self):
        request = bench.build_request(RUN, 1_000, trials=10, input_kind='move', duration_s=60, timeout_ms=5000)
        self.assertEqual((request['input'], request['timeout_ms']), ('move', 5000))

    def test_every_pointer_point_lies_inside_the_responder_and_outside_the_sampled_square(self):
        # The activation point, and in move mode the point beside it, keep the host cursor off the sampled square.
        region = bench.REGION
        points = [bench.CLICK, {'x': bench.CLICK['x'] + bench.MOVE_OFFSET, 'y': bench.CLICK['y']}]
        for pattern in bench.PATTERNS:
            x0, y0, x1, y1 = bench.LAYOUTS[pattern]['rect']
            for point in points:
                self.assertTrue(x0 < point['x'] < x1 and y0 < point['y'] < y1, (pattern, point))
                self.assertGreater(max(abs(point['x'] - region['x']), abs(point['y'] - region['y'])), region['size'] / 2)
            self.assertTrue(x0 < region['x'] - region['size'] / 2 and region['x'] + region['size'] / 2 < x1, pattern)

    def test_solid_keeps_todays_square_and_text_covers_the_display(self):
        solid, text = bench.LAYOUTS['solid'], bench.LAYOUTS['text']
        self.assertEqual(solid, {'rect': (300, 300, 700, 700), 'square': None, 'timeout_ms': bench.TIMEOUT_MS})
        self.assertEqual(text['rect'], (0, 0, 1000, 1000))
        # The flipping square is centred on the sampled one and wider, so encoder blur at its edge stays outside the sample.
        cx, cy, side = text['square']
        self.assertEqual((cx, cy), (bench.REGION['x'], bench.REGION['y']))
        self.assertGreaterEqual(side, 2 * bench.REGION['size'])
        # A full-display change takes longer to encode and send than the small square.
        self.assertGreater(text['timeout_ms'], bench.TIMEOUT_MS)
        self.assertLessEqual(text['timeout_ms'], 10_000)

    def test_responder_arguments_follow_the_layout(self):
        self.assertEqual(bench.responder_args('key', 'solid'), ['--toggle', 'key', '--rect', '300,300,700,700', '--pattern', 'solid'])
        self.assertEqual(bench.responder_args('move', 'text'),
                         ['--toggle', 'move', '--rect', '0,0,1000,1000', '--pattern', 'text', '--square', '500,500,120'])

    def test_duration_covers_the_configured_trials(self):
        self.assertGreaterEqual(bench.run_seconds(100, gap_max_ms=600, timeout_ms=2000), 100 * 2.6)
        self.assertGreater(bench.run_seconds(100, timeout_ms=5000), bench.run_seconds(100, timeout_ms=2000))
        self.assertLessEqual(bench.run_seconds(500, gap_max_ms=600, timeout_ms=2000), 1800)


class Journal(unittest.TestCase):
    def test_parses_one_run_in_sequence(self):
        parsed = bench.parse_journal(journal([trial(1), {'kind': 'done', 'reason': 'completed', 'trials': 1}]), RUN)
        self.assertEqual(parsed['closed'], 'done')
        self.assertEqual([event['kind'] for event in parsed['events']], ['trial', 'done'])

    def test_rejects_foreign_or_reordered_records(self):
        with self.assertRaises(RuntimeError):
            bench.parse_journal(journal([trial(1)], run='cd' * 16), RUN)
        text = journal([trial(1), trial(2)]).splitlines()
        text[1], text[2] = text[2], text[1]
        with self.assertRaises(RuntimeError):
            bench.parse_journal('\n'.join(text), RUN)

    def test_an_unfinished_journal_has_no_closing_reason(self):
        text = '\n'.join(journal([trial(1)]).splitlines()[:-1]) + '\n'
        self.assertIsNone(bench.parse_journal(text, RUN)['closed'])


class Summary(unittest.TestCase):
    def test_counts_only_valid_trials_in_latency(self):
        events = [trial(1, display=50, receive=30), trial(2, display=70, receive=40), trial(3, outcome='timeout'),
                  trial(4, outcome='invalid', display=900), trial(5, outcome='not_sent'),
                  {'kind': 'done', 'reason': 'completed', 'trials': 5}]
        responder = [{'event': 'toggle', 'n': 1, 'event_uptime': 10.0, 'handled_uptime': 10.0005},
                     {'event': 'toggle', 'n': 2, 'event_uptime': 11.0, 'handled_uptime': 11.0015}]
        summary = bench.summarize(events, responder)
        self.assertEqual(summary['outcomes'], {'ok': 2, 'timeout': 1, 'invalid': 1, 'not_sent': 1})
        self.assertEqual(summary['done'], 'completed')
        self.assertEqual(summary['latency_ms']['input_to_display']['p50'], 60)
        self.assertEqual(summary['latency_ms']['input_to_receive']['min'], 30)
        self.assertEqual(summary['latency_ms']['receive_to_display']['max'], 30)
        self.assertEqual(summary['receiver']['jitter_buffer_ms']['p50'], 12.0)
        self.assertEqual(summary['receiver']['rtt_ms']['p50'], 4.0)
        self.assertEqual(summary['receiver']['codecs'], {'video/H264': 5})
        self.assertEqual(summary['receiver']['frame_sizes'], {'3024x1964': 5})
        self.assertEqual(summary['paths'], {'private->private/v4 (host/host udp)': 5})
        self.assertAlmostEqual(summary['host']['event_dispatch_ms']['max'], 1.5)
        self.assertEqual(summary['host']['toggles'], 2)

    def test_missing_receive_times_are_left_out_of_that_split(self):
        summary = bench.summarize([trial(1, receive=None), {'kind': 'done', 'reason': 'completed', 'trials': 1}], [])
        self.assertIsNone(summary['latency_ms']['input_to_receive'])
        self.assertEqual(summary['latency_ms']['input_to_display']['n'], 1)
        self.assertIsNone(summary['host']['event_dispatch_ms'])

    def test_records_decoder_stats_and_the_surface_once_per_run(self):
        events = [{'kind': 'armed', 'video_width': 3456, 'video_height': 2234, 'initial': 'black',
                   'surface_width': 2400, 'surface_height': 1552, 'device_pixel_ratio': 2},
                  trial(1), trial(2), trial(3, stats=False), {'kind': 'done', 'reason': 'completed', 'trials': 3}]
        events[2]['stats'].update(decoder=None, power_efficient_decoder=None, frames_dropped=3)
        summary = bench.summarize(events, [])
        self.assertEqual(summary['surface'], {'width': 2400, 'height': 1552, 'device_pixel_ratio': 2})
        self.assertEqual(summary['receiver']['decoders'], {'VideoToolboxVideoDecoder': 1, 'unreported': 1})
        self.assertEqual(summary['receiver']['power_efficient_decoder'], {'yes': 1, 'unreported': 1})
        self.assertEqual(summary['receiver']['frames_dropped']['p50'], 1.5)
        self.assertEqual(summary['receiver']['totals']['frames_dropped'], 3)
        self.assertIsNone(bench.summarize([trial(1)], [])['surface'])

    def test_table_names_every_headline_metric(self):
        summary = bench.summarize([trial(1), {'kind': 'done', 'reason': 'completed', 'trials': 1}], [])
        table = bench.render_table('lan', summary)
        for name in ('input_to_display', 'input_to_receive', 'receive_to_display', 'settled', 'p50', 'p99',
                     'rx.frames_dropped', 'decoders', 'surface'):
            self.assertIn(name, table)


class Responder(unittest.TestCase):
    def test_parses_json_lines_and_skips_partial_output(self):
        text = '{"event":"ready","pid":42,"key":true,"active":true}\n{"event":"tog'
        self.assertEqual(bench.responder_events(text), [{'event': 'ready', 'pid': 42, 'key': True, 'active': True}])



def native(present=30.0, decoded=25.0, submitted=20.0, matched='luma', clock_error=0.5):
    return {'present_ms': present, 'decoded_ms': decoded, 'submitted_ms': submitted, 'matched': matched,
            'clock_error_ms': clock_error}


class Legacy(unittest.TestCase):
    """Events and reports without the presenter fields summarize exactly as the r3 driver did."""

    def test_summary_and_table_match_the_r3_driver(self):
        summary = bench.summarize(LEGACY['events'], LEGACY['responder'])
        self.assertEqual(json.loads(json.dumps(summary)), LEGACY['summary'])
        self.assertEqual(bench.render_table('lan', summary), LEGACY['table'])


class Presenter(unittest.TestCase):
    def events(self):
        armed = {'kind': 'armed', 'video_width': 1188, 'video_height': 768, 'initial': 'black', 'surface_width': 1280,
                 'surface_height': 768, 'device_pixel_ratio': 1, 'native_presenter': 'active'}
        trials = [trial(1, display=60, receive=40), trial(2, display=70, receive=44), trial(3, display=80, receive=50),
                  trial(4, display=90, receive=52), trial(5, outcome='timeout')]
        trials[0]['native'] = native(present=45.0, decoded=43.0)
        trials[1]['native'] = native(present=50.0, decoded=47.0, matched='rtp', clock_error=None)
        trials[2]['native'] = native(present=None, decoded=None, matched='none')
        trials[3]['native'] = None
        trials[4]['native'] = native(present=400.0)
        return [armed, *trials, {'kind': 'done', 'reason': 'completed', 'trials': 5}]

    def test_native_metrics_use_matched_valid_trials(self):
        summary = bench.summarize(self.events(), [])
        latency = summary['latency_ms']
        self.assertEqual(latency['input_to_native_present']['n'], 2)
        self.assertEqual(latency['input_to_native_present']['p50'], 47.5)
        self.assertEqual(latency['input_to_native_decoded']['max'], 47.0)
        self.assertEqual(latency['native_receive_to_present']['min'], 5.0)
        self.assertEqual(sorted([latency['native_gain']['min'], latency['native_gain']['max']]), [15.0, 20.0])
        # Chromium's own headline over the same trials stays next to it.
        self.assertEqual(latency['input_to_display']['n'], 4)
        self.assertEqual(summary['native']['presenter'], 'active')
        self.assertEqual(summary['native']['matched'], {'luma': 1, 'rtp': 1, 'none': 1, 'unreported': 1})
        self.assertEqual(summary['native']['clock_error_ms']['n'], 1)

    def test_table_shows_the_presenter(self):
        table = bench.render_table('lan', bench.summarize(self.events(), []))
        for name in ('input_to_native_present', 'native_gain', 'presenter=active', "'luma': 1"):
            self.assertIn(name, table)

    def test_presenter_state_alone_adds_the_native_section(self):
        events = [{'kind': 'armed', 'surface_width': 10, 'surface_height': 10, 'native_presenter': 'unavailable'},
                  trial(1)]
        summary = bench.summarize(events, [])
        self.assertEqual(summary['native']['presenter'], 'unavailable')
        self.assertIsNone(summary['latency_ms']['input_to_native_present'])

    def test_without_presenter_fields_nothing_is_added(self):
        summary = bench.summarize([trial(1), {'kind': 'done', 'reason': 'completed', 'trials': 1}], [])
        self.assertNotIn('native', summary)
        self.assertEqual(list(summary['latency_ms']), [name for name, _ in bench.LATENCY_METRICS])
        self.assertNotIn('native', bench.render_table('lan', summary))


class DirectMedia(unittest.TestCase):
    """Runs where the probe measured Direct media frames (docs/direct.md section 11.5)."""

    def summary(self):
        return bench.summarize(DIRECT['events'], DIRECT['responder'])

    def test_the_glass_headline_counts_matched_valid_trials_with_a_known_refresh_grid(self):
        latency = self.summary()['latency_ms']
        self.assertEqual((latency['input_to_dm_glass']['n'], latency['input_to_dm_glass']['p50']), (4, 40.5))
        self.assertEqual((latency['input_to_dm_glass']['min'], latency['input_to_dm_glass']['max']), (36.0, 45.0))
        # Without a refresh grid the glass time is unknown, but the presented time still counts.
        self.assertEqual((latency['input_to_dm_present']['n'], latency['input_to_dm_present']['p50']), (5, 36.0))

    def test_stage_splits_follow_the_frame_timeline(self):
        latency = self.summary()['latency_ms']
        expected = {'input_to_dm_capture': 21.5, 'dm_capture_to_encoded': 4.0, 'dm_encoded_to_sent_last': 1.0,
                    'dm_sent_last_to_recv_last': 1.1, 'dm_recv_first_to_complete': 0.7, 'dm_complete_to_decoded': 1.8,
                    'dm_decoded_to_present': 6.4, 'dm_present_to_glass': 5.0}
        for name, value in expected.items():
            self.assertAlmostEqual(latency[name]['p50'], value, places=6, msg=name)
        self.assertEqual(latency['dm_present_to_glass']['n'], 4)
        self.assertEqual(list(latency)[:len(bench.LATENCY_METRICS)], [name for name, _ in bench.LATENCY_METRICS])
        self.assertEqual([name for name in latency if name.startswith(('input_to_dm', 'dm_'))],
                         [name for name, _ in bench.DM_METRICS])

    def test_present_path_stamps_split_decoded_to_present_when_the_presenter_logs_them(self):
        events = [dict(event) for event in DIRECT['events']]
        stamped = next(event for event in events if (event.get('direct_media') or {}).get('matched') == 'luma')
        direct = stamped['direct_media']
        stamped['direct_media'] = {**direct, 'render_ms': direct['decoded_ms'] + 0.5, 'drawable_ms': direct['decoded_ms'] + 1.25,
                                   'gpu_done_ms': direct['decoded_ms'] + 2.0}
        latency = bench.summarize(events, [])['latency_ms']
        expected = {'dm_decoded_to_render': 0.5, 'dm_render_to_drawable': 0.75, 'dm_drawable_to_gpu_done': 0.75,
                    'dm_gpu_done_to_present': direct['present_ms'] - direct['decoded_ms'] - 2.0}
        for name, value in expected.items():
            self.assertEqual(latency[name]['n'], 1, name)
            self.assertAlmostEqual(latency[name]['p50'], value, places=6, msg=name)
        # Journals without the stamps (every run so far, and the Windows addon) leave the splits empty.
        self.assertIsNone(self.summary()['latency_ms']['dm_decoded_to_render'])

    def test_the_present_load_covariate_sums_every_trial_of_the_run(self):
        events = [dict(event) for event in DIRECT['events']]
        trials = [event for event in events if event.get('kind') == 'trial']
        for index, event in enumerate(trials):
            event.update(dm_frames_presented=10, dm_frames_slow_present=index)
        load = bench.summarize(events, [])['direct_media']['desktop_load']
        self.assertEqual(load['frames_presented'], 10 * len(trials))
        self.assertAlmostEqual(load['slow_share'], sum(range(len(trials))) / (10 * len(trials)))
        # Reports from before the covariate carry no counts.
        self.assertEqual(self.summary()['direct_media']['desktop_load'], {'frames_presented': 0, 'slow_share': None})

    def test_frames_without_a_luma_are_summed_when_the_native_viewer_counts_them_and_absent_otherwise(self):
        events = [dict(event) for event in DIRECT['events']]
        trials = [event for event in events if event.get('kind') == 'trial']
        # Trials of a journal without the count (the retired Electron viewer's): the report says it does not know,
        # never that there were none.
        self.assertIsNone(self.summary()['direct_media']['frames_without_luma'])
        for index, event in enumerate(trials):
            event['dm_frames_no_luma'] = index
        summary = bench.summarize(events, [])
        self.assertEqual(summary['direct_media']['frames_without_luma'], sum(range(len(trials))))
        self.assertIn(f'no_luma_frames={sum(range(len(trials)))}', '\n'.join(bench.dm_lines(summary)))
        self.assertNotIn('no_luma_frames', '\n'.join(bench.dm_lines(self.summary())))

    def test_chromiums_estimate_and_the_tee_are_not_reported_for_direct_media_frames(self):
        latency = self.summary()['latency_ms']
        self.assertIsNone(latency['input_to_display'])
        self.assertNotIn('input_to_native_present', latency)

    def test_the_run_records_its_path_and_the_direct_media_section(self):
        summary = self.summary()
        self.assertEqual(summary['media_path'], 'direct_media')
        section = summary['direct_media']
        self.assertEqual(section['matched'], {'luma': 5})
        self.assertEqual((section['key_frames'], section['glass_unknown']), (1, 1))
        self.assertEqual(section['clock_error_ms']['p50'], 0.3)
        self.assertEqual(section['bytes']['n'], 5)
        self.assertEqual(summary['outcomes'], {'ok': 5, 'timeout': 1, 'not_sent': 1})

    def test_unmatched_trials_add_nothing(self):
        events = [dict(event) for event in DIRECT['events']]
        for event in events:
            if event.get('kind') == 'trial' and event.get('direct_media'):
                event['direct_media'] = {**event['direct_media'], 'matched': 'none'}
        summary = bench.summarize(events, [])
        self.assertIsNone(summary['latency_ms']['input_to_dm_glass'])
        self.assertEqual(summary['direct_media']['matched'], {'none': 5})

    def test_direct_media_that_starts_presenting_after_arming_makes_a_direct_media_run(self):
        # Armed while the Direct media presenter did not present yet: the first trial measured `<video>`.
        armed, first, second = (dict(event) for event in DIRECT['events'][:3])
        armed['native_presenter'] = 'inactive'
        first = {**trial(1), 'native': None, 'direct_media': None}
        summary = bench.summarize([armed, first, second], [])
        self.assertEqual(summary['media_path'], 'direct_media')
        self.assertNotIn('native', summary)
        self.assertEqual(summary['direct_media']['matched'], {'video': 1, 'luma': 1})
        self.assertEqual(summary['latency_ms']['input_to_dm_glass']['n'], 1)
        self.assertNotIn('input_to_native_present', summary['latency_ms'])

    def test_paths_by_presenter_state_at_arming(self):
        def path(state):
            armed = {'kind': 'armed', 'surface_width': 10, 'surface_height': 10}
            if state is not None:
                armed['native_presenter'] = state
            return bench.summarize([armed, trial(1)], []).get('media_path')
        self.assertEqual([path(state) for state in ('direct_media', 'active', 'inactive', 'disabled', 'unavailable')],
                         ['direct_media', 'tee', 'tee', 'chromium', 'chromium'])
        # Runs from before the presenter summarize exactly as they did, without the field.
        self.assertIsNone(path(None))
        self.assertEqual(bench.media_path({}), 'chromium')
        # Round-3 summaries carry the native section without media_path; the presenter state names their path.
        self.assertEqual([bench.media_path({'native': {'presenter': state}})
                          for state in ('active', 'inactive', 'disabled', 'unavailable', None)],
                         ['tee', 'tee', 'chromium', 'chromium', 'chromium'])
        self.assertEqual(bench.media_path({'media_path': 'direct_media', 'native': {'presenter': 'active'}}),
                         'direct_media')
        self.assertEqual(bench.HEADLINES, {'chromium': 'input_to_display', 'tee': 'input_to_native_present',
                                           'direct_media': 'input_to_dm_glass'})

    def test_an_inactive_direct_media_presenter_that_never_presented_makes_a_chromium_run(self):
        # Direct media never presented (a host without it, or an attempt that failed first) and no tee was attached.
        armed = {'kind': 'armed', 'surface_width': 10, 'surface_height': 10, 'native_presenter': 'inactive',
                 'direct_media_presenter': True}
        summary = bench.summarize([armed, {**trial(1), 'native': None}], [])
        self.assertEqual(summary['media_path'], 'chromium')
        self.assertNotIn('native', summary)
        self.assertNotIn('input_to_native_present', summary['latency_ms'])
        self.assertEqual(summary['latency_ms']['input_to_display']['n'], 1)
        # A tee without frames still makes a tee run.
        tee = bench.summarize([{**armed, 'direct_media_presenter': False}, trial(1)], [])
        self.assertEqual(tee['media_path'], 'tee')
        # Direct media presenting after arming still names the run Direct media.
        direct = bench.summarize([armed, {**trial(1), 'native': None, 'direct_media': None}, DIRECT['events'][2]], [])
        self.assertEqual(direct['media_path'], 'direct_media')

    def test_fallback_timing_reports_detection_and_recovery(self):
        fallback = self.summary()['dm_fallback']
        self.assertEqual(fallback, [{'fault_onset_ms': 5000.0, 'terminal_ms': 5610.5, 'failed_ms': 5613.0,
                                     'webrtc_frame_ms': 5702.25, 'clock_error_ms': 0.3, 'detection_ms': 610.5,
                                     'recovery_ms': 91.75, 'notice_ms': 2.5}])
        unknown = bench.fallback_timing({'kind': 'dm_fallback', 'fault_onset_ms': None, 'terminal_ms': 10.0,
                                         'failed_ms': None, 'webrtc_frame_ms': None, 'clock_error_ms': None})
        self.assertEqual((unknown['detection_ms'], unknown['recovery_ms'], unknown['notice_ms']), (None, None, None))
        self.assertNotIn('dm_fallback', bench.summarize([trial(1)], []))

    def test_table_shows_the_path_headline_splits_and_fallback(self):
        table = bench.render_table('lan-dm', self.summary())
        for text in ('input_to_dm_glass', 'dm_present_to_glass', 'dm_sent_last_to_recv_last',
                     'media path=direct_media', 'headline=input_to_dm_glass', 'glass_unknown=1',
                     'fallback detection=610.5 recovery=91.8'):
            self.assertIn(text, table)
        self.assertNotIn('input_to_native_present', table)
        self.assertNotIn('native presenter=', table)
        self.assertNotIn('native', self.summary())
        rows = [line for line in table.splitlines() if line.startswith(('input_to_', 'dm_', 'rx.'))]
        # The longest name, dm_sent_last_to_recv_last, widens the name column to 26 for every row.
        self.assertTrue(all(line[:26].strip() == line.split()[0] and line[26:31].strip().isdigit() for line in rows))


class Window(unittest.TestCase):
    def test_parses_css_pixel_sizes_within_bounds(self):
        self.assertEqual(bench.parse_window('1280x768'), {'width': 1280, 'height': 768})
        self.assertEqual(bench.parse_window('480x320'), {'width': 480, 'height': 320})
        self.assertEqual(bench.parse_window('3840x2160'), {'width': 3840, 'height': 2160})
        for value in ('479x768', '1280x319', '3841x768', '1280x2161', '1280', 'axb', '1280x768x2', '-1280x768', ' 1280x768'):
            with self.assertRaises(ValueError, msg=value):
                bench.parse_window(value)

    def test_the_request_carries_a_window_only_when_given(self):
        plain = bench.build_request(RUN, 1_000, trials=10, input_kind='key', duration_s=60)
        self.assertNotIn('window', plain)
        sized = bench.build_request(RUN, 1_000, trials=10, input_kind='key', duration_s=60,
                                    window={'width': 1280, 'height': 768})
        self.assertEqual(set(sized) - set(plain), {'window'})
        self.assertEqual(sized['window'], {'width': 1280, 'height': 768})


class Busy(unittest.TestCase):
    def test_busy_keeps_the_text_layout_and_timeout(self):
        busy, text = bench.LAYOUTS['busy'], bench.LAYOUTS['text']
        self.assertIn('busy', bench.PATTERNS)
        self.assertEqual((busy['rect'], busy['square'], busy['timeout_ms']), (text['rect'], text['square'], 5000))
        self.assertNotIn('band', text)

    def test_the_band_covers_at_least_forty_percent_and_misses_every_sampled_point(self):
        x0, y0, x1, y1 = bench.LAYOUTS['busy']['band']
        self.assertGreaterEqual((x1 - x0) * (y1 - y0) / 1_000_000, 0.40)
        # A full-height band is clear of the square, the patch and the pointer points whenever it is clear of them on x,
        # whatever the display's aspect ratio. Keep a margin for encoder blur at the band's edge.
        cx, _, side = bench.LAYOUTS['busy']['square']
        rect = bench.LAYOUTS['busy']['rect']
        self.assertEqual((y0, y1), (rect[1], rect[3]))
        self.assertGreaterEqual(x0 - (cx + side / 2), 10)
        self.assertGreaterEqual(x0 - (bench.REGION['x'] + bench.REGION['size'] / 2), 10)
        for point in (bench.CLICK['x'], bench.CLICK['x'] + bench.MOVE_OFFSET):
            self.assertLess(point, x0 - 10)
        self.assertTrue(rect[0] <= x0 < x1 <= rect[2])

    def test_responder_arguments_add_the_band(self):
        self.assertEqual(bench.responder_args('key', 'busy'),
                         ['--toggle', 'key', '--rect', '0,0,1000,1000', '--pattern', 'busy', '--square', '500,500,120',
                          '--band', '580,0,1000,1000'])


class HostStages(unittest.TestCase):
    def test_parses_todays_line(self):
        parsed = bench.parse_latency_line(TODAY)
        self.assertEqual(parsed['groups'], {
            'capture_delivery_us': {'count': 230, 'p50': 1000, 'p90': 8000, 'max': 11059},
            'input_post_to_presentation_us': {'count': 1, 'p50': 1251, 'p90': 1251, 'max': 1251}})
        self.assertEqual(parsed['scalars'], {'unmatched': 0})
        self.assertEqual(parsed['ignored_tokens'], 0)

    def test_parses_stages_it_has_never_seen(self):
        line = TODAY + (' frame_pickup_us count=500 p50=120 p90=300 max=2000 encode_us count=500 p50=-3 p90=4 max=9'
                        ' capture_fps=119 event_driven=1 limiter_floor_us=8333 encode_drops=0')
        parsed = bench.parse_latency_line(line)
        self.assertEqual(parsed['groups']['frame_pickup_us']['p90'], 300)
        self.assertEqual(parsed['groups']['encode_us']['p50'], -3)
        self.assertEqual(parsed['scalars'], {'unmatched': 0, 'capture_fps': 119, 'event_driven': 1,
                                             'limiter_floor_us': 8333, 'encode_drops': 0})

    def test_keeps_only_grammatical_names_and_numbers(self):
        line = ('Capture_us count=1 p50=1 p90=1 max=1 host=example.test fps=1.5 ' + 'a' * 49 + '=1 '
                'broken_us count=1 p50=1 max=1 p90=1 ok=-7 big=99999999999999999999 negative_us count=-1 p50=1 p90=1 max=1')
        parsed = bench.parse_latency_line(line)
        self.assertEqual(parsed['groups'], {})
        self.assertEqual(parsed['scalars'], {'ok': -7})
        self.assertGreater(parsed['ignored_tokens'], 0)
        self.assertNotIn('host', json.dumps(parsed))

    def test_selects_the_last_latency_line_inside_the_run_window(self):
        def entry(stamp, message, category='latency'):
            return json.dumps({'timestamp': stamp, 'subsystem': 'dev.panicisreal.rdx.host', 'category': category,
                               'eventMessage': message, 'processImagePath': '/opt/image-path/x'})
        start = bench.parse_log_timestamp('2026-09-29 08:20:00.000000-0600')
        text = '\n'.join([
            entry('2026-09-29 08:19:50.000000-0600', TODAY.replace('count=230', 'count=1')),  # before the window
            entry('2026-09-29 08:21:00.000000-0600', TODAY.replace('count=230', 'count=2')),
            entry('2026-09-29 08:22:10.000000-0600', TODAY),
            entry('2026-09-29 08:22:11.000000-0600', TODAY.replace('count=230', 'count=3'), category='other'),
            entry('2026-09-29 08:25:00.000000-0600', TODAY.replace('count=230', 'count=4')),  # after end + 60 s
            'not json', '{"count":0,"finished":1}'])
        lines = bench.host_log_lines(text, start, start + 120)
        self.assertEqual([line['groups']['capture_delivery_us']['count'] for _, line in lines], [2, 230])
        stages = bench.host_stages(lines, run_end=start + 120)
        self.assertEqual(stages['groups']['capture_delivery_us']['count'], 230)
        self.assertEqual((stages['lines'], stages['after_run']), (2, True))
        self.assertNotIn('image-path', json.dumps(stages))
        self.assertIsNone(bench.host_stages([], run_end=start))

    def test_log_timestamps_carry_their_offset(self):
        self.assertEqual(bench.parse_log_timestamp('1970-01-01 00:00:01.500000+0000'), 1.5)
        self.assertEqual(bench.parse_log_timestamp('1970-01-01 01:00:00.000000+0100'), 0.0)
        self.assertIsNone(bench.parse_log_timestamp('yesterday'))

    def test_the_log_query_avoids_the_zsh_builtin_and_covers_the_run(self):
        command = bench.host_log_command(95.2)
        self.assertTrue(command.startswith('/usr/bin/log show --style ndjson --last 96s '))
        self.assertIn('subsystem == "dev.panicisreal.rdx.host" AND (category == "latency"', command)

    def test_direct_media_groups_and_scalars_get_their_own_rows(self):
        line = TODAY + (' dm_encode_us count=500 p50=4100 p90=5200 max=9000 dm_queue_us count=500 p50=200 p90=400 max=900'
                        ' dm_send_us count=500 p50=700 p90=1500 max=4000 dm_rtt_us count=40 p50=2500 p90=4000 max=9000'
                        ' dm_attempts=1 dm_validated=1 dm_presenting_ms=61000 dm_frames=500 dm_last_reason=0')
        parsed = bench.parse_latency_line(line)
        self.assertEqual(parsed['ignored_tokens'], 0)
        self.assertEqual(parsed['groups']['dm_send_us']['p90'], 1500)
        self.assertEqual(parsed['scalars']['dm_presenting_ms'], 61000)
        table = bench.render_host_stages(bench.host_stages([(0.0, parsed)], run_end=0.0))
        lines = table.splitlines()
        self.assertIn('host scalars: unmatched=0', table)
        self.assertIn('dm scalars: dm_attempts=1 ', table)
        self.assertNotIn('dm_attempts', next(line for line in lines if line.startswith('host scalars')))
        direct = lines.index(next(line for line in lines if line.startswith('direct media host stage')))
        self.assertTrue(lines[direct + 1].startswith('dm_encode'))
        self.assertIn('4.1', lines[direct + 1])
        self.assertFalse(any(line.startswith('dm_') for line in lines[:direct]))
        # A line without Direct media keeps today's table.
        plain = bench.render_host_stages(bench.host_stages([(0.0, bench.parse_latency_line(TODAY))], run_end=0.0))
        self.assertNotIn('direct media', plain)
        self.assertNotIn('dm scalars', plain)

    def test_merges_the_direct_media_line_the_host_writes_just_before_the_session_line(self):
        # docs/direct.md section 11.4: the dm_ stages are a line of their own, written just before today's line.
        dm_line = bench.parse_latency_line('dm_encode_us count=5 p50=4100 p90=5200 max=9000 dm_attempts=1 dm_presenting_ms=900')
        today = bench.parse_latency_line(TODAY)
        stages = bench.host_stages([(9.0, today), (10.0, dm_line), (10.0, today)], run_end=10.0)
        self.assertEqual(stages['groups']['dm_encode_us']['p50'], 4100)
        self.assertEqual(stages['scalars']['dm_presenting_ms'], 900)
        self.assertEqual(stages['groups']['capture_delivery_us']['count'], 230)
        self.assertEqual(stages['lines'], 3)
        # A dm_ line of an earlier session, or a last line that is itself a dm_ line, is never merged into another.
        self.assertNotIn('dm_encode_us', bench.host_stages([(1.0, dm_line), (9.0, today), (10.0, today)], run_end=10.0)['groups'])
        self.assertNotIn('capture_delivery_us', bench.host_stages([(9.0, today), (10.0, dm_line)], run_end=10.0)['groups'])

    def test_merges_every_consecutive_direct_media_line_before_the_session_line_in_order(self):
        first = bench.parse_latency_line('dm_encode_us count=5 p50=4100 p90=5200 max=9000 dm_attempts=1 dm_failures=0')
        second = bench.parse_latency_line('dm_rk_frame_lost=2 dm_rk_frame_gap=1 dm_rk_decode_error=0 dm_rk_decode_backlog=0 '
                                          'dm_rk_stream_error=0 dm_unpause_keys=1 dm_consent_pauses=0 dm_drop_keys=0 '
                                          'dm_bottleneck_cuts=3 dm_failures=1 dm_new_scalar=7')
        third = bench.parse_latency_line('dm_later_group_us count=1 p50=1 p90=1 max=1 dm_third=9')
        today = bench.parse_latency_line(TODAY)
        two = bench.host_stages([(9.4, first), (9.7, second), (10.0, today)], run_end=10.0)
        self.assertEqual((two['scalars']['dm_bottleneck_cuts'], two['scalars']['dm_new_scalar']), (3, 7))
        self.assertEqual(two['scalars']['dm_failures'], 1, 'dm line 2 follows dm line 1')
        self.assertEqual(two['groups']['dm_encode_us']['p50'], 4100)
        self.assertEqual(two['groups']['capture_delivery_us']['count'], 230)
        three = bench.host_stages([(9.1, first), (9.4, second), (9.8, third), (10.0, today)], run_end=10.0)
        self.assertEqual((three['scalars']['dm_attempts'], three['scalars']['dm_rk_frame_lost'], three['scalars']['dm_third']),
                         (1, 2, 9))
        self.assertIn('dm_later_group_us', three['groups'])
        # A line that is not dm_-only breaks the chain, and so does a gap longer than DM_LINE_GAP_S before the session line.
        broken = bench.host_stages([(9.4, first), (9.6, today), (9.8, second), (10.0, today)], run_end=10.0)
        self.assertIn('dm_rk_frame_lost', broken['scalars'])
        self.assertNotIn('dm_encode_us', broken['groups'])
        stale = bench.host_stages([(8.5, first), (9.7, second), (10.0, today)], run_end=10.0)
        self.assertNotIn('dm_encode_us', stale['groups'])
        self.assertIn('dm_rk_frame_lost', stale['scalars'])

    def test_bottleneck_notes_are_read_from_the_direct_media_category(self):
        def entry(stamp, message, category):
            return json.dumps({'timestamp': stamp, 'subsystem': 'dev.panicisreal.rdx.host', 'category': category,
                               'eventMessage': message})
        note = ('bottleneck_at_ms={} bottleneck_shards=12 bottleneck_recv_spread_us=5100 bottleneck_send_spread_us=900 '
                'bottleneck_pace_before_mbps=300 bottleneck_pace_after_mbps=180 bottleneck_target_mbps=150')
        start = bench.parse_log_timestamp('2026-09-29 08:20:00.000000-0600')
        text = '\n'.join([
            entry('2026-09-29 08:20:10.000000-0600', note.format(1200), 'direct_media'),
            entry('2026-09-29 08:20:11.000000-0600', note.format(2400) + ' bottleneck_extra=1', 'direct_media'),
            entry('2026-09-29 08:20:12.000000-0600', note.format(3600).replace(' bottleneck_target_mbps=150', ''), 'direct_media'),
            entry('2026-09-29 08:20:13.000000-0600', 'candidates=3 attempts=1', 'direct_media'),
            entry('2026-09-29 08:20:14.000000-0600', note.format(4800), 'latency'),
            entry('2026-09-29 08:19:00.000000-0600', note.format(10), 'direct_media'),
            entry('2026-09-29 08:20:15.000000-0600', note.format(6000), 'direct_media')])
        notes = bench.host_bottlenecks(text, start, start + 60)
        self.assertEqual([item['bottleneck_at_ms'] for item in notes], [1200, 6000])
        self.assertEqual(notes[0], {'bottleneck_at_ms': 1200, 'bottleneck_shards': 12, 'bottleneck_recv_spread_us': 5100,
                                    'bottleneck_send_spread_us': 900, 'bottleneck_pace_before_mbps': 300,
                                    'bottleneck_pace_after_mbps': 180, 'bottleneck_target_mbps': 150})
        many = '\n'.join(entry(f'2026-09-29 08:20:{index:02d}.000000-0600', note.format(index), 'direct_media')
                         for index in range(30))
        self.assertEqual(len(bench.host_bottlenecks(many, start, start + 60)), bench.MAX_BOTTLENECK_NOTES)
        table = bench.render_bottlenecks(notes)
        self.assertIn('1200', table)
        self.assertIn('180', table)
        self.assertEqual(bench.render_bottlenecks([]), '')

    def test_the_log_query_also_reads_direct_media_notes(self):
        command = bench.host_log_command(30)
        self.assertIn('category == "latency" OR category == "direct_media"', command)

    def test_table_lists_groups_in_milliseconds_and_scalars(self):
        stages = bench.host_stages([(0.0, bench.parse_latency_line(TODAY + ' capture_fps=60'))], run_end=0.0)
        table = bench.render_host_stages(stages)
        self.assertIn('capture_delivery', table)
        self.assertIn('8.0', table)
        self.assertIn('capture_fps=60', table)
        self.assertIn('unavailable (log_show_failed)', bench.render_host_stages(None, 'log_show_failed'))


class DisplaySwitchedRun(unittest.TestCase):
    """A run whose host switched displays measured a changed picture, so it is invalid (docs/superpowers/specs/
    2026-10-09-display-switch-design.md, section 8): the bench measures the main display and asks for no other."""

    @staticmethod
    def stages(line):
        return bench.host_stages([(0.0, bench.parse_latency_line(line))], run_end=0.0)

    def test_a_host_line_with_a_display_switch_makes_the_run_invalid_and_says_why(self):
        reason = bench.display_switch_error(self.stages('dm_display_switches=1 dm_display_fallbacks=0 dm_picture_gen=2'))
        self.assertIn('dm_display_switches=1', reason)
        self.assertIn('invalid', reason)
        self.assertIsNotNone(bench.display_switch_error(self.stages('dm_display_switches=3 dm_display_fallbacks=1 dm_picture_gen=4')))

    def test_a_run_without_a_display_switch_is_not_touched(self):
        self.assertIsNone(bench.display_switch_error(self.stages('dm_display_switches=0 dm_display_fallbacks=0 dm_picture_gen=1')))
        # Hosts from before the counters, a host line that was not read and a Windows host's lines say nothing of them.
        self.assertIsNone(bench.display_switch_error(self.stages(TODAY)))
        self.assertIsNone(bench.display_switch_error(None))

    def test_no_command_the_bench_builds_asks_for_a_display(self):
        command = bench.native_command(NATIVE_BIN, 'office-mac', inside_tailscale=True,
                                       window={'width': 1280, 'height': 800}, extra=bench.app_arguments(argparse.Namespace()))
        self.assertNotIn('--display', command)


class RunRecord(unittest.TestCase):
    """What a run records beside its latency: host load, the platform pair, the arm and the path sampling."""

    def test_host_load_is_the_one_minute_average(self):
        self.assertEqual(bench.parse_load('{ 2.51 1.92 2.05 }\n'), 2.51)
        self.assertIsNone(bench.parse_load(''))
        self.assertIsNone(bench.parse_load('{ x }'))

    def test_the_platform_pair_names_the_viewer_os_and_arch_and_the_host_os(self):
        self.assertEqual(bench.platform_pair('Darwin', 'arm64', 'Darwin arm64\n'), 'macos-arm64/macos')
        self.assertEqual(bench.platform_pair('Darwin', 'arm64', 'Windows_NT x86_64'), 'macos-arm64/windows')
        self.assertEqual(bench.platform_pair('Darwin', 'arm64', ''), 'macos-arm64/unknown')

    def test_the_host_sampler_adds_path_samples_only_when_asked(self):
        self.assertIn('path_sample', bench.HOST_SAMPLER)
        self.assertIn('path_every=${2:-0}', bench.HOST_SAMPLER)
        lines = [(0.0, '~begin'), (0.0, '~pids 501'), (0.0, '~end'), (0.1, '  501   4:24.48'), (0.2, '@'), (1.2, '  501   4:25.00'),
                 (1.3, '@')]
        samples, _ = bench.host_samples(lines)
        self.assertEqual([sample[1] for sample in samples], [{501: ('host', 264.48)}, {501: ('host', 265.0)}],
                         'tagged path lines never reach the CPU samples')


    def test_the_run_line_names_the_ice_path_its_family_agreement_and_pair_changes(self):
        report = {'arm': 'direct', 'platform_pair': 'macos-arm64/macos', 'host_load': {'start': 1.2, 'end': 1.4},
                  'path_hygiene': {'media_kinds': {'viewer': 'wired', 'host': 'wired'}, 'path_class': 'wired-lan',
                                   'viewer': {'wifi_mb': 0.0}, 'host': {'wifi_mb': 0.1}},
                  'ice_path': {'viewer': 'wired', 'host': 'wifi', 'local_network_type': 'ethernet',
                               'remote_network_cost': 10, 'remote_family': 6},
                  'path_agreement': False, 'path_changes': 2}
        line = bench.render_run_record(report)
        self.assertIn('path=wired-lan', line)
        self.assertIn('ice=wired/wifi v6 agree=no path_changes=2', line)
        old = bench.render_run_record({**report, 'ice_path': None, 'path_agreement': None, 'path_changes': 0})
        self.assertIn('ice=-/- v- agree=- path_changes=0', old)


class HostActivity(unittest.TestCase):
    """Every 5 s the host sampler adds the load and the busiest processes: a covariate for a busy host."""

    LINES = [(0.0, '%load { 2.10 1.00 1.00 }'), (0.0, '%p 10 0:01.00 /usr/bin/cargo'),
             (0.0, '%p 11 0:00.50 /System/Library/PrivateFrameworks/SkyLight.framework/Resources/WindowServer'),
             (0.0, '%p 13 0:00.00 /Applications/Some App.app/Contents/MacOS/Some App'), (0.0, '%end'),
             (5.0, '%load { 3.40 1.00 1.00 }'), (5.0, '%p 10 0:03.00 /usr/bin/cargo'),
             (5.0, '%p 11 0:01.00 /System/Library/PrivateFrameworks/SkyLight.framework/Resources/WindowServer'),
             (5.0, '%p 13 0:00.05 /Applications/Some App.app/Contents/MacOS/Some App'),
             (5.0, '%p 12 0:09.00 /bin/new'), (5.0, '%end'), (10.0, '%load { 9.99 1.00 1.00 }')]

    def test_load_and_the_busiest_executables_per_sample_by_basename(self):
        activity = bench.host_activity(self.LINES)
        self.assertEqual(activity['samples'], [{'at_s': 0.0, 'load': 2.1, 'top': []},
                                               {'at_s': 5.0, 'load': 3.4, 'top': [['cargo', 400], ['WindowServer', 100],
                                                                                  ['Some App', 10]]}])
        self.assertEqual((activity['max_load'], activity['top_names']), (3.4, ['cargo', 'WindowServer', 'Some App']))
        self.assertIn('max load 3.4', bench.render_host_activity(activity))
        self.assertIn('cargo', bench.render_host_activity(activity))

    def test_activity_lines_never_reach_the_cpu_or_path_samples(self):
        samples, lookup = bench.host_samples(self.LINES)
        self.assertEqual((samples, lookup), ([], None))


class Cpu(unittest.TestCase):
    def test_parses_ps_cpu_times(self):
        self.assertAlmostEqual(bench.parse_cpu_time('4:24.48'), 264.48)
        self.assertAlmostEqual(bench.parse_cpu_time('123:00.50'), 7380.5)
        self.assertAlmostEqual(bench.parse_cpu_time('1:02:03.00'), 3723.0)
        self.assertAlmostEqual(bench.parse_cpu_time('2-01:00:00'), 2 * 86400 + 3600)
        self.assertIsNone(bench.parse_cpu_time('n/a'))

    def test_percentages_come_from_cpu_time_deltas_per_role(self):
        samples = [(0.0, {1: ('host', 10.0), 2: ('viewer_main', 5.0), 3: ('viewer_renderer', 1.0)}),
                   (1.0, {1: ('host', 10.5), 2: ('viewer_main', 5.25), 3: ('viewer_renderer', 1.5), 4: ('viewer_gpu', 9.0)}),
                   (2.0, {1: ('host', 11.5), 2: ('viewer_main', 5.25), 3: ('viewer_renderer', 1.0), 4: ('viewer_gpu', 9.1)})]
        usage = bench.cpu_usage(samples)
        self.assertEqual((usage['host']['p50'], usage['host']['max']), (75.0, 100.0))
        self.assertEqual(usage['viewer_main']['n'], 2)
        # A process seen for the first time, or whose counter went backwards (a reused PID), has no interval.
        self.assertEqual(usage['viewer_gpu']['n'], 1)
        self.assertAlmostEqual(usage['viewer_gpu']['max'], 10.0)
        self.assertEqual(usage['viewer_renderer']['n'], 1)
        self.assertAlmostEqual(usage['viewer_total']['max'], 75.0)
        self.assertEqual(bench.cpu_usage([]), {})

    def test_parses_ps_rows_and_the_host_sampler_output(self):
        rows = bench.parse_ps_rows('  10     1   0:01.50 /Applications/A B.app/Contents/MacOS/A B --flag\n garbage\n')
        self.assertEqual(rows, {10: (1, 1.5, '/Applications/A B.app/Contents/MacOS/A B --flag')})
        lines = [(0.0, 'lookup executable_path'), (0.1, '  501   4:24.48'), (0.2, '@'), (1.2, '  501   4:25.00'), (1.3, '@'),
                 (2.0, 'lookup pgrep'), (2.3, '@')]
        samples, lookup = bench.host_samples(lines)
        self.assertEqual(samples, [(0.2, {501: ('host', 264.48)}), (1.3, {501: ('host', 265.0)}), (2.3, {})])
        self.assertEqual(lookup, 'executable_path')


BUNDLE = '/Applications/RDX Development.app/Contents'
# (pid, comm, command) as ps reports them: an installed RDX app, and an agent's shell whose command line merely names it.
PROCESSES = ((501, f'{BUNDLE}/MacOS/RDX Development', f'{BUNDLE}/MacOS/RDX Development --flag'),
             (504, '/bin/zsh', f"/bin/zsh -c pgrep -f '{BUNDLE}/MacOS'"))


def fake_ps(processes):
    """Answers ps and pgrep the way macOS does for `processes`."""
    def run(command, **kwargs):
        if command[0] == 'pgrep':
            rows = [str(pid) for pid, _, line in processes if command[-1] in line]
        else:
            columns = command[-1].rstrip('=').split('=,')
            rows = [' '.join(str({'pid': pid, 'comm': comm, 'command': line}[name]) for name in columns)
                    for pid, comm, line in processes]
        return subprocess.CompletedProcess(command, 0, '\n'.join(rows) + '\n', '')
    return run


class ViewerProcesses(unittest.TestCase):
    def test_a_viewer_is_found_by_its_executable_not_by_a_command_line_that_names_it(self):
        with mock.patch.object(bench.subprocess, 'run', side_effect=fake_ps(PROCESSES)):
            self.assertEqual(bench.viewer_pids(bench.APP_PATTERN), {501})


class Interruption(unittest.TestCase):
    """A plain run holds both GUI locks; SIGTERM or SIGINT must release them through the run's own cleanup, even
    when the run was started with both ignored (as a shell does for a background job's SIGINT)."""

    def interrupted(self, signum):
        events = []
        run_args = argparse.Namespace(trials=100, pattern='solid', wait_seconds=1200)
        previous = {number: signal.signal(number, signal.SIG_IGN) for number in (signal.SIGINT, signal.SIGTERM)}
        try:
            with contextlib.ExitStack() as stack:
                patch = lambda *target, **kw: stack.enter_context(mock.patch.object(*target, **kw))  # noqa: E731
                patch(bench, 'check_args', return_value=('runtime', 'build'))
                patch(bench, 'run_locks', return_value=['locks'])
                patch(bench, 'wait_for_idle_viewer')
                patch(bench, 'measure', side_effect=lambda *a: os.kill(os.getpid(), signum) or time.sleep(1) or (0, {}, None))
                patch(gui_lock, 'acquire_all', return_value={'broken': []})
                patch(gui_lock, 'release_all', side_effect=lambda locks: events.append('release'))
                patch(gui_lock, 'Renewer', new=RecordingRenewer([]))
                with self.assertRaises((SystemExit, KeyboardInterrupt)):
                    bench.run(run_args)
        finally:
            for number, handler in previous.items():
                signal.signal(number, handler)
        return events

    def test_sigterm_and_sigint_release_the_locks(self):
        for signum in (signal.SIGTERM, signal.SIGINT):
            self.assertEqual(self.interrupted(signum), ['release'], signum)


class FakeClock:
    def __init__(self):
        self.now = 1000.0

    def __call__(self):
        return self.now

    def sleep(self, seconds):
        self.now += seconds


def host_view(tools=(), load=1.0, daemons=('/usr/sbin/spindump',)):
    """What the quiet guard reads from the host: `ps -axo ppid=,comm=`, a separator, then `sysctl -n vm.loadavg`. Tools
    run under a shell (parent 4242); launchd (parent 0) and system daemons (parent 1) are always there."""
    rows = ['    0 /sbin/launchd', *(f'    1 {daemon}' for daemon in daemons), '    1 /usr/libexec/logd', '  612 rdx-host',
            *(f' 4242 {tool}' for tool in tools)]
    return '\n'.join(rows) + f'\n@\n{{ {load:.2f} 2.00 2.00 }}\n'


def process_gone(pid, wait_s=2.0):
    """Whether `pid` is gone within `wait_s`: a killed process stays a zombie until its parent reaps it."""
    deadline = time.monotonic() + wait_s
    while True:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return True
        if time.monotonic() > deadline:
            return False
        time.sleep(0.05)


class QuietGuard(unittest.TestCase):
    def guard(self, views):
        clock, reads = FakeClock(), iter(views)
        record = bench.quiet_guard(lambda: next(reads), sleep=clock.sleep, clock=clock)
        return record, clock

    def test_a_quiet_host_starts_at_once(self):
        record, clock = self.guard([host_view(load=2.5)])
        self.assertEqual((record['quiet_wait_s'], record['foreign_tools'], clock.now), (0.0, {}, 1000.0))
        self.assertEqual(record['load_trace'], [[0.0, 2.5]])

    def test_it_waits_for_foreign_tools_then_for_the_load_and_records_names_and_counts_only(self):
        views = [host_view(['/usr/bin/cargo', '/opt/toolchains/stable/bin/rustc', 'rustc'], 5.9),
                 host_view(['ninja'], 4.0), host_view([], 3.1), host_view(['/usr/bin/clang'], 2.0), host_view([], 2.4)]
        record, clock = self.guard(views)
        self.assertEqual(record['quiet_wait_s'], 4 * bench.QUIET_POLL_S)
        self.assertEqual(record['foreign_tools'], {'cargo': 1, 'rustc': 2, 'ninja': 1, 'clang': 1})
        self.assertEqual([load for _, load in record['load_trace']], [5.9, 4.0, 3.1, 2.0, 2.4])

    def test_only_exact_tool_names_count(self):
        record, _ = self.guard([host_view(['clangd', 'cargo-watch', 'ld.so', 'RDX Host Development', 'sampled'])])
        self.assertEqual(record['foreign_tools'], {})

    def test_the_system_spindump_daemon_is_not_a_foreign_tool_but_a_spindump_someone_runs_is(self):
        # launchd keeps /usr/sbin/spindump running as a daemon (parent 1) for days; a diagnosis runs it from a shell.
        record, _ = self.guard([host_view([], daemons=('/usr/sbin/spindump', '/usr/libexec/spindump_agent'))])
        self.assertEqual(record['foreign_tools'], {})
        clock, reads = FakeClock(), iter([host_view(['/usr/sbin/spindump']), host_view([])])
        record = bench.quiet_guard(lambda: next(reads), sleep=clock.sleep, clock=clock)
        self.assertEqual((record['foreign_tools'], record['quiet_wait_s']), ({'spindump': 1}, bench.QUIET_POLL_S))

    def test_a_build_inside_a_running_linux_machine_counts_and_a_stopped_machine_is_never_started(self):
        # Other agents build inside the build Mac's OrbStack machines; macOS ps shows only "OrbStack Helper" for them.
        with tempfile.TemporaryDirectory() as directory:
            calls, orb = os.path.join(directory, 'calls'), os.path.join(directory, 'orb')
            with open(orb, 'w') as script:
                script.write('#!/bin/sh\necho "$*" >> "%s"\n'
                             'case "$*" in\n'
                             '  "list -q -r") echo busy-vm ;;\n'
                             '  "list -q") printf "busy-vm\\nstopped-vm\\n" ;;\n'
                             '  "-m busy-vm ps -eo ppid=,comm=") printf "    1 systemd\\n  412 cargo\\n  413 cc1\\n" ;;\n'
                             '  *) echo "unexpected $*" >&2; exit 9 ;;\n'
                             'esac\n' % calls)
            os.chmod(orb, 0o755)
            # The macOS rows come from a stand-in ps: a build that really runs on this Mac while the test does
            # (other agents build here too) would otherwise be counted beside the machine's. It runs one tool of
            # its own, so a reading that loses the Mac's rows is noticed.
            ps = os.path.join(directory, 'ps')
            with open(ps, 'w') as script:
                script.write('#!/bin/sh\necho "$*" >> "%s"\n'
                             'echo "    1 launchd"; echo " 4242 /usr/bin/rustc"\n' % calls)
            os.chmod(ps, 0o755)
            path = directory + os.pathsep + os.environ.get('PATH', '')
            reading = subprocess.run(['/bin/sh', '-c', bench.quiet_command(orb)], capture_output=True, text=True,
                                     check=True, env={**os.environ, 'PATH': path}).stdout
            processes, _, load = reading.partition('\n@\n')
            self.assertEqual(bench.foreign_tools(processes), {'cargo': 1, 'rustc': 1})
            self.assertIsNotNone(bench.parse_load(load))
            with open(calls) as logged:
                asked = logged.read().splitlines()
            # The parent column is what tells a system daemon from a tool someone runs.
            self.assertIn('-axo ppid=,comm=', asked)
            self.assertFalse([call for call in asked if 'stopped-vm' in call])
            self.assertNotIn(bench.QUIET_ORB_TIMEOUT, processes)
        # A Mac without OrbStack still gives the macOS reading.
        reading = subprocess.run(['/bin/sh', '-c', bench.quiet_command('/nonexistent/orb')], capture_output=True,
                                 text=True, check=True).stdout
        processes, _, load = reading.partition('\n@\n')
        self.assertIn('launchd', processes)
        self.assertNotIn(bench.QUIET_ORB_TIMEOUT, processes)
        self.assertIsNotNone(bench.parse_load(load))

    def test_a_hanging_orbstack_probe_is_bounded_and_leaves_no_process_behind(self):
        # Seen twice on the build Mac: an `orb ... ps` that never answered outlived the bench's SSH timeout, and killing
        # the local ssh left the remote shell and orb running. The command runs as sshd runs it: under the login shell
        # (zsh), with no controlling terminal.
        with tempfile.TemporaryDirectory() as directory:
            pids, orb = os.path.join(directory, 'pids'), os.path.join(directory, 'orb')
            with open(orb, 'w') as script:
                script.write('#!/bin/sh\n'
                             'case "$*" in\n'
                             '  "list -q -r") echo hung-vm ;;\n'
                             '  *) echo $$ >> "%s"; /bin/sleep 300 & echo $! >> "%s"; wait ;;\n'
                             'esac\n' % (pids, pids))
            os.chmod(orb, 0o755)
            started = time.monotonic()
            reading = subprocess.run(['/bin/zsh', '-c', bench.quiet_command(orb, bound_s=1)], capture_output=True,
                                     text=True, stdin=subprocess.DEVNULL, start_new_session=True, timeout=30).stdout
            elapsed = time.monotonic() - started
            with open(pids) as written:
                spawned = [int(pid) for pid in written.read().split()]
        self.assertLess(elapsed, 1 + 2)
        processes, _, load = reading.partition('\n@\n')
        self.assertIn(bench.QUIET_ORB_TIMEOUT, processes.splitlines())
        self.assertIn('launchd', processes)
        self.assertIsNotNone(bench.parse_load(load))
        self.assertEqual(len(spawned), 2)
        for pid in spawned:
            self.assertTrue(process_gone(pid), f'process {pid} outlived the probe')

    def test_a_timed_out_orbstack_reading_is_noted_and_the_load_still_decides(self):
        timed_out = host_view([], 1.0).replace('\n@\n', f'\n{bench.QUIET_ORB_TIMEOUT}\n@\n')
        said, clock = [], FakeClock()
        record = bench.quiet_guard(lambda: timed_out, sleep=clock.sleep, clock=clock, say=said.append)
        self.assertEqual((record['foreign_tools'], record['orbstack_timeouts'], record['quiet_wait_s']), ({}, 1, 0.0))
        self.assertTrue(any('OrbStack' in line for line in said))
        reads = iter([timed_out.replace('{ 1.00', '{ 3.00'), host_view([], 1.0)])
        record, _ = self.guard(reads)
        self.assertEqual((record['orbstack_timeouts'], record['quiet_wait_s']), (1, bench.QUIET_POLL_S))
        self.assertEqual(self.guard([host_view()])[0]['orbstack_timeouts'], 0)

    def test_it_never_starts_on_a_host_that_stays_busy(self):
        cases = ((host_view(['cc']), bench.QUIET_TOOLS_CAP_S, 'foreign'), (host_view([], 4.2), bench.QUIET_LOAD_CAP_S, 'load'))
        for view, cap, reason in cases:
            clock = FakeClock()
            with self.assertRaises(bench.HostNotQuiet) as raised:
                bench.quiet_guard(lambda: view, sleep=clock.sleep, clock=clock)
            self.assertIn(reason, raised.exception.reason)
            self.assertGreaterEqual(clock.now - 1000.0, cap)
            self.assertLess(clock.now - 1000.0, cap + bench.QUIET_POLL_S + 1)
            self.assertNotIsInstance(raised.exception, RuntimeError)

    def test_an_unreadable_host_is_not_quiet(self):
        clock = FakeClock()
        with self.assertRaises(bench.HostNotQuiet):
            bench.quiet_guard(lambda: '', sleep=clock.sleep, clock=clock)


class ResponderCache(unittest.TestCase):
    """Rebuilding, re-signing and re-registering the responder before every run set off LaunchServices and Spotlight
    work on the host just before its load was read; an unchanged responder is reused."""

    def prepare(self, stamp):
        commands = []

        def ssh(host, command, **kwargs):
            commands.append(command)
            return stamp if command.startswith('test -x') and '.stamp' in command else ''
        with mock.patch.object(bench, 'ssh', side_effect=ssh):
            app, built = bench.prepare_responder('build', '$HOME/rdx-build/latency.noindex')
        return app, built, commands

    def test_an_unchanged_responder_is_reused_without_a_build(self):
        app, built, commands = self.prepare(bench.responder_digest() + '\n')
        self.assertFalse(built)
        self.assertTrue(app.endswith('/RDXLatencyResponder.app'))
        for word in ('clang', 'codesign', 'rm -rf'):
            self.assertFalse(any(word in command for command in commands), word)

    def test_a_missing_or_stale_stamp_rebuilds_and_stamps_only_after_signing(self):
        for stamp in ('', 'f' * 64 + '\n'):
            _, built, commands = self.prepare(stamp)
            self.assertTrue(built)
            [build] = [command for command in commands if 'clang' in command]
            self.assertLess(build.index('rm -f'), build.index('clang'))
            self.assertLess(build.index('codesign'), build.index(bench.responder_digest()))


class LockBudget(unittest.TestCase):
    def test_the_lock_outlasts_the_run_and_stays_within_an_hour(self):
        for trials, timeout in ((1, bench.TIMEOUT_MS), (100, bench.TEXT_TIMEOUT_MS), (500, bench.TEXT_TIMEOUT_MS)):
            seconds = bench.run_seconds(trials, timeout_ms=timeout)
            self.assertGreaterEqual(bench.lock_seconds(seconds), seconds + 600)
            self.assertLessEqual(bench.lock_seconds(seconds), 3600)



class RecordingRenewer:
    """Stands in for gui_lock.Renewer and records what ran while it kept the locks renewed."""

    def __init__(self, events):
        self.events = events

    def __call__(self, locks, seconds, **kwargs):
        self.events.append(('renewer', locks, seconds))
        return self

    def __enter__(self):
        self.events.append('renewing')
        return self

    def __exit__(self, *exc):
        self.events.append('stopped')


class RunOnceLocks(unittest.TestCase):
    def run_once(self, locks=None):
        events, held = [], ['viewer-lock', 'build-lock']
        run_args = argparse.Namespace(trials=100, pattern='solid', wait_seconds=1200)
        seconds = bench.run_seconds(100, timeout_ms=bench.TIMEOUT_MS)
        with contextlib.ExitStack() as stack:
            patch = lambda *target, **kw: stack.enter_context(mock.patch.object(*target, **kw))  # noqa: E731
            patch(bench, 'check_args', return_value=('runtime', 'build'))
            patch(bench, 'run_locks', return_value=held)
            patch(bench, 'wait_for_idle_viewer', side_effect=lambda *a: events.append('idle-wait'))
            patch(bench, 'measure', side_effect=lambda *a: events.append('measure') or (0, {}, None))
            patch(gui_lock, 'acquire_all', side_effect=lambda l, s: events.append(('acquire', l, s)) or {'broken': []})
            patch(gui_lock, 'release_all', side_effect=lambda l: events.append(('release', l)))
            patch(gui_lock, 'renew_all', side_effect=lambda l, s: events.append(('renew', l, s)))
            patch(gui_lock, 'Renewer', new=RecordingRenewer(events))
            bench.run_once(run_args, locks)
        return events, held, bench.lock_seconds(seconds)

    def test_a_run_keeps_its_locks_renewed_through_the_in_lock_wait_and_the_measurement(self):
        events, held, hold = self.run_once()
        self.assertEqual(events, ['idle-wait', ('acquire', held, hold), ('renewer', held, hold), 'renewing',
                                  'idle-wait', 'measure', 'stopped', ('release', held)])

    def test_under_a_suite_the_caller_keeps_the_locks_renewed(self):
        events, _, _ = self.run_once(locks=['suite-lock'])
        self.assertEqual(events, ['idle-wait', 'idle-wait', 'measure'])



# The RDX app's executable inside its bundle: the name holds a space, which every lookup by path must take whole.
NATIVE_BIN = '/opt/rdx-app/RDX Development.app/Contents/MacOS/RDX Development'


def native_args(**changes):
    values = {'viewer': 'native', 'viewer_bin': NATIVE_BIN, 'lan': False, 'inside_tailscale': False, 'window': None,
              'target': 'office-mac', 'cli': '/usr/local/bin/rdx', 'sustain': None, 'pattern': 'busy'}
    return argparse.Namespace(**{**values, **changes})


def stats_line(path, codec='hevc'):
    # The app keeps the step-1 shell's prefix on its stats lines (apps/macos/Sources/RDXApp/Session/StatsLine.swift).
    return (f'rdx-viewer: stats rtt_ms=1.50 mbps=12.34 size=2560x1440 datagram=1200 path={path} tailscale=direct '
            f'display=1/1 codec={codec}')


class NativeViewerRun(unittest.TestCase):
    def test_the_native_viewer_is_started_by_its_path_with_the_route_and_the_window_as_arguments(self):
        self.assertEqual(bench.native_command(NATIVE_BIN, 'office-mac'), [NATIVE_BIN, '--stats', 'office-mac'])
        self.assertEqual(bench.native_command(NATIVE_BIN, '192.0.2.7', lan=True, window={'width': 1600, 'height': 1000}),
                         [NATIVE_BIN, '--stats', '--window', '1600x1000', '--lan', '192.0.2.7'])
        self.assertEqual(bench.native_command(NATIVE_BIN, 'office-mac', inside_tailscale=True),
                         [NATIVE_BIN, '--stats', '--inside-tailscale', 'office-mac'])

    def test_a_viewer_without_the_development_core_is_refused_before_launch_not_after_the_first_record_wait(self):
        # The probe, the session journal and the audio probe are armed by request files only the core's
        # `development` feature reads; a binary built without it would otherwise wait FIRST_RECORD_SECONDS to say so.
        with tempfile.TemporaryDirectory() as directory:
            plain, armed = Path(directory) / 'plain', Path(directory) / 'armed'
            plain.write_bytes(b'\0RDX Development\0' + b'x' * 5000)
            armed.write_bytes(b'\0' + bench.PROBE_MARKER + b'\0' + b'x' * 5000)
            refusal = bench.ViewerKind(native_args(viewer_bin=str(plain))).refusal()
            self.assertIn('development', refusal)
            self.assertIn('rebuild', refusal)
            self.assertIsNone(bench.ViewerKind(native_args(viewer_bin=str(armed))).refusal())
            # A marker split across the read blocks is still found.
            split = Path(directory) / 'split'
            split.write_bytes(b'x' * (bench.MARKER_SCAN_BLOCK - 5) + bench.PROBE_MARKER)
            self.assertIsNone(bench.ViewerKind(native_args(viewer_bin=str(split))).refusal())

    def test_native_options_need_the_native_viewer_and_the_native_viewer_needs_its_binary(self):
        isfile = mock.patch.object(bench.os.path, 'isfile', side_effect=lambda path: path == NATIVE_BIN)
        with isfile, mock.patch.object(bench, 'arms_probe', return_value=True):
            self.assertIsNone(bench.ViewerKind(native_args()).refusal())
            self.assertIn('--viewer-bin', bench.ViewerKind(native_args(viewer_bin=None)).refusal())
            # The app is the one viewer: a run that does not name it has nothing to start.
            self.assertIn('--viewer-bin', bench.ViewerKind(argparse.Namespace()).refusal())
            self.assertIn('absolute', bench.ViewerKind(native_args(viewer_bin='target/debug/RDXMain')).refusal())
            self.assertIn('absolute', bench.ViewerKind(native_args(viewer_bin='/opt/missing/RDX Development')).refusal())
            self.assertIn('--lan', bench.ViewerKind(native_args(lan=True, inside_tailscale=True)).refusal())

    def test_a_native_run_starts_the_viewer_with_the_window_it_was_asked_for(self):
        window = {'width': 1600, 'height': 1000}
        started = []
        with mock.patch.object(bench, 'NativeViewer', side_effect=lambda command: started.append(command)):
            bench.ViewerKind(native_args(window=window)).start(native_args(window=window))
        self.assertEqual(started, [[NATIVE_BIN, '--stats', '--window', '1600x1000', 'office-mac']])

    def test_the_selected_path_is_the_one_class_the_stats_lines_name(self):
        unknown = stats_line('-')
        self.assertEqual(bench.selected_path('\n'.join([unknown, stats_line('wired'), stats_line('wired')])), 'wired')
        self.assertEqual(bench.selected_path('\n'.join([stats_line('wifi'), stats_line('tailscale')])), 'mixed')
        # Only a stats line says it: another line of the app's that happens to hold the text does not.
        self.assertIsNone(bench.selected_path(unknown + '\nRDX: session setup failed (x) no path=wired here\n'))

    def test_the_selected_codec_is_the_one_codec_the_stats_lines_name(self):
        self.assertEqual(bench.selected_codec('\n'.join([stats_line('-', '-'), stats_line('wired', 'av1')])), 'av1')
        self.assertEqual(bench.selected_codec('\n'.join([stats_line('wired', 'hevc'), stats_line('wired', 'hevc')])), 'hevc')
        self.assertEqual(bench.selected_codec('\n'.join([stats_line('wired', 'hevc444'), stats_line('wired', 'hevc444')])),
                         'hevc444')
        self.assertEqual(bench.selected_codec('\n'.join([stats_line('wired', 'av1'), stats_line('wired', 'h264')])),
                         'mixed')
        self.assertEqual(bench.selected_codec('\n'.join([stats_line('wired', 'hevc444'), stats_line('wired', 'hevc')])),
                         'mixed')
        self.assertIsNone(bench.selected_codec(stats_line('wired', '-') + '\nRDX: no codec=av1 here\n'))
        self.assertIsNone(bench.selected_codec(stats_line('wired', 'vp9')))

    def test_a_native_report_names_the_viewer_how_it_joined_its_route_and_its_path_class(self):
        # Nothing else of the app's output is kept: a line of its may name a path on that computer.
        output = stats_line('wifi') + '\nRDX: the app could not start: /opt/elsewhere/bin is writable by others\n'
        record = bench.ViewerKind(native_args(lan=True)).record(output)
        self.assertEqual(record, {'viewer': 'native', 'viewer_route': {'join': 'lan', 'inside_tailscale': False},
                                  'selected_path': 'wifi', 'selected_codec': 'hevc', 'viewer_app': 'rdx-app'})
        inside = bench.ViewerKind(native_args(inside_tailscale=True)).record('')
        self.assertEqual(inside['viewer_route'], {'join': 'tailscale', 'inside_tailscale': True})

    def test_native_viewer_processes_are_found_by_the_binarys_path(self):
        main = '/Applications/RDX Development.app/Contents/MacOS/RDX Development'
        # The bench itself, and a shell under it, name the binary in their arguments: neither is the viewer.
        rows = {10: (1, 1.0, main), 40: (1, 2.5, f'{NATIVE_BIN} --stats office-mac'), 41: (1, 9.0, f'{NATIVE_BIN} old'),
                42: (40, 0.5, 'a child of the native viewer'),
                50: (1, 3.0, f'python3 scripts/latency_bench.py --viewer native --viewer-bin {NATIVE_BIN}'),
                51: (50, 0.1, 'ps -axww -o pid=,ppid=,time=,command='), 52: (1, 0.2, f'{NATIVE_BIN}-old --stats x')}
        roles = bench.viewer_roles(rows, before={41}, matches=bench.ViewerKind(native_args()).is_viewer)
        self.assertEqual(roles, {40: ('viewer_main', 2.5), 42: ('viewer_other', 0.5)})
        # A program whose path merely begins with the binary's (`<bin>-old`) is another program, here as in is_viewer.
        processes = PROCESSES + ((601, NATIVE_BIN, f'{NATIVE_BIN} --stats office-mac'),
                                 (602, f'{NATIVE_BIN}-old', f'{NATIVE_BIN}-old --stats x'))
        kind = bench.ViewerKind(native_args())
        with mock.patch.object(bench.subprocess, 'run', side_effect=fake_ps(processes)):
            self.assertEqual(bench.viewer_pids(kind.marker), {601})

    def test_only_the_launched_native_viewer_is_signalled(self):
        running = list(PROCESSES) + [(601, NATIVE_BIN, f'{NATIVE_BIN} --stats office-mac')]
        killed = []

        def kill(pid, signum):
            killed.append((pid, signum))
            running[:] = [row for row in running if row[0] != pid]
        with mock.patch.object(bench.subprocess, 'run', side_effect=lambda *a, **k: fake_ps(running)(*a, **k)), \
                mock.patch.object(bench.os, 'kill', side_effect=kill), mock.patch.object(bench.time, 'sleep'):
            signalled, remaining = bench.close_viewers({601}, bench.ViewerKind(native_args()))
        self.assertEqual((killed, signalled, remaining), ([(601, signal.SIGTERM)], [601], []))

    def test_close_viewers_ignores_already_exited_process_and_signals_survivors(self):
        running = list(PROCESSES) + [(601, NATIVE_BIN, f'{NATIVE_BIN} --stats office-mac'),
                                     (602, NATIVE_BIN, f'{NATIVE_BIN} --stats office-mac')]
        killed = []

        def kill(pid, signum):
            if pid == 601:
                running[:] = [row for row in running if row[0] != pid]
                raise ProcessLookupError(3, 'No such process')
            killed.append((pid, signum))
            running[:] = [row for row in running if row[0] != pid]

        with mock.patch.object(bench.subprocess, 'run', side_effect=lambda *a, **k: fake_ps(running)(*a, **k)), \
                mock.patch.object(bench.os, 'kill', side_effect=kill), mock.patch.object(bench.time, 'sleep'):
            signalled, remaining = bench.close_viewers({601, 602}, bench.ViewerKind(native_args()))
        self.assertEqual((killed, signalled, remaining), ([(602, signal.SIGTERM)], [602], []))

    def test_a_native_run_waits_for_its_own_binary_to_be_gone(self):
        waits = []
        with mock.patch.object(bench, 'wait_for_idle_viewer', side_effect=lambda *a: waits.append(a)):
            bench.wait_until_idle(native_args(wait_seconds=30))
        self.assertEqual(waits, [(30, NATIVE_BIN)])
        # A native viewer that still runs holds the wait.
        clock = iter(range(0, 1000, 20))
        with mock.patch.object(bench, 'viewer_pids', side_effect=lambda marker=None: {601} if marker == NATIVE_BIN else set()), \
                mock.patch.object(bench.time, 'monotonic', side_effect=lambda: next(clock)), \
                mock.patch.object(bench.time, 'sleep'), contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaises(RuntimeError):
                bench.wait_for_idle_viewer(30, NATIVE_BIN)
            bench.wait_for_idle_viewer(30)

    def test_a_running_app_holds_every_wait_because_its_open_window_holds_the_owner_and_the_store(self):
        # The app's home window keeps `client-owner.lock` and the pairing store's outbound role, so a run started meanwhile
        # finds the store taken.
        clock = iter(range(0, 1000, 20))
        with mock.patch.object(bench, 'viewer_pids', side_effect=lambda marker=None: {701} if marker == bench.APP_PATTERN else set()), \
                mock.patch.object(bench.time, 'monotonic', side_effect=lambda: next(clock)), \
                mock.patch.object(bench.time, 'sleep'), contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaises(RuntimeError):
                bench.wait_for_idle_viewer(30)

    def test_the_native_viewer_is_the_session_so_any_exit_ends_the_run(self):
        script = 'echo "RDX: session setup failed (unreachable) /opt/elsewhere." >&2; exit 0'
        viewer = bench.NativeViewer(['/bin/sh', '-c', script])
        deadline = time.monotonic() + 10
        while viewer.exit is None and time.monotonic() < deadline:
            viewer.pump(0.05)
        viewer.pump(0.05)
        ended = viewer.ended_early()
        viewer.interrupt()
        self.assertIn('exited with 0', ended)
        self.assertNotIn('elsewhere', ended)

    def test_a_native_viewer_is_asked_to_close_and_its_status_is_kept(self):
        viewer = bench.NativeViewer(['/bin/sh', '-c', 'trap "exit 0" TERM; while :; do sleep 0.05; done'])
        time.sleep(0.2)
        viewer.pump(0)
        self.assertIsNone(viewer.ended_early())
        viewer.interrupt()
        self.assertEqual(viewer.exit, 0)


def journal_record(sequence, kind, **fields):
    return {'schema_version': 1, 'run_id': RUN, 'sequence': sequence, 'kind': kind, **fields}


class Sustain(unittest.TestCase):
    def test_the_request_arms_the_session_journal_for_its_duration_within_the_viewers_limits(self):
        request = bench.build_sustain_request(RUN, 1_000_000, 600)
        self.assertEqual(request, {'schema_version': 1, 'run_id': RUN, 'expires_at_ms': 1_090_000, 'duration_s': 600})

    def test_a_sustained_run_needs_a_duration_the_journal_takes(self):
        self.assertIsNone(bench.sustain_refusal(native_args()))
        self.assertIsNone(bench.sustain_refusal(native_args(sustain=600)))
        self.assertIsNone(bench.sustain_refusal(native_args(sustain=1800)))
        self.assertIn('1800', bench.sustain_refusal(native_args(sustain=1801)))
        self.assertIn('1800', bench.sustain_refusal(native_args(sustain=0)))

    def events(self):
        records = [journal_record(1, 'journal_started'),
                   journal_record(2, 'attempt', attempt=1, path_class='wired'),
                   journal_record(3, 'state', state='presenting')]
        presented = [1000.0, 1016.0, 1033.0, 1050.0, None, 1150.0]
        records += [journal_record(4 + index, 'frame', frame_id=index + 1, presented_ms=at)
                    for index, at in enumerate(presented)]
        records += [journal_record(10, 'stats', frames_dropped=1),
                    journal_record(11, 'attempt', attempt=1, end_reason='no_video'),
                    journal_record(12, 'state', state='recovering', reason='no_video'),
                    journal_record(13, 'attempt', attempt=2, path_class='wired'),
                    journal_record(14, 'stats', frames_dropped=3),
                    journal_record(15, 'journal_closed', reason='duration')]
        text = '\n'.join(json.dumps(record) for record in records)
        return bench.parse_journal(text, RUN)

    def test_the_summary_counts_presented_intervals_drops_attempts_and_memory(self):
        parsed = self.events()
        self.assertEqual(parsed['closed'], 'duration')
        summary = bench.sustain_summary(parsed['events'], {'start_kb': 80_000, 'end_kb': 81_500})
        # A frame that was never presented is no interval's end: the gap around it is one long interval.
        self.assertEqual(summary['frames'], {'delivered': 6, 'presented': 5})
        intervals = summary['presented_interval_ms']
        self.assertEqual((intervals['n'], intervals['max']), (4, 100.0))
        self.assertAlmostEqual(intervals['p50'], 17.0)
        self.assertEqual(summary['frames_dropped'], 3)
        self.assertEqual((summary['attempts'], summary['retries']), (2, 1))
        self.assertEqual(summary['states'], ['presenting', 'recovering (no_video)'])
        self.assertEqual(summary['memory_kb'], {'start_kb': 80_000, 'end_kb': 81_500})

    def test_a_journal_with_no_presented_frames_reports_no_intervals(self):
        summary = bench.sustain_summary([{'kind': 'frame', 'frame_id': 1, 'presented_ms': None}], {})
        self.assertIsNone(summary['presented_interval_ms'])
        # No stats record said how many frames were dropped: that is unknown, not none.
        self.assertEqual((summary['attempts'], summary['retries'], summary['frames_dropped']), (0, 0, None))
        self.assertIn('dropped unknown', bench.render_sustain('lan', summary))

    def test_resident_memory_is_read_from_ps(self):
        self.assertEqual(bench.parse_rss('  81500\n'), 81500)
        self.assertIsNone(bench.parse_rss(''))
        self.assertIsNone(bench.parse_rss('RSS\n'))

    def test_a_sustained_run_replaces_the_trials_of_a_run(self):
        calls = []
        run_args = native_args(sustain=600, trials=100, wait_seconds=1200)
        with contextlib.ExitStack() as stack:
            patch = lambda *target, **kw: stack.enter_context(mock.patch.object(*target, **kw))  # noqa: E731
            patch(bench, 'check_args', return_value=('runtime', 'build'))
            patch(bench, 'wait_for_idle_viewer')
            patch(bench, 'measure', side_effect=lambda *a: calls.append('measure') or (0, {}, None))
            patch(bench, 'measure_sustain', side_effect=lambda *a: calls.append('sustain') or (0, {}, None))
            bench.run_once(run_args, ['suite-lock'])
        self.assertEqual(calls, ['sustain'])


class QualityOptions(unittest.TestCase):
    """The app's quality flags and development faults as the bench passes them (docs/superpowers/specs/
    2026-10-07-quality-controls-design.md, sections 8 and 14)."""

    def test_quality_options_are_the_apps_flags_in_a_fixed_order(self):
        parsed = bench.parse_quality('priority=2,auto')
        self.assertEqual(parsed['text'], 'auto,priority=2')
        self.assertEqual(parsed['flags'], ['--quality', 'auto', '--priority', '2'])
        manual = bench.parse_quality('filter=sharp,max-bitrate=4.5,max-fps=60,priority=2,scale=100,manual')
        self.assertEqual(manual['text'], 'manual,scale=100,priority=2,max-fps=60,max-bitrate=4.5,filter=sharp')
        self.assertEqual(manual['flags'], ['--quality', 'manual', '--scale', '100', '--priority', '2', '--max-fps', '60',
                                           '--max-bitrate', '4.5', '--filter', 'sharp'])
        self.assertEqual(bench.parse_quality('preset=low-bandwidth')['flags'], ['--preset', 'low-bandwidth'])

    def test_a_quality_option_the_app_would_refuse_is_refused_before_a_run_starts(self):
        refused = ['', 'auto,auto', 'auto,manual', 'scale=9', 'scale=101', 'scale=50.5', 'priority=5', 'max-fps=4',
                   'max-fps=241', 'max-bitrate=0.4', 'max-bitrate=1.2345', 'max-bitrate=4.', 'max-bitrate=-1',
                   'preset=fast', 'filter=lanczos', 'volume=3', 'scale', 'scale=1,scale=2', 'auto,,priority=2']
        for text in refused:
            with self.assertRaises(ValueError, msg=text):
                bench.parse_quality(text)
        for text in ('scale=10', 'scale=100', 'priority=0', 'priority=4', 'max-fps=5', 'max-fps=240', 'max-bitrate=0.5',
                     'max-bitrate=100'):
            bench.parse_quality(text)

    def test_an_impairment_names_a_simulator_profile_and_when_it_starts(self):
        self.assertEqual(bench.parse_impair('rate8'),
                         {'profile': 'rate8', 'after_ms': 0, 'is_session_clocked': False, 'text': 'rate8:0'})
        self.assertEqual(bench.parse_impair('ratestep:5000')['text'], 'ratestep:5000')
        for text in ('', 'rate9', 'rate8:', 'rate8:-1', 'rate8:3600001', 'rate8:1:2', ':5', 'rate8:0:attempt',
                     'rate8:0:session:1', 'rate8::session'):
            with self.assertRaises(ValueError, msg=text):
                bench.parse_impair(text)

    def test_an_impairment_can_be_clocked_once_for_the_session(self):
        self.assertEqual(bench.parse_impair('ratestep:0:session'),
                         {'profile': 'ratestep', 'after_ms': 0, 'is_session_clocked': True, 'text': 'ratestep:0:session'})
        self.assertFalse(bench.parse_impair('ratestep:0')['is_session_clocked'])
        args = native_args(impair=bench.parse_impair('ratestep:2500:session'))
        self.assertEqual(bench.app_arguments(args), ['--fault', 'impair:2500:ratestep:session'])
        record = bench.ViewerKind(args).record('')
        self.assertEqual(record['quality_setup']['impair'], 'ratestep:2500:session')

    def test_the_apps_arguments_carry_the_quality_flags_then_the_faults_before_the_target(self):
        quality, impair = bench.parse_quality('manual,scale=100,priority=2'), bench.parse_impair('relay:250')
        args = native_args(quality=quality, impair=impair, route='relayed')
        self.assertEqual(bench.app_arguments(args),
                         ['--quality', 'manual', '--scale', '100', '--priority', '2', '--no-remember',
                          '--fault', 'impair:250:relay', '--fault', 'route:relayed'])
        self.assertEqual(bench.app_arguments(native_args()), [])
        self.assertEqual(bench.app_arguments(native_args(impair=bench.parse_impair('rate8'))),
                         ['--fault', 'impair:0:rate8'])
        command = bench.native_command(NATIVE_BIN, 'office-mac', window={'width': 1280, 'height': 800},
                                       extra=bench.app_arguments(args))
        self.assertEqual(command[:4], [NATIVE_BIN, '--stats', '--window', '1280x800'])
        self.assertEqual(command[-1], 'office-mac')
        self.assertEqual(command[4:-1], bench.app_arguments(args))

    def test_a_native_run_starts_the_viewer_with_its_quality_setup(self):
        args = native_args(quality=bench.parse_quality('auto,priority=2'), impair=bench.parse_impair('rate8'))
        started = []
        with mock.patch.object(bench, 'NativeViewer', side_effect=lambda command: started.append(command)):
            bench.ViewerKind(args).start(args)
        self.assertEqual(started, [[NATIVE_BIN, '--stats', '--quality', 'auto', '--priority', '2', '--no-remember',
                                    '--fault', 'impair:0:rate8', 'office-mac']])

    def test_a_report_records_the_quality_setup_only_when_one_was_asked_for(self):
        plain = bench.ViewerKind(native_args()).record('')
        self.assertNotIn('quality_setup', plain)
        args = native_args(quality=bench.parse_quality('auto,priority=2'), impair=bench.parse_impair('ratestep'),
                           route='relayed')
        record = bench.ViewerKind(args).record('')
        self.assertEqual(record['quality_setup'], {'quality': 'auto,priority=2', 'impair': 'ratestep:0', 'route': 'relayed'})
        # Only the setup's words: nothing of the target or the program's own output.
        self.assertNotIn('office-mac', json.dumps(record))
        saved = bench.ViewerKind(native_args(impair=bench.parse_impair('rate8'))).record('')
        self.assertEqual(saved['quality_setup'], {'quality': None, 'impair': 'rate8:0', 'route': None})


def journal_line(kind, at_ms, **fields):
    return {'kind': kind, 'observed_at_ms': at_ms, **fields}


def frame(at_ms, presented, size, attempt=1):
    return journal_line('frame', at_ms, attempt=attempt, presented_ms=presented, width=size[0], height=size[1],
                        outcome='presented' if presented is not None else 'dropped')


def quality_state(at_ms, change, reason, age_ms, capture=(2560, 1600), condition='good', manual=0):
    return journal_line('quality', at_ms, serial=1, manual=manual, capture=list(capture), native=[3456, 2234],
                        change=change, reason=reason, age_ms=age_ms, condition=condition, fps_cap=60)


class QualityJournal(unittest.TestCase):
    """What a sustained run keeps of the session journal's quality records (the rule evaluator reads it)."""

    def summary(self, events):
        return bench.sustain_summary(events, {})['quality']

    def test_presenting_time_is_counted_by_the_size_of_the_frame_that_was_on_screen(self):
        big, small = (2560, 1600), (1920, 1200)
        events = [frame(1000, 100.0, big), frame(1016, 116.0, big), frame(1032, 132.0, big), frame(1500, 600.0, small),
                  frame(1516, 616.0, small), frame(1520, None, small), frame(1540, 700.0, small)]
        quality = self.summary(events)
        # 16 + 16 + 468 on the large size; 16 + 84 (the unpresented frame ends no interval) on the small one.
        self.assertEqual(quality['presenting_ms_by_size'], {'2560x1600': 500.0, '1920x1200': 100.0})
        self.assertEqual(quality['size_timeline'], [{'at_ms': 1000, 'size': '2560x1600'},
                                                    {'at_ms': 1500, 'size': '1920x1200'}])
        self.assertEqual(quality['frames_span_ms'], {'first': 1000, 'last': 1540})

    def test_a_gap_between_attempts_is_no_presenting_time(self):
        events = [frame(1000, 100.0, (2560, 1600), attempt=1), frame(9000, 8100.0, (2560, 1600), attempt=2),
                  frame(9016, 8116.0, (2560, 1600), attempt=2)]
        self.assertEqual(self.summary(events)['presenting_ms_by_size'], {'2560x1600': 16.0})

    def test_attempts_are_counted_by_how_they_ended_and_when_they_started(self):
        events = [journal_line('attempt', 100, attempt=1, phase='offered'),
                  journal_line('attempt', 400, attempt=1, phase='ended', reason='loss_storm'),
                  journal_line('attempt', 700, attempt=1, phase='retry', reason='loss_storm', retry_ms=300),
                  journal_line('attempt', 1000, attempt=2, phase='offered'),
                  journal_line('attempt', 3000, attempt=2, phase='ended', reason='no_video'),
                  journal_line('attempt', 3600, attempt=3, phase='offered'),
                  journal_line('attempt', 9000, attempt=3, phase='ended', reason='user_stopped')]
        quality = self.summary(events)
        self.assertEqual(quality['attempt_ends'], {'loss_storm': 1, 'no_video': 1, 'user_stopped': 1})
        self.assertEqual(quality['attempt_starts_ms'], [100, 1000, 3600])

    def test_a_change_is_dated_by_the_hosts_age_and_a_repeated_state_is_one_change(self):
        events = [quality_state(5000, 'none', 'none', 0),
                  quality_state(12000, 'size_down', 'bandwidth', 400, capture=(1920, 1200)),
                  quality_state(12300, 'size_down', 'bandwidth', 700, capture=(1920, 1200)),
                  quality_state(30000, 'size_up', 'recovered', 100),
                  quality_state(31000, 'size_up', 'recovered', 1100)]
        quality = self.summary(events)
        self.assertEqual(quality['records'], 5)
        self.assertEqual([(c['change'], c['reason'], round(c['at_ms'])) for c in quality['changes']],
                         [('size_down', 'bandwidth', 11600), ('size_up', 'recovered', 29900)])

    def test_the_same_change_twice_in_a_row_is_two_changes_when_they_are_apart(self):
        events = [quality_state(12000, 'size_down', 'bandwidth', 0), quality_state(20000, 'size_down', 'bandwidth', 0)]
        self.assertEqual([round(c['at_ms']) for c in self.summary(events)['changes']], [12000, 20000])

    def test_a_journal_without_quality_records_says_so(self):
        quality = self.summary([frame(1000, 100.0, (2560, 1600))])
        self.assertEqual((quality['records'], quality['changes'], quality['attempt_ends']), (0, [], {}))


# The challenge scripts/audio_challenge.test.mjs makes of its entropy, as the script writes it.
CHALLENGE = {'schema_version': 1, 'sample_rate': 48000, 'channels': 2, 'amplitude': 0.025, 'tone_ms': 650,
             'gap_ms': 150, 'lead_ms': 300, 'tail_ms': 300,
             'steps': [{'left_hz': 659, 'right_hz': 1747}, {'left_hz': 2539, 'right_hz': 997},
                       {'left_hz': 1451, 'right_hz': 2801}, {'left_hz': 1999, 'right_hz': 1213},
                       {'left_hz': 823, 'right_hz': 2251}, {'left_hz': 3163, 'right_hz': 523}]}


def with_step(index, **changes):
    steps = [dict(step) for step in CHALLENGE['steps']]
    steps[index].update(changes)
    return {**CHALLENGE, 'steps': steps}


class AudioChallengeRequest(unittest.TestCase):
    def test_the_request_arms_the_audio_probe_with_the_six_steps_and_nothing_else_of_the_challenge(self):
        request = bench.build_audio_probe_request(RUN, 1_000_000, 150, CHALLENGE)
        self.assertEqual(request['schema_version'], 1)
        self.assertEqual((request['run_id'], request['expires_at_ms']), (RUN, 1_150_000))
        self.assertEqual(request['steps'], CHALLENGE['steps'])
        # The viewer reads exactly these keys, and no more than 1024 bytes.
        self.assertEqual(sorted(request), ['expires_at_ms', 'run_id', 'schema_version', 'steps'])
        self.assertLess(len(json.dumps(request)), 1024)
        self.assertEqual(bench.AUDIO_PROBE_REQUEST, 'audio-probe-request.json')

    def test_a_challenge_the_viewer_would_not_listen_for_is_refused_before_a_request_is_made(self):
        cases = {'another amplitude': {**CHALLENGE, 'amplitude': 0.05},
                 'another tone length': {**CHALLENGE, 'tone_ms': 700},
                 'another rate': {**CHALLENGE, 'sample_rate': 44100},
                 'mono': {**CHALLENGE, 'channels': 1},
                 'another schema': {**CHALLENGE, 'schema_version': 2},
                 'five steps': {**CHALLENGE, 'steps': CHALLENGE['steps'][:5]},
                 'a repeated frequency': with_step(1, left_hz=659),
                 'two frequencies 99 Hz apart': with_step(3, right_hz=1096),
                 'below the range': with_step(0, left_hz=399),
                 'above the range': with_step(0, left_hz=3501),
                 'a fraction of a hertz': with_step(0, left_hz=659.5)}
        for what, challenge in cases.items():
            with self.subTest(what), self.assertRaises(ValueError):
                bench.build_audio_probe_request(RUN, 1_000_000, 150, challenge)
        edge = bench.build_audio_probe_request(RUN, 1_000_000, 150, with_step(3, right_hz=1097))
        self.assertEqual(edge['steps'][3]['right_hz'], 1097)

    @unittest.skipUnless(__import__('shutil').which('node'), 'node is not installed')
    def test_the_script_stages_a_challenge_the_request_takes_and_a_wav_of_its_length(self):
        with tempfile.TemporaryDirectory() as directory:
            os.chmod(directory, 0o700)
            challenge, wav = bench.stage_challenge(Path(directory))
            self.assertEqual(sorted(os.listdir(directory)), ['audio-challenge.json', 'audio-challenge.wav'])
        bench.build_audio_probe_request(RUN, 1_000_000, 150, challenge)
        # 44 header bytes and 5.25 s of 16-bit stereo at 48 kHz.
        self.assertEqual(len(wav), 44 + 252_000 * 4)


class AudioRefusals(unittest.TestCase):
    def test_the_challenge_replaces_trials_and_a_sustained_run(self):
        self.assertIsNone(bench.audio_refusal(native_args()))
        self.assertIsNone(bench.audio_refusal(native_args(audio_challenge=False)))
        self.assertIsNone(bench.audio_refusal(native_args(audio_challenge=True)))
        self.assertIn('--sustain', bench.audio_refusal(native_args(audio_challenge=True, sustain=600)))

    def test_the_host_cli_is_a_plain_path_in_the_hosts_home(self):
        for value in ('.local/bin/rdx', 'bin/rdx'):
            self.assertEqual(bench.check_host_cli(value), value)
        for value in ('/usr/local/bin/rdx', '../rdx', 'rdx; reboot', ''):
            with self.subTest(value), self.assertRaises(SystemExit):
                bench.check_host_cli(value)


HOST_SAYS = {'on': "The running host shares this computer's sound with the viewers that ask for it.",
             'off': 'The running host shares no sound.'}
SHOWN = 'Sound sharing is saved as {0}. {1}\n'
SAVED = ("Saved: a host that goes by this setting shares {}.\nWho may join is unchanged: this setting only decides "
         "whether sound is shared.\n")
CONFIRMS = {'on': 'The running host reads this setting once a second, and its report now says it shares sound.',
            'off': 'The running host reads this setting once a second, and its report now says it shares no sound.'}


class FakeHostCli:
    """The host's `rdx host audio`, as the commands the bench sends reach it."""

    def __init__(self, saved='on', *, confirms=True, shown=None, fails_on=None, says=None):
        self.saved, self.confirms, self.shown, self.fails_on, self.says = saved, confirms, shown, fails_on, says
        self.commands, self.timeouts = [], []

    def __call__(self, host, command, **options):
        self.commands.append(command)
        self.timeouts.append(options.get('timeout'))
        word = command.rsplit(' ', 1)[-1]
        if self.fails_on and word == self.fails_on:
            raise RuntimeError('remote command failed (1): disk full')
        if word == 'audio':
            return self.shown if self.shown is not None else SHOWN.format(self.saved, self.says or HOST_SAYS[self.saved])
        self.saved, self.says = word, None
        sentence = 'shares this computer\'s sound with the viewers that ask for it' if word == 'on' else 'shares no sound'
        text = SAVED.format(sentence)
        return text + (CONFIRMS[word] if self.confirms else 'The running host has not confirmed the change.')


class HostAudioSetting(unittest.TestCase):
    def audio(self, wanted, cli=None, **kwargs):
        cli = cli or FakeHostCli(**kwargs)
        said = []
        return bench.HostAudio('build', '.local/bin/rdx', wanted, remote=cli, say=said.append), cli, said

    def test_the_saved_setting_is_the_commands_first_sentence_and_anything_else_is_unknown(self):
        self.assertEqual(bench.parse_host_audio(SHOWN.format('on', HOST_SAYS['on'])), 'on')
        self.assertEqual(bench.parse_host_audio(SHOWN.format('off', HOST_SAYS['off'])), 'off')
        for text in ('The saved sound sharing setting cannot be read, which a host takes for off.',
                     'Windows hosts share no sound.', 'Sound sharing is saved as maybe.', ''):
            self.assertIsNone(bench.parse_host_audio(text), text)

    def test_what_a_host_does_is_its_own_sentence_and_never_the_saved_setting(self):
        for saved, says, running in (('on', HOST_SAYS['on'], 'on'), ('off', HOST_SAYS['off'], 'off'),
                                     ('on', HOST_SAYS['off'], 'off'), ('off', HOST_SAYS['on'], 'on'),
                                     ('on', 'The running host does not follow this setting.', None),
                                     ('on', 'The host running now is an older RDX and does not follow this setting.', None),
                                     ('on', "This computer's running host could not be checked.", None),
                                     ('on', '', None)):
            with self.subTest(saved=saved, says=says):
                text = SHOWN.format(saved, says)
                self.assertEqual(bench.parse_host_audio(text), saved)
                self.assertEqual(bench.parse_running_audio(text), running)
        # A save that was only confirmed in passing is not the host's word about what it does now.
        self.assertIsNone(bench.parse_running_audio('Saved: a host that goes by this setting shares no sound.'))

    def test_a_run_is_recorded_under_what_the_running_host_says_not_what_is_saved(self):
        for says, expected in ((None, 'on'), (HOST_SAYS['off'], 'off'), ('The running host does not follow this setting.', None)):
            with self.subTest(says=says):
                audio, _, _ = self.audio(None, saved='on', says=says)
                with audio:
                    pass
                self.assertEqual((audio.setting, audio.record['before']), (expected, 'on'))

    def test_a_setting_asked_for_that_is_already_saved_needs_the_hosts_own_word_for_it(self):
        audio, cli, _ = self.audio('on', saved='on', says='The running host does not follow this setting.')
        with self.assertRaisesRegex(RuntimeError, 'not followed|has not followed'):
            audio.__enter__()
        self.assertEqual(len(cli.commands), 1, 'nothing was saved or restored')
        audio, cli, _ = self.audio('off', saved='off', says=HOST_SAYS['on'])
        with self.assertRaises(RuntimeError):
            audio.__enter__()
        audio, _, _ = self.audio('off', saved='off')
        with audio:
            self.assertEqual(audio.setting, 'off')

    def test_after_a_change_the_run_is_recorded_under_the_hosts_confirmation(self):
        audio, _, _ = self.audio('off', saved='on')
        with audio:
            self.assertEqual(audio.setting, 'off')

    def test_a_change_is_confirmed_only_by_the_running_hosts_own_word_for_what_was_asked(self):
        self.assertTrue(bench.host_audio_confirmed(SAVED.format('x') + CONFIRMS['on'], 'on'))
        self.assertTrue(bench.host_audio_confirmed(SAVED.format('x') + CONFIRMS['off'], 'off'))
        self.assertFalse(bench.host_audio_confirmed(SAVED.format('x') + CONFIRMS['on'], 'off'))
        self.assertFalse(bench.host_audio_confirmed(SAVED.format('x') + CONFIRMS['off'], 'on'))
        self.assertFalse(bench.host_audio_confirmed(SAVED.format('x'), 'on'), 'a save with no host heard from')
        self.assertFalse(bench.host_audio_confirmed(
            SAVED.format('x') + 'The running host has not confirmed the change. Run rdx host audio to check.', 'on'))

    def test_the_setting_asked_for_holds_during_the_run_and_the_previous_one_is_back_after_it(self):
        audio, cli, said = self.audio('off', saved='on')
        with audio as setting:
            self.assertEqual(cli.saved, 'off')
            self.assertEqual((setting.setting, setting.record['before']), ('off', 'on'))
        self.assertEqual(cli.saved, 'on')
        self.assertEqual(cli.commands, ['$HOME/.local/bin/rdx host audio', '$HOME/.local/bin/rdx host audio off',
                                        '$HOME/.local/bin/rdx host audio on'])
        self.assertEqual(audio.record, {'setting': 'off', 'asked': 'off', 'before': 'on', 'restored': True})
        self.assertEqual(said, [])

    def test_a_setting_already_in_place_is_neither_saved_nor_put_back(self):
        audio, cli, _ = self.audio('on', saved='on')
        with audio:
            pass
        self.assertEqual(cli.commands, ['$HOME/.local/bin/rdx host audio'])
        self.assertEqual(audio.record, {'setting': 'on', 'asked': 'on', 'before': 'on', 'restored': None})

    def test_without_a_request_the_setting_is_read_and_recorded_and_never_written(self):
        audio, cli, _ = self.audio(None, saved='off')
        with audio:
            pass
        self.assertEqual(cli.commands, ['$HOME/.local/bin/rdx host audio'])
        self.assertEqual(audio.setting, 'off')
        self.assertEqual(audio.record, {'setting': 'off', 'asked': None, 'before': 'off', 'restored': None})

    def test_a_setting_that_cannot_be_read_is_recorded_as_unknown_and_a_request_for_one_is_refused(self):
        audio, cli, _ = self.audio(None, shown='The saved sound sharing setting cannot be read.')
        with audio:
            pass
        self.assertIsNone(audio.setting)
        asking, cli, _ = self.audio('off', shown='Windows hosts share no sound.')
        with self.assertRaisesRegex(RuntimeError, 'could not be read'):
            asking.__enter__()
        self.assertEqual(len(cli.commands), 1, 'nothing was saved over a setting that could not be read')

    def test_a_host_that_cannot_be_reached_for_the_reading_is_unknown_unless_a_change_was_asked_for(self):
        audio, _, _ = self.audio(None, fails_on='audio')
        with audio:
            pass
        self.assertIsNone(audio.setting)
        asking, _, _ = self.audio('on', fails_on='audio')
        with self.assertRaises(RuntimeError):
            asking.__enter__()

    def test_the_previous_setting_is_back_whatever_ends_the_run(self):
        for failure in (RuntimeError('join failed'), KeyboardInterrupt(), SystemExit(143)):
            with self.subTest(type(failure).__name__):
                audio, cli, _ = self.audio('off', saved='on')
                with self.assertRaises(type(failure)), audio:
                    raise failure
                self.assertEqual(cli.saved, 'on')
                self.assertTrue(audio.record['restored'])

    def test_a_host_that_does_not_confirm_ends_the_run_before_it_starts_and_the_setting_goes_back(self):
        audio, cli, _ = self.audio('off', saved='on', confirms=False)
        with self.assertRaisesRegex(RuntimeError, 'did not confirm'):
            audio.__enter__()
        self.assertEqual(cli.saved, 'on')
        self.assertTrue(audio.record['restored'])

    def test_a_setting_that_cannot_be_put_back_is_said_with_the_command_that_does_and_hides_nothing(self):
        audio, cli, said = self.audio('off', saved='on', fails_on='on')
        with self.assertRaisesRegex(RuntimeError, 'the run failed'), audio:
            raise RuntimeError('the run failed')
        self.assertEqual(cli.saved, 'off')
        self.assertFalse(audio.record['restored'])
        self.assertEqual(len(said), 1)
        self.assertIn('rdx host audio on', said[0])
        self.assertIn('disk full', said[0])

    def test_every_command_to_the_host_is_bounded(self):
        audio, cli, _ = self.audio('off', saved='on')
        with audio:
            pass
        self.assertTrue(all(timeout and timeout <= 60 for timeout in cli.timeouts), cli.timeouts)


class FakeProcess:
    def __init__(self, pid_line='4242\n', exits=True):
        self.stdout = io.StringIO(pid_line)
        self.exits, self.terminated, self.waited = exits, False, []
        self.returncode = None

    def poll(self):
        return self.returncode

    def wait(self, timeout=None):
        self.waited.append(timeout)
        if self.returncode is None and self.exits:
            self.returncode = 0
        if self.returncode is None:
            raise subprocess.TimeoutExpired('ssh', timeout)
        return self.returncode

    def terminate(self):
        self.terminated = True
        self.returncode = -15


class HostPlaybackOwnership(unittest.TestCase):
    PATH = '$HOME/rdx-build/latency.noindex/audio-challenge-abc.wav'

    def playback(self, process=None, commands=None):
        process = process or FakeProcess()
        launched = []

        def popen(argv, **options):
            launched.append(argv)
            return process

        remote_commands = [] if commands is None else commands
        playback = bench.HostPlayback('build', self.PATH, 8, popen=popen,
                                      remote=lambda host, command, **options: remote_commands.append(command) or '')
        return playback, process, launched, remote_commands

    def test_afplay_is_started_in_place_of_the_hosts_shell_so_its_pid_is_known_and_its_own(self):
        playback, _, launched, _ = self.playback()
        playback.start()
        self.assertEqual(playback.pid, 4242)
        argv = launched[0]
        self.assertEqual(argv[0], 'ssh')
        self.assertEqual(argv[-2], 'build')
        self.assertEqual(argv[-1], f'echo $$; exec /usr/bin/afplay -v 1 -t 8 "{self.PATH}"')

    def test_a_host_that_prints_no_pid_started_nothing(self):
        playback, *_ = self.playback(FakeProcess(pid_line='permission denied\n'))
        with self.assertRaisesRegex(RuntimeError, 'afplay'):
            playback.start()

    def test_stopping_a_finished_playback_signals_nothing(self):
        playback, process, _, commands = self.playback()
        playback.start()
        playback.wait(20)
        playback.stop()
        self.assertEqual(commands, [])
        self.assertFalse(process.terminated)

    def test_stopping_a_running_playback_signals_its_pid_only_while_the_pid_is_still_afplay_of_this_file(self):
        process = FakeProcess(exits=False)
        playback, _, _, commands = self.playback(process)
        playback.start()
        process.exits = True
        playback.stop()
        (command,) = commands
        self.assertEqual(command, f'ps -ww -p 4242 -o command= | grep -F -e "{self.PATH}" >/dev/null && kill 4242')

    def test_a_connection_that_outlives_the_signal_is_closed_by_the_bench_itself(self):
        process = FakeProcess(exits=False)
        playback, *_ = self.playback(process)
        playback.start()
        playback.stop()
        self.assertTrue(process.terminated)

    def test_stopping_or_waiting_for_a_playback_that_never_started_does_nothing(self):
        playback, _, _, commands = self.playback()
        playback.wait(20)
        playback.stop()
        self.assertEqual(commands, [])


def probe_record(sequence, kind, **fields):
    return json.dumps({'schema_version': 1, 'run_id': RUN, 'sequence': sequence, 'kind': kind, **fields})


def journal_text(*records):
    return '\n'.join(probe_record(index + 1, kind, **fields) for index, (kind, fields) in enumerate(records)) + '\n'


DONE = {'state': 'detected', 'audio_state': 'playing', 'matched_steps': 6, 'analyzed_windows': 104, 'resets': 0,
        'min_purity_milli': 906, 'min_channel_ratio_milli': 10_594_782, 'overruns': 0}


class ScriptedViewer:
    def __init__(self, ended=None):
        self.pumped, self.ended = 0, ended

    def pump(self):
        self.pumped += 1

    def ended_early(self):
        return self.ended


class ScriptedPlayback:
    def __init__(self):
        self.calls = []

    def start(self):
        self.calls.append('start')


class Ticker:
    """A clock that moves a second each time the loop sleeps."""

    def __init__(self):
        self.now = 0.0

    def clock(self):
        return self.now

    def sleep(self, seconds):
        self.now += 1.0


class CollectAudio(unittest.TestCase):
    def collect(self, journals, viewer=None, playback=None):
        feed, ticker = iter(journals), Ticker()
        last = ['']

        def read():
            last[0] = next(feed, last[0])
            return last[0]

        playback = playback or ScriptedPlayback()
        parsed = bench.collect_audio(read, RUN, viewer or ScriptedViewer(), playback, clock=ticker.clock, sleep=ticker.sleep)
        return parsed, playback

    def test_the_host_plays_once_the_probe_says_it_is_armed_and_the_run_ends_with_its_done_record(self):
        started = ('journal_started', {})
        armed = ('armed', {'audio_state': 'idle'})
        parsed, playback = self.collect([journal_text(started), journal_text(started, armed),
                                         journal_text(started, armed, ('done', DONE))])
        self.assertEqual(playback.calls, ['start'])
        self.assertEqual(bench.audio_probe_outcome(parsed['events'])['done']['state'], 'detected')

    def test_nothing_is_played_before_the_probe_is_armed(self):
        playback = ScriptedPlayback()
        with self.assertRaises(RuntimeError):
            self.collect([journal_text(('journal_started', {}))], playback=playback)
        self.assertEqual(playback.calls, [])

    def test_a_probe_that_ends_without_arming_plays_nothing_and_says_why(self):
        done = {**DONE, 'state': 'unavailable', 'matched_steps': 0}
        parsed, playback = self.collect([journal_text(('journal_started', {}), ('done', done))])
        self.assertEqual(playback.calls, [])
        self.assertEqual(bench.audio_probe_outcome(parsed['events']), {'armed': False, 'done': done})

    def test_a_viewer_that_never_armed_the_probe_is_said_not_to_have(self):
        with self.assertRaisesRegex(RuntimeError, 'did not arm the audio probe'):
            self.collect([''])

    def test_a_viewer_that_ends_early_ends_the_wait_with_its_own_words(self):
        with self.assertRaisesRegex(RuntimeError, 'app exited'):
            self.collect([''], viewer=ScriptedViewer(ended='app exited with 1'))

    def test_a_probe_that_never_finishes_after_the_host_played_is_said_not_to_have(self):
        armed = journal_text(('journal_started', {}), ('armed', {'audio_state': 'idle'}))
        playback = ScriptedPlayback()
        with self.assertRaisesRegex(RuntimeError, 'did not finish'):
            self.collect([armed], playback=playback)
        self.assertEqual(playback.calls, ['start'])


class AudioSummary(unittest.TestCase):
    def stats(self, playout_us, error_us=1500, **changes):
        fields = {'packets': 500, 'lost': 2, 'recovered': 2, 'late': 0, 'concealed_ms': 0, 'underruns': 0, 'slips': 1,
                  'target_us': 30_000, 'current_us': 28_000, 'playout_us': playout_us, 'playout_error_us': error_us,
                  'offset_us': 45_000, 'bitrate_bps': 300_000, 'point': 'full'}
        return {'kind': 'audio_stats', **{**fields, **changes}}

    def events(self):
        return [{'kind': 'audio', 'state': 'no_output'}, {'kind': 'audio', 'state': 'idle'},
                {'kind': 'audio', 'state': 'playing'}, {'kind': 'audio', 'state': 'playing'},
                self.stats(None, None, packets=10), self.stats(40_000, 1_000, packets=100),
                self.stats(50_000, 2_000, packets=200), self.stats(60_000, 1_500, packets=300, underruns=1),
                self.stats(70_000, 3_000, packets=400, concealed_ms=20)]

    def test_capture_to_playout_is_the_distribution_of_the_records_that_measured_it(self):
        summary = bench.audio_summary(self.events())
        playout = summary['capture_to_playout_ms']
        self.assertEqual((playout['n'], playout['min'], playout['p50'], playout['max']), (4, 40.0, 55.0, 70.0))
        self.assertEqual(summary['clock_error_ms_max'], 3.0)

    def test_counts_are_the_last_records_and_states_are_the_order_without_repeats(self):
        summary = bench.audio_summary(self.events())
        self.assertEqual(summary['states'], ['no_output', 'idle', 'playing'])
        last = summary['last']
        self.assertEqual((last['packets'], last['underruns'], last['concealed_ms'], last['lost']), (400, 0, 20, 2))
        self.assertEqual(summary['target_ms']['p50'], 30.0)
        self.assertEqual(summary['audio_minus_video_ms']['p50'], 45.0)

    def test_a_journal_with_no_sound_has_no_audio_summary(self):
        self.assertIsNone(bench.audio_summary([{'kind': 'stats', 'rtt_us': 1}]))

    def test_records_that_never_measured_capture_to_playout_say_so(self):
        summary = bench.audio_summary([self.stats(None, None)])
        self.assertIsNone(summary['capture_to_playout_ms'])
        self.assertIsNone(summary['clock_error_ms_max'])

    def test_the_output_says_what_capture_to_playout_includes_and_that_nothing_proves_the_speaker(self):
        text = bench.render_audio('lan', {'probe': {'armed': True, 'done': DONE}, 'audio': bench.audio_summary(self.events())})
        self.assertIn('audio capture to playout: p50 55.0', text)
        self.assertIn('includes the output device\'s and stream\'s reported latency', text)
        self.assertIn('no loopback proof', text)
        self.assertIn('detected', text)
        self.assertIn('6 of 6', text)

    def test_a_run_that_heard_nothing_says_how_the_probe_ended(self):
        done = {**DONE, 'state': 'expired', 'matched_steps': 2}
        text = bench.render_audio('lan', {'probe': {'armed': True, 'done': done}, 'audio': None})
        self.assertIn('expired', text)
        self.assertIn('2 of 6', text)
        self.assertIn('no sound', text)

    def test_a_sustained_runs_summary_carries_the_same_sound_numbers(self):
        events = [{'kind': 'frame', 'frame_id': 1, 'presented_ms': 10.0}] + self.events()
        summary = bench.sustain_summary(events, {})
        self.assertEqual(summary['audio']['capture_to_playout_ms']['n'], 4)
        self.assertIn('audio capture to playout', bench.render_sustain('lan', summary))
        self.assertNotIn('audio', bench.render_sustain('lan', bench.sustain_summary(events[:1], {})))


class AudioRun(unittest.TestCase):
    def test_an_audio_challenge_run_replaces_the_trials_of_a_run(self):
        calls = []
        run_args = native_args(audio_challenge=True, trials=100, wait_seconds=1200)
        with contextlib.ExitStack() as stack:
            patch = lambda *target, **kw: stack.enter_context(mock.patch.object(*target, **kw))  # noqa: E731
            patch(bench, 'check_args', return_value=('runtime', 'build'))
            patch(bench, 'wait_for_idle_viewer')
            patch(bench, 'measure', side_effect=lambda *a: calls.append('measure') or (0, {}, None))
            patch(bench, 'measure_audio', side_effect=lambda *a: calls.append('audio') or (0, {}, None))
            bench.run_once(run_args, ['suite-lock'])
        self.assertEqual(calls, ['audio'])

    def test_the_setting_is_recorded_in_the_report_under_a_name_the_compare_reads(self):
        audio = bench.HostAudio('build', '.local/bin/rdx', 'off', remote=FakeHostCli(saved='on'), say=lambda text: None)
        with audio:
            self.assertEqual(bench.host_audio_fields(audio), {'host_audio': 'off', 'host_audio_run': audio.record})

    def test_the_report_on_disk_says_whether_the_setting_was_put_back(self):
        # A run writes its report while the setting is still changed; the restore comes after, and is what the
        # report's `restored` must say.
        kinds = ((bench.measure, 'measure_trials', ('build', 30.0)), (bench.measure_sustain, 'sustain_run', ('build',)),
                 (bench.measure_audio, 'audio_run', ('build',)))
        for measure, inner, positional in kinds:
            for fails_on, restored in ((None, True), ('on', False)):
                with self.subTest(inner, fails_on=fails_on), tempfile.TemporaryDirectory() as scratch:
                    path = Path(scratch) / 'report.json'

                    def run(*arguments, path=path):
                        report = {'label': 'lan', **bench.host_audio_fields(arguments[-1])}
                        path.write_text(json.dumps(report) + '\n')
                        return 0, report, path

                    cli = FakeHostCli(saved='on', fails_on=fails_on)
                    args = native_args(host_audio='off', host_cli='.local/bin/rdx')
                    with mock.patch.object(bench, 'ssh', cli), mock.patch.object(bench, inner, side_effect=run), \
                            contextlib.redirect_stderr(io.StringIO()):
                        _, report, written = measure(args, 'runtime', *positional, {'broken': []})
                    self.assertEqual(cli.commands[-1], '$HOME/.local/bin/rdx host audio on')
                    self.assertEqual(json.loads(written.read_text())['host_audio_run']['restored'], restored)
                    self.assertEqual(report['host_audio_run']['restored'], restored)


class TimedOutHost(unittest.TestCase):
    """A host that stops answering mid-run: the run still closes what it opened on this Mac, removes its requests and
    journals, and writes its report."""

    def test_a_playback_that_cannot_be_signalled_in_time_still_ends_its_connection(self):
        process = FakeProcess(exits=False)

        def silent(host, command, **options):
            raise subprocess.TimeoutExpired('ssh', 30)

        playback = bench.HostPlayback('build', HostPlaybackOwnership.PATH, 8, popen=lambda argv, **o: process, remote=silent)
        playback.start()
        playback.stop()
        self.assertTrue(process.terminated)

    def test_the_local_clean_up_comes_first_and_a_silent_host_cannot_stop_it_or_the_report(self):
        events = []
        with tempfile.TemporaryDirectory() as scratch:
            runtime, out = Path(scratch) / 'runtime', Path(scratch) / 'out'
            runtime.mkdir()

            def ssh(host, command, **options):
                if command.startswith('nohup caffeinate'):
                    return 'not a pid\n'
                if 'ps -ww' in command or 'rm -f' in command:
                    events.append('remote')
                    requests = [(runtime / name).exists() for name in (bench.AUDIO_PROBE_REQUEST, bench.SUSTAIN_REQUEST)]
                    self.assertEqual(requests, [False, False], 'the requests are removed before the host is asked')
                    raise subprocess.TimeoutExpired('ssh', 30)
                return ''

            class Viewer:
                exit = 0

                def pump(self):
                    pass

                def interrupt(self):
                    events.append('viewer closed')

                def text(self):
                    return ''

            def collect(read, run_id, viewer, playback):
                playback.process, playback.pid = FakeProcess(exits=False), 4242
                (runtime / f'audio-probe-{RUN}.jsonl').write_text('{"schema_version": 1, "run_id": "ab')
                raise RuntimeError('the host went quiet')

            args = native_args(audio_challenge=True, label='lan', remote_dir='rdx-build/latency.noindex',
                               out_dir=str(out), window=None)
            audio = bench.HostAudio('build', '.local/bin/rdx', None, remote=FakeHostCli(), say=lambda text: None)
            with contextlib.ExitStack() as stack:
                patch = lambda *target, **kw: stack.enter_context(mock.patch.object(*target, **kw))  # noqa: E731
                patch(bench, 'ssh', side_effect=ssh)
                patch(bench, 'ssh_text', return_value='Darwin arm64')
                patch(bench.secrets, 'token_hex', return_value=RUN)
                patch(bench, 'stage_challenge', return_value=(CHALLENGE, b'wav'))
                patch(bench, 'viewer_pids', return_value=set())
                patch(bench, 'collect_audio', side_effect=collect)
                patch(bench, 'close_viewers', side_effect=lambda pids, kind=None: events.append('viewers closed') or ([], []))
                patch(bench.ViewerKind, 'start', side_effect=lambda a: Viewer())
                patch(bench.ViewerKind, 'versions', return_value={'viewer_version': 'x'})
                with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                    code, report, path = bench.audio_run(args, runtime, 'build', {'broken': []}, audio)
            self.assertEqual(code, 1)
            self.assertEqual(report['error'], 'the host went quiet')
            self.assertEqual(report['probe_closed'], None, 'a journal cut off mid-line is not read, and costs no report')
            self.assertTrue(path.is_file(), 'the report is written')
            self.assertEqual(sorted(os.listdir(runtime)), [], 'requests and journals are gone')
            self.assertEqual(events, ['viewer closed', 'viewers closed', 'remote', 'remote'])
            self.assertEqual(json.loads(path.read_text())['summary']['probe'], {'armed': False, 'done': None})


class SshPrivacyAndCleanup(unittest.TestCase):
    def test_ssh_stderr_redacts_hostnames_user_at_host_and_ipv4_ipv6_before_raising(self):
        ula_v6 = ':'.join(('fd12', '3456', '789a', '', '1'))
        user_home = '/' + 'Users' + '/' + 'sampleuser/.ssh/known_hosts'
        user_at_ip = '@'.join(('operator', '198.51.100.7'))
        samples = [
            ('my-secret-mac', b'ssh: connect to host my-secret-mac.example.test port 22: Operation timed out\n',
             ('my-secret-mac', 'example.test')),
            ('build', f'{user_at_ip}: Permission denied (publickey).\n'.encode(), ('operator', '198.51.100.7')),
            ('build', b'ssh: connect to host [2001:db8::42] port 22: No route to host\n', ('2001:db8::42',)),
            ('build', f'Connection closed by {ula_v6} port 22\n'.encode(), (ula_v6,)),
            ('build', f"Warning: Permanently added 'lab-box.local,192.0.2.9' (ED25519) to {user_home}.\n".encode(),
             ('lab-box.local', '192.0.2.9', 'sampleuser')),
        ]
        for host, stderr, forbidden in samples:
            completed = subprocess.CompletedProcess(['ssh'], 255, stdout=b'', stderr=stderr)
            with mock.patch.object(bench.subprocess, 'run', return_value=completed):
                with self.assertRaises(RuntimeError) as raised:
                    bench.ssh(host, 'true')
            message = str(raised.exception)
            for secret in forbidden:
                self.assertNotIn(secret, message, (host, message))
        # Timestamps and benign filenames are preserved.
        self.assertIn('12:34:56', bench.redact_ssh_text('failed at 12:34:56 reading responder.m'))
        self.assertIn('responder.m', bench.redact_ssh_text('failed at 12:34:56 reading responder.m'))

    def test_audio_run_redacts_ssh_error_before_saving_report_json(self):
        with tempfile.TemporaryDirectory() as scratch:
            runtime, out = Path(scratch) / 'runtime', Path(scratch) / 'out'
            runtime.mkdir()
            secret_host = 'secret-audio-host.example.test'

            def fail_ssh(host, command, **kwargs):
                if 'mkdir' in command:
                    raise subprocess.TimeoutExpired(['ssh', host, command], 30)
                return ''

            args = native_args(audio_challenge=True, label='lan', remote_dir='rdx-build/latency.noindex',
                               out_dir=str(out), window=None)
            audio = bench.HostAudio(secret_host, '.local/bin/rdx', None, remote=FakeHostCli(), say=lambda t: None)
            with contextlib.ExitStack() as stack:
                patch = lambda *t, **k: stack.enter_context(mock.patch.object(*t, **k))  # noqa: E731
                patch(bench, 'ssh', side_effect=fail_ssh)
                patch(bench, 'ssh_text', return_value='Darwin arm64')
                patch(bench.secrets, 'token_hex', return_value=RUN)
                patch(bench, 'stage_challenge', return_value=(CHALLENGE, b'wav'))
                patch(bench, 'viewer_pids', return_value=set())
                patch(bench.ViewerKind, 'versions', return_value={'viewer_version': 'x'})
                with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                    code, report, path = bench.audio_run(args, runtime, secret_host, {'broken': []}, audio)
            self.assertEqual(code, 1)
            saved = path.read_text()
            self.assertNotIn(secret_host, saved)
            self.assertNotIn(secret_host, report['error'])

    def test_measure_trials_and_sustain_clean_up_remote_processes_and_request_on_setup_failure(self):
        for fn, req_name, call_args in (
            (bench.measure_trials, bench.REQUEST, (30.0, {'broken': []})),
            (bench.sustain_run, bench.SUSTAIN_REQUEST, ({'broken': []},)),
        ):
            with self.subTest(fn.__name__), tempfile.TemporaryDirectory() as scratch:
                runtime, out = Path(scratch) / 'runtime', Path(scratch) / 'out'
                runtime.mkdir()
                ssh_cmds = []

                def fake_ssh(host, command, **kwargs):
                    ssh_cmds.append(command)
                    if command.startswith('nohup caffeinate'):
                        return '7777\n'
                    return ''

                args = native_args(label='lan', remote_dir='rdx-build/latency.noindex', out_dir=str(out),
                                   trials=10, input='key', pattern='solid', sustain=30, path_sample=False)
                audio = bench.HostAudio('build', '.local/bin/rdx', None, remote=FakeHostCli(), say=lambda t: None)
                with contextlib.ExitStack() as stack:
                    patch = lambda *t, **k: stack.enter_context(mock.patch.object(*t, **k))  # noqa: E731
                    patch(bench, 'ensure_responder', return_value=('/tmp/app', False))
                    patch(bench, 'ssh', side_effect=fake_ssh)
                    patch(bench, 'start_responder', return_value={'pid': 8888, 'key': 'k', 'active': True})
                    patch(bench, 'viewer_pids', return_value=set())
                    patch(bench, 'host_load', return_value=1.0)
                    patch(bench, 'ssh_text', return_value='Darwin arm64')
                    patch(bench, 'HostSampler', side_effect=RuntimeError('sampler failed to connect'))
                    with self.assertRaisesRegex(RuntimeError, 'sampler failed'):
                        fn(args, runtime, 'build', *call_args, audio)
                self.assertFalse((runtime / req_name).exists(), 'armed request must be removed on setup failure')
                self.assertTrue(any('kill 8888' in cmd and 'kill 7777' in cmd for cmd in ssh_cmds), ssh_cmds)


class IncrementalJournalTail(unittest.TestCase):
    def test_collect_sustain_tails_incrementally_in_o_n_and_ignores_incomplete_trailing_line(self):
        with tempfile.TemporaryDirectory() as scratch:
            journal_path = Path(scratch) / f'session-journal-{RUN}.jsonl'
            records = [
                json.dumps(journal_record(1, 'journal_started')),
                json.dumps(journal_record(2, 'frame', frame_id=1, presented_ms=10.0)),
                json.dumps(journal_record(3, 'frame', frame_id=2, presented_ms=26.0)),
                json.dumps(journal_record(4, 'frame', frame_id=3, presented_ms=42.0)),
                json.dumps(journal_record(5, 'journal_closed', reason='duration')),
            ]
            # Write incrementally across polls, including a mid-write partial JSON line between polls.
            steps = [
                records[0] + '\n' + records[1][:20],
                records[1][20:] + '\n' + records[2] + '\n' + records[3][:15],
                records[3][15:] + '\n' + records[4] + '\n',
            ]
            step_iter = iter(steps)

            class SteppingViewer:
                pid = os.getpid()

                def pump(self):
                    chunk = next(step_iter, None)
                    if chunk is not None:
                        with open(journal_path, 'a', encoding='utf-8') as out:
                            out.write(chunk)

                def ended_early(self):
                    return None

            loads_count = 0
            real_loads = bench.json.loads

            def counting_loads(text, *a, **kw):
                nonlocal loads_count
                loads_count += 1
                return real_loads(text, *a, **kw)

            with mock.patch.object(bench.json, 'loads', side_effect=counting_loads), \
                    mock.patch.object(bench, 'viewer_rss', return_value=50_000):
                parsed, memory = bench.collect_sustain(journal_path, RUN, SteppingViewer(), time.monotonic() + 10)
            self.assertEqual(parsed['closed'], 'duration')
            self.assertEqual(len(parsed['events']), 3)
            # Exactly one json.loads call per record (5 total), never O(N^2) re-parsing.
            self.assertEqual(loads_count, len(records))
            self.assertEqual(memory['start_kb'], 50_000)

    def test_parse_journal_ignore_partial_keeps_complete_records_and_drops_truncated_tail(self):
        complete = '\n'.join([
            json.dumps(journal_record(1, 'journal_started')),
            json.dumps(journal_record(2, 'frame', frame_id=1, presented_ms=10.0)),
        ]) + '\n'
        truncated = complete + '{"schema_version": 1, "run_id": "'
        parsed = bench.parse_journal(truncated, RUN, ignore_partial=True)
        self.assertEqual(len(parsed['events']), 1)
        self.assertIsNone(parsed['closed'])


if __name__ == '__main__':
    unittest.main()
