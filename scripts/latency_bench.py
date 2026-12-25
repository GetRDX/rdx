#!/usr/bin/env python3
"""Input-to-photon latency benchmark: this Mac's RDX app against a macOS development host over SSH.

Builds and launches the latency responder on the host, arms the app's development-only latency probe, starts the RDX
app (apps/macos) by the path of its executable inside the bundle (--viewer-bin
`.../RDX Development.app/Contents/MacOS/RDX Development`), finds its process by that path, then closes exactly the app
it launched and summarizes the run. See docs/latency.md. The retired Electron viewer's arm is gone; latency_compare.py
still reads its reports.
--sustain SECONDS runs no trials: it arms the app's session journal for that long and reports the presented frame
intervals, the frames dropped, the attempts and the viewer's memory, and the session's sound when it had any.
--audio-challenge runs no trials either: it stages scripts/audio_challenge.mjs's tone challenge on the host, arms the
app's audio probe, plays the challenge with an afplay the run owns, and reports whether the probe heard the six
stereo steps in what the device rendered, with the session's capture-to-playout numbers (Direct audio design,
section 11). --host-audio on|off saves the host's sound-sharing setting for the run and puts the previous one back
on every way out; every report records the setting the run measured under, and latency_compare.py refuses runs that
differ in it.
"""
import argparse
import contextlib
import hashlib
import ipaddress
import json
import os
import platform
import re
import secrets
import select
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from datetime import datetime, timezone
from pathlib import Path

import gui_lock
import latency_path
import rdx_runtime

ROOT = Path(__file__).resolve().parent.parent
RESPONDER_SOURCE = ROOT / 'scripts/latency/responder.m'
# The RDX app's executables: a running app holds the owner lock and the pairing store, so a run waits for it too.
APP_PATTERN = 'RDX Development.app/Contents/MacOS'
# Recorded in every native report. The removed step-1 shell also said `viewer: native`; its reports have no marker, and
# latency_compare.py takes a missing one as unknown, so a shell run and an app run never compare without --force.
APP_MARKER = 'rdx-app'
REQUEST = 'latency-probe-request.json'
# The one viewer a run starts; `--viewer native` stays accepted so that commands written for both arms still run.
VIEWERS = ('native',)
# The app's session journal (the standalone Direct session design, "Session journal"): armed for at most
# SUSTAIN_ARM_SECONDS, for a duration of at most SUSTAIN_MAX_SECONDS.
SUSTAIN_REQUEST = 'session-journal-request.json'
# The audio probe's request (crates/rdx-viewer-core/src/request.rs) and the journal it writes beside the session's.
AUDIO_PROBE_REQUEST = 'audio-probe-request.json'
AUDIO_CHALLENGE_SCRIPT = ROOT / 'scripts/audio_challenge.mjs'
# A run's whole time: the join and the sound becoming playable (FIRST_RECORD_SECONDS), the probe's 12 s, the playback.
AUDIO_RUN_SECONDS = 150
AUDIO_PLAY_SECONDS = 8
# The probe gives up this long after it armed (crates/rdx-viewer-core/src/probe/audio.rs, PROOF_DEADLINE).
AUDIO_PROOF_SECONDS = 12
AUDIO_POLL_SECONDS = 0.2
# What a viewer's detector takes of a challenge (scripts/audio_detector.mjs).
AUDIO_CHALLENGE_FIXED = {'schema_version': 1, 'sample_rate': 48000, 'channels': 2, 'amplitude': 0.025, 'tone_ms': 650,
                         'gap_ms': 150, 'lead_ms': 300, 'tail_ms': 300}
AUDIO_STEPS = 6
AUDIO_HZ = (400, 3500)
AUDIO_HZ_APART = 100
# The host's installed CLI, relative to its home, and how long one command to it may take.
HOST_CLI = '.local/bin/rdx'
HOST_COMMAND_SECONDS = 30
HOST_AUDIO_SETTINGS = ('on', 'off')
PID_WAIT_SECONDS = 20
SUSTAIN_ARM_SECONDS = 90
SUSTAIN_MAX_SECONDS = 1800
PATH_CLASSES = ('wired', 'wifi', 'tailscale', 'other')
# Sampled square and activation point, in thousandths of the main display (top-left origin).
REGION = {'x': 500, 'y': 500, 'size': 40}
CLICK = {'x': 350, 'y': 350}
# Move mode alternates between CLICK and this many thousandths to its right (the viewer's MOVE_OFFSET).
MOVE_OFFSET = 5
INPUTS = ('key', 'click', 'move')
GAP_MIN_MS, GAP_MAX_MS, TIMEOUT_MS = 200, 600, 2000
# A full-display change of dense text can take seconds to reach the viewer at a low bandwidth estimate; a trial
# that timed out would drop out of the percentiles and hide exactly the tail this pattern exists to show.
TEXT_TIMEOUT_MS = 5000
# The viewer window a run may ask for, in CSS pixels.
WINDOW_LIMITS = {'width': (480, 3840), 'height': (320, 2160)}
JOIN_EXIT_SECONDS = 20
VIEWER_EXIT_SECONDS = 15
FIRST_RECORD_SECONDS = 90
# The file name of the probe's request, which crates/rdx-viewer-core/src/request.rs compiles in only with the core's
# `development` feature (the session journal's and the audio probe's requests are in the same module). A viewer binary
# that lacks it can never arm any probe.
PROBE_MARKER = b'latency-probe-request.json'
MARKER_SCAN_BLOCK = 1 << 20
LATENCY_METRICS = (
    ('input_to_display', lambda event: timing(event, 'first', 'display_ms')),
    ('input_to_callback', lambda event: timing(event, 'first', 'callback_ms')),
    ('input_to_receive', lambda event: timing(event, 'first', 'receive_ms')),
    ('receive_to_display', lambda event: difference(timing(event, 'first', 'display_ms'), timing(event, 'first', 'receive_ms'))),
    ('frame_processing', lambda event: timing(event, 'first', 'processing_ms')),
    ('settled_display', lambda event: timing(event, 'settled', 'display_ms')),
)
# The native presenter's times for a trial, in ms after t0 on the viewer clock. Only trials whose presented frame was
# matched to the trial's change count; native_gain is how much earlier than Chromium's estimate it presented.
NATIVE_MATCHES = ('luma', 'rtp')
NATIVE_METRICS = (
    ('input_to_native_present', lambda event: native_timing(event, 'present_ms')),
    ('input_to_native_decoded', lambda event: native_timing(event, 'decoded_ms')),
    ('native_receive_to_present', lambda event: difference(native_timing(event, 'present_ms'),
                                                           timing(event, 'first', 'receive_ms'))),
    ('native_gain', lambda event: difference(timing(event, 'first', 'display_ms'), native_timing(event, 'present_ms'))),
)
# Direct media frames (docs/direct.md section 11.5): the frame's timeline in ms after t0 on the viewer clock. Only valid
# trials whose frame was matched by the probe-rect luma count. input_to_dm_glass is the headline of a Direct media run.
DM_MATCHES = ('luma',)
DM_METRICS = (
    ('input_to_dm_glass', lambda event: dm_timing(event, 'glass_ms')),
    ('input_to_dm_present', lambda event: dm_timing(event, 'present_ms')),
    ('input_to_dm_capture', lambda event: dm_timing(event, 'capture_ms')),
    ('dm_capture_to_encoded', lambda event: dm_split(event, 'capture_ms', 'encoded_ms')),
    ('dm_encoded_to_sent_last', lambda event: dm_split(event, 'encoded_ms', 'sent_last_ms')),
    ('dm_sent_last_to_recv_last', lambda event: dm_split(event, 'sent_last_ms', 'recv_last_ms')),
    ('dm_recv_first_to_complete', lambda event: dm_split(event, 'recv_first_ms', 'complete_ms')),
    ('dm_complete_to_decoded', lambda event: dm_split(event, 'complete_ms', 'decoded_ms')),
    ('dm_decoded_to_present', lambda event: dm_split(event, 'decoded_ms', 'present_ms')),
    ('dm_present_to_glass', lambda event: dm_split(event, 'present_ms', 'glass_ms')),
    # Present-path stamps from presenters that log them: the render block started, nextDrawable returned, and the
    # command buffer completed. Runs without them leave these empty.
    ('dm_decoded_to_render', lambda event: dm_split(event, 'decoded_ms', 'render_ms')),
    ('dm_render_to_drawable', lambda event: dm_split(event, 'render_ms', 'drawable_ms')),
    ('dm_drawable_to_gpu_done', lambda event: dm_split(event, 'drawable_ms', 'gpu_done_ms')),
    ('dm_gpu_done_to_present', lambda event: dm_split(event, 'gpu_done_ms', 'present_ms')),
)
# The path a run measured, from the presenter state the probe recorded when it armed, and each path's headline.
# An attached tee also changes Chromium's own path, so an inactive tee still makes a tee run.
PRESENTER_PATHS = {'direct_media': 'direct_media', 'active': 'tee', 'inactive': 'tee'}
HEADLINES = {'chromium': 'input_to_display', 'tee': 'input_to_native_present', 'direct_media': 'input_to_dm_glass'}
RECEIVER_METRICS = ('jitter_buffer_ms', 'jitter_target_ms', 'decode_ms', 'processing_ms', 'assembly_ms',
                    'fps_decoded', 'bitrate_kbps', 'frames_dropped')


def percentile(values, q):
    ordered = sorted(values)
    position = (len(ordered) - 1) * q / 100
    lower = int(position)
    upper = min(lower + 1, len(ordered) - 1)
    return ordered[lower] + (ordered[upper] - ordered[lower]) * (position - lower)


def distribution(values):
    values = [value for value in values if value is not None]
    if not values:
        return None
    return {'n': len(values), 'min': min(values), 'p50': percentile(values, 50), 'p90': percentile(values, 90),
            'p99': percentile(values, 99), 'max': max(values), 'mean': sum(values) / len(values)}


def timing(event, which, key):
    frame = event.get(which)
    return frame.get(key) if frame else None


def difference(a, b):
    return None if a is None or b is None else a - b


def native_timing(event, key):
    native = event.get('native')
    if not isinstance(native, dict) or native.get('matched') not in NATIVE_MATCHES:
        return None
    value = native.get(key)
    return value if isinstance(value, (int, float)) and not isinstance(value, bool) else None


def number(value):
    return value if isinstance(value, (int, float)) and not isinstance(value, bool) else None


def dm_timing(event, key):
    direct = event.get('direct_media')
    if not isinstance(direct, dict) or direct.get('matched') not in DM_MATCHES:
        return None
    return number(direct.get(key))


def dm_split(event, start, end):
    return difference(dm_timing(event, end), dm_timing(event, start))


def media_path(summary):
    """A run's path. Round-3 runs carry no media_path, but their native section records the presenter state at
    arming, which names the path the same way; runs without either measured Chromium."""
    if summary.get('media_path'):
        return summary['media_path']
    return PRESENTER_PATHS.get((summary.get('native') or {}).get('presenter'), 'chromium')


def parse_window(value):
    """'WxH' in CSS pixels within WINDOW_LIMITS."""
    match = re.fullmatch(r'(\d{3,4})x(\d{3,4})', value)
    if not match:
        raise ValueError('--window takes WIDTHxHEIGHT in CSS pixels, e.g. 1280x768')
    window = {'width': int(match[1]), 'height': int(match[2])}
    for name, (low, high) in WINDOW_LIMITS.items():
        if not low <= window[name] <= high:
            raise ValueError(f'--window {name} must be {low}-{high} CSS pixels')
    return window


# With `require_direct`, the viewer waits this long for Direct media to present before it arms (the viewer's
# DM_REQUIRED_WAIT_MS).
DM_REQUIRED_WAIT_S = 20


def run_seconds(trials, *, gap_max_ms=GAP_MAX_MS, timeout_ms=TIMEOUT_MS, settle_ms=0, require_direct=False):
    """Upper bound for one run: activation and connection, the wait for Direct media and the settle time when asked
    for, then per trial the gap, timeout, settle wait, and stats."""
    before = settle_ms / 1000 + (DM_REQUIRED_WAIT_S if require_direct else 0)
    return min(1800, 90 + before + trials * (gap_max_ms + timeout_ms + 1200) / 1000)


def lock_seconds(seconds):
    """How long a run holds the GUI locks: its budget, responder preparation, and ten minutes to spare."""
    return min(gui_lock.MAX_HOLD_SECONDS, int(seconds) + 120 + 600)


# Per pattern: the responder window (x0, y0, x1, y1), its flipping square (centre x, centre y, side as thousandths of
# the display width; None when the whole window flips), and the per-trial timeout. `busy` adds a band (x0, y0, x1, y1)
# that scrolls continuously, so every composite changes and the host captures and encodes all the time.
LAYOUTS = {
    'solid': {'rect': (300, 300, 700, 700), 'square': None, 'timeout_ms': TIMEOUT_MS},
    # Three times the sampled side, so encoder blur at the square's edge stays outside the sample.
    'text': {'rect': (0, 0, 1000, 1000), 'square': (REGION['x'], REGION['y'], 3 * REGION['size']),
             'timeout_ms': TEXT_TIMEOUT_MS},
    # Full height and right of the square, so it misses the square, the patch and the pointer points on any display.
    'busy': {'rect': (0, 0, 1000, 1000), 'square': (REGION['x'], REGION['y'], 3 * REGION['size']),
             'band': (580, 0, 1000, 1000), 'timeout_ms': TEXT_TIMEOUT_MS},
}
PATTERNS = tuple(LAYOUTS)


def responder_args(input_kind, pattern):
    shape = LAYOUTS[pattern]
    args = ['--toggle', input_kind, '--rect', ','.join(map(str, shape['rect'])), '--pattern', pattern]
    if shape['square']:
        args += ['--square', ','.join(map(str, shape['square']))]
    if shape.get('band'):
        args += ['--band', ','.join(map(str, shape['band']))]
    return args


def build_request(run_id, now_ms, *, trials, input_kind, duration_s, timeout_ms=TIMEOUT_MS, window=None, settle_ms=0,
                  require_direct=False):
    request = {'schema_version': 1, 'expires_at_ms': now_ms + int(duration_s * 1000), 'run_id': run_id,
               'trials': trials, 'input': input_kind, 'region': dict(REGION), 'click': dict(CLICK),
               'gap_min_ms': GAP_MIN_MS, 'gap_max_ms': GAP_MAX_MS, 'timeout_ms': timeout_ms}
    # Viewers without these options reject a request with keys they do not know, so each goes only when set.
    if window:
        request['window'] = dict(window)
    if settle_ms:
        request['settle_ms'] = int(settle_ms)
    if require_direct:
        request['require_direct'] = True
    return request


class JournalTailer:
    """Incrementally tails a growing JSONL journal from its last committed newline byte offset.

    Only complete newline-terminated lines are parsed, so a viewer mid-write on the trailing line never
    triggers JSONDecodeError and each record is parsed once across the run (O(N) instead of O(N^2)).
    """

    def __init__(self, run_id, path=None):
        self.run_id = run_id
        self.path = Path(path) if path is not None else None
        self.offset = 0
        self.sequence = 0
        self.events = []
        self.closed = None
        self.has_data = False

    def _consume_line(self, line):
        if not line.strip():
            return
        record = json.loads(line)
        self.sequence += 1
        if record.get('schema_version') != 1 or record.get('run_id') != self.run_id or record.get('sequence') != self.sequence:
            raise RuntimeError('latency_journal_mismatch')
        kind = record.get('kind')
        if kind == 'journal_closed':
            self.closed = record.get('reason')
        elif kind != 'journal_started':
            self.events.append({key: value for key, value in record.items()
                                if key not in ('schema_version', 'run_id', 'sequence')})

    def feed_bytes(self, data):
        """Parses complete newline-terminated lines in `data` and returns bytes consumed."""
        if not data:
            return 0
        self.has_data = True
        cut = data.rfind(b'\n')
        if cut < 0:
            return 0
        for line in data[:cut + 1].decode('utf-8').splitlines():
            self._consume_line(line)
        return cut + 1

    def poll_file(self):
        """Reads and parses only bytes newly appended to `self.path` up to the last newline."""
        if self.path is None or not self.path.exists():
            return self.result()
        with open(self.path, 'rb') as stream:
            stream.seek(self.offset)
            chunk = stream.read()
        if chunk:
            self.offset += self.feed_bytes(chunk)
        return self.result()

    def poll_text(self, text):
        """Incrementally parses newly appended complete lines from a full-text snapshot."""
        if not text:
            return self.result()
        data = text.encode('utf-8')
        if len(data) < self.offset:
            self.offset = 0
            self.sequence = 0
            self.events = []
            self.closed = None
        chunk = data[self.offset:]
        if chunk:
            self.offset += self.feed_bytes(chunk)
        return self.result()

    def result(self):
        return {'events': self.events, 'closed': self.closed}


def parse_journal(text, run_id, *, ignore_partial=False):
    tailer = JournalTailer(run_id)
    if ignore_partial:
        cut = text.rfind('\n')
        complete = text[:cut + 1] if cut >= 0 else ''
        tail = text[cut + 1:] if cut >= 0 else text
        for line in complete.splitlines():
            tailer._consume_line(line)
        if tail.strip():
            try:
                tailer._consume_line(tail)
            except json.JSONDecodeError:
                pass
        return tailer.result()
    for line in text.splitlines():
        tailer._consume_line(line)
    return tailer.result()


def responder_events(text):
    events = []
    for line in text.splitlines():
        try:
            value = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(value, dict):
            events.append(value)
    return events


def count(values):
    counts = {}
    for value in values:
        if value is not None:
            counts[value] = counts.get(value, 0) + 1
    return counts


def surface(events):
    """The viewer's video element in device pixels, recorded once when the probe armed."""
    armed = next((event for event in events if event.get('kind') == 'armed'), None)
    if not armed or not armed.get('surface_width') or not armed.get('surface_height'):
        return None
    return {'width': armed['surface_width'], 'height': armed['surface_height'],
            'device_pixel_ratio': armed.get('device_pixel_ratio')}


def reported(value, labels=None):
    """Chromium may withhold decoder details, so a missing value is counted rather than dropped."""
    if value is None:
        return 'unreported'
    return labels[value] if labels else value


def path_label(path):
    if not path:
        return None
    family = f"/v{path['remote_family']}" if path.get('remote_family') else ''
    return (f"{path['local_class']}->{path['remote_class']}{family} "
            f"({path.get('local_type')}/{path.get('remote_type')} {path.get('protocol')})")


def native_summary(events, valid):
    """The presenter section, or None for runs without presenter fields (so they summarize as before) and for runs
    whose inactive presenter was Direct media: no tee was attached, so its section would only count null timings."""
    armed = next((event for event in events if event.get('kind') == 'armed'), None) or {}
    if armed.get('direct_media_presenter') is True:
        return None
    if 'native_presenter' not in armed and not any('native' in event for event in events if event.get('kind') == 'trial'):
        return None
    natives = [event['native'] for event in valid if 'native' in event]
    return {'presenter': armed.get('native_presenter'),
            'matched': count(native.get('matched') if isinstance(native, dict) else 'unreported' for native in natives),
            'clock_error_ms': distribution([native.get('clock_error_ms') for native in natives
                                            if isinstance(native, dict) and native.get('matched') in NATIVE_MATCHES])}


def armed_path(events):
    """The run's path, or None for runs from before the presenter state was recorded. A Direct media presenter that
    does not present answers `inactive` like a tee without frames; the probe records which one it was, and without a
    tee the run measured Chromium."""
    armed = next((event for event in events if event.get('kind') == 'armed'), None) or {}
    if 'native_presenter' not in armed:
        return None
    if armed['native_presenter'] == 'inactive' and armed.get('direct_media_presenter') is True:
        return 'chromium'
    return PRESENTER_PATHS.get(armed['native_presenter'], 'chromium')


def run_path(events):
    """The run's path: Direct media when it presented for any trial, which can start after arming (the probe then
    measured the trials before it through `<video>`); otherwise the presenter state at arming."""
    if any(isinstance(event.get('direct_media'), dict) for event in events if event.get('kind') == 'trial'):
        return 'direct_media'
    return armed_path(events)


def dm_summary(events, valid):
    """The Direct media section, or None when no trial carries Direct media fields."""
    trials = [event for event in events if event.get('kind') == 'trial' and 'direct_media' in event]
    if not trials:
        return None
    directs = [event['direct_media'] for event in valid if 'direct_media' in event]
    matched = [direct for direct in directs if isinstance(direct, dict) and direct.get('matched') in DM_MATCHES]
    # A trial without Direct media timing was measured through `<video>`, before Direct media presented or after a fallback.
    return {'matched': count(direct.get('matched') if isinstance(direct, dict) else 'video' for direct in directs),
            'key_frames': sum(1 for direct in matched if direct.get('key') is True),
            'glass_unknown': sum(1 for direct in matched if number(direct.get('glass_ms')) is None),
            'bytes': distribution([number(direct.get('bytes')) for direct in matched]),
            'clock_error_ms': distribution([number(direct.get('clock_error_ms')) for direct in matched]),
            'frames_without_luma': frames_without_luma(trials),
            'desktop_load': desktop_load(trials)}


def frames_without_luma(trials):
    """How many presented frames, between a press and its answer, the native viewer's presenter gave no luma for
    (`dm_frames_no_luma`), summed over the trials that report it; None when none does, as for a retired Electron
    viewer's journal.
    Each may have been the frame that answered, so a run with many has answers that came later than they should."""
    counts = [number(event.get('dm_frames_no_luma')) for event in trials]
    counts = [count for count in counts if count is not None]
    return sum(counts) if counts else None


def desktop_load(trials):
    """The share of presented Direct media frames slower than 17 ms from decoded to presented, over every trial of the
    run: a covariate for the viewer's compositor load, never a result or a validity check."""
    presented = sum(number(event.get('dm_frames_presented')) or 0 for event in trials)
    slow = sum(number(event.get('dm_frames_slow_present')) or 0 for event in trials)
    return {'frames_presented': presented, 'slow_share': slow / presented if presented else None}


FALLBACK_FIELDS = ('fault_onset_ms', 'terminal_ms', 'failed_ms', 'webrtc_frame_ms', 'clock_error_ms')


def fallback_timing(event):
    """A dm_fallback event (docs/direct.md section 12.4) with detection (failure after the fault's onset), recovery (the
    first WebRTC frame after the failure) and notice (the renderer learning of the failure)."""
    value = {name: number(event.get(name)) for name in FALLBACK_FIELDS}
    return {**value, 'detection_ms': difference(value['terminal_ms'], value['fault_onset_ms']),
            'recovery_ms': difference(value['webrtc_frame_ms'], value['terminal_ms']),
            'notice_ms': difference(value['failed_ms'], value['terminal_ms'])}


def summarize(events, responder):
    trials = [event for event in events if event.get('kind') == 'trial']
    valid = [event for event in trials if event['outcome'] == 'ok']
    native = native_summary(events, valid)
    path = run_path(events)
    direct = dm_summary(events, valid)
    metrics = (LATENCY_METRICS + (NATIVE_METRICS if native and path != 'direct_media' else ())
               + (DM_METRICS if direct or path == 'direct_media' else ()))
    fallbacks = [fallback_timing(event) for event in events if event.get('kind') == 'dm_fallback']
    stats = [event['stats'] for event in trials if event.get('stats')]
    done = next((event['reason'] for event in events if event.get('kind') == 'done'), None)
    toggles = [event for event in responder if event.get('event') == 'toggle']
    receiver = {name: distribution([window.get(name) for window in stats]) for name in RECEIVER_METRICS}
    receiver['rtt_ms'] = distribution([(window.get('path') or {}).get('rtt_ms') for window in stats])
    receiver['codecs'] = count(window.get('codec') for window in stats)
    receiver['frame_sizes'] = count(f"{window['width']}x{window['height']}" for window in stats
                                    if window.get('width') and window.get('height'))
    receiver['decoders'] = count(reported(window.get('decoder')) for window in stats)
    receiver['power_efficient_decoder'] = count(reported(window.get('power_efficient_decoder'), {True: 'yes', False: 'no'})
                                                for window in stats)
    receiver['totals'] = {name: sum(window.get(name) or 0 for window in stats)
                          for name in ('packets_lost', 'frames_dropped', 'nacks', 'plis', 'freezes')}
    summary = {
        'outcomes': count(event['outcome'] for event in trials),
        'done': done,
        'surface': surface(events),
        'latency_ms': {name: distribution([measure(event) for event in valid]) for name, measure in metrics},
        'readback_ms_max': distribution([event.get('readback_ms_max') for event in valid]),
        'receiver': receiver,
        'paths': count(path_label(window.get('path')) for window in stats),
        'host': {'toggles': len(toggles),
                 'event_dispatch_ms': distribution([(event['handled_uptime'] - event['event_uptime']) * 1000
                                                    for event in toggles
                                                    if isinstance(event.get('event_uptime'), (int, float))
                                                    and isinstance(event.get('handled_uptime'), (int, float))])},
    }
    # A Direct media run names its presenter state in media_path; the tee's section would only count null timings.
    if native and path != 'direct_media':
        summary['native'] = native
    if path:
        summary['media_path'] = path
    if direct:
        summary['direct_media'] = direct
    if fallbacks:
        summary['dm_fallback'] = fallbacks
    return summary


def fixed(value):
    return f'{value:.1f}' if value is not None else '-'


def dm_lines(summary):
    lines = []
    if 'media_path' in summary:
        path = summary['media_path']
        lines.append(f'media path={path}  headline={HEADLINES[path]}')
    direct = summary.get('direct_media')
    if direct:
        error = direct['clock_error_ms']
        line = (f'direct media matched={direct["matched"]}  key_frames={direct["key_frames"]}  '
                f'glass_unknown={direct["glass_unknown"]}  clock_error_p50={fixed(error and error["p50"])}')
        missed = direct.get('frames_without_luma')
        # Only the native viewer counts them: a presented frame it had no luma of may have been the answer.
        lines.append(line if missed is None else f'{line}  no_luma_frames={missed}')
    for fallback in summary.get('dm_fallback') or ():
        lines.append(f'fallback detection={fixed(fallback["detection_ms"])} recovery={fixed(fallback["recovery_ms"])} '
                     f'notice={fixed(fallback["notice_ms"])} ms')
    return lines


def render_table(label, summary):
    rows = [(name, value) for name, value in summary['latency_ms'].items()]
    rows += [(f'rx.{name}', summary['receiver'][name]) for name in (*RECEIVER_METRICS, 'rtt_ms')]
    rows.append(('host.event_dispatch', summary['host']['event_dispatch_ms']))
    # The Direct media stage names are longer than the others; tables without them keep their old layout.
    width = max(22, *(len(name) + 1 for name, _ in rows))
    lines = [f'Latency run: {label}  outcomes={summary["outcomes"]}  done={summary["done"]}',
             f'{"metric (ms)":<{width}}{"n":>5}{"min":>9}{"p50":>9}{"p90":>9}{"p99":>9}{"max":>9}{"mean":>9}']
    for name, value in rows:
        if value is None:
            lines.append(f'{name:<{width}}{0:>5}{"-":>9}{"-":>9}{"-":>9}{"-":>9}{"-":>9}{"-":>9}')
            continue
        lines.append(f'{name:<{width}}{value["n"]:>5}' + ''.join(f'{value[key]:>9.1f}'
                                                                for key in ('min', 'p50', 'p90', 'p99', 'max', 'mean')))
    receiver = summary['receiver']
    lines.append(f'paths={summary["paths"]}  codecs={receiver["codecs"]}  frames={receiver["frame_sizes"]}  '
                 f'totals={receiver["totals"]}')
    lines.append(f'surface={summary["surface"]}  decoders={receiver["decoders"]}  '
                 f'power_efficient={receiver["power_efficient_decoder"]}')
    native = summary.get('native')
    if native:
        error = native['clock_error_ms']
        clock_error = f'{error["p50"]:.1f}' if error else '-'
        lines.append(f'native presenter={native["presenter"]}  matched={native["matched"]}  clock_error_p50={clock_error}')
    lines += dm_lines(summary)
    return '\n'.join(lines)


# ---- host stages: the host's numbers-only `latency` log line, parsed with a fixed grammar ----

HOST_SUBSYSTEM, HOST_CATEGORY = 'dev.panicisreal.rdx.host', 'latency'
STAGE_NAME = r'[a-z][a-z0-9_]{0,47}'
STAGE_GROUP = re.compile(rf'{STAGE_NAME}_us')
STAGE_SCALAR = re.compile(rf'({STAGE_NAME})=(-?\d{{1,20}})')
STAGE_FIELDS = ('count', 'p50', 'p90', 'max')
I64 = (-2 ** 63, 2 ** 63 - 1)
# The host logs its line when the session ends, a moment after the viewer closes.
HOST_LINE_WAIT_SECONDS = 15
HOST_WINDOW = (5, 60)


def stage_value(token, name=None, *, unsigned=False):
    match = STAGE_SCALAR.fullmatch(token)
    if not match or (name is not None and match[1] != name):
        return None
    value = int(match[2])
    low, high = (0, 2 ** 64 - 1) if unsigned else I64
    return (match[1], value) if low <= value <= high else None


def parse_latency_line(message):
    """Groups '<name>_us count=<u64> p50=<i64> p90=<i64> max=<i64>' and scalars '<name>=<i64>'. Anything else,
    including group fields outside a well-formed group, is counted and dropped, so only names and numbers remain."""
    tokens, groups, scalars, ignored, index = message.split(), {}, {}, 0, 0
    while index < len(tokens):
        token = tokens[index]
        if STAGE_GROUP.fullmatch(token):
            fields = [stage_value(value, name, unsigned=name == 'count')
                      for value, name in zip(tokens[index + 1:index + 5], STAGE_FIELDS)]
            if len(fields) == 4 and all(fields):
                groups[token] = dict(fields)
                index += 5
                continue
        scalar = stage_value(token)
        if scalar and scalar[0] not in STAGE_FIELDS:
            scalars[scalar[0]] = scalar[1]
        else:
            ignored += 1
        index += 1
    return {'groups': groups, 'scalars': scalars, 'ignored_tokens': ignored}


def parse_log_timestamp(text):
    try:
        return datetime.strptime(text, '%Y-%m-%d %H:%M:%S.%f%z').timestamp()
    except (TypeError, ValueError):
        return None


# The host's Direct media stages and counters (docs/direct.md section 11.4) share the line's grammar.
DM_STAGE_PREFIX = 'dm_'
# The host writes its dm_ line immediately before the session's line.
DM_LINE_GAP_S = 1.0


def host_log_lines(ndjson, start, end):
    """(time, parsed line) for the host's latency lines stamped within [start - 5 s, end + 60 s], oldest first."""
    found = []
    for line in ndjson.splitlines():
        try:
            entry = json.loads(line)
        except json.JSONDecodeError:
            continue
        if not isinstance(entry, dict) or entry.get('subsystem') != HOST_SUBSYSTEM or entry.get('category') != HOST_CATEGORY:
            continue
        stamp = parse_log_timestamp(entry.get('timestamp'))
        if stamp is None or not start - HOST_WINDOW[0] <= stamp <= end + HOST_WINDOW[1]:
            continue
        found.append((stamp, parse_latency_line(str(entry.get('eventMessage', '')))))
    return sorted(found, key=lambda item: item[0])


def is_dm_line(parsed):
    names = [*parsed['groups'], *parsed['scalars']]
    return bool(names) and all(name.startswith(DM_STAGE_PREFIX) for name in names)


def host_stages(lines, *, run_end):
    """The last line in the window: the host writes one when the session ends. `after_run` says it came after the
    probe finished, which a line from this run's session always does. A host that could answer Direct media writes
    its dm_ stages as lines of their own just before (docs/direct.md section 11.4): every consecutive dm_-only line
    stamped within DM_LINE_GAP_S before the session line is merged in, oldest first, then the session line."""
    if not lines:
        return None
    stamp, parsed = lines[-1]
    merged = [parsed]
    if not is_dm_line(parsed):
        for earlier, line in reversed(lines[:-1]):
            if not is_dm_line(line) or stamp - earlier > DM_LINE_GAP_S:
                break
            merged.insert(0, line)
    if len(merged) > 1:
        parsed = {'groups': {name: group for line in merged for name, group in line['groups'].items()},
                  'scalars': {name: value for line in merged for name, value in line['scalars'].items()},
                  'ignored_tokens': sum(line['ignored_tokens'] for line in merged)}
    return {**parsed, 'lines': len(lines), 'after_run': stamp >= run_end - 2}


def display_switch_error(stages):
    """Why the run is invalid when the host's line shows a display switch, else None. The bench measures the host's main
    display and asks for no other (no `--display`), so a switch means the picture changed under the trials (the display
    switch design, section 8). A host from before the counters, or no line, says nothing."""
    switches = ((stages or {}).get('scalars') or {}).get('dm_display_switches')
    if switches and switches > 0:
        return f'invalid run: the host switched displays during it (dm_display_switches={switches})'
    return None


# Per-cut bottleneck notes the host logs in category direct_media: exactly these scalars, nothing else.
DM_NOTE_CATEGORY = 'direct_media'
BOTTLENECK_SCALARS = ('bottleneck_at_ms', 'bottleneck_shards', 'bottleneck_recv_spread_us', 'bottleneck_send_spread_us',
                      'bottleneck_pace_before_mbps', 'bottleneck_pace_after_mbps', 'bottleneck_target_mbps')
MAX_BOTTLENECK_NOTES = 16


def host_bottlenecks(ndjson, start, end):
    """The host's bottleneck notes stamped within [start - 5 s, end + 60 s], oldest first and at most
    MAX_BOTTLENECK_NOTES: direct_media notes whose scalars are exactly BOTTLENECK_SCALARS, numbers only."""
    found = []
    for line in ndjson.splitlines():
        try:
            entry = json.loads(line)
        except json.JSONDecodeError:
            continue
        if not isinstance(entry, dict) or entry.get('subsystem') != HOST_SUBSYSTEM or entry.get('category') != DM_NOTE_CATEGORY:
            continue
        stamp = parse_log_timestamp(entry.get('timestamp'))
        if stamp is None or not start - HOST_WINDOW[0] <= stamp <= end + HOST_WINDOW[1]:
            continue
        parsed = parse_latency_line(str(entry.get('eventMessage', '')))
        if not parsed['groups'] and set(parsed['scalars']) == set(BOTTLENECK_SCALARS):
            found.append((stamp, {name: parsed['scalars'][name] for name in BOTTLENECK_SCALARS}))
    return [note for _, note in sorted(found, key=lambda item: item[0])][:MAX_BOTTLENECK_NOTES]


def render_bottlenecks(notes):
    if not notes:
        return ''
    names = [name[len('bottleneck_'):] for name in BOTTLENECK_SCALARS]
    lines = ['host bottleneck cuts: ' + ' '.join(f'{name:>16}' for name in names)]
    lines += ['                      ' + ' '.join(f'{note[name]:>16}' for name in BOTTLENECK_SCALARS) for note in notes]
    return '\n'.join(lines)


def host_log_command(seconds):
    # `log` is a zsh builtin, so name the binary.
    return (f'/usr/bin/log show --style ndjson --last {int(-(-seconds // 1))}s '
            f'--predicate \'subsystem == "{HOST_SUBSYSTEM}" AND (category == "{HOST_CATEGORY}" '
            f'OR category == "{DM_NOTE_CATEGORY}")\'')


def stage_rows(title, groups):
    lines = [f'{title:<34}{"count":>7}{"p50":>9}{"p90":>9}{"max":>9}']
    for name, group in groups:
        lines.append(f'{name[:-3]:<34}{group["count"]:>7}' + ''.join(f'{group[key] / 1000:>9.1f}'
                                                                     for key in ('p50', 'p90', 'max')))
    return lines


def render_host_stages(stages, reason=None):
    if not stages:
        return f'host stages: unavailable ({reason or "no_line"})'
    direct = lambda name: name.startswith(DM_STAGE_PREFIX)  # noqa: E731
    groups, scalars = stages['groups'].items(), stages['scalars'].items()
    lines = stage_rows('host stage (ms)', [(name, group) for name, group in groups if not direct(name)])
    dm_groups = [(name, group) for name, group in groups if direct(name)]
    if dm_groups:
        lines += stage_rows('direct media host stage (ms)', dm_groups)
    text = '  '.join(f'{name}={value}' for name, value in scalars if not direct(name))
    lines.append(f'host scalars: {text or "-"}  lines={stages["lines"]}  after_run={stages["after_run"]}')
    dm_scalars = ' '.join(f'{name}={value}' for name, value in scalars if direct(name))
    if dm_scalars:
        lines.append(f'dm scalars: {dm_scalars}')
    return '\n'.join(lines)


# ---- CPU: per-process CPU time deltas, once per second ----

CPU_INTERVAL_SECONDS = 1.0
HOST_APP_PATTERN = 'RDX Host Development.app/Contents/MacOS'


def parse_cpu_time(text):
    """ps `time`: [days-][hours:]minutes:seconds.hundredths."""
    days, _, rest = text.rpartition('-') if '-' in text else ('0', '', text)
    try:
        return int(days) * 86400 + sum(float(part) * 60 ** power for power, part in enumerate(reversed(rest.split(':'))))
    except ValueError:
        return None


def parse_ps_rows(text):
    """{pid: (ppid, cpu seconds, command)} from `ps -axww -o pid=,ppid=,time=,command=`."""
    rows = {}
    for line in text.splitlines():
        fields = line.split(None, 3)
        if len(fields) < 4 or not fields[0].isdigit() or not fields[1].isdigit():
            continue
        cpu = parse_cpu_time(fields[2])
        if cpu is not None:
            rows[int(fields[0])] = (int(fields[1]), cpu, fields[3])
    return rows


def viewer_roles(rows, before, matches):
    """{pid: (role, cpu seconds)} for the viewers that appeared during the run and every process under them. `matches`
    tells a viewer from its full command line (the app's own path)."""
    matching = {pid for pid, (_, _, command) in rows.items() if matches(command) and pid not in before}
    roles = {pid: 'viewer_main' for pid in matching if rows[pid][0] not in matching}
    grown = True
    while grown:
        grown = False
        for pid, (parent, _, command) in rows.items():
            if pid not in roles and parent in roles:
                roles[pid] = 'viewer_other'
                grown = True
    return {pid: (role, rows[pid][1]) for pid, role in roles.items()}


def host_samples(lines):
    """Samples from the host sampler's output: 'pid time' lines, each sample closed by '@' and stamped when it
    arrived here; 'lookup' says how the host app was found."""
    samples, current, lookup = [], {}, None
    for stamp, line in lines:
        fields = line.split()
        if fields == ['@']:
            samples.append((stamp, current))
            current = {}
        elif len(fields) == 2 and fields[0] == 'lookup':
            lookup = lookup or fields[1]
        elif len(fields) == 2 and fields[0].isdigit():
            cpu = parse_cpu_time(fields[1])
            if cpu is not None:
                current[int(fields[0])] = ('host', cpu)
    return samples, lookup


def cpu_usage(samples):
    """{role: distribution of %CPU} over consecutive samples; one core is 100 %, so a role can exceed 100."""
    series = {}
    for (first, before), (second, after) in zip(samples, samples[1:]):
        elapsed = second - first
        if elapsed < CPU_INTERVAL_SECONDS / 2:
            continue
        interval = {}
        for pid, (role, cpu) in after.items():
            previous = before.get(pid)
            if previous is None or previous[0] != role or cpu < previous[1]:
                continue
            interval[role] = interval.get(role, 0.0) + (cpu - previous[1]) / elapsed * 100
        viewer = [value for role, value in interval.items() if role.startswith('viewer_')]
        if viewer:
            interval['viewer_total'] = sum(viewer)
        for role, value in interval.items():
            series.setdefault(role, []).append(value)
    return {role: distribution(values) for role, values in sorted(series.items())}


def render_cpu(cpu):
    if not cpu or not cpu.get('roles'):
        return f'cpu: unavailable ({(cpu or {}).get("reason", "no_samples")})'
    roles = '  '.join(f'{role} p50={value["p50"]:.0f}% max={value["max"]:.0f}%' for role, value in cpu['roles'].items())
    return f'cpu: {roles}'


# ---- hardware orchestration (not unit tested; see docs/latency.md) ----

INFO_PLIST = '''<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>dev.rdx.latency-responder</string>
<key>CFBundleName</key><string>RDX Latency Responder</string>
<key>CFBundleExecutable</key><string>rdx-latency-responder</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>1.0</string>
<key>NSHighResolutionCapable</key><true/>
</dict></plist>
'''


_SSH_USER_HOST = re.compile(r'\b[A-Za-z0-9._-]+@[A-Za-z0-9._:-]+\b')
_SSH_CONTEXT_HOST = re.compile(
    r"(?i)\b(connect to host|resolve hostname|Connection (?:closed|reset) by)\s+(?:remote host\s+)?([^\s:,'\"]+)"
)
_SSH_ADDED_HOST = re.compile(r"(?i)(Permanently added\s+')[^']+(')")
_SSH_BRACKET_V6 = re.compile(r'\[([0-9a-fA-F:]+)(?:%[^\]]+)?\]')
_SSH_IPV6 = re.compile(
    r'(?<![A-Za-z0-9_:])((?:[0-9a-fA-F]{0,4}:){2,7}[0-9a-fA-F]{0,4}(?:\.\d{1,3}){0,3})(?:%[A-Za-z0-9_.-]+)?(?![A-Za-z0-9_:])'
)
_SSH_IPV4 = re.compile(r'(?<![0-9.])(\d{1,3}(?:\.\d{1,3}){3})(?![0-9.])')
_SSH_DOTTED_HOST = re.compile(r'(?<![/\\A-Za-z0-9_.-])([A-Za-z0-9-]{1,63}(?:\.[A-Za-z0-9-]{1,63})+)(?![/\\A-Za-z0-9_.-])')
_SSH_HOME_PATH = re.compile(r'(/(?:Users|home)/)[^/\s:,\'"\\)]+')
_SAFE_FILE_EXTENSIONS = frozenset({
    'py', 'json', 'jsonl', 'txt', 'log', 'sh', 'zsh', 'ps1', 'exe', 'app', 'm', 'cpp', 'c', 'h',
    'rs', 'js', 'mjs', 'ts', 'plist', 'ips', 'noindex', 'part', 'wav', 'sock', 'd', 'dmg', 'pkg',
    'zip', 'tar', 'gz', 'toml', 'yaml', 'yml', 'md', 'cfg', 'ini', 'env',
})


def _replace_ipv6(match):
    candidate = match.group(1)
    try:
        ipaddress.IPv6Address(candidate)
    except ValueError:
        return match.group(0)
    return '<ip>'


def _replace_ipv4(match):
    candidate = match.group(1)
    try:
        ipaddress.IPv4Address(candidate)
    except ValueError:
        return match.group(0)
    return '<ip>'


def _replace_dotted_host(match):
    token = match.group(1)
    tld = token.rsplit('.', 1)[-1].lower()
    if tld.isdigit() or tld in _SAFE_FILE_EXTENSIONS:
        return token
    return '<host>'


def redact_ssh_text(text, host=None):
    """Scrubs hostnames, user@host, IPv4/IPv6 addresses, and home usernames from SSH error text
    before it can reach stderr or a saved report/suite JSON."""
    if not text:
        return text
    out = str(text)
    if host:
        tokens = [host]
        if '@' in host:
            user, _, target = host.partition('@')
            tokens.extend(part for part in (target, user) if part)
        for token in sorted({t for t in tokens if len(t) >= 2}, key=len, reverse=True):
            out = re.sub(rf'(?<![A-Za-z0-9_.-]){re.escape(token)}(?![A-Za-z0-9_.-])', '<host>', out, flags=re.IGNORECASE)
    out = _SSH_HOME_PATH.sub(r'\1<user>', out)
    out = _SSH_USER_HOST.sub('<user@host>', out)
    out = _SSH_ADDED_HOST.sub(r'\1<host>\2', out)
    out = _SSH_CONTEXT_HOST.sub(r'\1 <host>', out)
    out = _SSH_BRACKET_V6.sub(lambda m: '[<ip>]' if _replace_ipv6(m) == '<ip>' else m.group(0), out)
    out = _SSH_IPV6.sub(_replace_ipv6, out)
    out = _SSH_IPV4.sub(_replace_ipv4, out)
    out = _SSH_DOTTED_HOST.sub(_replace_dotted_host, out)
    return out


def ssh(host, command, *, stdin=None, check=True, timeout=120):
    result = subprocess.run(['ssh', '-o', 'BatchMode=yes', '-o', 'ConnectTimeout=15', host, command], input=stdin,
                            capture_output=True, timeout=timeout)
    if check and result.returncode:
        detail = redact_ssh_text(result.stderr.decode(errors='replace').strip()[-400:], host)
        raise RuntimeError(f'remote command failed ({result.returncode}): {detail}')
    return result.stdout.decode(errors='replace')


def viewer_pids(marker):
    """This Mac's viewer processes, found by executable path (latency_path.viewer_pids)."""
    return latency_path.viewer_pids(marker, run=lambda command: subprocess.run(command, capture_output=True,
                                                                                text=True).stdout)


def wait_until_idle(args):
    """wait_for_idle_viewer for this run's viewer, which also waits for its own binary to be gone."""
    wait_for_idle_viewer(args.wait_seconds, ViewerKind(args).bin)


def wait_for_idle_viewer(seconds, also=None):
    """Waits until no RDX app runs, and none whose executable path is `also` (the run's app): a second viewer would
    overlap the run, and an app with a window open keeps the pairing store and the owner lock a run's app needs."""
    deadline = time.monotonic() + seconds
    while viewer_pids(APP_PATTERN) or (also and viewer_pids(also)):
        if time.monotonic() > deadline:
            raise RuntimeError('another RDX development viewer is still running')
        print('Another RDX viewer is running; waiting.', flush=True)
        time.sleep(15)


def responder_digest():
    """The responder's build identity: SHA-256 of its source and its Info.plist."""
    return hashlib.sha256(RESPONDER_SOURCE.read_bytes() + INFO_PLIST.encode()).hexdigest()


def prepare_responder(host, remote_dir):
    """(app, built): the responder app on the host, rebuilt only when the stamp next to it names another source or
    Info.plist. Reusing the bundle avoids a recompile, a fresh signature and LaunchServices re-registering it, so
    Spotlight and LaunchServices stay quiet before a run; `open -n` still makes it the active app."""
    app, stamp, digest = f'{remote_dir}/RDXLatencyResponder.app', f'{remote_dir}/RDXLatencyResponder.stamp', responder_digest()
    current = ssh(host, f'test -x {app}/Contents/MacOS/rdx-latency-responder && cat {stamp}', check=False)
    if current.strip() == digest:
        return app, False
    ssh(host, f'mkdir -p {remote_dir} && cat > {remote_dir}/responder.m', stdin=RESPONDER_SOURCE.read_bytes())
    ssh(host, f'cat > {remote_dir}/Info.plist', stdin=INFO_PLIST.encode())
    ssh(host, ' && '.join([
        f'rm -f {stamp}', f'rm -rf {app}', f'mkdir -p {app}/Contents/MacOS',
        f'cp {remote_dir}/Info.plist {app}/Contents/Info.plist',
        # Plain SSH shells can resolve a Command Line Tools SDK the linker rejects; pin the macOS SDK.
        f'SDKROOT="$(xcrun --sdk macosx --show-sdk-path)" xcrun --sdk macosx clang -fobjc-arc -O2 -Wall -Wextra -Werror -mmacosx-version-min=13.0 -framework AppKit -framework QuartzCore '
        f'{remote_dir}/responder.m -o {app}/Contents/MacOS/rdx-latency-responder',
        f'codesign --force --sign - {app}', f'printf "%s\\n" {digest} > {stamp}']), timeout=300)
    return app, True


def ensure_responder(args, host):
    """The responder for a run: the one its suite prepared before the run, or else prepared now. Returns (app,
    how): 'suite', 'cached' or 'built'."""
    prepared = getattr(args, 'responder_app', None)
    if prepared:
        return prepared, 'suite'
    print('Preparing the latency responder on the host.', flush=True)
    app, built = prepare_responder(host, f'$HOME/{args.remote_dir}')
    return app, 'built' if built else 'cached'


def start_responder(host, app, log, input_kind, pattern, seconds):
    arguments = ' '.join(responder_args(input_kind, pattern))
    ssh(host, f'rm -f {log}; open -n {app} --args --log {log} --seconds {int(seconds)} {arguments}')
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        ready = [event for event in responder_events(ssh(host, f'cat {log} 2>/dev/null', check=False)) if event.get('event') == 'ready']
        if ready:
            return ready[0]
        time.sleep(0.5)
    raise RuntimeError('latency responder did not start on the host')


def write_request(directory, request, name=REQUEST):
    temporary = directory / f'.{name}.{secrets.token_hex(8)}'
    descriptor = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    with os.fdopen(descriptor, 'w') as handle:
        json.dump(request, handle)
    os.replace(temporary, directory / name)


# The app's quality flags and development faults (docs/superpowers/specs/2026-10-07-quality-controls-design.md, sections
# 8 and 14), in the app's own ranges (`parse_quality_flags` in rdx-viewer-core owns them). A run passes them as
# arguments of the hand form, always with --no-remember so that no run saves or reads a host's remembered settings.
QUALITY_MODES = ('auto', 'manual')
QUALITY_NUMBERS = {'scale': (10, 100), 'priority': (0, 4), 'max-fps': (5, 240)}
QUALITY_PRESETS = ('sharp-text', 'smooth-motion', 'low-bandwidth')
QUALITY_FILTERS = ('auto', 'bilinear', 'sharp')
QUALITY_MIN_MBPS = 0.5
QUALITY_ORDER = ('scale', 'priority', 'max-fps', 'max-bitrate', 'preset', 'filter')
# The simulator's profiles (`Impairment::named`); the app refuses any other.
IMPAIR_PROFILES = ('clean', 'loss1', 'loss5', 'bursty3', 'reorder1', 'duplicate1', 'rate30', 'rate30deep', 'awdl',
                   'jitter1', 'rate8', 'rate3', 'ratestep', 'jitter30', 'relay')
IMPAIR_AFTER_MAX_MS = 3_600_000
ROUTES = ('direct', 'relayed', 'peer_relay')


def quality_value(key, value):
    """The value of one quality flag if the app takes it, else ValueError."""
    if key in QUALITY_NUMBERS:
        low, high = QUALITY_NUMBERS[key]
        if not (value.isascii() and value.isdigit() and low <= int(value) <= high):
            raise ValueError(f'{key} takes a whole number {low}-{high}, not {value!r}')
    elif key == 'max-bitrate':
        if not (re.fullmatch(r'[0-9]+(\.[0-9]{1,3})?', value) and float(value) >= QUALITY_MIN_MBPS):
            raise ValueError(f'max-bitrate takes megabits a second, at least {QUALITY_MIN_MBPS}, with up to three '
                             f'decimals, not {value!r}')
    elif key == 'preset' and value not in QUALITY_PRESETS:
        raise ValueError(f'preset is one of {", ".join(QUALITY_PRESETS)}, not {value!r}')
    elif key == 'filter' and value not in QUALITY_FILTERS:
        raise ValueError(f'filter is one of {", ".join(QUALITY_FILTERS)}, not {value!r}')
    return value


def parse_quality(text):
    """The app's quality flags from `auto|manual` and `key=value` tokens separated by commas (keys: scale, priority,
    max-fps, max-bitrate, preset, filter), each at most once. Returns the canonical text, which reports record, and the
    flags in the order the app is given them."""
    mode, values = None, {}
    for token in text.split(','):
        key, equals, value = token.partition('=')
        if not equals and key in QUALITY_MODES:
            if mode is not None:
                raise ValueError(f'the quality mode is given twice: {text!r}')
            mode = key
        elif equals and key in QUALITY_ORDER:
            if key in values:
                raise ValueError(f'{key} is given twice: {text!r}')
            values[key] = quality_value(key, value)
        else:
            raise ValueError(f'a quality option is auto, manual or one of {", ".join(QUALITY_ORDER)} as key=value, '
                             f'not {token!r}')
    ordered = ([('quality', mode)] if mode else []) + [(key, values[key]) for key in QUALITY_ORDER if key in values]
    return {'text': ','.join(value if key == 'quality' else f'{key}={value}' for key, value in ordered),
            'flags': [part for key, value in ordered for part in (f'--{key}', value)]}


def parse_impair(text):
    """`PROFILE[:AFTER_MS[:session]]`: an impairment of the viewer's Direct link by a simulator profile, from AFTER_MS into
    each attempt (0 when not given), or, with `session`, from AFTER_MS after the session's first attempt, so that a
    profile's own times (`ratestep`'s 20 s to 40 s) are not started over by an attempt that ends."""
    found = re.fullmatch(r'([a-z0-9]+)(?::([0-9]+)(?::(session))?)?', text)
    if not found or found[1] not in IMPAIR_PROFILES or int(found[2] or 0) > IMPAIR_AFTER_MAX_MS:
        raise ValueError(f'an impairment is PROFILE[:AFTER_MS[:session]] with PROFILE one of '
                         f'{", ".join(IMPAIR_PROFILES)} and AFTER_MS at most {IMPAIR_AFTER_MAX_MS}, not {text!r}')
    after, is_session_clocked = int(found[2] or 0), found[3] is not None
    return {'profile': found[1], 'after_ms': after, 'is_session_clocked': is_session_clocked,
            'text': f'{found[1]}:{after}' + (':session' if is_session_clocked else '')}


def app_arguments(args):
    """The app's options for a run's quality setup: the quality flags and --no-remember, then the development faults of
    the impairment and the route. The hand form takes --fault once per kind."""
    quality, impair, route = (getattr(args, name, None) for name in ('quality', 'impair', 'route'))
    found = [*quality['flags'], '--no-remember'] if quality else []
    if impair:
        found += ['--fault', f'impair:{impair["after_ms"]}:{impair["profile"]}'
                  + (':session' if impair['is_session_clocked'] else '')]
    if route:
        found += ['--fault', f'route:{route}']
    return found


# The one line of the app's standard error that is kept, and only for its path class: the stats lines keep the prefix of
# the step-1 shell. Any other line of the app is a sentence for the person, may name a path, and is never kept.
NATIVE_STATS = 'rdx-viewer: stats '
NATIVE_PATH = re.compile(r' path=([a-z]+)(?: |$)')
NATIVE_CODEC = re.compile(r' codec=([a-z0-9]+)(?: |$)')
# The codec words of the stats line: wire ids 1 to 3 and HEVC 4:4:4 (rdx-viewer-core/src/bindings.rs).
CODECS = ('h264', 'hevc', 'av1', 'hevc444')


def native_command(viewer_bin, target, *, lan=False, inside_tailscale=False, window=None, extra=()):
    """The app's command line for a run (its hand form: one window, no instance): `--stats`, so that its lines name the
    path class media uses, the window size as an argument (it reads none from the probe request), the quality options
    (`app_arguments`), and the target by the way it is joined."""
    command = [viewer_bin, '--stats']
    if window:
        command += ['--window', f'{window["width"]}x{window["height"]}']
    if inside_tailscale:
        command.append('--inside-tailscale')
    return command + list(extra) + (['--lan', target] if lan else [target])


def selected_path(text):
    """The path class the native viewer's media used, from its `--stats` lines: the one class every line with a class
    names, 'mixed' when it changed during the run, None when no line named one."""
    classes = {found.group(1) for line in text.splitlines() if line.startswith(NATIVE_STATS)
               for found in [NATIVE_PATH.search(line)] if found and found.group(1) in PATH_CLASSES}
    return None if not classes else classes.pop() if len(classes) == 1 else 'mixed'


def selected_codec(text):
    """The codec the host chose for the native viewer's session, from its `--stats` lines, as selected_path reads the
    path class: 'mixed' when it changed during the run (a codec this computer could not decode is given up), None when
    no line named one."""
    codecs = {found.group(1) for line in text.splitlines() if line.startswith(NATIVE_STATS)
              for found in [NATIVE_CODEC.search(line)] if found and found.group(1) in CODECS}
    return None if not codecs else codecs.pop() if len(codecs) == 1 else 'mixed'


class NativeViewer:
    """The RDX app started by its path. It is the viewer itself, so it runs for the whole run,
    and its standard error is read for its stats lines."""

    def __init__(self, command):
        self.process = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                                        stderr=subprocess.PIPE)
        self.pid = self.process.pid
        self.fd = self.process.stderr.fileno()
        os.set_blocking(self.fd, False)
        self.output = bytearray()
        self.exit = None

    def pump(self, seconds=0.2):
        readable, _, _ = select.select([self.fd], [], [], seconds)
        if readable:
            try:
                self.output += os.read(self.fd, 65536)
            except OSError:
                pass
        if self.exit is None:
            self.exit = self.process.poll()

    def text(self):
        return self.output.decode(errors='replace')

    def ended_early(self):
        """Why the run cannot go on, or None: the viewer is the session, so any exit ends the run. Its output is not
        quoted, since a line of the app's may name a path on that computer."""
        if self.exit is None:
            return None
        return f'the native viewer exited with {self.exit} before the run finished'

    def interrupt(self):
        """SIGTERM asks the viewer to exit; one that does not is killed. The app takes SIGTERM as its Quit: it closes its
        session (waiting at most five seconds for its core) and exits with its window's status, so the host sees the
        session closed rather than the connection lost."""
        if self.exit is None:
            self.process.terminate()
        deadline = time.monotonic() + JOIN_EXIT_SECONDS
        while self.exit is None and time.monotonic() < deadline:
            self.pump()
        if self.exit is None:
            self.process.kill()
            self.process.wait()
            self.exit = 'terminated'
        self.pump(0)
        self.process.stderr.close()


def arms_probe(path):
    """Whether the executable carries the development core's probe request name, read in blocks that overlap by the
    marker's length so one split across two is found."""
    carried = b''
    with open(path, 'rb') as binary:
        while block := binary.read(MARKER_SCAN_BLOCK):
            if PROBE_MARKER in carried + block:
                return True
            carried = block[-(len(PROBE_MARKER) - 1):]
    return False


class ViewerKind:
    """The viewer a run starts and how its processes are found: the RDX app, by the path of its executable."""

    def __init__(self, args):
        self.name = getattr(args, 'viewer', None) or 'native'
        self.bin = getattr(args, 'viewer_bin', None)
        self.lan = bool(getattr(args, 'lan', False))
        self.inside_tailscale = bool(getattr(args, 'inside_tailscale', False))
        self.quality = getattr(args, 'quality', None)
        self.impair = getattr(args, 'impair', None)
        self.route = getattr(args, 'route', None)
        # In an executable's path: any process of the viewer, and its main process.
        self.marker = self.main_marker = self.bin

    def is_viewer(self, command):
        """Whether a full command line is this viewer's: the command that starts with its path. The bench's own command
        line names that path too, as an argument."""
        return latency_path.runs_binary(command, self.bin)

    def refusal(self):
        """Why these options cannot start a run, or None."""
        if not self.bin:
            return 'a run starts the RDX app: it needs --viewer-bin PATH'
        if not os.path.isabs(self.bin) or not os.path.isfile(self.bin):
            return "--viewer-bin must be the absolute path of the RDX app's executable inside its bundle"
        if self.lan and self.inside_tailscale:
            return '--inside-tailscale is for a Tailscale target; it changes nothing with --lan'
        try:
            probe_enabled = arms_probe(self.bin)
        except OSError as error:
            return f'--viewer-bin cannot be read: {error.strerror}'
        if not probe_enabled:
            return ('--viewer-bin was built without the core\'s development feature, so it can never arm the latency '
                    'probe or the session journal: rebuild it with RDX_APP_DEVELOPMENT=1 and '
                    '`--features bindings,development` (apps/macos/README.md), not with scripts/app/bundle.py')
        return None

    def start(self, args):
        return NativeViewer(native_command(self.bin, args.target, lan=self.lan, inside_tailscale=self.inside_tailscale,
                                           window=args.window, extra=app_arguments(args)))

    def idle_marker(self):
        """The extra executable path wait_for_idle_viewer waits on."""
        return self.bin

    def record(self, viewer_text):
        """What a report says of the viewer: its kind, how it joined, its route setting, the path class its media used
        and, when asked for, its quality setup. latency_compare.py refuses runs that differ in these."""
        record = {'viewer': 'native', 'viewer_route': {'join': 'lan' if self.lan else 'tailscale',
                                                       'inside_tailscale': self.inside_tailscale},
                  'selected_path': selected_path(viewer_text), 'selected_codec': selected_codec(viewer_text),
                  'viewer_app': APP_MARKER}
        if self.quality or self.impair or self.route:
            # The setup's words only, so that two runs of different quality or impairment are not compared.
            record['quality_setup'] = {'quality': self.quality['text'] if self.quality else None,
                                       'impair': self.impair['text'] if self.impair else None, 'route': self.route}
        return record

    def versions(self, args):
        """The app's own version: the CLI takes no part in a run."""
        version = subprocess.run([self.bin, '--version'], capture_output=True, text=True).stdout.strip()
        return {'cli_version': None, 'viewer_version': version}


def close_viewers(pids, kind):
    """Quits exactly the viewer this run launched: SIGTERM to its main process quits the RDX app as its Quit command
    does, closing its session first. It then waits for every launched process to exit."""
    signalled = []
    for pid in sorted(pids & viewer_pids(kind.main_marker)):
        try:
            os.kill(pid, signal.SIGTERM)
        except ProcessLookupError:
            continue
        signalled.append(pid)
    deadline = time.monotonic() + VIEWER_EXIT_SECONDS
    while pids & viewer_pids(kind.marker) and time.monotonic() < deadline:
        time.sleep(0.5)
    return signalled, sorted(pids & viewer_pids(kind.marker))


def collect(journal_path, run_id, join, deadline, launched, before, marker):
    """Waits for the probe's closing record while draining the viewer's output and noting the processes it opened."""
    first_record = time.monotonic() + FIRST_RECORD_SECONDS
    tailer = JournalTailer(run_id, journal_path)
    trials = reported = seen_events = 0
    while time.monotonic() < deadline:
        join.pump()
        launched |= viewer_pids(marker) - before
        parsed = tailer.poll_file()
        if not tailer.has_data and time.monotonic() > first_record:
            raise RuntimeError('the viewer did not arm the latency probe (not connected, or not a probe-enabled development build)')
        for event in tailer.events[seen_events:]:
            if event.get('kind') == 'trial':
                trials += 1
        seen_events = len(tailer.events)
        if trials != reported and trials % 10 == 0:
            print(f'  {trials} trials', flush=True)
        reported = trials
        if parsed['closed']:
            return parsed
        ended = join.ended_early()
        if ended:
            raise RuntimeError(ended)
    raise RuntimeError('latency run timed out')


# Every ACTIVITY_INTERVAL_S the host's one-minute load and every process's CPU time, lines tagged '%'.
ACTIVITY_INTERVAL_S = 5
ACTIVITY_TOP = 5
# With a second argument N > 0 the sampler also takes a path sample (latency_path.py) every N seconds, its lines tagged.
HOST_SAMPLER = latency_path.HOST_SAMPLE_SCRIPT + r"""set -u
end=$(( $(date +%s) + $1 ))
path_every=${2:-0}
tick=0
while [ "$(date +%s)" -lt "$end" ]; do
    host_pids
    if [ -n "$pids" ]; then
        echo "lookup $lookup"
        for pid in $pids; do ps -o pid=,time= -p "$pid"; done
    fi
    echo @
    if [ "$path_every" -gt 0 ] && [ $((tick % path_every)) -eq 0 ]; then path_sample; fi
    if [ $((tick % """ + str(ACTIVITY_INTERVAL_S) + r""")) -eq 0 ]; then
        echo "%load $(sysctl -n vm.loadavg)"
        ps -axo pid=,time=,comm= | sed 's/^/%p /'
        echo %end
    fi
    tick=$((tick + 1))
    sleep 1
done
"""


class HostSampler:
    """Samples the host app's CPU time once per second over one SSH connection. Read-only; bounded by `seconds`."""

    def __init__(self, host, seconds, path_every=0):
        self.lines = []
        self.process = subprocess.Popen(['ssh', '-o', 'BatchMode=yes', '-o', 'ConnectTimeout=15', host,
                                         f'/bin/sh -s -- {int(seconds)} {int(path_every)}'], stdin=subprocess.PIPE,
                                        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        self.process.stdin.write(HOST_SAMPLER)
        self.process.stdin.close()
        self.thread = threading.Thread(target=self._read, daemon=True)
        self.thread.start()

    def _read(self):
        for line in self.process.stdout:
            self.lines.append((time.monotonic(), line.strip()))

    def stop(self):
        self.process.terminate()
        try:
            self.process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()
        self.thread.join(timeout=5)
        return host_samples(list(self.lines))

    def activity(self):
        return host_activity(list(self.lines))

    def path_lines(self):
        """The tagged path-sample lines; they hold addresses, so they stay in memory and are parsed by latency_path."""
        found, in_block = [], False
        for _, line in self.lines:
            if line == '~begin':
                in_block = True
                found.append(line)
            elif line == '~end':
                if in_block:
                    found.append(line)
                    in_block = False
            elif in_block and (line.startswith('~') or line.isdigit()):
                found.append(line)
        return found


class ViewerSampler:
    """Samples this Mac's viewer processes that appeared during the run, with their helpers, once per second."""

    def __init__(self, before, matches):
        self.before, self.samples, self.matches = set(before), [], matches
        self.stopping = threading.Event()
        self.thread = threading.Thread(target=self._loop, daemon=True)
        self.thread.start()

    def _loop(self):
        while True:
            result = subprocess.run(['ps', '-axww', '-o', 'pid=,ppid=,time=,command='], capture_output=True, text=True)
            self.samples.append((time.monotonic(), viewer_roles(parse_ps_rows(result.stdout), self.before, self.matches)))
            if self.stopping.wait(CPU_INTERVAL_SECONDS):
                return

    def pids(self):
        """The launched viewer's processes in the latest sample: the main process and every helper under it."""
        return set(self.samples[-1][1]) if self.samples else set()

    def stop(self):
        self.stopping.set()
        self.thread.join(timeout=10)
        return list(self.samples)


def activity_blocks(lines):
    """(arrival, load, {pid: (cpu seconds, executable basename)}) per complete activity sample."""
    blocks, current = [], None
    for stamp, line in lines:
        if line.startswith('%load'):
            current = (stamp, parse_load(line[len('%load'):]), {})
        elif current is not None and line.startswith('%p '):
            fields = line[3:].split(None, 2)
            cpu = parse_cpu_time(fields[1]) if len(fields) == 3 and fields[0].isdigit() else None
            if cpu is not None:
                current[2][int(fields[0])] = (cpu, os.path.basename(fields[2].strip()))
        elif current is not None and line == '%end':
            blocks.append(current)
            current = None
    return blocks


def host_activity(lines):
    """The host's load and its ACTIVITY_TOP busiest executables (basenames, CPU ms per second since the previous
    sample) every ACTIVITY_INTERVAL_S, the run's highest load and the busiest names over the run. A covariate for a
    busy host; never used for validity."""
    blocks, samples, totals = activity_blocks(lines), [], {}
    if not blocks:
        return None
    first = blocks[0][0]
    for index, (stamp, load, processes) in enumerate(blocks):
        top = {}
        if index:
            previous_stamp, _, previous = blocks[index - 1]
            elapsed = stamp - previous_stamp
            for pid, (cpu, name) in processes.items():
                before = previous.get(pid)
                if elapsed > 0 and before and before[1] == name and cpu > before[0]:
                    top[name] = top.get(name, 0) + (cpu - before[0]) / elapsed * 1000
        ranked = sorted(top.items(), key=lambda item: -item[1])[:ACTIVITY_TOP]
        for name, value in ranked:
            totals[name] = totals.get(name, 0) + value
        samples.append({'at_s': round(stamp - first, 1), 'load': load, 'top': [[name, round(value)] for name, value in ranked]})
    loads = [sample['load'] for sample in samples if sample['load'] is not None]
    return {'interval_s': ACTIVITY_INTERVAL_S, 'samples': samples, 'max_load': max(loads) if loads else None,
            'top_names': [name for name, _ in sorted(totals.items(), key=lambda item: -item[1])[:ACTIVITY_TOP]]}


def render_host_activity(activity):
    if not activity:
        return 'host activity: unavailable'
    return f'host activity: max load {activity["max_load"]}; busiest {", ".join(activity["top_names"]) or "-"}'


def cpu_report(host_sampler, viewer_sampler):
    host, lookup = host_sampler.stop()
    roles = {**cpu_usage(host), **cpu_usage(viewer_sampler.stop())}
    return {'interval_s': CPU_INTERVAL_SECONDS, 'host_lookup': lookup or 'not_found', 'roles': roles}


def fetch_host_stages(host, started, ended):
    """(host stages, reason, bottleneck notes): the host's latency line for this run's session, waiting briefly for it
    to be logged, and the Direct media bottleneck notes of the same window."""
    deadline = time.monotonic() + HOST_LINE_WAIT_SECONDS
    while True:
        try:
            text = ssh(host, host_log_command(time.time() - started + HOST_WINDOW[0] + 5), timeout=180)
        except (RuntimeError, subprocess.TimeoutExpired):
            return None, 'log_show_failed', []
        stages = host_stages(host_log_lines(text, started, ended), run_end=ended)
        if (stages and stages['after_run']) or time.monotonic() >= deadline:
            return stages, None if stages else 'no_line', host_bottlenecks(text, started, ended)
        time.sleep(3)


def parse_load(text):
    """The one-minute load average from `sysctl -n vm.loadavg` ('{ 2.51 1.92 2.05 }')."""
    fields = text.replace('{', ' ').replace('}', ' ').split()
    try:
        return float(fields[0])
    except (IndexError, ValueError):
        return None


# ---- the host quiet guard (docs/latency.md, "Quiet host"): procedure before an attempt, never validity ----

# Build and bench tools of other agents, by exact executable basename. The suite's own responder build happens before
# the guard, never inside it.
FOREIGN_TOOLS = frozenset(('cargo', 'rustc', 'cc', 'c++', 'clang', 'clang++', 'ld', 'ld64', 'swift-frontend', 'swiftc',
                           'ninja', 'xcodebuild', 'codesign', 'npm', 'spindump', 'sample', 'dm_loopback_bench',
                           'dm_replay', 'direct_encoder_probe', 'video_quality_probe'))
QUIET_MAX_LOAD = 2.5
QUIET_POLL_S = 10
QUIET_TOOLS_CAP_S = 20 * 60
QUIET_LOAD_CAP_S = 5 * 60
# Tools launchd itself keeps running as system daemons (parent 1), e.g. /usr/sbin/spindump for days after boot; they
# count only when something else started them, as a diagnosis does.
SYSTEM_DAEMON_TOOLS = frozenset(('spindump',))
ORB = '/opt/homebrew/bin/orb'
# An `orb` call can hang for good. The OrbStack part of the reading is bounded on the host well under ssh_text's 30 s
# timeout, after which its whole process session is killed and reaped, and this line stands in for its rows.
QUIET_ORB_BOUND_S = 15
QUIET_ORB_TIMEOUT = '@orb timeout'
# Runs on the host as `python3 -c ORB_PROBE <orb> <bound>`: the machines' rows in a new session, killed whole on timeout.
ORB_PROBE = f"""import os, signal, subprocess, sys
loop = 'for m in $("$0" list -q -r 2>/dev/null); do "$0" -m "$m" ps -eo ppid=,comm= 2>/dev/null; done'
probe = subprocess.Popen(['/bin/sh', '-c', loop, sys.argv[1]], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                         stderr=subprocess.DEVNULL, start_new_session=True)
try:
    rows = probe.communicate(timeout=float(sys.argv[2]))[0]
except subprocess.TimeoutExpired:
    os.killpg(probe.pid, signal.SIGKILL)
    probe.communicate()
    rows = b'{QUIET_ORB_TIMEOUT}\\n'
sys.stdout.buffer.write(rows)
"""


def quiet_command(orb=ORB, bound_s=QUIET_ORB_BOUND_S):
    """The host reading: macOS processes, then those of every running OrbStack machine (other agents build inside
    them, which macOS shows only as OrbStack Helper), then the load. `list -r` names running machines only, so the
    reading never starts a stopped one; a host without OrbStack gives the macOS reading alone. The OrbStack part runs
    in its own session under /usr/bin/python3 and is killed whole after `bound_s`, leaving QUIET_ORB_TIMEOUT in its
    place. The command pins /bin/sh, since sshd hands it to the login shell, which may be zsh."""
    probe = f'/usr/bin/python3 -c {shlex.quote(ORB_PROBE)} {shlex.quote(orb)} {bound_s}'
    return '/bin/sh -c ' + shlex.quote(f'ps -axo ppid=,comm=; {probe}; echo @; sysctl -n vm.loadavg')


QUIET_COMMAND = quiet_command()


class SuiteStop(Exception):
    """Stops a suite cleanly before an attempt starts. Not a RuntimeError, so no run's failure handling records it."""

    def __init__(self, reason, record=None):
        super().__init__(reason)
        self.reason, self.record = reason, record or {}


class HostNotQuiet(SuiteStop):
    pass


def foreign_tools(text):
    """{tool: processes} among `ps -axo ppid=,comm=` rows, by exact executable basename, leaving out a system daemon
    tool whose parent is launchd."""
    found = {}
    for line in text.splitlines():
        parent, _, command = line.strip().partition(' ')
        name = os.path.basename(command.strip())
        if name in FOREIGN_TOOLS and not (name in SYSTEM_DAEMON_TOOLS and parent == '1'):
            found[name] = found.get(name, 0) + 1
    return found


def quiet_guard(read, *, sleep=time.sleep, clock=time.monotonic, say=lambda text: None):
    """Waits until one reading of the host shows no foreign tool and a one-minute load of at most QUIET_MAX_LOAD,
    polling every QUIET_POLL_S: up to QUIET_TOOLS_CAP_S while foreign tools run, then up to QUIET_LOAD_CAP_S for the
    load. Returns the wait's record (seconds waited, each tool's most processes seen at once, the load per poll, and how
    many readings OrbStack did not answer within its bound); raises HostNotQuiet when a cap is reached. A reading without
    OrbStack's rows still decides by the macOS rows and the load. It never reads a latency value."""
    started, load_since, seen, trace, orb_timeouts = clock(), None, {}, [], 0
    while True:
        processes, _, load_text = read().partition('\n@\n')
        rows = processes.splitlines()
        if QUIET_ORB_TIMEOUT in rows:
            orb_timeouts += 1
            say(f'OrbStack did not answer within {QUIET_ORB_BOUND_S} s; its machines were not read this time.')
        tools = foreign_tools('\n'.join(row for row in rows if row != QUIET_ORB_TIMEOUT))
        load, elapsed = parse_load(load_text), clock() - started
        trace.append([round(elapsed, 1), load])
        for name, number in tools.items():
            seen[name] = max(seen.get(name, 0), number)
        record = {'quiet_wait_s': round(elapsed, 1), 'foreign_tools': seen, 'load_trace': trace,
                  'orbstack_timeouts': orb_timeouts}
        if not tools and load is not None and load <= QUIET_MAX_LOAD:
            return record
        if tools:
            load_since = None
            if elapsed >= QUIET_TOOLS_CAP_S:
                raise HostNotQuiet(f'foreign build or bench tools ran on the host for {QUIET_TOOLS_CAP_S // 60} '
                                   f'minutes ({", ".join(sorted(tools))})', record)
        else:
            load_since = clock() if load_since is None else load_since
            if clock() - load_since >= QUIET_LOAD_CAP_S:
                raise HostNotQuiet(f'the host load stayed above {QUIET_MAX_LOAD} for {QUIET_LOAD_CAP_S // 60} minutes '
                                   f'(last {load})', record)
        say(f'Host not quiet (tools {sorted(tools) or "none"}, load {load}); waiting.')
        sleep(QUIET_POLL_S)


def host_quiet_guard(host):
    """The guard against `host`, read over SSH, printing while it waits."""
    return quiet_guard(lambda: ssh_text(host, QUIET_COMMAND), say=lambda text: print(text, flush=True))


OS_NAMES = {'Darwin': 'macos', 'Windows': 'windows', 'Windows_NT': 'windows', 'Linux': 'linux'}


def platform_pair(viewer_system, viewer_machine, host_uname):
    """'<viewer os>-<arch>/<host os>', e.g. macos-arm64/macos; the host from `uname -sm`."""
    host = OS_NAMES.get((host_uname.split() or [''])[0], 'unknown')
    return f'{OS_NAMES.get(viewer_system, viewer_system.lower())}-{viewer_machine}/{host}'


# The arm a report records: the RDX app has the one, Direct. A report of the retired Electron viewer may say webrtc.
ARM = 'direct'


def ssh_text(host, command):
    """A short read-only host command's output, or '' when it fails: the run records the gap instead of failing."""
    try:
        return ssh(host, command, timeout=30)
    except (RuntimeError, subprocess.SubprocessError):
        return ''


def host_load(host):
    return parse_load(ssh_text(host, 'sysctl -n vm.loadavg'))


class PathSampling:
    """Samples both ends' sockets during a run (latency_path.py): this Mac for the launched viewer's processes, the host
    over the host sampler's SSH connection, and each end's interface counters at start and end."""

    def __init__(self, host, viewer_pids):
        self.host = host
        self.host_start = ssh_text(host, ' '.join(latency_path.NETSTAT))
        self.local = latency_path.LocalSampler(viewer_pids)

    def finish(self, host_sampler):
        """(viewer samples, host samples), taken while the viewer still runs; they hold addresses in memory only."""
        viewer = self.local.stop()
        host_end = ssh_text(self.host, ' '.join(latency_path.NETSTAT))
        return viewer, latency_path.host_end(host_sampler.path_lines(), self.host_start, host_end)


def render_run_record(report):
    """The arm, platform pair, host load and, when sampled, each end's media socket kind and the path class."""
    load = report.get('host_load') or {}
    text = (f'run: arm={report.get("arm")} platform={report.get("platform_pair")} '
            f'host_load={load.get("start")}/{load.get("end")}')
    hygiene = report.get('path_hygiene')
    if hygiene:
        kinds = hygiene['media_kinds']
        text += (f'  path={hygiene["path_class"]} (viewer {kinds["viewer"]}, host {kinds["host"]}; '
                 f'Wi-Fi MB viewer {hygiene["viewer"]["wifi_mb"]}, host {hygiene["host"]["wifi_mb"]})')
    if 'ice_path' in report:
        ice = report['ice_path'] or {}
        shown = lambda value: '-' if value is None else value  # noqa: E731
        agreement = {True: 'yes', False: 'no'}.get(report.get('path_agreement'), '-')
        text += (f'  ice={shown(ice.get("viewer"))}/{shown(ice.get("host"))} v{shown(ice.get("remote_family"))} '
                 f'agree={agreement} path_changes={report.get("path_changes")}')
    return text


def default_ssh_host():
    return gui_lock.default_ssh_host()


def run_locks(args, host):
    return gui_lock.make_locks(('viewer-gui', 'build-gui'), holder=gui_lock.holder_key(f'latency-bench-{args.label}'),
                               local_dir=args.lock_dir, ssh_host=host)


def runtime_directory():
    """The development viewer's private runtime directory, where the bench writes its requests and reads the journals.
    The app asks `rdx_control::runtime_dir` for it and hands it to the core as its observation directory;
    `rdx_runtime` names it by that rule."""
    return rdx_runtime.runtime_directory('development')


def check_args(args):
    if not re.fullmatch(r'[A-Za-z0-9_.-]{1,32}', args.label):
        raise SystemExit('--label must be a short token such as lan or tailscale')
    refusal = ViewerKind(args).refusal() or sustain_refusal(args) or audio_refusal(args)
    if refusal:
        raise SystemExit(refusal)
    runtime = runtime_directory()
    if not runtime.is_dir():
        raise SystemExit(f'{runtime} does not exist; run the development rdx CLI once first')
    host = args.ssh_host or default_ssh_host()
    if not host:
        raise SystemExit('--ssh-host is required (or set ssh_host in .codex/verification.local.json)')
    return runtime, host


def run_once(args, locks=None):
    """One run: (exit code, report, report path). Holds both GUI locks for the whole run, taking them itself and
    renewing them until it releases them, unless the caller (the suite) already holds them and keeps them renewed."""
    runtime, host = check_args(args)
    wait_until_idle(args)
    sustain = getattr(args, 'sustain', None)
    if getattr(args, 'audio_challenge', False):
        seconds = AUDIO_RUN_SECONDS
    else:
        seconds = sustain + SUSTAIN_ARM_SECONDS if sustain else \
            run_seconds(args.trials, timeout_ms=LAYOUTS[args.pattern]['timeout_ms'], **settle_options(args))
    if locks is not None:
        return measure_when_idle(args, runtime, host, seconds, {'waited_s': 0.0, 'broken': []})
    locks = run_locks(args, host)
    hold = lock_seconds(seconds)
    lock_record = gui_lock.acquire_all(locks, hold)
    try:
        # The in-lock wait below can outlast a hold, so renewal covers it as well as the run.
        with gui_lock.Renewer(locks, hold):
            return measure_when_idle(args, runtime, host, seconds, lock_record)
    finally:
        gui_lock.release_all(locks)


def measure_when_idle(args, runtime, host, seconds, lock_record):
    # A viewer started without taking the lock would still overlap the run.
    wait_until_idle(args)
    if getattr(args, 'audio_challenge', False):
        return measure_audio(args, runtime, host, lock_record)
    if getattr(args, 'sustain', None):
        return measure_sustain(args, runtime, host, lock_record)
    return measure(args, runtime, host, seconds, lock_record)


def settle_options(args):
    return {'settle_ms': getattr(args, 'settle_ms', 0) or 0, 'require_direct': bool(getattr(args, 'require_direct', False))}


def measure(args, runtime, host, seconds, lock_record):
    return with_host_audio(args, host, lambda host_audio: measure_trials(args, runtime, host, seconds, lock_record,
                                                                         host_audio))


def measure_trials(args, runtime, host, seconds, lock_record, host_audio):
    run_id = secrets.token_hex(16)
    timeout_ms = LAYOUTS[args.pattern]['timeout_ms']
    remote_dir = f'$HOME/{args.remote_dir}'
    app, responder_build = ensure_responder(args, host)
    # With --quiet a plain run or a fault suite's run waits for a quiet host here; an A/B suite's attempt already did.
    quiet = host_quiet_guard(host) if getattr(args, 'quiet', False) else None
    log = f'{remote_dir}/responder-{run_id}.jsonl'
    journal_path = runtime / f'latency-probe-{run_id}.jsonl'
    kind = ViewerKind(args)
    caffeinate = responder = host_sampler = viewer_sampler = paths = join = None
    launched, signalled, remaining = set(), [], []
    responder_log = journal_text = ''
    path_samples = None
    parsed, error, cpu = {'events': [], 'closed': None}, None, None
    load_start = viewer_load_start = pair = started = None
    started_epoch = time.time()
    try:
        caffeinate = ssh(host, f'nohup caffeinate -u -t {int(seconds) + 60} >/dev/null 2>&1 </dev/null & echo $!').strip()
        responder = start_responder(host, app, log, args.input, args.pattern, seconds + 60)
        # The app takes its window size as an argument and knows no such key in a request.
        write_request(runtime, build_request(run_id, int(time.time() * 1000), trials=args.trials, input_kind=args.input,
                                             duration_s=seconds, timeout_ms=timeout_ms, **settle_options(args)))
        before = viewer_pids(kind.marker)
        load_start, viewer_load_start = host_load(host), os.getloadavg()[0]
        pair = platform_pair(platform.system(), platform.machine(), ssh_text(host, 'uname -sm'))
        started_epoch = time.time()
        path_sample = getattr(args, 'path_sample', False)
        host_sampler = HostSampler(host, seconds + 60, latency_path.SAMPLE_INTERVAL_S if path_sample else 0)
        viewer_sampler = ViewerSampler(before, kind.is_viewer)
        paths = PathSampling(host, viewer_sampler.pids) if path_sample else None
        join = kind.start(args)
        started = datetime.now(timezone.utc).isoformat(timespec='seconds')
        print(f'Joining; {args.trials} {args.input} trials on the {args.pattern} pattern (up to {int(seconds)} s).', flush=True)
        try:
            parsed = collect(journal_path, run_id, join, time.monotonic() + seconds + 30, launched, before, kind.marker)
        except RuntimeError as failure:
            error = redact_ssh_text(str(failure), host)
    finally:
        ended_epoch = time.time()
        if host_sampler is not None and viewer_sampler is not None:
            cpu = cpu_report(host_sampler, viewer_sampler)
        else:
            if host_sampler is not None:
                with contextlib.suppress(RuntimeError, subprocess.SubprocessError, OSError):
                    host_sampler.stop()
            if viewer_sampler is not None:
                with contextlib.suppress(RuntimeError, OSError):
                    viewer_sampler.stop()
        if paths is not None and host_sampler is not None:
            path_samples = paths.finish(host_sampler)
        elif paths is not None:
            with contextlib.suppress(RuntimeError, subprocess.SubprocessError, OSError):
                paths.local.stop()
        if join is not None:
            join.interrupt()
        signalled, remaining = close_viewers(launched, kind)
        (runtime / REQUEST).unlink(missing_ok=True)
        journal_text = journal_path.read_text() if journal_path.exists() else ''
        journal_path.unlink(missing_ok=True)
        kills = []
        if responder and str(responder.get('pid', '')).isdigit():
            kills.append(f'kill {int(responder["pid"])} 2>/dev/null')
        if caffeinate and caffeinate.isdigit():
            kills.append(f'kill {int(caffeinate)} 2>/dev/null')
        if kills:
            with contextlib.suppress(RuntimeError, subprocess.SubprocessError, OSError):
                ssh(host, '; '.join(kills), check=False, timeout=HOST_COMMAND_SECONDS)
        if responder is not None:
            with contextlib.suppress(RuntimeError, subprocess.SubprocessError, OSError):
                responder_log = ssh(host, f'cat {log} 2>/dev/null; rm -f {log}', check=False, timeout=HOST_COMMAND_SECONDS)
    if journal_text and not parsed['closed']:
        parsed = parse_journal(journal_text, run_id, ignore_partial=True)
    load_end, viewer_load_end = host_load(host), os.getloadavg()[0]
    stages, stages_reason, bottlenecks = fetch_host_stages(host, started_epoch, ended_epoch)
    error = error or display_switch_error(stages)
    summary = summarize(parsed['events'], responder_events(responder_log))
    hygiene = latency_path.path_hygiene(*path_samples, ARM) if path_samples else None
    activity = host_sampler.activity() if host_sampler is not None else None
    ready_keys = ('key', 'active') + tuple(key for key in ('band_fraction', 'band_period_s', 'band_fps') if key in responder)
    report = {'schema_version': 1, 'run_id': run_id, 'label': args.label, 'input': args.input, 'pattern': args.pattern,
              'timeout_ms': timeout_ms, 'trials': args.trials, 'arm': ARM, 'platform_pair': pair,
              'host_load': {'start': load_start, 'end': load_end}, 'path_hygiene': hygiene, **settle_options(args),
              **host_audio_fields(host_audio),
              'viewer_load': {'start': viewer_load_start, 'end': viewer_load_end}, 'quiet': quiet,
              **latency_path.ice_record(parsed['events'], hygiene), 'host_activity': activity,
              'started_at': started, **kind.versions(args), **kind.record(join.text()),
              'responder_ready': {key: responder.get(key) for key in ready_keys}, 'responder_build': responder_build,
              'window_requested': args.window, 'surface': summary['surface'],
              'locks': lock_record, 'host_stages': stages, 'host_stages_reason': stages_reason,
              'host_dm_bottlenecks': bottlenecks, 'cpu': cpu,
              'join_exit': join.exit, 'viewers_signalled': len(signalled), 'viewers_remaining': len(remaining), 'journal_closed': parsed['closed'],
              'error': error, 'summary': summary, 'events': parsed['events'],
              'responder': [event for event in responder_events(responder_log) if event.get('event') != 'toggle']}
    out = Path(args.out_dir)
    out.mkdir(parents=True, exist_ok=True)
    path = out / f'{started.replace(":", "")}-{args.label}.json'
    path.write_text(json.dumps(report, indent=1) + '\n')
    print(render_table(args.label, summary))
    print(render_host_stages(stages, stages_reason))
    print(render_run_record(report))
    print(render_host_activity(activity))
    if bottlenecks:
        print(render_bottlenecks(bottlenecks))
    print(render_cpu(cpu))
    print(f'Report: {path}')
    if error:
        print(f'Run ended early: {error}', file=sys.stderr)
        return 1, report, path
    return 0, report, path


def sustain_refusal(args):
    """Why a sustained run cannot start, or None (also when none was asked for)."""
    seconds = getattr(args, 'sustain', None)
    if seconds is None:
        return None
    if not 1 <= seconds <= SUSTAIN_MAX_SECONDS:
        return f'--sustain takes 1 to {SUSTAIN_MAX_SECONDS} seconds'
    return None


def build_sustain_request(run_id, now_ms, duration_s):
    """The session journal's request: armed for SUSTAIN_ARM_SECONDS, for a journal of `duration_s`."""
    return {'schema_version': 1, 'run_id': run_id, 'expires_at_ms': now_ms + SUSTAIN_ARM_SECONDS * 1000,
            'duration_s': int(duration_s)}


# Two states that date one change within this long of each other (a state is sent again when only its age moved) are one.
QUALITY_CHANGE_MERGE_MS = 250


def quality_changes(events):
    """The changes the host reported in `quality` records, each dated by when it happened (the record's time less the
    host's age of it), a repeated state being one change. A record whose change is `none` reports none."""
    changes = []
    for event in events:
        if event.get('kind') != 'quality' or event.get('change') in (None, 'none'):
            continue
        at = event['observed_at_ms'] - (number(event.get('age_ms')) or 0)
        last = changes[-1] if changes else None
        if last and (last['change'], last['reason']) == (event['change'], event.get('reason')) \
                and abs(at - last['at_ms']) <= QUALITY_CHANGE_MERGE_MS:
            continue
        changes.append({'at_ms': at, 'change': event['change'], 'reason': event.get('reason')})
    return changes


def presenting_time(events):
    """(milliseconds of presenting by 'WxH', the timeline of the size on screen, the first and last frame record's time).
    A presented frame is on screen until the next presented frame of its attempt; a frame never presented ends no
    interval, and nothing is counted across attempts."""
    frames = [event for event in events if event.get('kind') == 'frame' and event.get('width') and event.get('height')]
    shown = [event for event in frames if number(event.get('presented_ms')) is not None]
    by_size, timeline = {}, []
    for event, later in zip(shown, shown[1:] + [None]):
        size = f'{event["width"]}x{event["height"]}'
        if not timeline or timeline[-1]['size'] != size:
            timeline.append({'at_ms': event['observed_at_ms'], 'size': size})
        if later and later.get('attempt') == event.get('attempt'):
            by_size[size] = by_size.get(size, 0.0) + later['presented_ms'] - event['presented_ms']
    span = {'first': frames[0]['observed_at_ms'], 'last': frames[-1]['observed_at_ms']} if frames else None
    return by_size, timeline, span


def quality_summary(events):
    """What the quality controls' rule reads of a sustained run's session journal: the quality records and the changes
    they report, how each attempt ended and when it started, and how long each frame size was on screen."""
    attempts = [event for event in events if event.get('kind') == 'attempt']
    ends = [event.get('reason') for event in attempts if event.get('phase') == 'ended']
    by_size, timeline, span = presenting_time(events)
    return {'records': sum(1 for event in events if event.get('kind') == 'quality'),
            'changes': quality_changes(events), 'attempt_ends': count(ends),
            'attempt_starts_ms': [event['observed_at_ms'] for event in attempts if event.get('phase') == 'offered'],
            'presenting_ms_by_size': by_size, 'size_timeline': timeline, 'frames_span_ms': span}


def sustain_summary(events, memory):
    """A sustained run from its session journal: the intervals between presented frames, the frames dropped (the
    session's count in the last `stats` record that has one, None when no record said), the attempts and the retries
    among them, the states the session went through, and the viewer's memory. A frame that was not presented ends no
    interval."""
    frames = [event for event in events if event.get('kind') == 'frame']
    presented = [event['presented_ms'] for event in frames if number(event.get('presented_ms')) is not None]
    dropped = [event['frames_dropped'] for event in events
               if event.get('kind') == 'stats' and number(event.get('frames_dropped')) is not None]
    attempts = {event['attempt'] for event in events if event.get('kind') == 'attempt' and event.get('attempt') is not None}
    states = [event['state'] + (f' ({event["reason"]})' if event.get('reason') else '')
              for event in events if event.get('kind') == 'state' and isinstance(event.get('state'), str)]
    return {'frames': {'delivered': len(frames), 'presented': len(presented)},
            'presented_interval_ms': distribution([later - earlier for earlier, later in zip(presented, presented[1:])]),
            'frames_dropped': dropped[-1] if dropped else None, 'attempts': len(attempts),
            'retries': max(0, len(attempts) - 1), 'states': states, 'memory_kb': memory,
            'quality': quality_summary(events), 'audio': audio_summary(events)}


def render_sustain(label, summary):
    intervals, memory = summary['presented_interval_ms'], summary['memory_kb']
    spread = (f'p50 {intervals["p50"]:.1f}  p90 {intervals["p90"]:.1f}  p99 {intervals["p99"]:.1f}  max {intervals["max"]:.1f} ms'
              if intervals else 'none')
    dropped = 'unknown' if summary['frames_dropped'] is None else summary['frames_dropped']
    lines = [f'{label}: sustained run',
             f'presented frame interval: {spread}',
             f'frames: delivered {summary["frames"]["delivered"]}, presented {summary["frames"]["presented"]}, '
             f'dropped {dropped}',
             f'attempts {summary["attempts"]}, retries {summary["retries"]}',
             f'viewer memory: {memory.get("start_kb")} kB at start, {memory.get("end_kb")} kB at end']
    if summary.get('audio'):
        lines += render_audio_numbers(summary['audio'])
    return '\n'.join(lines)


def parse_rss(text):
    """Resident memory in kB from `ps -o rss=`, or None."""
    fields = text.split()
    return int(fields[0]) if fields and fields[0].isdigit() else None


def viewer_rss(pid):
    return parse_rss(subprocess.run(['ps', '-o', 'rss=', '-p', str(pid)], capture_output=True, text=True).stdout)


MEMORY_INTERVAL_SECONDS = 5


def collect_sustain(journal_path, run_id, viewer, deadline):
    """Waits for the session journal's closing record. Returns (journal, memory): the viewer's resident memory when
    the journal's first record appeared and at its last sample before the end."""
    first_record = time.monotonic() + FIRST_RECORD_SECONDS
    tailer = JournalTailer(run_id, journal_path)
    memory, sampled = {'start_kb': None, 'end_kb': None}, 0.0
    while time.monotonic() < deadline:
        viewer.pump()
        parsed = tailer.poll_file()
        if not tailer.has_data and time.monotonic() > first_record:
            raise RuntimeError('the viewer did not arm the session journal (not connected, or not a development build '
                               'with the journal)')
        if tailer.has_data and time.monotonic() - sampled >= MEMORY_INTERVAL_SECONDS:
            sampled = time.monotonic()
            resident = viewer_rss(viewer.pid)
            memory['start_kb'] = memory['start_kb'] if memory['start_kb'] is not None else resident
            memory['end_kb'] = resident if resident is not None else memory['end_kb']
        if parsed['closed']:
            return parsed, memory
        ended = viewer.ended_early()
        if ended:
            raise RuntimeError(ended)
    raise RuntimeError('sustained run timed out')


def measure_sustain(args, runtime, host, lock_record):
    return with_host_audio(args, host, lambda host_audio: sustain_run(args, runtime, host, lock_record, host_audio))


def sustain_run(args, runtime, host, lock_record, host_audio):
    """One sustained run of the native viewer: (exit code, report, report path). The responder shows the pattern and
    is sent no input; the viewer writes its session journal for --sustain seconds, and the report is read from it."""
    run_id, seconds, kind = secrets.token_hex(16), args.sustain, ViewerKind(args)
    budget = seconds + SUSTAIN_ARM_SECONDS
    remote_dir = f'$HOME/{args.remote_dir}'
    app, responder_build = ensure_responder(args, host)
    quiet = host_quiet_guard(host) if getattr(args, 'quiet', False) else None
    log = f'{remote_dir}/responder-{run_id}.jsonl'
    journal_path = runtime / f'session-journal-{run_id}.jsonl'
    caffeinate = responder = host_sampler = viewer_sampler = paths = viewer = None
    before, launched, signalled, remaining = set(), set(), [], []
    journal_text = ''
    path_samples = None
    parsed, memory, error, cpu = {'events': [], 'closed': None}, {'start_kb': None, 'end_kb': None}, None, None
    load_start = viewer_load_start = pair = started = None
    try:
        caffeinate = ssh(host, f'nohup caffeinate -u -t {int(budget) + 60} >/dev/null 2>&1 </dev/null & echo $!').strip()
        responder = start_responder(host, app, log, INPUTS[0], args.pattern, budget + 60)
        write_request(runtime, build_sustain_request(run_id, int(time.time() * 1000), seconds), SUSTAIN_REQUEST)
        before = viewer_pids(kind.marker)
        load_start, viewer_load_start = host_load(host), os.getloadavg()[0]
        pair = platform_pair(platform.system(), platform.machine(), ssh_text(host, 'uname -sm'))
        path_sample = getattr(args, 'path_sample', False)
        host_sampler = HostSampler(host, budget + 60, latency_path.SAMPLE_INTERVAL_S if path_sample else 0)
        viewer_sampler = ViewerSampler(before, kind.is_viewer)
        paths = PathSampling(host, viewer_sampler.pids) if path_sample else None
        viewer = kind.start(args)
        started = datetime.now(timezone.utc).isoformat(timespec='seconds')
        print(f'Joining; a sustained run of {seconds} s on the {args.pattern} pattern.', flush=True)
        try:
            parsed, memory = collect_sustain(journal_path, run_id, viewer, time.monotonic() + budget + 30)
        except RuntimeError as failure:
            error = redact_ssh_text(str(failure), host)
    finally:
        if host_sampler is not None and viewer_sampler is not None:
            cpu = cpu_report(host_sampler, viewer_sampler)
        else:
            if host_sampler is not None:
                with contextlib.suppress(RuntimeError, subprocess.SubprocessError, OSError):
                    host_sampler.stop()
            if viewer_sampler is not None:
                with contextlib.suppress(RuntimeError, OSError):
                    viewer_sampler.stop()
        if paths is not None and host_sampler is not None:
            path_samples = paths.finish(host_sampler)
        elif paths is not None:
            with contextlib.suppress(RuntimeError, subprocess.SubprocessError, OSError):
                paths.local.stop()
        if viewer is not None:
            launched = viewer_pids(kind.marker) - before
            viewer.interrupt()
        signalled, remaining = close_viewers(launched, kind)
        (runtime / SUSTAIN_REQUEST).unlink(missing_ok=True)
        journal_text = journal_path.read_text() if journal_path.exists() else ''
        journal_path.unlink(missing_ok=True)
        kills = []
        if responder and str(responder.get('pid', '')).isdigit():
            kills.append(f'kill {int(responder["pid"])} 2>/dev/null')
        if caffeinate and caffeinate.isdigit():
            kills.append(f'kill {int(caffeinate)} 2>/dev/null')
        if responder is not None:
            kills.append(f'rm -f {log}')
        if kills:
            with contextlib.suppress(RuntimeError, subprocess.SubprocessError, OSError):
                ssh(host, '; '.join(kills), check=False, timeout=HOST_COMMAND_SECONDS)
    if journal_text and not parsed['closed']:
        parsed = parse_journal(journal_text, run_id, ignore_partial=True)
    summary = sustain_summary(parsed['events'], memory)
    hygiene = latency_path.path_hygiene(*path_samples, ARM) if path_samples else None
    report = {'schema_version': 1, 'kind': 'sustain', 'run_id': run_id, 'label': args.label, 'pattern': args.pattern,
              'sustain_s': seconds, 'platform_pair': pair, 'quiet': quiet, 'path_hygiene': hygiene,
              **host_audio_fields(host_audio),
              'host_load': {'start': load_start, 'end': host_load(host)},
              'viewer_load': {'start': viewer_load_start, 'end': os.getloadavg()[0]},
              'started_at': started, **kind.versions(args), **kind.record(viewer.text()),
              'responder_build': responder_build, 'window_requested': args.window, 'locks': lock_record, 'cpu': cpu,
              'viewer_exit': viewer.exit, 'viewers_signalled': len(signalled), 'viewers_remaining': len(remaining),
              'journal_closed': parsed['closed'], 'error': error, 'summary': summary,
              # One record a frame would make the report as large as the journal; the summary holds their count.
              'events': [event for event in parsed['events'] if event.get('kind') != 'frame']}
    out = Path(args.out_dir)
    out.mkdir(parents=True, exist_ok=True)
    path = out / f'{started.replace(":", "")}-{args.label}-sustain.json'
    path.write_text(json.dumps(report, indent=1) + '\n')
    print(render_sustain(args.label, summary))
    print(render_cpu(cpu))
    print(f'Report: {path}')
    if error:
        print(f'Run ended early: {error}', file=sys.stderr)
        return 1, report, path
    return 0, report, path


# ---- sound: the host's setting, the audio challenge and the session's numbers of sound --------------------------------

# The sentences `rdx host audio` says of the running host, from its own report (crates/rdx/src/host_audio.rs host_sentence).
HOST_SHARES_SOUND = "The running host shares this computer's sound with the viewers that ask for it."
HOST_SHARES_NO_SOUND = 'The running host shares no sound.'


def parse_host_audio(text):
    """The saved setting, 'on' or 'off', from the first sentence of `rdx host audio`, or None for anything else: a setting
    that cannot be read, or a host that has no such setting. It is what a restore puts back, never what a host does."""
    found = re.match(r'\s*Sound sharing is saved as (on|off)\.', text)
    return found.group(1) if found else None


def parse_running_audio(text):
    """What the running host says of its own sound sharing: 'on' only for the sentence that says it shares sound, 'off'
    only for the one that says it shares none, None for anything else (no host, one that does not follow the setting, an
    older one, one that could not be checked)."""
    if HOST_SHARES_SOUND in text:
        return 'on'
    return 'off' if HOST_SHARES_NO_SOUND in text else None


def host_audio_confirmed(text, wanted):
    """Whether `rdx host audio on|off` says the running host's own report now carries the word asked for. A save with
    no host heard from, or one that has not confirmed, is not confirmed."""
    word = 'shares sound.' if wanted == 'on' else 'shares no sound.'
    return f'its report now says it {word}' in text


def check_host_cli(value):
    if not re.fullmatch(r'[A-Za-z0-9_.-][A-Za-z0-9_./-]*', value) or '..' in value:
        raise SystemExit('--host-cli must be a plain path relative to the host home directory')
    return value


class HostAudio:
    """The host's saved sound-sharing setting for one run. It is read (`rdx host audio` on the host over SSH) and,
    when `wanted` is 'on' or 'off', saved for the run and confirmed by the running host's own report; the previous
    value is put back on every way out of the `with` block, and when entering fails after the change. `setting` is what
    the run measured under: the setting asked for, else the one found, else None when it could not be read. Nothing is
    changed unless a setting was asked for, and a setting that cannot be read is never overwritten, since it could not be
    put back."""

    def __init__(self, host, cli, wanted, *, remote=None, say=None):
        self.host, self.cli, self.wanted = host, cli, wanted
        self.remote = remote or ssh
        self.say = say or (lambda text: print(text, file=sys.stderr, flush=True))
        self.before, self.running, self.is_changed, self.restored = None, None, False, None

    @classmethod
    def for_run(cls, args, host):
        return cls(host, getattr(args, 'host_cli', None) or HOST_CLI, getattr(args, 'host_audio', None))

    def command(self, word=''):
        return f'$HOME/{self.cli} host audio' + (f' {word}' if word else '')

    def ask(self, word=''):
        return self.remote(self.host, self.command(word), timeout=HOST_COMMAND_SECONDS)

    @property
    def setting(self):
        """What the run measured under: the running host's own word, confirmed after a change, else null."""
        return self.running

    @property
    def record(self):
        return {'setting': self.setting, 'asked': self.wanted, 'before': self.before, 'restored': self.restored}

    def __enter__(self):
        try:
            shown = self.ask()
            self.before, self.running = parse_host_audio(shown), parse_running_audio(shown)
        except (RuntimeError, subprocess.TimeoutExpired, OSError):
            self.before = self.running = None
        if self.wanted is None:
            return self
        if self.before == self.wanted:
            # A saved setting says nothing of what the host does: only its own word does.
            if self.running != self.wanted:
                raise RuntimeError(f'the setting is saved as {self.wanted}, but the running host does not say it shares '
                                   f'{"sound" if self.wanted == "on" else "none"} (rdx host audio); it has not followed it')
            return self
        if self.before is None:
            raise RuntimeError(f'the host\'s saved sound-sharing setting could not be read, so --host-audio {self.wanted} '
                               'would have no setting to put back; check `rdx host audio` on the host')
        # Set before the command is sent: one that failed half-way may have saved.
        self.is_changed = True
        self.running = None
        try:
            confirmed = host_audio_confirmed(self.ask(self.wanted), self.wanted)
        except BaseException:
            self.restore()
            raise
        if not confirmed:
            self.restore()
            raise RuntimeError(f'the running host did not confirm sound sharing {self.wanted} (rdx host audio); '
                               'the previous setting was put back')
        self.running = self.wanted
        return self

    def restore(self):
        if not self.is_changed or self.restored:
            return
        try:
            self.ask(self.before)
            self.restored = True
        except (RuntimeError, subprocess.TimeoutExpired, OSError) as error:
            self.restored = False
            self.say(f'The host\'s sound-sharing setting could NOT be put back: run `rdx host audio {self.before}` on the '
                     f'host. ({error})')

    def __exit__(self, *exc):
        self.restore()
        return False


def with_host_audio(args, host, run):
    """`run(host_audio)` under the run's sound-sharing setting: (exit code, report, report path). The report is written
    while the setting is still changed, so once it has been put back the report is written again with what the restore
    did; a run that raised wrote none."""
    with HostAudio.for_run(args, host) as host_audio:
        code, report, path = run(host_audio)
    if report.get('host_audio_run') != host_audio.record:
        report['host_audio_run'] = host_audio.record
        path.write_text(json.dumps(report, indent=1) + '\n')
    return code, report, path


def host_audio_fields(audio):
    """What a report says of the sound-sharing setting its run measured under: latency_compare.py refuses runs that
    differ in `host_audio`, and an unknown one (None) matches nothing."""
    return {'host_audio': audio.setting, 'host_audio_run': audio.record}


def audio_refusal(args):
    """Why an audio-challenge run cannot start, or None (also when none was asked for)."""
    if not getattr(args, 'audio_challenge', False):
        return None
    if getattr(args, 'sustain', None):
        return '--audio-challenge and --sustain are two kinds of run: pick one'
    return None


def check_challenge(challenge):
    """The challenge a viewer's detector takes (scripts/audio_detector.mjs); ValueError for any other."""
    if not isinstance(challenge, dict) or any(challenge.get(key) != value for key, value in AUDIO_CHALLENGE_FIXED.items()):
        raise ValueError('the audio challenge is not one the viewer\'s detector takes (schema 1, 48 kHz stereo, '
                         'amplitude 0.025, 650 ms tones with 150 ms gaps)')
    steps = challenge.get('steps')
    if not isinstance(steps, list) or len(steps) != AUDIO_STEPS or \
            any(not isinstance(step, dict) or sorted(step) != ['left_hz', 'right_hz'] for step in steps):
        raise ValueError(f'the audio challenge needs exactly {AUDIO_STEPS} steps of a left and a right frequency')
    frequencies = sorted(step[side] for step in steps for side in ('left_hz', 'right_hz'))
    if any(type(value) is not int or not AUDIO_HZ[0] <= value <= AUDIO_HZ[1] for value in frequencies):
        raise ValueError(f'the audio challenge\'s frequencies must be whole hertz in {AUDIO_HZ[0]} to {AUDIO_HZ[1]}')
    if any(later - earlier < AUDIO_HZ_APART for earlier, later in zip(frequencies, frequencies[1:])):
        raise ValueError(f'the audio challenge\'s twelve frequencies must be {AUDIO_HZ_APART} Hz apart')


def build_audio_probe_request(run_id, now_ms, duration_s, challenge):
    """The audio probe's request: the six steps, which are all the viewer needs of the challenge (the rest is fixed by
    its schema), armed for `duration_s`."""
    check_challenge(challenge)
    return {'schema_version': 1, 'run_id': run_id, 'expires_at_ms': now_ms + int(duration_s * 1000),
            'steps': [{'left_hz': step['left_hz'], 'right_hz': step['right_hz']} for step in challenge['steps']]}


def stage_challenge(directory):
    """(challenge, wav bytes) from scripts/audio_challenge.mjs, staged into `directory`, which must be private."""
    try:
        subprocess.run(['node', str(AUDIO_CHALLENGE_SCRIPT), 'stage', str(directory)], check=True, capture_output=True,
                       timeout=30)
    except FileNotFoundError as error:
        raise RuntimeError('node is needed to make the audio challenge') from error
    except subprocess.CalledProcessError as error:
        raise RuntimeError(f'the audio challenge could not be made: {error.stderr.decode(errors="replace").strip()}') from error
    directory = Path(directory)
    return json.loads((directory / 'audio-challenge.json').read_text()), (directory / 'audio-challenge.wav').read_bytes()


class HostPlayback:
    """An afplay this run starts on the host and owns. It is started in place of the host's shell (`exec`), so the pid
    the shell printed is afplay's own; it is waited for through the SSH connection that carries it, and stopped by that
    pid alone, after `ps` shows the pid still runs this file. Nothing is ever signalled by name."""

    def __init__(self, host, path, seconds, *, popen=None, remote=None):
        self.host, self.path, self.seconds = host, path, seconds
        self.popen = popen or subprocess.Popen
        self.remote = remote or ssh
        self.process = self.pid = None

    def start(self):
        script = f'echo $$; exec /usr/bin/afplay -v 1 -t {int(self.seconds)} "{self.path}"'
        self.process = self.popen(['ssh', '-o', 'BatchMode=yes', '-o', 'ConnectTimeout=15', self.host, script],
                                  stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        lines = []
        reader = threading.Thread(target=lambda: lines.append(self.process.stdout.readline()), daemon=True)
        reader.start()
        reader.join(PID_WAIT_SECONDS)
        first = lines[0].strip() if lines else ''
        if not first.isdigit():
            self.stop()
            raise RuntimeError('the host did not start afplay (it printed no pid)')
        self.pid = int(first)

    def wait(self, timeout):
        if self.process is not None:
            self.process.wait(timeout)

    def stop(self):
        process = self.process
        if process is None:
            return
        if process.poll() is None and self.pid:
            # A host that stops answering is not waited on: the connection is ended below.
            with contextlib.suppress(subprocess.TimeoutExpired, OSError):
                self.remote(self.host, f'ps -ww -p {self.pid} -o command= | grep -F -e "{self.path}" >/dev/null && kill {self.pid}',
                            check=False, timeout=HOST_COMMAND_SECONDS)
        try:
            process.wait(5)
        except subprocess.TimeoutExpired:
            process.terminate()
            process.wait(5)


def read_journal(text, run_id, otherwise):
    """(parsed journal, whether it could not be read): a journal cut short by a viewer that was ended mid-write is not
    allowed to cost the report; `otherwise` stands in for it."""
    if not text:
        return otherwise, False
    try:
        return parse_journal(text, run_id), False
    except (RuntimeError, ValueError):
        return otherwise, True


def audio_probe_outcome(events):
    """{'armed': whether the probe said the session's sound could play, 'done': its closing record's fields or None}."""
    armed = any(event.get('kind') == 'armed' for event in events)
    done = next((event for event in events if event.get('kind') == 'done'), None)
    return {'armed': armed, 'done': {key: value for key, value in done.items() if key not in ('kind', 'observed_at_ms')}
            if done else None}


def collect_audio(read_journal, run_id, viewer, playback, *, clock=time.monotonic, sleep=time.sleep):
    """Waits on the audio probe's journal: the host starts playing the challenge when the probe says it is armed, and the
    run ends with the probe's `done` record (its parse is returned). A probe that never armed, one that never finished
    and a viewer that exited are errors."""
    began, armed_at = clock(), None
    tailer = JournalTailer(run_id, read_journal if isinstance(read_journal, (str, Path)) else None)
    while True:
        viewer.pump()
        parsed = tailer.poll_file() if tailer.path is not None else tailer.poll_text(read_journal())
        outcome = audio_probe_outcome(parsed['events'])
        if outcome['done']:
            return parsed
        if outcome['armed'] and armed_at is None:
            playback.start()
            armed_at = clock()
        if armed_at is None and not tailer.has_data and clock() - began > FIRST_RECORD_SECONDS:
            raise RuntimeError('the viewer did not arm the audio probe (not connected, or not a development build with '
                               'the probe)')
        if armed_at is None and clock() - began > FIRST_RECORD_SECONDS:
            raise RuntimeError('the session\'s sound never became playable (the host shares none, or no output started)')
        if armed_at is not None and clock() - armed_at > AUDIO_PROOF_SECONDS + 10:
            raise RuntimeError('the audio probe did not finish')
        ended = viewer.ended_early()
        if ended:
            raise RuntimeError(ended)
        sleep(AUDIO_POLL_SECONDS)


AUDIO_COUNTS = ('packets', 'lost', 'recovered', 'late', 'concealed_ms', 'underruns', 'slips', 'bitrate_bps', 'point')


def milliseconds(records, key):
    return distribution([record[key] / 1000 for record in records if number(record.get(key)) is not None])


def audio_summary(events):
    """The session's sound from its journal's `audio` and `audio_stats` records: capture to playout and the buffer's
    delays as distributions in ms, the clock error's largest value, the counts of the last record and the states the
    sound went through. None for a journal with no sound in it."""
    states = [event['state'] for event in events if event.get('kind') == 'audio' and isinstance(event.get('state'), str)]
    stats = [event for event in events if event.get('kind') == 'audio_stats']
    if not states and not stats:
        return None
    measured = [event for event in stats if number(event.get('playout_us')) is not None]
    errors = [event['playout_error_us'] for event in measured if number(event.get('playout_error_us')) is not None]
    return {'states': [state for at, state in enumerate(states) if at == 0 or states[at - 1] != state],
            'capture_to_playout_ms': milliseconds(measured, 'playout_us'),
            'clock_error_ms_max': max(errors) / 1000 if errors else None,
            'target_ms': milliseconds(stats, 'target_us'), 'current_ms': milliseconds(stats, 'current_us'),
            'audio_minus_video_ms': milliseconds(stats, 'offset_us'),
            'last': {key: stats[-1].get(key) for key in AUDIO_COUNTS} if stats else None}


def render_audio_numbers(audio):
    """The lines about the session's sound. What the capture-to-playout number is made of is said where it is shown."""
    playout, last = audio['capture_to_playout_ms'], audio['last'] or {}
    lines = []
    if playout:
        error = audio['clock_error_ms_max']
        lines.append(f'audio capture to playout: p50 {playout["p50"]:.1f}  p90 {playout["p90"]:.1f}  p99 '
                     f'{playout["p99"]:.1f}  max {playout["max"]:.1f} ms (n={playout["n"]}; clock error up to '
                     f'{"unknown" if error is None else f"{error:.1f}"} ms)')
        lines.append('  it includes the output device\'s and stream\'s reported latency; there is no loopback proof of '
                     'when the sound left the speaker')
    else:
        lines.append('audio capture to playout: no record measured it')
    target, current = audio['target_ms'], audio['current_ms']
    if target or current:
        shown = lambda spread: 'none' if not spread else f'{spread["p50"]:.1f}'  # noqa: E731
        lines.append(f'audio buffer: target p50 {shown(target)} ms, level p50 {shown(current)} ms; packets '
                     f'{last.get("packets")}, lost {last.get("lost")}, recovered {last.get("recovered")}, concealed '
                     f'{last.get("concealed_ms")} ms, underruns {last.get("underruns")}')
    return lines


def render_audio(label, summary):
    done = (summary['probe'] or {}).get('done') or {}
    state = done.get('state', 'unknown')
    purity, ratio = done.get('min_purity_milli'), done.get('min_channel_ratio_milli')
    detail = '' if purity is None else f'; purity >= {purity / 1000:.2f}, channel ratio >= {ratio / 1000:.0f}'
    lines = [f'{label}: audio challenge: {state}, {done.get("matched_steps", 0)} of 6 steps heard in order '
             f'({done.get("analyzed_windows", 0)} windows, {done.get("resets", 0)} resets{detail})']
    lines += render_audio_numbers(summary['audio']) if summary['audio'] else ['audio: no sound in the session journal']
    return '\n'.join(lines)


def measure_audio(args, runtime, host, lock_record):
    return with_host_audio(args, host, lambda host_audio: audio_run(args, runtime, host, lock_record, host_audio))


def audio_run(args, runtime, host, lock_record, host_audio):
    """One audio-challenge run of the native viewer: (exit code, report, report path). The challenge is staged on this
    Mac and copied to the host; the viewer is armed with the probe and the session journal, joins, and the host plays the
    challenge once the probe says its sound can play. Everything the run starts is stopped, and everything it wrote is
    removed, on every way out."""
    run_id, kind = secrets.token_hex(16), ViewerKind(args)
    remote_dir = f'$HOME/{args.remote_dir}'
    wav = f'{remote_dir}/audio-challenge-{run_id}.wav'
    probe_path = runtime / f'audio-probe-{run_id}.jsonl'
    session_path = runtime / f'session-journal-{run_id}.jsonl'
    quiet = host_quiet_guard(host) if getattr(args, 'quiet', False) else None
    pair = platform_pair(platform.system(), platform.machine(), ssh_text(host, 'uname -sm'))
    playback = HostPlayback(host, wav, AUDIO_PLAY_SECONDS)
    staging, caffeinate, viewer, launched, before = None, None, None, set(), viewer_pids(kind.marker)
    probe, session, error, started = {'events': [], 'closed': None}, {'events': [], 'closed': None}, None, None
    probe_text = session_text = ''
    try:
        staging = Path(tempfile.mkdtemp(prefix='rdx-audio-challenge-'))
        challenge, wav_bytes = stage_challenge(staging)
        ssh(host, f'mkdir -p {remote_dir} && umask 077 && cat > "{wav}"', stdin=wav_bytes)
        caffeinate = ssh(host, f'nohup caffeinate -u -t {AUDIO_RUN_SECONDS + 60} >/dev/null 2>&1 </dev/null & echo $!').strip()
        now_ms = int(time.time() * 1000)
        write_request(runtime, build_audio_probe_request(run_id, now_ms, AUDIO_RUN_SECONDS, challenge),
                      AUDIO_PROBE_REQUEST)
        write_request(runtime, build_sustain_request(run_id, now_ms, AUDIO_RUN_SECONDS), SUSTAIN_REQUEST)
        viewer = kind.start(args)
        started = datetime.now(timezone.utc).isoformat(timespec='seconds')
        print(f'Joining; the host plays the audio challenge once the viewer\'s sound can play (up to {AUDIO_RUN_SECONDS} s).',
              flush=True)
        probe = collect_audio(probe_path, run_id, viewer, playback)
        # The sound is still playing when the probe has heard all six steps: its last tone and tail follow.
        with contextlib.suppress(subprocess.TimeoutExpired):
            playback.wait(AUDIO_PLAY_SECONDS + 5)
    except (RuntimeError, ValueError, OSError, subprocess.TimeoutExpired) as failure:
        error = redact_ssh_text(str(failure), host)
    finally:
        # What is on this Mac first: nothing asked of the host can keep it from being closed, removed and read.
        if viewer is not None:
            launched = viewer_pids(kind.marker) - before
            viewer.interrupt()
        signalled, remaining = close_viewers(launched, kind)
        for name in (AUDIO_PROBE_REQUEST, SUSTAIN_REQUEST):
            (runtime / name).unlink(missing_ok=True)
        probe_text = probe_path.read_text() if probe_path.exists() else ''
        session_text = session_path.read_text() if session_path.exists() else ''
        probe_path.unlink(missing_ok=True)
        session_path.unlink(missing_ok=True)
        if staging is not None:
            shutil.rmtree(staging, ignore_errors=True)
        playback.stop()
        stop_caffeinate = f'kill {caffeinate} 2>/dev/null' if caffeinate and caffeinate.isdigit() else 'true'
        with contextlib.suppress(subprocess.TimeoutExpired, OSError):
            ssh(host, f'rm -f "{wav}"; {stop_caffeinate}', check=False, timeout=HOST_COMMAND_SECONDS)
    probe, unreadable_probe = read_journal(probe_text, run_id, probe)
    session, unreadable_session = read_journal(session_text, run_id, session)
    error = error or ('a journal could not be read (the viewer ended mid-write, or another run wrote it)'
                      if unreadable_probe or unreadable_session else None)
    summary = {'probe': audio_probe_outcome(probe['events']), 'audio': audio_summary(session['events'])}
    heard = (summary['probe']['done'] or {}).get('state') == 'detected'
    report = {'schema_version': 1, 'kind': 'audio', 'run_id': run_id, 'label': args.label, 'platform_pair': pair,
              'quiet': quiet, **host_audio_fields(host_audio), 'started_at': started,
              **kind.versions(args), **kind.record(viewer.text() if viewer else ''), 'window_requested': args.window,
              'locks': lock_record, 'viewer_exit': viewer.exit if viewer else None, 'viewers_signalled': len(signalled),
              'viewers_remaining': len(remaining), 'probe_closed': probe['closed'], 'journal_closed': session['closed'],
              'error': error, 'summary': summary,
              'events': [event for event in session['events'] if event.get('kind') != 'frame']}
    out = Path(args.out_dir)
    out.mkdir(parents=True, exist_ok=True)
    path = out / f'{(started or datetime.now(timezone.utc).isoformat(timespec="seconds")).replace(":", "")}-{args.label}-audio.json'
    path.write_text(json.dumps(report, indent=1) + '\n')
    print(render_audio(args.label, summary))
    print(f'Report: {path}')
    if error:
        print(f'Run ended early: {error}', file=sys.stderr)
        return 1, report, path
    if not heard:
        print('The audio challenge was not heard in order by the viewer.', file=sys.stderr)
        return 1, report, path
    return 0, report, path


@contextlib.contextmanager
def interruptions_raise():
    """SIGTERM raises SystemExit and SIGINT KeyboardInterrupt, even when the run was started with them ignored, so
    the run's cleanup releases its GUI locks and stops what it started."""
    def stop(signum, frame):
        if signum == signal.SIGINT:
            raise KeyboardInterrupt
        sys.exit(128 + signum)
    previous = {signum: signal.signal(signum, stop) for signum in (signal.SIGINT, signal.SIGTERM)}
    try:
        yield
    finally:
        for signum, handler in previous.items():
            signal.signal(signum, handler)


def run(args):
    with interruptions_raise():
        try:
            return run_once(args)[0]
        except SuiteStop as stop:
            print(f'Run not started: {stop.reason}', file=sys.stderr)
            return 3


def window_arg(value):
    try:
        return parse_window(value)
    except ValueError as error:
        raise argparse.ArgumentTypeError(str(error)) from error


def quality_arg(value):
    try:
        return parse_quality(value)
    except ValueError as error:
        raise argparse.ArgumentTypeError(str(error)) from error


def impair_arg(value):
    try:
        return parse_impair(value)
    except ValueError as error:
        raise argparse.ArgumentTypeError(str(error)) from error


def add_common_arguments(parser, *, target_required=True):
    """Options shared with scripts/latency_suite.py."""
    parser.add_argument('--target', required=target_required, help='rdx join target (LAN IPv4 or Tailscale name); not recorded')
    parser.add_argument('--window', type=window_arg, metavar='WxH',
                        help='ask the viewer for this window size in CSS pixels (480-3840 x 320-2160); needs a viewer '
                             'that accepts the option')
    parser.add_argument('--ssh-host', help='host SSH alias (default: ssh_host in .codex/verification.local.json)')
    # Spotlight skips a directory whose name ends in .noindex, so the responder's bundle is never indexed.
    parser.add_argument('--remote-dir', default='rdx-build/latency.noindex',
                        help='host directory for the responder, relative to home')
    parser.add_argument('--cli', default=str(Path.home() / '.local/bin/rdx'))
    parser.add_argument('--wait-seconds', type=int, default=1200, help='wait this long for another viewer to finish')
    parser.add_argument('--lock-dir', help="this Mac's GUI lock directory (default: see scripts/gui_lock.py)")
    parser.add_argument('--quiet', action='store_true',
                        help='before the run, wait until the host runs no foreign build or bench tool and its load is at '
                             f'most {QUIET_MAX_LOAD} (at most {QUIET_TOOLS_CAP_S // 60} + {QUIET_LOAD_CAP_S // 60} minutes; '
                             'A/B suites always do)')
    parser.add_argument('--path-sample', action='store_true',
                        help='sample both ends\' UDP sockets and interfaces during the run and record the path class '
                             '(scripts/latency_path.py; addresses are never recorded)')
    parser.add_argument('--viewer', choices=VIEWERS, default='native',
                        help='the viewer a run starts: the RDX app, the only one since the Electron viewer was retired')
    parser.add_argument('--viewer-bin', metavar='PATH',
                        help='the absolute path of the RDX app\'s executable, by which its process is also found')
    parser.add_argument('--lan', action='store_true',
                        help='--target is the LAN address of a host this Mac has a saved pairing '
                             'with (the app\'s --lan)')
    parser.add_argument('--inside-tailscale', action='store_true',
                        help='keep media on Tailscale addresses (the app\'s --inside-tailscale)')
    parser.add_argument('--quality', type=quality_arg, metavar='SPEC',
                        help='the app\'s quality flags, as auto|manual and key=value tokens '
                             f'({", ".join(QUALITY_ORDER)}) separated by commas, e.g. manual,scale=100,priority=2; '
                             'passed with --no-remember and recorded in the report, so that runs of other settings are not '
                             'compared. Without it the host\'s remembered settings apply, which a report does not show')
    parser.add_argument('--impair', type=impair_arg, metavar='PROFILE[:AFTER_MS[:session]]',
                        help='impair the viewer\'s Direct link by a simulator profile '
                             f'({", ".join(IMPAIR_PROFILES)}) from AFTER_MS into each attempt, or with :session '
                             'from AFTER_MS after the first attempt, whatever attempts follow (the app\'s '
                             '--fault impair:AFTER_MS:PROFILE[:session]; a development build of the app)')
    parser.add_argument('--route', choices=ROUTES,
                        help='the route the session reports for the Tailscale path (the app\'s '
                             '--fault route:NAME; a development build of the app). A relayed path is given this way')
    parser.add_argument('--host-audio', choices=HOST_AUDIO_SETTINGS,
                        help='save the host\'s sound-sharing setting (rdx host audio on|off) for the run, confirmed by the '
                             'running host, and put the previous one back on every way out. Every run records the setting '
                             'it measured under, and latency_compare.py refuses runs that differ in it')
    parser.add_argument('--host-cli', type=check_host_cli, default=HOST_CLI, metavar='PATH',
                        help='the host\'s rdx, relative to its home (used for the sound-sharing setting)')


def check_remote_dir(value):
    if not re.fullmatch(r'[A-Za-z0-9_-][A-Za-z0-9_./-]*', value) or '..' in value:
        raise SystemExit('--remote-dir must be a plain path relative to the host home directory')


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--label', required=True, help='short token recorded instead of the target, e.g. lan or tailscale')
    parser.add_argument('--trials', type=int, default=100, choices=range(1, 501), metavar='1-500')
    parser.add_argument('--input', choices=INPUTS, default='key')
    parser.add_argument('--pattern', choices=PATTERNS, default='solid',
                        help='solid flips a square; text also swaps a full-display text image with its inverse; busy '
                             'adds a continuously scrolling band')
    parser.add_argument('--out-dir', default=str(ROOT / '.codex/evidence/latency'))
    parser.add_argument('--settle-ms', type=int, default=0, choices=range(0, 60_001), metavar='0-60000',
                        help='wait this long after arming before the first trial (needs a viewer that accepts it)')
    parser.add_argument('--require-direct', action='store_true',
                        help='wait up to 20 s for Direct media to present; a run where it never does ends as a Direct '
                             'failure (needs a viewer that accepts it)')
    parser.add_argument('--sustain', type=int, metavar='SECONDS',
                        help=f'no trials; arm the session journal for this long (at most '
                             f'{SUSTAIN_MAX_SECONDS} s) and report presented frame intervals, drops, attempts and the '
                             'viewer\'s memory')
    parser.add_argument('--audio-challenge', action='store_true',
                        help='no trials; play scripts/audio_challenge.mjs\'s tone challenge on the '
                             'host and report whether the viewer\'s audio probe heard its six stereo steps in order in '
                             'what the device rendered, with the session\'s capture-to-playout numbers')
    add_common_arguments(parser)
    args = parser.parse_args()
    check_remote_dir(args.remote_dir)
    sys.exit(run(args))


if __name__ == '__main__':
    main()
