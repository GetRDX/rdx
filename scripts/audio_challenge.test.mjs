import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { chmodSync, mkdtempSync, readFileSync, rmSync, statSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { runInNewContext } from 'node:vm';
import {
  createAudioChallenge, createAudioDetector, encodeAudioChallengeWav, stageAudioChallenge,
} from './audio_challenge.mjs';
import { createAudioDetector as browserAudioDetector } from './audio_detector.mjs';

const challenge = createAudioChallenge(Uint8Array.from({ length: 32 }, (_, index) => index * 7));

function tone(frequency, sampleRate, phase = 0, gain = 1) {
  return Float32Array.from({ length: 2048 }, (_, frame) =>
    challenge.amplitude * gain * Math.sin(2 * Math.PI * frequency * frame / sampleRate + phase));
}

function feedStep(detector, step, { sampleRate = 48000, gain = 1, windows = 5, transform } = {}) {
  for (let index = 0; index < windows; index += 1) {
    const left = tone(step.left_hz, sampleRate, index * 1.71, gain);
    const right = tone(step.right_hz, sampleRate, index * 0.93 + 0.4, gain);
    detector.consume(...(transform ? transform(left, right) : [left, right]));
  }
}

function silence(detector, windows = 1) {
  for (let index = 0; index < windows; index += 1) {
    detector.consume(new Float32Array(2048), new Float32Array(2048));
  }
}

test('challenge entropy changes the sequence without repeated frequencies', () => {
  const other = createAudioChallenge(new Uint8Array(32).fill(255));
  assert.notDeepEqual(challenge.steps, other.steps);
  assert.equal(new Set(challenge.steps.flatMap((step) => [step.left_hz, step.right_hz])).size, 12);
  assert.deepEqual(challenge, createAudioChallenge(Uint8Array.from({ length: 32 }, (_, index) => index * 7)));
  assert.deepEqual(Object.keys(challenge), [
    'schema_version', 'sample_rate', 'channels', 'amplitude', 'tone_ms', 'gap_ms',
    'lead_ms', 'tail_ms', 'steps',
  ]);
  assert.throws(() => createAudioChallenge(new Uint8Array(15)), /random bytes/);
  assert.throws(() => createAudioChallenge(Array(32).fill(1)), /random bytes/);
});

for (const sampleRate of [44100, 48000, 96000]) {
  for (const gain of [0.02, 1, 8]) {
    test(`recognizes ordered stereo with varied phases at ${sampleRate} Hz and gain ${gain}`, () => {
      const detector = createAudioDetector(challenge, sampleRate);
      silence(detector, 4);
      for (const step of challenge.steps) {
        feedStep(detector, step, { sampleRate, gain });
        silence(detector, 3);
      }
      const result = detector.result();
      assert.equal(result.detected, true);
      assert.equal(result.matched_steps, 6);
      assert.equal(result.resets, 0);
      assert.deepEqual(Object.keys(result), [
        'detected', 'matched_steps', 'total_steps', 'analyzed_windows', 'resets',
        'sample_rate', 'channels', 'minimum_purity', 'minimum_channel_ratio',
      ]);
      assert.ok(result.minimum_purity >= 0.7);
      assert.ok(result.minimum_channel_ratio > 4);
      assert.ok(Object.values(result).every((value) => value === null || ['boolean', 'number'].includes(typeof value)));
    });
  }
}

test('silence and unrelated equal-energy tones do not match', () => {
  const detector = createAudioDetector(challenge, 48000);
  silence(detector, 50);
  for (let index = 0; index < 40; index += 1) {
    detector.consume(tone(433, 48000), tone(3391, 48000));
  }
  assert.equal(detector.result().detected, false);
  assert.equal(detector.result().matched_steps, 0);
});

for (const [name, transform] of [
  ['swapped channels', (left, right) => [right, left]],
  ['missing right channel', (left) => [left, new Float32Array(2048)]],
  ['missing left channel', (_, right) => [new Float32Array(2048), right]],
  ['duplicated left channel', (left) => [left, left]],
  ['duplicated right channel', (_, right) => [right, right]],
  ['mono mix', (left, right) => {
    const mixed = left.map((sample, index) => (sample + right[index]) / 2);
    return [mixed, mixed];
  }],
]) {
  test(`rejects ${name}`, () => {
    const detector = createAudioDetector(challenge, 48000);
    for (const step of challenge.steps) feedStep(detector, step, { transform });
    assert.equal(detector.result().detected, false);
    assert.equal(detector.result().matched_steps, 0);
  });
}

test('high energy outside the challenge defeats spectral purity', () => {
  const detector = createAudioDetector(challenge, 48000);
  for (const step of challenge.steps) {
    feedStep(detector, step, {
      transform: (left, right) => [left, right].map((channel) => channel.map((sample, index) =>
        sample + 0.07 * Math.sin(2 * Math.PI * 3379 * index / 48000))),
    });
  }
  assert.equal(detector.result().detected, false);
});

for (const [name, order] of [
  ['reverse order', [5, 4, 3, 2, 1, 0]],
  ['a missing step', [0, 1, 3, 4, 5]],
  ['a transposed middle pair', [0, 2, 1, 3, 4, 5]],
]) {
  test(`rejects ${name}`, () => {
    const detector = createAudioDetector(challenge, 48000);
    for (const index of order) feedStep(detector, challenge.steps[index]);
    assert.equal(detector.result().detected, false);
  });
}

test('a held previous step cannot advance the sequence', () => {
  const detector = createAudioDetector(challenge, 48000);
  feedStep(detector, challenge.steps[0], { windows: 40 });
  assert.equal(detector.result().matched_steps, 1);
  assert.equal(detector.result().detected, false);
});

test('an interruption breaks the three-window consecutive requirement', () => {
  const detector = createAudioDetector(challenge, 48000);
  for (const step of challenge.steps) {
    feedStep(detector, step, { windows: 2 });
    silence(detector);
    feedStep(detector, step, { windows: 2 });
    silence(detector);
  }
  assert.equal(detector.result().matched_steps, 0);
  assert.equal(detector.result().detected, false);
});

test('an extended interruption resets progress and a fresh full sequence can succeed', () => {
  const detector = createAudioDetector(challenge, 48000);
  feedStep(detector, challenge.steps[0]);
  silence(detector, 13);
  assert.equal(detector.result().matched_steps, 0);
  assert.equal(detector.result().resets, 1);
  for (const step of challenge.steps) feedStep(detector, step);
  assert.equal(detector.result().detected, true);
});

test('WAV metadata and synthetic sample schedule agree with detector snapshots', () => {
  const wav = encodeAudioChallengeWav(challenge);
  const view = new DataView(wav.buffer, wav.byteOffset, wav.byteLength);
  assert.equal(new TextDecoder().decode(wav.subarray(0, 4)), 'RIFF');
  assert.equal(new TextDecoder().decode(wav.subarray(8, 12)), 'WAVE');
  assert.equal(view.getUint32(4, true), wav.byteLength - 8);
  assert.equal(view.getUint16(22, true), 2);
  assert.equal(view.getUint32(24, true), 48000);
  assert.equal(view.getUint16(34, true), 16);
  assert.equal(view.getUint32(40, true), 5250 * 48 * 4);
  const detector = createAudioDetector(challenge, 48000);
  const frameCount = (wav.length - 44) / 4;
  for (let start = 0; start + 2048 <= frameCount; start += 2880) {
    const left = new Float32Array(2048);
    const right = new Float32Array(2048);
    for (let frame = 0; frame < 2048; frame += 1) {
      left[frame] = view.getInt16(44 + (start + frame) * 4, true) / 32768;
      right[frame] = view.getInt16(46 + (start + frame) * 4, true) / 32768;
    }
    detector.consume(left, right);
  }
  assert.equal(detector.result().detected, true);
});

test('the detector factory can be serialized without module imports', () => {
  assert.strictEqual(createAudioDetector, browserAudioDetector);
  const factory = runInNewContext(`(${createAudioDetector.toString()})`, { Float32Array });
  const detector = factory(challenge, 48000);
  for (const step of challenge.steps) feedStep(detector, step);
  assert.equal(detector.result().detected, true);
});

test('challenge and frame boundaries reject malformed input', () => {
  for (const invalid of [
    null,
    { ...challenge, amplitude: Infinity },
    { ...challenge, tone_ms: 60_000 },
    { ...challenge, steps: challenge.steps.slice(1) },
    { ...challenge, steps: challenge.steps.map(() => challenge.steps[0]) },
    { ...challenge, steps: [{ left_hz: NaN, right_hz: 2000 }, ...challenge.steps.slice(1)] },
  ]) {
    assert.throws(() => createAudioDetector(invalid, 48000));
    assert.throws(() => encodeAudioChallengeWav(invalid));
  }
  for (const sampleRate of [0, 44000, 96001, Infinity, NaN]) {
    assert.throws(() => createAudioDetector(challenge, sampleRate), /sample rate/);
  }
  const detector = createAudioDetector(challenge, 48000);
  assert.throws(() => detector.consume(new Float32Array(128), new Float32Array(128)), /2048/);
  assert.throws(() => detector.consume(Array(2048).fill(0), new Float32Array(2048)), /Float32Array/);
  const invalidSamples = new Float32Array(2048);
  invalidSamples[1] = NaN;
  assert.throws(() => detector.consume(invalidSamples, new Float32Array(2048)), /finite/);
  assert.equal(detector.result().analyzed_windows, 0);
});

test('staging writes the challenge and its WAV as private files of a private directory, once', () => {
  const directory = mkdtempSync(join(tmpdir(), 'rdx-audio-stage-'));
  try {
    chmodSync(directory, 0o700);
    const staged = stageAudioChallenge(directory, Uint8Array.from({ length: 32 }, (_, index) => index * 7));
    assert.deepEqual(staged, { challenge: 'audio-challenge.json', wav: 'audio-challenge.wav' });
    for (const name of Object.values(staged)) assert.equal(statSync(join(directory, name)).mode & 0o777, 0o600);
    const written = JSON.parse(readFileSync(join(directory, staged.challenge), 'utf8'));
    assert.deepEqual(written, challenge);
    assert.deepEqual(new Uint8Array(readFileSync(join(directory, staged.wav))), encodeAudioChallengeWav(challenge));
    assert.throws(() => stageAudioChallenge(directory), /EEXIST/);
    chmodSync(directory, 0o755);
    assert.throws(() => stageAudioChallenge(directory), /private directory/);
    assert.throws(() => stageAudioChallenge(join(directory, 'missing')), /private directory/);
  } finally {
    rmSync(directory, { recursive: true });
  }
});

test('the command stages into the directory it is given and prints nothing of the challenge', () => {
  const directory = mkdtempSync(join(tmpdir(), 'rdx-audio-stage-'));
  try {
    chmodSync(directory, 0o700);
    const script = fileURLToPath(new URL('./audio_challenge.mjs', import.meta.url));
    const run = (...args) => spawnSync(process.execPath, [script, ...args], { encoding: 'utf8' });
    const staged = run('stage', directory);
    assert.equal(staged.status, 0, staged.stderr);
    assert.equal(staged.stdout, '');
    const written = JSON.parse(readFileSync(join(directory, 'audio-challenge.json'), 'utf8'));
    assert.doesNotThrow(() => createAudioDetector(written, 48000), 'the staged challenge is one a detector takes');
    assert.equal(run('stage', directory).status, 1, 'a second staging is refused');
    assert.equal(run('stage').status, 2);
    assert.equal(run('play', directory).status, 2);
  } finally {
    rmSync(directory, { recursive: true });
  }
});
