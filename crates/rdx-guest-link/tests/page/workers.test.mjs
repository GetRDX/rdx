import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { test } from "node:test";

registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier.endsWith("/pkg/rdx_guest_page.js")) {
      return { shortCircuit: true, url: "rdx-stub://pkg/rdx_guest_page.js" };
    }
    return nextResolve(specifier, context);
  },
  load(url, context, nextLoad) {
    if (url === "rdx-stub://pkg/rdx_guest_page.js") {
      return {
        shortCircuit: true,
        format: "module",
        source: `
          export default async function init() {}
          export class WebPassword {}
        `,
      };
    }
    return nextLoad(url, context);
  },
});

const { createPasswordWorkerHandler } = await import("../../page/password-worker.js");

test("password-worker runs start/finish off the main thread, returns transferable last+psk, and frees password state on error or cancel", async () => {
  const posted = [];
  let freed = 0;
  let finishedFreed = 0;
  class FakePassword {
    constructor(pw) {
      this.pw = pw;
    }
    static start(pw) {
      return new FakePassword(pw);
    }
    request() {
      return new Uint8Array([1, 2, 3, 4]);
    }
    finish(answer, grant) {
      if (this.pw === "wrong") throw "wrong";
      assert.deepEqual([...answer], [9, 8]);
      assert.equal(grant.length, 4);
      return {
        last: new Uint8Array([7, 6, 5]),
        psk: new Uint8Array(32).fill(42),
        free() {
          finishedFreed += 1;
        },
      };
    }
    free() {
      freed += 1;
    }
  }

  const handle = createPasswordWorkerHandler({
    initWasm: async () => {},
    Password: FakePassword,
    post: (msg, transfer) => posted.push({ msg, transfer }),
  });

  await handle({ type: "start", id: 1, password: "correct-horse-battery-staple" });
  assert.equal(posted[0].msg.type, "started");
  assert.deepEqual([...posted[0].msg.request], [1, 2, 3, 4]);
  assert.equal(posted[0].transfer.length, 1);

  await handle({
    type: "finish",
    id: 1,
    answer: new Uint8Array([9, 8]),
    grant: new Uint8Array([10, 11, 12, 13]),
  });
  assert.equal(posted[1].msg.type, "finished");
  assert.deepEqual([...posted[1].msg.last], [7, 6, 5]);
  assert.equal(posted[1].msg.psk.length, 32);
  assert.equal(posted[1].transfer.length, 2);
  assert.equal(freed, 1);
  assert.equal(finishedFreed, 1);

  // Wrong password reports "wrong" and frees native state.
  await handle({ type: "start", id: 2, password: "wrong" });
  await handle({ type: "finish", id: 2, answer: new Uint8Array([1]), grant: new Uint8Array([1]) });
  assert.equal(posted.at(-1).msg.type, "error");
  assert.equal(posted.at(-1).msg.code, "wrong");
  assert.equal(freed, 2);

  // Cancel frees native state immediately.
  await handle({ type: "start", id: 3, password: "other" });
  await handle({ type: "cancel", id: 3 });
  assert.equal(freed, 3);
});

test("password-worker cancel during ensureWasm prevents materializing or leaking plaintext WebPassword", async () => {
  const posted = [];
  let startedCount = 0;
  let releaseWasm;
  const wasmGate = new Promise((resolve) => {
    releaseWasm = resolve;
  });
  class CountingPassword {
    static start() {
      startedCount += 1;
      return {
        request: () => new Uint8Array([1]),
        finish: () => ({ last: new Uint8Array([2]), psk: new Uint8Array(32), free() {} }),
        free() {},
      };
    }
  }
  const handle = createPasswordWorkerHandler({
    initWasm: () => wasmGate,
    Password: CountingPassword,
    post: (msg, transfer) => posted.push({ msg, transfer }),
  });

  const pendingStart = handle({ type: "start", id: 7, password: "secret-password" });
  await handle({ type: "cancel", id: 7 });
  releaseWasm();
  await pendingStart;

  assert.equal(startedCount, 0, "cancelled start must never construct WebPassword after WASM init");
  assert.equal(posted.length, 0, "cancelled start emits no started/error message");
});

test("video-worker decodes frames, posts done/stats to self, and repaints retained WebGL2 texture on filter/resize/visibility", async () => {
  const selfMessages = [];
  const prevSelf = globalThis.self;
  const prevDecoder = globalThis.VideoDecoder;
  const prevChunk = globalThis.EncodedVideoChunk;
  const prevRaf = globalThis.requestAnimationFrame;

  class FakeVideoDecoder {
    constructor({ output }) {
      this.output = output;
      this.state = "unconfigured";
      this.decodeQueueSize = 0;
    }
    configure() {
      this.state = "configured";
    }
    decode(chunk) {
      this.output({ timestamp: chunk.timestamp, close() {} });
    }
    reset() {
      this.state = "unconfigured";
    }
    close() {
      this.state = "closed";
    }
  }
  class FakeEncodedVideoChunk {
    constructor(init) {
      Object.assign(this, init);
    }
  }

  const fakeSelf = {
    onmessage: null,
    postMessage(msg) {
      selfMessages.push(msg);
    },
  };
  const fakeCanvas = {
    width: 2,
    height: 2,
    getContext(kind) {
      if (kind === "2d") return { drawImage() {}, clearRect() {} };
      return null;
    },
  };

  const rafQueue = [];
  globalThis.self = fakeSelf;
  globalThis.VideoDecoder = FakeVideoDecoder;
  globalThis.EncodedVideoChunk = FakeEncodedVideoChunk;
  globalThis.requestAnimationFrame = (cb) => {
    rafQueue.push(cb);
    return rafQueue.length;
  };
  const drainRaf = () => {
    while (rafQueue.length > 0) rafQueue.shift()(0);
  };
  try {
    await import("../../page/video-worker.js");
    fakeSelf.onmessage({ data: { type: "init", canvas: fakeCanvas, hidden: false } });
    fakeSelf.onmessage({ data: { type: "start", sessionId: 7, codecs: [1] } });

    fakeSelf.onmessage({
      data: { type: "frame", sessionId: 7, frame: 1, width: 640, height: 360, key: true, format: 1, codec: "avc1.640028", bytes: new Uint8Array([1]) },
    });
    drainRaf();
    assert.deepEqual(
      selfMessages.filter((m) => m.type === "done").map((m) => m.frames),
      [[1]],
    );
    const paintedMsg = selfMessages.find((m) => m.type === "painted");
    assert.equal("videoStats" in paintedMsg, false);
    fakeSelf.onmessage({ data: { type: "stats", sessionId: 7 } });
    const pulledStats = selfMessages.find((m) => m.type === "stats" && m.sessionId === 7)?.videoStats;
    assert.ok(pulledStats && typeof pulledStats.presentWaitMs === "number" && pulledStats.presentWaitMs >= 0);
    assert.deepEqual({ ...pulledStats, presentWaitMs: 0 }, {
      decodeQueueSize: 0,
      held: 0,
      heldAgeMs: 0,
      presentWaitMs: 0,
      presentDrops: 0,
      queueFlushes: 0,
      keyFlushes: 0,
      recovers: 0,
      jitterMs: 0,
    });
    fakeSelf.onmessage({ data: { type: "reset", sessionId: 7 } });

    // Re-init with a WebGL2 canvas: verify displaySize, filter, and visibility restore redraw static 0 fps frames.
    const glCalls = { uploads: 0, draws: 0, viewports: [], sharpness: [] };
    const sharpnessLoc = { name: "sharpness" };
    const fakeGl = {
      VERTEX_SHADER: 1, FRAGMENT_SHADER: 2, COMPILE_STATUS: 3, LINK_STATUS: 4,
      ARRAY_BUFFER: 5, STATIC_DRAW: 6, FLOAT: 7, TEXTURE_2D: 8,
      TEXTURE_WRAP_S: 9, TEXTURE_WRAP_T: 10, CLAMP_TO_EDGE: 11,
      TEXTURE_MIN_FILTER: 12, TEXTURE_MAG_FILTER: 13, LINEAR: 14, NEAREST: 19,
      LINEAR_MIPMAP_LINEAR: 20, MAX_TEXTURE_SIZE: 21, UNPACK_FLIP_Y_WEBGL: 15,
      RGBA: 16, UNSIGNED_BYTE: 17, TRIANGLE_STRIP: 18,
      createProgram: () => ({}), createShader: () => ({}), shaderSource() {}, compileShader() {},
      getShaderParameter: () => true, attachShader() {}, linkProgram() {}, getProgramParameter: () => true,
      useProgram() {}, createBuffer: () => ({}), bindBuffer() {}, bufferData() {}, getAttribLocation: () => 0,
      enableVertexAttribArray() {}, vertexAttribPointer() {}, createTexture: () => ({}), bindTexture() {},
      texParameteri() {}, pixelStorei() {}, getParameter: () => 16384,
      getUniformLocation: (_p, name) => (name === "sharpness" ? sharpnessLoc : { name }),
      viewport: (...args) => glCalls.viewports.push(args),
      texImage2D: () => { glCalls.uploads += 1; },
      uniform2f() {}, uniform1i() {},
      uniform1f: (loc, val) => { if (loc === sharpnessLoc) glCalls.sharpness.push(val); },
      drawArrays: () => { glCalls.draws += 1; },
    };
    const glCanvas = { width: 2, height: 2, getContext: (kind) => (kind === "webgl2" ? fakeGl : null) };
    fakeSelf.onmessage({ data: { type: "init", canvas: glCanvas, filter: "auto", displayWidth: 1689, displayHeight: 950, hidden: false } });
    fakeSelf.onmessage({ data: { type: "start", sessionId: 8, codecs: [1] } });
    fakeSelf.onmessage({
      data: { type: "frame", sessionId: 8, frame: 1, width: 2560, height: 1440, key: true, format: 1, codec: "avc1.640034", bytes: new Uint8Array([1]) },
    });
    drainRaf();
    assert.equal(glCalls.uploads, 1);
    assert.equal(glCalls.draws, 1);
    assert.deepEqual(glCalls.viewports.at(-1), [0, 0, 1689, 950]);
    assert.equal(glCalls.sharpness.at(-1), 0);

    // Filter switch & resize & visibility restore immediately repaint the retained texture with zero new frames.
    fakeSelf.onmessage({ data: { type: "filter", filter: "sharp" } });
    assert.equal(glCalls.uploads, 1);
    assert.equal(glCalls.draws, 2);
    assert.ok(glCalls.sharpness.at(-1) > 0);

    fakeSelf.onmessage({ data: { type: "displaySize", width: 1920, height: 1080 } });
    assert.equal(glCalls.uploads, 1);
    assert.equal(glCalls.draws, 3);
    assert.deepEqual(glCalls.viewports.at(-1), [0, 0, 1920, 1080]);

    fakeSelf.onmessage({ data: { type: "hidden", hidden: true } });
    fakeSelf.onmessage({ data: { type: "hidden", hidden: false } });
    assert.equal(glCalls.uploads, 1);
    assert.equal(glCalls.draws, 4, "visibility restore repaints static frame cleanly with preserveDrawingBuffer:false");
    fakeSelf.onmessage({ data: { type: "reset", sessionId: 8 } });

    // M27: per-frame decodeMs survives depth-2 PresentQueue buffering without overwriting or dropping.
    const prevNow = performance.now;
    let fakeNow = 200;
    performance.now = () => fakeNow;
    try {
      let decodeLatency = 4;
      class TimedDecoder extends FakeVideoDecoder {
        decode(chunk) {
          fakeNow += decodeLatency;
          this.output({ timestamp: chunk.timestamp, close() {} });
        }
      }
      globalThis.VideoDecoder = TimedDecoder;
      selfMessages.length = 0;
      fakeSelf.onmessage({ data: { type: "start", sessionId: 10, codecs: [1] } });
      fakeNow = 200;
      decodeLatency = 4;
      fakeSelf.onmessage({
        data: { type: "frame", sessionId: 10, frame: 1, width: 640, height: 360, key: true, format: 1, codec: "avc1.640028", bytes: new Uint8Array([1]) },
      });
      fakeNow = 216;
      decodeLatency = 11;
      fakeSelf.onmessage({
        data: { type: "frame", sessionId: 10, frame: 2, width: 640, height: 360, key: false, format: 1, codec: "avc1.640028", bytes: new Uint8Array([2]) },
      });
      fakeNow = 234;
      rafQueue.shift()(0);
      fakeSelf.onmessage({ data: { type: "stats", sessionId: 10 } });
      const statsAfterFirst = selfMessages.find((m) => m.type === "stats" && m.sessionId === 10)?.videoStats;
      assert.equal(statsAfterFirst?.presentWaitMs, 30, "stats query exposes frame present-queue wait");
      drainRaf();
      const painted = selfMessages.filter((m) => m.type === "painted" && m.sessionId === 10);
      assert.deepEqual(
        painted.map((m) => [m.frame, m.decodeMs]),
        [[1, 4], [2, 11]],
        "each frame retains its own decodeMs across depth-2 PresentQueue",
      );
      assert.equal(painted.every((m) => !("videoStats" in m)), true, "painted messages omit per-frame videoStats");

      // Worker "stats" query exposes live held count and oldest held age when frames await output().
      class StalledDecoder extends FakeVideoDecoder {
        decode() {}
      }
      globalThis.VideoDecoder = StalledDecoder;
      selfMessages.length = 0;
      fakeSelf.onmessage({ data: { type: "start", sessionId: 11, codecs: [1] } });
      fakeNow = 500;
      fakeSelf.onmessage({
        data: { type: "frame", sessionId: 11, frame: 1, width: 640, height: 360, key: true, format: 1, codec: "avc1.640028", bytes: new Uint8Array([1]) },
      });
      fakeNow = 565;
      fakeSelf.onmessage({ data: { type: "stats", sessionId: 11 } });
      const statsMsg = selfMessages.find((m) => m.type === "stats" && m.sessionId === 11);
      assert.equal(statsMsg?.videoStats?.held, 1);
      assert.equal(statsMsg?.videoStats?.heldAgeMs, 65);
      fakeSelf.onmessage({ data: { type: "reset", sessionId: 11 } });
    } finally {
      performance.now = prevNow;
    }
  } finally {
    globalThis.self = prevSelf;
    globalThis.VideoDecoder = prevDecoder;
    globalThis.EncodedVideoChunk = prevChunk;
    globalThis.requestAnimationFrame = prevRaf;
  }
});
