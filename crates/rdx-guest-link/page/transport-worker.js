import init, { GuestTab, StepKind, WebKey, WebPassword, pickCodec } from "./pkg/rdx_guest_page.js";
import { createDatagramCounts, createLane, resetDatagramBackoff } from "./datagram.js";
import { createLedger } from "./frames.js";
import { AV1, H264, HEVC, JPEG } from "./video.js";

const FEEDBACK_EVERY_MS = 100;
const RX_BATCH_FLUSH_MS = 100;
const BUFFER_POLL_MS = 200;

function toOwnedBytes(data) {
  if (!data) return new Uint8Array(0);
  if (data instanceof Uint8Array) {
    if (
      data.buffer instanceof ArrayBuffer &&
      data.byteOffset === 0 &&
      data.byteLength === data.buffer.byteLength
    ) {
      return data;
    }
    return data.slice();
  }
  if (data instanceof ArrayBuffer) return new Uint8Array(data);
  if (ArrayBuffer.isView(data)) {
    return new Uint8Array(data.buffer, data.byteOffset, data.byteLength).slice();
  }
  return new Uint8Array(data);
}

function codecChainOf(offer, decodes, pick) {
  if (!decodes) return [];
  const can = { ...decodes };
  const chain = [];
  const names = { [H264]: "h264", [HEVC]: "hevc", [AV1]: "av1" };
  for (let codec = pick(offer, can.h264, can.hevc, can.av1); codec !== JPEG; codec = pick(offer, can.h264, can.hevc, can.av1)) {
    chain.push(codec);
    can[names[codec]] = false;
  }
  return chain;
}

export function createTransportWorkerHandler({
  initWasm = init,
  Tab = GuestTab,
  Key = WebKey,
  Password = WebPassword,
  Step = StepKind,
  pick = pickCodec,
  WebSocketCtor = globalThis.WebSocket,
  createLaneFn = createLane,
  createLedgerFn = createLedger,
  post,
  now = () => performance.now(),
} = {}) {
  let wasmReady = null;
  let videoPort = null;
  let isRig = false;
  const datagramCounts = createDatagramCounts();
  let current = null;

  async function ensureWasm(wasmUrl) {
    if (!wasmReady) {
      wasmReady = Promise.resolve(wasmUrl ? initWasm(wasmUrl) : initWasm()).catch((error) => {
        wasmReady = null;
        throw error;
      });
    }
    return wasmReady;
  }

  function closeVideoPort() {
    if (!videoPort) return;
    try {
      videoPort.onmessage = null;
      videoPort.close?.();
    } catch (_error) {
    }
    videoPort = null;
  }

  function isActive(session) {
    return current === session && !session.closed;
  }

  function wsOpenConst() {
    return WebSocketCtor?.OPEN ?? 1;
  }

  function isSocketOpen(session) {
    return Boolean(session?.socket && session.socket.readyState === wsOpenConst());
  }

  function safeSend(session, data) {
    if (!isActive(session) || !isSocketOpen(session) || !data) return false;
    session.socket.send(data);
    return true;
  }

  function buildStateSnapshot(session) {
    const tab = session.tab;
    let dgStats = null;
    try {
      dgStats = tab?.datagramStats?.() ?? null;
    } catch (_error) {
      dgStats = null;
    }
    let cadenceMs = null;
    try {
      cadenceMs = typeof tab?.datagramInputCadenceMs === "function" ? Number(tab.datagramInputCadenceMs()) : null;
    } catch (_error) {
      cadenceMs = null;
    }
    let pressure = null;
    try {
      pressure = typeof tab?.datagramInputPressure === "function" ? tab.datagramInputPressure() : null;
    } catch (_error) {
      pressure = null;
    }
    return {
      readyState: session.socket ? session.socket.readyState : 3,
      bufferedAmount: typeof session.socket?.bufferedAmount === "number" ? session.socket.bufferedAmount : 0,
      offersPointer: Boolean(tab?.offersPointer?.()),
      hostOffersMic: Boolean(tab?.hostOffersMic?.()),
      hostSupportsWebRtcP2p: Boolean(tab?.hostSupportsWebRtcP2p?.()),
      canSendDatagramInput: Boolean(tab?.canSendDatagramInput?.()),
      canSendDatagramMic: Boolean(tab?.canSendDatagramMic?.()),
      micState: typeof tab?.micState === "function" ? tab.micState() : undefined,
      micAccepts10ms: Boolean(tab?.micAccepts10ms?.()),
      preNegotiatedCodec: typeof tab?.preNegotiatedCodec === "function" ? tab.preNegotiatedCodec() : undefined,
      datagramInputCadenceMs: cadenceMs,
      datagramInputPressure: pressure,
      laneOnDatagrams: Boolean(session.lane?.isOnDatagrams?.()),
      laneDirectP2p: Boolean(session.lane?.isDirectP2p?.()),
      laneStats: session.lane?.stats?.() ?? null,
      dgStats,
      hasVideo: session.hasVideo,
      videoIsOnJpeg: session.videoIsOnJpeg,
    };
  }

  function pushState(session) {
    if (!isActive(session)) return;
    post({ type: "state", sessionId: session.sessionId, state: buildStateSnapshot(session) });
  }

  function flushRxBytes(session) {
    clearTimeout(session.rxTimer);
    session.rxTimer = null;
    if (!isActive(session) || session.pendingRxBytes <= 0) return;
    const bytes = session.pendingRxBytes;
    session.pendingRxBytes = 0;
    post({ type: "rxBytes", sessionId: session.sessionId, bytes });
  }

  function noteRxBytes(session, length) {
    if (!Number.isFinite(length) || length <= 0) return;
    session.pendingRxBytes += length;
    if (session.rxTimer === null) {
      session.rxTimer = setTimeout(() => flushRxBytes(session), RX_BATCH_FLUSH_MS);
    }
  }

  function scheduleFeedback(session) {
    if (!isActive(session) || !session.tab?.hasFeedback?.() || session.feedbackTimer !== null) return;
    const due = session.lastFeedbackAt === null
      ? 0
      : Math.max(0, session.lastFeedbackAt + FEEDBACK_EVERY_MS - now());
    session.feedbackTimer = setTimeout(() => {
      session.feedbackTimer = null;
      if (!isActive(session) || !isSocketOpen(session)) return;
      if ((session.socket.bufferedAmount ?? 0) > 0) {
        session.lastFeedbackAt = now();
      } else {
        const bytes = session.tab?.takeFeedback?.();
        if (bytes?.length) {
          session.socket.send(bytes);
          session.lastFeedbackAt = now();
        }
      }
      scheduleFeedback(session);
    }, due);
  }

  function acknowledge(session, frame) {
    if (!isActive(session) || !isSocketOpen(session) || !session.tab) return;
    const bytes = session.tab.shown(frame);
    if (bytes && bytes.length > 0) {
      session.socket.send(bytes);
    }
  }

  function chooseCodec(session, codec) {
    if (!isActive(session) || !isSocketOpen(session) || !session.tab) return;
    session.activeCodec = codec === JPEG ? null : codec;
    session.videoIsOnJpeg = codec === JPEG;
    session.socket.send(session.tab.choose(codec));
    pushState(session);
  }

  function sendVideoToPort(session, step) {
    if (!isActive(session)) return;
    session.ledger.received(step.frame);
    const bytes = toOwnedBytes(step.video());
    const message = {
      type: "frame",
      sessionId: session.videoSessionId,
      frame: step.frame,
      width: step.width,
      height: step.height,
      key: Boolean(step.key),
      format: step.videoCodec,
      codec: step.codec,
      bytes,
    };
    if (videoPort) {
      videoPort.postMessage(message, [bytes.buffer]);
    } else {
      post({ type: "videoFrame", sessionId: session.sessionId, ...message }, [bytes.buffer]);
    }
  }

  function sendSoundToMain(session, step, fromDatagram) {
    if (!isActive(session)) return;
    const bytes = toOwnedBytes(step.sound());
    post(
      {
        type: "sound",
        sessionId: session.sessionId,
        fromDatagram,
        soundSeq: step.soundSeq,
        reset: Boolean(step.reset),
        pause: Boolean(step.pause),
        bytes,
      },
      [bytes.buffer],
    );
  }

  function createSession(data) {
    const session = {
      sessionId: data.sessionId,
      videoSessionId: data.videoSessionId ?? data.sessionId,
      isWeb: Boolean(data.isWeb),
      routeIsUnproxied: Boolean(data.routeIsUnproxied),
      canWebConnectDatagrams: Boolean(data.canWebConnectDatagrams),
      ticket: data.ticket ?? null,
      grant: null,
      socket: null,
      tab: null,
      lane: null,
      ledger: null,
      decodes: data.decodes ?? null,
      isOpen: false,
      hasGreeted: false,
      hasHostSpoken: false,
      admitted: false,
      awaitsPassword: false,
      usesPasswordWorker: false,
      hasVideo: false,
      videoIsOnJpeg: false,
      activeCodec: null,
      handshakeSentAt: null,
      feedbackTimer: null,
      lastFeedbackAt: null,
      rxTimer: null,
      pendingRxBytes: 0,
      bufferTimer: null,
      webrtcProxy: null,
      closed: false,
    };
    session.ledger = createLedgerFn((frame) => acknowledge(session, frame));
    session.lane = createLaneFn({
      counts: datagramCounts,
      mayTry: () =>
        (session.routeIsUnproxied || session.canWebConnectDatagrams) &&
        session.hasVideo &&
        !session.videoIsOnJpeg &&
        !datagramCounts.isOff,
      hasVideo: () => session.hasVideo && !session.videoIsOnJpeg,
      isAdmitted: () => session.admitted,
      isOver: () => !isActive(session),
      now,
      send: (message) => {
        safeSend(session, message);
      },
      tab: () => session.tab,
      video: (step) => {
        if (session.hasVideo) sendVideoToPort(session, step);
      },
      sound: (step) => sendSoundToMain(session, step, true),
      received: (length) => noteRxBytes(session, length),
      leftStream: () => {
        post({ type: "laneEvent", sessionId: session.sessionId, event: "leftStream" });
        pushState(session);
      },
      backOnStream: () => {
        post({ type: "laneEvent", sessionId: session.sessionId, event: "backOnStream" });
        pushState(session);
      },
      onRouteChange: () => {
        post({ type: "laneEvent", sessionId: session.sessionId, event: "routeChange" });
        pushState(session);
      },
      onWebRtcFailed: (fatal) => {
        post({ type: "laneEvent", sessionId: session.sessionId, event: "webrtcFailed", fatal: Boolean(fatal) });
      },
      onEvent: (kind, detail) => {
        post({ type: "laneEvent", sessionId: session.sessionId, event: "diagEvent", kind, detail });
      },
      isRig,
    });
    session.bufferTimer = setInterval(() => {
      if (!isActive(session)) return;
      if (session.socket) {
        pushState(session);
      }
    }, BUFFER_POLL_MS);
    return session;
  }

  function closeSession(session) {
    if (!session || session.closed) return;
    session.closed = true;
    clearTimeout(session.feedbackTimer);
    session.feedbackTimer = null;
    clearTimeout(session.rxTimer);
    session.rxTimer = null;
    clearInterval(session.bufferTimer);
    session.bufferTimer = null;
    if (videoPort && session.hasVideo) {
      try {
        videoPort.postMessage({ type: "reset", sessionId: session.videoSessionId });
      } catch (_error) {
      }
    }
    try {
      session.lane?.close?.();
    } catch (_error) {
    }
    if (session.socket) {
      try {
        session.socket.onopen = null;
        session.socket.onclose = null;
        session.socket.onmessage = null;
        session.socket.close();
      } catch (_error) {
      }
      session.socket = null;
    }
    try {
      session.tab?.free?.();
    } catch (_error) {
    }
    session.tab = null;
    session.webrtcProxy = null;
    if (current === session) current = null;
  }

  function greet(session) {
    if (!isActive(session) || !session.isOpen || !session.tab || session.hasGreeted) return;
    session.hasGreeted = true;
    if (session.grant) session.socket.send(session.grant);
    session.socket.send(session.tab.hello());
    post({ type: "greeted", sessionId: session.sessionId });
    pushState(session);
  }

  function handleStep(session, step) {
    switch (step.kind) {
      case Step.PaceStats:
        post({
          type: "step",
          sessionId: session.sessionId,
          kind: step.kind,
          paceBps: step.paceBps,
          paceRttMs: step.paceRttMs,
          paceMinRttMs: step.paceMinRttMs,
          paceInFlight: step.paceInFlight,
          paceDropped: step.paceDropped,
          paceLossPermille: step.paceLossPermille,
          paceBitrateKbps: step.paceBitrateKbps,
          paceFps: step.paceFps,
          paceCodec: step.paceCodec,
        });
        return;
      case Step.Send:
        session.handshakeSentAt = now();
        safeSend(session, step.reply());
        return;
      case Step.Answer: {
        let handshakeRttMs = null;
        if (session.handshakeSentAt !== null) {
          const rttMs = now() - session.handshakeSentAt;
          session.handshakeSentAt = null;
          if (Number.isFinite(rttMs) && rttMs > 0) {
            handshakeRttMs = rttMs;
            session.tab?.setDatagramSrttUs?.(Math.round(rttMs * 1000));
          }
        }
        session.admitted = true;
        pushState(session);
        post({
          type: "step",
          sessionId: session.sessionId,
          kind: step.kind,
          input: Boolean(step.input),
          handshakeRttMs,
        });
        session.lane.consider();
        return;
      }
      case Step.Receiving:
        post({ type: "step", sessionId: session.sessionId, kind: step.kind });
        return;
      case Step.Jpeg: {
        const bytes = toOwnedBytes(step.jpeg());
        post(
          {
            type: "step",
            sessionId: session.sessionId,
            kind: step.kind,
            frame: typeof step.frame === "number" ? step.frame : undefined,
            width: step.width,
            height: step.height,
            bytes,
          },
          [bytes.buffer],
        );
        return;
      }
      case Step.Offer: {
        const codecs = codecChainOf(step.offered, session.decodes, pick);
        const preNegotiated =
          typeof session.tab?.preNegotiatedCodec === "function"
            ? session.tab.preNegotiatedCodec()
            : undefined;
        if (codecs.length > 0 && isSocketOpen(session)) {
          session.hasVideo = true;
          session.videoIsOnJpeg = false;
          if (videoPort) {
            videoPort.postMessage({
              type: "start",
              sessionId: session.videoSessionId,
              codecs,
              h264Hardware: Boolean(session.decodes?.h264Hardware),
            });
          }
          if (preNegotiated !== codecs[0]) {
            chooseCodec(session, codecs[0]);
          } else {
            session.activeCodec = preNegotiated === JPEG ? null : preNegotiated;
          }
          session.lane.consider();
        }
        pushState(session);
        post({
          type: "step",
          sessionId: session.sessionId,
          kind: step.kind,
          offered: step.offered,
          offersSound: Boolean(step.offersSound),
          offersKeys: Boolean(step.offersKeys),
          codecs,
          videoSessionId: session.videoSessionId,
          preNegotiated,
          videoStartedOnPort: Boolean(codecs.length > 0 && videoPort),
        });
        return;
      }
      case Step.OfferExt:
        pushState(session);
        post({
          type: "step",
          sessionId: session.sessionId,
          kind: step.kind,
          offersCursor: Boolean(step.offersCursor),
          offersDiagnostics: Boolean(step.offersDiagnostics),
          offersMicrophone: Boolean(step.offersMicrophone),
        });
        return;
      case Step.MicState:
        pushState(session);
        post({
          type: "step",
          sessionId: session.sessionId,
          kind: step.kind,
          micState: step.micState,
          micAccepts10ms: Boolean(step.micAccepts10ms),
        });
        return;
      case Step.CursorKeyword:
        post({
          type: "step",
          sessionId: session.sessionId,
          kind: step.kind,
          cursorKeyword: step.cursorKeyword,
        });
        return;
      case Step.CursorShape: {
        const png = toOwnedBytes(step.cursorPng());
        post(
          {
            type: "step",
            sessionId: session.sessionId,
            kind: step.kind,
            cursorId: step.cursorId,
            width: step.width,
            height: step.height,
            cursorHotspotX: step.cursorHotspotX,
            cursorHotspotY: step.cursorHotspotY,
            cursorScale: step.cursorScale,
            png,
          },
          [png.buffer],
        );
        return;
      }
      case Step.CursorUse:
        post({
          type: "step",
          sessionId: session.sessionId,
          kind: step.kind,
          cursorId: step.cursorId,
        });
        return;
      case Step.CursorHidden:
        post({ type: "step", sessionId: session.sessionId, kind: step.kind });
        return;
      case Step.QualityState:
        post({
          type: "step",
          sessionId: session.sessionId,
          kind: step.kind,
          qualitySerial: step.qualitySerial,
          qualityNativeWidth: step.qualityNativeWidth,
          qualityNativeHeight: step.qualityNativeHeight,
          qualityWidth: step.qualityWidth,
          qualityHeight: step.qualityHeight,
          qualityFps: step.qualityFps,
          qualityBitrateKbps: step.qualityBitrateKbps,
          qualityAudio: step.qualityAudio,
        });
        return;
      case Step.Video:
        if (!session.hasVideo) {
          post({ type: "end", sessionId: session.sessionId });
          return;
        }
        sendVideoToPort(session, step);
        if (!session.lane.isOnDatagrams()) {
          post({ type: "streamVideo", sessionId: session.sessionId });
        }
        return;
      case Step.Sound:
        sendSoundToMain(session, step, false);
        return;
      case Step.LaneAnswered:
        session.lane.answered();
        pushState(session);
        return;
      case Step.LaneRefused:
        post({ type: "laneEvent", sessionId: session.sessionId, event: "diagEvent", kind: "lane_refused", detail: { reason: step.laneReason } });
        session.lane.refused(step.laneReason);
        pushState(session);
        return;
      case Step.LaneKeysFailed:
        session.lane.keysFailed(step.reply());
        pushState(session);
        return;
      case Step.LaneSwitched:
        session.lane.switched();
        pushState(session);
        post({
          type: "laneEvent",
          sessionId: session.sessionId,
          event: "switched",
          isDirectP2p: session.lane.isDirectP2p(),
        });
        return;
      case Step.LaneEnded:
        session.lane.ended(step.laneFrom !== undefined, step.laneReason);
        pushState(session);
        post({
          type: "laneEvent",
          sessionId: session.sessionId,
          event: "diagEvent",
          kind: "lane_ended",
          detail: { reason: step.laneReason },
        });
        return;
      case Step.P2pConsent:
        post({
          type: "step",
          sessionId: session.sessionId,
          kind: step.kind,
          p2pAllow: Boolean(step.p2pAllow),
        });
        return;
      case Step.P2pRtcSignal:
        post({
          type: "step",
          sessionId: session.sessionId,
          kind: step.kind,
          p2pAttemptId: step.p2pAttemptId,
          p2pSignalKind: step.p2pSignalKind,
          p2pSignalPayload: step.p2pSignalPayload,
        });
        return;
      case Step.Pending:
      case Step.Pointer:
        return;
      default:
        post({ type: "end", sessionId: session.sessionId });
    }
  }

  function handleVideoPortMessage(data) {
    const session = current;
    if (!data || !session || !isActive(session)) return;
    if (data.sessionId !== undefined && data.sessionId !== session.videoSessionId) return;
    switch (data.type) {
      case "done":
        if (Array.isArray(data.frames) && data.frames.length > 0) {
          session.ledger.done(...data.frames);
        }
        return;
      case "decodeFailed":
        if (!session.lane.decodeFailed(data.frame)) {
          chooseCodec(session, data.codec);
        }
        return;
      case "choose":
        chooseCodec(session, data.codec);
        return;
      case "fallbackJpeg":
        session.videoIsOnJpeg = true;
        chooseCodec(session, JPEG);
        return;
      default:
        return;
    }
  }

  function onSocketMessage(session, event) {
    if (!isActive(session)) return;
    if (typeof event.data === "string") {
      session.lane.text(event.data);
      return;
    }
    const bytes = toOwnedBytes(event.data);
    noteRxBytes(session, bytes.length);
    if (!session.hasHostSpoken) {
      session.hasHostSpoken = true;
      post({ type: "hostSpoke", sessionId: session.sessionId });
    }
    if (session.awaitsPassword) {
      session.awaitsPassword = false;
      if (session.isWeb && !session.admitted && bytes.length === 1 && bytes[0] === 3) {
        post({ type: "passwordNotNeeded", sessionId: session.sessionId });
        return;
      }
      if (session.usesPasswordWorker) {
        post({ type: "passwordAnswer", sessionId: session.sessionId, answer: bytes }, [bytes.buffer]);
        return;
      }
      try {
        const last = session.tab.passwordAnswer(bytes);
        safeSend(session, last);
        post({ type: "passwordApplied", sessionId: session.sessionId });
      } catch (error) {
        post({ type: "passwordError", sessionId: session.sessionId, error: typeof error === "string" ? error : "refused" });
      }
      return;
    }
    if (session.isWeb && !session.admitted && typeof Tab.isPasswordNeeded === "function" && Tab.isPasswordNeeded(bytes)) {
      post({ type: "passwordNeeded", sessionId: session.sessionId });
      return;
    }
    if (!session.tab) {
      post({ type: "end", sessionId: session.sessionId });
      return;
    }
    let step;
    try {
      step = session.tab.take(bytes);
    } catch (_error) {
      post({ type: "end", sessionId: session.sessionId });
      return;
    }
    try {
      handleStep(session, step);
      scheduleFeedback(session);
    } finally {
      step.free?.();
    }
  }

  function openSessionSocket(session, url) {
    let socket;
    try {
      socket = new WebSocketCtor(url);
    } catch (_error) {
      post({ type: "socketClose", sessionId: session.sessionId, code: 1006 });
      return;
    }
    session.socket = socket;
    socket.binaryType = "arraybuffer";
    socket.onopen = () => {
      if (!isActive(session)) return;
      session.isOpen = true;
      if (session.ticket) {
        socket.send(session.ticket);
      }
      post({ type: "socketOpen", sessionId: session.sessionId });
      pushState(session);
      greet(session);
    };
    socket.onclose = (event) => {
      if (!isActive(session)) return;
      flushRxBytes(session);
      pushState(session);
      post({ type: "socketClose", sessionId: session.sessionId, code: event?.code });
    };
    socket.onmessage = (event) => onSocketMessage(session, event);
  }

  function sessionFor(data) {
    if (!current || current.closed) return null;
    if (data.sessionId !== undefined && current.sessionId !== data.sessionId) return null;
    return current;
  }

  return async function handleMessage(data) {
    if (!data || typeof data.type !== "string") return;
    switch (data.type) {
      case "init":
        isRig = Boolean(data.isRig);
        try {
          await ensureWasm(data.wasmUrl);
          post({ type: "ready" });
        } catch (_error) {
          post({ type: "initFailed" });
        }
        return;
      case "setVideoPort":
        closeVideoPort();
        videoPort = data.port ?? null;
        if (videoPort) {
          videoPort.onmessage = (event) => handleVideoPortMessage(event.data);
          videoPort.start?.();
        }
        return;
      case "openSession": {
        closeSession(current);
        const session = createSession(data);
        current = session;
        if (data.url) {
          openSessionSocket(session, data.url);
        }
        return;
      }
      case "openSocket": {
        const session = sessionFor(data);
        if (!session || session.socket) return;
        if (data.ticket !== undefined) session.ticket = data.ticket;
        openSessionSocket(session, data.url);
        return;
      }
      case "startTab": {
        const session = sessionFor(data);
        if (!session) return;
        try {
          await ensureWasm(data.wasmUrl);
        } catch (_error) {
          if (isActive(session)) post({ type: "end", sessionId: session.sessionId });
          return;
        }
        if (!isActive(session)) return;
        session.decodes = data.decodes ?? session.decodes;
        if (data.videoSessionId !== undefined) session.videoSessionId = data.videoSessionId;
        const vp = data.vp ?? null;
        try {
          if (data.mode === "web") {
            const webArgs = data.webArgs;
            let key = null;
            try {
              key = Key.fromPrivate(webArgs.privateKey);
              webArgs.privateKey?.fill?.(0);
              session.grant = webArgs.grant;
              if (webArgs.passwordRequest) {
                session.tab = Tab.startWebWithRequest(
                  key,
                  webArgs.hostKey,
                  webArgs.grant,
                  webArgs.passwordRequest,
                  vp?.width,
                  vp?.height,
                  vp?.dprPermille,
                  vp?.displayRate,
                  data.codecsMask,
                );
                session.awaitsPassword = true;
                session.usesPasswordWorker = true;
              } else {
                const pw = webArgs.password !== undefined ? Password.start(webArgs.password) : undefined;
                session.awaitsPassword = Boolean(pw);
                session.usesPasswordWorker = false;
                session.tab = Tab.startWeb(
                  key,
                  webArgs.hostKey,
                  webArgs.grant,
                  pw,
                  vp?.width,
                  vp?.height,
                  vp?.dprPermille,
                  vp?.displayRate,
                  data.codecsMask,
                );
              }
            } finally {
              webArgs?.privateKey?.fill?.(0);
              key?.free?.();
            }
          } else {
            session.tab = Tab.start(
              data.id,
              data.secret,
              vp?.width,
              vp?.height,
              vp?.dprPermille,
              vp?.displayRate,
              data.codecsMask,
            );
          }
        } catch (_error) {
          post({ type: "end", sessionId: session.sessionId });
          return;
        }
        pushState(session);
        greet(session);
        return;
      }
      case "applyWebPsk": {
        const session = sessionFor(data);
        const psk = data.psk;
        try {
          if (!session || !session.tab) return;
          session.tab.applyWebPsk(psk);
          safeSend(session, data.last);
          post({ type: "passwordApplied", sessionId: session.sessionId });
        } catch (error) {
          if (session && isActive(session)) {
            post({
              type: "passwordError",
              sessionId: session.sessionId,
              error: typeof error === "string" ? error : "refused",
            });
          }
        } finally {
          psk?.fill?.(0);
        }
        return;
      }
      case "setRoute": {
        const session = sessionFor(data);
        if (!session) return;
        session.routeIsUnproxied = Boolean(data.isUnproxied);
        session.lane.consider();
        pushState(session);
        return;
      }
      case "resetDatagramBackoff":
        resetDatagramBackoff(datagramCounts);
        return;
      case "inputPointerButtons": {
        const session = sessionFor(data);
        if (!session?.tab || !isSocketOpen(session)) return;
        try {
          if (typeof session.tab.datagramPointerButtons === "function") {
            session.lane.sendPointerButtons(data.x, data.y, data.buttons);
          } else {
            safeSend(session, session.tab.pointerButtons(data.x, data.y, data.buttons));
          }
        } catch (_error) {
        }
        return;
      }
      case "inputMotion": {
        const session = sessionFor(data);
        if (!session?.tab || !isSocketOpen(session)) return;
        try {
          if (typeof session.tab.datagramMotion === "function") {
            session.lane.sendMotion(data.dx, data.dy, data.buttons);
          } else {
            safeSend(session, session.tab.motion(data.dx, data.dy, data.buttons));
          }
        } catch (_error) {
        }
        return;
      }
      case "inputWheel": {
        const session = sessionFor(data);
        if (!session?.tab || !isSocketOpen(session)) return;
        try {
          if (typeof session.tab.datagramWheel === "function") {
            session.lane.sendWheel(data.dx, data.dy);
          } else {
            safeSend(session, session.tab.wheel(data.dx, data.dy));
          }
        } catch (_error) {
        }
        return;
      }
      case "inputKey": {
        const session = sessionFor(data);
        if (!session?.tab || !isSocketOpen(session)) return;
        try {
          if (typeof session.tab.datagramKey === "function") {
            session.lane.sendKey(data.code, data.isDown, data.isRepeat);
          } else {
            const bytes = session.tab.key(data.code, data.isDown, data.isRepeat);
            if (bytes) safeSend(session, bytes);
          }
        } catch (_error) {
        }
        return;
      }
      case "releaseKey": {
        const session = sessionFor(data);
        if (!session?.tab) return;
        try {
          if (typeof session.tab.datagramReleaseKey === "function") {
            while (session.lane.sendReleaseKey()) {
            }
          } else {
            for (let bytes = session.tab.releaseKey(); bytes; bytes = session.tab.releaseKey()) {
              safeSend(session, bytes);
            }
          }
        } catch (_error) {
        }
        return;
      }
      case "releaseOrdinaryKey": {
        const session = sessionFor(data);
        if (!session?.tab) return;
        try {
          if (typeof session.tab.datagramReleaseOrdinaryKey === "function") {
            while (session.lane.sendReleaseOrdinaryKey()) {
            }
          } else {
            for (let bytes = session.tab.releaseOrdinaryKey(); bytes; bytes = session.tab.releaseOrdinaryKey()) {
              safeSend(session, bytes);
            }
          }
        } catch (_error) {
        }
        return;
      }
      case "inputText": {
        const session = sessionFor(data);
        if (!session?.tab || typeof session.tab.text !== "function") return;
        try {
          const bytes = session.tab.text(data.text);
          if (bytes) safeSend(session, bytes);
        } catch (_error) {
        }
        return;
      }
      case "quality": {
        const session = sessionFor(data);
        if (!session?.tab || !isSocketOpen(session)) return;
        try {
          safeSend(
            session,
            session.tab.quality(
              data.serial,
              data.manual,
              data.scalePermille,
              data.priority,
              data.maxFps,
              data.maxBitrateKbps,
              data.reduceAudio,
            ),
          );
        } catch (_error) {
        }
        return;
      }
      case "choose": {
        const session = sessionFor(data);
        if (!session?.tab) return;
        try {
          chooseCodec(session, data.codec);
        } catch (_error) {
          post({ type: "end", sessionId: session.sessionId });
        }
        return;
      }
      case "listen": {
        const session = sessionFor(data);
        if (!session?.tab || !isSocketOpen(session)) return;
        try {
          safeSend(session, session.tab.listen());
        } catch (_error) {
        }
        return;
      }
      case "shown": {
        const session = sessionFor(data);
        if (!session?.tab) return;
        acknowledge(session, data.frame);
        return;
      }
      case "cursorMode": {
        const session = sessionFor(data);
        if (!session?.tab || typeof session.tab.cursorMode !== "function" || !isSocketOpen(session)) return;
        try {
          safeSend(session, session.tab.cursorMode(Boolean(data.local)));
        } catch (_error) {
          post({ type: "end", sessionId: session.sessionId });
        }
        return;
      }
      case "diagnosticsMode": {
        const session = sessionFor(data);
        if (!session?.tab || typeof session.tab.sendDiagnosticsMode !== "function" || !isSocketOpen(session)) return;
        try {
          const msg = session.tab.sendDiagnosticsMode(Boolean(data.enabled));
          if (msg && msg.length > 0) safeSend(session, msg);
        } catch (_error) {
        }
        return;
      }
      case "setDatagramSrttUs": {
        const session = sessionFor(data);
        session?.tab?.setDatagramSrttUs?.(data.srttUs);
        return;
      }
      case "micRequest": {
        const session = sessionFor(data);
        if (!session?.tab || !isSocketOpen(session)) return;
        try {
          safeSend(session, session.tab.setMicRequest(data.state, Boolean(data.aecActive)));
        } catch (_error) {
        }
        return;
      }
      case "micOpus": {
        const session = sessionFor(data);
        if (!session?.tab || !session.tab.hostOffersMic?.()) return;
        let pkt = null;
        try {
          pkt = session.tab.sendMicOpus(
            data.seq,
            data.captureUs,
            data.codec,
            data.flags,
            toOwnedBytes(data.bytes),
          );
          const bytes = pkt.bytes();
          if (pkt.isDatagram) {
            session.lane.sendMicDatagram(bytes);
          } else {
            safeSend(session, bytes);
          }
        } catch (_error) {
        } finally {
          pkt?.free?.();
        }
        return;
      }
      case "p2pConsent": {
        const session = sessionFor(data);
        if (!session?.tab || !isSocketOpen(session)) return;
        try {
          safeSend(session, session.tab.p2pConsent(Boolean(data.allow)));
        } catch (_error) {
        }
        return;
      }
      case "p2pRtcSignal": {
        const session = sessionFor(data);
        if (!session?.tab || !isSocketOpen(session)) return;
        try {
          safeSend(session, session.tab.p2pRtcSignal(data.id, data.kind, data.payload));
        } catch (_error) {
        }
        return;
      }
      case "laneConsider":
        sessionFor(data)?.lane?.consider?.();
        return;
      case "laneClose":
        sessionFor(data)?.lane?.close?.();
        return;
      case "laneOnline":
        sessionFor(data)?.lane?.onOnline?.();
        return;
      case "laneVisible":
        sessionFor(data)?.lane?.onVisible?.();
        return;
      case "laneDecodeFailed":
        sessionFor(data)?.lane?.decodeFailed?.(data.frame);
        return;
      case "webrtcAttach": {
        const session = sessionFor(data);
        if (!session) return;
        const proxy = {
          bufferedAmount: 0,
          onmessage: null,
          send(bytes) {
            const owned = toOwnedBytes(bytes);
            post({ type: "webrtcSend", sessionId: session.sessionId, bytes: owned }, [owned.buffer]);
          },
          close() {
            post({ type: "webrtcClose", sessionId: session.sessionId });
          },
        };
        session.webrtcProxy = proxy;
        session.lane.attachWebRtcChannel(proxy);
        pushState(session);
        return;
      }
      case "webrtcDatagram": {
        const session = sessionFor(data);
        if (!session?.webrtcProxy?.onmessage) return;
        session.webrtcProxy.onmessage({ data: data.bytes });
        return;
      }
      case "webrtcBufferedAmount": {
        const session = sessionFor(data);
        if (session?.webrtcProxy && typeof data.bufferedAmount === "number") {
          session.webrtcProxy.bufferedAmount = data.bufferedAmount;
        }
        return;
      }
      case "webrtcDetach": {
        const session = sessionFor(data);
        if (!session) return;
        const proxy = session.webrtcProxy;
        session.webrtcProxy = null;
        session.lane.detachWebRtcChannel(proxy);
        pushState(session);
        return;
      }
      case "pollTelemetry": {
        const session = sessionFor(data);
        if (!session) return;
        flushRxBytes(session);
        pushState(session);
        return;
      }
      case "closeSession": {
        const session = sessionFor(data);
        if (session) closeSession(session);
        return;
      }
      case "close":
        closeSession(current);
        closeVideoPort();
        return;
      default:
        return;
    }
  };
}

if (typeof self !== "undefined" && typeof self.postMessage === "function") {
  const handle = createTransportWorkerHandler({
    post: (message, transfer = []) => self.postMessage(message, transfer),
  });
  self.onmessage = ({ data }) => {
    void handle(data);
    if (data?.type === "close") self.close();
  };
}
