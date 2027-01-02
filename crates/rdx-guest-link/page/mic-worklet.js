// AudioWorklet capture for viewer-to-host microphone forwarding: gathers mono PCM from the
// browser's microphone track, linearly resamples to 48 kHz whenever the AudioContext runs at
// another rate, frames 20 ms (960 samples) or 10 ms (480 samples) chunks, computes peak/RMS
// level for the UI meter, and transfers Float32Array chunks off the audio thread.

export const TARGET_SAMPLE_RATE = 48000;
export const FRAME_20MS_SAMPLES = 960;
export const FRAME_10MS_SAMPLES = 480;
export const WORKLET_NAME = "rdx-mic-capture";

function sanitizeSample(value) {
  if (!Number.isFinite(value)) return 0;
  if (value > 1) return 1;
  if (value < -1) return -1;
  return value;
}

function normalizeFrameSamples(samples) {
  return samples === FRAME_10MS_SAMPLES ? FRAME_10MS_SAMPLES : FRAME_20MS_SAMPLES;
}

const MAX_POOL = 16;

export class MicCaptureFramer {
  constructor({ inputSampleRate = TARGET_SAMPLE_RATE, frameSamples = FRAME_20MS_SAMPLES } = {}) {
    this.inputSampleRate =
      Number.isFinite(inputSampleRate) && inputSampleRate > 0 ? inputSampleRate : TARGET_SAMPLE_RATE;
    this.frameSamples = normalizeFrameSamples(frameSamples);
    this.ratio = this.inputSampleRate / TARGET_SAMPLE_RATE;
    this.pool = [];
    this.frame = new Float32Array(this.frameSamples);
    this.filled = 0;
    this.phase = 0;
    this.prevSample = 0;
    this.hasPrev = false;
  }

  acquireFrame(samples) {
    while (this.pool.length > 0) {
      const candidate = this.pool.pop();
      if (
        candidate instanceof Float32Array &&
        candidate.length === samples &&
        candidate.buffer.byteLength >= samples * 4
      ) {
        return candidate;
      }
    }
    return new Float32Array(samples);
  }

  recycle(pcm) {
    if (
      this.pool.length < MAX_POOL &&
      pcm instanceof Float32Array &&
      pcm.length === this.frameSamples &&
      pcm.buffer.byteLength >= this.frameSamples * 4
    ) {
      this.pool.push(pcm);
    }
  }

  setFrameSamples(samples) {
    const next = normalizeFrameSamples(samples);
    if (next === this.frameSamples) return;
    this.frameSamples = next;
    this.pool.length = 0;
    this.frame = new Float32Array(next);
    this.filled = 0;
  }

  reset() {
    this.filled = 0;
    this.phase = 0;
    this.prevSample = 0;
    this.hasPrev = false;
  }

  finishFrame() {
    const pcm = this.frame;
    let peak = 0;
    let sumSq = 0;
    for (let i = 0; i < pcm.length; i += 1) {
      const s = pcm[i];
      const abs = s < 0 ? -s : s;
      if (abs > peak) peak = abs;
      sumSq += s * s;
    }
    const rms = Math.min(1, Math.sqrt(sumSq / pcm.length));
    this.frame = this.acquireFrame(this.frameSamples);
    this.filled = 0;
    return { pcm, peak: Math.min(1, peak), rms };
  }

  push(input) {
    const frames = [];
    if (!input || input.length === 0) return frames;
    const len = input.length;

    if (this.inputSampleRate === TARGET_SAMPLE_RATE) {
      for (let i = 0; i < len; i += 1) {
        this.frame[this.filled] = sanitizeSample(input[i]);
        this.filled += 1;
        if (this.filled === this.frameSamples) {
          frames.push(this.finishFrame());
        }
      }
      return frames;
    }

    if (!this.hasPrev) {
      this.prevSample = sanitizeSample(input[0]);
      this.hasPrev = true;
    }

    let pos = this.phase;
    while (pos < len) {
      const idx = Math.floor(pos);
      const frac = pos - idx;
      const s0 = idx <= 0 ? (idx < 0 ? this.prevSample : sanitizeSample(input[0])) : sanitizeSample(input[idx]);
      let sample;
      if (idx + 1 < len) {
        const s1 = sanitizeSample(input[idx + 1]);
        sample = s0 + (s1 - s0) * frac;
      } else {
        break;
      }
      this.frame[this.filled] = sanitizeSample(sample);
      this.filled += 1;
      if (this.filled === this.frameSamples) {
        frames.push(this.finishFrame());
      }
      pos += this.ratio;
    }
    this.prevSample = sanitizeSample(input[len - 1]);
    this.phase = pos - len;
    return frames;
  }
}

if (typeof AudioWorkletProcessor !== "undefined" && typeof registerProcessor === "function") {
  class RdxMicCaptureProcessor extends AudioWorkletProcessor {
    constructor(options) {
      super();
      const inputRate = typeof sampleRate === "number" && sampleRate > 0 ? sampleRate : TARGET_SAMPLE_RATE;
      const frameSamples = options?.processorOptions?.frameSamples ?? FRAME_20MS_SAMPLES;
      this.framer = new MicCaptureFramer({ inputSampleRate: inputRate, frameSamples });
      this.stopped = false;
      this.port.onmessage = ({ data }) => {
        if (!data) return;
        if (data.type === "recycle") {
          this.framer.recycle(data.pcm);
        } else if (data.type === "config") {
          this.framer.setFrameSamples(data.frameSamples);
        } else if (data.type === "reset") {
          this.framer.reset();
        } else if (data.type === "stop") {
          this.stopped = true;
          this.framer.reset();
        }
      };
    }

    process(inputs) {
      if (this.stopped) return false;
      const channel = inputs[0]?.[0];
      if (!channel || channel.length === 0) return true;
      const chunks = this.framer.push(channel);
      for (let i = 0; i < chunks.length; i += 1) {
        const chunk = chunks[i];
        this.port.postMessage(
          { type: "pcm", pcm: chunk.pcm, peak: chunk.peak, rms: chunk.rms },
          [chunk.pcm.buffer],
        );
      }
      return true;
    }
  }

  registerProcessor(WORKLET_NAME, RdxMicCaptureProcessor);
}
