import init, { GuestTab, QualityPreset, WebKey, WebPassword, StepKind, buildVersion, connectingSentence, maxMotion, maxWheel, micHostDriverMissingOn, micStateNote, micWords, pickCodec, qualityDefaults, qualityPreset, qualityWords, reconnectingSentence } from "./pkg/rdx_guest_page.js";
import { createChrome } from "./chrome.js";
import { createMic, MIC_HOST_ACTIVE } from "./mic.js";
import {
  chooseHowToOpen,
  DIRECT_INDICATOR,
  FALLBACK_NOTICE,
  PROTECTED_LABEL,
  PROXIED,
  UNPROXIED,
  UNPROXIED_LABEL,
  warnOfDirectRoute,
  watchLeaving,
} from "./chooser.js";
import { createDatagramCounts, createLane, resetDatagramBackoff } from "./datagram.js";
import { createDiagnostics } from "./diagnostics.js";
import {
  createP2pController,
  P2P_BADGE_CONNECTING,
  P2P_BADGE_DIRECT,
  P2P_BADGE_HOST_OFF,
  P2P_BADGE_RELAYED,
  P2P_BADGE_UNAVAILABLE,
  P2P_BADGE_WAITING_HOST,
  P2P_ENABLE_LABEL,
  P2P_REVOKE_LABEL,
  P2P_TURN_OFF_LABEL,
  p2pStorageKey,
} from "./p2p.js";
import { DIRECT_ANSWER_WAIT_MS, DIRECT_OPEN_WAIT_MS, HANDOUT_ASK_WAIT_MS, handoutAsk, readHandout } from "./route.js";
import { createLedger, createPacer, createStats } from "./frames.js";
import { canDecodeSound, createSound } from "./sound.js";
import { AV1, createVideo, H264, HEVC, JPEG, probeVideo } from "./video.js";
import { createQualityController, displayRate, fitScale } from "./quality.js";
import { createKeys } from "./keys.js";
import { createPictureRenderer } from "./picture.js";
import { createCursor, createPointer } from "./pointer.js";
import {
  fetchGrant,
  makeBrowserKey,
  PASSWORD_ASK,
  PASSWORD_CHECKING,
  PASSWORD_LENGTH,
  PASSWORD_PAUSED,
  PASSWORD_WRONG,
  readWeb,
  WEB_REFUSAL,
  webSentence,
  webSocketUrl,
} from "./web.js";

const APP_OPENS_GUEST_LINKS = true;

// A page whose root names a computer is Web Connect's (web.js); any other is a guest link's.
const web = readWeb(document.documentElement.dataset);
const isMacHost = web?.platform === "macos" || document.documentElement.dataset.hostPlatform === "macos";
const DEFAULT_SENTENCE = web ? WEB_REFUSAL : "This link opens nothing now.";
let sentence = DEFAULT_SENTENCE;
const path = location.pathname;
const secret = !web && location.hash.startsWith("#") ? location.hash.slice(1) : "";
// The development switch of the datagram lane (spec §13.2): read before the address is rewritten, and only
// on a page whose root carries `data-rig="1"`, which only a rig's relay writes. Nothing stores it.
const isRig = document.documentElement.dataset.rig === "1";
const isDatagramsOff = isRig && new URLSearchParams(location.search).get("datagrams") === "off";
// The two ways a relay offers the route without the proxy (handout spec §9.1). A relay that hands it out (root
// `data-route="handout"`) moves both legs to a direct machine whose address it gives the page once the person has
// chosen; a rig's single relay that can give a carrier itself (root `data-carrier="wt"`) only lets the session
// try datagrams there.
const isHandoutMode = !web && document.documentElement.dataset.route === "handout";
const isSingleRelay = !web && !isHandoutMode && document.documentElement.dataset.carrier === "wt";
// Web Connect (Phase 3A): allow the datagram lane whenever the browser has WebTransport and a
// video decoder and the rig's development switch is not set.
const canWebConnectDatagrams =
  Boolean(web) &&
  typeof globalThis.WebTransport === "function" &&
  typeof globalThis.VideoDecoder === "function" &&
  !isDatagramsOff;
// Optional unproxied relay STUN address if explicitly advertised on the page root (never third-party).
const relayStun = document.documentElement.dataset.stun ?? null;
// The page offers the route only where the datagram lane can run: in either mode, where the browser has
// WebTransport and a video decoder and the rig's development switch is not set.
const offersUnproxied =
  (isHandoutMode || isSingleRelay) &&
  typeof globalThis.WebTransport === "function" &&
  typeof globalThis.VideoDecoder === "function" &&
  !isDatagramsOff;
// The person's choice before the page first connected, or behind the offer in mid-session, kept for the page's
// life (its reconnects and the person's Reconnect), never stored.
let route = PROXIED;
// The offer of the route in mid-session (spec §13.6), at most once a page load: "waiting" while it may still be
// made, "shown" while its control or its warning is up, and "over" once the person chose or the page ended.
// A stall is a gap of STALL_MS (the host's least ack allowance) between two receipts of one frame on the
// stream; STALLS_TO_OFFER of them within STALL_WINDOW_MS offer it. Their times span the page's reconnects.
const STALL_MS = 500;
const STALL_WINDOW_MS = 60_000;
const STALLS_TO_OFFER = 2;
let routeOffer = offersUnproxied ? "waiting" : "over";
let stalls = [];
// When the page last turned visible: a gap that began before it spans a hidden period and says nothing.
let visibleSince = 0;
// When the page last became hidden, to detect stale sockets / decoder pauses on return.
let hiddenAt = null;
const VISIBLE_PROBE_HIDDEN_MS = 2000;
let isUserDisconnected = false;
let wasPageHidden = false;
let routeWarning = null;
// In handout mode: the ask for the handout of a session about to start, while it is out (handout spec §9.3), and
// the ask made in mid-session for the session that goes on meanwhile (§9.7), with that session. Each is given up
// when what it was for ends.
let asking = null;
let moving = null;
// The session whose indicator of the direct route is shown (§9.8).
let routeShownFor = null;
// How long the line that says a session fell back to the protected route stays.
const NOTICE_MS = 10_000;
if (!web) history.replaceState(null, "", path);
const id = path.split("/").filter(Boolean).pop() || "";
const isSecure = location.protocol === "https:";
const origin = `${location.protocol}//${location.host}`;
const wsUrl = web?.host ? webSocketUrl(web, isSecure) : `${isSecure ? "wss" : "ws"}://${location.host}${path}?side=guest`;

const diagnostics = createDiagnostics({
  now: () => performance.now(),
  mode: web ? "web_connect" : "guest_link",
});

// Loading the page package is the slowest part of starting, so it starts now and nothing else
// waits for it but the hello.
let isPackageReady = false;
const packageLoaded = (async () => {
  try {
    await init();
    isPackageReady = true;
    diagnostics.setBuildVersion(buildVersion());
    return true;
  } catch (_error) {
    return false;
  }
})();
// Which video codecs the browser decodes, and whether it decodes Opus, are asked meanwhile too,
// so the answers are in when the handshake builds message 3 and when the host makes its offer.
let resolvedDecodesVideo = null;
const decodesVideo = probeVideo(globalThis.VideoDecoder).then((decodes) => {
  resolvedDecodesVideo = decodes;
  return decodes;
});
const decodesSound = canDecodeSound(globalThis.AudioDecoder);

function codecMaskOf(decodes) {
  if (!decodes) return 0;
  return (decodes.h264 ? 0x01 : 0) | (decodes.hevc ? 0x02 : 0) | (decodes.av1 ? 0x04 : 0);
}

const canvas = document.getElementById("c");
let pictureWidth = canvas.width || 2;
let pictureHeight = canvas.height || 2;
let hasPicture = false;
let lastFit = { pictureWidth: 0, pictureHeight: 0, innerWidth: 0, innerHeight: 0, dpr: 0 };
let lastDeviceWidth = 0;
let lastDeviceHeight = 0;
let renderer = null;
let rendererFailed = false;
let videoWorker = null;
let workerReady = false;
let workerFailed = false;
let transportWorker = null;
let transportWorkerFailed = false;
let nextTransportSession = 0;
let lastWorkerDisplayWidth = null;
let lastWorkerDisplayHeight = null;
let rendererSupportsSharp = false;
let nextWorkerSession = 0;
let state = "opening";
let quality = null;

const WORKER_SENTINEL = new Uint8Array([0]);
const AUTO_MAX_DPR = 2;
const CONSTRAINED_MAX_DPR = 1.5;

function isConstrainedNetwork() {
  const connection = globalThis.navigator?.connection;
  if (!connection) return false;
  if (connection.saveData === true) return true;
  return connection.effectiveType === "slow-2g" || connection.effectiveType === "2g" || connection.effectiveType === "3g";
}

function maxAutoDpr() {
  return isConstrainedNetwork() ? CONSTRAINED_MAX_DPR : AUTO_MAX_DPR;
}

function trueDevicePixelRatio() {
  const density = window.devicePixelRatio;
  return Number.isFinite(density) && density > 0 ? density : 1;
}

// Device pixels under one layout pixel: the screen's density times a pinch zoom, capped in
// Automatic so 3x Retina phones and pinch-zoom gestures never request 4K+ over cellular.
function pixelsPerLayoutPixel() {
  const density = trueDevicePixelRatio();
  const zoom = window.visualViewport?.scale;
  const raw = density * (Number.isFinite(zoom) && zoom > 1 ? zoom : 1);
  return Math.min(raw, maxAutoDpr());
}

function canUseTransportWorker() {
  if (transportWorkerFailed) return false;
  if (typeof globalThis.Worker !== "function") return false;
  if (typeof globalThis.MessageChannel !== "function") return false;
  if (typeof globalThis.WebSocket !== "function") return false;
  const workerCtor = globalThis.Worker;
  if (workerCtor.supportsTransportWorker === true) return true;
  const isNativeFn = (fn) =>
    typeof fn === "function" && Function.prototype.toString.call(fn).includes("[native code]");
  return isNativeFn(workerCtor) && isNativeFn(globalThis.WebSocket);
}

function terminateTransportWorker() {
  const worker = transportWorker;
  transportWorker = null;
  if (!worker) return;
  try {
    worker.onmessage = null;
    worker.onerror = null;
    worker.terminate?.();
  } catch (_error) {
  }
}

function createTransportProxy(worker, session) {
  const sessionId = session.transportSessionId;
  let closedSent = false;
  const mirrored = {
    readyState: 0,
    bufferedAmount: 0,
    offersPointer: false,
    hostOffersMic: false,
    hostSupportsWebRtcP2p: false,
    canSendDatagramInput: false,
    canSendDatagramMic: false,
    micState: undefined,
    micAccepts10ms: false,
    preNegotiatedCodec: undefined,
    datagramInputCadenceMs: null,
    datagramInputPressure: null,
    laneOnDatagrams: false,
    laneDirectP2p: false,
    laneStats: null,
    dgStats: null,
  };

  function post(message, transfer = []) {
    if (closedSent || transportWorker !== worker) return;
    if (transfer.length > 0) worker.postMessage(message, transfer);
    else worker.postMessage(message);
  }

  function closeOnce() {
    if (closedSent) return;
    closedSent = true;
    mirrored.readyState = 3;
    if (transportWorker === worker) {
      try {
        worker.postMessage({ type: "closeSession", sessionId });
      } catch (_error) {
      }
    }
  }

  const socket = {
    get readyState() {
      return mirrored.readyState;
    },
    get bufferedAmount() {
      return mirrored.bufferedAmount;
    },
    send(data) {
      if (data === WORKER_SENTINEL) return;
    },
    close() {
      closeOnce();
    },
  };

  const tab = {
    offersPointer: () => mirrored.offersPointer,
    hostOffersMic: () => mirrored.hostOffersMic,
    hostSupportsWebRtcP2p: () => mirrored.hostSupportsWebRtcP2p,
    canSendDatagramInput: () => mirrored.canSendDatagramInput,
    canSendDatagramMic: () => mirrored.canSendDatagramMic,
    micState: () => mirrored.micState,
    micAccepts10ms: () => mirrored.micAccepts10ms,
    preNegotiatedCodec: () => mirrored.preNegotiatedCodec,
    datagramInputCadenceMs: () => mirrored.datagramInputCadenceMs ?? 0,
    datagramInputPressure: () => mirrored.datagramInputPressure,
    datagramStats: () => mirrored.dgStats,
    hasFeedback: () => false,
    takeFeedback: () => undefined,
    datagramPointerButtons: () => WORKER_SENTINEL,
    datagramMotion: () => WORKER_SENTINEL,
    datagramWheel: () => WORKER_SENTINEL,
    datagramKey: () => WORKER_SENTINEL,
    datagramReleaseKey: () => WORKER_SENTINEL,
    datagramReleaseOrdinaryKey: () => WORKER_SENTINEL,
    pointerButtons(x, y, buttons) {
      post({ type: "inputPointerButtons", sessionId, x, y, buttons });
      return WORKER_SENTINEL;
    },
    motion(dx, dy, buttons) {
      post({ type: "inputMotion", sessionId, dx, dy, buttons });
      return WORKER_SENTINEL;
    },
    wheel(dx, dy) {
      post({ type: "inputWheel", sessionId, dx, dy });
      return WORKER_SENTINEL;
    },
    key(code, isDown, isRepeat) {
      post({ type: "inputKey", sessionId, code, isDown, isRepeat });
      return WORKER_SENTINEL;
    },
    releaseKey() {
      post({ type: "releaseKey", sessionId });
      return null;
    },
    releaseOrdinaryKey() {
      post({ type: "releaseOrdinaryKey", sessionId });
      return null;
    },
    text(value) {
      post({ type: "inputText", sessionId, text: value });
      return WORKER_SENTINEL;
    },
    quality(serial, manual, scalePermille, priority, maxFps, maxBitrateKbps, reduceAudio) {
      post({
        type: "quality",
        sessionId,
        serial,
        manual,
        scalePermille,
        priority,
        maxFps,
        maxBitrateKbps,
        reduceAudio,
      });
      return WORKER_SENTINEL;
    },
    choose(codec) {
      post({ type: "choose", sessionId, codec });
      return WORKER_SENTINEL;
    },
    listen() {
      post({ type: "listen", sessionId });
      return WORKER_SENTINEL;
    },
    shown(frame) {
      post({ type: "shown", sessionId, frame });
      return WORKER_SENTINEL;
    },
    cursorMode(local) {
      post({ type: "cursorMode", sessionId, local: Boolean(local) });
      return WORKER_SENTINEL;
    },
    sendDiagnosticsMode(enabled) {
      post({ type: "diagnosticsMode", sessionId, enabled: Boolean(enabled) });
      return WORKER_SENTINEL;
    },
    setDatagramSrttUs(srttUs) {
      post({ type: "setDatagramSrttUs", sessionId, srttUs });
    },
    setMicRequest(reqState, aecActive) {
      post({ type: "micRequest", sessionId, state: reqState, aecActive: Boolean(aecActive) });
      return WORKER_SENTINEL;
    },
    sendMicOpus(seq, captureUs, codec, flags, opusBytes) {
      const copy = new Uint8Array(opusBytes);
      post({ type: "micOpus", sessionId, seq, captureUs, codec, flags, bytes: copy }, [copy.buffer]);
      return {
        isDatagram: false,
        bytes: () => WORKER_SENTINEL,
        free() {},
      };
    },
    p2pConsent(allow) {
      post({ type: "p2pConsent", sessionId, allow: Boolean(allow) });
      return WORKER_SENTINEL;
    },
    p2pRtcSignal(id, kind, payload) {
      post({ type: "p2pRtcSignal", sessionId, id, kind, payload });
      return WORKER_SENTINEL;
    },
    free() {
      closeOnce();
    },
  };

  const lane = {
    consider: () => post({ type: "laneConsider", sessionId }),
    close: () => post({ type: "laneClose", sessionId }),
    onOnline: () => post({ type: "laneOnline", sessionId }),
    onVisible: () => post({ type: "laneVisible", sessionId }),
    isOnDatagrams: () => mirrored.laneOnDatagrams,
    isDirectP2p: () => mirrored.laneDirectP2p,
    canSendInput: () => mirrored.laneOnDatagrams && mirrored.canSendDatagramInput,
    canSendMic: () => mirrored.laneOnDatagrams && mirrored.canSendDatagramMic,
    stats: () => mirrored.laneStats,
    decodeFailed(frame) {
      post({ type: "laneDecodeFailed", sessionId, frame });
      return mirrored.laneOnDatagrams;
    },
    sendPointerButtons(x, y, buttons) {
      post({ type: "inputPointerButtons", sessionId, x, y, buttons });
      return true;
    },
    sendMotion(dx, dy, buttons) {
      post({ type: "inputMotion", sessionId, dx, dy, buttons });
      return true;
    },
    sendWheel(dx, dy) {
      post({ type: "inputWheel", sessionId, dx, dy });
      return true;
    },
    sendKey(code, isDown, isRepeat) {
      post({ type: "inputKey", sessionId, code, isDown, isRepeat });
      return true;
    },
    sendReleaseKey() {
      post({ type: "releaseKey", sessionId });
      return false;
    },
    sendReleaseOrdinaryKey() {
      post({ type: "releaseOrdinaryKey", sessionId });
      return false;
    },
    sendMicDatagram: () => true,
    attachWebRtcChannel(channel) {
      if (!channel) return;
      session.webrtcChannel = channel;
      channel.onmessage = (event) => {
        const raw = event?.data;
        const copy = raw instanceof ArrayBuffer
          ? new Uint8Array(raw)
          : ArrayBuffer.isView(raw)
            ? new Uint8Array(raw.buffer, raw.byteOffset, raw.byteLength).slice()
            : null;
        if (!copy) return;
        post({ type: "webrtcDatagram", sessionId, bytes: copy }, [copy.buffer]);
      };
      post({ type: "webrtcAttach", sessionId });
    },
    detachWebRtcChannel(channel) {
      if (session.webrtcChannel && (!channel || session.webrtcChannel === channel)) {
        session.webrtcChannel.onmessage = null;
        session.webrtcChannel = null;
      }
      post({ type: "webrtcDetach", sessionId });
    },
  };

  return {
    socket,
    tab,
    lane,
    applyState(next) {
      if (!next || typeof next !== "object") return;
      Object.assign(mirrored, next);
    },
    setReadyState(readyState) {
      mirrored.readyState = readyState;
    },
    post,
  };
}

function handleTransportMessage(message) {
  if (!message) return;
  if (message.type === "ready") return;
  if (message.type === "initFailed") {
    transportWorkerFailed = true;
    terminateTransportWorker();
    const active = current;
    if (active && !isOver(active) && active.useTransportWorker) {
      transportClosed(active);
    }
    return;
  }
  const session = current;
  if (!session || isOver(session) || !session.useTransportWorker) return;
  if (session.transportSessionId !== message.sessionId) return;
  try {
    switch (message.type) {
      case "state":
        session.transportProxy?.applyState(message.state);
        return;
      case "rxBytes":
        session.stats.received(message.bytes, performance.now());
        return;
      case "socketOpen":
        session.isOpen = true;
        session.transportProxy?.setReadyState(WebSocket.OPEN);
        if (session.ticket) waitForDirect(session, DIRECT_ANSWER_WAIT_MS);
        return;
      case "greeted":
        session.hasGreeted = true;
        armDeadline(session, INITIAL_MEDIA_MS);
        return;
      case "hostSpoke":
        session.hasHostSpoken = true;
        clearTimeout(session.directTimer);
        session.directTimer = null;
        return;
      case "socketClose":
        session.transportProxy?.setReadyState(WebSocket.CLOSED);
        transportClosed(session, { code: message.code });
        return;
      case "end":
        end(session);
        return;
      case "passwordNotNeeded":
        web.password = false;
        typedPassword = null;
        retire(session);
        chrome.hideCard();
        chrome.reset();
        chrome.setVisible(true);
        startSession();
        return;
      case "passwordNeeded":
        web.password = true;
        typedPassword = null;
        retire(session);
        askPassword(PASSWORD_ASK);
        return;
      case "passwordAnswer":
        passwordAnswered(session, message.answer);
        return;
      case "passwordApplied":
        chrome.hideCard();
        armDeadline(session, INITIAL_MEDIA_MS);
        return;
      case "passwordError":
        finishPasswordError(session, message.error);
        return;
      case "streamVideo":
        completedMedia(session);
        if (session.video?.waitingForKey?.() && session.reception === null) waitForMedia(session);
        return;
      case "videoFrame":
        completedMedia(session);
        if (!session.video) {
          end(session);
          return;
        }
        session.ledger.received(message.frame);
        session.video.push({
          number: message.frame,
          width: message.width,
          height: message.height,
          key: message.key,
          format: message.format,
          codec: message.codec,
          bytes: message.bytes,
        });
        if (session.video.waitingForKey() && session.reception === null) waitForMedia(session);
        return;
      case "sound": {
        const played = playSound(session, {
          soundSeq: message.soundSeq,
          reset: message.reset,
          pause: message.pause,
          sound: () => message.bytes,
        });
        if (!message.fromDatagram && !played) end(session);
        return;
      }
      case "laneEvent":
        switch (message.event) {
          case "leftStream":
            session.reception = null;
            clearDeadline(session);
            quality?.capAutoFps(0);
            return;
          case "backOnStream":
            quality?.capAutoFps(PROXIED_AUTO_FPS_CAP);
            waitForMedia(session);
            return;
          case "routeChange":
            syncP2pChrome(session);
            return;
          case "webrtcFailed":
            session.p2p?.onDirectFailed(message.fatal);
            return;
          case "diagEvent":
            diagnostics.recordEvent(message.kind, message.detail);
            return;
          case "switched":
            if (message.isDirectP2p) pollP2pStats(session);
            diagnostics.recordEvent("carrier_switch", {
              path: message.isDirectP2p ? "p2p" : "wt",
              localType: session.p2pStats?.localType,
              remoteType: session.p2pStats?.remoteType,
            });
            return;
          default:
            return;
        }
      case "webrtcSend":
        try {
          session.webrtcChannel?.send?.(message.bytes);
        } catch (_error) {
        }
        return;
      case "webrtcClose":
        try {
          session.webrtcChannel?.close?.();
        } catch (_error) {
        }
        return;
      case "step":
        if (message.kind === StepKind.Offer && message.videoStartedOnPort) {
          session.offersKeys = message.offersKeys === true;
          keys.sync();
          syncPointerLockControl(session);
          syncMicChrome(session);
          quality.capability((message.offered & 0x40) !== 0);
          chrome.setQualityCapability((message.offered & 0x40) !== 0);
          session.workerSessionId = message.videoSessionId;
          session.activeCodec = message.codecs[0] === JPEG ? null : message.codecs[0];
          session.videoState = { isWaitingForKey: false, isOnJpeg: false, codec: message.codecs[0] };
          session.workerVideoStats = {
            decodeQueueSize: 0,
            held: 0,
            heldAgeMs: 0,
            presentWaitMs: 0,
            presentDrops: 0,
            queueFlushes: 0,
            keyFlushes: 0,
            recovers: 0,
            jitterMs: 0,
          };
          session.video = {
            waitingForKey: () => session.videoState.isWaitingForKey && !session.videoState.isOnJpeg,
            isOnJpeg: () => session.videoState.isOnJpeg,
            stats: () => ({ ...session.workerVideoStats }),
            push() {},
            pageHidden() {
              videoWorker?.postMessage({ type: "hidden", hidden: true });
            },
            noteInput() {
              videoWorker?.postMessage({ type: "input" });
            },
            stop() {
              videoWorker?.postMessage({ type: "reset", sessionId: message.videoSessionId });
            },
          };
          if (message.offersSound) {
            decodesSound.then((isDecoded) => {
              if (isDecoded && !isOver(session)) offerSound(session);
            });
          }
          return;
        }
        if (message.kind === StepKind.Answer) {
          if (typeof message.handshakeRttMs === "number") {
            session.handshakeRttMs = message.handshakeRttMs;
          }
          handle(session, message);
          return;
        }
        if (message.kind === StepKind.Jpeg) {
          handle(session, { ...message, jpeg: () => message.bytes });
          return;
        }
        if (message.kind === StepKind.CursorShape) {
          handle(session, { ...message, cursorPng: () => message.png });
          return;
        }
        handle(session, message);
        return;
      default:
        return;
    }
  } catch (_error) {
    if (session.socket && session.socket.readyState > WebSocket.OPEN) transportClosed(session);
    else end(session);
  }
}

function startTransportWorker() {
  if (!canUseTransportWorker()) return null;
  let worker = null;
  try {
    worker = new globalThis.Worker(new URL("./transport-worker.js", import.meta.url), { type: "module" });
    worker.onmessage = (event) => handleTransportMessage(event.data);
    worker.onerror = () => {
      transportWorkerFailed = true;
      if (transportWorker === worker) terminateTransportWorker();
      if (current && !isOver(current) && current.useTransportWorker) {
        transportClosed(current);
      }
    };
    worker.postMessage({ type: "init", isRig });
    if (videoWorker) {
      const channel = new globalThis.MessageChannel();
      worker.postMessage({ type: "setVideoPort", port: channel.port1 }, [channel.port1]);
      videoWorker.postMessage({ type: "setTransportPort", port: channel.port2 }, [channel.port2]);
    }
    return worker;
  } catch (_error) {
    worker?.terminate?.();
    transportWorkerFailed = true;
    return null;
  }
}

function handleWorkerMessage(message) {
  if (!message) return;
  if (message.type === "ready") {
    workerReady = true;
    rendererSupportsSharp = Boolean(message.supportsSharp);
    if (quality) {
      chrome.attachQuality({ quality, words: qualityWords(), supportsSharp: rendererSupportsSharp });
      chrome.setQualityState(quality.effective());
    }
    return;
  }
  const session = current;
  if (message.type === "fail") {
    if (message.sessionId == null) {
      workerFailed = true;
      if (session && !isOver(session)) end(session);
    } else if (session && !isOver(session) && session.workerSessionId === message.sessionId) {
      if (session.admitted) transportClosed(session);
      else end(session);
    }
    return;
  }
  if (!session || isOver(session)) return;
  if (session.workerSessionId !== message.sessionId) return;
  try {
    if (message.videoStats && typeof message.videoStats === "object") {
      session.workerVideoStats = message.videoStats;
    }
    switch (message.type) {
      case "painted":
        if (typeof message.decodeMs === "number") session.stats.decoded(message.decodeMs);
        if (session.ledger.isNewer(message.frame)) {
          recordPainted(session, {
            number: message.frame,
            width: message.width,
            height: message.height,
            codec: message.codec,
          });
        }
        return;
      case "done":
        if (Array.isArray(message.frames) && message.frames.length > 0) {
          session.ledger.done(...message.frames);
        }
        return;
      case "choose":
        if (session.videoState) {
          session.videoState.codec = message.codec;
          session.videoState.isWaitingForKey = true;
        }
        if (message.handledByTransport) {
          session.activeCodec = message.codec === JPEG ? null : message.codec;
          diagnostics.recordEvent("codec_change", { codec: message.codec });
        } else {
          chooseCodec(session, message.codec);
        }
        return;
      case "decodeFailed":
        if (session.videoState) {
          if (message.codec !== undefined) session.videoState.codec = message.codec;
          session.videoState.isWaitingForKey = true;
        }
        if (!message.handledByTransport && !session.lane.decodeFailed(message.frame)) {
          chooseCodec(session, message.codec);
        }
        return;
      case "fallbackJpeg":
        if (session.videoState) {
          session.videoState.codec = JPEG;
          session.videoState.isOnJpeg = true;
          session.videoState.isWaitingForKey = false;
        }
        if (message.handledByTransport) {
          session.activeCodec = null;
          diagnostics.recordEvent("codec_change", { codec: JPEG });
        } else {
          chooseCodec(session, JPEG);
        }
        return;
      default:
        return;
    }
  } catch (_error) {
    if (session.socket && session.socket.readyState > WebSocket.OPEN) transportClosed(session);
    else end(session);
  }
}

function startVideoWorker() {
  if (
    typeof globalThis.Worker !== "function" ||
    typeof canvas.transferControlToOffscreen !== "function" ||
    typeof globalThis.VideoDecoder !== "function"
  ) {
    return null;
  }
  let worker = null;
  try {
    worker = new globalThis.Worker(new URL("./video-worker.js", import.meta.url), { type: "module" });
    const offscreen = canvas.transferControlToOffscreen();
    worker.onmessage = (event) => handleWorkerMessage(event.data);
    worker.onerror = () => {
      workerFailed = true;
      if (current && !isOver(current)) end(current);
    };
    const initialDisplayWidth = lastDeviceWidth || undefined;
    const initialDisplayHeight = lastDeviceHeight || undefined;
    lastWorkerDisplayWidth = initialDisplayWidth ?? null;
    lastWorkerDisplayHeight = initialDisplayHeight ?? null;
    worker.postMessage(
      {
        type: "init",
        canvas: offscreen,
        filter: quality?.filter() ?? "auto",
        displayWidth: initialDisplayWidth,
        displayHeight: initialDisplayHeight,
        hidden: document.visibilityState !== "visible",
      },
      [offscreen],
    );
    return worker;
  } catch (_error) {
    worker?.terminate?.();
    return null;
  }
}

let videoInitStarted = false;

function ensureVideoRenderer() {
  if (videoInitStarted) return;
  videoInitStarted = true;
  videoWorker = startVideoWorker();
  if (!videoWorker) {
    try {
      const created = createPictureRenderer(canvas, {
        onFallback({ supportsSharp }) {
          if (renderer !== created) return;
          rendererSupportsSharp = Boolean(supportsSharp);
          if (quality) {
            chrome.attachQuality({ quality, words: qualityWords(), supportsSharp: rendererSupportsSharp });
            chrome.setQualityState(quality.effective());
          }
        },
      });
      renderer = created;
      rendererSupportsSharp = created.supportsSharp;
      if (created.backend === "pending") {
        created.ready.then(
          () => {
            if (renderer !== created) return;
            rendererSupportsSharp = created.supportsSharp;
            if (quality) {
              chrome.attachQuality({ quality, words: qualityWords(), supportsSharp: rendererSupportsSharp });
              chrome.setQualityState(quality.effective());
            }
          },
          () => {
            if (renderer === created) rendererFailed = true;
          },
        );
      }
    } catch (_error) {
      rendererFailed = true;
    }
  }
  transportWorker = startTransportWorker();
}
const settingsOf = (settings) => {
  const value = {
    manual: settings.manual,
    scale_permille: settings.scalePermille,
    priority: settings.priority,
    max_fps: settings.maxFps,
    max_bitrate_kbps: settings.maxBitrateKbps,
    reduce_audio: settings.reduceAudio,
  };
  settings.free();
  return value;
};
// The session the page is showing: one socket and one tab. A session that is no longer this one
// (the person disconnected, then reconnected) is ignored whatever it still delivers.
let current = null;
let recovery = null;
// What the page keeps of its datagram attempts across reconnects (datagram.js).
const datagramCounts = createDatagramCounts();
let retryTimer = null;
// Whether a host has answered this page since it started (or since the person's Reconnect): a
// link that is over leaves its guest waiting at the relay with no host to answer, so a page that
// was never let in stops dialling once its hello has gone unanswered.
let hasBeenAdmitted = false;
let wantsSound = false;
let isSoundMuted = false;
let micWordsCache = null;
let micChromeAttached = false;
let wasMicActiveBeforeReconnect = false;
// The connection password typed in this tab, kept for its reconnects. A wrong one is forgotten.
let typedPassword = null;
const WRONG_PASSWORD = "wrong";
const PAUSED_PASSWORD = "paused";
const CONNECT_LIMIT_MS = 15000;
const INITIAL_MEDIA_MS = 30000;
const MEDIA_IDLE_MS = 5000;
const FEEDBACK_EVERY_MS = 100;
const DIAGNOSTICS_SAMPLE_MS = 1000;
const HEALTHY_RESET_MS = 60000;
// Retry schedules: never-admitted links stop after two tries; an already-admitted session backs
// off across >15 s so it outlives the host's stale-retirement window and standby redial.
const INITIAL_BACKOFF_MS = [250, 1000];
const ADMITTED_BACKOFF_MS = [250, 1000, 2000, 4000, 8000];
// The codes the relay closes a guest or Web Connect browser with (`crates/rdx-guest-link/src/splice.rs`).
const GUEST_CLOSE_REFUSED = 4003;
const WEB_CLOSE_GRANT = 4001;
const WEB_CLOSE_REFUSED = 4003;
const WEB_CLOSE_OFFLINE = 4004;
const WEB_CLOSE_BUSY = 4029;
const WEB_CLOSE_FATAL = new Set([WEB_CLOSE_GRANT, WEB_CLOSE_REFUSED]);
const WEB_PREPAIR_CLOSES = new Set([WEB_CLOSE_GRANT, WEB_CLOSE_REFUSED, WEB_CLOSE_OFFLINE, WEB_CLOSE_BUSY]);
const PROXIED_AUTO_FPS_CAP = 60;
// Grant errors that may pass during recovery (e.g. waking from sleep or host re-registering).
const TRANSIENT_WEB_GRANT_ERRORS = new Set(["unavailable", "offline"]);

function readDatagramStats(session) {
  if (!session.tab) return null;
  try {
    return session.tab.datagramStats() ?? null;
  } catch (_error) {
    return null;
  }
}

function resetP2pStats(session, clearStats = true) {
  session.p2pStatsEpoch += 1;
  session.p2pStatsPending = false;
  if (clearStats) session.p2pStats = null;
}

function pollP2pStats(session) {
  if (isOver(session) || !session.p2p || session.p2pStatsPending) return;
  const p2pState = session.p2p.state();
  if (!p2pState.hasPeerConnection) return;
  if (p2pState.routeState !== "direct" && !session.lane.isDirectP2p()) return;
  const epoch = session.p2pStatsEpoch;
  session.p2pStatsPending = true;
  Promise.resolve(session.p2p.getStats())
    .then((stats) => {
      if (session.p2pStatsEpoch !== epoch) return;
      session.p2pStatsPending = false;
      if (isOver(session) || !session.p2p?.state()?.hasPeerConnection) return;
      session.p2pStats = stats;
      if (stats && Number.isFinite(stats.rttMs) && stats.rttMs > 0) {
        session.tab?.setDatagramSrttUs?.(Math.round(stats.rttMs * 1000));
      }
    })
    .catch(() => {
      if (session.p2pStatsEpoch === epoch) session.p2pStatsPending = false;
    });
}

function collectTelemetry(session, now = performance.now()) {
  const laneStats = session.lane?.stats?.() ?? null;
  const dgStats = readDatagramStats(session);
  const videoStats = session.video?.stats?.() ?? null;
  return {
    frameStats: session.stats.snapshot(now),
    laneStats,
    p2pStats: session.p2pStats,
    dgStats,
    videoStats,
    paceStats: session.paceStats,
    qualityRequested: quality?.requested?.() ?? null,
    qualityEffective: quality?.effective?.() ?? null,
    filter: quality?.filter?.() ?? "auto",
    route: session.route === UNPROXIED ? "unproxied" : "proxied",
    isHandoutMode,
    handshakeRttMs: session.handshakeRttMs,
    wsBufferedBytes: typeof session.socket?.bufferedAmount === "number" ? session.socket.bufferedAmount : null,
    visibility: document.visibilityState === "visible" ? "visible" : "hidden",
    display: {
      width: Math.round(window.innerWidth),
      height: Math.round(window.innerHeight),
      dpr: trueDevicePixelRatio(),
      rateHz: Math.round(lastDisplayRate),
      pictureWidth: hasPicture ? pictureWidth : null,
      pictureHeight: hasPicture ? pictureHeight : null,
    },
    h264Hardware: resolvedDecodesVideo?.h264Hardware ?? null,
  };
}

function buildPopoverStats(session, now) {
  const telemetry = collectTelemetry(session, now);
  return {
    ...telemetry.frameStats,
    ...diagnostics.popoverSummary(telemetry),
  };
}

let isStatsPopoverOpen = false;

function requestWorkerStats(session) {
  if (videoWorker && session.workerSessionId != null) {
    videoWorker.postMessage({ type: "stats", sessionId: session.workerSessionId });
  }
  if (session.useTransportWorker && transportWorker && session.transportSessionId != null) {
    transportWorker.postMessage({ type: "pollTelemetry", sessionId: session.transportSessionId });
  }
}

function syncDiagnosticsMode(session) {
  if (!session || isOver(session) || !session.tab || session.socket?.readyState !== WebSocket.OPEN) return;
  if (typeof session.tab.sendDiagnosticsMode !== "function") return;
  if (isStatsPopoverOpen) {
    if (!session.offersDiagnostics || session.diagnosticsModeSent) return;
    try {
      const msg = session.tab.sendDiagnosticsMode(true);
      if (msg && msg.length > 0) {
        session.socket.send(msg);
        session.diagnosticsModeSent = true;
        diagnostics.recordEvent("diagnostics_enabled");
      }
    } catch (_error) {
    }
  } else if (session.diagnosticsModeSent) {
    session.diagnosticsModeSent = false;
    try {
      const msg = session.tab.sendDiagnosticsMode(false);
      if (msg && msg.length > 0) {
        session.socket.send(msg);
      }
    } catch (_error) {
    }
  }
}

function stopDiagnosticsPolling(session) {
  if (!session) return;
  clearTimeout(session.diagnosticsTimer);
  session.diagnosticsTimer = null;
}

function exportDiagnostics() {
  if (current && !isOver(current)) {
    pollP2pStats(current);
    requestWorkerStats(current);
    if (
      current.offersDiagnostics
      && !current.diagnosticsModeSent
      && current.socket?.readyState === WebSocket.OPEN
      && typeof current.tab?.sendDiagnosticsMode === "function"
    ) {
      try {
        const msg = current.tab.sendDiagnosticsMode(true);
        if (msg && msg.length > 0) {
          current.socket.send(msg);
          current.diagnosticsModeSent = true;
          diagnostics.recordEvent("diagnostics_enabled");
        }
      } catch (_error) {
      }
    }
    const live = collectTelemetry(current, performance.now());
    return diagnostics.formatExport(live);
  }
  return diagnostics.formatExport(null);
}

function scheduleDiagnosticsSample(session) {
  if (!isStatsPopoverOpen || isOver(session) || !session.admitted || session.diagnosticsTimer !== null) return;
  session.diagnosticsTimer = setTimeout(() => {
    session.diagnosticsTimer = null;
    if (!isStatsPopoverOpen || isOver(session) || !session.admitted) return;
    pollP2pStats(session);
    requestWorkerStats(session);
    diagnostics.sample(collectTelemetry(session, performance.now()));
    scheduleDiagnosticsSample(session);
  }, DIAGNOSTICS_SAMPLE_MS);
}

const chrome = createChrome({
  onDisconnect: disconnect,
  getStats: (now) => (current ? buildPopoverStats(current, now) : null),
  onCopyDiagnostics: exportDiagnostics,
  onStatsOpenChange: (isOpen) => {
    isStatsPopoverOpen = Boolean(isOpen);
    const session = current;
    if (!session || isOver(session)) return;
    syncDiagnosticsMode(session);
    if (isStatsPopoverOpen) {
      if (session.admitted) {
        pollP2pStats(session);
        requestWorkerStats(session);
        scheduleDiagnosticsSample(session);
      }
    } else {
      stopDiagnosticsPolling(session);
    }
  },
  onPointerLock: (enabled) => pointer.setRelativeMode(enabled),
  onSoundToggle: (muted) => {
    isSoundMuted = muted;
    const session = current;
    if (!session || isOver(session)) return;
    if (!muted && session.turnOnSound && !session.soundStarted) {
      session.turnOnSound();
    } else {
      session.sound?.setMuted(isSoundMuted);
    }
  },
});

const INPUT_HINT_THROTTLE_MS = 150;
let lastInputHintAt = -Infinity;

function noteUserInteraction() {
  const session = current;
  if (!session || isOver(session) || !session.video?.noteInput) return;
  const now = performance.now();
  if (now - lastInputHintAt < INPUT_HINT_THROTTLE_MS) return;
  lastInputHintAt = now;
  session.video.noteInput();
}

const cursor = createCursor({ canvas });

const keys = createKeys({
  canvas,
  current: () => current,
  isOver,
  isShowing: () => state === "picture",
  onInput: noteUserInteraction,
  beforeKey: () => pointer.flushPending(),
  onMicToggleChord: () => {
    void current?.mic?.toggle?.();
  },
});
keys.attachMobileInput(chrome.getMobileInput());

function readMicWords() {
  if (micWordsCache) return micWordsCache;
  const raw = micWords();
  try {
    micWordsCache = {
      microphone: raw.microphone,
      micOn: raw.micOn,
      micOff: raw.micOff,
      micMuted: raw.micMuted,
      micLive: raw.micLive,
      micMode: raw.micMode,
      holdToTalk: raw.holdToTalk,
      continuous: raw.continuous,
      inputDevice: raw.inputDevice,
      defaultInput: raw.defaultInput,
      noiseSuppression: raw.noiseSuppression,
      noiseSuppressionNote: raw.noiseSuppressionNote,
      permissionDenied: raw.permissionDenied,
      noInputDevice: raw.noInputDevice,
      browserUnsupported: raw.browserUnsupported,
      hostDriverMissing: raw.hostDriverMissing,
      hostUnsupported: raw.hostUnsupported,
      hostDisabled: raw.hostDisabled,
      guestDisallowed: raw.guestDisallowed,
      driverError: raw.driverError,
      pausedForConnection: raw.pausedForConnection,
      bluetoothHfpNote: raw.bluetoothHfpNote,
      turnedOffReconnect: raw.turnedOffReconnect,
      turnedOffInterrupted: raw.turnedOffInterrupted,
      aecUnavailableNote: raw.aecUnavailableNote,
      voiceIsolationNote: raw.voiceIsolationNote,
    };
  } finally {
    raw.free?.();
  }
  return micWordsCache;
}

function attachMicChrome() {
  if (micChromeAttached) return;
  micChromeAttached = true;
  chrome.attachMic({
    words: readMicWords(),
    isMacHost,
    onToggle: () => void current?.mic?.toggle?.(),
    onPttDown: () => void current?.mic?.pressPtt?.(),
    onPttUp: () => current?.mic?.releasePtt?.(),
    onModeChange: (mode) => current?.mic?.setMode?.(mode),
    onDeviceChange: (deviceId) => void current?.mic?.setDevice?.(deviceId),
    onNoiseSuppressionChange: (enabled) => void current?.mic?.setNoiseSuppression?.(enabled),
    onOpen: () => void current?.mic?.refreshDevices?.(),
    onVoiceTrigger: () => {
      const session = current;
      if (!session || isOver(session) || !session.isGranted || !session.offersKeys) return;
      if (session.tab?.micState?.() !== MIC_HOST_ACTIVE) return;
      keys.sendChord(["ControlLeft", "Space"]);
    },
  });
}

function syncMicChrome(session) {
  if (!session?.mic || isOver(session)) return;
  chrome.setMicState(session.mic.snapshot(), {
    hasInputKeys: Boolean(session.isGranted && session.offersKeys),
  });
}

function ensureMic(session) {
  if (isOver(session) || !session.tab) return null;
  if (session.mic) return session.mic;
  attachMicChrome();
  const words = readMicWords();
  const hostLabel = document.documentElement.dataset.webHostName;
  session.mic = createMic({
    tab: () => session.tab,
    lane: () => session.lane,
    getSound: () => session.sound,
    sendStream: (bytes) => {
      if (session.socket?.readyState === WebSocket.OPEN) session.socket.send(bytes);
    },
    isSocketOpen: () => session.socket?.readyState === WebSocket.OPEN,
    getSocketBufferedAmount: () =>
      typeof session.socket?.bufferedAmount === "number" ? session.socket.bufferedAmount : 0,
    isOver: () => isOver(session),
    words,
    stateNote: (code) => micStateNote(code),
    driverMissingNote: hostLabel ? () => micHostDriverMissingOn(hostLabel) : null,
    onChange: (micState) => {
      if (!isOver(session)) {
        chrome.setMicState(micState, {
          hasInputKeys: Boolean(session.isGranted && session.offersKeys),
        });
      }
    },
    onLevel: (level) => {
      if (!isOver(session)) chrome.setMicLevel(level);
    },
  });
  return session.mic;
}

function attachQuality() {
  if (quality) return;
  quality = createQualityController({
    defaults: settingsOf(qualityDefaults()),
    preset: (name) => settingsOf(qualityPreset(QualityPreset[name])),
    send: (serial, settings) => {
      const tab = current?.tab;
      if (!tab || current.socket.readyState !== WebSocket.OPEN) return;
      diagnostics.recordEvent("quality_change", settings);
      current.socket.send(tab.quality(serial, settings.manual, settings.scale_permille, settings.priority,
        settings.max_fps, settings.max_bitrate_kbps, settings.reduce_audio));
    },
  });
  const setFilter = quality.setFilter;
  quality.setFilter = (value) => {
    const changed = setFilter(value);
    if (changed) {
      if (videoWorker) videoWorker.postMessage({ type: "filter", filter: quality.filter() });
      else redrawPicture();
    }
    return changed;
  };
  if (lastDisplayRate > 0) quality.rate(lastDisplayRate);
  quality.capAutoFps(PROXIED_AUTO_FPS_CAP);
  chrome.attachQuality({ quality, words: qualityWords(), supportsSharp: rendererSupportsSharp });
}

function show(next) {
  state = next;
  document.getElementById("m").textContent = sentence;
  chrome.hideCard();
  chrome.setVisible(false);
  chrome.hideNotice();
  cancelAsk();
  // The sentence is for good: an open warning closes with no choice, and the offer is over.
  endRouteOffer();
}

// Recovery exhausted after an admitted session: preserve `#secret` (and tab state) and offer a
// Reconnect card instead of trapping the user on a dead-end text screen where Reload loses the link.
function showEndedRecoverable() {
  state = "ended";
  document.getElementById("m").textContent = "";
  canvas.style.visibility = "hidden";
  chrome.setVisible(false);
  chrome.hideNotice();
  cancelAsk();
  endRouteOffer();
  chrome.showCard(sentence, [{ label: "Reconnect", isPrimary: true, run: reconnect }]);
}

function refuse() {
  if (state === "picture" || state === "ended" || state === "refused") {
    return;
  }
  show("refused");
}

function showPicture() {
  if (state === "picture") {
    return;
  }
  state = "picture";
  sentence = DEFAULT_SENTENCE;
  document.getElementById("m").textContent = "";
  chrome.hideCard();
  canvas.style.visibility = "";
  chrome.setPresenting(true);
  keys.focusIfIdle();
}

function sizeCanvas(width, height) {
  const resized = pictureWidth !== width || pictureHeight !== height;
  const firstPicture = !hasPicture;
  hasPicture = true;
  pictureWidth = width;
  pictureHeight = height;
  if (firstPicture || resized || lastFit.pictureWidth !== width || lastFit.pictureHeight !== height) {
    fitCanvas({ redraw: Boolean(videoWorker) });
  }
}

// Automatic quality asks the host for no more pixels than the picture is shown in. The size is
// worked out from the window and the source's shape (the box fitCanvas gives a source-size
// picture), never from the canvas, whose box follows the shape of the picture on show: that
// shape moves by a pixel with each encoded size, which would flip the fit near a step and set the
// host re-encoding back and forth. The first ask of a session goes at once and the rest wait for
// a resize to settle (quality.fit).
let hasFit = false;
const PINCH_SETTLE_MS = 250;
let pinchTimer = null;
let activePinchTouches = 0;

// Startup viewport sent in the handshake so the host encodes at the right size and rate from
// frame 1, omitted when reconnecting in Manual mode.
function initialViewport() {
  if (quality?.requested().manual === true) return null;
  const rawWidth = Math.round(window.innerWidth);
  const rawHeight = Math.round(window.innerHeight);
  if (!Number.isFinite(rawWidth) || !Number.isFinite(rawHeight) || rawWidth < 1 || rawHeight < 1) {
    return null;
  }
  const width = Math.min(16384, rawWidth);
  const height = Math.min(16384, rawHeight);
  const capPermille = Math.round(maxAutoDpr() * 1000);
  const rawDpr = Math.round(pixelsPerLayoutPixel() * 1000);
  const dprPermille = Number.isFinite(rawDpr) ? Math.max(100, Math.min(capPermille, rawDpr)) : 1000;
  const roundedRate = Number.isFinite(lastDisplayRate) ? Math.round(lastDisplayRate) : 0;
  const rate = roundedRate >= 5 ? Math.min(240, roundedRate) : 0;
  return { width, height, dprPermille, displayRate: rate };
}

function feedFit(immediate = false) {
  const source = quality?.effective();
  if (!source?.native_width || !source?.native_height) return;
  const density = Math.round(pixelsPerLayoutPixel() * 1000) / 1000;
  const scale = Math.min(window.innerWidth / source.native_width, window.innerHeight / source.native_height);
  quality.fit(fitScale({
    nativeWidth: source.native_width,
    nativeHeight: source.native_height,
    shownWidth: Math.round(source.native_width * scale) * density,
    shownHeight: Math.round(source.native_height * scale) * density,
  }), immediate || !hasFit);
  hasFit = true;
}

function schedulePinchFit() {
  clearTimeout(pinchTimer);
  pinchTimer = null;
  if (activePinchTouches >= 2) return;
  pinchTimer = setTimeout(() => {
    pinchTimer = null;
    if (activePinchTouches < 2) {
      fitCanvas({ skipQualityFit: true });
      feedFit(true);
    }
  }, PINCH_SETTLE_MS);
}

// Automatic quality also asks for no more frames a second than the display shows, which the page
// measures from its own animation frames: only while it is visible (a hidden page's frames are
// throttled and say nothing), one measurement at a time, and no animation loop outside one.
const RATE_SAMPLES = 40;
const RESIZE_SETTLE_MS = 400;
let measurement = null;
let resizeTimer = null;
let lastDisplayRate = 0;

function measureRate() {
  if (
    measurement ||
    state === "ended" ||
    state === "refused" ||
    state === "disconnected" ||
    document.visibilityState !== "visible" ||
    typeof requestAnimationFrame !== "function"
  ) {
    return;
  }
  const run = { deltas: [], last: null };
  measurement = run;
  const step = (time) => {
    if (measurement !== run) return;
    if (state === "ended" || state === "refused" || state === "disconnected") {
      measurement = null;
      return;
    }
    if (run.last !== null) run.deltas.push(time - run.last);
    run.last = time;
    if (run.deltas.length < RATE_SAMPLES) {
      requestAnimationFrame(step);
      return;
    }
    measurement = null;
    lastDisplayRate = displayRate(run.deltas);
    quality?.rate(lastDisplayRate);
  };
  requestAnimationFrame(step);
}

// A measurement that spans a hidden period is dropped whole: its pending frame, when it comes,
// finds another measurement or none.
function stopMeasuringRate() {
  measurement = null;
}

function measureRateAfterResize() {
  clearTimeout(resizeTimer);
  resizeTimer = setTimeout(measureRate, RESIZE_SETTLE_MS);
}

function redrawPicture() {
  renderer?.redraw?.(quality?.filter() ?? "auto", lastDeviceWidth || undefined, lastDeviceHeight || undefined);
}

function syncWorkerDisplaySize() {
  if (!hasPicture || !videoWorker || lastDeviceWidth < 1 || lastDeviceHeight < 1) return;
  if (lastDeviceWidth !== lastWorkerDisplayWidth || lastDeviceHeight !== lastWorkerDisplayHeight) {
    lastWorkerDisplayWidth = lastDeviceWidth;
    lastWorkerDisplayHeight = lastDeviceHeight;
    videoWorker.postMessage({ type: "displaySize", width: lastDeviceWidth, height: lastDeviceHeight });
  }
}

// The picture is drawn as large as the window allows, keeping its shape, and centred on exact
// physical device pixels so fractional DPI scaling (125%/150%) never introduces subpixel blur.
// A click is read back in the picture's own pixels (pointer.js). Runs only when picture
// dimensions, window size, or display pixel ratio actually change — never on steady-state frames.
function fitCanvas({ skipQualityFit = false, redraw = true } = {}) {
  if (pictureWidth < 1 || pictureHeight < 1) {
    return;
  }
  const innerWidth = window.innerWidth;
  const innerHeight = window.innerHeight;
  if (!Number.isFinite(innerWidth) || !Number.isFinite(innerHeight) || innerWidth < 1 || innerHeight < 1) {
    return;
  }
  const dpr = trueDevicePixelRatio();
  if (
    lastFit.pictureWidth === pictureWidth
    && lastFit.pictureHeight === pictureHeight
    && lastFit.innerWidth === innerWidth
    && lastFit.innerHeight === innerHeight
    && lastFit.dpr === dpr
  ) {
    syncWorkerDisplaySize();
    if (!skipQualityFit) feedFit();
    return;
  }
  lastFit = { pictureWidth, pictureHeight, innerWidth, innerHeight, dpr };
  const availWidth = Math.max(1, Math.floor(innerWidth * dpr + 1e-6));
  const availHeight = Math.max(1, Math.floor(innerHeight * dpr + 1e-6));
  const scale = Math.min(availWidth / pictureWidth, availHeight / pictureHeight);
  const deviceWidth = Math.max(1, Math.min(availWidth, Math.round(pictureWidth * scale)));
  const deviceHeight = Math.max(1, Math.min(availHeight, Math.round(pictureHeight * scale)));
  const leftPx = Math.max(0, Math.floor((availWidth - deviceWidth) / 2));
  const topPx = Math.max(0, Math.floor((availHeight - deviceHeight) / 2));
  canvas.style.width = `${deviceWidth / dpr}px`;
  canvas.style.height = `${deviceHeight / dpr}px`;
  canvas.style.marginLeft = `${leftPx / dpr}px`;
  canvas.style.marginTop = `${topPx / dpr}px`;
  const deviceSizeChanged = deviceWidth !== lastDeviceWidth || deviceHeight !== lastDeviceHeight;
  lastDeviceWidth = deviceWidth;
  lastDeviceHeight = deviceHeight;
  if (videoWorker) {
    syncWorkerDisplaySize();
  } else if (hasPicture && redraw && deviceSizeChanged) {
    redrawPicture();
  }
  pointer?.invalidateRect();
  if (!skipQualityFit) feedFit();
}

// Nothing is drawn once the sentence is shown or the session is no longer the page's.
function isOver(session) {
  return current !== session || session.retired || state === "ended" || state === "refused";
}

function recordPainted(session, picture) {
  session.ledger.drew(picture.number);
  sizeCanvas(picture.width, picture.height);
  session.stats.drawn(performance.now(), picture.width, picture.height, picture.codec);
  const isFirstPicture = session.healthySince === null;
  session.healthySince ??= performance.now();
  if (recovery) {
    recovery.attempts = 0;
    if (performance.now() - session.healthySince >= HEALTHY_RESET_MS) recovery = null;
  }
  showPicture();
  if (isFirstPicture) measureRate();
}

// A JPEG bitmap or a decoded video frame, either drawn at the size its header gave.
function paint(session, image, picture) {
  if (isOver(session) || !session.ledger.isNewer(picture.number)) {
    return;
  }
  recordPainted(session, picture);
  if (videoWorker) {
    const transfer = typeof globalThis.ImageBitmap === "function" && image instanceof globalThis.ImageBitmap ? [image] : [];
    videoWorker.postMessage(
      {
        type: "drawBitmap",
        sessionId: session.workerSessionId ?? null,
        image,
        width: picture.width,
        height: picture.height,
      },
      transfer,
    );
    return;
  }
  renderer.draw(
    image,
    picture.width,
    picture.height,
    quality.filter(),
    lastDeviceWidth || undefined,
    lastDeviceHeight || undefined,
  );
}

function acknowledge(session, frame) {
  if (isOver(session) || session.socket.readyState !== WebSocket.OPEN) {
    return;
  }
  const bytes = session.tab.shown(frame);
  if (bytes && bytes.length > 0) {
    session.socket.send(bytes);
  }
}

function makePacer(session) {
  return createPacer({
    async decode(bytes) {
      const started = performance.now();
      const bitmap = await createImageBitmap(new Blob([bytes], { type: "image/jpeg" }));
      session.stats.decoded(performance.now() - started);
      return bitmap;
    },
    draw: (bitmap, picture) => paint(session, bitmap, picture),
    ledger: session.ledger,
    isOver: () => isOver(session),
    fail: () => end(session),
  });
}

// The one place that decides whether this session may try datagrams (spec §15): the session is on the route
// without the proxy, and could try them. It asks the session's own route, never the person's choice (handout spec
// §9.2): a session that fell back to the protected relay never asks for a carrier. Both choices, at connect and
// behind the offer in mid-session (each offered only where the browser and the relay can run the lane), narrow it
// here, and nowhere else.
function mayTryDatagrams(session) {
  return (session.route === UNPROXIED || canWebConnectDatagrams) && canTryDatagrams(session);
}

// What the session itself needs to try datagrams, whichever route it is on: video chosen and not on JPEG, and
// datagrams not Off. The offer in mid-session asks it too.
function canTryDatagrams(session) {
  return session.video !== null && !session.video.isOnJpeg() && !datagramCounts.isOff;
}

// A receipt on the stream `gap` ms after the one before, which was a chunk of the same frame (spec §13.6). Only
// while the offer may still be made, the page is visible and the picture shows.
function noteStall(session, gap, now) {
  if (routeOffer !== "waiting" || gap < STALL_MS || state !== "picture") return;
  if (document.visibilityState !== "visible" || now - gap < visibleSince) return;
  stalls = stalls.filter((at) => now - at <= STALL_WINDOW_MS);
  stalls.push(now);
  if (stalls.length >= STALLS_TO_OFFER && mayOfferRoute(session)) offerRoute();
}

function mayOfferRoute(session) {
  return routeOffer === "waiting" && route === PROXIED && !isOver(session) && state === "picture" && canTryDatagrams(session);
}

function offerRoute() {
  routeOffer = "shown";
  stalls = [];
  chrome.offerRoute(UNPROXIED_LABEL, () => {
    warnOfDirectRoute((...card) => {
      routeWarning = chrome.showCard(...card);
    }, routeChosen);
  });
}

// The person chose behind the warning. Declining is final for the page load. On a single relay, accepting changes
// the route under the session on its own socket: input stays on the stream, and what is held is let go first,
// cleanly. On a relay that hands the route out, both legs move, so the session is replaced (moveDirectly).
function routeChosen(chosen) {
  endRouteOffer();
  if (chosen !== UNPROXIED) return;
  route = UNPROXIED;
  // While the page reconnects the flip alone is enough: the next session asks for a handout, or its answer and
  // offer ask for a carrier.
  if (!current || current.retired) return;
  if (isHandoutMode) {
    moveDirectly(current);
    return;
  }
  keys.letGo(current);
  pointer.letGo();
  current.route = UNPROXIED;
  if (current.useTransportWorker && transportWorker) {
    transportWorker.postMessage({ type: "setRoute", sessionId: current.transportSessionId, isUnproxied: true });
  } else {
    current.lane.consider();
  }
}

// The move in mid-session on a relay that hands the route out (handout spec §9.7): the session goes on while the
// page asks, and is replaced only once there is a handout and it is still the page's. With no handout it stays,
// and the page says so; the person's choice stands, so its reconnects ask again.
function moveDirectly(session) {
  const ask = askForHandout((handout) => {
    moving = null;
    if (isOver(session)) return;
    if (handout) replaceSession(session, handout);
    else chrome.notify(FALLBACK_NOTICE, NOTICE_MS);
  });
  moving = { session, ask };
}

// The session's route changes under the person's hand: what is held is let go on its socket first, then it is
// retired and the next session starts, reconnecting, as a dropped one does. `handout` is the direct machine's,
// or null for the protected relay.
function replaceSession(session, handout) {
  keys.letGo(session);
  pointer.letGo();
  retire(session);
  pointer.reset();
  chrome.reset();
  chrome.setVisible(true);
  startSession(true, handout);
  showReconnecting();
}

// The switch back (handout spec §9.8): the protected route for the rest of the page load.
function useProtectedRoute(session) {
  if (isOver(session)) return;
  route = PROXIED;
  replaceSession(session, null);
}

function showDirectRoute(session) {
  routeShownFor = session;
  chrome.showRoute(DIRECT_INDICATOR, PROTECTED_LABEL, () => useProtectedRoute(session));
}

function syncP2pChrome(session) {
  if (isOver(session) || !session.p2p) return;
  const p2pState = session.p2p.state();
  if (!p2pState.hostSupported) {
    chrome.hideP2p();
    return;
  }
  if (!p2pState.userAllows) {
    chrome.setP2p({
      visible: true,
      badge: P2P_BADGE_RELAYED,
      isDirect: false,
      actionLabel: P2P_ENABLE_LABEL,
      onAction: () => {
        if (isOver(session)) return;
        session.p2p.requestEnable(chrome.showCard, chrome.hideCard);
      },
    });
    return;
  }
  const isDirect = session.lane.isDirectP2p();
  let badge = P2P_BADGE_RELAYED;
  if (isDirect) {
    badge = P2P_BADGE_DIRECT;
  } else if (!p2pState.hostConsentSeen) {
    badge = P2P_BADGE_WAITING_HOST;
  } else if (!p2pState.hostAllows) {
    badge = P2P_BADGE_HOST_OFF;
  } else if (p2pState.routeState === "connecting" || p2pState.routeState === "direct") {
    badge = P2P_BADGE_CONNECTING;
  } else if (p2pState.attemptFailed) {
    badge = P2P_BADGE_UNAVAILABLE;
  }
  chrome.setP2p({
    visible: true,
    badge,
    isDirect,
    actionLabel: isDirect ? P2P_REVOKE_LABEL : P2P_TURN_OFF_LABEL,
    onAction: () => {
      if (isOver(session)) return;
      session.p2p.revoke();
    },
  });
}

// Asks the protected relay for a handout, and calls `answered` once with it, or with null for no handout: a
// `no-handout`, an answer that is not a 200 handout of the right form, a failed ask, or none within
// HANDOUT_ASK_WAIT_MS. Answers `{ cancel }`: once cancelled the request is given up and nothing is called.
function askForHandout(answered) {
  const controller = new AbortController();
  let isSettled = false;
  let timer = null;
  const settle = (handout) => {
    if (isSettled) return;
    isSettled = true;
    clearTimeout(timer);
    answered(handout);
  };
  timer = setTimeout(() => {
    settle(null);
    controller.abort();
  }, HANDOUT_ASK_WAIT_MS);
  fetchHandout(controller.signal).then(settle, () => settle(null));
  return {
    cancel() {
      if (isSettled) return;
      isSettled = true;
      clearTimeout(timer);
      controller.abort();
    },
  };
}

async function fetchHandout(signal) {
  const { url, init } = handoutAsk(origin, id, signal);
  const response = await globalThis.fetch(url, init);
  if (response.status !== 200) return null;
  return readHandout(await response.text(), { isSecure, id, isRig });
}

function cancelAsk() {
  asking?.cancel();
  asking = null;
}

// Starts the page's next session (handout spec §9.3, §9.6): where the person chose the direct route on a relay
// that hands it out, the page asks for a handout first, each time, and dials the direct machine with it; otherwise,
// and when there is none, the protected relay.
function connect(replacement) {
  ensureVideoRenderer();
  if (!isHandoutMode || route !== UNPROXIED) {
    startSession(replacement);
    return;
  }
  state = replacement ? "reconnecting" : "opening";
  if (!replacement) showConnecting();
  asking = askForHandout((handout) => {
    asking = null;
    if (handout) startSession(replacement, handout);
    else startFallback(replacement);
  });
}

// Whether `session` is a direct attempt still waiting for its host's first message: until then every failure but
// billing's refusal falls back, and after it none does.
function isDirectAttempt(session) {
  return session.ticket !== null && !session.hasHostSpoken;
}

// The direct attempt failed (§9.5): the page goes on over the protected relay with a new session in the same state,
// keeps the person's choice, and says so. It never tries direct again within the attempt.
function fallBack(session) {
  const { replacement } = session;
  retire(session);
  startFallback(replacement);
}

function startFallback(replacement) {
  startSession(replacement);
  chrome.notify(FALLBACK_NOTICE, NOTICE_MS);
}

// The direct machine's socket is given `delay` to open, and then, once open, to bring the host's first message.
function waitForDirect(session, delay) {
  clearTimeout(session.directTimer);
  session.directTimer = setTimeout(() => {
    session.directTimer = null;
    if (!isOver(session) && isDirectAttempt(session)) fallBack(session);
  }, delay);
}

function endRouteOffer() {
  if (routeOffer === "shown") {
    chrome.hideCard(routeWarning);
    chrome.withdrawRoute();
  }
  routeWarning = null;
  routeOffer = "over";
}

function cancelPreflight(session) {
  session?.preflight?.cancel();
  if (session) session.preflight = null;
}

function retire(session) {
  if (!session || session.retired) return;
  // Held keys and active microphone are let go while the socket and the tab are still there.
  keys.letGo(session);
  session.mic?.stop({ emitPause: true, sendOff: true });
  session.mic = null;
  lastInputHintAt = -Infinity;
  session.retired = true;
  session.isGranted = false;
  keys.sync();
  // A move asked for this session, and the indicator of its route, go with it.
  if (moving?.session === session) {
    moving.ask.cancel();
    moving = null;
  }
  if (routeShownFor === session) {
    routeShownFor = null;
    chrome.hideRoute();
  }
  clearDeadline(session);
  cancelPasswordWorker(session);
  clearTimeout(session.feedbackTimer);
  clearTimeout(session.diagnosticsTimer);
  session.diagnosticsTimer = null;
  clearTimeout(session.directTimer);
  cancelPreflight(session);
  cursor.reset();
  session.p2p?.close();
  resetP2pStats(session);
  chrome.hideP2p();
  session.lane?.close();
  session.video?.stop();
  session.sound?.stop();
  session.socket?.close();
  session.tab?.free();
  session.tab = null;
}

function end(session) {
  if (current !== session || session.retired) return;
  clearTimeout(retryTimer);
  retryTimer = null;
  pointer.reset();
  retire(session);
  show(state === "picture" || state === "reconnecting" ? "ended" : "refused");
}

function recoverySchedule() {
  return hasBeenAdmitted ? ADMITTED_BACKOFF_MS : INITIAL_BACKOFF_MS;
}

function resumeRecovery(prompt = false) {
  // A recovery attempt that is asking for its handout is under way.
  if (state !== "reconnecting" || !current?.retired || asking !== null) return;
  const schedule = recoverySchedule();
  if (!recovery || recovery.attempts >= schedule.length) {
    if (hasBeenAdmitted) showEndedRecoverable();
    else show("ended");
    return;
  }
  if (document.visibilityState !== "visible") return;
  if (retryTimer !== null) {
    if (!prompt) return;
    clearTimeout(retryTimer);
    retryTimer = null;
  }
  const delay = prompt ? schedule[0] : schedule[Math.min(recovery.backoff, schedule.length - 1)];
  retryTimer = setTimeout(() => {
    retryTimer = null;
    if (state !== "reconnecting") return;
    if (document.visibilityState === "visible") {
      recovery.attempts += 1;
      recovery.backoff += 1;
      connect(true);
    }
  }, delay);
}

// The page package can still be loading when a first connection starts or drops, and its words
// throw until it has loaded: the sentence waits for it, and connecting/recovery do not.
function showStatusWhenReady(expectedState, readSentence, fallback = null) {
  const put = () => {
    if (state === expectedState) document.getElementById("m").textContent = readSentence();
  };
  if (isPackageReady) {
    put();
  } else {
    if (fallback !== null && state === expectedState) {
      document.getElementById("m").textContent = fallback;
    }
    packageLoaded.then((isLoaded) => isLoaded && put());
  }
}

function showConnecting() {
  showStatusWhenReady("opening", connectingSentence, "Connecting…");
}

function showReconnecting() {
  showStatusWhenReady("reconnecting", reconnectingSentence, "Reconnecting…");
}

function transportClosed(session, event) {
  if (isOver(session)) return;
  const code = event?.code;
  diagnostics.recordEvent("transport_closed", { code });
  // A link billing refused opens nothing however often it is dialled.
  if (!web && code === GUEST_CLOSE_REFUSED) {
    end(session);
    return;
  }
  // A direct attempt that closed, or could not be made, before its host's first message falls back.
  if (isDirectAttempt(session)) {
    fallBack(session);
    return;
  }
  if (web) {
    if (code === WEB_CLOSE_OFFLINE) sentence = webSentence("offline");
    else if (code === WEB_CLOSE_BUSY) sentence = webSentence("busy");
  }
  // A Web Connect relay closes a browser it refuses before pairing it with its own codes, and
  // each new attempt would ask for a new grant and spend a password try. Auth/billing refusals
  // (4001/4003) are always fatal — including on mid-session reconnects — while transient pre-pair
  // closes (4004/4029/1006) stop without auto-retrying and offer a manual Reconnect button.
  if (web && !session.admitted && WEB_CLOSE_FATAL.has(code)) {
    end(session);
    return;
  }
  if (web && !session.admitted && !session.replacement) {
    clearTimeout(retryTimer);
    retryTimer = null;
    pointer.reset();
    retire(session);
    showEndedRecoverable();
    return;
  }
  // A password-protected Web Connect recovery that already sent message 1 and dropped mid-handshake
  // (not a pre-pair relay close) may have spent a password try: stop auto-retrying so we never
  // burn the host's 5-try lockout, and let the person tap Reconnect explicitly.
  if (web && session.replacement && !session.admitted && session.awaitsPassword && session.hasGreeted && !WEB_PREPAIR_CLOSES.has(code)) {
    clearTimeout(retryTimer);
    retryTimer = null;
    pointer.reset();
    retire(session);
    showEndedRecoverable();
    return;
  }
  recovery ??= { attempts: 0, backoff: 0 };
  if (session.mic?.isActive?.()) wasMicActiveBeforeReconnect = true;
  retire(session);
  pointer.reset();
  chrome.reset();
  chrome.setVisible(true);
  state = "reconnecting";
  resumeRecovery();
  showReconnecting();
}

function chooseCodec(session, codec) {
  if (isOver(session) || session.socket.readyState !== WebSocket.OPEN) {
    return;
  }
  session.activeCodec = codec === JPEG ? null : codec;
  diagnostics.recordEvent("codec_change", { codec });
  session.socket.send(session.tab.choose(codec));
  // The stream's media deadline runs only while video is on the stream (§12.2).
  if (codec !== JPEG && session.reception === null && !session.lane.isOnDatagrams()) waitForMedia(session);
}

// The codecs the page may use, best first: the wire crate's choice of what the host offered and
// the browser decodes, then its choice again without the codec just named, and so on until
// JPEG, which needs no choosing. A video that fails falls back along it.
function codecChain(offer, decodes) {
  const can = { ...decodes };
  const chain = [];
  const pick = () => pickCodec(offer, can.h264, can.hevc, can.av1);
  const names = { [H264]: "h264", [HEVC]: "hevc", [AV1]: "av1" };
  for (let codec = pick(); codec !== JPEG; codec = pick()) {
    chain.push(codec);
    can[names[codec]] = false;
  }
  return chain;
}

function syncPointerLockControl(session) {
  const canLock = Boolean(session && !isOver(session) && session.isGranted && session.tab?.offersPointer?.());
  chrome.setPointerLockAvailable(canLock, pointer.isRelativeMode());
  const canKeyboard = Boolean(session && !isOver(session) && session.isGranted && session.offersKeys);
  chrome.setKeyboardAvailable(canKeyboard);
}

// The host makes its offer once, before its first frame: the video codecs it can send besides
// JPEG, and sound. The page chooses the first video codec of its own order that the browser
// decodes (skipping the redundant Choose when message 3 already pre-negotiated it); where there
// is none it sends nothing, and the host goes on in JPEG. Sound waits for the person (or
// auto-unlocks on the first canvas interaction in Web Connect).
function offered(session, offer, offersSound, offersKeys) {
  session.offersKeys = offersKeys === true;
  keys.sync();
  syncPointerLockControl(session);
  syncMicChrome(session);
  quality.capability((offer & 0x40) !== 0);
  chrome.setQualityCapability((offer & 0x40) !== 0);
  const applyOffer = (decodes) => {
    const codecs = codecChain(offer, decodes);
    if (codecs.length === 0 || isOver(session) || session.socket.readyState !== WebSocket.OPEN) {
      return;
    }
    if (videoWorker) {
      const sessionId = ++nextWorkerSession;
      session.workerSessionId = sessionId;
      session.videoState = { isWaitingForKey: false, isOnJpeg: false, codec: codecs[0] };
      session.workerVideoStats = {
        decodeQueueSize: 0,
        held: 0,
        heldAgeMs: 0,
        presentWaitMs: 0,
        presentDrops: 0,
        queueFlushes: 0,
        keyFlushes: 0,
        recovers: 0,
        jitterMs: 0,
      };
      videoWorker.postMessage({ type: "start", sessionId, codecs, h264Hardware: decodes.h264Hardware });
      session.video = {
        waitingForKey: () => session.videoState.isWaitingForKey && !session.videoState.isOnJpeg,
        isOnJpeg: () => session.videoState.isOnJpeg,
        stats: () => ({ ...session.workerVideoStats }),
        push(frame) {
          if (frame.key && frame.format === session.videoState.codec) {
            session.videoState.isWaitingForKey = false;
          }
          const { bytes } = frame;
          const canTransfer =
            bytes instanceof Uint8Array &&
            bytes.buffer instanceof ArrayBuffer &&
            bytes.byteOffset === 0 &&
            bytes.byteLength === bytes.buffer.byteLength;
          const message = {
            type: "frame",
            sessionId,
            frame: frame.number,
            width: frame.width,
            height: frame.height,
            key: frame.key,
            format: frame.format,
            codec: frame.codec,
            bytes,
          };
          if (canTransfer) videoWorker.postMessage(message, [bytes.buffer]);
          else videoWorker.postMessage(message);
        },
        pageHidden() {
          videoWorker.postMessage({ type: "hidden", hidden: true });
        },
        noteInput() {
          videoWorker.postMessage({ type: "input" });
        },
        stop() {
          videoWorker.postMessage({ type: "reset", sessionId });
        },
      };
    } else {
      session.video = createVideo({
        Decoder: globalThis.VideoDecoder,
        Chunk: globalThis.EncodedVideoChunk,
        codecs,
        h264Hardware: decodes.h264Hardware,
        ledger: session.ledger,
        draw: (frame, picture) => paint(session, frame, picture),
        choose: (codec) => chooseCodec(session, codec),
        stats: session.stats,
        now: () => performance.now(),
        isOver: () => isOver(session),
        fail: () => end(session),
        requestFrame: (callback) => requestAnimationFrame(callback),
        isVisible: () => document.visibilityState === "visible",
        // While video is on datagrams a failure asks the host for a key frame through the lane (RECOVER).
        decodeFailed: (frame) => session.lane.decodeFailed(frame),
      });
    }
    const preNegotiated =
      typeof session.tab?.preNegotiatedCodec === "function" ? session.tab.preNegotiatedCodec() : undefined;
    if (preNegotiated !== codecs[0]) {
      try {
        chooseCodec(session, codecs[0]);
      } catch (_error) {
        if (session.socket.readyState > WebSocket.OPEN) transportClosed(session);
        else end(session);
        return;
      }
    } else {
      session.activeCodec = preNegotiated === JPEG ? null : preNegotiated;
    }
    session.lane.consider();
  };
  if (resolvedDecodesVideo !== null) {
    applyOffer(resolvedDecodesVideo);
  } else {
    decodesVideo.then(applyOffer);
  }
  if (offersSound) {
    decodesSound.then((isDecoded) => {
      if (isDecoded && !isOver(session)) {
        offerSound(session);
      }
    });
  }
}

// A browser plays nothing before a gesture. On Guest Links the sound control is the page's offer;
// on Web Connect sound auto-unlocks on the first canvas interaction and is controlled from the
// toolbar mute toggle instead of a separate corner badge.
function offerSound(session) {
  session.sound = createSound({
    Decoder: globalThis.AudioDecoder,
    Chunk: globalThis.EncodedAudioChunk,
    Context: globalThis.AudioContext,
    onAecLoopbackChange: (active) => session.mic?.onSoundAecLoopbackChange?.(active),
    listen: () => {
      if (session.socket.readyState === WebSocket.OPEN) {
        session.socket.send(session.tab.listen());
      }
    },
  });
  session.sound.setMuted(isSoundMuted);
  const turnOn = () => {
    if (isOver(session) || session.soundStarted) {
      return;
    }
    try {
      session.soundStarted = true;
      wantsSound = true;
      session.sound.setMuted(isSoundMuted);
      session.sound.turnOn();
      session.mic?.syncAecLoopback?.();
    } catch (_error) {
      end(session);
    }
  };
  session.mic?.syncAecLoopback?.();
  session.turnOnSound = turnOn;
  if (web) {
    chrome.setSoundToggle(true, isSoundMuted);
    if (wantsSound && !isSoundMuted) turnOn();
  } else if (wantsSound) {
    turnOn();
  } else {
    chrome.offerSound(turnOn);
  }
}

function unlockWebSoundOnGesture() {
  const session = current;
  if (!session || isOver(session)) return;
  if (session.soundStarted) {
    if (!isSoundMuted) session.sound?.resume?.();
    return;
  }
  if (!web || isSoundMuted || !session.turnOnSound) return;
  session.turnOnSound();
}

// The hello goes once the socket is open and the tab exists, whichever comes last.
function greet(session) {
  if (!session.isOpen || !session.tab || session.hasGreeted || isOver(session)) {
    return;
  }
  session.hasGreeted = true;
  // A Web Connect relay reads the grant before anything else (docs/web-connect.md). With a
  // connection password, the hello carries the password's first message.
  if (session.grant) session.socket.send(session.grant);
  session.socket.send(session.tab.hello());
  armDeadline(session, INITIAL_MEDIA_MS);
}

// Dedicated worker for Web Connect's 64 MiB Argon2id OPAQUE KDF so UI/touch events never stall.
// Scoped per session so retiring an old session can never terminate a newer session's worker, and
// always terminated on completion or error to release its 64 MiB WASM heap.
let passwordWorkerFailed = false;
let nextPasswordId = 1;
let passwordAskSeq = 0;

function terminatePasswordWorker(session) {
  if (!session) return;
  const worker = session.passwordWorker;
  session.passwordWorker = null;
  session.passwordWorkerId = null;
  for (const wait of session.passwordPending.values()) wait.reject("cancelled");
  session.passwordPending.clear();
  try {
    worker?.terminate?.();
  } catch (_error) {
    // Ignore double-terminate errors.
  }
}

function ensurePasswordWorker(session) {
  if (
    !session ||
    isOver(session) ||
    passwordWorkerFailed ||
    typeof globalThis.Worker !== "function" ||
    typeof WebPassword?.prototype?.finish !== "function" ||
    typeof GuestTab?.startWebWithRequest !== "function"
  ) {
    return null;
  }
  if (session.passwordWorker) return session.passwordWorker;
  let worker = null;
  try {
    worker = new globalThis.Worker(new URL("./password-worker.js", import.meta.url), { type: "module" });
    worker.onmessage = ({ data }) => {
      if (session.passwordWorker !== worker) return;
      const wait = data ? session.passwordPending.get(data.id) : null;
      if (!wait) return;
      session.passwordPending.delete(data.id);
      if (data.type === "error") {
        wait.reject(data.code ?? "refused");
      } else {
        wait.resolve(data);
      }
    };
    worker.onerror = () => {
      passwordWorkerFailed = true;
      if (session.passwordWorker === worker) {
        session.passwordWorker = null;
        session.passwordWorkerId = null;
        for (const wait of session.passwordPending.values()) wait.reject("worker");
        session.passwordPending.clear();
      }
      try {
        worker.terminate?.();
      } catch (_error) {
        // Ignore double-terminate errors.
      }
    };
    session.passwordWorker = worker;
    return worker;
  } catch (_error) {
    try {
      worker?.terminate?.();
    } catch (_terminateError) {
      // Ignore cleanup errors.
    }
    passwordWorkerFailed = true;
    return null;
  }
}

function passwordWorkerRpc(session, message, transfer = []) {
  const worker = ensurePasswordWorker(session);
  if (!worker) return Promise.reject("unsupported");
  const id = message.id ?? nextPasswordId++;
  return new Promise((resolve, reject) => {
    session.passwordPending.set(id, { resolve, reject });
    try {
      worker.postMessage({ ...message, id }, transfer);
    } catch (_error) {
      session.passwordPending.delete(id);
      passwordWorkerFailed = true;
      terminatePasswordWorker(session);
      reject("worker");
    }
  });
}

function cancelPasswordWorker(session) {
  if (!session?.passwordWorker && !session?.passwordWorkerId) return;
  const id = session.passwordWorkerId;
  session.passwordWorkerId = null;
  if (id !== null && id !== undefined) {
    session.passwordPending.delete(id);
    try {
      session.passwordWorker?.postMessage({ type: "cancel", id });
    } catch (_error) {
      // Ignore cleanup errors.
    }
  }
  terminatePasswordWorker(session);
}

// The host's answer to the password's first message: runs the 64 MiB Argon2id KDF in
// password-worker.js when Web Workers are available (falling back to main-thread WASM otherwise),
// applies the derived PSK, and sends the last OPAQUE message.
function finishPasswordError(session, error) {
  chrome.hideCard();
  if (error === WRONG_PASSWORD) {
    typedPassword = null;
    retire(session);
    askPassword(PASSWORD_WRONG);
  } else {
    sentence = error === PAUSED_PASSWORD ? PASSWORD_PAUSED : WEB_REFUSAL;
    end(session);
  }
}

function passwordAnswered(session, answer) {
  clearDeadline(session);
  chrome.showCard(PASSWORD_CHECKING, []);
  if (session.passwordWorkerId) {
    const id = session.passwordWorkerId;
    session.passwordWorkerId = null;
    const answerCopy = new Uint8Array(answer);
    const grantCopy = new Uint8Array(session.grant);
    passwordWorkerRpc(
      session,
      { type: "finish", id, answer: answerCopy, grant: grantCopy },
      [answerCopy.buffer, grantCopy.buffer],
    ).then(
      ({ last, psk }) => {
        terminatePasswordWorker(session);
        if (isOver(session)) {
          psk?.fill?.(0);
          return;
        }
        if (session.useTransportWorker && transportWorker) {
          const pskBytes = new Uint8Array(psk);
          const lastBytes = new Uint8Array(last);
          psk?.fill?.(0);
          transportWorker.postMessage(
            { type: "applyWebPsk", sessionId: session.transportSessionId, psk: pskBytes, last: lastBytes },
            [pskBytes.buffer, lastBytes.buffer],
          );
          return;
        }
        try {
          session.tab.applyWebPsk(psk);
        } catch (error) {
          finishPasswordError(session, error);
          return;
        } finally {
          psk?.fill?.(0);
        }
        chrome.hideCard();
        session.socket.send(last);
        armDeadline(session, INITIAL_MEDIA_MS);
      },
      (error) => {
        terminatePasswordWorker(session);
        if (isOver(session)) return;
        finishPasswordError(session, error);
      },
    );
    return;
  }
  setTimeout(() => {
    if (isOver(session)) return;
    let last;
    try {
      last = session.tab.passwordAnswer(answer);
    } catch (error) {
      finishPasswordError(session, error);
      return;
    }
    chrome.hideCard();
    session.socket.send(last);
    armDeadline(session, INITIAL_MEDIA_MS);
  }, 0);
}

// Asks for the connection password, then starts a session with it.
function askPassword(text) {
  const seq = ++passwordAskSeq;
  document.getElementById("m").textContent = "";
  chrome.setVisible(false);
  chrome.askPassword(text, async (typed) => {
    if (seq !== passwordAskSeq) return;
    if (!isPackageReady) {
      chrome.showCard(PASSWORD_CHECKING, []);
      const loaded = await packageLoaded;
      if (seq !== passwordAskSeq) return;
      if (!loaded) {
        refuse();
        return;
      }
    }
    let check = null;
    try {
      check = WebPassword.start(typed);
    } catch (_error) {
      askPassword(PASSWORD_LENGTH);
      return;
    }
    check.free();
    typedPassword = typed;
    chrome.hideCard();
    chrome.reset();
    chrome.setVisible(true);
    startSession();
  });
}

function clearDeadline(session) {
  clearTimeout(session.deadline);
  session.deadline = null;
  session.deadlineAt = null;
  session.timerAt = null;
}

function maxReceiveGap(session) {
  let max = 0;
  for (let i = 0; i < session.receiveGapCount; i += 1) {
    if (session.receiveGaps[i] > max) max = session.receiveGaps[i];
  }
  return max;
}

function armDeadline(session, delay, now = performance.now()) {
  const due = now + delay;
  session.deadlineAt = due;
  if (session.deadline !== null && session.timerAt !== null && session.timerAt <= due) {
    return;
  }
  clearTimeout(session.deadline);
  session.timerAt = due;
  session.deadline = setTimeout(() => {
    session.deadline = null;
    session.timerAt = null;
    if (isOver(session)) return;
    const currentNow = performance.now();
    if (session.deadlineAt !== null && currentNow < session.deadlineAt) {
      armDeadline(session, session.deadlineAt - currentNow, currentNow);
      return;
    }
    session.deadlineAt = null;
    waitRanOut(session);
  }, Math.max(0, delay));
}

// A deadline ran out. A page never let in whose hello went unanswered is waiting on a link that
// is over, so it ends; any other wait is a transport that went quiet and is recovered.
function waitRanOut(session) {
  if (!hasBeenAdmitted && session.hasGreeted && !isOver(session)) {
    end(session);
    return;
  }
  transportClosed(session);
}

// `reception.isChunk` says whether the receipt the wait counts from was a chunk of a frame still in progress, so
// that a wait for the first chunk (a key frame after a choice of codec, or the first media) is never a stall.
function waitForMedia(session) {
  const now = performance.now();
  session.reception = { last: now, isChunk: false };
  armDeadline(session, Math.max(INITIAL_MEDIA_MS, 4 * maxReceiveGap(session)), now);
}

function receivedMedia(session, isChunk) {
  const now = performance.now();
  const gap = session.reception === null ? 0 : now - session.reception.last;
  if (gap > 0) {
    session.receiveGaps[session.receiveGapAt] = gap;
    session.receiveGapAt = (session.receiveGapAt + 1) & 7;
    if (session.receiveGapCount < 8) session.receiveGapCount += 1;
  }
  if (session.reception?.isChunk) noteStall(session, gap, now);
  session.reception = { last: now, isChunk };
  armDeadline(session, Math.max(MEDIA_IDLE_MS, 4 * maxReceiveGap(session)), now);
}

function completedMedia(session) {
  if (session.reception !== null) receivedMedia(session, false);
  session.reception = null;
  clearDeadline(session);
}

function scheduleFeedback(session) {
  if (isOver(session) || !session.tab?.hasFeedback() || session.feedbackTimer !== null) return;
  const due = session.lastFeedbackAt === null ? 0 : Math.max(0, session.lastFeedbackAt + FEEDBACK_EVERY_MS - performance.now());
  session.feedbackTimer = setTimeout(() => {
    session.feedbackTimer = null;
    if (isOver(session) || session.socket.readyState !== WebSocket.OPEN) return;
    if (session.socket.bufferedAmount > 0) {
      session.lastFeedbackAt = performance.now();
    } else {
      const bytes = session.tab.takeFeedback();
      if (bytes?.length) {
        session.socket.send(bytes);
        session.lastFeedbackAt = performance.now();
      }
    }
    scheduleFeedback(session);
  }, due);
}

function receive(session, event) {
  if (isOver(session)) {
    return;
  }
  // The relay's text messages (spec §13.1) are read only while an ask is outstanding, and never reach the
  // tab: it reads bytes of the Noise stream.
  if (typeof event.data === "string") {
    session.lane.text(event.data);
    return;
  }
  const bytes = new Uint8Array(event.data);
  session.stats.received(bytes.length, performance.now());
  // The host's first message: from here on a direct session is the session, and nothing more falls back.
  session.hasHostSpoken = true;
  clearTimeout(session.directTimer);
  session.directTimer = null;
  if (session.awaitsPassword) {
    session.awaitsPassword = false;
    // A computer whose connection password was cleared after this page loaded replies with the
    // single-byte PasswordNotNeeded frame ([3]); drop the stale flag and reconnect without a password.
    if (web && !session.admitted && bytes.length === 1 && bytes[0] === 3) {
      web.password = false;
      typedPassword = null;
      retire(session);
      chrome.hideCard();
      chrome.reset();
      chrome.setVisible(true);
      startSession();
      return;
    }
    passwordAnswered(session, bytes);
    return;
  }
  // A computer that got a connection password after this page was made says so, and the
  // page asks for it.
  if (web && !session.admitted && GuestTab.isPasswordNeeded(bytes)) {
    web.password = true;
    typedPassword = null;
    retire(session);
    askPassword(PASSWORD_ASK);
    return;
  }
  if (!session.tab) {
    end(session);
    return;
  }
  const step = session.tab.take(bytes);
  try {
    handle(session, step);
    scheduleFeedback(session);
  } finally {
    step.free();
  }
}

// A video frame, from the stream or from datagrams, to the decoder: the ledger is told it was received, and
// says Shown for it the same way whichever path it came by.
function handOnVideo(session, step) {
  session.ledger.received(step.frame);
  session.video.push({
    number: step.frame,
    width: step.width,
    height: step.height,
    key: step.key,
    format: step.videoCodec,
    codec: step.codec,
    bytes: step.video(),
  });
}

// One Opus packet, from the stream or from datagrams, to the player. Playout keeps the greatest seq it has
// handed on from either path and drops one at or below it, never as an error (spec §5.7). Answers whether the
// sound is on: the stream's packet for a page that never listened ends the session, a datagram's does not.
function playSound(session, step) {
  const seq = step.soundSeq;
  if (typeof seq === "number") {
    if (session.lastSoundSeq !== null && seq <= session.lastSoundSeq) return true;
    session.lastSoundSeq = seq;
  }
  return session.sound?.push({ bytes: step.sound(), reset: step.reset, pause: step.pause });
}

function handle(session, step) {
  switch (step.kind) {
    case StepKind.PaceStats:
      session.paceStats = diagnostics.updatePaceStats(step);
      return;
    case StepKind.Send:
      session.handshakeSentAt = performance.now();
      session.socket.send(step.reply());
      return;
    case StepKind.Answer:
      if (session.handshakeSentAt !== null) {
        const rttMs = performance.now() - session.handshakeSentAt;
        session.handshakeSentAt = null;
        if (Number.isFinite(rttMs) && rttMs > 0) {
          session.handshakeRttMs = rttMs;
          session.tab?.setDatagramSrttUs?.(Math.round(rttMs * 1000));
        }
      }
      session.admitted = true;
      hasBeenAdmitted = true;
      diagnostics.recordEvent("admitted", { input: Boolean(step.input) });
      if (isStatsPopoverOpen) {
        syncDiagnosticsMode(session);
        scheduleDiagnosticsSample(session);
      }
      waitForMedia(session);
      session.isGranted = step.input;
      chrome.setInput(step.input);
      keys.sync();
      syncPointerLockControl(session);
      syncMicChrome(session);
      if (isHandoutMode && session.route === UNPROXIED) showDirectRoute(session);
      session.p2p?.onHostReady();
      session.lane.consider();
      return;
    case StepKind.Receiving:
      receivedMedia(session, true);
      return;
    case StepKind.Jpeg: {
      completedMedia(session);
      // A host that numbers its pictures is told when they are done; an older one is not.
      const number = typeof step.frame === "number" ? step.frame : undefined;
      session.ledger.received(number);
      session.pacer.push({ number, width: step.width, height: step.height, codec: "JPEG", bytes: step.jpeg() });
      return;
    }
    case StepKind.Offer:
      offered(session, step.offered, step.offersSound, step.offersKeys);
      return;
    case StepKind.OfferExt:
      if (
        step.offersCursor
        && session.isGranted
        && globalThis.matchMedia?.("(any-pointer: fine)")?.matches !== false
        && session.socket.readyState === WebSocket.OPEN
        && typeof session.tab.cursorMode === "function"
      ) {
        try {
          session.socket.send(session.tab.cursorMode(true));
          cursor.activate();
        } catch (_error) {
          end(session);
          return;
        }
      }
      if (step.offersDiagnostics) {
        session.offersDiagnostics = true;
        syncDiagnosticsMode(session);
      }
      if (step.offersMicrophone) {
        const mic = ensureMic(session);
        const reconnectedFromLive = wasMicActiveBeforeReconnect && session.replacement;
        wasMicActiveBeforeReconnect = false;
        mic?.onOffered(session.tab?.micState?.(), { reconnectedFromLive });
      }
      return;
    case StepKind.MicState:
      ensureMic(session)?.onHostState(step.micState, step.micAccepts10ms);
      return;
    case StepKind.CursorKeyword:
      cursor.keyword(step.cursorKeyword);
      return;
    case StepKind.CursorShape:
      cursor.shape({
        id: step.cursorId,
        width: step.width,
        height: step.height,
        hotspotX: step.cursorHotspotX,
        hotspotY: step.cursorHotspotY,
        scale: step.cursorScale,
        png: step.cursorPng(),
      });
      return;
    case StepKind.CursorUse:
      cursor.use(step.cursorId);
      return;
    case StepKind.CursorHidden:
      cursor.hidden();
      return;
    case StepKind.QualityState: {
      const qs = {
        serial: step.qualitySerial,
        native_width: step.qualityNativeWidth,
        native_height: step.qualityNativeHeight,
        width: step.qualityWidth,
        height: step.qualityHeight,
        fps: step.qualityFps,
        bitrate_kbps: step.qualityBitrateKbps,
        audio: step.qualityAudio,
      };
      quality.receive(qs);
      const qKey = `${qs.width}x${qs.height}@${qs.fps}:${qs.bitrate_kbps}`;
      if (qKey !== session.lastQualityKey) {
        session.lastQualityKey = qKey;
        diagnostics.recordEvent("quality_state", qs);
      }
      chrome.setQualityState(quality.effective());
      feedFit();
      return;
    }
    case StepKind.Video:
      completedMedia(session);
      // A host sends video only to a page that chose it.
      if (!session.video) {
        end(session);
        return;
      }
      handOnVideo(session, step);
      if (session.video.waitingForKey() && session.reception === null) waitForMedia(session);
      return;
    case StepKind.Sound:
      // A host sends sound only to a page that listens.
      if (!playSound(session, step)) {
        end(session);
      }
      return;
    case StepKind.LaneAnswered:
      session.lane.answered();
      return;
    case StepKind.LaneRefused:
      diagnostics.recordEvent("lane_refused", { reason: step.laneReason });
      session.lane.refused(step.laneReason);
      return;
    case StepKind.LaneKeysFailed:
      session.lane.keysFailed(step.reply());
      return;
    case StepKind.LaneSwitched:
      session.lane.switched();
      if (session.lane.isDirectP2p()) pollP2pStats(session);
      diagnostics.recordEvent("carrier_switch", {
        path: session.lane.isDirectP2p() ? "p2p" : "wt",
        localType: session.p2pStats?.localType,
        remoteType: session.p2pStats?.remoteType,
      });
      return;
    case StepKind.LaneEnded:
      session.lane.ended(step.laneFrom !== undefined, step.laneReason);
      diagnostics.recordEvent("lane_ended", { reason: step.laneReason });
      return;
    case StepKind.P2pConsent:
      session.p2p?.onHostConsent(step.p2pAllow);
      return;
    case StepKind.P2pRtcSignal:
      session.p2p?.onHostSignal({
        attemptId: step.p2pAttemptId,
        kind: step.p2pSignalKind,
        payload: step.p2pSignalPayload,
      });
      return;
    case StepKind.Pending:
    case StepKind.Pointer:
      return;
    default:
      end(session);
  }
}

// `handout` is the direct machine's, from the relay, for a session on the direct route; without one the session
// dials its own relay.
function startSession(replacement = false, handout = null) {
  ensureVideoRenderer();
  isUserDisconnected = false;
  if (!replacement) {
    hasBeenAdmitted = false;
    sentence = DEFAULT_SENTENCE;
  }
  const canOffloadWeb = !web || typeof globalThis.crypto?.subtle?.generateKey === "function";
  const useTransportWorker = Boolean(transportWorker && !transportWorkerFailed && canOffloadWeb);
  const transportSessionId = useTransportWorker ? ++nextTransportSession : null;
  const session = {
    // The route the session is on (handout spec §9.2): in handout mode the direct route only through a handout,
    // and on a single relay the one chosen.
    route: handout ? UNPROXIED : isHandoutMode ? PROXIED : route,
    url: handout?.url ?? wsUrl,
    // The bytes the direct machine reads first, and whether the host has spoken on this session's socket.
    ticket: handout?.ticket ?? null,
    hasHostSpoken: false,
    directTimer: null,
    socket: null,
    tab: null,
    useTransportWorker,
    transportSessionId,
    transportProxy: null,
    transportSessionOpened: false,
    transportSocketOpened: false,
    webrtcChannel: null,
    isOpen: false,
    hasGreeted: false,
    isGranted: false,
    // Whether the host's offer carried keys: until it did, no key is sent.
    offersKeys: false,
    offersDiagnostics: false,
    diagnosticsModeSent: false,
    admitted: false,
    replacement,
    retired: false,
    waitingForVisible: false,
    deadline: null,
    deadlineAt: null,
    timerAt: null,
    handshakeSentAt: null,
    handshakeRttMs: null,
    healthySince: null,
    reception: null,
    receiveGaps: new Float64Array(8),
    receiveGapAt: 0,
    receiveGapCount: 0,
    feedbackTimer: null,
    diagnosticsTimer: null,
    lastFeedbackAt: null,
    stats: createStats(),
    p2pStats: null,
    p2pStatsPending: false,
    p2pStatsEpoch: 0,
    paceStats: null,
    lastQualityKey: null,
    lastP2pRouteState: null,
    video: null,
    activeCodec: null,
    workerSessionId: null,
    videoState: null,
    workerVideoStats: null,
    sound: null,
    soundStarted: false,
    turnOnSound: null,
    mic: null,
    grant: null,
    // With a connection password: the host's next message answers the password.
    awaitsPassword: false,
    passwordWorker: null,
    passwordPending: new Map(),
    passwordWorkerId: null,
    preflight: null,
    // The greatest sound seq handed to the player, by either path.
    lastSoundSeq: null,
  };
  session.ledger = createLedger((frame) => acknowledge(session, frame));
  if (useTransportWorker) {
    const proxy = createTransportProxy(transportWorker, session);
    session.transportProxy = proxy;
    session.socket = proxy.socket;
    session.lane = proxy.lane;
  } else {
    session.lane = createLane({
      counts: datagramCounts,
      mayTry: () => mayTryDatagrams(session),
      hasVideo: () => session.video !== null && !session.video.isOnJpeg(),
      isAdmitted: () => session.admitted,
      isOver: () => isOver(session),
      now: () => performance.now(),
      send: (message) => {
        if (session.socket?.readyState === WebSocket.OPEN) session.socket.send(message);
      },
      tab: () => session.tab,
      video: (step) => {
        if (session.video) handOnVideo(session, step);
      },
      sound: (step) => void playSound(session, step),
      received: (length) => session.stats.received(length, performance.now()),
      // The stream's media deadline is armed only while video is on it (spec §12.2).
      leftStream: () => {
        session.reception = null;
        clearDeadline(session);
        quality?.capAutoFps(0);
      },
      backOnStream: () => {
        quality?.capAutoFps(PROXIED_AUTO_FPS_CAP);
        waitForMedia(session);
      },
      onRouteChange: () => syncP2pChrome(session),
      onWebRtcFailed: (fatal) => session.p2p?.onDirectFailed(fatal),
      onEvent: (kind, detail) => diagnostics.recordEvent(kind, detail),
      isRig,
    });
  }
  session.p2p = createP2pController({
    relayStun,
    storageKey: web ? p2pStorageKey(web.host) : null,
    isOver: () => isOver(session),
    send: (bytes) => {
      if (session.socket?.readyState === WebSocket.OPEN) session.socket.send(bytes);
    },
    tab: () => session.tab,
    onChannelOpen: (channel) => {
      resetP2pStats(session, false);
      session.lane.attachWebRtcChannel(channel);
      pollP2pStats(session);
      syncP2pChrome(session);
    },
    onChannelClose: (channel) => {
      resetP2pStats(session);
      session.lane.detachWebRtcChannel(channel);
      syncP2pChrome(session);
    },
    onStateChange: (p2pState) => {
      if (p2pState && p2pState.routeState !== session.lastP2pRouteState) {
        session.lastP2pRouteState = p2pState.routeState;
        diagnostics.recordEvent("p2p_state", p2pState);
      }
      syncP2pChrome(session);
    },
  });
  diagnostics.onSessionStart({
    replacement,
    route: session.route === UNPROXIED ? "unproxied" : "proxied",
  });
  current = session;
  quality?.reconnect();
  quality?.capAutoFps(PROXIED_AUTO_FPS_CAP);
  hasFit = false;
  chrome.setQualityCapability(false);
  state = replacement ? "reconnecting" : "opening";
  if (!replacement) showConnecting();
  pointer.reset();
  cursor.reset();
  // Do not mint a single-use 60s Web Connect grant while the tab is hidden; wait until visible.
  if (web && document.visibilityState !== "visible") {
    session.waitingForVisible = true;
    return;
  }
  launchSession(session);
}

function launchSession(session) {
  armDeadline(session, CONNECT_LIMIT_MS);
  // Overlap WebSocket open + WASM init() + fetchGrant() on Web Connect ONLY when the host has no
  // connection password; password-protected hosts wait until the user submits the password so a
  // slow typing pause never trips the relay's 10 s GRANT_TIME.
  if (!web || !web.password) openSocket(session);
  const preflight =
    web && !web.password && !isPackageReady && typeof WebKey?.fromPrivate === "function"
      ? startEarlyWebGrant(session)
      : null;
  session.preflight = preflight;
  initSessionTab(session, preflight);
}

function startEarlyWebGrant(session) {
  let cancelled = false;
  let startedFetch = false;
  let keyHandle = null;
  const promise = makeBrowserKey().then((browserKey) => {
    if (!browserKey) return null;
    if (cancelled || isOver(session)) {
      browserKey.wipe();
      return null;
    }
    keyHandle = browserKey;
    startedFetch = true;
    const grantPromise = fetchGrant({
      fetch: globalThis.fetch.bind(globalThis),
      web,
      browserKey: browserKey.publicKey,
    });
    return { browserKey, grantPromise };
  });
  return {
    promise,
    hasStartedFetch: () => startedFetch,
    cancel() {
      cancelled = true;
      keyHandle?.wipe();
    },
  };
}

function ensureTransportSessionOpened(session, url = null) {
  if (!session.useTransportWorker || !transportWorker) return;
  const videoSessionId = session.workerSessionId ?? ++nextWorkerSession;
  session.workerSessionId = videoSessionId;
  if (!session.transportSessionOpened) {
    session.transportSessionOpened = true;
    if (url) session.transportSocketOpened = true;
    transportWorker.postMessage({
      type: "openSession",
      sessionId: session.transportSessionId,
      videoSessionId,
      url,
      ticket: session.ticket,
      routeIsUnproxied: session.route === UNPROXIED,
      canWebConnectDatagrams,
      isWeb: Boolean(web),
      decodes: resolvedDecodesVideo,
    });
  } else if (url && !session.transportSocketOpened) {
    session.transportSocketOpened = true;
    transportWorker.postMessage({
      type: "openSocket",
      sessionId: session.transportSessionId,
      url,
      ticket: session.ticket,
    });
  }
}

async function startTransportWebTab(session, codecsMask, decodes, preflight = null) {
  let early = null;
  if (preflight) {
    if (preflight.hasStartedFetch()) {
      early = await preflight.promise;
    } else {
      preflight.cancel();
    }
  }
  let browserKey = early?.browserKey ?? null;
  let pwId = null;
  try {
    let grantPromise;
    if (early) {
      grantPromise = early.grantPromise;
    } else {
      browserKey = await makeBrowserKey();
      if (!browserKey) {
        throw new Error("browser key unavailable");
      }
      grantPromise = fetchGrant({ fetch: globalThis.fetch.bind(globalThis), web, browserKey: browserKey.publicKey });
    }
    let passwordStartPromise = null;
    if (web.password && ensurePasswordWorker(session)) {
      pwId = nextPasswordId++;
      passwordStartPromise = passwordWorkerRpc(session, { type: "start", id: pwId, password: typedPassword ?? "" }).catch(() => null);
    }
    const answer = await grantPromise;
    if (isOver(session)) return null;
    if (!answer.ok) {
      sentence = webSentence(answer.reason);
      if (session.replacement && TRANSIENT_WEB_GRANT_ERRORS.has(answer.reason)) {
        transportClosed(session);
      } else {
        end(session);
      }
      return null;
    }
    session.grant = answer.grant;
    const vp = initialViewport();
    const privateKey = new Uint8Array(browserKey.privateKey);
    browserKey.wipe();
    browserKey = null;
    const hostKey = new Uint8Array(answer.hostKey);
    const grant = new Uint8Array(answer.grant);
    const transfers = [privateKey.buffer, hostKey.buffer, grant.buffer];
    const webArgs = { privateKey, hostKey, grant };
    if (passwordStartPromise) {
      const started = await passwordStartPromise;
      if (started?.request) {
        if (isOver(session)) {
          privateKey.fill(0);
          return null;
        }
        const request = new Uint8Array(started.request);
        webArgs.passwordRequest = request;
        transfers.push(request.buffer);
        session.passwordWorkerId = pwId;
        pwId = null;
        session.awaitsPassword = true;
      } else {
        terminatePasswordWorker(session);
        pwId = null;
        if (web.password) {
          webArgs.password = typedPassword ?? "";
          session.awaitsPassword = true;
        }
      }
    } else if (web.password) {
      webArgs.password = typedPassword ?? "";
      session.awaitsPassword = true;
    }
    ensureTransportSessionOpened(session, null);
    transportWorker.postMessage(
      {
        type: "startTab",
        sessionId: session.transportSessionId,
        videoSessionId: session.workerSessionId,
        mode: "web",
        vp,
        codecsMask,
        decodes,
        webArgs,
      },
      transfers,
    );
    return session.transportProxy.tab;
  } finally {
    if (pwId !== null) terminatePasswordWorker(session);
    browserKey?.wipe?.();
  }
}

function initSessionTab(session, preflight = null) {
  packageLoaded.then(async (isLoaded) => {
    if (isOver(session)) {
      cancelPreflight(session);
      return;
    }
    if (!isLoaded || workerFailed || rendererFailed) {
      cancelPreflight(session);
      end(session);
      return;
    }
    if (web && document.visibilityState !== "visible") {
      cancelPreflight(session);
      if (session.replacement) {
        retire(session);
        if (recovery && recovery.attempts > 0) {
          recovery.attempts -= 1;
          recovery.backoff = Math.max(0, recovery.backoff - 1);
        }
        state = "reconnecting";
        showReconnecting();
      } else {
        clearDeadline(session);
        if (session.socket) {
          const closing = session.socket;
          session.socket = null;
          session.isOpen = false;
          closing.onopen = null;
          closing.onclose = null;
          closing.onmessage = null;
          closing.close();
        }
        session.waitingForVisible = true;
      }
      return;
    }
    try {
      attachQuality();
      const decodes = resolvedDecodesVideo ?? (await decodesVideo);
      if (isOver(session)) return;
      const codecsMask = codecMaskOf(decodes);
      const vp = initialViewport();
      if (session.useTransportWorker && transportWorker) {
        if (web) {
          session.tab = await startTransportWebTab(session, codecsMask, decodes, preflight);
        } else {
          ensureTransportSessionOpened(session, null);
          transportWorker.postMessage({
            type: "startTab",
            sessionId: session.transportSessionId,
            videoSessionId: session.workerSessionId,
            mode: "guest",
            id,
            secret,
            vp,
            codecsMask,
            decodes,
          });
          session.tab = session.transportProxy.tab;
        }
      } else {
        session.tab = web
          ? await webTab(session, codecsMask, preflight)
          : GuestTab.start(id, secret, vp?.width, vp?.height, vp?.dprPermille, vp?.displayRate, codecsMask);
      }
    } catch (_error) {
      end(session);
      return;
    } finally {
      if (session.preflight === preflight) session.preflight = null;
    }
    if (!session.tab) return;
    // A session that ended while the grant was on its way keeps no tab.
    if (isOver(session)) {
      session.tab?.free();
      session.tab = null;
      return;
    }
    if (session.useTransportWorker) {
      if (web && !session.transportSocketOpened) openSocket(session);
      return;
    }
    if (web && !session.socket) openSocket(session);
    greet(session);
  });
}

// A Web Connect tab: a browser key of its own, the grant the site's account service signed for it
// and this computer, and message 1 under them, carrying the connection password's first message
// where the computer has one. A refusal shows what the service said; null then.
async function webTab(session, codecsMask, preflight = null) {
  let early = null;
  if (preflight) {
    if (preflight.hasStartedFetch()) {
      early = await preflight.promise;
    } else {
      preflight.cancel();
    }
  }
  let key = null;
  let pwId = null;
  try {
    let grantPromise;
    if (early) {
      grantPromise = early.grantPromise;
    } else {
      key = WebKey.make();
      grantPromise = fetchGrant({ fetch: globalThis.fetch.bind(globalThis), web, browserKey: key.public });
    }
    let passwordStartPromise = null;
    if (web.password && ensurePasswordWorker(session)) {
      pwId = nextPasswordId++;
      passwordStartPromise = passwordWorkerRpc(session, { type: "start", id: pwId, password: typedPassword ?? "" }).catch(() => null);
    }
    const answer = await grantPromise;
    if (isOver(session)) return null;
    if (!answer.ok) {
      sentence = webSentence(answer.reason);
      if (session.replacement && TRANSIENT_WEB_GRANT_ERRORS.has(answer.reason)) {
        transportClosed(session);
      } else {
        end(session);
      }
      return null;
    }
    if (early) {
      key = WebKey.fromPrivate(early.browserKey.privateKey);
      early.browserKey.wipe();
    }
    session.grant = answer.grant;
    const vp = initialViewport();
    if (passwordStartPromise) {
      const started = await passwordStartPromise;
      if (started?.request) {
        if (isOver(session)) return null;
        const tab = GuestTab.startWebWithRequest(
          key,
          answer.hostKey,
          answer.grant,
          started.request,
          vp?.width,
          vp?.height,
          vp?.dprPermille,
          vp?.displayRate,
          codecsMask,
        );
        session.passwordWorkerId = pwId;
        pwId = null;
        session.awaitsPassword = true;
        return tab;
      }
      terminatePasswordWorker(session);
      pwId = null;
    }
    // The tab takes the exchange, and frees it with itself.
    const password = web.password ? WebPassword.start(typedPassword ?? "") : undefined;
    session.awaitsPassword = Boolean(password);
    return GuestTab.startWeb(
      key,
      answer.hostKey,
      answer.grant,
      password,
      vp?.width,
      vp?.height,
      vp?.dprPermille,
      vp?.displayRate,
      codecsMask,
    );
  } finally {
    if (pwId !== null) terminatePasswordWorker(session);
    early?.browserKey?.wipe();
    key?.free();
  }
}

function openSocket(session) {
  if (session.useTransportWorker && transportWorker) {
    session.pacer = makePacer(session);
    if (session.ticket) waitForDirect(session, DIRECT_OPEN_WAIT_MS);
    ensureTransportSessionOpened(session, session.url);
    return;
  }
  try {
    session.socket = new WebSocket(session.url);
  } catch (_error) {
    transportClosed(session);
    return;
  }
  const socket = session.socket;
  socket.binaryType = "arraybuffer";
  session.pacer = makePacer(session);
  if (session.ticket) waitForDirect(session, DIRECT_OPEN_WAIT_MS);
  socket.onopen = () => {
    if (isOver(session)) return;
    session.isOpen = true;
    // The direct machine reads the ticket before anything else, and the host must speak in its time after.
    if (session.ticket) {
      socket.send(session.ticket);
      waitForDirect(session, DIRECT_ANSWER_WAIT_MS);
    }
    greet(session);
  };
  // A browser fires close after every error, and the close decides what happens next.
  socket.onclose = (event) => transportClosed(session, event);
  socket.onmessage = (event) => receive(session, event);
}

function disconnect() {
  const session = current;
  diagnostics.recordEvent("disconnect");
  isUserDisconnected = true;
  wasPageHidden = false;
  wasMicActiveBeforeReconnect = false;
  typedPassword = null;
  clearTimeout(retryTimer);
  retryTimer = null;
  recovery = null;
  cancelAsk();
  pointer.reset();
  current = null;
  state = "disconnected";
  retire(session);
  document.getElementById("m").textContent = "";
  canvas.style.visibility = "hidden";
  chrome.setVisible(false);
  chrome.hideNotice();
  chrome.showCard("You disconnected.", [{ label: "Reconnect", isPrimary: true, run: reconnect }]);
}

// The address no longer carries the secret, so a new session starts from the one kept here.
function reconnect() {
  isUserDisconnected = false;
  wasPageHidden = false;
  wasMicActiveBeforeReconnect = false;
  if (workerReady) workerFailed = false;
  recovery = null;
  sentence = DEFAULT_SENTENCE;
  if (web?.password && typedPassword === null) {
    askPassword(PASSWORD_ASK);
    return;
  }
  canvas.style.visibility = "";
  chrome.hideCard();
  chrome.reset();
  chrome.setVisible(true);
  connect(false);
  measureRate();
}

const pointer = createPointer({
  canvas,
  pictureSize: () => ({ width: pictureWidth, height: pictureHeight }),
  current: () => current,
  isOver,
  isShowing: () => state === "picture",
  maxMotion,
  maxWheel,
  hasLocalCursor: () => cursor.isActive(),
  onInput: noteUserInteraction,
});
canvas.addEventListener("pointerdown", () => {
  chrome.pictureTouched();
  unlockWebSoundOnGesture();
});
canvas.addEventListener("keydown", () => unlockWebSoundOnGesture());

window.addEventListener("pagehide", () => {
  unwatchDpr();
  const canRestore =
    !isUserDisconnected &&
    !web?.broken &&
    current !== null &&
    (state === "opening" || state === "picture" || state === "reconnecting");
  wasPageHidden = canRestore;
  typedPassword = null;
  clearTimeout(retryTimer);
  retryTimer = null;
  cancelAsk();
  chrome.hideNotice();
  retire(current);
  current = null;
  pointer.reset();
  if (state !== "refused" && state !== "ended") state = "disconnected";
});
window.addEventListener("pageshow", (event) => {
  if (event?.persisted) {
    watchDpr();
    fitCanvas();
  }
  if (event?.persisted && wasPageHidden && !isUserDisconnected && !web?.broken && state === "disconnected") {
    wasPageHidden = false;
    reconnect();
  }
});
window.addEventListener("blur", () => {
  current?.mic?.releasePtt?.();
});
window.addEventListener("online", () => {
  if (state === "reconnecting" && document.visibilityState === "visible") {
    resetDatagramBackoff(datagramCounts);
    transportWorker?.postMessage({ type: "resetDatagramBackoff" });
    if (recovery) recovery.backoff = 0;
    resumeRecovery(true);
  } else if (current && !isOver(current) && current.admitted) {
    current.lane?.onOnline?.();
    current.p2p?.onOnline?.();
  }
});
document.addEventListener("visibilitychange", () => {
  const isHidden = document.visibilityState !== "visible";
  diagnostics.recordEvent("visibility", { visibility: isHidden ? "hidden" : "visible" });
  videoWorker?.postMessage({ type: "hidden", hidden: isHidden });
  if (isHidden) {
    hiddenAt = performance.now();
    current?.mic?.releasePtt?.();
    stopMeasuringRate();
    // A hidden page gets no animation frames, so what waits for one is drawn now.
    if (!videoWorker) current?.video?.pageHidden();
  } else {
    const now = performance.now();
    const wasHiddenMs = hiddenAt === null ? 0 : now - hiddenAt;
    hiddenAt = null;
    visibleSince = now;
    if (!videoWorker) {
      current?.video?.pageVisible?.();
      if (hasPicture) redrawPicture();
    }
    if (current?.waitingForVisible && !isOver(current)) {
      current.waitingForVisible = false;
      launchSession(current);
    } else if (state === "reconnecting" && current?.retired) {
      // Promptly resume recovery (resetting any long/throttled wait from before hiding).
      resumeRecovery(true);
    } else if (current && !isOver(current)) {
      if (current.socket && current.socket.readyState > WebSocket.OPEN) {
        transportClosed(current);
      } else if (current.admitted && current.socket?.readyState === WebSocket.OPEN) {
        current.sound?.resume?.();
        current.lane?.onVisible?.();
        // After a background pause, request a fresh keyframe on stream video: this refreshes the
        // picture if frames/GPU were reclaimed and arms the media deadline to catch half-open sockets.
        if (
          wasHiddenMs >= VISIBLE_PROBE_HIDDEN_MS &&
          !current.lane.isOnDatagrams() &&
          current.video &&
          !current.video.isOnJpeg() &&
          current.activeCodec !== null &&
          current.reception === null
        ) {
          try {
            chooseCodec(current, current.activeCodec);
          } catch (_error) {
            transportClosed(current);
          }
        }
      }
    }
    measureRate();
  }
});

let dprMedia = null;
function unwatchDpr() {
  if (!dprMedia) return;
  dprMedia.removeEventListener?.("change", onDprChange);
  dprMedia = null;
}
function onDprChange() {
  dprMedia = null;
  fitCanvas();
  watchDpr();
}
function watchDpr() {
  unwatchDpr();
  const matchMediaFn = typeof window.matchMedia === "function"
    ? window.matchMedia.bind(window)
    : (typeof globalThis.matchMedia === "function" ? globalThis.matchMedia.bind(globalThis) : null);
  if (!matchMediaFn) return;
  try {
    const media = matchMediaFn(`(resolution: ${trueDevicePixelRatio()}dppx)`);
    if (media && typeof media.addEventListener === "function") {
      dprMedia = media;
      media.addEventListener("change", onDprChange, { once: true });
    }
  } catch (_error) {
    // Ignore unsupported media query syntax in minimal environments.
  }
}

fitCanvas();
watchDpr();
measureRate();
window.addEventListener("resize", () => fitCanvas());
window.addEventListener("resize", measureRateAfterResize);
// A pinch zoom raises no window resize; update the canvas box immediately and defer encoder resize
// while a multi-touch pinch gesture is active so mobile pinch-zoom never triggers mid-gesture keyframes.
window.visualViewport?.addEventListener("resize", () => {
  fitCanvas({ skipQualityFit: true });
  schedulePinchFit();
});
window.addEventListener("touchstart", (event) => {
  activePinchTouches = event.touches?.length ?? 0;
  if (activePinchTouches >= 2) {
    clearTimeout(pinchTimer);
    pinchTimer = null;
  }
}, { passive: true });
const onTouchEnd = (event) => {
  const wasPinching = activePinchTouches >= 2;
  activePinchTouches = event.touches?.length ?? 0;
  if (wasPinching && activePinchTouches < 2) schedulePinchFit();
};
window.addEventListener("touchend", onTouchEnd, { passive: true });
window.addEventListener("touchcancel", onTouchEnd, { passive: true });

async function begin() {
  if (web?.broken) {
    refuse();
    return;
  }
  if (web?.password && typedPassword === null) {
    askPassword(PASSWORD_ASK);
    return;
  }
  if (!web && (APP_OPENS_GUEST_LINKS || offersUnproxied)) {
    chrome.setVisible(false);
    const leaving = watchLeaving(document, window);
    route = await chooseHowToOpen({
      host: location.host,
      id,
      secret,
      offersApp: APP_OPENS_GUEST_LINKS,
      offersUnproxied,
      showCard: chrome.showCard,
      hideCard: chrome.hideCard,
      navigate: (url) => {
        location.href = url;
      },
      hasLeft: leaving.hasLeft,
      wait: (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
    });
    leaving.stop();
    chrome.setVisible(true);
    // The person chose the route already: there is nothing to offer in mid-session.
    if (route === UNPROXIED) routeOffer = "over";
  }
  connect(false);
}

begin().catch(() => refuse());
