/**
 * @typedef {object} AudioChallenge
 * @property {1} schema_version
 * @property {48000} sample_rate
 * @property {2} channels
 * @property {number} amplitude
 * @property {number} tone_ms
 * @property {number} gap_ms
 * @property {number} lead_ms
 * @property {number} tail_ms
 * @property {{left_hz: number, right_hz: number}[]} steps
 */

/**
 * @typedef {object} AudioDetection
 * @property {boolean} detected
 * @property {number} matched_steps
 * @property {number} total_steps
 * @property {number} analyzed_windows
 * @property {number} resets
 * @property {number} sample_rate
 * @property {2} channels
 * @property {number|null} minimum_purity
 * @property {number|null} minimum_channel_ratio
 */

/**
 * @param {AudioChallenge} challenge
 * @param {number} sampleRate
 * @returns {{consume(left: Float32Array, right: Float32Array): void, result(): AudioDetection}}
 */
export function createAudioDetector(challenge, sampleRate) {
  if (!challenge || challenge.schema_version !== 1 || challenge.sample_rate !== 48000
    || challenge.channels !== 2 || challenge.amplitude !== 0.025 || challenge.tone_ms !== 650
    || challenge.gap_ms !== 150 || challenge.lead_ms !== 300 || challenge.tail_ms !== 300
    || !Array.isArray(challenge.steps) || challenge.steps.length !== 6) {
    throw new TypeError('Invalid audio challenge');
  }
  if (!Number.isInteger(sampleRate) || sampleRate < 44100 || sampleRate > 96000) {
    throw new RangeError('Audio detector sample rate must be between 44100 and 96000 Hz');
  }
  const frequencies = challenge.steps.flatMap((step) => [step?.left_hz, step?.right_hz]);
  if (frequencies.some((frequency) => !Number.isFinite(frequency) || frequency < 400 || frequency > 3500)
    || new Set(frequencies).size !== 12
    || frequencies.some((frequency, index) => frequencies.slice(index + 1)
      .some((other) => Math.abs(frequency - other) < 100))) {
    throw new TypeError('Audio challenge frequencies must be distinct and separated by at least 100 Hz');
  }
  const rotations = frequencies.map((frequency) => {
    const angle = 2 * Math.PI * frequency / sampleRate;
    return { cosine: Math.cos(angle), sine: Math.sin(angle) };
  });
  let matchedSteps = 0;
  let streak = 0;
  let unmatchedWindows = 0;
  let analyzedWindows = 0;
  let resets = 0;
  const summaries = [];
  let streakPurity = 1;
  let streakRatio = Infinity;

  function reset() {
    if (matchedSteps > 0 || streak > 0) resets += 1;
    matchedSteps = 0;
    streak = 0;
    unmatchedWindows = 0;
    summaries.length = 0;
    streakPurity = 1;
    streakRatio = Infinity;
  }

  function spectrum(samples) {
    let meanEnergy = 0;
    for (const sample of samples) {
      if (!Number.isFinite(sample) || Math.abs(sample) > 1) {
        throw new TypeError('Audio detector samples must be finite and normalized');
      }
      meanEnergy += sample * sample;
    }
    meanEnergy /= samples.length;
    const energies = rotations.map((rotation) => {
      let cosine = 1;
      let sine = 0;
      let real = 0;
      let imaginary = 0;
      for (const sample of samples) {
        real += sample * cosine;
        imaginary += sample * sine;
        const nextCosine = cosine * rotation.cosine - sine * rotation.sine;
        sine = sine * rotation.cosine + cosine * rotation.sine;
        cosine = nextCosine;
      }
      return 2 * (real * real + imaginary * imaginary) / (samples.length * samples.length);
    });
    return { meanEnergy, energies };
  }

  function consume(left, right) {
    if (!(left instanceof Float32Array) || !(right instanceof Float32Array)
      || left.length !== 2048 || right.length !== 2048) {
      throw new TypeError('Audio detector requires two 2048-sample Float32Array windows');
    }
    if (matchedSteps === 6) return;
    const channels = [spectrum(left), spectrum(right)];
    analyzedWindows += 1;
    let observedStep = -1;
    let purity = 0;
    let ratio = 0;
    if (channels.every((channel) => channel.meanEnergy >= 1e-9)) {
      for (let stepIndex = 0; stepIndex < 6; stepIndex += 1) {
        const purities = channels.map((channel, side) =>
          channel.energies[stepIndex * 2 + side] / channel.meanEnergy);
        const ratios = channels.map((channel, side) =>
          channel.energies[stepIndex * 2 + side]
          / Math.max(channel.energies[stepIndex * 2 + 1 - side], 1e-12));
        if (purities.every((value) => value >= 0.7) && ratios.every((value) => value > 4)) {
          observedStep = stepIndex;
          purity = Math.min(1, ...purities);
          ratio = Math.min(1e6, ...ratios);
          break;
        }
      }
    }
    if (observedStep !== matchedSteps) {
      streak = 0;
      streakPurity = 1;
      streakRatio = Infinity;
      if (observedStep === matchedSteps - 1 && observedStep >= 0) {
        unmatchedWindows = 0;
        return;
      }
      if (observedStep >= 0) reset();
      else {
        unmatchedWindows += 1;
        if (unmatchedWindows > 12) reset();
      }
      if (observedStep !== 0) return;
    }
    unmatchedWindows = 0;
    streak += 1;
    streakPurity = Math.min(streakPurity, purity);
    streakRatio = Math.min(streakRatio, ratio);
    if (streak === 3) {
      summaries.push({ purity: streakPurity, ratio: streakRatio });
      matchedSteps += 1;
      streak = 0;
      streakPurity = 1;
      streakRatio = Infinity;
    }
  }

  function result() {
    return {
      detected: matchedSteps === 6,
      matched_steps: matchedSteps,
      total_steps: 6,
      analyzed_windows: analyzedWindows,
      resets,
      sample_rate: sampleRate,
      channels: 2,
      minimum_purity: summaries.length ? Math.min(...summaries.map((summary) => summary.purity)) : null,
      minimum_channel_ratio: summaries.length ? Math.min(...summaries.map((summary) => summary.ratio)) : null,
    };
  }
  return { consume, result };
}
