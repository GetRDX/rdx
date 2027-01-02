// AudioWorklet playout for 48 kHz stereo PCM chunks: a fixed ring buffer with adaptive jitter
// target that keeps playout ~30-50 ms ahead of the speakers, smoothly micro-drains sustained
// excess via 5 ms overlap-add slips instead of locking high or hard-cutting, conceals isolated
// single-packet underruns before widening targetLead, drains cleanly on pause, and supports mute
// without per-packet node allocations.

export const SAMPLE_RATE = 48000;
export const TARGET_LEAD_FRAMES = 2400; // 50 ms at 48 kHz
export const MAX_LEAD_FRAMES = 5760; // 120 ms at 48 kHz
const MIN_ADAPTIVE_LEAD_FRAMES = 1440; // 30 ms on low-jitter links
const MAX_ADAPTIVE_LEAD_FRAMES = 7200; // 150 ms on jittery cellular links
const STEADY_CHUNKS_TO_SHRINK = 40;
const FADE_FRAMES = 240; // 5 ms micro-fade at 48 kHz
const SLIP_FRAMES = 240; // 5 ms overlap-add micro-drain step
const DRAIN_MARGIN_FRAMES = 720; // +15 ms above targetLead starts drain hold
const DRAIN_HOLD_FRAMES = 14400; // 300 ms sustained excess before micro-draining
const DRAIN_INTERVAL_FRAMES = 4800; // 100 ms between 5 ms micro-drains (50 ms/s)
const CONCEAL_MAX_FRAMES = 720; // 15 ms brief concealment for one missing 10 ms packet
const CONCEAL_REPEAT_WINDOW_FRAMES = 24000; // 500 ms: repeated conceals widen targetLead
const CAPACITY = 16384; // power of 2 (~341 ms at 48 kHz)
const MASK = CAPACITY - 1;

export class SoundPlayoutBuffer {
  constructor() {
    this.left = new Float32Array(CAPACITY);
    this.right = new Float32Array(CAPACITY);
    this.read = 0;
    this.write = 0;
    this.buffered = 0;
    this.playing = false;
    this.draining = false;
    this.muted = false;
    this.targetLead = TARGET_LEAD_FRAMES;
    this.steadyChunks = 0;
    this.excessFrames = 0;
    this.slipping = false;
    this.concealing = false;
    this.concealFrames = 0;
    this.pulledFrames = 0;
    this.lastConcealAt = -Infinity;
    this.lastL = 0;
    this.lastR = 0;
    this.fadeInLeft = 0;
    this.fadeOutLeft = 0;
    this.fadeOutL = 0;
    this.fadeOutR = 0;
    this.crossfadeLeft = 0;
    this.crossfadeL = 0;
    this.crossfadeR = 0;
  }

  setMuted(muted) {
    this.muted = Boolean(muted);
  }

  maxLead() {
    return Math.max(MAX_LEAD_FRAMES, this.targetLead * 2 + 960);
  }

  armFadeOut() {
    if (this.lastL !== 0 || this.lastR !== 0) {
      this.fadeOutL = this.lastL;
      this.fadeOutR = this.lastR;
      this.fadeOutLeft = FADE_FRAMES;
    }
  }

  /// Drops 5 ms from the front of the ring using an in-place overlap-add crossfade so sustained
  /// excess collapses smoothly toward `targetLead` without clicks or jarring hard cuts.
  microDrain() {
    if (this.buffered < SLIP_FRAMES * 2) return false;
    for (let k = 0; k < SLIP_FRAMES; k += 1) {
      const fadeIn = (k + 0.5) / SLIP_FRAMES;
      const fadeOut = 1 - fadeIn;
      const fromIdx = (this.read + k) & MASK;
      const intoIdx = (this.read + SLIP_FRAMES + k) & MASK;
      this.left[intoIdx] = this.left[fromIdx] * fadeOut + this.left[intoIdx] * fadeIn;
      this.right[intoIdx] = this.right[fromIdx] * fadeOut + this.right[intoIdx] * fadeIn;
    }
    this.read = (this.read + SLIP_FRAMES) & MASK;
    this.buffered -= SLIP_FRAMES;
    return true;
  }

  push(inLeft, inRight, pause = false) {
    const wasPlaying = this.playing;
    const total = Math.min(inLeft?.length ?? 0, inRight?.length ?? 0);
    let resumedConceal = false;
    if (total > 0) {
      const start = total > CAPACITY ? total - CAPACITY : 0;
      const frames = total - start;
      let trimmed = false;
      if (this.buffered + frames > CAPACITY) {
        const overflow = this.buffered + frames - CAPACITY;
        this.read = (this.read + overflow) & MASK;
        this.buffered -= overflow;
        trimmed = true;
      }
      const first = Math.min(frames, CAPACITY - this.write);
      this.left.set(inLeft.subarray(start, start + first), this.write);
      this.right.set(inRight.subarray(start, start + first), this.write);
      const rest = frames - first;
      if (rest > 0) {
        this.left.set(inLeft.subarray(start + first, start + frames), 0);
        this.right.set(inRight.subarray(start + first, start + frames), 0);
      }
      this.write = (this.write + frames) & MASK;
      this.buffered += frames;
      if (this.buffered > this.maxLead()) {
        const drop = this.buffered - this.targetLead;
        this.read = (this.read + drop) & MASK;
        this.buffered = this.targetLead;
        this.excessFrames = 0;
        this.slipping = false;
        trimmed = true;
      }
      if (this.concealing) {
        resumedConceal = true;
        this.concealing = false;
        this.concealFrames = 0;
        this.fadeOutLeft = 0;
        this.crossfadeL = this.lastL;
        this.crossfadeR = this.lastR;
        this.crossfadeLeft = FADE_FRAMES;
        if (this.pulledFrames - this.lastConcealAt <= CONCEAL_REPEAT_WINDOW_FRAMES) {
          this.steadyChunks = 0;
          this.targetLead = Math.min(MAX_ADAPTIVE_LEAD_FRAMES, this.targetLead + 960);
        }
        this.lastConcealAt = this.pulledFrames;
      } else if (trimmed && this.playing) {
        this.crossfadeL = this.lastL;
        this.crossfadeR = this.lastR;
        this.crossfadeLeft = FADE_FRAMES;
      }
      if (this.playing && !resumedConceal) {
        this.steadyChunks += 1;
        if (this.steadyChunks >= STEADY_CHUNKS_TO_SHRINK) {
          this.steadyChunks = 0;
          if (this.targetLead > MIN_ADAPTIVE_LEAD_FRAMES) {
            this.targetLead = Math.max(MIN_ADAPTIVE_LEAD_FRAMES, this.targetLead - 240);
          }
        }
      }
    }
    if (pause) {
      this.draining = true;
      if (this.buffered > 0) {
        this.playing = true;
      } else if (this.concealing) {
        this.playing = false;
        this.draining = false;
        this.concealing = false;
        this.concealFrames = 0;
      }
    } else {
      this.draining = false;
      if (!this.playing && this.buffered >= this.targetLead) {
        this.playing = true;
      }
    }
    if (!wasPlaying && this.playing) {
      this.fadeOutLeft = 0;
      this.fadeInLeft = FADE_FRAMES;
    }
  }

  pull(outLeft, outRight) {
    const needed = outLeft.length;
    const writeRight = Boolean(outRight && outRight !== outLeft);
    let consumed = 0;

    for (let i = 0; i < needed; i += 1) {
      let l = 0;
      let r = 0;
      this.pulledFrames += 1;
      if (this.playing) {
        if (this.buffered > 0) {
          l = this.left[this.read];
          r = this.right[this.read];
          this.read = (this.read + 1) & MASK;
          this.buffered -= 1;
          consumed += 1;

          if (this.crossfadeLeft > 0) {
            const oldGain = (this.crossfadeLeft - 1) / FADE_FRAMES;
            const newGain = 1 - oldGain;
            l = this.crossfadeL * oldGain + l * newGain;
            r = this.crossfadeR * oldGain + r * newGain;
            this.crossfadeLeft -= 1;
          } else if (this.fadeInLeft > 0) {
            const gain = (FADE_FRAMES - this.fadeInLeft + 1) / FADE_FRAMES;
            l *= gain;
            r *= gain;
            this.fadeInLeft -= 1;
          }
          this.lastL = l;
          this.lastR = r;
          if (this.buffered === 0 && this.draining) {
            this.playing = false;
            this.draining = false;
            this.fadeInLeft = 0;
            this.crossfadeLeft = 0;
            this.excessFrames = 0;
            this.slipping = false;
            this.armFadeOut();
          }
        } else if (!this.concealing) {
          // Single-packet underrun concealment: ramp down smoothly over 5 ms and hold briefly
          // before committing an underrun so isolated drops do not permanently inflate targetLead.
          this.concealing = true;
          this.concealFrames = 1;
          this.fadeInLeft = 0;
          this.crossfadeLeft = 0;
          this.excessFrames = 0;
          this.slipping = false;
          this.armFadeOut();
        } else {
          this.concealFrames += 1;
          if (this.concealFrames >= CONCEAL_MAX_FRAMES) {
            // Sustained underrun past concealment window: rebuffer and widen adaptive jitter target.
            this.playing = false;
            this.draining = false;
            this.concealing = false;
            this.concealFrames = 0;
            this.steadyChunks = 0;
            this.targetLead = Math.min(MAX_ADAPTIVE_LEAD_FRAMES, this.targetLead + 960);
          }
        }
      }

      if ((!this.playing || this.concealing) && this.fadeOutLeft > 0) {
        const gain = (this.fadeOutLeft - 1) / FADE_FRAMES;
        l = this.fadeOutL * gain;
        r = this.fadeOutR * gain;
        this.fadeOutLeft -= 1;
        this.lastL = l;
        this.lastR = r;
      }

      if (this.muted) {
        outLeft[i] = 0;
        if (writeRight) outRight[i] = 0;
      } else {
        outLeft[i] = l;
        if (writeRight) outRight[i] = r;
      }
    }

    // Active micro-drain: once buffered stays > targetLead + 15 ms for > 300 ms, smoothly slip 5 ms
    // every 100 ms until back within 5 ms of targetLead.
    if (this.playing && !this.draining && !this.concealing && consumed > 0) {
      if (this.buffered <= this.targetLead + SLIP_FRAMES) {
        this.slipping = false;
        this.excessFrames = 0;
      } else if (this.slipping || this.buffered > this.targetLead + DRAIN_MARGIN_FRAMES) {
        this.excessFrames += consumed;
        if (this.excessFrames >= DRAIN_HOLD_FRAMES) {
          this.slipping = true;
          if (this.crossfadeLeft === 0 && this.fadeInLeft === 0 && this.microDrain()) {
            this.excessFrames = DRAIN_HOLD_FRAMES - DRAIN_INTERVAL_FRAMES;
          }
        }
      } else {
        this.excessFrames = 0;
      }
    }

    return consumed;
  }

  reset() {
    if (this.playing && !this.concealing) this.armFadeOut();
    this.read = 0;
    this.write = 0;
    this.buffered = 0;
    this.playing = false;
    this.draining = false;
    this.fadeInLeft = 0;
    this.crossfadeLeft = 0;
    this.targetLead = TARGET_LEAD_FRAMES;
    this.steadyChunks = 0;
    this.excessFrames = 0;
    this.slipping = false;
    this.concealing = false;
    this.concealFrames = 0;
    this.lastConcealAt = -Infinity;
  }
}

if (typeof AudioWorkletProcessor !== "undefined" && typeof registerProcessor === "function") {
  class RdxSoundPlayoutProcessor extends AudioWorkletProcessor {
    constructor() {
      super();
      this.buffer = new SoundPlayoutBuffer();
      this.port.onmessage = ({ data }) => {
        if (!data) return;
        if (data.type === "pcm") {
          this.buffer.push(data.left, data.right, Boolean(data.pause));
          if (
            typeof this.port.postMessage === "function" &&
            data.left instanceof Float32Array &&
            data.right instanceof Float32Array &&
            data.left.buffer !== data.right.buffer &&
            data.left.buffer.byteLength > 0 &&
            data.right.buffer.byteLength > 0
          ) {
            this.port.postMessage(
              { type: "recycle", left: data.left, right: data.right },
              [data.left.buffer, data.right.buffer],
            );
          }
        } else if (data.type === "reset") {
          this.buffer.reset();
        } else if (data.type === "mute") {
          this.buffer.setMuted(Boolean(data.muted));
        }
      };
    }

    process(_inputs, outputs) {
      const output = outputs[0];
      if (!output || output.length === 0) return true;
      this.buffer.pull(output[0], output[1] ?? null);
      return true;
    }
  }

  registerProcessor("rdx-sound-playout", RdxSoundPlayoutProcessor);
}
