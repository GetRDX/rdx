#!/usr/bin/env python3
"""How far the viewer's sound trails the host's own output, from a recording of both.

The method of the Direct audio design (docs/superpowers/specs/2026-10-07-direct-audio-design.md, section 11): the
host plays a synthetic click train on its own output (`generate` makes the file; play it with an afplay the run owns)
while the viewer plays the session's sound, and a third device records both. The recording holds each click twice, the host's and the viewer's, the viewer's later. `analyze`
reports that delay by cross-correlating the recording's click envelope with itself: the train repeats every period,
so the strongest peak after the central lobe is the delay between the two copies.

The recording holds only clicks. It belongs in ignored evidence and is never committed.

What the number includes: everything between the host's speaker and the viewer's speaker (capture, encode, network,
the viewer's buffer and device) and the difference in the sound's flight to the recording device, about 3 ms a metre.
Place the device so that the two sources are about as far from it.
"""
import argparse
import json
import math
import os
import struct
import sys
import wave
from pathlib import Path

RATE = 48_000
CLICK_HZ = 3_000
# A click decays to nothing within a few milliseconds (eight time constants are written).
CLICK_DECAY_MS = 0.4
CLICK_PEAK = 0.8
# The click's own width: the search starts past the central lobe of the autocorrelation.
MIN_LAG_MS = 8
# A peak below this share of the envelope's own energy is noise.
MIN_CONFIDENCE = 0.1
# A second peak this close to the best makes the answer ambiguous.
AMBIGUOUS_SHARE = 0.8
# Peaks within this of one another are one peak.
PEAK_WIDTH_MS = 4
# Samples of the envelope below this share of its maximum are silence and cost nothing to correlate.
ACTIVE_SHARE = 0.05
MIN_PERIODS = 3
MIN_PERIOD_MS = 100
MAX_PERIOD_MS = 10_000


def click_train(rate=RATE, *, clicks=20, period_ms=1000, lead_ms=500):
    """Mono 16-bit samples: `clicks` decaying bursts, `period_ms` apart, the first at `lead_ms`."""
    total = rate * (lead_ms + clicks * period_ms) // 1000
    samples = [0] * total
    length = int(rate * CLICK_DECAY_MS / 1000 * 8)
    for click in range(clicks):
        start = rate * (lead_ms + click * period_ms) // 1000
        for offset in range(length):
            envelope = math.exp(-offset / (rate * CLICK_DECAY_MS / 1000))
            wave_value = math.sin(2 * math.pi * CLICK_HZ * offset / rate)
            samples[start + offset] = int(CLICK_PEAK * 32767 * envelope * wave_value)
    return samples


def write_click_train(path, **options):
    """Writes the train as a mono 16-bit WAV, mode 0600, never over a file that is there."""
    rate = options.pop('rate', RATE)
    samples = click_train(rate, **options)
    descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    with os.fdopen(descriptor, 'wb') as handle, wave.open(handle, 'wb') as target:
        target.setnchannels(1)
        target.setsampwidth(2)
        target.setframerate(rate)
        target.writeframes(struct.pack(f'<{len(samples)}h', *samples))


def read_recording(path):
    """(rate, samples): one value a frame, the loudest channel's magnitude as a fraction of full scale."""
    try:
        with wave.open(str(path), 'rb') as source:
            channels, width, rate = source.getnchannels(), source.getsampwidth(), source.getframerate()
            data = source.readframes(source.getnframes())
    except (wave.Error, EOFError) as error:
        raise ValueError(f'{path} is not a PCM WAV file ({error})') from error
    if width not in (2, 3, 4):
        raise ValueError(f'{path} is not a PCM WAV file this reads: 16, 24 or 32 bits, not {8 * width}')
    frames = len(data) // (width * channels)
    scale = float(2 ** (8 * width - 1))
    if width == 2:
        values = struct.unpack(f'<{frames * channels}h', data[:frames * channels * 2])
    elif width == 4:
        values = struct.unpack(f'<{frames * channels}i', data[:frames * channels * 4])
    else:
        values = [int.from_bytes(data[at:at + 3], 'little', signed=True) for at in range(0, frames * channels * 3, 3)]
    loudest = [max(abs(values[at + channel]) for channel in range(channels)) / scale
               for at in range(0, frames * channels, channels)]
    return rate, loudest


def envelope(samples, rate):
    """The loudest sample in each millisecond, less twice the recording's usual level: a click stands well above a
    room's floor, and a floor that is left in would correlate with itself at every lag."""
    hop = max(1, rate // 1000)
    loudest = [max(samples[at:at + hop]) for at in range(0, len(samples) - hop + 1, hop)]
    floor = 2 * sorted(loudest)[len(loudest) // 2]
    return [max(0.0, value - floor) for value in loudest]


def correlation(values, lags):
    """R(lag), summed over the active samples only: the envelope of a click train is silence between its clicks."""
    peak = max(values, default=0.0)
    active = [(at, value) for at, value in enumerate(values) if value > ACTIVE_SHARE * peak]
    energy = sum(value * value for _, value in active)
    result = {}
    for lag in lags:
        total = 0.0
        for at, value in active:
            later = at + lag
            if later < len(values):
                total += value * values[later]
        result[lag] = total
    return energy, result


def peaks(scores, width):
    """(lag, score) of the local maxima, highest first, keeping one of any that lie within `width` of a higher one."""
    ordered = sorted(scores.items(), key=lambda item: (-item[1], item[0]))
    kept = []
    for lag, score in ordered:
        if score > 0 and all(abs(lag - other) > width for other, _ in kept):
            kept.append((lag, score))
    return kept


def refined(scores, lag):
    """The peak's place between the envelope's samples, from a parabola through it and its neighbours."""
    before, after = scores.get(lag - 1), scores.get(lag + 1)
    if before is None or after is None:
        return float(lag)
    curve = before - 2 * scores[lag] + after
    return lag + (0.5 * (before - after) / curve if curve < 0 else 0.0)


def analyze(path, *, period_ms=1000):
    """The lag found in a recording of two copies of a click train of `period_ms`. A dict: `found`, `lag_ms` (None
    when none was found), `confidence` (the peak's share of the envelope's own energy), `ambiguous` (a second peak
    nearly as strong), `search_ms` (the lags looked at) and the recording's length."""
    if not MIN_PERIOD_MS <= period_ms <= MAX_PERIOD_MS:
        raise ValueError(f'the click period must be {MIN_PERIOD_MS} to {MAX_PERIOD_MS} ms, not {period_ms}')
    rate, samples = read_recording(path)
    if len(samples) < rate * period_ms * MIN_PERIODS // 1000:
        raise ValueError(f'the recording is shorter than three periods of {period_ms} ms')
    values = envelope(samples, rate)
    search = (MIN_LAG_MS, period_ms // 2)
    # The envelope has one value per hop of rate // 1000 samples, which is not a millisecond unless the rate is a
    # multiple of 1000: lags are counted in hops and told in milliseconds.
    hop_ms = max(1, rate // 1000) * 1000 / rate
    low, high = math.ceil(search[0] / hop_ms), int(search[1] / hop_ms)
    wide = max(1, round(PEAK_WIDTH_MS / hop_ms))
    energy, scores = correlation(values, range(low - 1, high + 2))
    found = peaks({lag: score for lag, score in scores.items() if low <= lag <= high}, wide)
    base = {'found': False, 'lag_ms': None, 'confidence': 0.0, 'ambiguous': False, 'search_ms': list(search),
            'seconds': round(len(samples) / rate, 1)}
    if not found or energy <= 0:
        return base
    best, score = found[0]
    confidence = score / energy
    if confidence < MIN_CONFIDENCE:
        return {**base, 'confidence': round(confidence, 3)}
    ambiguous = len(found) > 1 and found[1][1] >= AMBIGUOUS_SHARE * score
    return {**base, 'found': True, 'lag_ms': round(refined(scores, best) * hop_ms, 1), 'confidence': round(confidence, 3),
            'ambiguous': ambiguous}


def describe(result):
    if not result['found']:
        return ('no second copy of the clicks was found: only one source was heard, the recording is too quiet, or the '
                f'delay is outside {result["search_ms"][0]} to {result["search_ms"][1]} ms')
    text = (f'the viewer\'s sound is {result["lag_ms"]:.1f} ms behind the host\'s own output '
            f'(cross-correlation of the click envelopes, confidence {result["confidence"]:.2f}, over '
            f'{result["seconds"]} s). It includes the difference in the sound\'s flight from each speaker to the '
            f'recording device.')
    if result['ambiguous']:
        text += ' A second peak is nearly as strong: the answer is ambiguous; check the setup and record again.'
    return text


def parser():
    top = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = top.add_subparsers(dest='command', required=True)
    make = commands.add_parser('generate', help='write the click train the host plays')
    make.add_argument('out', help='the WAV file to write (it must not exist)')
    make.add_argument('--clicks', type=int, default=20)
    make.add_argument('--period-ms', type=int, default=1000)
    read = commands.add_parser('analyze', help='report the lag in a recording of both copies')
    read.add_argument('recording')
    read.add_argument('--period-ms', type=int, default=1000, help='the train\'s period; at least twice the lag')
    read.add_argument('--json', action='store_true')
    return top


def main(argv=None):
    """Exit status: 0 a lag was found, 1 none was, 2 the input was refused."""
    args = parser().parse_args(argv)
    try:
        if args.command == 'generate':
            write_click_train(args.out, clicks=args.clicks, period_ms=args.period_ms)
            return 0
        result = analyze(args.recording, period_ms=args.period_ms)
    except (ValueError, OSError) as error:
        print(f'audio_lag: {error}', file=sys.stderr)
        return 2
    print(json.dumps(result) if args.json else describe(result))
    return 0 if result['found'] else 1


if __name__ == '__main__':
    sys.exit(main())
