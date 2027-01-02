// Contract tests for browser microphone capture (`mic-worklet.js`), three-layer AEC
// (`sound.js` loopback + `mic.js`), WebCodecs Opus encoding, WS backpressure Noise-nonce safety,
// 3x FLAG_PAUSE ordering, and datagram lane priority.
import assert from "node:assert/strict";
import { test } from "node:test";

import {
  CODEC_OPUS_MONO_10MS,
  CODEC_OPUS_MONO_20MS,
  createMic,
  FLAG_PAUSE,
  FLAG_RESET,
  MIC_HOST_ACTIVE,
  MIC_HOST_DRIVER_MISSING,
  MIC_HOST_READY,
  MIC_REQ_ACTIVE,
  MIC_REQ_OFF,
  MIC_REQ_PTT,
  PAUSE_PACKETS,
  WS_MIC_BACKPRESSURE_BYTES,
} from "../../page/mic.js";
import { FRAME_10MS_SAMPLES, FRAME_20MS_SAMPLES, MicCaptureFramer, WORKLET_NAME } from "../../page/mic-worklet.js";
import { createSound } from "../../page/sound.js";
import { createDatagramCounts, createLane } from "../../page/datagram.js";

const flush = () => new Promise((resolve) => setImmediate(resolve));

const WORDS = {
  microphone: "Microphone",
  micOn: "Microphone on",
  micOff: "Microphone off",
  micMuted: "Muted",
  micLive: "Mic live",
  micMode: "Mode",
  holdToTalk: "Hold to talk",
  continuous: "Continuous",
  inputDevice: "Input device",
  defaultInput: "System default",
  noiseSuppression: "Noise suppression",
  noiseSuppressionNote: "Reduces background and wind noise. Turn off if your voice sounds muffled.",
  permissionDenied: "Microphone access is denied. Allow RDX to use your microphone in system settings.",
  noInputDevice: "No microphone is available on this device.",
  browserUnsupported: "This browser does not support sending microphone audio.",
  hostDriverMissing: "Install the RDX microphone on the remote computer to use your microphone.",
  hostUnsupported: "This host's version does not support microphone forwarding.",
  hostDisabled: "The host has turned microphone sharing off.",
  guestDisallowed: "This guest link does not allow microphone use.",
  driverError: "The remote microphone could not be started on the host computer.",
  pausedForConnection: "Microphone is paused for a slow connection.",
  bluetoothHfpNote: "Bluetooth headsets switch to hands-free voice quality while the microphone is live.",
  turnedOffReconnect: "Microphone was turned off while reconnecting. Turn it on again when ready.",
  turnedOffInterrupted: "Microphone was turned off by another audio app or call. Turn it on again when ready.",
  aecUnavailableNote: "Echo cancellation is unavailable in this browser. Use headphones or Hold to talk to avoid echo.",
  voiceIsolationNote: "If voice sounds clipped on the remote Mac, switch Mic Mode to Standard in Control Center.",
};

function makeMicTestHarness({
  userAgent = "Mozilla/5.0 Chrome/138.0.0.0 Safari/537.36",
  capabilities = { echoCancellation: [true, false, "all"] },
  initialSettings = { echoCancellation: true },
  rejectApplyAll = false,
  rejectBitrateMode = false,
  reject10ms = false,
  hasAudioEncoder = true,
  canDatagramMic = false,
  soundPlaying = false,
  soundLoopbackOk = true,
} = {}) {
  let clockMs = 100;
  let socketOpen = true;
  let bufferedAmount = 0;
  const streamSent = [];
  const datagramSent = [];
  const micRequests = [];
  const sealedOpus = [];
  const encoderConfigs = [];
  const audioDataClosed = [];
  const applyConstraintsCalls = [];
  const getUserMediaCalls = [];
  const loopbackCalls = [];
  const trackStopped = [];
  const workletPosted = [];
  let activeWorklet = null;
  let activeTrack = null;
  let activeEncoder = null;

  const fakeTab = {
    hostOffersMic: () => true,
    canSendDatagramMic: () => canDatagramMic,
    setMicRequest(state, aecActive) {
      micRequests.push({ state, aecActive });
      return new Uint8Array([36, 1, state, aecActive ? 2 : 0]);
    },
    sendMicOpus(seq, captureUs, codec, flags, opusBytes) {
      sealedOpus.push({ seq, captureUs, codec, flags, bytes: [...opusBytes] });
      const payload = canDatagramMic
        ? new Uint8Array([0xc0, 0x31, flags, ...opusBytes])
        : new Uint8Array([38, flags, ...opusBytes]);
      return {
        get isDatagram() {
          return canDatagramMic;
        },
        bytes: () => payload,
        free() {},
      };
    },
  };

  const fakeLane = {
    canSendMic: () => canDatagramMic,
    sendMicDatagram: (bytes) => {
      datagramSent.push([...bytes]);
      return true;
    },
  };

  const fakeSound = {
    isPlaying: () => soundPlaying,
    async setAecLoopback(enabled) {
      loopbackCalls.push(enabled);
      return enabled ? soundLoopbackOk : false;
    },
  };

  const fakeNav = {
    userAgent,
    maxTouchPoints: 0,
    mediaDevices: {
      async getUserMedia(constraints) {
        getUserMediaCalls.push(constraints);
        const settings = { ...initialSettings };
        const track = {
          onended: null,
          getCapabilities: () => capabilities,
          getSettings: () => ({ ...settings }),
          async applyConstraints(next) {
            applyConstraintsCalls.push(next);
            if (rejectApplyAll && next.echoCancellation === "all") {
              throw new Error("OverconstrainedError");
            }
            if ("echoCancellation" in next) settings.echoCancellation = next.echoCancellation;
          },
          stop() {
            trackStopped.push(true);
          },
        };
        activeTrack = track;
        return {
          constraints,
          getAudioTracks: () => [track],
          getTracks: () => [track],
        };
      },
      async enumerateDevices() {
        return [{ kind: "audioinput", deviceId: "usb-mic-1", label: "Studio USB Mic" }];
      },
    },
  };

  class FakeAudioContext {
    constructor(options) {
      this.options = options;
      this.state = "running";
      this.audioWorklet = { addModule: async () => {} };
    }
    resume() {
      return Promise.resolve();
    }
    createMediaStreamSource(stream) {
      return { stream, connect() {}, disconnect() {} };
    }
    close() {
      this.state = "closed";
    }
  }

  class FakeWorkletNode {
    constructor(_ctx, name, options) {
      this.name = name;
      this.options = options;
      this.port = {
        onmessage: null,
        postMessage(msg, transfer) {
          workletPosted.push({ msg, transfer });
        },
      };
      activeWorklet = this;
    }
    disconnect() {}
  }

  class FakeAudioData {
    constructor(init) {
      Object.assign(this, init);
    }
    close() {
      audioDataClosed.push(this.timestamp);
    }
  }

  class FakeAudioEncoder {
    static async isConfigSupported(config) {
      if (reject10ms && config.opus?.frameDuration === 10000) {
        return { supported: false, config };
      }
      if (rejectBitrateMode && "bitrateMode" in config) {
        return { supported: false, config };
      }
      return { supported: true, config };
    }
    constructor({ output, error }) {
      this.output = output;
      this.error = error;
      this.state = "unconfigured";
      this.encodeQueueSize = 0;
      activeEncoder = this;
    }
    configure(config) {
      this.state = "configured";
      encoderConfigs.push(config);
    }
    encode(data) {
      const encoded = new Uint8Array([0x78, 0x01, 0x02, 0x03]);
      this.output({
        byteLength: encoded.length,
        timestamp: data.timestamp,
        copyTo(dest) {
          dest.set(encoded);
        },
      });
    }
    close() {
      this.state = "closed";
    }
  }

  const changes = [];
  const levels = [];
  const mic = createMic({
    tab: () => fakeTab,
    lane: () => fakeLane,
    getSound: () => fakeSound,
    sendStream: (bytes) => streamSent.push([...bytes]),
    isSocketOpen: () => socketOpen,
    getSocketBufferedAmount: () => bufferedAmount,
    words: WORDS,
    stateNote: (s) => (s === MIC_HOST_DRIVER_MISSING ? WORDS.hostDriverMissing : undefined),
    now: () => clockMs,
    navigator: fakeNav,
    Context: FakeAudioContext,
    WorkletNode: FakeWorkletNode,
    Encoder: hasAudioEncoder ? FakeAudioEncoder : undefined,
    AudioDataCtor: hasAudioEncoder ? FakeAudioData : undefined,
    onChange: (snap) => changes.push(snap),
    onLevel: (lvl) => levels.push(lvl),
  });

  return {
    mic,
    changes,
    levels,
    streamSent,
    datagramSent,
    micRequests,
    sealedOpus,
    encoderConfigs,
    audioDataClosed,
    applyConstraintsCalls,
    getUserMediaCalls,
    loopbackCalls,
    trackStopped,
    workletPosted,
    setClock: (ms) => (clockMs = ms),
    setBufferedAmount: (n) => (bufferedAmount = n),
    setSocketOpen: (open) => (socketOpen = open),
    setCanDatagramMic: (v) => (canDatagramMic = v),
    emitWorkletPcm(pcm = new Float32Array(FRAME_20MS_SAMPLES).fill(0.25), peak = 0.25) {
      activeWorklet.port.onmessage({ data: { type: "pcm", pcm, peak, rms: peak } });
    },
    endTrack: () => activeTrack?.onended?.(),
    getEncoder: () => activeEncoder,
    getWorklet: () => activeWorklet,
  };
}

test("MicCaptureFramer frames 48 kHz 20 ms chunks with peak/RMS, resamples non-48 kHz cleanly across quanta, and registers AudioWorkletProcessor", async () => {
  const native = new MicCaptureFramer({ inputSampleRate: 48000, frameSamples: 960 });
  const chunkA = new Float32Array(480).fill(0.5);
  chunkA[0] = Number.NaN;
  chunkA[1] = 2.5;
  chunkA[2] = -3.0;
  assert.equal(native.push(chunkA).length, 0);
  const emitted = native.push(new Float32Array(480).fill(-0.25));
  assert.equal(emitted.length, 1);
  assert.equal(emitted[0].pcm.length, 960);
  assert.equal(emitted[0].pcm[0], 0, "NaN sanitized to 0");
  assert.equal(emitted[0].pcm[1], 1, "clamped to +1");
  assert.equal(emitted[0].pcm[2], -1, "clamped to -1");
  assert.equal(emitted[0].peak, 1);
  assert.ok(emitted[0].rms > 0.3 && emitted[0].rms < 0.5);

  // 44.1 kHz linear ramp across 128-sample WebAudio quanta emits continuous 48 kHz 960-sample frames.
  const resampler = new MicCaptureFramer({ inputSampleRate: 44100, frameSamples: 960 });
  const totalIn = 1024; // ~23.2 ms at 44.1 kHz -> >= 1 full 20 ms (960-sample) frame at 48 kHz
  const ramp = new Float32Array(totalIn);
  for (let i = 0; i < totalIn; i += 1) ramp[i] = i / totalIn;
  const resampledFrames = [];
  for (let offset = 0; offset < totalIn; offset += 128) {
    resampledFrames.push(...resampler.push(ramp.subarray(offset, offset + 128)));
  }
  assert.equal(resampledFrames.length, 1);
  assert.equal(resampledFrames[0].pcm.length, 960);
  for (let i = 1; i < 960; i += 1) {
    const step = resampledFrames[0].pcm[i] - resampledFrames[0].pcm[i - 1];
    assert.ok(step >= -1e-6 && step < 0.002, `smooth monotonic ramp across quantum boundaries at ${i}: ${step}`);
  }

  // AudioWorkletProcessor registration and clean stop.
  let ProcessorClass = null;
  const prevBase = globalThis.AudioWorkletProcessor;
  const prevRegister = globalThis.registerProcessor;
  const prevRate = globalThis.sampleRate;
  try {
    globalThis.sampleRate = 48000;
    globalThis.AudioWorkletProcessor = class AudioWorkletProcessor {
      constructor() {
        this.port = { onmessage: null, posted: [], postMessage(msg, transfer) { this.posted.push({ msg, transfer }); } };
      }
    };
    globalThis.registerProcessor = (name, ctor) => {
      assert.equal(name, WORKLET_NAME);
      ProcessorClass = ctor;
    };
    await import(`../../page/mic-worklet.js?worklet-test=${Date.now()}`);
    assert.ok(ProcessorClass, "registers rdx-mic-capture");
    const proc = new ProcessorClass();
    for (let q = 0; q < 8; q += 1) {
      assert.equal(proc.process([[new Float32Array(128).fill(0.4)]]), true);
    }
    assert.equal(proc.port.posted.length, 1);
    assert.equal(proc.port.posted[0].msg.pcm.length, 960);
    assert.equal(proc.port.posted[0].transfer.length, 1);
    proc.port.onmessage({ data: { type: "stop" } });
    assert.equal(proc.process([[new Float32Array(128)]]), false, "stopped processor returns false");
  } finally {
    globalThis.AudioWorkletProcessor = prevBase;
    globalThis.registerProcessor = prevRegister;
    globalThis.sampleRate = prevRate;
  }
});

test("sound.js setAecLoopback reroutes gainNode through local RTCPeerConnection loopback to audio.srcObject and restores direct destination when off", async () => {
  const peerConfigs = [];
  const closedPcs = [];
  const audioElements = [];
  const gainConnections = [];
  let gainDisconnects = 0;
  const destStream = { getAudioTracks: () => [{ kind: "audio", id: "t1" }] };
  const mediaDest = { kind: "media-stream-dest", stream: destStream };
  const remoteStream = { kind: "remote-loopback-stream" };

  class FakePeerConnection {
    constructor(config) {
      this.config = config;
      peerConfigs.push(config);
      this.onicecandidate = null;
      this.ontrack = null;
    }
    addTrack(track) {
      this.addedTrack = track;
    }
    async createOffer() {
      return { type: "offer", sdp: "v=0" };
    }
    async setLocalDescription(desc) {
      this.localDescription = desc;
    }
    async setRemoteDescription(desc) {
      this.remoteDescription = desc;
      if (desc.type === "offer") {
        this.ontrack?.({ streams: [remoteStream], track: { kind: "audio" } });
      }
    }
    async createAnswer() {
      return { type: "answer", sdp: "v=0" };
    }
    async addIceCandidate() {}
    close() {
      closedPcs.push(this);
    }
  }

  class FakeDecoder {
    constructor({ output, error }) {
      Object.assign(this, { output, error, decodeQueueSize: 0, state: "unconfigured" });
    }
    configure() { this.state = "configured"; }
    close() { this.state = "closed"; }
  }
  class FakeChunk { constructor(init) { Object.assign(this, init); } }
  const directDest = { kind: "context-dest" };
  class FakeContext {
    constructor() {
      this.state = "running";
      this.currentTime = 0;
      this.destination = directDest;
    }
    resume() { return Promise.resolve(); }
    close() { this.state = "closed"; }
    createGain() {
      return {
        gain: { value: 1 },
        connect: (to) => gainConnections.push(to),
        disconnect: () => (gainDisconnects += 1),
      };
    }
    createMediaStreamDestination() {
      return mediaDest;
    }
  }

  let playShouldReject = false;
  const createAudioElement = () => {
    const el = {
      autoplay: false,
      playsInline: false,
      srcObject: null,
      paused: false,
      play: () => (playShouldReject ? Promise.reject(new Error("blocked")) : Promise.resolve()),
      pause() {
        this.paused = true;
      },
    };
    audioElements.push(el);
    return el;
  };

  const sound = createSound({
    Decoder: FakeDecoder,
    Chunk: FakeChunk,
    Context: FakeContext,
    PeerConnection: FakePeerConnection,
    createAudioElement,
    listen: () => {},
  });
  sound.turnOn();
  assert.equal(gainConnections.at(-1), directDest, "starts connected directly to context.destination");

  const engaged = await sound.setAecLoopback(true);
  assert.equal(engaged, true);
  assert.equal(sound.isAecLoopbackActive(), true);
  assert.deepEqual(peerConfigs, [{ iceServers: [] }, { iceServers: [] }], "strictly local loopback with zero ICE servers");
  assert.equal(audioElements[0].srcObject, remoteStream);
  assert.equal(gainConnections.at(-1), mediaDest, "gainNode rerouted to MediaStreamAudioDestinationNode");

  await sound.setAecLoopback(false);
  assert.equal(sound.isAecLoopbackActive(), false);
  assert.equal(closedPcs.length, 2, "both loopback peer connections closed");
  assert.equal(audioElements[0].srcObject, null, "audio element srcObject cleared");
  assert.equal(gainConnections.at(-1), directDest, "restores direct context.destination immediately when off");

  // Failed audio.play() keeps direct context.destination intact without disconnecting playback.
  playShouldReject = true;
  const disconnectsBeforeFail = gainDisconnects;
  const failed = await sound.setAecLoopback(true);
  assert.equal(failed, false);
  assert.equal(gainDisconnects, disconnectsBeforeFail, "never disconnects direct destination when audio.play rejects");
  assert.equal(sound.isAecLoopbackActive(), false);
  sound.stop();
});

test("sound.js deduplicates concurrent engageAecLoopback calls, stops loopback tracks on teardown, and ignores stale superseded rejections", async () => {
  let pcCount = 0;
  let offerCalls = 0;
  let rejectFirstOffer = null;
  let resolveSecondOffer = null;
  let destTracksStopped = 0;
  let remoteTracksStopped = 0;
  const aecChanges = [];

  class SlowPeerConnection {
    constructor() {
      this.id = ++pcCount;
      this.onicecandidate = null;
      this.ontrack = null;
    }
    addTrack() {}
    createOffer() {
      offerCalls += 1;
      if (offerCalls === 1) {
        return new Promise((_resolve, reject) => {
          rejectFirstOffer = () => reject(new Error("stale offer rejected"));
        });
      }
      return new Promise((resolve) => {
        resolveSecondOffer = () => resolve({ type: "offer", sdp: "v=0" });
      });
    }
    async setLocalDescription() {}
    async setRemoteDescription(desc) {
      if (desc.type === "offer") {
        const remoteStream = {
          getTracks: () => [{ stop: () => { remoteTracksStopped += 1; } }],
        };
        this.ontrack?.({ streams: [remoteStream], track: { kind: "audio" } });
      }
    }
    async createAnswer() {
      return { type: "answer", sdp: "v=0" };
    }
    async addIceCandidate() {}
    close() {}
  }

  class FakeDecoder {
    constructor({ output, error }) { Object.assign(this, { output, error, decodeQueueSize: 0, state: "unconfigured" }); }
    configure() { this.state = "configured"; }
    close() { this.state = "closed"; }
  }
  class FakeChunk { constructor(init) { Object.assign(this, init); } }
  class FakeContext {
    constructor() { this.state = "running"; this.destination = { kind: "direct" }; }
    resume() { return Promise.resolve(); }
    close() { this.state = "closed"; }
    createGain() { return { gain: { value: 1 }, connect() {}, disconnect() {} }; }
    createMediaStreamDestination() {
      const track = { kind: "audio", stop: () => { destTracksStopped += 1; } };
      return { stream: { getAudioTracks: () => [track], getTracks: () => [track] } };
    }
  }
  const createAudioElement = () => ({ autoplay: false, playsInline: false, srcObject: null, play: () => Promise.resolve(), pause() {} });

  const sound = createSound({
    Decoder: FakeDecoder,
    Chunk: FakeChunk,
    Context: FakeContext,
    PeerConnection: SlowPeerConnection,
    createAudioElement,
    onAecLoopbackChange: (active) => aecChanges.push(active),
    listen: () => {},
  });

  // Mic requested loopback before sound turned on: turnOn() + syncAecLoopback() -> setAecLoopback(true)
  // in the same tick must share ONE RTCPeerConnection pair instead of spawning two pairs.
  await sound.setAecLoopback(true);
  sound.turnOn();
  const concurrent = sound.setAecLoopback(true);
  assert.equal(pcCount, 2, "only one loopback RTCPeerConnection pair is created across turnOn + setAecLoopback");
  assert.equal(offerCalls, 1);

  // Cancel gen=1 and start gen=2 before gen=1 rejects.
  await sound.setAecLoopback(false);
  const second = sound.setAecLoopback(true);
  assert.equal(offerCalls, 2);
  resolveSecondOffer();
  assert.equal(await second, true);
  assert.equal(sound.isAecLoopbackActive(), true);
  assert.deepEqual(aecChanges, [true]);

  // Now reject superseded gen=1: must NOT flip onAecLoopbackChange(false).
  rejectFirstOffer();
  assert.equal(await concurrent, false);
  assert.equal(sound.isAecLoopbackActive(), true);
  assert.deepEqual(aecChanges, [true], "stale superseded rejection must not emit onAecLoopbackChange(false)");

  // Disabling loopback stops both dest.stream and audio.srcObject tracks.
  await sound.setAecLoopback(false);
  assert.ok(destTracksStopped >= 1, "dest.stream tracks stopped on loopback teardown");
  assert.equal(remoteTracksStopped, 1, "audio.srcObject tracks stopped on loopback teardown");
  sound.stop();
});

test("mic.js requests echoCancellation:'all' when supported, encodes CBR VoIP Opus, gates media on MIC_HOST_ACTIVE, drops WS backlog before sealing, and emits 3x FLAG_PAUSE before Off", async () => {
  const h = makeMicTestHarness({
    capabilities: { echoCancellation: [true, false, "all"] },
    initialSettings: { echoCancellation: true },
    soundPlaying: true,
    canDatagramMic: false,
  });
  h.mic.onOffered(MIC_HOST_READY);
  assert.equal(h.mic.snapshot().isOn, false, "defaults OFF on connect");
  assert.equal(h.micRequests.length, 0);

  const started = await h.mic.toggle();
  assert.equal(started, true);
  assert.equal(h.applyConstraintsCalls.length, 1);
  assert.equal(h.applyConstraintsCalls[0].echoCancellation, "all");
  assert.deepEqual(h.loopbackCalls, [], "skips RTCPeerConnection loopback when echoCancellation:'all' is active");
  assert.deepEqual(h.micRequests, [{ state: MIC_REQ_ACTIVE, aecActive: true }]);
  assert.equal(h.encoderConfigs[0].bitrateMode, "constant");
  assert.equal(h.encoderConfigs[0].opus.application, "voip");
  assert.equal(h.encoderConfigs[0].opus.usedtx, false);
  assert.equal(h.encoderConfigs[0].opus.useinbandfec, true);

  // PCM emitted before host confirms MIC_HOST_ACTIVE is never sealed/sent.
  h.emitWorkletPcm();
  assert.equal(h.sealedOpus.length, 0);

  // Host confirms Active -> first Opus frame carries FLAG_RESET, subsequent carries 0.
  h.mic.onHostState(MIC_HOST_ACTIVE, false);
  h.emitWorkletPcm();
  h.emitWorkletPcm();
  assert.equal(h.sealedOpus.length, 2);
  assert.equal(h.sealedOpus[0].codec, CODEC_OPUS_MONO_20MS);
  assert.equal(h.sealedOpus[0].flags, FLAG_RESET);
  assert.equal(h.sealedOpus[1].flags, 0);
  assert.equal(h.audioDataClosed.length, 3, "every AudioData is explicitly closed");

  // WS backpressure > 16384 bytes drops stale frames BEFORE calling sendMicOpus (preserving Noise nonces).
  h.setBufferedAmount(WS_MIC_BACKPRESSURE_BYTES + 1);
  h.emitWorkletPcm();
  assert.equal(h.sealedOpus.length, 2, "must not seal on Noise WS when bufferedAmount > 16384");
  assert.equal(h.mic.snapshot().packetsDropped, 1);

  // Clear backpressure, switch to datagram lane -> routes 0x31 datagram.
  h.setBufferedAmount(0);
  h.setCanDatagramMic(true);
  h.emitWorkletPcm();
  assert.equal(h.datagramSent.length, 1);
  assert.equal(h.datagramSent[0][1], 0x31);

  // Turning mic OFF emits 3x FLAG_PAUSE packets strictly BEFORE sending MIC_REQ_OFF.
  const sentBeforeStop = h.streamSent.length;
  h.setCanDatagramMic(false);
  await h.mic.toggle();
  const tail = h.streamSent.slice(sentBeforeStop);
  assert.equal(tail.length, PAUSE_PACKETS + 1);
  for (let i = 0; i < PAUSE_PACKETS; i += 1) {
    assert.equal(tail[i][0], 38, "tag 38 MicAudio pause frame");
    assert.equal(tail[i][1], FLAG_PAUSE, "FLAG_PAUSE set");
  }
  assert.deepEqual(tail[PAUSE_PACKETS], [36, 1, MIC_REQ_OFF, 2], "MIC_REQ_OFF follows 3x FLAG_PAUSE");
  assert.equal(h.trackStopped.length, 1, "microphone MediaStreamTrack stopped");

  // Hold-to-Talk sends MIC_REQ_PTT (2) on press and 3x FLAG_PAUSE + MIC_REQ_OFF on release.
  h.mic.onHostState(MIC_HOST_READY, false);
  assert.equal(await h.mic.pressPtt(), true);
  assert.deepEqual(h.micRequests.at(-1), { state: MIC_REQ_PTT, aecActive: true });
  h.mic.onHostState(MIC_HOST_ACTIVE, false);
  const beforePttUp = h.streamSent.length;
  h.mic.releasePtt();
  const pttTail = h.streamSent.slice(beforePttUp);
  assert.equal(pttTail.length, PAUSE_PACKETS + 1);
  assert.deepEqual(pttTail[PAUSE_PACKETS], [36, 1, MIC_REQ_OFF, 2]);
});

test("mic.js stops late-resolving MediaStreamTrack and sends zero wire requests if cancelled during getUserMedia", async () => {
  let resolveGum;
  const lateStopped = [];
  const micRequests = [];
  const mic = createMic({
    tab: () => ({
      hostOffersMic: () => true,
      setMicRequest(state, aecActive) {
        micRequests.push({ state, aecActive });
        return new Uint8Array([36, 1, state, aecActive ? 2 : 0]);
      },
    }),
    sendStream: () => {},
    isSocketOpen: () => true,
    words: WORDS,
    navigator: {
      userAgent: "Mozilla/5.0 Chrome/138.0.0.0 Safari/537.36",
      mediaDevices: {
        getUserMedia: () => new Promise((resolve) => { resolveGum = resolve; }),
      },
    },
    Context: class {},
    Encoder: class { static async isConfigSupported(c) { return { supported: true, config: c }; } },
    AudioDataCtor: class {},
  });
  mic.onOffered(MIC_HOST_READY);
  const pending = mic.toggle();
  await flush();
  mic.stop({ emitPause: true, sendOff: true });
  const lateTrack = { onended: null, stop: () => lateStopped.push(true) };
  resolveGum({ getAudioTracks: () => [lateTrack], getTracks: () => [lateTrack] });
  assert.equal(await pending, false);
  assert.equal(lateStopped.length, 1, "late MediaStreamTrack stopped immediately");
  assert.deepEqual(micRequests, [], "cancelling during getUserMedia emits zero wire requests");
});

test("mic.js engages sound loopback on non-Safari browsers without 'all', reports AEC unavailable when loopback fails, handles bitrateMode fallback, and surfaces browserUnsupported when WebCodecs Opus is unavailable", async () => {
  // Older Chromium without "all" engages sound loopback while playing.
  const olderChrome = makeMicTestHarness({
    userAgent: "Mozilla/5.0 Chrome/120.0.0.0 Safari/537.36",
    capabilities: { echoCancellation: [true, false] },
    initialSettings: { echoCancellation: true },
    soundPlaying: true,
    soundLoopbackOk: true,
  });
  olderChrome.mic.onOffered(MIC_HOST_READY);
  assert.equal(await olderChrome.mic.toggle(), true);
  assert.deepEqual(olderChrome.loopbackCalls, [true]);
  assert.deepEqual(olderChrome.micRequests, [{ state: MIC_REQ_ACTIVE, aecActive: true }]);
  await olderChrome.mic.toggle();
  assert.deepEqual(olderChrome.loopbackCalls, [true, false], "restores direct playback on mute");

  // When loopback fails while sound plays, reports viewer_aec_active=false and surfaces MIC_AEC_UNAVAILABLE_NOTE.
  const failedLoopback = makeMicTestHarness({
    userAgent: "Mozilla/5.0 Firefox/131.0",
    capabilities: { echoCancellation: [true, false] },
    initialSettings: { echoCancellation: true },
    soundPlaying: true,
    soundLoopbackOk: false,
  });
  failedLoopback.mic.onOffered(MIC_HOST_READY);
  assert.equal(await failedLoopback.mic.toggle(), true);
  assert.deepEqual(failedLoopback.micRequests, [{ state: MIC_REQ_ACTIVE, aecActive: false }]);
  assert.equal(failedLoopback.mic.snapshot().note, WORDS.aecUnavailableNote);
  failedLoopback.mic.stop({ emitPause: false, sendOff: false });

  // Safari/WebKit uses OS VoiceProcessingIO without loopback and falls back cleanly if bitrateMode is rejected.
  const safari = makeMicTestHarness({
    userAgent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_0) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15",
    capabilities: { echoCancellation: [true, false] },
    initialSettings: { echoCancellation: true },
    rejectBitrateMode: true,
    soundPlaying: true,
  });
  safari.mic.onOffered(MIC_HOST_READY);
  assert.equal(await safari.mic.toggle(), true);
  assert.deepEqual(safari.loopbackCalls, [], "WebKit never builds RTCPeerConnection loopback");
  assert.equal("bitrateMode" in safari.encoderConfigs[0], false, "omits bitrateMode only when rejected");
  safari.mic.stop({ emitPause: false, sendOff: false });

  // Browsers without WebCodecs AudioEncoder fail honestly with browserUnsupported before calling getUserMedia.
  let legacyGumCalls = 0;
  const legacyMic = createMic({
    tab: () => ({ hostOffersMic: () => true }),
    sendStream: () => {},
    isSocketOpen: () => true,
    words: WORDS,
    navigator: {
      userAgent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0) AppleWebKit/605.1.15 Version/17.5 Safari/605.1.15",
      mediaDevices: {
        getUserMedia: async () => {
          legacyGumCalls += 1;
          throw new Error("should not be called when AudioEncoder is unavailable");
        },
      },
    },
    Context: class {},
    Encoder: undefined,
    AudioDataCtor: undefined,
  });
  legacyMic.onOffered(MIC_HOST_READY);
  assert.equal(await legacyMic.toggle(), false);
  assert.equal(legacyGumCalls, 0, "does not prompt for microphone when WebCodecs Opus is unavailable");
  assert.equal(legacyMic.snapshot().localError, "unsupported");
  assert.equal(legacyMic.snapshot().note, WORDS.browserUnsupported);
});

test("datagram.js sends 0x31 mic datagrams and prioritizes INPUT and MIC_AUDIO over redundant FEEDBACK under backpressure", () => {
  let clockMs = 1000;
  const sent = [];
  const channel = {
    readyState: "open",
    bufferedAmount: 0,
    onmessage: null,
    send(bytes) {
      sent.push([...bytes]);
    },
    close() {},
  };
  let nextTimerReplies = [];
  const fakeTab = {
    datagramHelloWebRtc: () => new Uint8Array([21, 1, 0, 3]),
    canSendDatagramMic: () => true,
    canSendDatagramInput: () => true,
    datagramTimer() {
      const replies = nextTimerReplies;
      nextTimerReplies = [];
      return {
        nextReply: () => replies.shift(),
        nextFrame: () => undefined,
        nextSound: () => undefined,
        nextStreamInput: () => undefined,
        stream: () => undefined,
        wakeAt: undefined,
        free() {},
      };
    },
    datagram: () => ({
      nextReply: () => nextTimerReplies.shift(),
      nextFrame: () => undefined,
      nextSound: () => undefined,
      nextStreamInput: () => undefined,
      stream: () => undefined,
      wakeAt: undefined,
      free() {},
    }),
    datagramSilent: () => new Uint8Array([24, 0, 2]),
  };

  const lane = createLane({
    counts: createDatagramCounts(),
    mayTry: () => true,
    isAdmitted: () => true,
    isOver: () => false,
    now: () => clockMs,
    send: () => {},
    tab: () => fakeTab,
    video: () => {},
    sound: () => {},
    received: () => {},
    leftStream: () => {},
    backOnStream: () => {},
    isRig: false,
  });
  lane.attachWebRtcChannel(channel);
  lane.answered();
  lane.switched();
  assert.equal(lane.canSendMic(), true);

  // Backpressured DataChannel: first FEEDBACK passes, redundant FEEDBACK within 200 ms is shed,
  // while INPUT (0x21) and MIC_AUDIO (0x31) always transmit immediately.
  channel.bufferedAmount = 32768;
  const feedbackPkt = new Uint8Array([0xc0, 0x20, 1, 2]);
  const inputPkt = new Uint8Array([0xc0, 0x21, 3, 4]);
  const micPkt = new Uint8Array([0xc0, 0x31, 5, 6]);

  nextTimerReplies = [feedbackPkt, inputPkt];
  channel.onmessage({ data: new Uint8Array([0xc0, 0x10]) });
  // Non-FEEDBACK reply (INPUT) is emitted before FEEDBACK in the same flush.
  assert.deepEqual(sent.slice(0, 2), [[0xc0, 0x21, 3, 4], [0xc0, 0x20, 1, 2]]);

  // 20 ms later under backpressure: redundant FEEDBACK is dropped, MIC_AUDIO still passes.
  clockMs += 20;
  nextTimerReplies = [feedbackPkt];
  channel.onmessage({ data: new Uint8Array([0xc0, 0x10]) });
  assert.equal(sent.length, 2, "redundant FEEDBACK within 200 ms is shed under backpressure");

  assert.equal(lane.sendMicDatagram(micPkt), true);
  assert.deepEqual(sent.at(-1), [0xc0, 0x31, 5, 6], "MIC_AUDIO keeps priority over redundant FEEDBACK");

  // 210 ms after the last FEEDBACK, keepalive FEEDBACK passes so host never hits 2 s stale timeout.
  clockMs += 210;
  nextTimerReplies = [feedbackPkt];
  channel.onmessage({ data: new Uint8Array([0xc0, 0x10]) });
  assert.deepEqual(sent.at(-1), [0xc0, 0x20, 1, 2], "keepalive FEEDBACK passes after 200 ms");
  lane.close();
});

test("noise suppression defaults on, updates active track constraints live, and applies to subsequent captures", async () => {
  const h = makeMicTestHarness();
  h.mic.onOffered(MIC_HOST_READY);
  assert.equal(h.mic.snapshot().noiseSuppression, true);

  assert.equal(await h.mic.toggle(), true);
  assert.equal(h.getUserMediaCalls.at(-1).audio.noiseSuppression, true);

  await h.mic.setNoiseSuppression(false);
  assert.equal(h.mic.snapshot().noiseSuppression, false);
  const liveConstraints = h.applyConstraintsCalls.at(-1);
  assert.equal(liveConstraints.noiseSuppression, false);
  assert.equal(liveConstraints.echoCancellation, "all");
  assert.equal(liveConstraints.autoGainControl, true);

  h.mic.stop();
  assert.equal(await h.mic.toggle(), true);
  assert.equal(h.getUserMediaCalls.at(-1).audio.noiseSuppression, false);
  h.mic.stop();
});

test("mic.js honors micAccepts10ms with 480-sample 10 ms framing and falls back to 20 ms when unsupported", async () => {
  const h = makeMicTestHarness();
  h.mic.onOffered(MIC_HOST_READY);
  h.mic.onHostState(MIC_HOST_READY, true);
  assert.equal(await h.mic.toggle(), true);
  assert.equal(h.mic.snapshot().active10ms, true);
  assert.equal(h.encoderConfigs.at(-1)?.opus?.frameDuration, 10000);
  assert.equal(h.getWorklet().options.processorOptions.frameSamples, FRAME_10MS_SAMPLES);

  h.mic.onHostState(MIC_HOST_ACTIVE, true);
  const pcm10 = new Float32Array(FRAME_10MS_SAMPLES).fill(0.3);
  h.emitWorkletPcm(pcm10, 0.3);
  assert.equal(h.sealedOpus.length, 1);
  assert.equal(h.sealedOpus[0].codec, CODEC_OPUS_MONO_10MS);
  const recycleMsg = h.workletPosted.find((entry) => entry.msg?.type === "recycle");
  assert.ok(recycleMsg, "mic.js recycles PCM buffer back to mic-worklet");
  assert.equal(recycleMsg.msg.pcm, pcm10);
  assert.deepEqual(recycleMsg.transfer, [pcm10.buffer]);

  h.mic.stop();
  const pausePkts = h.sealedOpus.slice(-PAUSE_PACKETS);
  assert.equal(pausePkts.length, PAUSE_PACKETS);
  assert.ok(pausePkts.every((p) => p.codec === CODEC_OPUS_MONO_10MS && p.bytes[0] === 0xf0));
  assert.equal(pausePkts[1].captureUs - pausePkts[0].captureUs, 10000);

  const fallback = makeMicTestHarness({ reject10ms: true });
  fallback.mic.onOffered(MIC_HOST_READY);
  fallback.mic.onHostState(MIC_HOST_READY, true);
  assert.equal(await fallback.mic.toggle(), true);
  assert.equal(fallback.mic.snapshot().active10ms, false);
  assert.equal(fallback.encoderConfigs.at(-1)?.opus?.frameDuration, 20000);
  assert.equal(fallback.getWorklet().options.processorOptions.frameSamples, FRAME_20MS_SAMPLES);
  fallback.mic.onHostState(MIC_HOST_ACTIVE, true);
  fallback.emitWorkletPcm(new Float32Array(FRAME_20MS_SAMPLES).fill(0.2), 0.2);
  assert.equal(fallback.sealedOpus[0].codec, CODEC_OPUS_MONO_20MS);
  fallback.mic.stop();
});

test("MicCaptureFramer and RdxMicCaptureProcessor recycle pooled PCM Float32Arrays without reallocating", async () => {
  const framer = new MicCaptureFramer({ inputSampleRate: 48000, frameSamples: FRAME_10MS_SAMPLES });
  const first = framer.push(new Float32Array(FRAME_10MS_SAMPLES).fill(0.5))[0];
  framer.recycle(first.pcm);
  const second = framer.push(new Float32Array(FRAME_10MS_SAMPLES).fill(0.25))[0];
  const third = framer.push(new Float32Array(FRAME_10MS_SAMPLES).fill(0.1))[0];
  assert.equal(third.pcm.buffer, first.pcm.buffer, "recycled buffer is reused by MicCaptureFramer");
  assert.notEqual(second.pcm.buffer, first.pcm.buffer);

  let ProcessorClass = null;
  const prevBase = globalThis.AudioWorkletProcessor;
  const prevRegister = globalThis.registerProcessor;
  const prevRate = globalThis.sampleRate;
  try {
    globalThis.sampleRate = 48000;
    globalThis.AudioWorkletProcessor = class AudioWorkletProcessor {
      constructor() {
        this.port = { onmessage: null, posted: [], postMessage(msg, transfer) { this.posted.push({ msg, transfer }); } };
      }
    };
    globalThis.registerProcessor = (_name, ctor) => { ProcessorClass = ctor; };
    await import(`../../page/mic-worklet.js?pool-test=${Date.now()}`);
    const proc = new ProcessorClass({ processorOptions: { frameSamples: FRAME_10MS_SAMPLES } });
    const quantum = new Float32Array(FRAME_10MS_SAMPLES).fill(0.2);
    proc.process([[quantum]]);
    const out1 = proc.port.posted[0].msg.pcm;
    proc.port.onmessage({ data: { type: "recycle", pcm: out1 } });
    proc.process([[quantum]]);
    proc.process([[quantum]]);
    assert.equal(proc.port.posted[2].msg.pcm.buffer, out1.buffer, "processor reuses recycled ArrayBuffer via port message");
  } finally {
    globalThis.AudioWorkletProcessor = prevBase;
    globalThis.registerProcessor = prevRegister;
    globalThis.sampleRate = prevRate;
  }
});

