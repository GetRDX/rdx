// The guest link's datagram lane, the page's side (docs/superpowers/specs/2026-11-18-guest-datagram-lane-design.md
// §9.1, §9.4, §10.2, §10.4, §13): asking the relay for a carrier, opening it, moving its datagrams to and from
// the page package's tab, and the retry schedule. The tab owns the keys, the packets, the reassembly and the one
// frame numbering; this file owns the browser's side of them and never reads inside a datagram. When the host
// advertises datagram input and the lane is active, pointer and key input rides the datagram lane with automatic
// fallback to the ordered stream; a failure here never ends the session: the stream is the fallback and still
// the session.
import { isPrivateLiteral } from "./route.js";

const RETRY_FIRST_MS = 10_000;
const RETRY_SECOND_MS = 60_000;
const RETRY_MAX_MS = 120_000;
const RETRY_BACKOFF_MS = [RETRY_FIRST_MS, RETRY_SECOND_MS, RETRY_MAX_MS];
// Cap repeated carrier-open failures at 5 min so permanently UDP-blocked networks do not hammer
// relay carrier allocations while still recovering automatically when UDP returns.
const OPEN_FAIL_RETRY_MAX_MS = 300_000;
const OPEN_FAIL_CAP_AFTER = 4;
// Reset transient fallback counters after 30 s of sustained healthy datagram flow.
const HEALTHY_DECAY_MS = 30_000;
const CARRIER_ASK_WAIT_MS = 7_000;
const CARRIER_OPEN_WAIT_MS = 3_000;
const WEBRTC_HELLO_RETRY_MS = 150;
const MAX_WEBRTC_HELLO_RETRIES = 12;
const MIN_DATAGRAM = 1024;
const MAX_DATAGRAM = 1148;
// Matches relay PAGE_DATAGRAMS (750 pps): reserve headroom for INPUT + MIC_AUDIO by shedding
// redundant FEEDBACK packets when outbound rate approaches the cap or the carrier backs up.
const GUEST_VFLAGS = 0xc0;
const PACKET_FEEDBACK = 0x20;
const DATAGRAM_RATE_PER_SEC = 750;
const DATAGRAM_BUCKET_CAP = 750;
const FEEDBACK_RESERVE_TOKENS = 150;
const FEEDBACK_KEEPALIVE_MS = 200;
const DC_BACKPRESSURE_BYTES = 16384;
// Cap incoming WebTransport datagram backlog (~140 KiB max) so JS pauses never queue multi-second stale bursts.
const INCOMING_HIGH_WATER_MARK = 128;
const TEXT_LIMIT_BYTES = 1024;
// The tab's reason numbers (`DatagramStep`, §3.2, §3.5, §3.6).
// Transient refusals only; Off (2), Size (3), BadKey (5), and any unknown code fail closed.
const REFUSED_NO_LANE = 1;
const REFUSED_NOT_VIDEO = 4;
const REFUSED_EARLY = 6;
const FALLBACK_FORGED = 5;
const FALLBACK_DAMAGED = 6;
const SILENT_CARRIER = 2;

function isFatalRefusal(reason) {
  return reason !== REFUSED_NO_LANE && reason !== REFUSED_EARLY && reason !== REFUSED_NOT_VIDEO;
}

function isFatalFallback(reason) {
  return reason === FALLBACK_FORGED || reason === FALLBACK_DAMAGED;
}

const TOKEN = /^[A-Za-z0-9_-]{43}$/;
const CERT_SHA256 = /^[0-9a-f]{64}$/;
const CARRIER_URL = /^https:\/\/[A-Za-z0-9.:[\]-]+\/l$/;

/// What a page keeps of its datagram attempts for as long as it is open, across reconnects: how many
/// attempts ended in a fallback, consecutive carrier-open failures, the earliest time
/// (`performance.now()`, ms) the next may start, the next attempt's number and whether the page is Off.
/// Nothing is stored.
export function createDatagramCounts() {
  return { fallbacks: 0, openFailures: 0, nextTryAt: 0, nextAttempt: 0, isOff: false };
}

/// Resets transient retry backoff without ever clearing a permanent `isOff` security latch.
export function resetDatagramBackoff(counts) {
  if (counts.isOff) return false;
  counts.fallbacks = 0;
  counts.openFailures = 0;
  counts.nextTryAt = 0;
  return true;
}

/// The relay's text message as an object, or null for anything §10.2 says to ignore: over 1024 bytes, not
/// JSON, not an object, another `v`, a kind that is no string, or a key that came twice. The handout's answer
/// is held to the same rules (route.js).
export function readText(data) {
  if (typeof data !== "string" || new TextEncoder().encode(data).length > TEXT_LIMIT_BYTES) return null;
  let message;
  try {
    message = JSON.parse(data);
  } catch (_error) {
    return null;
  }
  const isObject = message !== null && typeof message === "object" && !Array.isArray(message);
  return isObject && message.v === 1 && typeof message.t === "string" && !hasDuplicateKey(data) ? message : null;
}

/// Whether a JSON object's own keys (not those of objects inside it) name one twice: `JSON.parse` keeps the
/// last and says nothing. Only for text that already parsed, so every string in it is well formed.
function hasDuplicateKey(text) {
  const seen = new Set();
  const colon = /\s*:/y;
  let depth = 0;
  for (let at = 0; at < text.length; at += 1) {
    const char = text[at];
    if (char === "{" || char === "[") {
      depth += 1;
    } else if (char === "}" || char === "]") {
      depth -= 1;
    } else if (char === '"') {
      let end = at + 1;
      while (text[end] !== '"') end += text[end] === "\\" ? 2 : 1;
      colon.lastIndex = end + 1;
      if (depth === 1 && colon.test(text)) {
        const key = JSON.parse(text.slice(at, end + 1));
        if (seen.has(key)) return true;
        seen.add(key);
      }
      at = end;
    }
  }
  return false;
}

/// The carrier a `carrier` message offers, or null when a field is missing, ill-typed, or
/// points to a private/loopback/localhost address on a non-rig page.
function readCarrier(message, isRig) {
  const hasCert = "cert_sha256" in message;
  const isWhole = message.carrier === "wt"
    && typeof message.url === "string" && CARRIER_URL.test(message.url)
    && typeof message.token === "string" && TOKEN.test(message.token)
    && Number.isInteger(message.max) && message.max > 0
    && (!hasCert || (typeof message.cert_sha256 === "string" && CERT_SHA256.test(message.cert_sha256)));
  if (!isWhole) return null;
  let parsed;
  try {
    parsed = new URL(message.url);
  } catch (_error) {
    return null;
  }
  if (parsed.protocol !== "https:" || parsed.pathname !== "/l" || parsed.username !== "" || parsed.password !== "") {
    return null;
  }
  if (!isRig && isPrivateLiteral(parsed.hostname)) return null;
  const certificate = hasCert ? Uint8Array.from(message.cert_sha256.match(/../g), (pair) => parseInt(pair, 16)) : null;
  return { url: `${message.url}/${message.token}`, max: message.max, certificate };
}

/// One stream connection's datagram lane. `counts` is the page's (`createDatagramCounts`).
///
/// `mayTry()` is the one seam that decides whether this session may try datagrams at all (§15); `isAdmitted()`
/// says the host let the page in. `send(bytes or text)` goes on the stream; `tab()` is the page package's tab
/// (null once it is freed); `video(step)` and `sound(step)` take what the tab hands on from datagrams;
/// `received(bytes)` counts a datagram for the statistics; `leftStream()` and `backOnStream()` say video
/// moved to datagrams and came back; `isRig` is whether the page root carries `data-rig="1"`.
///
/// The host's steps come in through `answered`, `refused`, `keysFailed`, `switched` and `ended`; a relay's text
/// message through `text`; `consider()` is told whenever one of the conditions to try may have come true.
export function createLane({ counts, mayTry, hasVideo = null, isAdmitted, isOver, now, send, tab, video, sound, received, leftStream, backOnStream, onRouteChange = () => {}, onWebRtcFailed = () => {}, onEvent = () => {}, isRig }) {
  // Stream, asking, opening, hello, probing or datagram (§9.1).
  let phase = "stream";
  let carrier = null;
  let datagramSize = null;
  let wtRttMs = null;
  let wtMinRttMs = null;
  let wtJitterMs = null;
  let wtStatsPending = false;
  let pendingWebRtcChannel = null;
  let isPreempting = false;
  let lastEndedCarrierKind = null;
  let hasNoMoreAsks = false;
  let hasSilent = false;
  let isClosed = false;
  let askTimer = null;
  let openTimer = null;
  let wakeTimer = null;
  let wakeScheduledAt = null;
  let wakeTarget = null;
  let retryTimer = null;
  let healthyTimer = null;
  let webrtcHelloRetryTimer = null;
  let webrtcHelloRetries = 0;
  let dgTokens = DATAGRAM_BUCKET_CAP;
  let dgTokenAt = null;
  let lastFeedbackSentAt = -Infinity;

  function clearHealthyTimer() {
    clearTimeout(healthyTimer);
    healthyTimer = null;
  }

  const isHealthyWt = () =>
    !isClosed && !isOver() && phase === "datagram" && !hasSilent && carrier?.kind === "wt";

  function armHealthyDecay() {
    clearHealthyTimer();
    if (!isHealthyWt()) return;
    if (counts.fallbacks === 0 && (counts.openFailures ?? 0) === 0) return;
    healthyTimer = setTimeout(() => {
      healthyTimer = null;
      if (!isHealthyWt()) return;
      counts.fallbacks = 0;
      counts.openFailures = 0;
    }, HEALTHY_DECAY_MS);
  }

  function clearWebRtcHelloRetry(resetCount = true) {
    clearTimeout(webrtcHelloRetryTimer);
    webrtcHelloRetryTimer = null;
    if (resetCount) webrtcHelloRetries = 0;
  }

  const micros = () => now() * 1000;
  const isAttempt = () => phase === "probing" || phase === "datagram";
  const isDirectP2p = () => phase === "datagram" && carrier?.kind === "webrtc";

  function consider() {
    if (isClosed || isOver() || phase !== "stream" || !isAdmitted() || counts.isOff) return;
    if (pendingWebRtcChannel && (!hasVideo || hasVideo())) {
      startPendingWebRtc();
      return;
    }
    if (webrtcHelloRetryTimer !== null) return;
    if (!mayTry()) return;
    const wait = counts.nextTryAt - now();
    if (wait > 0) {
      clearTimeout(retryTimer);
      retryTimer = setTimeout(() => {
        retryTimer = null;
        consider();
      }, wait);
      return;
    }
    if (carrier) sendHello();
    else if (!hasNoMoreAsks) ask();
  }

  function toBytes(data) {
    if (data instanceof Uint8Array) return data;
    if (data instanceof ArrayBuffer) return new Uint8Array(data);
    if (ArrayBuffer.isView(data)) return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
    return null;
  }

  function startPendingWebRtc() {
    if (isClosed || isOver() || phase !== "stream" || !pendingWebRtcChannel || !isAdmitted()) return false;
    const channel = pendingWebRtcChannel;
    pendingWebRtcChannel = null;
    closeCarrier();
    const mine = { kind: "webrtc", channel, max: MAX_DATAGRAM };
    carrier = mine;
    datagramSize = mine.max;
    channel.onmessage = (event) => {
      const bytes = toBytes(event?.data);
      if (!bytes) return;
      try {
        onDatagram(mine, bytes);
      } catch (error) {
        failed(mine, error);
      }
    };
    sendHello();
    return true;
  }

  /// Attaches an open unreliable unordered RTCDataChannel ("rdx-dg"), preempting any relayed
  /// WebTransport carrier and sending DATAGRAM_HELLO(CARRIER_WEBRTC_DC).
  function attachWebRtcChannel(channel) {
    if (isClosed || isOver() || !channel) return;
    if (counts.isOff) {
      onWebRtcFailed(true);
      return;
    }
    if (carrier?.kind === "webrtc" && carrier.channel === channel) return;
    pendingWebRtcChannel = channel;
    if (phase === "asking") {
      clearTimeout(askTimer);
      askTimer = null;
      phase = "stream";
    } else if (phase === "opening") {
      clearTimeout(openTimer);
      openTimer = null;
      closeCarrier();
      phase = "stream";
    } else if (phase === "hello") {
      isPreempting = true;
      closeCarrier();
      endHello();
      return;
    } else if (isAttempt()) {
      isPreempting = true;
      closeCarrier();
      silentCarrier();
      return;
    }
    consider();
  }

  /// Detaches a WebRTC DataChannel (on revoke or close), sending DATAGRAM_SILENT and reverting to
  /// the relayed lane without dropping the session.
  function detachWebRtcChannel(channel) {
    if (pendingWebRtcChannel && (!channel || pendingWebRtcChannel === channel)) {
      pendingWebRtcChannel = null;
    }
    if (carrier?.kind === "webrtc" && (!channel || carrier.channel === channel)) {
      clearWebRtcHelloRetry();
      lastEndedCarrierKind = "webrtc";
      lost(carrier);
      onRouteChange();
    }
  }

  function ask() {
    phase = "asking";
    send(JSON.stringify({ v: 1, t: "carrier?" }));
    askTimer = setTimeout(() => {
      askTimer = null;
      hasNoMoreAsks = true;
      phase = "stream";
    }, CARRIER_ASK_WAIT_MS);
  }

  function text(data) {
    if (phase !== "asking") return;
    const message = readText(data);
    if (message?.t === "no-carrier") {
      clearTimeout(askTimer);
      askTimer = null;
      hasNoMoreAsks = true;
      phase = "stream";
    } else if (message?.t === "carrier") {
      const offer = readCarrier(message, isRig);
      if (offer) {
        clearTimeout(askTimer);
        askTimer = null;
        open(offer);
      }
    }
  }

  function open(offer) {
    phase = "opening";
    const options = { requireUnreliable: true };
    // A production page never trusts a certificate by its hash (§10.4).
    if (offer.certificate && isRig) options.serverCertificateHashes = [{ algorithm: "sha-256", value: offer.certificate }];
    let transport;
    try {
      transport = new globalThis.WebTransport(offer.url, options);
    } catch (_error) {
      // A URL the browser or the page's CSP refuses: the same as a carrier that does not open.
      failOpening();
      return;
    }
    const mine = { kind: "wt", transport, relayMax: offer.max, writer: null };
    carrier = mine;
    openTimer = setTimeout(() => {
      openTimer = null;
      if (carrier === mine && phase === "opening") failOpening();
    }, CARRIER_OPEN_WAIT_MS);
    transport.ready.then(() => opened(mine), () => lost(mine));
    transport.closed.then(() => lost(mine), () => lost(mine));
  }

  function finiteNonNeg(value) {
    return typeof value === "number" && Number.isFinite(value) && value >= 0 ? value : null;
  }

  function pollWtStats(mine) {
    if (!mine || mine.kind !== "wt" || carrier !== mine || isOver() || wtStatsPending) return;
    if (typeof mine.transport?.getStats !== "function") return;
    wtStatsPending = true;
    Promise.resolve(mine.transport.getStats())
      .then((report) => {
        wtStatsPending = false;
        if (carrier !== mine || isOver() || !report) return;
        const rttMs = finiteNonNeg(report.smoothedRtt);
        const minRttMs = finiteNonNeg(report.minRtt);
        const jitterMs = finiteNonNeg(report.rttVariation);
        if (rttMs !== null) {
          wtRttMs = rttMs;
          // Single-leg WebTransport RTT (browser <-> relay) must never clobber E2E srttUs.
          if (rttMs > 0) tab()?.setDatagramCarrierRttUs?.(Math.round(rttMs * 1000));
        }
        if (minRttMs !== null) wtMinRttMs = minRttMs;
        if (jitterMs !== null) wtJitterMs = jitterMs;
      })
      .catch(() => {
        wtStatsPending = false;
      });
  }

  function opened(mine) {
    if (carrier !== mine || phase !== "opening") return;
    let reader;
    try {
      const { datagrams } = mine.transport;
      if (typeof datagrams.incomingHighWaterMark === "number") datagrams.incomingHighWaterMark = INCOMING_HIGH_WATER_MARK;
      mine.writer = (datagrams.writable ?? datagrams.createWritable?.())?.getWriter() ?? null;
      reader = datagrams.readable.getReader();
    } catch (error) {
      failed(mine, error);
      return;
    }
    clearTimeout(openTimer);
    openTimer = null;
    counts.openFailures = 0;
    readDatagrams(mine, reader);
    pollWtStats(mine);
    onEvent("dg_carrier_open", { carrier: "wt" });
    sendHello();
  }

  async function readDatagrams(mine, reader) {
    for (;;) {
      let chunk;
      try {
        chunk = await reader.read();
      } catch (_error) {
        // A read that fails is the carrier's end.
        break;
      }
      if (chunk.done) break;
      try {
        onDatagram(mine, chunk.value);
      } catch (error) {
        failed(mine, error);
        return;
      }
    }
    lost(mine);
  }

  function sendHello() {
    lastEndedCarrierKind = null;
    let hello;
    if (carrier.kind === "webrtc") {
      try {
        hello = tab().datagramHelloWebRtc(counts.nextAttempt, carrier.max);
      } catch (_error) {
        closeCarrier();
        phase = "stream";
        onWebRtcFailed();
        onRouteChange();
        consider();
        return;
      }
    } else {
      const { datagrams } = carrier.transport;
      if (Math.min(datagrams.maxDatagramSize, carrier.relayMax) < MIN_DATAGRAM) {
        failOpening();
        return;
      }
      datagramSize = Math.min(MAX_DATAGRAM, datagrams.maxDatagramSize, carrier.relayMax);
      try {
        hello = tab().datagramHello(counts.nextAttempt, datagrams.maxDatagramSize, carrier.relayMax);
      } catch (_error) {
        // The tab refuses a HELLO the page's own state should never ask for: counted like a carrier that fails,
        // so it cannot loop.
        failOpening();
        return;
      }
    }
    counts.nextAttempt = (counts.nextAttempt + 1) & 255;
    hasSilent = false;
    phase = "hello";
    send(hello);
  }

  function latchOff() {
    const hadWebRtc =
      carrier?.kind === "webrtc" || lastEndedCarrierKind === "webrtc" || pendingWebRtcChannel !== null;
    const wasOff = counts.isOff;
    counts.isOff = true;
    pendingWebRtcChannel = null;
    lastEndedCarrierKind = null;
    isPreempting = false;
    clearHealthyTimer();
    clearTimeout(retryTimer);
    retryTimer = null;
    closeCarrier();
    if (!wasOff) onEvent("dg_off", { fallbacks: counts.fallbacks });
    if (hadWebRtc) onWebRtcFailed(true);
  }

  function fallback() {
    counts.fallbacks += 1;
    const wait = RETRY_BACKOFF_MS[Math.min(counts.fallbacks - 1, RETRY_BACKOFF_MS.length - 1)];
    counts.nextTryAt = now() + wait;
    onEvent("dg_fallback", { fallbacks: counts.fallbacks });
  }

  function failOpening() {
    closeCarrier();
    phase = "stream";
    counts.openFailures = (counts.openFailures ?? 0) + 1;
    fallback();
    if (counts.openFailures >= OPEN_FAIL_CAP_AFTER) {
      counts.nextTryAt = now() + OPEN_FAIL_RETRY_MAX_MS;
    }
    consider();
  }

  function closeCarrier() {
    clearHealthyTimer();
    clearWebRtcHelloRetry();
    const closing = carrier;
    carrier = null;
    datagramSize = null;
    wtRttMs = null;
    wtMinRttMs = null;
    wtJitterMs = null;
    wtStatsPending = false;
    dgTokens = DATAGRAM_BUCKET_CAP;
    dgTokenAt = null;
    lastFeedbackSentAt = -Infinity;
    if (!closing) return;
    if (closing.kind === "webrtc") {
      closing.channel.onmessage = null;
      try {
        closing.channel.close?.();
      } catch (_error) {
        // Ignore close errors on an already-closed RTCDataChannel.
      }
    } else {
      closing.transport?.close();
    }
  }

  /// The carrier closed, failed or never opened.
  function lost(mine) {
    if (carrier !== mine) return;
    closeCarrier();
    if (phase === "opening") {
      clearTimeout(openTimer);
      openTimer = null;
      failOpening();
    } else if (phase === "hello") {
      endHello();
    } else if (isAttempt()) {
      silentCarrier();
    }
  }

  /// Log only a safe static error name (never raw messages, stacks, URLs, or tokens).
  function reportError(error) {
    const name = typeof error?.name === "string" && /^[A-Za-z0-9_]{1,64}$/.test(error.name) ? error.name : "Error";
    console.error("datagram lane:", name);
  }

  /// The page's own code or the tab threw while handling the carrier: reported, and the carrier counts as lost,
  /// so it is not left open with nothing reading it (which would leave every PING unanswered).
  function failed(mine, error) {
    reportError(error);
    lost(mine);
  }

  /// Drains any unacked reliable inputs that the tab moved back to the ordered Noise stream after
  /// `LaneEnded` or `datagramSilent()`, preserving strict sealing order on the WebSocket.
  function flushInputFallback() {
    const owner = tab();
    if (!owner || isOver() || typeof owner.takeInputFallback !== "function") return;
    try {
      for (let bytes = owner.takeInputFallback(); bytes !== undefined && !isOver(); bytes = owner.takeInputFallback()) {
        send(bytes);
      }
    } catch (error) {
      reportError(error);
    }
  }

  /// A SILENT for the stream. Sent from Datagram, the page then waits for the host's SWITCH back with the
  /// stream's media deadline running again (§9.1), so a stream that died quietly still reconnects.
  function sendSilent(bytes) {
    hasSilent = true;
    clearHealthyTimer();
    send(bytes);
    flushInputFallback();
    if (phase === "datagram") backOnStream();
  }

  /// The one SILENT the page owes for a carrier that went; the host ends the attempt.
  /// A tab that throws instead is reported and the SILENT counts as sent: the host still leaves Datagram by its
  /// own silence rule (§9.3), and the stream's media deadline runs as for a SILENT that went.
  function silentCarrier() {
    const owner = tab();
    if (hasSilent || !owner) return;
    let bytes;
    try {
      bytes = owner.datagramSilent(SILENT_CARRIER);
    } catch (error) {
      reportError(error);
      hasSilent = true;
      flushInputFallback();
      if (phase === "datagram") backOnStream();
      return;
    }
    sendSilent(bytes);
  }

  function drainStreamInputs(step) {
    if (typeof step.nextStreamInput !== "function") return;
    for (let input = step.nextStreamInput(); input !== undefined && !isOver(); input = step.nextStreamInput()) {
      send(input);
    }
  }

  /// The carrier went while the HELLO was out: the tab ends the attempt on its side and hands back, as its step's
  /// `stream`, the SILENT the host is owed; the page then waits for the host's end. The tab reads the ANSWER to
  /// that HELLO as `Pending` and its OVER as the attempt's end, or a refusal as a refusal.
  function endHello() {
    const step = tab()?.datagramEnd();
    if (step === undefined) return;
    try {
      drainStreamInputs(step);
      const silent = step.stream();
      if (silent === undefined) return;
      hasSilent = true;
      send(silent);
    } finally {
      step.free();
    }
  }

  function onDatagram(mine, bytes) {
    const owner = tab();
    if (carrier !== mine || isOver() || !isAttempt() || !owner) return;
    received(bytes.length);
    flush(owner.datagram(bytes, micros()));
  }

  function isFeedbackPacket(bytes) {
    return Boolean(bytes && bytes.length >= 2 && bytes[0] === GUEST_VFLAGS && bytes[1] === PACKET_FEEDBACK);
  }

  function refillDatagramTokens(t) {
    if (!Number.isFinite(t)) return;
    if (dgTokenAt === null) {
      dgTokenAt = t;
      return;
    }
    const elapsedMs = t - dgTokenAt;
    if (elapsedMs > 0) {
      dgTokens = Math.min(DATAGRAM_BUCKET_CAP, dgTokens + (elapsedMs * DATAGRAM_RATE_PER_SEC) / 1000);
      dgTokenAt = t;
    }
  }

  function isCarrierBackpressured() {
    if (!carrier) return false;
    if (carrier.kind === "webrtc") {
      return typeof carrier.channel?.bufferedAmount === "number" && carrier.channel.bufferedAmount > DC_BACKPRESSURE_BYTES;
    }
    return typeof carrier.writer?.desiredSize === "number" && carrier.writer.desiredSize <= 0;
  }

  function write(bytes, { isPriority = false } = {}) {
    if (!carrier) return false;
    const t = now();
    refillDatagramTokens(t);
    if (!isPriority && isFeedbackPacket(bytes)) {
      const underPressure = dgTokens < FEEDBACK_RESERVE_TOKENS || isCarrierBackpressured();
      if (underPressure && t - lastFeedbackSentAt < FEEDBACK_KEEPALIVE_MS) {
        return false;
      }
      lastFeedbackSentAt = t;
    }
    dgTokens = Math.max(0, dgTokens - 1);
    if (carrier.kind === "webrtc") {
      try {
        carrier.channel.send(bytes);
        return true;
      } catch (_error) {
        // A datagram that cannot be written is a lost datagram.
        return false;
      }
    }
    // A datagram that cannot be written is a lost datagram: the carrier's end is told by `closed`.
    if (!carrier.writer) return false;
    carrier.writer.write(bytes).catch(() => {});
    return true;
  }

  /// What a datagram or timer call gave: replies on the carrier, stream-fallback inputs and SILENT
  /// on the stream (strictly BEFORE video/sound callbacks that may synchronously seal new stream
  /// messages so Noise nonces match transmit order), frames and sound for the player, and when the
  /// tab wants its timer next.
  function flush(step, { preserveWake = false } = {}) {
    try {
      const deferredFeedback = [];
      for (let reply = step.nextReply(); reply !== undefined; reply = step.nextReply()) {
        if (isFeedbackPacket(reply)) {
          deferredFeedback.push(reply);
        } else {
          write(reply, { isPriority: true });
        }
      }
      for (let i = 0; i < deferredFeedback.length; i += 1) {
        write(deferredFeedback[i], { isPriority: false });
      }
      drainStreamInputs(step);
      const silent = step.stream();
      if (silent !== undefined && !isOver()) sendSilent(silent);
      for (let frame = step.nextFrame(); frame !== undefined && !isOver(); frame = step.nextFrame()) {
        try {
          video(frame);
        } finally {
          frame.free();
        }
      }
      for (let packet = step.nextSound(); packet !== undefined && !isOver(); packet = step.nextSound()) {
        try {
          sound(packet);
        } finally {
          packet.free();
        }
      }
      scheduleWake(step.wakeAt, { earlierOnly: preserveWake });
    } finally {
      step.free();
    }
  }

  function sendInput(call) {
    const owner = tab();
    if (!owner || isClosed || isOver()) return false;
    try {
      const step = call(owner, micros());
      if (step === undefined) return false;
      flush(step, { preserveWake: true });
      return true;
    } catch (error) {
      if (carrier) failed(carrier, error);
      else reportError(error);
      return false;
    }
  }

  function canSendInput() {
    return phase === "datagram" && !isClosed && !isOver() && carrier !== null && tab()?.canSendDatagramInput?.() === true;
  }

  function canSendMic() {
    return phase === "datagram" && !isClosed && !isOver() && carrier !== null && tab()?.canSendDatagramMic?.() === true;
  }

  function sendMicDatagram(bytes) {
    if (phase !== "datagram" || isClosed || isOver() || !carrier || !bytes || bytes.length === 0) return false;
    return write(bytes, { isPriority: true });
  }

  function sendPointerButtons(x, y, buttons) {
    return sendInput((owner, nowUs) => owner.datagramPointerButtons(x, y, buttons, nowUs));
  }

  function sendMotion(dx, dy, buttons) {
    return sendInput((owner, nowUs) => owner.datagramMotion(dx, dy, buttons, nowUs));
  }

  function sendWheel(dx, dy) {
    return sendInput((owner, nowUs) => owner.datagramWheel(dx, dy, nowUs));
  }

  function sendKey(code, down, repeat) {
    return sendInput((owner, nowUs) => owner.datagramKey(code, down, repeat, nowUs));
  }

  function sendReleaseKey() {
    return sendInput((owner, nowUs) => owner.datagramReleaseKey(nowUs));
  }

  function sendReleaseOrdinaryKey() {
    return sendInput((owner, nowUs) => owner.datagramReleaseOrdinaryKey(nowUs));
  }

  function clearWake() {
    clearTimeout(wakeTimer);
    wakeTimer = null;
    wakeScheduledAt = null;
    wakeTarget = null;
  }

  function scheduleWake(wakeAt, { earlierOnly = false } = {}) {
    if (wakeAt === undefined || !isAttempt() || isOver()) {
      if (!earlierOnly) clearWake();
      return;
    }
    if (earlierOnly && wakeTarget !== null && wakeAt >= wakeTarget) {
      return;
    }
    wakeTarget = wakeAt;
    if (wakeTimer !== null && wakeScheduledAt !== null && wakeScheduledAt <= wakeAt) {
      return;
    }
    clearTimeout(wakeTimer);
    wakeScheduledAt = wakeAt;
    wakeTimer = setTimeout(() => {
      wakeTimer = null;
      wakeScheduledAt = null;
      const owner = tab();
      if (!isAttempt() || isOver() || !owner) {
        wakeTarget = null;
        return;
      }
      if (wakeTarget !== null && wakeTarget > micros()) {
        scheduleWake(wakeTarget);
        return;
      }
      wakeTarget = null;
      guarded(() => flush(owner.datagramTimer(micros())));
    }, Math.max(0, wakeAt / 1000 - now()));
  }

  /// A call into the tab made outside the carrier's datagram handler: a throw falls back as one there does, and
  /// never reaches the session.
  function guarded(call) {
    try {
      call();
    } catch (error) {
      if (carrier) failed(carrier, error);
      else reportError(error);
    }
  }

  function answered() {
    clearWebRtcHelloRetry();
    phase = "probing";
  }

  function refused(reason) {
    const wasWebRtc = carrier?.kind === "webrtc" || lastEndedCarrierKind === "webrtc";
    phase = "stream";
    if (isFatalRefusal(reason)) {
      latchOff();
      onRouteChange();
      return;
    }
    if (wasWebRtc) {
      if (
        (reason === REFUSED_NO_LANE || reason === REFUSED_EARLY) &&
        carrier?.kind === "webrtc" &&
        carrier.channel?.readyState === "open" &&
        !isClosed &&
        !isOver() &&
        webrtcHelloRetries < MAX_WEBRTC_HELLO_RETRIES
      ) {
        const mine = carrier;
        webrtcHelloRetries += 1;
        clearWebRtcHelloRetry(false);
        webrtcHelloRetryTimer = setTimeout(() => {
          webrtcHelloRetryTimer = null;
          if (
            isClosed ||
            isOver() ||
            phase !== "stream" ||
            carrier !== mine ||
            mine.channel?.readyState !== "open"
          ) {
            return;
          }
          sendHello();
        }, WEBRTC_HELLO_RETRY_MS);
        return;
      }
      const hadActiveWebRtc = carrier?.kind === "webrtc";
      closeCarrier();
      lastEndedCarrierKind = null;
      isPreempting = false;
      if (hadActiveWebRtc) onWebRtcFailed(false);
      onRouteChange();
      consider();
      return;
    }
    if (isPreempting) {
      isPreempting = false;
      onRouteChange();
      consider();
      return;
    }
    if (reason === REFUSED_EARLY || reason === REFUSED_NO_LANE) {
      // Neither counts a fallback (§3.2); each waits at least RETRY_FIRST, and a refusal that the host's
      // lane is gone closes the carrier, so the next try asks again.
      if (reason === REFUSED_NO_LANE) closeCarrier();
      counts.nextTryAt = Math.max(counts.nextTryAt, now() + RETRY_FIRST_MS);
    } else {
      fallback();
    }
    consider();
  }

  /// The host's own SILENT for a key exchange that failed on the page's side: sent, and permanently
  /// latched off so neither timers nor reconnects retry after a failed key exchange.
  function keysFailed(bytes) {
    hasSilent = true;
    phase = "probing";
    send(bytes);
    latchOff();
    onRouteChange();
  }

  function switched() {
    phase = "datagram";
    leftStream();
    onRouteChange();
    // A SILENT sent in Probing that this SWITCH crossed: the page now waits for the host's SWITCH back, with the
    // stream's media deadline running as for a SILENT sent from Datagram (§3.5, §9.1).
    if (hasSilent) backOnStream();
    else armHealthyDecay();
    const owner = tab();
    // The SWITCH came by the stream, which has no clock: this call hands on the frames it released.
    if (owner) guarded(() => flush(owner.datagramTimer(micros())));
  }

  function ended(hasStreamFrame, reason = null) {
    const hadActiveWebRtc = carrier?.kind === "webrtc";
    const wasWebRtc = hadActiveWebRtc || lastEndedCarrierKind === "webrtc";
    const preempted = isPreempting;
    const fatal = isFatalFallback(reason);
    phase = "stream";
    clearWake();
    clearHealthyTimer();
    clearWebRtcHelloRetry();
    flushInputFallback();
    if (fatal) {
      latchOff();
    } else {
      isPreempting = false;
      lastEndedCarrierKind = null;
      if (wasWebRtc) {
        closeCarrier();
        if (hadActiveWebRtc) onWebRtcFailed(false);
      } else if (!preempted) {
        fallback();
      }
    }
    if (hasStreamFrame) backOnStream();
    onRouteChange();
    consider();
  }

  /// A decoder failure on datagram video goes to the tab as RECOVER reason 3; false where video is on the stream.
  /// A throw from the tab falls back (§9.3) and still answers true: the host's SWITCH back brings the key frame
  /// F' on the stream in the codec in use, so choosing it again there would only ask a second key frame across
  /// the switch.
  function decodeFailed(frame) {
    const owner = tab();
    if (phase !== "datagram" || isOver() || !owner) return false;
    guarded(() => flush(owner.datagramDecodeFailed(frame, micros())));
    return true;
  }

  /// Called when the tab becomes visible again: run any throttled datagram timer promptly so
  /// quiet/dead carriers fall back immediately rather than waiting on a throttled timer.
  function onVisible() {
    if (isClosed || isOver()) return;
    if (isAttempt() && wakeTimer !== null) {
      clearWake();
      const owner = tab();
      if (owner) guarded(() => flush(owner.datagramTimer(micros())));
      return;
    }
    if (phase === "stream" && retryTimer !== null && counts.nextTryAt <= now()) {
      clearTimeout(retryTimer);
      retryTimer = null;
      consider();
    }
  }

  /// Called when the browser reports network connectivity returned: resets transient backoff
  /// (never clearing a permanent security/protocol `isOff` latch) and retries promptly.
  function onOnline() {
    if (isClosed || isOver() || !resetDatagramBackoff(counts)) return;
    clearTimeout(retryTimer);
    retryTimer = null;
    consider();
  }

  function close() {
    isClosed = true;
    pendingWebRtcChannel = null;
    clearWake();
    clearHealthyTimer();
    for (const timer of [askTimer, openTimer, retryTimer]) clearTimeout(timer);
    askTimer = null;
    openTimer = null;
    retryTimer = null;
    closeCarrier();
  }

  function stats() {
    if (carrier?.kind === "wt" && phase !== "opening") {
      pollWtStats(carrier);
    }
    return {
      phase,
      carrier: carrier?.kind ?? "none",
      datagramSize,
      fallbacks: counts.fallbacks,
      isOff: Boolean(counts.isOff),
      wtRttMs,
      wtMinRttMs,
      wtJitterMs,
    };
  }

  return {
    isOnDatagrams: () => phase === "datagram",
    isDirectP2p,
    canSendInput,
    canSendMic,
    sendMicDatagram,
    sendPointerButtons,
    sendMotion,
    sendWheel,
    sendKey,
    sendReleaseKey,
    sendReleaseOrdinaryKey,
    stats,
    attachWebRtcChannel,
    detachWebRtcChannel,
    consider,
    onVisible,
    onOnline,
    text,
    answered,
    refused,
    keysFailed,
    switched,
    ended,
    decodeFailed,
    close,
  };
}
