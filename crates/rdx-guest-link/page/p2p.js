// Browser Guest & Web Connect Direct WebRTC P2P controller (issue #814 Phase 3B).
//
// Bilateral consent is strictly enforced: RTCPeerConnection is NEVER constructed until BOTH the
// host advertised HOST_CAP_WEBRTC_P2P and sent P2pConsent(allow=true) AND the user explicitly
// opted in. SDP Offer/Answer and trickle ICE candidates move strictly inside the Noise-encrypted
// stream (tag 28), and no third-party STUN server is ever configured.

export const RTC_SIGNAL_OFFER = 1;
export const RTC_SIGNAL_ANSWER = 2;
export const RTC_SIGNAL_CANDIDATE = 3;
export const RTC_SIGNAL_END_OF_CANDIDATES = 4;

export const P2P_CHANNEL_LABEL = "rdx-dg";
export const P2P_STORAGE_KEY = "rdx.p2p.direct.v1";
export const MAX_REMOTE_CANDIDATES = 64;
export const MAX_CANDIDATE_LENGTH = 1024;

export const P2P_BADGE_DIRECT = "Direct (P2P)";
export const P2P_BADGE_WAITING_HOST = "P2P: Waiting for host";
export const P2P_BADGE_CONNECTING = "P2P: Connecting…";
export const P2P_BADGE_HOST_OFF = "P2P: Host off";
export const P2P_BADGE_UNAVAILABLE = "P2P: Unavailable";
export const P2P_BADGE_RELAYED = "P2P: Relayed";
export const P2P_ENABLE_LABEL = "Direct P2P…";
export const P2P_REVOKE_LABEL = "Switch to relayed";
export const P2P_TURN_OFF_LABEL = "Turn off direct P2P";
const ICE_DISCONNECTED_GRACE_MS = 1_500;
const P2P_CONNECT_TIMEOUT_MS = 10_000;
const P2P_RETRY_BACKOFF_MS = [2_000, 8_000, 25_000];
// Periodic background re-probe after fast retries are exhausted so transient ICE failures
// do not strand an opted-in session on the relay permanently.
const P2P_REPROBE_MS = 120_000;
const P2P_HEALTHY_RESET_MS = 15_000;

export const P2P_PROMPT_TITLE = "Try a direct peer-to-peer connection?";
export const P2P_PROMPT_DETAILS = [
  "This lets your browser and the host computer exchange IP addresses and connect directly over WebRTC for lower latency.",
  "Video, audio, and input stay end-to-end encrypted. Both you and the host must allow direct P2P before any direct connection is attempted.",
  "You can switch back to the relayed connection at any time without dropping your session.",
];
export const P2P_CANCEL_LABEL = "Stay relayed";
export const P2P_CONFIRM_ONCE_LABEL = "Allow for this session";
export const P2P_CONFIRM_SAVE_LABEL = "Allow and save for later";

const RELAY_STUN_URL = /^stun:[A-Za-z0-9.:[\]-]+$/;
const ALLOWED_CANDIDATE_TYPES = new Set(["host", "srflx", "prflx", "relay"]);
const ALLOWED_PROTOCOLS = new Set(["udp", "tcp"]);

function finiteNonNeg(value) {
  return typeof value === "number" && Number.isFinite(value) && value >= 0 ? value : null;
}

function allowCandidateType(value) {
  return typeof value === "string" && ALLOWED_CANDIDATE_TYPES.has(value) ? value : "unknown";
}

function allowProtocol(value) {
  if (typeof value !== "string") return "unknown";
  const lower = value.toLowerCase();
  return ALLOWED_PROTOCOLS.has(lower) ? lower : "unknown";
}

/// Host-scoped storage key for Web Connect P2P preference, or null when persistence is disabled.
export function p2pStorageKey(hostId) {
  return typeof hostId === "string" && hostId.length > 0 ? `${P2P_STORAGE_KEY}.${hostId}` : null;
}

/// Reads the optional local preference for a scoped key, failing safe (false) if disabled or blocked.
export function readSavedP2pPreference(storage = globalThis.localStorage, storageKey = null) {
  if (typeof storageKey !== "string" || storageKey.length === 0) return false;
  try {
    return storage?.getItem?.(storageKey) === "1";
  } catch (_error) {
    return false;
  }
}

/// Persists or clears the optional local preference for a scoped key, failing safe if disabled or blocked.
export function writeSavedP2pPreference(enabled, storage = globalThis.localStorage, storageKey = null) {
  if (typeof storageKey !== "string" || storageKey.length === 0) return false;
  try {
    if (!storage) return false;
    if (enabled) storage.setItem?.(storageKey, "1");
    else storage.removeItem?.(storageKey);
    return true;
  } catch (_error) {
    return false;
  }
}

/// Builds the RTCPeerConnection `iceServers` list: empty by default, or only an explicit RDX relay
/// STUN URL when provided. Never configures third-party STUN/TURN servers.
export function buildIceServers(relayStun) {
  if (typeof relayStun === "string" && RELAY_STUN_URL.test(relayStun)) {
    return [{ urls: relayStun }];
  }
  return [];
}

/// Bilateral-consent WebRTC P2P controller for one session.
export function createP2pController({
  PeerConnection = globalThis.RTCPeerConnection,
  storage = globalThis.localStorage,
  storageKey = null,
  relayStun = null,
  isOver = () => false,
  send,
  tab,
  onChannelOpen = () => {},
  onChannelClose = () => {},
  onStateChange = () => {},
}) {
  const canPersist = typeof storageKey === "string" && storageKey.length > 0;
  let hostSupported = false;
  let hostAllows = false;
  let hostConsentSeen = false;
  let userAllows = false;
  let attemptFailed = false;
  let retryLocked = false;
  let isClosed = false;
  let pc = null;
  let dc = null;
  let connectTimer = null;
  let disconnectTimer = null;
  let retryTimer = null;
  let healthyTimer = null;
  let retryCount = 0;
  let attemptId = 0;
  let remoteDescriptionSet = false;
  let answerPending = false;
  let endOfCandidatesReceived = false;
  let acceptedCandidates = 0;
  let pendingCandidates = [];
  let routeState = "relayed"; // "relayed" | "connecting" | "direct"

  function clearConnectTimer() {
    clearTimeout(connectTimer);
    connectTimer = null;
  }

  function clearDisconnectTimer() {
    clearTimeout(disconnectTimer);
    disconnectTimer = null;
  }

  function clearRetryTimer() {
    clearTimeout(retryTimer);
    retryTimer = null;
  }

  function clearHealthyTimer() {
    clearTimeout(healthyTimer);
    healthyTimer = null;
  }

  const canNegotiate = () =>
    !isClosed && !isOver() && !retryLocked && hostSupported && hostAllows && userAllows && pc === null;

  function scheduleRetry() {
    if (!canNegotiate() || retryTimer !== null) {
      return;
    }
    const delay = retryCount < P2P_RETRY_BACKOFF_MS.length
      ? P2P_RETRY_BACKOFF_MS[retryCount]
      : P2P_REPROBE_MS;
    retryCount = Math.min(retryCount + 1, P2P_RETRY_BACKOFF_MS.length);
    retryTimer = setTimeout(() => {
      retryTimer = null;
      if (canNegotiate()) maybeStartNegotiation();
    }, delay);
  }

  function snapshot() {
    return {
      hostSupported,
      hostAllows,
      hostConsentSeen,
      userAllows,
      routeState,
      attemptFailed,
      hasPeerConnection: pc !== null,
      attemptId,
    };
  }

  function notify() {
    onStateChange(snapshot());
  }

  function sendConsent(allow) {
    const owner = tab();
    if (!owner || isOver() || isClosed) return;
    try {
      send(owner.p2pConsent(Boolean(allow)));
    } catch (_error) {
      // Tab refused or host does not support WebRTC P2P.
    }
  }

  function sendSignal(id, kind, payload) {
    const owner = tab();
    if (!owner || isOver() || isClosed) return false;
    try {
      send(owner.p2pRtcSignal(id, kind, payload));
      return true;
    } catch (_error) {
      // Ignore signaling send errors if session is closing.
      return false;
    }
  }

  function teardownPeer(notifyClose, { failed = false, retry = false } = {}) {
    clearConnectTimer();
    clearDisconnectTimer();
    clearHealthyTimer();
    if (!retry) clearRetryTimer();
    const closingDc = dc;
    const closingPc = pc;
    dc = null;
    pc = null;
    remoteDescriptionSet = false;
    answerPending = false;
    endOfCandidatesReceived = false;
    acceptedCandidates = 0;
    pendingCandidates = [];
    if (failed) attemptFailed = true;
    const wasActive = routeState !== "relayed" || closingDc !== null || closingPc !== null;
    routeState = "relayed";
    if (closingDc) {
      closingDc.onopen = null;
      closingDc.onclose = null;
      closingDc.onerror = null;
      closingDc.onmessage = null;
      try {
        closingDc.close?.();
      } catch (_error) {
        // Ignore close errors.
      }
    }
    if (closingPc) {
      closingPc.onicecandidate = null;
      closingPc.onconnectionstatechange = null;
      closingPc.oniceconnectionstatechange = null;
      try {
        closingPc.close?.();
      } catch (_error) {
        // Ignore close errors.
      }
    }
    if (notifyClose && closingDc) {
      onChannelClose(closingDc);
    }
    if (retry) scheduleRetry();
    if (wasActive || failed) notify();
  }

  function maybeStartNegotiation() {
    if (!canNegotiate()) return;
    clearRetryTimer();
    if (typeof PeerConnection !== "function") {
      attemptFailed = true;
      notify();
      return;
    }
    attemptFailed = false;
    attemptId = ((attemptId + 1) & 0xff) || 1;
    const mineAttempt = attemptId;
    let minePc;
    let mineDc;
    try {
      minePc = new PeerConnection({ iceServers: buildIceServers(relayStun) });
      pc = minePc;
      mineDc = minePc.createDataChannel(P2P_CHANNEL_LABEL, {
        ordered: false,
        maxRetransmits: 0,
      });
    } catch (_error) {
      teardownPeer(false, { failed: true, retry: false });
      return;
    }
    remoteDescriptionSet = false;
    answerPending = false;
    endOfCandidatesReceived = false;
    acceptedCandidates = 0;
    pendingCandidates = [];
    routeState = "connecting";

    const isStale = () => isClosed || isOver() || pc !== minePc || attemptId !== mineAttempt;

    clearConnectTimer();
    connectTimer = setTimeout(() => {
      connectTimer = null;
      if (!isStale() && routeState === "connecting") {
        teardownPeer(true, { failed: true, retry: true });
      }
    }, P2P_CONNECT_TIMEOUT_MS);

    mineDc.binaryType = "arraybuffer";
    dc = mineDc;

    minePc.onicecandidate = (event) => {
      if (isStale()) return;
      const cand = event?.candidate?.candidate;
      if (typeof cand === "string" && cand.length > 0) {
        sendSignal(mineAttempt, RTC_SIGNAL_CANDIDATE, cand);
      } else {
        sendSignal(mineAttempt, RTC_SIGNAL_END_OF_CANDIDATES, "");
      }
    };

    const isTerminal = (state) => state === "failed" || state === "closed";
    const isConnHealthy = (state) => state === undefined || state === "connected";
    const isIceHealthy = (state) => state === undefined || state === "connected" || state === "completed";
    const checkState = () => {
      if (isStale()) return;
      const conn = minePc.connectionState;
      const ice = minePc.iceConnectionState;
      if (isTerminal(conn) || isTerminal(ice)) {
        teardownPeer(true, { failed: true, retry: true });
        return;
      }
      if (conn === "disconnected" || ice === "disconnected") {
        if (disconnectTimer === null) {
          disconnectTimer = setTimeout(() => {
            disconnectTimer = null;
            if (isStale()) return;
            if (!isConnHealthy(minePc.connectionState) || !isIceHealthy(minePc.iceConnectionState)) {
              teardownPeer(true, { failed: true, retry: true });
            }
          }, ICE_DISCONNECTED_GRACE_MS);
        }
        return;
      }
      if (isConnHealthy(conn) && isIceHealthy(ice)) {
        clearDisconnectTimer();
      }
    };
    minePc.onconnectionstatechange = checkState;
    minePc.oniceconnectionstatechange = checkState;

    mineDc.onopen = () => {
      if (isStale() || dc !== mineDc) return;
      clearConnectTimer();
      clearDisconnectTimer();
      clearHealthyTimer();
      healthyTimer = setTimeout(() => {
        healthyTimer = null;
        if (!isStale() && routeState === "direct") {
          retryCount = 0;
        }
      }, P2P_HEALTHY_RESET_MS);
      routeState = "direct";
      notify();
      onChannelOpen(mineDc, minePc);
    };
    mineDc.onclose = () => {
      if (pc === minePc) teardownPeer(true, { failed: true, retry: true });
    };
    mineDc.onerror = () => {
      if (pc === minePc) teardownPeer(true, { failed: true, retry: true });
    };

    notify();

    Promise.resolve()
      .then(() => minePc.createOffer())
      .then((offer) => {
        if (isStale()) return null;
        return Promise.resolve(minePc.setLocalDescription(offer)).then(() => {
          if (isStale()) return null;
          const sdp = minePc.localDescription?.sdp ?? offer?.sdp;
          if (typeof sdp !== "string" || sdp.length === 0 || !sendSignal(mineAttempt, RTC_SIGNAL_OFFER, sdp)) {
            teardownPeer(true, { failed: true, retry: true });
          }
          return null;
        });
      })
      .catch(() => {
        if (pc === minePc) teardownPeer(true, { failed: true, retry: true });
      });
  }

  function flushPendingCandidates(minePc, mineAttempt) {
    const queued = pendingCandidates;
    pendingCandidates = [];
    for (const item of queued) {
      if (isClosed || isOver() || pc !== minePc || attemptId !== mineAttempt) return;
      Promise.resolve(minePc.addIceCandidate(item)).catch(() => {});
    }
  }

  /// Called once the session is admitted and the host's capabilities are known.
  function onHostReady() {
    if (isClosed || isOver()) return;
    hostSupported = tab()?.hostSupportsWebRtcP2p?.() === true;
    if (!hostSupported) {
      notify();
      return;
    }
    if (canPersist && readSavedP2pPreference(storage, storageKey)) {
      userAllows = true;
      sendConsent(true);
      maybeStartNegotiation();
    }
    notify();
  }

  /// Shows the explicit IP-visibility confirmation card before first enable.
  function requestEnable(showCard, hideCard) {
    if (isClosed || isOver() || !hostSupported || userAllows) return;
    const cancel = {
      label: P2P_CANCEL_LABEL,
      isPrimary: true,
      isCancel: true,
      run() {
        hideCard();
      },
    };
    const once = {
      label: P2P_CONFIRM_ONCE_LABEL,
      isPrimary: false,
      run() {
        hideCard();
        enable(false);
      },
    };
    const actions = [cancel, once];
    if (canPersist) {
      actions.push({
        label: P2P_CONFIRM_SAVE_LABEL,
        isPrimary: false,
        run() {
          hideCard();
          enable(true);
        },
      });
    }
    showCard(P2P_PROMPT_TITLE, actions, P2P_PROMPT_DETAILS);
  }

  /// Records explicit user opt-in and advertises encrypted consent to the host.
  function enable(savePreference = false) {
    if (isClosed || isOver() || !hostSupported) return;
    if (savePreference && canPersist) writeSavedP2pPreference(true, storage, storageKey);
    attemptFailed = false;
    retryLocked = false;
    retryCount = 0;
    clearRetryTimer();
    if (!userAllows) {
      userAllows = true;
      sendConsent(true);
    }
    maybeStartNegotiation();
    notify();
  }

  /// Handles encrypted tag 26 `P2pConsent` from the host.
  function onHostConsent(allow) {
    if (isClosed || isOver()) return;
    const wasHostAllowed = hostAllows;
    hostConsentSeen = true;
    hostAllows = Boolean(allow);
    if (!hostAllows) {
      if (!retryLocked) attemptFailed = false;
      retryCount = 0;
      teardownPeer(true, { failed: false, retry: false });
      notify();
      return;
    }
    if (retryLocked) {
      notify();
      return;
    }
    if (!wasHostAllowed) {
      retryCount = 0;
      clearRetryTimer();
      maybeStartNegotiation();
    }
    notify();
  }

  /// Handles encrypted tag 28 `P2pRtcSignal` from the host.
  function onHostSignal({ attemptId: id, kind, payload }) {
    if (isClosed || isOver() || !pc || !hostAllows || !userAllows || id !== attemptId) {
      return;
    }
    const minePc = pc;
    const mineAttempt = attemptId;
    if (kind === RTC_SIGNAL_ANSWER) {
      if (remoteDescriptionSet || answerPending || typeof payload !== "string") return;
      answerPending = true;
      Promise.resolve(minePc.setRemoteDescription({ type: "answer", sdp: payload }))
        .then(() => {
          if (isClosed || isOver() || pc !== minePc || attemptId !== mineAttempt) return;
          answerPending = false;
          remoteDescriptionSet = true;
          flushPendingCandidates(minePc, mineAttempt);
        })
        .catch(() => {
          if (pc === minePc) teardownPeer(true, { failed: true, retry: true });
        });
    } else if (kind === RTC_SIGNAL_CANDIDATE) {
      if (
        typeof payload !== "string" ||
        payload.length > MAX_CANDIDATE_LENGTH ||
        !payload.startsWith("candidate:")
      ) {
        return;
      }
      if (acceptedCandidates >= MAX_REMOTE_CANDIDATES) {
        retryLocked = true;
        teardownPeer(true, { failed: true, retry: false });
        return;
      }
      acceptedCandidates += 1;
      const candidate = { candidate: payload, sdpMid: "0", sdpMLineIndex: 0 };
      if (remoteDescriptionSet) {
        Promise.resolve(minePc.addIceCandidate(candidate)).catch(() => {});
      } else {
        pendingCandidates.push(candidate);
      }
    } else if (kind === RTC_SIGNAL_END_OF_CANDIDATES) {
      if (endOfCandidatesReceived) return;
      endOfCandidatesReceived = true;
      if (remoteDescriptionSet) {
        Promise.resolve(minePc.addIceCandidate(null)).catch(() => {});
      } else {
        pendingCandidates.push(null);
      }
    }
  }

  /// Called when the datagram lane gave up on an open WebRTC channel (e.g. exhausted HELLO retries,
  /// or a fatal security/protocol failure when `fatal` is true).
  function onDirectFailed(fatal = false) {
    if (isClosed || isOver() || !userAllows || !hostAllows) return;
    if (fatal) {
      retryLocked = true;
      teardownPeer(false, { failed: true, retry: false });
      return;
    }
    if (pc === null && attemptFailed) return;
    teardownPeer(false, { failed: true, retry: true });
  }

  /// Called when the browser reports network connectivity returned: resets transient retry
  /// backoff (strictly preserving `retryLocked`, bilateral consent, and closed guards) and re-probes.
  function onOnline() {
    if (!canNegotiate() || retryTimer === null) return;
    clearRetryTimer();
    retryCount = 0;
    maybeStartNegotiation();
  }

  /// 1-click revoke ("Switch to relayed" / "Turn off direct P2P"): sends P2pConsent(false) before
  /// DATAGRAM_SILENT so the host revokes direct P2P without counting a transport fallback,
  /// immediately closes RTCPeerConnection, clears any saved preference, and keeps the session alive
  /// on the relayed path.
  function revoke({ clearSaved = true } = {}) {
    if (isClosed) return;
    userAllows = false;
    attemptFailed = false;
    retryLocked = false;
    retryCount = 0;
    if (clearSaved && canPersist) writeSavedP2pPreference(false, storage, storageKey);
    if (hostSupported) sendConsent(false);
    teardownPeer(true, { failed: false, retry: false });
    notify();
  }

  /// Reads strictly allowlisted numeric and enum transport telemetry from the active
  /// RTCPeerConnection and data channel. Never reads or stores IPs, ports, URLs, candidate
  /// strings, or SDP.
  async function getStats() {
    const minePc = pc;
    const mineDc = dc;
    if (!minePc || typeof minePc.getStats !== "function") return null;
    let report;
    try {
      report = await minePc.getStats();
    } catch (_error) {
      return null;
    }
    if (isClosed || isOver() || pc !== minePc || !report) return null;
    const byId = new Map();
    const entries = [];
    if (typeof report.forEach === "function") {
      report.forEach((entry, key) => {
        if (entry && typeof entry === "object") {
          const id = typeof entry.id === "string" ? entry.id : key;
          if (typeof id === "string") byId.set(id, entry);
          entries.push(entry);
        }
      });
    } else if (typeof report[Symbol.iterator] === "function") {
      for (const item of report) {
        const entry = Array.isArray(item) ? item[1] : item;
        if (entry && typeof entry === "object") {
          if (typeof entry.id === "string") byId.set(entry.id, entry);
          entries.push(entry);
        }
      }
    }
    let selectedPair = null;
    for (const entry of entries) {
      if (entry.type === "transport" && typeof entry.selectedCandidatePairId === "string") {
        const pair = byId.get(entry.selectedCandidatePairId);
        if (pair && pair.type === "candidate-pair") {
          selectedPair = pair;
          break;
        }
      }
    }
    if (!selectedPair) {
      selectedPair =
        entries.find(
          (entry) =>
            entry.type === "candidate-pair" &&
            entry.state === "succeeded" &&
            (entry.nominated === true || entry.selected === true),
        ) ??
        entries.find((entry) => entry.type === "candidate-pair" && entry.state === "succeeded") ??
        null;
    }
    let dataChannelStat = null;
    for (const entry of entries) {
      if (entry.type === "data-channel") {
        if (entry.label === P2P_CHANNEL_LABEL) {
          dataChannelStat = entry;
          break;
        }
        dataChannelStat ??= entry;
      }
    }
    const localCand =
      selectedPair && typeof selectedPair.localCandidateId === "string"
        ? byId.get(selectedPair.localCandidateId)
        : null;
    const remoteCand =
      selectedPair && typeof selectedPair.remoteCandidateId === "string"
        ? byId.get(selectedPair.remoteCandidateId)
        : null;
    let rttMs = null;
    if (selectedPair) {
      const curRtt = finiteNonNeg(selectedPair.currentRoundTripTime);
      if (curRtt !== null) {
        rttMs = curRtt * 1000;
      } else {
        const totalRtt = finiteNonNeg(selectedPair.totalRoundTripTime);
        const responses = finiteNonNeg(selectedPair.responsesReceived);
        if (totalRtt !== null && responses !== null && responses > 0) {
          rttMs = (totalRtt / responses) * 1000;
        }
      }
    }
    const rawProtocol = localCand?.protocol ?? remoteCand?.protocol;
    return {
      rttMs,
      localType: allowCandidateType(localCand?.candidateType),
      remoteType: allowCandidateType(remoteCand?.candidateType),
      protocol: allowProtocol(rawProtocol),
      bytesSent: finiteNonNeg(selectedPair?.bytesSent) ?? finiteNonNeg(dataChannelStat?.bytesSent),
      bytesReceived: finiteNonNeg(selectedPair?.bytesReceived) ?? finiteNonNeg(dataChannelStat?.bytesReceived),
      packetsSent: finiteNonNeg(selectedPair?.packetsSent),
      packetsReceived: finiteNonNeg(selectedPair?.packetsReceived),
      packetsLost: finiteNonNeg(selectedPair?.packetsLost) ?? finiteNonNeg(selectedPair?.packetsDiscardedOnSend),
      dcBufferedBytes: dc === mineDc ? finiteNonNeg(mineDc?.bufferedAmount) : null,
    };
  }

  /// Silent teardown on session retirement or page unload.
  function close() {
    isClosed = true;
    retryLocked = false;
    retryCount = 0;
    teardownPeer(false, { failed: false, retry: false });
  }

  return {
    onHostReady,
    requestEnable,
    enable,
    onHostConsent,
    onHostSignal,
    onDirectFailed,
    onOnline,
    revoke,
    close,
    getStats,
    state: snapshot,
  };
}
