import { randomBytes } from 'node:crypto';
import { lstatSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
import { createAudioDetector } from './audio_detector.mjs';
export { createAudioDetector };

/** @typedef {import('./audio_detector.mjs').AudioChallenge} AudioChallenge */

/** @param {Uint8Array} [entropy] @returns {AudioChallenge} */
export function createAudioChallenge(entropy = randomBytes(32)) {
  if (!(entropy instanceof Uint8Array) || entropy.length < 16) {
    throw new TypeError('Audio challenge requires at least 16 random bytes');
  }
  const left = [523, 659, 823, 997, 1213, 1451];
  const right = [1747, 1999, 2251, 2539, 2801, 3163];
  let cursor = 0;
  for (const frequencies of [left, right]) {
    for (let index = frequencies.length - 1; index > 0; index -= 1) {
      const selected = entropy[cursor++] % (index + 1);
      [frequencies[index], frequencies[selected]] = [frequencies[selected], frequencies[index]];
    }
  }
  return {
    schema_version: 1,
    sample_rate: 48000,
    channels: 2,
    amplitude: 0.025,
    tone_ms: 650,
    gap_ms: 150,
    lead_ms: 300,
    tail_ms: 300,
    steps: left.map((frequency, index) => (entropy[cursor++] & 1)
      ? { left_hz: right[index], right_hz: frequency }
      : { left_hz: frequency, right_hz: right[index] }),
  };
}

/** @param {AudioChallenge} challenge @returns {Uint8Array} */
export function encodeAudioChallengeWav(challenge) {
  createAudioDetector(challenge, challenge?.sample_rate);
  const framesFor = (milliseconds) => Math.round(milliseconds * challenge.sample_rate / 1000);
  const toneFrames = framesFor(challenge.tone_ms);
  const gapFrames = framesFor(challenge.gap_ms);
  const leadFrames = framesFor(challenge.lead_ms);
  const frameCount = leadFrames + framesFor(challenge.tail_ms)
    + challenge.steps.length * toneFrames + (challenge.steps.length - 1) * gapFrames;
  const dataBytes = frameCount * 4;
  const bytes = new Uint8Array(44 + dataBytes);
  const view = new DataView(bytes.buffer);
  const text = (offset, value) => {
    for (let index = 0; index < value.length; index += 1) bytes[offset + index] = value.charCodeAt(index);
  };
  text(0, 'RIFF');
  view.setUint32(4, 36 + dataBytes, true);
  text(8, 'WAVE');
  text(12, 'fmt ');
  view.setUint32(16, 16, true);
  view.setUint16(20, 1, true);
  view.setUint16(22, 2, true);
  view.setUint32(24, challenge.sample_rate, true);
  view.setUint32(28, challenge.sample_rate * 4, true);
  view.setUint16(32, 4, true);
  view.setUint16(34, 16, true);
  text(36, 'data');
  view.setUint32(40, dataBytes, true);
  const rampFrames = framesFor(8);
  for (let stepIndex = 0; stepIndex < challenge.steps.length; stepIndex += 1) {
    const step = challenge.steps[stepIndex];
    const firstFrame = leadFrames + stepIndex * (toneFrames + gapFrames);
    for (let frame = 0; frame < toneFrames; frame += 1) {
      const envelope = Math.min(1, frame / rampFrames, (toneFrames - 1 - frame) / rampFrames);
      const scale = envelope * challenge.amplitude * 32767;
      const phase = 2 * Math.PI * frame / challenge.sample_rate;
      const offset = 44 + (firstFrame + frame) * 4;
      view.setInt16(offset, Math.round(scale * Math.sin(phase * step.left_hz)), true);
      view.setInt16(offset + 2, Math.round(scale * Math.sin(phase * step.right_hz)), true);
    }
  }
  return bytes;
}

const STAGED = { challenge: 'audio-challenge.json', wav: 'audio-challenge.wav' };

/**
 * Writes a new challenge and its WAV into `directory`, which must be a real directory of this account with mode 0700;
 * each file is created mode 0600 and never over one that is there. For a bench that plays the WAV on a host and arms a
 * viewer's detector with the challenge (scripts/latency_bench.py --audio-challenge).
 * @param {string} directory @param {Uint8Array} [entropy] @returns {{challenge: string, wav: string}}
 */
export function stageAudioChallenge(directory, entropy = randomBytes(32)) {
  let info;
  try {
    info = lstatSync(directory);
  } catch {
    info = undefined;
  }
  if (!info?.isDirectory() || info.uid !== process.getuid() || (info.mode & 0o777) !== 0o700) {
    throw new Error('Audio challenge staging needs a private directory of this account (mode 0700)');
  }
  const challenge = createAudioChallenge(entropy);
  const wav = encodeAudioChallengeWav(challenge);
  writeFileSync(join(directory, STAGED.wav), wav, { flag: 'wx', mode: 0o600 });
  writeFileSync(join(directory, STAGED.challenge), `${JSON.stringify(challenge)}\n`, { flag: 'wx', mode: 0o600 });
  return { ...STAGED };
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [command, directory, ...rest] = process.argv.slice(2);
  if (command !== 'stage' || !directory || rest.length) {
    console.error('usage: audio_challenge.mjs stage DIRECTORY');
    process.exit(2);
  }
  try {
    stageAudioChallenge(directory);
  } catch (error) {
    console.error(error.message);
    process.exit(1);
  }
}
