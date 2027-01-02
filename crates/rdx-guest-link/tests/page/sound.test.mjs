// AudioWorklet playout (`page/sound-worklet.js`) and `page/sound.js` worklet, fade, mute, and interleaved AudioData tests.
import assert from "node:assert/strict";
import { test } from "node:test";

import { createSound } from "../../page/sound.js";
import { MAX_LEAD_FRAMES, SoundPlayoutBuffer, TARGET_LEAD_FRAMES } from "../../page/sound-worklet.js";

const flush = () => new Promise((resolve) => setImmediate(resolve));

function render(buffer, quanta = 1) {
  const left = new Float32Array(128 * quanta);
  const right = new Float32Array(128 * quanta);
  for (let q = 0; q < quanta; q += 1) {
    const outL = new Float32Array(128);
    const outR = new Float32Array(128);
    buffer.pull(outL, outR);
    left.set(outL, q * 128);
    right.set(outR, q * 128);
  }
  return { left, right };
}

test("SoundPlayoutBuffer pre-buffers to 50 ms lead, fades in over 5 ms, and fades out smoothly on underrun", () => {
  const buf = new SoundPlayoutBuffer();
  const push = (frames, l, r, pause = false) =>
    buf.push(new Float32Array(frames).fill(l), new Float32Array(frames).fill(r), pause);

  // 4 packets (40 ms = 1920 frames) is below TARGET_LEAD_FRAMES (2400) -> silence.
  for (let i = 0; i < 4; i += 1) push(480, 0.8, -0.4);
  const waiting = render(buf, 1);
  assert.ok(waiting.left.every((s) => s === 0), "waits until 50 ms target lead before playing");

  // 5th packet reaches 2400 frames -> starts with a 240-sample (5 ms) linear fade-in.
  push(480, 0.8, -0.4);
  const started = render(buf, 2); // 256 samples covers the full 240-sample fade-in
  assert.ok(Math.abs(started.left[0] - 0.8 * (1 / 240)) < 1e-6, "starts gently from 1/240");
  assert.ok(started.left[119] > 0.39 && started.left[119] < 0.41, "midpoint of 5 ms fade-in");
  assert.ok(Math.abs(started.left[239] - 0.8) < 1e-6, "reaches full amplitude at sample 240");
  assert.ok(Math.abs(started.right[239] - -0.4) < 1e-6, "right channel keeps its own samples");

  // Drain the rest of the 2400 frames (2400 - 256 = 2144 -> 16 quanta = 2048, plus 96 into quantum 17)
  // and verify the underrun ramps smoothly down over 240 samples instead of clicking to 0.
  render(buf, 16);
  const underrun = render(buf, 3); // 384 samples: 96 full + 240 fade-out + 48 silence
  assert.ok(Math.abs(underrun.left[95] - 0.8) < 1e-6, "last buffered sample at full level");
  assert.ok(Math.abs(underrun.left[96] - 0.8 * (239 / 240)) < 1e-5, "first underrun sample ramps down smoothly");
  assert.ok(underrun.left[96 + 120] > 0.38 && underrun.left[96 + 120] < 0.42, "midway through 5 ms underrun fade");
  assert.equal(underrun.left[96 + 239], 0, "reaches exact zero at end of 5 ms fade");
  assert.equal(underrun.left[383], 0, "stays silent after fade");
});

test("SoundPlayoutBuffer trims overrun bursts with a 5 ms crossfade, drains on pause, and supports mute and reset", () => {
  const buf = new SoundPlayoutBuffer();
  const push = (frames, l, r, pause = false) =>
    buf.push(new Float32Array(frames).fill(l), new Float32Array(frames).fill(r), pause);

  // Push 5 packets of +0.5 to start playback and advance past fade-in.
  for (let i = 0; i < 5; i += 1) push(480, 0.5, 0.5);
  render(buf, 2);

  // Burst past MAX_LEAD_FRAMES (5760) of -0.5 -> trims back to TARGET_LEAD_FRAMES with crossfade.
  for (let i = 0; i < 12; i += 1) push(480, -0.5, -0.5);
  assert.ok(buf.buffered <= MAX_LEAD_FRAMES, `bounded ring depth: ${buf.buffered}`);
  const afterTrim = render(buf, 2);
  assert.ok(afterTrim.left[0] > 0.45 && afterTrim.left[0] < 0.5, `crossfade starts near +0.5, got ${afterTrim.left[0]}`);
  assert.ok(Math.abs(afterTrim.left[240] - -0.5) < 1e-6, "crossfade completes to new audio after 5 ms");

  // Mute outputs silence while still draining buffered samples.
  buf.setMuted(true);
  const beforeMute = buf.buffered;
  const muted = render(buf, 1);
  assert.ok(muted.left.every((s) => s === 0) && muted.right.every((s) => s === 0));
  assert.equal(buf.buffered, beforeMute - 128, "muted playback still advances the ring");

  // Reset clears the ring and fades out smoothly when unmuted.
  buf.setMuted(false);
  buf.reset();
  assert.equal(buf.buffered, 0);
  render(buf, 3);

  // Pause drains a short stretch even below TARGET_LEAD_FRAMES, then resyncs freshly.
  push(480, 0.6, -0.6, true);
  const drained = render(buf, 4); // 512 samples: 480 audio + fade-out
  assert.ok(Math.abs(drained.left[239] - 0.6) < 1e-6);
  assert.ok(Math.abs(drained.right[239] - -0.6) < 1e-6);
  push(480, 0.3, 0.3, false);
  const resync = render(buf, 3);
  assert.equal(resync.left[383], 0, "resyncs to TARGET_LEAD after pause");
});

test("RdxSoundPlayoutProcessor registers under rdx-sound-playout and handles pcm, mute, and reset messages", async () => {
  let ProcessorClass = null;
  const prevBase = globalThis.AudioWorkletProcessor;
  const prevRegister = globalThis.registerProcessor;
  try {
    globalThis.AudioWorkletProcessor = class AudioWorkletProcessor {
      constructor() {
        this.port = { onmessage: null };
      }
    };
    globalThis.registerProcessor = (name, ctor) => {
      assert.equal(name, "rdx-sound-playout");
      ProcessorClass = ctor;
    };
    await import(`../../page/sound-worklet.js?worklet-test=${Date.now()}`);
    assert.ok(ProcessorClass, "registers rdx-sound-playout");
    const proc = new ProcessorClass();
    proc.port.onmessage({
      data: {
        type: "pcm",
        left: new Float32Array(480).fill(0.5),
        right: new Float32Array(480).fill(-0.5),
        pause: true,
      },
    });
    const outL = new Float32Array(128);
    const outR = new Float32Array(128);
    assert.equal(proc.process([], [[outL, outR]]), true);
    assert.ok(outL[127] > 0.25 && outR[127] < -0.25);

    proc.port.onmessage({ data: { type: "mute", muted: true } });
    assert.equal(proc.process([], [[outL, outR]]), true);
    assert.ok(outL.every((s) => s === 0) && outR.every((s) => s === 0));

    proc.port.onmessage({ data: { type: "reset" } });
    assert.equal(proc.buffer.buffered, 0);
  } finally {
    globalThis.AudioWorkletProcessor = prevBase;
    globalThis.registerProcessor = prevRegister;
  }
});

test("createSound wires GainNode mute, transfers PCM to sound-worklet.js, and de-interleaves non-planar AudioData without throwing", async () => {
  const posted = [];
  const gains = [];
  const loadedUrls = [];
  class Decoder {
    constructor({ output, error }) {
      Object.assign(this, { output, error, decodeQueueSize: 0, state: "unconfigured" });
    }
    configure() { this.state = "configured"; }
    reset() { this.state = "unconfigured"; }
    close() { this.state = "closed"; }
    decode() {
      this.output({
        format: "f32",
        sampleRate: 48000,
        numberOfFrames: 4,
        numberOfChannels: 2,
        copyTo(dest, { planeIndex, format }) {
          if (planeIndex !== 0) throw new RangeError("interleaved AudioData has only plane 0");
          assert.equal(format, "f32");
          dest.set([0.1, -0.1, 0.2, -0.2, 0.3, -0.3, 0.4, -0.4]);
        },
        close() {},
      });
    }
  }
  class Chunk { constructor(init) { Object.assign(this, init); } }
  class Context {
    constructor() {
      this.currentTime = 0;
      this.state = "running";
      this.destination = { kind: "dest" };
      this.audioWorklet = {
        addModule: async (url) => {
          loadedUrls.push(String(url));
        },
      };
    }
    resume() { return Promise.resolve(); }
    close() { this.state = "closed"; }
    createGain() {
      const gain = { gain: { value: 1 }, connect: (to) => (gain.to = to), disconnect() { gain.disconnected = true; } };
      gains.push(gain);
      return gain;
    }
  }
  class WorkletNode {
    constructor(_ctx, name, options) {
      this.name = name;
      this.options = options;
      this.port = { postMessage: (msg, transfer) => posted.push({ msg, transfer }) };
    }
    connect(to) { this.to = to; }
    disconnect() { this.disconnected = true; }
  }

  let listened = 0;
  const sound = createSound({ Decoder, Chunk, Context, WorkletNode, listen: () => (listened += 1) });
  sound.turnOn();
  await flush();
  assert.equal(listened, 1);
  assert.match(loadedUrls[0], /sound-worklet\.js$/);

  assert.equal(sound.push({ bytes: new Uint8Array([1]), reset: false, pause: false }), true);
  assert.equal(posted.length, 1);
  assert.equal(posted[0].msg.type, "pcm");
  assert.deepEqual([...posted[0].msg.left].map((x) => Number(x.toFixed(1))), [0.1, 0.2, 0.3, 0.4], "left channel de-interleaved");
  assert.deepEqual([...posted[0].msg.right].map((x) => Number(x.toFixed(1))), [-0.1, -0.2, -0.3, -0.4], "right channel de-interleaved");
  assert.equal(posted[0].transfer.length, 2);
  assert.notEqual(posted[0].transfer[0], posted[0].transfer[1]);

  sound.setMuted(true);
  assert.equal(sound.isMuted(), true);
  assert.equal(gains[0].gain.value, 0);
  assert.deepEqual(posted.at(-1).msg, { type: "mute", muted: true });

  sound.setMuted(false);
  assert.equal(sound.isMuted(), false);
  assert.equal(gains[0].gain.value, 1);
  assert.deepEqual(posted.at(-1).msg, { type: "mute", muted: false });

  sound.stop();
});

test("SoundPlayoutBuffer micro-drains sustained excess above targetLead + 15 ms smoothly toward 30 ms without hard cuts", () => {
  const buf = new SoundPlayoutBuffer();
  const push = (frames, l, r) => buf.push(new Float32Array(frames).fill(l), new Float32Array(frames).fill(r), false);

  // Start playback and inflate buffer to 95 ms (4560 frames), which is below maxLead (5760)
  // so the old code stayed stuck at ~95 ms forever.
  for (let i = 0; i < 5; i += 1) push(480, 0.5, -0.5);
  render(buf, 2); // advance past 5 ms fade-in
  for (let i = 0; i < 5; i += 1) push(480, 0.5, -0.5);
  assert.ok(buf.buffered > 4000 && buf.buffered < MAX_LEAD_FRAMES, `starts elevated at ${buf.buffered} frames`);

  // Steady 10 ms arrival / playout cadence over 4 seconds: verify constant signal never clicks
  // during overlap-add micro-drains and buffer smoothly collapses back toward 30 ms (~1440 frames).
  let maxSampleDelta = 0;
  let prevL = 0.5;
  let sampleRemainder = 0;
  for (let step = 0; step < 400; step += 1) {
    push(480, 0.5, -0.5);
    sampleRemainder += 480;
    const quanta = Math.floor(sampleRemainder / 128);
    sampleRemainder -= quanta * 128;
    const out = render(buf, quanta);
    for (let i = 0; i < out.left.length; i += 1) {
      maxSampleDelta = Math.max(maxSampleDelta, Math.abs(out.left[i] - prevL));
      prevL = out.left[i];
    }
  }
  assert.ok(maxSampleDelta < 1e-5, `overlap-add micro-drains stay click-free on constant signal (delta=${maxSampleDelta})`);
  assert.equal(buf.targetLead, 1440, "steady playback decays adaptive targetLead to 30 ms");
  assert.ok(buf.buffered <= 2160, `elevated buffer collapsed smoothly near 30 ms (got ${buf.buffered} frames)`);
});

test("SoundPlayoutBuffer conceals a single missing packet without ratcheting targetLead, while sustained or repeated drops still widen it", () => {
  const buf = new SoundPlayoutBuffer();
  const push = (frames, l, r) => buf.push(new Float32Array(frames).fill(l), new Float32Array(frames).fill(r), false);

  // Pre-buffer 50 ms (2400 frames) and drain to empty + 8 ms (384 samples) dry gap (< 15 ms conceal window).
  for (let i = 0; i < 5; i += 1) push(480, 0.8, -0.4);
  render(buf, 18); // 2304 consumed, 96 left
  const gap = render(buf, 4); // 96 audio + 416 concealed (~8.7 ms dry)
  assert.equal(gap.left[96 + 239], 0, "smoothly faded down during brief concealment");
  assert.equal(buf.playing, true, "stays warm during single-packet concealment window");
  assert.equal(buf.targetLead, TARGET_LEAD_FRAMES, "single missing packet does not ratchet targetLead");

  // Next packet arrives within 15 ms: resumes immediately with smooth 5 ms fade-in, no 70 ms rebuffer stall.
  push(480, 0.6, -0.3);
  const resumed = render(buf, 2);
  assert.ok(resumed.left[0] >= 0 && resumed.left[0] < 0.05, "resumes gently without click");
  assert.ok(Math.abs(resumed.left[240] - 0.6) < 1e-5, "reaches full level after 5 ms crossfade");
  assert.equal(buf.targetLead, TARGET_LEAD_FRAMES, "isolated single-packet recovery keeps targetLead steady");

  // A second drop within 500 ms indicates real jitter and widens targetLead by +20 ms.
  render(buf, 4); // drains remaining 224 + 288 concealed
  push(480, 0.6, -0.3);
  assert.equal(buf.targetLead, TARGET_LEAD_FRAMES + 960, "repeated concealment within 500 ms widens targetLead");

  // A sustained dry gap past 15 ms (720 frames) stops playback and widens targetLead again.
  render(buf, 10); // 480 audio + 800 dry (> 720)
  assert.equal(buf.playing, false, "sustained underrun stops and triggers rebuffering");
  assert.equal(buf.targetLead, TARGET_LEAD_FRAMES + 1920, "sustained underrun widens targetLead by +20 ms");
});

test("M25: SoundPlayoutBuffer resets excessFrames in the (+5 ms, +15 ms] deadband so brief separated bursts do not micro-drain prematurely", () => {
  const buf = new SoundPlayoutBuffer();
  const push = (frames, l, r) => buf.push(new Float32Array(frames).fill(l), new Float32Array(frames).fill(r), false);

  // Start playback at 50 ms targetLead (2400 frames) and clear 5 ms fade-in.
  for (let i = 0; i < 5; i += 1) push(480, 0.5, -0.5);
  render(buf, 2); // 256 pulled, buffered = 2144

  // Burst to +25 ms above targetLead (~3600 frames) and pull 200 ms (< 300 ms DRAIN_HOLD_FRAMES).
  push(1456, 0.5, -0.5); // buffered = 3600 (> 2400 + 720)
  for (let step = 0; step < 20; step += 1) {
    push(480, 0.5, -0.5);
    render(buf, 3); // 384 pulled per step (keep > targetLead + 720, accumulate ~7680 frames < 14400)
    // Trim manually via pull to keep near 3600 without overflowing maxLead
    if (buf.buffered > 3800) render(buf, 2);
  }
  assert.equal(buf.slipping, false, "200 ms burst has not triggered micro-drain yet");
  assert.ok(buf.excessFrames > 5000, "excessFrames accumulated during first burst");

  // Drop into the (+5 ms, +15 ms] deadband: buffered = targetLead + 10 ms (~2880 frames).
  while (buf.buffered > buf.targetLead + 600) render(buf, 1);
  assert.ok(
    buf.buffered > buf.targetLead + 240 && buf.buffered <= buf.targetLead + 720,
    `inside (+5 ms, +15 ms] deadband: ${buf.buffered} vs target ${buf.targetLead}`,
  );
  // One pull inside the deadband must clear stale excessFrames instead of freezing it!
  render(buf, 1);
  assert.equal(buf.excessFrames, 0, "deadband clears stale excessFrames");
  assert.equal(buf.slipping, false);
});

test("M29: createSound does not latch hasFailed when gestureless context.resume rejects and resumes on next gesture", async () => {
  let resumeAttempts = 0;
  let decodedCount = 0;
  class Decoder {
    constructor({ output, error }) {
      Object.assign(this, { output, error, decodeQueueSize: 0, state: "unconfigured" });
    }
    configure() { this.state = "configured"; }
    reset() { this.state = "unconfigured"; }
    close() { this.state = "closed"; }
    decode() { decodedCount += 1; }
  }
  class Chunk { constructor(init) { Object.assign(this, init); } }
  class Context {
    constructor() {
      this.currentTime = 0;
      this.state = "suspended";
      this.destination = {};
    }
    resume() {
      resumeAttempts += 1;
      if (resumeAttempts === 1) {
        return Promise.reject(new Error("autoplay blocked"));
      }
      this.state = "running";
      return Promise.resolve();
    }
    close() { this.state = "closed"; }
  }

  let listened = 0;
  const sound = createSound({ Decoder, Chunk, Context, listen: () => (listened += 1) });
  sound.turnOn();
  await flush();
  assert.equal(listened, 1);
  assert.equal(resumeAttempts, 1);
  // Decoder remains active after autoplay rejection instead of latching hasFailed = true.
  assert.equal(sound.push({ bytes: new Uint8Array([1]), reset: false, pause: false }), true);
  assert.equal(decodedCount, 1);

  // Subsequent user gesture resumes the suspended AudioContext cleanly.
  sound.resume();
  await flush();
  assert.equal(resumeAttempts, 2);
  sound.stop();
});

test("sound.js and sound-worklet.js pool and recycle transferred stereo PCM buffers across packets", async () => {
  const toWorklet = [];
  let workletPort = null;
  let ProcessorClass = null;
  const prevBase = globalThis.AudioWorkletProcessor;
  const prevRegister = globalThis.registerProcessor;
  try {
    globalThis.AudioWorkletProcessor = class AudioWorkletProcessor {
      constructor() {
        this.port = {
          onmessage: null,
          postMessage: (msg, transfer) => {
            workletPort?.onmessage?.({ data: msg });
            toWorklet.push({ dir: "recycle", msg, transfer });
          },
        };
      }
    };
    globalThis.registerProcessor = (_name, ctor) => {
      ProcessorClass = ctor;
    };
    await import(`../../page/sound-worklet.js?recycle-test=${Date.now()}`);
    const proc = new ProcessorClass();

    class Decoder {
      constructor({ output, error }) {
        Object.assign(this, { output, error, decodeQueueSize: 0, state: "unconfigured" });
      }
      configure() { this.state = "configured"; }
      reset() { this.state = "unconfigured"; }
      close() { this.state = "closed"; }
      decode() {
        this.output({
          format: "f32-planar",
          sampleRate: 48000,
          numberOfFrames: 480,
          numberOfChannels: 2,
          copyTo(dest) { dest.fill(0.25); },
          close() {},
        });
      }
    }
    class Chunk { constructor(init) { Object.assign(this, init); } }
    class Context {
      constructor() {
        this.currentTime = 0;
        this.state = "running";
        this.destination = {};
        this.audioWorklet = { addModule: async () => {} };
      }
      resume() { return Promise.resolve(); }
      close() { this.state = "closed"; }
      createGain() {
        return { gain: { value: 1 }, connect() {}, disconnect() {} };
      }
    }
    class WorkletNode {
      constructor() {
        this.port = {
          onmessage: null,
          postMessage: (msg, transfer) => {
            toWorklet.push({ dir: "pcm", msg, transfer });
            proc.port.onmessage({ data: msg });
          },
        };
        workletPort = this.port;
      }
      connect() {}
      disconnect() {}
    }

    const sound = createSound({ Decoder, Chunk, Context, WorkletNode, listen: () => {} });
    sound.turnOn();
    await flush();

    sound.push({ bytes: new Uint8Array([1]), reset: false, pause: false });
    sound.push({ bytes: new Uint8Array([2]), reset: false, pause: false });
    sound.push({ bytes: new Uint8Array([3]), reset: false, pause: false });

    const pcmMsgs = toWorklet.filter((entry) => entry.dir === "pcm" && entry.msg.type === "pcm");
    const recycleMsgs = toWorklet.filter((entry) => entry.dir === "recycle" && entry.msg.type === "recycle");
    assert.equal(pcmMsgs.length, 3);
    assert.equal(recycleMsgs.length, 3);
    assert.equal(pcmMsgs[1].msg.left.buffer, pcmMsgs[0].msg.left.buffer, "second packet reuses recycled left buffer");
    assert.equal(pcmMsgs[1].msg.right.buffer, pcmMsgs[0].msg.right.buffer, "second packet reuses recycled right buffer");
    assert.equal(pcmMsgs[2].msg.left.buffer, pcmMsgs[0].msg.left.buffer, "third packet reuses recycled left buffer");
    sound.stop();
  } finally {
    globalThis.AudioWorkletProcessor = prevBase;
    globalThis.registerProcessor = prevRegister;
  }
});

