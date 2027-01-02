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
          export class GuestTab {}
          export class WebKey {}
          export const StepKind = {
            Send: 0, Answer: 1, Jpeg: 2, Pointer: 3, Pending: 4, Refused: 5, Offer: 6, Video: 7, Sound: 8,
            QualityState: 9, Receiving: 10, LaneAnswered: 11, LaneRefused: 12, LaneKeysFailed: 13,
            LaneSwitched: 14, LaneEnded: 15, P2pConsent: 16, P2pRtcSignal: 17, OfferExt: 18,
            CursorKeyword: 19, CursorShape: 20, CursorUse: 21, CursorHidden: 22, PaceStats: 23, MicState: 24,
          };
          export function pickCodec(offered, canH264, canHevc, canAv1) {
            if (offered & 4 && canAv1) return 3;
            if (offered & 2 && canHevc) return 2;
            return offered & 1 && canH264 ? 1 : 0;
          }
        `,
      };
    }
    return nextLoad(url, context);
  },
});

const { createPasswordWorkerHandler } = await import("../../page/password-worker.js");
const { createTransportWorkerHandler } = await import("../../page/transport-worker.js");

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

function createPairedPorts() {
  const makePort = (peerRef) => ({
    onmessage: null,
    closed: false,
    postMessage(data) {
      if (this.closed) return;
      peerRef.current?.onmessage?.({ data });
    },
    start() {},
    close() {
      this.closed = true;
    },
  });
  const ref1 = { current: null };
  const ref2 = { current: null };
  const port1 = makePort(ref2);
  const port2 = makePort(ref1);
  ref1.current = port1;
  ref2.current = port2;
  return { port1, port2 };
}

test("transport-worker hosts GuestTab and WebSocket off main thread, forwards video over MessageChannel with zero main-thread hop, and isolates secret", async () => {
  const mainMessages = [];
  const portMessages = [];
  const sockets = [];
  const tabCalls = {
    started: [],
    shown: [],
    chosen: [],
    keys: [],
    pointers: [],
    freed: 0,
  };
  const SECRET = "fragment-only-secret-never-leaked";

  class FakeWebSocket {
    static OPEN = 1;
    static CLOSED = 3;
    constructor(url) {
      this.url = url;
      this.readyState = 0;
      this.bufferedAmount = 0;
      this.sent = [];
      this.closed = false;
      sockets.push(this);
    }
    send(data) {
      this.sent.push(data);
    }
    close() {
      this.closed = true;
      this.readyState = 3;
    }
  }

  let nextStep = null;
  const FakeTab = {
    start(id, secret, width, height, dpr, rate, codecsMask) {
      tabCalls.started.push({ id, secret, width, height, dpr, rate, codecsMask });
      return {
        hello: () => new Uint8Array([1, 2]),
        take: () => nextStep,
        choose(codec) {
          tabCalls.chosen.push(codec);
          return new Uint8Array([4, codec]);
        },
        shown(frame) {
          tabCalls.shown.push(frame);
          return new Uint8Array([3, frame]);
        },
        key(code, isDown, isRepeat) {
          tabCalls.keys.push([code, isDown, isRepeat]);
          return new Uint8Array([20, isDown ? 1 : 0]);
        },
        pointerButtons(x, y, buttons) {
          tabCalls.pointers.push([x, y, buttons]);
          return new Uint8Array([17, buttons]);
        },
        hasFeedback: () => false,
        offersPointer: () => true,
        hostOffersMic: () => false,
        free() {
          tabCalls.freed += 1;
        },
      };
    },
  };

  const Step = {
    Send: 0,
    Answer: 1,
    Jpeg: 2,
    Pointer: 3,
    Pending: 4,
    Refused: 5,
    Offer: 6,
    Video: 7,
    Sound: 8,
    QualityState: 9,
    Receiving: 10,
    LaneAnswered: 11,
    LaneRefused: 12,
    LaneKeysFailed: 13,
    LaneSwitched: 14,
    LaneEnded: 15,
    P2pConsent: 16,
    P2pRtcSignal: 17,
    OfferExt: 18,
    CursorKeyword: 19,
    CursorShape: 20,
    CursorUse: 21,
    CursorHidden: 22,
    PaceStats: 23,
    MicState: 24,
  };

  const videoPort = {
    onmessage: null,
    postMessage(msg, transfer = []) {
      portMessages.push({ msg, transfer });
    },
    start() {},
    close() {},
  };

  const handle = createTransportWorkerHandler({
    initWasm: async () => {},
    Tab: FakeTab,
    Step,
    pick: (offered, canH264) => (offered & 1 && canH264 ? 1 : 0),
    WebSocketCtor: FakeWebSocket,
    post: (msg, transfer = []) => mainMessages.push({ msg, transfer }),
  });

  await handle({ type: "init", isRig: false });
  assert.equal(mainMessages.at(-1).msg.type, "ready");
  await handle({ type: "setVideoPort", port: videoPort });
  await handle({
    type: "openSession",
    sessionId: 1,
    videoSessionId: 9,
    url: "wss://relay.example/g/LINK?side=guest",
    routeIsUnproxied: false,
    canWebConnectDatagrams: false,
    isWeb: false,
  });
  assert.equal(sockets.length, 1);
  assert.equal(sockets[0].url.includes(SECRET), false);

  await handle({
    type: "startTab",
    sessionId: 1,
    videoSessionId: 9,
    mode: "guest",
    id: "LINK",
    secret: SECRET,
    vp: { width: 1280, height: 720, dprPermille: 2000, displayRate: 60 },
    codecsMask: 1,
    decodes: { h264: true, hevc: false, av1: false, h264Hardware: true },
  });
  assert.equal(tabCalls.started[0].secret, SECRET);

  sockets[0].readyState = FakeWebSocket.OPEN;
  sockets[0].onopen();
  assert.equal(sockets[0].sent.length, 1);
  assert.deepEqual([...sockets[0].sent[0]], [1, 2]);

  nextStep = { kind: Step.Answer, input: true, free() {} };
  sockets[0].onmessage({ data: new Uint8Array([99]).buffer });
  assert.ok(mainMessages.some((m) => m.msg.type === "step" && m.msg.kind === Step.Answer));

  nextStep = { kind: Step.Offer, offered: 0x11, offersSound: false, offersKeys: true, free() {} };
  sockets[0].onmessage({ data: new Uint8Array([98]).buffer });
  assert.deepEqual(tabCalls.chosen, [1]);
  assert.equal(portMessages[0].msg.type, "start");
  assert.equal(portMessages[0].msg.sessionId, 9);
  assert.deepEqual(portMessages[0].msg.codecs, [1]);

  const encoded = new Uint8Array([0x00, 0x00, 0x00, 0x01, 0x67, 0x42]);
  const mainCountBeforeVideo = mainMessages.length;
  nextStep = {
    kind: Step.Video,
    frame: 42,
    width: 1920,
    height: 1080,
    key: true,
    videoCodec: 1,
    codec: "avc1.640028",
    video: () => encoded,
    free() {},
  };
  sockets[0].onmessage({ data: new Uint8Array([97]).buffer });

  const framePortMsg = portMessages.find((m) => m.msg.type === "frame");
  assert.ok(framePortMsg);
  assert.equal(framePortMsg.msg.frame, 42);
  assert.equal(framePortMsg.msg.sessionId, 9);
  assert.equal(framePortMsg.transfer.length, 1);
  assert.equal(
    mainMessages.slice(mainCountBeforeVideo).some((m) => m.msg.type === "frame" || m.msg.type === "videoFrame"),
    false,
  );

  videoPort.onmessage({ data: { type: "done", sessionId: 9, frames: [42] } });
  assert.deepEqual(tabCalls.shown, [42]);

  await handle({ type: "inputKey", sessionId: 1, code: "KeyA", isDown: true, isRepeat: false });
  await handle({ type: "inputPointerButtons", sessionId: 1, x: 500, y: 300, buttons: 1 });
  assert.deepEqual(tabCalls.keys, [["KeyA", true, false]]);
  assert.deepEqual(tabCalls.pointers, [[500, 300, 1]]);

  assert.equal(JSON.stringify(mainMessages).includes(SECRET), false);

  await handle({ type: "closeSession", sessionId: 1 });
  assert.equal(tabCalls.freed, 1);
  assert.equal(sockets[0].closed, true);
  assert.equal(portMessages.at(-1).msg.type, "reset");
});

test("transport-worker and video-worker exchange frames and Shown ACKs directly over MessageChannel without main-thread frame hops", async () => {
  const prevSelf = globalThis.self;
  const prevDecoder = globalThis.VideoDecoder;
  const prevChunk = globalThis.EncodedVideoChunk;
  const prevRaf = globalThis.requestAnimationFrame;

  const videoSelfMessages = [];
  const mainTransportMessages = [];
  const rafQueue = [];
  const sockets = [];
  const shownFrames = [];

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
  class FakeWebSocket {
    static OPEN = 1;
    static CLOSED = 3;
    constructor(url) {
      this.url = url;
      this.readyState = 1;
      this.bufferedAmount = 0;
      this.sent = [];
      sockets.push(this);
    }
    send(data) {
      this.sent.push(data);
    }
    close() {
      this.readyState = 3;
    }
  }

  let datagramVideoCallback = null;
  const fakeSelf = {
    onmessage: null,
    postMessage(msg) {
      videoSelfMessages.push(msg);
    },
  };
  const fakeCanvas = {
    width: 2,
    height: 2,
    getContext: (kind) => (kind === "2d" ? { drawImage() {}, clearRect() {} } : null),
  };

  globalThis.self = fakeSelf;
  globalThis.VideoDecoder = FakeVideoDecoder;
  globalThis.EncodedVideoChunk = FakeEncodedVideoChunk;
  globalThis.requestAnimationFrame = (cb) => {
    rafQueue.push(cb);
    return rafQueue.length;
  };

  try {
    await import("../../page/video-worker.js?direct-port");
    const { port1, port2 } = createPairedPorts();
    fakeSelf.onmessage({ data: { type: "init", canvas: fakeCanvas, hidden: false } });
    fakeSelf.onmessage({ data: { type: "setTransportPort", port: port2 } });

    let nextStep = null;
    const handleTransport = createTransportWorkerHandler({
      initWasm: async () => {},
      Tab: {
        start: () => ({
          hello: () => new Uint8Array([1]),
          take: () => nextStep,
          choose: (codec) => new Uint8Array([4, codec]),
          shown: (frame) => {
            shownFrames.push(frame);
            return new Uint8Array([3, frame]);
          },
          hasFeedback: () => false,
          free() {},
        }),
      },
      Step: {
        Send: 0, Answer: 1, Offer: 6, Video: 7, Sound: 8, Pending: 4, Pointer: 3,
      },
      pick: (offered, canH264) => (offered & 1 && canH264 ? 1 : 0),
      WebSocketCtor: FakeWebSocket,
      createLaneFn: (opts) => {
        datagramVideoCallback = opts.video;
        return {
          consider() {},
          close() {},
          text() {},
          isOnDatagrams: () => true,
          isDirectP2p: () => false,
          decodeFailed: () => false,
          stats: () => null,
        };
      },
      post: (msg) => mainTransportMessages.push(msg),
    });

    await handleTransport({ type: "init", isRig: false });
    await handleTransport({ type: "setVideoPort", port: port1 });
    await handleTransport({
      type: "openSession",
      sessionId: 1,
      videoSessionId: 55,
      url: "wss://relay.example/g/LINK?side=guest",
    });
    await handleTransport({
      type: "startTab",
      sessionId: 1,
      videoSessionId: 55,
      mode: "guest",
      id: "LINK",
      secret: "test-secret",
      codecsMask: 1,
      decodes: { h264: true, hevc: false, av1: false, h264Hardware: true },
    });
    sockets[0].onopen();

    nextStep = { kind: 6, offered: 1, offersSound: false, offersKeys: false, free() {} };
    sockets[0].onmessage({ data: new Uint8Array([1]).buffer });

    const beforeDatagramMainCount = mainTransportMessages.length;
    datagramVideoCallback({
      frame: 10,
      width: 1280,
      height: 720,
      key: true,
      videoCodec: 1,
      codec: "avc1.640028",
      video: () => new Uint8Array([0, 0, 0, 1, 0x65]),
    });

    while (rafQueue.length > 0) rafQueue.shift()(0);

    assert.deepEqual(shownFrames, [10]);
    assert.equal(
      videoSelfMessages.some((m) => m.type === "done"),
      false,
    );
    assert.equal(
      videoSelfMessages.some((m) => m.type === "painted" && m.frame === 10 && m.sessionId === 55),
      true,
    );
    assert.equal(mainTransportMessages.length, beforeDatagramMainCount);

    await handleTransport({ type: "closeSession", sessionId: 1 });
  } finally {
    globalThis.self = prevSelf;
    globalThis.VideoDecoder = prevDecoder;
    globalThis.EncodedVideoChunk = prevChunk;
    globalThis.requestAnimationFrame = prevRaf;
  }
});

