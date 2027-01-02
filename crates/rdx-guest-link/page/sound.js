// How the host's sound reaches the speakers: Opus packets, 48 kHz stereo, decoded by the
// browser's AudioDecoder and played by an AudioContext, each buffer scheduled to follow the last.

const SAMPLE_RATE = 48000;
const CHANNELS = 2;
const OPUS = { codec: "opus", sampleRate: SAMPLE_RATE, numberOfChannels: CHANNELS };

/// How far ahead of the speakers the sound is kept, in seconds. A packet is 10 ms and the host's
/// link is TCP, so a packet can come late by as much as a retransmission: 50 ms rides that out
/// without the person hearing sound lag far behind the picture.
const TARGET_LEAD = 0.05;
/// How far ahead a buffer may be scheduled. Packets that would take the sound further ahead are
/// dropped (a burst after a stall, or a host whose clock runs fast), so that the delay never
/// grows; they are dropped until the lead is back to `TARGET_LEAD`, not just under this.
const MAX_LEAD = 0.12;
/// How many packets the decoder may hold before the page drops those that come. A decoder puts a
/// 10 ms packet out in well under a millisecond, so more than a few held means it hung; its queue
/// must not grow with the host's sound meanwhile.
const MAX_QUEUED = 4;
const MAX_PENDING_WORKLET = 5;
const MAX_PCM_POOL = 16;
const WORKLET_NAME = "rdx-sound-playout";
const AEC_LOOPBACK_TIMEOUT_MS = 2000;

/// Whether this browser decodes Opus, from its `AudioDecoder` (undefined where there is none, as
/// in some versions of Firefox). Never rejects.
export async function canDecodeSound(AudioDecoder) {
  if (typeof AudioDecoder !== "function") {
    return false;
  }
  try {
    const { supported } = await AudioDecoder.isConfigSupported(OPUS);
    return supported === true;
  } catch (_error) {
    return false;
  }
}

/// When to start each buffer, on the audio clock, in seconds.
///
/// `place(now, duration)` answers the time to start a buffer of `duration` that arrived at `now`,
/// or null to drop it. Buffers follow each other with no gap. The first, and the first after the
/// sound ran dry (the last buffer ended before `now`) or a `pause()`, starts `TARGET_LEAD` ahead:
/// that is the resync, and costs one gap. A buffer that would start more than `MAX_LEAD` ahead is
/// dropped, and so is every one after it until time has brought the lead back to `TARGET_LEAD`.
export function createPlayout() {
  let end = null;
  let isTrimming = false;

  return {
    place(now, duration) {
      if (end === null || end <= now) {
        end = now + TARGET_LEAD;
        isTrimming = false;
      }
      const lead = end - now;
      if (isTrimming && lead <= TARGET_LEAD) {
        isTrimming = false;
      }
      if (isTrimming || lead > MAX_LEAD) {
        isTrimming = true;
        return null;
      }
      const at = end;
      end += duration;
      return at;
    },

    /// The sound stops for a while: the next buffer is placed afresh.
    pause() {
      end = null;
      isTrimming = false;
    },
  };
}

/// The host's sound, played once the person turns it on.
///
/// `Decoder`, `Chunk` and `Context` are the browser's `AudioDecoder`, `EncodedAudioChunk` and
/// `AudioContext`. `turnOn()` is called from the person's gesture, since a browser plays nothing
/// before one: it makes the context and the decoder, and only then tells the host with
/// `listen()`, once. `push({ bytes, reset, pause })` takes one Opus packet; a `reset` packet
/// follows a new encoder on the host, so the decoder starts anew; a `pause` packet is the last
/// before the host sends nothing for a while. `push` answers whether the sound is on.
///
/// A decoder or a context that fails ends the sound, quietly: the picture and the link go on.
export function createSound({
  Decoder,
  Chunk,
  Context,
  WorkletNode = globalThis.AudioWorkletNode,
  PeerConnection = globalThis.RTCPeerConnection,
  createAudioElement = () => globalThis.document?.createElement?.("audio") ?? null,
  onAecLoopbackChange = null,
  listen,
}) {
  const playout = createPlayout();
  // Whether each packet in the decoder ends a stretch of sound, oldest first. The decoder puts out
  // one buffer for each packet, in order, but stamps it with a running time of its own and not the
  // packet's timestamp, so the flag is taken in order, not looked up.
  const pauses = [];
  const pending = [];
  const pcmPool = [];
  let interleavedScratch = null;
  let context = null;
  let decoder = null;
  let gainNode = null;
  let workletNode = null;
  let aecLoopback = null;
  let wantsAecLoopback = false;
  let loopbackGen = 0;
  let loopbackPromise = null;
  let workletState = "none";
  let isOn = false;
  let isMuted = false;
  let hasFailed = false;
  let count = 0;

  function acquirePcmPair(frames) {
    for (let i = pcmPool.length - 1; i >= 0; i -= 1) {
      const entry = pcmPool[i];
      if (
        entry.left.length === frames &&
        entry.right.length === frames &&
        entry.left.buffer.byteLength >= frames * 4 &&
        entry.right.buffer.byteLength >= frames * 4
      ) {
        pcmPool.splice(i, 1);
        return entry;
      }
    }
    return { left: new Float32Array(frames), right: new Float32Array(frames) };
  }

  function recyclePcmPair(left, right) {
    if (
      pcmPool.length < MAX_PCM_POOL &&
      left instanceof Float32Array &&
      right instanceof Float32Array &&
      left.length > 0 &&
      left.length === right.length &&
      left.buffer !== right.buffer &&
      left.buffer.byteLength >= left.length * 4 &&
      right.buffer.byteLength >= right.length * 4
    ) {
      pcmPool.push({ left, right });
    }
  }

  function destination() {
    return gainNode ?? context.destination;
  }

  function stopStreamTracks(stream) {
    try {
      for (const track of stream?.getTracks?.() ?? []) {
        try {
          track.stop?.();
        } catch (_error) {
          // Ignore stop errors on already-ended tracks.
        }
      }
    } catch (_error) {
      // Ignore teardown errors on loopback streams.
    }
  }

  function closeLoopbackNodes(nodes) {
    if (!nodes) return;
    const { dest, pc1, pc2, audio } = nodes;
    for (const pc of [pc1, pc2]) {
      try {
        if (pc) {
          pc.onicecandidate = null;
          pc.ontrack = null;
          pc.close?.();
        }
      } catch (_error) {
        // Ignore close errors on torn-down local loopback peer connections.
      }
    }
    stopStreamTracks(dest?.stream);
    if (audio) {
      try {
        audio.pause?.();
        stopStreamTracks(audio.srcObject);
        audio.srcObject = null;
      } catch (_error) {
        // Ignore teardown errors on the loopback audio element.
      }
    }
  }

  function teardownAecLoopback({ restoreDestination }) {
    loopbackGen += 1;
    loopbackPromise = null;
    const prev = aecLoopback;
    aecLoopback = null;
    if (restoreDestination && prev && gainNode && context && context.state !== "closed") {
      try {
        gainNode.disconnect?.();
        gainNode.connect?.(context.destination);
      } catch (_error) {
        // Ignore reconnect errors while the context is closing.
      }
    }
    closeLoopbackNodes(prev);
    if (prev) onAecLoopbackChange?.(false);
  }

  // Browser AudioContext AEC quirk (crbug.com/687574): on non-Safari Chromium/Firefox without
  // echoCancellation: "all", getUserMedia AEC ignores AudioContext.destination. Rerouting
  // gainNode through a strictly local in-page RTCPeerConnection loopback to <audio>.srcObject
  // feeds the exact sound-worklet.js playout into the browser's WebRTC AEC far-end reference.
  function engageAecLoopback() {
    if (!wantsAecLoopback || hasFailed || !context || context.state === "closed") {
      return Promise.resolve(false);
    }
    if (aecLoopback) return Promise.resolve(true);
    if (loopbackPromise) return loopbackPromise;
    if (
      !gainNode ||
      typeof context.createMediaStreamDestination !== "function" ||
      typeof PeerConnection !== "function"
    ) {
      return Promise.resolve(false);
    }
    const gen = ++loopbackGen;
    const activeContext = context;
    let settled = false;
    const attempt = (async () => {
      let nodes = null;
      let timeoutId = null;
      try {
        const dest = activeContext.createMediaStreamDestination();
        const tracks = dest?.stream?.getAudioTracks?.() ?? [];
        if (tracks.length === 0) return false;
        const pc1 = new PeerConnection({ iceServers: [] });
        const pc2 = new PeerConnection({ iceServers: [] });
        nodes = { dest, pc1, pc2, audio: null };

        const remoteStreamPromise = new Promise((resolve, reject) => {
          timeoutId = setTimeout(() => {
            timeoutId = null;
            reject(new Error("aec loopback timeout"));
          }, AEC_LOOPBACK_TIMEOUT_MS);
          pc2.ontrack = (event) => {
            const stream =
              event?.streams?.[0] ??
              (typeof globalThis.MediaStream === "function" && event?.track
                ? new globalThis.MediaStream([event.track])
                : null);
            if (stream) {
              clearTimeout(timeoutId);
              timeoutId = null;
              resolve(stream);
            }
          };
        });
        // Prevent unhandled rejection if the timeout fires while awaiting SDP negotiation.
        remoteStreamPromise.catch(() => {});

        pc1.onicecandidate = (event) => {
          if (event?.candidate) Promise.resolve(pc2.addIceCandidate(event.candidate)).catch(() => {});
        };
        pc2.onicecandidate = (event) => {
          if (event?.candidate) Promise.resolve(pc1.addIceCandidate(event.candidate)).catch(() => {});
        };

        for (const track of tracks) pc1.addTrack(track, dest.stream);
        const offer = await pc1.createOffer();
        if (gen !== loopbackGen || hasFailed || !wantsAecLoopback || context !== activeContext) {
          closeLoopbackNodes(nodes);
          return false;
        }
        await pc1.setLocalDescription(offer);
        await pc2.setRemoteDescription(offer);
        const answer = await pc2.createAnswer();
        await pc2.setLocalDescription(answer);
        await pc1.setRemoteDescription(answer);

        const remoteStream = await remoteStreamPromise;
        if (gen !== loopbackGen || hasFailed || !wantsAecLoopback || context !== activeContext) {
          closeLoopbackNodes(nodes);
          return false;
        }

        const audio = createAudioElement();
        if (!audio) {
          closeLoopbackNodes(nodes);
          return false;
        }
        nodes.audio = audio;
        audio.autoplay = true;
        audio.playsInline = true;
        audio.srcObject = remoteStream;
        if (typeof audio.play === "function") {
          await Promise.resolve(audio.play());
        }
        if (gen !== loopbackGen || hasFailed || !wantsAecLoopback || context !== activeContext || !gainNode) {
          closeLoopbackNodes(nodes);
          return false;
        }

        gainNode.disconnect?.();
        gainNode.connect(dest);
        aecLoopback = nodes;
        onAecLoopbackChange?.(true);
        return true;
      } catch (_error) {
        closeLoopbackNodes(nodes);
        if (gen === loopbackGen) {
          onAecLoopbackChange?.(false);
        }
        return false;
      } finally {
        settled = true;
        if (timeoutId !== null) clearTimeout(timeoutId);
        if (loopbackPromise === attempt) loopbackPromise = null;
      }
    })();
    if (!settled) loopbackPromise = attempt;
    return attempt;
  }

  function stop() {
    hasFailed = true;
    wantsAecLoopback = false;
    teardownAecLoopback({ restoreDestination: false });
    pauses.length = 0;
    pending.length = 0;
    pcmPool.length = 0;
    interleavedScratch = null;
    workletState = "none";
    try {
      if (workletNode?.port) workletNode.port.onmessage = null;
      workletNode?.port?.postMessage({ type: "reset" });
      workletNode?.disconnect();
    } catch (_error) {
    }
    workletNode = null;
    try {
      gainNode?.disconnect?.();
    } catch (_error) {
    }
    gainNode = null;
    for (const closing of [decoder, context]) {
      try {
        if (closing && closing.state !== "closed") {
          closing.close();
        }
      } catch (_error) {
      }
    }
    decoder = null;
    context = null;
  }

  function startWorklet(startedContext) {
    if (!startedContext.audioWorklet || typeof startedContext.audioWorklet.addModule !== "function" || typeof WorkletNode !== "function") {
      workletState = "fallback";
      return;
    }
    workletState = "loading";
    const moduleUrl = new URL("./sound-worklet.js", import.meta.url);
    Promise.resolve(startedContext.audioWorklet.addModule(moduleUrl)).then(
      () => {
        if (hasFailed || context !== startedContext || startedContext.state === "closed") return;
        let node = null;
        try {
          node = new WorkletNode(startedContext, WORKLET_NAME, {
            numberOfInputs: 0,
            numberOfOutputs: 1,
            outputChannelCount: [CHANNELS],
          });
          node.port.onmessage = ({ data }) => {
            if (!hasFailed && workletNode === node && data?.type === "recycle") {
              recyclePcmPair(data.left, data.right);
            }
          };
          node.connect(destination());
          if (isMuted) node.port.postMessage({ type: "mute", muted: true });
          for (const chunk of pending.splice(0)) {
            node.port.postMessage(
              { type: "pcm", left: chunk.left, right: chunk.right, pause: chunk.pause },
              [chunk.left.buffer, chunk.right.buffer],
            );
          }
          workletNode = node;
          workletState = "ready";
        } catch (_error) {
          try {
            if (node?.port) node.port.onmessage = null;
            node?.disconnect();
          } catch (_disconnectError) {
          }
          workletNode = null;
          workletState = "fallback";
          pending.length = 0;
        }
      },
      () => {
        if (hasFailed || context !== startedContext || startedContext.state === "closed") return;
        workletState = "fallback";
        pending.length = 0;
      },
    );
  }

  function copyAudioData(data, left, right) {
    const frames = data.numberOfFrames;
    const isPlanar = typeof data.format === "string" ? data.format.endsWith("-planar") : true;
    if (isPlanar || data.numberOfChannels === 1) {
      data.copyTo(left, { planeIndex: 0, format: isPlanar ? "f32-planar" : "f32" });
      if (right) {
        if (data.numberOfChannels >= CHANNELS) {
          data.copyTo(right, { planeIndex: 1, format: "f32-planar" });
        } else {
          right.set(left);
        }
      }
      return;
    }
    const stride = data.numberOfChannels;
    const needed = frames * stride;
    if (!interleavedScratch || interleavedScratch.length < needed) {
      interleavedScratch = new Float32Array(needed);
    }
    const interleaved = interleavedScratch.length === needed ? interleavedScratch : interleavedScratch.subarray(0, needed);
    data.copyTo(interleaved, { planeIndex: 0, format: "f32" });
    for (let i = 0; i < frames; i += 1) {
      left[i] = interleaved[i * stride];
      if (right) right[i] = interleaved[i * stride + 1];
    }
  }

  function play(data) {
    const isLast = pauses.shift() === true;
    if (workletState === "ready" || workletState === "loading") {
      if (data.sampleRate === SAMPLE_RATE) {
        const { left, right } = acquirePcmPair(data.numberOfFrames);
        copyAudioData(data, left, right);
        if (workletState === "ready") {
          workletNode.port.postMessage({ type: "pcm", left, right, pause: isLast }, [left.buffer, right.buffer]);
        } else {
          while (pending.length >= MAX_PENDING_WORKLET) {
            const dropped = pending.shift();
            if (dropped) recyclePcmPair(dropped.left, dropped.right);
          }
          pending.push({ left, right, pause: isLast });
        }
      }
      return;
    }
    const duration = data.numberOfFrames / data.sampleRate;
    const at = data.sampleRate === SAMPLE_RATE ? playout.place(context.currentTime, duration) : null;
    if (at !== null && !(isMuted && !gainNode)) {
      const buffer = context.createBuffer(CHANNELS, data.numberOfFrames, SAMPLE_RATE);
      if (typeof buffer.getChannelData === "function") {
        copyAudioData(data, buffer.getChannelData(0), buffer.getChannelData(1));
      } else {
        const { left, right } = acquirePcmPair(data.numberOfFrames);
        copyAudioData(data, left, right);
        buffer.copyToChannel(left, 0);
        buffer.copyToChannel(right, 1);
        recyclePcmPair(left, right);
      }
      const source = context.createBufferSource();
      source.buffer = buffer;
      source.connect(destination());
      source.start(at);
    }
    if (isLast) {
      playout.pause();
    }
  }

  function output(data) {
    try {
      if (!hasFailed) {
        play(data);
      }
    } catch (_error) {
      stop();
    } finally {
      data.close();
    }
  }

  return {
    turnOn() {
      if (isOn || hasFailed) {
        return;
      }
      isOn = true;
      try {
        context = new Context({ sampleRate: SAMPLE_RATE, latencyHint: "interactive" });
        if (typeof context.createGain === "function") {
          gainNode = context.createGain();
          gainNode.gain.value = isMuted ? 0 : 1;
          gainNode.connect(context.destination);
        }
        // Do not latch hasFailed on autoplay rejection (e.g. gestureless auto-reconnect):
        // leave the AudioContext suspended so the next user gesture can resume it.
        Promise.resolve(context.resume()).catch(() => {});
        decoder = new Decoder({ output, error: stop });
        decoder.configure(OPUS);
      } catch (_error) {
        stop();
        return;
      }
      startWorklet(context);
      if (wantsAecLoopback) {
        void engageAecLoopback();
      }
      listen();
    },

    /// Enables or disables the in-page RTCPeerConnection loopback route for browser AEC.
    /// Restores direct context.destination immediately when disabled (zero latency when muted).
    async setAecLoopback(enabled) {
      const want = Boolean(enabled);
      if (!want) {
        wantsAecLoopback = false;
        teardownAecLoopback({ restoreDestination: true });
        return false;
      }
      wantsAecLoopback = true;
      if (!isOn || hasFailed || !context) return false;
      return engageAecLoopback();
    },

    isPlaying() {
      return isOn && !hasFailed && context !== null && context.state !== "closed";
    },

    isAecLoopbackActive() {
      return aecLoopback !== null;
    },

    setMuted(muted) {
      isMuted = Boolean(muted);
      if (gainNode) gainNode.gain.value = isMuted ? 0 : 1;
      try {
        workletNode?.port?.postMessage({ type: "mute", muted: isMuted });
      } catch (_error) {
        // Ignore if worklet is already torn down.
      }
    },

    isMuted() {
      return isMuted;
    },

    push({ bytes, reset, pause }) {
      if (!isOn || hasFailed) {
        return isOn;
      }
      try {
        if (reset) {
          decoder.reset();
          decoder.configure(OPUS);
          pauses.length = 0;
          for (const chunk of pending.splice(0)) {
            recyclePcmPair(chunk.left, chunk.right);
          }
          workletNode?.port.postMessage({ type: "reset" });
        }
        if (decoder.decodeQueueSize > MAX_QUEUED) {
          return true;
        }
        count += 1;
        pauses.push(pause);
        decoder.decode(new Chunk({ type: "key", timestamp: count, data: bytes }));
      } catch (_error) {
        stop();
      }
      return true;
    },

    /// Resumes an AudioContext suspended by the browser while the tab was hidden.
    resume() {
      if (isOn && !hasFailed && context && context.state === "suspended") {
        Promise.resolve(context.resume()).catch(() => {});
      }
    },

    /// Ends the sound of a session that is over.
    stop,
  };
}
