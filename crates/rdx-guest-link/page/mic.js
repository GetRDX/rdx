// Browser viewer-to-host microphone capture, three-layer AEC, WebCodecs AudioEncoder Opus
// encoding, and Noise/datagram transport with backpressure.
// Always defaults OFF on connect, reconnect, interruption, and teardown.

export const MIC_REQ_OFF = 0;
export const MIC_REQ_ACTIVE = 1;
export const MIC_REQ_PTT = 2;

export const MIC_HOST_READY = 0;
export const MIC_HOST_ACTIVE = 1;
export const MIC_HOST_OFF = 2;
export const MIC_HOST_DRIVER_MISSING = 3;
export const MIC_HOST_DRIVER_ERROR = 4;
export const MIC_HOST_PAUSED = 5;
export const MIC_HOST_DISALLOWED = 6;

export const CODEC_OPUS_MONO_20MS = 3;
export const CODEC_OPUS_MONO_10MS = 4;
export const FLAG_RESET = 0x01;
export const FLAG_PAUSE = 0x02;
export const PAUSE_PACKETS = 3;
export const WS_MIC_BACKPRESSURE_BYTES = 16384;

const SAMPLE_RATE = 48000;
const CHANNELS = 1;
const FRAME_20MS_SAMPLES = 960;
const FRAME_20MS_US = 20000;
const FRAME_10MS_SAMPLES = 480;
const FRAME_10MS_US = 10000;
const BITRATE_BPS = 32000;
const MAX_OPUS_BYTES = 400;
const MAX_ENCODE_QUEUE = 4;
const WORKLET_NAME = "rdx-mic-capture";
const OPUS_SILENCE_20MS = new Uint8Array([0xf8, 0xff, 0xfe]);
const OPUS_SILENCE_10MS = new Uint8Array([0xf0, 0xff, 0xfe]);

/// Whether this browser runs on WebKit's OS VoiceProcessingIO audio engine (macOS Safari or any
/// iOS/iPadOS browser), which cancels tab AudioContext playback natively under echoCancellation: true.
export function isWebKitAudio(nav = globalThis.navigator) {
  const ua = typeof nav?.userAgent === "string" ? nav.userAgent : "";
  if (!ua) return false;
  if (/iPhone|iPad|iPod/i.test(ua)) return true;
  if (/Macintosh/i.test(ua) && typeof nav?.maxTouchPoints === "number" && nav.maxTouchPoints > 1) {
    return true;
  }
  return /Safari\//i.test(ua) && !/(Chrome|Chromium|CriOS|Edg|OPR|Firefox|FxiOS)/i.test(ua);
}

/// Prioritized WebCodecs AudioEncoder configs: RFC 6562 constant-bitrate VoIP Opus with in-band
/// FEC and DTX off, falling back without bitrateMode only if a browser rejects that key.
export function buildAudioEncoderConfigs(frameDurationUs = FRAME_20MS_US) {
  return [
    {
      codec: "opus",
      sampleRate: SAMPLE_RATE,
      numberOfChannels: CHANNELS,
      bitrate: BITRATE_BPS,
      bitrateMode: "constant",
      opus: { application: "voip", frameDuration: frameDurationUs, usedtx: false, useinbandfec: true },
    },
    {
      codec: "opus",
      sampleRate: SAMPLE_RATE,
      numberOfChannels: CHANNELS,
      bitrate: BITRATE_BPS,
      bitrateMode: "constant",
      opus: { frameDuration: frameDurationUs, usedtx: false, useinbandfec: true },
    },
    {
      codec: "opus",
      sampleRate: SAMPLE_RATE,
      numberOfChannels: CHANNELS,
      bitrate: BITRATE_BPS,
      opus: { application: "voip", frameDuration: frameDurationUs, usedtx: false, useinbandfec: true },
    },
    {
      codec: "opus",
      sampleRate: SAMPLE_RATE,
      numberOfChannels: CHANNELS,
      bitrate: BITRATE_BPS,
      opus: { frameDuration: frameDurationUs, usedtx: false, useinbandfec: true },
    },
    {
      codec: "opus",
      sampleRate: SAMPLE_RATE,
      numberOfChannels: CHANNELS,
      bitrate: BITRATE_BPS,
    },
  ];
}

function isBlockedHostState(hostState) {
  return (
    hostState === MIC_HOST_OFF ||
    hostState === MIC_HOST_DRIVER_MISSING ||
    hostState === MIC_HOST_DRIVER_ERROR ||
    hostState === MIC_HOST_PAUSED ||
    hostState === MIC_HOST_DISALLOWED
  );
}

function classifyGetUserMediaError(error) {
  const name = typeof error?.name === "string" ? error.name : "";
  if (name === "NotAllowedError" || name === "PermissionDeniedError" || name === "SecurityError") {
    return "permission_denied";
  }
  return "no_input";
}

function stopMediaStream(stream) {
  if (!stream) return;
  try {
    for (const track of stream.getTracks?.() ?? []) {
      track.onended = null;
      try {
        track.stop?.();
      } catch (_error) {
        // Ignore stop errors on already-ended tracks.
      }
    }
  } catch (_error) {
    // Ignore teardown errors on media streams.
  }
}

export function createMic({
  tab,
  lane = () => null,
  getSound = () => null,
  sendStream,
  isSocketOpen,
  getSocketBufferedAmount = () => 0,
  isOver = () => false,
  words,
  stateNote = () => undefined,
  driverMissingNote = null,
  now = () => performance.now(),
  navigator: nav = globalThis.navigator,
  Context = globalThis.AudioContext,
  WorkletNode = globalThis.AudioWorkletNode,
  Encoder = globalThis.AudioEncoder,
  AudioDataCtor = globalThis.AudioData,
  onChange = () => {},
  onLevel = () => {},
}) {
  let offered = false;
  let hostState = null;
  let accepts10ms = false;
  let active10ms = false;
  let mode = "toggle";
  let localPhase = "off";
  let activeRequestState = MIC_REQ_OFF;
  let hasSentRequest = false;
  let selectedDeviceId = "";
  let devices = [];
  let noiseSuppression = true;
  let activeEchoCancellation = true;
  let applyingConstraints = false;
  let viewerAecActive = false;
  let needsLoopback = false;
  let aecUnavailable = false;
  let localError = null;
  let level = 0;
  let seq = 0;
  let needsReset = true;
  let attemptGen = 0;
  let packetsSent = 0;
  let packetsDropped = 0;

  let stream = null;
  let track = null;
  let captureContext = null;
  let sourceNode = null;
  let workletNode = null;
  let encoder = null;
  let encodeTimestampUs = 0;

  function activeNote() {
    if (hostState !== null && isBlockedHostState(hostState)) {
      if (hostState === MIC_HOST_DRIVER_MISSING && typeof driverMissingNote === "function") {
        return driverMissingNote() ?? stateNote(hostState) ?? words.hostDriverMissing;
      }
      return stateNote(hostState) ?? null;
    }
    if (localError === "permission_denied") return words.permissionDenied;
    if (localError === "no_input") return words.noInputDevice;
    if (localError === "unsupported") return words.browserUnsupported;
    if (localError === "interrupted") return words.turnedOffInterrupted;
    if (localError === "reconnect") return words.turnedOffReconnect;
    if (aecUnavailable && localPhase !== "off") return words.aecUnavailableNote;
    return null;
  }

  function snapshot() {
    const isLive = localPhase === "live" && hostState === MIC_HOST_ACTIVE;
    const isOn = localPhase === "starting" || localPhase === "live";
    return {
      offered,
      hostState,
      accepts10ms,
      active10ms,
      mode,
      localPhase,
      isOn,
      isLive,
      isBlocked: hostState !== null && isBlockedHostState(hostState),
      canSendVoiceTrigger: offered && hostState === MIC_HOST_ACTIVE,
      viewerAecActive,
      aecUnavailable,
      localError,
      note: activeNote(),
      level,
      selectedDeviceId,
      devices: devices.slice(),
      noiseSuppression,
      packetsSent,
      packetsDropped,
    };
  }

  function emitChange() {
    onChange(snapshot());
  }

  function setLevel(next) {
    const clamped = Number.isFinite(next) ? Math.max(0, Math.min(1, next)) : 0;
    if (clamped === level) return;
    level = clamped;
    onLevel(level);
  }

  function sealAndSendOpus(opusBytes, captureUs, flags) {
    const owner = tab();
    if (!owner || isOver() || !owner.hostOffersMic?.()) return false;
    if (!opusBytes || opusBytes.length === 0 || opusBytes.length > MAX_OPUS_BYTES) return false;

    const activeLane = lane();
    const willUseDatagram = activeLane?.canSendMic?.() === true && owner.canSendDatagramMic?.() === true;
    const isPause = (flags & FLAG_PAUSE) !== 0;

    if (!willUseDatagram) {
      if (!isSocketOpen()) {
        packetsDropped += 1;
        return false;
      }
      if (!isPause && getSocketBufferedAmount() > WS_MIC_BACKPRESSURE_BYTES) {
        packetsDropped += 1;
        return false;
      }
    }

    const codec = active10ms ? CODEC_OPUS_MONO_10MS : CODEC_OPUS_MONO_20MS;
    let pkt;
    try {
      pkt = owner.sendMicOpus(seq, captureUs, codec, flags, opusBytes);
    } catch (_error) {
      packetsDropped += 1;
      return false;
    }
    seq = (seq + 1) >>> 0;
    try {
      const bytes = pkt.bytes();
      if (pkt.isDatagram) {
        const sent = activeLane?.sendMicDatagram?.(bytes) === true;
        if (sent) packetsSent += 1;
        else packetsDropped += 1;
        return sent;
      }
      if (isSocketOpen()) {
        sendStream(bytes);
        packetsSent += 1;
        return true;
      }
      packetsDropped += 1;
      return false;
    } finally {
      pkt.free?.();
    }
  }

  function emitPausePackets() {
    let captureUs = Math.max(0, Math.round(now() * 1000));
    const silence = active10ms ? OPUS_SILENCE_10MS : OPUS_SILENCE_20MS;
    const stepUs = active10ms ? FRAME_10MS_US : FRAME_20MS_US;
    for (let i = 0; i < PAUSE_PACKETS; i += 1) {
      sealAndSendOpus(silence, captureUs, FLAG_PAUSE);
      captureUs += stepUs;
    }
  }

  function sendMicRequest(reqState, aecActive) {
    const owner = tab();
    if (!owner || isOver() || !isSocketOpen() || !owner.hostOffersMic?.()) return false;
    try {
      const bytes = owner.setMicRequest(reqState, Boolean(aecActive));
      sendStream(bytes);
      return true;
    } catch (_error) {
      return false;
    }
  }

  function handleEncodedOpus(opusBytes, captureUs) {
    if (localPhase !== "live" || hostState !== MIC_HOST_ACTIVE || isOver()) return;
    const flags = needsReset ? FLAG_RESET : 0;
    if (sealAndSendOpus(opusBytes, captureUs, flags)) {
      needsReset = false;
    }
  }

  function teardownPipeline() {
    if (workletNode) {
      try {
        workletNode.port.onmessage = null;
        workletNode.port.postMessage({ type: "stop" });
        workletNode.disconnect?.();
      } catch (_error) {
        // Ignore worklet teardown errors.
      }
      workletNode = null;
    }
    if (sourceNode) {
      try {
        sourceNode.disconnect?.();
      } catch (_error) {
        // Ignore source disconnect errors.
      }
      sourceNode = null;
    }
    if (encoder) {
      try {
        if (encoder.state !== "closed") encoder.close?.();
      } catch (_error) {
        // Ignore encoder close errors.
      }
      encoder = null;
    }
    if (captureContext) {
      try {
        if (captureContext.state !== "closed") captureContext.close?.();
      } catch (_error) {
        // Ignore capture AudioContext close errors.
      }
      captureContext = null;
    }
    if (track) {
      track.onended = null;
      track = null;
    }
    active10ms = false;
    activeEchoCancellation = true;
    applyingConstraints = false;
    stopMediaStream(stream);
    stream = null;
    needsLoopback = false;
    const sound = getSound();
    if (sound?.setAecLoopback) {
      Promise.resolve(sound.setAecLoopback(false)).catch(() => {});
    }
    setLevel(0);
  }

  function stop({ emitPause = true, sendOff = true, error = null } = {}) {
    attemptGen += 1;
    const wasOn = localPhase !== "off";
    const wasHostActive = hostState === MIC_HOST_ACTIVE;
    const shouldSendOff = sendOff && hasSentRequest;
    localPhase = "off";
    activeRequestState = MIC_REQ_OFF;
    hasSentRequest = false;
    needsReset = true;
    aecUnavailable = false;
    if (error !== null) localError = error;

    if (emitPause && wasOn && wasHostActive) {
      emitPausePackets();
    }
    if (shouldSendOff) {
      sendMicRequest(MIC_REQ_OFF, viewerAecActive);
    }
    viewerAecActive = false;
    teardownPipeline();
    emitChange();
  }

  async function refreshDevices() {
    const enumerate = nav?.mediaDevices?.enumerateDevices;
    if (typeof enumerate !== "function") return devices;
    try {
      const list = await enumerate.call(nav.mediaDevices);
      const inputs = [];
      let idx = 1;
      for (const item of list ?? []) {
        if (item?.kind !== "audioinput" || !item.deviceId) continue;
        inputs.push({
          deviceId: item.deviceId,
          label: item.label || `${words.microphone} ${idx}`,
        });
        idx += 1;
      }
      devices = inputs;
      if (selectedDeviceId && !devices.some((d) => d.deviceId === selectedDeviceId)) {
        selectedDeviceId = "";
      }
      emitChange();
    } catch (_error) {
    }
    return devices;
  }

  async function selectWebCodecsConfig(prefer10ms) {
    if (typeof Encoder !== "function" || typeof AudioDataCtor !== "function") return null;
    if (typeof Encoder.isConfigSupported !== "function") return null;
    if (prefer10ms) {
      for (const config of buildAudioEncoderConfigs(FRAME_10MS_US)) {
        if (config.opus?.frameDuration !== FRAME_10MS_US) continue;
        try {
          const result = await Encoder.isConfigSupported(config);
          if (result?.supported === true) return { config, is10ms: true };
        } catch (_error) {
        }
      }
    }
    for (const config of buildAudioEncoderConfigs(FRAME_20MS_US)) {
      try {
        const result = await Encoder.isConfigSupported(config);
        if (result?.supported === true) return { config, is10ms: false };
      } catch (_error) {
      }
    }
    return null;
  }

  function feedPcmFrame(pcm) {
    if (localPhase === "off" || isOver() || !encoder) return;
    if (encoder.state !== "configured" || (encoder.encodeQueueSize ?? 0) > MAX_ENCODE_QUEUE) {
      packetsDropped += 1;
      return;
    }
    let audioData = null;
    try {
      audioData = new AudioDataCtor({
        format: "f32",
        sampleRate: SAMPLE_RATE,
        numberOfFrames: pcm.length,
        numberOfChannels: CHANNELS,
        timestamp: encodeTimestampUs,
        data: pcm,
      });
      encodeTimestampUs += Math.round((pcm.length / SAMPLE_RATE) * 1e6);
      encoder.encode(audioData);
    } catch (_error) {
      stop({ emitPause: true, sendOff: true, error: "unsupported" });
    } finally {
      audioData?.close?.();
    }
  }

  async function start(requestState) {
    const owner = tab();
    if (!offered || !owner || isOver() || !owner.hostOffersMic?.()) return false;
    if (hostState !== null && isBlockedHostState(hostState)) {
      emitChange();
      return false;
    }
    const getUserMedia = nav?.mediaDevices?.getUserMedia;
    if (typeof getUserMedia !== "function" || typeof Context !== "function") {
      localError = "unsupported";
      emitChange();
      return false;
    }

    const gen = ++attemptGen;
    localPhase = "starting";
    activeRequestState = requestState;
    localError = null;
    aecUnavailable = false;
    needsReset = true;
    encodeTimestampUs = 0;
    emitChange();

    let acquiredStream = null;
    let acquiredContext = null;
    let acquiredEncoder = null;
    let acquiredWorklet = null;
    let acquiredSource = null;

    const cleanupAcquired = () => {
      try {
        acquiredWorklet?.port?.postMessage?.({ type: "stop" });
        acquiredWorklet?.disconnect?.();
      } catch (_error) {
        // Ignore teardown errors.
      }
      try {
        acquiredSource?.disconnect?.();
      } catch (_error) {
        // Ignore teardown errors.
      }
      try {
        if (acquiredEncoder && acquiredEncoder.state !== "closed") acquiredEncoder.close?.();
      } catch (_error) {
        // Ignore teardown errors.
      }
      try {
        if (acquiredContext && acquiredContext.state !== "closed") acquiredContext.close?.();
      } catch (_error) {
        // Ignore teardown errors.
      }
      stopMediaStream(acquiredStream);
    };

    const failStart = (errorCode) => {
      cleanupAcquired();
      localPhase = "off";
      activeRequestState = MIC_REQ_OFF;
      localError = errorCode;
      emitChange();
      return false;
    };

    try {
      const selected = await selectWebCodecsConfig(accepts10ms);
      if (gen !== attemptGen || isOver()) {
        cleanupAcquired();
        return false;
      }
      if (!selected) {
        return failStart("unsupported");
      }
      const encoderConfig = selected.config;
      const use10ms = selected.is10ms;
      const frameSamples = use10ms ? FRAME_10MS_SAMPLES : FRAME_20MS_SAMPLES;

      const startedNoiseSuppression = noiseSuppression;
      const audioConstraints = {
        echoCancellation: true,
        noiseSuppression: startedNoiseSuppression,
        autoGainControl: true,
        channelCount: CHANNELS,
        sampleRate: SAMPLE_RATE,
        ...(selectedDeviceId ? { deviceId: { exact: selectedDeviceId } } : {}),
      };
      try {
        acquiredStream = await getUserMedia.call(nav.mediaDevices, { audio: audioConstraints });
      } catch (error) {
        if (gen !== attemptGen || isOver()) {
          cleanupAcquired();
          return false;
        }
        return failStart(classifyGetUserMediaError(error));
      }
      if (gen !== attemptGen || isOver()) {
        cleanupAcquired();
        return false;
      }

      const audioTrack = acquiredStream.getAudioTracks?.()?.[0] ?? null;
      if (!audioTrack) {
        return failStart("no_input");
      }

      let appliedNoiseSuppression = startedNoiseSuppression;
      const caps = audioTrack.getCapabilities?.();
      if (Array.isArray(caps?.echoCancellation) && caps.echoCancellation.includes("all")) {
        const targetNs = noiseSuppression;
        try {
          await audioTrack.applyConstraints?.({
            echoCancellation: "all",
            noiseSuppression: targetNs,
            autoGainControl: true,
            channelCount: CHANNELS,
            sampleRate: SAMPLE_RATE,
          });
          appliedNoiseSuppression = targetNs;
        } catch (_error) {
        }
        if (gen !== attemptGen || isOver()) {
          cleanupAcquired();
          return false;
        }
      }

      const settings = audioTrack.getSettings?.() ?? {};
      const ecSetting = settings.echoCancellation;
      const hasAllAec = ecSetting === "all";
      const trackEchoCancellation = hasAllAec ? "all" : true;
      if (appliedNoiseSuppression !== noiseSuppression && typeof audioTrack.applyConstraints === "function") {
        try {
          await audioTrack.applyConstraints({
            echoCancellation: trackEchoCancellation,
            noiseSuppression,
            autoGainControl: true,
            channelCount: CHANNELS,
            sampleRate: SAMPLE_RATE,
          });
        } catch (_error) {
        }
        if (gen !== attemptGen || isOver()) {
          cleanupAcquired();
          return false;
        }
      }
      const hasBasicAec = ecSetting === true || ecSetting === "remote-only" || hasAllAec;
      const webkit = isWebKitAudio(nav);
      let aecActive = false;
      let wantLoopback = false;

      if (hasAllAec) {
        aecActive = true;
      } else if (webkit) {
        aecActive = ecSetting !== false;
      } else if (hasBasicAec) {
        wantLoopback = true;
        const sound = getSound();
        if (sound?.setAecLoopback) {
          const playing = sound.isPlaying?.() === true;
          const loopbackOk = await Promise.resolve(sound.setAecLoopback(true)).catch(() => false);
          if (gen !== attemptGen || isOver()) {
            if (gen === attemptGen) {
              Promise.resolve(sound.setAecLoopback(false)).catch(() => {});
            }
            cleanupAcquired();
            return false;
          }
          aecActive = playing ? loopbackOk === true : true;
        } else {
          aecActive = true;
        }
      } else {
        aecActive = false;
      }

      acquiredEncoder = new Encoder({
        output(chunk) {
          if (gen !== attemptGen || !chunk || chunk.byteLength <= 0 || chunk.byteLength > MAX_OPUS_BYTES) {
            return;
          }
          const bytes = new Uint8Array(chunk.byteLength);
          chunk.copyTo(bytes);
          handleEncodedOpus(bytes, Math.max(0, Math.round(now() * 1000)));
        },
        error() {
          if (gen === attemptGen) {
            stop({ emitPause: true, sendOff: true, error: "unsupported" });
          }
        },
      });
      acquiredEncoder.configure(encoderConfig);

      acquiredContext = new Context({ sampleRate: SAMPLE_RATE, latencyHint: "interactive" });
      if (typeof acquiredContext.resume === "function") {
        await Promise.resolve(acquiredContext.resume()).catch(() => {});
      }
      if (
        !acquiredContext.audioWorklet ||
        typeof acquiredContext.audioWorklet.addModule !== "function" ||
        typeof WorkletNode !== "function"
      ) {
        throw new Error("AudioWorklet unavailable");
      }
      await acquiredContext.audioWorklet.addModule(new URL("./mic-worklet.js", import.meta.url));
      if (gen !== attemptGen || isOver()) {
        if (wantLoopback && gen === attemptGen) {
          Promise.resolve(getSound()?.setAecLoopback?.(false)).catch(() => {});
        }
        cleanupAcquired();
        return false;
      }

      acquiredSource = acquiredContext.createMediaStreamSource(acquiredStream);
      acquiredWorklet = new WorkletNode(acquiredContext, WORKLET_NAME, {
        numberOfInputs: 1,
        numberOfOutputs: 0,
        channelCount: CHANNELS,
        processorOptions: { frameSamples },
      });
      acquiredWorklet.port.onmessage = ({ data }) => {
        if (gen !== attemptGen || !data || data.type !== "pcm") return;
        const peak = typeof data.peak === "number" ? data.peak : 0;
        setLevel(Math.max(peak, level * 0.65));
        if (data.pcm) {
          feedPcmFrame(data.pcm);
          if (
            gen === attemptGen &&
            workletNode === acquiredWorklet &&
            data.pcm instanceof Float32Array &&
            data.pcm.buffer.byteLength > 0 &&
            typeof acquiredWorklet.port.postMessage === "function"
          ) {
            try {
              acquiredWorklet.port.postMessage({ type: "recycle", pcm: data.pcm }, [data.pcm.buffer]);
            } catch (_error) {
            }
          }
        }
      };
      acquiredSource.connect(acquiredWorklet);

      stream = acquiredStream;
      track = audioTrack;
      active10ms = use10ms;
      activeEchoCancellation = trackEchoCancellation;
      captureContext = acquiredContext;
      sourceNode = acquiredSource;
      workletNode = acquiredWorklet;
      encoder = acquiredEncoder;
      viewerAecActive = aecActive;
      needsLoopback = wantLoopback;
      aecUnavailable = !aecActive;

      audioTrack.onended = () => {
        if (gen === attemptGen && localPhase !== "off") {
          stop({ emitPause: true, sendOff: true, error: "interrupted" });
        }
      };

      if (!sendMicRequest(requestState, viewerAecActive)) {
        stop({ emitPause: false, sendOff: false });
        return false;
      }
      hasSentRequest = true;

      if (hostState === MIC_HOST_ACTIVE) {
        localPhase = "live";
        needsReset = true;
      }
      emitChange();
      void refreshDevices();
      return true;
    } catch (_error) {
      if (gen !== attemptGen) {
        cleanupAcquired();
        return false;
      }
      const sound = getSound();
      if (sound?.setAecLoopback) Promise.resolve(sound.setAecLoopback(false)).catch(() => {});
      viewerAecActive = false;
      needsLoopback = false;
      aecUnavailable = false;
      return failStart("unsupported");
    }
  }

  return {
    snapshot,

    onOffered(initialHostState = undefined, { reconnectedFromLive = false } = {}) {
      offered = true;
      if (typeof initialHostState === "number") hostState = initialHostState;
      if (reconnectedFromLive) localError = "reconnect";
      emitChange();
    },

    onHostState(nextState, nextAccepts10ms = false) {
      hostState = nextState;
      accepts10ms = Boolean(nextAccepts10ms);
      if (nextState === MIC_HOST_ACTIVE) {
        if (localPhase === "starting") {
          localPhase = "live";
          needsReset = true;
        }
        emitChange();
        return;
      }
      if (isBlockedHostState(nextState)) {
        if (localPhase !== "off") {
          // Host already rejected or paused mic: tear down locally without bouncing MIC_REQUEST::Off.
          stop({ emitPause: false, sendOff: false });
        } else {
          emitChange();
        }
        return;
      }
      if (nextState === MIC_HOST_READY && localPhase === "live") {
        stop({ emitPause: false, sendOff: false });
        return;
      }
      emitChange();
    },

    /// Called if sound.js enables/disables loopback AEC after playback starts mid-mic-session.
    onSoundAecLoopbackChange(active) {
      if (!needsLoopback || localPhase === "off") return;
      const nextAec = Boolean(active);
      if (nextAec === viewerAecActive) return;
      viewerAecActive = nextAec;
      aecUnavailable = !nextAec;
      if (activeRequestState !== MIC_REQ_OFF) {
        sendMicRequest(activeRequestState, viewerAecActive);
      }
      emitChange();
    },

    /// Arms loopback AEC on a newly created sound player if mic already needs it.
    syncAecLoopback() {
      if (!needsLoopback || localPhase === "off") return;
      const sound = getSound();
      if (sound?.setAecLoopback) {
        Promise.resolve(sound.setAecLoopback(true))
          .then((ok) => {
            if (localPhase !== "off" && needsLoopback && sound.isPlaying?.()) {
              this.onSoundAecLoopbackChange(ok);
            }
          })
          .catch(() => {
            if (localPhase !== "off" && needsLoopback && sound.isPlaying?.()) {
              this.onSoundAecLoopbackChange(false);
            }
          });
      }
    },

    async toggle() {
      if (localPhase !== "off") {
        stop({ emitPause: true, sendOff: true });
        return false;
      }
      return start(mode === "ptt" ? MIC_REQ_PTT : MIC_REQ_ACTIVE);
    },

    async setEnabled(enabled) {
      if (!enabled) {
        if (localPhase !== "off") stop({ emitPause: true, sendOff: true });
        return false;
      }
      if (localPhase !== "off") return true;
      return start(mode === "ptt" ? MIC_REQ_PTT : MIC_REQ_ACTIVE);
    },

    setMode(nextMode) {
      const normalized = nextMode === "ptt" ? "ptt" : "toggle";
      if (normalized === mode) return;
      mode = normalized;
      if (mode === "ptt" && localPhase !== "off") {
        // Switching to Hold-to-Talk turns continuous mic off so it only streams while held.
        stop({ emitPause: true, sendOff: true });
        return;
      }
      emitChange();
    },

    async pressPtt() {
      if (localPhase !== "off") return true;
      return start(MIC_REQ_PTT);
    },

    releasePtt() {
      if (localPhase === "off") return;
      if (activeRequestState === MIC_REQ_PTT) {
        stop({ emitPause: true, sendOff: true });
      }
    },

    async setDevice(deviceId) {
      const next = typeof deviceId === "string" ? deviceId : "";
      if (next === selectedDeviceId) return;
      selectedDeviceId = next;
      emitChange();
      if (localPhase !== "off") {
        const req = activeRequestState;
        stop({ emitPause: true, sendOff: true });
        await start(req);
      }
    },

    async setNoiseSuppression(enabled) {
      const next = Boolean(enabled);
      if (next === noiseSuppression) return;
      noiseSuppression = next;
      emitChange();
      if (applyingConstraints || !track || typeof track.applyConstraints !== "function") return;
      applyingConstraints = true;
      try {
        while (track && typeof track.applyConstraints === "function") {
          const target = noiseSuppression;
          const activeTrack = track;
          try {
            await activeTrack.applyConstraints({
              echoCancellation: activeEchoCancellation,
              noiseSuppression: target,
              autoGainControl: true,
              channelCount: CHANNELS,
              sampleRate: SAMPLE_RATE,
            });
          } catch (_error) {
            // Some browsers reject live constraint updates; the next capture uses the new value.
            break;
          }
          if (track !== activeTrack || noiseSuppression === target) break;
        }
      } finally {
        applyingConstraints = false;
      }
    },

    refreshDevices,

    isActive() {
      return localPhase !== "off";
    },

    stop,
  };
}
