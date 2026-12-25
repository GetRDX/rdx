// Dedicated module worker for off-main-thread VideoDecoder + WebGL2/OffscreenCanvas rendering.
// Uses only transferable ArrayBuffers, OffscreenCanvas, and ImageBitmaps (no SharedArrayBuffer).
import { createPictureRenderer } from "./picture.js";
import { createVideo, JPEG } from "./video.js";

let renderer = null;
let video = null;
let activeSessionId = null;
let currentCodec = null;
let filter = "auto";
let displayWidth = undefined;
let displayHeight = undefined;
let hidden = false;
const decodeMsByFrame = new Map();

function requestFrame(callback) {
  if (typeof globalThis.requestAnimationFrame === "function") {
    globalThis.requestAnimationFrame(callback);
  } else {
    setTimeout(() => callback(performance.now()), 16);
  }
}

function stopVideo() {
  video?.stop();
  video = null;
  activeSessionId = null;
  currentCodec = null;
  decodeMsByFrame.clear();
}

function startVideo(sessionId, codecs, h264Hardware = true) {
  stopVideo();
  if (!Array.isArray(codecs) || codecs.length === 0) return;
  activeSessionId = sessionId;
  currentCodec = codecs[0];
  video = createVideo({
    Decoder: globalThis.VideoDecoder,
    Chunk: globalThis.EncodedVideoChunk,
    codecs,
    h264Hardware,
    ledger: {
      done(...frames) {
        if (frames.length > 0 && activeSessionId === sessionId) {
          self.postMessage({ type: "done", sessionId, frames });
        }
      },
    },
    draw(image, picture) {
      if (!renderer || activeSessionId !== sessionId) return;
      renderer.draw(image, picture.width, picture.height, filter, displayWidth, displayHeight);
      const decodeMs = decodeMsByFrame.get(picture.number) ?? null;
      decodeMsByFrame.delete(picture.number);
      for (const frameNumber of decodeMsByFrame.keys()) {
        if (frameNumber < picture.number) decodeMsByFrame.delete(frameNumber);
      }
      self.postMessage({
        type: "painted",
        sessionId,
        frame: picture.number,
        width: picture.width,
        height: picture.height,
        codec: picture.codec,
        decodeMs,
        videoStats: video?.stats?.() ?? null,
      });
    },
    choose(codec) {
      if (activeSessionId !== sessionId) return;
      currentCodec = codec;
      const videoStats = video?.stats?.() ?? null;
      if (codec === JPEG) {
        self.postMessage({ type: "fallbackJpeg", sessionId, videoStats });
      } else {
        self.postMessage({ type: "choose", sessionId, codec, videoStats });
      }
    },
    stats: {
      decoded(ms, frameNumber) {
        if (frameNumber === undefined) return;
        decodeMsByFrame.set(frameNumber, ms);
        while (decodeMsByFrame.size > 8) {
          const oldest = decodeMsByFrame.keys().next().value;
          decodeMsByFrame.delete(oldest);
        }
      },
    },
    now: () => performance.now(),
    isOver: () => activeSessionId !== sessionId,
    fail() {
      if (activeSessionId === sessionId) {
        self.postMessage({ type: "fail", sessionId });
      }
    },
    requestFrame,
    isVisible: () => !hidden,
    decodeFailed(frame) {
      if (activeSessionId !== sessionId) return true;
      self.postMessage({
        type: "decodeFailed",
        sessionId,
        frame,
        codec: currentCodec,
        videoStats: video?.stats?.() ?? null,
      });
      return true;
    },
  });
}

function handleFrame(data) {
  if (video && (data.sessionId === undefined || data.sessionId === activeSessionId)) {
    video.push({
      number: data.frame,
      width: data.width,
      height: data.height,
      key: data.key,
      format: data.format,
      codec: data.codec,
      bytes: data.bytes,
    });
  }
}

self.onmessage = ({ data }) => {
  if (!data) return;
  switch (data.type) {
    case "init":
      filter = data.filter ?? "auto";
      displayWidth = data.displayWidth;
      displayHeight = data.displayHeight;
      hidden = Boolean(data.hidden);
      try {
        renderer = createPictureRenderer(data.canvas);
        if (Array.isArray(data.codecs) && data.codecs.length > 0) {
          startVideo(data.sessionId ?? 1, data.codecs, data.h264Hardware);
        }
        self.postMessage({ type: "ready", supportsSharp: renderer.supportsSharp });
      } catch (_error) {
        renderer = null;
        self.postMessage({ type: "fail", sessionId: activeSessionId });
      }
      return;
    case "start":
      startVideo(data.sessionId, data.codecs, data.h264Hardware);
      return;
    case "frame":
      handleFrame(data);
      return;
    case "input":
      video?.noteInput?.();
      return;
    case "stats":
      if (video && (data.sessionId === undefined || data.sessionId === activeSessionId)) {
        self.postMessage({
          type: "stats",
          sessionId: activeSessionId,
          videoStats: video.stats(),
        });
      }
      return;
    case "drawBitmap":
      try {
        if (renderer && data.image) {
          renderer.draw(data.image, data.width, data.height, filter, displayWidth, displayHeight);
        }
      } catch (_error) {
        self.postMessage({ type: "fail", sessionId: data.sessionId ?? activeSessionId });
      } finally {
        data.image?.close?.();
      }
      return;
    case "filter":
      filter = data.filter ?? "auto";
      try {
        renderer?.redraw?.(filter, displayWidth, displayHeight);
      } catch (_error) {
        // Ignore transient redraw errors (e.g. WebGL context loss) so the worker stays alive.
      }
      return;
    case "displaySize":
      displayWidth = data.width;
      displayHeight = data.height;
      try {
        renderer?.redraw?.(filter, displayWidth, displayHeight);
      } catch (_error) {
        // Ignore transient redraw errors so the worker stays alive.
      }
      return;
    case "hidden":
      hidden = Boolean(data.hidden);
      if (hidden) video?.pageHidden();
      else {
        video?.pageVisible?.();
        try {
          renderer?.redraw?.(filter, displayWidth, displayHeight);
        } catch (_error) {
          // Ignore transient redraw errors so the worker stays alive.
        }
      }
      return;
    case "reset":
      if (data.sessionId === undefined || data.sessionId === activeSessionId) {
        stopVideo();
      }
      return;
    case "close":
      stopVideo();
      self.close();
      return;
    default:
      return;
  }
};
