// Tests for privacy-safe browser diagnostics (`page/diagnostics.js`), upgraded `.stats` popover
// and Copy diagnostics control (`page/chrome.js`, `page/guest.js`), transport/video telemetry
// (`page/p2p.js`, `page/datagram.js`, `page/video.js`), and live WebRTC SRTT feedback.
import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { test } from "node:test";

import { createDiagnostics, CSV_HEADER, formatPopoverSummary, MAX_EVENTS, MAX_SAMPLES } from "../../page/diagnostics.js";
import { createP2pController, P2P_CHANNEL_LABEL } from "../../page/p2p.js";
import { createDatagramCounts, createLane } from "../../page/datagram.js";
import { createVideo, H264 } from "../../page/video.js";

const STEP = {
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

const standIn = `
export default async function init() {}
export const StepKind = ${JSON.stringify(STEP)};
export const QualityPreset = { Native: 0, SharpText: 1, SmoothMotion: 2, LowBandwidth: 3 };
const settings = () => ({ manual: false, scalePermille: 1000, priority: 2, maxFps: 0, maxBitrateKbps: 0, reduceAudio: false, free() {} });
export function connectingSentence() { return "Connecting…"; }
export function reconnectingSentence() { return "Reconnecting…"; }
export function qualityDefaults() { return settings(); }
export function qualityPreset() { return settings(); }
export function qualityWords() { return new Proxy({}, { get: () => "word" }); }
export function micWords() { return new Proxy({ free() {} }, { get: (t, p) => (p === "free" ? t.free : "word") }); }
export function micStateNote() { return undefined; }
export function micHostDriverMissingOn(host) { return "Install the RDX microphone on " + host + " to use your microphone."; }
export function pickCodec(offered, canH264) { return (offered & 1) && canH264 ? 1 : 0; }
export function maxMotion() { return 16384; }
export function maxWheel() { return 4096; }
export function buildVersion() { return globalThis.__diagTest?.version ?? "0.2.0-rc.15"; }
export class WebKey { static make() { return new WebKey(); } get public() { return new Uint8Array(32); } free() {} }
export class WebPassword { free() {} }
export const GuestTab = {
  isPasswordNeeded: () => false,
  startWeb() {
    const s = globalThis.__diagTest;
    return {
      free() {},
      hello: () => new Uint8Array([1]),
      take: () => s.nextStep,
      hasFeedback: () => false,
      offersPointer: () => false,
      pointerButtons: () => new Uint8Array([2]),
      releaseKey: () => undefined,
      releaseOrdinaryKey: () => undefined,
      shown: () => new Uint8Array([7]),
      choose: (c) => new Uint8Array([9, c]),
      listen: () => new Uint8Array([12]),
      quality: () => new Uint8Array([13]),
      hostSupportsWebRtcP2p: () => true,
      p2pConsent: (allow) => { s.consents.push(allow); return new Uint8Array([26, allow ? 1 : 0]); },
      p2pRtcSignal: (attemptId, kind, payload) => { s.signals.push({ attemptId, kind, payload }); return new Uint8Array([28, 1, attemptId, kind]); },
      sendDiagnosticsMode: (enabled) => {
        s.diagModes.push(Boolean(enabled));
        return new Uint8Array([34, enabled ? 1 : 0]);
      },
      datagramStats: () => s.dgStats,
      setDatagramSrttUs: (us) => { s.srttUs.push(us); },
      datagramHello: (attempt) => new Uint8Array([21, 1, attempt, 1]),
      datagramHelloWebRtc: (attempt) => { s.webrtcHellos.push(attempt); return new Uint8Array([21, 1, attempt, 3]); },
      datagramSilent: (reason) => new Uint8Array([24, 0, reason]),
      datagram: () => ({ nextReply: () => undefined, nextFrame: () => undefined, nextSound: () => undefined, stream: () => undefined, wakeAt: undefined, free() {} }),
      datagramTimer: () => ({ nextReply: () => undefined, nextFrame: () => undefined, nextSound: () => undefined, stream: () => undefined, wakeAt: undefined, free() {} }),
      datagramEnd: () => ({ stream: () => new Uint8Array([24, 0, 2]), free() {} }),
    };
  },
};`;

registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === "./pkg/rdx_guest_page.js") {
      return { url: `data:text/javascript,${encodeURIComponent(standIn)}`, shortCircuit: true };
    }
    return nextResolve(specifier, context);
  },
  load(url, context, nextLoad) {
    const { pathname } = new URL(url);
    if (!pathname.includes("/page/") || !pathname.endsWith(".js")) {
      return nextLoad(url, context);
    }
    return nextLoad(url, { ...context, format: "module" });
  },
});

const flush = () => new Promise((resolve) => setImmediate(resolve));

function makeMockNode(tag) {
  const listeners = new Map();
  const classes = new Set();
  const attributes = {};
  const node = {
    tagName: tag.toUpperCase(),
    hidden: false,
    textContent: "",
    value: "",
    tabIndex: 0,
    style: {},
    attributes,
    children: [],
    parent: null,
    classList: {
      add(c) { classes.add(c); },
      remove(c) { classes.delete(c); },
      toggle(c, on) { if (on) classes.add(c); else classes.delete(c); },
      contains(c) { return classes.has(c); },
    },
    setAttribute(name, value) { attributes[name] = String(value); },
    getAttribute(name) { return attributes[name]; },
    removeAttribute(name) { delete attributes[name]; },
    append(...items) {
      for (const item of items) {
        if (!item) continue;
        item.parent = node;
        node.children.push(item);
      }
    },
    replaceChildren(...items) {
      node.children = [];
      node.append(...items);
    },
    remove() {
      if (!node.parent) return;
      const at = node.parent.children.indexOf(node);
      if (at >= 0) node.parent.children.splice(at, 1);
      node.parent = null;
    },
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    removeEventListener() {},
    click() {
      for (const fn of listeners.get("click") ?? []) fn({ target: node, preventDefault() {} });
    },
    focus() {},
    select() {},
    contains(other) {
      for (let at = other; at; at = at.parent) if (at === node) return true;
      return false;
    },
    getBoundingClientRect: () => ({ left: 0, top: 0, right: 100, bottom: 36 }),
    getContext: () => ({ drawImage() {}, clearRect() {} }),
  };
  return node;
}

function walk(root, out = []) {
  out.push(root);
  for (const child of root.children) walk(child, out);
  return out;
}

test("diagnostics ring buffers evict cleanly at 120 samples and 80 events and format compact CSV and summary", () => {
  let clock = 10_000;
  const diag = createDiagnostics({ now: () => clock, mode: "web_connect", version: "0.2.0-rc.15" });
  diag.onSessionStart({ replacement: false, route: "proxied" });

  // Push 95 additional events (96 total including session_start) -> 16 dropped, 80 retained.
  for (let i = 1; i <= 95; i += 1) {
    clock += 100;
    diag.recordEvent("lane_refused", { reason: i });
  }

  // Push 135 1 Hz samples -> 15 dropped, 120 retained, with monotonically rising datagram deltas.
  for (let s = 0; s < 135; s += 1) {
    clock += 1000;
    diag.updatePaceStats({
      onDatagrams: true,
      stalled: false,
      dgHeld: false,
      proxied: false,
      laneKind: "webrtc",
      bottleneck: s === 134 ? "queue" : "none",
      lastCutReason: s === 134 ? "queue" : "none",
      maxQp: 28,
      targetKbps: 12400,
      measuredKbps: 12100,
      carryCapKbps: 25000,
      ceilingKbps: 30000,
      rttMs: 42,
      minRttMs: 35,
      jitterMs: 6,
      queueMs: 4,
      fecOverheadPermille: 80,
      encodeMs: 3,
      sizerCapPermille: 1000,
      targetFps: 60,
      inFlight: 2,
      cuts: s === 134 ? 1 : 0,
      lossCuts: 0,
      stallCuts: 0,
      raises: 4,
    });
    diag.sample({
      frameStats: { framesPerSecond: 60, megabitsPerSecond: 12.4, decodeMs: 2.3, width: 2560, height: 1440, codec: "H.264" },
      laneStats: { phase: "datagram", carrier: "webrtc", datagramSize: 1148, fallbacks: 0, isOff: false },
      p2pStats: {
        rttMs: 42,
        localType: "srflx",
        remoteType: "host",
        protocol: "udp",
        bytesSent: 5000,
        bytesReceived: 9_000_000,
        packetsSent: 50,
        packetsReceived: 8000,
        packetsLost: 0,
        dcBufferedBytes: 128,
      },
      dgStats: {
        framesComplete: (s + 1) * 60,
        framesRecovered: (s + 1) * 2,
        lossEvents: s + 1,
        recoversSent: 0,
        shardsReceived: (s + 1) * 98,
        shardsExpected: (s + 1) * 100,
        jitterUs: 4200,
        reorderGraceUs: 30_000,
        srttUs: 42_000,
        datagramSize: 1148,
      },
      videoStats: {
        decodeQueueSize: 1,
        held: 2,
        heldAgeMs: 14.2,
        presentWaitMs: 8.5,
        presentDrops: 2,
        queueFlushes: s >= 133 ? 1 : 0,
        keyFlushes: s >= 134 ? 1 : 0,
        recovers: s >= 133 ? 1 : 0,
        jitterMs: 1.5,
      },
      qualityRequested: { manual: false, priority: 2, scale_permille: 1000, max_fps: 0, max_bitrate_kbps: 0, reduce_audio: false },
      qualityEffective: { native_width: 2560, native_height: 1440, width: 2560, height: 1440, fps: 60, bitrate_kbps: 12400, audio: 1 },
      filter: "auto",
      wsBufferedBytes: 0,
      visibility: "visible",
      display: { width: 1440, height: 900, dpr: 2, rateHz: 60, pictureWidth: 2560, pictureHeight: 1440 },
      h264Hardware: true,
    });
  }

  const text = diag.formatExport();
  const lines = text.trimEnd().split("\n");
  assert.equal(lines[0], "RDX Web Diagnostics");
  assert.ok(lines.includes("version: 0.2.0-rc.15 (web_connect)"));
  assert.ok(lines.includes("codec: H.264 (hw)"));
  assert.ok(lines.includes("video: 2560x1440 (native 2560x1440, display 1440x900@60Hz dpr=2.0)"));
  assert.ok(lines.includes("path: Direct (P2P · srflx/host · udp)"));
  assert.ok(lines.some((l) => l.startsWith("host_pace: target=12400kbps@60fps measured=12100kbps carry_cap=25000kbps ceiling=30000kbps bottleneck=queue last_cut=queue")));
  assert.ok(lines.some((l) => l.startsWith("datagram_totals: frames_complete=8100 frames_recovered=270 loss_events=135")));
  assert.ok(lines.some((l) => l.startsWith("p2p_totals: ice=srflx/host proto=udp rtt_ms=42.0")));
  assert.ok(lines.some((l) => l.startsWith("video_totals: dec_q=1 present_drops=2 queue_flushes=1 key_flushes=1 recovers=1 present_jit_ms=1.5 held=2 held_age_ms=14.2 present_wait_ms=8.5")));

  // Event ring: bounded to MAX_EVENTS (80), with "(N earlier)" showing total dropped events.
  const evStart = lines.indexOf("events:");
  const samplesStart = lines.findIndex((l) => l.startsWith("samples"));
  assert.ok(evStart > 0 && samplesStart > evStart);
  const eventLines = lines.slice(evStart + 1, samplesStart);
  assert.match(eventLines[0], /^  \(\d+ earlier\)$/);
  assert.equal(eventLines.length - 1, MAX_EVENTS, "exactly 80 newest events retained");
  assert.ok(eventLines.some((l) => l.includes("decoder_flush kind=queue count=1")));
  assert.ok(eventLines.some((l) => l.includes("decoder_flush kind=key count=1")));
  assert.ok(eventLines.some((l) => l.includes("bottleneck_change why=queue tgt=12400kbps")));
  assert.ok(eventLines.some((l) => l.includes("cut_reason cut=queue why=queue tgt=12400kbps")));

  // Sample ring: bounded to MAX_SAMPLES (120), header matches spec, 20 columns per row.
  assert.equal(lines[samplesStart], "samples (15 earlier):");
  assert.equal(lines[samplesStart + 1], CSV_HEADER);
  const csvRows = lines.slice(samplesStart + 2);
  assert.equal(csvRows.length, MAX_SAMPLES, "exactly 120 newest 1 Hz samples retained");
  const lastCols = csvRows.at(-1).split(",");
  assert.equal(lastCols.length, 20);
  // [t, path, fps, rx_kbps, dec_ms, res, tgt_kbps, tgt_fps, meas_kbps, cap_kbps, rtt, min_rtt, jit, q_ms, loss_ev, fec_fr, sh_loss_pm, fec_pm, enc_ms, why]
  assert.deepEqual(lastCols.slice(1), [
    "p2p",
    "60.0",
    "12400",
    "2.3",
    "2560x1440",
    "12400",
    "60",
    "12100",
    "25000",
    "42",
    "35",
    "6",
    "4",
    "1",
    "2",
    "20",
    "80",
    "3",
    "queue",
  ]);
});

test("strict privacy allowlist strips all IPs, ports, emails, host UUIDs, SDP, ICE candidates, URLs, and tokens", async () => {
  const SYNTHETIC_SECRETS = [
    "198.51.100.42",
    "203.0.113.7",
    "2001:db8::cafe:42",
    "51820",
    "44321",
    "alice.test@example.invalid",
    "11111111-2222-3333-4444-555555555555",
    "SECRETUFRAG",
    "SECRET_SDP_FINGERPRINT",
    "relay.example.invalid",
    "Bearer tok_synthetic_9876543210",
    "tok_synthetic_9876543210",
    "Mozilla/5.0 SecretBrowser",
  ];

  // 1. Mock RTCPeerConnection.getStats() packed with realistic & poisoned private fields.
  const pcs = [];
  class PoisonedPC {
    constructor() {
      this.connectionState = "connected";
      this.iceConnectionState = "connected";
      this.channels = [];
      pcs.push(this);
    }
    createDataChannel(label) {
      const ch = { label, readyState: "open", bufferedAmount: 256, close() {} };
      this.channels.push(ch);
      return ch;
    }
    async createOffer() {
      return { type: "offer", sdp: "v=0\r\no=- 1 2 IN IP4 198.51.100.42\r\na=ice-ufrag:SECRETUFRAG\r\n" };
    }
    async setLocalDescription(d) { this.localDescription = d; }
    async getStats() {
      return new Map([
        ["T0", { id: "T0", type: "transport", selectedCandidatePairId: "CP1", dtlsState: "connected" }],
        [
          "CP1",
          {
            id: "CP1",
            type: "candidate-pair",
            state: "succeeded",
            nominated: true,
            localCandidateId: "LC1",
            remoteCandidateId: "RC1",
            currentRoundTripTime: 0.044,
            bytesSent: 1200,
            bytesReceived: 98000,
            packetsSent: 12,
            packetsReceived: 90,
            packetsDiscardedOnSend: 1,
            address: "198.51.100.42",
            sdp: "v=0\r\na=fingerprint:sha-256 SECRET_SDP_FINGERPRINT",
            email: "alice.test@example.invalid",
          },
        ],
        [
          "LC1",
          {
            id: "LC1",
            type: "local-candidate",
            candidateType: "srflx",
            protocol: "UDP",
            ip: "198.51.100.42",
            address: "198.51.100.42",
            port: 51820,
            relatedAddress: "2001:db8::cafe:42",
            url: "stun:relay.example.invalid:51820",
            candidate: "candidate:1 1 UDP 2122260223 198.51.100.42 51820 typ srflx",
          },
        ],
        [
          "RC1",
          {
            id: "RC1",
            type: "remote-candidate",
            candidateType: "203.0.113.7:44321", // poisoned non-allowlisted candidateType!
            protocol: "Bearer tok_synthetic_9876543210", // poisoned protocol!
            ip: "203.0.113.7",
            port: 44321,
          },
        ],
        [
          "DC1",
          {
            id: "DC1",
            type: "data-channel",
            label: P2P_CHANNEL_LABEL,
            bytesSent: 1200,
            bytesReceived: 98000,
            token: "Bearer tok_synthetic_9876543210",
          },
        ],
      ]);
    }
    close() {}
  }

  const tab = {
    hostSupportsWebRtcP2p: () => true,
    p2pConsent: () => new Uint8Array([26, 1]),
    p2pRtcSignal: () => new Uint8Array([28, 1]),
  };
  const p2p = createP2pController({ PeerConnection: PoisonedPC, send: () => {}, tab: () => tab });
  p2p.onHostReady();
  p2p.enable(false);
  p2p.onHostConsent(true);
  await flush();
  pcs[0].channels[0].onopen();

  const p2pStats = await p2p.getStats();
  assert.deepEqual(p2pStats, {
    rttMs: 44,
    localType: "srflx",
    remoteType: "unknown", // poisoned candidateType mapped strictly to "unknown"
    protocol: "udp",
    bytesSent: 1200,
    bytesReceived: 98000,
    packetsSent: 12,
    packetsReceived: 90,
    packetsLost: 1,
    dcBufferedBytes: 256,
  });

  // 2. Feed poisoned version, QualityState, PaceStats, events, and telemetry into diagnostics.
  const diag = createDiagnostics({
    now: () => 5000,
    mode: "11111111-2222-3333-4444-555555555555",
    version: "0.2.0-alice.test@example.invalid",
  });
  diag.recordEvent("p2p_state", {
    routeState: "198.51.100.42:51820",
    email: "alice.test@example.invalid",
    token: "Bearer tok_synthetic_9876543210",
    sdp: "SECRET_SDP_FINGERPRINT",
  });
  diag.recordEvent("198.51.100.42", { hostId: "11111111-2222-3333-4444-555555555555" });
  diag.updatePaceStats({
    onDatagrams: true,
    laneKind: "2001:db8::cafe:42",
    bottleneck: "alice.test@example.invalid",
    lastCutReason: "Bearer tok_synthetic_9876543210",
    targetKbps: 8000,
    measuredKbps: 7500,
    rttMs: 44,
    jitterMs: 5,
    hostId: "11111111-2222-3333-4444-555555555555",
    userAgent: "Mozilla/5.0 SecretBrowser",
  });
  diag.sample({
    frameStats: {
      framesPerSecond: 60,
      megabitsPerSecond: 8,
      decodeMs: 2,
      width: 1920,
      height: 1080,
      codec: "alice.test@example.invalid",
    },
    laneStats: {
      phase: "datagram",
      carrier: "webrtc",
      datagramSize: 1148,
      url: "https://relay.example.invalid/l/tok_synthetic_9876543210",
    },
    p2pStats: {
      ...p2pStats,
      address: "198.51.100.42",
      port: 51820,
      sdp: "v=0\r\na=ice-ufrag:SECRETUFRAG",
    },
    qualityEffective: {
      native_width: 1920,
      native_height: 1080,
      width: 1920,
      height: 1080,
      fps: 60,
      bitrate_kbps: 8000,
      hostId: "11111111-2222-3333-4444-555555555555",
      email: "alice.test@example.invalid",
    },
    userAgent: "Mozilla/5.0 SecretBrowser",
  });

  const exported = diag.formatExport();
  assert.ok(exported.includes("version: unknown (guest_link)"));
  for (const secret of SYNTHETIC_SECRETS) {
    assert.equal(exported.includes(secret), false, `exported diagnostics must NEVER contain ${secret}`);
  }
  p2p.close();
});

test("datagram lane stats() and video stats() expose live transport and decoder counters cleanly", async () => {
  // 1. WebTransport datagram lane polls getStats(), exposes stats(), and routes 1-leg RTT strictly
  //    to setDatagramCarrierRttUs() without ever clobbering E2E setDatagramSrttUs().
  const srttCalls = [];
  const carrierRttCalls = [];
  let wtReport = { smoothedRtt: 38.5, minRtt: 29, rttVariation: 4.5, url: "https://relay.example.invalid" };
  let activeWt = null;
  const prevWt = globalThis.WebTransport;
  globalThis.WebTransport = class FakeWT {
    constructor() {
      this.ready = Promise.resolve();
      this.closed = new Promise(() => {});
      this.datagrams = {
        maxDatagramSize: 1200,
        readable: { getReader: () => ({ read: () => new Promise(() => {}) }) },
        writable: { getWriter: () => ({ write: () => Promise.resolve() }) },
      };
      activeWt = this;
    }
    async getStats() { return wtReport; }
    close() {}
  };
  try {
    const counts = createDatagramCounts();
    const tab = {
      setDatagramSrttUs: (us) => srttCalls.push(us),
      setDatagramCarrierRttUs: (us) => carrierRttCalls.push(us),
      datagramHello: () => new Uint8Array([21, 1, 0, 1]),
      datagramTimer: () => ({ nextReply: () => undefined, nextFrame: () => undefined, nextSound: () => undefined, stream: () => undefined, wakeAt: undefined, free() {} }),
    };
    const lane = createLane({
      counts,
      mayTry: () => true,
      isAdmitted: () => true,
      isOver: () => false,
      now: () => 1000,
      send: () => {},
      tab: () => tab,
      video: () => {},
      sound: () => {},
      received: () => {},
      leftStream: () => {},
      backOnStream: () => {},
      isRig: false,
    });
    lane.consider();
    lane.text(JSON.stringify({ v: 1, t: "carrier", carrier: "wt", url: "https://relay.example.test/l", token: "A".repeat(43), max: 1148 }));
    await flush();
    assert.ok(activeWt);
    lane.answered();
    lane.switched();
    assert.deepEqual(lane.stats(), {
      phase: "datagram",
      carrier: "wt",
      datagramSize: 1148,
      fallbacks: 0,
      isOff: false,
      wtRttMs: 38.5,
      wtMinRttMs: 29,
      wtJitterMs: 4.5,
    });
    assert.deepEqual(carrierRttCalls, [38500], "1-leg WT smoothedRtt routes to setDatagramCarrierRttUs");
    assert.deepEqual(srttCalls, [], "1-leg WT smoothedRtt must never clobber E2E setDatagramSrttUs");

    // Let the in-flight poll triggered by the previous stats() read settle, then observe updated WT RTT.
    await flush();
    wtReport = { smoothedRtt: 51, minRtt: 29, rttVariation: 7 };
    lane.stats();
    await flush();
    assert.equal(lane.stats().wtRttMs, 51);
    assert.equal(lane.stats().wtJitterMs, 7);
    assert.deepEqual(carrierRttCalls.at(-1), 51000);
    assert.deepEqual(srttCalls, [], "subsequent WT polls also stay on setDatagramCarrierRttUs only");
    lane.close();
  } finally {
    globalThis.WebTransport = prevWt;
  }

  // 2. createVideo().stats() counts decodeQueueSize, presentDrops, keyFlushes, queueFlushes, recovers, jitterMs.
  const decoders = [];
  class FakeChunk { constructor(init) { Object.assign(this, init); } }
  class FakeDecoder {
    constructor({ output, error }) {
      this.state = "unconfigured";
      this.decodeQueueSize = 0;
      this._output = output;
      this._error = error;
      decoders.push(this);
    }
    configure() { this.state = "configured"; }
    decode() {}
    reset() { this.state = "unconfigured"; }
    close() { this.state = "closed"; }
    emit(ts) { this._output({ timestamp: ts, close() {} }); }
  }
  const rafs = [];
  let clock = 1000;
  const video = createVideo({
    Decoder: FakeDecoder,
    Chunk: FakeChunk,
    codecs: [H264],
    ledger: { done() {} },
    draw() {},
    choose() {},
    stats: { decoded() {} },
    now: () => clock,
    isOver: () => false,
    fail(err) { throw err; },
    requestFrame: (cb) => rafs.push(cb),
    isVisible: () => true,
  });
  try {
    // 3 frames emitted before 1 rAF -> 1 overflow presentDrop + non-zero jitterMs.
    video.push({ number: 1, width: 1280, height: 720, key: true, format: H264, codec: "avc1.640028", bytes: new Uint8Array([1]) });
    decoders[0].emit(1);
    clock += 25;
    video.push({ number: 2, width: 1280, height: 720, key: false, format: H264, bytes: new Uint8Array([2]) });
    decoders[0].emit(2);
    clock += 5;
    video.push({ number: 3, width: 1280, height: 720, key: false, format: H264, bytes: new Uint8Array([3]) });
    decoders[0].emit(3);
    assert.equal(video.stats().presentDrops, 1);
    assert.ok(video.stats().jitterMs > 0);

    // Keyframe flush (KEY_FLUSH_QUEUE = 2).
    decoders[0].decodeQueueSize = 3;
    assert.equal(video.stats().decodeQueueSize, 3);
    video.push({ number: 4, width: 1280, height: 720, key: true, format: H264, codec: "avc1.640028", bytes: new Uint8Array([4]) });
    assert.equal(video.stats().keyFlushes, 1);

    // Sustained backpressure flush (MAX_DECODE_QUEUE = 8, >= 250 ms).
    decoders[0].decodeQueueSize = 8;
    clock += 260;
    video.push({ number: 5, width: 1280, height: 720, key: false, format: H264, bytes: new Uint8Array([5]) });
    assert.equal(video.stats().queueFlushes, 1);
    assert.equal(video.stats().recovers, 1);
  } finally {
    video.stop();
  }
});

test("guest.js + chrome.js upgrade .stats popover, opt into PaceStats, poll P2P SRTT every 1s, and copy diagnostics with fallback", async () => {
  const nodes = [];
  const makeNode = (tag) => {
    const n = makeMockNode(tag);
    nodes.push(n);
    return n;
  };
  const canvas = makeNode("canvas");
  canvas.width = 640;
  canvas.height = 360;
  const msg = makeNode("p");
  const body = makeNode("body");
  const docEl = makeNode("html");
  docEl.dataset = {
    webHost: "11111111-2222-3333-4444-555555555555",
    webRelay: "relay.example.test",
    webGrant: "/account/connect/grant",
    webPassword: "0",
  };

  let clock = 1000;
  const timers = [];
  const advance = (ms) => {
    const until = clock + ms;
    for (;;) {
      const next = timers.filter((t) => t.at <= until).sort((a, b) => a.at - b.at)[0];
      if (!next) break;
      timers.splice(timers.indexOf(next), 1);
      clock = next.at;
      next.fn();
    }
    clock = until;
  };

  const sentSockets = [];
  let activeSocket = null;
  const pcs = [];
  let pcRttSec = 0.042;
  const clipboardWrites = [];
  let clipboardReject = false;
  let execCommands = [];
  let execResult = true;

  class MockPC {
    constructor() {
      this.channels = [];
      this.connectionState = "connected";
      this.iceConnectionState = "connected";
      pcs.push(this);
    }
    createDataChannel(label) {
      const ch = { label, readyState: "open", bufferedAmount: 64, send() {}, close() {} };
      this.channels.push(ch);
      return ch;
    }
    async createOffer() { return { type: "offer", sdp: "v=0\r\n" }; }
    async setLocalDescription(d) { this.localDescription = d; }
    async getStats() {
      return new Map([
        ["T", { id: "T", type: "transport", selectedCandidatePairId: "P" }],
        [
          "P",
          {
            id: "P",
            type: "candidate-pair",
            state: "succeeded",
            nominated: true,
            localCandidateId: "L",
            remoteCandidateId: "R",
            currentRoundTripTime: pcRttSec,
            bytesSent: 2048,
            bytesReceived: 512000,
            packetsSent: 20,
            packetsReceived: 450,
            packetsLost: 0,
          },
        ],
        ["L", { id: "L", type: "local-candidate", candidateType: "srflx", protocol: "udp", ip: "198.51.100.42", port: 51820 }],
        ["R", { id: "R", type: "remote-candidate", candidateType: "host", protocol: "udp", ip: "203.0.113.7", port: 44321 }],
      ]);
    }
    close() {}
  }

  const saved = {
    window: globalThis.window,
    document: globalThis.document,
    location: globalThis.location,
    history: globalThis.history,
    navigator: globalThis.navigator,
    performance: globalThis.performance,
    setTimeout: globalThis.setTimeout,
    clearTimeout: globalThis.clearTimeout,
    requestAnimationFrame: globalThis.requestAnimationFrame,
    WebSocket: globalThis.WebSocket,
    WebTransport: globalThis.WebTransport,
    VideoDecoder: globalThis.VideoDecoder,
    EncodedVideoChunk: globalThis.EncodedVideoChunk,
    RTCPeerConnection: globalThis.RTCPeerConnection,
    localStorage: globalThis.localStorage,
    fetch: globalThis.fetch,
  };

  globalThis.__diagTest = {
    version: "0.2.0-rc.15",
    nextStep: null,
    consents: [],
    signals: [],
    webrtcHellos: [],
    diagModes: [],
    srttUs: [],
    dgStats: {
      framesComplete: 120,
      framesRecovered: 2,
      lossEvents: 0,
      recoversSent: 0,
      shardsReceived: 1200,
      shardsExpected: 1202,
      jitterUs: 6000,
      reorderGraceUs: 30_000,
      srttUs: 42_000,
      datagramSize: 1148,
    },
  };

  const windowListeners = new Map();
  globalThis.document = {
    documentElement: docEl,
    body,
    visibilityState: "visible",
    fullscreenEnabled: false,
    getElementById: (id) => (id === "c" ? canvas : id === "m" ? msg : null),
    createElement: makeNode,
    createElementNS: (_ns, tag) => makeNode(tag),
    addEventListener() {},
    removeEventListener() {},
    execCommand(cmd) {
      execCommands.push(cmd);
      return execResult;
    },
  };
  globalThis.window = {
    innerWidth: 1440,
    innerHeight: 900,
    devicePixelRatio: 2,
    addEventListener(type, fn) {
      if (!windowListeners.has(type)) windowListeners.set(type, []);
      windowListeners.get(type).push(fn);
    },
    removeEventListener() {},
  };
  globalThis.location = { protocol: "https:", host: "getrdx.io", pathname: "/web", hash: "", search: "" };
  globalThis.history = { replaceState() {} };
  Object.defineProperty(globalThis, "navigator", {
    value: {
      clipboard: {
        writeText(text) {
          if (clipboardReject) return Promise.reject(new Error("NotAllowedError"));
          clipboardWrites.push(text);
          return Promise.resolve();
        },
      },
    },
    configurable: true,
    writable: true,
  });
  Object.defineProperty(globalThis, "performance", {
    value: { now: () => clock },
    configurable: true,
    writable: true,
  });
  globalThis.setTimeout = (fn, ms = 0) => {
    const t = { fn, at: clock + ms };
    timers.push(t);
    return t;
  };
  globalThis.clearTimeout = (t) => {
    const at = timers.indexOf(t);
    if (at >= 0) timers.splice(at, 1);
  };
  globalThis.requestAnimationFrame = () => 1;
  globalThis.localStorage = { getItem: () => null, setItem() {}, removeItem() {} };
  globalThis.RTCPeerConnection = MockPC;
  globalThis.WebTransport = class {
    constructor() { this.ready = new Promise(() => {}); this.closed = new Promise(() => {}); }
    close() {}
  };
  globalThis.VideoDecoder = class {
    static async isConfigSupported() { return { supported: true }; }
    configure() {}
    decode() {}
    close() {}
  };
  globalThis.EncodedVideoChunk = class {};
  globalThis.WebSocket = class {
    static OPEN = 1;
    constructor(url) {
      this.url = url;
      this.readyState = 1;
      this.bufferedAmount = 0;
      activeSocket = this;
      queueMicrotask(() => this.onopen?.());
    }
    send(data) { sentSockets.push(data); }
    close() { this.readyState = 3; }
  };
  globalThis.fetch = async () => ({
    ok: true,
    status: 200,
    async json() {
      const b64 = (n) => Buffer.alloc(n, 7).toString("base64url");
      return { grant: b64(206), host_key: b64(32) };
    },
  });

  try {
    await import(`../../page/guest.js?diag-ui-test=${Date.now()}`);
    await flush();
    await flush();
    assert.ok(activeSocket);

    const deliver = (step) => {
      globalThis.__diagTest.nextStep = { ...step, free() {} };
      activeSocket.onmessage({ data: new Uint8Array([99]).buffer });
    };

    deliver({ kind: STEP.Answer, input: true });
    deliver({ kind: STEP.Offer, offered: 1 | 0x40, offersSound: false, offersKeys: false });
    deliver({ kind: STEP.OfferExt, offersCursor: false, offersDiagnostics: true });
    await flush();
    assert.deepEqual(globalThis.__diagTest.diagModes, [], "does not opt into PaceStats while stats popover is closed");
    assert.equal(sentSockets.some((b) => b instanceof Uint8Array && b[0] === 34), false);

    const statsBtn = nodes.find((n) => n.attributes["aria-label"] === "Statistics");
    const popover = nodes.find((n) => n.classList.contains("stats"));
    const rowValue = (label) => {
      const row = walk(popover).find((n) => n.classList.contains("row") && n.children[0]?.textContent === label);
      return { row, value: row?.children[1]?.textContent };
    };
    statsBtn.click();
    assert.deepEqual(globalThis.__diagTest.diagModes, [true], "opts into host PaceStats when stats popover opens");
    assert.ok(sentSockets.some((b) => b instanceof Uint8Array && b[0] === 34 && b[1] === 1));
    assert.equal(popover.hidden, false);
    assert.equal(rowValue("Path").value, "Relayed (TCP)");
    assert.equal(rowValue("Loss / FEC").row.hidden, true, "Loss / FEC row hidden while on TCP");

    // Enable WebRTC P2P -> channel opens -> immediate pollP2pStats() feeds 42000 us into setDatagramSrttUs().
    const p2pAction = nodes.find((n) => n.classList.contains("p2p-action"));
    p2pAction.click();
    const card = nodes.find((n) => n.classList.contains("card"));
    card.children.at(-1).children[1].click(); // Allow for this session
    deliver({ kind: STEP.P2pConsent, p2pAllow: true });
    await flush();
    assert.equal(pcs.length, 1);
    pcs[0].channels[0].onopen();
    deliver({ kind: STEP.LaneAnswered });
    deliver({ kind: STEP.LaneSwitched, laneFrom: 1 });
    await flush();
    assert.ok(globalThis.__diagTest.srttUs.includes(42000), "P2P getStats() feeds live SRTT (42000 us) to WASM");

    // Host sends PaceStats with bottleneck="queue" -> advance 1s with updated P2P RTT (58 ms).
    deliver({
      kind: STEP.PaceStats,
      onDatagrams: true,
      stalled: false,
      dgHeld: false,
      proxied: false,
      laneKind: "webrtc",
      bottleneck: "queue",
      lastCutReason: "queue",
      maxQp: 29,
      targetKbps: 12400,
      measuredKbps: 11900,
      carryCapKbps: 24000,
      ceilingKbps: 30000,
      rttMs: 42,
      minRttMs: 36,
      jitterMs: 6,
      queueMs: 8,
      fecOverheadPermille: 80,
      encodeMs: 3,
      sizerCapPermille: 1000,
      targetFps: 60,
      inFlight: 2,
      cuts: 1,
      lossCuts: 0,
      stallCuts: 0,
      raises: 3,
    });

    pcRttSec = 0.058;
    advance(1000);
    await flush();
    assert.equal(globalThis.__diagTest.srttUs.at(-1), 58000, "1 Hz poll updates WASM SRTT to 58000 us");

    // Refresh popover figures (1 s popover refresh already ran on advance(1000)).
    assert.equal(rowValue("Path").value, "Direct (P2P · srflx)");
    assert.equal(rowValue("Round trip").value, "42 ms · 6 ms jitter");
    assert.equal(rowValue("Host target").value, "12.4 Mbps · 60 fps · queue");
    assert.equal(rowValue("Loss / FEC").row.hidden, false);
    assert.equal(rowValue("Loss / FEC").value, "0 lost · 2 FEC");

    // When recoversSent increases, Loss / FEC reflects loss and recovers cleanly.
    globalThis.__diagTest.dgStats = { ...globalThis.__diagTest.dgStats, lossEvents: 3, framesRecovered: 0, recoversSent: 1 };
    advance(1000);
    await flush();
    assert.equal(rowValue("Loss / FEC").value, "3 lost · 1 recover");

    // Click "Copy diagnostics" -> writes allowlisted report to clipboard, flashes "Copied", resets after 2 s.
    const copyBtn = walk(popover).find((n) => n.classList.contains("stats-copy"));
    assert.equal(copyBtn.textContent, "Copy diagnostics");
    copyBtn.click();
    await flush();
    assert.equal(clipboardWrites.length, 1);
    assert.equal(copyBtn.textContent, "Copied");
    assert.ok(clipboardWrites[0].startsWith("RDX Web Diagnostics\n"));
    assert.ok(clipboardWrites[0].includes(CSV_HEADER));
    assert.ok(clipboardWrites[0].includes("Direct (P2P · srflx/host · udp)"));
    assert.equal(clipboardWrites[0].includes("198.51.100.42"), false, "no local IP in copied diagnostics");
    assert.equal(clipboardWrites[0].includes("203.0.113.7"), false, "no remote IP in copied diagnostics");
    assert.equal(clipboardWrites[0].includes("11111111-2222-3333-4444-555555555555"), false, "no host UUID in copied diagnostics");

    advance(2000);
    assert.equal(copyBtn.textContent, "Copy diagnostics");

    // Clipboard denial falls back cleanly to execCommand("copy") and fails safely when denied.
    clipboardReject = true;
    execResult = true;
    copyBtn.click();
    await flush();
    assert.deepEqual(execCommands, ["copy"]);
    assert.equal(copyBtn.textContent, "Copied");

    advance(2000);
    execResult = false;
    copyBtn.click();
    await flush();
    assert.equal(copyBtn.textContent, "Copy failed");

    statsBtn.click();
    assert.equal(popover.hidden, true);
    assert.deepEqual(globalThis.__diagTest.diagModes, [true, false], "disables host PaceStats when stats popover closes");
    assert.ok(sentSockets.some((b) => b instanceof Uint8Array && b[0] === 34 && b[1] === 0));
    const srttCountAfterClose = globalThis.__diagTest.srttUs.length;
    pcRttSec = 0.091;
    advance(3000);
    await flush();
    assert.equal(globalThis.__diagTest.srttUs.length, srttCountAfterClose, "1 Hz P2P stats polling stops when stats popover closes");

    // Verify popoverSummary handles WebTransport & older-host QualityState-only fallback cleanly.
    assert.deepEqual(
      formatPopoverSummary({
        laneStats: { phase: "datagram", carrier: "wt", wtRttMs: 31, wtJitterMs: 5 },
        qualityEffective: { width: 1920, height: 1080, fps: 60, bitrate_kbps: 8000 },
        dgStats: null,
      }),
      {
        pathLabel: "WebTransport",
        rttText: "31 ms · 5 ms jitter",
        hostTargetText: "8.0 Mbps · 60 fps",
        onDatagrams: true,
        lossText: null,
      },
    );
  } finally {
    for (const fn of windowListeners.get("pagehide") ?? []) fn();
    Object.assign(globalThis, saved);
    delete globalThis.__diagTest;
  }
});
