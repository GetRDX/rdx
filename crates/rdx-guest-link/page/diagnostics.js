// Privacy-safe browser diagnostics ring buffer and allowlist-only snapshot exporter.
//
// Strict privacy invariant (allowlist, never blocklist): every field stored in the ring buffers
// or formatted by `formatExport()` is strictly validated as a finite number or a member of a
// static enum table. IP addresses, ports, URLs, hostnames, emails, host UUIDs, link IDs,
// secrets, tokens, SDP blobs, ICE candidate strings, raw error messages, and user-agent strings
// can never enter the buffers or appear in the exported text.

export const MAX_SAMPLES = 120;
export const MAX_EVENTS = 80;
export const CSV_HEADER =
  "t,path,fps,rx_kbps,dec_ms,res,tgt_kbps,tgt_fps,meas_kbps,cap_kbps,rtt,min_rtt,jit,q_ms,loss_ev,fec_fr,sh_loss_pm,fec_pm,enc_ms,why";

const VERSION_RE = /^[0-9]+\.[0-9]+\.[0-9]+(?:-[A-Za-z0-9.]+)?$/;
const MODES = new Set(["web_connect", "guest_link"]);
const CODECS = new Set(["H.264", "HEVC", "HEVC 4:4:4", "AV1", "JPEG"]);
const CODEC_BY_ID = { 0: "JPEG", 1: "H.264", 2: "HEVC", 3: "AV1", 5: "HEVC 4:4:4" };
const LANE_KINDS = new Set(["none", "wt", "udp", "webrtc"]);
const LANE_PHASES = new Set(["stream", "asking", "opening", "hello", "probing", "datagram"]);
const CARRIERS = new Set(["webrtc", "wt", "none"]);
const ICE_TYPES = new Set(["host", "srflx", "prflx", "relay", "unknown"]);
const PROTOCOLS = new Set(["udp", "tcp", "unknown"]);
const P2P_ROUTES = new Set(["relayed", "connecting", "direct"]);
const ROUTES = new Set(["proxied", "unproxied"]);
const PATH_CODES = new Set(["p2p", "wt", "direct_tcp", "tcp"]);
const FILTERS = new Set(["auto", "bilinear", "sharp"]);
const VISIBILITIES = new Set(["visible", "hidden"]);
const BOTTLENECKS = new Set([
  "none",
  "queue",
  "loss",
  "window",
  "outbox",
  "bytes",
  "most",
  "stalled",
  "dg_held",
  "encoder",
  "carry_cap",
  "ceiling",
  "user_cap",
  "startup",
]);
const CUT_REASONS = new Set([
  "none",
  "queue",
  "loss",
  "stall",
  "oversized",
  "carry_cap",
  "startup",
  "cap",
]);
const BOTTLENECK_SUFFIX = {
  queue: "queue",
  loss: "loss",
  window: "window",
  outbox: "outbox",
  bytes: "queue",
  most: "frames",
  stalled: "stall",
  dg_held: "held",
  encoder: "encoder",
  carry_cap: "cap",
  ceiling: "cap",
  user_cap: "cap",
  startup: "startup",
};
const EVENT_KINDS = new Set([
  "session_start",
  "reconnect",
  "admitted",
  "transport_closed",
  "disconnect",
  "p2p_state",
  "carrier_switch",
  "lane_refused",
  "lane_ended",
  "dg_carrier_open",
  "dg_fallback",
  "dg_off",
  "codec_change",
  "quality_change",
  "quality_state",
  "bottleneck_change",
  "cut_reason",
  "decoder_flush",
  "decoder_recover",
  "visibility",
  "diagnostics_enabled",
]);

function finiteNonNeg(value) {
  return typeof value === "number" && Number.isFinite(value) && value >= 0 ? value : null;
}

function nonNegInt(value) {
  const n = finiteNonNeg(value);
  return n === null ? null : Math.round(n);
}

function posInt(value) {
  const n = nonNegInt(value);
  return n !== null && n > 0 ? n : null;
}

function allowEnum(set, value, fallback) {
  return typeof value === "string" && set.has(value) ? value : fallback;
}

function allowVersion(value) {
  return typeof value === "string" && VERSION_RE.test(value) ? value : "unknown";
}

function sanitizeCodec(value) {
  if (typeof value === "number" && Object.hasOwn(CODEC_BY_ID, value)) {
    return CODEC_BY_ID[value];
  }
  return allowEnum(CODECS, value, "none");
}

function sanitizePaceStats(raw) {
  if (!raw || typeof raw !== "object") return null;
  return {
    onDatagrams: Boolean(raw.onDatagrams),
    stalled: Boolean(raw.stalled),
    dgHeld: Boolean(raw.dgHeld),
    proxied: Boolean(raw.proxied),
    laneKind: allowEnum(LANE_KINDS, raw.laneKind, "none"),
    bottleneck: allowEnum(BOTTLENECKS, raw.bottleneck, "none"),
    lastCutReason: allowEnum(CUT_REASONS, raw.lastCutReason, "none"),
    maxQp: nonNegInt(raw.maxQp) ?? 0,
    targetKbps: nonNegInt(raw.targetKbps) ?? 0,
    measuredKbps: nonNegInt(raw.measuredKbps) ?? 0,
    carryCapKbps: nonNegInt(raw.carryCapKbps) ?? 0,
    ceilingKbps: nonNegInt(raw.ceilingKbps) ?? 0,
    rttMs: nonNegInt(raw.rttMs) ?? 0,
    minRttMs: nonNegInt(raw.minRttMs) ?? 0,
    jitterMs: nonNegInt(raw.jitterMs) ?? 0,
    queueMs: nonNegInt(raw.queueMs) ?? 0,
    fecOverheadPermille: nonNegInt(raw.fecOverheadPermille) ?? 0,
    encodeMs: nonNegInt(raw.encodeMs) ?? 0,
    sizerCapPermille: nonNegInt(raw.sizerCapPermille) ?? 0,
    targetFps: nonNegInt(raw.targetFps) ?? 0,
    inFlight: nonNegInt(raw.inFlight) ?? 0,
    cuts: nonNegInt(raw.cuts) ?? 0,
    lossCuts: nonNegInt(raw.lossCuts) ?? 0,
    stallCuts: nonNegInt(raw.stallCuts) ?? 0,
    raises: nonNegInt(raw.raises) ?? 0,
  };
}

function sanitizeP2pStats(raw) {
  if (!raw || typeof raw !== "object") return null;
  return {
    rttMs: finiteNonNeg(raw.rttMs),
    localType: allowEnum(ICE_TYPES, raw.localType, "unknown"),
    remoteType: allowEnum(ICE_TYPES, raw.remoteType, "unknown"),
    protocol: allowEnum(PROTOCOLS, raw.protocol, "unknown"),
    bytesSent: nonNegInt(raw.bytesSent),
    bytesReceived: nonNegInt(raw.bytesReceived),
    packetsSent: nonNegInt(raw.packetsSent),
    packetsReceived: nonNegInt(raw.packetsReceived),
    packetsLost: nonNegInt(raw.packetsLost),
    dcBufferedBytes: nonNegInt(raw.dcBufferedBytes),
  };
}

function sanitizeLaneStats(raw) {
  if (!raw || typeof raw !== "object") return null;
  return {
    phase: allowEnum(LANE_PHASES, raw.phase, "stream"),
    carrier: allowEnum(CARRIERS, raw.carrier, "none"),
    datagramSize: posInt(raw.datagramSize),
    fallbacks: nonNegInt(raw.fallbacks) ?? 0,
    isOff: Boolean(raw.isOff),
    wtRttMs: finiteNonNeg(raw.wtRttMs),
    wtMinRttMs: finiteNonNeg(raw.wtMinRttMs),
    wtJitterMs: finiteNonNeg(raw.wtJitterMs),
  };
}

function sanitizeDatagramStats(raw) {
  if (!raw || typeof raw !== "object") return null;
  return {
    framesComplete: nonNegInt(raw.framesComplete) ?? 0,
    framesRecovered: nonNegInt(raw.framesRecovered) ?? 0,
    lossEvents: nonNegInt(raw.lossEvents) ?? 0,
    recoversSent: nonNegInt(raw.recoversSent) ?? 0,
    shardsReceived: nonNegInt(raw.shardsReceived) ?? 0,
    shardsExpected: nonNegInt(raw.shardsExpected) ?? 0,
    jitterUs: nonNegInt(raw.jitterUs) ?? 0,
    reorderGraceUs: nonNegInt(raw.reorderGraceUs) ?? 0,
    srttUs: nonNegInt(raw.srttUs) ?? 0,
    datagramSize: posInt(raw.datagramSize),
  };
}

function sanitizeVideoStats(raw) {
  if (!raw || typeof raw !== "object") return null;
  return {
    decodeQueueSize: nonNegInt(raw.decodeQueueSize) ?? 0,
    held: nonNegInt(raw.held) ?? 0,
    heldAgeMs: finiteNonNeg(raw.heldAgeMs) ?? 0,
    presentWaitMs: finiteNonNeg(raw.presentWaitMs) ?? 0,
    presentDrops: nonNegInt(raw.presentDrops) ?? 0,
    queueFlushes: nonNegInt(raw.queueFlushes) ?? 0,
    keyFlushes: nonNegInt(raw.keyFlushes) ?? 0,
    recovers: nonNegInt(raw.recovers) ?? 0,
    jitterMs: finiteNonNeg(raw.jitterMs) ?? 0,
  };
}

function sanitizeFrameStats(raw) {
  if (!raw || typeof raw !== "object") return null;
  return {
    fps: finiteNonNeg(raw.framesPerSecond),
    mbps: finiteNonNeg(raw.megabitsPerSecond),
    decodeMs: finiteNonNeg(raw.decodeMs),
    width: posInt(raw.width),
    height: posInt(raw.height),
    codec: sanitizeCodec(raw.codec),
  };
}

function sanitizeQualityRequested(raw) {
  if (!raw || typeof raw !== "object") return null;
  return {
    manual: Boolean(raw.manual),
    priority: nonNegInt(raw.priority) ?? 0,
    scalePermille: nonNegInt(raw.scale_permille) ?? 1000,
    maxFps: nonNegInt(raw.max_fps) ?? 0,
    maxBitrateKbps: nonNegInt(raw.max_bitrate_kbps) ?? 0,
    reduceAudio: Boolean(raw.reduce_audio),
  };
}

function sanitizeQualityEffective(raw) {
  if (!raw || typeof raw !== "object") return null;
  return {
    nativeWidth: posInt(raw.native_width),
    nativeHeight: posInt(raw.native_height),
    width: posInt(raw.width),
    height: posInt(raw.height),
    fps: nonNegInt(raw.fps),
    bitrateKbps: nonNegInt(raw.bitrate_kbps),
    audio: nonNegInt(raw.audio),
  };
}

function sanitizeDisplay(raw) {
  if (!raw || typeof raw !== "object") return null;
  return {
    width: posInt(raw.width),
    height: posInt(raw.height),
    dpr: finiteNonNeg(raw.dpr),
    rateHz: posInt(raw.rateHz),
    pictureWidth: posInt(raw.pictureWidth),
    pictureHeight: posInt(raw.pictureHeight),
  };
}

function sanitizeTelemetry(raw) {
  if (!raw || typeof raw !== "object") return {};
  return {
    frameStats: sanitizeFrameStats(raw.frameStats),
    laneStats: sanitizeLaneStats(raw.laneStats),
    p2pStats: sanitizeP2pStats(raw.p2pStats),
    dgStats: sanitizeDatagramStats(raw.dgStats),
    videoStats: sanitizeVideoStats(raw.videoStats),
    paceStats: sanitizePaceStats(raw.paceStats),
    qualityRequested: sanitizeQualityRequested(raw.qualityRequested),
    qualityEffective: sanitizeQualityEffective(raw.qualityEffective),
    filter: allowEnum(FILTERS, raw.filter, "auto"),
    route: allowEnum(ROUTES, raw.route, "proxied"),
    isHandoutMode: Boolean(raw.isHandoutMode),
    handshakeRttMs: finiteNonNeg(raw.handshakeRttMs),
    wsBufferedBytes: nonNegInt(raw.wsBufferedBytes),
    visibility: allowEnum(VISIBILITIES, raw.visibility, "visible"),
    display: sanitizeDisplay(raw.display),
    h264Hardware: typeof raw.h264Hardware === "boolean" ? raw.h264Hardware : null,
  };
}

function resolvePath(t) {
  const lane = t.laneStats;
  const p2p = t.p2pStats;
  if (lane?.phase === "datagram" && lane.carrier === "webrtc") {
    const localKnown = p2p?.localType && p2p.localType !== "unknown" ? p2p.localType : null;
    const remoteKnown = p2p?.remoteType && p2p.remoteType !== "unknown" ? p2p.remoteType : null;
    const ice = localKnown ?? remoteKnown;
    const icePair = localKnown || remoteKnown ? `${p2p.localType}/${p2p.remoteType}` : null;
    const proto = p2p?.protocol && p2p.protocol !== "unknown" ? p2p.protocol : null;
    const exportParts = [icePair, proto].filter(Boolean).join(" · ");
    return {
      code: "p2p",
      onDatagrams: true,
      label: ice ? `Direct (P2P · ${ice})` : "Direct (P2P)",
      exportLabel: exportParts ? `Direct (P2P · ${exportParts})` : "Direct (P2P)",
    };
  }
  if (lane?.phase === "datagram" && lane.carrier === "wt") {
    return {
      code: "wt",
      onDatagrams: true,
      label: "WebTransport",
      exportLabel: "WebTransport",
    };
  }
  if (t.isHandoutMode && t.route === "unproxied") {
    return {
      code: "direct_tcp",
      onDatagrams: false,
      label: "Direct relay",
      exportLabel: "Direct relay",
    };
  }
  return {
    code: "tcp",
    onDatagrams: false,
    label: "Relayed (TCP)",
    exportLabel: "Relayed (TCP)",
  };
}

function resolveTiming(t, onDatagrams) {
  const pace = t.paceStats;
  const p2p = t.p2pStats;
  const lane = t.laneStats;
  const dg = t.dgStats;
  let rttMs = null;
  if (pace && pace.rttMs > 0) rttMs = pace.rttMs;
  else if (p2p?.rttMs != null && p2p.rttMs > 0) rttMs = p2p.rttMs;
  else if (lane?.wtRttMs != null && lane.wtRttMs > 0) rttMs = lane.wtRttMs;
  else if (t.handshakeRttMs != null && t.handshakeRttMs > 0) rttMs = t.handshakeRttMs;

  let minRttMs = null;
  if (pace && pace.minRttMs > 0) minRttMs = pace.minRttMs;
  else if (lane?.wtMinRttMs != null && lane.wtMinRttMs > 0) minRttMs = lane.wtMinRttMs;

  let jitterMs = null;
  if (pace && (pace.rttMs > 0 || pace.jitterMs > 0)) jitterMs = pace.jitterMs;
  else if (onDatagrams && dg) jitterMs = dg.jitterUs / 1000;
  else if (lane?.wtJitterMs != null) jitterMs = lane.wtJitterMs;

  return { rttMs, minRttMs, jitterMs };
}

function resolveTarget(t) {
  const pace = t.paceStats;
  const eff = t.qualityEffective;
  const targetKbps = pace && pace.targetKbps > 0 ? pace.targetKbps : eff?.bitrateKbps > 0 ? eff.bitrateKbps : null;
  const targetFps = pace && pace.targetFps > 0 ? pace.targetFps : eff?.fps > 0 ? eff.fps : null;
  const why = pace
    ? pace.bottleneck !== "none"
      ? pace.bottleneck
      : pace.stalled
        ? "stalled"
        : pace.dgHeld
          ? "dg_held"
          : "none"
    : null;
  return { targetKbps, targetFps, why };
}

function formatEventDetail(kind, detail) {
  if (!detail || typeof detail !== "object") return "";
  switch (kind) {
    case "session_start":
    case "reconnect":
      return `route=${allowEnum(ROUTES, detail.route, "proxied")}`;
    case "admitted":
      return `input=${detail.input ? "yes" : "no"}`;
    case "transport_closed": {
      const code = nonNegInt(detail.code);
      return code !== null ? `code=${code}` : "";
    }
    case "p2p_state": {
      const parts = [`route=${allowEnum(P2P_ROUTES, detail.routeState, "relayed")}`];
      if (detail.attemptFailed) parts.push("failed=1");
      if (detail.hostAllows === false) parts.push("host_off=1");
      return parts.join(" ");
    }
    case "carrier_switch": {
      const parts = [`path=${allowEnum(PATH_CODES, detail.path, "tcp")}`];
      const local = allowEnum(ICE_TYPES, detail.localType, null);
      const remote = allowEnum(ICE_TYPES, detail.remoteType, null);
      if (local && remote && (local !== "unknown" || remote !== "unknown")) {
        parts.push(`ice=${local}/${remote}`);
      }
      return parts.join(" ");
    }
    case "lane_refused":
    case "lane_ended": {
      const reason = nonNegInt(detail.reason);
      return reason !== null ? `reason=${reason}` : "";
    }
    case "dg_carrier_open":
      return `carrier=${allowEnum(CARRIERS, detail.carrier, "none")}`;
    case "dg_fallback":
    case "dg_off": {
      const fallbacks = nonNegInt(detail.fallbacks);
      return fallbacks !== null ? `fallbacks=${fallbacks}` : "";
    }
    case "codec_change":
      return `codec=${sanitizeCodec(detail.codec)}`;
    case "quality_change": {
      const mode = detail.manual ? "manual" : "auto";
      const scale = nonNegInt(detail.scale_permille) ?? 1000;
      const fps = nonNegInt(detail.max_fps) ?? 0;
      const kbps = nonNegInt(detail.max_bitrate_kbps) ?? 0;
      return `mode=${mode} scale=${scale} fps=${fps} kbps=${kbps}`;
    }
    case "quality_state": {
      const w = posInt(detail.width) ?? 0;
      const h = posInt(detail.height) ?? 0;
      const fps = nonNegInt(detail.fps) ?? 0;
      const kbps = nonNegInt(detail.bitrate_kbps) ?? 0;
      return `${w}x${h}@${fps} ${kbps}kbps`;
    }
    case "bottleneck_change": {
      const why = allowEnum(BOTTLENECKS, detail.bottleneck, "none");
      const tgt = nonNegInt(detail.targetKbps);
      return tgt !== null ? `why=${why} tgt=${tgt}kbps` : `why=${why}`;
    }
    case "cut_reason": {
      const cut = allowEnum(CUT_REASONS, detail.lastCutReason, "none");
      const why = allowEnum(BOTTLENECKS, detail.bottleneck, "none");
      const tgt = nonNegInt(detail.targetKbps);
      return tgt !== null ? `cut=${cut} why=${why} tgt=${tgt}kbps` : `cut=${cut} why=${why}`;
    }
    case "decoder_flush": {
      const kindName = detail.kind === "key" ? "key" : "queue";
      const count = nonNegInt(detail.count) ?? 0;
      return `kind=${kindName} count=${count}`;
    }
    case "decoder_recover": {
      const count = nonNegInt(detail.count) ?? 0;
      return `count=${count}`;
    }
    case "visibility":
      return `state=${allowEnum(VISIBILITIES, detail.visibility, "visible")}`;
    default:
      return "";
  }
}

function csvVal(value) {
  return value === null || value === undefined ? "-" : String(value);
}

function csvFixed(value, digits) {
  return value === null || value === undefined ? "-" : value.toFixed(digits);
}

function deltaCounter(current, previous) {
  if (current === null || current === undefined) return 0;
  if (previous === null || previous === undefined || current < previous) return current;
  return current - previous;
}

function createRing(capacity) {
  const slots = new Array(capacity);
  let start = 0;
  let count = 0;
  let dropped = 0;
  return {
    push(item) {
      if (count < capacity) {
        slots[(start + count) % capacity] = item;
        count += 1;
      } else {
        slots[start] = item;
        start = (start + 1) % capacity;
        dropped += 1;
      }
    },
    items() {
      const out = new Array(count);
      for (let i = 0; i < count; i += 1) {
        out[i] = slots[(start + i) % capacity];
      }
      return out;
    },
    size: () => count,
    dropped: () => dropped,
  };
}

function formatDims(t) {
  if (t.frameStats?.width && t.frameStats?.height) {
    return `${t.frameStats.width}x${t.frameStats.height}`;
  }
  if (t.display?.pictureWidth && t.display?.pictureHeight) {
    return `${t.display.pictureWidth}x${t.display.pictureHeight}`;
  }
  return null;
}

/// Formats the `.stats` popover's extra high-signal rows from live session telemetry.
export function formatPopoverSummary(rawTelemetry) {
  const t = sanitizeTelemetry(rawTelemetry);
  const path = resolvePath(t);
  const { rttMs, jitterMs } = resolveTiming(t, path.onDatagrams);
  const { targetKbps, targetFps, why } = resolveTarget(t);

  let rttText = null;
  if (rttMs !== null) {
    rttText = jitterMs !== null ? `${Math.round(rttMs)} ms · ${Math.round(jitterMs)} ms jitter` : `${Math.round(rttMs)} ms`;
  }

  let hostTargetText = null;
  const targetParts = [];
  if (targetKbps !== null) targetParts.push(`${(targetKbps / 1000).toFixed(1)} Mbps`);
  if (targetFps !== null) targetParts.push(`${targetFps} fps`);
  if (targetParts.length > 0) {
    const suffix = why && why !== "none" ? BOTTLENECK_SUFFIX[why] : null;
    if (suffix) targetParts.push(suffix);
    hostTargetText = targetParts.join(" · ");
  }

  let lossText = null;
  if (path.onDatagrams && t.dgStats) {
    const { lossEvents, framesRecovered, recoversSent } = t.dgStats;
    const lossParts = [`${lossEvents} lost`];
    if (framesRecovered > 0 || recoversSent === 0) lossParts.push(`${framesRecovered} FEC`);
    if (recoversSent > 0) lossParts.push(`${recoversSent} recover`);
    lossText = lossParts.join(" · ");
  }

  return {
    pathLabel: path.label,
    rttText,
    hostTargetText,
    onDatagrams: path.onDatagrams,
    lossText,
  };
}

/// Creates a bounded, privacy-safe diagnostics collector for one browser tab.
export function createDiagnostics({ now = () => performance.now(), mode = "guest_link", version = null } = {}) {
  const startedAt = now();
  const safeMode = allowEnum(MODES, mode, "guest_link");
  let buildVersion = allowVersion(version);

  const samples = createRing(MAX_SAMPLES);
  const events = createRing(MAX_EVENTS);

  let latestTelemetry = sanitizeTelemetry({});
  let latestPace = null;
  let prevDg = null;
  let prevVideo = { queueFlushes: 0, keyFlushes: 0, recovers: 0 };
  let lastBottleneck = null;
  let lastCutReason = null;
  let lastCutTotal = 0;

  function elapsedMs() {
    const delta = now() - startedAt;
    return Number.isFinite(delta) && delta > 0 ? delta : 0;
  }

  function recordEvent(kind, detail = null) {
    if (typeof kind !== "string" || !EVENT_KINDS.has(kind)) return;
    const text = formatEventDetail(kind, detail);
    events.push({ atMs: elapsedMs(), kind, text });
  }

  function setBuildVersion(value) {
    buildVersion = allowVersion(value);
  }

  function onSessionStart({ replacement = false, route = "proxied" } = {}) {
    prevDg = null;
    prevVideo = { queueFlushes: 0, keyFlushes: 0, recovers: 0 };
    latestPace = null;
    lastBottleneck = null;
    lastCutReason = null;
    lastCutTotal = 0;
    recordEvent(replacement ? "reconnect" : "session_start", { route });
  }

  function updatePaceStats(raw) {
    const clean = sanitizePaceStats(raw);
    if (!clean) return null;
    latestPace = clean;
    if (clean.bottleneck !== (lastBottleneck ?? "none")) {
      recordEvent("bottleneck_change", {
        bottleneck: clean.bottleneck,
        targetKbps: clean.targetKbps,
      });
    }
    lastBottleneck = clean.bottleneck;

    const cutTotal = clean.cuts + clean.lossCuts + clean.stallCuts;
    if (
      clean.lastCutReason !== "none" &&
      (clean.lastCutReason !== lastCutReason || cutTotal > lastCutTotal)
    ) {
      recordEvent("cut_reason", {
        lastCutReason: clean.lastCutReason,
        bottleneck: clean.bottleneck,
        targetKbps: clean.targetKbps,
      });
    }
    lastCutReason = clean.lastCutReason;
    lastCutTotal = cutTotal;
    return clean;
  }

  function mergeTelemetry(raw) {
    return sanitizeTelemetry({
      ...raw,
      paceStats: raw?.paceStats ?? latestPace,
    });
  }

  function sample(rawTelemetry) {
    const t = mergeTelemetry(rawTelemetry);
    latestTelemetry = t;
    const path = resolvePath(t);
    const { rttMs, minRttMs, jitterMs } = resolveTiming(t, path.onDatagrams);
    const { targetKbps, targetFps, why } = resolveTarget(t);
    const pace = t.paceStats;
    const dg = t.dgStats;
    const vid = t.videoStats;

    let lossEv = null;
    let fecFr = null;
    let shLossPm = null;
    if (path.onDatagrams && dg) {
      lossEv = deltaCounter(dg.lossEvents, prevDg?.lossEvents);
      fecFr = deltaCounter(dg.framesRecovered, prevDg?.framesRecovered);
      const dExp = deltaCounter(dg.shardsExpected, prevDg?.shardsExpected);
      const dRx = deltaCounter(dg.shardsReceived, prevDg?.shardsReceived);
      shLossPm = dExp > 0 ? Math.round((Math.max(0, dExp - dRx) * 1000) / dExp) : 0;
    }
    if (dg) prevDg = dg;

    if (vid) {
      const dQueue = deltaCounter(vid.queueFlushes, prevVideo.queueFlushes);
      const dKey = deltaCounter(vid.keyFlushes, prevVideo.keyFlushes);
      const dRec = deltaCounter(vid.recovers, prevVideo.recovers);
      if (dQueue > 0) recordEvent("decoder_flush", { kind: "queue", count: vid.queueFlushes });
      if (dKey > 0) recordEvent("decoder_flush", { kind: "key", count: vid.keyFlushes });
      if (dRec > dQueue) recordEvent("decoder_recover", { count: vid.recovers });
      prevVideo = vid;
    }

    const res = formatDims(t);

    const capKbps = pace
      ? pace.carryCapKbps > 0
        ? pace.carryCapKbps
        : pace.ceilingKbps > 0
          ? pace.ceilingKbps
          : null
      : null;

    const row = {
      t: Math.floor(elapsedMs() / 1000),
      path: path.code,
      fps: t.frameStats?.fps ?? null,
      rxKbps: t.frameStats?.mbps != null ? Math.round(t.frameStats.mbps * 1000) : null,
      decMs: t.frameStats?.decodeMs ?? null,
      res,
      tgtKbps: targetKbps,
      tgtFps: targetFps,
      measKbps: pace ? pace.measuredKbps : null,
      capKbps,
      rtt: rttMs !== null ? Math.round(rttMs) : null,
      minRtt: minRttMs !== null ? Math.round(minRttMs) : null,
      jit: jitterMs !== null ? Math.round(jitterMs) : null,
      qMs: pace ? pace.queueMs : null,
      lossEv,
      fecFr,
      shLossPm,
      fecPm: pace && (pace.onDatagrams || pace.fecOverheadPermille > 0) ? pace.fecOverheadPermille : null,
      encMs: pace ? pace.encodeMs : null,
      why,
    };
    samples.push(row);
    return row;
  }

  function formatExport(liveTelemetry = null) {
    const t = liveTelemetry ? mergeTelemetry(liveTelemetry) : latestTelemetry;
    const path = resolvePath(t);
    const frame = t.frameStats;
    const disp = t.display;
    const eff = t.qualityEffective;
    const req = t.qualityRequested;
    const lane = t.laneStats;
    const p2p = t.p2pStats;
    const dg = t.dgStats;
    const pace = t.paceStats;
    const vid = t.videoStats;

    const lines = ["RDX Web Diagnostics"];
    lines.push(`version: ${buildVersion} (${safeMode})`);

    const codecName = frame?.codec && frame.codec !== "none" ? frame.codec : "none";
    const hwNote =
      codecName === "H.264" && t.h264Hardware !== null ? (t.h264Hardware ? " (hw)" : " (sw)") : "";
    lines.push(`codec: ${codecName}${hwNote}`);

    const videoDims = formatDims(t) ?? "-";
    const dimNotes = [];
    if (eff?.nativeWidth && eff?.nativeHeight) dimNotes.push(`native ${eff.nativeWidth}x${eff.nativeHeight}`);
    if (disp?.width && disp?.height) {
      const ratePart = disp.rateHz ? `@${disp.rateHz}Hz` : "";
      const dprPart = disp.dpr != null ? ` dpr=${disp.dpr.toFixed(1)}` : "";
      dimNotes.push(`display ${disp.width}x${disp.height}${ratePart}${dprPart}`);
    }
    lines.push(dimNotes.length > 0 ? `video: ${videoDims} (${dimNotes.join(", ")})` : `video: ${videoDims}`);

    lines.push(`path: ${path.exportLabel}`);

    if (lane) {
      const mtu = dg?.datagramSize ?? lane.datagramSize;
      const dgParts = [
        `phase=${lane.phase}`,
        `carrier=${lane.carrier}`,
        `mtu=${mtu ?? "-"}`,
        `fallbacks=${lane.fallbacks}`,
        `off=${lane.isOff}`,
      ];
      if (lane.wtRttMs != null) dgParts.push(`wt_rtt_ms=${lane.wtRttMs.toFixed(1)}`);
      if (lane.wtMinRttMs != null) dgParts.push(`wt_min_rtt_ms=${lane.wtMinRttMs.toFixed(1)}`);
      if (lane.wtJitterMs != null) dgParts.push(`wt_jit_ms=${lane.wtJitterMs.toFixed(1)}`);
      lines.push(`datagram: ${dgParts.join(" ")}`);
    }

    if (req) {
      const scalePct = Math.round(req.scalePermille / 10);
      lines.push(
        `quality: mode=${req.manual ? "manual" : "auto"} priority=${req.priority} scale=${scalePct}% max_fps=${req.maxFps} max_kbps=${req.maxBitrateKbps} filter=${t.filter}`,
      );
    }

    if (pace) {
      lines.push(
        `host_pace: target=${pace.targetKbps}kbps@${pace.targetFps}fps measured=${pace.measuredKbps}kbps carry_cap=${pace.carryCapKbps}kbps ceiling=${pace.ceilingKbps}kbps bottleneck=${pace.bottleneck} last_cut=${pace.lastCutReason} max_qp=${pace.maxQp} in_flight=${pace.inFlight} sizer_cap=${pace.sizerCapPermille}pm cuts=${pace.cuts} loss_cuts=${pace.lossCuts} stall_cuts=${pace.stallCuts} raises=${pace.raises}`,
      );
    } else if (eff) {
      lines.push(
        `host_quality: ${eff.width ?? 0}x${eff.height ?? 0}@${eff.fps ?? 0}fps target=${eff.bitrateKbps ?? 0}kbps`,
      );
    }

    if (dg) {
      lines.push(
        `datagram_totals: frames_complete=${dg.framesComplete} frames_recovered=${dg.framesRecovered} loss_events=${dg.lossEvents} recovers_sent=${dg.recoversSent} shards_rx=${dg.shardsReceived} shards_exp=${dg.shardsExpected} dg_jit_ms=${(dg.jitterUs / 1000).toFixed(1)} dg_grace_ms=${(dg.reorderGraceUs / 1000).toFixed(1)} dg_srtt_ms=${(dg.srttUs / 1000).toFixed(1)}`,
      );
    }

    if (p2p) {
      lines.push(
        `p2p_totals: ice=${p2p.localType}/${p2p.remoteType} proto=${p2p.protocol} rtt_ms=${csvFixed(p2p.rttMs, 1)} tx_bytes=${csvVal(p2p.bytesSent)} rx_bytes=${csvVal(p2p.bytesReceived)} tx_pkts=${csvVal(p2p.packetsSent)} rx_pkts=${csvVal(p2p.packetsReceived)} pkts_lost=${csvVal(p2p.packetsLost)} dc_buf=${csvVal(p2p.dcBufferedBytes)}`,
      );
    }

    if (vid || t.wsBufferedBytes !== null) {
      const vParts = [];
      if (vid) {
        vParts.push(
          `dec_q=${vid.decodeQueueSize}`,
          `present_drops=${vid.presentDrops}`,
          `queue_flushes=${vid.queueFlushes}`,
          `key_flushes=${vid.keyFlushes}`,
          `recovers=${vid.recovers}`,
          `present_jit_ms=${vid.jitterMs.toFixed(1)}`,
          `held=${vid.held}`,
          `held_age_ms=${vid.heldAgeMs.toFixed(1)}`,
          `present_wait_ms=${vid.presentWaitMs.toFixed(1)}`,
        );
      }
      if (t.wsBufferedBytes !== null) vParts.push(`ws_buf=${t.wsBufferedBytes}`);
      vParts.push(`vis=${t.visibility}`);
      lines.push(`video_totals: ${vParts.join(" ")}`);
    }

    lines.push("events:");
    if (events.dropped() > 0) {
      lines.push(`  (${events.dropped()} earlier)`);
    }
    for (const item of events.items()) {
      const sec = (item.atMs / 1000).toFixed(1);
      lines.push(item.text ? `  +${sec}s ${item.kind} ${item.text}` : `  +${sec}s ${item.kind}`);
    }

    lines.push(samples.dropped() > 0 ? `samples (${samples.dropped()} earlier):` : "samples:");
    lines.push(CSV_HEADER);
    for (const row of samples.items()) {
      lines.push(
        [
          row.t,
          row.path,
          csvFixed(row.fps, 1),
          csvVal(row.rxKbps),
          csvFixed(row.decMs, 1),
          csvVal(row.res),
          csvVal(row.tgtKbps),
          csvVal(row.tgtFps),
          csvVal(row.measKbps),
          csvVal(row.capKbps),
          csvVal(row.rtt),
          csvVal(row.minRtt),
          csvVal(row.jit),
          csvVal(row.qMs),
          csvVal(row.lossEv),
          csvVal(row.fecFr),
          csvVal(row.shLossPm),
          csvVal(row.fecPm),
          csvVal(row.encMs),
          csvVal(row.why),
        ].join(","),
      );
    }
    return `${lines.join("\n")}\n`;
  }

  return {
    setBuildVersion,
    onSessionStart,
    recordEvent,
    updatePaceStats,
    sample,
    popoverSummary: formatPopoverSummary,
    formatExport,
  };
}
