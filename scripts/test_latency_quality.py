"""Tests for latency_quality.py, which assembles the G2 numbers for latency_decide.py --quality from the instruments'
raw outputs. The fixtures are synthetic outputs in the instruments' formats; the expected numbers are worked out by
hand in the comments."""
import contextlib
import hashlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import latency_decide as decide  # noqa: E402
import latency_quality as quality  # noqa: E402

FIXTURES = Path(__file__).resolve().parent / 'latency/fixtures/quality'
FOUND = '~/rdx-build/webrtc/src/out/rdx-arm64/video_quality_probe'


def inputs(directory=FIXTURES):
    directory = Path(directory)
    return ['--encoder-decided', str(directory / 'encoder-decided-1.jsonl'),
            '--encoder-decided', str(directory / 'encoder-decided-2.jsonl'),
            '--encoder-base', str(directory / 'encoder-base-1.jsonl'), '--encoder-base', str(directory / 'encoder-base-2.jsonl'),
            '--presenter-decided', str(directory / 'presenter-decided-1.json'),
            '--presenter-decided', str(directory / 'presenter-decided-2.json'),
            '--presenter-base', str(directory / 'presenter-base-1.json'),
            '--presenter-base', str(directory / 'presenter-base-2.json'), '--presenter-mac', 'build-mac',
            '--direct-encoder', str(directory / 'direct-1280-1920.jsonl')]


def webrtc(directory=FIXTURES):
    return ['--webrtc', f'1280x828={Path(directory) / "webrtc-1280x828.jsonl"}',
            '--webrtc', f'1920x1240={Path(directory) / "webrtc-1920x1240.jsonl"}']


def assemble(*argv, remote=None):
    """(exit code, QUALITY.json or None, stderr); `remote` answers the build Mac's SSH commands."""
    with tempfile.TemporaryDirectory() as directory:
        out = Path(directory) / 'QUALITY.json'
        errors = io.StringIO()
        with mock.patch.object(quality, 'ssh_output', side_effect=remote or (lambda host, command: None)), \
                contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(errors):
            code = quality.main([*argv, '--out', str(out)])
        return code, json.loads(out.read_text()) if out.exists() else None, errors.getvalue()


def build_mac(found=(FOUND,)):
    """The build Mac over SSH: which probe binaries exist, and a probe binary's hash and mtime."""
    def remote(host, command):
        if 'video_quality_probe' in command and '[ -f' in command:
            return ''.join(f'{path}\n' for path in found) + 'end\n'
        return f'{"ab" * 32}  file\n1790000000\n'
    return remote


class Assembly(unittest.TestCase):
    def probe_binary(self, directory):
        binary = Path(directory) / 'video_quality_probe'
        binary.write_bytes(b'probe')
        return binary

    def test_the_g2_numbers_from_the_instruments_outputs(self):
        with tempfile.TemporaryDirectory() as directory:
            binary = self.probe_binary(directory)
            code, result, errors = assemble(*inputs(), *webrtc(), '--video-quality-probe', str(binary))
        self.assertEqual(code, 0, errors)
        # Encoder: 52.81 - 52.76 and 53.49 - 53.52; patches |1 - 0| at 1188x768 and |2 - 1| at 1920x1240.
        self.assertEqual(result['encoder_settled_psnr_delta_db'], {'1188x768': 0.05, '1920x1240': -0.03})
        self.assertEqual(result['encoder_colour_max_delta'], 1)
        # Presenter: mean(29.81, 29.76) - mean(29.78, 29.78); the grey patch's 126.5 against 128 in the worst pairing.
        self.assertEqual(result['presenter_text_psnr_delta_db'], 0.005)
        self.assertEqual(result['presenter_colour_max_delta'], 1.5)
        # Direct against WebRTC: 52.40 - 48.1 (the last static_after_scroll line) and 53.49 - 47.6.
        self.assertEqual(result['webrtc_psnr_delta_db_by_size'], {'1280x828': 4.3, '1920x1240': 5.89})
        self.assertEqual(result['webrtc_psnr_delta_db'], 5.89)
        self.assertEqual(result['absolute']['encoder']['base'][1]['1920x1240'],
                         {'text_psnr_db_settled': 53.52, 'colour_patch_max_error': [0, 0, 0, 0, 1, 0]})
        sources = result['sources']
        self.assertEqual(sources['runs'], {'encoder': {'decided': 2, 'base': 2}, 'presenter': {'decided': 2, 'base': 2},
                                           'direct_encoder': 1})
        self.assertEqual(sources['presenter_mac'], 'build-mac')
        first = sources['inputs'][0]
        self.assertEqual(first['sha256'], hashlib.sha256((FIXTURES / first['file']).read_bytes()).hexdigest())
        self.assertEqual(len(sources['inputs']), 11)
        [probe] = sources['binaries']
        self.assertEqual((probe['role'], probe['sha256']), ('video_quality_probe', hashlib.sha256(b'probe').hexdigest()))
        self.assertIsInstance(probe['mtime'], int)
        # The evaluator reads the named keys and applies its own thresholds; a sharper Direct passes G2(iii) (revision 3).
        self.assertEqual(decide.quality_gate(result)['reasons'], [])

    def test_the_single_number_is_the_largest_difference_with_its_sign(self):
        with tempfile.TemporaryDirectory() as directory:
            for path in FIXTURES.iterdir():
                Path(directory, path.name).write_text(path.read_text().replace('"text_psnr_db": 48.1', '"text_psnr_db": 53.0')
                                                      .replace('"text_psnr_db": 47.6', '"text_psnr_db": 53.09'))
            binary = self.probe_binary(directory)
            code, result, errors = assemble(*inputs(directory), *webrtc(directory), '--video-quality-probe', str(binary))
        self.assertEqual(code, 0, errors)
        self.assertEqual(result['webrtc_psnr_delta_db_by_size'], {'1280x828': -0.6, '1920x1240': 0.4})
        self.assertEqual(result['webrtc_psnr_delta_db'], -0.6)

    def test_a_missing_field_or_an_unusable_output_is_an_error(self):
        cases = (('encoder-decided-1.jsonl', '"text_psnr_db_settled": 52.81, ', '', 'text_psnr_db_settled'),
                 ('encoder-base-2.jsonl', '"max_qp": 36', '"max_qp": 44', 'max_qp'),
                 ('presenter-base-1.json', '"text_psnr_native": 29.78', '"text_psnr_native": "size 0x0"', 'text_psnr_native'),
                 ('presenter-decided-2.json', '"box": [\n    1236,\n    800\n   ]', '"box": [835, 540]', '1236x800'),
                 ('webrtc-1920x1240.jsonl', 'static_after_scroll', 'static_start', 'static_after_scroll'),
                 ('direct-1280-1920.jsonl', '"width": 1280', '"width": 1188', '1280x828'))
        for name, old, new, message in cases:
            with tempfile.TemporaryDirectory() as directory:
                for path in FIXTURES.iterdir():
                    Path(directory, path.name).write_text(path.read_text())
                target = Path(directory, name)
                self.assertIn(old, target.read_text(), name)
                target.write_text(target.read_text().replace(old, new))
                binary = self.probe_binary(directory)
                code, result, errors = assemble(*inputs(directory), *webrtc(directory), '--video-quality-probe', str(binary))
            self.assertEqual((code, result), (2, None), name)
            self.assertIn(message, errors, name)

    def varied(self, directory, name, *changes):
        for path in FIXTURES.iterdir():
            Path(directory, path.name).write_text(path.read_text())
        target = Path(directory, name)
        for old, replacement in changes:
            self.assertIn(old, target.read_text())
            target.write_text(target.read_text().replace(old, replacement, 1))
        binary = self.probe_binary(directory)
        return assemble(*inputs(directory), *webrtc(directory), '--video-quality-probe', str(binary))

    def test_encoder_runs_that_differ_give_the_worst_delta_over_every_pairing_of_runs(self):
        with tempfile.TemporaryDirectory() as directory:
            # The second r5-base run reads 53.55 at 1920x1240 (the round-6 case) and a patch error of 3 at 1188x768.
            code, result, errors = self.varied(directory, 'encoder-base-2.jsonl', ('53.52', '53.55'),
                                               ('[0, 0, 0, 0, 1, 0]', '[0, 0, 0, 0, 3, 0]'))
        self.assertEqual(code, 0, errors)
        # 1920x1240: 53.49 - 53.52 = -0.03 and 53.49 - 53.55 = -0.06, the worst; 1188x768 is 52.81 - 52.76 in both.
        self.assertEqual(result['encoder_settled_psnr_delta_db'], {'1188x768': 0.05, '1920x1240': -0.06})
        # |1 - 3| at 1188x768 against the second r5-base run.
        self.assertEqual(result['encoder_colour_max_delta'], 2)
        base = result['absolute']['encoder']['base']
        self.assertEqual([run['1920x1240']['text_psnr_db_settled'] for run in base], [53.52, 53.55])
        self.assertEqual(len(result['absolute']['encoder']['decided']), 2)

    def test_the_worst_delta_keeps_its_sign_and_can_fail_the_gate(self):
        with tempfile.TemporaryDirectory() as directory:
            code, result, errors = self.varied(directory, 'encoder-base-2.jsonl', ('52.76', '52.60'))
        self.assertEqual(code, 0, errors)
        # 52.81 - 52.76 = +0.05 and 52.81 - 52.60 = +0.21: the worst case is outside 0.1 dB.
        self.assertEqual(result['encoder_settled_psnr_delta_db']['1188x768'], 0.21)
        self.assertEqual(decide.quality_gate(result)['reasons'], ['encoder text PSNR at 1188x768: +0.21 dB, outside 0.1'])


class WebrtcAvailability(unittest.TestCase):
    """A null Direct-against-WebRTC number passes G2(iii) as written, so it is written only when the build Mac
    provably has no video_quality_probe."""

    def test_null_needs_an_explicit_flag_and_no_probe_at_either_path(self):
        code, result, errors = assemble(*inputs(), '--webrtc-unavailable', '--ssh-host', 'build', remote=build_mac(()))
        self.assertEqual(code, 0, errors)
        self.assertIsNone(result['webrtc_psnr_delta_db'])
        self.assertEqual(result['webrtc_psnr_delta_db_by_size'], {'1280x828': None, '1920x1240': None})
        self.assertEqual(result['sources']['webrtc_unavailable'], {'checked': list(quality.PROBE_PATHS), 'found': []})

    def test_null_is_refused_whenever_a_probe_exists_or_absence_is_not_checked(self):
        cases = ((['--webrtc-unavailable', '--ssh-host', 'build'], build_mac(), 'exists'),
                 (['--webrtc-unavailable'], None, '--ssh-host'),
                 (['--webrtc-unavailable', '--ssh-host', 'build'], lambda host, command: None, 'could not check'),
                 (['--webrtc-unavailable', '--ssh-host', 'build', '--video-quality-probe', FOUND], build_mac(()), 'probe'),
                 (['--ssh-host', 'build'], build_mac(), 'required'),
                 (['--video-quality-probe', FOUND, '--ssh-host', 'build'], build_mac(), 'required'),
                 ([], None, 'required'))
        for extra, remote, message in cases:
            code, result, errors = assemble(*inputs(), *extra, remote=remote)
            self.assertEqual((code, result), (2, None), extra)
            self.assertIn(message, errors, extra)

    def test_outputs_need_the_probe_binary_they_came_from(self):
        code, _, errors = assemble(*inputs(), *webrtc())
        self.assertEqual(code, 2)
        self.assertIn('--video-quality-probe', errors)
        # A binary that is not on this Mac is read on the build Mac.
        elsewhere = '~/rdx-build/webrtc/src/out/rdx-arm64-absent-here/video_quality_probe'
        code, result, errors = assemble(*inputs(), *webrtc(), '--video-quality-probe', elsewhere, '--ssh-host', 'build',
                                        remote=build_mac())
        self.assertEqual(code, 0, errors)
        self.assertEqual(result['sources']['binaries'], [{'role': 'video_quality_probe', 'path': elsewhere,
                                                          'sha256': 'ab' * 32, 'mtime': 1790000000}])


if __name__ == '__main__':
    unittest.main()
