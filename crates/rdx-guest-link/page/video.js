// How H.264, HEVC, HEVC 4:4:4 and AV1 frames reach the canvas: every frame, in order, through the
// browser's VideoDecoder, acknowledged once decoded so display vsync jitter never inflates host
// pacing RTT, and painted via an adaptive bounded depth-2 FIFO at each animation frame.

/// The codecs a page chooses between, as the host reads its choice and a video header names a
/// frame's codec. `HEVC444` matches `rdx_direct_media::VideoCodec::Hevc444` (5).
export const JPEG = 0;
export const H264 = 1;
export const HEVC = 2;
export const AV1 = 3;
export const HEVC444 = 5;

/// What the page asks the browser before it chooses a codec, decoded for latency rather than
/// smoothness: primary desktop probes first (H.264 High 5.2, HEVC Main 5.1, AV1 Main 8-bit 5.1,
/// HEVC 4:4:4 5.1), followed by mobile/smaller-stream hardware fallback levels (H.264 4.2/4.0,
/// HEVC Main 4.1/4.0, AV1 Main 4.1/4.0) so budget Android hardware decoders that reject Level 5.x
/// still negotiate hardware decode. H.264 keeps a final software fallback if no hardware level passes.
const PROBES = {
  [H264]: [
    {
      codec: "avc1.640034",
      optimizeForLatency: true,
      codedWidth: 1920,
      codedHeight: 1200,
      hardwareAcceleration: "prefer-hardware",
    },
    {
      codec: "avc1.64002a",
      optimizeForLatency: true,
      codedWidth: 1920,
      codedHeight: 1080,
      hardwareAcceleration: "prefer-hardware",
    },
    {
      codec: "avc1.640028",
      optimizeForLatency: true,
      codedWidth: 1280,
      codedHeight: 720,
      hardwareAcceleration: "prefer-hardware",
    },
    {
      codec: "avc1.42e028",
      optimizeForLatency: true,
      codedWidth: 1280,
      codedHeight: 720,
      hardwareAcceleration: "prefer-hardware",
    },
    {
      codec: "avc1.640034",
      optimizeForLatency: true,
      codedWidth: 1920,
      codedHeight: 1200,
    },
    {
      codec: "avc1.640028",
      optimizeForLatency: true,
      codedWidth: 1280,
      codedHeight: 720,
    },
  ],
  [HEVC]: [
    {
      codec: "hvc1.1.6.L153.B0",
      optimizeForLatency: true,
      codedWidth: 1920,
      codedHeight: 1200,
      hardwareAcceleration: "prefer-hardware",
    },
    {
      codec: "hvc1.1.6.L123.B0",
      optimizeForLatency: true,
      codedWidth: 1920,
      codedHeight: 1080,
      hardwareAcceleration: "prefer-hardware",
    },
    {
      codec: "hvc1.1.6.L120.B0",
      optimizeForLatency: true,
      codedWidth: 1280,
      codedHeight: 720,
      hardwareAcceleration: "prefer-hardware",
    },
  ],
  [AV1]: [
    {
      codec: "av01.0.13M.08",
      optimizeForLatency: true,
      codedWidth: 1920,
      codedHeight: 1200,
      hardwareAcceleration: "prefer-hardware",
    },
    {
      codec: "av01.0.09M.08",
      optimizeForLatency: true,
      codedWidth: 1920,
      codedHeight: 1080,
      hardwareAcceleration: "prefer-hardware",
    },
    {
      codec: "av01.0.08M.08",
      optimizeForLatency: true,
      codedWidth: 1280,
      codedHeight: 720,
      hardwareAcceleration: "prefer-hardware",
    },
  ],
  [HEVC444]: [
    {
      codec: "hvc1.4.10.L153.B0",
      optimizeForLatency: true,
      codedWidth: 1920,
      codedHeight: 1200,
      hardwareAcceleration: "prefer-hardware",
    },
  ],
};
/// What the statistics popover calls each codec.
const NAMES = { [H264]: "H.264", [HEVC]: "HEVC", [AV1]: "AV1", [HEVC444]: "HEVC 4:4:4" };
/// A decoder that fails this many times in a session is given up on, and the page goes on with
/// the next codec it can use, or back to JPEG when there is none: a browser that keeps failing
/// would otherwise show a key frame now and then and little else.
const FAILURES_BEFORE_NEXT = 3;
const DECODER_OUTPUT_WAIT_MS = 350;
/// If the decoder already has at least this many frames queued when a fresh keyframe arrives,
/// reset and reconfigure the decoder so the backlog clears immediately instead of compounding.
const KEY_FLUSH_QUEUE = 2;
/// A slow decoder that builds a deep queue for at least `DECODER_BACKLOG_MS` recovers early
/// rather than holding hundreds of milliseconds of stale backlog until `DECODER_OUTPUT_WAIT_MS`,
/// while letting brief arrival bursts drain naturally without spurious keyframe storms.
const MAX_DECODE_QUEUE = 8;
const DECODER_BACKLOG_MS = 250;

/// Which of H.264, HEVC, AV1 and HEVC 4:4:4 this browser decodes with low latency, from its
/// `VideoDecoder` (undefined where there is none): `{ h264, hevc, av1, hevc444, h264Hardware }`.
/// Never rejects.
export async function probeVideo(VideoDecoder) {
  const checkProbe = async (probe) => {
    try {
      const result = await VideoDecoder.isConfigSupported(probe);
      return result?.supported === true ? probe : null;
    } catch (_error) {
      return null;
    }
  };
  const firstSupported = async (probes) => {
    if (probes.length === 0) return null;
    const primary = await checkProbe(probes[0]);
    if (primary !== null) return primary;
    if (probes.length === 1) return null;
    const results = await Promise.all(probes.slice(1).map(checkProbe));
    return results.find((probe) => probe !== null) ?? null;
  };
  if (typeof VideoDecoder !== "function") {
    return { h264: false, hevc: false, av1: false, hevc444: false, h264Hardware: false };
  }
  const [h264Probe, hevcProbe, av1Probe, hevc444Probe] = await Promise.all([
    firstSupported(PROBES[H264]),
    firstSupported(PROBES[HEVC]),
    firstSupported(PROBES[AV1]),
    firstSupported(PROBES[HEVC444]),
  ]);
  return {
    h264: h264Probe !== null,
    hevc: hevcProbe !== null,
    av1: av1Probe !== null,
    hevc444: hevc444Probe !== null,
    h264Hardware: h264Probe?.hardwareAcceleration === "prefer-hardware",
  };
}

/// Adaptive bounded depth-2 FIFO of decoded pictures `{ image, picture }`, draining one picture per
/// animation frame. Buffering up to two frames absorbs network arrival jitter without skipping or
/// repeating frames, while dropping and immediately closing the oldest picture whenever more than
/// two wait bounds added latency to at most one vsync; once arrival jitter settles, a sustained
/// calm stream trims the cushion back to zero extra vsyncs.
///
/// The queue owns every image it is given: every image is closed exactly once, drawn or dropped.
/// A hidden page gets no animation frames, so while it is hidden each picture is drawn at once.
const MAX_PRESENT_DEPTH = 2;
const PRESENT_JITTER_CALM_MS = 6.0;
const PRESENT_CALM_DRAIN_TICKS = 24;
const PRESENT_HIGH_JITTER_MS = 18.0;
const PRESENT_MAX_HOLD_TICKS = 60;
const PRESENT_MAX_AGE_MS = 35;
const INTERACTIVE_WINDOW_MS = 500;

function createPresentQueue({ requestFrame, isVisible, draw, isOver, fail, now }) {
  const queue = [];
  let isRequested = false;
  // Anything that makes a requested animation frame stale bumps it, so that frame does nothing.
  let generation = 0;
  let lastArrivalAt = null;
  let lastIntervalMs = null;
  let jitterMs = 0;
  let calmTicks = 0;
  let depth2Ticks = 0;
  let lastInputAt = null;
  let presentDrops = 0;
  let lastPresentWaitMs = 0;

  function waitMsOf(entry, at) {
    return entry?.queuedAt !== undefined ? Math.max(0, at - entry.queuedAt) : 0;
  }

  function invalidate() {
    generation += 1;
    isRequested = false;
  }

  function isInteractive(t) {
    return lastInputAt !== null && t - lastInputAt < INTERACTIVE_WINDOW_MS;
  }

  function recordArrival() {
    const t = now();
    if (lastArrivalAt !== null) {
      const dt = Math.max(0, t - lastArrivalAt);
      if (lastIntervalMs !== null) {
        jitterMs = jitterMs * 0.75 + Math.abs(dt - lastIntervalMs) * 0.25;
      }
      lastIntervalMs = dt;
    }
    lastArrivalAt = t;
    return t;
  }

  function present(entry) {
    try {
      if (!isOver()) {
        draw(entry.image, entry.picture);
      }
    } finally {
      entry.image.close();
    }
  }

  function request() {
    if (isRequested) {
      return;
    }
    const requestedIn = generation;
    isRequested = true;
    requestFrame(() => tick(requestedIn));
  }

  function dropOldest() {
    queue.shift().image.close();
    presentDrops += 1;
  }

  function tick(requestedIn) {
    if (requestedIn !== generation) {
      return;
    }
    isRequested = false;
    if (queue.length === 0) {
      calmTicks = 0;
      depth2Ticks = 0;
      return;
    }
    const t = now();
    if (queue.length >= MAX_PRESENT_DEPTH) {
      const oldestAgeMs = waitMsOf(queue[0], t);
      if (isInteractive(t) || jitterMs >= PRESENT_HIGH_JITTER_MS || oldestAgeMs >= PRESENT_MAX_AGE_MS) {
        while (queue.length > 1) {
          dropOldest();
        }
        calmTicks = 0;
        depth2Ticks = 0;
      } else {
        depth2Ticks += 1;
        if (jitterMs < PRESENT_JITTER_CALM_MS) {
          calmTicks += 1;
        } else {
          calmTicks = 0;
        }
        if (calmTicks >= PRESENT_CALM_DRAIN_TICKS || depth2Ticks >= PRESENT_MAX_HOLD_TICKS) {
          dropOldest();
          calmTicks = 0;
          depth2Ticks = 0;
        }
      }
    } else {
      calmTicks = 0;
      depth2Ticks = 0;
    }
    const entry = queue.shift();
    if (!entry) {
      return;
    }
    lastPresentWaitMs = waitMsOf(entry, t);
    try {
      present(entry);
    } catch (error) {
      fail(error);
      return;
    }
    if (!isOver() && queue.length > 0 && isVisible()) {
      request();
    }
  }

  /// Draws the newest waiting picture now, closing any older queued frames.
  function presentNow() {
    invalidate();
    if (queue.length === 0) {
      return;
    }
    const latest = queue.pop();
    while (queue.length > 0) {
      dropOldest();
    }
    lastPresentWaitMs = waitMsOf(latest, now());
    present(latest);
  }

  return {
    put(entry) {
      const t = recordArrival();
      if (!isVisible()) {
        invalidate();
        while (queue.length > 0) {
          dropOldest();
        }
        lastPresentWaitMs = 0;
        present(entry);
        return;
      }
      entry.queuedAt = t;
      queue.push(entry);
      const maxDepth = isInteractive(t) ? 1 : MAX_PRESENT_DEPTH;
      while (queue.length > maxDepth) {
        dropOldest();
      }
      request();
    },

    /// Notes active local pointer/keyboard interaction so presentation switches to depth-1
    /// latest-frame-wins while the user is actively interacting.
    noteInput() {
      lastInputAt = now();
      if (queue.length > 1) {
        while (queue.length > 1) {
          dropOldest();
        }
        calmTicks = 0;
        depth2Ticks = 0;
      }
    },

    presentNow,

    /// For a session that is over: closes what waits without drawing it.
    clear() {
      invalidate();
      while (queue.length > 0) {
        queue.shift().image.close();
      }
      lastArrivalAt = null;
      lastIntervalMs = null;
      jitterMs = 0;
      calmTicks = 0;
      depth2Ticks = 0;
      lastInputAt = null;
      lastPresentWaitMs = 0;
    },

    stats() {
      return {
        presentDrops,
        jitterMs,
        presentWaitMs: Math.max(lastPresentWaitMs, waitMsOf(queue[0], now())),
      };
    },
  };
}

/// Decodes and draws the H.264, HEVC or AV1 frames `push` is given, in the codec of the host's stream.
///
/// Every frame goes to the decoder in the order it came, none skipped or replaced: a frame that
/// is not a key frame depends on every frame since the last one. The decoder is configured from
/// a key frame's codec string and size, again when a key frame names others, and anew after it
/// closed.
///
/// `codecs` are the codecs the page may use, in the order it prefers them, the first being the
/// one it chose. A frame is `{ number, width, height, key, format, codec, bytes }`: `format` is
/// its codec as a choice names it, `codec` a key frame's WebCodecs string. `ledger` was told it
/// was received; it is done as soon as the decoder puts the frame out (or drops it for a later
/// one), so display vsync jitter never inflates host pacing RTT while full decode backpressure
/// remains. Each decoded picture enters an adaptive bounded depth-2 FIFO and drains one picture per
/// animation frame (`requestFrame(callback)`), unless the session is over, and is always closed:
/// holding up to two frames absorbs network arrival jitter without skipping or repeating frames,
/// while dropping and immediately closing the oldest picture whenever more than two wait bounds
/// added latency to at most one vsync. While the page is not visible (`isVisible()`) no animation
/// frame comes, so each picture is drawn at once, and `pageHidden()` draws the newest waiting
/// picture immediately (closing any older queued frames).
///
/// A decoder that fails, refuses a frame or its configuration, or was closed by the browser
/// when a frame that needs it comes, makes every frame it held done; the page then drops frames
/// until a key frame and asks for one with `choose(codec)`. The third failure in a codec gives
/// it up: the page asks for the next of `codecs` instead, AV1 giving way to HEVC and HEVC to H.264 when the host
/// offered it and the browser decodes it, and for `choose(JPEG)` after the last, and every video
/// frame after it is done at once. A frame in a codec given up, one still on its way when the
/// page chose the next, is done without being decoded: the host's reader takes it, and it is not
/// the next codec's. A complete frame held `DECODER_OUTPUT_WAIT_MS` with no output counts as a failure too.
///
/// `Decoder` and `Chunk` are the browser's `VideoDecoder` and `EncodedVideoChunk`;
/// `draw(frame, picture)` paints; `stats` is the session's figures; `now()` reads the clock;
/// `fail(error)` is told of a `draw` or a message to the host that threw; `decodeFailed(frame)` is asked first
/// on a failure that does not give a codec up, and answers true when the datagram lane took it (video is on
/// datagrams and the key frame is asked there), so that `choose` is not also sent.
export function createVideo({
  Decoder,
  Chunk,
  codecs,
  h264Hardware = true,
  ledger,
  draw,
  choose,
  stats,
  now,
  isOver,
  fail,
  requestFrame,
  isVisible,
  decodeFailed = () => false,
}) {
  const queue = createPresentQueue({ requestFrame, isVisible, draw, isOver, fail, now });
  let decoder = null;
  let config = null;
  let isWaitingForKey = false;
  let failures = 0;
  let isOnJpeg = false;
  let useH264Hardware = h264Hardware;
  // The codecs not given up yet, the one in use first.
  const remaining = [...codecs];
  // The frames given to the decoder and not yet put out, oldest first.
  let held = [];
  // The newest frame handed to the decoder, for a failure that came with nothing held.
  let lastPushed = 0;
  let stallTimer = null;
  let queueFlushes = 0;
  let keyFlushes = 0;
  let recovers = 0;

  function currentDecodeQueueSize() {
    return decoder?.state === "configured" && typeof decoder.decodeQueueSize === "number"
      ? decoder.decodeQueueSize
      : 0;
  }

  function waitingSince() {
    // Browsers throttle or suspend hardware VideoDecoders in hidden tabs; do not burn codec
    // failure strikes while hidden.
    return isOnJpeg || !isVisible() ? undefined : held[0]?.submittedAt;
  }

  /// Sets the timer for the wait the page is in now, if any.
  function watch() {
    clearTimeout(stallTimer);
    stallTimer = null;
    const since = waitingSince();
    if (since !== undefined) {
      stallTimer = setTimeout(stalled, Math.max(0, since + DECODER_OUTPUT_WAIT_MS - now()));
    }
  }

  function stalled() {
    stallTimer = null;
    try {
      const since = waitingSince();
      if (since !== undefined && now() - since >= DECODER_OUTPUT_WAIT_MS) {
        recover();
      } else {
        watch();
      }
    } catch (error) {
      fail(error);
    }
  }

  function close() {
    if (decoder && decoder.state !== "closed") {
      decoder.close();
    }
    decoder = null;
    config = null;
  }

  function recover({ countFailure = true } = {}) {
    recovers += 1;
    const lost = held.map((frame) => frame.number);
    held = [];
    close();
    let isGivingUp = false;
    if (countFailure) {
      failures += 1;
      isGivingUp = failures >= FAILURES_BEFORE_NEXT;
      if (isGivingUp) {
        remaining.shift();
        failures = 0;
      } else if (remaining[0] === H264 && useH264Hardware) {
        useH264Hardware = false;
      }
    }
    isOnJpeg = remaining.length === 0;
    isWaitingForKey = !isOnJpeg;
    watch();
    // Video on datagrams asks for its key frame through the lane (RECOVER); giving a codec up, as on the
    // stream, chooses again.
    const isAskedThroughLane = !isGivingUp && decodeFailed(lost.at(-1) ?? lastPushed);
    if (!isAskedThroughLane) choose(isOnJpeg ? JPEG : remaining[0]);
    ledger.done(...lost);
  }

  function output(from, image) {
    // The image is closed here unless the queue took it.
    let isOwned = true;
    try {
      const at = from === decoder ? held.findIndex((frame) => frame.number === image.timestamp) : -1;
      if (at < 0) {
        return;
      }
      // The frames before it that it never put out were dropped, and are done at once.
      const out = held.splice(0, at + 1);
      watch();
      const frame = out.at(-1);
      stats.decoded(now() - frame.submittedAt, frame.number);
      if (isOver()) {
        ledger.done(...out.map((done) => done.number));
        return;
      }
      isOwned = false;
      queue.put({
        image,
        picture: { number: frame.number, width: frame.width, height: frame.height, codec: NAMES[frame.format] },
      });
      // Acknowledge as soon as the frame is decoded and handed to the present slot, so RAF
      // quantization never inflates host RTT/queue while full decode backpressure remains.
      ledger.done(...out.map((done) => done.number));
    } catch (error) {
      fail(error);
    } finally {
      if (isOwned) {
        image.close();
      }
    }
  }

  function failed(from) {
    if (from !== decoder) {
      return;
    }
    try {
      recover();
    } catch (error) {
      fail(error);
    }
  }

  function configure(frame) {
    const probes = PROBES[frame.format];
    if (!probes) {
      throw new TypeError(`unsupported video format ${frame.format}`);
    }
    const probe = probes[0];
    const codec = frame.codec || probes.at(-1).codec;
    const hardwareAcceleration = frame.format === H264
      ? (useH264Hardware ? "prefer-hardware" : undefined)
      : probe.hardwareAcceleration;
    const isSame =
      config?.format === frame.format &&
      config.codec === codec &&
      config.width === frame.width &&
      config.height === frame.height &&
      config.hardwareAcceleration === hardwareAcceleration;
    if (decoder?.state === "configured" && isSame) {
      return;
    }
    if (!decoder || decoder.state === "closed") {
      const made = new Decoder({ output: (image) => output(made, image), error: () => failed(made) });
      decoder = made;
    }
    const { optimizeForLatency } = probe;
    decoder.configure({
      codec,
      codedWidth: frame.width,
      codedHeight: frame.height,
      optimizeForLatency,
      ...(hardwareAcceleration && { hardwareAcceleration }),
    });
    config = { format: frame.format, codec, width: frame.width, height: frame.height, hardwareAcceleration };
  }

  /// Hands the decoder a frame already held. False when there is no decoder to take it, or the
  /// decoder threw: a decoder that refuses a configuration or a frame has failed as surely as
  /// one that says so later.
  function submit(frame) {
    try {
      if (frame.key) {
        isWaitingForKey = false;
        configure(frame);
      }
      if (decoder?.state !== "configured") {
        return false;
      }
      decoder.decode(new Chunk({ type: frame.key ? "key" : "delta", timestamp: frame.number, data: frame.bytes }));
      return true;
    } catch (_error) {
      return false;
    }
  }

  return {
    waitingForKey: () => isWaitingForKey && !isOnJpeg,

    /// Whether every codec was given up, so that the host sends JPEG.
    isOnJpeg: () => isOnJpeg,

    push(frame) {
      try {
        if (isOnJpeg || frame.format !== remaining[0] || (isWaitingForKey && !frame.key)) {
          ledger.done(frame.number);
          return;
        }
        const submittedAt = now();
        const entry = {
          number: frame.number,
          width: frame.width,
          height: frame.height,
          format: frame.format,
          submittedAt,
        };
        const decodeQueueSize = currentDecodeQueueSize();
        const outstandingBefore = Math.max(decodeQueueSize, held.length);
        if (
          frame.key &&
          outstandingBefore >= KEY_FLUSH_QUEUE &&
          decoder?.state === "configured" &&
          typeof decoder.reset === "function"
        ) {
          try {
            decoder.reset();
            keyFlushes += 1;
          } catch (_error) {
            lastPushed = frame.number;
            held.push(entry);
            recover();
            return;
          }
          config = null;
          const dropped = held.map((item) => item.number);
          held = [];
          if (dropped.length > 0) ledger.done(...dropped);
        }
        lastPushed = frame.number;
        held.push(entry);
        const outstanding = Math.max(decodeQueueSize, held.length);
        if (!frame.key && outstanding >= MAX_DECODE_QUEUE && submittedAt - held[0].submittedAt >= DECODER_BACKLOG_MS) {
          // Backpressure flushes recover latency without counting as permanent decoder failure.
          queueFlushes += 1;
          recover({ countFailure: false });
          return;
        }
        if (!submit(frame)) {
          recover();
          return;
        }
        watch();
      } catch (error) {
        fail(error);
      }
    },

    /// The page was hidden: no animation frame comes now, so what waits is presented at once, and
    /// decoder stall watching pauses until the page returns.
    pageHidden() {
      clearTimeout(stallTimer);
      stallTimer = null;
      try {
        queue.presentNow();
      } catch (error) {
        fail(error);
      }
    },

    /// The page became visible again: re-anchor any held frames' timestamps to now so time spent
    /// hidden does not immediately count as a decoder stall, and resume watching.
    pageVisible() {
      if (isOnJpeg) return;
      const resumedAt = now();
      for (const entry of held) entry.submittedAt = resumedAt;
      watch();
    },

    /// Records recent local pointer/key interaction so PresentQueue uses depth-1 latest-frame-wins.
    noteInput() {
      queue.noteInput();
    },

    /// Closes the decoder of a session that is over, stops watching it, and closes the pictures
    /// still waiting to be drawn.
    stop() {
      clearTimeout(stallTimer);
      stallTimer = null;
      held = [];
      close();
      queue.clear();
    },

    stats() {
      const present = queue.stats();
      const decodeQueueSize = currentDecodeQueueSize();
      const heldCount = held.length;
      const heldAgeMs = heldCount > 0 ? Math.max(0, now() - held[0].submittedAt) : 0;
      return {
        decodeQueueSize,
        held: heldCount,
        heldAgeMs,
        presentWaitMs: present.presentWaitMs,
        presentDrops: present.presentDrops,
        queueFlushes,
        keyFlushes,
        recovers,
        jitterMs: present.jitterMs,
      };
    },
  };
}
