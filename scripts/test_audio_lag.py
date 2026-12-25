import contextlib
import io
import json
import struct
import sys
import tempfile
import unittest
import wave
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import audio_lag  # noqa: E402

RATE = 48_000


def noise(count, amplitude, seed=7):
    """Deterministic noise: a recording's floor, the same on every run."""
    state, out = seed, []
    for _ in range(count):
        state = (state * 1_103_515_245 + 12_345) % 2**31
        out.append(int((state / 2**31 - 0.5) * 2 * amplitude))
    return out


def heard(sources, seconds=12, floor=60):
    """What a third device records: each (lag_ms, gain) is a copy of the click train that arrives that late."""
    train = audio_lag.click_train(RATE, clicks=10, period_ms=1000, lead_ms=500)
    samples = noise(RATE * seconds, floor)
    for lag_ms, gain in sources:
        shift = RATE * lag_ms // 1000
        for index, value in enumerate(train):
            if index + shift < len(samples):
                samples[index + shift] += int(value * gain)
    return [max(-32768, min(32767, value)) for value in samples]


def wav_file(directory, samples, *, channels=1, width=2, rate=RATE):
    path = Path(directory) / 'recording.wav'
    with wave.open(str(path), 'wb') as target:
        target.setparams((channels, width, rate, 0, 'NONE', 'not compressed'))
        if width == 2:
            frames = struct.pack(f'<{len(samples)}h', *samples)
        else:
            frames = b''.join((value << 8).to_bytes(3, 'little', signed=True) for value in samples)
        target.writeframes(frames)
    return path


class ClickTrain(unittest.TestCase):
    def test_the_train_has_one_burst_per_period_after_the_lead_and_nothing_between(self):
        train = audio_lag.click_train(RATE, clicks=4, period_ms=500, lead_ms=250)
        self.assertEqual(len(train), RATE * (250 + 4 * 500) // 1000)
        loud = [index for index, value in enumerate(train) if abs(value) > 1000]
        # A click is a few loud samples; a gap of a tenth of a second between them starts the next click.
        starts = [index for position, index in enumerate(loud) if position == 0 or index - loud[position - 1] > RATE // 10]
        self.assertEqual([start // (RATE // 1000) for start in starts], [250, 750, 1250, 1750])
        self.assertLessEqual(max(abs(value) for value in train), 32767)

    def test_a_written_train_is_a_mono_16_bit_wav_at_the_stated_rate(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / 'clicks.wav'
            audio_lag.write_click_train(path, clicks=3)
            with wave.open(str(path)) as source:
                self.assertEqual((source.getnchannels(), source.getsampwidth(), source.getframerate()),
                                 (1, 2, RATE))
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
            with self.assertRaises(FileExistsError):
                audio_lag.write_click_train(path, clicks=3)


class Lag(unittest.TestCase):
    def analyze(self, samples, **kwargs):
        with tempfile.TemporaryDirectory() as directory:
            return audio_lag.analyze(wav_file(directory, samples), period_ms=1000, **kwargs)

    def test_the_lag_is_the_delay_of_the_later_copy_behind_the_earlier_one(self):
        for lag_ms in (35, 87, 212, 430):
            with self.subTest(lag_ms=lag_ms):
                result = self.analyze(heard([(0, 1.0), (lag_ms, 0.6)]))
                self.assertAlmostEqual(result['lag_ms'], lag_ms, delta=1.0)
                self.assertGreater(result['confidence'], 0.3)
                self.assertTrue(result['found'])

    def test_which_copy_is_louder_does_not_change_the_lag(self):
        quiet_first = self.analyze(heard([(0, 0.3), (120, 1.0)]))
        self.assertAlmostEqual(quiet_first['lag_ms'], 120, delta=1.0)

    def test_one_copy_alone_has_no_lag(self):
        result = self.analyze(heard([(0, 1.0)]))
        self.assertFalse(result['found'])
        self.assertIsNone(result['lag_ms'])

    def test_a_recording_of_silence_has_no_lag(self):
        self.assertFalse(self.analyze(noise(RATE * 10, 40))['found'])

    def test_a_lag_past_half_a_period_reads_as_the_gap_to_the_next_click(self):
        # 700 ms behind a 1000 ms train is also 300 ms ahead of the next click: the search stops at half a period, so
        # a period must be at least twice the lag it is to measure.
        result = self.analyze(heard([(0, 1.0), (700, 0.6)]))
        self.assertAlmostEqual(result['lag_ms'], 300, delta=1.0)
        self.assertEqual(result['search_ms'], [8, 500])

    def test_a_second_equally_strong_peak_makes_the_answer_ambiguous(self):
        result = self.analyze(heard([(0, 1.0), (90, 0.8), (260, 0.8)]))
        self.assertTrue(result['found'])
        self.assertTrue(result['ambiguous'])

    def test_stereo_and_24_bit_recordings_give_the_same_lag(self):
        mono = heard([(0, 1.0), (150, 0.5)])
        with tempfile.TemporaryDirectory() as directory:
            stereo = [value for sample in mono for value in (sample, 0)]
            result = audio_lag.analyze(wav_file(directory, stereo, channels=2), period_ms=1000)
            self.assertAlmostEqual(result['lag_ms'], 150, delta=1.0)
        with tempfile.TemporaryDirectory() as directory:
            result = audio_lag.analyze(wav_file(directory, mono, width=3), period_ms=1000)
            self.assertAlmostEqual(result['lag_ms'], 150, delta=1.0)

    def test_a_recording_at_another_rate_is_read_at_its_own(self):
        with tempfile.TemporaryDirectory() as directory:
            train = audio_lag.click_train(44_100, clicks=10, period_ms=1000, lead_ms=500)
            samples = noise(44_100 * 12, 60)
            shift = 44_100 * 100 // 1000
            for index, value in enumerate(train):
                samples[index] += value
                samples[index + shift] += value // 2
            result = audio_lag.analyze(wav_file(directory, samples, rate=44_100), period_ms=1000)
            self.assertAlmostEqual(result['lag_ms'], 100, delta=1.0)


    def test_a_rate_that_is_not_a_multiple_of_1000_does_not_stretch_the_lag(self):
        # At 44.1 kHz a hop is 44 samples, 0.9977 ms: counted as a millisecond, 400 ms would read as 400.9.
        with tempfile.TemporaryDirectory() as directory:
            train = audio_lag.click_train(44_100, clicks=10, period_ms=1000, lead_ms=500)
            samples = noise(44_100 * 12, 60)
            shift = 44_100 * 400 // 1000
            for index, value in enumerate(train):
                samples[index] += value
                samples[index + shift] += value // 2
            result = audio_lag.analyze(wav_file(directory, samples, rate=44_100), period_ms=1000)
            self.assertAlmostEqual(result['lag_ms'], 400, delta=0.5)


class Refusals(unittest.TestCase):
    def test_a_file_that_is_not_a_pcm_wav_is_refused(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / 'recording.wav'
            path.write_bytes(b'not a wav')
            with self.assertRaisesRegex(ValueError, 'PCM WAV'):
                audio_lag.analyze(path, period_ms=1000)

    def test_a_recording_shorter_than_three_periods_is_refused(self):
        with tempfile.TemporaryDirectory() as directory:
            path = wav_file(directory, noise(RATE * 2, 50))
            with self.assertRaisesRegex(ValueError, 'three periods'):
                audio_lag.analyze(path, period_ms=1000)

    def test_periods_the_search_cannot_use_are_refused(self):
        with tempfile.TemporaryDirectory() as directory:
            path = wav_file(directory, noise(RATE * 12, 50))
            for period_ms in (10, 20_000):
                with self.subTest(period_ms=period_ms), self.assertRaisesRegex(ValueError, 'period'):
                    audio_lag.analyze(path, period_ms=period_ms)


class Command(unittest.TestCase):
    def run_main(self, *argv):
        out = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(out):
            code = audio_lag.main(list(argv))
        return code, out.getvalue()

    def test_generate_writes_the_train_and_analyze_reports_the_lag_in_words_and_in_json(self):
        with tempfile.TemporaryDirectory() as directory:
            train = Path(directory) / 'clicks.wav'
            self.assertEqual(self.run_main('generate', str(train), '--clicks', '10')[0], 0)
            self.assertTrue(train.is_file())
            recording = wav_file(directory, heard([(0, 1.0), (64, 0.7)]))
            code, text = self.run_main('analyze', str(recording), '--period-ms', '1000')
            self.assertEqual(code, 0)
            self.assertIn('64', text)
            self.assertIn('behind', text)
            code, text = self.run_main('analyze', str(recording), '--period-ms', '1000', '--json')
            self.assertEqual(code, 0)
            self.assertAlmostEqual(json.loads(text)['lag_ms'], 64, delta=1.0)

    def test_no_lag_found_exits_1_and_says_so(self):
        with tempfile.TemporaryDirectory() as directory:
            recording = wav_file(directory, heard([(0, 1.0)]))
            code, text = self.run_main('analyze', str(recording), '--period-ms', '1000')
            self.assertEqual(code, 1)
            self.assertIn('no second copy', text)

    def test_a_refused_recording_exits_2_with_the_reason(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / 'recording.wav'
            path.write_bytes(b'junk')
            code, text = self.run_main('analyze', str(path))
            self.assertEqual(code, 2)
            self.assertIn('PCM WAV', text)


if __name__ == '__main__':
    unittest.main()
