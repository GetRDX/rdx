import assert from "node:assert/strict";
import { test } from "node:test";

import { AV1, createVideo, H264, HEVC, HEVC444, JPEG, probeVideo } from "../../page/video.js";

function makeDecoderHarness({ onConfigure } = {}) {
  const instances = [];
  class FakeChunk {
    constructor(init) {
      Object.assign(this, init);
    }
  }
  class FakeDecoder {
    constructor({ output, error }) {
      this.state = "unconfigured";
      this.decodeQueueSize = 0;
      this.configs = [];
      this.decoded = [];
      this.closed = false;
      this._output = output;
      this._error = error;
      instances.push(this);
    }
    configure(config) {
      this.configs.push(config);
      if (onConfigure) {
        onConfigure(config, this);
      }
      this.state = "configured";
    }
    decode(chunk) {
      this.decoded.push(chunk);
    }
    close() {
      this.state = "closed";
      this.closed = true;
    }
    emitOutput(timestamp) {
      let closed = false;
      const image = {
        timestamp,
        close() {
          closed = true;
        },
        get isClosed() {
          return closed;
        },
      };
      this._output(image);
      return image;
    }
    emitError() {
      this.state = "closed";
      this._error(new Error("decode error"));
    }
  }
  return { Decoder: FakeDecoder, Chunk: FakeChunk, instances };
}

test("probeVideo probes HEVC 4:4:4 with hvc1.4.10.L153.B0 and H.264 5.2 in hardware and preserves backward compatibility", async () => {
  assert.equal(HEVC444, 5, "matches rdx_direct_media::VideoCodec::Hevc444 wire id");
  assert.deepEqual(await probeVideo(undefined), {
    h264: false,
    hevc: false,
    av1: false,
    hevc444: false,
    h264Hardware: false,
  });

  const seen = [];
  class SupportedDecoder {
    static async isConfigSupported(config) {
      seen.push(config);
      return { supported: true, config };
    }
  }
  const all = await probeVideo(SupportedDecoder);
  assert.deepEqual(all, { h264: true, hevc: true, av1: true, hevc444: true, h264Hardware: true });
  assert.deepEqual(seen[0], {
    codec: "avc1.640034",
    optimizeForLatency: true,
    codedWidth: 1920,
    codedHeight: 1200,
    hardwareAcceleration: "prefer-hardware",
  });
  assert.deepEqual(seen.at(-1), {
    codec: "hvc1.4.10.L153.B0",
    optimizeForLatency: true,
    codedWidth: 1920,
    codedHeight: 1200,
    hardwareAcceleration: "prefer-hardware",
  });

  // Software-only H.264 fallback reports h264: true, h264Hardware: false.
  class SwH264Decoder {
    static async isConfigSupported(config) {
      return { supported: config.codec.startsWith("avc1.") && !config.hardwareAcceleration, config };
    }
  }
  assert.deepEqual(await probeVideo(SwH264Decoder), {
    h264: true,
    hevc: false,
    av1: false,
    hevc444: false,
    h264Hardware: false,
  });

  // Hardware 4:4:4 rejection or unsupported flag never breaks other codec probes.
  class NoHevc444Decoder {
    static async isConfigSupported(config) {
      if (config.codec === "hvc1.4.10.L153.B0") {
        throw new TypeError("range extensions unsupported");
      }
      return { supported: true, config };
    }
  }
  const { h264, hevc, av1, hevc444, h264Hardware } = await probeVideo(NoHevc444Decoder);
  assert.deepEqual({ h264, hevc, av1, hevc444, h264Hardware }, {
    h264: true,
    hevc: true,
    av1: true,
    hevc444: false,
    h264Hardware: true,
  });
});

test("createVideo configures, decodes, and reconfigures HEVC 4:4:4 frames with hardware preference", () => {
  const { Decoder, Chunk, instances } = makeDecoderHarness();
  const drawn = [];
  const done = [];
  const chosen = [];
  const rafs = [];
  const errors = [];

  const video = createVideo({
    Decoder,
    Chunk,
    codecs: [HEVC444, HEVC, H264],
    ledger: { done: (...numbers) => done.push(...numbers) },
    draw: (image, picture) => drawn.push({ image, picture }),
    choose: (codec) => chosen.push(codec),
    stats: { decoded() {} },
    now: () => 1000,
    isOver: () => false,
    fail: (error) => errors.push(error),
    requestFrame: (cb) => rafs.push(cb),
    isVisible: () => true,
  });

  video.push({
    number: 1,
    width: 2560,
    height: 1440,
    key: true,
    format: HEVC444,
    codec: "hvc1.4.10.L153.B0",
    bytes: new Uint8Array([1, 2, 3]),
  });
  video.push({
    number: 2,
    width: 2560,
    height: 1440,
    key: false,
    format: HEVC444,
    codec: "",
    bytes: new Uint8Array([4, 5]),
  });
  // Resolution change on a fresh keyframe triggers reconfiguration with hardware preference.
  video.push({
    number: 3,
    width: 1920,
    height: 1080,
    key: true,
    format: HEVC444,
    codec: "hvc1.4.10.L153.B0",
    bytes: new Uint8Array([6, 7]),
  });

  assert.equal(instances.length, 1);
  assert.deepEqual(instances[0].configs, [
    {
      codec: "hvc1.4.10.L153.B0",
      codedWidth: 2560,
      codedHeight: 1440,
      optimizeForLatency: true,
      hardwareAcceleration: "prefer-hardware",
    },
    {
      codec: "hvc1.4.10.L153.B0",
      codedWidth: 1920,
      codedHeight: 1080,
      optimizeForLatency: true,
      hardwareAcceleration: "prefer-hardware",
    },
  ]);

  const img1 = instances[0].emitOutput(1);
  assert.equal(rafs.length, 1);
  rafs.shift()();
  assert.equal(img1.isClosed, true);
  assert.deepEqual(
    drawn.map((entry) => entry.picture),
    [{ number: 1, width: 2560, height: 1440, codec: "HEVC 4:4:4" }],
  );
  assert.deepEqual(done, [1]);
  assert.deepEqual(chosen, []);
  assert.deepEqual(errors, []);

  video.stop();
});

test("createVideo falls back gracefully from HEVC 4:4:4 to HEVC, then H.264, then JPEG when hardware 4:4:4 decode fails", () => {
  const { Decoder, Chunk, instances } = makeDecoderHarness({
    onConfigure(config) {
      if (config.codec === "hvc1.4.10.L153.B0") {
        throw new DOMException("4:4:4 hardware profile unsupported", "NotSupportedError");
      }
    },
  });
  const done = [];
  const chosen = [];
  const drawn = [];
  const errors = [];

  const video = createVideo({
    Decoder,
    Chunk,
    codecs: [HEVC444, HEVC, H264],
    ledger: { done: (...numbers) => done.push(...numbers) },
    draw: (_image, picture) => drawn.push(picture),
    choose: (codec) => chosen.push(codec),
    stats: { decoded() {} },
    now: () => 2000,
    isOver: () => false,
    fail: (error) => errors.push(error),
    requestFrame: (cb) => cb(),
    isVisible: () => true,
  });

  // Three configure rejections on HEVC444 give up on HEVC444 and choose HEVC.
  for (let n = 1; n <= 3; n += 1) {
    video.push({
      number: n,
      width: 1920,
      height: 1080,
      key: true,
      format: HEVC444,
      codec: "hvc1.4.10.L153.B0",
      bytes: new Uint8Array([n]),
    });
  }
  assert.deepEqual(chosen, [HEVC444, HEVC444, HEVC]);
  assert.deepEqual(done, [1, 2, 3]);
  assert.equal(video.isOnJpeg(), false);

  // Stale in-flight HEVC444 frame is acknowledged and ignored once HEVC is active.
  video.push({
    number: 4,
    width: 1920,
    height: 1080,
    key: true,
    format: HEVC444,
    codec: "hvc1.4.10.L153.B0",
    bytes: new Uint8Array([4]),
  });
  assert.deepEqual(done, [1, 2, 3, 4]);

  // HEVC succeeds cleanly, then 3 async HEVC errors fall back to H.264, then 3 H.264 errors to JPEG.
  video.push({
    number: 5,
    width: 1920,
    height: 1080,
    key: true,
    format: HEVC,
    codec: "hvc1.1.6.L153.B0",
    bytes: new Uint8Array([5]),
  });
  instances.at(-1).emitOutput(5);
  assert.deepEqual(drawn, [{ number: 5, width: 1920, height: 1080, codec: "HEVC" }]);

  for (let n = 6; n <= 8; n += 1) {
    video.push({
      number: n,
      width: 1920,
      height: 1080,
      key: true,
      format: HEVC,
      codec: "hvc1.1.6.L153.B0",
      bytes: new Uint8Array([n]),
    });
    instances.at(-1).emitError();
  }
  assert.equal(chosen.at(-1), H264);

  for (let n = 9; n <= 11; n += 1) {
    video.push({
      number: n,
      width: 1920,
      height: 1080,
      key: true,
      format: H264,
      codec: "avc1.640034",
      bytes: new Uint8Array([n]),
    });
    instances.at(-1).emitError();
  }
  assert.equal(chosen.at(-1), JPEG);
  assert.equal(video.isOnJpeg(), true);
  assert.deepEqual(errors, []);

  video.stop();
});

test("codec constants remain disjoint across JPEG, H264, HEVC, AV1 and HEVC444", () => {
  const ids = [JPEG, H264, HEVC, AV1, HEVC444];
  assert.equal(new Set(ids).size, ids.length);
});

test("decoder stall timer does not burn failure strikes while hidden and re-anchors on pageVisible", () => {
  const { Decoder, Chunk, instances } = makeDecoderHarness();
  const chosen = [];
  const done = [];
  let visible = true;
  let clock = 1000;
  const timers = [];
  const origSetTimeout = globalThis.setTimeout;
  const origClearTimeout = globalThis.clearTimeout;
  globalThis.setTimeout = (fn, ms = 0) => {
    const t = { fn, at: clock + ms };
    timers.push(t);
    return t;
  };
  globalThis.clearTimeout = (t) => {
    const i = timers.indexOf(t);
    if (i >= 0) timers.splice(i, 1);
  };
  const advance = (ms) => {
    const target = clock + ms;
    for (;;) {
      const next = timers.filter((t) => t.at <= target).sort((a, b) => a.at - b.at)[0];
      if (!next) break;
      timers.splice(timers.indexOf(next), 1);
      clock = next.at;
      next.fn();
    }
    clock = target;
  };
  try {
    const video = createVideo({
      Decoder,
      Chunk,
      codecs: [H264],
      ledger: { done: (...frames) => done.push(...frames) },
      draw() {},
      choose: (c) => chosen.push(c),
      stats: { decoded() {} },
      now: () => clock,
      isOver: () => false,
      fail(err) {
        throw err;
      },
      requestFrame: (cb) => cb(),
      isVisible: () => visible,
    });

    // Submit a keyframe, then hide the tab before the 350 ms stall timer fires.
    video.push({ number: 1, width: 1280, height: 720, key: true, format: H264, codec: "avc1.640034", bytes: new Uint8Array([1]) });
    assert.equal(timers.length, 1);
    visible = false;
    video.pageHidden();
    assert.equal(timers.length, 0, "hiding clears the decoder stall timer");

    // 10 seconds pass while hidden with no decoder output: zero failure strikes burned.
    advance(10_000);
    assert.deepEqual(chosen, [], "no codec fallback while hidden");
    assert.equal(video.isOnJpeg(), false);

    // Return to visible: timestamp re-anchored, so stall timer waits a full 350 ms from resume.
    visible = true;
    video.pageVisible();
    assert.equal(timers.length, 1);
    advance(349);
    assert.deepEqual(chosen, [], "re-anchored stall timer does not fire immediately on resume");
    advance(1);
    assert.deepEqual(chosen, [H264], "if still stalled 350 ms after becoming visible, recovers cleanly");
    assert.equal(instances.length, 1);
    video.stop();
  } finally {
    globalThis.setTimeout = origSetTimeout;
    globalThis.clearTimeout = origClearTimeout;
  }
});

test("probeVideo falls back to Level 4.0-4.2 hardware probes for budget mobile decoders", async () => {
  const seen = [];
  class BudgetAndroidDecoder {
    static async isConfigSupported(config) {
      seen.push(config);
      const supported =
        (config.codec === "avc1.64002a" && config.hardwareAcceleration === "prefer-hardware") ||
        (config.codec === "hvc1.1.6.L120.B0" && config.hardwareAcceleration === "prefer-hardware") ||
        (config.codec === "av01.0.08M.08" && config.hardwareAcceleration === "prefer-hardware");
      return { supported, config };
    }
  }
  const result = await probeVideo(BudgetAndroidDecoder);
  assert.deepEqual(result, { h264: true, hevc: true, av1: true, hevc444: false, h264Hardware: true });
  assert.ok(seen.some((c) => c.codec === "avc1.64002a" && c.hardwareAcceleration === "prefer-hardware"));
  assert.ok(seen.some((c) => c.codec === "hvc1.1.6.L120.B0" && c.hardwareAcceleration === "prefer-hardware"));
  assert.ok(seen.some((c) => c.codec === "av01.0.08M.08" && c.hardwareAcceleration === "prefer-hardware"));
});

test("MAX_DECODE_QUEUE backpressure requires sustained 250 ms backlog and never increments permanent failures or demotes to JPEG", () => {
  const { Decoder, Chunk, instances } = makeDecoderHarness();
  const chosen = [];
  const done = [];
  const errors = [];
  let clock = 1000;
  const video = createVideo({
    Decoder,
    Chunk,
    codecs: [H264],
    ledger: { done: (...numbers) => done.push(...numbers) },
    draw() {},
    choose: (codec) => chosen.push(codec),
    stats: { decoded() {} },
    now: () => clock,
    isOver: () => false,
    fail: (error) => errors.push(error),
    requestFrame: () => {},
    isVisible: () => true,
  });

  try {
    // Brief arrival burst (< 250 ms) with decodeQueueSize >= 8 must NOT flush or request a keyframe.
    video.push({
      number: 1,
      width: 1280,
      height: 720,
      key: true,
      format: H264,
      codec: "avc1.640028",
      bytes: new Uint8Array([1]),
    });
    instances.at(-1).decodeQueueSize = 8;
    clock += 249;
    video.push({
      number: 2,
      width: 1280,
      height: 720,
      key: false,
      format: H264,
      bytes: new Uint8Array([2]),
    });
    assert.deepEqual(chosen, [], "brief < 250 ms burst drains naturally without spurious keyframe recovery");

    // Trigger 5 consecutive sustained (>= 250 ms, queue >= 8) backpressure flushes (> FAILURES_BEFORE_NEXT = 3).
    for (let round = 0; round < 5; round += 1) {
      const keyNum = round * 2 + 10;
      video.push({
        number: keyNum,
        width: 1280,
        height: 720,
        key: true,
        format: H264,
        codec: "avc1.640028",
        bytes: new Uint8Array([keyNum]),
      });
      instances.at(-1).decodeQueueSize = 8;
      clock += 250;
      video.push({
        number: keyNum + 1,
        width: 1280,
        height: 720,
        key: false,
        format: H264,
        bytes: new Uint8Array([keyNum + 1]),
      });
    }
    assert.equal(video.isOnJpeg(), false, "backpressure flushes must never permanently demote to JPEG");
    assert.equal(chosen.length, 5);
    assert.ok(chosen.every((c) => c === H264), `expected H264 keyframe asks only, got ${chosen}`);
    assert.deepEqual(errors, []);
  } finally {
    video.stop();
  }
});

test("KEY_FLUSH_QUEUE=2 resets on fresh keyframe and falls back to recover if decoder.reset throws", () => {
  const { Decoder, Chunk, instances } = makeDecoderHarness();
  const chosen = [];
  const done = [];
  const video = createVideo({
    Decoder,
    Chunk,
    codecs: [H264],
    ledger: { done: (...numbers) => done.push(...numbers) },
    draw() {},
    choose: (codec) => chosen.push(codec),
    stats: { decoded() {} },
    now: () => 1000,
    isOver: () => false,
    fail: (err) => { throw err; },
    requestFrame: () => {},
    isVisible: () => true,
  });

  try {
    video.push({ number: 1, width: 1280, height: 720, key: true, format: H264, codec: "avc1.640028", bytes: new Uint8Array([1]) });
    instances[0].decodeQueueSize = 2;
    instances[0].reset = () => { throw new DOMException("broken reset", "InvalidStateError"); };
    video.push({ number: 2, width: 1280, height: 720, key: true, format: H264, codec: "avc1.640028", bytes: new Uint8Array([2]) });
    assert.deepEqual(done, [1, 2], "held and incoming frames are acknowledged when reset throws");
    assert.deepEqual(chosen, [H264], "throwing reset triggers clean recovery instead of crashing session");
    assert.equal(instances[0].closed, true);
  } finally {
    video.stop();
  }
});

test("configure falls back to lowest-level mobile probe codec string when frame.codec is absent and respects h264Hardware", () => {
  for (const [format, h264Hardware, expectedCodec, expectedHw] of [
    [H264, true, "avc1.640028", "prefer-hardware"],
    [H264, false, "avc1.640028", undefined],
    [HEVC, true, "hvc1.1.6.L120.B0", "prefer-hardware"],
    [AV1, true, "av01.0.08M.08", "prefer-hardware"],
  ]) {
    const { Decoder, Chunk, instances } = makeDecoderHarness();
    const video = createVideo({
      Decoder,
      Chunk,
      codecs: [format],
      h264Hardware,
      ledger: { done() {} },
      draw() {},
      choose() {},
      stats: { decoded() {} },
      now: () => 1000,
      isOver: () => false,
      fail: (err) => {
        throw err;
      },
      requestFrame: () => {},
      isVisible: () => true,
    });
    try {
      video.push({
        number: 1,
        width: 1280,
        height: 720,
        key: true,
        format,
        bytes: new Uint8Array([1, 2, 3]),
      });
      assert.equal(instances.length, 1);
      assert.equal(instances[0].configs[0].codec, expectedCodec);
      assert.equal(instances[0].configs[0].optimizeForLatency, true);
      assert.equal(instances[0].configs[0].hardwareAcceleration, expectedHw);
    } finally {
      video.stop();
    }
  }
});

test("present queue buffers up to 2 frames under arrival jitter, drops oldest deterministically past depth 2, drains back to 1 when calm, and closes all frames on hide/stop", () => {
  const { Decoder, Chunk, instances } = makeDecoderHarness();
  const drawn = [];
  const rafs = [];
  let visible = true;
  let clock = 1000;
  const video = createVideo({
    Decoder,
    Chunk,
    codecs: [AV1],
    ledger: { done() {} },
    draw: (_image, picture) => drawn.push(picture.number),
    choose() {},
    stats: { decoded() {} },
    now: () => clock,
    isOver: () => false,
    fail: (err) => {
      throw err;
    },
    requestFrame: (cb) => rafs.push(cb),
    isVisible: () => visible,
  });

  const emitFrame = (number, key = false) => {
    video.push({ number, width: 2560, height: 1440, key, format: AV1, codec: "av01.0.13M.08", bytes: new Uint8Array([number]) });
    return instances[0].emitOutput(number);
  };

  try {
    // Frame 1 arrives on time, drawn on rAF 1.
    const f1 = emitFrame(1, true);
    assert.equal(rafs.length, 1);
    rafs.shift()();
    assert.deepEqual(drawn, [1]);
    assert.equal(f1.isClosed, true);

    // Starlink jitter: F2 arrives late (+26 ms), F3 arrives 6 ms later before the next rAF.
    // Bounded depth-2 FIFO keeps BOTH and drains 1 per rAF with zero skip/double.
    clock += 26;
    const f2 = emitFrame(2);
    clock += 6;
    const f3 = emitFrame(3);
    assert.equal(f2.isClosed, false, "F2 buffered under jitter instead of immediately dropped");
    assert.equal(f3.isClosed, false);
    assert.equal(rafs.length, 1);
    rafs.shift()();
    assert.deepEqual(drawn, [1, 2], "rAF 1 draws F2");
    assert.equal(f2.isClosed, true);
    assert.equal(rafs.length, 1, "schedules follow-up rAF for buffered F3");
    rafs.shift()();
    assert.deepEqual(drawn, [1, 2, 3], "rAF 2 draws F3 cleanly without F1,F1,F3 judder");
    assert.equal(f3.isClosed, true);
    assert.equal(rafs.length, 0);

    // 3-frame burst before one rAF: drops oldest (F4) immediately, closes its VideoFrame, keeps [F5, F6].
    clock += 24;
    const f4 = emitFrame(4);
    clock += 2;
    const f5 = emitFrame(5);
    clock += 2;
    const f6 = emitFrame(6);
    assert.equal(f4.isClosed, true, "overflow drops and closes oldest frame immediately");
    assert.equal(f5.isClosed, false);
    assert.equal(f6.isClosed, false);
    rafs.shift()();
    rafs.shift()();
    assert.deepEqual(drawn, [1, 2, 3, 5, 6]);
    assert.equal(f5.isClosed, true);
    assert.equal(f6.isClosed, true);

    // Sustained calm 16.67 ms arrivals while holding a 2-frame cushion eventually trim back to depth 1.
    const drawnBeforeCalm = drawn.length;
    const calmFrames = [];
    clock += 16.67;
    calmFrames.push(emitFrame(10));
    clock += 16.67;
    calmFrames.push(emitFrame(11));
    for (let n = 12; n < 52; n += 1) {
      rafs.shift()();
      clock += 16.67;
      calmFrames.push(emitFrame(n));
    }
    assert.equal(rafs.length, 1);
    rafs.shift()();
    assert.equal(rafs.length, 0, "calm stream trimmed depth-2 cushion back to depth 1 (zero extra vsyncs)");
    assert.equal(drawn.at(-1), 51, "latest calm frame paints immediately with no 1-vsync lag");
    assert.equal(drawn.length - drawnBeforeCalm, calmFrames.length - 1, "exactly one older frame was dropped during calm drain");
    assert.ok(calmFrames.every((frame) => frame.isClosed), "every calm frame (drawn or trimmed) is closed");

    // pageHidden with 2 queued frames closes older and draws only the newest; stop closes queued frames.
    while (rafs.length > 0) rafs.shift()();
    clock += 25;
    const f90 = emitFrame(90);
    clock += 3;
    const f91 = emitFrame(91);
    visible = false;
    video.pageHidden();
    assert.equal(f90.isClosed, true);
    assert.equal(f91.isClosed, true);
    assert.equal(drawn.at(-1), 91);

    visible = true;
    clock += 25;
    const f92 = emitFrame(92);
    clock += 3;
    const f93 = emitFrame(93);
    video.stop();
    assert.equal(f92.isClosed, true, "stop closes every queued frame");
    assert.equal(f93.isClosed, true);
    assert.equal(drawn.at(-1), 91, "stopped frames are never drawn");
  } finally {
    video.stop();
  }
});

test("present queue switches to depth-1 latest-frame-wins on active input and escapes persistent moderate jitter without pinning depth 2", () => {
  const { Decoder, Chunk, instances } = makeDecoderHarness();
  const drawn = [];
  const rafs = [];
  let clock = 1000;
  const video = createVideo({
    Decoder,
    Chunk,
    codecs: [H264],
    ledger: { done() {} },
    draw: (_image, picture) => drawn.push(picture.number),
    choose() {},
    stats: { decoded() {} },
    now: () => clock,
    isOver: () => false,
    fail: (err) => {
      throw err;
    },
    requestFrame: (cb) => rafs.push(cb),
    isVisible: () => true,
  });

  const emitFrame = (number, key = false) => {
    video.push({ number, width: 1920, height: 1080, key, format: H264, codec: "avc1.640034", bytes: new Uint8Array([number]) });
    return instances[0].emitOutput(number);
  };

  try {
    // Active interaction: depth-1 latest-frame-wins immediately drops older frame before rAF.
    video.noteInput();
    const f1 = emitFrame(1, true);
    clock += 6;
    const f2 = emitFrame(2);
    assert.equal(f1.isClosed, true, "active input drops superseded queued frame immediately");
    assert.equal(f2.isClosed, false);
    assert.equal(rafs.length, 1);
    rafs.shift()();
    assert.deepEqual(drawn, [2], "active input paints latest frame directly with zero +16.7 ms cushion");
    assert.equal(rafs.length, 0);

    // After the 500 ms interactive window expires, passive moderate jitter (4 ms alternating
    // intervals, which exceeded the old sticky 2.5 ms gate) absorbs a single hiccup then drains back to depth 1.
    clock += 600;
    const f3 = emitFrame(3);
    clock += 19;
    const f4 = emitFrame(4);
    assert.equal(f3.isClosed, false, "passive playback restores depth-2 jitter smoothing");
    assert.equal(f4.isClosed, false);

    // Sustain 4 ms arrival jitter (alternating 14.5 ms / 18.5 ms -> jitterMs ≈ 4.0 ms >= 2.5 ms).
    const jitterFrames = [f3, f4];
    for (let n = 5; n < 36; n += 1) {
      rafs.shift()();
      clock += n % 2 === 0 ? 18.5 : 14.5;
      jitterFrames.push(emitFrame(n));
    }
    assert.equal(rafs.length, 1);
    rafs.shift()();
    assert.equal(rafs.length, 0, "moderate 4 ms jitter drains depth-2 cushion back to depth 1 instead of pinning forever");
    assert.equal(drawn.at(-1), 35);
    assert.ok(jitterFrames.every((frame) => frame.isClosed), "every frame is closed once");
  } finally {
    video.stop();
  }
});

test("video gates keyframe and 250 ms backpressure flushes on held.length when HW decodeQueueSize is 0, keeping HW H.264 enabled and exposing held/presentWait telemetry", () => {
  const { Decoder, Chunk, instances } = makeDecoderHarness();
  const chosen = [];
  const done = [];
  const rafs = [];
  let clock = 1000;
  const timers = [];
  const origSetTimeout = globalThis.setTimeout;
  const origClearTimeout = globalThis.clearTimeout;
  globalThis.setTimeout = (fn, ms = 0) => {
    const t = { fn, at: clock + ms };
    timers.push(t);
    return t;
  };
  globalThis.clearTimeout = (t) => {
    const i = timers.indexOf(t);
    if (i >= 0) timers.splice(i, 1);
  };

  try {
    const video = createVideo({
      Decoder,
      Chunk,
      codecs: [H264],
      h264Hardware: true,
      ledger: { done: (...frames) => done.push(...frames) },
      draw() {},
      choose: (c) => chosen.push(c),
      stats: { decoded() {} },
      now: () => clock,
      isOver: () => false,
      fail: (err) => { throw err; },
      requestFrame: (cb) => rafs.push(cb),
      isVisible: () => true,
    });

    // 1. Keyframe flush fires on held.length >= 2 even when HW decoder reports decodeQueueSize === 0.
    video.push({ number: 1, width: 1920, height: 1080, key: true, format: H264, codec: "avc1.640034", bytes: new Uint8Array([1]) });
    let resets = 0;
    instances[0].reset = () => {
      resets += 1;
      instances[0].state = "unconfigured";
    };
    clock += 33;
    video.push({ number: 2, width: 1920, height: 1080, key: false, format: H264, bytes: new Uint8Array([2]) });
    assert.equal(instances[0].decodeQueueSize, 0);
    assert.equal(video.stats().held, 2);
    assert.equal(video.stats().heldAgeMs, 33);
    clock += 10;
    video.push({ number: 3, width: 1920, height: 1080, key: true, format: H264, codec: "avc1.640034", bytes: new Uint8Array([3]) });
    assert.equal(resets, 1, "fresh keyframe resets decoder when held.length >= 2 even with decodeQueueSize === 0");
    assert.equal(video.stats().keyFlushes, 1);
    assert.deepEqual(done, [1, 2], "stale held frames acknowledged on keyframe flush");
    assert.equal(video.stats().held, 1);
    assert.equal(video.stats().heldAgeMs, 0);

    // Emit frame 3 and measure presentWaitMs across present queue wait -> rAF draw.
    clock += 5;
    instances[0].emitOutput(3);
    assert.equal(video.stats().held, 0);
    clock += 14;
    assert.equal(video.stats().presentWaitMs, 14, "reports live wait while frame sits in present queue");
    rafs.shift()();
    assert.equal(video.stats().presentWaitMs, 14, "retains last presented frame wait for worker paint telemetry");

    // 2. Sustained HW output backlog (8 frames over >= 250 ms, decodeQueueSize === 0) triggers non-fatal
    //    backpressure flush BEFORE the fatal 350 ms stall timer and keeps prefer-hardware enabled!
    clock += 20;
    video.push({ number: 10, width: 1920, height: 1080, key: true, format: H264, codec: "avc1.640034", bytes: new Uint8Array([10]) });
    for (let i = 1; i <= 6; i += 1) {
      clock += 35; // 6 * 35 = 210 ms (< 250 ms)
      video.push({ number: 10 + i, width: 1920, height: 1080, key: false, format: H264, bytes: new Uint8Array([10 + i]) });
    }
    assert.equal(video.stats().held, 7);
    assert.equal(video.stats().heldAgeMs, 210);
    assert.equal(video.stats().queueFlushes, 0, "does not flush before 8 frames & 250 ms");

    // Frame 17 arrives at +250 ms (held becomes 8, decodeQueueSize still 0): non-fatal queueFlush triggers!
    clock += 40; // total 250 ms (< 350 ms fatal stall!)
    video.push({ number: 17, width: 1920, height: 1080, key: false, format: H264, bytes: new Uint8Array([17]) });
    assert.equal(video.stats().queueFlushes, 1, "flushes on held.length >= 8 and age >= 250 ms even with decodeQueueSize === 0");
    assert.equal(video.stats().recovers, 1);
    assert.deepEqual(chosen, [H264]);
    assert.equal(video.isOnJpeg(), false);

    // Next keyframe STILL configures H.264 with hardwareAcceleration: "prefer-hardware" (no strike burned!).
    video.push({ number: 18, width: 1920, height: 1080, key: true, format: H264, codec: "avc1.640034", bytes: new Uint8Array([18]) });
    assert.equal(instances.at(-1).configs[0].hardwareAcceleration, "prefer-hardware", "HW H.264 preserved across non-fatal backlog flush");

    video.stop();
    assert.equal(video.stats().held, 0, "stop clears held telemetry");
    assert.equal(video.stats().heldAgeMs, 0);
    assert.equal(video.stats().presentWaitMs, 0);
  } finally {
    globalThis.setTimeout = origSetTimeout;
    globalThis.clearTimeout = origClearTimeout;
  }
});

test("probeVideo parallelizes fallback probes and preserves highest-priority supported config order", async () => {
  const pending = new Map();
  let inFlight = 0;
  let maxInFlight = 0;
  class DelayedFallbackDecoder {
    static isConfigSupported(config) {
      inFlight += 1;
      maxInFlight = Math.max(maxInFlight, inFlight);
      if (config.codec === "avc1.640034" && config.hardwareAcceleration === "prefer-hardware") {
        inFlight -= 1;
        return Promise.resolve({ supported: false, config });
      }
      if (config.codec.startsWith("avc1.")) {
        return new Promise((resolve) => {
          pending.set(`${config.codec}:${config.hardwareAcceleration ?? "sw"}`, (supported) => {
            inFlight -= 1;
            resolve({ supported, config });
          });
        });
      }
      inFlight -= 1;
      return Promise.resolve({ supported: false, config });
    }
  }

  const probePromise = probeVideo(DelayedFallbackDecoder);
  await new Promise((resolve) => setImmediate(resolve));
  assert.ok(maxInFlight >= 4, "all H.264 fallback probes execute concurrently");
  assert.ok(pending.has("avc1.64002a:prefer-hardware"));
  assert.ok(pending.has("avc1.640034:sw"));

  pending.get("avc1.640034:sw")(true);
  pending.get("avc1.640028:sw")(true);
  pending.get("avc1.42e028:prefer-hardware")(true);
  pending.get("avc1.640028:prefer-hardware")(false);
  pending.get("avc1.64002a:prefer-hardware")(true);

  const result = await probePromise;
  assert.deepEqual(result, {
    h264: true,
    hevc: false,
    av1: false,
    hevc444: false,
    h264Hardware: true,
  });
});
