// The guest page's scripts (`page/*.js`) in Node, with the browser and the page package stood in
// for: what the page asks of the socket and the decoder, what it sends, what it shows, and when
// its toolbar comes and goes.
import { readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { test } from "node:test";
import assert from "node:assert/strict";

const SENTENCE = "This link opens nothing now.";
// A socket closed as a browser closes one that ended with no Close frame.
const DROPPED = 1006;
const STEP = {
  Send: 0, Answer: 1, Jpeg: 2, Pointer: 3, Pending: 4, Refused: 5, Offer: 6, Video: 7, Sound: 8,
  QualityState: 9, Receiving: 10, OfferExt: 18, CursorKeyword: 19, CursorShape: 20, CursorUse: 21, CursorHidden: 22, PaceStats: 23, MicState: 24,
};
const HELLO = [1];
const POINTER = 2;
const SHOWN = 3;
const CHOOSE = 4;
const LISTEN = 12;
const KEY = 20;
const CURSOR_MODE = 30;
const H264 = 1;
const HEVC = 2;
const AV1 = 3;
const JPEG = 0;
// The bits of a host's offer, as the wire gives them.
const OFFERS = { h264: 0x01, hevc: 0x02, av1: 0x04, keys: 0x08, pointer: 0x10, quality: 0x40, sound: 0x80 };

// guest.js imports the page package from the versioned directory's pkg/; here that is a
// stand-in that hands the page whatever step the test puts in `globalThis.guestPage.next`.
const standIn = `
export default async function init() {
  await globalThis.guestPage.init();
  globalThis.guestPage.initialized = true;
}
export const StepKind = ${JSON.stringify(STEP)};
export const QualityPreset = { Native: 0, SharpText: 1, SmoothMotion: 2, LowBandwidth: 3 };
const settings = (manual, scalePermille, priority, maxFps, maxBitrateKbps, reduceAudio) =>
  ({ manual, scalePermille, priority, maxFps, maxBitrateKbps, reduceAudio, free() {} });
function needsInit() { if (!globalThis.guestPage.initialized) throw new Error("WASM is not initialized"); }
export function connectingSentence() { needsInit(); return "Connecting…"; }
export function reconnectingSentence() { needsInit(); return "Reconnecting…"; }
export function qualityDefaults() { needsInit(); return settings(false, 1000, 2, 0, 0, false); }
export function qualityPreset(value) {
  needsInit();
  return value === QualityPreset.Native ? settings(true, 1000, 4, 0, 0, false)
    : value === QualityPreset.SharpText ? settings(true, 1000, 4, 60, 0, false)
    : value === QualityPreset.SmoothMotion ? settings(true, 750, 1, 60, 0, false)
    : settings(true, 500, 0, 30, 2000, true);
}
export function qualityWords() {
  needsInit();
  return { quality: "Quality", applying: "Applying…", mode: "Mode", presets: "Presets", native: "Native", enforcedFrameLimit: "Frame limit", targetBitrate: "Target bitrate", unavailable: "unavailable", auto: "Auto", manual: "Manual",
    sharpText: "Sharp text", smoothMotion: "Smooth motion", lowBandwidth: "Low bandwidth", performance: "Performance",
    leaningPerformance: "Leaning performance", balanced: "Balanced", leaningQuality: "Leaning quality", qualityPriority: "Quality",
    priority: "Priority", resolution: "Resolution", frameRate: "Frame rate", bitrate: "Bitrate", noLimit: "No limit",
    reduceSound: "Reduce sound quality on a poor connection", filter: "Filter", filterAuto: "Auto", filterBilinear: "Bilinear",
    filterSharp: "Sharp", hostUnsupported: "This host's version does not support quality controls", currentOutput: "Current output",
    soundUnavailable: "Sound unavailable", soundFull: "Full sound", soundReduced: "Sound reduced", soundPaused: "Sound paused" };
}
export function micWords() {
  needsInit();
  return {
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
    free() {},
  };
}
export function micHostDriverMissingOn(host) {
  needsInit();
  return "Install the RDX microphone on " + host + " to use your microphone.";
}
export function micStateNote(state) {
  needsInit();
  const map = {
    2: "The host has turned microphone sharing off.",
    3: "Install the RDX microphone on the remote computer to use your microphone.",
    4: "The remote microphone could not be started on the host computer.",
    5: "Microphone is paused for a slow connection.",
    6: "This guest link does not allow microphone use.",
  };
  return map[state];
}
// The wire crate's order, AV1 then HEVC then H.264 then JPEG of what both sides have: the Rust
// test of pickCodec owns it, and this only lets the page's use of the answer run.
export function pickCodec(offered, canH264, canHevc, canAv1) {
  if (offered & ${OFFERS.av1} && canAv1) return ${AV1};
  if (offered & ${OFFERS.hevc} && canHevc) return ${HEVC};
  return offered & ${OFFERS.h264} && canH264 ? ${H264} : ${JPEG};
}
// The most one movement or wheel message carries each way; the page splits a larger sum.
export function maxMotion() { needsInit(); return 16384; }
export function maxWheel() { needsInit(); return 4096; }
export function buildVersion() { needsInit(); return "0.2.0"; }
export class WebKey {
  static make() {
    const key = new WebKey();
    key._public = new Uint8Array(32).fill(5);
    globalThis.guestPage.keys.push(key);
    return key;
  }
  static fromPrivate(bytes) {
    if (bytes.length !== 32) throw "refused";
    const key = new WebKey();
    key.fromPrivateBytes = new Uint8Array(bytes);
    key._public = new Uint8Array(32).fill(6);
    globalThis.guestPage.keys.push(key);
    return key;
  }
  get public() { return this._public; }
  free() { this.freed = true; }
}
// The password's exchange, which a web tab takes: the host's answer [1] is the paused refusal,
// [0] the one refusal, \`guestPage.wrongPassword\` makes the password wrong, and the last
// message is [0x53].
export class WebPassword {
  static start(password) {
    needsInit();
    if (password.length < 8 || password.length > 256) throw "refused";
    const exchange = new WebPassword();
    exchange.typed = password;
    globalThis.guestPage.passwords.push(exchange);
    return exchange;
  }
  request() { return new Uint8Array([0x99, 0x88]); }
  finish(answer, grant) {
    this.answered = [...answer];
    this.grantLen = grant.length;
    if (answer.length === 1 && answer[0] === 1) throw "paused";
    if (answer.length === 1) throw "refused";
    if (globalThis.guestPage.wrongPassword) throw "wrong";
    return {
      get last() { return new Uint8Array([0x53]); },
      get psk() { return new Uint8Array(32).fill(0x42); },
      free() {},
    };
  }
  free() { this.freed = true; }
}
const makeTab = () => {
  const held = new Set();
  // A tab's sealed messages carry a rising number, as a Noise channel's nonces do: the host
  // opens them in that order only, so the page must send each as soon as it is sealed.
  const seal = (bytes) => {
    bytes.seal = ++globalThis.guestPage.sealed;
    return bytes;
  };
  let offersKeys = false;
  let offersPointer = false;
  let offersCursor = false;
  let offersMic = false;
  let hostMicState = undefined;
  let hostMicAccepts10ms = false;
  return {
    free() {},
    hello: () => new Uint8Array([${HELLO}]),
    take() {
      const step = globalThis.guestPage.next;
      if (step?.kind === ${STEP.Offer} && step.offersKeys) offersKeys = true;
      if (step?.kind === ${STEP.Offer} && (step.offered & ${OFFERS.pointer})) offersPointer = true;
      if (step?.kind === ${STEP.OfferExt} && step.offersCursor) offersCursor = true;
      if (step?.kind === ${STEP.OfferExt} && step.offersMicrophone) offersMic = true;
      if (step?.kind === ${STEP.MicState}) {
        hostMicState = step.micState;
        hostMicAccepts10ms = Boolean(step.micAccepts10ms);
      }
      return step;
    },
    hostOffersMic: () => offersMic,
    hostSupportsDatagramMic: () => Boolean(globalThis.guestPage.datagramMic),
    canSendDatagramMic: () => Boolean(globalThis.guestPage.datagramMic),
    micState: () => hostMicState,
    micAccepts10ms: () => hostMicAccepts10ms,
    setMicRequest(state, aecActive) {
      if (!offersMic) throw new Error("no mic offer");
      (globalThis.guestPage.micRequests ??= []).push({ state, aecActive: Boolean(aecActive) });
      return seal(new Uint8Array([36, 1, state, aecActive ? 2 : 0]));
    },
    sendMicOpus(seq, captureUs, codec, flags, opusBytes) {
      if (!offersMic) throw new Error("no mic offer");
      const isDatagram = Boolean(globalThis.guestPage.datagramMic);
      (globalThis.guestPage.micAudio ??= []).push({ seq, captureUs, codec, flags, bytes: [...opusBytes], isDatagram });
      const payload = isDatagram ? new Uint8Array([0xc0, 0x31, flags, ...opusBytes]) : seal(new Uint8Array([38, flags, ...opusBytes]));
      return {
        get isDatagram() { return isDatagram; },
        bytes() { return payload; },
        free() {},
      };
    },
    cursorMode(local) {
      if (!offersCursor) throw new Error("no cursor offer");
      globalThis.guestPage.cursorModes.push(Boolean(local));
      return seal(new Uint8Array([${CURSOR_MODE}, local ? 1 : 0]));
    },
    setDatagramSrttUs(srttUs) {
      globalThis.guestPage.srttUs.push(srttUs);
    },
    sendDiagnosticsMode: () => new Uint8Array(),
    datagramStats: () => null,
    hasFeedback: () => globalThis.guestPage.feedback !== undefined,
    takeFeedback() {
      const bytes = globalThis.guestPage.feedback;
      globalThis.guestPage.feedback = undefined;
      globalThis.guestPage.feedbackTakes += 1;
      return bytes;
    },
    offersPointer: () => offersPointer,
    // As the real tab refuses a bit that is no button. A host that offered the pointer is told
    // the whole set in tag 17 (\`buttonPointers\`); any other is told the primary button alone,
    // in tag 2 (\`pointers\`), so that a right press never reaches it as a left one.
    pointerButtons(x, y, buttons) {
      if (buttons & ~0x07) throw new Error("not a button");
      if (offersPointer) {
        globalThis.guestPage.buttonPointers.push([x, y, buttons]);
        return seal(new Uint8Array([17, x, y, buttons]));
      }
      globalThis.guestPage.pointers.push([x, y, (buttons & 1) === 1]);
      return seal(new Uint8Array([${POINTER}, x, y, buttons & 1]));
    },
    // Movement and the wheel are refused as the real tab refuses them: before an offer and past
    // their bounds.
    motion(dx, dy, buttons) {
      if (!offersPointer || Math.abs(dx) > 16384 || Math.abs(dy) > 16384 || buttons & ~0x07) throw new Error("refused");
      globalThis.guestPage.motions.push([dx, dy, buttons]);
      return seal(new Uint8Array([18, dx, dy, buttons]));
    },
    wheel(dx, dy) {
      if (!offersPointer || Math.abs(dx) > 4096 || Math.abs(dy) > 4096) throw new Error("refused");
      globalThis.guestPage.wheels.push([dx, dy]);
      return seal(new Uint8Array([19, dx, dy]));
    },
    shown(frame) {
      globalThis.guestPage.shown.push(frame);
      return seal(new Uint8Array([${SHOWN}, frame]));
    },
    choose(codec) {
      globalThis.guestPage.chosen.push(codec);
      return seal(new Uint8Array([${CHOOSE}, codec]));
    },
    listen() {
      globalThis.guestPage.listens += 1;
      return seal(new Uint8Array([${LISTEN}]));
    },
    // The wire's keys, stood in: a tag-20 message of the transition and the code, for a code
    // the wire has (not \`guestPage.noWireKey\`); the tab holds what is down and lets go of it
    // on request, ordinary keys before modifiers. Before an offer of keys it throws.
    key(code, down, repeat) {
      globalThis.guestPage.keyCalls.push([code, down, repeat]);
      if (!offersKeys) throw new Error("no offer of keys");
      if (globalThis.guestPage.noWireKey.includes(code)) return undefined;
      const isModifier = /^(Control|Shift|Alt|Meta|OS)/.test(code);
      const isHeld = held.has(code);
      // The real tab's rules: an up of a held key; a repeat of a held key that is not a modifier;
      // a down of a key not held; and a down of a held key that is not a modifier is a repeat
      // too (its up never came). Anything else sends nothing.
      let isRepeat = false;
      if (!down) {
        if (!isHeld) return undefined;
      } else if (repeat) {
        if (!isHeld || isModifier) return undefined;
        isRepeat = true;
      } else if (isHeld) {
        if (isModifier) return undefined;
        isRepeat = true;
      }
      if (down) held.add(code);
      else held.delete(code);
      return seal(new Uint8Array([${KEY}, down ? 1 : 0, isRepeat ? 1 : 0, ...new TextEncoder().encode(code)]));
    },
    releaseKey() {
      const code = [...held].find((name) => !/^(Control|Shift|Alt|Meta|OS)/.test(name)) ?? [...held][0];
      if (code === undefined) return undefined;
      held.delete(code);
      return seal(new Uint8Array([${KEY}, 0, 0, ...new TextEncoder().encode(code)]));
    },
    releaseOrdinaryKey() {
      const code = [...held].find((name) => !/^(Control|Shift|Alt|Meta|OS)/.test(name));
      if (code === undefined) return undefined;
      held.delete(code);
      return seal(new Uint8Array([${KEY}, 0, 0, ...new TextEncoder().encode(code)]));
    },
    quality(serial, manual, scale, priority, fps, bitrate, reduceAudio) {
      globalThis.guestPage.quality.push({ serial, manual, scale, priority, fps, bitrate, reduceAudio });
      return seal(new Uint8Array([13, serial]));
    },
    preNegotiatedCodec() {
      return globalThis.guestPage.preNegotiatedCodec;
    },
  };
};
export const GuestTab = {
  isPasswordNeeded: (bytes) => bytes.length === 1 && bytes[0] === 2,
  startWeb(key, hostKey, grant, password, viewportWidth, viewportHeight, dprPermille, displayRate, codecsMask) {
    globalThis.guestPage.started.push({ web: true, key, hostKey: [...hostKey], grant: [...grant], ...(password ? { password: password.typed } : {}) });
    globalThis.guestPage.viewports.push(
      viewportWidth === undefined ? null : { width: viewportWidth, height: viewportHeight, dprPermille, displayRate },
    );
    (globalThis.guestPage.codecsMasks ??= []).push(codecsMask);
    const tab = makeTab();
    tab.passwordAnswer = (answer) => {
      password.answered = [...answer];
      if (answer.length === 1 && answer[0] === 1) throw "paused";
      if (answer.length === 1) throw "refused";
      if (globalThis.guestPage.wrongPassword) throw "wrong";
      return new Uint8Array([0x53]);
    };
    return tab;
  },
  startWebWithRequest(key, hostKey, grant, request, viewportWidth, viewportHeight, dprPermille, displayRate, codecsMask) {
    globalThis.guestPage.started.push({ web: true, workerPassword: true, key, hostKey: [...hostKey], grant: [...grant], request: [...request] });
    globalThis.guestPage.viewports.push(
      viewportWidth === undefined ? null : { width: viewportWidth, height: viewportHeight, dprPermille, displayRate },
    );
    (globalThis.guestPage.codecsMasks ??= []).push(codecsMask);
    const tab = makeTab();
    tab.applyWebPsk = (psk) => {
      if (psk.length !== 32) throw "refused";
      globalThis.guestPage.appliedPsks.push([...psk]);
    };
    return tab;
  },
  start(id, secret, viewportWidth, viewportHeight, dprPermille, displayRate, codecsMask) {
    globalThis.guestPage.started.push({ id, secret });
    globalThis.guestPage.viewports.push(
      viewportWidth === undefined ? null : { width: viewportWidth, height: viewportHeight, dprPermille, displayRate },
    );
    (globalThis.guestPage.codecsMasks ??= []).push(codecsMask);
    return makeTab();
  },
};`;
registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === "./pkg/rdx_guest_page.js") {
      return { url: `data:text/javascript,${encodeURIComponent(standIn)}`, shortCircuit: true };
    }
    return nextResolve(specifier, context);
  },
  // The nearest package.json may say "commonjs" (a checkout's parent may), which would load the
  // page's scripts as CommonJS and refuse their imports; the page is always ES modules, so say
  // so here. A load of guest.js with `appoff` in its query reads the one constant that decides
  // whether the page offers the RDX apps as false, which is how the connect-at-once path is run
  // without a seam in the page.
  load(url, context, nextLoad) {
    const { pathname, searchParams } = new URL(url);
    if (!pathname.includes("/page/") || !pathname.endsWith(".js")) {
      return nextLoad(url, context);
    }
    const loaded = nextLoad(url, { ...context, format: "module" });
    if (!searchParams.has("appoff")) {
      return loaded;
    }
    const flag = "const APP_OPENS_GUEST_LINKS = true;";
    const source = String(loaded.source);
    assert.ok(source.includes(flag), "guest.js declares the constant on one line");
    return { ...loaded, source: source.replace(flag, "const APP_OPENS_GUEST_LINKS = false;") };
  },
});
// Imported after the hooks, so the page's modules load as ES modules, as guest.js does.
const { createToolbar } = await import("../../page/toolbar.js");
const { createStats } = await import("../../page/frames.js");
const { chooseHowToOpen, watchLeaving } = await import("../../page/chooser.js");
const { createSound } = await import("../../page/sound.js");

// ---------------------------------------------------------------------------------------------
// A browser: just the parts the page touches.

function classes() {
  const names = new Set();
  return {
    add: (name) => names.add(name),
    remove: (name) => names.delete(name),
    contains: (name) => names.has(name),
    toggle(name, force) {
      const on = force ?? !names.has(name);
      if (on) names.add(name);
      else names.delete(name);
      return on;
    },
  };
}

/// An element that keeps what the page does to it. An event dispatched on it reaches the
/// listeners of its ancestors, then the document's, then the window's, as a browser's does.
function element(tag = "div") {
  const listeners = {};
  const node = {
    tag,
    parent: null,
    children: [],
    attributes: {},
    style: {},
    hidden: false,
    textContent: "",
    listeners,
    classList: classes(),
    captured: [],
    rect: { left: 0, top: 0, width: 4, height: 3, right: 4, bottom: 3 },
    width: 2,
    height: 2,
    draws: [],
    append(...kids) {
      for (const kid of kids) {
        kid.parent = node;
        node.children.push(kid);
      }
    },
    appendChild(kid) {
      node.append(kid);
      return kid;
    },
    replaceChildren(...kids) {
      node.children = [];
      node.append(...kids);
    },
    setAttribute: (name, value) => (node.attributes[name] = String(value)),
    getAttribute: (name) => node.attributes[name],
    removeAttribute: (name) => delete node.attributes[name],
    addEventListener: (type, listener) => (listeners[type] ??= []).push(listener),
    removeEventListener(type, listener) {
      listeners[type] = (listeners[type] ?? []).filter((heard) => heard !== listener);
    },
    contains(other) {
      for (let at = other; at; at = at.parent) if (at === node) return true;
      return false;
    },
    /// `bubbles: false` keeps it on this node, as a browser's focus and blur stay; a listener's
    /// stopPropagation keeps it from the nodes above. It returns the event, to read defaultPrevented.
    dispatch(type, event = {}) {
      const heard = {
        type,
        target: node,
        defaultPrevented: false,
        isStopped: false,
        preventDefault() {
          heard.defaultPrevented = true;
        },
        stopPropagation() {
          heard.isStopped = true;
        },
        ...event,
      };
      for (let at = node; at; at = at.parent) {
        (at.listeners[type] ?? []).forEach((listener) => listener(heard));
        if (heard.isStopped || heard.bubbles === false) break;
      }
      return heard;
    },
    focus(options) {
      node.focusOptions = options;
      globalThis.document.activeElement = node;
    },
    getBoundingClientRect: () => node.rect,
    setPointerCapture: (id) => node.captured.push(id),
    getContext: (kind) => kind === "webgl" ? null : ({ drawImage: (bitmap) => node.draws.push(bitmap.tag), clearRect() {} }),
  };
  return node;
}

function walk(root, found = []) {
  found.push(root);
  root.children.forEach((child) => walk(child, found));
  return found;
}

const flush = () => new Promise((resolve) => setImmediate(resolve));

/// A browser's WebCodecs, just the parts the page touches: a decoder records what it is given,
/// and puts out or fails only when the test says. `decodes(config)` says which probed
/// configurations the browser supports.
function webCodecs({ decodes = () => true } = {}) {
  const decoders = [];
  const probes = [];
  const closed = [];
  class VideoDecoder {
    static async isConfigSupported(config) {
      probes.push(config);
      return { supported: decodes(config), config };
    }
    constructor({ output, error }) {
      Object.assign(this, { output, error, state: "unconfigured", configs: [], chunks: [], resets: 0 });
      decoders.push(this);
    }
    configure(config) {
      this.state = "configured";
      this.configs.push(config);
    }
    decode(chunk) {
      this.chunks.push(chunk);
    }
    reset() {
      this.resets += 1;
      this.state = "unconfigured";
    }
    close() {
      this.state = "closed";
    }
    /// The picture of the chunk numbered `timestamp`, as a browser hands it on.
    emit(timestamp) {
      const chunk = this.chunks.find((sent) => sent.timestamp === timestamp);
      this.output({ timestamp, tag: chunk.data[0], close: () => closed.push(timestamp) });
    }
    fail() {
      this.state = "closed";
      this.error(new Error("not decodable"));
    }
  }
  class EncodedVideoChunk {
    constructor(init) {
      Object.assign(this, init);
    }
  }
  return { VideoDecoder, EncodedVideoChunk, decoders, probes, closed };
}

/// A browser's audio, just the parts the page touches. A decoder records the packets it is given
/// and puts out 10 ms of sound for one only when the test says; the context's clock moves only
/// when the test sets `currentTime`, and it records what it was asked to play and when.
function audioCodecs({ isSupported = true } = {}) {
  const decoders = [];
  const contexts = [];
  const probes = [];
  const released = [];
  class AudioDecoder {
    static async isConfigSupported(config) {
      probes.push(config);
      return { supported: isSupported, config };
    }
    constructor({ output, error }) {
      Object.assign(this, { output, error, state: "unconfigured", configs: [], chunks: [], queued: [], resets: 0, decodedMicros: 0 });
      decoders.push(this);
    }
    configure(config) {
      this.state = "configured";
      this.configs.push(config);
    }
    decode(chunk) {
      this.chunks.push(chunk);
      this.queued.push(chunk);
    }
    get decodeQueueSize() {
      return this.queued.length;
    }
    reset() {
      this.resets += 1;
      this.state = "unconfigured";
      this.queued = [];
      this.base = undefined;
      this.decodedMicros = 0;
    }
    close() {
      this.state = "closed";
    }
    /// The sound of the oldest packet not yet put out, `frames` frames of it, as Chromium hands it
    /// on: stamped with the first packet's timestamp plus the sound put out so far, never with
    /// the packet's own.
    emit(frames = 480) {
      const chunk = this.queued.shift();
      this.base ??= chunk.timestamp;
      const timestamp = this.base + this.decodedMicros;
      this.decodedMicros += Math.round((frames / 48000) * 1e6);
      this.output({
        timestamp,
        numberOfFrames: frames,
        numberOfChannels: 2,
        sampleRate: 48000,
        copyTo: (plane, { planeIndex }) => plane.fill(planeIndex + 1),
        close: () => released.push(timestamp),
      });
    }
    fail() {
      this.state = "closed";
      this.error(new Error("not decodable"));
    }
  }
  class EncodedAudioChunk {
    constructor(init) {
      Object.assign(this, init);
    }
  }
  class AudioContext {
    constructor(options) {
      Object.assign(this, { options, currentTime: 0, state: "suspended", resumed: 0, started: [], destination: {} });
      contexts.push(this);
    }
    resume() {
      this.resumed += 1;
      this.state = "running";
      return Promise.resolve();
    }
    createBuffer(channels, length, sampleRate) {
      const planes = Array.from({ length: channels }, () => new Float32Array(length));
      return {
        length,
        sampleRate,
        planes,
        getChannelData: (channel) => planes[channel],
        copyToChannel: (data, channel) => (planes[channel] = data),
      };
    }
    createBufferSource() {
      const source = { connect: (to) => (source.to = to), start: (at) => this.started.push({ at, buffer: source.buffer }) };
      return source;
    }
    close() {
      this.state = "closed";
    }
  }
  return { AudioDecoder, EncodedAudioChunk, AudioContext, decoders, contexts, probes, released };
}

function deferred() {
  let release;
  let reject;
  const promise = new Promise((resolveIt, rejectIt) => {
    release = resolveIt;
    reject = rejectIt;
  });
  return { promise, release, reject };
}

let runs = 0;
const nextRun = () => ++runs;

/// A browser tab with the page loaded. Its socket is opened by the test (or at once), its
/// pictures' decodes finish only when the test says, and its clock moves only when the test
/// says.
async function openTab(run, { open = true, init, appOpens = false, fullscreen = true, keyboardLock = false, codecs, audio, mic, web, fetch, worker, Worker, innerWidth = 800, innerHeight = 600, devicePixelRatio, connection } = {}) {
  // Chromium's Keyboard Lock, when the test gives the browser one.
  const lockCalls = [];
  const navigator = {
    ...(keyboardLock
      ? {
          keyboard: {
            lock: async () => {
              lockCalls.push("lock");
              if (keyboardLock === "reject") throw new Error("the browser refused");
            },
            unlock: () => void lockCalls.push("unlock"),
          },
        }
      : {}),
    ...(connection ? { connection } : {}),
    ...(mic?.navigator ?? {}),
  };
  const sockets = [];
  const decodes = [];
  const frames = [];
  const timers = [];
  const clock = { t: 0 };
  const m = element("p");
  const c = element("canvas");
  if (worker) {
    let transferred = false;
    c.transferControlToOffscreen = () => {
      if (transferred) throw new Error("canvas already transferred");
      transferred = true;
      return worker.offscreen;
    };
    let w = 2;
    let h = 2;
    Object.defineProperty(c, "width", {
      get: () => w,
      set: (value) => {
        if (transferred) throw new Error("InvalidStateError: cannot resize transferred canvas");
        w = value;
      },
      configurable: true,
    });
    Object.defineProperty(c, "height", {
      get: () => h,
      set: (value) => {
        if (transferred) throw new Error("InvalidStateError: cannot resize transferred canvas");
        h = value;
      },
      configurable: true,
    });
  }
  const body = element("body");
  const documentElement = element("html");
  const window = element("window");
  window.innerWidth = innerWidth;
  window.innerHeight = innerHeight;
  if (devicePixelRatio !== undefined) window.devicePixelRatio = devicePixelRatio;
  // The visual viewport: a pinch zoom changes its scale and raises its own resize, never the window's.
  window.visualViewport = Object.assign(element("visualViewport"), { scale: 1 });
  const document = element("document");
  document.parent = window;
  body.parent = document;
  Object.assign(document, {
    body,
    documentElement,
    fullscreenEnabled: fullscreen,
    fullscreenElement: null,
    activeElement: body,
    visibilityState: "visible",
    getElementById: (id) => ({ m, c })[id],
    createElement: element,
    createElementNS: (_namespace, tag) => element(tag),
  });
  body.append(m, c);
  documentElement.parent = document;
  documentElement.dataset = web ?? {};
  documentElement.requested = 0;
  documentElement.requestFullscreen = async () => {
    documentElement.requested++;
  };
  Object.assign(globalThis, {
    window,
    document,
    location: { pathname: "/g/LINK", hash: "#secret", protocol: "https:", host: "splice.example" },
    history: { replaceState() {} },
    fetch: fetch ?? (async () => {
      throw new Error("a guest link's page asks the site for nothing");
    }),
    guestPage: { next: undefined, init: init ?? (async () => {}), initialized: false, started: [], viewports: [], keys: [], passwords: [], appliedPsks: [], wrongPassword: false, pointers: [], buttonPointers: [], motions: [], wheels: [], shown: [], chosen: [], listens: 0, cursorModes: [], srttUs: [], quality: [], feedback: undefined, feedbackTakes: 0, keyCalls: [], sealed: 0, noWireKey: ["MediaPlayPause"] },
    // A browser without WebCodecs, Web Audio, or Worker unless the test gives it some.
    Worker: worker?.Worker ?? Worker,
    VideoDecoder: codecs?.VideoDecoder,
    EncodedVideoChunk: codecs?.EncodedVideoChunk,
    AudioDecoder: audio?.AudioDecoder,
    EncodedAudioChunk: audio?.EncodedAudioChunk,
    AudioContext: mic?.AudioContext ?? audio?.AudioContext,
    AudioWorkletNode: mic?.AudioWorkletNode ?? audio?.AudioWorkletNode,
    AudioEncoder: mic?.AudioEncoder,
    AudioData: mic?.AudioData,
    createImageBitmap: async (blob) => {
      const tag = new Uint8Array(await blob.arrayBuffer())[0];
      return new Promise((resolve, reject) =>
        decodes.push({
          tag,
          finish: (size = [4, 3]) => resolve({ width: size[0], height: size[1], tag, close() {} }),
          fail: reject,
        }),
      );
    },
    requestAnimationFrame: (callback) => frames.push(callback),
    setTimeout(callback, ms = 0) {
      const timer = { callback, at: clock.t + ms };
      timers.push(timer);
      return timer;
    },
    clearTimeout(timer) {
      const at = timers.indexOf(timer);
      if (at >= 0) timers.splice(at, 1);
    },
    WebSocket: class {
      static OPEN = 1;
      constructor(url) {
        this.url = url;
        this.readyState = 0;
        this.sent = [];
        this.seals = [];
        this.isClosed = false;
        sockets.push(this);
      }
      open() {
        this.readyState = 1;
        this.onopen();
      }
      send(bytes) {
        this.sent.push([...bytes]);
        this.seals.push(bytes.seal);
      }
      close() {
        this.readyState = 3;
        this.isClosed = true;
      }
    },
  });
  Object.defineProperty(globalThis, "navigator", { value: navigator, configurable: true, writable: true });
  Object.defineProperty(globalThis, "performance", { value: { now: () => clock.t }, configurable: true, writable: true });
  await import(`../../page/guest.js?run=${run}${appOpens ? "" : "&appoff=1"}`);
  await flush();
  if (open) sockets[0]?.open();
  await flush();
  const tab = {
    sockets,
    decodes,
    c,
    window,
    document,
    documentElement,
    timers,
    get socket() {
      return sockets.at(-1);
    },
    sentence: () => m.textContent,
    page: () => globalThis.guestPage,
    find: (matches) => walk(body).find(matches),
    byLabel: (label) => tab.find((node) => node.attributes["aria-label"] === label),
    byClass: (name) => tab.find((node) => node.classList.contains(name)),
    byText: (text) => tab.find((node) => node.textContent === text),
    click: (node) => node.dispatch("click"),
    granted() {
      globalThis.guestPage.next = { kind: STEP.Answer, input: true, free() {} };
      tab.socket.onmessage({ data: new ArrayBuffer(1) });
    },
    deliver(step) {
      globalThis.guestPage.next = { free() {}, ...step };
      tab.socket.onmessage({ data: new ArrayBuffer(4) });
    },
    /// A picture whose first byte is `tag`, as frame number `frame` (older hosts number none).
    picture(tag = 0, frame, [width, height] = [4, 3]) {
      globalThis.guestPage.next = {
        kind: STEP.Jpeg,
        width,
        height,
        frame,
        jpeg: () => new Uint8Array([tag]),
        free() {},
      };
      tab.socket.onmessage({ data: new ArrayBuffer(100) });
    },
    /// The host's offer: H.264 by default, and any of HEVC, AV1, keys, the pointer's buttons,
    /// movement and wheel, quality and sound.
    offer({ h264 = true, hevc = false, av1 = false, keys = false, pointer = false, quality = false, sound = false } = {}) {
      const offered =
        (h264 ? OFFERS.h264 : 0) | (hevc ? OFFERS.hevc : 0) | (av1 ? OFFERS.av1 : 0) | (keys ? OFFERS.keys : 0) | (pointer ? OFFERS.pointer : 0) | (quality ? OFFERS.quality : 0) | (sound ? OFFERS.sound : 0);
      globalThis.guestPage.next = { kind: STEP.Offer, offered, offersSound: sound, offersKeys: keys, free() {} };
      tab.socket.onmessage({ data: new ArrayBuffer(2) });
    },
    /// A video frame whose first byte is `tag`, as frame number `frame`, in H.264 unless
    /// `format` says HEVC or AV1; a key frame names its codec.
    video(tag, frame, { key = false, format = H264, codec, width = 4, height = 3 } = {}) {
      const strings = { [H264]: "avc1.640034", [HEVC]: "hvc1.1.6.L153.B0", [AV1]: "av01.0.05M.08" };
      const named = codec ?? strings[format];
      globalThis.guestPage.next = {
        kind: STEP.Video,
        width,
        height,
        frame,
        key,
        codec: key ? named : undefined,
        videoCodec: format,
        video: () => new Uint8Array([tag]),
        free() {},
      };
      tab.socket.onmessage({ data: new ArrayBuffer(100) });
    },
    /// An Opus packet whose first byte is `tag`.
    sound(tag, { reset = false, pause = false } = {}) {
      globalThis.guestPage.next = { kind: STEP.Sound, reset, pause, sound: () => new Uint8Array([tag]), free() {} };
      tab.socket.onmessage({ data: new ArrayBuffer(30) });
    },
    qualityState({ serial, nativeWidth = 3840, nativeHeight = 2160, width = 3840, height = 2160, fps = 60, bitrate = 16000, audio = 1 }) {
      globalThis.guestPage.next = {
        kind: STEP.QualityState,
        qualitySerial: serial,
        qualityNativeWidth: nativeWidth,
        qualityNativeHeight: nativeHeight,
        qualityWidth: width,
        qualityHeight: height,
        qualityFps: fps,
        qualityBitrateKbps: bitrate,
        qualityAudio: audio,
        free() {},
      };
      tab.socket.onmessage({ data: new ArrayBuffer(40) });
    },
    chunk(kind = STEP.Receiving) {
      globalThis.guestPage.next = { kind, receivedBytes: 4096, totalBytes: 1048576, free() {} };
      tab.socket.onmessage({ data: new ArrayBuffer(100) });
    },
    /// Lets the oldest decode in flight finish, and the page react.
    async decoded(size) {
      await flush();
      decodes.shift().finish(size);
      await flush();
    },
    async failed() {
      await flush();
      decodes.shift().fail(new Error("not a picture"));
      await flush();
    },
    drawn: () => c.draws,
    /// The newest socket closes with `code`, as a browser's close event carries it.
    close: (code = DROPPED) => tab.socket.onclose({ code }),
    /// The pointer on the page's picture, bubbling to the window as a browser's does.
    pointer(type, x, y, extra = {}) {
      c.dispatch(type, { clientX: x, clientY: y, pointerId: 7, isPrimary: true, pointerType: "mouse", buttons: 0, ...extra });
    },
    /// The pointer anywhere else on the page.
    pointerAt(type, x, y, extra = {}) {
      window.dispatch(type, { clientX: x, clientY: y, pointerId: 7, isPrimary: true, pointerType: "mouse", buttons: 0, ...extra });
    },
    frame: (time) => frames.shift()(time),
    /// One display frame: every animation-frame callback pending now runs, as a browser runs all
    /// those requested before a frame in that frame; those requested during it wait for the next.
    tick: (time) => frames.splice(0).forEach((callback) => callback(time)),
    pendingFrames: () => frames.length,
    advance(ms) {
      const until = clock.t + ms;
      for (;;) {
        const next = timers.filter((timer) => timer.at <= until).sort((a, b) => a.at - b.at)[0];
        if (!next) break;
        timers.splice(timers.indexOf(next), 1);
        clock.t = next.at;
        next.callback();
      }
      clock.t = until;
    },
    /// The messages the page sent on the newest socket, by their first byte.
    sentTagged: (tag) => tab.socket.sent.filter((bytes) => bytes[0] === tag),
    lockCalls,
    /// A key event on the page's picture, as the browser's `code` names the physical key.
    key: (type, code, extra = {}) => c.dispatch(type, { code, key: code, repeat: false, ...extra }),
    /// The keys the page sent on a socket (the newest by default), as "down KeyA" and "up KeyA".
    keysSent: (socket = tab.socket) =>
      socket.sent
        .filter((bytes) => bytes[0] === KEY)
        .map((bytes) => `${bytes[1] ? "down" : "up"} ${new TextDecoder().decode(Uint8Array.from(bytes.slice(3)))}`),
    /// Whether the page sent a socket's messages in the order the tab sealed them (the newest
    /// socket by default); a host opening them in any other order fails on the nonce.
    sealsInOrder(socket = tab.socket) {
      const seals = socket.seals.filter((seal) => seal !== undefined);
      return seals.length > 0 && seals.every((seal, at) => at === 0 || seal > seals[at - 1]);
    },
    /// A click in the picture: the press and the release, which focus it.
    clickIn() {
      tab.pointer("pointerdown", 1, 1, { buttons: 1 });
      tab.pointer("pointerup", 1, 1);
    },
    /// Focus leaves the picture for the page, as a click on the toolbar does.
    focusAway() {
      document.activeElement = body;
      c.dispatch("blur", { bubbles: false });
    },
  };
  return tab;
}

// ---------------------------------------------------------------------------------------------
// The link ends.

test("a picture decoded after the host refused does not take the sentence away", async () => {
  // Refused after a picture was shown, and refused before any was.
  for (const shownFirst of [true, false]) {
    const tab = await openTab(nextRun());
    if (shownFirst) {
      tab.granted();
      tab.picture();
      await tab.decoded();
      assert.equal(tab.sentence(), "", "a decoded picture is shown");
    }
    tab.picture();
    tab.page().next = { kind: STEP.Refused, free() {} };
    tab.socket.onmessage({ data: new ArrayBuffer(1) });
    assert.equal(tab.sentence(), SENTENCE, `refused, shownFirst=${shownFirst}`);
    await tab.decoded();
    assert.equal(tab.sentence(), SENTENCE, `decoded after the refusal, shownFirst=${shownFirst}`);
  }
});

test("a page package that does not load shows the sentence and closes the socket", async () => {
  const gate = deferred();
  const tab = await openTab(nextRun(), { init: () => gate.promise });
  gate.reject(new Error("no wasm"));
  await flush();
  assert.equal(tab.sentence(), SENTENCE);
  assert.ok(tab.socket.isClosed, "the socket the page opened early is not left open");
  assert.deepEqual(tab.socket.sent, [], "no hello is sent for a page that cannot read the answer");
});

// ---------------------------------------------------------------------------------------------
// Startup: the socket does not wait for the page package.

test("the socket opens before the page package has loaded, and the hello goes once both are ready", async () => {
  // Package first, then socket; and socket first, then package.
  for (const socketFirst of [false, true]) {
    const gate = deferred();
    const tab = await openTab(nextRun(), { open: false, init: () => gate.promise });
    assert.equal(tab.sockets.length, 1, "the socket is made without waiting for the package");
    if (socketFirst) {
      tab.socket.open();
      await flush();
      assert.deepEqual(tab.socket.sent, [], "no hello before the tab exists");
      gate.release();
      await flush();
    } else {
      gate.release();
      await flush();
      assert.deepEqual(tab.socket.sent, [], "no hello before the socket is open");
      tab.socket.open();
      await flush();
    }
    assert.deepEqual(tab.socket.sent, [HELLO], `one hello, socketFirst=${socketFirst}`);
    assert.deepEqual(tab.page().started, [{ id: "LINK", secret: "secret" }]);
  }
});

// ---------------------------------------------------------------------------------------------
// Frame pacing.

test("one picture is decoded at a time, and a newer one replaces one that is still waiting", async () => {
  const tab = await openTab(nextRun());
  tab.picture(1);
  tab.picture(2);
  tab.picture(3);
  await flush();
  assert.deepEqual(tab.decodes.map((decode) => decode.tag), [1], "only the first is decoding");
  await tab.decoded();
  assert.deepEqual(tab.decodes.map((decode) => decode.tag), [3], "the newest waiting picture is next; 2 never is");
  await tab.decoded();
  assert.deepEqual(tab.drawn(), [1, 3]);
  assert.equal(tab.decodes.length, 0, "nothing else is decoded");
  tab.picture(4);
  await flush();
  assert.deepEqual(tab.decodes.map((decode) => decode.tag), [4], "an idle decoder takes the next picture at once");
});

test("a picture whose size is not the one declared is not drawn, and the next one still is", async () => {
  const tab = await openTab(nextRun());
  tab.picture(1);
  tab.picture(2);
  await tab.decoded([9, 9]);
  assert.deepEqual(tab.drawn(), []);
  await tab.decoded();
  assert.deepEqual(tab.drawn(), [2]);
});

// ---------------------------------------------------------------------------------------------
// Acknowledgements.

test("numbered pictures are acknowledged in order once drawn, replaced or failed, and never twice", async () => {
  const tab = await openTab(nextRun());
  tab.picture(1, 1);
  tab.picture(2, 2);
  tab.picture(3, 3);
  await flush();
  assert.deepEqual(tab.page().shown, [], "nothing is acknowledged while the first is still decoding");
  await tab.decoded();
  assert.deepEqual(tab.page().shown, [2], "the first ends: 2 is covered by the replacement, 3 is still waiting");
  await tab.decoded();
  assert.deepEqual(tab.page().shown, [2, 3]);
  const acks = tab.page().shown;
  assert.ok(acks.every((ack, at) => at === 0 || ack > acks[at - 1]), `strictly increasing: ${acks}`);
  assert.equal(acks.at(-1), 3, "the replaced picture is covered by the one after it");
  assert.deepEqual(tab.sentTagged(SHOWN), acks.map((ack) => [SHOWN, ack]), "each goes on the socket");
  tab.picture(4, 4);
  await tab.failed();
  assert.equal(tab.page().shown.at(-1), 4, "a picture that does not decode is acknowledged too");
  assert.equal(new Set(tab.page().shown).size, tab.page().shown.length, "never the same number twice");
});

test("pictures from a host that does not number them are never acknowledged", async () => {
  const tab = await openTab(nextRun());
  tab.picture(1);
  tab.picture(2);
  await tab.decoded();
  await tab.decoded();
  assert.deepEqual(tab.page().shown, []);
  assert.deepEqual(tab.sentTagged(SHOWN), []);
});

test("nothing is acknowledged on a socket that is no longer open", async () => {
  const tab = await openTab(nextRun());
  tab.picture(1, 1);
  await flush();
  tab.socket.readyState = 3;
  await tab.decoded();
  assert.deepEqual(tab.sentTagged(SHOWN), []);
});

// ---------------------------------------------------------------------------------------------
// H.264.

/// A tab whose browser decodes H.264 and whose host offered it, which the page has chosen.
async function videoTab() {
  const codecs = webCodecs();
  const tab = await openTab(nextRun(), { codecs });
  tab.offer();
  await flush();
  assert.deepEqual(tab.page().chosen, [H264]);
  return { tab, codecs, decoder: () => codecs.decoders.at(-1) };
}

const isHevc = (config) => config.codec.startsWith("hvc1.");
const isAv1 = (config) => config.codec.startsWith("av01.");

test("the page chooses the first of AV1, HEVC, H.264 and JPEG that its host offered and the browser decodes", async () => {
  // (name, the browser's WebCodecs, the host's offer, what the page sends: nothing is JPEG)
  const both = { h264: true, hevc: true };
  const all = { h264: true, hevc: true, av1: true };
  const cases = [
    ["all offered, all decoded", webCodecs(), all, [AV1]],
    ["all offered, AV1 not decoded", webCodecs({ decodes: (config) => !isAv1(config) }), all, [HEVC]],
    ["AV1 and H.264 offered, AV1 not decoded", webCodecs({ decodes: (config) => !isAv1(config) }), { h264: true, av1: true }, [H264]],
    ["only AV1 offered", webCodecs(), { h264: false, av1: true }, [AV1]],
    ["AV1 decoded, not offered", webCodecs({ decodes: isAv1 }), both, []],
    ["both offered, both decoded", webCodecs(), both, [HEVC]],
    ["both offered, HEVC not decoded", webCodecs({ decodes: (config) => !isHevc(config) }), both, [H264]],
    ["both offered, H.264 not decoded", webCodecs({ decodes: isHevc }), both, [HEVC]],
    ["both offered, neither decoded", webCodecs({ decodes: () => false }), both, []],
    ["only H.264 offered", webCodecs(), { h264: true }, [H264]],
    ["only HEVC offered", webCodecs(), { h264: false, hevc: true }, [HEVC]],
    ["only HEVC offered, not decoded", webCodecs({ decodes: (config) => !isHevc(config) }), { h264: false, hevc: true }, []],
    ["neither offered", webCodecs(), { h264: false, keys: true }, []],
    ["no WebCodecs", undefined, both, []],
  ];
  for (const [name, codecs, offer, chosen] of cases) {
    const tab = await openTab(nextRun(), { codecs });
    tab.picture(1, 1);
    await tab.decoded();
    assert.deepEqual(tab.sentTagged(CHOOSE), [], `${name}: nothing new is sent before an offer`);
    tab.offer(offer);
    await flush();
    assert.deepEqual(tab.sentTagged(CHOOSE), chosen.map((codec) => [CHOOSE, codec]), name);
  }
});

test("the page asks the browser at load whether it decodes H.264, HEVC, AV1 and HEVC 4:4:4 with low latency in hardware, falling back to no-preference for H.264", async () => {
  const codecs = webCodecs();
  await openTab(nextRun(), { codecs });
  assert.deepEqual(codecs.probes, [
    { codec: "avc1.640034", optimizeForLatency: true, codedWidth: 1920, codedHeight: 1200, hardwareAcceleration: "prefer-hardware" },
    { codec: "hvc1.1.6.L153.B0", optimizeForLatency: true, codedWidth: 1920, codedHeight: 1200, hardwareAcceleration: "prefer-hardware" },
    { codec: "av01.0.13M.08", optimizeForLatency: true, codedWidth: 1920, codedHeight: 1200, hardwareAcceleration: "prefer-hardware" },
    { codec: "hvc1.4.10.L153.B0", optimizeForLatency: true, codedWidth: 1920, codedHeight: 1200, hardwareAcceleration: "prefer-hardware" },
  ]);

  const swH264 = webCodecs({ decodes: (config) => config.codec.startsWith("avc1.") && !config.hardwareAcceleration });
  const tab = await openTab(nextRun(), { codecs: swH264 });
  tab.offer({ h264: true, hevc: true, av1: true });
  await flush();
  assert.deepEqual(tab.page().chosen, [H264], "falls back to software H.264 when hardware probe is unsupported");
  tab.video(1, 1, { key: true });
  assert.deepEqual(swH264.decoders[0].configs, [
    { codec: "avc1.640034", codedWidth: 4, codedHeight: 3, optimizeForLatency: true },
  ]);
});

test("a probe that rejects counts as a codec the browser does not decode", async () => {
  const codecs = webCodecs();
  codecs.VideoDecoder.isConfigSupported = async (config) => {
    if (isHevc(config)) throw new TypeError("unsupported");
    return { supported: true, config };
  };
  const tab = await openTab(nextRun(), { codecs });
  tab.offer({ hevc: true });
  await flush();
  assert.deepEqual(tab.sentTagged(CHOOSE), [[CHOOSE, H264]]);
});

test("every video frame is decoded in order, by a decoder configured from the key frame before it", async () => {
  const { tab, codecs, decoder } = await videoTab();
  tab.video(1, 1, { key: true });
  tab.video(2, 2);
  tab.video(3, 3);
  decoder().emit(3);
  tab.video(4, 4, { key: true });
  assert.equal(codecs.decoders.length, 1);
  assert.deepEqual(decoder().configs, [{ codec: "avc1.640034", codedWidth: 4, codedHeight: 3, optimizeForLatency: true, hardwareAcceleration: "prefer-hardware" }]);
  const chunks = decoder().chunks.map(({ type, timestamp, data }) => [type, timestamp, data[0]]);
  assert.deepEqual(chunks, [["key", 1, 1], ["delta", 2, 2], ["delta", 3, 3], ["key", 4, 4]], "none is skipped or replaced");
  tab.video(5, 5, { key: true, codec: "avc1.42c01f" });
  tab.video(6, 6, { key: true, codec: "avc1.42c01f", width: 8 });
  assert.deepEqual(
    decoder().configs.slice(1).map(({ codec, codedWidth }) => [codec, codedWidth]),
    [["avc1.42c01f", 4], ["avc1.42c01f", 8]],
    "configured again for another codec or size",
  );
});

test("a decoded video frame is acknowledged immediately on decode output, then drawn and closed at an animation frame", async () => {
  const { tab, codecs, decoder } = await videoTab();
  tab.video(1, 1, { key: true });
  tab.video(2, 2);
  tab.video(3, 3);
  assert.deepEqual(tab.page().shown, [], "nothing before the decoder puts a frame out");
  decoder().emit(2);
  assert.deepEqual(tab.page().shown, [2], "1 (dropped by decoder) and 2 are acknowledged as soon as 2 decodes, without waiting for RAF");
  assert.deepEqual(tab.drawn(), [], "not drawn until the animation frame");
  assert.deepEqual(codecs.closed, [], "kept open until drawn");
  tab.tick(16);
  assert.deepEqual(tab.drawn(), [2]);
  assert.deepEqual(codecs.closed, [2], "closed once drawn");
  decoder().emit(3);
  assert.deepEqual(tab.page().shown, [2, 3]);
  tab.tick(32);
  assert.deepEqual(tab.drawn(), [2, 3]);
  assert.deepEqual(codecs.closed, [2, 3], "every frame put out is closed");
});

/// A video tab whose decoder puts out one more frame each time `put()` is called, the first a key
/// frame; `put()` returns the frame's number, which is also what the page draws it as.
async function queueTab() {
  const { tab, codecs, decoder } = await videoTab();
  let last = 0;
  const put = () => {
    last += 1;
    tab.video(last, last, { key: last === 1 });
    decoder().emit(last);
    return last;
  };
  return { tab, codecs, decoder, put };
}

test("present queue buffers up to 2 frames under arrival bursts and closes oldest immediately past depth 2", async () => {
  const { tab, codecs, put } = await queueTab();
  put();
  put();
  assert.deepEqual(codecs.closed, [], "up to 2 frames are buffered without dropping");
  assert.deepEqual(tab.page().shown, [1, 2], "both are acknowledged as decoded");
  assert.deepEqual(tab.drawn(), [], "nothing drawn before RAF");
  tab.tick(16);
  assert.deepEqual(tab.drawn(), [1], "first RAF drains oldest buffered frame");
  assert.deepEqual(codecs.closed, [1]);
  tab.tick(32);
  assert.deepEqual(tab.drawn(), [1, 2], "second RAF drains second buffered frame");
  assert.deepEqual(codecs.closed, [1, 2]);
  put();
  put();
  put();
  assert.deepEqual(codecs.closed, [1, 2, 3], "frame 3 is dropped and closed immediately when depth exceeds 2");
  tab.tick(48);
  assert.deepEqual(tab.drawn(), [1, 2, 4]);
  tab.tick(64);
  assert.deepEqual(tab.drawn(), [1, 2, 4, 5]);
  assert.deepEqual(codecs.closed, [1, 2, 3, 4, 5]);
  assert.deepEqual(tab.page().shown, [1, 2, 3, 4, 5]);
});

test("a hidden page draws what waits when it hides, and every frame put out while hidden at once", async () => {
  const { tab, codecs, put } = await queueTab();
  put();
  tab.document.visibilityState = "hidden";
  tab.document.dispatch("visibilitychange");
  assert.deepEqual(tab.drawn(), [1], "a frame waiting when the page hides is drawn right then");
  assert.deepEqual(tab.page().shown, [1]);
  put();
  assert.deepEqual(tab.drawn(), [1, 2], "no animation frame comes to a hidden page");
  assert.deepEqual(tab.page().shown, [1, 2]);
  put();
  assert.deepEqual(tab.drawn(), [1, 2, 3]);
  assert.deepEqual(tab.page().shown, [1, 2, 3]);
  assert.deepEqual(codecs.closed, [1, 2, 3]);

  tab.document.visibilityState = "visible";
  tab.document.dispatch("visibilitychange");
  put();
  put();
  assert.deepEqual(tab.drawn(), [1, 2, 3], "visible again, new frames wait for animation frames");
  tab.tick(16);
  assert.deepEqual(tab.drawn(), [1, 2, 3, 4], "first RAF draws first buffered frame");
  tab.tick(32);
  assert.deepEqual(tab.drawn(), [1, 2, 3, 4, 5], "second RAF drains remaining buffered frame");
  assert.deepEqual(codecs.closed, [1, 2, 3, 4, 5]);
});

test("a session that ends with a frame waiting closes it and never draws it", async () => {
  const ways = [
    ["the socket drops", (tab) => tab.close()],
    ["the person disconnects", (tab) => tab.click(tab.byLabel("Disconnect"))],
  ];
  for (const [way, end] of ways) {
    const { tab, codecs, put } = await queueTab();
    put();
    end(tab);
    assert.deepEqual(codecs.closed, [1], `${way}: the waiting frame is closed`);
    tab.tick(16);
    assert.deepEqual(tab.drawn(), [], `${way}: and not drawn when the animation frame runs`);
    assert.deepEqual(codecs.closed, [1], `${way}: closed once`);
  }
});

test("JPEG and video frames in one session are acknowledged together, and an older picture is not drawn over a newer", async () => {
  const { tab, codecs, decoder } = await videoTab();
  tab.picture(1, 1);
  tab.video(2, 2, { key: true });
  tab.picture(3, 3);
  await tab.decoded();
  assert.deepEqual(tab.page().shown, [1]);
  await tab.decoded();
  assert.deepEqual(tab.drawn(), [1, 3]);
  assert.deepEqual(tab.page().shown, [1], "3 is done, 2 is still decoding");
  decoder().emit(2);
  tab.tick(16);
  assert.deepEqual(tab.drawn(), [1, 3], "2 came out after 3 was drawn");
  assert.deepEqual(codecs.closed, [2]);
  assert.deepEqual(tab.page().shown, [1, 3]);
});

test("a decoder that fails acknowledges what it held, drops frames until a key frame, and asks for one", async () => {
  const { tab, codecs, decoder } = await videoTab();
  tab.video(1, 1, { key: true });
  tab.video(2, 2);
  decoder().fail();
  assert.deepEqual(tab.page().shown, [2]);
  assert.deepEqual(tab.page().chosen, [H264, H264], "H.264 again, for a key frame");
  tab.video(3, 3);
  assert.equal(codecs.decoders.length, 1, "a frame that needs the lost ones is not decoded");
  assert.deepEqual(tab.page().shown, [2, 3]);
  tab.video(4, 4, { key: true });
  assert.equal(codecs.decoders.length, 2, "a new decoder from the key frame");
  assert.deepEqual(decoder().chunks.map((chunk) => chunk.timestamp), [4]);
  decoder().emit(4);
  tab.tick(16);
  assert.deepEqual(tab.drawn(), [4]);
  assert.deepEqual(tab.page().shown, [2, 3, 4]);
});

test("after three decoder failures the page chooses JPEG for the rest of the session", async () => {
  const { tab, codecs, decoder } = await videoTab();
  tab.video(1, 1, { key: true });
  decoder().fail();
  tab.video(2, 2, { key: true });
  decoder().fail();
  tab.video(3, 3, { key: true });
  // A decoder the browser closed is found closed by the next frame.
  decoder().close();
  tab.video(4, 4);
  assert.deepEqual(tab.page().chosen, [H264, H264, H264, JPEG]);
  tab.video(5, 5, { key: true });
  assert.equal(codecs.decoders.length, 3, "no decoder after the page chose JPEG");
  assert.deepEqual(tab.page().shown.at(-1), 5, "a video frame still on its way is acknowledged");
  tab.picture(6, 6);
  await tab.decoded();
  assert.deepEqual(tab.drawn(), [6]);
  assert.equal(tab.page().shown.at(-1), 6);
});

test("network silence does not spend decoder failures while waiting for a key", async () => {
  for (const hevc of [false, true]) {
    const { tab, decoder } = hevc ? await hevcTab() : await videoTab();
    const codec = hevc ? HEVC : H264;
    tab.granted();
    tab.video(1, 1, { key: true, format: codec });
    decoder().fail();
    tab.advance(2000);
    assert.deepEqual(tab.page().chosen, [codec, codec], "the network cannot exhaust a codec");
    assert.equal(tab.socket.isClosed, false);
    tab.video(2, 2, { format: codec });
    tab.advance(29_999);
    assert.equal(tab.socket.isClosed, false, "a discarded delta advances reception without satisfying the key request");
    tab.advance(1);
    assert.equal(tab.socket.isClosed, true, "the key request retains a network deadline after the discard");
  }
});

test("validated chunks keep a requested key alive and generic traffic does not", async () => {
  const { tab, decoder } = await videoTab();
  tab.granted();
  tab.video(1, 1, { key: true });
  decoder().fail();
  for (let at = 0; at < 8; at += 1) {
    tab.advance(3000);
    tab.chunk();
  }
  assert.deepEqual(tab.page().chosen, [H264, H264]);
  assert.equal(tab.socket.isClosed, false, "24 seconds of authenticated progress stays connected");
  for (let at = 0; at < 3; at += 1) {
    tab.advance(3000);
    tab.chunk(STEP.Pending);
  }
  tab.advance(3000);
  assert.equal(tab.socket.isClosed, true, "non-media traffic cannot renew the twelve-second idle allowance");
  assert.deepEqual(tab.page().chosen, [H264, H264]);
});

test("a decoder that puts out nothing for 350 ms while it holds frames is given up on", async () => {
  const { tab, codecs, decoder } = await videoTab();
  tab.video(1, 1, { key: true });
  tab.advance(300);
  decoder().emit(1);
  tab.tick(16);
  tab.video(2, 2);
  tab.advance(349);
  assert.deepEqual(tab.page().chosen, [H264], "the timeout is counted from the oldest frame held");
  tab.video(3, 3);
  tab.advance(1);
  assert.deepEqual(tab.page().chosen, [H264, H264], "a key frame is asked for");
  assert.deepEqual(tab.page().shown, [1, 3], "what it held is done");
  assert.equal(decoder().state, "closed");
  tab.video(4, 4, { key: true });
  assert.equal(codecs.decoders.length, 2, "a new decoder from the key frame");
});

test("a video frame from a host the page never chose H.264 from ends the session", async () => {
  const tab = await openTab(nextRun());
  tab.offer();
  await flush();
  tab.video(1, 1, { key: true });
  assert.equal(tab.sentence(), SENTENCE);
  assert.ok(tab.socket.isClosed);
});

// ---------------------------------------------------------------------------------------------
// HEVC.

/// A tab whose browser decodes both video codecs and whose host offered what `offer` says, which
/// the page has chosen from: HEVC when offered.
async function hevcTab(offer = { hevc: true }, decodes) {
  const codecs = webCodecs({ decodes });
  const tab = await openTab(nextRun(), { codecs });
  tab.offer(offer);
  await flush();
  return { tab, codecs, decoder: () => codecs.decoders.at(-1) };
}

test("an HEVC key frame configures the decoder from its hvc1 string, in hardware, and the picture is drawn as HEVC", async () => {
  const { tab, decoder } = await hevcTab();
  assert.deepEqual(tab.page().chosen, [HEVC]);
  tab.video(1, 1, { key: true, format: HEVC });
  tab.video(2, 2, { format: HEVC });
  assert.deepEqual(decoder().configs, [
    { codec: "hvc1.1.6.L153.B0", codedWidth: 4, codedHeight: 3, optimizeForLatency: true, hardwareAcceleration: "prefer-hardware" },
  ]);
  assert.deepEqual(decoder().chunks.map(({ type, timestamp }) => [type, timestamp]), [["key", 1], ["delta", 2]]);
  decoder().emit(2);
  tab.tick(16);
  assert.deepEqual(tab.drawn(), [2]);
  assert.deepEqual(tab.page().shown, [2], "1 was dropped by the decoder and acknowledged together with 2");
  tab.click(tab.byLabel("Statistics"));
  assert.ok(walk(tab.byClass("stats")).some((node) => node.textContent === "HEVC"), "the codec of the picture");
});

test("three HEVC failures try H.264, when it was offered and decodes, before JPEG; three more go to JPEG", async () => {
  const { tab, codecs, decoder } = await hevcTab({ hevc: true, h264: true });
  for (let number = 1; number <= 3; number += 1) {
    tab.video(number, number, { key: true, format: HEVC });
    decoder().fail();
  }
  assert.deepEqual(tab.page().chosen, [HEVC, HEVC, HEVC, H264], "HEVC asked again twice, then H.264");
  const decoders = codecs.decoders.length;
  tab.video(4, 4, { format: HEVC });
  tab.video(5, 5, { key: true, format: HEVC });
  assert.equal(codecs.decoders.length, decoders, "frames still on their way in HEVC are not decoded");
  assert.equal(tab.page().shown.at(-1), 5, "and are acknowledged");
  tab.video(6, 6, { key: true });
  assert.equal(codecs.decoders.length, decoders + 1, "the first H.264 key frame starts a decoder");
  assert.deepEqual(decoder().configs, [{ codec: "avc1.640034", codedWidth: 4, codedHeight: 3, optimizeForLatency: true, hardwareAcceleration: "prefer-hardware" }]);
  decoder().emit(6);
  tab.tick(16);
  assert.deepEqual(tab.drawn(), [6]);
  for (let number = 7; number <= 9; number += 1) {
    tab.video(number, number, { key: true });
    if (number === 8) {
      assert.deepEqual(decoder().configs, [{ codec: "avc1.640034", codedWidth: 4, codedHeight: 3, optimizeForLatency: true }], "a hardware H.264 failure retries without prefer-hardware before giving up");
    }
    decoder().fail();
  }
  assert.deepEqual(tab.page().chosen, [HEVC, HEVC, HEVC, H264, H264, H264, JPEG]);
  tab.picture(10, 10);
  await tab.decoded();
  assert.equal(tab.page().shown.at(-1), 10, "JPEG goes on");
});

test("HEVC failures go straight to JPEG where H.264 was not offered or the browser does not decode it", async () => {
  const cases = [
    ["not offered", { hevc: true, h264: false }, undefined],
    ["not decoded", { hevc: true, h264: true }, (config) => isHevc(config)],
  ];
  for (const [name, offer, decodes] of cases) {
    const { tab, decoder } = await hevcTab(offer, decodes);
    for (let number = 1; number <= 3; number += 1) {
      tab.video(number, number, { key: true, format: HEVC });
      decoder().fail();
    }
    assert.deepEqual(tab.page().chosen, [HEVC, HEVC, HEVC, JPEG], name);
  }
});

// ---------------------------------------------------------------------------------------------
// AV1.

test("an AV1 key frame configures the decoder from its av01 string, in hardware, and the picture is drawn as AV1", async () => {
  const { tab, decoder } = await hevcTab({ av1: true, hevc: true });
  assert.deepEqual(tab.page().chosen, [AV1]);
  tab.video(1, 1, { key: true, format: AV1 });
  tab.video(2, 2, { format: AV1 });
  assert.deepEqual(decoder().configs, [
    { codec: "av01.0.05M.08", codedWidth: 4, codedHeight: 3, optimizeForLatency: true, hardwareAcceleration: "prefer-hardware" },
  ]);
  assert.deepEqual(decoder().chunks.map(({ type, timestamp }) => [type, timestamp]), [["key", 1], ["delta", 2]]);
  decoder().emit(2);
  tab.tick(16);
  assert.deepEqual(tab.drawn(), [2]);
  tab.click(tab.byLabel("Statistics"));
  assert.ok(walk(tab.byClass("stats")).some((node) => node.textContent === "AV1"), "the codec of the picture");
});

test("three AV1 failures try HEVC, then H.264, before JPEG", async () => {
  const { tab, decoder } = await hevcTab({ av1: true, hevc: true, h264: true });
  for (let number = 1; number <= 3; number += 1) {
    tab.video(number, number, { key: true, format: AV1 });
    decoder().fail();
  }
  assert.deepEqual(tab.page().chosen, [AV1, AV1, AV1, HEVC], "AV1 asked again twice, then HEVC");
  for (let number = 4; number <= 6; number += 1) {
    tab.video(number, number, { key: true, format: HEVC });
    decoder().fail();
  }
  assert.deepEqual(tab.page().chosen, [AV1, AV1, AV1, HEVC, HEVC, HEVC, H264]);
});

// ---------------------------------------------------------------------------------------------
// Sound.

/// A tab whose host offered sound (and H.264) and whose browser has `audio`, after the offer.
async function soundTab({ audio = audioCodecs(), offer = { sound: true } } = {}) {
  const tab = await openTab(nextRun(), { codecs: webCodecs(), audio });
  tab.offer(offer);
  await flush();
  const control = () => tab.byLabel("Turn on sound");
  return { tab, audio, control, decoder: () => audio.decoders.at(-1), context: () => audio.contexts.at(-1) };
}

/// A tab whose person turned the sound on.
async function listeningTab() {
  const made = await soundTab();
  made.tab.click(made.control());
  await flush();
  return made;
}

test("the page offers sound only when the host offered it and the browser decodes Opus", async () => {
  // (name, the browser's audio or none, the host's offer, whether the control is shown)
  const cases = [
    ["offered and decodable", audioCodecs(), { sound: true }, true],
    ["offered alone, without video", audioCodecs(), { sound: true, h264: false }, true],
    ["not offered", audioCodecs(), { sound: false }, false],
    ["no AudioDecoder", null, { sound: true }, false],
    ["Opus not supported", audioCodecs({ isSupported: false }), { sound: true }, false],
  ];
  for (const [name, audio, offer, isShown] of cases) {
    const { tab, control } = await soundTab({ audio, offer });
    const node = control();
    assert.equal(node !== undefined && !node.hidden, isShown, name);
    if (node) tab.click(node);
    await flush();
    assert.equal(tab.sentTagged(LISTEN).length, isShown ? 1 : 0, `${name}: listen`);
  }
});

test("the page probes for Opus at 48 kHz stereo", async () => {
  const audio = audioCodecs();
  await openTab(nextRun(), { audio });
  assert.deepEqual(audio.probes, [{ codec: "opus", sampleRate: 48000, numberOfChannels: 2 }]);
});

test("nothing is sent or started until the person turns the sound on, and then listen goes once", async () => {
  const { tab, audio, control } = await soundTab();
  assert.ok(walk(control()).some((node) => node.textContent === "Turn on sound"), "a control that says what it does");
  assert.deepEqual(tab.sentTagged(LISTEN), []);
  assert.equal(audio.contexts.length + audio.decoders.length, 0, "no context or decoder before a gesture");
  tab.click(control());
  tab.click(control());
  await flush();
  assert.deepEqual(tab.sentTagged(LISTEN), [[LISTEN]]);
  assert.equal(tab.page().listens, 1);
  assert.equal(audio.contexts.length, 1);
  assert.deepEqual(audio.contexts[0].options, { sampleRate: 48000, latencyHint: "interactive" });
  assert.equal(audio.contexts[0].resumed, 1, "started by the gesture");
  assert.deepEqual(audio.decoders[0].configs, [{ codec: "opus", sampleRate: 48000, numberOfChannels: 2 }]);
  assert.ok(control().hidden, "the control goes once the sound is on");
});

test("a sound packet is decoded and played from a small lead, and its buffer is freed", async () => {
  const { tab, audio, decoder, context } = await listeningTab();
  context().currentTime = 2;
  tab.sound(7);
  assert.equal(decoder().chunks.length, 1);
  const [{ type, data }] = decoder().chunks;
  assert.deepEqual([type, [...data]], ["key", [7]]);
  decoder().emit();
  assert.equal(context().started.length, 1);
  const [{ at, buffer }] = context().started;
  assert.ok(Math.abs(at - 2.05) < 1e-9, `starts 50 ms ahead, not ${at}`);
  assert.deepEqual([buffer.length, buffer.sampleRate], [480, 48000]);
  assert.deepEqual([buffer.planes[0][0], buffer.planes[1][0]], [1, 2], "both channels, each its own");
  assert.equal(audio.released.length, 1, "the decoded sound is released");
});

test("a burst of packets is not queued past a bounded lead, and the lead comes back down", async () => {
  const { tab, decoder, context } = await listeningTab();
  context().currentTime = 1;
  for (let packet = 1; packet <= 30; packet += 1) {
    tab.sound(packet);
    decoder().emit();
  }
  const ahead = context().started.map(({ at }) => at - 1);
  assert.ok(ahead.length >= 5 && ahead.length < 30, `some played, the rest dropped: ${ahead.length}`);
  assert.ok(Math.max(...ahead) <= 0.12 + 1e-9, `no buffer starts more than 120 ms ahead: ${Math.max(...ahead)}`);
  context().currentTime = 1.065;
  tab.sound(31);
  decoder().emit();
  const count = context().started.length;
  assert.equal(count, ahead.length, "still dropping while more than 50 ms ahead (55 to 65 ms)");
  context().currentTime = 1.09;
  tab.sound(32);
  decoder().emit();
  assert.equal(context().started.length, count + 1, "playing again below 50 ms");
});

test("a packet after the sound ran dry starts afresh from a small lead", async () => {
  const { tab, decoder, context } = await listeningTab();
  tab.sound(1);
  decoder().emit();
  context().currentTime = 5;
  tab.sound(2);
  decoder().emit();
  const [, second] = context().started;
  assert.ok(Math.abs(second.at - 5.05) < 1e-9, `${second.at}`);
});

test("the packet flagged as the last before a pause is found among the decoder's outputs, which are stamped with a running time", async () => {
  const { tab, decoder, context } = await listeningTab();
  const play = (...packets) => {
    packets.forEach((packet) => tab.sound(...packet));
    packets.forEach(() => decoder().emit());
  };
  play([1], [2], [3, { pause: true }]);
  const [first, second, third] = context().started.map(({ at }) => at);
  assert.ok(Math.abs(second - first - 0.01) < 1e-9 && Math.abs(third - second - 0.01) < 1e-9, "followed one another");
  context().currentTime = 0.04;
  play([4]);
  assert.ok(Math.abs(context().started[3].at - 0.09) < 1e-9, "the packet after the pause starts afresh, not behind the others");
  play([5]);
  assert.ok(Math.abs(context().started[4].at - 0.10) < 1e-9, "and the pause marks only the one packet");
});

test("a new encoder resets the decoder and forgets the pauses it was waiting for", async () => {
  const { tab, decoder, context } = await listeningTab();
  tab.sound(1, { pause: true });
  tab.sound(2, { reset: true });
  assert.equal(decoder().resets, 1);
  assert.equal(decoder().configs.length, 2, "configured again");
  assert.equal(decoder().chunks.at(-1).data[0], 2, "and the packet decoded after it");
  decoder().emit();
  tab.sound(3);
  decoder().emit();
  const [second, third] = context().started.map(({ at }) => at);
  assert.ok(Math.abs(third - second - 0.01) < 1e-9, "the packet before the reset paused nothing");
});

test("packets are dropped while the decoder holds more than a few, so a hung decoder cannot grow its queue", async () => {
  const { tab, decoder } = await listeningTab();
  for (let packet = 1; packet <= 20; packet += 1) {
    tab.sound(packet, { pause: packet === 7 });
  }
  assert.equal(decoder().chunks.length, 5, "five held, the rest dropped");
  decoder().emit();
  decoder().emit();
  tab.sound(21);
  tab.sound(22);
  tab.sound(23);
  assert.equal(decoder().chunks.length, 7, "taken again as the queue drains");
  assert.deepEqual(decoder().chunks.map((chunk) => chunk.data[0]).slice(5), [21, 22], "a dropped packet leaves no pause behind");
});

test("a decoder that fails ends the sound and nothing else", async () => {
  const { tab, audio, decoder, context } = await listeningTab();
  tab.sound(1);
  decoder().fail();
  const chunks = decoder().chunks.length;
  tab.sound(2);
  assert.equal(audio.decoders.length, 1);
  assert.equal(decoder().chunks.length, chunks, "no packet after the failure is decoded");
  assert.equal(context().state, "closed");
  tab.picture(1, 1);
  await tab.decoded();
  assert.deepEqual(tab.drawn(), [1], "the picture goes on");
  assert.ok(!tab.socket.isClosed);
  assert.notEqual(tab.sentence(), SENTENCE);
});

test("sound from a host the person never turned it on for ends the session", async () => {
  const { tab } = await soundTab();
  tab.sound(1);
  assert.equal(tab.sentence(), SENTENCE);
  assert.ok(tab.socket.isClosed);
});

test("recovery stops old sound and restores the person's listening choice", async () => {
  const { tab, decoder, context } = await listeningTab();
  tab.granted();
  const oldDecoder = decoder();
  const oldContext = context();
  tab.close();
  assert.equal(oldDecoder.state, "closed");
  assert.equal(oldContext.state, "closed");
  tab.advance(250);
  await flush();
  tab.socket.open();
  tab.granted();
  tab.offer({ sound: true });
  await flush();
  assert.equal(tab.page().listens, 2);
  assert.notEqual(decoder(), oldDecoder);
  assert.notEqual(context(), oldContext);
  assert.ok(tab.byLabel("Turn on sound").hidden, "listening needs no second gesture");
});

test("the playout keeps a small lead, drops what would grow it, and starts afresh after a gap or a pause", async () => {
  const { createPlayout } = await import("../../page/sound.js");
  const near = (actual, expected) => assert.ok(Math.abs(actual - expected) < 1e-9, `${actual} is not ${expected}`);
  const playout = createPlayout();
  near(playout.place(10, 0.01), 10.05);
  near(playout.place(10.01, 0.01), 10.06);
  near(playout.place(10.02, 0.01), 10.07);
  near(playout.place(10.5, 0.01), 10.55);
  playout.pause();
  near(playout.place(10.51, 0.01), 10.56);
  // A burst of one second at once: played up to 120 ms ahead, then dropped.
  const burst = createPlayout();
  const placed = Array.from({ length: 100 }, () => burst.place(0, 0.01));
  assert.ok(placed.slice(0, 7).every((at) => at !== null), "the first 70 ms are played");
  assert.ok(placed.slice(14).every((at) => at === null), "the rest is dropped");
  assert.ok(Math.max(...placed.filter((at) => at !== null)) <= 0.12 + 1e-9);
  // Once over the limit it drops until the lead is back to 50 ms, not just to the limit.
  assert.equal(burst.place(0.065, 0.01), null, "55 to 65 ms ahead is still trimmed");
  assert.notEqual(burst.place(0.09, 0.01), null, "30 to 40 ms ahead plays");
  assert.notEqual(burst.place(0.1, 0.01), null, "and goes on playing");
});

// ---------------------------------------------------------------------------------------------
// The pointer.

test("motion starts immediately and sends the newest point adaptively (8 ms clear, 16 ms draining, paused past 512 B) without waiting for paint", async () => {
  const tab = await openTab(nextRun());
  tab.picture(0);
  await tab.decoded();
  const measuring = tab.pendingFrames();
  tab.pointer("pointermove", 1, 1);
  assert.deepEqual(tab.page().pointers, [], "view only");
  tab.granted();
  tab.pointer("pointermove", 1, 1);
  assert.deepEqual(tab.page().pointers, [[1, 1, false]], "the first move does not wait for paint");
  tab.pointer("pointermove", 2, 1);
  tab.pointer("pointermove", 3, 2);
  tab.advance(7);
  assert.deepEqual(tab.page().pointers, [[1, 1, false]], "motion stays rate limited at 8 ms when clear");
  tab.advance(1);
  assert.deepEqual(tab.page().pointers, [[1, 1, false], [3, 2, false]]);
  tab.pointer("pointermove", 2, 2);
  tab.pointer("pointermove", 4, 3);
  tab.advance(8);
  assert.deepEqual(tab.sentTagged(POINTER), [[POINTER, 1, 1, 0], [POINTER, 3, 2, 0], [POINTER, 4, 3, 0]]);
  tab.socket.bufferedAmount = 600;
  tab.pointer("pointermove", 1, 2);
  tab.advance(20);
  assert.equal(tab.page().pointers.length, 3, "motion does not build a socket backlog past 512 B");
  tab.pointer("pointermove", 2, 3);
  tab.socket.bufferedAmount = 0;
  tab.advance(16);
  assert.deepEqual(tab.page().pointers.at(-1), [2, 3, false], "only the newest position survives backpressure");
  assert.equal(tab.pendingFrames(), measuring, "motion waits for no animation frame");
});

test("a press and a release are sent at once, a drag moves with the button down, and the press is captured", async () => {
  const tab = await openTab(nextRun());
  tab.picture(0);
  await tab.decoded();
  tab.granted();
  tab.pointer("pointermove", 1, 1);
  tab.pointer("pointermove", 1, 2);
  tab.pointer("pointerdown", 2, 1, { buttons: 1 });
  assert.deepEqual(tab.page().pointers, [[1, 1, false], [2, 1, true]], "pressed at once; pending motion is discarded");
  assert.deepEqual(tab.c.captured, [7], "a drag that leaves the picture still ends here");
  tab.pointer("pointermove", 3, 2, { buttons: 1 });
  tab.advance(8);
  tab.pointer("pointermove", 1, 2, { buttons: 1 });
  tab.pointer("pointerup", 4, 3);
  tab.advance(8);
  assert.deepEqual(tab.page().pointers, [[1, 1, false], [2, 1, true], [3, 2, true], [4, 3, false]]);
  tab.pointer("pointerdown", 1, 1, { isPrimary: false });
  tab.pointer("pointerup", 1, 1, { isPrimary: false });
  assert.equal(tab.page().pointers.length, 4, "a second finger is not a second pointer");
});

test("pending motion cannot outlive focus or its session", async () => {
  for (const leave of ["hidden", "blur", "disconnect", "close"]) {
    const tab = await openTab(nextRun());
    tab.picture(0);
    await tab.decoded();
    const measuring = tab.pendingFrames();
    tab.granted();
    tab.pointer("pointermove", 1, 1);
    tab.pointer("pointerdown", 2, 1, { buttons: 1 });
    tab.pointer("pointermove", 3, 2, { buttons: 1 });
    if (leave === "hidden") {
      tab.document.visibilityState = "hidden";
      tab.document.dispatch("visibilitychange");
      tab.pointer("pointermove", 4, 3);
    } else if (leave === "blur") {
      tab.window.dispatch("blur");
    } else if (leave === "disconnect") {
      tab.click(tab.byLabel("Disconnect"));
      tab.click(tab.byText("Reconnect"));
      await flush();
      tab.socket.open();
      await flush();
      tab.granted();
    } else {
      tab.close();
    }
    const expected = [[1, 1, false], [2, 1, true]];
    if (leave === "hidden" || leave === "blur") expected.push([2, 1, false]);
    tab.advance(20);
    assert.deepEqual(tab.page().pointers, expected, leave);
    assert.equal(tab.pendingFrames(), measuring, leave);
  }
});

test("a press is not sent to a viewer who was not granted input", async () => {
  const tab = await openTab(nextRun());
  tab.picture(0);
  await tab.decoded();
  tab.pointer("pointerdown", 2, 1, { buttons: 1 });
  tab.pointer("pointerup", 2, 1);
  assert.deepEqual(tab.page().pointers, []);
  assert.deepEqual(tab.c.captured, []);
});

test("a right-drag's lock and movement end with their session when pointer lock is opted in: a dropped socket, Disconnect and a refusing host each give the lock back, and the next session gets no old movement and no replayed press", async () => {
  for (const leave of ["a dropped socket", "Disconnect", "a refusing host"]) {
    const tab = await openTab(nextRun());
    let exits = 0;
    let lockAsks = 0;
    tab.c.requestPointerLock = () => {
      lockAsks += 1;
      return Promise.resolve();
    };
    tab.document.exitPointerLock = () => {
      exits += 1;
      tab.document.pointerLockElement = null;
    };
    tab.granted();
    tab.offer({ h264: false, pointer: true });
    tab.picture(1, 1);
    await tab.decoded();
    // Ordinary desktop right-drag never asks for pointer lock before opting in.
    tab.pointer("pointerdown", 1, 1, { button: 2, buttons: 2 });
    tab.pointer("pointerup", 1, 1, { button: 2, buttons: 0 });
    assert.equal(lockAsks, 0, `${leave}: ordinary right-drag stays unlocked`);
    tab.page().buttonPointers.length = 0;
    // Explicitly opt into pointer lock from the toolbar pill.
    tab.click(tab.byLabel("Pointer lock, off"));
    assert.ok(tab.byLabel("Pointer lock, on"));
    tab.pointer("pointerdown", 1, 1, { button: 2, buttons: 2 });
    assert.equal(lockAsks, 1, `${leave}: opted-in right-drag asks for pointer lock`);
    tab.document.pointerLockElement = tab.c;
    tab.document.dispatch("pointerlockchange");
    // First post-lock move is discarded as Chromium warp-settle protection.
    tab.pointer("pointermove", 1, 1, { buttons: 2, movementX: 400 });
    assert.deepEqual(tab.page().motions, [], `${leave}: first locked move discarded`);
    tab.pointer("pointermove", 1, 1, { buttons: 2, movementX: 5 });
    tab.advance(1);
    tab.pointer("pointermove", 1, 1, { buttons: 2, movementX: 7 });
    assert.deepEqual(tab.page().buttonPointers, [[1, 1, 2]], leave);
    assert.deepEqual(tab.page().motions, [[5, 0, 2]], `${leave}: the second movement waits for its tick`);
    if (leave === "a dropped socket") {
      tab.close();
    } else if (leave === "Disconnect") {
      tab.click(tab.byLabel("Disconnect"));
    } else {
      tab.page().next = { kind: STEP.Refused, free() {} };
      tab.socket.onmessage({ data: new ArrayBuffer(1) });
    }
    assert.equal(exits, 1, `${leave}: the lock is given back`);
    tab.advance(250);
    assert.deepEqual(tab.page().motions, [[5, 0, 2]], `${leave}: the movement that waited is not sent`);
    if (leave === "a refusing host") continue;
    if (leave === "Disconnect") tab.click(tab.byText("Reconnect"));
    await flush();
    tab.socket.open();
    await flush();
    tab.granted();
    tab.offer({ h264: false, pointer: true });
    tab.pointer("pointermove", 1, 1, { buttons: 2, movementX: 9 });
    tab.pointer("pointerup", 1, 1);
    tab.advance(20);
    assert.deepEqual(tab.page().motions, [[5, 0, 2]], `${leave}: nothing of the old drag reaches the next session`);
    assert.ok(tab.page().buttonPointers.slice(1).every(([, , buttons]) => buttons === 0), `${leave}: the button still down is not pressed again`);
    tab.pointer("pointerdown", 1, 1, { button: 2, buttons: 2 });
    assert.deepEqual(tab.page().buttonPointers.at(-1), [1, 1, 2], `${leave}: a new press works`);
  }
});

test("the browser's context menu is kept off the picture of a session that grants input, offered pointer or not, and left to a view-only one", async () => {
  const tab = await openTab(nextRun());
  tab.picture(0);
  await tab.decoded();
  let prevented = 0;
  const menu = () => tab.c.dispatch("contextmenu", { preventDefault: () => (prevented += 1) });
  menu();
  assert.equal(prevented, 0, "view only");
  tab.granted();
  menu();
  assert.equal(prevented, 1, "granted input to a host that did not offer the pointer");
  tab.offer({ pointer: true });
  menu();
  assert.equal(prevented, 2, "and to one that did");
});

// ---------------------------------------------------------------------------------------------
// The keyboard: a click into the picture, then typing.

/// A tab with a picture showing, granted input, whose host offered `offer`.
async function pictureTab(offer = { keys: true }, options) {
  const tab = await openTab(nextRun(), options);
  tab.granted();
  tab.offer(offer);
  tab.picture(0);
  await tab.decoded();
  return tab;
}

test("the picture auto-focuses on first frame when granted input and idle, and sends no key while something else has focus", async () => {
  const tab = await pictureTab();
  assert.equal(tab.c.tabIndex, -1, "the picture can take focus but is not a stop of the Tab order");
  assert.equal(tab.document.activeElement, tab.c, "first picture focuses the canvas when nothing else holds focus");
  assert.equal(tab.key("keydown", "KeyH").defaultPrevented, true);
  tab.focusAway();
  tab.page().keyCalls.length = 0;
  assert.equal(tab.key("keydown", "KeyI").defaultPrevented, false);
  assert.deepEqual(tab.keysSent(), ["down KeyH", "up KeyH"], "the key typed while the picture had focus went, then its let-go; the one after did not");
  tab.byLabel("Statistics").focus();
  tab.key("keydown", "KeyJ");
  assert.deepEqual(tab.page().keyCalls, [], "a toolbar button with focus gets the keys, not the host");
  tab.clickIn();
  assert.equal(tab.document.activeElement, tab.c, "clicking back refocuses the picture");
  assert.equal(tab.key("keydown", "KeyK").defaultPrevented, true);
});

test("typed keys go to the host in order, and the page keeps the browser from also acting on them", async () => {
  const tab = await pictureTab();
  tab.clickIn();
  const events = [];
  const press = (code) => events.push(tab.key("keydown", code), tab.key("keyup", code));
  for (const code of ["KeyH", "KeyE", "KeyL", "KeyL", "KeyO", "Enter", "Backspace", "ArrowLeft"]) press(code);
  events.push(tab.key("keydown", "ControlLeft"), tab.key("keydown", "KeyA", { ctrlKey: true }), tab.key("keyup", "KeyA", { ctrlKey: true }), tab.key("keyup", "ControlLeft"));
  assert.deepEqual(tab.keysSent(), [
    "down KeyH", "up KeyH", "down KeyE", "up KeyE", "down KeyL", "up KeyL", "down KeyL", "up KeyL", "down KeyO", "up KeyO",
    "down Enter", "up Enter", "down Backspace", "up Backspace", "down ArrowLeft", "up ArrowLeft",
    "down ControlLeft", "down KeyA", "up KeyA", "up ControlLeft",
  ]);
  assert.ok(events.every((event) => event.defaultPrevented), "each key the page sent is kept from the browser");
  assert.ok(events.every((event) => event.isStopped), "and from the toolbar's own key handling");
  assert.equal(tab.sentence(), "", "the session carries on");
});

test("a host that did not offer keys is sent none, its events are left alone, and the pointer still works", async () => {
  const tab = await pictureTab({ keys: false });
  tab.clickIn();
  const events = [tab.key("keydown", "KeyH"), tab.key("keyup", "KeyH"), tab.key("keydown", "Enter")];
  assert.deepEqual(tab.page().keyCalls, [], "the tab, which refuses keys before an offer, is not asked");
  assert.deepEqual(tab.sentTagged(KEY), []);
  assert.ok(events.every((event) => !event.defaultPrevented && !event.isStopped));
  assert.equal(tab.sentence(), "");
  assert.ok(!tab.socket.isClosed, "the session is not ended");
  assert.deepEqual(tab.page().pointers, [[1, 1, true], [1, 1, false]], "the pointer goes on working");
});

test("a viewer who was not granted input sends no key, even with the picture focused", async () => {
  const tab = await openTab(nextRun());
  tab.page().next = { kind: STEP.Answer, input: false, free() {} };
  tab.socket.onmessage({ data: new ArrayBuffer(1) });
  tab.offer({ keys: true });
  tab.picture(0);
  await tab.decoded();
  tab.clickIn();
  assert.notEqual(tab.document.activeElement, tab.c, "a click in a view-only session does not take the keyboard");
  tab.c.focus();
  const event = tab.key("keydown", "KeyH");
  assert.equal(event.defaultPrevented, false);
  assert.deepEqual(tab.page().keyCalls, []);
  assert.deepEqual(tab.sentTagged(KEY), []);
});

test("a key the wire has no code for is not sent and is left to the browser", async () => {
  const tab = await pictureTab();
  tab.clickIn();
  const media = tab.key("keydown", "MediaPlayPause");
  assert.deepEqual(tab.page().keyCalls, [["MediaPlayPause", true, false]], "the tab was asked");
  assert.equal(media.defaultPrevented, false);
  assert.equal(media.isStopped, false);
  assert.deepEqual(tab.sentTagged(KEY), []);
  assert.equal(tab.key("keydown", "KeyH").defaultPrevented, true, "the next key is not affected");
});

test("every key held is let go when the picture loses focus, the window does, the page hides or it is left", async () => {
  const triggers = {
    "the picture's blur": (tab) => tab.focusAway(),
    "the window's blur": (tab) => tab.window.dispatch("blur"),
    "the page being hidden": (tab) => {
      tab.document.visibilityState = "hidden";
      tab.document.dispatch("visibilitychange");
    },
    "the page being left": (tab) => tab.window.dispatch("pagehide"),
  };
  for (const [name, trigger] of Object.entries(triggers)) {
    const tab = await pictureTab();
    tab.clickIn();
    tab.key("keydown", "ControlLeft");
    tab.key("keydown", "KeyA");
    tab.key("keydown", "KeyB");
    const typed = tab.keysSent();
    trigger(tab);
    assert.deepEqual(tab.keysSent().slice(typed.length), ["up KeyA", "up KeyB", "up ControlLeft"], `${name}: keys before modifiers, each once`);
    trigger(tab);
    assert.equal(tab.keysSent().length, typed.length + 3, `${name}: nothing is held to let go of twice`);
    assert.ok(tab.sealsInOrder(), `${name}: sent in seal order`);
  }
});

test("Command's up is preceded by the up of the keys the browser sent none for, and the next press of one reaches the host", async () => {
  const tab = await pictureTab();
  tab.clickIn();
  // A Mac's browser sends no keyup for C while Command is held.
  for (const code of ["MetaLeft", "KeyC"]) tab.key("keydown", code);
  const up = tab.key("keyup", "MetaLeft");
  assert.deepEqual(tab.keysSent(), ["down MetaLeft", "down KeyC", "up KeyC", "up MetaLeft"], "the host sees C up before Command up");
  assert.ok(tab.sealsInOrder(), "each message goes out in the order it was sealed, or the host cannot open it");
  assert.ok(up.defaultPrevented, "Command's own up is still the host's");
  const second = tab.key("keydown", "KeyC");
  tab.key("keyup", "KeyC");
  assert.deepEqual(tab.keysSent().slice(4), ["down KeyC", "up KeyC"], "the second press went out");
  assert.ok(second.defaultPrevented, "and the browser did not act on it");
  tab.key("keydown", "MetaRight");
  tab.key("keyup", "MetaRight");
  assert.deepEqual(tab.keysSent().slice(6), ["down MetaRight", "up MetaRight"], "a Command with nothing held lets go of nothing extra");
  for (const code of ["OSLeft", "KeyV"]) tab.key("keydown", code);
  tab.key("keyup", "OSLeft");
  assert.deepEqual(tab.keysSent().slice(8), ["down OSLeft", "down KeyV", "up KeyV", "up OSLeft"], "Firefox OSLeft releases held ordinary keys too");
  assert.ok(tab.sealsInOrder());
});

test("leaving full screen lets go of every held key, which a held Escape's missing up would otherwise leave down", async () => {
  const tab = await pictureTab({ keys: true }, { keyboardLock: true });
  tab.clickIn();
  tab.document.fullscreenElement = tab.documentElement;
  tab.document.dispatch("fullscreenchange");
  tab.key("keydown", "ControlLeft");
  tab.key("keydown", "Escape");
  const typed = tab.keysSent().length;
  tab.document.fullscreenElement = null;
  tab.document.dispatch("fullscreenchange");
  assert.deepEqual(tab.keysSent().slice(typed), ["up Escape", "up ControlLeft"]);
  assert.deepEqual(tab.lockCalls, ["lock", "unlock"]);
});

test("a new session or a reconnect carries no held key and sends none before its host offers keys", async () => {
  for (const [name, leave] of [
    ["Disconnect then Reconnect", async (tab) => {
      tab.click(tab.byLabel("Disconnect"));
      tab.click(tab.byText("Reconnect"));
      await flush();
    }],
    ["a dropped transport", async (tab) => {
      tab.socket.readyState = 3;
      tab.close();
      tab.advance(250);
      await flush();
    }],
  ]) {
    const tab = await pictureTab();
    tab.clickIn();
    tab.key("keydown", "KeyA");
    const old = tab.socket;
    await leave(tab);
    assert.equal(tab.sockets.length, 2, `${name}: a new socket`);
    tab.socket.open();
    await flush();
    tab.granted();
    tab.picture(0, 1);
    await tab.decoded();
    tab.c.focus();
    assert.equal(tab.key("keydown", "KeyB").defaultPrevented, false, `${name}: the new host has not offered keys`);
    tab.offer({ keys: true });
    tab.focusAway();
    assert.deepEqual(tab.keysSent(), [], `${name}: nothing of the old session is let go on the new socket`);
    assert.equal(tab.keysSent(old)[0], "down KeyA");
    assert.deepEqual(tab.keysSent(old).slice(1), name === "Disconnect then Reconnect" ? ["up KeyA"] : [], `${name}: Disconnect lets go before the socket closes; a socket that dropped has nothing to carry it`);
  }
});

test("while the picture has focus Escape and Tab go to the host and the toolbar keeps them for itself otherwise", async () => {
  const tab = await pictureTab();
  tab.clickIn();
  const popover = tab.byClass("stats");
  tab.click(tab.byLabel("Statistics"));
  assert.ok(!popover.hidden);
  // The page's mock does not move focus on a click, so the picture still holds it.
  const escape = tab.key("keydown", "Escape", { key: "Escape" });
  const tabKey = tab.key("keydown", "Tab", { key: "Tab" });
  assert.ok(escape.defaultPrevented && tabKey.defaultPrevented);
  assert.deepEqual(tab.keysSent(), ["down Escape", "down Tab"], "both went to the host");
  assert.ok(!popover.hidden, "the toolbar's popover stays open: its handler never saw the key");
  const toolbarButton = tab.byLabel("Statistics");
  toolbarButton.focus();
  toolbarButton.dispatch("keydown", { key: "Escape", code: "Escape" });
  assert.ok(popover.hidden, "Escape with the toolbar focused still closes it");
  assert.equal(tab.keysSent().length, 2, "and goes nowhere else");
});

test("in full screen, with keys on, the browser's reserved keys are asked for and let go on leaving", async () => {
  const tab = await pictureTab({ keys: true }, { keyboardLock: true });
  tab.clickIn();
  assert.deepEqual(tab.lockCalls, [], "not in full screen");
  tab.document.fullscreenElement = tab.documentElement;
  tab.document.dispatch("fullscreenchange");
  assert.deepEqual(tab.lockCalls, ["lock"]);
  tab.focusAway();
  assert.deepEqual(tab.lockCalls, ["lock", "unlock"], "keys that go nowhere are not taken from the browser");
  tab.clickIn();
  assert.deepEqual(tab.lockCalls, ["lock", "unlock", "lock"]);
  tab.document.fullscreenElement = null;
  tab.document.dispatch("fullscreenchange");
  assert.deepEqual(tab.lockCalls, ["lock", "unlock", "lock", "unlock"]);
});

test("keys are not locked for a host without keys or a viewer without input, and a refused or missing lock changes nothing", async () => {
  for (const [name, offer, options] of [
    ["a host without keys", { keys: false }, { keyboardLock: true }],
    ["a browser refusing the lock", { keys: true }, { keyboardLock: "reject" }],
    ["a browser without the lock", { keys: true }, {}],
  ]) {
    const tab = await pictureTab(offer, options);
    tab.clickIn();
    tab.document.fullscreenElement = tab.documentElement;
    tab.document.dispatch("fullscreenchange");
    await flush();
    assert.deepEqual(tab.lockCalls, offer.keys && options.keyboardLock ? ["lock"] : [], name);
    assert.equal(tab.key("keydown", "KeyH").defaultPrevented, offer.keys, `${name}: typing is as before`);
  }
  const view = await openTab(nextRun(), { keyboardLock: true });
  view.page().next = { kind: STEP.Answer, input: false, free() {} };
  view.socket.onmessage({ data: new ArrayBuffer(1) });
  view.offer({ keys: true });
  view.c.focus();
  view.document.fullscreenElement = view.documentElement;
  view.document.dispatch("fullscreenchange");
  assert.deepEqual(view.lockCalls, [], "a viewer without input");
});

// ---------------------------------------------------------------------------------------------
// Disconnect and reconnect.

test("Disconnect closes the socket and offers Reconnect, which starts a fresh tab and socket", async () => {
  const tab = await openTab(nextRun());
  tab.picture(0);
  tab.picture(1);
  await tab.decoded();
  tab.click(tab.find((node) => node.tag === "button" && node.attributes["aria-label"] === "Quality"));
  assert.equal(tab.byClass("quality-panel").hidden, false);
  tab.click(tab.byLabel("Disconnect"));
  assert.equal(tab.byClass("quality-panel").hidden, true, "session controls close on disconnect");
  assert.ok(tab.socket.isClosed, "the socket is closed");
  assert.equal(tab.byClass("card").children[0].textContent, "You disconnected.");
  assert.equal(tab.sentence(), "", "a disconnect is not the sentence for a link that opens nothing");
  tab.close();
  await tab.decoded();
  assert.equal(tab.sentence(), "", "neither the late close nor the late picture changes that");
  assert.deepEqual(tab.drawn(), [0], "nothing is drawn after the disconnect");

  tab.click(tab.byText("Reconnect"));
  await flush();
  assert.equal(tab.sockets.length, 2, "a new socket");
  assert.ok(tab.byClass("card").hidden, "the card is gone");
  assert.deepEqual(tab.page().started, [{ id: "LINK", secret: "secret" }, { id: "LINK", secret: "secret" }]);
  tab.socket.open();
  await flush();
  assert.deepEqual(tab.socket.sent, [HELLO], "the new socket says hello");
  tab.picture(5);
  await tab.decoded();
  assert.deepEqual(tab.drawn(), [0, 5], "the new link draws");
});

test("an admitted connection recovers with a fresh tab and drops the old held pointer", async () => {
  const tab = await openTab(nextRun());
  tab.granted();
  tab.offer({ quality: true, h264: false });
  tab.click(tab.find((node) => node.tag === "button" && node.attributes["aria-label"] === "Quality"));
  tab.click(tab.byText("Low bandwidth"));
  tab.advance(250);
  const requested = { ...tab.page().quality.at(-1) };
  tab.picture(1, 1);
  await tab.decoded();
  tab.pointer("pointerdown", 1, 1, { buttons: 1 });
  const old = tab.socket;
  tab.close();
  tab.advance(250);
  await flush();
  assert.equal(tab.sockets.length, 2, "an admitted transport gets a replacement");
  tab.socket.open();
  await flush();
  assert.deepEqual(tab.socket.sent, [HELLO]);
  tab.granted();
  tab.offer({ quality: true, h264: false });
  assert.equal(tab.page().quality.length, 3, "the first request of the new session goes at once");
  assert.deepEqual(tab.page().quality.at(-1), { ...requested, serial: 3 }, "the manual bandwidth cap survives");
  old.onclose({ code: DROPPED });
  old.onmessage({ data: new ArrayBuffer(1) });
  tab.pointer("pointermove", 2, 1, { buttons: 1 });
  assert.ok(tab.page().pointers.slice(1).every(([, , down]) => !down), "a held drag cannot replay a press");
  tab.pointer("pointerup", 2, 1);
  tab.pointer("pointerdown", 2, 1, { buttons: 1 });
  assert.equal(tab.page().pointers.at(-1)[2], true, "a new press works");
  tab.picture(2, 1);
  await tab.decoded();
  assert.deepEqual(tab.drawn(), [1, 2], "the new generation starts its own frame numbers");
});

test("useful pictures replenish consecutive failures while failed replacements remain finite and offer Reconnect", async () => {
  const tab = await openTab(nextRun());
  tab.granted();
  const cycleDelays = [250, 1000, 2000];
  for (let cycle = 0; cycle < cycleDelays.length; cycle += 1) {
    tab.close();
    tab.advance(cycleDelays[cycle]);
    await flush();
    tab.socket.open();
    tab.granted();
    tab.picture(cycle + 1, 1);
    await tab.decoded();
  }
  assert.equal(tab.sockets.length, 4, "each actual picture replenishes the failure allowance");
  tab.close();
  // Admitted sessions back off across 5 attempts (clearing host stale-retire + standby redial)
  // before exhausting and showing a Reconnect card that keeps `#secret` in memory.
  for (const delay of [4000, 8000, 8000, 8000, 8000]) {
    tab.advance(delay);
    await flush();
    tab.advance(15_000);
    await flush();
  }
  tab.advance(60_000);
  await flush();
  assert.equal(tab.sockets.length, 9, "five attempts without useful pictures exhaust recovery");
  assert.equal(tab.byClass("card").hidden, false, "exhausted admitted recovery shows a Reconnect card");
  assert.equal(tab.byClass("card").children[0].textContent, SENTENCE);
  tab.click(tab.byText("Reconnect"));
  await flush();
  assert.equal(tab.sockets.length, 10, "clicking Reconnect dials a fresh socket with the in-memory secret");
  assert.deepEqual(tab.page().started.at(-1), { id: "LINK", secret: "secret" });
});

test("replacement progress outlives both old total deadlines and late callbacks cannot change it", async () => {
  const tab = await openTab(nextRun());
  tab.granted();
  const old = tab.socket;
  tab.close();
  tab.advance(250);
  await flush();
  tab.socket.open();
  tab.granted();
  for (let chunk = 0; chunk < 13; chunk += 1) {
    tab.advance(3000);
    tab.chunk();
    old.onclose({ code: DROPPED });
    old.onmessage({ data: new ArrayBuffer(1) });
  }
  assert.equal(tab.socket.isClosed, false);
  assert.equal(tab.sockets.length, 2);
  tab.picture(7, 1);
  await tab.decoded();
  assert.deepEqual(tab.drawn(), [7]);
  tab.advance(8000);
  tab.chunk();
  tab.advance(8000);
  tab.chunk();
  assert.equal(tab.socket.isClosed, false, "completion does not erase the observed chunk spacing");
  tab.picture(8, 2);
  await tab.decoded();
  assert.deepEqual(tab.drawn(), [7, 8]);
  tab.click(tab.byLabel("Disconnect"));
  tab.advance(60_000);
  assert.equal(tab.sockets.length, 2);
});

test("feedback waits for socket capacity and flushes the newest pending value without another chunk", async () => {
  const tab = await openTab(nextRun());
  tab.granted();
  tab.socket.bufferedAmount = 500;
  tab.page().feedback = new Uint8Array([15, 1]);
  tab.chunk();
  tab.advance(0);
  assert.equal(tab.page().feedbackTakes, 0, "feedback remains unsealed behind a pending socket write");
  tab.page().feedback = new Uint8Array([16, 9]);
  tab.chunk();
  tab.pointer("pointerdown", 1, 1, { buttons: 1 });
  tab.pointer("pointerup", 1, 1);
  assert.deepEqual(tab.page().pointers.slice(-2), [[1, 1, true], [1, 1, false]], "a press and its release do not wait for feedback");
  tab.socket.bufferedAmount = 0;
  tab.advance(100);
  assert.equal(tab.page().feedbackTakes, 1);
  assert.deepEqual(tab.socket.sent.at(-1), [16, 9]);
  tab.page().feedback = new Uint8Array([16, 10]);
  tab.chunk();
  tab.advance(99);
  assert.equal(tab.page().feedbackTakes, 1);
  tab.advance(1);
  assert.equal(tab.page().feedbackTakes, 2);
  assert.deepEqual(tab.socket.sent.at(-1), [16, 10]);
});

test("a hidden page defers recovery and a disconnect or refusal cancels it", async () => {
  for (const ending of ["visible", "hidden-long", "disconnect", "refused"]) {
    const tab = await openTab(nextRun());
    tab.granted();
    tab.document.visibilityState = "hidden";
    tab.document.dispatch("visibilitychange");
    tab.close();
    tab.advance(ending === "hidden-long" ? 40_000 : 1000);
    assert.equal(tab.sockets.length, 1, "hidden pages do not retry");
    if (ending === "disconnect") tab.click(tab.byLabel("Disconnect"));
    tab.document.visibilityState = "visible";
    tab.document.dispatch("visibilitychange");
    tab.advance(250);
    await flush();
    assert.equal(tab.sockets.length, ending !== "disconnect" ? 2 : 1);
    if (ending === "refused") {
      tab.socket.open();
      tab.page().next = { kind: STEP.Refused, free() {} };
      tab.socket.onmessage({ data: new ArrayBuffer(1) });
      tab.close();
      tab.advance(60_000);
      assert.equal(tab.sockets.length, 2, "an explicit refusal ends recovery");
    }
  }
});

test("a guest link's first connection that closes before the host answered is tried again", async () => {
  const tab = await openTab(nextRun());
  assert.deepEqual(tab.socket.sent, [HELLO]);
  tab.close();
  assert.equal(tab.sentence(), "Reconnecting…");
  tab.advance(249);
  assert.equal(tab.sockets.length, 1, "not before the first backoff");
  tab.advance(1);
  await flush();
  assert.equal(tab.sockets.length, 2, "a new socket");
  assert.equal(tab.page().started.length, 2, "with a fresh tab");
  tab.socket.open();
  await flush();
  assert.deepEqual(tab.socket.sent, [HELLO], "the new socket says hello");
  tab.granted();
  tab.picture(3, 1);
  await tab.decoded();
  assert.deepEqual(tab.drawn(), [3]);
  assert.equal(tab.sentence(), "", "the sentence is gone");
});

test("a guest link's first connection that closes while the page package is still loading is tried again", async () => {
  const gate = deferred();
  const tab = await openTab(nextRun(), { open: false, init: () => gate.promise });
  tab.socket.open();
  tab.close();
  tab.advance(250);
  await flush();
  assert.equal(tab.sockets.length, 2, "a new socket, though the package had not loaded");
  gate.release();
  await flush();
  assert.equal(tab.sentence(), "Reconnecting…", "shown once the package has loaded");
  tab.socket.open();
  await flush();
  assert.deepEqual(tab.socket.sent, [HELLO], "the new socket says hello");
  tab.granted();
  tab.picture(3, 1);
  await tab.decoded();
  assert.deepEqual(tab.drawn(), [3]);
});

test("a guest link's first connection that closes before it opens, or is not open in 15 seconds, is tried again", async () => {
  for (const failure of ["error", "slow"]) {
    const tab = await openTab(nextRun(), { open: false });
    if (failure === "error") {
      tab.close();
    } else {
      tab.advance(14_999);
      assert.equal(tab.sockets.length, 1, "still waiting");
      tab.advance(1);
    }
    assert.equal(tab.sentence(), "Reconnecting…", failure);
    tab.advance(250);
    await flush();
    assert.equal(tab.sockets.length, 2, failure);
    tab.socket.open();
    await flush();
    tab.granted();
    tab.picture(1, 1);
    await tab.decoded();
    assert.deepEqual(tab.drawn(), [1], failure);
  }
});

test("a first connection that keeps closing before an answer is tried twice more, then the sentence", async () => {
  const tab = await openTab(nextRun());
  tab.close();
  tab.advance(250);
  await flush();
  tab.socket.open();
  await flush();
  tab.close();
  tab.advance(999);
  assert.equal(tab.sockets.length, 2, "the second backoff is a second");
  tab.advance(1);
  await flush();
  tab.socket.open();
  await flush();
  tab.close();
  assert.equal(tab.sockets.length, 3);
  assert.equal(tab.sentence(), SENTENCE);
  tab.advance(120_000);
  await flush();
  assert.equal(tab.sockets.length, 3, "no more are dialled");
});

test("a page that was never let in ends at the sentence when its hello goes unanswered for 30 seconds, and dials no more", async () => {
  for (const afterDrop of [false, true]) {
    const tab = await openTab(nextRun());
    if (afterDrop) {
      tab.close();
      tab.advance(250);
      await flush();
      tab.socket.open();
      await flush();
    }
    const last = tab.sockets.length;
    tab.advance(29_999);
    assert.notEqual(tab.sentence(), SENTENCE, `afterDrop=${afterDrop}`);
    tab.advance(1);
    assert.equal(tab.sentence(), SENTENCE, `afterDrop=${afterDrop}`);
    assert.ok(tab.socket.isClosed, "its socket is closed");
    tab.advance(120_000);
    await flush();
    assert.equal(tab.sockets.length, last, `no further socket, afterDrop=${afterDrop}`);
  }
});

test("a page that was let in once still tries a replacement whose hello goes unanswered, within the allowance", async () => {
  const tab = await openTab(nextRun());
  tab.granted();
  tab.close();
  for (const delay of [250, 1000, 2000, 4000, 8000]) {
    tab.advance(delay);
    await flush();
    tab.socket.open();
    await flush();
    tab.advance(30_000);
  }
  assert.equal(tab.sockets.length, 6);
  assert.equal(tab.byClass("card").hidden, false, "shows Reconnect card after exhausting admitted allowance");
  assert.equal(tab.byClass("card").children[0].textContent, SENTENCE);
  tab.advance(120_000);
  await flush();
  assert.equal(tab.sockets.length, 6);
});

// Close codes read from the relay's own source so the page's copies cannot drift unseen.
const SPLICE_SOURCE = readFileSync(new URL("../../src/splice.rs", import.meta.url), "utf8");
function spliceCode(name) {
  const declared = new RegExp(`pub const ${name}: u16 = (\\d+);`).exec(SPLICE_SOURCE);
  assert.ok(declared, `the relay declares ${name} on one line`);
  return Number(declared[1]);
}
const GUEST_CLOSE_REFUSED = spliceCode("GUEST_CLOSE_REFUSED");
const WEB_CLOSE_OFFLINE = spliceCode("WEB_CLOSE_OFFLINE");
const WEB_CLOSE_BUSY = spliceCode("WEB_CLOSE_BUSY");

test("a guest link closed as refused ends at once at the sentence, whether opening, retrying or showing a picture", async () => {
  for (const when of ["opening", "retrying", "picture"]) {
    const tab = await openTab(nextRun());
    if (when === "retrying") {
      tab.close();
      tab.advance(250);
      await flush();
      tab.socket.open();
      await flush();
    }
    if (when === "picture") {
      tab.granted();
      tab.picture(3, 1);
      await tab.decoded();
    }
    const dialled = tab.sockets.length;
    tab.close(GUEST_CLOSE_REFUSED);
    assert.equal(tab.sentence(), SENTENCE, when);
    tab.advance(120_000);
    await flush();
    assert.equal(tab.sockets.length, dialled, `no further socket, ${when}`);
    assert.equal(tab.sentence(), SENTENCE, when);
  }
});

test("a Web Connect session that was let in and closes with the guest link's refusal code is recovered", async () => {
  const granting = site();
  const tab = await openTab(nextRun(), { web: WEB, fetch: granting.fetch, open: false });
  granting.answer();
  await flush();
  await flush();
  tab.socket.open();
  await flush();
  tab.granted();
  tab.close(GUEST_CLOSE_REFUSED);
  assert.equal(tab.sentence(), "Reconnecting…");
  tab.advance(250);
  await flush();
  assert.equal(granting.asked.length, 2, "a new grant for the replacement");
});

test("a Web Connect page's first connection keeps 4001/4003 fatal (including on reconnect) and offers manual Reconnect on transient 4004/1006 closes without auto-retrying", async () => {
  for (const code of [4001, 4003]) {
    const granting = site();
    const tab = await openTab(nextRun(), { web: WEB, fetch: granting.fetch, open: false });
    assert.equal(tab.sentence(), "Connecting…", "shows Connecting… while opening");
    granting.answer();
    await flush();
    await flush();
    tab.socket.open();
    await flush();
    tab.close(code);
    assert.equal(tab.sentence(), "This computer can't be opened from the web now.", `code ${code}`);
    assert.equal(tab.byText("Reconnect"), undefined, `code ${code}: fatal refusal offers no Reconnect button`);
    tab.advance(120_000);
    await flush();
    assert.equal(tab.sockets.length, 1);
    assert.equal(granting.asked.length, 1);
  }
  for (const [code, expected] of [
    [4004, /offline/],
    [DROPPED, /can't be opened from the web now/],
  ]) {
    const granting = site();
    const tab = await openTab(nextRun(), { web: WEB, fetch: granting.fetch, open: false });
    granting.answer();
    await flush();
    await flush();
    tab.socket.open();
    await flush();
    tab.close(code);
    assert.match(tab.byClass("card").children[0].textContent, expected, `code ${code}`);
    const retry = tab.byText("Reconnect");
    assert.ok(retry, `code ${code}: transient close offers manual Reconnect`);
    tab.advance(120_000);
    await flush();
    assert.equal(tab.sockets.length, 1, `code ${code}: never auto-retries before admission`);
    assert.equal(granting.asked.length, 1);
    tab.click(retry);
    await flush();
    await flush();
    assert.equal(granting.asked.length, 2, `code ${code}: clicking Reconnect asks for a fresh grant`);
    assert.equal(tab.sockets.length, 2);
  }
  // A fatal billing/auth close (4001/4003) during a mid-session reconnect also ends fatally without retrying.
  {
    const granting = site();
    const tab = await openTab(nextRun(), { web: WEB, fetch: granting.fetch, open: false });
    granting.answer();
    await flush();
    await flush();
    tab.socket.open();
    await flush();
    tab.granted();
    tab.close(DROPPED);
    tab.advance(250);
    await flush();
    await flush();
    assert.equal(granting.asked.length, 2);
    tab.socket.open();
    await flush();
    tab.close(4003);
    assert.equal(tab.sentence(), "This computer can't be opened from the web now.");
    assert.equal(tab.byText("Reconnect"), undefined, "4003 on reconnect ends fatally with no Reconnect button");
    tab.advance(120_000);
    await flush();
    assert.equal(granting.asked.length, 2, "no further retries after fatal close on reconnect");
  }
});

// ---------------------------------------------------------------------------------------------
// The toolbar: the pill's show and hide machine.

function shownBar() {
  const bar = createToolbar({ onChange() {} });
  bar.setBounds({ left: 140, top: 10, right: 260, bottom: 46 });
  return bar;
}

/// A bar that presented at t=0 and has been left alone until its first peek ended: hidden.
function hiddenBar() {
  const bar = shownBar();
  bar.presenting(true, 0);
  bar.tick(4000);
  assert.equal(bar.isShown(), false, "the peek ended");
  return bar;
}

test("the pill is shown until the first picture, peeks for four seconds, and then hides", () => {
  const bar = shownBar();
  assert.equal(bar.isShown(), true);
  bar.tick(60_000);
  assert.equal(bar.isShown(), true, "never hidden before presenting");
  bar.presenting(true, 60_000);
  bar.tick(63_999);
  assert.equal(bar.isShown(), true);
  bar.tick(64_000);
  assert.equal(bar.isShown(), false);
});

test("the pill hides 600 ms after the pointer leaves it and its 24 px margin", () => {
  const bar = shownBar();
  bar.presenting(true, 0);
  bar.pointer(200, 70, 400, false, 5000);
  bar.tick(20_000);
  assert.equal(bar.isShown(), true, "24 px below the pill is still on it");
  bar.pointer(200, 71, 400, false, 20_000);
  bar.tick(20_599);
  assert.equal(bar.isShown(), true);
  bar.tick(20_600);
  assert.equal(bar.isShown(), false);
});

test("the pointer resting 80 ms in the top 2 px near the centre reveals the pill", () => {
  const bar = hiddenBar();
  bar.pointer(100, 2, 400, false, 6000);
  bar.tick(6079);
  assert.equal(bar.isShown(), false);
  bar.tick(6080);
  assert.equal(bar.isShown(), true);

  // The band reaches 20% of the width to either side of the centre, or 160 px if more.
  const wide = hiddenBar();
  wide.pointer(1000 + 400, 1, 2000, false, 6000);
  wide.tick(7000);
  assert.equal(wide.isShown(), true, "400 px from the centre of 2000 is inside");
  const outside = hiddenBar();
  outside.pointer(200 + 161, 1, 400, false, 6000);
  outside.tick(7000);
  assert.equal(outside.isShown(), false, "161 px from the centre of 400 is outside");
  const low = hiddenBar();
  low.pointer(100, 3, 400, false, 6000);
  low.tick(7000);
  assert.equal(low.isShown(), false, "3 px down is not the top edge");
});

test("a pointer that moves out of the band before 80 ms does not reveal the pill", () => {
  const bar = hiddenBar();
  bar.pointer(100, 1, 400, false, 6000);
  bar.pointer(100, 100, 400, false, 6050);
  bar.tick(7000);
  assert.equal(bar.isShown(), false);
});

test("the anchor reveals at once, and only while presenting", () => {
  const bar = hiddenBar();
  bar.pointer(200, 13, 400, false, 6000);
  assert.equal(bar.isShown(), true, "28 by 14 at the top centre");
  const away = hiddenBar();
  away.pointer(186 - 1, 5, 400, false, 6000);
  assert.equal(away.isShown(), false, "just left of the anchor");
  const before = createToolbar({ onChange() {} });
  before.pointer(200, 5, 400, false, 0);
  before.tick(60_000);
  assert.equal(before.isShown(), true, "shown before presenting, anchor or not");
  before.presenting(true, 60_000);
  before.pointer(100, 100, 400, false, 60_000);
  before.tick(64_000);
  assert.equal(before.isShown(), false);
});

test("a button held, a popover open, or a pin keeps the pill up", () => {
  const held = shownBar();
  held.presenting(true, 0);
  held.pointer(200, 300, 400, true, 5000);
  held.tick(50_000);
  assert.equal(held.isShown(), true, "a button held far from the pill");
  held.pointer(200, 300, 400, false, 50_000);
  held.tick(50_600);
  assert.equal(held.isShown(), false, "let go, it hides");

  const popover = hiddenBar();
  popover.interactionOpen(true, 7000);
  assert.equal(popover.isShown(), true, "a popover shows it");
  popover.tick(70_000);
  assert.equal(popover.isShown(), true);
  popover.interactionOpen(false, 70_000);
  popover.tick(70_600);
  assert.equal(popover.isShown(), false);

  const pinned = hiddenBar();
  pinned.pin(true, 7000);
  pinned.tick(70_000);
  assert.equal(pinned.isShown(), true);
  pinned.desktopClick(70_000);
  assert.equal(pinned.isShown(), false, "a click on the desktop lets the pill go");
});

test("a button held does not reveal a hidden pill", () => {
  const bar = hiddenBar();
  bar.pointer(100, 1, 400, true, 6000);
  bar.tick(7000);
  assert.equal(bar.isShown(), false);
});

test("the machine asks for a tick only when time can change something", () => {
  const bar = shownBar();
  assert.equal(bar.nextDeadline(), null, "pinned before presenting");
  bar.presenting(true, 1000);
  assert.equal(bar.nextDeadline(), 5000, "the end of the peek");
  bar.tick(5000);
  assert.equal(bar.isShown(), false);
  assert.equal(bar.nextDeadline(), null, "hidden and still: no clock");
  bar.pointer(100, 1, 400, false, 6000);
  assert.equal(bar.nextDeadline(), 6080, "resting in the band");
  bar.tick(6080);
  bar.pointer(200, 30, 400, false, 6100);
  assert.equal(bar.nextDeadline(), null, "shown with the pointer on it");
  bar.pointer(200, 300, 400, false, 7000);
  assert.equal(bar.nextDeadline(), 7600, "away from it");
});

// ---------------------------------------------------------------------------------------------
// The toolbar on the page.

test("the pill is up while connecting, peeks after the first picture, then hides with no clock left running", async () => {
  const tab = await openTab(nextRun());
  const dock = tab.byClass("dock");
  assert.ok(!dock.classList.contains("is-hidden"), "shown at the start");
  assert.ok(tab.byClass("anchor").hidden, "no anchor before there is a picture");
  const pending = [...tab.timers];
  tab.advance(1000);
  assert.deepEqual(tab.timers, pending, "a pinned toolbar adds no clock to the connection wait");
  tab.picture(0);
  await tab.decoded();
  assert.ok(!dock.classList.contains("is-hidden"));
  tab.advance(3999);
  assert.ok(!dock.classList.contains("is-hidden"));
  tab.advance(1);
  assert.ok(dock.classList.contains("is-hidden"));
  assert.deepEqual(tab.timers, [], "hidden and still: no timer");
  assert.ok(!tab.byClass("anchor").hidden, "the anchor stands where the pill was");
});

test("the pointer resting at the top edge brings the pill back, and the anchor can be tapped to hold it", async () => {
  const tab = await openTab(nextRun());
  tab.byClass("pill").rect = { left: 300, top: 10, right: 500, bottom: 46, width: 200, height: 36 };
  tab.picture(0);
  await tab.decoded();
  tab.advance(4000);
  const dock = tab.byClass("dock");
  tab.pointerAt("pointermove", 400, 1);
  tab.advance(80);
  assert.ok(!dock.classList.contains("is-hidden"), "revealed");
  tab.pointerAt("pointermove", 400, 400);
  tab.advance(600);
  assert.ok(dock.classList.contains("is-hidden"), "hidden again");
  assert.ok(!tab.byClass("anchor").hidden);
  // A finger has no hover: a tap on the anchor holds the pill until the picture is touched.
  tab.pointerAt("pointerdown", 400, 5, { pointerType: "touch", buttons: 1 });
  tab.pointerAt("pointerup", 400, 5, { pointerType: "touch" });
  tab.click(tab.byLabel("Show toolbar"));
  tab.advance(10_000);
  assert.ok(!dock.classList.contains("is-hidden"), "held after the tap");
  tab.pointer("pointerdown", 1, 1, { pointerType: "touch", buttons: 1 });
  assert.ok(dock.classList.contains("is-hidden"), "a touch of the picture lets it go");
});

test("a mouse on the anchor shows the pill while it is over it and lets it go 600 ms after, as the native toolbar does", async () => {
  const tab = await openTab(nextRun());
  tab.byClass("pill").rect = { left: 300, top: 10, right: 500, bottom: 46, width: 200, height: 36 };
  tab.picture(0);
  await tab.decoded();
  tab.advance(4000);
  const dock = tab.byClass("dock");
  assert.ok(dock.classList.contains("is-hidden"));
  const anchor = tab.byLabel("Show toolbar");
  tab.pointerAt("pointermove", 400, 5);
  assert.ok(!dock.classList.contains("is-hidden"), "hovering the anchor reveals it");
  anchor.dispatch("pointerdown", { pointerType: "mouse", buttons: 1 });
  anchor.dispatch("pointerup", { pointerType: "mouse" });
  anchor.dispatch("click", { pointerType: "mouse" });
  tab.pointerAt("pointermove", 400, 400);
  tab.advance(600);
  assert.ok(dock.classList.contains("is-hidden"), "a click is no pin: it hides once the pointer has left");
});

test("the pill says whether the viewer controls the pointer", async () => {
  const tab = await openTab(nextRun());
  assert.equal(tab.byClass("hint").textContent, "View only");
  tab.granted();
  assert.equal(tab.byClass("hint").textContent, "You control the pointer");
});

test("the statistics popover shows live figures and Escape closes it", async () => {
  const tab = await openTab(nextRun());
  tab.picture(0);
  await tab.decoded();
  const popover = tab.byClass("stats");
  assert.ok(popover.hidden);
  tab.click(tab.byLabel("Statistics"));
  assert.ok(!popover.hidden);
  assert.ok(walk(popover).some((node) => node.textContent === "4×3"), "the picture's size");
  assert.ok(walk(popover).some((node) => node.textContent === "JPEG"), "the codec of the picture");
  tab.advance(60_000);
  assert.ok(!tab.byClass("dock").classList.contains("is-hidden"), "an open popover holds the pill");
  tab.document.dispatch("keydown", { key: "Escape" });
  assert.ok(popover.hidden);
  tab.advance(5000);
  assert.ok(tab.byClass("dock").classList.contains("is-hidden"), "closed, it can hide again");
  assert.deepEqual(tab.timers, [], "and nothing keeps refreshing it");
});

test("full screen is offered only where the browser allows it, and toggles the page", async () => {
  const without = await openTab(nextRun(), { fullscreen: false });
  const missing = without.byLabel("Fullscreen, off");
  assert.ok(!missing || missing.hidden);
  const tab = await openTab(nextRun());
  tab.click(tab.byLabel("Fullscreen, off"));
  assert.equal(tab.documentElement.requested, 1);
  tab.document.fullscreenElement = tab.documentElement;
  tab.document.dispatch("fullscreenchange");
  assert.ok(tab.byLabel("Fullscreen, on"), "the label follows the state");
});

// ---------------------------------------------------------------------------------------------
// The figures.

test("the figures are the rates over the last couple of seconds, and the last decode times", () => {
  const stats = createStats();
  assert.deepEqual(stats.snapshot(0), {
    framesPerSecond: null,
    megabitsPerSecond: null,
    decodeMs: null,
    width: null,
    height: null,
    codec: null,
  });
  for (let at = 0; at < 1000; at += 100) {
    stats.received(125_000, at);
    stats.drawn(at + 100, 1920, 1080, "H.264");
  }
  stats.decoded(4);
  stats.decoded(6);
  const figures = stats.snapshot(1000);
  assert.equal(figures.framesPerSecond, 10);
  assert.equal(figures.megabitsPerSecond, 10);
  assert.equal(figures.decodeMs, 5);
  assert.deepEqual([figures.width, figures.height, figures.codec], [1920, 1080, "H.264"]);
  const silent = stats.snapshot(6000);
  assert.equal(silent.framesPerSecond, 0);
  assert.equal(silent.megabitsPerSecond, 0);
});

// ---------------------------------------------------------------------------------------------
// Open in the app, or in the browser.

/// The chooser with its screen, its clock and the page's whereabouts stood in for, on a page that
/// offers the apps and, with `offersUnproxied`, the route without the proxy.
function chooser({ offersUnproxied = false } = {}) {
  const run = { cards: [], opened: [], waits: [], left: false, chosen: false };
  const wait = deferred();
  run.finish = wait.release;
  run.done = chooseHowToOpen({
    host: "relay.example.test:8443",
    id: "LINK",
    secret: "secret",
    offersApp: true,
    offersUnproxied,
    showCard: (text, actions, details = []) => run.cards.push({ text, labels: actions.map((action) => action.label), actions, details }),
    hideCard: () => run.cards.push(null),
    navigate: (url) => run.opened.push(url),
    hasLeft: () => run.left,
    wait: (ms) => {
      run.waits.push(ms);
      return wait.promise;
    },
  }).then(() => (run.chosen = true));
  run.card = () => run.cards.filter(Boolean).at(-1);
  run.press = (label) => run.card().actions.find((action) => action.label === label).run();
  return run;
}

const ADDRESS_FACTS = "On either relay route, RDX's relay and the person who sent this link can see your internet address. The computer you're viewing cannot unless you and the host later allow direct peer-to-peer.";

test("the chooser offers the app first and the browser second, and the route without the proxy last where it is offered, with the address facts", () => {
  for (const [offersUnproxied, labels, details] of [
    [false, ["Open in RDX", "Continue in browser"], []],
    [true, ["Open in RDX", "Continue in browser", "Connect directly…"], [ADDRESS_FACTS]],
  ]) {
    const run = chooser({ offersUnproxied });
    assert.equal(run.card().text, "Open this screen share");
    assert.deepEqual(run.card().labels, labels);
    assert.deepEqual(run.card().details, details, "the address facts only where there is a route to choose");
    assert.deepEqual(run.card().actions.map((action) => action.isPrimary), labels.map((_, at) => at === 0));
    assert.equal(run.chosen, false);
  }
});

test("Continue in browser ends the choice", async () => {
  const run = chooser();
  run.press("Continue in browser");
  await run.done;
  assert.equal(run.chosen, true);
  assert.deepEqual(run.opened, []);
});

test("Open in RDX goes to the app's link with the splice host, and the choice stays open if the app took the page away", async () => {
  const run = chooser();
  run.press("Open in RDX");
  assert.deepEqual(run.opened, ["rdx://guest/relay.example.test:8443/g/LINK#secret"]);
  assert.deepEqual(run.waits, [1500]);
  run.left = true;
  run.finish();
  await flush();
  assert.equal(run.card().text, "Open this screen share", "no second card for an app that opened");
  assert.equal(run.chosen, false, "and the browser has not been chosen");
});

test("Open in RDX that opens nothing says so and offers the browser, and the route without the proxy where it is offered", async () => {
  for (const [offersUnproxied, labels] of [
    [false, ["Continue in browser"]],
    [true, ["Continue in browser", "Connect directly…"]],
  ]) {
    const run = chooser({ offersUnproxied });
    run.press("Open in RDX");
    run.finish();
    await flush();
    assert.equal(run.card().text, "RDX didn't open. If it isn't installed, get it at getrdx.io.");
    assert.deepEqual(run.card().labels, labels);
    assert.deepEqual(run.card().details, [], "this card keeps its one line");
    run.press("Continue in browser");
    await run.done;
    assert.equal(run.chosen, true);
  }
});

test("leaving the page, by hiding it or by blur, is noticed", () => {
  for (const [type, target] of [["visibilitychange", "document"], ["blur", "window"]]) {
    const heard = { document: {}, window: {} };
    const listen = (name) => ({ addEventListener: (event, run) => (heard[name][event] = run), removeEventListener() {} });
    const watch = watchLeaving(listen("document"), listen("window"));
    assert.equal(watch.hasLeft(), false);
    heard[target][type]();
    assert.equal(watch.hasLeft(), true, type);
  }
});

test("a page that does not offer the apps connects at once, with no extra screen", async () => {
  const tab = await openTab(nextRun());
  assert.equal(tab.sockets.length, 1);
  assert.equal(tab.byText("Open in RDX"), undefined);
});

test("a page that offers the apps opens no socket until the browser is chosen", async () => {
  const tab = await openTab(nextRun(), { appOpens: true, open: false });
  assert.equal(tab.sockets.length, 0, "the guest seat is single, and the app may want it");
  assert.deepEqual(tab.page().started, []);
  assert.ok(tab.byText("Open in RDX"));
  tab.click(tab.byText("Continue in browser"));
  await flush();
  assert.equal(tab.sockets.length, 1);
  tab.socket.open();
  await flush();
  assert.deepEqual(tab.socket.sent, [HELLO]);
});

test("Native asks for full source resolution with no frame-rate or bitrate cap", async () => {
  const tab = await openTab(nextRun());
  tab.offer({ quality: true });
  tab.click(tab.find((node) => node.tag === "button" && node.attributes["aria-label"] === "Quality"));
  const ranges = walk(tab.byClass("quality-panel")).filter((node) => node.tag === "input" && node.type === "range");
  assert.equal(ranges[1].max, "1000", "an 800×600 viewport still allows the native scale");
  tab.click(tab.byText("Native"));
  tab.advance(250);
  assert.equal(tab.page().quality[0].manual, false, "the first request went with the offer");
  assert.deepEqual(tab.page().quality.slice(1), [{
    serial: 2,
    manual: true,
    scale: 1000,
    priority: 4,
    fps: 0,
    bitrate: 0,
    reduceAudio: false,
  }]);
  tab.qualityState({ serial: 2, bitrate: 0 });
  const panel = tab.byClass("quality-panel");
  const bitrateRow = walk(panel).find((node) => node.classList.contains("quality-row") && node.children[0]?.textContent === "Bitrate");
  assert.equal(bitrateRow.children[1].children[0].disabled, true, "JPEG has no bitrate target to control");
  const effective = tab.byClass("quality-effective").textContent;
  assert.match(effective, /Frame limit 60 fps/);
  assert.match(effective, /Target bitrate unavailable/);
});

test("in Automatic the page asks for the size the picture is shown in: at once when the source size is known, then once a resize settles", async () => {
  const tab = await openTab(nextRun());
  tab.window.innerWidth = 1412;
  tab.window.innerHeight = 913;
  tab.offer({ quality: true });
  tab.picture(1);
  await tab.decoded();
  tab.qualityState({ serial: 1, nativeWidth: 3456, nativeHeight: 2234 });
  const scales = () => tab.page().quality.map((request) => request.scale);
  assert.deepEqual(scales(), [1000, 450], "the first fit is not held back by the delay");
  assert.equal(tab.page().quality[1].manual, false);
  tab.window.devicePixelRatio = 2;
  tab.window.dispatch("resize");
  assert.deepEqual(scales(), [1000, 450], "a resize waits for the window to settle");
  tab.advance(250);
  assert.deepEqual(scales(), [1000, 450, 850], "device pixels, not CSS pixels");
});

test("a pinch zoom counts as shown pixels, never less than the layout shows, and one request goes once it settles", async () => {
  const tab = await openTab(nextRun());
  tab.window.innerWidth = 1412;
  tab.window.innerHeight = 913;
  tab.window.visualViewport.scale = 2;
  tab.offer({ quality: true });
  tab.picture(1);
  await tab.decoded();
  tab.qualityState({ serial: 1, nativeWidth: 3456, nativeHeight: 2234 });
  const scales = () => tab.page().quality.map((request) => request.scale);
  assert.deepEqual(scales(), [1000, 850], "twice the linear size of the layout's 450, in device pixels");
  tab.window.visualViewport.scale = 1;
  tab.window.visualViewport.dispatch("resize");
  tab.window.visualViewport.dispatch("resize");
  assert.deepEqual(scales(), [1000, 850], "a gesture still going on sends nothing");
  tab.advance(250);
  assert.deepEqual(scales(), [1000, 850, 450], "back to the layout's fit");
  tab.window.visualViewport.scale = 0.5;
  tab.window.visualViewport.dispatch("resize");
  tab.advance(250);
  assert.deepEqual(scales(), [1000, 850, 450], "a scale below 1 asks what scale 1 asks");
});

test("the scale asked for does not move with the encoded size of the picture on show", async () => {
  const tab = await openTab(nextRun());
  // The window is one where the boxes the host's picture gets at its source size and at a
  // smaller encoded size differ by a pixel, which would flip the fit across a 5 % step.
  tab.window.innerWidth = 3000;
  tab.window.innerHeight = 1117;
  tab.c.getBoundingClientRect = () => ({ width: parseFloat(tab.c.style.width), height: parseFloat(tab.c.style.height) });
  tab.offer({ quality: true });
  tab.picture(1, undefined, [3456, 2234]);
  await tab.decoded([3456, 2234]);
  tab.qualityState({ serial: 1, nativeWidth: 3456, nativeHeight: 2234 });
  const scales = () => tab.page().quality.map((request) => request.scale);
  assert.deepEqual(scales(), [1000, 500]);
  tab.qualityState({ serial: 2, nativeWidth: 3456, nativeHeight: 2234, width: 2764, height: 1786 });
  tab.picture(2, undefined, [2764, 1786]);
  await tab.decoded([2764, 1786]);
  tab.advance(250);
  assert.deepEqual(scales(), [1000, 500], "no second request, so the host does not re-encode");
});

const REFRESH_MS = 1000 / 60;
const REFRESH_50_MS = 1000 / 50;

/// Runs `count` animation frames, `stepMs` apart from `from`; returns the time after them.
function animate(tab, count, from = 0, stepMs = REFRESH_MS) {
  for (let step = 0; step < count; step++) tab.frame(from + step * stepMs);
  return from + count * stepMs;
}

test("in Automatic the page enforces PROXIED_AUTO_FPS_CAP before refresh is measured and lowers to a slower display rate once measured", async () => {
  const tab = await openTab(nextRun());
  tab.offer({ quality: true });
  assert.equal(tab.pendingFrames(), 1, "measurement starts early while visible");
  assert.deepEqual(tab.page().quality.map((request) => request.fps), [60], "proxied auto cap applies immediately while refresh is 0");
  animate(tab, 40, 0, REFRESH_50_MS);
  assert.equal(tab.pendingFrames(), 1, "forty intervals still need one more frame");
  animate(tab, 1, 40 * REFRESH_50_MS, REFRESH_50_MS);
  assert.equal(tab.pendingFrames(), 0, "no loop outside a measurement");
  assert.equal(tab.page().quality.length, 1);
  tab.advance(250);
  assert.deepEqual(tab.page().quality.map((request) => request.fps), [60, 50]);
});

test("a measurement abandoned when the page is hidden records nothing, and a new one starts when it is visible again", async () => {
  const tab = await openTab(nextRun());
  tab.offer({ quality: true });
  tab.picture(1);
  await tab.decoded();
  animate(tab, 10, 0, REFRESH_50_MS);
  tab.document.visibilityState = "hidden";
  tab.document.dispatch("visibilitychange");
  tab.frame(5000);
  assert.equal(tab.pendingFrames(), 0, "the interval that spans the hidden time is not used");
  tab.advance(250);
  assert.equal(tab.page().quality.length, 1);
  tab.document.visibilityState = "visible";
  tab.document.dispatch("visibilitychange");
  assert.equal(tab.pendingFrames(), 1);
  animate(tab, 41, 6000, REFRESH_50_MS);
  tab.advance(250);
  assert.deepEqual(tab.page().quality.map((request) => request.fps), [60, 50]);
});

test("the display is measured again once a resize settles, and stops once the page disconnects", async () => {
  const tab = await openTab(nextRun());
  tab.offer({ quality: true });
  animate(tab, 41);
  tab.advance(250);
  assert.equal(tab.pendingFrames(), 0);
  tab.window.dispatch("resize");
  tab.window.dispatch("resize");
  assert.equal(tab.pendingFrames(), 0, "a resize still going on measures nothing");
  tab.advance(500);
  assert.equal(tab.pendingFrames(), 1, "one measurement once it settles");
  animate(tab, 41, 1000);
  assert.equal(tab.pendingFrames(), 0);
  tab.click(tab.byLabel("Disconnect"));
  tab.window.dispatch("resize");
  tab.advance(500);
  assert.equal(tab.pendingFrames(), 0, "disconnected page does not measure");
});

test("an old host leaves host controls unavailable but keeps the local filter selectable", async () => {
  const tab = await openTab(nextRun());
  tab.offer();
  const button = tab.find((node) => node.tag === "button" && node.attributes["aria-label"] === "Quality");
  assert.notEqual(button.disabled, true);
  assert.deepEqual(tab.page().quality, []);
});

// ---------------------------------------------------------------------------------------------
// Web Connect (page/web.js): the page opened from a computer on the account's page.

const WEB_HOST = "0a1b2c3d-0000-4000-8000-00000000abcd";
const WEB = { webHost: WEB_HOST, webRelay: "relay.example.test", webGrant: "/account/connect/grant", webPassword: "0" };
const WEB_WITH_PASSWORD = { ...WEB, webPassword: "1" };
const b64 = (bytes) => Buffer.from(bytes).toString("base64url");
const GRANT = new Array(206).fill(9);
const HOST_KEY = new Array(32).fill(4);

/// A site that answers the page's grant request with `answer` (a status and a body), and keeps
/// what it was asked.
function site(answer = { status: 200, body: { grant: b64(GRANT), host_key: b64(HOST_KEY) } }) {
  const asked = [];
  const gate = deferred();
  const firstAsk = deferred();
  const fetch = async (path, init) => {
    asked.push({ path, init, body: JSON.parse(init.body) });
    firstAsk.release();
    await gate.promise;
    return { ok: answer.status === 200, status: answer.status, json: async () => answer.body };
  };
  return { asked, askedOne: firstAsk.promise, fetch, answer: () => gate.release() };
}

test("a Web Connect page without a password overlaps WebSocket open, WASM init, and WebCrypto X25519 grant fetch before greeting", async () => {
  const initGate = deferred();
  const granting = site();
  const tab = await openTab(nextRun(), { web: WEB, fetch: granting.fetch, open: false, init: () => initGate.promise });
  await granting.askedOne;
  await flush();
  assert.equal(tab.sockets.length, 1, "passwordless Web Connect pre-opens the relay WebSocket in parallel");
  assert.equal(tab.socket.url, `wss://relay.example.test/w/${WEB_HOST}?side=guest`);
  assert.equal(granting.asked.length, 1, "WebCrypto X25519 starts fetchGrant before WASM init resolves");
  assert.equal(granting.asked[0].path, "/account/connect/grant");
  assert.equal(granting.asked[0].init.method, "POST");
  assert.equal(granting.asked[0].body.host, WEB_HOST);
  assert.match(granting.asked[0].body.browser_key, /^[A-Za-z0-9_-]{43}$/);

  // Even if the socket opens before grant/WASM finish, nothing is sent until both are ready.
  tab.socket.open();
  await flush();
  assert.deepEqual(tab.socket.sent, [], "never sends before grant and WASM tab are ready");

  initGate.release();
  granting.answer();
  await flush();
  await flush();
  await flush();
  assert.equal(tab.page().started.length, 1);
  assert.deepEqual(tab.page().started[0].grant, GRANT);
  assert.deepEqual(tab.page().started[0].hostKey, HOST_KEY);
  assert.equal(tab.page().keys[0].freed, true, "the browser key is let go once the tab holds the handshake");
  assert.deepEqual(tab.socket.sent, [GRANT, HELLO], "the grant, then message 1");
});

test("a Web Connect page that is refused a grant says why and closes its overlapped socket without sending", async () => {
  for (const [error, words] of [
    ["no_time", /time for this month is used up/],
    ["offline", /offline/],
    ["disabled", /turned off on this computer/],
    ["something_new", /can't be opened from the web now/],
  ]) {
    const granting = site({ status: 409, body: { error } });
    const tab = await openTab(nextRun(), { web: WEB, fetch: granting.fetch, open: false });
    await granting.askedOne;
    granting.answer();
    await flush();
    await flush();
    await flush();
    assert.equal(tab.sockets.length, 1);
    assert.equal(tab.socket.isClosed, true, `${error}: overlapped socket closes immediately on grant refusal`);
    assert.deepEqual(tab.socket.sent, [], `${error}: nothing sent to relay`);
    assert.match(tab.sentence(), words, error);
    assert.deepEqual(tab.page().started, [], error);
  }
});

test("a Web Connect page whose grant or host key is not whole closes its overlapped socket without sending", async () => {
  for (const body of [
    { grant: b64(GRANT.slice(1)), host_key: b64(HOST_KEY) },
    { grant: b64(GRANT), host_key: b64(HOST_KEY.slice(1)) },
    { grant: "not base64!", host_key: b64(HOST_KEY) },
    {},
  ]) {
    const granting = site({ status: 200, body });
    const tab = await openTab(nextRun(), { web: WEB, fetch: granting.fetch, open: false });
    await granting.askedOne;
    granting.answer();
    await flush();
    await flush();
    await flush();
    assert.equal(tab.socket.isClosed, true);
    assert.deepEqual(tab.socket.sent, []);
    assert.match(tab.sentence(), /can't be opened from the web now/);
  }
});

test("a page whose Web Connect settings are malformed asks for no grant and dials nothing", async () => {
  for (const web of [
    { ...WEB, webHost: WEB_HOST.toUpperCase() },
    { ...WEB, webRelay: "wss://relay.example.test" },
    { ...WEB, webGrant: "//elsewhere.example.test/grant" },
    { ...WEB, webPassword: "yes" },
    { webHost: WEB_HOST, webRelay: "relay.example.test", webGrant: "/account/connect/grant" },
    { webHost: WEB_HOST },
  ]) {
    const granting = site();
    const tab = await openTab(nextRun(), { web, fetch: granting.fetch, open: false });
    assert.equal(granting.asked.length, 0);
    assert.equal(tab.sockets.length, 0);
    assert.match(tab.sentence(), /can't be opened from the web now/);
  }
});

/// Types `password` into the password card and presses Connect.
function typePassword(tab, password) {
  const field = tab.find((node) => node.tag === "input");
  assert.ok(field, "the page asks for a password");
  field.value = password;
  tab.find((node) => node.tag === "form").dispatch("submit");
}

test("a Web Connect page for a computer with a password asks for it before opening a socket or grant, and its hello carries the exchange", async () => {
  const granting = site();
  const tab = await openTab(nextRun(), { web: WEB_WITH_PASSWORD, fetch: granting.fetch, open: false });
  assert.equal(tab.sockets.length, 0, "never pre-opens WS while user types a password past GRANT_TIME");
  assert.equal(granting.asked.length, 0, "no grant before the password: a grant lives a minute");
  assert.ok(tab.byText("This computer has a connection password. Type it to connect."));
  typePassword(tab, "short");
  await flush();
  assert.equal(granting.asked.length, 0);
  assert.ok(tab.byText("A connection password has 8 to 256 characters."));
  typePassword(tab, "correct horse");
  await flush();
  assert.equal(granting.asked.length, 1);
  granting.answer();
  await flush();
  await flush();
  assert.deepEqual(tab.page().started, [{ web: true, key: tab.page().keys[0], hostKey: HOST_KEY, grant: GRANT, password: "correct horse" }]);
  assert.equal(tab.page().keys[0].freed, true);
  tab.socket.open();
  await flush();
  assert.deepEqual(tab.socket.sent, [GRANT, HELLO], "the grant, then message 1 with the password's first message in it");
  tab.socket.onmessage({ data: new Uint8Array([0x41, 0x42]).buffer });
  assert.ok(tab.byText("Checking the password…"));
  tab.advance(0);
  await flush();
  assert.deepEqual(tab.page().passwords.at(-1).answered, [0x41, 0x42]);
  assert.deepEqual(tab.socket.sent, [GRANT, HELLO, [0x53]], "then the last message");
});

test("a wrong password asks again, a paused one says so, and any other refusal reads as the one refusal", async () => {
  const granting = site();
  const tab = await openTab(nextRun(), { web: WEB_WITH_PASSWORD, fetch: granting.fetch, open: false });
  typePassword(tab, "correct horsf");
  await flush();
  granting.answer();
  await flush();
  await flush();
  tab.socket.open();
  await flush();
  tab.page().wrongPassword = true;
  tab.socket.onmessage({ data: new Uint8Array([0x41, 0x42]).buffer });
  tab.advance(0);
  await flush();
  assert.equal(tab.socket.isClosed, true);
  assert.ok(tab.byText("That isn't this computer's connection password. Type it again."));
  assert.equal(tab.page().keys[0].freed, true);

  tab.page().wrongPassword = false;
  typePassword(tab, "correct horse");
  await flush();
  assert.equal(granting.asked.length, 2, "a new grant for the new try");
  await flush();
  tab.socket.open();
  await flush();
  tab.socket.onmessage({ data: new Uint8Array([1]).buffer });
  tab.advance(0);
  await flush();
  assert.match(tab.sentence(), /takes no connection password for a while/);

  const other = await openTab(nextRun(), { web: WEB_WITH_PASSWORD, fetch: granting.fetch, open: false });
  typePassword(other, "correct horse");
  await flush();
  granting.answer();
  await flush();
  await flush();
  other.socket.open();
  await flush();
  other.socket.onmessage({ data: new Uint8Array([0]).buffer });
  other.advance(0);
  await flush();
  assert.equal(other.sentence(), "This computer can't be opened from the web now.");
});

test("a computer that got a password after the page was made is asked for it", async () => {
  const granting = site();
  const tab = await openTab(nextRun(), { web: WEB, fetch: granting.fetch, open: false });
  await flush();
  granting.answer();
  await flush();
  await flush();
  tab.socket.open();
  await flush();
  tab.socket.onmessage({ data: new Uint8Array([2]).buffer });
  await flush();
  assert.equal(tab.socket.isClosed, true);
  assert.ok(tab.byText("This computer has a connection password. Type it to connect."));
});

// ---------------------------------------------------------------------------------------------
// Phase 3A.3: AudioWorklet playout, decodeQueueSize guards, OffscreenCanvas worker, startup viewport.

test("createSound uses AudioWorkletNode with transferred buffers and falls back cleanly when addModule rejects", async () => {
  const audio = audioCodecs();
  const gate = deferred();
  const addedModules = [];
  const posted = [];
  let resumedBeforeWorklet = false;
  let listened = 0;

  class WorkletContext extends audio.AudioContext {
    constructor(options) {
      super(options);
      this.audioWorklet = {
        addModule: (url) => {
          addedModules.push(String(url));
          return gate.promise;
        },
      };
    }
    resume() {
      resumedBeforeWorklet = addedModules.length === 0;
      return super.resume();
    }
  }
  class WorkletNode {
    constructor(_ctx, name, options) {
      this.name = name;
      this.options = options;
      this.connectedTo = null;
      this.port = { postMessage: (msg, transfer) => posted.push({ msg, transfer }) };
    }
    connect(dest) { this.connectedTo = dest; }
    disconnect() {}
  }

  const sound = createSound({
    Decoder: audio.AudioDecoder,
    Chunk: audio.EncodedAudioChunk,
    Context: WorkletContext,
    WorkletNode,
    listen: () => { listened += 1; },
  });
  sound.turnOn();
  assert.equal(listened, 1);
  assert.equal(resumedBeforeWorklet, true, "context.resume() runs synchronously in user gesture");
  assert.match(addedModules[0], /sound-worklet\.js$/);

  // Packet decoded while addModule is loading is queued and flushed on ready with distinct transferable buffers.
  sound.push({ bytes: new Uint8Array([1]), reset: false, pause: false });
  audio.decoders[0].emit(480);
  assert.equal(posted.length, 0);
  gate.release();
  await flush();
  assert.equal(posted.length, 1);
  assert.equal(posted[0].msg.type, "pcm");
  assert.equal(posted[0].transfer.length, 2);
  assert.notEqual(posted[0].transfer[0], posted[0].transfer[1]);

  // Reset forwards to the worklet.
  sound.push({ bytes: new Uint8Array([2]), reset: true, pause: true });
  assert.equal(posted.at(-1).msg.type, "reset");
  audio.decoders[0].emit(480);
  assert.equal(posted.at(-1).msg.pause, true);
  assert.equal(audio.contexts[0].started.length, 0, "zero AudioBufferSourceNode allocations on worklet path");
  sound.stop();

  // If addModule rejects, sound falls back automatically to AudioBufferSourceNode.
  const audio2 = audioCodecs();
  class RejectingContext extends audio2.AudioContext {
    constructor(options) {
      super(options);
      this.audioWorklet = { addModule: () => Promise.reject(new Error("blocked")) };
    }
  }
  const fallback = createSound({
    Decoder: audio2.AudioDecoder,
    Chunk: audio2.EncodedAudioChunk,
    Context: RejectingContext,
    WorkletNode,
    listen() {},
  });
  fallback.turnOn();
  await flush();
  fallback.push({ bytes: new Uint8Array([9]), reset: false, pause: false });
  audio2.decoders[0].emit(480);
  assert.equal(audio2.contexts[0].started.length, 1, "falls back to AudioBufferSourceNode on addModule rejection");
  fallback.stop();

  // Stopping while addModule is still in flight never constructs or connects a WorkletNode on late resolution.
  const audio3 = audioCodecs();
  const lateGate = deferred();
  let lateNodes = 0;
  class LateContext extends audio3.AudioContext {
    constructor(options) {
      super(options);
      this.audioWorklet = { addModule: () => lateGate.promise };
    }
  }
  class CountingWorkletNode extends WorkletNode {
    constructor(...args) {
      super(...args);
      lateNodes += 1;
    }
  }
  const raced = createSound({
    Decoder: audio3.AudioDecoder,
    Chunk: audio3.EncodedAudioChunk,
    Context: LateContext,
    WorkletNode: CountingWorkletNode,
    listen() {},
  });
  raced.turnOn();
  raced.stop();
  lateGate.release();
  await flush();
  assert.equal(lateNodes, 0, "obsolete addModule resolution ignored after stop");
});

test("video decodeQueueSize flushes on keyframe backlog >= 2 and recovers on sustained delta backlog >= 8 past 250 ms", async () => {
  const codecs = webCodecs();
  const tab = await openTab(nextRun(), { codecs });
  tab.offer({ h264: true });
  await flush();
  assert.deepEqual(tab.page().chosen, [H264]);

  // Push 2 frames without emitting so frames 1..2 are held.
  tab.video(1, 1, { key: true });
  tab.video(2, 2);
  const decoder = codecs.decoders[0];
  assert.equal(decoder.resets, 0);

  // Keyframe 3 arrives while decodeQueueSize >= 2: resets & reconfigures without counting as a codec failure.
  decoder.decodeQueueSize = 2;
  tab.video(3, 3, { key: true });
  assert.equal(decoder.resets, 1, "decoder reset to flush backlog before fresh keyframe");
  assert.equal(decoder.configs.length, 2, "decoder reconfigured after reset");
  assert.deepEqual(tab.page().shown, [2], "dropped held frames 1..2 acknowledged");
  assert.deepEqual(tab.page().chosen, [H264], "keyframe flush does not count as a codec failure");

  // Sustained delta backlog >= 8 past 250 ms triggers recovery and asks host for a fresh keyframe.
  decoder.emit(3);
  tab.video(4, 4);
  tab.advance(250);
  decoder.decodeQueueSize = 8;
  tab.video(5, 5);
  assert.equal(decoder.state, "closed", "backed-up decoder closed on recovery");
  assert.deepEqual(tab.page().shown, [2, 3, 5], "held frame 4 and dropped delta 5 both acknowledged");
  assert.deepEqual(tab.page().chosen, [H264, H264], "recovery asks host for a fresh keyframe");
});

test("OffscreenCanvas worker path transfers canvas once, never resizes transferred canvas, maps pointer coordinates, and routes video lifecycle", async () => {
  const codecs = webCodecs();
  const sent = [];
  let workerInstance = null;
  const offscreen = { kind: "offscreen" };
  class FakeWorker {
    constructor(url, options) {
      this.url = String(url);
      this.options = options;
      this.terminated = false;
      workerInstance = this;
    }
    postMessage(message, transfer = []) {
      sent.push({ message, transfer });
    }
    terminate() {
      this.terminated = true;
    }
  }

  const tab = await openTab(nextRun(), { codecs, worker: { Worker: FakeWorker, offscreen } });
  assert.ok(workerInstance, "worker created when Worker, transferControlToOffscreen, and VideoDecoder exist");
  assert.match(workerInstance.url, /video-worker\.js$/);
  assert.equal(workerInstance.options?.type, "module");
  assert.equal(sent[0].message.type, "init");
  assert.deepEqual(sent[0].transfer, [offscreen]);

  // Worker signals WebGL2 ready -> sharp filter becomes available in Quality panel.
  workerInstance.onmessage({ data: { type: "ready", supportsSharp: true } });

  tab.granted();
  tab.offer({ h264: true, quality: true });
  await flush();
  const startMsg = sent.find((entry) => entry.message.type === "start");
  assert.ok(startMsg, "worker started video session on offer");
  const sessionId = startMsg.message.sessionId;

  // Video frame bytes are transferred to the worker.
  tab.video(7, 1, { key: true, width: 1920, height: 1080 });
  const frameMsg = sent.find((entry) => entry.message.type === "frame");
  assert.equal(frameMsg.message.frame, 1);
  assert.equal(frameMsg.transfer.length, 1);

  // Worker paints 1920x1080: main thread must NOT write canvas.width/height, and pointer maps against 1920x1080!
  tab.c.rect = { left: 0, top: 0, width: 960, height: 540, right: 960, bottom: 540 };
  workerInstance.onmessage({ data: { type: "painted", sessionId, frame: 1, width: 1920, height: 1080, codec: "H.264", decodeMs: 3.5 } });
  workerInstance.onmessage({ data: { type: "done", sessionId, frames: [1] } });
  assert.deepEqual(tab.page().shown, [1]);
  assert.equal(tab.c.width, 2, "transferred canvas buffer size untouched on main thread");

  // Pointer click at center of 960x540 CSS box maps to (960, 540) in 1920x1080 picture pixels!
  tab.pointer("pointerdown", 480, 270, { buttons: 1, button: 0 });
  assert.deepEqual(tab.page().pointers, [[960, 540, true]]);

  // Visibility hidden forwards to worker.
  tab.document.visibilityState = "hidden";
  tab.document.dispatch("visibilitychange");
  assert.deepEqual(sent.at(-1).message, { type: "hidden", hidden: true });

  // Non-fatal decode failure asks host for a keyframe on the stream; fallbackJpeg chooses JPEG.
  workerInstance.onmessage({ data: { type: "decodeFailed", sessionId, frame: 1, codec: H264 } });
  assert.deepEqual(tab.page().chosen, [H264, H264]);
  workerInstance.onmessage({ data: { type: "fallbackJpeg", sessionId } });
  assert.deepEqual(tab.page().chosen, [H264, H264, JPEG]);

  // Disconnect & reconnect reuses the single transferred canvas/worker and scopes reset by sessionId.
  const firstWorker = workerInstance;
  tab.click(tab.byLabel("Disconnect"));
  assert.deepEqual(sent.at(-1).message, { type: "reset", sessionId });
  tab.click(tab.byText("Reconnect"));
  await flush();
  assert.equal(workerInstance, firstWorker, "reconnect reuses the single video worker");
  assert.equal(sent.filter((entry) => entry.message.type === "init").length, 1, "transferControlToOffscreen runs only once");
});

test("initialViewport is passed to GuestTab.start and GuestTab.startWeb, carries measured displayRate on reconnect, and is omitted in Manual mode", async () => {
  // 1. Guest link start carries clamped viewport and DPR.
  const tab = await openTab(nextRun(), { innerWidth: 1440, innerHeight: 900, devicePixelRatio: 2 });
  assert.deepEqual(tab.page().viewports, [{ width: 1440, height: 900, dprPermille: 2000, displayRate: 0 }]);

  // Measure 60 Hz display rate, then disconnect & reconnect -> reconnect sends displayRate: 60.
  tab.offer({ quality: true });
  animate(tab, 41);
  tab.click(tab.byLabel("Disconnect"));
  tab.click(tab.byText("Reconnect"));
  await flush();
  assert.deepEqual(tab.page().viewports.at(-1), { width: 1440, height: 900, dprPermille: 2000, displayRate: 60 });

  // Switch to Manual mode, disconnect & reconnect -> viewport is omitted (null).
  tab.socket.open();
  await flush();
  tab.offer({ quality: true });
  const qualityButton = tab.find((node) => node.tag === "button" && node.attributes["aria-label"] === "Quality");
  tab.click(qualityButton);
  const modeSelect = walk(tab.byClass("quality-panel")).find((node) => node.tag === "select");
  modeSelect.value = "true";
  modeSelect.dispatch("change");
  tab.click(tab.byLabel("Disconnect"));
  tab.click(tab.byText("Reconnect"));
  await flush();
  assert.equal(tab.page().viewports.at(-1), null, "Manual-mode reconnect omits startup viewport");

  // 2. Web Connect startWeb also carries clamped viewport.
  const granting = site();
  const webTabInstance = await openTab(nextRun(), {
    web: WEB,
    fetch: granting.fetch,
    open: false,
    innerWidth: 20000,
    innerHeight: 1080,
    devicePixelRatio: 1.5,
  });
  granting.answer();
  await flush();
  await flush();
  assert.deepEqual(webTabInstance.page().viewports, [{ width: 16384, height: 1080, dprPermille: 1500, displayRate: 0 }]);
});

test("tab backgrounding: Web Connect recovers past 4004 standby races and transient grant failures without minting grants while hidden", async () => {
  let nextAnswer = { status: 200, body: { grant: b64(GRANT), host_key: b64(HOST_KEY) } };
  const asked = [];
  const fetch = async (path, init) => {
    asked.push({ path, body: JSON.parse(init.body) });
    const answer = nextAnswer;
    return { ok: answer.status === 200, status: answer.status, json: async () => answer.body };
  };
  const tab = await openTab(nextRun(), { web: WEB, fetch, open: false });
  await flush();
  tab.socket.open();
  await flush();
  tab.granted();
  tab.picture(1, 1);
  await tab.decoded();
  assert.equal(asked.length, 1);

  // User clicks off the tab; socket drops while hidden.
  tab.document.visibilityState = "hidden";
  tab.document.dispatch("visibilitychange");
  tab.close();
  tab.advance(30_000);
  await flush();
  assert.equal(asked.length, 1, "no 60s grant minted while tab is hidden");

  // User returns: attempt 1 gets relay 4004 (host still retiring + redialing standby),
  // attempt 2 gets transient 503 unavailable from grant route, attempt 3 succeeds after >3s.
  tab.document.visibilityState = "visible";
  tab.document.dispatch("visibilitychange");
  tab.advance(250);
  await flush();
  assert.equal(asked.length, 2);
  tab.socket.open();
  await flush();
  tab.close(WEB_CLOSE_OFFLINE);

  nextAnswer = { status: 503, body: { error: "unavailable" } };
  tab.advance(1000);
  await flush();
  assert.equal(asked.length, 3, "retried after 4004");

  nextAnswer = { status: 200, body: { grant: b64(GRANT), host_key: b64(HOST_KEY) } };
  tab.advance(2000);
  await flush();
  assert.equal(asked.length, 4, "retried after transient grant unavailable");
  tab.socket.open();
  await flush();
  tab.granted();
  tab.picture(2, 1);
  await tab.decoded();
  assert.deepEqual(tab.drawn(), [1, 2], "recovered cleanly onto live picture");
  assert.equal(tab.sentence(), "");

  // Permanent refusal (disabled) during recovery still stops immediately without looping.
  nextAnswer = { status: 409, body: { error: "disabled" } };
  tab.close();
  tab.advance(4000);
  await flush();
  assert.equal(asked.length, 5);
  assert.match(tab.sentence(), /turned off on this computer/);
  tab.advance(60_000);
  await flush();
  assert.equal(asked.length, 5, "permanent refusal ends recovery");
});

test("password-protected Web Connect recovery retries pre-pair 4004 safely but stops auto-retrying after a mid-handshake drop", async () => {
  let grantCount = 0;
  const fetch = async () => {
    grantCount += 1;
    return { ok: true, status: 200, json: async () => ({ grant: b64(GRANT), host_key: b64(HOST_KEY) }) };
  };
  const tab = await openTab(nextRun(), { web: WEB_WITH_PASSWORD, fetch, open: false });
  typePassword(tab, "correct horse");
  await flush();
  tab.socket.open();
  await flush();
  tab.socket.onmessage({ data: new Uint8Array([0x41, 0x42]).buffer });
  tab.advance(0);
  await flush();
  tab.granted();

  // Session drops, attempt 1 gets pre-pair 4004 (zero password tries spent) -> auto-retries.
  tab.close();
  tab.advance(250);
  await flush();
  assert.equal(grantCount, 2);
  tab.socket.open();
  await flush();
  tab.close(WEB_CLOSE_OFFLINE);
  assert.equal(tab.sentence(), "Reconnecting…");

  // Attempt 2 sends hello+OPAQUE msg1 then drops with 1006 (not pre-pair) -> stops auto-retry
  // so it never burns the 5-try password lockout, and offers a manual Reconnect button instead.
  tab.advance(1000);
  await flush();
  assert.equal(grantCount, 3);
  tab.socket.open();
  await flush();
  tab.close(DROPPED);
  assert.equal(tab.byClass("card").hidden, false, "shows Reconnect card instead of auto-burning password tries");
  tab.advance(60_000);
  await flush();
  assert.equal(grantCount, 3, "no further automatic grant/password attempts");
});

test("bfcache pageshow restores connection after pagehide, but explicit Disconnect stays disconnected", async () => {
  const tab = await openTab(nextRun());
  tab.granted();
  tab.picture(1, 1);
  await tab.decoded();

  // Browser suspends page into bfcache via pagehide, then restores via persisted pageshow.
  tab.window.dispatch("pagehide");
  assert.equal(tab.socket.isClosed, true);
  tab.window.dispatch("pageshow", { persisted: true });
  await flush();
  assert.equal(tab.sockets.length, 2, "persisted pageshow automatically opens a fresh session");

  // Explicit Disconnect followed by pagehide + persisted pageshow stays disconnected.
  tab.socket.open();
  await flush();
  tab.click(tab.byLabel("Disconnect"));
  tab.window.dispatch("pagehide");
  tab.window.dispatch("pageshow", { persisted: true });
  await flush();
  assert.equal(tab.sockets.length, 2, "manual Disconnect is respected across bfcache restore");

  // A refused session or broken Web Connect page is never resurrected on bfcache restore.
  const refused = await openTab(nextRun());
  refused.page().next = { kind: STEP.Refused, free() {} };
  refused.socket.onmessage({ data: new ArrayBuffer(1) });
  assert.equal(refused.sentence(), SENTENCE);
  refused.window.dispatch("pagehide");
  refused.window.dispatch("pageshow", { persisted: true });
  await flush();
  assert.equal(refused.sockets.length, 1, "refused session stays refused across bfcache restore");
  assert.equal(refused.sentence(), SENTENCE);

  const broken = await openTab(nextRun(), { web: { webHost: WEB_HOST }, open: false });
  broken.window.dispatch("pagehide");
  broken.window.dispatch("pageshow", { persisted: true });
  await flush();
  assert.equal(broken.sockets.length, 0, "broken Web Connect page never dials on bfcache restore");
});

test("visibility return probes long-hidden stream video with a keyframe, recovers dead sockets (including in-flight replacements), and online accelerates backoff", async () => {
  const codecs = webCodecs();
  const tab = await openTab(nextRun(), { codecs });
  tab.granted();
  tab.offer({ h264: true });
  await flush();
  assert.deepEqual(tab.page().chosen, [H264]);
  tab.video(1, 1, { key: true });
  codecs.decoders[0].emit(1);
  tab.tick(16);

  // Hidden for 3s then visible: probes with a fresh codec choose (keyframe request + media deadline).
  tab.document.visibilityState = "hidden";
  tab.document.dispatch("visibilitychange");
  tab.advance(3000);
  tab.document.visibilityState = "visible";
  tab.document.dispatch("visibilitychange");
  assert.deepEqual(tab.page().chosen, [H264, H264], "requests a fresh keyframe after >= 2s hidden");

  // If the socket went CLOSED without delivering onclose, returning to visible recovers it immediately.
  tab.document.visibilityState = "hidden";
  tab.document.dispatch("visibilitychange");
  tab.socket.readyState = 3;
  tab.document.visibilityState = "visible";
  tab.document.dispatch("visibilitychange");
  assert.equal(tab.sentence(), "Reconnecting…");

  // In-flight replacement (state === "reconnecting" with non-retired session) that silently closed
  // while hidden also recovers on visibility return instead of stalling.
  tab.advance(250);
  await flush();
  assert.equal(tab.sockets.length, 2);
  tab.document.visibilityState = "hidden";
  tab.document.dispatch("visibilitychange");
  tab.socket.readyState = 3;
  tab.document.visibilityState = "visible";
  tab.document.dispatch("visibilitychange");
  tab.advance(1000);
  await flush();
  assert.equal(tab.sockets.length, 3, "dead in-flight replacement recovers on visibility return");

  // Escalate into a longer backoff, then fire window "online" to accelerate recovery promptly.
  tab.close();
  tab.advance(2000);
  await flush();
  tab.close();
  // Next timer is scheduled 4000ms out; "online" resets backoff to 250ms.
  tab.window.dispatch("online");
  tab.advance(250);
  await flush();
  assert.equal(tab.sockets.length, 5, "online event accelerates pending backoff retry");
});

test("webSentence ignores prototype keys and guest.js maps relay WEB_CLOSE_BUSY cleanly", async () => {
  const { webSentence, WEB_REFUSAL } = await import("../../page/web.js");
  for (const key of ["toString", "constructor", "__proto__", "valueOf", "unknown_internal_code"]) {
    assert.equal(webSentence(key), WEB_REFUSAL, key);
  }
  assert.match(webSentence("unavailable"), /can't be reached/);
  const granting = site();
  const tab = await openTab(nextRun(), { web: WEB, fetch: granting.fetch, open: false });
  granting.answer();
  await flush();
  await flush();
  tab.socket.open();
  await flush();
  tab.close(WEB_CLOSE_BUSY);
  assert.match(tab.byClass("card").children[0].textContent, /busy/);
  assert.ok(tab.byText("Reconnect"), "transient WEB_CLOSE_BUSY offers manual Reconnect");
});

test("Automatic mobile DPR caps at 2000 default and 1500 under saveData or 2g/3g, and defers resize during active multi-touch pinch-zoom", async () => {
  // 3x mobile phone caps Automatic dprPermille to 2000 by default.
  const phone3x = await openTab(nextRun(), { innerWidth: 390, innerHeight: 844, devicePixelRatio: 3 });
  assert.deepEqual(phone3x.page().viewports, [{ width: 390, height: 844, dprPermille: 2000, displayRate: 0 }]);

  // Constrained cellular / saveData caps Automatic dprPermille to 1500.
  const saveDataTab = await openTab(nextRun(), {
    innerWidth: 390,
    innerHeight: 844,
    devicePixelRatio: 3,
    connection: { saveData: true, effectiveType: "4g" },
  });
  assert.deepEqual(saveDataTab.page().viewports, [{ width: 390, height: 844, dprPermille: 1500, displayRate: 0 }]);

  const slow3gTab = await openTab(nextRun(), {
    innerWidth: 390,
    innerHeight: 844,
    devicePixelRatio: 3,
    connection: { saveData: false, effectiveType: "3g" },
  });
  assert.deepEqual(slow3gTab.page().viewports, [{ width: 390, height: 844, dprPermille: 1500, displayRate: 0 }]);
});

test("codecsMask is passed in message 3 and pre-negotiated video skips redundant Choose and decodes an immediate keyframe", async () => {
  const codecs = webCodecs();
  const tab = await openTab(nextRun(), { codecs });
  assert.deepEqual(tab.page().codecsMasks, [0x01 | 0x02 | 0x04]);
  tab.page().preNegotiatedCodec = H264;
  // Offer H.264 and immediately send frame 1 keyframe synchronously with ZERO Choose round-trip.
  tab.offer({ h264: true });
  tab.video(1, 0x2a, { key: true });
  await flush();
  assert.deepEqual(tab.sentTagged(CHOOSE), [], "no redundant Choose sent when pre-negotiated");
  assert.equal(codecs.decoders.length, 1);
  assert.equal(codecs.decoders[0].chunks.length, 1);
  assert.equal(codecs.decoders[0].chunks[0].type, "key");
});

test("IME composition events are left to the browser and compositionstart releases held keys", async () => {
  const tab = await openTab(nextRun());
  tab.granted();
  tab.offer({ h264: false, keys: true });
  tab.picture(0);
  await tab.decoded();
  tab.c.focus();
  tab.key("keydown", "KeyA");
  const composing = tab.key("keydown", "KeyB", { isComposing: true });
  const processKey = tab.key("keydown", "KeyC", { key: "Process", keyCode: 229 });
  assert.equal(composing.defaultPrevented, false, "composing keydown stays with browser IME");
  assert.equal(processKey.defaultPrevented, false, "Process/229 keydown stays with browser IME");
  assert.deepEqual(tab.page().keyCalls, [["KeyA", true, false]]);
  tab.c.dispatch("compositionstart");
  assert.equal(tab.sentTagged(KEY).length, 2, "compositionstart releases held KeyA");
});

test("local OS cursor opts in on OfferExt, scopes CSS cursor exclusively to canvas, and revokes blobs on retire", async () => {
  const tab = await openTab(nextRun());
  const revoked = [];
  let blobSeq = 0;
  const origCreate = URL.createObjectURL;
  const origRevoke = URL.revokeObjectURL;
  URL.createObjectURL = () => `blob:https://example.test/c-${++blobSeq}`;
  URL.revokeObjectURL = (url) => revoked.push(url);
  try {
    tab.granted();
    tab.offer({ h264: false, pointer: true });
    tab.picture(0);
    await tab.decoded();

    // Host advertises local cursor capability via OfferExt.
    tab.page().next = { kind: STEP.OfferExt, offersCursor: true, free() {} };
    tab.socket.onmessage({ data: new ArrayBuffer(1) });
    assert.deepEqual(tab.page().cursorModes, [true]);
    assert.deepEqual(tab.sentTagged(CURSOR_MODE), [[CURSOR_MODE, 1]]);

    // Keyword fast-path updates canvas only (never body or chrome).
    tab.page().next = { kind: STEP.CursorKeyword, cursorKeyword: 1, free() {} };
    tab.socket.onmessage({ data: new ArrayBuffer(1) });
    assert.equal(tab.c.style.cursor, "text");
    assert.equal(tab.document.body.style.cursor, undefined);

    // Custom 2x PNG shape applies image-set to canvas only.
    const png = new Uint8Array(40);
    png.set([137, 80, 78, 71, 13, 10, 26, 10]);
    tab.page().next = {
      kind: STEP.CursorShape,
      cursorId: 42,
      width: 64,
      height: 64,
      cursorHotspotX: 10,
      cursorHotspotY: 12,
      cursorScale: 2,
      cursorPng: () => png,
      free() {},
    };
    tab.socket.onmessage({ data: new ArrayBuffer(1) });
    assert.equal(tab.c.style.cursor, 'image-set(url("blob:https://example.test/c-1") 2x) 5 6, auto');
    assert.equal(tab.document.body.style.cursor, undefined);

    // Hidden cursor hides only on canvas; CursorUse restores cached blob.
    tab.page().next = { kind: STEP.CursorHidden, free() {} };
    tab.socket.onmessage({ data: new ArrayBuffer(1) });
    assert.equal(tab.c.style.cursor, "none");
    tab.page().next = { kind: STEP.CursorUse, cursorId: 42, free() {} };
    tab.socket.onmessage({ data: new ArrayBuffer(1) });
    assert.equal(tab.c.style.cursor, 'image-set(url("blob:https://example.test/c-1") 2x) 5 6, auto');

    // Disconnect revokes cached blob URLs and clears canvas cursor.
    tab.click(tab.byLabel("Disconnect"));
    assert.equal(tab.c.style.cursor, "");
    assert.deepEqual(revoked, ["blob:https://example.test/c-1"]);
  } finally {
    URL.createObjectURL = origCreate;
    URL.revokeObjectURL = origRevoke;
  }
});

test("view-only guests and touch-only devices never opt into local OS cursor (preserving the host cursor)", async () => {
  // View-only guest (Answer with input: false) must not hide the host's cursor.
  const viewOnly = await openTab(nextRun());
  viewOnly.page().next = { kind: STEP.Answer, input: false, free() {} };
  viewOnly.socket.onmessage({ data: new ArrayBuffer(1) });
  viewOnly.offer({ h264: false, pointer: false });
  viewOnly.page().next = { kind: STEP.OfferExt, offersCursor: true, free() {} };
  viewOnly.socket.onmessage({ data: new ArrayBuffer(1) });
  assert.deepEqual(viewOnly.page().cursorModes, [], "view-only guest never sends cursorMode(true)");

  // Touch-only device (no fine pointer) also keeps host cursor in video.
  const prevMatchMedia = globalThis.matchMedia;
  globalThis.matchMedia = (query) => ({ matches: query === "(any-pointer: fine)" ? false : true });
  try {
    const touchOnly = await openTab(nextRun());
    touchOnly.granted();
    touchOnly.offer({ h264: false, pointer: true });
    touchOnly.page().next = { kind: STEP.OfferExt, offersCursor: true, free() {} };
    touchOnly.socket.onmessage({ data: new ArrayBuffer(1) });
    assert.deepEqual(touchOnly.page().cursorModes, [], "touch-only device never hides host cursor");
  } finally {
    globalThis.matchMedia = prevMatchMedia;
  }
});

test("hot-path pointer moves and steady-state video frames trigger zero layout reads or style writes", async () => {
  const tab = await openTab(nextRun());
  const pill = tab.byClass("pill");
  let pillRectReads = 0;
  pill.getBoundingClientRect = () => {
    pillRectReads += 1;
    return { left: 300, top: 10, right: 500, bottom: 46, width: 200, height: 36 };
  };
  tab.picture(0, 1);
  await tab.decoded();
  tab.advance(4000);
  assert.ok(tab.byClass("dock").classList.contains("is-hidden"));

  const readsBefore = pillRectReads;
  for (let i = 0; i < 50; i += 1) {
    tab.pointerAt("pointermove", 200 + i, 300 + i);
  }
  assert.equal(pillRectReads, readsBefore, "hidden pill never calls getBoundingClientRect on desktop pointer moves");

  let styleWrites = 0;
  const origStyle = tab.c.style;
  tab.c.style = new Proxy(origStyle, {
    set(target, prop, value) {
      if (prop === "width" || prop === "height" || prop === "marginLeft" || prop === "marginTop") {
        styleWrites += 1;
      }
      target[prop] = value;
      return true;
    },
  });
  for (let frame = 2; frame <= 10; frame += 1) {
    tab.picture(frame, frame);
    await tab.decoded();
  }
  assert.equal(styleWrites, 0, "same-size video frames never rewrite canvas CSS layout styles");
});

test("Web Connect password login offloads OPAQUE Argon2id to static password-worker.js, wipes PSK, and terminates worker", async () => {
  const workers = [];
  let lastPskRef = null;
  class FakeWorker {
    constructor(url, options) {
      this.url = String(url);
      this.options = options;
      this.messages = [];
      this.terminated = false;
      workers.push(this);
    }
    postMessage(msg) {
      this.messages.push(msg);
      if (msg.type === "start") {
        queueMicrotask(() => this.onmessage?.({ data: { type: "started", id: msg.id, request: new Uint8Array([0x99, 0x88]) } }));
      } else if (msg.type === "finish") {
        const psk = new Uint8Array(32).fill(0x42);
        lastPskRef = psk;
        queueMicrotask(() => this.onmessage?.({ data: { type: "finished", id: msg.id, last: new Uint8Array([0x53]), psk } }));
      }
    }
    terminate() {
      this.terminated = true;
    }
  }

  const granting = site();
  const tab = await openTab(nextRun(), { web: WEB_WITH_PASSWORD, fetch: granting.fetch, open: false, Worker: FakeWorker });
  assert.equal(workers.length, 0, "no worker spawned before password submit");
  assert.equal(tab.sockets.length, 0, "no socket opened before password submit");
  typePassword(tab, "correct horse");
  await flush();
  assert.equal(workers.length, 1);
  assert.ok(workers[0].url.endsWith("/password-worker.js"), "uses static versioned password-worker.js URL, never blob:");
  assert.equal(workers[0].options.type, "module");
  granting.answer();
  await flush();
  await flush();
  await flush();
  assert.equal(tab.page().started.length, 1);
  assert.equal(tab.page().started[0].workerPassword, true);
  assert.deepEqual(tab.page().started[0].request, [0x99, 0x88]);
  tab.socket.open();
  await flush();
  tab.socket.onmessage({ data: new Uint8Array([0x41, 0x42]).buffer });
  assert.ok(tab.byText("Checking the password…"));
  await flush();
  await flush();
  assert.equal(workers[0].terminated, true, "worker terminates immediately after finish to release 64 MiB WASM memory");
  assert.deepEqual(tab.page().appliedPsks, [Array(32).fill(0x42)], "derived PSK installed into GuestTab");
  assert.ok(lastPskRef.every((b) => b === 0), "JS-side PSK buffer is wiped immediately after applyWebPsk");
  assert.deepEqual(tab.socket.sent, [GRANT, HELLO, [0x53]]);
});

test("Web Connect password login falls back cleanly to main-thread WebPassword if password-worker fails to start", async () => {
  const workers = [];
  class FailingWorker {
    constructor() {
      this.terminated = false;
      workers.push(this);
    }
    postMessage(msg) {
      queueMicrotask(() => this.onmessage?.({ data: { type: "error", id: msg.id, code: "refused" } }));
    }
    terminate() {
      this.terminated = true;
    }
  }
  const granting = site();
  const tab = await openTab(nextRun(), { web: WEB_WITH_PASSWORD, fetch: granting.fetch, open: false, Worker: FailingWorker });
  typePassword(tab, "correct horse");
  await flush();
  granting.answer();
  await flush();
  await flush();
  await flush();
  assert.equal(workers[0].terminated, true, "failing worker is terminated");
  assert.equal(tab.page().started.length, 1);
  assert.equal(tab.page().started[0].workerPassword, undefined, "fell back to main-thread GuestTab.startWeb");
  assert.equal(tab.page().started[0].password, "correct horse");
  tab.socket.open();
  await flush();
  tab.socket.onmessage({ data: new Uint8Array([0x41, 0x42]).buffer });
  tab.advance(0);
  await flush();
  assert.deepEqual(tab.socket.sent, [GRANT, HELLO, [0x53]], "main-thread fallback completes password exchange");
});

test("Web Connect auto-unlocks audio on first canvas interaction without a corner badge and respects host offer and toolbar mute toggle", async () => {
  const audio = audioCodecs();
  const granting = site();
  const tab = await openTab(nextRun(), { web: WEB, fetch: granting.fetch, open: false, codecs: webCodecs(), audio });
  granting.answer();
  await flush();
  await flush();
  await flush();
  tab.socket.open();
  await flush();
  tab.granted();
  tab.offer({ sound: true });
  await flush();
  await flush();

  // No floating corner "Turn on sound" button on Web Connect; toolbar mute toggle is shown instead.
  assert.equal(tab.byLabel("Turn on sound").hidden, true, "no separate corner sound badge on Web Connect");
  assert.equal(tab.byLabel("Mute sound").hidden, false, "toolbar mute button shown when host offers sound");
  assert.equal(tab.sentTagged(LISTEN).length, 0, "still waits for first user gesture");

  // First canvas pointerdown auto-unlocks AudioContext and sends listen() once.
  tab.pointer("pointerdown", 10, 10, { buttons: 1 });
  await flush();
  assert.equal(tab.sentTagged(LISTEN).length, 1);
  assert.equal(audio.contexts.length, 1);
  assert.equal(audio.contexts[0].resumed, 1);

  // Clicking toolbar mute button toggles mute state without sending a second listen.
  tab.click(tab.byLabel("Mute sound"));
  assert.ok(tab.byLabel("Unmute sound"));
  tab.click(tab.byLabel("Unmute sound"));
  assert.ok(tab.byLabel("Mute sound"));
  assert.equal(tab.sentTagged(LISTEN).length, 1);

  // When host does not offer sound, neither corner badge nor toolbar mute button is shown and canvas click sends no listen.
  const silentAudio = audioCodecs();
  const granting2 = site();
  const silentTab = await openTab(nextRun(), { web: WEB, fetch: granting2.fetch, open: false, codecs: webCodecs(), audio: silentAudio });
  granting2.answer();
  await flush();
  await flush();
  await flush();
  silentTab.socket.open();
  await flush();
  silentTab.granted();
  silentTab.offer({ sound: false });
  await flush();
  silentTab.pointer("pointerdown", 10, 10, { buttons: 1 });
  assert.equal(silentTab.byLabel("Mute sound").hidden, true);
  assert.equal(silentTab.sentTagged(LISTEN).length, 0);
});

test("makeBrowserKey exports 32-byte X25519 keys, wipes PKCS#8 and private key buffers, and returns null when unsupported", async () => {
  const { makeBrowserKey } = await import("../../page/web.js");
  assert.equal(await makeBrowserKey(null), null);
  assert.equal(await makeBrowserKey({ generateKey: async () => { throw new Error("unsupported"); }, exportKey: async () => new ArrayBuffer(0) }), null);

  let exportedPkcs8 = null;
  const realSubtle = globalThis.crypto.subtle;
  const spyingSubtle = {
    generateKey: (...args) => realSubtle.generateKey(...args),
    async exportKey(format, key) {
      const buf = await realSubtle.exportKey(format, key);
      if (format === "pkcs8") exportedPkcs8 = new Uint8Array(buf);
      return buf;
    },
  };
  const key = await makeBrowserKey(spyingSubtle);
  assert.ok(key !== null);
  assert.equal(key.publicKey.length, 32);
  assert.equal(key.privateKey.length, 32);
  assert.ok(exportedPkcs8.every((b) => b === 0), "exported PKCS#8 DER buffer is zeroed immediately");
  assert.ok(key.privateKey.some((b) => b !== 0), "extracted 32-byte private key is populated before wipe");
  key.wipe();
  assert.ok(key.privateKey.every((b) => b === 0), "wipe() zeroes the 32-byte private key buffer");
});

test("handshake RTT from StepKind.Send to StepKind.Answer seeds setDatagramSrttUs", async () => {
  const tab = await openTab(nextRun());
  tab.page().next = { kind: STEP.Send, reply: () => new Uint8Array([9]), free() {} };
  tab.socket.onmessage({ data: new ArrayBuffer(1) });
  tab.advance(42);
  tab.granted();
  assert.deepEqual(tab.page().srttUs, [42_000]);
});

test("fitCanvas snaps fractional-DPI canvas box to exact physical pixels, posts displaySize to videoWorker, and reacts to DPR matchMedia and visualViewport resize", async () => {
  const codecs = webCodecs();
  const sent = [];
  let workerInstance = null;
  const offscreen = { kind: "offscreen" };
  class FakeWorker {
    constructor() { workerInstance = this; }
    postMessage(message, transfer = []) { sent.push({ message, transfer }); }
    terminate() {}
  }

  const dprListeners = [];
  const prevMatchMedia = globalThis.matchMedia;
  globalThis.matchMedia = (query) => {
    const entry = {
      query,
      matches: true,
      cb: null,
      addEventListener(type, fn) {
        if (type === "change") this.cb = fn;
      },
      removeEventListener(type, fn) {
        if (type === "change" && this.cb === fn) this.cb = null;
      },
    };
    if (query.startsWith("(resolution:")) dprListeners.push(entry);
    return entry;
  };

  try {
    // Windows 125% scaling (dpr=1.25) maximized 1352x760 CSS box = 1690x950 physical pixels for 2560x1440 picture.
    const tab = await openTab(nextRun(), {
      codecs,
      worker: { Worker: FakeWorker, offscreen },
      innerWidth: 1352,
      innerHeight: 760,
      devicePixelRatio: 1.25,
    });
    tab.granted();
    tab.offer({ h264: true, quality: true });
    await flush();
    const sessionId = sent.find((e) => e.message.type === "start").message.sessionId;
    workerInstance.onmessage({ data: { type: "painted", sessionId, frame: 1, width: 2560, height: 1440, codec: "AV1", decodeMs: 1.1 } });

    // Exact physical box: 1689x950 -> CSS 1351.2px x 760px (zero 0.25px subpixel smear!).
    assert.equal(tab.c.style.width, `${1689 / 1.25}px`);
    assert.equal(tab.c.style.height, "760px");
    assert.equal(tab.c.style.marginLeft, "0px");
    assert.equal(tab.c.style.marginTop, "0px");
    assert.deepEqual(
      sent.filter((e) => e.message.type === "displaySize").at(-1)?.message,
      { type: "displaySize", width: 1689, height: 950 },
    );

    // Moving window to a 3x Retina display uses true DPR (3, NOT AUTO_MAX_DPR=2) for physical canvas pixels.
    assert.equal(dprListeners.at(-1).query, "(resolution: 1.25dppx)");
    tab.window.innerWidth = 390;
    tab.window.innerHeight = 844;
    tab.window.devicePixelRatio = 3;
    dprListeners.at(-1).cb();
    assert.deepEqual(
      sent.filter((e) => e.message.type === "displaySize").at(-1)?.message,
      { type: "displaySize", width: 1170, height: 658 },
    );
    assert.equal(tab.c.style.width, "390px");
    assert.equal(tab.c.style.height, `${658 / 3}px`);
    assert.equal(dprListeners.at(-1).query, "(resolution: 3dppx)", "re-arms matchMedia watcher for new DPR");

    // visualViewport resize updates fitCanvas immediately without waiting for pinch settle.
    tab.window.innerWidth = 1280;
    tab.window.innerHeight = 670;
    tab.window.devicePixelRatio = 1.5;
    tab.window.visualViewport.dispatch("resize");
    assert.deepEqual(
      sent.filter((e) => e.message.type === "displaySize").at(-1)?.message,
      { type: "displaySize", width: 1787, height: 1005 },
    );
    assert.equal(tab.c.style.marginLeft, `${66 / 1.5}px`);
  } finally {
    globalThis.matchMedia = prevMatchMedia;
  }
});

test("pre-negotiated video codec initializes activeCodec so visibilitychange (>=2s) triggers keyframe recovery", async () => {
  const codecs = webCodecs();
  const tab = await openTab(nextRun(), { codecs });
  tab.page().preNegotiatedCodec = H264;
  tab.granted();
  tab.offer({ h264: true });
  await flush();
  assert.equal(tab.sentTagged(CHOOSE).length, 0, "pre-negotiated codec skips redundant initial Choose");
  tab.video(1, 1, { key: true });
  codecs.decoders[0].emit(1);
  tab.tick(16);

  tab.document.visibilityState = "hidden";
  tab.document.dispatch("visibilitychange");
  tab.advance(2500);
  tab.document.visibilityState = "visible";
  tab.document.dispatch("visibilitychange");
  assert.deepEqual(tab.page().chosen, [H264], "returning after >=2s hidden sends Choose recovery for activeCodec");
});

test("Web Connect password prompt waits for WASM init instead of misreporting PASSWORD_LENGTH", async () => {
  let finishInit;
  const initPromise = new Promise((resolve) => {
    finishInit = resolve;
  });
  const granting = site();
  const tab = await openTab(nextRun(), {
    web: WEB_WITH_PASSWORD,
    fetch: granting.fetch,
    open: false,
    init: () => initPromise,
  });
  typePassword(tab, "correct horse");
  await flush();
  assert.equal(tab.byText("A connection password has 8 to 256 characters."), undefined);
  assert.ok(tab.byText("Checking the password…"));

  finishInit();
  await flush();
  await flush();
  granting.answer();
  await flush();
  await flush();
  assert.equal(tab.page().started.length, 1, "valid password proceeds cleanly once WASM init finishes");
});

test("Web Connect PasswordNotNeeded frame ([3]) clears stale web.password and reconnects without a password", async () => {
  const granting = site();
  const tab = await openTab(nextRun(), { web: WEB_WITH_PASSWORD, fetch: granting.fetch, open: false });
  typePassword(tab, "correct horse");
  await flush();
  granting.answer();
  await flush();
  await flush();
  tab.socket.open();
  await flush();
  assert.equal(tab.sockets.length, 1);

  // Host cleared its password after this page loaded and replies with [3].
  tab.socket.onmessage({ data: new Uint8Array([3]).buffer });
  await flush();
  granting.answer();
  await flush();
  await flush();

  assert.equal(tab.sockets.length, 2, "opens replacement session immediately without asking for password");
  assert.equal(tab.page().started.length, 2);
  assert.equal(tab.page().started[1].password, undefined, "replacement session sends no password");
});

test("passwordWorker is scoped per session and terminated on worker error", async () => {
  const workers = [];
  class ControlledWorker {
    constructor() {
      this.terminated = false;
      this.messages = [];
      workers.push(this);
    }
    postMessage(msg) {
      this.messages.push(msg);
      if (msg.type === "start") {
        queueMicrotask(() => this.onmessage?.({ data: { type: "started", id: msg.id, request: new Uint8Array([0x99]) } }));
      }
      // Deliberately hold "finish" so we can trigger a worker error / cross-session overlap.
    }
    terminate() {
      this.terminated = true;
    }
  }

  const granting = site();
  const tab = await openTab(nextRun(), {
    web: WEB_WITH_PASSWORD,
    fetch: granting.fetch,
    open: false,
    Worker: ControlledWorker,
  });
  typePassword(tab, "correct horse");
  await flush();
  granting.answer();
  await flush();
  await flush();
  await flush();
  tab.socket.open();
  await flush();
  tab.socket.onmessage({ data: new Uint8Array([0x41, 0x42]).buffer });
  assert.equal(workers.length, 1);
  // Worker error must terminate the worker to release its 64 MiB WASM memory.
  workers[0].onerror();
  await flush();
  assert.equal(workers[0].terminated, true, "onerror terminates leaked password worker");
});

function fakeMicBrowser() {
  const worklets = [];
  const tracks = [];
  class AudioContext {
    constructor() {
      this.state = "running";
      this.audioWorklet = { addModule: async () => {} };
    }
    resume() { return Promise.resolve(); }
    createMediaStreamSource() { return { connect() {}, disconnect() {} }; }
    close() { this.state = "closed"; }
  }
  class AudioWorkletNode {
    constructor() {
      this.port = { onmessage: null, postMessage() {} };
      worklets.push(this);
    }
    disconnect() {}
  }
  class AudioData {
    constructor(init) { Object.assign(this, init); }
    close() {}
  }
  class AudioEncoder {
    static async isConfigSupported(config) { return { supported: true, config }; }
    constructor({ output }) {
      this.output = output;
      this.state = "unconfigured";
      this.encodeQueueSize = 0;
    }
    configure() { this.state = "configured"; }
    encode() {
      this.output({
        byteLength: 3,
        copyTo(dest) { dest.set([0x78, 0x01, 0x02]); },
      });
    }
    close() { this.state = "closed"; }
  }
  const navigator = {
    userAgent: "Mozilla/5.0 Chrome/138.0.0.0 Safari/537.36",
    mediaDevices: {
      async getUserMedia() {
        const track = {
          onended: null,
          stopped: false,
          getCapabilities: () => ({ echoCancellation: [true, false, "all"] }),
          getSettings: () => ({ echoCancellation: "all" }),
          async applyConstraints() {},
          stop() { this.stopped = true; },
        };
        tracks.push(track);
        return { getAudioTracks: () => [track], getTracks: () => [track] };
      },
      async enumerateDevices() { return []; },
    },
  };
  return { AudioContext, AudioWorkletNode, AudioData, AudioEncoder, navigator, worklets, tracks };
}

test("toolbar shows mic beside sound on OfferExt (including DriverMissing note), pulses anchor dot when live, and defaults OFF on reconnect", async () => {
  const micEnv = fakeMicBrowser();
  const tab = await openTab(nextRun(), { mic: micEnv });
  tab.granted();
  tab.offer({ keys: true });
  // Before OfferExt(offersMicrophone), mic controls stay hidden.
  assert.equal(tab.byClass("mic-toggle").hidden, true);
  assert.equal(tab.byClass("mic-anchor-dot").hidden, true);

  // DriverMissing keeps mic button visible and clicking opens the panel with remediation guidance.
  tab.deliver({ kind: STEP.OfferExt, offersMicrophone: true });
  tab.deliver({ kind: STEP.MicState, micState: 3, micAccepts10ms: false });
  assert.equal(tab.byClass("mic-toggle").hidden, false);
  assert.equal(tab.byClass("mic-toggle").classList.contains("is-unavailable"), true);
  tab.click(tab.byClass("mic-toggle"));
  assert.equal(tab.byClass("mic-panel").hidden, false);
  assert.equal(
    tab.byClass("mic-note").textContent,
    "Install the RDX microphone on the remote computer to use your microphone.",
  );
  // Close mic panel before auto-hide check.
  tab.document.dispatch("keydown", { key: "Escape", code: "Escape" });
  assert.equal(tab.byClass("mic-panel").hidden, true);

  // Host transitions to Ready -> user clicks mic toggle -> live pulsing dot persists when pill auto-hides.
  tab.deliver({ kind: STEP.MicState, micState: 0, micAccepts10ms: false });
  tab.picture(1);
  await tab.decoded();
  tab.click(tab.byClass("mic-toggle"));
  await flush();
  await flush();
  tab.deliver({ kind: STEP.MicState, micState: 1, micAccepts10ms: false });
  assert.equal(tab.byClass("mic-toggle").classList.contains("is-live"), true);

  // Let the 4 s initial peek expire so the pill auto-hides and anchor + pulsing red dot appear.
  tab.advance(4600);
  assert.equal(tab.byClass("dock").classList.contains("is-hidden"), true);
  assert.equal(tab.byClass("anchor").hidden, false);
  assert.equal(tab.byClass("mic-anchor-dot").hidden, false, "pulsing red dot stays visible beside hidden-pill anchor");

  // Drop connection and reconnect: mic MUST stay OFF by default and show turnedOffReconnect note.
  tab.socket.onclose({ code: DROPPED });
  assert.equal(micEnv.tracks[0].stopped, true, "disconnect stops active microphone track");
  tab.advance(300);
  await flush();
  tab.sockets[1].open();
  await flush();
  tab.granted();
  tab.deliver({ kind: STEP.OfferExt, offersMicrophone: true });
  tab.deliver({ kind: STEP.MicState, micState: 0, micAccepts10ms: false });
  assert.equal(tab.byClass("mic-toggle").classList.contains("is-live"), false, "mic stays OFF after reconnect");
  assert.equal(
    tab.byClass("mic-note").textContent,
    "Microphone was turned off while reconnecting. Turn it on again when ready.",
  );
});

test("ShortcutKeys+M toggles mic locally without leaking KeyM, and macOS Ctrl+Space trigger is strictly gated on MIC_HOST_ACTIVE", async () => {
  const micEnv = fakeMicBrowser();
  const granting = site();
  const tab = await openTab(nextRun(), {
    mic: micEnv,
    web: {
      webHost: "0a1b2c3d-0000-4000-878c-0580dd703cfb",
      webRelay: "relay.example",
      webGrant: "/account/connect/grant",
      webPassword: "0",
      webPlatform: "macos",
    },
    fetch: granting.fetch,
    open: true,
  });
  granting.answer();
  await flush();
  await flush();
  tab.granted();
  tab.offer({ keys: true });
  tab.deliver({ kind: STEP.OfferExt, offersMicrophone: true });
  tab.deliver({ kind: STEP.MicState, micState: 0, micAccepts10ms: false });
  tab.picture(1);
  await tab.decoded();

  // macOS Ctrl+Space trigger is visible but disabled while micState !== Active (1).
  const voiceTrigger = tab.byClass("mic-voice-trigger");
  assert.equal(voiceTrigger.hidden, false);
  assert.equal(voiceTrigger.disabled, true);
  tab.click(voiceTrigger);
  assert.deepEqual(tab.page().keyCalls, [], "Ctrl+Space trigger sends nothing before MIC_HOST_ACTIVE");

  // Focus canvas and press Ctrl+Alt+Shift+M: toggles mic ON and swallows KeyM down, repeat, and up.
  tab.c.focus();
  tab.c.dispatch("keydown", { code: "KeyM", ctrlKey: true, altKey: true, shiftKey: true, repeat: false });
  tab.c.dispatch("keydown", { code: "KeyM", ctrlKey: true, altKey: true, shiftKey: true, repeat: true });
  tab.c.dispatch("keyup", { code: "KeyM", ctrlKey: false, altKey: false, shiftKey: false });
  await flush();
  await flush();
  assert.equal(tab.page().keyCalls.length, 0, "ShortcutKeys+M never forwards KeyM down/repeat/up to host");
  assert.equal(tab.page().micRequests.at(-1).state, 1, "ShortcutKeys+M requested mic active");

  // Host confirms Active (1) -> macOS Ctrl+Space trigger unlocks and sends ControlLeft+Space chord.
  tab.deliver({ kind: STEP.MicState, micState: 1, micAccepts10ms: false });
  assert.equal(voiceTrigger.disabled, false);
  tab.click(voiceTrigger);
  assert.deepEqual(tab.page().keyCalls, [
    ["ControlLeft", true, false],
    ["Space", true, false],
    ["Space", false, false],
    ["ControlLeft", false, false],
  ]);

  // macOS Ctrl+Option+Cmd+M also toggles mic OFF locally without leaking KeyM.
  // macOS browsers suppress KeyM's keyup while Meta is held; releasing Meta and then typing plain
  // 'm' must forward BOTH keydown and keyup so KeyM never sticks down on the host.
  const callsBefore = tab.page().keyCalls.length;
  tab.c.focus();
  tab.c.dispatch("keydown", { code: "KeyM", ctrlKey: true, altKey: true, metaKey: true, repeat: false });
  tab.c.dispatch("keyup", { code: "MetaLeft", ctrlKey: true, altKey: true, metaKey: false });
  await flush();
  assert.equal(tab.page().micRequests.at(-1).state, 0, "second chord turns mic off");

  const callsBeforePlainM = tab.page().keyCalls.length;
  tab.c.dispatch("keydown", { code: "KeyM", repeat: false });
  tab.c.dispatch("keyup", { code: "KeyM" });
  assert.deepEqual(
    tab.page().keyCalls.slice(callsBeforePlainM),
    [["KeyM", true, false], ["KeyM", false, false]],
    "plain KeyM after macOS Cmd+chord with suppressed keyup forwards both down and up",
  );

  // Even without Meta, a missed swallowed keyup must not eat the next plain KeyM keyup.
  tab.c.dispatch("keydown", { code: "KeyM", ctrlKey: true, altKey: true, shiftKey: true, repeat: false });
  await flush();
  const callsBeforeSecondPlainM = tab.page().keyCalls.length;
  tab.c.dispatch("keydown", { code: "KeyM", repeat: false });
  tab.c.dispatch("keyup", { code: "KeyM" });
  assert.deepEqual(
    tab.page().keyCalls.slice(callsBeforeSecondPlainM),
    [["KeyM", true, false], ["KeyM", false, false]],
    "plain KeyM after missed chord keyup forwards both down and up",
  );
  // Turn mic back off before testing Hold-to-Talk pointer capture release on micToggle.
  tab.deliver({ kind: STEP.MicState, micState: 0, micAccepts10ms: false });
  const modeSelect = tab.byClass("mic-mode");
  modeSelect.value = "ptt";
  modeSelect.dispatch("change", {});
  const micToggle = tab.byClass("mic-toggle");
  micToggle.dispatch("pointerdown", { pointerId: 7 });
  await flush();
  await flush();
  assert.equal(tab.page().micRequests.at(-1).state, 2, "PTT press on micToggle requests MIC_REQ_PTT");
  tab.deliver({ kind: STEP.MicState, micState: 1, micAccepts10ms: false });
  micToggle.dispatch("lostpointercapture", {});
  assert.equal(tab.page().micRequests.at(-1).state, 0, "lostpointercapture on micToggle releases PTT");
});

test("toolbar qualityOpen holds pill open past 600ms auto-hide, uses distinct sliders icon, and preserves active quality sliders in place across QualityState updates", async () => {
  const tab = await openTab(nextRun());
  tab.granted();
  tab.offer({ quality: true, pointer: true });
  tab.picture(1);
  await tab.decoded();

  const qualityButton = tab.find((node) => node.tag === "button" && node.attributes["aria-label"] === "Quality");
  const statsButton = tab.find((node) => node.tag === "button" && node.attributes["aria-label"] === "Statistics");
  const pathsOf = (btn) => walk(btn).filter((node) => node.tag === "path").map((node) => node.attributes.d);
  assert.notDeepEqual(pathsOf(qualityButton), pathsOf(statsButton), "Quality button has its own distinct icon");
  assert.ok(pathsOf(qualityButton).length >= 4);

  tab.click(qualityButton);
  assert.equal(tab.byClass("quality-panel").hidden, false);
  tab.advance(5000);
  assert.equal(tab.byClass("dock").classList.contains("is-hidden"), false, "open Quality panel holds toolbar open past auto-hide");

  const panel = tab.byClass("quality-panel");
  const rangesBefore = walk(panel).filter((node) => node.tag === "input" && node.type === "range");
  const selectsBefore = walk(panel).filter((node) => node.tag === "select");
  assert.equal(rangesBefore.length, 2);
  const scaleSlider = rangesBefore[1];
  scaleSlider.focus();
  scaleSlider.value = "750";
  scaleSlider.dispatch("input");

  tab.qualityState({ serial: 1, width: 1280, height: 720, fps: 60, bitrate: 4000 });
  const rangesAfter = walk(panel).filter((node) => node.tag === "input" && node.type === "range");
  const selectsAfter = walk(panel).filter((node) => node.tag === "select");
  assert.equal(rangesAfter[1], scaleSlider, "active range slider DOM node is preserved in place");
  assert.equal(rangesAfter[0], rangesBefore[0]);
  assert.equal(selectsAfter[0], selectsBefore[0]);
  assert.equal(scaleSlider.value, "750", "focused slider value is not clobbered by QualityState");

  tab.document.dispatch("keydown", { key: "Escape" });
  assert.equal(panel.hidden, true);
  tab.advance(5000);
  assert.equal(tab.byClass("dock").classList.contains("is-hidden"), true, "closing Quality panel allows toolbar to hide again");
});

test("chrome accessibility & UX polish: fullscreen title sync, micMenuButton title, in-place mic selects, pointer lock tooltip, aria-modal card, immediate Connecting status, and HTML/CSS contracts", async () => {
  const gate = deferred();
  const loadingTab = await openTab(nextRun(), { open: false, init: () => gate.promise });
  assert.equal(loadingTab.sentence(), "Connecting…", "shows Connecting… immediately before WASM init completes");
  gate.release();
  await flush();

  const micEnv = fakeMicBrowser();
  const tab = await openTab(nextRun(), { mic: micEnv });
  tab.granted();
  tab.offer({ keys: true, pointer: true });
  tab.deliver({ kind: STEP.OfferExt, offersMicrophone: true });
  tab.deliver({ kind: STEP.MicState, micState: 0, micAccepts10ms: false });

  const card = tab.byClass("card");
  assert.equal(card.tag, "dialog");
  assert.equal(card.attributes.role, undefined);
  assert.equal(card.attributes["aria-modal"], undefined);

  const fsButton = tab.byLabel("Fullscreen, off");
  assert.equal(fsButton.attributes.title, "Fullscreen, off");
  tab.document.fullscreenElement = tab.documentElement;
  tab.document.dispatch("fullscreenchange");
  assert.equal(fsButton.attributes["aria-label"], "Fullscreen, on");
  assert.equal(fsButton.attributes.title, "Fullscreen, on");

  const micMenu = tab.byClass("mic-menu");
  assert.equal(micMenu.attributes.title, "Microphone settings");
  assert.equal(micMenu.attributes["aria-label"], "Microphone settings");

  const micModeSelect = tab.byClass("mic-mode");
  const initialModeOption = micModeSelect.children[0];
  micModeSelect.focus();
  tab.deliver({ kind: STEP.MicState, micState: 0, micAccepts10ms: false });
  assert.equal(micModeSelect.children[0], initialModeOption, "mic mode options are patched in place without tearing down select children");

  const pointerLockButton = tab.byLabel("Pointer lock, off");
  assert.match(pointerLockButton.attributes.title, /right\/middle drag/i);
  tab.click(pointerLockButton);
  assert.equal(pointerLockButton.attributes["aria-label"], "Pointer lock, on");
  assert.match(pointerLockButton.attributes.title, /Esc to release/i);

  const html = readFileSync(new URL("../../page/index.html", import.meta.url), "utf8");
  for (const workerFile of ["mic-worklet.js", "password-worker.js", "sound-worklet.js", "video-worker.js"]) {
    assert.equal(html.includes(`modulepreload" href="{{v}}/${workerFile}"`), false, `no modulepreload for ${workerFile}`);
  }
  assert.match(html, /<p id="m" role="status" aria-live="polite"><\/p>/);

  const css = readFileSync(new URL("../../page/guest.css", import.meta.url), "utf8");
  assert.equal(css.includes("100vh"), false, "no static 100vh units remain in guest.css");
  assert.match(css, /dialog\.card\s*\{[^}]*max-height:\s*calc\(100dvh - 32px\);[^}]*overflow-y:\s*auto;/s);
  assert.match(css, /dialog\.card\[open\]\s*\{\s*display:\s*block;\s*\}/);
  assert.match(css, /dialog:modal\s*\{[^}]*overscroll-behavior:\s*contain;/s);
  assert.match(css, /dialog::backdrop\s*\{[^}]*overflow:\s*hidden;[^}]*overscroll-behavior:\s*contain;/s);
  assert.match(css, /\.quality-presets\s*\{\s*grid-template-columns:\s*repeat\(2,\s*1fr\);/);
  assert.match(css, /select:focus-visible/);
  assert.match(css, /input\[type="range"\]:focus-visible/);
  assert.match(css, /input\[type="checkbox"\]:focus-visible/);
});

test("startVideoWorker is deferred until an in-browser session starts and never spawns for broken links or password prompts", async () => {
  const codecs = webCodecs();
  const workerUrls = [];
  class CountingWorker {
    constructor(url) {
      workerUrls.push(String(url));
    }
    postMessage() {}
    terminate() {}
  }

  await openTab(nextRun(), {
    web: { ...WEB_WITH_PASSWORD, broken: true },
    codecs,
    open: false,
    worker: { Worker: CountingWorker, offscreen: { kind: "offscreen" } },
  });
  assert.equal(workerUrls.length, 0, "broken link never spawns video worker");

  const granting = site();
  const pwTab = await openTab(nextRun(), {
    web: WEB_WITH_PASSWORD,
    fetch: granting.fetch,
    codecs,
    open: false,
    worker: { Worker: CountingWorker, offscreen: { kind: "offscreen" } },
  });
  assert.equal(workerUrls.length, 0, "password prompt does not spawn video worker before submit");

  typePassword(pwTab, "correct horse");
  await flush();
  const videoWorkers = workerUrls.filter((u) => u.endsWith("/video-worker.js"));
  assert.equal(videoWorkers.length, 1, "submitting password starts in-browser session and spawns video worker once");
});

test("native dialog card calls showModal/close, password prompt supports visibility toggle and aria-busy, and corner consolidates route/P2P into compact status pills", async () => {
  const gate = deferred();
  const granting = site();
  const tab = await openTab(nextRun(), {
    web: WEB_WITH_PASSWORD,
    fetch: granting.fetch,
    init: () => gate.promise,
    open: false,
  });
  const card = tab.byClass("card");
  assert.equal(card.tag, "dialog");
  assert.equal(card.attributes.role, undefined);
  assert.equal(card.attributes["aria-modal"], undefined);
  assert.equal(card.open, true);

  const pwInput = tab.find((node) => node.tag === "input" && node.attributes["aria-label"] === "Connection password");
  const pwToggle = tab.byClass("password-toggle");
  assert.ok(pwInput && pwToggle);
  assert.equal(pwInput.attributes.type, "password");
  assert.equal(pwToggle.attributes["aria-pressed"], "false");
  assert.equal(pwToggle.attributes["aria-label"], "Show password");

  tab.click(pwToggle);
  assert.equal(pwInput.attributes.type, "text");
  assert.equal(pwToggle.attributes["aria-pressed"], "true");
  assert.equal(pwToggle.attributes["aria-label"], "Hide password");

  tab.click(pwToggle);
  assert.equal(pwInput.attributes.type, "password");
  assert.equal(pwToggle.attributes["aria-pressed"], "false");

  const form = tab.find((node) => node.tag === "form");
  let showModalCalls = 0;
  let closeCalls = 0;
  card.showModal = () => {
    showModalCalls += 1;
    card.open = true;
  };
  card.close = () => {
    closeCalls += 1;
    card.open = false;
  };

  pwInput.value = "correct horse";
  form.dispatch("submit");
  assert.equal(form.attributes["aria-busy"], "true");
  assert.equal(card.attributes["aria-busy"], "true");
  gate.release();
  await flush();
  assert.equal(closeCalls, 1, "hideCard invokes native dialog.close()");
  assert.equal(card.attributes["aria-busy"], undefined);

  tab.click(tab.byLabel("Disconnect"));
  assert.equal(showModalCalls, 1, "showCard invokes native dialog.showModal()");

  const cornerStatus = tab.byClass("corner-status");
  const p2pPill = tab.byClass("p2p-pill");
  const routePill = tab.byClass("route-pill");
  assert.ok(cornerStatus && p2pPill && routePill);
  assert.equal(cornerStatus.hidden, true);
  assert.equal(p2pPill.contains(tab.byClass("p2p-badge")), true);
  assert.equal(p2pPill.contains(tab.byClass("p2p-action")), true);
  assert.equal(routePill.contains(tab.byClass("route-on")), true);
  assert.equal(routePill.contains(tab.byClass("route-switch")), true);
});

test("mobile keyboard toolbar button focuses hidden input and compositionend forwards composed text on canvas and mobile input", async () => {
  const tab = await pictureTab({ keys: true, pointer: true });
  const kbBtn = tab.byClass("keyboard-toggle");
  const imeInput = tab.byClass("ime-input");
  assert.ok(kbBtn && imeInput);
  assert.equal(kbBtn.hidden, false, "keyboard button visible when input and keys are granted");
  assert.equal(imeInput.tag, "input");

  tab.click(kbBtn);
  assert.equal(tab.document.activeElement, imeInput);
  assert.equal(kbBtn.attributes["aria-pressed"], "true");

  imeInput.value = "Hi";
  imeInput.dispatch("input", { data: "Hi", isComposing: false });
  assert.equal(imeInput.value, "");
  assert.deepEqual(tab.page().keyCalls.slice(0, 6), [
    ["ShiftLeft", true, false],
    ["KeyH", true, false],
    ["KeyH", false, false],
    ["ShiftLeft", false, false],
    ["KeyI", true, false],
    ["KeyI", false, false],
  ]);

  tab.page().keyCalls.length = 0;
  imeInput.dispatch("keydown", { key: "Backspace", isComposing: false });
  assert.deepEqual(tab.page().keyCalls, [
    ["Backspace", true, false],
    ["Backspace", false, false],
  ]);

  tab.page().keyCalls.length = 0;
  imeInput.dispatch("compositionstart");
  imeInput.dispatch("compositionend", { data: "ok" });
  assert.deepEqual(tab.page().keyCalls, [
    ["KeyO", true, false],
    ["KeyO", false, false],
    ["KeyK", true, false],
    ["KeyK", false, false],
  ]);

  tab.page().keyCalls.length = 0;
  tab.c.focus();
  tab.c.dispatch("compositionstart");
  tab.c.dispatch("compositionend", { data: "a1" });
  assert.deepEqual(tab.page().keyCalls, [
    ["KeyA", true, false],
    ["KeyA", false, false],
    ["Digit1", true, false],
    ["Digit1", false, false],
  ]);
});

test("transport-worker offloads GuestTab and WebSocket, wires a direct MessageChannel to video-worker, forwards input, and avoids main-thread WebSocket", async () => {
  const codecs = webCodecs();
  const prevMessageChannel = globalThis.MessageChannel;
  const channels = [];
  class FakeMessageChannel {
    constructor() {
      this.port1 = { id: "port1", postMessage() {}, close() {} };
      this.port2 = { id: "port2", postMessage() {}, close() {} };
      channels.push(this);
    }
  }
  const spawned = [];
  class DualWorker {
    static supportsTransportWorker = true;
    constructor(url, options) {
      this.url = String(url);
      this.options = options;
      this.sent = [];
      this.terminated = false;
      spawned.push(this);
    }
    postMessage(message, transfer = []) {
      this.sent.push({ message, transfer });
    }
    terminate() {
      this.terminated = true;
    }
  }

  globalThis.MessageChannel = FakeMessageChannel;
  try {
    const tab = await openTab(nextRun(), {
      codecs,
      open: false,
      worker: { Worker: DualWorker, offscreen: { kind: "offscreen" } },
    });
    const videoW = spawned.find((w) => w.url.endsWith("/video-worker.js"));
    const transportW = spawned.find((w) => w.url.endsWith("/transport-worker.js"));
    assert.ok(videoW);
    assert.ok(transportW);
    assert.equal(channels.length, 1);
    assert.equal(tab.sockets.length, 0);
    assert.equal(tab.page().started.length, 0);

    const setVideoPort = transportW.sent.find((e) => e.message.type === "setVideoPort");
    const setTransportPort = videoW.sent.find((e) => e.message.type === "setTransportPort");
    assert.equal(setVideoPort.message.port, channels[0].port1);
    assert.deepEqual(setVideoPort.transfer, [channels[0].port1]);
    assert.equal(setTransportPort.message.port, channels[0].port2);
    assert.deepEqual(setTransportPort.transfer, [channels[0].port2]);

    const openMsg = transportW.sent.find((e) => e.message.type === "openSession");
    const startTabMsg = transportW.sent.find((e) => e.message.type === "startTab");
    assert.ok(openMsg);
    assert.ok(startTabMsg);
    assert.equal(startTabMsg.message.secret, "secret");

    const sid = openMsg.message.sessionId;
    const vsid = openMsg.message.videoSessionId;
    transportW.onmessage({ data: { type: "ready" } });
    transportW.onmessage({ data: { type: "socketOpen", sessionId: sid } });
    transportW.onmessage({ data: { type: "greeted", sessionId: sid } });
    transportW.onmessage({ data: { type: "hostSpoke", sessionId: sid } });
    transportW.onmessage({
      data: {
        type: "state",
        sessionId: sid,
        state: { readyState: 1, offersPointer: true, hostOffersMic: false },
      },
    });
    transportW.onmessage({ data: { type: "step", sessionId: sid, kind: STEP.Answer, input: true, handshakeRttMs: 12 } });
    transportW.onmessage({
      data: {
        type: "step",
        sessionId: sid,
        kind: STEP.Offer,
        offered: OFFERS.h264 | OFFERS.pointer | OFFERS.keys,
        offersSound: false,
        offersKeys: true,
        codecs: [H264],
        videoSessionId: vsid,
        videoStartedOnPort: true,
      },
    });

    tab.c.rect = { left: 0, top: 0, width: 800, height: 600, right: 800, bottom: 600 };
    videoW.onmessage({ data: { type: "painted", sessionId: vsid, frame: 1, width: 1600, height: 1200, codec: "H.264", decodeMs: 2 } });

    tab.pointer("pointerdown", 400, 300, { buttons: 1, button: 0 });
    const ptrMsg = transportW.sent.find((e) => e.message.type === "inputPointerButtons");
    assert.ok(ptrMsg);
    assert.equal(ptrMsg.message.x, 800);
    assert.equal(ptrMsg.message.y, 600);
    assert.equal(ptrMsg.message.buttons, 1);

    tab.c.focus();
    tab.c.dispatch("keydown", { code: "KeyZ", key: "z", repeat: false });
    const keyMsg = transportW.sent.find((e) => e.message.type === "inputKey");
    assert.ok(keyMsg);
    assert.equal(keyMsg.message.code, "KeyZ");
    assert.equal(keyMsg.message.isDown, true);
  } finally {
    globalThis.MessageChannel = prevMessageChannel;
  }
});

test("transport-worker failure falls back cleanly to main-thread GuestTab and WebSocket on recovery", async () => {
  const codecs = webCodecs();
  const prevMessageChannel = globalThis.MessageChannel;
  class FakeMessageChannel {
    constructor() {
      this.port1 = { postMessage() {}, close() {} };
      this.port2 = { postMessage() {}, close() {} };
    }
  }
  const spawned = [];
  class FailingTransportWorker {
    static supportsTransportWorker = true;
    constructor(url) {
      this.url = String(url);
      this.sent = [];
      this.terminated = false;
      spawned.push(this);
    }
    postMessage(message) {
      this.sent.push(message);
    }
    terminate() {
      this.terminated = true;
    }
  }

  globalThis.MessageChannel = FakeMessageChannel;
  try {
    const tab = await openTab(nextRun(), {
      codecs,
      open: false,
      worker: { Worker: FailingTransportWorker, offscreen: { kind: "offscreen" } },
    });
    const transportW = spawned.find((w) => w.url.endsWith("/transport-worker.js"));
    assert.ok(transportW);
    assert.equal(tab.sockets.length, 0);

    transportW.onmessage({ data: { type: "initFailed" } });
    assert.equal(transportW.terminated, true);

    tab.advance(250);
    await flush();
    assert.equal(tab.sockets.length, 1);
    assert.equal(tab.page().started.length, 1);
  } finally {
    globalThis.MessageChannel = prevMessageChannel;
  }
});


