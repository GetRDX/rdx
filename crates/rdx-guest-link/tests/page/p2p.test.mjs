// Tests for browser Guest & Web Connect Direct WebRTC P2P (`page/p2p.js`, `page/datagram.js`,
// `page/guest.js`, `page/chrome.js`) and Web Connect datagrams (issue #814 Phase 3A & 3B).
import { registerHooks } from "node:module";
import { test } from "node:test";
import assert from "node:assert/strict";

import {
  buildIceServers,
  createP2pController,
  MAX_CANDIDATE_LENGTH,
  MAX_REMOTE_CANDIDATES,
  P2P_CANCEL_LABEL,
  P2P_CHANNEL_LABEL,
  P2P_CONFIRM_ONCE_LABEL,
  P2P_CONFIRM_SAVE_LABEL,
  P2P_STORAGE_KEY,
  p2pStorageKey,
  readSavedP2pPreference,
  RTC_SIGNAL_ANSWER,
  RTC_SIGNAL_CANDIDATE,
  RTC_SIGNAL_END_OF_CANDIDATES,
  RTC_SIGNAL_OFFER,
  writeSavedP2pPreference,
} from "../../page/p2p.js";
import { createDatagramCounts, createLane } from "../../page/datagram.js";

function makeFakePeerConnectionClass(log) {
  return class FakeRTCPeerConnection {
    constructor(config) {
      this.config = config;
      this.channels = [];
      this.localDescription = null;
      this.remoteDescription = null;
      this.remoteCandidates = [];
      this.connectionState = "new";
      this.iceConnectionState = "new";
      this.closed = false;
      log.push(this);
    }

    createDataChannel(label, options) {
      const ch = {
        label,
        options,
        binaryType: "blob",
        readyState: "open",
        sent: [],
        closed: false,
        onopen: null,
        onclose: null,
        onerror: null,
        onmessage: null,
        send(bytes) {
          this.sent.push(new Uint8Array(bytes));
        },
        close() {
          this.closed = true;
          this.readyState = "closed";
        },
      };
      this.channels.push(ch);
      return ch;
    }

    async createOffer() {
      return { type: "offer", sdp: "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\na=offer\r\n" };
    }

    async setLocalDescription(desc) {
      this.localDescription = desc;
    }

    async setRemoteDescription(desc) {
      this.remoteDescriptionCalls = (this.remoteDescriptionCalls ?? 0) + 1;
      this.remoteDescription = desc;
    }

    async addIceCandidate(cand) {
      this.remoteCandidates.push(cand);
    }

    close() {
      this.closed = true;
      this.connectionState = "closed";
      this.iceConnectionState = "closed";
    }
  };
}

function makeMemoryStorage() {
  const map = new Map();
  return {
    getItem(k) {
      return map.has(k) ? map.get(k) : null;
    },
    setItem(k, v) {
      map.set(k, String(v));
    },
    removeItem(k) {
      map.delete(k);
    },
  };
}

function makeTabStub({ supportsWebRtcP2p = true } = {}) {
  const sentConsents = [];
  const sentSignals = [];
  const hellos = [];
  const webrtcHellos = [];
  const silents = [];
  const datagrams = [];
  const replies = [];
  return {
    sentConsents,
    sentSignals,
    hellos,
    webrtcHellos,
    silents,
    datagrams,
    replies,
    hostSupportsWebRtcP2p: () => supportsWebRtcP2p,
    p2pConsent(allow) {
      sentConsents.push(allow);
      return new Uint8Array([26, allow ? 1 : 0]);
    },
    p2pRtcSignal(attemptId, kind, payload) {
      sentSignals.push({ attemptId, kind, payload });
      return new Uint8Array([28, 1, attemptId, kind]);
    },
    datagramHello(attempt, carrierMax, relayMax) {
      hellos.push({ attempt, carrierMax, relayMax });
      return new Uint8Array([21, 1, attempt, 1]);
    },
    datagramHelloWebRtc(attempt, max) {
      webrtcHellos.push({ attempt, max });
      return new Uint8Array([21, 1, attempt, 3]);
    },
    datagramSilent(reason) {
      silents.push(reason);
      return new Uint8Array([24, 0, reason]);
    },
    datagram(bytes, nowUs) {
      datagrams.push({ bytes: [...bytes], nowUs });
      const out = replies.splice(0);
      return {
        nextReply: () => out.shift(),
        nextFrame: () => undefined,
        nextSound: () => undefined,
        stream: () => undefined,
        wakeAt: undefined,
        free() {},
      };
    },
    datagramTimer() {
      return {
        nextReply: () => undefined,
        nextFrame: () => undefined,
        nextSound: () => undefined,
        stream: () => undefined,
        wakeAt: undefined,
        free() {},
      };
    },
    datagramEnd() {
      return {
        stream: () => new Uint8Array([24, 0, 2]),
        free() {},
      };
    },
  };
}

test("RTCPeerConnection is never constructed until both host and user consent", async () => {
  const pcs = [];
  const FakePC = makeFakePeerConnectionClass(pcs);
  const tab = makeTabStub({ supportsWebRtcP2p: true });
  const sent = [];
  const storage = makeMemoryStorage();

  const p2p = createP2pController({
    PeerConnection: FakePC,
    storage,
    send: (bytes) => sent.push(bytes),
    tab: () => tab,
  });

  p2p.onHostReady();
  assert.equal(pcs.length, 0, "must not construct RTCPeerConnection before consent");

  // Host consents, but user has not opted in yet.
  p2p.onHostConsent(true);
  assert.equal(pcs.length, 0, "host consent alone must not construct RTCPeerConnection");
  assert.equal(tab.sentConsents.length, 0);

  // Host revokes, then user opts in: still must not construct RTCPeerConnection!
  p2p.onHostConsent(false);
  p2p.enable(false);
  assert.deepEqual(tab.sentConsents, [true]);
  assert.equal(pcs.length, 0, "user consent alone must not construct RTCPeerConnection");

  // Now host consents -> bilateral consent is met -> RTCPeerConnection is created!
  p2p.onHostConsent(true);
  await new Promise((r) => setTimeout(r, 0));

  assert.equal(pcs.length, 1);
  assert.deepEqual(pcs[0].config, { iceServers: [] }, "no third-party STUN servers");
  assert.equal(pcs[0].channels.length, 1);
  assert.equal(pcs[0].channels[0].label, P2P_CHANNEL_LABEL);
  assert.deepEqual(pcs[0].channels[0].options, { ordered: false, maxRetransmits: 0 });
  assert.equal(pcs[0].channels[0].binaryType, "arraybuffer");
  assert.equal(tab.sentSignals.length, 1);
  assert.equal(tab.sentSignals[0].kind, RTC_SIGNAL_OFFER);
  assert.match(tab.sentSignals[0].payload, /^v=0/);

  p2p.close();
});

test("Web Connect host-scoped save for later and blocked localStorage fail safe", async () => {
  const HOST_A = "11111111-2222-3333-4444-555555555555";
  const HOST_B = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
  const keyA = p2pStorageKey(HOST_A);
  const keyB = p2pStorageKey(HOST_B);
  assert.equal(keyA, `${P2P_STORAGE_KEY}.${HOST_A}`);

  const blockedStorage = {
    getItem() {
      throw new Error("SecurityError");
    },
    setItem() {
      throw new Error("SecurityError");
    },
    removeItem() {
      throw new Error("SecurityError");
    },
  };
  assert.equal(readSavedP2pPreference(blockedStorage, keyA), false);
  assert.equal(writeSavedP2pPreference(true, blockedStorage, keyA), false);

  const storage = makeMemoryStorage();
  const pcs = [];
  const FakePC = makeFakePeerConnectionClass(pcs);
  const tab = makeTabStub({ supportsWebRtcP2p: true });
  const cards = [];
  let hidden = 0;

  const p2p = createP2pController({
    PeerConnection: FakePC,
    storage,
    storageKey: keyA,
    send: () => {},
    tab: () => tab,
  });
  p2p.onHostReady();

  p2p.requestEnable(
    (title, actions, details) => cards.push({ title, actions, details }),
    () => {
      hidden += 1;
    },
  );
  assert.equal(cards.length, 1);
  assert.equal(cards[0].actions.length, 3);
  assert.equal(cards[0].actions[0].label, P2P_CANCEL_LABEL);
  assert.equal(cards[0].actions[0].isPrimary, true);
  assert.equal(cards[0].actions[0].isCancel, true);
  assert.equal(cards[0].actions[1].label, P2P_CONFIRM_ONCE_LABEL);
  assert.equal(cards[0].actions[2].label, P2P_CONFIRM_SAVE_LABEL);
  assert.ok(cards[0].details.some((line) => line.includes("IP addresses")));

  // Cancel keeps P2P off.
  cards[0].actions[0].run();
  assert.equal(hidden, 1);
  assert.equal(p2p.state().userAllows, false);
  assert.equal(tab.sentConsents.length, 0);

  // Confirm + save persists host-scoped preference and sends consent, still awaiting host consent.
  p2p.requestEnable(
    (title, actions, details) => cards.push({ title, actions, details }),
    () => {
      hidden += 1;
    },
  );
  cards[1].actions[2].run();
  assert.equal(storage.getItem(keyA), "1");
  assert.equal(storage.getItem(P2P_STORAGE_KEY), null);
  assert.deepEqual(tab.sentConsents, [true]);
  assert.equal(pcs.length, 0);

  // Next session for the same host reads saved preference, sends consent, and starts only once host consents.
  const pcs2 = [];
  const tab2 = makeTabStub({ supportsWebRtcP2p: true });
  const p2p2 = createP2pController({
    PeerConnection: makeFakePeerConnectionClass(pcs2),
    storage,
    storageKey: keyA,
    send: () => {},
    tab: () => tab2,
  });
  p2p2.onHostReady();
  assert.deepEqual(tab2.sentConsents, [true]);
  assert.equal(pcs2.length, 0, "saved preference still waits for host consent");
  p2p2.onHostConsent(true);
  assert.equal(pcs2.length, 1);

  // A different Web Connect host does NOT inherit host A's saved preference.
  const pcsB = [];
  const tabB = makeTabStub({ supportsWebRtcP2p: true });
  const p2pB = createP2pController({
    PeerConnection: makeFakePeerConnectionClass(pcsB),
    storage,
    storageKey: keyB,
    send: () => {},
    tab: () => tabB,
  });
  p2pB.onHostReady();
  p2pB.onHostConsent(true);
  assert.deepEqual(tabB.sentConsents, []);
  assert.equal(pcsB.length, 0);

  p2pB.close();
  p2p2.close();
  p2p.close();
});

test("guest links never auto-consent from localStorage and never offer persistent save", () => {
  const storage = makeMemoryStorage();
  storage.setItem(P2P_STORAGE_KEY, "1");
  storage.setItem(p2pStorageKey("11111111-2222-3333-4444-555555555555"), "1");

  const pcs = [];
  const tab = makeTabStub({ supportsWebRtcP2p: true });
  const cards = [];

  // Guest links pass no storageKey (default null).
  const p2p = createP2pController({
    PeerConnection: makeFakePeerConnectionClass(pcs),
    storage,
    send: () => {},
    tab: () => tab,
  });
  p2p.onHostReady();
  p2p.onHostConsent(true);
  assert.equal(p2p.state().userAllows, false, "guest link must never auto-consent from localStorage");
  assert.deepEqual(tab.sentConsents, []);
  assert.equal(pcs.length, 0);

  p2p.requestEnable((title, actions, details) => cards.push({ title, actions, details }), () => {});
  assert.equal(cards.length, 1);
  assert.deepEqual(
    cards[0].actions.map((a) => a.label),
    [P2P_CANCEL_LABEL, P2P_CONFIRM_ONCE_LABEL],
    "guest link prompt must omit persistent save",
  );

  // Even calling enable(true) directly writes nothing to storage when persistence is disabled.
  storage.removeItem(P2P_STORAGE_KEY);
  p2p.enable(true);
  assert.equal(storage.getItem(P2P_STORAGE_KEY), null);
  p2p.close();
});

test("remote signals validate candidates, ignore duplicate answers, and bound candidates per attempt", async () => {
  const pcs = [];
  const tab = makeTabStub({ supportsWebRtcP2p: true });
  const p2p = createP2pController({
    PeerConnection: makeFakePeerConnectionClass(pcs),
    storage: makeMemoryStorage(),
    send: () => {},
    tab: () => tab,
  });
  p2p.onHostReady();
  p2p.enable(false);
  p2p.onHostConsent(true);
  await new Promise((r) => setTimeout(r, 0));

  const pc = pcs[0];
  const attempt = p2p.state().attemptId;

  // Invalid candidate payloads are ignored and do not count toward the limit.
  p2p.onHostSignal({ attemptId: attempt, kind: RTC_SIGNAL_CANDIDATE, payload: 123 });
  p2p.onHostSignal({ attemptId: attempt, kind: RTC_SIGNAL_CANDIDATE, payload: "not-a-candidate" });
  p2p.onHostSignal({
    attemptId: attempt,
    kind: RTC_SIGNAL_CANDIDATE,
    payload: `candidate:${"a".repeat(MAX_CANDIDATE_LENGTH)}`,
  });

  // Answer sets remote description once; a second Answer is ignored.
  p2p.onHostSignal({ attemptId: attempt, kind: RTC_SIGNAL_ANSWER, payload: "v=0\r\na=first\r\n" });
  await new Promise((r) => setTimeout(r, 0));
  p2p.onHostSignal({ attemptId: attempt, kind: RTC_SIGNAL_ANSWER, payload: "v=0\r\na=second\r\n" });
  await new Promise((r) => setTimeout(r, 0));
  assert.equal(pc.remoteDescriptionCalls, 1);
  assert.equal(pc.remoteDescription.sdp, "v=0\r\na=first\r\n");
  assert.equal(pc.remoteCandidates.length, 0);

  // Up to MAX_REMOTE_CANDIDATES valid candidates are accepted; the next tears down P2P.
  for (let i = 0; i < MAX_REMOTE_CANDIDATES; i += 1) {
    p2p.onHostSignal({
      attemptId: attempt,
      kind: RTC_SIGNAL_CANDIDATE,
      payload: `candidate:${i} 1 udp 1 192.0.2.1 ${5000 + i} typ host`,
    });
  }
  assert.equal(pc.closed, false);
  assert.equal(pc.remoteCandidates.length, MAX_REMOTE_CANDIDATES);

  p2p.onHostSignal({
    attemptId: attempt,
    kind: RTC_SIGNAL_CANDIDATE,
    payload: "candidate:overflow 1 udp 1 192.0.2.1 6000 typ host",
  });
  assert.equal(pc.closed, true, "exceeding candidate bound must tear down P2P");
  assert.equal(p2p.state().hasPeerConnection, false);
  p2p.close();
});

test("trickle ICE candidates queue before answer, reject stale attempts, and buildIceServers blocks third-party URLs", async () => {
  assert.deepEqual(buildIceServers(null), []);
  assert.deepEqual(buildIceServers("stun:relay.example.test:3478"), [{ urls: "stun:relay.example.test:3478" }]);
  assert.deepEqual(buildIceServers("https://evil.example"), []);

  const pcs = [];
  const tab = makeTabStub({ supportsWebRtcP2p: true });
  const p2p = createP2pController({
    PeerConnection: makeFakePeerConnectionClass(pcs),
    storage: makeMemoryStorage(),
    send: () => {},
    tab: () => tab,
  });
  p2p.onHostReady();
  p2p.enable(false);
  p2p.onHostConsent(true);
  await new Promise((r) => setTimeout(r, 0));

  const pc = pcs[0];
  const attempt = p2p.state().attemptId;

  // Candidate before Answer is buffered, and stale attempt is ignored.
  p2p.onHostSignal({ attemptId: attempt + 1, kind: RTC_SIGNAL_CANDIDATE, payload: "candidate:stale" });
  p2p.onHostSignal({ attemptId: attempt, kind: RTC_SIGNAL_CANDIDATE, payload: "candidate:1 1 udp 1 192.0.2.1 5000 typ host" });
  assert.equal(pc.remoteCandidates.length, 0);

  // Answer sets remote description and flushes queued candidates.
  p2p.onHostSignal({ attemptId: attempt, kind: RTC_SIGNAL_ANSWER, payload: "v=0\r\na=answer\r\n" });
  await new Promise((r) => setTimeout(r, 0));
  assert.deepEqual(pc.remoteDescription, { type: "answer", sdp: "v=0\r\na=answer\r\n" });
  assert.equal(pc.remoteCandidates.length, 1);
  assert.equal(pc.remoteCandidates[0].candidate, "candidate:1 1 udp 1 192.0.2.1 5000 typ host");

  // Local ICE candidates + end-of-candidates trickle out encrypted via tag 28.
  pc.onicecandidate({ candidate: { candidate: "candidate:2 1 udp 1 192.0.2.2 5001 typ host" } });
  pc.onicecandidate({ candidate: null });
  assert.equal(tab.sentSignals[1].kind, RTC_SIGNAL_CANDIDATE);
  assert.equal(tab.sentSignals[2].kind, RTC_SIGNAL_END_OF_CANDIDATES);
  assert.equal(tab.sentSignals[2].payload, "");

  p2p.close();
});

test("RTCDataChannel preempts relayed WebTransport, exchanges datagrams, and 1-click revoke reverts cleanly", async () => {
  const counts = createDatagramCounts();
  const tab = makeTabStub({ supportsWebRtcP2p: true });
  const sent = [];
  let leftStreamCount = 0;
  let backOnStreamCount = 0;
  let wtClosed = 0;

  globalThis.WebTransport = class FakeWT {
    constructor() {
      this.ready = Promise.resolve();
      this.closed = new Promise(() => {});
      this.datagrams = {
        maxDatagramSize: 1200,
        readable: {
          getReader() {
            return { read: () => new Promise(() => {}) };
          },
        },
        writable: {
          getWriter() {
            return { write: () => Promise.resolve() };
          },
        },
      };
    }
    close() {
      wtClosed += 1;
    }
  };

  let lane = null;
  let p2p = null;
  try {
    lane = createLane({
      counts,
      mayTry: () => true,
      hasVideo: () => true,
      isAdmitted: () => true,
      isOver: () => false,
      now: () => 1000,
      send: (m) => sent.push(m),
      tab: () => tab,
      video: () => {},
      sound: () => {},
      received: () => {},
      leftStream: () => {
        leftStreamCount += 1;
      },
      backOnStream: () => {
        backOnStreamCount += 1;
      },
      onWebRtcFailed: (fatal) => p2p?.onDirectFailed(fatal),
      isRig: false,
    });

    // Bring up relayed WebTransport carrier to Datagram phase.
    lane.consider();
    assert.equal(sent.length, 1);
    lane.text(JSON.stringify({ v: 1, t: "carrier", carrier: "wt", url: "https://relay.example.test/l", token: "t".repeat(43), max: 1148 }));
    await new Promise((r) => setTimeout(r, 0));
    assert.equal(tab.hellos.length, 1);
    lane.answered();
    lane.switched();
    assert.equal(lane.isOnDatagrams(), true);
    assert.equal(lane.isDirectP2p(), false);

    // Bilateral WebRTC P2P opens -> preempts WebTransport without counting a WebTransport fallback!
    const pcs = [];
    const storage = makeMemoryStorage();
    const hostKey = p2pStorageKey("11111111-2222-3333-4444-555555555555");
    storage.setItem(hostKey, "1");
    p2p = createP2pController({
      PeerConnection: makeFakePeerConnectionClass(pcs),
      storage,
      storageKey: hostKey,
      send: (m) => sent.push(m),
      tab: () => tab,
      onChannelOpen: (ch) => lane.attachWebRtcChannel(ch),
      onChannelClose: (ch) => lane.detachWebRtcChannel(ch),
    });
    p2p.onHostReady();
    p2p.onHostConsent(true);
    await new Promise((r) => setTimeout(r, 0));
    const dc = pcs[0].channels[0];
    dc.onopen();

    // Relayed WebTransport was closed and SILENT_CARRIER sent for the preempted attempt.
    assert.equal(wtClosed, 1);
    assert.deepEqual(tab.silents, [2]);
    assert.equal(backOnStreamCount, 1);

    // Host ends the preempted relayed attempt -> lane immediately sends CARRIER_WEBRTC_DC HELLO!
    lane.ended(true);
    assert.equal(counts.fallbacks, 0, "preempting WebTransport for WebRTC must not count a fallback");
    assert.equal(tab.webrtcHellos.length, 1);
    assert.equal(tab.webrtcHellos[0].max, 1148);

    // Host answers & switches to WebRTC DataChannel datagrams.
    lane.answered();
    lane.switched();
    assert.equal(lane.isDirectP2p(), true);
    assert.equal(leftStreamCount, 2);

    // Incoming binary datagram on RTCDataChannel reaches tab and replies go back via dc.send().
    tab.replies.push(new Uint8Array([9, 8, 7]));
    dc.onmessage({ data: new Uint8Array([1, 2, 3, 4]).buffer });
    assert.equal(tab.datagrams.length, 1);
    assert.deepEqual(tab.datagrams[0].bytes, [1, 2, 3, 4]);
    assert.equal(dc.sent.length, 1);
    assert.deepEqual([...dc.sent[0]], [9, 8, 7]);

    // 1-click "Switch to relayed" revoke closes PC/DC, clears saved pref, sends SILENT + P2pConsent(false).
    p2p.revoke();
    assert.equal(pcs[0].closed, true);
    assert.equal(dc.closed, true);
    assert.equal(storage.getItem(hostKey), null);
    assert.deepEqual(tab.silents, [2, 2]);
    assert.equal(tab.sentConsents.at(-1), false);
    assert.equal(p2p.state().routeState, "relayed");

    // Host ends the revoked WebRTC attempt -> lane reverts to relayed without counting a fallback!
    lane.ended(true);
    assert.equal(counts.fallbacks, 0, "revoking WebRTC must not poison WebTransport fallback budget");
    assert.equal(lane.isDirectP2p(), false);
    // Lane asked relay for WebTransport carrier again.
    assert.equal(sent.filter((m) => m === JSON.stringify({ v: 1, t: "carrier?" })).length, 2);

    // Fatal Fallback::Forged arriving on a WT attempt while a WebRTC DataChannel is pending
    // preemption must latch Off AND tear down/lock out the pending P2P PeerConnection.
    lane.text(JSON.stringify({ v: 1, t: "carrier", carrier: "wt", url: "https://relay.example.test/l", token: "u".repeat(43), max: 1148 }));
    await new Promise((r) => setTimeout(r, 0));
    lane.answered();
    lane.switched();
    p2p.enable(false);
    await new Promise((r) => setTimeout(r, 0));
    const dc2 = pcs[1].channels[0];
    dc2.onopen();
    assert.equal(p2p.state().routeState, "direct");
    lane.ended(true, 5); // Fallback::Forged
    assert.equal(counts.isOff, true, "fatal Forged latches counts.isOff");
    assert.equal(pcs[1].closed, true, "pending WebRTC PeerConnection is torn down on fatal WT latch");
    assert.equal(dc2.closed, true, "pending WebRTC DataChannel is closed on fatal WT latch");
    assert.equal(p2p.state().routeState, "relayed", "P2P routeState returns to relayed");
    assert.equal(tab.webrtcHellos.length, 1, "no HELLO sent on pending WebRTC channel after fatal latch");
    p2p.onOnline();
    assert.equal(pcs.length, 2, "fatal lockout prevents online re-probe");

    // Any subsequent WebRTC channel opening while counts.isOff is latched also fails closed.
    p2p.enable(false);
    await new Promise((r) => setTimeout(r, 0));
    pcs[2].channels[0].onopen();
    assert.equal(pcs[2].closed, true, "attachWebRtcChannel under counts.isOff tears down PeerConnection");
    assert.equal(p2p.state().routeState, "relayed");
    assert.equal(tab.webrtcHellos.length, 1);

    lane.close();
    p2p.close();
  } finally {
    lane?.close();
    p2p?.close();
    delete globalThis.WebTransport;
  }
});

function withFakeTimers(startMs, fn) {
  let clock = startMs;
  const timers = [];
  const origSetTimeout = globalThis.setTimeout;
  const origClearTimeout = globalThis.clearTimeout;
  globalThis.setTimeout = (cb, ms = 0) => {
    const t = { cb, at: clock + ms };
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
      next.cb();
    }
    clock = target;
  };
  try {
    fn({ now: () => clock, advance });
  } finally {
    globalThis.setTimeout = origSetTimeout;
    globalThis.clearTimeout = origClearTimeout;
  }
}

function makeOpenWebRtcLane(now, onWebRtcFailed = () => {}) {
  const tab = makeTabStub();
  const lane = createLane({
    counts: createDatagramCounts(),
    mayTry: () => false,
    hasVideo: () => true,
    isAdmitted: () => true,
    isOver: () => false,
    now,
    send() {},
    tab: () => tab,
    video() {},
    sound() {},
    received() {},
    leftStream() {},
    backOnStream() {},
    onWebRtcFailed,
    isRig: false,
  });
  const dc = {
    readyState: "open",
    closed: false,
    onmessage: null,
    send() {},
    close() { this.closed = true; this.readyState = "closed"; },
  };
  lane.attachWebRtcChannel(dc);
  return { tab, lane, dc };
}

test("WebRTC DataChannel retries NoLane and Early refusals up to 12 times at 150 ms while open, and clears timer on detach/close", () => {
  withFakeTimers(1000, ({ now, advance }) => {
    // 1. Race: NoLane (1) and Early (6) retry every 150 ms without closing the open channel, then succeed.
    let failedCount = 0;
    const { tab, lane, dc } = makeOpenWebRtcLane(now, () => { failedCount += 1; });
    assert.equal(tab.webrtcHellos.length, 1);

    // Refused with NoLane (1): must NOT close dc; retries after 150 ms.
    lane.refused(1);
    assert.equal(dc.closed, false, "NoLane keeps open WebRTC channel alive for retry");
    // Unrelated consider() during backoff must not fire early.
    lane.consider();
    advance(149);
    assert.equal(tab.webrtcHellos.length, 1);
    advance(1);
    assert.equal(tab.webrtcHellos.length, 2, "retried HELLO after 150 ms");

    // Refused with Early (6): also retries after 150 ms, then host answers & switches!
    lane.refused(6);
    assert.equal(dc.closed, false);
    advance(150);
    assert.equal(tab.webrtcHellos.length, 3);
    lane.answered();
    lane.switched();
    assert.equal(lane.isDirectP2p(), true);
    assert.equal(failedCount, 0);
    lane.close();

    // 2. Exhausting 12 retries (13th refusal) closes the carrier and signals onWebRtcFailed.
    let failed2 = 0;
    const { tab: tab2, lane: lane2, dc: dc2 } = makeOpenWebRtcLane(now, () => { failed2 += 1; });
    for (let retry = 0; retry < 12; retry += 1) {
      lane2.refused(1);
      assert.equal(dc2.closed, false, `still open on retry ${retry + 1}`);
      advance(150);
    }
    assert.equal(tab2.webrtcHellos.length, 13, "initial HELLO + 12 retries");
    lane2.refused(1);
    assert.equal(dc2.closed, true, "13th refusal closes carrier after exhausting 12 retries");
    assert.equal(failed2, 1);
    lane2.close();

    // 3. Detaching while retry timer is pending clears the timer so no stale HELLO fires.
    const { tab: tab3, lane: lane3, dc: dc3 } = makeOpenWebRtcLane(now);
    lane3.refused(1);
    lane3.detachWebRtcChannel(dc3);
    advance(500);
    assert.equal(tab3.webrtcHellos.length, 1, "detach clears pending WebRTC HELLO retry timer");
    lane3.close();
  });
});

test("p2p survives transient iceConnectionState=disconnected, tears down after grace or failed, and always notifies on hostConsent(false)", () => {
  withFakeTimers(2000, ({ advance }) => {
    const pcs = [];
    const states = [];
    const tab = makeTabStub({ supportsWebRtcP2p: true });
    const p2p = createP2pController({
      PeerConnection: makeFakePeerConnectionClass(pcs),
      storage: makeMemoryStorage(),
      send() {},
      tab: () => tab,
      onStateChange: (s) => states.push(s),
    });

    p2p.onHostReady();
    p2p.enable(false);
    assert.equal(p2p.state().hostConsentSeen, false);
    const statesBeforeDeny = states.length;
    p2p.onHostConsent(false);
    assert.equal(p2p.state().hostConsentSeen, true);
    assert.equal(p2p.state().hostAllows, false);
    assert.ok(states.length > statesBeforeDeny, "onHostConsent(false) notifies even when pc is null");

    p2p.onHostConsent(true);
    assert.equal(pcs.length, 1);
    const pc = pcs[0];
    pc.connectionState = "connected";
    pc.iceConnectionState = "connected";
    pc.channels[0].onopen();
    assert.equal(p2p.state().routeState, "direct");

    // Transient ICE disconnected (< 1.5 s grace) recovers to connected without tearing down P2P.
    pc.iceConnectionState = "disconnected";
    pc.oniceconnectionstatechange();
    advance(1000);
    assert.equal(pc.closed, false, "transient disconnected must not tear down before 1.5 s grace");
    assert.equal(p2p.state().routeState, "direct");
    pc.iceConnectionState = "connected";
    pc.oniceconnectionstatechange();
    advance(10_000);
    assert.equal(pc.closed, false, "recovering to connected cancels grace timer");

    // Persistent disconnected past 1.5 s grace tears down and sets attemptFailed = true.
    pc.iceConnectionState = "disconnected";
    pc.oniceconnectionstatechange();
    advance(1500);
    assert.equal(pc.closed, true, "sustained disconnected tears down after 1.5 s grace");
    assert.equal(p2p.state().attemptFailed, true);
    assert.equal(p2p.state().hasPeerConnection, false);
    p2p.close();
  });
});

test("M26: p2p bounds connecting hang, requires both connectionState and iceConnectionState healthy to cancel disconnect timer, and keeps candidate-DoS lockout across host P2pConsent(true)", () => {
  withFakeTimers(3000, ({ advance }) => {
    // (a) Unanswered offer in "connecting" times out after bounded 10 s connect timeout and retries.
    const pcs1 = [];
    const tab1 = makeTabStub({ supportsWebRtcP2p: true });
    const p2p1 = createP2pController({
      PeerConnection: makeFakePeerConnectionClass(pcs1),
      storage: makeMemoryStorage(),
      send() {},
      tab: () => tab1,
    });
    p2p1.onHostReady();
    p2p1.enable(false);
    p2p1.onHostConsent(true);
    assert.equal(pcs1.length, 1);
    assert.equal(p2p1.state().routeState, "connecting");
    advance(9_999);
    assert.equal(pcs1[0].closed, false);
    advance(1);
    assert.equal(pcs1[0].closed, true, "unanswered connecting attempt tears down at 10 s timeout");
    assert.equal(p2p1.state().routeState, "relayed");
    assert.equal(p2p1.state().attemptFailed, true);
    p2p1.close();

    // (b) connectionState === "connected" must NOT prematurely cancel disconnectTimer while iceConnectionState is "checking".
    const pcs2 = [];
    const tab2 = makeTabStub({ supportsWebRtcP2p: true });
    const p2p2 = createP2pController({
      PeerConnection: makeFakePeerConnectionClass(pcs2),
      storage: makeMemoryStorage(),
      send() {},
      tab: () => tab2,
    });
    p2p2.onHostReady();
    p2p2.enable(false);
    p2p2.onHostConsent(true);
    const pc2 = pcs2[0];
    pc2.connectionState = "connected";
    pc2.iceConnectionState = "connected";
    pc2.channels[0].onopen();
    pc2.iceConnectionState = "disconnected";
    pc2.oniceconnectionstatechange();
    advance(500);
    // ICE transitions to "checking" while connectionState is still "connected": timer must stay armed!
    pc2.iceConnectionState = "checking";
    pc2.oniceconnectionstatechange();
    advance(1000);
    assert.equal(pc2.closed, true, "must not clear disconnect timer when only connectionState is connected");
    p2p2.close();

    // (c) Candidate-DoS lockout cannot be bypassed by hostile host re-sending P2pConsent(true).
    const pcs3 = [];
    const tab3 = makeTabStub({ supportsWebRtcP2p: true });
    const p2p3 = createP2pController({
      PeerConnection: makeFakePeerConnectionClass(pcs3),
      storage: makeMemoryStorage(),
      send() {},
      tab: () => tab3,
    });
    p2p3.onHostReady();
    p2p3.enable(false);
    p2p3.onHostConsent(true);
    assert.equal(pcs3.length, 1);
    const attempt = p2p3.state().attemptId;
    for (let i = 0; i <= MAX_REMOTE_CANDIDATES; i += 1) {
      p2p3.onHostSignal({
        attemptId: attempt,
        kind: RTC_SIGNAL_CANDIDATE,
        payload: `candidate:${i} 1 udp 2122260223 192.0.2.1 50000 typ host`,
      });
    }
    assert.equal(pcs3[0].closed, true);
    assert.equal(p2p3.state().attemptFailed, true);
    // Host sends P2pConsent(true), and even toggles false -> true: lockout MUST hold!
    p2p3.onHostConsent(true);
    p2p3.onHostConsent(false);
    p2p3.onHostConsent(true);
    advance(60_000);
    assert.equal(pcs3.length, 1, "host P2pConsent(true) must not bypass candidate-DoS lockout");
    // Explicit local user enable() can opt back in cleanly.
    p2p3.enable(false);
    assert.equal(pcs3.length, 2, "explicit user enable clears lockout");
    p2p3.close();
  });
});

test("p2p performs bounded automatic retries on transient ICE failure, resets budget after sustained direct link, and cancels retries on revoke or host consent off", () => {
  withFakeTimers(5000, ({ advance }) => {
    const pcs = [];
    const tab = makeTabStub({ supportsWebRtcP2p: true });
    const p2p = createP2pController({
      PeerConnection: makeFakePeerConnectionClass(pcs),
      storage: makeMemoryStorage(),
      relayStun: "stun:relay.example.test:3478",
      send() {},
      tab: () => tab,
    });

    p2p.onHostReady();
    p2p.enable(false);
    p2p.onHostConsent(true);
    assert.equal(pcs.length, 1);

    // 1. Transient failure schedules automatic retry after 2 s with own-relay STUN and fresh attemptId.
    const firstAttempt = p2p.state().attemptId;
    pcs[0].iceConnectionState = "failed";
    pcs[0].oniceconnectionstatechange();
    assert.equal(pcs[0].closed, true);
    assert.equal(p2p.state().hasPeerConnection, false);
    advance(1999);
    assert.equal(pcs.length, 1);
    advance(1);
    assert.equal(pcs.length, 2, "first bounded retry fires after 2 s");
    assert.notEqual(p2p.state().attemptId, firstAttempt);
    assert.deepEqual(pcs[1].config, { iceServers: [{ urls: "stun:relay.example.test:3478" }] });

    // 2. Sustained direct connection (15 s) resets the retry budget back to 0.
    pcs[1].channels[0].onopen();
    assert.equal(p2p.state().routeState, "direct");
    advance(15_000);

    // 3. Three fast retries (2 s, 8 s, 25 s) transition to periodic 120 s background re-probes instead
    //    of permanently stranding the session on relay, and online resets transient backoff promptly.
    pcs[1].iceConnectionState = "failed";
    pcs[1].oniceconnectionstatechange();
    advance(2_000);
    assert.equal(pcs.length, 3, "retry 1 after 2 s");
    pcs[2].iceConnectionState = "failed";
    pcs[2].oniceconnectionstatechange();
    advance(8_000);
    assert.equal(pcs.length, 4, "retry 2 after 8 s");
    pcs[3].iceConnectionState = "failed";
    pcs[3].oniceconnectionstatechange();
    advance(25_000);
    assert.equal(pcs.length, 5, "retry 3 after 25 s");
    pcs[4].iceConnectionState = "failed";
    pcs[4].oniceconnectionstatechange();
    advance(119_999);
    assert.equal(pcs.length, 5, "waits full 120 s before periodic background re-probe");
    assert.equal(p2p.state().attemptFailed, true);
    advance(1);
    assert.equal(pcs.length, 6, "background re-probe fires after 120 s so transient failures recover");
    pcs[5].iceConnectionState = "failed";
    pcs[5].oniceconnectionstatechange();
    p2p.onOnline();
    assert.equal(pcs.length, 7, "online event resets transient backoff and probes immediately");

    // 4. Fatal direct-lane security failure locks out retries across both timers and online events.
    p2p.onDirectFailed(true);
    advance(300_000);
    p2p.onOnline();
    assert.equal(pcs.length, 7, "fatal security lockout never retries on timer or online event");

    // 5. Re-enabling starts fresh, and 1-click revoke cancels any pending retry immediately.
    p2p.enable(false);
    assert.equal(pcs.length, 8);
    pcs[7].iceConnectionState = "failed";
    pcs[7].oniceconnectionstatechange();
    p2p.revoke();
    advance(300_000);
    p2p.onOnline();
    assert.equal(pcs.length, 8, "revoke cancels pending retry and online never bypasses revoked consent");

    // 6. Host consent off also cancels any pending retry immediately.
    p2p.enable(false);
    assert.equal(pcs.length, 9);
    pcs[8].iceConnectionState = "failed";
    pcs[8].oniceconnectionstatechange();
    p2p.onHostConsent(false);
    advance(300_000);
    p2p.onOnline();
    assert.equal(pcs.length, 9, "host consent off cancels pending retry and online never bypasses host consent");
    p2p.close();
  });
});

// Phase 3A + 3B integration check through guest.js + chrome.js.
const STEP = {
  Send: 0, Answer: 1, Jpeg: 2, Pointer: 3, Pending: 4, Refused: 5, Offer: 6, Video: 7, Sound: 8, QualityState: 9, Receiving: 10,
  LaneAnswered: 11, LaneRefused: 12, LaneKeysFailed: 13, LaneSwitched: 14, LaneEnded: 15,
  P2pConsent: 16, P2pRtcSignal: 17, PaceStats: 23, MicState: 24,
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
export function buildVersion() { return "0.2.0"; }
export class WebKey { static make() { return new WebKey(); } get public() { return new Uint8Array(32); } free() {} }
export class WebPassword { free() {} }
export const GuestTab = {
  isPasswordNeeded: () => false,
  startWeb() {
    const s = globalThis.__p2pTest;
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
      sendDiagnosticsMode: () => new Uint8Array(),
      datagramStats: () => null,
      hostSupportsWebRtcP2p: () => true,
      p2pConsent: (allow) => { s.consents.push(allow); return new Uint8Array([26, allow ? 1 : 0]); },
      p2pRtcSignal: (attemptId, kind, payload) => { s.signals.push({ attemptId, kind, payload }); return new Uint8Array([28, 1, attemptId, kind]); },
      datagramHello: (attempt) => new Uint8Array([21, 1, attempt, 1]),
      datagramHelloWebRtc: (attempt) => { s.webrtcHellos.push(attempt); return new Uint8Array([21, 1, attempt, 3]); },
      datagramSilent: (reason) => { s.silents.push(reason); return new Uint8Array([24, 0, reason]); },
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
});

test("Web Connect enables datagrams (Phase 3A) and shows live Relayed / Direct (P2P) chrome controls (Phase 3B)", async () => {
  const nodes = [];
  function makeNode(tag) {
    const listeners = new Map();
    const classes = new Set();
    const node = {
      tagName: tag.toUpperCase(),
      hidden: false,
      textContent: "",
      style: {},
      children: [],
      classList: {
        add(c) { classes.add(c); },
        remove(c) { classes.delete(c); },
        toggle(c, on) { if (on) classes.add(c); else classes.delete(c); },
        contains(c) { return classes.has(c); },
      },
      setAttribute() {},
      removeAttribute() {},
      append(...items) { this.children.push(...items); },
      replaceChildren(...items) { this.children = [...items]; },
      addEventListener(type, fn) {
        if (!listeners.has(type)) listeners.set(type, []);
        listeners.get(type).push(fn);
      },
      removeEventListener() {},
      click() {
        for (const fn of listeners.get("click") ?? []) fn({ preventDefault() {} });
      },
      focus() {},
      contains: () => false,
      getBoundingClientRect: () => ({ left: 0, top: 0, right: 100, bottom: 36 }),
      getContext: () => ({ drawImage() {}, clearRect() {} }),
    };
    nodes.push(node);
    return node;
  }

  const canvas = makeNode("canvas");
  canvas.width = 640;
  canvas.height = 360;
  const msg = makeNode("p");
  const body = makeNode("body");
  const docEl = makeNode("html");
  docEl.dataset = {
    webHost: "11111111-2222-3333-4444-555555555555",
    webRelay: "relay.example.test",
    webGrant: "/api/web-connect/grant",
    webPassword: "0",
  };

  const sentSockets = [];
  let activeSocket = null;
  const pcs = [];
  const saved = {
    window: globalThis.window,
    document: globalThis.document,
    location: globalThis.location,
    history: globalThis.history,
    WebSocket: globalThis.WebSocket,
    WebTransport: globalThis.WebTransport,
    VideoDecoder: globalThis.VideoDecoder,
    EncodedVideoChunk: globalThis.EncodedVideoChunk,
    RTCPeerConnection: globalThis.RTCPeerConnection,
    localStorage: globalThis.localStorage,
    fetch: globalThis.fetch,
  };

  globalThis.__p2pTest = { nextStep: null, consents: [], signals: [], webrtcHellos: [], silents: [] };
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
  };
  const windowListeners = new Map();
  globalThis.window = {
    innerWidth: 1280,
    innerHeight: 720,
    devicePixelRatio: 1,
    addEventListener(type, fn) {
      if (!windowListeners.has(type)) windowListeners.set(type, []);
      windowListeners.get(type).push(fn);
    },
    removeEventListener() {},
  };
  globalThis.location = { protocol: "https:", host: "getrdx.io", pathname: "/web", hash: "", search: "" };
  globalThis.history = { replaceState() {} };
  globalThis.localStorage = makeMemoryStorage();
  globalThis.RTCPeerConnection = makeFakePeerConnectionClass(pcs);
  globalThis.WebTransport = class {
    constructor() { this.ready = new Promise(() => {}); this.closed = new Promise(() => {}); }
    close() {}
  };
  globalThis.VideoDecoder = class {
    static async isConfigSupported() { return { supported: true }; }
    configure() {}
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
    await import(`../../page/guest.js?p2p-web-test=${Date.now()}`);
    await new Promise((r) => setTimeout(r, 30));
    assert.ok(activeSocket, "Web Connect socket opened");

    const deliver = (step) => {
      globalThis.__p2pTest.nextStep = { ...step, free() {} };
      activeSocket.onmessage({ data: new Uint8Array([99]).buffer });
    };

    // Host admits session and offers H.264 -> Web Connect asks for a datagram carrier (Phase 3A)!
    deliver({ kind: STEP.Answer, input: true });
    deliver({ kind: STEP.Offer, offered: 1, offersSound: false, offersKeys: false });
    await new Promise((r) => setTimeout(r, 30));

    assert.ok(
      sentSockets.includes(JSON.stringify({ v: 1, t: "carrier?" })),
      "Web Connect must request a datagram carrier when WebTransport + VideoDecoder exist",
    );

    // Chrome shows scoped P2P: Relayed badge and Direct P2P… button because hostSupportsWebRtcP2p() === true.
    const badge = nodes.find((n) => n.classList.contains("p2p-badge"));
    const action = nodes.find((n) => n.classList.contains("p2p-action"));
    const hostKey = p2pStorageKey(docEl.dataset.webHost);
    assert.equal(badge.hidden, false);
    assert.equal(badge.textContent, "P2P: Relayed");
    assert.equal(action.hidden, false);
    assert.equal(action.textContent, "Direct P2P…");

    // User opts in (and saves) before host consent arrives -> P2P: Waiting for host + Turn off direct P2P.
    action.click();
    const card = nodes.find((n) => n.classList.contains("card"));
    card.children.at(-1).children[2].click(); // Allow and save for later
    await new Promise((r) => setTimeout(r, 20));
    assert.equal(pcs.length, 0, "no RTCPeerConnection before host consent");
    assert.equal(globalThis.localStorage.getItem(hostKey), "1");
    assert.equal(badge.textContent, "P2P: Waiting for host");
    assert.equal(badge.classList.contains("is-direct"), false);
    assert.equal(action.textContent, "Turn off direct P2P");

    // Host reports P2P off -> P2P: Host off + Turn off direct P2P.
    deliver({ kind: STEP.P2pConsent, p2pAllow: false });
    assert.equal(badge.textContent, "P2P: Host off");
    assert.equal(action.textContent, "Turn off direct P2P");

    // Host turns P2P on -> negotiation starts -> P2P: Connecting… + Turn off direct P2P.
    deliver({ kind: STEP.P2pConsent, p2pAllow: true });
    await new Promise((r) => setTimeout(r, 20));
    assert.equal(pcs.length, 1);
    assert.equal(badge.textContent, "P2P: Connecting…");
    assert.equal(action.textContent, "Turn off direct P2P");

    // DataChannel opens (still awaiting LaneSwitched) -> P2P: Connecting… + Turn off direct P2P.
    pcs[0].channels[0].onopen();
    assert.equal(badge.textContent, "P2P: Connecting…");
    assert.equal(action.textContent, "Turn off direct P2P");

    // Lane switches to WebRTC DataChannel -> Direct (P2P) + Switch to relayed.
    deliver({ kind: STEP.LaneAnswered });
    deliver({ kind: STEP.LaneSwitched, laneFrom: 1 });
    assert.equal(badge.textContent, "Direct (P2P)");
    assert.equal(badge.classList.contains("is-direct"), true);
    assert.equal(action.textContent, "Switch to relayed");

    // ICE failure drops direct path -> P2P: Unavailable + Turn off direct P2P.
    pcs[0].iceConnectionState = "failed";
    pcs[0].oniceconnectionstatechange();
    deliver({ kind: STEP.LaneEnded, laneFrom: 2 });
    assert.equal(pcs[0].closed, true);
    assert.equal(badge.textContent, "P2P: Unavailable");
    assert.equal(badge.classList.contains("is-direct"), false);
    assert.equal(action.textContent, "Turn off direct P2P");

    // Turn off direct P2P in a non-direct opted-in state revokes consent and clears saved preference.
    action.click();
    assert.equal(badge.textContent, "P2P: Relayed");
    assert.equal(action.textContent, "Direct P2P…");
    assert.equal(globalThis.localStorage.getItem(hostKey), null);
    assert.equal(globalThis.__p2pTest.consents.at(-1), false);

    // Re-enabling while host already consented negotiates directly, then Switch to relayed reverts cleanly.
    action.click();
    card.children.at(-1).children[1].click(); // Allow for this session
    await new Promise((r) => setTimeout(r, 20));
    assert.equal(pcs.length, 2);
    assert.equal(badge.textContent, "P2P: Connecting…");
    assert.equal(action.textContent, "Turn off direct P2P");
    pcs[1].channels[0].onopen();
    deliver({ kind: STEP.LaneAnswered });
    deliver({ kind: STEP.LaneSwitched, laneFrom: 1 });
    assert.equal(badge.textContent, "Direct (P2P)");
    assert.equal(action.textContent, "Switch to relayed");

    action.click();
    assert.equal(badge.textContent, "P2P: Relayed");
    assert.equal(action.textContent, "Direct P2P…");
    assert.equal(globalThis.__p2pTest.consents.at(-1), false);
    assert.equal(globalThis.__p2pTest.silents.at(-1), 2);
  } finally {
    for (const fn of windowListeners.get("pagehide") ?? []) fn();
    Object.assign(globalThis, saved);
    delete globalThis.__p2pTest;
  }
});
